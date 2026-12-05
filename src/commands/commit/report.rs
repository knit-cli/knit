//! What `knit commit` prints once the commits are made: for each repository,
//! what went into its commit and whether anything is still uncommitted, and
//! for each repository it did not commit in, why. Without this, the only way
//! to know was `git status` and `git log --stat` in every checkout.
//!
//! The lines are additions to the existing `<repo>: committed <sha>` and
//! `Recorded commit group <id>` lines, which keep their exact text.

use super::CommitTarget;
use crate::checkout::checkout_dir;
use crate::git::git_output;
use crate::output as out;
use crate::store::ActiveBundle;
use std::path::{Path, PathBuf};

/// What one commit changed, and what its checkout still holds afterwards.
/// Either half is `None` when git could not tell; the commit itself is made
/// and recorded either way.
pub(super) struct Committed {
    stat: Option<DiffStat>,
    left: Option<Uncommitted>,
}

/// Measure a commit that was just made. One tree diff against the commit's
/// first parent (what `git show --shortstat` reports) and one status read.
pub(super) fn committed(worktree: &Path, before_sha: &str, sha: &str) -> Committed {
    Committed {
        stat: git_output(worktree, ["diff", "--numstat", before_sha, sha])
            .ok()
            .map(|numstat| DiffStat::from_numstat(&numstat)),
        left: uncommitted(worktree),
    }
}

/// The line under `<repo>: committed <sha>`, for example
/// `  2 files changed, 3 insertions(+), 1 deletion(-); checkout clean`.
pub(super) fn print_committed(report: &Committed) {
    let mut parts = Vec::new();
    if let Some(stat) = &report.stat {
        parts.push(stat.to_string());
    }
    match &report.left {
        Some(left) if left.is_clean() => parts.push(out::ok("checkout clean")),
        Some(left) => parts.push(out::warn(format!("still uncommitted: {left}"))),
        None => {}
    }
    if !parts.is_empty() {
        crate::human!("  {}", parts.join("; "));
    }
}

/// One line for each repository this run considered and did not commit in,
/// saying why: nothing changed, or changes that were not staged.
pub(super) fn print_not_committed(
    active: &ActiveBundle,
    selection: Option<&[usize]>,
    targets: &[CommitTarget],
) {
    let skipped: Vec<(String, PathBuf)> = considered_checkouts(active, selection)
        .into_iter()
        .filter(|(index, _, _)| !targets.iter().any(|target| target.repo_index == *index))
        .map(|(_, repo_id, worktree)| (repo_id, worktree))
        .collect();
    let jobs = crate::parallel::local_jobs().unwrap_or(1);
    let states: Vec<Option<Uncommitted>> = crate::parallel::fan_out(
        &skipped,
        jobs,
        |(repo_id, _)| repo_id.clone(),
        |(_, worktree)| Ok(uncommitted(worktree)),
        |_, _| {},
    )
    .into_iter()
    .map(|state| state.ok().flatten())
    .collect();
    for ((repo_id, _), state) in skipped.iter().zip(states) {
        let note = match state {
            Some(left) if left.is_clean() => out::muted("nothing to commit, checkout clean"),
            Some(left) => format!(
                "{} (stage with `knit add`)",
                out::warn(format!("nothing committed, not staged: {left}"))
            ),
            None => out::muted("nothing committed"),
        };
        crate::human!("{}: {}", out::repo(repo_id), note);
    }
}

/// The repositories a commit run looks at for staged changes: every bundle
/// repository with a checkout on disk, in bundle order, or only the ones named
/// on the command line. A repository left out of the run is left out here
/// too, so it is not reported as having nothing to commit.
fn considered_checkouts(
    active: &ActiveBundle,
    selection: Option<&[usize]>,
) -> Vec<(usize, String, PathBuf)> {
    active
        .bundle
        .repos
        .iter()
        .enumerate()
        .filter(|(index, _)| selection.is_none_or(|indexes| indexes.contains(index)))
        .filter_map(|(index, repo)| {
            checkout_dir(active, repo).map(|worktree| (index, repo.id.clone(), worktree))
        })
        .collect()
}

fn uncommitted(worktree: &Path) -> Option<Uncommitted> {
    // Every untracked file is counted, not one entry per new directory, so
    // the number matches what is actually waiting to be added.
    git_output(
        worktree,
        [
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=all",
        ],
    )
    .ok()
    .map(|status| Uncommitted::from_porcelain(&status))
}

/// Files changed in a commit with line counts, worded as git's `--shortstat`.
#[derive(Debug, Default, PartialEq)]
struct DiffStat {
    files: usize,
    insertions: usize,
    deletions: usize,
}

impl DiffStat {
    /// `git diff --numstat` prints `<added>\t<deleted>\t<path>` per file, with
    /// `-` for both counts on a binary file.
    fn from_numstat(numstat: &str) -> Self {
        let mut stat = Self::default();
        for line in numstat.lines().filter(|line| !line.trim().is_empty()) {
            let mut fields = line.split('\t');
            stat.files += 1;
            stat.insertions += fields.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            stat.deletions += fields.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        }
        stat
    }
}

impl std::fmt::Display for DiffStat {
    /// Same wording and omissions as git: insertions are left out when only
    /// lines were deleted, and the other way round.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.files == 0 {
            return f.write_str("no files changed");
        }
        write!(f, "{}", plural(self.files, "file changed", "files changed"))?;
        if self.insertions > 0 || self.deletions == 0 {
            write!(
                f,
                ", {}",
                plural(self.insertions, "insertion(+)", "insertions(+)")
            )?;
        }
        if self.deletions > 0 || self.insertions == 0 {
            write!(
                f,
                ", {}",
                plural(self.deletions, "deletion(-)", "deletions(-)")
            )?;
        }
        Ok(())
    }
}

/// Work in a checkout that is not committed.
#[derive(Debug, Default, PartialEq)]
struct Uncommitted {
    /// Tracked files with changes, staged or not, and unresolved conflicts.
    tracked: usize,
    untracked: usize,
}

impl Uncommitted {
    fn from_porcelain(status: &str) -> Self {
        let mut left = Self::default();
        for line in status.lines().filter(|line| !line.trim().is_empty()) {
            if line.starts_with("??") {
                left.untracked += 1;
            } else if !line.starts_with("!!") {
                left.tracked += 1;
            }
        }
        left
    }

    fn is_clean(&self) -> bool {
        self.tracked == 0 && self.untracked == 0
    }
}

impl std::fmt::Display for Uncommitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        if self.tracked > 0 {
            parts.push(plural(self.tracked, "tracked change", "tracked changes"));
        }
        if self.untracked > 0 {
            parts.push(plural(self.untracked, "untracked file", "untracked files"));
        }
        f.write_str(&parts.join(", "))
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
    use super::{DiffStat, Uncommitted};

    #[test]
    fn diff_stat_reads_numstat_and_words_it_like_git_shortstat() {
        let stat = DiffStat::from_numstat("3\t1\tsrc/a.rs\n-\t-\tlogo.png\n2\t0\tb.txt\n");
        assert_eq!(
            stat.to_string(),
            "3 files changed, 5 insertions(+), 1 deletion(-)"
        );
        assert_eq!(
            DiffStat::from_numstat("1\t0\ta\n").to_string(),
            "1 file changed, 1 insertion(+)"
        );
        assert_eq!(
            DiffStat::from_numstat("0\t2\ta\n").to_string(),
            "1 file changed, 2 deletions(-)"
        );
        assert_eq!(
            DiffStat::from_numstat("-\t-\tlogo.png\n").to_string(),
            "1 file changed, 0 insertions(+), 0 deletions(-)"
        );
        assert_eq!(DiffStat::from_numstat("").to_string(), "no files changed");
    }

    #[test]
    fn uncommitted_counts_tracked_changes_and_untracked_files() {
        let left =
            Uncommitted::from_porcelain(" M a.txt\nM  b.txt\nUU c.txt\n?? d.txt\n?? e/f.txt\n");
        assert_eq!(
            left,
            Uncommitted {
                tracked: 3,
                untracked: 2
            }
        );
        assert_eq!(left.to_string(), "3 tracked changes, 2 untracked files");
        assert_eq!(
            Uncommitted::from_porcelain(" M a.txt\n").to_string(),
            "1 tracked change"
        );
        assert!(Uncommitted::from_porcelain("").is_clean());
    }
}
