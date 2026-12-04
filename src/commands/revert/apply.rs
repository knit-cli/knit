//! Execute a revert plan: preflight every repo, then apply local
//! revert/cherry-pick operations or provider PR reverts, recording the
//! resulting revert group in the bundle ledger.

use super::*;
use crate::checkout::checkout_dir;
use crate::git::{commit_author, commit_details, git_output, rev_parse};
use crate::ids::{revert_group_id, short_sha};
use crate::model::{
    BundleNode, BundleState, CommitAuthor, CommitGroup, CommitRef, Movement, RepoChange,
};
use crate::output as out;
use crate::providers::{self, pr_number_from_url, PrTarget, PullRequest};
use crate::store::{load_effective_config, save_active_bundle, ActiveBundle};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(super) fn apply_local_revert(
    active: &mut ActiveBundle,
    plan: &RevertPlan,
    path: PathBuf,
) -> Result<()> {
    preflight_local_identity(active, plan)?;
    let group_id = revert_group_id();
    let created_at = now_iso();
    let logical_message = format!("Revert {}", plan.target_message);
    let config = load_effective_config(&active.root)?;
    let commit_message = if config.stealth_enabled() {
        logical_message.clone()
    } else {
        format!(
            "{logical_message}\n\nKnit-Reverts: {}\nKnit-Group: {group_id}\nKnit-Bundle: {}",
            plan.target_node_id, active.bundle.id
        )
    };
    let mut commits = Vec::new();
    let mut repo_changes = Vec::new();
    let mut group_author: Option<CommitAuthor> = None;

    for repo_plan in &plan.repos {
        let (repo_index, worktree) = repo_context(active, &repo_plan.repo_id)?;
        let before_sha = rev_parse(&worktree, "HEAD")
            .with_context(|| format!("{}: failed to read current HEAD", repo_plan.repo_id))?;

        for operation in &repo_plan.operations {
            apply_operation(&worktree, &repo_plan.repo_id, operation)?;
        }

        git_output(&worktree, ["add", "-A"])
            .with_context(|| format!("{}: failed to stage revert changes", repo_plan.repo_id))?;
        let status = git_output(&worktree, ["status", "--short"])?;
        if status.trim().is_empty() {
            println!(
                "{}: {}",
                out::repo(&repo_plan.repo_id),
                out::muted("revert produced no file changes")
            );
            continue;
        }

        git_output(
            &worktree,
            [
                OsString::from("commit"),
                OsString::from("-m"),
                OsString::from(&commit_message),
            ],
        )
        .with_context(|| format!("{}: failed to commit revert", repo_plan.repo_id))?;

        let sha = rev_parse(&worktree, "HEAD")
            .with_context(|| format!("{}: failed to read revert commit sha", repo_plan.repo_id))?;
        if group_author.is_none() {
            group_author = Some(commit_author(&worktree, &sha).with_context(|| {
                format!("{}: failed to read revert commit author", repo_plan.repo_id)
            })?);
        }
        println!(
            "{}: {} {}",
            out::repo(&repo_plan.repo_id),
            out::movement("committed"),
            out::sha(short_sha(&sha))
        );
        commits.push(CommitRef {
            repo_id: repo_plan.repo_id.clone(),
            sha: sha.clone(),
        });
        repo_changes.push(RepoChange {
            base_before_sha: None,
            base_after_sha: None,
            repo_id: repo_plan.repo_id.clone(),
            movement: Movement::Advanced,
            before_sha: Some(before_sha),
            after_sha: sha.clone(),
            commits: vec![sha.clone()],
            dropped_commits: Vec::new(),
            commit_details: commit_details(&worktree, std::slice::from_ref(&sha)),
        });
        active.bundle.repos[repo_index].head_sha = Some(sha);
    }

    if commits.is_empty() {
        bail!("Revert produced no commits.");
    }

    active.bundle.commit_groups.push(CommitGroup {
        id: group_id.clone(),
        message: logical_message.clone(),
        created_at: created_at.clone(),
        commits: commits.clone(),
        author: group_author,
    });
    active.bundle.nodes.push(BundleNode::revert_group(
        group_id.clone(),
        created_at,
        plan.target_node_id.clone(),
        logical_message,
        commits,
        repo_changes,
    ));
    active.bundle.head_node_id = active.bundle.nodes.last().map(|node| node.id.clone());
    active.bundle.updated_at = now_iso();
    save_active_bundle(active)?;
    let _ = fs::remove_file(path);

    println!(
        "{} {}",
        out::heading("Recorded revert group"),
        out::node(group_id)
    );
    Ok(())
}

pub(super) fn apply_provider_revert(
    active: &mut ActiveBundle,
    plan: &RevertPlan,
    path: PathBuf,
    landing_next: bool,
) -> Result<()> {
    let mut items = Vec::new();
    for repo_plan in &plan.repos {
        for operation in &repo_plan.operations {
            let selector = operation_selector(operation)?;
            items.push((repo_plan.repo_id.clone(), selector.to_string()));
        }
    }

    create_provider_revert_prs(
        active,
        plan.provider.as_deref(),
        &plan.target_node_id,
        &plan.target_message,
        &items,
    )?;
    let _ = fs::remove_file(path);
    if plan.target_node_type == "feature.landed" {
        reopen_for_revert_landing(active, landing_next)?;
    }
    Ok(())
}

/// The revert PRs are now the bundle's open reviews, so the bundle lives
/// again until they land. Landing them merges on the forge and needs no
/// checkout, so worktrees are not rematerialized.
fn reopen_for_revert_landing(active: &mut ActiveBundle, landing_next: bool) -> Result<()> {
    if active.bundle.state == Some(BundleState::Archived) {
        active.bundle.state = Some(BundleState::Open);
        active.bundle.archived_at = None;
        active.bundle.updated_at = now_iso();
        save_active_bundle(active)?;
        println!(
            "{} {} ({})",
            out::heading("Reopened bundle:"),
            out::node(&active.bundle.id),
            BundleState::Open
        );
        if let Err(error) =
            crate::commands::remote::sync_active_bundle_to_remote_if_enabled(active, &[], false)
        {
            println!("{} {error:#}", out::warn("remote sync skipped:"));
        }
    }
    if !landing_next {
        crate::advice::print(
            &active.root,
            format!(
                "run `knit --bundle {id} land`, then `knit --bundle {id} land apply` to merge the revert PRs in reverse merge order, or pass `--land` next time to do it in this command.",
                id = active.bundle.id
            ),
        );
    }
    Ok(())
}

/// One repository's revert review, opened by a worker. The bundle is not
/// touched here; the caller records it in a fixed repository order.
struct OpenedRevert {
    repo_index: usize,
    forge_id: &'static str,
    contribution: bool,
    /// The review as the host reports it, or the failure to report for a
    /// cross-repository compensation that could not be verified.
    summary: std::result::Result<PullRequest, String>,
}

fn open_revert_review(
    active: &ActiveBundle,
    provider: Option<&str>,
    target_node_id: &str,
    group_id: &str,
    repo_id: &str,
    selector: &str,
) -> Result<OpenedRevert> {
    let (repo_index, target, forge) =
        provider_revert_context(active, provider, repo_id, Some(selector))?;
    let repo = &active.bundle.repos[repo_index];
    let title = format!("Revert {} ({})", active.bundle.title, repo_id);
    let body = format!(
        "Reverts {selector}\n\nKnit-Reverts: {target_node_id}\nKnit-Group: {group_id}\nKnit-Bundle: {}",
        active.bundle.id
    );
    let (url, review_target) =
        super::create_review(forge.as_ref(), &target, repo, selector, &title, &body)?;
    let summary = match forge.view(&review_target, &url) {
        Ok(summary) => Ok(summary),
        Err(error) if review_target.contribution.is_some() => Err(format!(
            "{repo_id}: compensation review {url} failed verification: {error:#}"
        )),
        Err(_) => Ok(PullRequest {
            source_repository: None,
            number: pr_number_from_url(&url).unwrap_or(0),
            url: url.clone(),
            state: Some("OPEN".to_string()),
            title: Some(title.clone()),
            base_ref_name: Some(repo.base_branch.clone()),
            head_ref_name: None,
            body: None,
            is_draft: None,
            head_ref_oid: None,
            mergeable: None,
            merge_state_status: None,
            review_decision: None,
            author: None,
        }),
    };
    Ok(OpenedRevert {
        repo_index,
        forge_id: forge.id(),
        contribution: target.contribution.is_some(),
        summary,
    })
}

pub(super) fn elapsed(started: Instant) -> String {
    format!("{:.1}s", started.elapsed().as_secs_f64())
}

/// Create provider-side revert PRs for a group of merged PRs and record the
/// `pr.revert` ledger node. `items` pairs each repo id with the merged PR's
/// selector (URL). Shared by `knit revert --apply` (landed nodes) and
/// `knit land rollback` (half-failed land runs). Returns the revert group id.
pub(crate) fn create_provider_revert_prs(
    active: &mut ActiveBundle,
    provider: Option<&str>,
    target_node_id: &str,
    target_message: &str,
    items: &[(String, String)],
) -> Result<String> {
    let group_id = revert_group_id();
    let created_at = now_iso();
    let logical_message = format!("Revert {target_message}");
    let mut repo_ids = BTreeSet::new();
    let mut publication_urls = BTreeSet::new();
    let mut reverted_reviews = BTreeMap::new();
    let mut failures = Vec::new();

    // Resolve every repository before any review exists, so a repository
    // Knit cannot reach stops the whole revert instead of leaving it partial.
    for (repo_id, selector) in items {
        provider_revert_context(active, provider, repo_id, Some(selector))?;
    }

    let started = Instant::now();
    let limit = crate::parallel::forge_jobs()?.min(crate::parallel::git_jobs()?);
    let jobs: Vec<(usize, &(String, String))> = items.iter().enumerate().collect();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut outcomes: Vec<(usize, Result<OpenedRevert>)> = std::thread::scope(|scope| {
        let shared: &ActiveBundle = active;
        let group_id = group_id.as_str();
        crate::parallel::spawn_bounded(scope, &jobs, limit, move |&(position, item)| {
            let (repo_id, selector) = item;
            let result = open_revert_review(
                shared,
                provider,
                target_node_id,
                group_id,
                repo_id,
                selector,
            );
            // The receiver outlives every worker; a send cannot fail.
            let _ = tx.send((position, result));
        });
        rx.iter().collect()
    });
    outcomes.sort_by_key(|(position, _)| *position);

    let mut opened = 0;
    for (position, outcome) in outcomes {
        let (repo_id, selector) = &items[position];
        let opened_revert = match outcome {
            Ok(opened_revert) => opened_revert,
            Err(error) => {
                failures.push(format!("{repo_id}: {error:#}"));
                continue;
            }
        };
        let summary = match opened_revert.summary {
            Ok(summary) => summary,
            Err(message) => {
                failures.push(message);
                continue;
            }
        };
        // Compensation is a new contribution, not the original bundle
        // feature. Preserve its original identity and publication pins.
        if !opened_revert.contribution {
            let repo = active.bundle.repos[opened_revert.repo_index].clone();
            let forge = providers::by_id(opened_revert.forge_id)
                .with_context(|| format!("{repo_id}: unknown provider"))?;
            providers::upsert_publication(&mut active.bundle, &repo, forge.as_ref(), &summary);
            // Landing pins each review merge to the repo's recorded
            // head, so the revert review's own head becomes that pin.
            if let Some(head) = &summary.head_ref_oid {
                active.bundle.repos[opened_revert.repo_index].head_sha = Some(head.clone());
            }
        }
        repo_ids.insert(repo_id.clone());
        publication_urls.insert(summary.url.clone());
        reverted_reviews.insert(repo_id.clone(), selector.clone());
        opened += 1;
        println!(
            "{}: {} {}",
            out::repo(repo_id),
            out::movement("revert PR"),
            summary.url
        );
    }
    println!(
        "Opened {opened} revert review{} in {}",
        if opened == 1 { "" } else { "s" },
        elapsed(started)
    );

    if !failures.is_empty() {
        save_active_bundle(active)?;
        bail!(
            "PR revert completed with failures:\n{}",
            failures.join("\n")
        );
    }
    if publication_urls.is_empty() {
        bail!("PR revert produced no review objects.");
    }

    let provider = provider.unwrap_or("provider").to_string();
    active.bundle.nodes.push(BundleNode::pr_revert(
        group_id.clone(),
        created_at,
        target_node_id.to_string(),
        logical_message,
        provider,
        repo_ids.into_iter().collect(),
        publication_urls.into_iter().collect(),
        reverted_reviews,
    ));
    active.bundle.head_node_id = active.bundle.nodes.last().map(|node| node.id.clone());
    active.bundle.updated_at = now_iso();
    save_active_bundle(active)?;

    println!(
        "{} {}",
        out::heading("Recorded PR revert group"),
        out::node(&group_id)
    );
    Ok(group_id)
}

/// Revert commits are authored with the git-config identity; refuse before
/// any repository is reverted when one of them has none.
fn preflight_local_identity(active: &ActiveBundle, plan: &RevertPlan) -> Result<()> {
    let checkouts = plan
        .repos
        .iter()
        .map(|repo_plan| {
            repo_context(active, &repo_plan.repo_id)
                .map(|(_, worktree)| (repo_plan.repo_id.clone(), worktree))
        })
        .collect::<Result<Vec<_>>>()?;
    crate::author::require_identity(checkouts)
}

pub(super) fn preflight_plan(active: &ActiveBundle, plan: &RevertPlan) -> Result<()> {
    for repo_plan in &plan.repos {
        if repo_plan
            .operations
            .iter()
            .any(|operation| operation.kind == RevertOpKind::PrRevert)
        {
            preflight_provider_revert(active, plan, repo_plan)?;
            continue;
        }

        let (_, worktree) = repo_context(active, &repo_plan.repo_id)?;
        let current_head = rev_parse(&worktree, "HEAD")
            .with_context(|| format!("{}: failed to read current HEAD", repo_plan.repo_id))?;
        let expected_head_sha = repo_plan.expected_head_sha.as_ref().with_context(|| {
            format!(
                "{}: revert plan is missing expectedHeadSha for local git operations",
                repo_plan.repo_id
            )
        })?;
        if current_head != expected_head_sha.as_str() {
            bail!(
                "{}: HEAD changed since the revert plan was written (expected {}, found {}). Re-run `knit revert {}`.",
                repo_plan.repo_id,
                short_sha(expected_head_sha),
                short_sha(&current_head),
                plan.target_ref
            );
        }

        let status = git_output(&worktree, ["status", "--short"])?;
        if !status.trim().is_empty() {
            bail!(
                "{}: worktree must be clean before applying a Knit revert.",
                repo_plan.repo_id
            );
        }

        for operation in &repo_plan.operations {
            verify_operation(&worktree, &repo_plan.repo_id, operation)?;
        }
    }

    Ok(())
}

fn verify_operation(worktree: &Path, repo_id: &str, operation: &RevertOperation) -> Result<()> {
    if !matches!(
        operation.kind,
        RevertOpKind::Revert | RevertOpKind::CherryPick
    ) {
        bail!("{repo_id}: unknown revert operation `{}`.", operation.kind);
    }
    let sha = operation_sha(operation)?;

    git_output(
        worktree,
        [
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from(format!("{sha}^{{commit}}")),
        ],
    )
    .with_context(|| {
        format!(
            "{repo_id}: commit {} is not available locally",
            short_sha(sha)
        )
    })?;
    Ok(())
}

fn preflight_provider_revert(
    active: &ActiveBundle,
    plan: &RevertPlan,
    repo_plan: &RepoRevertPlan,
) -> Result<()> {
    if repo_plan
        .operations
        .iter()
        .any(|operation| operation.kind != RevertOpKind::PrRevert)
    {
        bail!(
            "{}: provider PR revert operations cannot be mixed with local git operations.",
            repo_plan.repo_id
        );
    }

    let selector_hint = repo_plan
        .operations
        .iter()
        .find_map(|operation| operation.selector.as_deref());
    let (_, target, forge) = provider_revert_context(
        active,
        plan.provider.as_deref(),
        &repo_plan.repo_id,
        selector_hint,
    )?;
    for operation in &repo_plan.operations {
        let selector = operation_selector(operation)?;
        let pr = forge
            .view(&target, selector)
            .with_context(|| format!("{}: failed to load {}", repo_plan.repo_id, selector))?;
        if !pull_request_is_merged(&pr) {
            bail!(
                "{}: PR #{} is {}, expected MERGED before provider revert.",
                repo_plan.repo_id,
                pr.number,
                pr.state.as_deref().unwrap_or("UNKNOWN")
            );
        }
    }

    Ok(())
}

fn apply_operation(worktree: &Path, repo_id: &str, operation: &RevertOperation) -> Result<()> {
    let sha = operation_sha(operation)?;
    match operation.kind {
        RevertOpKind::Revert => git_output(
            worktree,
            [
                OsString::from("revert"),
                OsString::from("--no-commit"),
                OsString::from(sha),
            ],
        )
        .with_context(|| {
            format!(
                "{repo_id}: failed to revert {}. Resolve the git state manually before retrying.",
                short_sha(sha)
            )
        })?,
        RevertOpKind::CherryPick => git_output(
            worktree,
            [
                OsString::from("cherry-pick"),
                OsString::from("--no-commit"),
                OsString::from(sha),
            ],
        )
        .with_context(|| {
            format!(
                "{repo_id}: failed to cherry-pick {}. Resolve the git state manually before retrying.",
                short_sha(sha)
            )
        })?,
        RevertOpKind::PrRevert => {
            bail!("{repo_id}: provider PR reverts are not applied as local git operations.")
        }
    };

    Ok(())
}

fn operation_sha(operation: &RevertOperation) -> Result<&str> {
    operation
        .sha
        .as_deref()
        .with_context(|| format!("{} operation is missing sha", operation.kind))
}

fn operation_selector(operation: &RevertOperation) -> Result<&str> {
    if operation.kind != RevertOpKind::PrRevert {
        bail!("{} operation is not a provider PR revert", operation.kind);
    }
    operation
        .selector
        .as_deref()
        .with_context(|| "provider PR revert operation is missing selector")
}

pub(super) fn plan_uses_provider_revert(plan: &RevertPlan) -> bool {
    plan.repos.iter().any(|repo| {
        repo.operations
            .iter()
            .any(|operation| operation.kind == RevertOpKind::PrRevert)
    })
}

/// Resolve the forge and PR target for provider-side operations on a repo,
/// preferring an explicit provider id over per-repo remote detection.
pub(crate) fn provider_revert_context(
    active: &ActiveBundle,
    provider: Option<&str>,
    repo_id: &str,
    selector_hint: Option<&str>,
) -> Result<(usize, PrTarget, Box<dyn providers::Forge>)> {
    let (index, repo) = active
        .bundle
        .repos
        .iter()
        .enumerate()
        .find(|(_, repo)| repo.id == repo_id)
        .with_context(|| format!("{repo_id}: repo is no longer tracked in this bundle"))?;
    let forge = match provider {
        Some(provider) => providers::by_id(provider)
            .with_context(|| format!("{repo_id}: unknown provider `{provider}`"))?,
        None => providers::for_repo(repo)?,
    };
    let target = provider_target(active, repo, forge.as_ref(), selector_hint)?;

    Ok((index, target, forge))
}

fn provider_target(
    active: &ActiveBundle,
    repo: &crate::model::RepoEntry,
    forge: &dyn providers::Forge,
    selector_hint: Option<&str>,
) -> Result<PrTarget> {
    if crate::contribution::configured(repo) {
        let base = providers::publication_for_repo(&active.bundle, &repo.id)
            .map(|p| p.base_branch.as_str())
            .unwrap_or(&repo.base_branch);
        let cwd = checkout_dir(active, repo)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| {
                if Path::new(&repo.path).is_dir() {
                    PathBuf::from(&repo.path)
                } else {
                    active.root.clone()
                }
            });
        let target = crate::contribution::target(&cwd, repo, forge, base, true)?;
        if target.contribution.is_some() && forge.id() != "github" {
            bail!("cross-repository compensation requires GitHub");
        }
        if forge.id() == "github" {
            if let Some(selector) = selector_hint {
                let target_name = target
                    .repo_full_name
                    .as_ref()
                    .context("missing target repository identity")?;
                let identity = crate::contribution::Identity {
                    source: target_name.clone(),
                    target: target_name.clone(),
                    branch: String::new(),
                    sha: String::new(),
                    base: base.to_owned(),
                };
                crate::contribution::publication_url(&identity, selector)?;
            }
        }
        return Ok(target);
    }
    if let Some(full_name) = repo
        .remote
        .as_deref()
        .and_then(|remote| forge.repo_full_name(remote))
    {
        return Ok(PrTarget::explicit(active.root.clone(), full_name));
    }
    if let Some(cwd) = checkout_dir(active, repo) {
        return Ok(PrTarget::checkout(cwd));
    }
    if let Some(full_name) = selector_hint.and_then(repo_full_name_from_pr_url) {
        return Ok(PrTarget::explicit(active.root.clone(), full_name));
    }
    bail!(
        "{}: no checkout or parseable remote is available for provider PR revert.",
        repo.id
    );
}

fn repo_full_name_from_pr_url(selector: &str) -> Option<String> {
    let path = selector
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/').map(|(_, path)| path))?;
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let marker = segments
        .iter()
        .position(|segment| matches!(*segment, "pull" | "pulls" | "merge_requests"))?;
    let mut repo_segments = &segments[..marker];
    if repo_segments.last() == Some(&"-") {
        repo_segments = &repo_segments[..repo_segments.len().saturating_sub(1)];
    }
    (repo_segments.len() >= 2).then(|| repo_segments.join("/"))
}

fn pull_request_is_merged(pr: &PullRequest) -> bool {
    pr.state.as_deref() == Some("MERGED")
}
