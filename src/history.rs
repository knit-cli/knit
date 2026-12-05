mod base;

use crate::ids::short_sha;
use crate::model::{
    BundleNode, ChangeGroup, CommitDetail, HistoryEvent, RepoChange, RepoEntry,
    HISTORY_EVENT_SCHEMA_VERSION,
};
use crate::store::{
    acquire_history_lock, atomic_write, history_path, load_config, project_path, WriteMode,
};
use crate::time::now_iso;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Read a bundle's effective node sequence, including unmigrated legacy groups.
/// Native node order is authoritative; missing groups are inserted by date.
pub fn bundle_history_nodes(bundle: &ChangeGroup) -> Vec<BundleNode> {
    let mut nodes = bundle.nodes.clone();
    for group in &bundle.commit_groups {
        if nodes.iter().any(|node| {
            node.id == group.id
                || (matches!(node.node_type.as_str(), "commit.group" | "revert.group")
                    && node.commit_group_id.as_deref() == Some(group.id.as_str()))
        }) {
            continue;
        }
        let position = nodes
            .iter()
            .position(|node| {
                crate::selectors::is_loggable_node(node)
                    && match (
                        chrono::DateTime::parse_from_rfc3339(&node.created_at),
                        chrono::DateTime::parse_from_rfc3339(&group.created_at),
                    ) {
                        (Ok(node_time), Ok(group_time)) => node_time > group_time,
                        _ => node.created_at > group.created_at,
                    }
            })
            .unwrap_or(nodes.len());
        nodes.insert(
            position,
            BundleNode::commit_group(
                group.id.clone(),
                group.created_at.clone(),
                group.message.clone(),
                group.commits.clone(),
                Vec::new(),
            ),
        );
    }
    nodes
}

/// Derive a local snapshot using only portable recorded detail, without Git or writes.
pub fn bundle_history_snapshot(bundle: &ChangeGroup) -> Vec<HistoryEvent> {
    let mut snapshot = bundle.clone();
    snapshot.nodes = bundle_history_nodes(bundle);
    let mut lookup = CommitLookup::new(Path::new(""));
    lookup.allow_git = false;
    let project_id = bundle.project_id.as_deref().unwrap_or("");
    let mut events = events_for_bundle(project_id, &snapshot, &mut lookup, None);
    let represented = events
        .iter()
        .filter_map(|event| event.node_id.clone())
        .collect::<BTreeSet<_>>();
    // Some loggable nodes (handoffs and unpinned checkpoints, for example)
    // have no commit/lifecycle event projection. They remain inspectable.
    for node in &snapshot.nodes {
        if represented.contains(&node.id) || !crate::selectors::is_loggable_node(node) {
            continue;
        }
        let repo_ids = node.repo_ids.clone().unwrap_or_default();
        let targets = if repo_ids.is_empty() {
            vec![None]
        } else {
            repo_ids.iter().map(|id| Some(id.as_str())).collect()
        };
        for repo_id in targets {
            let id = history_event_id(&[
                project_id,
                &bundle.id,
                repo_id.unwrap_or(""),
                &node.id,
                &node.node_type,
                &node.node_type,
                "",
            ]);
            events.push(history_event(
                project_id,
                bundle,
                repo_id.and_then(|id| bundle.repos.iter().find(|repo| repo.id == id)),
                id,
                &node.node_type,
                repo_id,
                None,
                None,
                &node.id,
                &node.node_type,
                node.commit_group_id.as_deref(),
                node.title.as_deref(),
                node.message.as_deref().or(node.title.as_deref()),
                &node.created_at,
            ));
        }
    }
    events
}

/// See [`base::tip_event_ids`].
pub fn base_tip_event_ids(root: &Path, project_id: &str) -> Result<Vec<(String, String)>> {
    base::tip_event_ids(root, project_id)
}

/// One repository a landing put work on: the branch it landed in and, when
/// the landing knows it, the commit it left on that branch on the remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandedBase {
    pub repo_id: String,
    pub branch: String,
    pub revision: Option<String>,
}

/// Record the `base.commit` events a landing created, for the repositories it
/// landed in on their configured base branch, without waiting for a refresh.
/// See [`base::landed_events`] for what is observed; landings into any other
/// branch record nothing here. Never fetches. The project is the bundle's, or
/// the workspace's active project when the landing has no bundle.
pub fn record_landed_base_commits(
    root: &Path,
    bundle: Option<&ChangeGroup>,
    landed: &[LandedBase],
) -> Result<usize> {
    if landed.is_empty() {
        return Ok(0);
    }
    let project_id = match bundle {
        Some(bundle) => history_project_id(root, bundle)?,
        None => load_config(root)
            .ok()
            .and_then(|config| config.active_project)
            .filter(|project_id| project_path(root, project_id).exists()),
    };
    let Some(project_id) = project_id else {
        return Ok(0);
    };
    let bundles = project_bundles(root, &project_id)?;
    let events = base::landed_events(root, &project_id, &bundles, landed)?;
    append_history_events(root, &project_id, &events)
}

/// [`record_landed_base_commits`] for a landing command. The merges already
/// happened, so recording is bookkeeping: a failure is a warning that says
/// how to catch up, never a failed or rolled-back landing.
pub fn record_landed_base_commits_or_warn(
    root: &Path,
    bundle: Option<&ChangeGroup>,
    landed: &[LandedBase],
) {
    if let Err(error) = record_landed_base_commits(root, bundle, landed) {
        crate::human!(
            "{} the landing went through, but the base commits it created were not recorded in the project history ({error:#}). Run `knit history refresh` to record them.",
            crate::output::warn("warning:")
        );
    }
}

pub fn record_bundle_history(root: &Path, bundle: &ChangeGroup) -> Result<usize> {
    let Some(project_id) = history_project_id(root, bundle)? else {
        return Ok(0);
    };

    // Event ids do not depend on commit detail, so a pass without Git names
    // them; only events the ledger lacks are then resolved against Git.
    let mut offline = CommitLookup::new(root);
    offline.allow_git = false;
    let event_ids = events_for_bundle(&project_id, bundle, &mut offline, None)
        .into_iter()
        .map(|event| event.event_id)
        .collect::<Vec<_>>();
    if event_ids.is_empty() {
        return Ok(0);
    }
    let _lock = acquire_history_lock(root, &project_id)?;
    prepare_ledger(root, &project_id)?;
    let recorded = crate::history_query::recorded_event_ids_locked(root, &project_id, &event_ids)?;
    let mut lookup = CommitLookup::new(root);
    let events = events_for_bundle(&project_id, bundle, &mut lookup, Some(&recorded));
    append_unrecorded(root, &project_id, &events, recorded)
}

/// [`record_bundle_history`] after a bundle save: the artifact is already
/// written, so a history failure is a warning, never a failed command.
pub fn record_bundle_history_or_warn(root: &Path, bundle: &ChangeGroup) {
    if let Err(error) = record_bundle_history(root, bundle) {
        crate::human!(
            "{} bundle `{}` was saved, but its events were not recorded in the project history ({error:#}). Run `knit history refresh` to record them.",
            crate::output::warn("warning:"),
            bundle.id
        );
    }
}

/// Record missing events from every bundle artifact in the project, including
/// archived and landed ones. The sweep reads the ledger once up front,
/// generates events for all bundles into one batch, drops the ids that are
/// already recorded, and appends the rest through a single
/// [`append_history_events`] call — which rereads the ledger under its lock to
/// dedupe against concurrent writers. Appending per bundle instead would
/// reread and reparse the whole ledger once per bundle, which stalls any
/// project with a large ledger.
pub fn refresh_project_history(root: &Path, project_id: &str) -> Result<usize> {
    let bundles = project_bundles(root, project_id)?;
    let recorded = recorded_event_ids(root, project_id)?;
    let mut lookup = CommitLookup::new(root);
    let mut generated = base::events(root, project_id, &bundles)?;
    for (_, bundle) in bundles {
        generated.extend(events_for_bundle(
            project_id,
            &bundle,
            &mut lookup,
            Some(&recorded),
        ));
    }
    let fresh = generated
        .into_iter()
        .filter(|event| !recorded.contains(&event.event_id))
        .collect::<Vec<_>>();
    append_history_events(root, project_id, &fresh)
}

/// Outcome of a rebuild: how many recorded events were rewritten with fresher
/// detail, how many are new, and how many were kept because no bundle artifact
/// generates them any more.
#[derive(Debug, Clone, Copy, Default)]
pub struct RebuildSummary {
    pub replaced: usize,
    pub added: usize,
    pub preserved: usize,
}

/// Regenerate the whole project ledger from the bundle artifacts on disk,
/// replacing recorded events with their freshly enriched form. Event ids are
/// derived from the bundle/node/commit identity alone, so a regenerated event
/// lands on top of the one it supersedes and messages and times improve in
/// place. Events no artifact generates any more — a deleted bundle's — are
/// preserved, so a rebuild never loses recorded history.
pub fn rebuild_project_history(root: &Path, project_id: &str) -> Result<RebuildSummary> {
    let bundles = project_bundles(root, project_id)?;
    let mut lookup = CommitLookup::new(root);
    let mut generated = base::events(root, project_id, &bundles)?;
    for (_, bundle) in &bundles {
        generated.extend(events_for_bundle(project_id, bundle, &mut lookup, None));
    }

    let _lock = acquire_history_lock(root, project_id)?;
    // A rebuild is the repair for an unreadable ledger, so it drops unreadable lines.
    let existing = read_history_file(&history_path(root, project_id), project_id, true)?;
    let mut by_id = generated
        .into_iter()
        .map(|event| (event.event_id.clone(), event))
        .collect::<BTreeMap<_, _>>();

    let mut summary = RebuildSummary::default();
    let mut ordered = Vec::with_capacity(existing.len());
    for event in existing {
        match by_id.remove(&event.event_id) {
            Some(mut fresh) => {
                // The original record time is part of the ledger's account of
                // itself; only the projected detail is rewritten.
                fresh.recorded_at = event.recorded_at.clone();
                fresh.recorded_by = event.recorded_by.clone();
                summary.replaced += 1;
                ordered.push(fresh);
            }
            None => {
                summary.preserved += 1;
                ordered.push(event);
            }
        }
    }
    summary.added = by_id.len();
    ordered.extend(by_id.into_values());

    write_history_events(root, project_id, &ordered)?;
    Ok(summary)
}

pub fn load_history_events(root: &Path, project_id: &str) -> Result<Vec<HistoryEvent>> {
    read_history_file(&history_path(root, project_id), project_id, false)
}

fn read_history_file(
    path: &Path,
    project_id: &str,
    drop_unreadable: bool,
) -> Result<Vec<HistoryEvent>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let complete = text.is_empty() || text.ends_with('\n');
    let line_count = text.lines().count();
    let mut events = Vec::new();
    let mut dropped = 0usize;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str(line) {
            Ok(event) => events.push(event),
            Err(_) if !complete && index + 1 == line_count => warn_torn_tail(path),
            Err(_) if drop_unreadable => dropped += 1,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to parse history event at {}:{}. Run `knit history refresh --rebuild --project {project_id}` to rebuild the ledger from the bundle artifacts",
                        path.display(),
                        index + 1
                    )
                })
            }
        }
    }
    if dropped > 0 {
        crate::human!(
            "{} dropped {dropped} unreadable line(s) from {}",
            crate::output::warn("warning:"),
            path.display()
        );
    }
    Ok(events)
}

pub(crate) fn warn_torn_tail(path: &Path) {
    crate::human!(
        "{} ignoring the unfinished last line of {} (an interrupted write); the next history update removes it.",
        crate::output::warn("warning:"),
        path.display()
    );
}

pub fn append_history_events(
    root: &Path,
    project_id: &str,
    events: &[HistoryEvent],
) -> Result<usize> {
    if events.is_empty() {
        return Ok(0);
    }

    let _lock = acquire_history_lock(root, project_id)?;
    prepare_ledger(root, project_id)?;
    let event_ids = events
        .iter()
        .map(|event| event.event_id.clone())
        .collect::<Vec<_>>();
    let recorded = crate::history_query::recorded_event_ids_locked(root, project_id, &event_ids)?;
    append_unrecorded(root, project_id, events, recorded)
}

fn prepare_ledger(root: &Path, project_id: &str) -> Result<()> {
    let path = history_path(root, project_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    repair_torn_tail(&path)
}

/// Append the events whose ids are not in `seen`. Caller holds the history lock.
fn append_unrecorded(
    root: &Path,
    project_id: &str,
    events: &[HistoryEvent],
    mut seen: BTreeSet<String>,
) -> Result<usize> {
    let path = history_path(root, project_id);
    let mut encoded = String::new();
    let mut appended = 0;
    for event in events {
        if !seen.insert(event.event_id.clone()) {
            continue;
        }
        encoded.push_str(&serde_json::to_string(event).context("failed to encode history event")?);
        encoded.push('\n');
        appended += 1;
    }
    if appended == 0 {
        return Ok(0);
    }
    // One write, so an interruption leaves at most one unfinished last line.
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(encoded.as_bytes()))
        .with_context(|| format!("failed to append {}", path.display()))?;
    Ok(appended)
}

/// Make the ledger end in a newline: finish a last line that is a whole
/// event, or cut an unfinished one that never was. Caller holds the history lock.
fn repair_torn_tail(path: &Path) -> Result<()> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to open {}", path.display()))
        }
    };
    let len = file
        .metadata()
        .with_context(|| format!("failed to read {}", path.display()))?
        .len();
    if len == 0 {
        return Ok(());
    }
    let mut last = [0u8; 1];
    file.seek(SeekFrom::Start(len - 1))
        .and_then(|_| file.read_exact(&mut last))
        .with_context(|| format!("failed to read {}", path.display()))?;
    if last[0] == b'\n' {
        return Ok(());
    }

    // Walk back in blocks to the last newline; the tail is one line long.
    let mut tail = Vec::new();
    let mut end = len;
    let line_start = loop {
        let start = end.saturating_sub(64 * 1024);
        let mut block = vec![0u8; (end - start) as usize];
        file.seek(SeekFrom::Start(start))
            .and_then(|_| file.read_exact(&mut block))
            .with_context(|| format!("failed to read {}", path.display()))?;
        let newline = block.iter().rposition(|byte| *byte == b'\n');
        let from = newline.map_or(0, |index| index + 1);
        block.drain(..from);
        block.extend_from_slice(&tail);
        tail = block;
        match newline {
            Some(index) => break start + index as u64 + 1,
            None if start == 0 => break 0,
            None => end = start,
        }
    };
    let whole = std::str::from_utf8(&tail)
        .ok()
        .is_some_and(|line| serde_json::from_str::<HistoryEvent>(line.trim()).is_ok());
    if whole {
        file.seek(SeekFrom::End(0))
            .and_then(|_| file.write_all(b"\n"))
            .with_context(|| format!("failed to repair {}", path.display()))?;
    } else {
        file.set_len(line_start)
            .with_context(|| format!("failed to repair {}", path.display()))?;
    }
    Ok(())
}

pub fn format_history_event(event: &HistoryEvent) -> String {
    let repo = event.repo_id.as_deref().unwrap_or("-");
    let sha = event
        .commit
        .as_deref()
        .map(short_sha)
        .unwrap_or_else(|| "-".to_string());
    let bundle = event.bundle_id.as_deref().unwrap_or("-");
    let when = event.occurred_at.as_deref().unwrap_or(&event.recorded_at);
    let message = event
        .message
        .as_deref()
        .filter(|message| !message.trim().is_empty())
        .unwrap_or(&event.kind);
    // One event is one line: a commit's body belongs to `git show`, not to a
    // history listing that repeats the same message once per repo.
    let message = message.lines().next().unwrap_or_default().trim_end();
    let label = match event.kind.as_str() {
        "base.commit" => format!("base: {}", event.branch.as_deref().unwrap_or("?")),
        "branch.landed" => format!(
            "branch merge: {}",
            event.branch.as_deref().unwrap_or("unknown destination")
        ),
        "bundle.landed" => "bundle landing recorded".to_string(),
        _ => "bundle activity".to_string(),
    };
    format!("{when}  [{label}] {repo:<18} {sha:<8} {bundle:<18} {message}")
}

/// Rewrite the ledger in one atomic step. A rebuild replaces recorded lines
/// rather than appending, so a crash mid-write must not truncate the file.
fn write_history_events(root: &Path, project_id: &str, events: &[HistoryEvent]) -> Result<()> {
    let path = history_path(root, project_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let mut encoded = String::new();
    for event in events {
        encoded.push_str(&serde_json::to_string(event).context("failed to encode history event")?);
        encoded.push('\n');
    }
    atomic_write(&path, encoded.as_bytes(), WriteMode::Shared)
}

fn recorded_event_ids(root: &Path, project_id: &str) -> Result<BTreeSet<String>> {
    Ok(load_history_events(root, project_id)?
        .into_iter()
        .map(|event| event.event_id)
        .collect())
}

fn project_bundles(root: &Path, project_id: &str) -> Result<Vec<(PathBuf, ChangeGroup)>> {
    let bundle_dir = root.join(".knit/bundles");
    if !bundle_dir.exists() {
        return Ok(Vec::new());
    }

    let mut bundles = Vec::new();
    for entry in fs::read_dir(&bundle_dir)
        .with_context(|| format!("failed to read {}", bundle_dir.display()))?
    {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let bundle: ChangeGroup = crate::store::read_json(&path)
            .with_context(|| format!("failed to read bundle {}", path.display()))?;
        if history_project_id(root, &bundle)?.as_deref() != Some(project_id) {
            continue;
        }
        bundles.push((path, bundle));
    }
    bundles.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(bundles)
}

fn history_project_id(root: &Path, bundle: &ChangeGroup) -> Result<Option<String>> {
    let project_id = bundle.project_id.clone().or_else(|| {
        load_config(root)
            .ok()
            .and_then(|config| config.active_project)
    });
    let Some(project_id) = project_id else {
        return Ok(None);
    };
    if project_path(root, &project_id).exists() {
        Ok(Some(project_id))
    } else {
        Ok(None)
    }
}

/// Names and times commits for history events. The ledger's own
/// `commitDetails` answer first; anything older falls back to the repo's
/// checkout, batched and cached so a sweep costs at most one git call per repo.
struct CommitLookup {
    allow_git: bool,
    root: PathBuf,
    checkouts: BTreeMap<String, Option<PathBuf>>,
    details: BTreeMap<(String, String), Option<CommitDetail>>,
}

impl CommitLookup {
    fn new(root: &Path) -> Self {
        Self {
            allow_git: true,
            root: root.to_path_buf(),
            checkouts: BTreeMap::new(),
            details: BTreeMap::new(),
        }
    }

    /// Where this repo's commits can still be read: its bundle worktree while
    /// the bundle is live, otherwise the source checkout, whose feature
    /// branches outlive the generated worktree.
    fn checkout(&mut self, repo: &RepoEntry) -> Option<PathBuf> {
        if let Some(cached) = self.checkouts.get(&repo.id) {
            return cached.clone();
        }
        let resolved = repo
            .worktree_path
            .as_ref()
            .map(|path| {
                let path = PathBuf::from(path);
                if path.is_absolute() {
                    path
                } else {
                    self.root.join(path)
                }
            })
            .filter(|path| path.exists())
            .or_else(|| Some(PathBuf::from(&repo.path)).filter(|path| path.exists()));
        self.checkouts.insert(repo.id.clone(), resolved.clone());
        resolved
    }

    fn prefetch(&mut self, repo: Option<&RepoEntry>, shas: &BTreeSet<String>) {
        if !self.allow_git {
            return;
        }
        let Some(repo) = repo else {
            return;
        };
        let wanted = shas
            .iter()
            .filter(|sha| {
                !self
                    .details
                    .contains_key(&(repo.id.clone(), (*sha).clone()))
            })
            .cloned()
            .collect::<Vec<_>>();
        if wanted.is_empty() {
            return;
        }
        let found = match self.checkout(repo) {
            Some(checkout) => crate::git::commit_details(&checkout, &wanted),
            None => BTreeMap::new(),
        };
        for sha in wanted {
            let detail = found.get(&sha).cloned();
            self.details.insert((repo.id.clone(), sha), detail);
        }
    }

    fn detail(&self, repo_id: &str, sha: &str) -> Option<&CommitDetail> {
        self.details
            .get(&(repo_id.to_string(), sha.to_string()))
            .and_then(Option::as_ref)
    }
}

/// A commit-bearing history event before its detail is resolved.
struct CommitEvent<'a> {
    kind: String,
    event_id: String,
    repo_id: &'a str,
    sha: &'a str,
    change: Option<&'a RepoChange>,
    /// Ledger detail recorded when the commit was observed, if any.
    recorded: Option<&'a CommitDetail>,
    /// Whether the node's own message is the commit message and must win over
    /// the resolved subject (commit and revert groups).
    node_message_wins: bool,
    /// Whether the event needs no resolution at all: already in the ledger, or
    /// a node whose commits are pins rather than authored work.
    resolved: bool,
}

#[allow(clippy::too_many_arguments)]
fn commit_event<'a>(
    project_id: &str,
    bundle_id: &str,
    node: &'a BundleNode,
    kind: String,
    repo_id: &'a str,
    sha: &'a str,
    change: Option<&'a RepoChange>,
    pins: bool,
    node_message_wins: bool,
    recorded: Option<&BTreeSet<String>>,
) -> CommitEvent<'a> {
    let event_id = history_event_id(&[
        project_id,
        bundle_id,
        repo_id,
        &node.id,
        &node.node_type,
        &kind,
        sha,
    ]);
    let already = recorded.is_some_and(|recorded| recorded.contains(&event_id));
    CommitEvent {
        kind,
        event_id,
        repo_id,
        sha,
        change,
        recorded: change
            .filter(|_| !pins)
            .and_then(|change| change.commit_details.get(sha)),
        node_message_wins,
        resolved: pins || already,
    }
}

fn events_for_bundle(
    project_id: &str,
    bundle: &ChangeGroup,
    lookup: &mut CommitLookup,
    recorded: Option<&BTreeSet<String>>,
) -> Vec<HistoryEvent> {
    let repos = bundle
        .repos
        .iter()
        .map(|repo| (repo.id.as_str(), repo))
        .collect::<BTreeMap<_, _>>();
    let mut events = Vec::new();

    for node in &bundle.nodes {
        // A branch receipt records a successful merge, even if another repo or
        // a later deployment failed. Its timestamp is the receipt time, never
        // the source commit's author date.
        if node.node_type == "branch.landed" {
            for repo_id in node.repo_ids.as_deref().unwrap_or_default() {
                let repo = repos.get(repo_id.as_str()).copied();
                let mut event = history_event(
                    project_id,
                    bundle,
                    repo,
                    history_event_id(&[project_id, &bundle.id, &node.id, repo_id, "branch.landed"]),
                    "branch.landed",
                    Some(repo_id),
                    None,
                    None,
                    &node.id,
                    &node.node_type,
                    None,
                    None,
                    node.message.as_deref(),
                    &node.created_at,
                );
                event.branch = node.landing.as_ref().and_then(|l| l.target_branch.clone());
                event.metadata = Some(serde_json::json!({
                    "landing": node.landing,
                    "sourceCommit": node.source_commit,
                }));
                events.push(event);
            }
            continue;
        }
        // Recover completed historical landings only where a matching recorded
        // review establishes the destination. Archive state alone proves nothing.
        if node.node_type == "feature.landed" {
            for repo_id in node.repo_ids.as_deref().unwrap_or_default() {
                if bundle.nodes.iter().any(|receipt| {
                    receipt.node_type == "branch.landed"
                        && receipt.run_id == node.run_id
                        && receipt
                            .repo_ids
                            .as_ref()
                            .is_some_and(|ids| ids.contains(repo_id))
                }) {
                    continue;
                }
                let Some(repo) = repos.get(repo_id.as_str()).copied() else {
                    continue;
                };
                let Some(publication) = bundle
                    .publications
                    .iter()
                    .find(|p| &p.repo_id == repo_id && node.publication_urls.contains(&p.url))
                else {
                    continue;
                };
                let target = node
                    .landing
                    .as_ref()
                    .and_then(|l| l.target_branch.clone())
                    .or_else(|| {
                        let terminal = node.landing.as_ref().is_none_or(|l| l.terminal);
                        (terminal && publication.state.eq_ignore_ascii_case("merged"))
                            .then(|| publication.base_branch.clone())
                    });
                let Some(target) = target.filter(|target| !target.is_empty()) else {
                    continue;
                };
                let mut event = history_event(
                    project_id,
                    bundle,
                    Some(repo),
                    history_event_id(&[project_id, &bundle.id, &node.id, repo_id, "branch.landed"]),
                    "branch.landed",
                    Some(repo_id),
                    None,
                    None,
                    &node.id,
                    "branch.landed",
                    None,
                    None,
                    Some(&format!("Landed into {target}")),
                    &node.created_at,
                );
                event.branch = Some(target);
                event.metadata = Some(
                    serde_json::json!({ "landing": node.landing, "evidence": "completed-run" }),
                );
                events.push(event);
            }
        }
        let pins = node_records_pins(&node.node_type);
        let node_message_wins = matches!(node.node_type.as_str(), "commit.group" | "revert.group");
        let mut candidates: Vec<CommitEvent> = Vec::new();
        let mut explicit_commits = BTreeSet::new();

        for commit in &node.commits {
            explicit_commits.insert((commit.repo_id.as_str(), commit.sha.as_str()));
            let change = node
                .repo_changes
                .iter()
                .find(|change| change.repo_id == commit.repo_id);
            candidates.push(commit_event(
                project_id,
                &bundle.id,
                node,
                event_kind_for_node(&node.node_type, false),
                &commit.repo_id,
                &commit.sha,
                change,
                pins,
                node_message_wins,
                recorded,
            ));
        }

        for change in &node.repo_changes {
            for sha in &change.commits {
                if explicit_commits.contains(&(change.repo_id.as_str(), sha.as_str())) {
                    continue;
                }
                candidates.push(commit_event(
                    project_id,
                    &bundle.id,
                    node,
                    event_kind_for_node(&node.node_type, false),
                    &change.repo_id,
                    sha,
                    Some(change),
                    pins,
                    node_message_wins,
                    recorded,
                ));
            }

            for sha in &change.dropped_commits {
                candidates.push(commit_event(
                    project_id,
                    &bundle.id,
                    node,
                    "commit.dropped".to_string(),
                    &change.repo_id,
                    sha,
                    Some(change),
                    pins,
                    node_message_wins,
                    recorded,
                ));
            }
        }

        // One git call per repo per node instead of one per commit.
        let mut wanted: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for candidate in &candidates {
            if candidate.resolved || candidate.recorded.is_some() {
                continue;
            }
            wanted
                .entry(candidate.repo_id)
                .or_default()
                .insert(candidate.sha.to_string());
        }
        for (repo_id, shas) in wanted {
            lookup.prefetch(repos.get(repo_id).copied(), &shas);
        }

        for candidate in candidates {
            let detail = candidate.recorded.cloned().or_else(|| {
                (!candidate.resolved)
                    .then(|| lookup.detail(candidate.repo_id, candidate.sha).cloned())
                    .flatten()
            });
            let subject = detail
                .as_ref()
                .map(|detail| detail.subject.trim())
                .filter(|subject| !subject.is_empty());
            let message = match (candidate.node_message_wins, subject) {
                (false, Some(subject)) => Some(subject.to_string()),
                _ => node.message.clone(),
            };
            let occurred_at = detail
                .as_ref()
                .map(|detail| detail.authored_at.clone())
                .filter(|authored_at| !authored_at.trim().is_empty())
                .unwrap_or_else(|| node.created_at.clone());

            events.push(history_event(
                project_id,
                bundle,
                repos.get(candidate.repo_id).copied(),
                candidate.event_id,
                &candidate.kind,
                Some(candidate.repo_id),
                Some(candidate.sha),
                candidate.change,
                &node.id,
                &node.node_type,
                node.commit_group_id.as_deref(),
                node.title.as_deref(),
                message.as_deref(),
                &occurred_at,
            ));
        }

        // Lifecycle: the ledger already records that a bundle was created,
        // landed or archived, but history only ever projected commits, so it
        // could not say any of it.
        let Some(kind) = lifecycle_kind(&node.node_type) else {
            continue;
        };
        let message = node
            .message
            .as_deref()
            .or(node.title.as_deref())
            .filter(|message| !message.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| lifecycle_message(kind).to_string());
        let repo_ids = node
            .repo_ids
            .clone()
            .filter(|repo_ids| kind.starts_with("repo.") && !repo_ids.is_empty())
            .unwrap_or_default();
        let targets = if repo_ids.is_empty() {
            vec![None]
        } else {
            repo_ids
                .iter()
                .map(|repo_id| Some(repo_id.clone()))
                .collect()
        };
        for repo_id in targets {
            let event_id = history_event_id(&[
                project_id,
                &bundle.id,
                repo_id.as_deref().unwrap_or(""),
                &node.id,
                &node.node_type,
                kind,
                "",
            ]);
            let mut event = history_event(
                project_id,
                bundle,
                repo_id
                    .as_deref()
                    .and_then(|repo_id| repos.get(repo_id).copied()),
                event_id,
                kind,
                repo_id.as_deref(),
                None,
                None,
                &node.id,
                &node.node_type,
                node.commit_group_id.as_deref(),
                node.title.as_deref(),
                Some(&message),
                &node.created_at,
            );
            if node.node_type == "feature.landed" {
                event.metadata = Some(serde_json::json!({
                    "landing": node.landing,
                    "hasBranchReceipts": events.iter().any(|event| event.kind == "branch.landed" &&
                        (event.node_id.as_deref() == Some(node.id.as_str()) || bundle.nodes.iter().any(|receipt|
                            receipt.node_type == "branch.landed" && receipt.run_id == node.run_id &&
                            event.node_id.as_deref() == Some(receipt.id.as_str()))))
                }));
            }
            events.push(event);
        }
    }

    events
}

#[allow(clippy::too_many_arguments)]
fn history_event(
    project_id: &str,
    bundle: &ChangeGroup,
    repo: Option<&RepoEntry>,
    event_id: String,
    kind: &str,
    repo_id: Option<&str>,
    commit: Option<&str>,
    change: Option<&RepoChange>,
    node_id: &str,
    node_type: &str,
    commit_group_id: Option<&str>,
    title: Option<&str>,
    message: Option<&str>,
    occurred_at: &str,
) -> HistoryEvent {
    HistoryEvent {
        schema_version: HISTORY_EVENT_SCHEMA_VERSION.to_string(),
        event_id,
        project_id: project_id.to_string(),
        kind: kind.to_string(),
        bundle_id: Some(bundle.id.clone()),
        bundle_title: Some(bundle.title.clone()),
        repo_id: repo_id.map(ToString::to_string),
        repo_remote: repo.and_then(|repo| repo.remote.clone()),
        base_branch: repo.map(|repo| repo.base_branch.clone()),
        branch: repo.and_then(|repo| repo.feature_branch.clone()),
        commit: commit.map(ToString::to_string),
        before_sha: change.and_then(|change| change.before_sha.clone()),
        after_sha: change.map(|change| change.after_sha.clone()),
        movement: change.map(|change| change.movement),
        node_id: Some(node_id.to_string()),
        node_type: Some(node_type.to_string()),
        commit_group_id: commit_group_id.map(ToString::to_string),
        message: message.map(ToString::to_string),
        occurred_at: Some(occurred_at.to_string()),
        recorded_at: now_iso(),
        recorded_by: "knit".to_string(),
        // The node title travels with the event so consumers (hosted dashboards) can
        // name titled nodes — a tag's name, a check's name — without parsing
        // the message text.
        metadata: title.map(|title| serde_json::json!({ "title": title })),
    }
}

fn event_kind_for_node(node_type: &str, dropped: bool) -> String {
    if dropped {
        return "commit.dropped".to_string();
    }
    match node_type {
        "git.observed" => "commit.observed",
        "revert.group" => "commit.reverted",
        "land.update" => "commit.integrated",
        "tag.created" => "commit.tagged",
        _ => "commit.recorded",
    }
    .to_string()
}

/// Nodes whose `commits` are per-repo head pins rather than authored work: a
/// tag or a check verdict names a state, and its node message is the record.
/// Naming or re-timing those from the pinned commits would misreport them.
fn node_records_pins(node_type: &str) -> bool {
    matches!(node_type, "tag.created" | "check.recorded")
}

fn lifecycle_kind(node_type: &str) -> Option<&'static str> {
    match node_type {
        "feature.created" => Some("bundle.created"),
        "feature.landed" => Some("bundle.landed"),
        "feature.archived" => Some("bundle.archived"),
        "repo.added" => Some("repo.added"),
        "repo.removed" => Some("repo.removed"),
        _ => None,
    }
}

fn lifecycle_message(kind: &str) -> &'static str {
    match kind {
        "bundle.created" => "Bundle created",
        "bundle.landed" => "Bundle landed",
        "bundle.archived" => "Bundle archived",
        "repo.added" => "Repo added to bundle",
        "repo.removed" => "Repo removed from bundle",
        _ => "Bundle updated",
    }
}

fn history_event_id(parts: &[&str]) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("khist_{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BundleNode, BundleState, CommitRef, Movement};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_REFRESH_FIXTURE: AtomicUsize = AtomicUsize::new(0);

    /// A synthetic workspace for refresh sweeps: a project marker, a bundle
    /// directory, and the project ledger. All names are synthetic; no real
    /// workspace data is copied in.
    struct RefreshWorkspace(PathBuf);

    impl RefreshWorkspace {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "knit-history-refresh-{}-{}",
                std::process::id(),
                NEXT_REFRESH_FIXTURE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(root.join(".knit/projects")).unwrap();
            fs::create_dir_all(root.join(".knit/bundles")).unwrap();
            fs::write(root.join(".knit/projects/demo.project.json"),
                r#"{"schemaVersion":"0.1","kind":"KnitProject","id":"demo","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","repos":[]}"#).unwrap();
            Self(root)
        }

        fn root(&self) -> &Path {
            &self.0
        }

        fn add_bundle(&self, bundle: &ChangeGroup) {
            crate::store::write_json(
                &self
                    .0
                    .join(".knit/bundles")
                    .join(format!("{}.bundle.json", bundle.id)),
                bundle,
            )
            .unwrap();
        }

        fn ledger(&self) -> PathBuf {
            history_path(&self.0, "demo")
        }

        fn ledger_text(&self) -> String {
            fs::read_to_string(self.ledger()).unwrap()
        }
    }

    impl Drop for RefreshWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn project_bundle(slug: &str, state: BundleState, nodes: Vec<BundleNode>) -> ChangeGroup {
        let mut bundle = ChangeGroup::new(
            slug.to_string(),
            format!("{} work", slug.replace('-', " ")),
            "2026-08-01T10:00:00Z".to_string(),
        );
        bundle.project_id = Some("demo".to_string());
        bundle.state = Some(state);
        bundle.nodes.extend(nodes);
        bundle
    }

    fn archived_bundle(slug: &str, shas: &[&str]) -> ChangeGroup {
        let mut bundle = project_bundle(
            slug,
            BundleState::Archived,
            vec![
                commit_group_node(slug, shas),
                BundleNode::feature_archived(
                    format!("{slug}-archived"),
                    "2026-08-15T12:05:00Z".to_string(),
                    Some("landed".to_string()),
                ),
            ],
        );
        bundle.archived_at = Some("2026-08-15T12:05:00Z".to_string());
        bundle
    }

    fn commit_group_node(slug: &str, shas: &[&str]) -> BundleNode {
        BundleNode::commit_group(
            format!("{slug}-group"),
            "2026-08-02T09:00:00Z".to_string(),
            format!("Add {slug} form"),
            shas.iter()
                .map(|sha| CommitRef {
                    repo_id: "backend".to_string(),
                    sha: sha.to_string(),
                })
                .collect(),
            Vec::new(),
        )
    }

    fn orphan_event(id: &str, bundle_id: &str, message: &str) -> HistoryEvent {
        serde_json::from_value(serde_json::json!({
            "schemaVersion": HISTORY_EVENT_SCHEMA_VERSION,
            "eventId": id,
            "projectId": "demo",
            "kind": "commit.recorded",
            "bundleId": bundle_id,
            "bundleTitle": "deleted work",
            "repoId": "backend",
            "nodeId": format!("{id}-node"),
            "message": message,
            "occurredAt": "2026-08-01T10:00:00Z",
            "recordedAt": "2026-08-01T10:00:00Z",
            "recordedBy": "knit",
        }))
        .unwrap()
    }

    fn append_events_file(workspace: &RefreshWorkspace, events: &[HistoryEvent]) {
        let mut text = workspace.ledger_text();
        for event in events {
            text.push_str(&serde_json::to_string(event).unwrap());
            text.push('\n');
        }
        fs::write(workspace.ledger(), text).unwrap();
    }

    fn count_kind(events: &[HistoryEvent], bundle_id: &str, kind: &str) -> usize {
        events
            .iter()
            .filter(|event| event.bundle_id.as_deref() == Some(bundle_id) && event.kind == kind)
            .count()
    }

    #[test]
    fn refresh_records_every_bundle_including_archived_and_landed() {
        let workspace = RefreshWorkspace::new();
        workspace.add_bundle(&project_bundle(
            "alpha-work",
            BundleState::Open,
            vec![commit_group_node(
                "alpha",
                &["1111111111111111111111111111111111111111"],
            )],
        ));
        workspace.add_bundle(&archived_bundle(
            "beta-work",
            &["2222222222222222222222222222222222222222"],
        ));
        workspace.add_bundle(&project_bundle(
            "gamma-work",
            BundleState::Closed,
            vec![BundleNode::feature_landed(
                "gamma-landed".to_string(),
                "2026-08-15T12:00:00Z".to_string(),
                "plan-1".to_string(),
                "run-1".to_string(),
                "github".to_string(),
                vec!["backend".to_string()],
                Vec::new(),
                None,
            )],
        ));

        let appended = refresh_project_history(workspace.root(), "demo").unwrap();
        let events = load_history_events(workspace.root(), "demo").unwrap();
        assert_eq!(count_kind(&events, "alpha-work", "bundle.created"), 1);
        assert_eq!(count_kind(&events, "alpha-work", "commit.recorded"), 1);
        assert_eq!(count_kind(&events, "beta-work", "bundle.created"), 1);
        assert_eq!(count_kind(&events, "beta-work", "commit.recorded"), 1);
        assert_eq!(count_kind(&events, "beta-work", "bundle.archived"), 1);
        assert_eq!(count_kind(&events, "gamma-work", "bundle.created"), 1);
        assert_eq!(count_kind(&events, "gamma-work", "bundle.landed"), 1);
        assert_eq!(appended, events.len());
        assert_eq!(events.len(), 7, "{events:#?}");

        // The sweep is idempotent: a second pass appends nothing and leaves
        // the ledger bytes exactly as they were.
        let before = workspace.ledger_text();
        assert_eq!(
            refresh_project_history(workspace.root(), "demo").unwrap(),
            0
        );
        assert_eq!(workspace.ledger_text(), before);
    }

    #[test]
    fn refresh_preserves_orphans_and_appends_only_missing_events() {
        let workspace = RefreshWorkspace::new();
        let alpha = project_bundle(
            "alpha-work",
            BundleState::Open,
            vec![commit_group_node(
                "alpha",
                &["1111111111111111111111111111111111111111"],
            )],
        );
        workspace.add_bundle(&alpha);
        record_bundle_history(workspace.root(), &alpha).unwrap();
        append_events_file(
            &workspace,
            &[orphan_event(
                "khist_orphan0000000001",
                "deleted-work",
                "Work from a deleted bundle",
            )],
        );

        // An archived bundle whose history was never recorded locally.
        let before = workspace.ledger_text();
        let before_count = load_history_events(workspace.root(), "demo").unwrap().len();
        workspace.add_bundle(&archived_bundle(
            "beta-work",
            &[
                "2222222222222222222222222222222222222222",
                "3333333333333333333333333333333333333333",
            ],
        ));

        let appended = refresh_project_history(workspace.root(), "demo").unwrap();
        assert_eq!(appended, 4, "created + two commits + archived");
        let after = workspace.ledger_text();
        let after_events = load_history_events(workspace.root(), "demo").unwrap();
        assert_eq!(after_events.len(), before_count + 4);
        // Append-only: the recorded prefix, orphan included, is untouched.
        assert!(
            after.starts_with(&before),
            "refresh must never rewrite recorded lines"
        );
        assert!(after_events
            .iter()
            .any(|event| event.event_id == "khist_orphan0000000001"
                && event.message.as_deref() == Some("Work from a deleted bundle")));

        assert_eq!(
            refresh_project_history(workspace.root(), "demo").unwrap(),
            0
        );
        assert_eq!(workspace.ledger_text(), after);
    }

    #[test]
    fn fully_recorded_refresh_skips_appending_over_a_large_ledger() {
        let workspace = RefreshWorkspace::new();
        let bundles = 140u32;
        for index in 0..bundles {
            let slug = format!("team-{index:03}");
            let sha_a = format!("{index:020x}aa");
            let sha_b = format!("{index:020x}bb");
            let bundle = if index.is_multiple_of(2) {
                project_bundle(
                    &slug,
                    BundleState::Open,
                    vec![commit_group_node(&slug, &[sha_a.as_str(), sha_b.as_str()])],
                )
            } else {
                archived_bundle(&slug, &[sha_a.as_str(), sha_b.as_str()])
            };
            workspace.add_bundle(&bundle);
        }
        refresh_project_history(workspace.root(), "demo").unwrap();

        // Bulk the ledger out with orphan events from deleted bundles so the
        // recorded set dwarfs anything a sweep could regenerate.
        let fillers: Vec<HistoryEvent> = (0..4000)
            .map(|index| {
                orphan_event(
                    &format!("khist_filler{index:08x}"),
                    "deleted-filler-work",
                    "Recorded filler change from a deleted bundle",
                )
            })
            .collect();
        append_events_file(&workspace, &fillers);
        let before = fs::read(workspace.ledger()).unwrap();
        assert!(
            before.len() > 1_000_000,
            "ledger should be large: {}",
            before.len()
        );
        // Each append takes the history lock; dropping it leaves the lock
        // directory behind, so its absence proves no append was attempted.
        let _ = fs::remove_dir_all(workspace.root().join(".knit/locks"));

        assert_eq!(
            refresh_project_history(workspace.root(), "demo").unwrap(),
            0
        );
        assert_eq!(fs::read(workspace.ledger()).unwrap(), before);
        assert!(
            !workspace.root().join(".knit/locks").exists(),
            "a fully recorded sweep must not append (or lock) once per bundle"
        );
    }

    fn bundle_with(nodes: Vec<BundleNode>) -> ChangeGroup {
        let mut bundle = ChangeGroup::new(
            "venue-capacity".to_string(),
            "venue capacity".to_string(),
            "2026-08-01T10:00:00Z".to_string(),
        );
        bundle.project_id = Some("demo".to_string());
        bundle.nodes.extend(nodes);
        bundle
    }

    fn observed_change(sha: &str, detail: Option<CommitDetail>) -> RepoChange {
        RepoChange {
            base_before_sha: None,
            base_after_sha: None,
            repo_id: "backend".to_string(),
            movement: Movement::Advanced,
            before_sha: Some("base000".to_string()),
            after_sha: sha.to_string(),
            commits: vec![sha.to_string()],
            dropped_commits: Vec::new(),
            commit_details: detail
                .map(|detail| BTreeMap::from([(sha.to_string(), detail)]))
                .unwrap_or_default(),
        }
    }

    fn events(bundle: &ChangeGroup) -> Vec<HistoryEvent> {
        let mut lookup = CommitLookup::new(Path::new("/knit-nonexistent-root"));
        events_for_bundle("demo", bundle, &mut lookup, None)
    }

    fn find<'a>(events: &'a [HistoryEvent], kind: &str) -> Vec<&'a HistoryEvent> {
        events.iter().filter(|event| event.kind == kind).collect()
    }

    #[test]
    fn branch_receipts_preserve_destination_without_advancing_bundle_work() {
        let receipt = BundleNode::branch_landed(
            "receipt".into(),
            "2026-08-14T09:00:00Z".into(),
            "api".into(),
            "staging".into(),
            Some("source-head".into()),
            "run-one".into(),
            Some("preview".into()),
        );
        assert!(receipt.commits.is_empty());
        let mut bundle = bundle_with(vec![receipt]);
        bundle.repos.push(
            serde_json::from_value(serde_json::json!({
                "id": "api", "path": "/nonexistent", "baseBranch": "stable",
                "featureBranch": "knit/proposal"
            }))
            .unwrap(),
        );
        let events = events(&bundle);
        let receipt = find(&events, "branch.landed")[0];
        assert_eq!(receipt.branch.as_deref(), Some("staging"));
        assert_eq!(receipt.base_branch.as_deref(), Some("stable"));
        assert_eq!(receipt.occurred_at.as_deref(), Some("2026-08-14T09:00:00Z"));
        assert!(receipt.commit.is_none());
        assert_eq!(
            receipt.metadata.as_ref().unwrap()["sourceCommit"],
            "source-head"
        );
    }

    #[test]
    fn legacy_landing_requires_destination_evidence_and_archive_proves_nothing() {
        let mut bundle = bundle_with(vec![
            BundleNode::feature_landed(
                "completed".into(),
                "2026-08-14T09:00:00Z".into(),
                "plan".into(),
                "run".into(),
                "github".into(),
                vec!["api".into()],
                vec!["https://example.test/pull/1".into()],
                None,
            ),
            BundleNode::feature_archived(
                "archive".into(),
                "2026-08-14T10:00:00Z".into(),
                Some("landed".into()),
            ),
        ]);
        bundle.repos.push(
            serde_json::from_value(serde_json::json!({
                "id": "api", "path": "/nonexistent", "baseBranch": "stable"
            }))
            .unwrap(),
        );
        assert!(find(&events(&bundle), "branch.landed").is_empty());
        bundle.publications.push(serde_json::from_value(serde_json::json!({
            "repoId": "api", "provider": "github", "kind": "pr", "number": 1,
            "url": "https://example.test/pull/1", "baseBranch": "release", "headBranch": "knit/proposal",
            "state": "MERGED", "updatedAt": "2026-08-14T09:00:00Z"
        })).unwrap());
        let recorded = events(&bundle);
        let receipt = find(&recorded, "branch.landed")[0];
        assert_eq!(receipt.branch.as_deref(), Some("release"));
        assert_eq!(receipt.base_branch.as_deref(), Some("stable"));
        assert_eq!(
            find(&recorded, "bundle.landed")[0]
                .metadata
                .as_ref()
                .unwrap()["hasBranchReceipts"],
            true
        );
    }

    #[test]
    fn observed_commits_use_recorded_subject_and_author_date() {
        let bundle = bundle_with(vec![BundleNode::git_observed(
            "node-observed".to_string(),
            "2026-08-14T09:00:00Z".to_string(),
            vec![observed_change(
                "aaa111",
                Some(CommitDetail {
                    subject: "Tighten capacity validation".to_string(),
                    authored_at: "2026-08-11T18:22:05+02:00".to_string(),
                }),
            )],
        )]);

        let events = events(&bundle);
        let observed = find(&events, "commit.observed");
        assert_eq!(observed.len(), 1);
        assert_eq!(
            observed[0].message.as_deref(),
            Some("Tighten capacity validation")
        );
        assert_eq!(
            observed[0].occurred_at.as_deref(),
            Some("2026-08-11T18:22:05+02:00")
        );
    }

    #[test]
    fn commits_without_detail_fall_back_to_the_node() {
        let bundle = bundle_with(vec![BundleNode::git_observed(
            "node-observed".to_string(),
            "2026-08-14T09:00:00Z".to_string(),
            vec![observed_change("aaa111", None)],
        )]);

        let events = events(&bundle);
        let observed = find(&events, "commit.observed");
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].message, None);
        assert_eq!(
            observed[0].occurred_at.as_deref(),
            Some("2026-08-14T09:00:00Z")
        );
    }

    #[test]
    fn commit_groups_keep_the_node_message_but_take_the_author_date() {
        let mut change = observed_change(
            "bbb222",
            Some(CommitDetail {
                subject: "Add capacity form".to_string(),
                authored_at: "2026-08-12T07:30:00Z".to_string(),
            }),
        );
        change.before_sha = None;
        let bundle = bundle_with(vec![BundleNode::commit_group(
            "group-1".to_string(),
            "2026-08-14T09:00:00Z".to_string(),
            "Add capacity form\n\nWith a longer body.".to_string(),
            vec![CommitRef {
                repo_id: "backend".to_string(),
                sha: "bbb222".to_string(),
            }],
            vec![change],
        )]);

        let events = events(&bundle);
        let recorded = find(&events, "commit.recorded");
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].message.as_deref(),
            Some("Add capacity form\n\nWith a longer body.")
        );
        assert_eq!(
            recorded[0].occurred_at.as_deref(),
            Some("2026-08-12T07:30:00Z")
        );
    }

    #[test]
    fn dropped_commits_are_named_when_their_subject_is_known() {
        let mut change = observed_change("ccc333", None);
        change.movement = Movement::Rewound;
        change.commits = Vec::new();
        change.dropped_commits = vec!["ccc333".to_string()];
        change.commit_details = BTreeMap::from([(
            "ccc333".to_string(),
            CommitDetail {
                subject: "Typo in seat map".to_string(),
                authored_at: "2026-08-10T11:00:00Z".to_string(),
            },
        )]);
        let bundle = bundle_with(vec![BundleNode::git_observed(
            "node-rewind".to_string(),
            "2026-08-14T09:00:00Z".to_string(),
            vec![change],
        )]);

        let dropped = events(&bundle);
        let dropped = find(&dropped, "commit.dropped");
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].message.as_deref(), Some("Typo in seat map"));
    }

    #[test]
    fn tag_pins_keep_their_node_message_and_time() {
        let bundle = bundle_with(vec![BundleNode::tag_created(
            "node-tag".to_string(),
            "2026-08-14T09:00:00Z".to_string(),
            "v1".to_string(),
            "Known-good release".to_string(),
            vec![CommitRef {
                repo_id: "backend".to_string(),
                sha: "ddd444".to_string(),
            }],
        )]);

        let events = events(&bundle);
        let tagged = find(&events, "commit.tagged");
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].message.as_deref(), Some("Known-good release"));
        assert_eq!(
            tagged[0].occurred_at.as_deref(),
            Some("2026-08-14T09:00:00Z")
        );
        assert_eq!(tagged[0].node_type.as_deref(), Some("tag.created"));
    }

    #[test]
    fn lifecycle_nodes_become_events_and_worktrees_do_not() {
        let bundle = bundle_with(vec![
            BundleNode::repos_added(
                "node-repos".to_string(),
                "2026-08-01T10:01:00Z".to_string(),
                vec!["backend".to_string(), "frontend".to_string()],
            ),
            BundleNode::worktrees_materialized(
                "node-worktrees".to_string(),
                "2026-08-01T10:02:00Z".to_string(),
                vec!["backend".to_string()],
            ),
            BundleNode::repos_removed(
                "node-removed".to_string(),
                "2026-08-01T10:03:00Z".to_string(),
                vec!["frontend".to_string()],
            ),
            BundleNode::feature_landed(
                "node-landed".to_string(),
                "2026-08-15T12:00:00Z".to_string(),
                "plan-1".to_string(),
                "run-1".to_string(),
                "github".to_string(),
                vec!["backend".to_string()],
                Vec::new(),
                None,
            ),
            BundleNode::feature_archived(
                "node-archived".to_string(),
                "2026-08-15T12:05:00Z".to_string(),
                Some("landed".to_string()),
            ),
        ]);

        let events = events(&bundle);
        let created = find(&events, "bundle.created");
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].message.as_deref(), Some("venue capacity"));
        assert_eq!(created[0].commit, None);
        assert_eq!(created[0].repo_id, None);
        assert_eq!(
            created[0].occurred_at.as_deref(),
            Some("2026-08-01T10:00:00Z")
        );

        let added = find(&events, "repo.added");
        assert_eq!(
            added
                .iter()
                .map(|event| event.repo_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            vec!["backend", "frontend"]
        );
        assert_eq!(added[0].message.as_deref(), Some("Repo added to bundle"));

        assert_eq!(find(&events, "repo.removed").len(), 1);
        assert_eq!(find(&events, "bundle.landed").len(), 1);
        let archived = find(&events, "bundle.archived");
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].message.as_deref(), Some("landed"));

        assert!(events
            .iter()
            .all(|event| event.node_type.as_deref() != Some("worktree.materialized")));
    }

    #[test]
    fn lifecycle_and_commit_events_have_distinct_stable_ids() {
        let bundle = bundle_with(vec![BundleNode::git_observed(
            "node-observed".to_string(),
            "2026-08-14T09:00:00Z".to_string(),
            vec![observed_change("aaa111", None)],
        )]);

        let first = events(&bundle);
        let second = events(&bundle);
        let ids = first
            .iter()
            .map(|event| event.event_id.clone())
            .collect::<BTreeSet<_>>();
        assert_eq!(ids.len(), first.len());
        assert_eq!(
            ids,
            second
                .iter()
                .map(|event| event.event_id.clone())
                .collect::<BTreeSet<_>>()
        );
        // The pre-existing commit event id must not move: it keys every event
        // already recorded in every workspace ledger.
        assert_eq!(
            first
                .iter()
                .find(|event| event.kind == "commit.observed")
                .unwrap()
                .event_id,
            history_event_id(&[
                "demo",
                "venue-capacity",
                "backend",
                "node-observed",
                "git.observed",
                "commit.observed",
                "aaa111",
            ])
        );
    }

    #[test]
    fn listing_prints_only_the_first_line_of_a_message() {
        let bundle = bundle_with(Vec::new());
        let mut event = events(&bundle).remove(0);
        event.message = Some("Add capacity form\n\nWith a longer body.".to_string());
        let line = format_history_event(&event);
        assert!(line.ends_with("Add capacity form"), "{line}");
        assert!(!line.contains('\n'), "{line}");
    }

    #[test]
    fn listing_shows_dashes_for_events_without_repo_or_commit() {
        let bundle = bundle_with(Vec::new());
        let line = format_history_event(&events(&bundle)[0]);
        assert!(line.contains("-        "), "{line}");
        assert!(line.ends_with("venue capacity"), "{line}");
    }

    fn ledger_event(id: &str) -> HistoryEvent {
        serde_json::from_value(serde_json::json!({"schemaVersion":"1","eventId":id,"projectId":"demo","kind":"commit.recorded","bundleId":"sample","recordedAt":"2026-01-01T00:00:00Z","recordedBy":"test"})).unwrap()
    }

    #[test]
    fn a_torn_last_line_is_skipped_on_read_and_cut_before_the_next_append() {
        let workspace = RefreshWorkspace::new();
        append_history_events(workspace.root(), "demo", &[ledger_event("first")]).unwrap();
        let mut file = OpenOptions::new()
            .append(true)
            .open(workspace.ledger())
            .unwrap();
        file.write_all(b"{\"eventId\":\"torn\",\"kin").unwrap();

        let loaded = load_history_events(workspace.root(), "demo").unwrap();
        assert_eq!(loaded.len(), 1);

        append_history_events(workspace.root(), "demo", &[ledger_event("second")]).unwrap();
        let ids = load_history_events(workspace.root(), "demo")
            .unwrap()
            .into_iter()
            .map(|event| event.event_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first", "second"]);
        assert!(workspace.ledger_text().ends_with('\n'));
    }

    #[test]
    fn a_whole_last_event_without_its_newline_is_kept() {
        let workspace = RefreshWorkspace::new();
        let line = serde_json::to_string(&ledger_event("first")).unwrap();
        fs::create_dir_all(workspace.ledger().parent().unwrap()).unwrap();
        fs::write(workspace.ledger(), line).unwrap();
        append_history_events(workspace.root(), "demo", &[ledger_event("second")]).unwrap();
        let ids = load_history_events(workspace.root(), "demo")
            .unwrap()
            .into_iter()
            .map(|event| event.event_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first", "second"]);
    }

    #[test]
    fn a_corrupt_middle_line_fails_and_names_the_rebuild() {
        let workspace = RefreshWorkspace::new();
        append_history_events(workspace.root(), "demo", &[ledger_event("first")]).unwrap();
        let text = format!("{{broken\n{}", workspace.ledger_text());
        fs::write(workspace.ledger(), text).unwrap();
        let error = load_history_events(workspace.root(), "demo")
            .unwrap_err()
            .to_string();
        assert!(error.contains("knit history refresh --rebuild"), "{error}");
        rebuild_project_history(workspace.root(), "demo").unwrap();
        assert_eq!(
            load_history_events(workspace.root(), "demo").unwrap().len(),
            1
        );
    }
}
