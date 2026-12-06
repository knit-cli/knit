use crate::git::git_output;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

pub fn status_label(short_status: &str) -> &'static str {
    if !crate::pending::Pending::from_porcelain(short_status).any() {
        return "clean";
    }

    let staged = has_staged_changes(short_status);
    let modified = short_status.lines().any(|line| {
        let bytes = line.as_bytes();
        bytes.len() > 1 && bytes[1] != b' '
    });

    match (staged, modified) {
        (true, true) => "staged+modified",
        (true, false) => "staged",
        (false, _) => "modified",
    }
}

pub fn has_staged_changes(short_status: &str) -> bool {
    short_status.lines().any(|line| {
        let bytes = line.as_bytes();
        !line.starts_with("??") && !bytes.is_empty() && bytes[0] != b' '
    })
}

/// What one checkout looks like now, read with a single `git status` that
/// never takes the index lock away from someone committing there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoSnapshot {
    /// `None` before the first commit.
    pub head: Option<String>,
    /// `None` on a detached HEAD.
    pub branch: Option<String>,
    pub upstream: Option<String>,
    /// Commits ahead of and behind `upstream`.
    pub ahead_behind: Option<(u64, u64)>,
    /// `git status --short` lines: `XY path`, `?? path` for untracked files.
    pub short_status: String,
    git_dir: PathBuf,
}

impl RepoSnapshot {
    /// Untracked directories count once, as `git status` shows them.
    pub fn read(path: &Path) -> Result<Self> {
        Self::read_with(path, false)
    }

    /// Every untracked file counts, as `git add -A` would stage them.
    pub fn read_all_untracked(path: &Path) -> Result<Self> {
        Self::read_with(path, true)
    }

    fn read_with(path: &Path, all_untracked: bool) -> Result<Self> {
        let untracked = if all_untracked {
            "--untracked-files=all"
        } else {
            "--untracked-files=normal"
        };
        let git_dir = git_dir(path)?;
        let output = git_output(
            path,
            [
                "--no-optional-locks",
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                untracked,
            ],
        )?;
        let mut snapshot = Self::parse(&output);
        snapshot.git_dir = git_dir;
        Ok(snapshot)
    }

    fn parse(output: &str) -> Self {
        let mut snapshot = Self::default();
        let mut lines = Vec::new();
        let mut records = output.split('\0');
        while let Some(record) = records.next() {
            if let Some(header) = record.strip_prefix("# ") {
                let (key, value) = header.split_once(' ').unwrap_or((header, ""));
                match key {
                    "branch.oid" if value != "(initial)" => snapshot.head = Some(value.into()),
                    "branch.head" if value != "(detached)" => snapshot.branch = Some(value.into()),
                    "branch.upstream" => snapshot.upstream = Some(value.into()),
                    "branch.ab" => {
                        let mut counts = value
                            .split_whitespace()
                            .map(|count| count.trim_start_matches(['+', '-']).parse::<u64>());
                        if let (Some(Ok(ahead)), Some(Ok(behind))) = (counts.next(), counts.next())
                        {
                            snapshot.ahead_behind = Some((ahead, behind));
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let mut fields = record.splitn(2, ' ');
            match (fields.next(), fields.next()) {
                (Some(kind @ ("1" | "2" | "u")), Some(rest)) => {
                    let skip = match kind {
                        "1" => 7,
                        "2" => 8,
                        _ => 9,
                    };
                    let xy = rest.get(..2).unwrap_or("  ").replace('.', " ");
                    let path = rest.splitn(skip + 1, ' ').nth(skip).unwrap_or_default();
                    lines.push(format!("{xy} {path}"));
                    if kind == "2" {
                        records.next();
                    }
                }
                (Some("?"), Some(path)) => lines.push(format!("?? {path}")),
                _ => {}
            }
        }
        snapshot.short_status = lines.join("\n");
        snapshot
    }

    pub fn dirty(&self) -> bool {
        !self.short_status.is_empty()
    }

    pub fn label(&self) -> &'static str {
        status_label(&self.short_status)
    }

    /// A rebase is stopped in this checkout.
    pub fn rebasing(&self) -> bool {
        rebase_state_in(&self.git_dir)
    }

    /// A merge is waiting to be committed in this checkout.
    pub fn merging(&self) -> bool {
        self.git_dir.join("MERGE_HEAD").exists()
    }

    /// Commits on the cached `reference` (a full ref name) that HEAD lacks;
    /// zero, without starting git, when the ref is missing or is `known`.
    pub fn commits_behind(&self, path: &Path, reference: &str, known: Option<&str>) -> Result<u64> {
        let Some(head) = self.head.as_deref() else {
            return Ok(0);
        };
        let tip = match self.ref_from_files(reference) {
            Some(tip) => tip,
            None => crate::git::ref_commit_sha(path, reference)?,
        };
        let Some(tip) = tip.filter(|tip| Some(tip.as_str()) != known && tip != head) else {
            return Ok(0);
        };
        let count = git_output(path, ["rev-list", "--count", &format!("{head}..{tip}")])?;
        Ok(count.trim().parse()?)
    }

    /// The ref read from the repository's loose ref files or `packed-refs`;
    /// `None` when only git can tell (reftable, a symbolic ref).
    fn ref_from_files(&self, reference: &str) -> Option<Option<String>> {
        let common = match std::fs::read_to_string(self.git_dir.join("commondir")) {
            Ok(dir) => self.git_dir.join(dir.trim()),
            Err(_) => self.git_dir.clone(),
        };
        if common.join("reftable").exists() {
            return None;
        }
        let is_oid = |text: &str| {
            matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
        };
        match std::fs::read_to_string(common.join(reference)) {
            Ok(text) => return is_oid(text.trim()).then(|| Some(text.trim().to_owned())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let packed = match std::fs::read_to_string(common.join("packed-refs")) {
            Ok(packed) => packed,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(None),
            Err(_) => return None,
        };
        Some(
            packed
                .lines()
                .filter_map(|line| line.split_once(' '))
                .find(|(oid, name)| *name == reference && is_oid(oid))
                .map(|(oid, _)| oid.to_owned()),
        )
    }
}

/// Whether a rebase is stopped in the checkout at `path`, read from its git
/// directory without starting git.
pub fn rebase_in_progress(path: &Path) -> Result<bool> {
    Ok(rebase_state_in(&git_dir(path)?))
}

fn rebase_state_in(git_dir: &Path) -> bool {
    ["rebase-merge", "rebase-apply"]
        .iter()
        .any(|name| git_dir.join(name).exists())
}

/// The checkout's own git directory: `.git`, or where a worktree's `.git`
/// file points. Asks git only when the checkout is laid out some other way.
fn git_dir(path: &Path) -> Result<PathBuf> {
    let dot_git = path.join(".git");
    if dot_git.is_dir() {
        return Ok(dot_git);
    }
    if !path.is_dir() {
        bail!("{} does not exist", path.display());
    }
    if let Ok(text) = std::fs::read_to_string(&dot_git) {
        if let Some(dir) = text.trim().strip_prefix("gitdir:") {
            let dir = PathBuf::from(dir.trim());
            let dir = if dir.is_absolute() {
                dir
            } else {
                path.join(dir)
            };
            if dir.is_dir() {
                return Ok(dir);
            }
            bail!(
                "{} points at the git directory {}, which no longer exists",
                dot_git.display(),
                dir.display()
            );
        }
    }
    Ok(PathBuf::from(
        git_output(path, ["rev-parse", "--absolute-git-dir"])?.trim(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_v2_snapshot_reads_branch_counts_and_short_status() {
        let output = [
            "# branch.oid 1111111111111111111111111111111111111111",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -3",
            "1 M. N... 100644 100644 100644 aaaa bbbb staged.txt",
            "1 .M N... 100644 100644 100644 aaaa aaaa has space.txt",
            "2 R. N... 100644 100644 100644 aaaa aaaa R100 new.txt",
            "old.txt",
            "u UU N... 100644 100644 100644 100644 aaaa bbbb cccc conflict.txt",
            "? untracked/",
            "",
        ]
        .join("\0");
        let snapshot = RepoSnapshot::parse(&output);
        assert_eq!(
            snapshot.head.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(snapshot.branch.as_deref(), Some("main"));
        assert_eq!(snapshot.upstream.as_deref(), Some("origin/main"));
        assert_eq!(snapshot.ahead_behind, Some((2, 3)));
        assert_eq!(
            snapshot.short_status,
            "M  staged.txt\n M has space.txt\nR  new.txt\nUU conflict.txt\n?? untracked/"
        );
        assert_eq!(snapshot.label(), "staged+modified");
    }

    #[test]
    fn porcelain_v2_snapshot_of_a_new_detached_clean_checkout() {
        let output = "# branch.oid (initial)\0# branch.head (detached)\0";
        let snapshot = RepoSnapshot::parse(output);
        assert_eq!(snapshot.head, None);
        assert_eq!(snapshot.branch, None);
        assert!(!snapshot.dirty());
        assert_eq!(snapshot.label(), "clean");
    }
}
