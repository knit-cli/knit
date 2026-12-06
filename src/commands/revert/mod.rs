//! `knit revert` — append-only undo. Builds a revert plan from a ledger
//! node ([`plan`]) and executes it ([`apply`]): local revert/cherry-pick
//! commits, or provider PR reverts for landed nodes.

mod apply;
mod fallback;
mod plan;
mod review;
mod verify;
pub(crate) use review::create_review;
pub(crate) use verify::{compensation_landed, verify_landed_revert};

use crate::checkout::{checkout_dir, ensure_expected_branch};
use crate::ids::short_sha;
use crate::model::BundleNode;
use crate::output as out;
use crate::selectors::resolve_log_node;
use crate::store::{
    load_active_bundle, load_active_bundle_for_update, read_json, write_json, ActiveBundle,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) use apply::{create_provider_revert_prs, mainline_args, provider_revert_context};

use apply::{apply_local_revert, apply_provider_revert, plan_uses_provider_revert, preflight_plan};
use plan::build_plan;

const REVERT_PLAN_KIND: &str = "KnitRevertPlan";
/// One operation in a revert plan. Serialized camelCase to match recorded
/// plans (`revert`, `cherryPick`, `prRevert`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum RevertOpKind {
    Revert,
    CherryPick,
    PrRevert,
}

impl RevertOpKind {
    fn as_str(self) -> &'static str {
        match self {
            RevertOpKind::Revert => "revert",
            RevertOpKind::CherryPick => "cherryPick",
            RevertOpKind::PrRevert => "prRevert",
        }
    }
}

impl std::fmt::Display for RevertOpKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.pad(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevertPlan {
    schema_version: String,
    kind: String,
    id: String,
    bundle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    target_ref: String,
    target_node_id: String,
    target_node_type: String,
    target_message: String,
    created_at: String,
    repos: Vec<RepoRevertPlan>,
    /// Ledger id of the provider revert group, fixed before the first review opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group_id: Option<String>,
    /// Revert review URL per repository, recorded as each one opens.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    opened_reviews: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoRevertPlan {
    repo_id: String,
    worktree_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_head_sha: Option<String>,
    operations: Vec<RevertOperation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevertOperation {
    kind: RevertOpKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selector: Option<String>,
}

pub fn revert_target(target: &str, apply: bool, land: bool) -> Result<()> {
    if land && (!apply || target != "landed") {
        let bundle =
            crate::store::explicit_bundle_override().unwrap_or_else(|| "<bundle>".to_string());
        bail!(
            "`--land` merges the revert PRs of a landed bundle, so it needs the `landed` target and `--apply`: run `knit --bundle {bundle} revert landed --apply --land`."
        );
    }
    if !apply {
        return plan_revert(target);
    }
    if !land {
        return apply_revert(target, false).map(|_| ());
    }
    let _clones = fallback::ClonesKept::start();
    let landed = match apply_revert(target, true)? {
        Some(run) => crate::commands::land::resume_land_run(
            Some(&run),
            &[],
            false,
            false,
            false,
            None,
            false,
            &[],
            None,
            &[],
            false,
        ),
        None => crate::commands::land::land_default_destination(),
    };
    landed.map_err(|error| {
        let bundle = load_active_bundle()
            .map(|active| active.bundle.id)
            .unwrap_or_else(|_| "<bundle>".to_string());
        error.context(format!(
            "The revert PRs are open and recorded, but landing them stopped; `knit --bundle {bundle} land status` shows the landing run."
        ))
    })
}

fn plan_revert(target: &str) -> Result<()> {
    let active = load_active_bundle()?;
    let target_node = resolve_log_node(&active.bundle.nodes, target)?;
    if let Some(revert) = recorded_pr_revert(&active, &target_node.id) {
        print_recorded_revert(&active, target_node, revert, false);
        return Ok(());
    }

    let path = plan_path(&active, &target_node.id);
    // A provider revert plan is the record of the reviews it already opened,
    // so it is shown again instead of being replaced.
    if target_node.node_type == "feature.landed" && path.exists() {
        let plan = read_plan(&active, &path, target, &target_node.id)?;
        print_plan(&plan, &path);
        print_apply_hint(&plan);
        return Ok(());
    }

    let plan = build_plan(&active, target)?;
    preflight_plan(&active, &plan)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    write_json(&path, &plan)?;
    print_plan(&plan, &path);
    print_apply_hint(&plan);
    Ok(())
}

/// Returns the unfinished landing run of a revert recorded earlier, if any.
fn apply_revert(target: &str, land: bool) -> Result<Option<PathBuf>> {
    let mut active = load_active_bundle_for_update()?;
    let target_node = resolve_log_node(&active.bundle.nodes, target)?.clone();
    if let Some(revert) = recorded_pr_revert(&active, &target_node.id) {
        print_recorded_revert(&active, &target_node, revert, land);
        return unfinished_landing_since(&active, revert);
    }
    let path = plan_path(&active, &target_node.id);

    // Provider reverts of a landing touch no checkout and every PR is
    // re-verified as merged before anything is created, so a missing plan
    // is written here instead of costing a separate planning run.
    if !path.exists() && target_node.node_type == "feature.landed" {
        let plan = build_plan(&active, target)?;
        preflight_plan(&active, &plan)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        write_json(&path, &plan)?;
        print_plan(&plan, &path);
        println!();
        return apply_provider_revert(&mut active, plan, path, land).map(|_| None);
    }

    if !path.exists() {
        bail!(
            "No revert plan found for {}. Run `knit revert {target}` first, inspect the plan, then run `knit revert {target} --apply`.",
            target_node.id
        );
    }

    let plan = read_plan(&active, &path, target, &target_node.id)?;
    preflight_plan(&active, &plan)?;
    if plan_uses_provider_revert(&plan) {
        return apply_provider_revert(&mut active, plan, path, land).map(|_| None);
    }

    apply_local_revert(&mut active, &plan, path).map(|_| None)
}

fn unfinished_landing_since(active: &ActiveBundle, revert: &BundleNode) -> Result<Option<PathBuf>> {
    let Some(path) = crate::commands::land::latest_run_path(active)? else {
        return Ok(None);
    };
    let run: serde_json::Value = read_json(&path)?;
    let started_after = run["createdAt"]
        .as_str()
        .is_some_and(|created| created > revert.created_at.as_str());
    Ok((started_after && run["status"] != "succeeded").then_some(path))
}

fn read_plan(
    active: &ActiveBundle,
    path: &Path,
    target: &str,
    target_node_id: &str,
) -> Result<RevertPlan> {
    let plan: RevertPlan = read_json(path)?;
    if plan.bundle_id != active.bundle.id {
        bail!(
            "Revert plan belongs to bundle {}, but resolved bundle is {}.",
            plan.bundle_id,
            active.bundle.id
        );
    }
    if plan.target_node_id != target_node_id {
        bail!(
            "Revert plan targets {}, but {target} resolves to {target_node_id} now. Re-run the plan.",
            plan.target_node_id
        );
    }
    Ok(plan)
}

/// The `pr.revert` node that already opened revert reviews for `target_node_id`.
fn recorded_pr_revert<'a>(
    active: &'a ActiveBundle,
    target_node_id: &str,
) -> Option<&'a BundleNode> {
    active.bundle.nodes.iter().rev().find(|node| {
        node.node_type == "pr.revert" && node.target_node_id.as_deref() == Some(target_node_id)
    })
}

fn print_recorded_revert(
    active: &ActiveBundle,
    target_node: &BundleNode,
    revert: &BundleNode,
    landing_next: bool,
) {
    println!(
        "{} {} is already reverted by PR revert group {}",
        out::heading("Reverted:"),
        out::node(&target_node.id),
        out::node(&revert.id)
    );
    for url in &revert.publication_urls {
        println!("  {} {url}", out::movement("revert PR"));
    }
    if landing_next {
        return;
    }
    crate::advice::print(
        &active.root,
        format!(
            "run `knit --bundle {id} land`, then `knit --bundle {id} land apply` to merge the revert PRs that are still open.",
            id = active.bundle.id
        ),
    );
}

fn repo_context(active: &ActiveBundle, repo_id: &str) -> Result<(usize, PathBuf)> {
    let (index, repo) = active
        .bundle
        .repos
        .iter()
        .enumerate()
        .find(|(_, repo)| repo.id == repo_id)
        .with_context(|| format!("{repo_id}: repo is no longer tracked in this bundle"))?;
    let Some(worktree) = checkout_dir(active, repo) else {
        if active
            .bundle
            .nodes
            .iter()
            .any(|node| node.node_type == "feature.landed")
        {
            bail!(
                "{repo_id}: no checkout is recorded in the bundle. Landed work is undone on the forge without checkouts: run `knit --bundle {} revert landed --apply`.",
                active.bundle.id
            );
        }
        bail!("{repo_id}: no checkout is recorded in the bundle.");
    };
    ensure_expected_branch(repo, &worktree)?;

    Ok((index, worktree))
}

fn node_message(node: &BundleNode) -> String {
    if let Some(message) = &node.message {
        return message.clone();
    }

    match node.node_type.as_str() {
        "git.observed" => "observed git changes".to_string(),
        "land.update" => "feature branch update".to_string(),
        "feature.landed" => "landed PR group".to_string(),
        "pr.revert" => "provider PR revert".to_string(),
        "repo.removed" => "removed repos".to_string(),
        node_type => node_type.to_string(),
    }
}

fn plan_path(active: &ActiveBundle, target_node_id: &str) -> PathBuf {
    active
        .root
        .join(".knit/revert-plans")
        .join(format!("{target_node_id}.json"))
}

fn print_plan(plan: &RevertPlan, path: &Path) {
    println!("{} {}", out::heading("Revert plan"), out::node(&plan.id));
    println!(
        "{} {} -> {} ({})",
        out::heading("Target:"),
        plan.target_ref,
        out::node(&plan.target_node_id),
        plan.target_node_type
    );
    println!(
        "{} {}",
        out::heading("Plan file:"),
        out::path(path.display())
    );
    println!("{} {}", out::heading("Summary:"), plan.target_message);
    if let Some(provider) = &plan.provider {
        println!("{} {}", out::heading("Provider:"), provider);
    }
    println!();

    for repo in &plan.repos {
        if let Some(expected_head_sha) = &repo.expected_head_sha {
            println!(
                "{} {} {}",
                out::repo(&repo.repo_id),
                out::muted("at"),
                out::sha(short_sha(expected_head_sha))
            );
        } else {
            println!("{}", out::repo(&repo.repo_id));
        }
        for operation in &repo.operations {
            match operation.kind {
                RevertOpKind::PrRevert => {
                    println!(
                        "  {} {}",
                        out::movement(operation.kind.as_str()),
                        operation
                            .selector
                            .as_deref()
                            .unwrap_or("(missing selector)")
                    );
                    if let Some(url) = plan.opened_reviews.get(&repo.repo_id) {
                        println!("  {} {url}", out::muted("revert PR already open:"));
                    }
                }
                _ => println!(
                    "  {} {}",
                    out::movement(operation.kind.as_str()),
                    operation
                        .sha
                        .as_deref()
                        .map(|sha| out::sha(short_sha(sha)))
                        .unwrap_or_else(|| out::danger("(missing sha)"))
                ),
            }
        }
    }
}

fn print_apply_hint(plan: &RevertPlan) {
    println!();
    // A landed bundle is archived, so only an explicit selector reaches it.
    let bundle_flag = if plan.target_node_type == "feature.landed" {
        format!("--bundle {} ", plan.bundle_id)
    } else {
        String::new()
    };
    let label = if plan.opened_reviews.is_empty() {
        "Apply:"
    } else {
        "Continue:"
    };
    println!(
        "{} knit {bundle_flag}revert {} --apply",
        out::heading(label),
        plan.target_ref
    );
}
