use crate::checkout::{checkout_dir, ensure_expected_branch, ensure_mutable_checkouts};
use crate::git::{commit_author, commit_details, git_output, git_output_optional, rev_parse};
use crate::ids::{commit_group_id, short_sha};
use crate::model::{
    BundleNode, CommitAuthor, CommitDetail, CommitGroup, CommitRef, Movement, RepoChange, RepoEntry,
};
use crate::output as out;
use crate::status::has_staged_changes;
use crate::store::{
    load_active_bundle_for_update, load_effective_config, save_active_bundle, ActiveBundle,
};
use crate::time::now_iso;
use crate::tracking::{behind_note, detect_behind_checkouts, sync_note, sync_observed_changes};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

mod report;

pub fn commit_staged(
    message: &str,
    stage_first: bool,
    selectors: &[String],
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        return preview_commit(stage_first, selectors);
    }
    let mut active = load_active_bundle_for_update()?;
    crate::commands::handoff::warn_elsewhere(&active.bundle);
    let selection = selected_repo_indexes(&active, selectors)?;
    commit_selected(&mut active, message, stage_first, selection.as_deref()).map(|_| ())
}

pub(crate) fn commit_active(
    active: &mut ActiveBundle,
    message: &str,
    stage_first: bool,
) -> Result<String> {
    commit_selected(active, message, stage_first, None)
}

/// `selection` holds the indexes of the repos named on the command line;
/// `None` covers every repo of the bundle. Unselected checkouts are neither
/// staged nor committed, and get no entry in the commit group.
fn commit_selected(
    active: &mut ActiveBundle,
    message: &str,
    stage_first: bool,
    selection: Option<&[usize]>,
) -> Result<String> {
    ensure_mutable_checkouts(active)?;
    let observed = sync_observed_changes(active)?;
    for change in &observed {
        crate::human!(
            "{}: {}",
            out::repo(&change.repo_id),
            out::warn(sync_note(change))
        );
    }
    // Committing on a checkout that is behind forks the branch from commits
    // made elsewhere. Git allows it, so this only warns.
    for checkout in &detect_behind_checkouts(active)? {
        crate::human!(
            "{}: {}",
            out::repo(&checkout.repo_id),
            out::warn(behind_note(checkout))
        );
    }

    print_commit_plan(&commit_plan(active, selection, stage_first)?, stage_first);
    if stage_first {
        stage_all_tracked(active, selection)?;
    }
    let repos_to_commit = repos_with_staged_changes(active, selection)?;

    if repos_to_commit.is_empty() {
        report::print_not_committed(active, selection, &repos_to_commit);
        if !observed.is_empty() {
            save_active_bundle(active)?;
        }
        bail!(no_changes_message(selection));
    }
    preflight_identity(&repos_to_commit)?;

    let group_id = commit_group_id();
    let created_at = now_iso();
    let config = load_effective_config(&active.root)?;
    let commit_message = if config.stealth_enabled() {
        message.to_string()
    } else {
        format!(
            "{message}\n\nKnit-Group: {group_id}\nKnit-Bundle: {}",
            active.bundle.id
        )
    };
    let mut commits = Vec::new();
    let mut repo_changes = Vec::new();

    let results: Vec<(String, Result<CommitOutcome>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = repos_to_commit
            .iter()
            .map(|target| {
                let target = target.clone();
                let repo_id = target.repo_id.clone();
                let message = commit_message.clone();
                scope.spawn(move || (repo_id, run_commit(&target, &message)))
            })
            .collect();

        handles
            .into_iter()
            .map(|handle| handle.join().expect("commit worker thread panicked"))
            .collect()
    });

    let mut failures = Vec::new();
    let mut group_author: Option<CommitAuthor> = None;
    for (repo_id, result) in results {
        match result {
            Ok(outcome) => {
                crate::human!(
                    "{}: {} {}",
                    out::repo(&repo_id),
                    out::movement("committed"),
                    out::sha(short_sha(&outcome.sha))
                );
                report::print_committed(&outcome.report);
                group_author.get_or_insert_with(|| outcome.author.clone());
                commits.push(CommitRef {
                    repo_id: repo_id.clone(),
                    sha: outcome.sha.clone(),
                });
                repo_changes.push(RepoChange {
                    base_before_sha: None,
                    base_after_sha: None,
                    repo_id,
                    movement: Movement::Advanced,
                    before_sha: Some(outcome.before_sha),
                    after_sha: outcome.sha.clone(),
                    commits: vec![outcome.sha.clone()],
                    dropped_commits: Vec::new(),
                    commit_details: outcome
                        .detail
                        .map(|detail| BTreeMap::from([(outcome.sha.clone(), detail)]))
                        .unwrap_or_default(),
                });
                active.bundle.repos[outcome.repo_index].head_sha = Some(outcome.sha);
            }
            Err(error) => {
                crate::human!("{}: {}", out::repo(&repo_id), out::danger("commit failed"));
                failures.push(format!("{repo_id}: {error:#}"));
            }
        }
    }

    if commits.is_empty() {
        bail!("commit failed:\n{}", failures.join("\n"));
    }

    active.bundle.commit_groups.push(CommitGroup {
        id: group_id.clone(),
        message: message.to_string(),
        created_at: created_at.clone(),
        commits: commits.clone(),
        author: group_author,
    });
    active.bundle.nodes.push(BundleNode::commit_group(
        group_id.clone(),
        created_at,
        message.to_string(),
        commits,
        repo_changes,
    ));
    active.bundle.head_node_id = active.bundle.nodes.last().map(|node| node.id.clone());
    active.bundle.updated_at = now_iso();
    save_active_bundle(active)?;

    report::print_not_committed(active, selection, &repos_to_commit);
    crate::human!(
        "{} {}",
        out::heading("Recorded commit group"),
        out::node(&group_id)
    );
    if !failures.is_empty() {
        bail!(
            "Recorded successful commits in {group_id}; retry remaining repositories:\n{}",
            failures.join("\n")
        );
    }
    Ok(group_id)
}

struct CommitOutcome {
    repo_index: usize,
    before_sha: String,
    sha: String,
    author: CommitAuthor,
    detail: Option<CommitDetail>,
    report: report::Committed,
}

fn run_commit(target: &CommitTarget, commit_message: &str) -> Result<CommitOutcome> {
    git_output(
        &target.worktree_abs,
        [
            OsString::from("commit"),
            OsString::from("-m"),
            OsString::from(commit_message),
        ],
    )
    .with_context(|| format!("{}: git commit failed", target.repo_id))?;
    let sha = rev_parse(&target.worktree_abs, "HEAD")
        .with_context(|| format!("{}: failed to read commit sha", target.repo_id))?;
    let author = commit_author(&target.worktree_abs, &sha)
        .with_context(|| format!("{}: failed to read commit author", target.repo_id))?;
    let detail = commit_details(&target.worktree_abs, std::slice::from_ref(&sha)).remove(&sha);
    let report = report::committed(&target.worktree_abs, &target.before_sha, &sha);
    Ok(CommitOutcome {
        repo_index: target.repo_index,
        before_sha: target.before_sha.clone(),
        sha,
        author,
        detail,
        report,
    })
}

/// Refuse before any repository is committed when one of them has no git
/// identity, so git never invents one and no commit group is left partial.
fn preflight_identity(targets: &[CommitTarget]) -> Result<()> {
    crate::author::require_identity(
        targets
            .iter()
            .map(|target| (&target.repo_id, &target.worktree_abs)),
    )
}

fn stage_all_tracked(active: &ActiveBundle, selection: Option<&[usize]>) -> Result<()> {
    let targets = worktree_targets(active, selection)?;
    if targets.is_empty() {
        return Ok(());
    }

    let failures: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|target| {
                let repo_id = target.repo_id.clone();
                let worktree_abs = target.worktree_abs.clone();
                scope.spawn(move || {
                    git_output(&worktree_abs, ["add", "-A"])
                        .with_context(|| format!("{repo_id}: failed to stage changes"))
                        .map_err(|error| format!("{error:#}"))
                })
            })
            .collect();

        handles
            .into_iter()
            .filter_map(|handle| handle.join().expect("stage worker thread panicked").err())
            .collect()
    });

    if !failures.is_empty() {
        bail!("stage failed:\n{}", failures.join("\n"));
    }

    Ok(())
}

#[derive(Clone)]
struct CommitTarget {
    repo_index: usize,
    repo_id: String,
    worktree_abs: PathBuf,
    before_sha: String,
}

struct WorktreeTarget {
    repo_id: String,
    worktree_abs: PathBuf,
}

fn worktree_targets(
    active: &ActiveBundle,
    selection: Option<&[usize]>,
) -> Result<Vec<WorktreeTarget>> {
    let mut targets = Vec::new();
    for (repo_index, repo) in active.bundle.repos.iter().enumerate() {
        if !is_selected(selection, repo_index) {
            continue;
        }
        let Some(worktree_abs) = checkout_dir(active, repo) else {
            continue;
        };
        ensure_expected_branch(repo, &worktree_abs)?;
        targets.push(WorktreeTarget {
            repo_id: repo.id.clone(),
            worktree_abs,
        });
    }
    Ok(targets)
}

fn repos_with_staged_changes(
    active: &ActiveBundle,
    selection: Option<&[usize]>,
) -> Result<Vec<CommitTarget>> {
    let candidates: Vec<(usize, PathBuf)> = active
        .bundle
        .repos
        .iter()
        .enumerate()
        .filter(|(repo_index, _)| is_selected(selection, *repo_index))
        .filter_map(|(repo_index, repo)| {
            checkout_dir(active, repo).map(|worktree_abs| (repo_index, worktree_abs))
        })
        .collect();

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let results: Vec<Result<Option<CommitTarget>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .iter()
            .map(|(repo_index, worktree_abs)| {
                let repo_index = *repo_index;
                let worktree_abs = worktree_abs.clone();
                scope.spawn(move || {
                    let repo = &active.bundle.repos[repo_index];
                    scan_staged_changes(repo_index, repo, &worktree_abs)
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|handle| handle.join().expect("scan worker thread panicked"))
            .collect()
    });

    let mut repos_to_commit = Vec::new();
    for result in results {
        if let Some(target) = result? {
            repos_to_commit.push(target);
        }
    }
    repos_to_commit.sort_by_key(|target| target.repo_index);
    Ok(repos_to_commit)
}

fn scan_staged_changes(
    repo_index: usize,
    repo: &RepoEntry,
    worktree_abs: &Path,
) -> Result<Option<CommitTarget>> {
    ensure_expected_branch(repo, worktree_abs)?;
    let short_status = git_output(worktree_abs, ["status", "--short"])?;
    let merge_in_progress =
        git_output_optional(worktree_abs, ["rev-parse", "-q", "--verify", "MERGE_HEAD"])?.is_some();
    if !has_staged_changes(&short_status) && !merge_in_progress {
        return Ok(None);
    }
    let before_sha = rev_parse(worktree_abs, "HEAD")
        .with_context(|| format!("{}: failed to read current HEAD", repo.id))?;
    Ok(Some(CommitTarget {
        repo_index,
        repo_id: repo.id.clone(),
        worktree_abs: worktree_abs.to_path_buf(),
        before_sha,
    }))
}

/// Resolves the repos named on the command line. `None` means none were
/// named, so the commit covers every repo of the bundle. Resolution happens
/// before anything is staged, so an unknown selector changes nothing.
fn selected_repo_indexes(
    active: &ActiveBundle,
    selectors: &[String],
) -> Result<Option<Vec<usize>>> {
    if selectors.is_empty() {
        return Ok(None);
    }
    let unknown = selectors.iter().find(|selector| {
        !active
            .bundle
            .repos
            .iter()
            .any(|repo| crate::repo_selectors::repo_matches(active, repo, selector))
    });
    if let Some(selector) = unknown {
        let tracked: Vec<&str> = active
            .bundle
            .repos
            .iter()
            .map(|repo| repo.id.as_str())
            .collect();
        let tracked = if tracked.is_empty() {
            "no repos".to_string()
        } else {
            tracked.join(", ")
        };
        bail!(
            "No tracked repo matched `{selector}`; this bundle tracks {tracked}. Nothing was staged or committed. To commit single files, stage them with `knit add <repo> <path>`, then run `knit commit -m <message>`."
        );
    }
    crate::repo_selectors::resolve_repo_indexes(active, selectors, false).map(Some)
}

fn is_selected(selection: Option<&[usize]>, repo_index: usize) -> bool {
    selection.is_none_or(|indexes| indexes.contains(&repo_index))
}

fn no_changes_message(selection: Option<&[usize]>) -> &'static str {
    if selection.is_some() {
        "No staged changes found in the selected checkouts."
    } else {
        "No staged changes found in tracked checkouts."
    }
}

/// What one repo is about to commit, read before anything is staged.
enum PlannedCommit {
    Files {
        repo_id: String,
        files: usize,
        merge_in_progress: bool,
    },
    /// A named repo with nothing to commit.
    Nothing { repo_id: String },
    /// A named repo without a checkout in this workspace.
    NoCheckout { repo_id: String },
}

/// Reads, without changing anything, what `knit commit` would commit in each
/// selected repo: the staged files, or with `--all` every changed file that
/// `git add -A` would stage. Repos with nothing to commit are listed only
/// when they were named.
fn commit_plan(
    active: &ActiveBundle,
    selection: Option<&[usize]>,
    stage_first: bool,
) -> Result<Vec<PlannedCommit>> {
    let named = selection.is_some();
    let candidates: Vec<(&RepoEntry, Option<PathBuf>)> = active
        .bundle
        .repos
        .iter()
        .enumerate()
        .filter(|(repo_index, _)| is_selected(selection, *repo_index))
        .map(|(_, repo)| (repo, checkout_dir(active, repo)))
        .collect();
    let results: Vec<Result<Option<PlannedCommit>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .iter()
            .map(|(repo, worktree_abs)| {
                scope.spawn(move || {
                    let repo_id = repo.id.clone();
                    let Some(worktree_abs) = worktree_abs else {
                        return Ok(named.then_some(PlannedCommit::NoCheckout { repo_id }));
                    };
                    let files = count_files_to_commit(repo, worktree_abs, stage_first)?;
                    let merge_in_progress = git_output_optional(
                        worktree_abs,
                        ["rev-parse", "-q", "--verify", "MERGE_HEAD"],
                    )?
                    .is_some();
                    if files == 0 && !merge_in_progress {
                        return Ok(named.then_some(PlannedCommit::Nothing { repo_id }));
                    }
                    Ok(Some(PlannedCommit::Files {
                        repo_id,
                        files,
                        merge_in_progress,
                    }))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("plan worker thread panicked"))
            .collect()
    });
    let mut plan = Vec::new();
    for result in results {
        plan.extend(result?);
    }
    Ok(plan)
}

/// Staged files, or with `--all` every path `git add -A` would stage:
/// changed, deleted and untracked files that are not ignored.
fn count_files_to_commit(
    repo: &RepoEntry,
    worktree_abs: &Path,
    stage_first: bool,
) -> Result<usize> {
    ensure_expected_branch(repo, worktree_abs)?;
    if stage_first {
        let status = git_output(
            worktree_abs,
            ["status", "--porcelain", "--untracked-files=all"],
        )?;
        return Ok(status.lines().filter(|line| !line.is_empty()).count());
    }
    let status = git_output(
        worktree_abs,
        ["status", "--porcelain", "--untracked-files=no"],
    )?;
    Ok(status
        .lines()
        .filter(|line| !matches!(line.as_bytes().first(), None | Some(b' ' | b'?' | b'!')))
        .count())
}

fn print_commit_plan(plan: &[PlannedCommit], stage_first: bool) {
    for entry in plan {
        match entry {
            PlannedCommit::Files {
                repo_id,
                files,
                merge_in_progress,
            } => {
                let noun = if *files == 1 { "file" } else { "files" };
                let what = match (*files, stage_first) {
                    (0, _) => "will commit the merge in progress".to_string(),
                    (_, true) => format!("will stage and commit {files} {noun}"),
                    (_, false) => format!("will commit {files} staged {noun}"),
                };
                let merge = if *merge_in_progress && *files > 0 {
                    " and the merge in progress"
                } else {
                    ""
                };
                crate::human!("{}: {what}{merge}", out::repo(repo_id));
            }
            PlannedCommit::Nothing { repo_id } => {
                crate::human!(
                    "{}: {}",
                    out::repo(repo_id),
                    out::muted("nothing to commit")
                );
            }
            PlannedCommit::NoCheckout { repo_id } => {
                crate::human!("{}: {}", out::repo(repo_id), out::muted("no checkout"));
            }
        }
    }
}

/// `knit commit --dry-run`: the same list a real commit prints first, read
/// without taking the bundle lock, staging, committing or recording anything.
fn preview_commit(stage_first: bool, selectors: &[String]) -> Result<()> {
    let active = crate::store::load_active_bundle()?;
    let selection = selected_repo_indexes(&active, selectors)?;
    ensure_mutable_checkouts(&active)?;
    let plan = commit_plan(&active, selection.as_deref(), stage_first)?;
    print_commit_plan(&plan, stage_first);
    if !plan
        .iter()
        .any(|entry| matches!(entry, PlannedCommit::Files { .. }))
    {
        crate::human!("{}", no_changes_message(selection.as_deref()));
    }
    crate::human!(
        "{}",
        out::muted("Dry run: nothing was staged or committed.")
    );
    Ok(())
}
