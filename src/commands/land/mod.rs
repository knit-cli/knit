//! `knit land` — create and execute a landing plan for the resolved bundle.
//!
//! This module is the public command surface and the home of the shared land
//! plan/run data types, constants, and small cross-cutting helpers. The heavy
//! lifting lives in focused submodules:
//!
//! - [`plan`] builds the default plan from the bundle and project landing template
//! - [`check`] live landing-readiness preflight (`knit land check`)
//! - [`validate`] validates a plan and preflights its PRs
//! - [`execute`] schedules and runs the plan, recording progress
//! - [`rollback`] creates revert PRs for a failed run's merged steps
//! - [`update`] implements `knit land update` (merge base into feature branches)
//! - [`display`] renders plans, run status, and PR/check state

mod artifact;
mod check;
mod display;
mod execute;
pub(crate) mod git_progress;
pub(crate) mod lanes;
mod ownership;
mod plan;
pub(crate) mod process;
mod revert_order;
mod rollback;
mod types;
mod update;
pub mod v2;
mod validate;
mod wait;

pub use artifact::apply_land_from_artifact;
pub use check::check_landing;
pub(crate) use check::{assess_all, print_open_gates, print_readiness_row};
pub(crate) use lanes::{normalize_lane_name, normalize_target_branch};
pub(crate) use process::DEFAULT_COMMAND_TIMEOUT_SECONDS;
pub use rollback::rollback_land_run;
pub use wait::parse_wait_timeout;
pub(crate) use wait::DEFAULT_TIMEOUT as DEFAULT_WAIT_TIMEOUT;

use crate::advice;
use crate::checkout::{checkout_dir, ensure_expected_branch};
use crate::model::RepoEntry;
use crate::output as out;
use crate::providers::{self, publication_for_repo, Forge, PrTarget, PullRequest};
use crate::store::{
    load_active_bundle, load_active_bundle_for_update, read_json, save_active_bundle, write_json,
    ActiveBundle,
};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use types::*;

pub fn generate_land_plan(
    provider: Option<&str>,
    out_path: Option<&Path>,
    force: bool,
    target_branch: Option<&str>,
    lane_name: Option<&str>,
) -> Result<()> {
    let active = load_active_bundle()?;
    let target_branch = normalize_target_branch(target_branch)?;
    let lane_name = normalize_lane_name(lane_name)?;
    let plan = plan::build_default_plan(
        &active,
        provider,
        target_branch.as_deref(),
        lane_name.as_deref(),
    )?;
    validate::validate_plan_for_bundle(&active, &plan)?;
    let path = out_path
        .map(resolve_user_path)
        .unwrap_or_else(|| default_plan_path(&active));
    if path.exists() && !force {
        bail!(
            "Land plan already exists at {}. Pass --force to replace it.",
            path.display()
        );
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    write_json(&path, &plan)?;
    display::print_plan(&active, &plan, &path);
    let apply = if let Some(lane) = lane_name.as_deref() {
        format!("`knit land --lane {lane} apply`")
    } else if let Some(target) = target_branch.as_deref() {
        format!("`knit land --target {target} apply`")
    } else {
        "`knit land apply`".to_string()
    };
    advice::print(
        &active.root,
        format!("inspect or edit this plan, then run {apply} when you are ready to execute it."),
    );
    Ok(())
}

pub fn land_default(target_branch: Option<&str>, lane_name: Option<&str>) -> Result<()> {
    land_default_version(target_branch, lane_name, "0.2")
}

pub fn land_default_version(
    target_branch: Option<&str>,
    lane_name: Option<&str>,
    version: &str,
) -> Result<()> {
    let active = load_active_bundle()?;
    let candidate = if version == "0.2" {
        v2::destination_path(&active, target_branch, lane_name)
    } else {
        default_plan_path(&active)
    };
    if !candidate.exists() && version == "0.2" {
        return v2::generate(
            None,
            None,
            None,
            None,
            target_branch,
            lane_name,
            false,
            false,
        );
    }
    if version == "0.2" && plan_superseded_by_revert(&active, &candidate)? {
        return v2::generate(
            None,
            None,
            None,
            None,
            target_branch,
            lane_name,
            true,
            false,
        );
    }
    let raw: serde_json::Value = if candidate.exists() {
        read_json(&candidate)?
    } else {
        serde_json::Value::Null
    };
    if raw["schemaVersion"] == "0.2" {
        let freshness = v2::assess(&active, &raw, target_branch, lane_name)?;
        if let v2::Freshness::StaleUnedited(cause) = freshness {
            println!(
                "{} after the landing plan was made, so Knit regenerated it: {}",
                cause.changed(),
                candidate.display()
            );
            drop(active);
            return v2::generate(
                None,
                None,
                None,
                None,
                target_branch,
                lane_name,
                true,
                false,
            );
        }
        if let Some(path) = resolve_land_run_path(&active, None)? {
            let run: serde_json::Value = read_json(&path)?;
            if run["schemaVersion"] == "0.2"
                && run["planId"] == raw["id"]
                && run["planHash"] == v2::canonical_hash(&raw)
            {
                println!("Run {}: {}", run["id"], run["status"]);
                println!(
                    "Service: {}; source: {}",
                    run["serviceStatus"], run["sourceStatus"]
                );
                print_v2_reused_steps(&run);
            }
        }
        v2::display_plan(&active, &raw, &candidate)?;
        if let v2::Freshness::StaleEdited(cause) = freshness {
            println!(
                "{} this plan {} and has edits Knit will not overwrite, so it cannot be applied. Regenerate it with `{}` and make the edits again.",
                crate::output::warn("Warning:"),
                cause.made_before(),
                v2::regenerate_command(&active, &raw, &candidate)
            );
        }
        return Ok(());
    }
    let target_branch = normalize_target_branch(target_branch)?;
    let lane_name = normalize_lane_name(lane_name)?;
    if let Some(path) = resolve_land_run_path(&active, None)? {
        let run: LandRun = read_json(&path)?;
        let plan_path = resolve_stored_path(&active.root, &run.plan_path);
        let plan: LandPlan = read_json(&plan_path)?;
        // A bundle that landed into one environment goes on to the next
        // one, so a finished run for another destination is history, not a
        // conflict: plan the requested destination instead of reporting it.
        // A bare request asks for the recorded review bases, which is a
        // destination of its own, so a finished lane or target run does not
        // answer it either.
        let same_destination = ensure_requested_selection_matches_plan(
            &active,
            target_branch.as_deref(),
            lane_name.as_deref(),
            &plan,
        );
        if run.status == LandStatus::Succeeded && run.rolled_back_at.is_none() {
            // The same destination asked for again after more work was
            // committed is the same situation: the finished run's plan no
            // longer describes the bundle, so the operator is asking to land
            // the new work, not to hear about the old run. A plan written
            // before pinning existed carries no pin and still reads as the
            // finished run.
            let stale_for_same_destination = same_destination.is_ok()
                && validate::ensure_plan_matches_bundle_state(&active, &plan).is_err();
            if same_destination.is_err() || stale_for_same_destination {
                drop(active);
                return generate_land_plan(
                    None,
                    None,
                    true,
                    target_branch.as_deref(),
                    lane_name.as_deref(),
                );
            }
        }
        same_destination?;
        display::print_run_status(&active, &run, &path);
        if run.status == LandStatus::Succeeded {
            return Ok(());
        }
        if run.rolled_back_at.is_some() {
            advice::print(
                &active.root,
                "this run was rolled back; its merged PRs have open revert PRs. Land those reverts or start over with `knit land apply` once the bundle is ready again.",
            );
            return Ok(());
        }
        advice::print(
            &active.root,
            "fix the failed or incomplete step, then run `knit land resume` when you are ready to continue execution. Use `knit land rollback` to revert the steps that already merged instead.",
        );
        return Ok(());
    }

    let plan_path = default_plan_path(&active);
    if plan_path.exists() {
        let plan: LandPlan = read_json(&plan_path)?;
        ensure_requested_selection_matches_plan(
            &active,
            target_branch.as_deref(),
            lane_name.as_deref(),
            &plan,
        )?;
        validate::validate_plan_for_bundle(&active, &plan)?;
        display::print_plan(&active, &plan, &plan_path);
        advice::print(
            &active.root,
            "inspect or edit this plan, then run `knit land apply` when you are ready to execute it.",
        );
        return Ok(());
    }

    drop(active);
    generate_land_plan(
        None,
        None,
        false,
        target_branch.as_deref(),
        lane_name.as_deref(),
    )
}

/// `knit revert landed --apply --land`: plan the default destination afresh
/// and land it, exactly as `knit land` followed by `knit land apply`.
pub fn land_default_destination() -> Result<()> {
    v2::generate(None, None, None, None, None, None, true, false)?;
    apply_land_plan(
        None,
        &[],
        false,
        false,
        false,
        false,
        None,
        false,
        None,
        None,
        None,
        false,
        false,
        None,
    )
}

// Command entry point: these arguments are the subcommand's flags.
#[allow(clippy::too_many_arguments)]
pub fn apply_land_plan(
    plan_path: Option<&Path>,
    remote: &[String],
    no_remote: bool,
    skip_checks: bool,
    skip_requirements: bool,
    keep_worktrees: bool,
    tag: Option<String>,
    no_tag: bool,
    target_branch: Option<&str>,
    lane_name: Option<&str>,
    expected_plan_hash: Option<&str>,
    json_output: bool,
    no_cache: bool,
    wait: Option<std::time::Duration>,
) -> Result<()> {
    if json_output {
        crate::output::route_human_lines_to_stderr();
    }
    let mut active = crate::store::load_active_bundle()?;
    let destination = v2::destination_path(&active, target_branch, lane_name);
    if plan_path.is_none() && !json_output && plan_superseded_by_revert(&active, &destination)? {
        v2::generate(
            None,
            None,
            None,
            None,
            target_branch,
            lane_name,
            true,
            false,
        )?;
    }
    let candidate = if plan_path.is_none() && destination.exists() {
        destination
    } else {
        resolve_land_plan_path(&active, plan_path)?
    };
    if candidate.exists() && read_json::<serde_json::Value>(&candidate)?["schemaVersion"] == "0.2" {
        let mut raw: serde_json::Value = read_json(&candidate)?;
        // Decided before waiting: a plan the bundle or project has moved past
        // would only be refused once every review is ready.
        let held = crate::commands::remote::landing::held_run_for_plan(&active.root, &raw)?;
        if let (Some(cause), None) = (v2::staleness(&active, &raw)?, &held) {
            if plan_path.is_some() || expected_plan_hash.is_some() {
                return Err(v2::stale_error(&active, &raw, &candidate, cause));
            }
            match v2::assess(&active, &raw, target_branch, lane_name)? {
                v2::Freshness::Current => {}
                v2::Freshness::StaleEdited(cause) => {
                    return Err(v2::edited_error(&active, &raw, &candidate, cause))
                }
                v2::Freshness::StaleUnedited(cause) => {
                    let Some(plan) = v2::regenerate_default(target_branch, lane_name)? else {
                        return Ok(());
                    };
                    crate::human!(
                        "{} after the landing plan was made, so Knit regenerated it: {}",
                        cause.changed(),
                        candidate.display()
                    );
                    raw = plan;
                    active = crate::store::load_active_bundle()?;
                }
            }
        }
        if held.is_none() {
            v2::refuse_unrecorded_commits(&active, &raw, &candidate, false)?;
        }
        v2::verify_expected_hash(&raw, expected_plan_hash)?;
        if plan_path.is_none() || target_branch.is_some() || lane_name.is_some() {
            let typed: LandPlan = serde_json::from_value(raw.clone())?;
            ensure_requested_selection_matches_plan(&active, target_branch, lane_name, &typed)?;
        }
        // Before any merge: a step this machine cannot run would otherwise
        // fail only after the reviews merged.
        if !skip_requirements {
            v2::refuse_local(&active, &raw)?;
        }
        // The wait holds no lock and writes nothing. Afterwards the exact
        // document read here is the one executed: a plan regenerated or edited
        // while waiting is refused rather than landed unseen.
        let inspected_hash = wait
            .map(|timeout| -> Result<String> {
                wait::wait_until_ready(&active, &raw, skip_checks, timeout)?;
                let inspected = v2::canonical_hash(&raw);
                if v2::canonical_hash(&read_json(&candidate)?) != inspected {
                    bail!(
                        "The landing plan {} changed while waiting, so nothing was landed. Inspect it with `knit land show --plan {}`, then apply again.",
                        candidate.display(),
                        candidate.display()
                    );
                }
                Ok(inspected)
            })
            .transpose()?;
        let mut active = load_active_bundle_for_update()?;
        return v2::local_apply(
            &mut active,
            v2::LocalApply {
                plan_path: &candidate,
                run_path: None,
                recovering: false,
                options: Some(&FinishLandOptions {
                    remote,
                    no_remote,
                    keep_worktrees,
                    tag,
                    no_tag,
                    acknowledge: &[],
                    note: None,
                    mark: &[],
                }),
                expected_plan_hash: expected_plan_hash.or(inspected_hash.as_deref()),
                flags: v2::RunFlags {
                    json_output,
                    skip_checks,
                    no_cache,
                },
            },
        );
    }
    if json_output {
        bail!("JSON apply requires a saved schema 0.2 plan");
    }
    if wait.is_some() {
        bail!("--wait requires a saved schema 0.2 plan; regenerate it with `knit land plan --force`, inspect it, then apply.");
    }
    if expected_plan_hash.is_some() {
        bail!("--expected-plan-hash requires a saved schema 0.2 plan");
    }
    let mut active = load_active_bundle_for_update()?;
    let target_branch = normalize_target_branch(target_branch)?;
    let lane_name = normalize_lane_name(lane_name)?;
    let path = resolve_land_plan_path(&active, plan_path)?;
    if !path.exists() {
        bail!(
            "No land plan found at {}. Run `knit land plan` first, inspect the plan, then run `knit land apply`.",
            path.display()
        );
    }
    ensure_no_executor04_semantics_on_legacy(&read_json::<serde_json::Value>(&path)?)?;
    let plan: LandPlan = read_json(&path)?;
    ensure_requested_selection_matches_plan(
        &active,
        target_branch.as_deref(),
        lane_name.as_deref(),
        &plan,
    )?;
    validate::validate_plan_for_bundle(&active, &plan)?;
    ensure_tag_matches_destination(&plan, tag.as_deref())?;
    validate::preflight_required_checks(&active, &plan.require_checks, skip_checks)?;
    let order = validate::ordered_step_ids(&plan.steps)?;
    prepare_plan_publication_targets(&mut active, &plan)?;
    validate::preflight_publications(&active, &plan, None)?;

    let run_path = new_run_path(&active, &plan);
    if let Some(parent) = run_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut run = execute::new_run(&active, &plan, &path);
    write_json(&run_path, &run)?;
    display::warn_if_reviews_merge_without_finishing(&plan);
    execute::execute_run(&mut active, &plan, &order, &mut run, &run_path)?;
    finalize_legacy_run(
        &mut active,
        &plan,
        &mut run,
        &run_path,
        &FinishLandOptions {
            remote,
            no_remote,
            keep_worktrees,
            tag,
            no_tag,
            acknowledge: &[],
            note: None,
            mark: &[],
        },
    )
}

fn finalize_legacy_run(
    active: &mut ActiveBundle,
    plan: &LandPlan,
    run: &mut LandRun,
    path: &Path,
    options: &FinishLandOptions<'_>,
) -> Result<()> {
    finish_successful_land(active, plan, options)?;
    run.finalized = true;
    write_json(path, run)
}

/// What a finished landing still has to do, once every step has succeeded.
struct FinishLandOptions<'a> {
    remote: &'a [String],
    no_remote: bool,
    keep_worktrees: bool,
    tag: Option<String>,
    no_tag: bool,
    /// Landing gates the operator confirms for this invocation, with an
    /// optional note recorded on each acknowledgement.
    acknowledge: &'a [String],
    note: Option<&'a str>,
    /// Operator answers for steps Knit cannot decide, as `STEP=applied|absent`.
    mark: &'a [String],
}

/// Everything that happens after the last step succeeds.
///
/// Shared by `knit land apply` and `knit land resume` on purpose. When resume
/// had its own ending, a resumed terminal landing merged every review and then
/// left the bundle open, unarchived, still pointed at by the workspace and
/// untagged — so the forge said the work had landed and the local ledger said
/// it had not.
fn finish_successful_land(
    active: &mut ActiveBundle,
    plan: &LandPlan,
    options: &FinishLandOptions<'_>,
) -> Result<()> {
    // Only a terminal destination ends the bundle's life. An intermediate one
    // — a staging lane, a preview branch — is a stop on the way, so the
    // bundle, its worktrees, and its ledger stay live for the next landing.
    if !plan.terminal {
        let synced = sync_landed_bundle(active, options);
        print_intermediate_landing_summary(active, plan);
        return synced;
    }
    if active
        .bundle
        .nodes
        .iter()
        .rev()
        .find(|node| node.node_type == "feature.landed")
        .and_then(|node| node.revert_verification.as_ref())
        .is_some_and(|verification| !verification.verified)
    {
        save_active_bundle(active)?;
        bail!(
            "The revert PRs merged, but at least one is not the exact inverse of the change it reverts (files listed above). The bundle was not archived; fix the base branch by hand, then archive it with `knit bundle archive {}`.",
            active.bundle.id
        );
    }
    let removed_worktrees = if active.bundle.state == Some(crate::model::BundleState::Archived) {
        if options.keep_worktrees {
            0
        } else {
            crate::commands::clean::clean_worktrees_for_bundle(active, false)?
        }
    } else {
        archive_landed_bundle(active, options.keep_worktrees)?
    };
    let synced = sync_landed_bundle(active, options);
    print_landed_summary(&active.bundle.id, removed_worktrees, options.keep_worktrees);
    tag_landed_bundle(
        active,
        options.tag.clone(),
        options.no_tag,
        options.remote,
        options.no_remote,
    );
    synced
}

/// The last sync of a landing whose merges and deployments succeeded. Its
/// failure leaves only the upload to do, which is not a landing to resume.
fn sync_landed_bundle(active: &mut ActiveBundle, options: &FinishLandOptions<'_>) -> Result<()> {
    crate::commands::remote::sync_active_bundle_to_remote_if_enabled(
        active,
        options.remote,
        options.no_remote,
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "The landing succeeded; only the upload of bundle `{}` to the sync remote is pending.\n{error:#}\nNext: `knit sync push --bundles --bundle {0}` finishes the upload.",
            active.bundle.id
        )
    })
}

/// `knit tag` pins each repo's configured base branch, so it can only speak
/// for a landing that went there. Refuse before executing rather than after
/// merging, so the operator can decide without the merge already done.
fn ensure_tag_matches_destination(plan: &LandPlan, tag: Option<&str>) -> Result<()> {
    if plan.terminal || tag.is_none() {
        return Ok(());
    }
    bail!(
        "This plan lands into {}, which is not a terminal destination, and `knit tag` pins each repo's configured base branch. Land the bundle to its terminal destination first, or tag explicitly with `knit tag <name> --bundle {}`.",
        plan_destination_label(plan),
        plan.bundle_id
    );
}

fn plan_destination_label(plan: &LandPlan) -> String {
    match (plan.lane.as_deref(), plan.target_branch.as_deref()) {
        (Some(lane), _) => format!("lane `{lane}`"),
        (None, Some(branch)) => format!("branch `{branch}`"),
        (None, None) => "the recorded review bases".to_string(),
    }
}

fn ensure_requested_selection_matches_plan(
    active: &ActiveBundle,
    requested_target: Option<&str>,
    requested_lane: Option<&str>,
    plan: &LandPlan,
) -> Result<()> {
    if let Some(requested_lane) = requested_lane {
        if plan.lane.as_deref() == Some(requested_lane) {
            return Ok(());
        }
        let planned = plan.lane.as_deref().unwrap_or("no named lane");
        bail!(
            "Land plan uses {planned}, not lane `{requested_lane}`. Regenerate it with `knit land --lane {requested_lane} plan --force`, inspect it, then apply again."
        );
    }
    if let Some(requested_target) = requested_target {
        if plan.target_branch.as_deref() == Some(requested_target) {
            return Ok(());
        }
        // A request names a destination, not a flag. A bare plan whose
        // recorded review bases are all `main` already lands into `main`, so
        // `--target main` asks for exactly the landing it describes; refusing
        // it would strand the operator behind a plan that is already right.
        if plan.lane.is_none()
            && plan_lands_every_repo_into(active, plan, |_, destination| {
                destination == requested_target
            })
        {
            return Ok(());
        }
        let planned = plan.target_branch.as_deref().unwrap_or("recorded PR bases");
        bail!(
            "Land plan targets {planned}, not `{requested_target}`. Regenerate it with `knit land --target {requested_target} plan --force`, inspect it, then apply again."
        )
    }
    // A bare request means the recorded review bases. That is a destination
    // of its own, so a plan for a lane or an explicit target does not match
    // it: applying such a plan bare would land somewhere the operator did not
    // ask for.
    if let Some(planned_lane) = plan.lane.as_deref() {
        bail!(
            "Land plan is for lane `{planned_lane}`, not the recorded review bases. Pass `--lane {planned_lane}` to use it, or regenerate it with `knit land plan --force`."
        );
    }
    if let Some(planned_target) = plan.target_branch.as_deref() {
        // The mirror image: a `--target main` plan whose reviews all already
        // record `main` as their base lands into the recorded review bases.
        if plan_lands_every_repo_into(active, plan, |repo_id, destination| {
            publication_for_repo(&active.bundle, repo_id)
                .is_some_and(|publication| publication.base_branch == destination)
        }) {
            return Ok(());
        }
        bail!(
            "Land plan targets `{planned_target}`, not the recorded review bases. Pass `--target {planned_target}` to use it, or regenerate it with `knit land plan --force`."
        );
    }
    Ok(())
}

/// Whether every merge step in the plan lands its repository somewhere
/// `accepts` agrees with. A step's destination is its own branch, the plan's
/// per-repo projection, the plan's one raw target, or the base its recorded
/// review points at. A plan with no merge step, or one whose destination
/// cannot be resolved, lands nowhere knowable and never matches.
fn plan_lands_every_repo_into(
    active: &ActiveBundle,
    plan: &LandPlan,
    accepts: impl Fn(&str, &str) -> bool,
) -> bool {
    let mut saw_merge = false;
    for step in plan.steps.iter().filter(|step| plan::is_merge_step(step)) {
        let Some(repo_id) = step.repo_id.as_deref() else {
            return false;
        };
        let destination = step
            .target_branch
            .as_deref()
            .or_else(|| plan.target_branches.get(repo_id).map(String::as_str))
            .or(plan.target_branch.as_deref())
            .or_else(|| {
                publication_for_repo(&active.bundle, repo_id)
                    .map(|publication| publication.base_branch.as_str())
            });
        let Some(destination) = destination else {
            return false;
        };
        if !accepts(repo_id, destination) {
            return false;
        }
        saw_merge = true;
    }
    saw_merge
}

/// Apply the plan's native target contract to the recorded review objects
/// before target-specific readiness checks and merge execution. Only review
/// merges are retargeted: a branch merge reaches its destination without
/// touching the review, which stays open against the terminal one. Each
/// successful retarget is recorded immediately so a partially interrupted
/// provider operation remains resumable and the bundle never lies about the
/// remote PR base.
fn prepare_plan_publication_targets(active: &mut ActiveBundle, plan: &LandPlan) -> Result<()> {
    if plan.target_branch.is_none() && plan.target_branches.is_empty() {
        return Ok(());
    }
    let mut seen = std::collections::BTreeSet::new();
    for step in &plan.steps {
        if step.step_type != LandStepKind::MergePr {
            continue;
        }
        let repo_id = required_repo_id(step)?;
        if !seen.insert(repo_id.to_string()) {
            continue;
        }
        let (_, repo, cwd) = repo_context(active, repo_id)?;
        let forge = providers::for_repo(&repo)?;
        let mut target = crate::contribution::target(
            &cwd,
            &repo,
            forge.as_ref(),
            &publication_for_repo(&active.bundle, repo_id)
                .context("missing review")?
                .base_branch,
            false,
        )?;
        let publication = publication_for_repo(&active.bundle, repo_id)
            .with_context(|| format!("{repo_id}: missing review publication"))?
            .clone();
        let target_branch = plan
            .target_branches
            .get(repo_id)
            .map(String::as_str)
            .or(plan.target_branch.as_deref())
            .with_context(|| {
                format!("landing plan has no resolved target branch for repository `{repo_id}`")
            })?;
        let current = forge.view(&target, &publication.url)?;
        let current_base = current
            .base_ref_name
            .as_deref()
            .unwrap_or(&publication.base_branch);
        if current_base == target_branch {
            continue;
        }
        if state_is_merged(&current) {
            bail!(
                "{repo_id}: PR #{} already merged into `{current_base}` and cannot be landed into `{target_branch}`.",
                current.number
            );
        }
        ensure_open_for_retarget(repo_id, &current)?;
        forge
            .edit_base(&target, &publication.url, target_branch)
            .with_context(|| {
                format!(
                    "{repo_id}: failed to retarget PR #{} from `{current_base}` to `{target_branch}`",
                    current.number
                )
            })?;
        if let Some(identity) = &mut target.contribution {
            identity.base = target_branch.to_owned();
        }
        let refreshed = forge.view(&target, &publication.url)?;
        if refreshed.base_ref_name.as_deref() != Some(target_branch) {
            bail!(
                "{repo_id}: provider did not retarget PR #{} to `{target_branch}`",
                current.number
            );
        }
        providers::upsert_publication(&mut active.bundle, &repo, forge.as_ref(), &refreshed);
        save_active_bundle(active)?;
        println!(
            "{} {} PR #{} {} -> {}",
            out::ok("retargeted"),
            out::repo(repo_id),
            current.number,
            out::branch(current_base),
            out::branch(target_branch)
        );
    }
    Ok(())
}

/// Decide whether a just-landed bundle gets a known-good tag. An explicit
/// `--tag [name]` always tags (empty name defaults to the bundle slug); the
/// `auto-tag` config default tags unless `--no-tag` overrides. Tagging is
/// best-effort: the land already merged and archived, so a tag failure warns
/// and points at a retry rather than failing the whole command. When nothing
/// is tagged, the usual "you could tag" advice is printed instead.
fn tag_landed_bundle(
    active: &mut ActiveBundle,
    tag: Option<String>,
    no_tag: bool,
    remote: &[String],
    no_remote: bool,
) {
    let alternate_target = active.bundle.repos.iter().any(|repo| {
        publication_for_repo(&active.bundle, &repo.id)
            .is_some_and(|publication| publication.base_branch != repo.base_branch)
    });
    let auto_tag = !no_tag
        && crate::store::load_effective_config(&active.root)
            .map(|config| config.auto_tag_enabled())
            .unwrap_or(false);
    if alternate_target && tag.is_none() {
        if auto_tag {
            crate::human!(
                "{} skipped automatic tag because this landing targeted an alternate review branch; `knit tag` pins configured project bases.",
                out::warn("warning:")
            );
        }
        return;
    }
    if alternate_target && tag.is_some() {
        crate::human!(
            "{} explicit --tag records the configured project bases, not the alternate review target.",
            out::warn("warning:")
        );
    }
    let name = match tag {
        Some(name) if !name.is_empty() => name,
        Some(_) => active.bundle.id.clone(),
        None if auto_tag => active.bundle.id.clone(),
        None => {
            advice::print(
                &active.root,
                format!(
                    "after verifying the configured project bases, mark them known-good with `knit tag <name> --bundle {}`.",
                    active.bundle.id
                ),
            );
            return;
        }
    };

    if let Err(error) = crate::commands::tag::create_tag_on_active(
        active,
        &name,
        &[],
        None,
        false,
        false,
        remote,
        no_remote,
    ) {
        crate::human!(
            "{} land succeeded but tagging failed: {error:#}",
            out::warn("warning:")
        );
        advice::print(
            &active.root,
            format!(
                "retry the tag with `knit tag {name} --bundle {}`.",
                active.bundle.id
            ),
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn resume_land_run(
    run_path: Option<&Path>,
    remote: &[String],
    no_remote: bool,
    skip_checks: bool,
    keep_worktrees: bool,
    tag: Option<String>,
    no_tag: bool,
    acknowledge: &[String],
    note: Option<&str>,
    mark: &[String],
    json_output: bool,
) -> Result<()> {
    if json_output {
        crate::output::route_human_lines_to_stderr();
    }
    let mut active = load_active_bundle_for_update()?;
    let path = resolve_land_run_path(&active, run_path)?
        .with_context(|| "No land run found. Run `knit land apply` first.")?;
    let raw: serde_json::Value = read_json(&path)?;
    if raw["schemaVersion"] == "0.2" {
        let plan_path = v2::immutable_plan_path(&active.root, &raw)?;
        // An answer recorded after recovery started continues that recovery.
        let recovering = !mark.is_empty() && raw["recoveryStartedAt"].is_string();
        return v2::local_apply(
            &mut active,
            v2::LocalApply {
                plan_path: &plan_path,
                run_path: Some(&path),
                recovering,
                options: Some(&FinishLandOptions {
                    remote,
                    no_remote,
                    keep_worktrees,
                    tag,
                    no_tag,
                    acknowledge,
                    note,
                    mark,
                }),
                expected_plan_hash: None,
                flags: v2::RunFlags {
                    json_output,
                    skip_checks,
                    no_cache: false,
                },
            },
        );
    }
    if !acknowledge.is_empty() || note.is_some() || json_output || !mark.is_empty() {
        bail!("gate acknowledgements, --mark and JSON resume require a schema 0.2 run");
    }
    ensure_no_executor04_semantics_on_legacy(&raw)?;
    let mut run: LandRun = read_json(&path)?;
    if run.status == LandStatus::Succeeded && run.finalized {
        println!(
            "{} {} is already succeeded.",
            out::heading("Land run"),
            out::node(&run.id)
        );
        return Ok(());
    }
    if let Some(rolled_back_at) = &run.rolled_back_at {
        bail!(
            "Land run {} was rolled back at {rolled_back_at}; its merged PRs have revert PRs. Run `knit land apply` to start a new landing instead.",
            run.id
        );
    }
    let plan_path = resolve_stored_path(&active.root, &run.plan_path);
    ensure_no_executor04_semantics_on_legacy(&read_json::<serde_json::Value>(&plan_path)?)?;
    let plan: LandPlan = read_json(&plan_path)?;
    ensure_run_matches_plan(&run, &plan)?;
    if run.status == LandStatus::Succeeded {
        return finalize_legacy_run(
            &mut active,
            &plan,
            &mut run,
            &path,
            &FinishLandOptions {
                remote,
                no_remote,
                keep_worktrees,
                tag,
                no_tag,
                acknowledge: &[],
                note: None,
                mark: &[],
            },
        );
    }
    validate::validate_plan_for_bundle(&active, &plan)?;
    validate::preflight_required_checks(&active, &plan.require_checks, skip_checks)?;
    let order = validate::ordered_step_ids(&plan.steps)?;
    validate::preflight_publications(&active, &plan, Some(&run))?;
    ensure_tag_matches_destination(&plan, tag.as_deref())?;
    run.status = LandStatus::Running;
    run.updated_at = now_iso();
    write_json(&path, &run)?;
    execute::execute_run(&mut active, &plan, &order, &mut run, &path)?;
    finalize_legacy_run(
        &mut active,
        &plan,
        &mut run,
        &path,
        &FinishLandOptions {
            remote,
            no_remote,
            keep_worktrees,
            tag,
            no_tag,
            acknowledge: &[],
            note: None,
            mark: &[],
        },
    )
}

/// A run records the steps of the plan it was started from. If that plan file
/// was regenerated since (`knit land plan --force` after committing more work,
/// which the stale-pin check tells the operator to do), its steps no longer
/// describe the run: continuing would execute steps the run never recorded, or
/// wait on steps that no longer exist. Refuse instead of panicking on the
/// mismatch, and name what differs.
fn ensure_run_matches_plan(run: &LandRun, plan: &LandPlan) -> Result<()> {
    let run_ids: BTreeSet<&str> = run.steps.iter().map(|step| step.id.as_str()).collect();
    let plan_ids: BTreeSet<&str> = plan.steps.iter().map(|step| step.id.as_str()).collect();
    if run_ids == plan_ids {
        if let Some(expected) = &run.plan_hash {
            if *expected != v2::canonical_hash(&serde_json::to_value(plan)?) {
                bail!("This run was recorded against a different plan: complete plan content changed. Start a new landing with `knit land apply`.");
            }
        }

        return Ok(());
    }
    let added = plan_ids.difference(&run_ids).copied().collect::<Vec<_>>();
    let removed = run_ids.difference(&plan_ids).copied().collect::<Vec<_>>();
    let mut detail = Vec::new();
    if !added.is_empty() {
        detail.push(format!(
            "the plan now has {} {}, which the run never recorded",
            if added.len() == 1 { "step" } else { "steps" },
            added.join(", ")
        ));
    }
    if !removed.is_empty() {
        detail.push(format!(
            "the run recorded {} {}, which the plan no longer has",
            if removed.len() == 1 { "step" } else { "steps" },
            removed.join(", ")
        ));
    }
    bail!(
        "This run was recorded against a different plan: {}. The plan was regenerated after the run started, so the run cannot continue. Start a new landing with `knit land apply`; steps whose reviews already merged are recognised as already landed.",
        detail.join("; ")
    );
}

/// Legacy schema 0.1 execution deserializes into the typed plan and discards
/// unknown fields, so executor-0.4 semantics would silently not apply. The
/// executors refuse such plans before doing anything with them.
fn ensure_no_executor04_semantics_on_legacy(raw: &serde_json::Value) -> Result<()> {
    if raw["schemaVersion"] == "0.2" {
        return Ok(());
    }
    for key in ["execution", "preflight", "integrationSources"] {
        if raw.get(key).is_some() {
            bail!("landing plan field {key} requires a schema 0.2 plan with requiredExecutorVersion 0.4; this plan would silently discard it");
        }
    }
    if matches!(
        raw["requiredExecutorVersion"].as_str(),
        Some("0.4" | "0.5" | "0.6")
    ) {
        bail!("requiredExecutorVersion 0.4 or later requires a schema 0.2 plan");
    }
    if raw["steps"]
        .as_array()
        .is_some_and(|steps| steps.iter().any(|s| s["checkout"].get("mode").is_some()))
    {
        bail!("checkout.mode requires a schema 0.2 landing plan");
    }
    Ok(())
}

pub fn show_land_status(run_path: Option<&Path>) -> Result<()> {
    let active = load_active_bundle()?;
    if let Some(path) = resolve_land_run_path(&active, run_path)? {
        let raw: serde_json::Value = read_json(&path)?;
        if raw["schemaVersion"] == "0.2" {
            print_v2_reused_steps(&raw);
            println!("{}", serde_json::to_string_pretty(&raw)?);
            return Ok(());
        }
        let run: LandRun = read_json(&path)?;
        display::print_run_status(&active, &run, &path);
        return Ok(());
    }

    let plan_path = default_plan_path(&active);
    if !plan_path.exists() {
        bail!("No land run or default land plan found. Run `knit land plan` first.");
    }
    let raw: serde_json::Value = read_json(&plan_path)?;
    if raw["schemaVersion"] == "0.2" {
        return v2::display_plan(&active, &raw, &plan_path);
    }
    let plan: LandPlan = read_json(&plan_path)?;
    validate::validate_plan_for_bundle(&active, &plan)?;
    println!(
        "{} {}",
        out::heading("Land plan:"),
        out::path(plan_path.display())
    );
    display::print_plan_landing_targets(&active, &plan);
    for step in &plan.steps {
        display::print_planned_step(&active, step);
    }
    Ok(())
}

/// The saved plan landed the reviews that revert PRs now undo. It is
/// replaced rather than reported stale: the reverts are the only thing left
/// to land for this destination.
fn plan_superseded_by_revert(active: &ActiveBundle, path: &Path) -> Result<bool> {
    if !path.exists() || !plan::lands_revert(&active.bundle) {
        return Ok(false);
    }
    let raw: serde_json::Value = read_json(path)?;
    Ok(raw["schemaVersion"] == "0.2"
        && v2::bundle_fingerprint_is_stale(&raw, &serde_json::to_value(&active.bundle)?))
}

pub(crate) fn print_v2_reused_steps(run: &serde_json::Value) {
    if let Some(steps) = run["steps"].as_array() {
        for step in steps {
            if let (Some(id), Some(source)) = (
                step["id"].as_str(),
                step["output"]["reused"]["runId"].as_str(),
            ) {
                println!("{id}: reused from run {source}");
            }
        }
    }
}

fn archive_landed_bundle(active: &mut ActiveBundle, keep_worktrees: bool) -> Result<usize> {
    let summary = crate::commands::bundle::archive_active_bundle(
        active,
        Some("landed".to_string()),
        keep_worktrees,
        false,
    )?;
    save_active_bundle(active)?;
    crate::commands::bundle::clear_workspace_active_if_matches(&active.root, &active.bundle.id)?;
    Ok(summary.removed_worktrees)
}

/// Report a landing that did not finish the bundle: what moved, what is still
/// open, and where the bundle goes next.
fn print_intermediate_landing_summary(active: &ActiveBundle, plan: &LandPlan) {
    println!(
        "landed {} into {}; bundle stays open with its worktrees intact",
        out::node(&active.bundle.id),
        plan_destination_label(plan)
    );
    if crate::store::load_effective_config(&active.root)
        .map(|config| config.auto_tag_enabled())
        .unwrap_or(false)
    {
        println!(
            "{} skipped automatic tag because this landing did not reach the configured project bases; `knit tag` pins those.",
            out::warn("warning:")
        );
    }
    advice::print(
        &active.root,
        format!(
            "this destination is not terminal, so the bundle was not archived. Land it to its terminal destination when the work is done, or declare this one terminal in the project's landing config. Archive it by hand with `knit bundle archive {}` if it will go no further.",
            active.bundle.id
        ),
    );
}

fn print_landed_summary(bundle_id: &str, removed_worktrees: usize, keep_worktrees: bool) {
    if keep_worktrees {
        println!(
            "landed {}; kept generated worktrees (--keep-worktrees)",
            out::node(bundle_id)
        );
    } else {
        println!(
            "landed {}; removed {} worktree(s) (keep with --keep-worktrees)",
            out::node(bundle_id),
            removed_worktrees
        );
    }
}

pub fn update_land_branches(
    selectors: &[String],
    all: bool,
    push: bool,
    set_upstream: bool,
    continue_merge: bool,
) -> Result<()> {
    update::run_branch_update(selectors, all, push, set_upstream, continue_merge)
}

// ---------------------------------------------------------------------------
// Shared helpers used across the land submodules.
// ---------------------------------------------------------------------------

/// The check names landing requires for this bundle: the plan file's
/// `requireChecks` when a plan exists, else the project landing template's.
pub(super) fn required_check_names(active: &ActiveBundle) -> Vec<String> {
    if let Ok(path) = resolve_land_plan_path(active, None) {
        if path.exists() {
            if let Ok(plan) = read_json::<LandPlan>(&path) {
                return plan.require_checks;
            }
        }
    }
    crate::store::load_config(&active.root)
        .ok()
        .and_then(|config| active.bundle.project_id.clone().or(config.active_project))
        .and_then(|project_id| {
            read_json::<crate::model::KnitProject>(&crate::store::project_path(
                &active.root,
                &project_id,
            ))
            .ok()
        })
        .and_then(|project| project.landing)
        .map(|landing| landing.require_checks)
        .unwrap_or_default()
}

fn repo_context(active: &ActiveBundle, repo_id: &str) -> Result<(usize, RepoEntry, PathBuf)> {
    let (index, repo) = active
        .bundle
        .repos
        .iter()
        .enumerate()
        .find(|(_, repo)| repo.id == repo_id)
        .with_context(|| format!("{repo_id}: repo is not tracked in this bundle"))?;
    let Some(cwd) = checkout_dir(active, repo) else {
        bail!("{repo_id}: no active checkout is recorded.");
    };
    ensure_expected_branch(repo, &cwd)?;
    Ok((index, repo.clone(), cwd))
}

fn run_step<'a>(run: &'a LandRun, id: &str) -> Option<&'a LandRunStep> {
    run.steps.iter().find(|step| step.id == id)
}

fn required_repo_id(step: &LandStep) -> Result<&str> {
    step.repo_id
        .as_deref()
        .filter(|repo_id| !repo_id.trim().is_empty())
        .with_context(|| format!("step `{}` must provide repoId", step.id))
}

fn ensure_provider(provider: &str) -> Result<()> {
    if providers::by_id(provider).is_none() {
        bail!(
            "unsupported land provider `{provider}`. Supported: github, gitlab, forgejo, bitbucket."
        );
    }
    Ok(())
}

/// Build a forge target for artifact landing, scoping to the repo's full name
/// when the remote is recognized so the CLI can target it without a checkout.
fn artifact_target(cwd: &Path, forge: &dyn Forge, repo: &RepoEntry) -> Result<PrTarget> {
    if crate::contribution::configured(repo) {
        return crate::contribution::target(cwd, repo, forge, &repo.base_branch, true);
    }
    match repo
        .remote
        .as_deref()
        .and_then(|remote| forge.repo_full_name(remote))
    {
        Some(full_name) => Ok(PrTarget::explicit(cwd, full_name)),
        None => Ok(PrTarget::checkout(cwd)),
    }
}

/// Best-effort provider label for a bundle, used on informational ledger nodes.
fn bundle_primary_provider(active: &ActiveBundle) -> String {
    active
        .bundle
        .repos
        .iter()
        .find_map(|repo| {
            providers::for_repo(repo)
                .ok()
                .map(|forge| forge.id().to_string())
        })
        .unwrap_or_else(|| DEFAULT_LAND_PROVIDER.to_string())
}

fn ensure_open_and_ready(repo_id: &str, pr: &PullRequest) -> Result<()> {
    if pr.is_draft.unwrap_or(false) {
        bail!("{repo_id}: PR #{} is a draft.", pr.number);
    }
    match pr.state.as_deref().unwrap_or("UNKNOWN") {
        "OPEN" => {
            if pr.is_conflicting() {
                bail!(
                    "{repo_id}: PR #{} has merge conflicts with its base branch. Run `knit land update` to merge the base in and resolve them, then land again.",
                    pr.number
                );
            }
            Ok(())
        }
        state => bail!("{repo_id}: PR #{} is {state}, expected OPEN.", pr.number),
    }
}

fn ensure_open_for_retarget(repo_id: &str, pr: &PullRequest) -> Result<()> {
    if pr.is_draft.unwrap_or(false) {
        bail!("{repo_id}: PR #{} is a draft.", pr.number);
    }
    match pr.state.as_deref().unwrap_or("UNKNOWN") {
        "OPEN" => Ok(()),
        state => bail!("{repo_id}: PR #{} is {state}, expected OPEN.", pr.number),
    }
}

fn state_is_merged(pr: &PullRequest) -> bool {
    pr.state.as_deref() == Some("MERGED")
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn default_plan_path(active: &ActiveBundle) -> PathBuf {
    active
        .root
        .join(".knit/land-plans")
        .join(format!("{}.land.json", active.bundle.id))
}

fn new_run_path(active: &ActiveBundle, plan: &LandPlan) -> PathBuf {
    active
        .root
        .join(".knit/land-runs")
        .join(format!("{}-{}.run.json", plan.id, safe_timestamp()))
}

fn resolve_land_plan_path(active: &ActiveBundle, path: Option<&Path>) -> Result<PathBuf> {
    Ok(path
        .map(resolve_user_path)
        .unwrap_or_else(|| default_plan_path(active)))
}

fn resolve_land_run_path(active: &ActiveBundle, path: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(path) = path {
        return Ok(Some(resolve_user_path(path)));
    }
    latest_run_path(active)
}

pub(crate) fn latest_run_path(active: &ActiveBundle) -> Result<Option<PathBuf>> {
    let dir = active.root.join(".knit/land-runs");
    if !dir.exists() {
        return Ok(None);
    }
    let mut paths = fs::read_dir(&dir)
        .with_context(|| format!("failed to read {}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect::<Vec<_>>();
    paths.sort_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
    for path in paths.into_iter().rev() {
        let run: serde_json::Value = match read_json(&path) {
            Ok(run) => run,
            Err(error) => {
                eprintln!(
                    "{} skipped {}: it is not a readable landing run ({error:#}).",
                    out::warn("Warning:"),
                    path.display()
                );
                continue;
            }
        };
        if run["bundleId"] == active.bundle.id {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn resolve_user_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn resolve_stored_path(root: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

fn resolve_subdir(base: &Path, subdir: &str) -> PathBuf {
    let path = PathBuf::from(subdir);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn display_path_for_storage(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

fn safe_timestamp() -> String {
    now_iso()
        .trim_end_matches('Z')
        .replace('T', "-")
        .replace([':', '.'], "")
}

/// Run `work` over `jobs`, at most `limit` at a time, and return the results
/// in job order. `label` names a job in its retry notes.
pub(crate) fn in_order<T: Sync, R: Send>(
    jobs: &[T],
    limit: usize,
    label: impl Fn(&T) -> String,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    crate::parallel::fan_out(jobs, limit, label, |job| Ok(work(job)), |_, _| {})
        .into_iter()
        // A job only fails by panicking; keep that a panic here.
        .map(|result| result.unwrap_or_else(|error| panic!("{error:#}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::execute::{ensure_needs_succeeded, step_waves};
    use super::plan::default_deployment_needs;
    use super::validate::ordered_step_ids;
    use super::*;
    use crate::model::SCHEMA_VERSION;
    use std::collections::BTreeMap;

    fn step(id: &str, needs: &[&str]) -> LandStep {
        LandStep {
            id: id.to_string(),
            step_type: LandStepKind::Run,
            needs: needs.iter().map(|need| need.to_string()).collect(),
            repo_id: None,
            target_branch: None,
            method: None,
            wait_for_checks: None,
            required_checks_only: None,
            delete_branch: None,
            required_only: None,
            timeout_seconds: None,
            interval_seconds: None,
            cwd: Some(".".to_string()),
            command: vec!["true".to_string()],
            env: BTreeMap::new(),
            deployment_mode: None,
            checkout: None,
        }
    }

    #[test]
    fn orders_steps_by_dependencies() {
        let steps = vec![
            step("deploy", &["merge-a", "merge-b"]),
            step("merge-a", &[]),
            step("merge-b", &[]),
        ];
        let order = ordered_step_ids(&steps).unwrap();
        assert!(
            order.iter().position(|id| id == "merge-a")
                < order.iter().position(|id| id == "deploy")
        );
        assert!(
            order.iter().position(|id| id == "merge-b")
                < order.iter().position(|id| id == "deploy")
        );
    }

    #[test]
    fn rejects_dependency_cycles() {
        let steps = vec![step("a", &["b"]), step("b", &["a"])];
        assert!(ordered_step_ids(&steps)
            .unwrap_err()
            .to_string()
            .contains("cycle"));
    }

    #[test]
    fn rejects_unknown_merge_methods_at_parse() {
        assert_eq!(
            serde_json::from_str::<crate::model::MergeMethod>("\"squash\"").unwrap(),
            crate::model::MergeMethod::Squash
        );
        assert!(
            serde_json::from_str::<crate::model::MergeMethod>("\"octopus\"")
                .unwrap_err()
                .to_string()
                .contains("expected one of")
        );
    }

    #[test]
    fn resume_dependencies_must_have_succeeded() {
        let run = LandRun {
            plan_hash: None,
            finalized: false,
            schema_version: SCHEMA_VERSION.to_string(),
            kind: LAND_RUN_KIND.to_string(),
            id: "run".to_string(),
            plan_id: "plan".to_string(),
            bundle_id: "bundle".to_string(),
            provider: "github".to_string(),
            plan_path: "plan.json".to_string(),
            status: LandStatus::Running,
            lane: None,
            lane_absent: Default::default(),
            deployments_skipped: Default::default(),
            changed_repos: Default::default(),
            bundle_heads: Default::default(),
            created_at: now_iso(),
            updated_at: now_iso(),
            rolled_back_at: None,
            steps: vec![LandRunStep {
                id: "a".to_string(),
                step_type: LandStepKind::Run,
                status: LandStatus::Failed,
                repo_id: None,
                target_branch: None,
                publication_url: None,
                started_at: None,
                finished_at: None,
                detail: None,
                stdout: None,
                stderr: None,
                exit_code: None,
            }],
        };
        assert!(ensure_needs_succeeded(&run, &step("b", &["a"]))
            .unwrap_err()
            .to_string()
            .contains("waiting"));
    }

    #[test]
    fn latest_run_path_ignores_other_bundles() {
        let root = std::env::temp_dir().join(format!(
            "knit-land-run-test-{}-{}",
            std::process::id(),
            safe_timestamp()
        ));
        let run_dir = root.join(".knit/land-runs");
        std::fs::create_dir_all(&run_dir).unwrap();
        let active = ActiveBundle::unlocked(
            root.clone(),
            root.join(".knit/bundles/target.bundle.json"),
            crate::model::ChangeGroup::new("target".to_string(), "target".to_string(), now_iso()),
        );
        write_test_run(&run_dir.join("001.run.json"), "other");
        write_test_run(&run_dir.join("002.run.json"), "target");
        write_test_run(&run_dir.join("003.run.json"), "other");
        std::fs::write(run_dir.join("004.run.json"), "{ not json").unwrap();

        let path = latest_run_path(&active).unwrap().unwrap();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("002.run.json")
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn step_waves_groups_independent_steps() {
        let steps = vec![
            step("merge-a", &[]),
            step("merge-b", &[]),
            step("deploy", &["merge-a", "merge-b"]),
        ];
        let order = ordered_step_ids(&steps).unwrap();
        let waves = step_waves(&steps, &order).unwrap();
        assert_eq!(waves.len(), 2);
        assert_eq!(waves[0].len(), 2);
        assert!(waves[0].contains(&"merge-a".to_string()));
        assert!(waves[0].contains(&"merge-b".to_string()));
        assert_eq!(waves[1], vec!["deploy".to_string()]);
    }

    #[test]
    fn step_waves_respects_sequential_chain() {
        let steps = vec![
            step("merge-a", &[]),
            step("merge-b", &["merge-a"]),
            step("merge-c", &["merge-b"]),
        ];
        let order = ordered_step_ids(&steps).unwrap();
        let waves = step_waves(&steps, &order).unwrap();
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0], vec!["merge-a".to_string()]);
        assert_eq!(waves[1], vec!["merge-b".to_string()]);
        assert_eq!(waves[2], vec!["merge-c".to_string()]);
    }

    #[test]
    fn step_waves_mixed_parallel_and_sequential() {
        let steps = vec![
            step("merge-a", &[]),
            step("merge-b", &["merge-a"]),
            step("merge-c", &[]),
            step("deploy", &["merge-b", "merge-c"]),
        ];
        let order = ordered_step_ids(&steps).unwrap();
        let waves = step_waves(&steps, &order).unwrap();
        assert_eq!(waves.len(), 3);
        assert!(waves[0].contains(&"merge-a".to_string()));
        assert!(waves[0].contains(&"merge-c".to_string()));
        assert_eq!(waves[1], vec!["merge-b".to_string()]);
        assert_eq!(waves[2], vec!["deploy".to_string()]);
    }

    #[test]
    fn default_deployment_needs_uses_repo_merge_step() {
        let mut merge_ids = BTreeMap::new();
        merge_ids.insert("backend".to_string(), "merge-backend".to_string());
        let all_merge = vec!["merge-backend".to_string(), "merge-frontend".to_string()];
        let needs = default_deployment_needs(Some("backend"), &merge_ids, &all_merge);
        assert_eq!(needs, vec!["merge-backend".to_string()]);
    }

    #[test]
    fn default_deployment_needs_falls_back_to_all_merges() {
        let merge_ids = BTreeMap::new();
        let all_merge = vec!["merge-a".to_string(), "merge-b".to_string()];
        let needs = default_deployment_needs(None, &merge_ids, &all_merge);
        assert_eq!(needs, vec!["merge-a".to_string(), "merge-b".to_string()]);
    }

    #[test]
    fn step_waves_merge_depends_on_deploy() {
        let steps = vec![
            step("merge-a", &[]),
            step("deploy-a", &["merge-a"]),
            step("merge-b", &["deploy-a"]),
        ];
        let order = ordered_step_ids(&steps).unwrap();
        let waves = step_waves(&steps, &order).unwrap();
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0], vec!["merge-a".to_string()]);
        assert_eq!(waves[1], vec!["deploy-a".to_string()]);
        assert_eq!(waves[2], vec!["merge-b".to_string()]);
    }

    fn write_test_run(path: &Path, bundle_id: &str) {
        let run = LandRun {
            plan_hash: None,
            finalized: false,
            schema_version: SCHEMA_VERSION.to_string(),
            kind: LAND_RUN_KIND.to_string(),
            id: format!("run-{bundle_id}"),
            plan_id: "plan".to_string(),
            bundle_id: bundle_id.to_string(),
            provider: "github".to_string(),
            plan_path: "plan.json".to_string(),
            status: LandStatus::Succeeded,
            lane: None,
            lane_absent: Default::default(),
            deployments_skipped: Default::default(),
            changed_repos: Default::default(),
            bundle_heads: Default::default(),
            created_at: now_iso(),
            updated_at: now_iso(),
            rolled_back_at: None,
            steps: Vec::new(),
        };
        let text = serde_json::to_string_pretty(&run).unwrap();
        std::fs::write(path, format!("{text}\n")).unwrap();
    }
}
