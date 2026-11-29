//! Project snapshots: one record of every project repository's base commit,
//! taken at one moment.
//!
//! A bundle records a change. A snapshot records the state a change produced:
//! per repository, the commit its configured base branch pointed at. The
//! records live one JSON object per line in
//! `.knit/snapshots/<project>.snapshots.jsonl`. That file is append-only and is
//! the source of truth; `project.snapshot` history events are derived from it
//! and carry the record to sync remotes.
//!
//! A record holds repository IDs, branch names, commit SHAs, a bundle ID, a run
//! ID and a time. It holds no host name, file path, author name or email.

use crate::model::HistoryEvent;
use crate::store::acquire_named_lock;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const SNAPSHOT_SCHEMA_VERSION: &str = "0.1";
pub const SNAPSHOT_KIND: &str = "KnitProjectSnapshot";
pub const SNAPSHOT_EVENT_KIND: &str = "project.snapshot";

/// The SHA came from `origin/<baseBranch>` after a fresh fetch.
pub const SOURCE_FETCHED: &str = "fetched";
/// The repository has no `origin`; the SHA is its local configured base.
pub const SOURCE_LOCAL: &str = "local";
/// This machine has no checkout of the repository; the SHA was copied from
/// the parent record.
pub const SOURCE_CARRIED: &str = "carried";

pub const CAUSE_LANDING: &str = "landing";
pub const CAUSE_OBSERVED: &str = "observed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSnapshot {
    pub schema_version: String,
    pub kind: String,
    /// Names this record. A hash of everything but `id` and `recordedAt`.
    pub id: String,
    /// Names the state: a hash of the project ID and every repository's
    /// `(id, baseBranch, sha)`. Two machines that see the same commits compute
    /// the same value.
    pub state_id: String,
    pub project_id: String,
    /// The records that were newest when this one was written.
    #[serde(default)]
    pub parents: Vec<String>,
    pub recorded_at: String,
    pub cause: SnapshotCause,
    /// False when a repository was carried from the parent or left out because
    /// this machine could not read it.
    pub complete: bool,
    pub repos: Vec<SnapshotRepo>,
    /// Fields written by a newer Knit are kept as they are.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotCause {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SnapshotCause {
    pub fn observed() -> Self {
        Self {
            kind: CAUSE_OBSERVED.to_string(),
            bundle_id: None,
            run_id: None,
            node_id: None,
            extra: BTreeMap::new(),
        }
    }

    pub fn landing(bundle_id: &str, run_id: &str, node_id: Option<&str>) -> Self {
        Self {
            kind: CAUSE_LANDING.to_string(),
            bundle_id: Some(bundle_id.to_string()),
            run_id: Some(run_id.to_string()),
            node_id: node_id.map(ToString::to_string),
            extra: BTreeMap::new(),
        }
    }

    /// One line for people: what made Knit write the record.
    pub fn describe(&self) -> String {
        match (self.kind.as_str(), self.bundle_id.as_deref()) {
            (CAUSE_LANDING, Some(bundle)) => format!("landing of {bundle}"),
            (CAUSE_OBSERVED, Some(bundle)) => format!("observed for {bundle}"),
            (kind, Some(bundle)) => format!("{kind} ({bundle})"),
            (kind, None) => kind.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRepo {
    pub id: String,
    pub base_branch: String,
    pub sha: String,
    pub source: String,
    /// Present when the landing that caused this record merged into this
    /// repository's base: the base before the merge and the merge result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<SnapshotLanded>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotLanded {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    pub revision: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ProjectSnapshot {
    /// Build a record and compute its two IDs. `expected_repos` is how many
    /// repositories the project has; a shorter list means some were left out.
    pub fn build(
        project_id: &str,
        parents: Vec<String>,
        cause: SnapshotCause,
        mut repos: Vec<SnapshotRepo>,
        expected_repos: usize,
        recorded_at: String,
    ) -> Self {
        repos.sort_by(|left, right| left.id.cmp(&right.id));
        let complete =
            repos.len() >= expected_repos && repos.iter().all(|repo| repo.source != SOURCE_CARRIED);
        let mut snapshot = Self {
            schema_version: SNAPSHOT_SCHEMA_VERSION.to_string(),
            kind: SNAPSHOT_KIND.to_string(),
            id: String::new(),
            state_id: state_id(project_id, &repos),
            project_id: project_id.to_string(),
            parents,
            recorded_at,
            cause,
            complete,
            repos,
            extra: BTreeMap::new(),
        };
        snapshot.id = record_id(&snapshot);
        snapshot
    }

    pub fn pin(&self, repo_id: &str) -> Option<&SnapshotRepo> {
        self.repos.iter().find(|repo| repo.id == repo_id)
    }

    /// Whether the stored IDs still match the record's content.
    pub fn verify(&self) -> Result<()> {
        let state = state_id(&self.project_id, &self.repos);
        if state != self.state_id {
            bail!(
                "snapshot {}: stateId is {} but its repositories hash to {state}",
                self.id,
                self.state_id
            );
        }
        let id = record_id(self);
        if id != self.id {
            bail!("snapshot {}: id does not match its content ({id})", self.id);
        }
        Ok(())
    }
}

/// The project's equivalent of a monorepo commit SHA.
pub fn state_id(project_id: &str, repos: &[SnapshotRepo]) -> String {
    let mut pins: Vec<Value> = repos
        .iter()
        .map(|repo| json!({"id": repo.id, "baseBranch": repo.base_branch, "sha": repo.sha}))
        .collect();
    pins.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    let hash = canonical_hash(&json!({"projectId": project_id, "repos": pins}));
    format!("ks_{}", &hash[..16])
}

fn record_id(snapshot: &ProjectSnapshot) -> String {
    let mut value = serde_json::to_value(snapshot).expect("snapshot serializes");
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
        object.remove("recordedAt");
    }
    format!("snap_{}", &canonical_hash(&value)[..12])
}

fn canonical_hash(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> = map
                    .iter()
                    .map(|(key, value)| (key, sorted(value)))
                    .collect();
                Value::Object(
                    ordered
                        .into_iter()
                        .map(|(key, value)| (key.clone(), value))
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&sorted(value)).expect("JSON value serializes"))
    )
}

pub fn snapshots_path(root: &Path, project_id: &str) -> PathBuf {
    root.join(".knit/snapshots")
        .join(format!("{project_id}.snapshots.jsonl"))
}

/// Every record, in the order it was appended.
pub fn load_snapshots(root: &Path, project_id: &str) -> Result<Vec<ProjectSnapshot>> {
    let path = snapshots_path(root, project_id);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut snapshots = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        snapshots.push(serde_json::from_str(line).with_context(|| {
            format!(
                "failed to parse snapshot at {}:{}",
                path.display(),
                index + 1
            )
        })?);
    }
    Ok(snapshots)
}

/// Append records that are not in the file yet. Returns how many were added.
pub fn append_snapshots(
    root: &Path,
    project_id: &str,
    snapshots: &[ProjectSnapshot],
) -> Result<usize> {
    if snapshots.is_empty() {
        return Ok(0);
    }
    let _lock = acquire_named_lock(root, &format!("snapshots-{project_id}"))?;
    let path = snapshots_path(root, project_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut seen: BTreeSet<String> = load_snapshots(root, project_id)?
        .into_iter()
        .map(|snapshot| snapshot.id)
        .collect();
    // A write that was cut short leaves a last line without its newline. Start
    // on a fresh line so the next record is never glued onto it.
    let unterminated = fs::read(&path).is_ok_and(|bytes| bytes.last().is_some_and(|b| *b != b'\n'));
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let mut appended = 0;
    for snapshot in snapshots {
        if !seen.insert(snapshot.id.clone()) {
            continue;
        }
        let mut encoded = serde_json::to_string(snapshot).context("failed to encode snapshot")?;
        if unterminated && appended == 0 {
            encoded.insert(0, '\n');
        }
        encoded.push('\n');
        // One write per record: the line and its newline land together.
        file.write_all(encoded.as_bytes())
            .with_context(|| format!("failed to append {}", path.display()))?;
        appended += 1;
    }
    Ok(appended)
}

/// The newest records: those no other record names as a parent. Normally one.
/// More than one means two machines each recorded a snapshot without seeing
/// the other's; the next record names all of them as parents.
pub fn heads(snapshots: &[ProjectSnapshot]) -> Vec<&ProjectSnapshot> {
    let named: BTreeSet<&str> = snapshots
        .iter()
        .flat_map(|snapshot| snapshot.parents.iter().map(String::as_str))
        .collect();
    snapshots
        .iter()
        .filter(|snapshot| !named.contains(snapshot.id.as_str()))
        .collect()
}

/// The newest record. With several heads, the one appended last.
pub fn latest(snapshots: &[ProjectSnapshot]) -> Option<&ProjectSnapshot> {
    heads(snapshots).into_iter().last()
}

/// Resolve a record by record ID, state ID, or a unique prefix of either. A
/// state several records share resolves to the newest of them.
pub fn find<'a>(snapshots: &'a [ProjectSnapshot], selector: &str) -> Result<&'a ProjectSnapshot> {
    let selector = selector.trim();
    if selector.is_empty() {
        bail!("Name a snapshot by its id.");
    }
    if let Some(exact) = snapshots
        .iter()
        .rev()
        .find(|snapshot| snapshot.id == selector || snapshot.state_id == selector)
    {
        return Ok(exact);
    }
    let matching: Vec<&ProjectSnapshot> = snapshots
        .iter()
        .filter(|snapshot| {
            snapshot.id.starts_with(selector) || snapshot.state_id.starts_with(selector)
        })
        .collect();
    let states: BTreeSet<&str> = matching
        .iter()
        .map(|snapshot| snapshot.state_id.as_str())
        .collect();
    match (matching.last(), states.len()) {
        (None, _) => bail!("No snapshot matches `{selector}`."),
        (Some(snapshot), 1) => Ok(snapshot),
        (Some(_), _) => bail!(
            "`{selector}` matches {} snapshots; use more characters.",
            matching.len()
        ),
    }
}

/// Records reachable from `to` through parents that are not reachable from
/// `from`, oldest first: what happened between the two.
pub fn between<'a>(
    snapshots: &'a [ProjectSnapshot],
    from: &ProjectSnapshot,
    to: &ProjectSnapshot,
) -> Vec<&'a ProjectSnapshot> {
    let by_id: BTreeMap<&str, &ProjectSnapshot> = snapshots
        .iter()
        .map(|snapshot| (snapshot.id.as_str(), snapshot))
        .collect();
    let ancestors = |start: &ProjectSnapshot| {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut pending = vec![start.id.clone()];
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            if let Some(snapshot) = by_id.get(id.as_str()) {
                pending.extend(snapshot.parents.iter().cloned());
            }
        }
        seen
    };
    let excluded = ancestors(from);
    let included = ancestors(to);
    snapshots
        .iter()
        .filter(|snapshot| included.contains(&snapshot.id) && !excluded.contains(&snapshot.id))
        .collect()
}

/// The history event that carries a record to `knit log` and to sync remotes.
pub fn history_event(snapshot: &ProjectSnapshot) -> HistoryEvent {
    HistoryEvent {
        schema_version: crate::model::HISTORY_EVENT_SCHEMA_VERSION.to_string(),
        event_id: format!("khist_{}", snapshot.id),
        project_id: snapshot.project_id.clone(),
        kind: SNAPSHOT_EVENT_KIND.to_string(),
        bundle_id: snapshot.cause.bundle_id.clone(),
        bundle_title: None,
        repo_id: None,
        repo_remote: None,
        base_branch: None,
        branch: None,
        commit: None,
        before_sha: None,
        after_sha: None,
        movement: None,
        node_id: snapshot.cause.node_id.clone(),
        node_type: Some(SNAPSHOT_EVENT_KIND.to_string()),
        commit_group_id: None,
        message: Some(format!(
            "Snapshot {} ({})",
            snapshot.state_id,
            snapshot.cause.describe()
        )),
        occurred_at: Some(snapshot.recorded_at.clone()),
        recorded_at: snapshot.recorded_at.clone(),
        recorded_by: "knit".to_string(),
        metadata: Some(json!({ "snapshot": snapshot })),
    }
}

/// One history event per record on disk.
pub fn history_events(root: &Path, project_id: &str) -> Result<Vec<HistoryEvent>> {
    Ok(load_snapshots(root, project_id)?
        .iter()
        .map(history_event)
        .collect())
}

/// Add the records carried by pulled history events to the local file.
/// Records whose IDs do not match their content are skipped, so a damaged or
/// forged event cannot enter the sequence.
pub fn import_from_events(root: &Path, project_id: &str, events: &[HistoryEvent]) -> Result<usize> {
    // Most pulls carry only records this machine already has. Check that
    // without the lock, so a pull never waits on a landing that is recording.
    let known: BTreeSet<String> = load_snapshots(root, project_id)?
        .into_iter()
        .map(|snapshot| snapshot.id)
        .collect();
    let mut incoming = Vec::new();
    for event in events {
        if event.kind != SNAPSHOT_EVENT_KIND {
            continue;
        }
        let Some(value) = event
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("snapshot"))
        else {
            continue;
        };
        let Ok(snapshot) = serde_json::from_value::<ProjectSnapshot>(value.clone()) else {
            continue;
        };
        if snapshot.project_id != project_id
            || known.contains(&snapshot.id)
            || snapshot.verify().is_err()
        {
            continue;
        }
        incoming.push(snapshot);
    }
    if incoming.is_empty() {
        return Ok(0);
    }
    // Parents before children, so the file stays readable top to bottom.
    incoming.sort_by(|left, right| left.recorded_at.cmp(&right.recorded_at));
    append_snapshots(root, project_id, &incoming)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(id: &str, sha: &str) -> SnapshotRepo {
        SnapshotRepo {
            id: id.to_string(),
            base_branch: "main".to_string(),
            sha: sha.to_string(),
            source: SOURCE_FETCHED.to_string(),
            landed: None,
            extra: BTreeMap::new(),
        }
    }

    fn record(parents: &[&str], repos: Vec<SnapshotRepo>, at: &str) -> ProjectSnapshot {
        ProjectSnapshot::build(
            "demo",
            parents.iter().map(ToString::to_string).collect(),
            SnapshotCause::observed(),
            repos,
            2,
            at.to_string(),
        )
    }

    #[test]
    fn state_id_depends_on_commits_and_not_on_order_time_or_cause() {
        let first = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        let second = ProjectSnapshot::build(
            "demo",
            vec![first.id.clone()],
            SnapshotCause::landing("feature", "run-1", None),
            vec![repo("web", "w1"), repo("api", "a1")],
            2,
            "t2".to_string(),
        );
        assert_eq!(first.state_id, second.state_id);
        assert_ne!(first.id, second.id);
        let moved = record(&[], vec![repo("api", "a2"), repo("web", "w1")], "t1");
        assert_ne!(first.state_id, moved.state_id);
        assert!(first.state_id.starts_with("ks_"));
        assert!(first.id.starts_with("snap_"));
    }

    #[test]
    fn record_id_ignores_the_time_so_a_repeated_write_is_the_same_record() {
        let first = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        let again = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t9");
        assert_eq!(first.id, again.id);
    }

    #[test]
    fn carried_or_missing_repositories_make_a_record_incomplete() {
        let full = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        assert!(full.complete);
        let short = record(&[], vec![repo("api", "a1")], "t1");
        assert!(!short.complete);
        let mut carried = repo("web", "w1");
        carried.source = SOURCE_CARRIED.to_string();
        assert!(!record(&[], vec![repo("api", "a1"), carried], "t1").complete);
    }

    #[test]
    fn verify_rejects_a_record_whose_content_was_changed() {
        let mut snapshot = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        snapshot.verify().unwrap();
        snapshot.repos[0].sha = "tampered".to_string();
        assert!(snapshot.verify().is_err());
    }

    #[test]
    fn heads_are_the_records_nobody_names_as_a_parent() {
        let first = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        let left = record(
            &[&first.id],
            vec![repo("api", "a2"), repo("web", "w1")],
            "t2",
        );
        let right = record(
            &[&first.id],
            vec![repo("api", "a1"), repo("web", "w2")],
            "t3",
        );
        let all = vec![first.clone(), left.clone(), right.clone()];
        let ids: Vec<&str> = heads(&all).iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec![left.id.as_str(), right.id.as_str()]);
        assert_eq!(latest(&all).unwrap().id, right.id);

        let joined = record(
            &[&left.id, &right.id],
            vec![repo("api", "a2"), repo("web", "w2")],
            "t4",
        );
        let all = vec![first, left, right, joined.clone()];
        assert_eq!(heads(&all).len(), 1);
        assert_eq!(latest(&all).unwrap().id, joined.id);
    }

    #[test]
    fn find_accepts_ids_states_and_unique_prefixes() {
        let first = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        let second = record(
            &[&first.id],
            vec![repo("api", "a2"), repo("web", "w1")],
            "t2",
        );
        let all = vec![first.clone(), second.clone()];
        assert_eq!(find(&all, &first.id).unwrap().id, first.id);
        assert_eq!(find(&all, &second.state_id).unwrap().id, second.id);
        assert_eq!(find(&all, &second.state_id[..9]).unwrap().id, second.id);
        assert!(find(&all, "ks_").is_err());
        assert!(find(&all, "nope").is_err());
    }

    #[test]
    fn between_lists_what_one_record_has_that_the_other_lacks() {
        let first = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        let second = record(
            &[&first.id],
            vec![repo("api", "a2"), repo("web", "w1")],
            "t2",
        );
        let third = record(
            &[&second.id],
            vec![repo("api", "a2"), repo("web", "w2")],
            "t3",
        );
        let all = vec![first.clone(), second.clone(), third.clone()];
        let ids: Vec<&str> = between(&all, &first, &third)
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(ids, vec![second.id.as_str(), third.id.as_str()]);
        assert!(between(&all, &third, &first).is_empty());
    }

    #[test]
    fn history_events_round_trip_the_record_and_skip_tampered_ones() {
        let root = std::env::temp_dir().join(format!(
            "knit-snapshot-import-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join(".knit")).unwrap();
        let first = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        let second = record(
            &[&first.id],
            vec![repo("api", "a2"), repo("web", "w1")],
            "t2",
        );
        let mut forged = record(
            &[&second.id],
            vec![repo("api", "a3"), repo("web", "w1")],
            "t3",
        );
        forged.repos[0].sha = "forged".to_string();
        let events = vec![
            history_event(&second),
            history_event(&first),
            history_event(&forged),
        ];
        assert_eq!(import_from_events(&root, "demo", &events).unwrap(), 2);
        assert_eq!(import_from_events(&root, "demo", &events).unwrap(), 0);
        let stored = load_snapshots(&root, "demo").unwrap();
        assert_eq!(stored, vec![first, second]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pulled_history_events_fill_the_snapshot_file() {
        let root = std::env::temp_dir().join(format!(
            "knit-snapshot-pull-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join(".knit")).unwrap();
        let first = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        // Whatever door brings history events in appends them here.
        crate::history::append_history_events(&root, "demo", &[history_event(&first)]).unwrap();
        assert_eq!(load_snapshots(&root, "demo").unwrap(), vec![first.clone()]);
        // A rebuild regenerates the same event from the file.
        let regenerated = history_events(&root, "demo").unwrap();
        assert_eq!(regenerated.len(), 1);
        assert_eq!(regenerated[0].event_id, history_event(&first).event_id);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_cut_off_last_line_does_not_swallow_the_next_record() {
        let root = std::env::temp_dir().join(format!(
            "knit-snapshot-torn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join(".knit")).unwrap();
        let first = record(&[], vec![repo("api", "a1"), repo("web", "w1")], "t1");
        let second = record(
            &[&first.id],
            vec![repo("api", "a2"), repo("web", "w1")],
            "t2",
        );
        append_snapshots(&root, "demo", std::slice::from_ref(&first)).unwrap();
        // A crash can leave the file without its final newline.
        let path = snapshots_path(&root, "demo");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.trim_end()).unwrap();
        append_snapshots(&root, "demo", std::slice::from_ref(&second)).unwrap();
        assert_eq!(load_snapshots(&root, "demo").unwrap(), vec![first, second]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_record_carries_no_host_path_or_email() {
        let snapshot = ProjectSnapshot::build(
            "demo",
            Vec::new(),
            SnapshotCause::landing("feature", "run-1", Some("node-1")),
            vec![repo("api", "a1"), repo("web", "w1")],
            2,
            "t1".to_string(),
        );
        let value = serde_json::to_value(&snapshot).unwrap();
        let mut keys = BTreeSet::new();
        fn collect(value: &Value, keys: &mut BTreeSet<String>) {
            match value {
                Value::Object(map) => {
                    for (key, value) in map {
                        keys.insert(key.clone());
                        collect(value, keys);
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| collect(item, keys)),
                _ => {}
            }
        }
        collect(&value, &mut keys);
        let allowed: BTreeSet<String> = [
            "schemaVersion",
            "kind",
            "id",
            "stateId",
            "projectId",
            "parents",
            "recordedAt",
            "cause",
            "bundleId",
            "runId",
            "nodeId",
            "complete",
            "repos",
            "baseBranch",
            "sha",
            "source",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(keys, allowed);
    }
}
