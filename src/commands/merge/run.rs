//! The merge run engine: plan a merge of a source into a branch or bundle
//! target, apply each repo's merge step (with rollback or manual-conflict
//! pause), continue/abort a stopped run, and record the result on a bundle.

use super::report::push_merge_run_steps;
use super::{
    abort_merge_if_needed, acquire_merge_locks, acquire_run_locks, checkout_path_for,
    ensure_checkout_on_branch, ensure_ref_exists, hard_reset, has_unmerged_paths, latest_merge_run,
    load_bundle, merge_in_progress, merge_run_path, resolve_stored_path, settle_local_branch,
    MergeRun, MergeRunStatus, MergeRunStep, MergeStepStatus, MergeTargetKind, SourcePlan,
    TargetPlan, MERGE_RUN_KIND,
};
use super::{destination_remote, target_ref};
use crate::advice;
use crate::git::{
    branch_exists, commit_details, current_branch, git_output, is_ancestor, is_git_worktree,
    ref_exists, resolve_base_ref, rev_list, rev_parse,
};
use crate::ids::{node_id, slugify};
use crate::model::{BundleNode, ChangeGroup, Movement, RepoChange, RepoEntry, SCHEMA_VERSION};
use crate::output as out;
use crate::store::{
    acquire_named_lock, bundle_exists, bundle_path, load_active_bundle, read_json,
    relative_path_for_storage, write_json,
};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) fn start_merge(
    root: &Path,
    source: &str,
    into: &str,
    manual: bool,
    fetch: bool,
    push: bool,
    set_upstream: bool,
) -> Result<()> {
    let source_plan = resolve_source_plan(root, source)?;
    let target_plan = resolve_target_plan(root, into)?;
    if push && target_plan.bundle_id().is_some() {
        bail!("`knit merge --push` only supports branch targets. Use `knit push --bundle {into}` for bundle targets.");
    }
    let _locks = acquire_merge_locks(root, &source_plan, &target_plan)?;
    let run_id = node_id("merge");
    let run_path = merge_run_path(root, &run_id);
    let now = now_iso();
    let mut run = MergeRun {
        schema_version: SCHEMA_VERSION.to_string(),
        kind: MERGE_RUN_KIND.to_string(),
        id: run_id.clone(),
        source: source_plan.label.clone(),
        into: target_plan.label().to_string(),
        manual,
        status: MergeRunStatus::Running,
        created_at: now.clone(),
        updated_at: now,
        source_bundle_id: source_plan.bundle_id.clone(),
        target_bundle_id: target_plan.bundle_id().map(ToString::to_string),
        target_node_id: None,
        fetch_requested: fetch,
        push_requested: push,
        set_upstream,
        steps: Vec::new(),
    };

    fs::create_dir_all(root.join(".knit/merge-runs"))
        .context("failed to create .knit/merge-runs")?;
    fs::create_dir_all(root.join(".knit/merge-worktrees"))
        .context("failed to create .knit/merge-worktrees")?;

    let steps = crate::parallel::fan_out(
        &source_plan.repos,
        crate::parallel::git_jobs()?,
        |repo| repo.id.clone(),
        |repo| {
            let source_ref = source_plan
                .refs_by_repo
                .get(&repo.id)
                .with_context(|| format!("{}: no source ref resolved", repo.id))?;
            prepare_merge_step(root, &target_plan, repo, source_ref, fetch)
        },
        |_, _| {},
    );
    for step in steps {
        run.steps.push(step?);
    }
    // Merge commits are authored with the git-config identity; refuse before
    // the run is recorded or any repository is merged.
    crate::author::require_identity(run.steps.iter().map(|step| {
        (
            &step.repo_id,
            resolve_stored_path(root, &step.checkout_path),
        )
    }))?;
    write_json(&run_path, &run)?;

    apply_pending_merge_steps(root, &run_path, &mut run, target_plan.bundle_id().is_some())
}

fn apply_pending_merge_steps(
    root: &Path,
    run_path: &Path,
    run: &mut MergeRun,
    target_bundle_lock_held: bool,
) -> Result<()> {
    let mut failures = Vec::new();
    for index in 0..run.steps.len() {
        if run.steps[index].status != MergeStepStatus::Pending {
            continue;
        }

        let result = apply_merge_step(root, &mut run.steps[index], run.manual);
        run.updated_at = now_iso();
        match result {
            Ok(()) => {
                println!(
                    "{}: {} {} into {}",
                    out::repo(&run.steps[index].repo_id),
                    out::movement("merged"),
                    out::branch(&run.steps[index].source_ref),
                    out::branch(&run.steps[index].target)
                );
                write_json(run_path, run)?;
            }
            Err(MergeStepFailure::Conflict(message)) if run.manual => {
                run.status = MergeRunStatus::Conflicted;
                run.steps[index].status = MergeStepStatus::Conflicted;
                run.steps[index].message = Some(message);
                write_json(run_path, run)?;
                println!(
                    "{}: {} {}",
                    out::repo(&run.steps[index].repo_id),
                    out::danger("conflict"),
                    out::path(&run.steps[index].checkout_path)
                );
                advice::print(
                    root,
                    format!(
                        "resolve conflicts in {}, then run `knit merge --continue` or `knit merge --abort`.",
                        run.steps[index].checkout_path
                    ),
                );
                bail!(
                    "Merge stopped for manual conflict resolution. Resolve and commit in {}, then run `knit merge --continue`, or run `knit merge --abort`.",
                    run.steps[index].checkout_path
                );
            }
            Err(MergeStepFailure::Conflict(message)) => {
                run.steps[index].status = MergeStepStatus::Aborted;
                run.steps[index].message = Some(message.clone());
                rollback_merge_run(root, run)?;
                run.status = MergeRunStatus::Aborted;
                run.updated_at = now_iso();
                write_json(run_path, run)?;
                failures.push(format!("{}: {message}", run.steps[index].repo_id));
                break;
            }
            Err(MergeStepFailure::Fatal(error)) => {
                let message = format!("{error:#}");
                run.steps[index].status = MergeStepStatus::Aborted;
                run.steps[index].message = Some(message.clone());
                rollback_merge_run(root, run)?;
                run.status = MergeRunStatus::Aborted;
                run.updated_at = now_iso();
                write_json(run_path, run)?;
                failures.push(format!("{}: {message}", run.steps[index].repo_id));
                break;
            }
        }
    }

    if !failures.is_empty() {
        bail!(
            "Merge aborted and this run was rolled back:\n{}",
            failures.join("\n")
        );
    }

    if run
        .steps
        .iter()
        .all(|step| step.status == MergeStepStatus::Succeeded)
    {
        finalize_target_bundle(root, run, target_bundle_lock_held)?;
        if run.push_requested {
            if let Err(error) = push_merge_run_steps(root, run, &[], run.set_upstream) {
                run.status = MergeRunStatus::PushFailed;
                run.updated_at = now_iso();
                write_json(run_path, run)?;
                record_landed_bases(root, run);
                bail!("Merge succeeded locally, but push failed:\n{error:#}");
            }
        }
        settle_local_branches(root, run)?;
        run.status = MergeRunStatus::Succeeded;
        run.updated_at = now_iso();
        write_json(run_path, run)?;
        println!(
            "{} {} into {}",
            out::heading("Merged:"),
            out::branch(&run.source),
            out::branch(&run.into)
        );
        record_landed_bases(root, run);
    }

    Ok(())
}

/// After a run's branch-target steps all merged (and pushed, when asked), move
/// each repo's local `refs/heads/<target>` up to the merge where that is safe.
/// The managed checkout is detached, so nothing else moves the branch.
pub(super) fn settle_local_branches(root: &Path, run: &MergeRun) -> Result<()> {
    for step in &run.steps {
        if step.target_kind != MergeTargetKind::Branch {
            continue;
        }
        let Some(after_sha) = &step.after_sha else {
            continue;
        };
        settle_local_branch(
            Path::new(&step.repo_path),
            &step.repo_id,
            &step.target,
            after_sha,
            step.pushed_sha.as_deref() == Some(after_sha.as_str()),
            &resolve_stored_path(root, &step.checkout_path),
        )?;
    }
    Ok(())
}

/// Record the base commits this run put on its repositories' configured base
/// branches, so `knit log --all` lists them without a refresh. A step's merge
/// commit counts as on the remote base only once this run pushed exactly that
/// commit to `origin`; an unpushed merge shows up only for a repository whose
/// base ledger reads the local branch, and only if `settle_local_branch` could
/// move that branch. Recording never fails the merge.
pub(super) fn record_landed_bases(root: &Path, run: &MergeRun) {
    let landed = run
        .steps
        .iter()
        .filter(|step| {
            step.target_kind == MergeTargetKind::Branch && step.status == MergeStepStatus::Succeeded
        })
        .map(|step| crate::history::LandedBase {
            repo_id: step.repo_id.clone(),
            branch: step.target.clone(),
            revision: step.pushed_sha.clone().filter(|pushed| {
                step.after_sha.as_ref() == Some(pushed)
                    && step
                        .push_remote
                        .as_deref()
                        .is_none_or(|remote| remote == "origin")
            }),
        })
        .collect::<Vec<_>>();
    let bundle = run
        .source_bundle_id
        .as_deref()
        .and_then(|id| load_bundle(root, id).ok());
    crate::history::record_landed_base_commits_or_warn(root, bundle.as_ref(), &landed);
}

/// How one merge step failed. `Conflict` carries git's conflict report (text
/// is the honest shape there); `Fatal` keeps the full error chain so handlers
/// format it once, at the boundary where it is stored and shown.
enum MergeStepFailure {
    Conflict(String),
    Fatal(anyhow::Error),
}

fn apply_merge_step(
    root: &Path,
    step: &mut MergeRunStep,
    manual: bool,
) -> std::result::Result<(), MergeStepFailure> {
    let checkout = resolve_stored_path(root, &step.checkout_path);
    let status = git_output(&checkout, ["--no-optional-locks", "status", "--porcelain"])
        .map_err(MergeStepFailure::Fatal)?;
    if !status.trim().is_empty() {
        return Err(MergeStepFailure::Fatal(anyhow::anyhow!(
            "target checkout is not clean: {}",
            checkout.display()
        )));
    }

    let merge_result = git_output(
        &checkout,
        [
            OsString::from("merge"),
            OsString::from("--no-ff"),
            OsString::from("--no-edit"),
            OsString::from(&step.source_ref),
        ],
    );

    match merge_result {
        Ok(_) => {
            step.after_sha = Some(rev_parse(&checkout, "HEAD").map_err(MergeStepFailure::Fatal)?);
            step.status = MergeStepStatus::Succeeded;
            Ok(())
        }
        Err(error) if merge_in_progress(&checkout) || has_unmerged_paths(&checkout) => {
            if !manual {
                abort_merge_if_needed(&checkout);
                let _ = hard_reset(&checkout, &step.before_sha);
            }
            Err(MergeStepFailure::Conflict(format!("{error:#}")))
        }
        Err(error) => {
            abort_merge_if_needed(&checkout);
            let _ = hard_reset(&checkout, &step.before_sha);
            Err(MergeStepFailure::Fatal(error))
        }
    }
}

pub(super) fn continue_latest_merge(root: &Path) -> Result<()> {
    let (run_path, mut run) = latest_merge_run(root, &[MergeRunStatus::Conflicted])?;
    let _locks = acquire_run_locks(root, &run)?;
    let Some(index) = run
        .steps
        .iter()
        .position(|step| step.status == MergeStepStatus::Conflicted)
    else {
        bail!("Latest conflicted merge run has no conflicted step.");
    };

    let checkout = resolve_stored_path(root, &run.steps[index].checkout_path);
    if has_unmerged_paths(&checkout) {
        bail!(
            "{}: unresolved conflicts remain. Resolve them before running `knit merge --continue`.",
            run.steps[index].repo_id
        );
    }

    if merge_in_progress(&checkout) {
        git_output(&checkout, ["commit", "--no-edit"]).with_context(|| {
            format!(
                "{}: failed to commit resolved merge in {}",
                run.steps[index].repo_id,
                checkout.display()
            )
        })?;
    }

    let status = git_output(&checkout, ["--no-optional-locks", "status", "--porcelain"])?;
    if !status.trim().is_empty() {
        bail!(
            "{}: target checkout still has uncommitted changes. Commit or clean them before continuing.",
            run.steps[index].repo_id
        );
    }

    let after_sha = rev_parse(&checkout, "HEAD")?;
    if after_sha == run.steps[index].before_sha {
        bail!(
            "{}: HEAD did not move. Complete the merge commit before continuing.",
            run.steps[index].repo_id
        );
    }

    run.steps[index].after_sha = Some(after_sha);
    run.steps[index].status = MergeStepStatus::Succeeded;
    run.steps[index].message = None;
    println!(
        "{}: {} {} into {}",
        out::repo(&run.steps[index].repo_id),
        out::movement("resolved"),
        out::branch(&run.steps[index].source_ref),
        out::branch(&run.steps[index].target)
    );
    run.status = MergeRunStatus::Running;
    run.updated_at = now_iso();
    write_json(&run_path, &run)?;
    let target_bundle_lock_held = run.target_bundle_id.is_some();
    apply_pending_merge_steps(root, &run_path, &mut run, target_bundle_lock_held)
}

pub(super) fn abort_latest_merge(root: &Path) -> Result<()> {
    let (run_path, mut run) =
        latest_merge_run(root, &[MergeRunStatus::Conflicted, MergeRunStatus::Running])?;
    let _locks = acquire_run_locks(root, &run)?;
    rollback_merge_run(root, &mut run)?;
    run.status = MergeRunStatus::Aborted;
    run.updated_at = now_iso();
    write_json(&run_path, &run)?;
    println!("{} {}", out::heading("Aborted:"), out::branch(&run.id));
    Ok(())
}

fn rollback_merge_run(root: &Path, run: &mut MergeRun) -> Result<()> {
    for step in run.steps.iter_mut().rev() {
        if step.status == MergeStepStatus::Pending {
            continue;
        }
        let checkout = resolve_stored_path(root, &step.checkout_path);
        abort_merge_if_needed(&checkout);
        hard_reset(&checkout, &step.before_sha).with_context(|| {
            format!(
                "{}: failed to roll back {} to {}",
                step.repo_id,
                checkout.display(),
                step.before_sha
            )
        })?;
        step.after_sha = None;
        step.status = MergeStepStatus::Aborted;
    }
    Ok(())
}

fn prepare_merge_step(
    root: &Path,
    target: &TargetPlan,
    source_repo: &RepoEntry,
    source_ref: &str,
    fetch: bool,
) -> Result<MergeRunStep> {
    let checkout = match target {
        TargetPlan::Branch { branch, .. } => {
            prepare_branch_checkout(root, source_repo, branch, fetch)?
        }
        TargetPlan::Bundle { bundle, .. } => {
            let target_repo = bundle
                .repos
                .iter()
                .find(|repo| repo.id == source_repo.id)
                .with_context(|| {
                    format!(
                        "Target bundle {} does not include repo {}.",
                        bundle.id, source_repo.id
                    )
                })?;
            let checkout = checkout_path_for(root, target_repo).with_context(|| {
                format!(
                    "{}: target bundle checkout is not materialized. Run `knit bundle worktree --bundle {}`.",
                    target_repo.id, bundle.id
                )
            })?;
            ensure_checkout_on_branch(target_repo, &checkout)?;
            checkout
        }
    };

    ensure_ref_exists(&checkout, source_ref)
        .with_context(|| format!("{}: source ref {source_ref} was not found", source_repo.id))?;
    let status = git_output(&checkout, ["--no-optional-locks", "status", "--porcelain"])?;
    if !status.trim().is_empty() {
        bail!(
            "{}: target checkout is not clean at {}.",
            source_repo.id,
            checkout.display()
        );
    }
    let before_sha = rev_parse(&checkout, "HEAD")?;
    Ok(MergeRunStep {
        repo_id: source_repo.id.clone(),
        repo_path: source_repo.path.clone(),
        source_ref: source_ref.to_string(),
        target: target.step_target_for(&source_repo.id)?,
        target_kind: target.kind(),
        checkout_path: relative_path_for_storage(root, &checkout),
        before_sha,
        after_sha: None,
        status: MergeStepStatus::Pending,
        message: None,
        pushed_at: None,
        pushed_sha: None,
        push_remote: Some(destination_remote(source_repo).to_owned()),
    })
}

/// Merge one repo's feature branch into a branch target and push it, from a
/// managed `.knit/merge-worktrees/<branch>/<repo>/` checkout. This is the git
/// half of a merge run, exposed for callers that own their own run record —
/// landing a bundle into an environment merges branches this way instead of
/// spending the bundle's review objects on a stop it only passes through.
///
/// `expected_target` optionally pins the tip the merge was planned against
/// (the landing mergeability preflight records one). With a pin the fetched
/// target must equal it exactly — a drifted or rewound branch is refused,
/// never overwritten — and the push becomes a conditional update
/// (`--force-with-lease=<branch>:<expected>`), permitted only after the merge
/// result has been asserted to descend from the expected tip, so the update
/// strictly extends history. Without a pin the behavior is unchanged.
pub(crate) fn merge_branch_into_target(
    root: &Path,
    repo: &RepoEntry,
    source_ref: &str,
    source_branch: Option<&str>,
    branch: &str,
    push: bool,
    expected_target: Option<&str>,
) -> Result<BranchMergeOutcome> {
    let repo_root = PathBuf::from(&repo.path);
    // Refresh from origin when the destination lives there. A destination that
    // exists only locally still merges; one that exists nowhere is a
    // configuration mistake worth naming. With an expected tip the remote is
    // mandatory and its answer authoritative: a missing or unreachable remote
    // branch must fail, never fall back to a local branch that could silently
    // recreate a deleted remote. Without a pin the historical best-effort
    // behavior is unchanged.
    let expected_target = match expected_target {
        Some(expected) => {
            let tip =
                crate::git::remote_ref_sha(&repo_root, destination_remote(repo), &format!("refs/heads/{branch}"))
                    .map_err(|error| crate::commands::land::v2::KnownNoEffect(format!(
                        "{}: failed to read target origin/{branch} before merging: {error:#}. Reconcile the remote, then resume the landing run.",
                        repo.id
                    )))?;
            let Some(tip) = tip else {
                return Err(crate::commands::land::v2::KnownNoEffect(format!(
                    "{}: target branch {} is missing from origin; the landing preflight pinned {expected} there. Reconcile the remote, then resume the landing run.",
                    repo.id,
                    out::branch(branch)
                ))
                .into());
            };
            if tip != expected {
                return Err(crate::commands::land::v2::KnownNoEffect(format!(
                    "{}: target branch {} drifted since the landing preflight (expected {expected}, found {tip}); refusing to overwrite intervening work. Reconcile the branch, then resume the landing run.",
                    repo.id,
                    out::branch(branch)
                ))
                .into());
            }
            Some(expected)
        }
        None => None,
    };
    let on_origin = if expected_target.is_some() {
        true
    } else {
        crate::git::remote_ref_sha(&repo_root, destination_remote(repo), branch)
            .unwrap_or(None)
            .is_some()
    };
    if !on_origin && !branch_exists(&repo_root, branch) {
        bail!(
            "{}: destination branch {} does not exist locally or on origin. Create it before landing there, for example `git branch {branch} origin/{}` and `git push -u origin {branch}`.",
            repo.id,
            out::branch(branch),
            repo.base_branch
        );
    }
    // No source merge or push has happened while preparing the checkout.
    // Guarded runs can safely retry a failed target fetch on resume.
    let checkout = prepare_branch_checkout(root, repo, branch, on_origin).map_err(|error| {
        if expected_target.is_some() {
            crate::commands::land::v2::KnownNoEffect(format!(
                "{}: failed to prepare target origin/{branch} before merging: {error:#}. Reconcile the remote or checkout, then resume the landing run.",
                repo.id
            )).into()
        } else {
            error
        }
    })?;
    // Expected-target guard: immediately after the fetch and before any
    // local mutation, the fresh tip must still be the tip this merge was
    // planned against.
    if let Some(expected) = expected_target {
        let fetched = if on_origin {
            crate::git::ref_commit_sha(&repo_root, &target_ref(repo, branch))?
        } else {
            crate::git::ref_commit_sha(&repo_root, &format!("refs/heads/{branch}"))?
        };
        let Some(fetched) = fetched else {
            return Err(crate::commands::land::v2::KnownNoEffect(format!(
                "{}: target branch {} vanished from origin while landing",
                repo.id,
                out::branch(branch)
            ))
            .into());
        };
        if fetched != expected {
            return Err(crate::commands::land::v2::KnownNoEffect(format!(
                "{}: target branch {} drifted since the landing preflight (expected {expected}, found {fetched}); refusing to overwrite intervening work. Reconcile the branch, then resume the landing run.",
                repo.id,
                out::branch(branch)
            ))
            .into());
        }
    }
    if crate::contribution::configured(repo) && !ref_exists(&checkout, source_ref) {
        let remote = crate::contribution::source(repo).context("missing source remote")?;
        git_output(
            &checkout,
            [
                "fetch",
                "--no-tags",
                remote,
                source_branch.unwrap_or(source_ref),
            ],
        )?;
    }
    ensure_ref_exists(&checkout, source_ref)
        .with_context(|| format!("{}: source ref {source_ref} was not found", repo.id))?;
    let status = git_output(&checkout, ["--no-optional-locks", "status", "--porcelain"])?;
    if !status.trim().is_empty() {
        bail!(
            "{}: merge checkout is not clean at {}.",
            repo.id,
            checkout.display()
        );
    }
    let before_sha = rev_parse(&checkout, "HEAD")?;
    if is_ancestor(&checkout, source_ref, "HEAD") {
        // Already contained: a repeated landing into the same environment is a
        // no-op rather than an empty merge commit.
        return Ok(BranchMergeOutcome {
            after_sha: before_sha,
            merged: false,
        });
    }

    let mut merge_args = vec![
        OsString::from("merge"),
        OsString::from("--no-ff"),
        OsString::from("--no-edit"),
    ];
    if let Some(name) = source_branch {
        merge_args.push(OsString::from("--message"));
        merge_args.push(OsString::from(crate::git::branch_merge_message(
            &checkout, source_ref, name, branch,
        )?));
    }
    merge_args.push(OsString::from(source_ref));
    let merge_result = git_output(&checkout, merge_args);
    if let Err(error) = merge_result {
        let conflicted = merge_in_progress(&checkout) || has_unmerged_paths(&checkout);
        abort_merge_if_needed(&checkout);
        let _ = hard_reset(&checkout, &before_sha);
        if conflicted {
            bail!(
                "{}: {source_ref} conflicts with {branch}. Merge {branch} into the feature branch first (`knit land update`), then land again. Details: {error:#}",
                repo.id
            );
        }
        return Err(error);
    }
    let after_sha = rev_parse(&checkout, "HEAD")?;

    if push {
        // The managed checkout is detached, so the merge is pushed from HEAD
        // straight to the branch on origin. With an expected tip the push is
        // a conditional update: only after asserting the merge result
        // descends from that tip, so the lease can never rewrite history.
        let mut push_args = vec![OsString::from("push")];
        if let Some(expected) = expected_target {
            if !is_ancestor(&checkout, expected, &after_sha) {
                bail!(
                    "{}: merge result {after_sha} is not a descendant of the expected target {expected} of {}; refusing the conditional update",
                    repo.id,
                    out::branch(branch)
                );
            }
            push_args.push(OsString::from(format!(
                "--force-with-lease=refs/heads/{branch}:{expected}"
            )));
        }
        push_args.push(OsString::from(destination_remote(repo)));
        push_args.push(OsString::from(format!("HEAD:refs/heads/{branch}")));
        let push_result = git_output(&checkout, push_args);
        if let Err(error) = push_result {
            // Undo the local merge. Leaving it in place would make the next
            // attempt's fast-forward from origin/<branch> refuse the checkout
            // for "local commits not in origin", blaming the user for a merge
            // commit Knit made. Back on the fetched tip, a retry fetches the
            // branch's new tip, merges again and pushes.
            hard_reset(&checkout, &before_sha).with_context(|| {
                format!(
                    "{}: failed to push origin/{branch} ({error:#}) and then failed to undo the local merge in {}",
                    repo.id,
                    checkout.display()
                )
            })?;
            bail!(
                "{}: failed to push origin/{branch}: {error:#}. The local merge was undone; run `knit land resume` to fetch the branch's new tip, merge again and push.",
                repo.id
            );
        }
    }
    settle_local_branch(&repo_root, &repo.id, branch, &after_sha, push, &checkout)?;

    Ok(BranchMergeOutcome {
        after_sha,
        merged: true,
    })
}

/// What one branch merge did, for the caller's own run record.
pub(crate) struct BranchMergeOutcome {
    pub(crate) after_sha: String,
    /// False when the target already contained the source ref.
    pub(crate) merged: bool,
}

/// Create or reuse the managed `.knit/merge-worktrees/<branch>/<repo>/`
/// checkout for a branch target. It is always a detached checkout: Knit
/// merges there and pushes `HEAD:refs/heads/<branch>`, so it never needs to
/// own the branch and never runs inside the user's source checkout, whatever
/// branch that checkout sits on. When fetching, the checkout starts from (or
/// is fast-forwarded to) `origin/<branch>`; otherwise it starts from the
/// local branch, falling back to the cached `origin/<branch>`.
fn prepare_branch_checkout(
    root: &Path,
    repo: &RepoEntry,
    branch: &str,
    fetch: bool,
) -> Result<PathBuf> {
    let fetch = fetch || crate::contribution::configured(repo);
    let repo_root = PathBuf::from(&repo.path);
    if fetch {
        fetch_target_branch(&repo_root, repo, branch)?;
    }
    let worktree_path = root
        .join(".knit/merge-worktrees")
        .join(slugify(branch))
        .join(&repo.id);

    if worktree_path.exists() {
        if !is_git_worktree(&worktree_path) {
            bail!(
                "{}: {} exists but is not a git worktree.",
                repo.id,
                worktree_path.display()
            );
        }
        match current_branch(&worktree_path)?.as_deref() {
            None => {}
            Some(current) if current == branch => {
                // A checkout from before managed checkouts were detached still
                // holds the branch. Detach it in place so the branch is free
                // for the user again; HEAD stays where it is.
                git_output(&worktree_path, ["checkout", "--detach"]).with_context(|| {
                    format!(
                        "{}: failed to detach merge checkout {}",
                        repo.id,
                        worktree_path.display()
                    )
                })?;
            }
            Some(current) => bail!(
                "{}: merge checkout {} is on {}, expected a detached checkout of {}. Remove it with `git worktree remove` and retry.",
                repo.id,
                worktree_path.display(),
                out::branch(current),
                out::branch(branch)
            ),
        }
        if fetch {
            fast_forward_target(&worktree_path, repo, branch)?;
        } else if branch_exists(&repo_root, branch) {
            fast_forward_to_local_branch(&worktree_path, &repo.id, branch)?;
        }
        return Ok(worktree_path);
    }

    if let Some(parent) = worktree_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let start_ref = if fetch {
        target_ref(repo, branch)
    } else {
        resolve_base_ref(&repo_root, branch)
    };
    if !ref_exists(&repo_root, &start_ref) {
        bail!(
            "{}: target branch {} does not exist locally or as origin/{}.",
            repo.id,
            out::branch(branch),
            branch
        );
    }
    git_output(
        &repo_root,
        [
            OsString::from("worktree"),
            OsString::from("add"),
            OsString::from("--detach"),
            worktree_path.as_os_str().to_os_string(),
            OsString::from(start_ref),
        ],
    )
    .with_context(|| format!("{}: failed to create merge worktree for {branch}", repo.id))?;
    Ok(worktree_path)
}

fn fetch_target_branch(repo_root: &Path, repo: &RepoEntry, branch: &str) -> Result<()> {
    let repo_id = &repo.id;
    let refspec = format!("+refs/heads/{branch}:{}", target_ref(repo, branch));
    git_output(
        repo_root,
        ["fetch", destination_remote(repo), refspec.as_str()],
    )
    .with_context(|| format!("{repo_id}: failed to fetch origin/{branch}"))?;
    Ok(())
}

/// Put the detached managed checkout on the freshly fetched `origin/<branch>`.
/// A checkout ahead of origin holds a merge Knit made and never pushed; that
/// is named rather than discarded.
fn fast_forward_target(checkout: &Path, repo: &RepoEntry, branch: &str) -> Result<()> {
    let repo_id = &repo.id;
    let remote = target_ref(repo, branch);
    let head = rev_parse(checkout, "HEAD")?;
    let fetched = rev_parse(checkout, &remote)?;
    if head != fetched {
        if !is_ancestor(checkout, &head, &fetched) {
            bail!(
                "{repo_id}: merge checkout {} has commits not in origin/{branch}. Push them with `knit merge push` or remove the checkout with `git worktree remove`.",
                checkout.display()
            );
        }
        git_output(checkout, ["reset", "--hard", remote.as_str()]).with_context(|| {
            format!("{repo_id}: failed to fast-forward merge checkout to origin/{branch}")
        })?;
    }
    Ok(())
}

/// Without a fetch, pick up work the user put on the local branch since the
/// managed checkout last merged. Only a fast-forward: a checkout that is
/// ahead of the local branch (an earlier merge the branch could not take) is
/// left where it is.
fn fast_forward_to_local_branch(checkout: &Path, repo_id: &str, branch: &str) -> Result<()> {
    let local = format!("refs/heads/{branch}");
    let head = rev_parse(checkout, "HEAD")?;
    let target = rev_parse(checkout, &local)?;
    if head != target && is_ancestor(checkout, &head, &target) {
        git_output(checkout, ["reset", "--hard", local.as_str()]).with_context(|| {
            format!("{repo_id}: failed to fast-forward merge checkout to local {branch}")
        })?;
    }
    Ok(())
}

fn resolve_source_plan(root: &Path, source: &str) -> Result<SourcePlan> {
    let source_id = slugify(source);
    if bundle_exists(root, &source_id) {
        let bundle = load_bundle(root, &source_id)?;
        if bundle.repos.is_empty() {
            bail!("Source bundle {} has no repos.", out::repo(&source_id));
        }
        let refs_by_repo = bundle
            .repos
            .iter()
            .map(|repo| {
                let feature_branch = repo.feature_branch.clone().with_context(|| {
                    format!(
                        "{}: source bundle has no feature branch. Run `knit bundle worktree --bundle {}`.",
                        repo.id, bundle.id
                    )
                })?;
                Ok((repo.id.clone(), feature_branch))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        return Ok(SourcePlan {
            label: bundle.id.clone(),
            bundle_id: Some(bundle.id.clone()),
            repos: bundle.repos,
            refs_by_repo,
        });
    }

    let active = load_active_bundle()?;
    if active.bundle.repos.is_empty() {
        bail!("The resolved bundle has no repos to apply source ref {source} across.");
    }
    let refs_by_repo = active
        .bundle
        .repos
        .iter()
        .map(|repo| (repo.id.clone(), source.to_string()))
        .collect();
    Ok(SourcePlan {
        label: source.to_string(),
        bundle_id: None,
        repos: active.bundle.repos,
        refs_by_repo,
    })
}

fn resolve_target_plan(root: &Path, into: &str) -> Result<TargetPlan> {
    let target_id = slugify(into);
    if bundle_exists(root, &target_id) {
        let path = bundle_path(root, &target_id);
        let bundle: ChangeGroup = read_json(&path)?;
        return Ok(TargetPlan::Bundle {
            label: bundle.id.clone(),
            bundle_id: bundle.id.clone(),
            bundle,
        });
    }

    Ok(TargetPlan::Branch {
        label: into.to_string(),
        branch: into.to_string(),
    })
}

fn finalize_target_bundle(
    root: &Path,
    run: &mut MergeRun,
    target_bundle_lock_held: bool,
) -> Result<()> {
    let Some(target_bundle_id) = &run.target_bundle_id else {
        return Ok(());
    };
    if run.target_node_id.is_some() {
        return Ok(());
    }
    let _lock = if target_bundle_lock_held {
        None
    } else {
        Some(acquire_named_lock(root, target_bundle_id)?)
    };
    let target_path = bundle_path(root, target_bundle_id);
    let mut bundle: ChangeGroup = read_json(&target_path)?;
    let mut changes = Vec::new();
    for step in &run.steps {
        let Some(after_sha) = &step.after_sha else {
            continue;
        };
        let checkout = resolve_stored_path(root, &step.checkout_path);
        let commits = rev_list(&checkout, &step.before_sha, after_sha).with_context(|| {
            format!(
                "{}: merged but failed to list commits {}..{} for the bundle ledger",
                step.repo_id, step.before_sha, after_sha
            )
        })?;
        if let Some(repo) = bundle.repos.iter_mut().find(|repo| repo.id == step.repo_id) {
            repo.head_sha = Some(after_sha.clone());
        }
        changes.push(RepoChange {
            base_before_sha: None,
            base_after_sha: None,
            repo_id: step.repo_id.clone(),
            movement: Movement::Advanced,
            before_sha: Some(step.before_sha.clone()),
            after_sha: after_sha.clone(),
            commit_details: commit_details(&checkout, &commits),
            commits,
            dropped_commits: Vec::new(),
        });
    }
    if changes.is_empty() {
        return Ok(());
    }
    let now = now_iso();
    let node_id = node_id("merge");
    bundle.nodes.push(BundleNode::git_observed(
        node_id.clone(),
        now.clone(),
        changes,
    ));
    bundle.head_node_id = bundle.nodes.last().map(|node| node.id.clone());
    bundle.updated_at = now;
    write_json(&target_path, &bundle)?;
    run.target_node_id = Some(node_id);
    Ok(())
}
