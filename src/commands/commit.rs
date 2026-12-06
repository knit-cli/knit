use crate::checkout::{checkout_dir, ensure_expected_branch, ensure_mutable_checkouts};
use crate::git::{git_output, git_output_with_env};
use crate::ids::{commit_group_id, short_sha};
use crate::model::{
    BundleNode, CommitAuthor, CommitDetail, CommitGroup, CommitRef, Movement, RepoChange, RepoEntry,
};
use crate::output as out;
use crate::status::{has_staged_changes, RepoSnapshot};
use crate::store::{
    load_active_bundle_for_update, load_effective_config, save_active_bundle, ActiveBundle,
};
use crate::time::now_iso;
use crate::tracking::{behind_note, behind_summary, sync_note, sync_observed_changes_and_behind};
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
    let (observed, behind) = sync_observed_changes_and_behind(active, None)?;
    for change in &observed {
        crate::human!(
            "{}: {}",
            out::repo(&change.repo_id),
            out::warn(sync_note(change))
        );
    }

    print_commit_plan(&commit_plan(active, selection, stage_first)?, stage_first);
    if stage_first {
        stage_all_tracked(active, selection)?;
    }
    let repos_to_commit = repos_with_staged_changes(active, selection)?;
    // Committing on a checkout that is behind forks the branch from commits
    // made elsewhere. Git allows it, so this only warns.
    for checkout in &behind {
        let note = if repos_to_commit
            .iter()
            .any(|target| target.repo_id == checkout.repo_id)
        {
            format!(
                "{}; this commit goes on the older head. Before pushing, run `knit pull --feature --rebase {}` to replay it on the recorded commits",
                behind_summary(checkout),
                checkout.repo_id
            )
        } else {
            behind_note(checkout)
        };
        crate::human!("{}: {}", out::repo(&checkout.repo_id), out::warn(note));
    }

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

    let results = crate::parallel::fan_out(
        &repos_to_commit,
        crate::parallel::local_jobs()?,
        |target| target.repo_id.clone(),
        |target| run_commit(target, &commit_message),
        |target, result| match result {
            Ok(outcome) => {
                crate::human!(
                    "{}: {} {}",
                    out::repo(&target.repo_id),
                    out::movement("committed"),
                    out::sha(short_sha(&outcome.sha))
                );
                report::print_committed(&outcome.report);
            }
            Err(_) => {
                crate::human!(
                    "{}: {}",
                    out::repo(&target.repo_id),
                    out::danger("commit failed")
                );
            }
        },
    );

    let mut failures = Vec::new();
    let mut group_author: Option<CommitAuthor> = None;
    for (target, result) in repos_to_commit.iter().zip(results) {
        let repo_id = target.repo_id.clone();
        match result {
            Ok(outcome) => {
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
            Err(error) => failures.push(format!("{repo_id}: {error:#}")),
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
    let (sha, author, detail) = new_commit(&target.worktree_abs)
        .with_context(|| format!("{}: failed to read the new commit", target.repo_id))?;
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

/// The commit just made: its sha, author, and the subject and author date the
/// ledger records, read in one git call.
fn new_commit(worktree: &Path) -> Result<(String, CommitAuthor, Option<CommitDetail>)> {
    // Author dates are pinned to UTC in the ledger's form, as `commit_details` does.
    let output = git_output_with_env(
        worktree,
        [
            "show",
            "-s",
            "--date=format-local:%Y-%m-%dT%H:%M:%SZ",
            "--format=%H%x00%an%x00%ae%x00%ad%x00%s",
            "HEAD",
        ],
        &[("TZ", "UTC")],
    )?;
    let mut fields = output.trim_end_matches('\n').split('\0');
    let mut next = || fields.next().unwrap_or_default().to_string();
    let (sha, name, email, authored_at, subject) = (next(), next(), next(), next(), next());
    if sha.is_empty() {
        bail!("git show printed no commit");
    }
    Ok((
        sha,
        CommitAuthor { name, email },
        Some(CommitDetail {
            subject,
            authored_at,
        }),
    ))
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

    let failures: Vec<String> = crate::parallel::fan_out(
        &targets,
        crate::parallel::local_jobs()?,
        |target| target.repo_id.clone(),
        |target| {
            git_output(&target.worktree_abs, ["add", "-A"])
                .with_context(|| format!("{}: failed to stage changes", target.repo_id))
        },
        |_, _| {},
    )
    .into_iter()
    .filter_map(|result| result.err().map(|error| format!("{error:#}")))
    .collect();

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

/// Checkouts `knit commit --all` stages. Their branches were checked when the
/// commit plan was read.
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

    let results = crate::parallel::fan_out(
        &candidates,
        crate::parallel::local_jobs()?,
        |(repo_index, _)| active.bundle.repos[*repo_index].id.clone(),
        |(repo_index, worktree_abs)| {
            scan_staged_changes(*repo_index, &active.bundle.repos[*repo_index], worktree_abs)
        },
        |_, _| {},
    );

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
    let snapshot = RepoSnapshot::read(worktree_abs)?;
    if !has_staged_changes(&snapshot.short_status) && !snapshot.merging() {
        return Ok(None);
    }
    let before_sha = snapshot
        .head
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
    let results = crate::parallel::fan_out(
        &candidates,
        crate::parallel::local_jobs()?,
        |(repo, _)| repo.id.clone(),
        |(repo, worktree_abs)| {
            let repo_id = repo.id.clone();
            let Some(worktree_abs) = worktree_abs else {
                return Ok(named.then_some(PlannedCommit::NoCheckout { repo_id }));
            };
            ensure_expected_branch(repo, worktree_abs)?;
            let snapshot = RepoSnapshot::read_all_untracked(worktree_abs)?;
            let files = count_files_to_commit(&snapshot.short_status, stage_first);
            let merge_in_progress = snapshot.merging();
            if files == 0 && !merge_in_progress {
                return Ok(named.then_some(PlannedCommit::Nothing { repo_id }));
            }
            Ok(Some(PlannedCommit::Files {
                repo_id,
                files,
                merge_in_progress,
            }))
        },
        |_, _| {},
    );
    let mut plan = Vec::new();
    for result in results {
        plan.extend(result?);
    }
    Ok(plan)
}

/// Staged files, or with `--all` every path `git add -A` would stage:
/// changed, deleted and untracked files that are not ignored.
fn count_files_to_commit(short_status: &str, stage_first: bool) -> usize {
    short_status
        .lines()
        .filter(|line| !line.is_empty())
        .filter(|line| {
            stage_first || !matches!(line.as_bytes().first(), None | Some(b' ' | b'?' | b'!'))
        })
        .count()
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
