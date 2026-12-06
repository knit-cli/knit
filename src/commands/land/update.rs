//! `knit land update` — merge each feature branch up to its PR base branch
//! (or record an externally-resolved merge with `--continue-merge`), then
//! optionally push and refresh the recorded PR metadata.

use super::bundle_primary_provider;
use crate::checkout::checkout_dir;
use crate::git::{
    commit_details, current_branch, git_output, is_ancestor, ref_commit_sha, rev_list_first_parent,
    rev_parse,
};
use crate::ids::{node_id, short_sha};
use crate::model::{BundleNode, Movement, RepoChange};
use crate::output as out;
use crate::providers::{self, publication_for_repo};
use crate::repo_selectors::resolve_repo_indexes;
use crate::review_base::{self, ReviewBase};
use crate::store::{load_active_bundle_for_update, save_active_bundle, ActiveBundle};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::path::PathBuf;

pub(super) fn run_branch_update(
    selectors: &[String],
    all: bool,
    push: bool,
    set_upstream: bool,
    continue_merge: bool,
) -> Result<()> {
    let mut active = load_active_bundle_for_update()?;
    if active.bundle.repos.is_empty() {
        bail!("The resolved bundle has no repos. Run `knit bundle add <repo-path>` first.");
    }
    let indexes = resolve_repo_indexes(&active, selectors, all)?;
    let targets = indexes
        .iter()
        .map(|index| update_target(&active, *index))
        .collect::<Result<Vec<_>>>()?;

    if !continue_merge {
        preflight_update_targets(&targets)?;
    } else {
        preflight_continue_targets(&targets)?;
    }

    let mut changes = Vec::new();
    if continue_merge {
        for target in &targets {
            if let Some(change) = record_existing_update(&mut active, target)? {
                print_update_change(&change, "recorded");
                changes.push(change);
            } else {
                println!(
                    "{}: {}",
                    out::repo(&target.repo_id),
                    out::muted("unchanged")
                );
            }
        }
    } else {
        let fetched = super::in_order(
            &targets,
            crate::parallel::git_jobs()?,
            |target| target.repo_id.clone(),
            |target| {
                let repo = &active.bundle.repos[target.repo_index];
                target.base.fetch(&target.cwd, repo).with_context(|| {
                    format!(
                        "{}: failed to fetch {}",
                        target.repo_id,
                        target.base.label()
                    )
                })
            },
        );
        for (target, reference) in targets.iter().zip(fetched) {
            match reference
                .and_then(|reference| merge_base_into_feature(&mut active, target, &reference))
            {
                Ok(Some(change)) => {
                    print_update_change(&change, "updated");
                    changes.push(change);
                }
                Ok(None) => {
                    println!(
                        "{}: {}",
                        out::repo(&target.repo_id),
                        out::muted("already contains latest base")
                    );
                }
                Err(error) => {
                    bail!(
                        "{}: failed to update from base: {error:#}\nResolve the merge in {}, commit it, then run `knit land update --continue-merge --push` so the host PR sees the resolution.",
                        target.repo_id,
                        target.cwd.display()
                    );
                }
            }
        }
    }

    let moved_heads = changes.iter().any(|change| !change.commits.is_empty());
    if changes.is_empty() {
        println!("{}", out::ok("No feature branches needed base updates."));
    } else {
        append_land_update_node(&mut active, changes)?;
        save_active_bundle(&active)?;
    }

    if !push && moved_heads {
        println!(
            "{} updated branches are local only. Push them with `knit push` (or rerun with --push) before `knit land check`/`apply`, or the host PR will still show the old head.",
            out::warn("Note:")
        );
    }

    // Moving the feature branches is exactly what this command is for, so the
    // heads a generated plan was pinned to are now stale by design. Re-pin it
    // here rather than making the operator regenerate a plan they already
    // inspected — otherwise the documented "base moved, run land update, land
    // again" recovery dead-ends on its own state check.
    repin_default_land_plan(&active)?;

    if push {
        push_update_targets(&targets, set_upstream)?;
        refresh_update_publications(&mut active, &targets)?;
        save_active_bundle(&active)?;
        // Mirror the pushed feature branches into the sync remote bundle
        // (default on; see `knit config set push-sync`).
        crate::commands::remote::maybe_sync_bundle_to_remote(
            &mut active,
            &[],
            false,
            crate::commands::push::PushForce::No,
        )?;
    }

    Ok(())
}

/// Refresh the recorded heads of the bundle's default land plan, if one has
/// been generated. The changed-repository set is deliberately left alone: an
/// integration merge moves heads, it does not add work to a new repository.
fn repin_default_land_plan(active: &ActiveBundle) -> Result<()> {
    let path = super::default_plan_path(active);
    if !path.exists() {
        return Ok(());
    }
    let raw: serde_json::Value = crate::store::read_json(&path)?;
    if raw["schemaVersion"] == "0.2" {
        eprintln!("Saved v0.2 plan is now stale; regenerate and review it with `knit land plan --force`. The saved revision was preserved.");
        return Ok(());
    }
    let mut plan: super::LandPlan = crate::store::read_json(&path)?;
    if plan.bundle_id != active.bundle.id || plan.bundle_heads.is_empty() {
        return Ok(());
    }
    plan.bundle_heads = super::plan::bundle_heads(active);
    crate::store::write_json(&path, &plan)?;
    Ok(())
}

struct LandUpdateTarget {
    repo_index: usize,
    repo_id: String,
    cwd: PathBuf,
    feature_branch: String,
    base: ReviewBase,
    publication_url: String,
    source_remote: String,
    recorded_head: String,
}

fn update_target(active: &ActiveBundle, repo_index: usize) -> Result<LandUpdateTarget> {
    let repo = &active.bundle.repos[repo_index];
    let publication = publication_for_repo(&active.bundle, &repo.id).with_context(|| {
        format!(
            "{}: no PR publication recorded. Run `knit publish create` first.",
            repo.id
        )
    })?;
    let Some(cwd) = checkout_dir(active, repo) else {
        bail!("{}: no feature checkout is recorded.", repo.id);
    };
    let feature_branch = repo.feature_branch.clone().with_context(|| {
        format!(
            "{}: no feature branch recorded. Run `knit bundle worktree`.",
            repo.id
        )
    })?;
    let recorded_head = repo.head_sha.clone().with_context(|| {
        format!(
            "{}: no recorded feature head. Run `knit sync` before updating.",
            repo.id
        )
    })?;

    let source_remote = crate::contribution::push_remote(&cwd, repo)?;
    let base =
        review_base::recorded(&active.bundle, repo)?.context("missing recorded review base")?;
    if let Some(repository) = base.review_outside_origin(&cwd) {
        bail!(base.outside_origin_error(&active.bundle.id, repo, &repository));
    }
    if crate::contribution::configured(repo) {
        let forge = providers::for_repo(repo)?;
        let mut target =
            crate::contribution::target(&cwd, repo, forge.as_ref(), &base.branch, false)?;
        // The local recorded head may already include an unpushed base update.
        // Verify repository/ref identity now; the refreshed post-push read pins SHA.
        target.verify_head = false;
        forge.view(&target, &publication.url)?;
    }
    Ok(LandUpdateTarget {
        source_remote,
        base,
        repo_index,
        repo_id: repo.id.clone(),
        cwd,
        feature_branch,
        publication_url: publication.url.clone(),
        recorded_head,
    })
}

fn preflight_update_targets(targets: &[LandUpdateTarget]) -> Result<()> {
    for target in targets {
        ensure_update_branch(target)?;
        ensure_clean_worktree(target)?;
        let actual_head = rev_parse(&target.cwd, "HEAD")
            .with_context(|| format!("{}: failed to read HEAD", target.repo_id))?;
        if actual_head != target.recorded_head {
            bail!(
                "{}: feature checkout is at {}, but the bundle records {}. Run `knit sync` first, or use `knit land update --continue-merge` after resolving an update merge.",
                target.repo_id,
                out::sha(short_sha(&actual_head)),
                out::sha(short_sha(&target.recorded_head))
            );
        }
    }
    // The update merge commits are authored with the git-config identity.
    crate::author::require_identity(targets.iter().map(|target| (&target.repo_id, &target.cwd)))
}

fn preflight_continue_targets(targets: &[LandUpdateTarget]) -> Result<()> {
    for target in targets {
        ensure_update_branch(target)?;
        ensure_clean_worktree(target)?;
    }
    Ok(())
}

fn ensure_update_branch(target: &LandUpdateTarget) -> Result<()> {
    let actual = current_branch(&target.cwd)?.unwrap_or_else(|| "(detached HEAD)".to_string());
    if actual != target.feature_branch {
        bail!(
            "{}: expected feature branch `{}`, found `{actual}` in {}.",
            target.repo_id,
            target.feature_branch,
            target.cwd.display()
        );
    }
    Ok(())
}

fn ensure_clean_worktree(target: &LandUpdateTarget) -> Result<()> {
    let status = git_output(&target.cwd, ["status", "--short"])?;
    if !status.trim().is_empty() {
        bail!(
            "{}: feature checkout has uncommitted changes in {}. Commit or clean them before updating.",
            target.repo_id,
            target.cwd.display()
        );
    }
    Ok(())
}

fn merge_base_into_feature(
    active: &mut ActiveBundle,
    target: &LandUpdateTarget,
    reference: &str,
) -> Result<Option<RepoChange>> {
    let base_sha = rev_parse(&target.cwd, reference)
        .with_context(|| format!("{}: failed to read fetched base head", target.repo_id))?;
    let before = rev_parse(&target.cwd, "HEAD")
        .with_context(|| format!("{}: failed to read feature head", target.repo_id))?;

    if !is_ancestor(&target.cwd, &base_sha, &before) {
        git_output(
            &target.cwd,
            [
                OsString::from("merge"),
                OsString::from("--no-ff"),
                OsString::from("--no-edit"),
                OsString::from(&base_sha),
            ],
        )
        .with_context(|| format!("{}: git merge {base_sha} failed", target.repo_id))?;
    }

    let after = rev_parse(&target.cwd, "HEAD")
        .with_context(|| format!("{}: failed to read updated feature head", target.repo_id))?;
    record_update(active, target, before, after, Some(&base_sha))
}

/// Record the feature branch's move and, when it now contains a newer base
/// commit, that commit as the repository's base: the bundle's own changes are
/// what lies between the two.
fn record_update(
    active: &mut ActiveBundle,
    target: &LandUpdateTarget,
    before: String,
    after: String,
    base_tip: Option<&str>,
) -> Result<Option<RepoChange>> {
    let recorded_base = active.bundle.repos[target.repo_index].base_sha.clone();
    let new_base = base_tip.filter(|tip| {
        is_ancestor(&target.cwd, tip, &after)
            && !recorded_base
                .as_deref()
                .is_some_and(|recorded| is_ancestor(&target.cwd, tip, recorded))
    });
    if before == after && new_base.is_none() {
        return Ok(None);
    }
    let mut change = advanced_change(&target.cwd, target.repo_id.clone(), before, after)?;
    let repo = &mut active.bundle.repos[target.repo_index];
    if let Some(new_base) = new_base {
        change.base_before_sha = recorded_base;
        change.base_after_sha = Some(new_base.to_owned());
        repo.base_sha = Some(new_base.to_owned());
    }
    repo.head_sha = Some(change.after_sha.clone());
    Ok(Some(change))
}

fn record_existing_update(
    active: &mut ActiveBundle,
    target: &LandUpdateTarget,
) -> Result<Option<RepoChange>> {
    let after = rev_parse(&target.cwd, "HEAD")
        .with_context(|| format!("{}: failed to read feature head", target.repo_id))?;
    let reference = target
        .base
        .tracking_ref(&active.bundle.repos[target.repo_index])?;
    let base_tip = ref_commit_sha(&target.cwd, &reference)?;
    record_update(
        active,
        target,
        target.recorded_head.clone(),
        after,
        base_tip.as_deref(),
    )
}

fn advanced_change(
    cwd: &std::path::Path,
    repo_id: String,
    before_sha: String,
    after_sha: String,
) -> Result<RepoChange> {
    if !is_ancestor(cwd, &before_sha, &after_sha) {
        bail!(
            "{repo_id}: update moved the branch in a non-forward direction from {} to {}",
            short_sha(&before_sha),
            short_sha(&after_sha)
        );
    }
    let commits = rev_list_first_parent(cwd, &before_sha, &after_sha)
        .context("failed to list update commits")?;
    Ok(RepoChange {
        base_before_sha: None,
        base_after_sha: None,
        repo_id,
        movement: Movement::Advanced,
        before_sha: Some(before_sha.clone()),
        after_sha: after_sha.clone(),
        commit_details: commit_details(cwd, &commits),
        commits,
        dropped_commits: Vec::new(),
    })
}

fn append_land_update_node(active: &mut ActiveBundle, changes: Vec<RepoChange>) -> Result<()> {
    let now = now_iso();
    let provider = bundle_primary_provider(active);
    active.bundle.nodes.push(BundleNode::land_update(
        node_id("land_update"),
        now.clone(),
        provider,
        changes,
    ));
    active.bundle.head_node_id = active.bundle.nodes.last().map(|node| node.id.clone());
    active.bundle.updated_at = now;
    Ok(())
}

fn push_update_targets(targets: &[LandUpdateTarget], set_upstream: bool) -> Result<()> {
    let mut failures = Vec::new();
    let pushed = super::in_order(
        targets,
        crate::parallel::git_jobs()?,
        |target| target.repo_id.clone(),
        |target| push_update_target(target, set_upstream),
    );
    for (target, pushed) in targets.iter().zip(pushed) {
        match pushed {
            Ok(sha) => println!(
                "{}: {} {} {}",
                out::repo(&target.repo_id),
                out::movement("pushed"),
                out::branch(format!(
                    "{}/{}",
                    target.source_remote, target.feature_branch
                )),
                out::sha(short_sha(&sha))
            ),
            Err(error) => {
                println!(
                    "{}: {}",
                    out::repo(&target.repo_id),
                    out::danger("push failed")
                );
                failures.push(format!("{}: {error:#}", target.repo_id));
            }
        }
    }

    if !failures.is_empty() {
        bail!("base update push failed:\n{}", failures.join("\n"));
    }
    Ok(())
}

fn push_update_target(target: &LandUpdateTarget, set_upstream: bool) -> Result<String> {
    let mut args = vec![OsString::from("push")];
    if set_upstream {
        args.push(OsString::from("--set-upstream"));
    }
    args.push(OsString::from(&target.source_remote));
    args.push(OsString::from(&target.feature_branch));
    git_output(&target.cwd, args)?;
    rev_parse(&target.cwd, "HEAD")
}

fn refresh_update_publications(
    active: &mut ActiveBundle,
    targets: &[LandUpdateTarget],
) -> Result<()> {
    for target in targets {
        active.bundle.repos[target.repo_index].head_sha = Some(rev_parse(&target.cwd, "HEAD")?);
    }
    let viewed = super::in_order(
        targets,
        crate::parallel::forge_jobs()?,
        |target| target.repo_id.clone(),
        |target| {
            let repo = &active.bundle.repos[target.repo_index];
            let forge = providers::for_repo(repo)?;
            let pr_target = crate::contribution::target(
                &target.cwd,
                repo,
                forge.as_ref(),
                &target.base.branch,
                false,
            )?;
            let pushed = repo.head_sha.as_deref().unwrap_or_default();
            providers::view_pushed_head(
                forge.as_ref(),
                &pr_target,
                &target.publication_url,
                &target.repo_id,
                pushed,
            )
            .with_context(|| format!("{}: failed to refresh PR metadata", target.repo_id))
        },
    );
    for (target, pr) in targets.iter().zip(viewed) {
        let pr = pr?;
        let repo = active.bundle.repos[target.repo_index].clone();
        let forge = providers::for_repo(&repo)?;
        providers::upsert_publication(&mut active.bundle, &repo, forge.as_ref(), &pr);
    }
    Ok(())
}

fn print_update_change(change: &RepoChange, verb: &str) {
    let short = |sha: Option<&str>| {
        sha.map(short_sha)
            .map(out::sha)
            .unwrap_or_else(|| out::muted("-"))
    };
    let base = change
        .base_after_sha
        .as_deref()
        .map(|after| {
            format!(
                "base {} -> {}",
                short(change.base_before_sha.as_deref()),
                short(Some(after))
            )
        })
        .unwrap_or_default();
    if change.commits.is_empty() {
        println!(
            "{}: {} {base}",
            out::repo(&change.repo_id),
            out::muted("already contains latest base; recorded")
        );
        return;
    }
    println!(
        "{}: {} {} -> {} ({} commit(s)){}",
        out::repo(&change.repo_id),
        out::movement(verb),
        short(change.before_sha.as_deref()),
        short(Some(&change.after_sha)),
        change.commits.len(),
        if base.is_empty() {
            String::new()
        } else {
            format!(", {base}")
        }
    );
}
