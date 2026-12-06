use crate::advice;
use crate::checkout::{checkout_dir, checkout_display_path, checkout_mode_label, is_in_place};
use crate::commands::bundle::bundle_state;
use crate::commands::bundle::BundleStatus;
use crate::commands::review_reading::{self, Readiness, ReviewReading};
use crate::model::PublicationEntry;
use crate::output as out;
use crate::providers::publication_for_repo;
use crate::review_base;
use crate::status::RepoSnapshot;
use crate::store::{ensure_workspace_fallback_status_is_unambiguous, load_active_bundle};
use crate::tracking::{behind_note, ledger_drift_for_heads, status_note};
use anyhow::{bail, Result};
use serde::Serialize;

/// Machine-readable `knit status --json` document. A host that drives knit
/// reads this instead of parsing the table; the shape is a contract, so change
/// it only deliberately.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusDocument {
    bundle: String,
    resolved_from: String,
    state: String,
    repos: Vec<StatusRepo>,
    publications: StatusPublications,
    /// Present once a landing merged revert reviews: whether each revert was
    /// proven the exact inverse of the change it undoes.
    #[serde(skip_serializing_if = "Option::is_none")]
    revert_verified: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusRepo {
    id: String,
    /// The branch the checkout is actually on. Null when there is no checkout.
    branch: Option<String>,
    /// The bundle's feature branch. Null before the branch is created.
    expected_branch: Option<String>,
    worktree: String,
    mode: String,
    checkout_present: bool,
    /// `clean`, `dirty`, `broken`, or the missing-checkout reason.
    status: String,
    /// Why a `broken` checkout could not be read, and what repairs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
    /// True when an in-place checkout sits on a branch other than the bundle's.
    wrong_branch: bool,
    /// Commits made outside knit that the ledger has not recorded yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    unrecorded: Option<String>,
    /// The checkout has not caught up with the head the ledger records: the
    /// commits were made elsewhere and `knit pull` brings them in.
    #[serde(skip_serializing_if = "Option::is_none")]
    behind: Option<String>,
    /// Commits on the cached review base (else the configured base) that the
    /// feature branch does not contain yet, as of the last fetch.
    #[serde(skip_serializing_if = "Option::is_none")]
    commits_behind_base: Option<u64>,
    #[serde(skip)]
    base_label: String,
    /// The repo's review as last recorded; `knit status` never asks the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<ReviewReading>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusPublications {
    /// Review objects (PRs/MRs) recorded for this bundle.
    reviews: usize,
    /// Repos tracked in the bundle, for the "1/3 published" reading.
    repos: usize,
    /// `blocked`, `unverified` or `ready`, from the recorded reviews only.
    /// Absent when no review is recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    readiness: Option<Readiness>,
    /// How long a recorded review reading counts as current.
    #[serde(skip_serializing_if = "Option::is_none")]
    fresh_for_seconds: Option<i64>,
}

pub fn show_status(json: bool) -> Result<()> {
    let shown = show_bundle_status(json);
    // At the workspace base, a stale source checkout is the code people read
    // there; say so after the bundle status, or before the error that refuses
    // to pick a bundle. In `--json` mode it goes to stderr.
    let repo_ids = shown.as_ref().ok().map(|(repo_ids, _)| repo_ids.as_slice());
    crate::commands::workspace::print_stale_source_checkouts_here(json, repo_ids);
    match shown?.1 {
        0 => Ok(()),
        1 => bail!("1 checkout could not be read; its row above says what repairs it."),
        broken => {
            bail!("{broken} checkouts could not be read; their rows above say what repairs them.")
        }
    }
}

/// Prints the bundle's status. Returns its repo ids and how many of their
/// checkouts could not be read.
fn show_bundle_status(json: bool) -> Result<(Vec<String>, usize)> {
    let active = load_active_bundle()?;
    crate::commands::handoff::print_location(&active.bundle);
    ensure_workspace_fallback_status_is_unambiguous(&active)?;
    let checkouts: Vec<_> = active
        .bundle
        .repos
        .iter()
        .map(|repo| (repo, checkout_dir(&active, repo)))
        .collect();
    let snapshots = crate::parallel::fan_out(
        &checkouts,
        crate::parallel::local_jobs()?,
        |(repo, _)| repo.id.clone(),
        |(repo, dir)| {
            dir.as_deref()
                .map(|dir| {
                    let snapshot = RepoSnapshot::read(dir)?;
                    let behind = base_behind(&active, repo, dir, &snapshot);
                    Ok((snapshot, behind))
                })
                .transpose()
        },
        |_, _| {},
    );
    let heads: Vec<Option<String>> = snapshots
        .iter()
        .map(|snapshot| match snapshot {
            Ok(Some((snapshot, _))) if !snapshot.rebasing() => snapshot.head.clone(),
            _ => None,
        })
        .collect();
    let drift = ledger_drift_for_heads(&active, &heads)?;
    let (unrecorded, behind) = (drift.unrecorded, drift.behind);
    let state = bundle_state(&active.bundle);
    let readings = review_reading::read_reviews(&active.bundle, chrono::Utc::now());
    let review_for = |repo_id: &str| readings.iter().find(|r| r.repo_id == repo_id).cloned();

    let mut repos = Vec::with_capacity(active.bundle.repos.len());
    for ((repo, dir), snapshot) in checkouts.iter().zip(snapshots) {
        let expected_branch = repo.feature_branch.clone();
        let worktree = checkout_display_path(repo);
        let mode = checkout_mode_label(repo).to_string();
        let unrecorded_note = unrecorded
            .iter()
            .find(|change| change.repo_id == repo.id)
            .map(|change| status_note(change).to_string());
        let behind_note = behind
            .iter()
            .find(|checkout| checkout.repo_id == repo.id)
            .map(behind_note);
        let mut row = StatusRepo {
            id: repo.id.clone(),
            branch: None,
            expected_branch,
            worktree,
            mode,
            checkout_present: dir.is_some(),
            status: String::new(),
            problem: None,
            wrong_branch: false,
            unrecorded: unrecorded_note,
            behind: behind_note,
            commits_behind_base: None,
            base_label: String::new(),
            review: review_for(&repo.id),
        };

        match snapshot {
            Ok(Some((snapshot, behind_base))) => {
                if let Some((count, base)) = behind_base {
                    row.commits_behind_base = Some(count);
                    row.base_label = base;
                }
                let actual_branch = snapshot
                    .branch
                    .clone()
                    .unwrap_or_else(|| "(detached)".to_string());
                row.wrong_branch = is_in_place(repo)
                    && repo.feature_branch.is_some()
                    && Some(&actual_branch) != repo.feature_branch.as_ref();
                row.branch = Some(actual_branch);
                row.status = snapshot.label().to_string();
            }
            Ok(None) => {
                row.status = if is_in_place(repo) {
                    "missing checkout"
                } else {
                    "missing worktree"
                }
                .to_string();
            }
            Err(error) => {
                row.status = "broken".to_string();
                row.problem = Some(format!(
                    "{}; {}",
                    first_line(&error),
                    broken_checkout_repair(repo, dir.as_deref())
                ));
            }
        }
        repos.push(row);
    }
    let broken = repos.iter().filter(|repo| repo.problem.is_some()).count();
    let repo_ids = repos.iter().map(|repo| repo.id.clone()).collect();

    if json {
        let document = StatusDocument {
            bundle: active.bundle.id.clone(),
            resolved_from: active.resolution_source.label().to_string(),
            state: state.as_str().to_string(),
            publications: StatusPublications {
                reviews: recorded_review_count(&active),
                repos: active.bundle.repos.len(),
                readiness: (!readings.is_empty()).then(|| review_reading::readiness(&readings)),
                fresh_for_seconds: (!readings.is_empty())
                    .then_some(review_reading::FRESH_FOR_MINUTES * 60),
            },
            repos,
            revert_verified: latest_revert_verification(&active.bundle).map(|v| v.verified),
        };
        println!("{}", serde_json::to_string_pretty(&document)?);
        return Ok((repo_ids, broken));
    }

    println!(
        "{} {} ({})",
        out::heading("Bundle:"),
        out::node(&active.bundle.id),
        active.resolution_source.label()
    );
    println!("{} {}", out::heading("State:"), out::status(state.as_str()));
    if let Some(verification) = latest_revert_verification(&active.bundle) {
        if verification.verified {
            println!(
                "{} {}",
                out::heading("Revert:"),
                out::ok("revert verified (exact inverse of the landed change)")
            );
        } else {
            println!(
                "{} {}",
                out::heading("Revert:"),
                out::danger("revert NOT verified")
            );
            for (repo_id, files) in &verification.mismatched {
                println!("  {}: {}", out::repo(repo_id), files.join(", "));
            }
        }
    }
    println!();
    println!(
        "{} {} {} {} {}",
        out::header_field("repo", 14),
        out::header_field("branch", 26),
        out::header_field("worktree", 48),
        out::header_field("mode", 10),
        out::heading("status")
    );

    for repo in &repos {
        let expected_branch = repo.expected_branch.as_deref().unwrap_or("(not created)");
        let branch = match (&repo.branch, repo.wrong_branch) {
            (Some(actual), true) => format!("{actual} != {expected_branch}"),
            _ => expected_branch.to_string(),
        };
        let mut label = repo.status.clone();
        if repo.wrong_branch {
            label.push_str(" (wrong branch)");
        }
        if let Some(note) = repo.unrecorded.as_ref().or(repo.behind.as_ref()) {
            label.push_str(&format!(" ({note})"));
        }
        if let Some(count) = repo.commits_behind_base {
            let commits = if count == 1 { "commit" } else { "commits" };
            label.push_str(&format!(" ({count} {commits} behind {})", repo.base_label));
        }
        if let Some(problem) = &repo.problem {
            label.push_str(&format!(": {problem}"));
        } else if repo.status == "missing worktree" && state == BundleStatus::Open {
            label.push_str(&format!(
                " (run `knit --bundle {} bundle worktree`)",
                active.bundle.id
            ));
        }
        println!(
            "{} {} {} {} {}",
            out::repo_field(&repo.id, 14),
            out::branch_field(&branch, 26),
            out::path_field(&repo.worktree, 48),
            out::header_field(&repo.mode, 10),
            out::status(&label)
        );
    }

    if state == BundleStatus::Open {
        print_behind_base_advice(&active, &repos);
    }
    print_publication_summary(&active, &readings);
    print_closed_summary(&active, state);

    Ok((repo_ids, broken))
}

/// Commits on the repo's cached review base that its feature branch lacks, and
/// that base. `None` when it has none, or when the checkout is not on that branch.
fn base_behind(
    active: &crate::store::ActiveBundle,
    repo: &crate::model::RepoEntry,
    dir: &std::path::Path,
    snapshot: &RepoSnapshot,
) -> Option<(u64, String)> {
    if snapshot.rebasing() || snapshot.branch.is_none() || snapshot.branch != repo.feature_branch {
        return None;
    }
    let base = review_base::effective(&active.bundle, repo).ok()?;
    let reference = base.tracking_ref(repo).ok()?;
    snapshot
        .commits_behind(dir, &reference, repo.base_sha.as_deref())
        .ok()
        .filter(|count| *count > 0)
        .map(|count| (count, base.label()))
}

fn print_behind_base_advice(active: &crate::store::ActiveBundle, repos: &[StatusRepo]) {
    let (reviewed, unreviewed): (Vec<&str>, Vec<&str>) = repos
        .iter()
        .filter(|repo| repo.commits_behind_base.is_some())
        .map(|repo| repo.id.as_str())
        .partition(|id| publication_for_repo(&active.bundle, id).is_some());
    let mut commands = Vec::new();
    if !unreviewed.is_empty() {
        commands.push(format!("`knit rebase {}`", unreviewed.join(" ")));
    }
    if !reviewed.is_empty() {
        commands.push(format!("`knit land update --push {}`", reviewed.join(" ")));
    }
    if !commands.is_empty() {
        advice::print(
            &active.root,
            format!(
                "to bring in the newer base commits, run {}.",
                commands.join(" and ")
            ),
        );
    }
}

fn first_line(error: &anyhow::Error) -> String {
    format!("{error:#}")
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// What brings back a bundle checkout that exists but that git cannot read.
fn broken_checkout_repair(repo: &crate::model::RepoEntry, dir: Option<&std::path::Path>) -> String {
    if !std::path::Path::new(&repo.path).exists() {
        return format!(
            "its source repository {} is missing; move it back there (`knit doctor` lists every missing path)",
            repo.path
        );
    }
    match dir {
        Some(dir) if !is_in_place(repo) => format!(
            "run `git -C {} worktree repair {}`, or `knit doctor` to diagnose",
            repo.path,
            dir.display()
        ),
        _ => "run `knit doctor` to diagnose".to_string(),
    }
}

fn latest_revert_verification(
    bundle: &crate::model::ChangeGroup,
) -> Option<&crate::model::RevertVerification> {
    bundle
        .nodes
        .iter()
        .rev()
        .find(|node| node.node_type == "feature.landed")?
        .revert_verification
        .as_ref()
}

fn print_closed_summary(active: &crate::store::ActiveBundle, state: BundleStatus) {
    if state != BundleStatus::Closed {
        return;
    }
    println!();
    println!(
        "{} ledger marker only; generated worktrees and local feature branches are preserved.",
        out::heading("Closed:")
    );
    advice::print(
        &active.root,
        format!(
            "to remove this bundle's local generated state, run `knit bundle delete {} --force --worktrees --branches` (add `--force-branches` if needed).",
            active.bundle.id
        ),
    );
}

fn print_publication_summary(active: &crate::store::ActiveBundle, readings: &[ReviewReading]) {
    if active.bundle.publications.is_empty() || bundle_state(&active.bundle) != BundleStatus::Open {
        return;
    }
    let tracked_count = active.bundle.repos.len();
    let review_count = recorded_review_count(active);
    if review_count == 0 {
        return;
    }

    println!();
    println!(
        "{} {}/{} review object(s) recorded, not landed",
        out::heading("Publications:"),
        review_count,
        tracked_count
    );
    for reading in readings {
        println!(
            "  {} {} {}",
            out::repo_field(&reading.repo_id, 14),
            out::sha(format!("{:<6}", format!("#{}", reading.number))),
            review_line(reading)
        );
    }
    match review_reading::advice(readings) {
        Some(advice) => advice::print(&active.root, advice),
        None => advice::print(
            &active.root,
            "when the user says to land/release, run `knit land` to create or show the plan, then `knit land apply` after inspection; do not merge the host review objects directly.",
        ),
    }
}

fn review_line(reading: &ReviewReading) -> String {
    let line = review_reading::describe(reading);
    if reading.blocked {
        out::danger(&line)
    } else if reading.needs_live_check() {
        out::warn(&line)
    } else if reading.mergeable.is_some() {
        out::ok(&line)
    } else {
        line
    }
}

fn recorded_review_count(active: &crate::store::ActiveBundle) -> usize {
    active
        .bundle
        .publications
        .iter()
        .filter(|publication| is_review_publication(publication))
        .count()
}

fn is_review_publication(publication: &PublicationEntry) -> bool {
    crate::providers::is_review_kind(&publication.kind)
}
