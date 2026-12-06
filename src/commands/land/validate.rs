//! Validates a land plan against the resolved bundle and preflights its PRs
//! (open, ready, and checks not already failing) before any merge is attempted.

use super::{
    ensure_open_and_ready, ensure_provider, repo_context, required_repo_id, resolve_stored_path,
    resolve_subdir, run_step, state_is_merged, LandPlan, LandRun, LandStatus, LandStep,
    LandStepKind, LAND_PLAN_KIND,
};
use crate::model::{DeployMode, SCHEMA_VERSION};
use crate::output as out;
use crate::providers::{self, publication_for_repo, CheckRun};
use crate::store::ActiveBundle;
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;

pub(super) fn validate_plan_for_bundle(active: &ActiveBundle, plan: &LandPlan) -> Result<()> {
    if plan
        .steps
        .iter()
        .any(|s| s.checkout.as_ref().is_some_and(|c| c.mode.is_some()))
    {
        bail!("checkout.mode requires a schema 0.2 landing plan");
    }
    if plan.schema_version != SCHEMA_VERSION {
        bail!(
            "Land plan schemaVersion must be `{SCHEMA_VERSION}`, found `{}`.",
            plan.schema_version
        );
    }
    if plan.kind != LAND_PLAN_KIND {
        bail!(
            "Land plan kind must be `{LAND_PLAN_KIND}`, found `{}`.",
            plan.kind
        );
    }
    if plan.bundle_id != active.bundle.id {
        bail!(
            "Land plan belongs to bundle {}, but resolved bundle is {}.",
            plan.bundle_id,
            active.bundle.id
        );
    }
    ensure_provider(&plan.provider)?;
    ensure_plan_matches_bundle_state(active, plan)?;
    ordered_step_ids(&plan.steps)?;
    if plan.terminal {
        let covered: BTreeSet<_> = plan
            .steps
            .iter()
            .filter(|s| s.step_type == LandStepKind::MergePr)
            .filter_map(|s| s.repo_id.as_ref())
            .collect();
        let already_merged = super::v2::merged_review_repos(&active.bundle);
        for id in crate::commands::publish::publish_scope_repo_ids(&active.bundle) {
            if !covered.contains(&id) && !already_merged.contains(&id) {
                bail!("Terminal land plan omits changed repository `{id}`; it would strand work when archiving.");
            }
        }
    }
    if plan.target_branch.is_some() && plan.lane.is_some() {
        bail!("land plan cannot contain both targetBranch and lane");
    }
    if plan.lane.is_none() && !plan.target_branches.is_empty() {
        bail!("land plan targetBranches require a named lane");
    }
    if let Some(lane) = &plan.lane {
        if lane.trim().is_empty() {
            bail!("land plan lane must not be empty");
        }
        let merge_repos = plan
            .steps
            .iter()
            .filter(|step| super::plan::is_merge_step(step))
            .filter_map(|step| step.repo_id.as_ref())
            .collect::<BTreeSet<_>>();
        for (repo_id, branch) in &plan.target_branches {
            if branch.trim().is_empty() {
                bail!("land plan targetBranches.{repo_id} must not be empty");
            }
            if !merge_repos.contains(repo_id) {
                bail!("land plan targetBranches names non-merge repository `{repo_id}`");
            }
        }
        for repo_id in merge_repos {
            if !plan.target_branches.contains_key(repo_id) {
                bail!("land plan lane `{lane}` has no targetBranches entry for `{repo_id}`");
            }
        }
    }

    for step in &plan.steps {
        if step.timeout_seconds == Some(0) {
            bail!(
                "land step `{}` timeoutSeconds must be greater than zero",
                step.id
            );
        }
        match step.step_type {
            LandStepKind::MergePr => {
                required_repo_id(step)?;
            }
            LandStepKind::MergeBranch => {
                let repo_id = required_repo_id(step)?;
                let Some(destination) = step
                    .target_branch
                    .as_deref()
                    .map(str::trim)
                    .filter(|branch| !branch.is_empty())
                else {
                    bail!("merge_branch step `{}` must provide targetBranch", step.id);
                };
                // Re-checked here, not just at plan time: a review can be
                // retargeted onto this branch after the plan was written.
                super::plan::ensure_branch_merge_spares_review(
                    active,
                    plan.lane.as_deref(),
                    repo_id,
                    destination,
                    &plan.lane_absent,
                )?;
            }
            LandStepKind::WaitChecks => {
                required_repo_id(step)?;
            }
            LandStepKind::Manual => bail!("manual steps require schemaVersion 0.2"),
            LandStepKind::AwaitUpdate => bail!("await_update steps require schemaVersion 0.2"),
            LandStepKind::Run => {
                if step.command.is_empty() {
                    bail!("run step `{}` must provide command", step.id);
                }
                let cwd = step
                    .cwd
                    .as_deref()
                    .map(|cwd| resolve_stored_path(&active.root, cwd))
                    .unwrap_or_else(|| active.root.clone());
                if !cwd.exists() {
                    bail!(
                        "run step `{}` cwd does not exist: {}",
                        step.id,
                        cwd.display()
                    );
                }
            }
            LandStepKind::Deploy => {
                required_repo_id(step)?;
                let mode = step.deployment_mode.unwrap_or(if step.command.is_empty() {
                    DeployMode::Push
                } else {
                    DeployMode::Command
                });
                if mode == DeployMode::Command && step.command.is_empty() {
                    bail!("deploy step `{}` must provide command", step.id);
                }
                if mode == DeployMode::Push && !step.command.is_empty() {
                    bail!(
                        "deploy step `{}` uses push mode and must not provide command",
                        step.id
                    );
                }
                if let Some(checkout) = &step.checkout {
                    if checkout.branch.trim().is_empty() {
                        bail!(
                            "deploy step `{}` checkout branch must not be empty",
                            step.id
                        );
                    }
                } else if let Some(cwd) = &step.cwd {
                    let (_, _, checkout) = repo_context(active, required_repo_id(step)?)?;
                    let cwd = resolve_subdir(&checkout, cwd);
                    if !cwd.exists() {
                        bail!(
                            "deploy step `{}` cwd does not exist: {}",
                            step.id,
                            cwd.display()
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) fn preflight_publications(
    active: &ActiveBundle,
    plan: &LandPlan,
    run: Option<&LandRun>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for step in &plan.steps {
        if !matches!(
            step.step_type,
            LandStepKind::MergePr | LandStepKind::WaitChecks
        ) {
            continue;
        }
        if run
            .and_then(|run| run_step(run, &step.id))
            .is_some_and(|run_step| run_step.status == LandStatus::Succeeded)
        {
            continue;
        }
        let repo_id = required_repo_id(step)?;
        if !seen.insert(repo_id.to_string()) {
            continue;
        }
        let (_, repo, cwd) = repo_context(active, repo_id)?;
        let forge = providers::for_repo(&repo)?;
        let target = crate::contribution::target(
            &cwd,
            &repo,
            forge.as_ref(),
            &publication_for_repo(&active.bundle, repo_id)
                .context("missing review")?
                .base_branch,
            false,
        )?;
        let publication = publication_for_repo(&active.bundle, repo_id)
            .with_context(|| format!("{repo_id}: missing review publication"))?;
        let pr = forge.view(&target, &publication.url)?;
        // An already-merged PR is a satisfied step regardless of whether a prior
        // run exists; the executor and the from-artifact path both skip it.
        if state_is_merged(&pr) {
            continue;
        }
        ensure_open_and_ready(repo_id, &pr)?;
        ensure_planned_head(active, plan, repo_id, pr.head_ref_oid.as_deref())?;
        if step.step_type == LandStepKind::WaitChecks || step.wait_for_checks.unwrap_or(true) {
            let runs = forge.check_runs(
                &target,
                &publication.url,
                step.required_checks_only
                    .or(step.required_only)
                    .unwrap_or(true),
            )?;
            ensure_checks_ready(repo_id, &runs)?;
        }
    }
    Ok(())
}

/// Refuses a review whose head is not the commit the plan recorded for it. A
/// plan without a recorded head for the repository is not checked.
pub(super) fn ensure_planned_head(
    active: &ActiveBundle,
    plan: &LandPlan,
    repo_id: &str,
    live: Option<&str>,
) -> Result<()> {
    let (Some(planned), Some(live)) = (plan.bundle_heads.get(repo_id), live) else {
        return Ok(());
    };
    if planned == live {
        return Ok(());
    }
    let bundle = &active.bundle.id;
    let mut regenerate = format!("knit --bundle {bundle} land plan --schema-version 0.1 --force");
    if let Some(lane) = &plan.lane {
        regenerate.push_str(&format!(" --lane {lane}"));
    } else if let Some(target) = &plan.target_branch {
        regenerate.push_str(&format!(" --target {target}"));
    }
    let (_, repo, checkout) = repo_context(active, repo_id)?;
    let branch = repo.feature_branch.as_deref().unwrap_or_default();
    bail!(
        "{repo_id}: the review's head is {live}, but the landing plan was made from {planned}, so Knit did not merge it.\nNext: to land {planned}, push it with `knit --bundle {bundle} push` and apply again. To land {live}, take it into the bundle with `git -C {} pull --ff-only origin {branch}` and `knit --bundle {bundle} sync`, regenerate the plan with `{regenerate}`, inspect it, and apply again.",
        checkout.display()
    )
}

fn ensure_checks_ready(repo_id: &str, runs: &[CheckRun]) -> Result<()> {
    let failed = runs
        .iter()
        .filter(|run| {
            matches!(run.bucket.as_deref(), Some("fail" | "cancel"))
                || matches!(run.state.as_deref(), Some("FAILURE" | "CANCELLED"))
        })
        .map(|run| run.name.as_str())
        .collect::<Vec<_>>();
    if !failed.is_empty() {
        bail!("{repo_id}: required checks failed: {}", failed.join(", "));
    }
    let pending = runs.iter().any(|run| {
        !matches!(run.bucket.as_deref(), Some("pass" | "skipping"))
            && !matches!(run.state.as_deref(), Some("SUCCESS" | "SKIPPED"))
    });
    if pending {
        bail!("{repo_id}: required checks are pending.");
    }
    Ok(())
}

/// A plan describes the bundle as it was when the plan was generated. Once
/// more work is committed, applying that plan lands a description of the past:
/// the new repository never merges, and deployments are scoped to a change set
/// that no longer exists. Both apply and resume run this, so neither can
/// execute a stale plan.
///
/// Plans written before pinning existed carry no pin and stay acceptable —
/// refusing them retroactively would strand in-flight landings on upgrade.
pub(super) fn ensure_plan_matches_bundle_state(
    active: &ActiveBundle,
    plan: &LandPlan,
) -> Result<()> {
    if plan.changed_repos.is_empty() && plan.bundle_heads.is_empty() {
        return Ok(());
    }
    // The pins below compare against the ledger, which only moves when Knit
    // records a commit. A plain `git commit` in a worktree leaves it untouched,
    // so ask the worktrees themselves before trusting the pins.
    let unrecorded = crate::tracking::detect_unrecorded_changes(active)?;
    if !unrecorded.is_empty() {
        bail!(
            "{} have commits in their worktrees that Knit has not recorded, so this plan does not describe them. Run `knit sync` to record them, then regenerate the plan with `knit land plan --force`.",
            unrecorded
                .iter()
                .map(|change| change.repo_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    // Nor do the pins describe a worktree that has not caught up with them.
    crate::tracking::ensure_checkouts_not_behind(active, None)?;
    let changed_now = crate::commands::publish::publish_scope_repo_ids(&active.bundle);
    if changed_now != plan.changed_repos {
        let added = changed_now
            .difference(&plan.changed_repos)
            .cloned()
            .collect::<Vec<_>>();
        let removed = plan
            .changed_repos
            .difference(&changed_now)
            .cloned()
            .collect::<Vec<_>>();
        let mut detail = Vec::new();
        if !added.is_empty() {
            detail.push(format!(
                "{} now has work it did not before",
                added.join(", ")
            ));
        }
        if !removed.is_empty() {
            detail.push(format!(
                "{} no longer has recorded work",
                removed.join(", ")
            ));
        }
        bail!(
            "This land plan was generated for a different set of changed repositories ({}). Regenerate it with `knit land plan --force` and inspect it before applying.",
            detail.join("; ")
        );
    }

    let heads_now = super::plan::bundle_heads(active);
    let moved = plan
        .bundle_heads
        .iter()
        .filter(|(repo_id, planned)| heads_now.get(*repo_id) != Some(*planned))
        .map(|(repo_id, _)| repo_id.as_str())
        .collect::<Vec<_>>();
    if !moved.is_empty() {
        bail!(
            "This land plan was generated at a different head for {}. If you ran `knit land update`, that moved the feature branches on purpose; otherwise new work was committed. Either way, regenerate the plan with `knit land plan --force` and inspect it before applying.",
            moved.join(", ")
        );
    }
    Ok(())
}

pub(super) fn ordered_step_ids(steps: &[LandStep]) -> Result<Vec<String>> {
    if steps.is_empty() {
        bail!("land plan must contain at least one step");
    }
    let mut ids = BTreeSet::new();
    for step in steps {
        if step.id.trim().is_empty() {
            bail!("land step id must not be empty");
        }
        if !ids.insert(step.id.clone()) {
            bail!("duplicate land step id `{}`", step.id);
        }
    }

    let mut emitted = BTreeSet::new();
    let mut order = Vec::new();
    loop {
        let before = order.len();
        for step in steps {
            if emitted.contains(&step.id) {
                continue;
            }
            for need in &step.needs {
                if !ids.contains(need) {
                    bail!("step `{}` needs unknown step `{need}`", step.id);
                }
            }
            if step.needs.iter().all(|need| emitted.contains(need)) {
                emitted.insert(step.id.clone());
                order.push(step.id.clone());
            }
        }
        if order.len() == steps.len() {
            return Ok(order);
        }
        if order.len() == before {
            bail!("land plan contains a dependency cycle");
        }
    }
}

/// State of one required check at the bundle's current heads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RequiredCheckState {
    Green,
    Red,
    Stale,
    Missing,
}

impl RequiredCheckState {
    pub(super) fn label(self) -> &'static str {
        match self {
            RequiredCheckState::Green => "green",
            RequiredCheckState::Red => "red",
            RequiredCheckState::Stale => "stale",
            RequiredCheckState::Missing => "missing",
        }
    }
}

/// Evaluate the named checks required for landing against the latest recorded
/// verdicts: green means a pass recorded at the exact current per-repo heads.
pub(super) fn assess_required_checks(
    active: &ActiveBundle,
    names: &[String],
) -> Vec<(String, RequiredCheckState)> {
    let latest = crate::commands::check::latest_checks(&active.bundle);
    names
        .iter()
        .map(|name| {
            let state = match latest.get(name.as_str()) {
                None => RequiredCheckState::Missing,
                Some(node) if !crate::commands::check::check_passed(node) => {
                    RequiredCheckState::Red
                }
                Some(node) if !crate::commands::check::check_is_fresh(active, node) => {
                    RequiredCheckState::Stale
                }
                Some(_) => RequiredCheckState::Green,
            };
            (name.clone(), state)
        })
        .collect()
}

/// Refuse to execute a landing whose required checks are not green and fresh.
/// `--skip-checks` is the explicit escape hatch.
pub(super) fn preflight_required_checks(
    active: &ActiveBundle,
    names: &[String],
    skip: bool,
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    if skip {
        crate::human!(
            "{}",
            out::warn(format!(
                "Skipping required checks ({}) because --skip-checks was passed.",
                names.join(", ")
            ))
        );
        return Ok(());
    }
    let failing: Vec<String> = assess_required_checks(active, names)
        .into_iter()
        .filter(|(_, state)| *state != RequiredCheckState::Green)
        .map(|(name, state)| format!("{name} ({})", state.label()))
        .collect();
    if !failing.is_empty() {
        bail!(
            "Required checks are not green at the current heads: {}. Refresh them with `knit check run <name>` (or `knit check record <name> --pass`), or pass --skip-checks to land anyway.",
            failing.join(", ")
        );
    }
    Ok(())
}
