use crate::checkout::checkout_dir;
use crate::git::{
    commit_details, commit_exists, current_branch, git_output, is_ancestor, merge_base, reflog,
    rev_list, rev_list_first_parent, rev_parse, ReflogEntry,
};
use crate::ids::{node_id, short_sha};
use crate::model::{
    BundleNode, ChangeGroup, CommitAuthor, CommitGroup, CommitRef, Movement, NodeRewrite,
    RepoChange, RepoEntry,
};
use crate::rewrite::{record_rewrite, RepoRewrite, RewriteKind};
use crate::store::ActiveBundle;
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A checkout that has not caught up with the head the ledger records, as
/// opposed to one that moved away from it.
///
/// The ledger travels between machines on its own (`knit sync pull` refreshes
/// the artifact and leaves checkouts alone), so the recorded head can be a
/// commit this checkout has never been on. Nothing happened to the branch
/// here, and there is nothing to record: the checkout needs bringing forward.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BehindCheckout {
    pub repo_id: String,
    pub head_sha: String,
    pub recorded_sha: String,
    /// Recorded commits this checkout lacks, counted like unrecorded ones.
    /// `None` when the recorded head is not in this repository yet, so the
    /// distance cannot be measured.
    pub missing: Option<usize>,
    /// Commits this checkout has that the recorded head does not: work made
    /// here on the older head, to replay once the checkout catches up. Zero
    /// for a checkout that is only behind.
    pub local: usize,
    /// The checkout holds the recorded head, but that head was committed on
    /// an older one: `missing` counts the recorded commits it lacks, and
    /// catching up replays the commits made on the older head.
    pub forked: bool,
}

/// How each checkout that is not on its recorded head differs from it.
#[derive(Debug, Default)]
pub struct LedgerDrift {
    /// Checkouts that moved away from their recorded head: work to record.
    pub unrecorded: Vec<RepoChange>,
    /// Checkouts that have not caught up with their recorded head.
    pub behind: Vec<BehindCheckout>,
}

/// Movements of a checkout away from its recorded head: work to record.
/// A checkout that is merely behind the ledger is not one of them; see
/// [`detect_behind_checkouts`].
pub fn detect_unrecorded_changes(active: &ActiveBundle) -> Result<Vec<RepoChange>> {
    Ok(detect_ledger_drift(active)?.unrecorded)
}

/// Checkouts that sit behind their recorded head without having moved.
pub fn detect_behind_checkouts(active: &ActiveBundle) -> Result<Vec<BehindCheckout>> {
    Ok(detect_ledger_drift(active)?.behind)
}

/// Refuse to act on checkouts that are behind the ledger. For commands that
/// publish a checkout's head or trust it to be the recorded one: from a
/// checkout that is behind, either would put an older head in place of
/// commits made elsewhere.
pub fn ensure_checkouts_not_behind(
    active: &ActiveBundle,
    repo_ids: Option<&[String]>,
) -> Result<()> {
    ensure_checkouts_not_behind_at(active, repo_ids, &BTreeMap::new()).map(|_| ())
}

/// [`ensure_checkouts_not_behind`] for a caller that already read some
/// checkouts' HEAD in this command: `heads` maps repo id to that commit.
/// Returns the unrecorded work found in the same reading.
pub fn ensure_checkouts_not_behind_at(
    active: &ActiveBundle,
    repo_ids: Option<&[String]>,
    heads: &BTreeMap<String, String>,
) -> Result<Vec<RepoChange>> {
    let heads = checkout_heads(active, repo_ids, heads)?;
    let drift = ledger_drift_for_heads(active, &heads)?;
    let behind: Vec<String> = drift
        .behind
        .iter()
        .map(|behind| format!("{}: {}", behind.repo_id, behind_note(behind)))
        .collect();
    if !behind.is_empty() {
        bail!(
            "checkout is behind the bundle ledger:\n{}",
            behind.join("\n")
        );
    }
    Ok(drift.unrecorded)
}

pub fn detect_ledger_drift(active: &ActiveBundle) -> Result<LedgerDrift> {
    let heads = checkout_heads(active, None, &BTreeMap::new())?;
    ledger_drift_for_heads(active, &heads)
}

/// HEAD of each checkout in the bundle's repo order, for
/// [`ledger_drift_for_heads`]. Only the repositories in `repo_ids` are read,
/// and a HEAD found in `known` is not read again. `None` for a repo left out,
/// one without a checkout, and one where a rebase stopped.
fn checkout_heads(
    active: &ActiveBundle,
    repo_ids: Option<&[String]>,
    known: &BTreeMap<String, String>,
) -> Result<Vec<Option<String>>> {
    let checkouts: Vec<(&RepoEntry, Option<PathBuf>)> = active
        .bundle
        .repos
        .iter()
        .map(|repo| {
            let selected = repo_ids.is_none_or(|ids| ids.contains(&repo.id));
            (
                repo,
                selected.then(|| repo_worktree_dir(active, repo)).flatten(),
            )
        })
        .collect();
    crate::parallel::fan_out(
        &checkouts,
        crate::parallel::local_jobs()?,
        |(repo, _)| repo.id.clone(),
        |(repo, dir)| {
            let Some(dir) = dir else {
                return Ok(None);
            };
            if rebase_in_progress(dir)? {
                return Ok(None);
            }
            if let Some(head) = known.get(&repo.id) {
                return Ok(Some(head.clone()));
            }
            rev_parse(dir, "HEAD")
                .map(Some)
                .with_context(|| format!("{}: failed to read worktree HEAD", repo.id))
        },
        |_, _| {},
    )
    .into_iter()
    .collect()
}

/// Drift of each checkout whose HEAD is already known. `heads` follows the
/// bundle's repo order; `None` skips a repo (no checkout, a rebase stopped
/// there, or a checkout that could not be read).
pub fn ledger_drift_for_heads(
    active: &ActiveBundle,
    heads: &[Option<String>],
) -> Result<LedgerDrift> {
    let mut drift = LedgerDrift::default();

    for (repo, head) in active.bundle.repos.iter().zip(heads) {
        let (Some(after_sha), Some(worktree_dir)) = (head, repo_worktree_dir(active, repo)) else {
            continue;
        };
        let after_sha = after_sha.clone();
        let before_sha = latest_recorded_head_sha(&active.bundle, repo);

        if before_sha.as_deref() == Some(after_sha.as_str()) {
            drift.behind.extend(lacks_recorded_commits(
                &worktree_dir,
                &active.bundle,
                repo,
                &after_sha,
                &[],
            ));
            continue;
        }

        if let Some(recorded) = before_sha.as_deref() {
            if let Some(behind) = behind_checkout(&worktree_dir, repo, recorded, &after_sha) {
                drift.behind.push(behind);
                continue;
            }
        }

        let change = build_repo_change(&worktree_dir, repo.id.clone(), before_sha, after_sha)?;
        if let Some(behind) = lacks_recorded_commits(
            &worktree_dir,
            &active.bundle,
            repo,
            &change.after_sha,
            &change.dropped_commits,
        ) {
            drift.behind.push(behind);
            continue;
        }
        drift.unrecorded.push(change);
    }

    Ok(drift)
}

/// `Some` when the checkout at `head` is behind `recorded` rather than moved
/// away from it.
///
/// A checkout that was reset has HEAD on an ancestor of the recorded head, and
/// so has one that never received the recorded commits. A checkout whose
/// commits were rewritten has a HEAD that neither contains the recorded head
/// nor is contained by it, and so has one that never received the recorded
/// commits and has commits of its own. In both pairs the first moved away from
/// the recorded head and the second was never on it.
///
/// What tells them apart is whether this checkout's branch was ever on the
/// recorded head, and its reflog answers that: every way a branch reaches a
/// commit here (a commit, a merge, a fast-forward, its creation) leaves an
/// entry, and so does every way it leaves one. See [`branch_log`].
///
/// The reflog is the only evidence that says what this checkout did. The
/// ledger cannot: it is shared, and it is replaced wholesale by an artifact
/// pull, so it holds no record of which heads one machine has been on.
///
/// A checkout is behind only while the published feature branch has commits
/// it lacks ([`lacks_published_commits`]). One that has everything published
/// and still lacks the recorded head is on a branch that was rewound or
/// rewritten where it is published, without the ledger hearing of it: the
/// checkout is right, and its position is recorded. Beyond that:
///
/// - HEAD on an ancestor of the recorded head is behind unless the log names
///   the recorded head. A reset writes an entry that does, so a log without
///   one, or no log at all, means no reset happened here that git remembers.
/// - A HEAD that diverges from the recorded head is behind only when the log
///   shows the branch coming to HEAD without the recorded head
///   ([`came_without_recorded`]). Without that proof it is recorded as a
///   divergence, as a rewrite is: a branch whose log was expired after a
///   rewrite is still a rewrite.
///
/// Both lean the way that is safe when the log has nothing to say. For an
/// ancestor that is recording nothing: a rewind recorded by mistake supersedes
/// commit groups another machine made. For a divergence it is recording what
/// git shows, which is what Knit did before it could tell the two apart.
fn behind_checkout(
    worktree_dir: &Path,
    repo: &RepoEntry,
    recorded: &str,
    head: &str,
) -> Option<BehindCheckout> {
    let behind = |missing, local| BehindCheckout {
        repo_id: repo.id.clone(),
        head_sha: head.to_string(),
        recorded_sha: recorded.to_string(),
        missing,
        local,
        forked: false,
    };
    // Not fetched yet: the ledger arrived before the commits did. The checkout
    // cannot have moved away from a commit it does not have.
    if !commit_exists(worktree_dir, recorded) {
        return Some(behind(None, 0));
    }
    // On the recorded head's line and past it: unrecorded work.
    if is_ancestor(worktree_dir, recorded, head) {
        return None;
    }
    let log = branch_log(worktree_dir);
    if log
        .iter()
        .any(|entry| entry.new == recorded || entry.old.as_deref() == Some(recorded))
    {
        return None;
    }
    // Nothing published that the checkout lacks: there is nothing to catch up
    // with, so the branch lost the recorded head where it is published.
    if !lacks_published_commits(worktree_dir, repo, head) {
        return None;
    }
    // Counted the way a divergence is, from where the two lines part.
    let base = merge_base(worktree_dir, head, recorded).ok().flatten()?;
    if base != head && !came_without_recorded(&log, head, &base) {
        return None;
    }
    let missing = rev_list_first_parent(worktree_dir, &base, recorded).ok()?;
    let local = rev_list_first_parent(worktree_dir, &base, head).ok()?;
    Some(behind(Some(missing.len()), local.len()))
}

/// `Some` when `head` lacks recorded commits of `repo` other than `dropped`,
/// the ones a local rewrite replaced.
///
/// The recorded head alone cannot show this: a commit made on a checkout that
/// is behind becomes the recorded head without the commits it was behind.
/// The ledger shows it as a change that starts away from the head recorded
/// before it, and only then is git asked, once, which recorded commits `head`
/// lacks. A recorded commit missing from this repository counts as lacking,
/// with the number left unknown.
fn lacks_recorded_commits(
    worktree_dir: &Path,
    bundle: &ChangeGroup,
    repo: &RepoEntry,
    head: &str,
    dropped: &[String],
) -> Option<BehindCheckout> {
    let (recorded_head, forked) = recorded_line(bundle, repo);
    if !forked {
        return None;
    }
    let recorded: Vec<&str> = bundle
        .commit_groups
        .iter()
        .flat_map(|group| &group.commits)
        .filter(|commit| commit.repo_id == repo.id && !dropped.contains(&commit.sha))
        .map(|commit| commit.sha.as_str())
        .collect();
    if recorded.is_empty() {
        return None;
    }
    let mut args = vec!["rev-list"];
    args.extend(&recorded);
    args.extend(["--not", head]);
    let missing = match git_output(worktree_dir, args) {
        Ok(listed) => {
            let lacking: std::collections::BTreeSet<&str> = listed.lines().collect();
            match recorded.iter().filter(|sha| lacking.contains(*sha)).count() {
                0 => return None,
                count => Some(count),
            }
        }
        Err(_) => None,
    };
    Some(BehindCheckout {
        repo_id: repo.id.clone(),
        head_sha: head.to_string(),
        recorded_sha: recorded_head.unwrap_or_else(|| head.to_string()),
        missing,
        local: 0,
        forked: true,
    })
}

/// The reflog of the branch this checkout is on, oldest entry first.
///
/// The branch's own reflog, not HEAD's: HEAD also remembers every commit the
/// checkout merely visited, such as a detached look at the fetched head or a
/// spell on another branch, and neither put the commits on this branch. Every
/// move of a checked-out branch is written to both logs, so the branch's log
/// misses nothing that happened to it. A detached checkout has only HEAD's.
fn branch_log(worktree_dir: &Path) -> Vec<ReflogEntry> {
    match current_branch(worktree_dir).ok().flatten() {
        Some(branch) => reflog(worktree_dir, &format!("refs/heads/{branch}")),
        None => reflog(worktree_dir, "HEAD"),
    }
}

/// Whether `log` shows the branch coming to `head` from a point where it had
/// not reached the recorded head: an unbroken run of entries that ends on
/// `head` and starts either where the branch was created or on `base`, the
/// commit where `head` and the recorded head part.
///
/// The caller has checked that no entry names the recorded head. That alone
/// proves little, because entries expire: a log emptied after a rewrite names
/// nothing. An unbroken run does prove it. Each entry in it starts on the
/// value the one before it ended on, so nothing between them is missing, and
/// the branch was not on the recorded head anywhere along it.
fn came_without_recorded(log: &[ReflogEntry], head: &str, base: &str) -> bool {
    let mut at = head;
    for entry in log.iter().rev() {
        if entry.new != at {
            return false;
        }
        if entry.created {
            return true;
        }
        match entry.old.as_deref() {
            Some(old) if old == base => return true,
            Some(old) => at = old,
            None => return false,
        }
    }
    false
}

/// Whether the feature branch, as last fetched from where it is published, has
/// commits `head` lacks. The ref is the one `knit pull` fast-forwards the
/// checkout to; a branch that was never published or fetched has none.
fn lacks_published_commits(worktree_dir: &Path, repo: &RepoEntry, head: &str) -> bool {
    let Some(branch) = repo
        .feature_branch
        .clone()
        .or_else(|| current_branch(worktree_dir).ok().flatten())
    else {
        return false;
    };
    let reference = if crate::contribution::configured(repo) {
        crate::contribution::role_ref(repo, &branch, true).ok()
    } else {
        Some(format!("refs/remotes/origin/{branch}"))
    };
    reference
        .and_then(|reference| {
            crate::git::ref_commit_sha(worktree_dir, &reference)
                .ok()
                .flatten()
        })
        .is_some_and(|published| !is_ancestor(worktree_dir, &published, head))
}

pub fn latest_recorded_head_sha(bundle: &ChangeGroup, repo: &RepoEntry) -> Option<String> {
    ledger_recorded_head_sha(bundle, repo)
        .or_else(|| repo.head_sha.clone())
        .or_else(|| repo.base_sha.clone())
}

pub fn ledger_recorded_head_sha(bundle: &ChangeGroup, repo: &RepoEntry) -> Option<String> {
    recorded_line(bundle, repo).0
}

/// The head the ledger records for `repo`, and whether a recorded change
/// started away from the head recorded before it: work committed on a
/// checkout that was behind, or ledgers from two machines merged together.
fn recorded_line(bundle: &ChangeGroup, repo: &RepoEntry) -> (Option<String>, bool) {
    let mut head: Option<String> = None;
    let mut forked = false;

    for node in &bundle.nodes {
        let mut at = head.clone();
        for change in node.repo_changes.iter().filter(|c| c.repo_id == repo.id) {
            if let (Some(before), Some(current)) = (&change.before_sha, &at) {
                // A successor group restates the head its rewrite moved to.
                forked |= before != current && &change.after_sha != current;
            }
            at = Some(change.after_sha.clone());
        }
        for commit in &node.commits {
            if commit.repo_id == repo.id {
                head = Some(commit.sha.clone());
            }
        }
        if node.commits.is_empty() {
            if let Some(group_id) = &node.commit_group_id {
                if let Some(group) = bundle
                    .commit_groups
                    .iter()
                    .find(|group| &group.id == group_id)
                {
                    for commit in &group.commits {
                        if commit.repo_id == repo.id {
                            head = Some(commit.sha.clone());
                        }
                    }
                }
            }
        }
        for change in &node.repo_changes {
            if change.repo_id == repo.id {
                head = Some(change.after_sha.clone());
            }
        }
    }

    if bundle.nodes.is_empty() {
        for group in &bundle.commit_groups {
            for commit in &group.commits {
                if commit.repo_id == repo.id {
                    head = Some(commit.sha.clone());
                }
            }
        }
    }

    (head, forked)
}

pub fn status_note(change: &RepoChange) -> String {
    match change.movement {
        Movement::Advanced => format!("unrecorded commits: {}", change.commits.len()),
        Movement::Rewound => format!("rewound commits: {}", change.dropped_commits.len()),
        Movement::Diverged => format!(
            "diverged (+{} -{})",
            change.commits.len(),
            change.dropped_commits.len()
        ),
    }
}

pub fn sync_note(change: &RepoChange) -> String {
    match change.movement {
        Movement::Advanced => format!("observed {} unrecorded commit(s)", change.commits.len()),
        Movement::Rewound => format!(
            "observed rewind removing {} commit(s)",
            change.dropped_commits.len()
        ),
        Movement::Diverged => format!(
            "observed divergence (+{} -{} commit(s))",
            change.commits.len(),
            change.dropped_commits.len()
        ),
    }
}

/// What to tell the user about a checkout that is behind its recorded head.
///
/// A checkout with commits of its own cannot be fast-forwarded, so the command
/// named is the one that replays them on the recorded head.
pub fn behind_note(behind: &BehindCheckout) -> String {
    let summary = behind_summary(behind);
    match (behind.forked, behind.missing, behind.local) {
        (true, _, _) => format!(
            "{summary}; run `knit pull --feature --rebase {}`",
            behind.repo_id
        ),
        (false, Some(_), local) if local > 0 => {
            format!("{summary}; run `knit pull --feature --rebase`")
        }
        _ => format!("{summary}; run `knit pull`"),
    }
}

/// How far a checkout is behind, without the command that catches it up.
pub fn behind_summary(behind: &BehindCheckout) -> String {
    match (behind.forked, behind.missing, behind.local) {
        (true, Some(count), _) => {
            format!("{count} recorded commit(s) made on a newer head are not in this checkout")
        }
        (true, None, _) => "recorded commits made on a newer head are not in this checkout".into(),
        (false, Some(count), 0) => format!("behind recorded head by {count}"),
        (false, Some(count), local) => {
            format!("behind recorded head by {count}, with {local} commit(s) not on it")
        }
        (false, None, _) => format!(
            "recorded head {} is not in this checkout",
            short_sha(&behind.recorded_sha)
        ),
    }
}

pub fn sync_observed_changes(active: &mut ActiveBundle) -> Result<Vec<RepoChange>> {
    sync_observed_changes_for_repo_ids(active, None)
}

pub fn sync_observed_changes_for_repo_ids(
    active: &mut ActiveBundle,
    repo_ids: Option<&[String]>,
) -> Result<Vec<RepoChange>> {
    sync_observed_changes_at(active, repo_ids, &BTreeMap::new())
}

/// [`sync_observed_changes_for_repo_ids`] for a caller that already read some
/// checkouts' HEAD in this command and changed none of them since: `heads`
/// maps repo id to that commit.
pub fn sync_observed_changes_at(
    active: &mut ActiveBundle,
    repo_ids: Option<&[String]>,
    heads: &BTreeMap<String, String>,
) -> Result<Vec<RepoChange>> {
    Ok(observe(active, repo_ids, heads)?.0)
}

/// Record unrecorded work like [`sync_observed_changes_for_repo_ids`], and
/// return the checkouts that are behind their recorded head from the same
/// reading, so a caller does not read every checkout twice. With `repo_ids`,
/// only those repositories are read.
pub fn sync_observed_changes_and_behind(
    active: &mut ActiveBundle,
    repo_ids: Option<&[String]>,
) -> Result<(Vec<RepoChange>, Vec<BehindCheckout>)> {
    observe(active, repo_ids, &BTreeMap::new())
}

fn observe(
    active: &mut ActiveBundle,
    repo_ids: Option<&[String]>,
    heads: &BTreeMap<String, String>,
) -> Result<(Vec<RepoChange>, Vec<BehindCheckout>)> {
    // A multi-repository command can have completed some Git rebases while
    // others are still pending. Its recovery record owns the entire ledger.
    if active
        .root
        .join(".knit/rebase")
        .join(format!("{}.json", active.bundle.id))
        .exists()
    {
        bail!("A bundle rebase is pending; run knit rebase --continue or knit rebase --abort before recording more work");
    }
    for repo in &active.bundle.repos {
        if let Some(path) = repo_worktree_dir(active, repo) {
            if rebase_in_progress(&path)? {
                bail!("{}: a Git rebase is pending; run git rebase --continue or git rebase --abort before recording more work", repo.id);
            }
        }
    }
    let heads = checkout_heads(active, repo_ids, heads)?;
    let LedgerDrift {
        unrecorded: changes,
        behind,
    } = ledger_drift_for_heads(active, &heads)?;
    if changes.is_empty() {
        return Ok((changes, behind));
    }

    let mut rewrites = Vec::new();
    for change in &changes {
        if change.movement == Movement::Advanced {
            continue;
        }
        let repo = active
            .bundle
            .repos
            .iter()
            .find(|r| r.id == change.repo_id)
            .unwrap();
        let path = repo_worktree_dir(active, repo).context("missing changed checkout")?;
        let old_head = change
            .before_sha
            .clone()
            .context("rewrite has no previous head")?;
        let old_base = repo
            .base_sha
            .clone()
            .or(merge_base(&path, &old_head, &change.after_sha)?)
            .context("rewrite has no recorded or common base")?;
        let new_base = if change.movement == Movement::Diverged {
            match observed_base(&path, repo, &old_base, &change.after_sha)? {
                (contained, newest) if newest != contained => newest,
                _ => old_base.clone(),
            }
        } else {
            old_base.clone()
        };
        // Ordinary divergence (amends, resets and unrelated replacement work)
        // keeps the existing observation semantics. Only an advanced upstream
        // merge base identifies a manual rebase that can recreate groups —
        // or a rewrite that replaced every commit with a content-identical
        // copy on the same base, which is what re-signing or re-dating the
        // bundle's commits outside Knit looks like.
        if change.movement == Movement::Diverged
            && new_base == old_base
            // A pruned old head can't be compared, so it stays ordinary
            // observed work rather than failing the whole reconcile.
            && !content_identical_rewrite(&path, &old_base, &old_head, &change.after_sha)
                .unwrap_or(false)
        {
            continue;
        }
        rewrites.push(RepoRewrite {
            repo_id: repo.id.clone(),
            old_head,
            new_head: change.after_sha.clone(),
            old_base,
            new_base,
        });
    }
    let first_new_node = active.bundle.nodes.len();
    record_rewrite(active, &rewrites, RewriteKind::Observed, None)?;
    let new_nodes = &active.bundle.nodes[first_new_node..];
    let mut rewritten_changes: Vec<RepoChange> = new_nodes
        .iter()
        .filter(|node| node.node_type == "git.observed")
        .flat_map(|node| node.repo_changes.iter().cloned())
        .collect();
    // The observation node leaves out commits that went straight into a
    // successor group. The report still counts them: they are new commits on
    // the branch, and leaving them out read "+0 -2" for a re-dated history.
    for change in &mut rewritten_changes {
        for group_change in new_nodes
            .iter()
            .filter(|node| node.node_type == "commit.group")
            .flat_map(|node| &node.repo_changes)
            .filter(|c| c.repo_id == change.repo_id)
        {
            for sha in &group_change.commits {
                if !change.commits.contains(sha) {
                    change.commits.push(sha.clone());
                }
            }
            for (sha, detail) in &group_change.commit_details {
                change
                    .commit_details
                    .entry(sha.clone())
                    .or_insert_with(|| detail.clone());
            }
        }
        if let Some(rewrite) = rewrites.iter().find(|r| r.repo_id == change.repo_id) {
            let repo = active
                .bundle
                .repos
                .iter()
                .find(|r| r.id == change.repo_id)
                .unwrap();
            if let Some(path) = repo_worktree_dir(active, repo) {
                if let Ok(order) = rev_list(&path, &rewrite.new_base, &rewrite.new_head) {
                    change
                        .commits
                        .sort_by_key(|sha| order.iter().position(|o| o == sha));
                }
            }
        }
    }
    let mut ordinary: Vec<_> = changes
        .iter()
        .filter(|c| !rewrites.iter().any(|r| r.repo_id == c.repo_id))
        .cloned()
        .collect();
    for change in &mut ordinary {
        let Some(repo) = active.bundle.repos.iter().find(|r| r.id == change.repo_id) else {
            continue;
        };
        if let Some(base) = merged_base(active, repo, change)? {
            change.base_before_sha = repo.base_sha.clone();
            change.base_after_sha = Some(base);
        }
    }
    if !ordinary.is_empty() {
        for change in &ordinary {
            if let Some(repo) = active
                .bundle
                .repos
                .iter_mut()
                .find(|r| r.id == change.repo_id)
            {
                repo.head_sha = Some(change.after_sha.clone());
                if let Some(base) = &change.base_after_sha {
                    repo.base_sha = Some(base.clone());
                }
            }
        }
        // Preserve ordinary observation additions/drops, but active groups
        // cannot keep members made unreachable by an amend or replacement.
        let mut unreachable = std::collections::BTreeSet::new();
        for change in &ordinary {
            if change.movement != Movement::Diverged {
                continue;
            }
            let repo = active
                .bundle
                .repos
                .iter()
                .find(|r| r.id == change.repo_id)
                .unwrap();
            let path = repo_worktree_dir(active, repo).context("missing changed checkout")?;
            for commit in active.bundle.commit_groups.iter().flat_map(|g| &g.commits) {
                if commit.repo_id == change.repo_id
                    && !is_ancestor(&path, &commit.sha, &change.after_sha)
                {
                    unreachable.insert((commit.repo_id.clone(), commit.sha.clone()));
                }
            }
        }
        let mut superseded_groups = Vec::new();
        for group in &mut active.bundle.commit_groups {
            if group
                .commits
                .iter()
                .any(|c| unreachable.contains(&(c.repo_id.clone(), c.sha.clone())))
            {
                superseded_groups.push(group.clone());
                group
                    .commits
                    .retain(|c| !unreachable.contains(&(c.repo_id.clone(), c.sha.clone())));
            }
        }
        active
            .bundle
            .commit_groups
            .retain(|g| !g.commits.is_empty());
        let ordinary = record_interrupted_commit_groups(active, ordinary);
        if !ordinary.is_empty() || !superseded_groups.is_empty() {
            let mut node = BundleNode::git_observed(node_id("git"), now_iso(), ordinary);
            if !superseded_groups.is_empty() {
                node.rewrite = Some(NodeRewrite {
                    kind: "observed".into(),
                    superseded_groups,
                });
            }
            active.bundle.nodes.push(node);
        }
        active.bundle.head_node_id = active.bundle.nodes.last().map(|node| node.id.clone());
        active.bundle.updated_at = now_iso();
    }
    let changes = changes
        .into_iter()
        .map(|change| {
            rewritten_changes
                .iter()
                .find(|c| c.repo_id == change.repo_id)
                .cloned()
                .unwrap_or(change)
        })
        .collect();

    Ok((changes, behind))
}

/// A `knit commit` that stopped partway left commits that carry its
/// `Knit-Group` trailer but were never recorded. Record each such group as the
/// commit group it was meant to be, across every repository that has its
/// commits, and hand back the changes that belong to no such group.
///
/// A repository's change joins a group only when every new commit in it
/// carries that group's trailer and names this bundle, and the group is not
/// in the ledger yet.
fn record_interrupted_commit_groups(
    active: &mut ActiveBundle,
    changes: Vec<RepoChange>,
) -> Vec<RepoChange> {
    let mut groups: BTreeMap<String, (String, Option<CommitAuthor>, Vec<RepoChange>)> =
        BTreeMap::new();
    let mut rest = Vec::new();
    for change in changes {
        match interrupted_group_of(active, &change) {
            Some((group_id, message, author)) => {
                let entry = groups
                    .entry(group_id)
                    .or_insert_with(|| (message, author, Vec::new()));
                entry.2.push(change);
            }
            None => rest.push(change),
        }
    }
    for (group_id, (message, author, repo_changes)) in groups {
        let created_at = now_iso();
        let commits: Vec<CommitRef> = repo_changes
            .iter()
            .flat_map(|change| {
                change.commits.iter().map(|sha| CommitRef {
                    repo_id: change.repo_id.clone(),
                    sha: sha.clone(),
                })
            })
            .collect();
        active.bundle.commit_groups.push(CommitGroup {
            id: group_id.clone(),
            message: message.clone(),
            created_at: created_at.clone(),
            commits: commits.clone(),
            author,
        });
        active.bundle.nodes.push(BundleNode::commit_group(
            group_id,
            created_at,
            message,
            commits,
            repo_changes,
        ));
    }
    rest
}

/// The unrecorded commit group a repository's new commits all belong to:
/// its id, the message it was made with, and its author.
fn interrupted_group_of(
    active: &ActiveBundle,
    change: &RepoChange,
) -> Option<(String, String, Option<CommitAuthor>)> {
    if change.movement != Movement::Advanced || change.commits.is_empty() {
        return None;
    }
    let repo = active
        .bundle
        .repos
        .iter()
        .find(|r| r.id == change.repo_id)?;
    let path = repo_worktree_dir(active, repo)?;
    let mut args = vec![
        "log".to_string(),
        "--no-walk=unsorted".to_string(),
        "--format=%an%x00%ae%x00%B%x00%x01".to_string(),
    ];
    args.extend(change.commits.iter().cloned());
    let output = git_output(&path, args).ok()?;
    let mut found: Option<(String, String, Option<CommitAuthor>)> = None;
    let mut seen = 0;
    for entry in output
        .split("\0\u{1}")
        .map(|entry| entry.trim_start_matches('\n'))
    {
        let mut fields = entry.splitn(3, '\0');
        let (Some(name), Some(email), Some(body)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        seen += 1;
        let (message, trailers) = split_knit_trailers(body);
        let group_id = trailers.get("Knit-Group")?;
        if trailers.get("Knit-Bundle") != Some(&active.bundle.id.as_str()) {
            return None;
        }
        match &found {
            Some((id, _, _)) if id != group_id => return None,
            Some(_) => {}
            None => {
                found = Some((
                    group_id.to_string(),
                    message,
                    Some(CommitAuthor {
                        name: name.to_string(),
                        email: email.to_string(),
                    }),
                ))
            }
        }
    }
    let (group_id, _, _) = found.as_ref()?;
    let recorded = active
        .bundle
        .commit_groups
        .iter()
        .any(|g| &g.id == group_id)
        || active
            .bundle
            .nodes
            .iter()
            .any(|node| node.commit_group_id.as_ref() == Some(group_id));
    (seen == change.commits.len() && !recorded).then_some(found?)
}

/// The message a `knit commit` was given, and the Knit trailers it appended.
fn split_knit_trailers(body: &str) -> (String, BTreeMap<&str, &str>) {
    let body = body.trim_end();
    let mut trailers = BTreeMap::new();
    let mut lines: Vec<&str> = body.lines().collect();
    while let Some(line) = lines.last() {
        let Some((key, value)) = line.split_once(": ") else {
            break;
        };
        if !matches!(key, "Knit-Group" | "Knit-Bundle") {
            break;
        }
        trailers.insert(key, value.trim());
        lines.pop();
    }
    (lines.join("\n").trim_end().to_string(), trailers)
}

pub fn repo_worktree_dir(active: &ActiveBundle, repo: &RepoEntry) -> Option<PathBuf> {
    checkout_dir(active, repo)
}

/// Whether `base..new_head` is the same work as `base..old_head` with new
/// commit identities: the replaced commits map one to one, in order, with
/// identical trees, subjects and authors.
///
/// That is the shape of a rewrite that only touched commit *headers* — a
/// `git rebase --gpg-sign` to satisfy a signing rule, a committer-date
/// rewrite — and it is the one divergence where the bundle's existing commit
/// groups still describe exactly the commits in front of us. Anything else
/// (a changed tree, a reworded message, a different count, a reorder) stays
/// anonymous observed work, because Knit cannot claim the named group is
/// still the same change.
fn content_identical_rewrite(
    path: &Path,
    base: &str,
    old_head: &str,
    new_head: &str,
) -> Result<bool> {
    let old = rev_list(path, base, old_head)?;
    let new = rev_list(path, base, new_head)?;
    // Commits both sides share are untouched; only the replacements matter.
    let replaced: Vec<&String> = old.iter().filter(|sha| !new.contains(sha)).collect();
    let created: Vec<&String> = new.iter().filter(|sha| !old.contains(sha)).collect();
    if replaced.is_empty() || replaced.len() != created.len() {
        return Ok(false);
    }
    for (before, after) in replaced.into_iter().zip(created) {
        if commit_identity(path, before)? != commit_identity(path, after)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A commit's content and authorship, with nothing that a header-only rewrite
/// is allowed to change: tree, author name, author email and full message.
fn commit_identity(path: &Path, sha: &str) -> Result<String> {
    git_output(
        path,
        [
            "show",
            "-s",
            "--format=%T%n%an%n%ae%n%B",
            &format!("{sha}^{{commit}}"),
        ],
    )
}

/// Describe how a checkout moved from the recorded head to `after_sha`.
///
/// Commits are listed along the first-parent line, so the lists hold the work
/// done on this branch plus any merge commits. What a merge brings in from the
/// base branch is base history, not bundle work, and is never listed: a branch
/// that merged a busy base would otherwise count hundreds of commits as its
/// own. See [`rev_list_first_parent`].
fn build_repo_change(
    worktree_dir: &Path,
    repo_id: String,
    before_sha: Option<String>,
    after_sha: String,
) -> Result<RepoChange> {
    let Some(before) = before_sha.clone() else {
        return Ok(described(
            worktree_dir,
            RepoChange {
                repo_id,
                movement: Movement::Advanced,
                base_before_sha: None,
                base_after_sha: None,
                before_sha,
                after_sha: after_sha.clone(),
                commits: vec![after_sha],
                dropped_commits: Vec::new(),
                commit_details: BTreeMap::new(),
            },
        ));
    };

    if is_ancestor(worktree_dir, &before, &after_sha) {
        return Ok(described(
            worktree_dir,
            RepoChange {
                repo_id,
                movement: Movement::Advanced,
                base_before_sha: None,
                base_after_sha: None,
                before_sha,
                after_sha: after_sha.clone(),
                commits: rev_list_first_parent(worktree_dir, &before, &after_sha)
                    .context("failed to list advanced commits")?,
                dropped_commits: Vec::new(),
                commit_details: BTreeMap::new(),
            },
        ));
    }

    if is_ancestor(worktree_dir, &after_sha, &before) {
        return Ok(described(
            worktree_dir,
            RepoChange {
                repo_id,
                movement: Movement::Rewound,
                base_before_sha: None,
                base_after_sha: None,
                before_sha,
                after_sha: after_sha.clone(),
                commits: Vec::new(),
                dropped_commits: rev_list_first_parent(worktree_dir, &after_sha, &before)
                    .context("failed to list dropped commits")?,
                commit_details: BTreeMap::new(),
            },
        ));
    }

    let base = merge_base(worktree_dir, &before, &after_sha)?;
    let (commits, dropped_commits) = if let Some(base) = base {
        (
            rev_list_first_parent(worktree_dir, &base, &after_sha)
                .context("failed to list divergent commits")?,
            rev_list_first_parent(worktree_dir, &base, &before)
                .context("failed to list replaced commits")?,
        )
    } else {
        (vec![after_sha.clone()], vec![before])
    };

    Ok(described(
        worktree_dir,
        RepoChange {
            repo_id,
            movement: Movement::Diverged,
            base_before_sha: None,
            base_after_sha: None,
            before_sha,
            after_sha,
            commits,
            dropped_commits,
            commit_details: BTreeMap::new(),
        },
    ))
}

/// Capture each observed commit's subject and author date while the checkout is
/// still in hand. Without this the ledger only has SHAs, and later readers can
/// neither name the commit nor say when it was really written.
fn described(worktree_dir: &Path, mut change: RepoChange) -> RepoChange {
    let shas = change
        .commits
        .iter()
        .chain(change.dropped_commits.iter())
        .cloned()
        .collect::<Vec<_>>();
    change.commit_details = commit_details(worktree_dir, &shas);
    change
}

/// A detached, intermediate rebase HEAD must never become durable ledger state.
fn rebase_in_progress(path: &Path) -> Result<bool> {
    crate::status::rebase_in_progress(path)
}

/// The base to record after an advance: a newer base commit a merge among the
/// change's new commits brought in, as `knit land update` records it, or the
/// fork point when the recorded base is a commit the branch lacks. Commits on
/// the branch's own first-parent line are the bundle's work, never its base.
fn merged_base(
    active: &ActiveBundle,
    repo: &RepoEntry,
    change: &RepoChange,
) -> Result<Option<String>> {
    let (Movement::Advanced, Some(before), Some(recorded), Some(path)) = (
        change.movement,
        change.before_sha.as_deref(),
        repo.base_sha.as_deref(),
        repo_worktree_dir(active, repo),
    ) else {
        return Ok(None);
    };
    let (contained, candidate) = observed_base(&path, repo, recorded, &change.after_sha)?;
    let merged_in = candidate != contained
        && !is_ancestor(&path, &candidate, before)
        && !rev_list_first_parent(&path, before, &change.after_sha)?.contains(&candidate);
    let base = if merged_in { candidate } else { contained };
    Ok((base != recorded).then_some(base))
}

/// The base `head` contains (the recorded one, or where `head` forked from a
/// recorded base it lacks) and the newest cached base commit it contains.
fn observed_base(
    path: &Path,
    repo: &RepoEntry,
    recorded: &str,
    head: &str,
) -> Result<(String, String)> {
    let mut refs = vec![
        format!("refs/remotes/origin/{}", repo.base_branch),
        format!("refs/heads/{}", repo.base_branch),
    ];
    if crate::contribution::configured(repo) {
        let destination = crate::contribution::role_ref(repo, &repo.base_branch, false)?;
        // A cached destination is authoritative even when it has not advanced.
        // Origin/local branches may contain feature work, not upstream work.
        if crate::git::ref_commit_sha(path, &destination)?.is_some() {
            refs = vec![destination];
        }
    }
    let mut candidates = Vec::new();
    for reference in refs {
        let Some(target) = crate::git::ref_commit_sha(path, &reference)? else {
            continue;
        };
        if let Some(candidate) = merge_base(path, head, &target)? {
            candidates.push(candidate);
        }
    }
    let (newest, contains_recorded) = newest_descendant(path, recorded, &candidates);
    if contains_recorded {
        return Ok((recorded.to_owned(), newest));
    }
    let contained = crate::git::contained_base(path, recorded, head)?;
    if contained == recorded {
        return Ok((contained, newest));
    }
    let (newest, _) = newest_descendant(path, &contained, &candidates);
    Ok((contained, newest))
}

/// The newest candidate descending from `base`, and whether any candidate (all
/// ancestors of one head) shows that head contains `base`.
fn newest_descendant(path: &Path, base: &str, candidates: &[String]) -> (String, bool) {
    let mut newest = base.to_owned();
    let mut contains_base = false;
    for candidate in candidates {
        if candidate == base {
            contains_base = true;
        } else if is_ancestor(path, base, candidate) {
            contains_base = true;
            if is_ancestor(path, &newest, candidate) {
                newest = candidate.clone();
            }
        }
    }
    (newest, contains_base)
}
