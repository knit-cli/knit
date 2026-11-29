//! `knit snapshot` — the state of the whole project, recorded as one set.
//!
//! A snapshot pins the commit every project repository's configured base
//! points at. Landing writes one automatically; `knit snapshot record` writes
//! one by hand. See `src/snapshot.rs` for the record and its storage.

use crate::git::{
    commit_exists, git_output_optional, git_output_with_timeout, is_ancestor, ref_commit_sha,
    rev_list,
};
use crate::ids::short_sha;
use crate::model::{BundleNode, ChangeGroup, KnitProject, NodeSnapshot};
use crate::output as out;
use crate::snapshot::{
    self, ProjectSnapshot, SnapshotCause, SnapshotLanded, SnapshotRepo, SOURCE_CARRIED,
    SOURCE_FETCHED, SOURCE_LOCAL,
};
use crate::store::{find_knit_root, load_active_bundle, load_config, project_path, read_json};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// How long one repository's base fetch may take. A landing holds the
/// project's landing ownership while it records, so a stalled remote must end
/// in a warning, not in a landing that never finishes.
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// What `record` did.
pub(crate) struct Recorded {
    pub(crate) snapshot: ProjectSnapshot,
    /// False when the state had not changed and the newest record was reused.
    pub(crate) appended: bool,
    pub(crate) warnings: Vec<String>,
}

/// The project a snapshot command speaks for: the active project, or the
/// project of the bundle the command resolves to.
fn resolve_project() -> Result<(PathBuf, String)> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let root = find_knit_root(&cwd)
        .context("Not inside a Knit workspace. Run `knit init <name>` first.")?;
    if let Some(project_id) = load_config(&root)?.active_project {
        if project_path(&root, &project_id).exists() {
            return Ok((root, project_id));
        }
    }
    if let Ok(active) = load_active_bundle() {
        if let Some(project_id) = active.bundle.project_id.clone() {
            if project_path(&root, &project_id).exists() {
                return Ok((root, project_id));
            }
        }
    }
    bail!("Snapshots belong to a project. Run `knit init <name>` and `knit project add` first.")
}

/// The project a bundle belongs to, when that project exists here. A bundle
/// that names no project has no snapshots: the workspace's active project is
/// not assumed, so landing or tagging such a bundle touches nothing new.
pub(crate) fn bundle_project_id(root: &Path, bundle: &ChangeGroup) -> Option<String> {
    let project_id = bundle.project_id.clone()?;
    project_path(root, &project_id)
        .exists()
        .then_some(project_id)
}

fn repo_checkout(root: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

/// Read one repository's base. `known` is a commit the caller already fetched
/// for it.
fn capture_repo(
    checkout: &Path,
    id: &str,
    base_branch: &str,
    known: Option<&String>,
    parent: Option<&SnapshotRepo>,
) -> Result<Option<SnapshotRepo>> {
    let pinned = |sha: String, source: &str| SnapshotRepo {
        id: id.to_string(),
        base_branch: base_branch.to_string(),
        sha,
        source: source.to_string(),
        landed: None,
        extra: BTreeMap::new(),
    };
    if !checkout.exists() {
        // No checkout on this machine: keep what the parent record knew.
        return Ok(parent
            .filter(|parent| parent.base_branch == base_branch)
            .map(|parent| pinned(parent.sha.clone(), SOURCE_CARRIED)));
    }
    let has_origin = git_output_optional(checkout, ["remote", "get-url", "origin"])?.is_some();
    let source = if has_origin {
        SOURCE_FETCHED
    } else {
        SOURCE_LOCAL
    };
    if let Some(sha) = known {
        return Ok(Some(pinned(sha.clone(), source)));
    }
    if has_origin {
        let remote_ref = format!("refs/remotes/origin/{base_branch}");
        let refspec = format!("+refs/heads/{base_branch}:{remote_ref}");
        git_output_with_timeout(
            checkout,
            ["fetch", "--no-tags", "origin", &refspec],
            FETCH_TIMEOUT,
        )?;
        let sha = ref_commit_sha(checkout, &remote_ref)?
            .with_context(|| format!("no `{remote_ref}` after fetch"))?;
        return Ok(Some(pinned(sha, source)));
    }
    let sha = ref_commit_sha(checkout, base_branch)?
        .with_context(|| format!("no local configured base `{base_branch}`"))?;
    Ok(Some(pinned(sha, source)))
}

/// Fetch every project repository's base and pin it. All repositories are
/// read before anything is written, and a failed fetch fails the capture: a
/// record must not silently hold an old commit for a repository that is here.
fn capture(
    root: &Path,
    project: &KnitProject,
    parent: Option<&ProjectSnapshot>,
    known: &BTreeMap<String, String>,
) -> Result<Vec<SnapshotRepo>> {
    let results: Vec<(String, Result<Option<SnapshotRepo>>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = project
            .repos
            .iter()
            .map(|repo| {
                let checkout = repo_checkout(root, &repo.path);
                let parent = parent.and_then(|parent| parent.pin(&repo.id));
                scope.spawn(move || {
                    (
                        repo.id.clone(),
                        capture_repo(
                            &checkout,
                            &repo.id,
                            &repo.base_branch,
                            known.get(&repo.id),
                            parent,
                        ),
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .expect("snapshot fetch worker thread panicked")
            })
            .collect()
    });
    let mut repos = Vec::new();
    let mut failures = Vec::new();
    for (repo_id, result) in results {
        match result {
            Ok(Some(repo)) => repos.push(repo),
            Ok(None) => {}
            Err(error) => failures.push(format!("{repo_id}: {error:#}")),
        }
    }
    if !failures.is_empty() {
        bail!("snapshot fetch failed:\n{}", failures.join("\n"));
    }
    Ok(repos)
}

/// Record the project's current state.
///
/// `landed` names the repositories a landing merged, by project repository ID,
/// with the merge receipts. `known` holds base commits the caller has already
/// fetched. Appends nothing when the state equals the newest record's.
pub(crate) fn record(
    root: &Path,
    project_id: &str,
    cause: SnapshotCause,
    landed: &BTreeMap<String, SnapshotLanded>,
    known: &BTreeMap<String, String>,
) -> Result<Recorded> {
    let project: KnitProject = read_json(&project_path(root, project_id))?;
    if project.repos.is_empty() {
        bail!(
            "Project `{project_id}` has no repositories. Run `knit project add <id> <path>` first."
        );
    }
    let existing = snapshot::load_snapshots(root, project_id)?;
    // A landing that is resumed after its record was written must find that
    // record, not write a second one.
    if let Some(run_id) = cause.run_id.as_deref() {
        if let Some(done) = existing
            .iter()
            .find(|snapshot| snapshot.cause.run_id.as_deref() == Some(run_id))
        {
            return Ok(Recorded {
                snapshot: done.clone(),
                appended: false,
                warnings: Vec::new(),
            });
        }
    }
    let heads = snapshot::heads(&existing);
    let newest = snapshot::latest(&existing);
    let mut repos = capture(root, &project, newest, known)?;

    let mut warnings = Vec::new();
    for repo in &mut repos {
        let Some(receipt) = landed.get(&repo.id) else {
            continue;
        };
        if repo.sha != receipt.revision {
            let checkout = project
                .repos
                .iter()
                .find(|entry| entry.id == repo.id)
                .map(|entry| repo_checkout(root, &entry.path));
            let contains = checkout
                .as_deref()
                .is_some_and(|checkout| is_ancestor(checkout, &receipt.revision, &repo.sha));
            warnings.push(if contains {
                format!(
                    "{}: {} moved to {} after the landing merged {}; the snapshot pins the newer commit.",
                    repo.id,
                    repo.base_branch,
                    short_sha(&repo.sha),
                    short_sha(&receipt.revision)
                )
            } else {
                format!(
                    "{}: {} is at {}, which does not contain the landed commit {}.",
                    repo.id,
                    repo.base_branch,
                    short_sha(&repo.sha),
                    short_sha(&receipt.revision)
                )
            });
        }
        repo.landed = Some(receipt.clone());
    }
    for entry in &project.repos {
        if !repos.iter().any(|repo| repo.id == entry.id) {
            warnings.push(format!(
                "{}: no checkout on this machine and no earlier record; left out.",
                entry.id
            ));
        }
    }

    let candidate = ProjectSnapshot::build(
        project_id,
        heads.iter().map(|head| head.id.clone()).collect(),
        cause,
        repos,
        project.repos.len(),
        now_iso(),
    );
    if let Some(newest) = newest {
        let same_state = newest.state_id == candidate.state_id;
        let adds_nothing = newest.complete || !candidate.complete;
        if heads.len() == 1 && same_state && adds_nothing {
            return Ok(Recorded {
                snapshot: newest.clone(),
                appended: false,
                warnings,
            });
        }
    }
    snapshot::append_snapshots(root, project_id, std::slice::from_ref(&candidate))?;
    // The history event carries the record to `knit log` and to sync remotes.
    // The record is already written; if the ledger is busy, the next history
    // refresh derives the same event from the file.
    if let Err(error) = crate::history::append_history_events(
        root,
        project_id,
        &[snapshot::history_event(&candidate)],
    ) {
        warnings.push(format!(
            "the snapshot is recorded, but its history event is not yet ({error:#}); `knit history refresh` adds it."
        ));
    }
    Ok(Recorded {
        snapshot: candidate,
        appended: true,
        warnings,
    })
}

/// The merge receipts of a finished v0.2 land run, keyed by repository: the
/// base before the merge and the commit the merge produced. Only merges into
/// a repository's configured base count; a merge into another branch did not
/// move the state a snapshot describes.
pub(crate) fn landed_receipts(
    run: &Value,
    project: &KnitProject,
) -> BTreeMap<String, SnapshotLanded> {
    let mut landed = BTreeMap::new();
    for step in run["steps"].as_array().into_iter().flatten() {
        if step["status"] != "succeeded"
            || !matches!(step["type"].as_str(), Some("merge_pr" | "merge_branch"))
        {
            continue;
        }
        let (Some(repo_id), Some(revision)) =
            (step["repoId"].as_str(), step["output"]["revision"].as_str())
        else {
            continue;
        };
        let Some(entry) = project.repos.iter().find(|entry| entry.id == repo_id) else {
            continue;
        };
        let target = step["output"]["targetBranch"]
            .as_str()
            .or_else(|| step["before"]["targetBranch"].as_str())
            .or_else(|| step["targetBranch"].as_str());
        if target.is_some_and(|target| target != entry.base_branch) {
            continue;
        }
        landed.insert(
            repo_id.to_string(),
            SnapshotLanded {
                before: step["before"]["revision"].as_str().map(str::to_owned),
                revision: revision.to_string(),
                extra: BTreeMap::new(),
            },
        );
    }
    landed
}

/// Record the state a terminal landing produced and point the bundle's
/// `feature.landed` node at it. Returns `None` for a bundle without a project.
pub(crate) fn record_for_landing(
    root: &Path,
    bundle: &mut ChangeGroup,
    run_id: &str,
    run: Option<&Value>,
) -> Result<Option<Recorded>> {
    let Some(project_id) = bundle_project_id(root, bundle) else {
        return Ok(None);
    };
    // A run that is resumed after it recorded must not capture a second,
    // later state. The node's pointer is saved before the run marks the step.
    if let Some(state_id) = landed_node(bundle, run_id)
        .and_then(|node| node.snapshot.as_ref())
        .map(|pointer| pointer.state_id.clone())
    {
        let existing = snapshot::load_snapshots(root, &project_id)?;
        if let Ok(found) = snapshot::find(&existing, &state_id) {
            return Ok(Some(Recorded {
                snapshot: found.clone(),
                appended: false,
                warnings: Vec::new(),
            }));
        }
    }
    let project: KnitProject = read_json(&project_path(root, &project_id))?;
    let landed = run
        .map(|run| landed_receipts(run, &project))
        .unwrap_or_default();
    let node_id = landed_node(bundle, run_id).map(|node| node.id.clone());
    let recorded = record(
        root,
        &project_id,
        SnapshotCause::landing(&bundle.id, run_id, node_id.as_deref()),
        &landed,
        &BTreeMap::new(),
    )?;
    if let Some(node) = landed_node_mut(bundle, run_id) {
        node.snapshot = Some(NodeSnapshot {
            state_id: recorded.snapshot.state_id.clone(),
            exact: None,
        });
    }
    Ok(Some(recorded))
}

fn landed_node<'a>(bundle: &'a ChangeGroup, run_id: &str) -> Option<&'a BundleNode> {
    bundle
        .nodes
        .iter()
        .rev()
        .find(|node| node.node_type == "feature.landed" && node.run_id.as_deref() == Some(run_id))
}

fn landed_node_mut<'a>(bundle: &'a mut ChangeGroup, run_id: &str) -> Option<&'a mut BundleNode> {
    bundle
        .nodes
        .iter_mut()
        .rev()
        .find(|node| node.node_type == "feature.landed" && node.run_id.as_deref() == Some(run_id))
}

/// Print what a landing's snapshot step did.
pub(crate) fn print_landing_result(recorded: &Recorded) {
    for warning in &recorded.warnings {
        crate::human!("{} {warning}", out::warn("warning:"));
    }
    let verb = if recorded.appended {
        "recorded"
    } else {
        "unchanged"
    };
    crate::human!(
        "{} {} {}",
        out::heading("Snapshot:"),
        out::node(&recorded.snapshot.state_id),
        out::muted(verb)
    );
}

/// The snapshot a bundle's bases came from: the newest record that pins every
/// one of the bundle's base commits, or else the newest record, marked inexact.
pub(crate) fn base_snapshot_for(
    snapshots: &[ProjectSnapshot],
    bundle: &ChangeGroup,
) -> Option<NodeSnapshot> {
    let newest = snapshot::latest(snapshots)?;
    let matches = |snapshot: &ProjectSnapshot| {
        let mut any = false;
        for repo in &bundle.repos {
            let Some(base) = repo.base_sha.as_deref() else {
                continue;
            };
            match snapshot.pin(&repo.id) {
                Some(pin) if pin.sha == base => any = true,
                _ => return false,
            }
        }
        any
    };
    if let Some(exact) = snapshots.iter().rev().find(|snapshot| matches(snapshot)) {
        return Some(NodeSnapshot {
            state_id: exact.state_id.clone(),
            exact: Some(true),
        });
    }
    Some(NodeSnapshot {
        state_id: newest.state_id.clone(),
        exact: Some(false),
    })
}

fn print_snapshot(snapshot: &ProjectSnapshot) {
    crate::human!(
        "{} {} {}",
        out::heading("Snapshot:"),
        out::node(&snapshot.state_id),
        out::muted(format!("({})", snapshot.id))
    );
    crate::human!(
        "  {} {}, {}",
        out::muted("recorded"),
        snapshot.recorded_at,
        snapshot.cause.describe()
    );
    let width = snapshot
        .repos
        .iter()
        .map(|repo| repo.id.len())
        .max()
        .unwrap_or(0);
    for repo in &snapshot.repos {
        let landed = repo
            .landed
            .as_ref()
            .map(|landed| match &landed.before {
                Some(before) => format!(
                    "  landed {}..{}",
                    short_sha(before),
                    short_sha(&landed.revision)
                ),
                None => format!("  landed {}", short_sha(&landed.revision)),
            })
            .unwrap_or_default();
        crate::human!(
            "  {}  {}  {}  {}{}",
            out::repo_field(&repo.id, width),
            out::branch(&repo.base_branch),
            out::sha(short_sha(&repo.sha)),
            out::muted(&repo.source),
            landed
        );
    }
    if !snapshot.complete {
        crate::human!(
            "  {}",
            out::warn(
                "incomplete: some repositories were not read on the machine that recorded this."
            )
        );
    }
}

fn print_json(value: &Value) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).context("failed to encode JSON")?
    );
    Ok(())
}

/// `knit snapshot`: the newest recorded state.
pub fn show_latest_snapshot(json_output: bool) -> Result<()> {
    let (root, project_id) = resolve_project()?;
    let snapshots = snapshot::load_snapshots(&root, &project_id)?;
    let heads = snapshot::heads(&snapshots);
    let newest = snapshot::latest(&snapshots);
    if json_output {
        return print_json(&json!({
            "projectId": project_id,
            "snapshot": newest,
            "heads": heads.iter().map(|head| head.id.clone()).collect::<Vec<_>>(),
        }));
    }
    let Some(newest) = newest else {
        crate::human!(
            "{}",
            out::muted(format!(
                "No snapshot recorded for project `{project_id}` yet. Record one with `knit snapshot record`."
            ))
        );
        return Ok(());
    };
    print_snapshot(newest);
    if heads.len() > 1 {
        crate::human!(
            "{} {} newest records exist ({}); the next record will join them.",
            out::warn("note:"),
            heads.len(),
            heads
                .iter()
                .map(|head| head.state_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

/// `knit snapshot record`: fetch every base and record the state by hand.
pub fn record_snapshot(json_output: bool) -> Result<()> {
    if json_output {
        crate::output::route_human_lines_to_stderr();
    }
    let (root, project_id) = resolve_project()?;
    let recorded = record(
        &root,
        &project_id,
        SnapshotCause::observed(),
        &BTreeMap::new(),
        &BTreeMap::new(),
    )?;
    if json_output {
        return print_json(&json!({
            "snapshot": recorded.snapshot,
            "appended": recorded.appended,
            "warnings": recorded.warnings,
        }));
    }
    for warning in &recorded.warnings {
        crate::human!("{} {warning}", out::warn("warning:"));
    }
    print_snapshot(&recorded.snapshot);
    if !recorded.appended {
        crate::human!(
            "{}",
            out::muted("Nothing changed since this record; no new snapshot was written.")
        );
    }
    Ok(())
}

/// A tag names a snapshot: find the state recorded on the tag's ledger node.
fn tag_state_id(root: &Path, name: &str) -> Option<String> {
    let dir = root.join(".knit/bundles");
    let needle = format!("\"{name}\"");
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        // Most workspaces hold many bundles and few tags: skip the parse
        // unless the file can contain this tag.
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if !text.contains("tag.created") || !text.contains(&needle) {
            continue;
        }
        let Ok(bundle) = serde_json::from_str::<ChangeGroup>(&text) else {
            continue;
        };
        let state = bundle.nodes.iter().rev().find_map(|node| {
            (node.node_type == "tag.created" && node.title.as_deref() == Some(name))
                .then(|| node.snapshot.as_ref().map(|s| s.state_id.clone()))
                .flatten()
        });
        if state.is_some() {
            return state;
        }
    }
    None
}

fn resolve_selector<'a>(
    root: &Path,
    snapshots: &'a [ProjectSnapshot],
    selector: &str,
) -> Result<&'a ProjectSnapshot> {
    match snapshot::find(snapshots, selector) {
        Ok(found) => Ok(found),
        Err(error) => {
            let name = selector.strip_prefix("knit/").unwrap_or(selector);
            match tag_state_id(root, name) {
                Some(state) => snapshot::find(snapshots, &state),
                None => Err(error),
            }
        }
    }
}

/// `knit snapshot show <id>`: one record, by state ID, record ID or tag name.
pub fn show_snapshot(selector: &str, json_output: bool) -> Result<()> {
    let (root, project_id) = resolve_project()?;
    let snapshots = snapshot::load_snapshots(&root, &project_id)?;
    let found = resolve_selector(&root, &snapshots, selector)?;
    if json_output {
        return print_json(&serde_json::to_value(found)?);
    }
    print_snapshot(found);
    Ok(())
}

/// `knit snapshot diff <a> <b>`: what moved between two states, and which
/// bundles landed in between. Reads local data only; it does not fetch.
pub fn diff_snapshots(from: &str, to: &str, json_output: bool) -> Result<()> {
    let (root, project_id) = resolve_project()?;
    let project: KnitProject = read_json(&project_path(&root, &project_id))?;
    let snapshots = snapshot::load_snapshots(&root, &project_id)?;
    let from = resolve_selector(&root, &snapshots, from)?;
    let to = resolve_selector(&root, &snapshots, to)?;

    let mut ids: Vec<&str> = from
        .repos
        .iter()
        .chain(to.repos.iter())
        .map(|repo| repo.id.as_str())
        .collect();
    ids.sort_unstable();
    ids.dedup();

    let mut repos = Vec::new();
    for id in ids {
        let before = from.pin(id).map(|pin| pin.sha.clone());
        let after = to.pin(id).map(|pin| pin.sha.clone());
        if before == after {
            continue;
        }
        // The commit count needs both commits in the local checkout and a
        // straight line between them; otherwise it stays unknown.
        let commits = match (&before, &after) {
            (Some(before), Some(after)) => project
                .repos
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| repo_checkout(&root, &entry.path))
                .filter(|checkout| {
                    checkout.exists()
                        && commit_exists(checkout, before)
                        && commit_exists(checkout, after)
                        && is_ancestor(checkout, before, after)
                })
                .and_then(|checkout| rev_list(&checkout, before, after).ok())
                .map(|commits| commits.len()),
            _ => None,
        };
        repos.push(json!({"id": id, "from": before, "to": after, "commits": commits}));
    }
    let records: Vec<Value> = snapshot::between(&snapshots, from, to)
        .iter()
        .map(|record| {
            json!({
                "id": record.id,
                "stateId": record.state_id,
                "recordedAt": record.recorded_at,
                "cause": record.cause,
            })
        })
        .collect();

    if json_output {
        return print_json(&json!({
            "from": from.state_id,
            "to": to.state_id,
            "repos": repos,
            "records": records,
        }));
    }

    crate::human!(
        "{} {} {} {}",
        out::heading("Snapshot diff:"),
        out::node(&from.state_id),
        out::muted("->"),
        out::node(&to.state_id)
    );
    if repos.is_empty() {
        crate::human!("  {}", out::muted("No repository moved."));
    }
    let width = repos
        .iter()
        .filter_map(|repo| repo["id"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(0);
    for repo in &repos {
        let side = |value: &Value| {
            value
                .as_str()
                .map(short_sha)
                .unwrap_or_else(|| "-".to_string())
        };
        let count = match repo["commits"].as_u64() {
            Some(1) => "  1 commit".to_string(),
            Some(count) => format!("  {count} commits"),
            None => String::new(),
        };
        crate::human!(
            "  {}  {}..{}{}",
            out::repo_field(repo["id"].as_str().unwrap_or_default(), width),
            out::sha(side(&repo["from"])),
            out::sha(side(&repo["to"])),
            out::muted(count)
        );
    }
    if !records.is_empty() {
        crate::human!("{}", out::heading("In between:"));
        for record in snapshot::between(&snapshots, from, to) {
            crate::human!(
                "  {}  {}  {}",
                out::node(&record.state_id),
                record.recorded_at,
                record.cause.describe()
            );
        }
    }
    Ok(())
}
