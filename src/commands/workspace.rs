//! Project-wide workspace state that is intentionally independent of bundle context.

use crate::commands::bundle::list_open_bundles;
use crate::commands::project::load_project_by_id;
use crate::git::{git_output, git_output_optional, ref_commit_sha};
use crate::ids::short_sha;
use crate::model::{ChangeGroup, CheckoutMode, ProjectRepoEntry};
use crate::output as out;
use crate::review_base;
use crate::status::RepoSnapshot;
use crate::store::{find_knit_root, load_config};
use anyhow::{bail, Context, Result};
use std::path::Path;

pub fn show_workspace_status() -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let root = find_knit_root(&cwd).context("No Knit workspace found.")?;
    let config = load_config(&root)?;
    let project_id = config
        .active_project
        .context("No active Knit project. Run `knit init <name>` first.")?;
    let project = load_project_by_id(&root, &project_id)?;
    let bundles = list_open_bundles(&root)?;

    println!("{} {}", out::heading("Project:"), out::repo(&project_id));
    let mut broken = 0;
    crate::parallel::fan_out(
        &project.repos,
        crate::parallel::local_jobs()?,
        |repo| repo.id.clone(),
        |repo| {
            let state = SourceState::read(repo)?;
            let notes = review_base_notes(repo, &bundles)
                .with_context(|| format!("failed to resolve review bases for {}", repo.id))?;
            Ok((state, notes))
        },
        |_, _| {},
    )
    .into_iter()
    .zip(&project.repos)
    .for_each(|(result, repo)| match result {
        Ok((state, notes)) => print_source_state(repo, &state, &notes),
        Err(error) => {
            broken += 1;
            println!(
                "  {} {}: {}; {}",
                out::repo(&repo.id),
                out::danger("broken"),
                format!("{error:#}").lines().next().unwrap_or_default(),
                source_repair(repo)
            );
        }
    });

    if bundles.is_empty() {
        println!("{} 0", out::heading("Open bundles:"));
    } else {
        let ids: Vec<_> = bundles.iter().map(|bundle| bundle.id.as_str()).collect();
        println!(
            "{} {} ({})",
            out::heading("Open bundles:"),
            bundles.len(),
            ids.join(", ")
        );
    }
    match broken {
        0 => Ok(()),
        1 => bail!("1 source checkout could not be read; its line above says what repairs it."),
        _ => bail!(
            "{broken} source checkouts could not be read; their lines above say what repairs them."
        ),
    }
}

fn print_source_state(repo: &ProjectRepoEntry, state: &SourceState, notes: &[String]) {
    let sha = |sha: &Option<String>| {
        sha.as_deref()
            .map(short_sha)
            .unwrap_or_else(|| "missing".to_string())
    };
    let count = |count: Option<u64>| {
        count
            .map(|value| value.to_string())
            .unwrap_or_else(|| "?".to_string())
    };
    let snapshot = &state.snapshot;
    println!(
        "  {} current={} base={} local={} origin={} ahead={} behind={} {}",
        out::repo(&repo.id),
        out::branch(snapshot.branch.as_deref().unwrap_or("(detached)")),
        out::branch(&repo.base_branch),
        out::sha(sha(&state.local_sha)),
        out::sha(sha(&state.remote_sha)),
        count(state.base_counts.map(|(ahead, _)| ahead)),
        count(state.base_counts.map(|(_, behind)| behind)),
        out::muted(if snapshot.dirty() { "dirty" } else { "clean" })
    );
    if let Some(stale) = state.stale(repo) {
        println!(
            "    {} source checkout is {}.",
            out::warn("stale:"),
            stale.describe()
        );
    }
    if !notes.is_empty() {
        println!(
            "    {} ahead/behind compare {} with origin/{}; open reviews target another base:",
            out::warn("note:"),
            repo.base_branch,
            repo.base_branch
        );
        for note in notes {
            println!("      {note}");
        }
    }
}

/// What brings back a project source checkout that git cannot read.
fn source_repair(repo: &ProjectRepoEntry) -> String {
    if Path::new(&repo.path).exists() {
        "run `knit doctor` to diagnose".to_string()
    } else {
        format!(
            "move it back to {}, or record where it is now with `knit project add {} <new-path>`",
            repo.path, repo.id
        )
    }
}

/// A project source checkout, its configured base and that base's `origin`
/// counterpart, read with as few git processes as the checkout allows.
struct SourceState {
    snapshot: RepoSnapshot,
    local_sha: Option<String>,
    remote_sha: Option<String>,
    /// Local base ahead of and behind `origin/<base>`.
    base_counts: Option<(u64, u64)>,
    /// HEAD ahead of and behind `origin/<base>`.
    head_counts: Option<(u64, u64)>,
}

impl SourceState {
    fn read(repo: &ProjectRepoEntry) -> Result<Self> {
        let cwd = Path::new(&repo.path);
        let snapshot = RepoSnapshot::read(cwd)?;
        let local_ref = format!("refs/heads/{}", repo.base_branch);
        let remote_ref = format!("refs/remotes/origin/{}", repo.base_branch);
        let refs = git_output(
            cwd,
            [
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                local_ref.as_str(),
                remote_ref.as_str(),
            ],
        )?;
        let sha_of = |wanted: &str| {
            refs.lines()
                .filter_map(|line| line.split_once(' '))
                .find(|(name, _)| *name == wanted)
                .map(|(_, sha)| sha.to_string())
        };
        let (local_sha, remote_sha) = (sha_of(&local_ref), sha_of(&remote_ref));
        let tracks_origin_base =
            snapshot.upstream.as_deref() == Some(&format!("origin/{}", repo.base_branch));
        let base_counts = match (&local_sha, &remote_sha) {
            (Some(local), Some(remote)) if local == remote => Some((0, 0)),
            (Some(local), Some(_))
                if tracks_origin_base && snapshot.head.as_ref() == Some(local) =>
            {
                snapshot.ahead_behind
            }
            (Some(_), Some(_)) => counts(cwd, &local_ref, &remote_ref)?,
            _ => None,
        };
        let head_counts = match (&snapshot.head, &remote_sha) {
            (Some(head), Some(_)) if Some(head) == local_sha.as_ref() => base_counts,
            (Some(head), Some(remote)) if head == remote => Some((0, 0)),
            (Some(_), Some(_)) => counts(cwd, "HEAD", &remote_ref)?,
            _ => None,
        };
        Ok(Self {
            snapshot,
            local_sha,
            remote_sha,
            base_counts,
            head_counts,
        })
    }

    fn stale(&self, repo: &ProjectRepoEntry) -> Option<StaleSourceCheckout> {
        let (ahead, behind) = self.head_counts?;
        stale_from(repo, &self.snapshot, ahead, behind)
    }
}

/// `git rev-list --left-right --count from...to`.
fn counts(cwd: &Path, from: &str, to: &str) -> Result<Option<(u64, u64)>> {
    let range = format!("{from}...{to}");
    let Some(output) = git_output_optional(
        cwd,
        ["rev-list", "--left-right", "--count", range.as_str(), "--"],
    )?
    else {
        return Ok(None);
    };
    let mut fields = output.split_whitespace().map(str::parse::<u64>);
    Ok(match (fields.next(), fields.next()) {
        (Some(Ok(ahead)), Some(Ok(behind))) => Some((ahead, behind)),
        _ => None,
    })
}

/// One line per open bundle whose recorded review for this repo targets a
/// base other than the source checkout's `origin/<base>`. Reads cached refs only.
fn review_base_notes(repo: &ProjectRepoEntry, bundles: &[ChangeGroup]) -> Result<Vec<String>> {
    let cwd = Path::new(&repo.path);
    let origin_ref = format!("refs/remotes/origin/{}", repo.base_branch);
    let origin_url = std::cell::OnceCell::new();
    let origin = || {
        origin_url
            .get_or_init(|| review_base::origin_url(cwd))
            .clone()
    };
    let mut notes = Vec::new();
    for bundle in bundles {
        let Some(entry) = bundle.repos.iter().find(|entry| entry.id == repo.id) else {
            continue;
        };
        let Some(base) = review_base::recorded(bundle, entry)? else {
            continue;
        };
        let review = base.review_url.as_deref().unwrap_or_default();
        if let Some(repository) = base.review_outside(origin) {
            notes.push(format!(
                "{}: {review} is in {repository}, but the bundle records no contribution target, so its base is unknown here; `knit --bundle {} rebase` explains how to record it",
                bundle.id, bundle.id
            ));
            continue;
        }
        if base.is_origin_branch(origin, &repo.base_branch) {
            continue;
        }
        let mut note = format!("{}: {review} targets {}", bundle.id, base.label());
        match ref_commit_sha(cwd, &base.tracking_ref(entry)?)? {
            Some(base_sha) => {
                note.push_str(&format!(" {}", out::sha(short_sha(&base_sha))));
                let mut counts = Vec::new();
                if ref_commit_sha(cwd, &origin_ref)?.is_some() {
                    counts.push(format!(
                        "origin/{} behind={}",
                        repo.base_branch,
                        count(cwd, &origin_ref, &base_sha)?
                    ));
                }
                if let Some(branch) = entry.feature_branch.as_deref() {
                    let feature_ref = format!("refs/heads/{branch}");
                    if ref_commit_sha(cwd, &feature_ref)?.is_some() {
                        counts.push(format!(
                            "{branch} behind={}",
                            count(cwd, &feature_ref, &base_sha)?
                        ));
                    }
                }
                if !counts.is_empty() {
                    note.push_str(&format!("; {}", counts.join(", ")));
                }
            }
            None => {
                note.push_str(" (not fetched");
                if base.is_origin() || base.branch == entry.base_branch {
                    note.push_str(&format!("; run `knit --bundle {} fetch`", bundle.id));
                }
                note.push(')');
            }
        }
        notes.push(note);
    }
    Ok(notes)
}

fn count(cwd: &Path, from: &str, to: &str) -> Result<String> {
    git_output(cwd, ["rev-list", "--count", &format!("{from}..{to}")])
}

/// A project source checkout that lacks commits its cached `origin/<base>`
/// has. Landing never moves these checkouts, so they fall behind as work
/// lands. Measured from local refs only: it is as current as the last fetch.
pub(crate) struct StaleSourceCheckout {
    pub repo_id: String,
    pub base_branch: String,
    /// The branch checked out there; `None` for a detached HEAD.
    pub branch: Option<String>,
    pub behind: u64,
    /// Commits on the checkout that `origin/<base>` does not have.
    pub ahead: u64,
    pub dirty: bool,
}

impl StaleSourceCheckout {
    /// Where the checkout is, how far behind, and what brings it up to date.
    pub(crate) fn describe(&self) -> String {
        let base = &self.base_branch;
        let lag = format!(
            "{} behind origin/{base} as of the last fetch",
            commits(self.behind)
        );
        match self.branch.as_deref() {
            Some(branch) if branch == base => {
                if self.dirty {
                    format!(
                        "on {base}, {lag}, and has uncommitted changes; commit or stash them, then run `knit pull --current`"
                    )
                } else if self.ahead > 0 {
                    format!(
                        "on {base}, {lag}, with {} of its own; run `knit pull --current --rebase` to replay its commits on origin/{base}",
                        commits(self.ahead)
                    )
                } else {
                    format!("on {base}, {lag}; run `knit pull --current` to fast-forward it")
                }
            }
            other => {
                let at = other
                    .map(|branch| format!("on {branch}"))
                    .unwrap_or_else(|| "at a detached HEAD".to_string());
                format!(
                    "{at}, {lag}; Knit leaves it there. Switch it to {base} and run `knit pull --current` to read current code, or read in a bundle worktree"
                )
            }
        }
    }
}

fn commits(count: u64) -> String {
    if count == 1 {
        "1 commit".to_string()
    } else {
        format!("{count} commits")
    }
}

/// Compare a project source checkout's HEAD with its cached
/// `origin/<base>`. Never fetches and takes no optional git locks. `None`
/// when the checkout has every commit of that ref, when either side is
/// missing, or when an in-place checkout is on its bundle branch.
pub(crate) fn stale_source_checkout(
    repo: &ProjectRepoEntry,
) -> Result<Option<StaleSourceCheckout>> {
    let cwd = Path::new(&repo.path);
    if !cwd.is_dir() {
        return Ok(None);
    }
    // One git call for the common, up-to-date case. It fails, and the
    // checkout is not reported, when HEAD is unborn or origin/<base> was never
    // fetched.
    let remote_ref = format!("refs/remotes/origin/{}", repo.base_branch);
    let Some((ahead, behind)) = counts(cwd, "HEAD", &remote_ref)? else {
        return Ok(None);
    };
    if behind == 0 {
        return Ok(None);
    }
    Ok(stale_from(repo, &RepoSnapshot::read(cwd)?, ahead, behind))
}

fn stale_from(
    repo: &ProjectRepoEntry,
    snapshot: &RepoSnapshot,
    ahead: u64,
    behind: u64,
) -> Option<StaleSourceCheckout> {
    if behind == 0 {
        return None;
    }
    if repo.checkout_mode == CheckoutMode::InPlace
        && snapshot.branch.as_deref() != Some(repo.base_branch.as_str())
    {
        return None;
    }
    Some(StaleSourceCheckout {
        repo_id: repo.id.clone(),
        base_branch: repo.base_branch.clone(),
        branch: snapshot.branch.clone(),
        behind,
        ahead,
        dirty: snapshot.dirty(),
    })
}

/// For a command run at the workspace base (anywhere in the workspace but
/// inside `.knit/`), list the active project's source checkouts that are
/// behind their cached `origin/<base>`, only those in `repo_ids` when given.
/// Best-effort and offline: it reads local refs only and never fails the
/// command it is printed by.
pub(crate) fn print_stale_source_checkouts_here(to_stderr: bool, repo_ids: Option<&[String]>) {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let Some(root) = find_knit_root(&cwd) else {
        return;
    };
    if cwd.starts_with(root.join(".knit")) {
        return;
    }
    let Some(project_id) = load_config(&root).ok().and_then(|c| c.active_project) else {
        return;
    };
    let Ok(project) = load_project_by_id(&root, &project_id) else {
        return;
    };
    let repos: Vec<ProjectRepoEntry> = project
        .repos
        .into_iter()
        .filter(|repo| repo_ids.is_none_or(|ids| ids.contains(&repo.id)))
        .map(|mut repo| {
            // Run from a source checkout, a relative path would not resolve.
            repo.path = root.join(&repo.path).to_string_lossy().into_owned();
            repo
        })
        .collect();
    let jobs = crate::parallel::local_jobs().unwrap_or(1);
    let lines: Vec<String> = crate::parallel::fan_out(
        &repos,
        jobs,
        |repo| repo.id.clone(),
        stale_source_checkout,
        |_, _| {},
    )
    .into_iter()
    .filter_map(|stale| stale.ok().flatten())
    .map(|stale| {
        format!(
            "  {}: source checkout is {}.",
            out::repo(&stale.repo_id),
            stale.describe()
        )
    })
    .collect();
    if lines.is_empty() {
        return;
    }
    let heading = out::heading("Source checkouts behind their base:");
    if to_stderr {
        eprintln!("\n{heading}");
        lines.iter().for_each(|line| eprintln!("{line}"));
    } else {
        println!("\n{heading}");
        lines.iter().for_each(|line| println!("{line}"));
    }
}
