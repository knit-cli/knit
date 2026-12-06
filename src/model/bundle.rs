//! The bundle (`ChangeGroup`) and its contents: tracked repos, commit groups,
//! ledger nodes, and recorded publications.

use super::{CheckoutMode, SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const CHANGE_GROUP_KIND: &str = "ChangeGroup";

/// Persisted lifecycle state of a bundle artifact. Serialized lowercase to
/// match existing artifacts. The user-facing state can additionally present a
/// derived `landed`; that lives in `commands::bundle::BundleStatus` and is
/// never written to the artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BundleState {
    Open,
    Closed,
    Archived,
    Deleted,
}

/// The server-owned identity assigned to a bundle by one configured sync
/// remote. Local bundle slugs are only project-scoped and are not valid
/// substitutes for this id in hosted API or app routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleSyncTarget {
    pub remote: String,
    pub bundle_id: String,
    pub api_url: String,
    /// Hash of the remote artifact this local artifact was last reconciled
    /// with (pushed to, or pulled from). It is the remote's own hash, so a
    /// later pull can read the slim project export's artifact metadata and
    /// tell "unchanged on the remote" from "needs downloading" without
    /// fetching the payload at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_hash: Option<String>,
    /// Hash of this workspace's artifact, without its sync targets, when it
    /// was last pushed as `artifact_hash`: an equal hash means nothing to push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    /// Canonical browser URL of this bundle on the host, as the server
    /// derived and reported it. The CLI never guesses it from `api_url`.
    /// Absent when the host did not report one (older servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_url: Option<String>,
}

impl BundleState {
    pub fn as_str(self) -> &'static str {
        match self {
            BundleState::Open => "open",
            BundleState::Closed => "closed",
            BundleState::Archived => "archived",
            BundleState::Deleted => "deleted",
        }
    }
}

impl std::fmt::Display for BundleState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.pad(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeGroup {
    pub schema_version: String,
    pub kind: String,
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish: Option<super::PublishPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<BundleState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_node_id: Option<String>,
    pub repos: Vec<RepoEntry>,
    pub commit_groups: Vec<CommitGroup>,
    #[serde(default)]
    pub nodes: Vec<BundleNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publications: Vec<PublicationEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work_item_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync_targets: Vec<BundleSyncTarget>,
}

impl ChangeGroup {
    pub fn new(id: String, title: String, now: String) -> Self {
        let node = BundleNode::feature_created(id.clone(), now.clone(), title.clone());
        let head_node_id = Some(node.id.clone());
        Self {
            schema_version: SCHEMA_VERSION.to_string(),
            kind: CHANGE_GROUP_KIND.to_string(),
            id,
            title,
            publish: None,
            state: Some(BundleState::Open),
            closed_at: None,
            archived_at: None,
            deleted_at: None,
            project_id: None,
            created_at: now.clone(),
            updated_at: now,
            head_node_id,
            repos: Vec::new(),
            commit_groups: Vec::new(),
            nodes: vec![node],
            publications: Vec::new(),
            work_item_ids: Vec::new(),
            sync_targets: Vec::new(),
        }
    }

    /// Record (or refresh) the hosted identity returned by a successful
    /// bundle upsert. Returns whether the persisted artifact changed.
    pub fn record_sync_target(&mut self, remote: &str, bundle_id: &str, api_url: &str) -> bool {
        self.record_sync_target_entry(remote, bundle_id, api_url, None, None)
    }

    /// Record the hosted identity together with the hash of the remote
    /// artifact this bundle is now in sync with. `artifact_hash` of `None`
    /// leaves any previously recorded hash alone, so callers that only learn
    /// the identity (an upsert) never erase what a pull recorded. The
    /// response taught nothing about the hosted web URL, so a known URL for
    /// the same hosted identity is retained.
    pub fn record_sync_target_with_artifact(
        &mut self,
        remote: &str,
        bundle_id: &str,
        api_url: &str,
        artifact_hash: Option<&str>,
    ) -> bool {
        self.record_sync_target_entry(remote, bundle_id, api_url, None, artifact_hash)
    }

    /// Record the hosted identity together with the canonical web URL the
    /// host reported for this bundle. `web_url` of `None` means the host said
    /// nothing (an older server): a previously known URL is retained while
    /// the hosted identity — bundle id or API URL — stays the same, and
    /// dropped when it changed, so a stale URL never survives a different
    /// hosted record.
    pub fn record_sync_target_with_web_url(
        &mut self,
        remote: &str,
        bundle_id: &str,
        api_url: &str,
        web_url: Option<&str>,
        artifact_hash: Option<&str>,
    ) -> bool {
        self.record_sync_target_entry(remote, bundle_id, api_url, web_url, artifact_hash)
    }

    fn record_sync_target_entry(
        &mut self,
        remote: &str,
        bundle_id: &str,
        api_url: &str,
        web_url: Option<&str>,
        artifact_hash: Option<&str>,
    ) -> bool {
        let api_url = api_url.trim_end_matches('/');
        let identity_changed = self
            .sync_targets
            .iter()
            .find(|existing| existing.remote == remote)
            .is_some_and(|existing| existing.bundle_id != bundle_id || existing.api_url != api_url);
        let mut target = BundleSyncTarget {
            remote: remote.to_string(),
            bundle_id: bundle_id.to_string(),
            api_url: api_url.to_string(),
            artifact_hash: artifact_hash.map(ToString::to_string),
            content_hash: None,
            web_url: web_url.map(ToString::to_string),
        };
        if let Some(existing) = self
            .sync_targets
            .iter_mut()
            .find(|existing| existing.remote == remote)
        {
            if target.artifact_hash.is_none() || target.artifact_hash == existing.artifact_hash {
                target.artifact_hash = existing.artifact_hash.clone();
                target.content_hash = existing.content_hash.clone();
            }
            if target.web_url.is_none() && !identity_changed {
                target.web_url = existing.web_url.clone();
            }
            if existing == &target {
                return false;
            }
            *existing = target;
            return true;
        }
        self.sync_targets.push(target);
        true
    }

    /// The remote artifact hash this bundle was last reconciled with on
    /// `remote`, when one was recorded.
    pub fn synced_artifact_hash(&self, remote: &str) -> Option<&str> {
        self.sync_targets
            .iter()
            .find(|target| target.remote == remote)
            .and_then(|target| target.artifact_hash.as_deref())
    }

    /// Fill hosted web URLs an incoming artifact did not carry, using a
    /// previous local copy of the same bundle. Only a target whose hosted
    /// identity — remote name, bundle id, normalized API URL — matches
    /// exactly and whose URL is still missing inherits; a newly reported URL
    /// is never replaced, and a changed identity never inherits the previous
    /// URL. Used where a pull replaces the local artifact with a remote copy
    /// that predates the URL. Targets for remotes the incoming copy does not
    /// name are kept as they were: pushed artifacts carry no sync targets.
    pub fn inherit_local_sync_targets(&mut self, previous: &ChangeGroup) {
        for target in &mut self.sync_targets {
            if target.web_url.is_some() {
                continue;
            }
            let Some(known) = previous.sync_targets.iter().find(|known| {
                known.remote == target.remote
                    && known.bundle_id == target.bundle_id
                    && known.api_url == target.api_url
                    && known.web_url.is_some()
            }) else {
                continue;
            };
            target.web_url = known.web_url.clone();
        }
        for known in &previous.sync_targets {
            if !self
                .sync_targets
                .iter()
                .any(|target| target.remote == known.remote)
            {
                self.sync_targets.push(known.clone());
            }
        }
    }
}

/// How a local bundle artifact's ledger relates to a remote copy of the same
/// bundle, decided purely from their node-id sets. The ledger invariant across
/// replicas is that node sets only grow: a replica may be refreshed from
/// another exactly when the other's set contains everything it records. (Node
/// order is display-level; concurrent merges may interleave it differently.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerRelation {
    /// Both ledgers record the same node set; nothing to refresh.
    Equal,
    /// The remote records every local node plus more: the local artifact can
    /// be replaced by the remote without losing recorded work.
    RemoteAhead,
    /// The local ledger records every remote node plus more: local has work
    /// the remote has not seen. Keep local; a later push reconciles the remote.
    LocalAhead,
    /// Each side records nodes the other lacks: the ledgers have diverged and
    /// need a union merge (`merge_ledgers`).
    Diverged,
}

/// Decide how a local bundle ledger relates to a remote one by comparing their
/// node-id sets. Pure and total: it makes no I/O and treats two empty ledgers
/// as `Equal`. Subset/superset (not sequence prefix) is the deciding shape so
/// that two replicas which merged the same divergent ledgers in different
/// interleavings still compare `Equal`.
pub fn ledger_relation(local_node_ids: &[String], remote_node_ids: &[String]) -> LedgerRelation {
    use std::collections::BTreeSet;
    let local: BTreeSet<&String> = local_node_ids.iter().collect();
    let remote: BTreeSet<&String> = remote_node_ids.iter().collect();
    let local_only = local.difference(&remote).next().is_some();
    let remote_only = remote.difference(&local).next().is_some();
    match (local_only, remote_only) {
        (false, false) => LedgerRelation::Equal,
        (false, true) => LedgerRelation::RemoteAhead,
        (true, false) => LedgerRelation::LocalAhead,
        (true, true) => LedgerRelation::Diverged,
    }
}

impl ChangeGroup {
    /// The ordered node-id sequence of this bundle's ledger, used to compare
    /// local and remote copies for refresh and merge decisions.
    pub fn node_id_sequence(&self) -> Vec<String> {
        self.nodes.iter().map(|node| node.id.clone()).collect()
    }
}

/// Union-merge two diverged copies of the same bundle into one artifact that
/// records every node either side has seen, restoring the grow-only ledger
/// invariant. Pure: git-level reconciliation of the feature branches is the
/// caller's concern.
///
/// Deterministic by construction — nodes and commit groups are ordered by
/// `(created_at, id)` — so two users merging the same pair of ledgers produce
/// identical artifacts and later compare `Equal`.
///
/// Local wins wherever both sides describe the same thing: repo entries keep
/// this workspace's paths and recorded heads (remote-only repos are appended;
/// callers localize the remote copy first). Publications keep one record per
/// repo, preferring the most recently updated. A terminal lifecycle state on
/// either side wins over `open`, so a landed/archived bundle never reopens by
/// being merged with a stale open copy.
pub fn merge_ledgers(local: &ChangeGroup, remote: &ChangeGroup, now: String) -> ChangeGroup {
    use std::collections::BTreeSet;
    let mut merged = local.clone();
    // As with portable repository roles, adopt a newly supplied policy while
    // preserving locally authored overrides on divergent ledger merges.
    if merged.publish.is_none() {
        merged.publish = remote.publish.clone();
    }

    let known: BTreeSet<String> = local.nodes.iter().map(|node| node.id.clone()).collect();
    let mut nodes = local.nodes.clone();
    nodes.extend(
        remote
            .nodes
            .iter()
            .filter(|node| !known.contains(&node.id))
            .cloned(),
    );
    nodes.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    merged.head_node_id = nodes.last().map(|node| node.id.clone());
    merged.nodes = nodes;

    let known: BTreeSet<String> = local
        .commit_groups
        .iter()
        .map(|group| group.id.clone())
        .collect();
    let mut commit_groups = local.commit_groups.clone();
    commit_groups.extend(
        remote
            .commit_groups
            .iter()
            .filter(|group| !known.contains(&group.id))
            .cloned(),
    );
    commit_groups.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    merged.commit_groups = commit_groups;

    for target in &remote.sync_targets {
        match merged
            .sync_targets
            .iter_mut()
            .find(|local_target| local_target.remote == target.remote)
        {
            // Local wins for the same remote, except a local target that
            // never learned the hosted URL takes it from the remote copy
            // when the hosted identity matches exactly.
            Some(existing) => {
                if existing.web_url.is_none()
                    && existing.bundle_id == target.bundle_id
                    && existing.api_url == target.api_url
                {
                    existing.web_url = target.web_url.clone();
                }
            }
            None => merged.sync_targets.push(target.clone()),
        }
    }

    for repo in &remote.repos {
        if let Some(existing) = merged
            .repos
            .iter_mut()
            .find(|local_repo| local_repo.id == repo.id)
        {
            if !crate::contribution::configured(existing) && crate::contribution::configured(repo) {
                existing.source_remote = crate::contribution::source(repo).map(str::to_owned);
                existing.target_remote = crate::contribution::destination(repo).map(str::to_owned);
            }
        } else {
            merged.repos.push(repo.clone());
        }
    }

    for publication in &remote.publications {
        match merged
            .publications
            .iter_mut()
            .find(|existing| existing.repo_id == publication.repo_id)
        {
            Some(existing) => {
                if publication.updated_at > existing.updated_at {
                    *existing = publication.clone();
                }
            }
            None => merged.publications.push(publication.clone()),
        }
    }

    for work_item_id in &remote.work_item_ids {
        if !merged.work_item_ids.contains(work_item_id) {
            merged.work_item_ids.push(work_item_id.clone());
        }
    }

    let local_terminal = !matches!(merged.state, None | Some(BundleState::Open));
    let remote_terminal = !matches!(remote.state, None | Some(BundleState::Open));
    if !local_terminal && remote_terminal {
        merged.state = remote.state;
        merged.closed_at = remote.closed_at.clone();
        merged.archived_at = remote.archived_at.clone();
        merged.deleted_at = remote.deleted_at.clone();
    }

    merged.updated_at = now;
    merged
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicationEntry {
    pub repo_id: String,
    pub provider: String,
    pub kind: String,
    pub number: u64,
    pub url: String,
    pub base_branch: String,
    pub head_branch: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The review's head commit, as the host last reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// Who opened the review object, as the host reports it. It can differ
    /// from the bundle's author when a bundle takes in someone else's PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<ForgeAuthor>,
    /// What Knit last wrote, so sync rewrites only after the source changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<AppliedText>,
    /// What still stands between the review and its merge, as last seen on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gates: Option<ReviewGates>,
    /// The review's CI runs on its head commit, as last seen on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<ReviewChecks>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewChecks {
    pub updated_at: String,
    pub items: Vec<CheckRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckRecord {
    pub name: String,
    /// `success`, `failure`, `pending`, `skipped`, or `cancelled`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewGates {
    /// When the gates last changed, not when they were last checked, so an
    /// unchanged refresh leaves the artifact untouched.
    pub updated_at: String,
    pub items: Vec<Gate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gate {
    /// Open-ended so artifacts from newer Knit versions still load.
    pub kind: String,
    pub state: GateState,
    pub actor: GateActor,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    Met,
    Pending,
    Blocked,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateActor {
    You,
    Maintainers,
    #[serde(other)]
    Host,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedText {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_sha256: Option<String>,
}

/// A host account that opened a review object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeAuthor {
    pub login: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// The account's profile page on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoEntry {
    #[serde(
        default,
        deserialize_with = "contribution_remote",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_remote: Option<String>,
    #[serde(
        default,
        deserialize_with = "contribution_remote",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_remote: Option<String>,
    pub id: String,
    pub path: String,
    pub remote: Option<String>,
    pub base_branch: String,
    #[serde(default)]
    pub checkout_mode: CheckoutMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    pub feature_branch: Option<String>,
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitGroup {
    pub id: String,
    pub message: String,
    pub created_at: String,
    pub commits: Vec<CommitRef>,
    /// Git author of the commit, captured at commit time. Optional so older
    /// artifacts (and consumers) stay compatible. Used downstream to attribute
    /// ledger activity to the person who did the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<CommitAuthor>,
}

/// Identity of whoever authored a recorded commit, as Git records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitAuthor {
    pub name: String,
    pub email: String,
}

/// The acting human behind a ledger node on a shared environment, from the
/// T3_ACTOR_* variables the environment server exports per provider session.
/// Distinct from `session_id` (the conversation) and from git authorship
/// (which records identity per commit): the actor names who drove the turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeActor {
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitRef {
    pub repo_id: String,
    pub sha: String,
}

/// How a repo's recorded head moved in a ledger node. Serialized lowercase to
/// match existing artifacts and history events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Movement {
    #[default]
    Advanced,
    Rewound,
    Diverged,
}

impl Movement {
    pub fn as_str(self) -> &'static str {
        match self {
            Movement::Advanced => "advanced",
            Movement::Rewound => "rewound",
            Movement::Diverged => "diverged",
        }
    }
}

impl std::fmt::Display for Movement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.pad(self.as_str())
    }
}

/// Subject line and Git author date of one recorded commit, captured when the
/// commit was observed. Lets history name and time a commit long after the
/// branch it lived on is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitDetail {
    pub subject: String,
    pub authored_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoChange {
    pub repo_id: String,
    #[serde(default)]
    pub movement: Movement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_before_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_after_sha: Option<String>,
    pub before_sha: Option<String>,
    pub after_sha: String,
    pub commits: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_commits: Vec<String>,
    /// Detail for the shas in `commits`/`droppedCommits`, keyed by sha.
    /// Additive: older artifacts have none, and the field is omitted when
    /// empty so their JSON stays byte-stable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub commit_details: BTreeMap<String, CommitDetail>,
}

/// Where a `feature.landed` node's landing went, and whether that
/// destination finishes the bundle. Absent on nodes recorded before landing
/// destinations were distinguished; those always landed on the configured
/// project bases and were archived in the same run, so a missing value reads
/// as terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeLanding {
    /// A completed plan with no source merge steps (for example deployment only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_mode: Option<String>,
    /// Explicit evidence that this run completed only branch merges, no reviews.
    /// Omitted on older nodes and review/mixed landings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_only: Option<bool>,
    /// True when this destination is the bundle's last stop: the work is
    /// finished and the bundle is archived. False for an intermediate
    /// environment such as a staging lane, which leaves the bundle open.
    pub terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
}

impl NodeLanding {
    /// How this landing reads in the ledger, in the log, and in history.
    pub fn describe(&self) -> String {
        let destination = match (self.lane.as_deref(), self.target_branch.as_deref()) {
            (Some(lane), _) => format!("lane `{lane}`"),
            (None, Some(branch)) => format!("branch `{branch}`"),
            (None, None) => "the recorded review bases".to_string(),
        };
        if self.terminal {
            format!("Bundle landed into {destination}")
        } else {
            format!("Bundle landed into {destination}; bundle stays open")
        }
    }
}

/// Whether a ledger node records a landing that finished the bundle. A
/// landing into an intermediate destination is the same kind of node but
/// leaves the bundle open, so callers asking "is this bundle done?" must go
/// through here rather than matching on the node type.
pub fn is_terminal_landed_node(node: &BundleNode) -> bool {
    node.node_type == "feature.landed"
        && node.landing.as_ref().is_none_or(|landing| landing.terminal)
}

/// Machine attribution is advisory; environment ids are stable host identities when available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeOrigin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    pub hostname: String,
    pub platform: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeHandoff {
    pub id: String,
    pub source: NodeOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(default)]
    pub checkpoint_commit_group_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_node_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HandoffLocationState {
    Pending,
    Active,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffLocation {
    pub state: HandoffLocationState,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<NodeOrigin>,
    pub updated_at: String,
    pub handoff_id: String,
}

impl ChangeGroup {
    /// Derive location from causal handoff edges, never array order or clocks.
    /// Outgoing nodes link the previous handoff through targetNodeId; incoming
    /// nodes link their publication through outNodeId. Competing tips are a
    /// visible conflict until explicitly reconciled, not a fabricated owner.
    pub fn handoff_location(&self) -> Option<HandoffLocation> {
        let nodes: Vec<_> = self
            .nodes
            .iter()
            .filter(|node| {
                matches!(node.node_type.as_str(), "handoff.out" | "handoff.in")
                    && node.handoff.is_some()
            })
            .collect();
        let superseded: std::collections::BTreeSet<&str> = nodes
            .iter()
            .flat_map(|node| {
                node.target_node_id
                    .as_deref()
                    .into_iter()
                    .chain(node.handoff.as_ref().and_then(|h| h.out_node_id.as_deref()))
            })
            .collect();
        let mut tips: Vec<_> = nodes
            .into_iter()
            .filter(|n| !superseded.contains(n.id.as_str()))
            .collect();
        tips.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
        let node = *tips.last()?;
        let handoff = node.handoff.as_ref()?;
        let conflict = tips.len() > 1;
        let pending = node.node_type == "handoff.out";
        Some(HandoffLocation {
            state: if conflict {
                HandoffLocationState::Conflict
            } else if pending {
                HandoffLocationState::Pending
            } else {
                HandoffLocationState::Active
            },
            label: if conflict {
                "competing handoffs".into()
            } else if pending {
                handoff
                    .destination
                    .clone()
                    .unwrap_or_else(|| "another machine".into())
            } else {
                node.origin
                    .as_ref()
                    .map(|o| o.hostname.clone())
                    .unwrap_or_else(|| "unknown machine".into())
            },
            origin: if conflict || pending {
                None
            } else {
                node.origin.clone()
            },
            updated_at: node.created_at.clone(),
            handoff_id: handoff.id.clone(),
        })
    }
}

/// Provenance for a rewrite; retired groups remain available to offline readers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRewrite {
    pub kind: String,
    pub superseded_groups: Vec<CommitGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<NodeRewrite>,
    pub id: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub created_at: String,
    /// Opaque identity of the session that produced this node. Agent
    /// harnesses set KNIT_SESSION per conversation so the ledger records
    /// which conversation drove the work; absent for plain CLI use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Acting human on a shared environment, when the harness exports
    /// T3_ACTOR_*; absent for plain CLI use and single-user setups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<NodeActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<NodeOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<NodeHandoff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_group_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Landing destination of a `feature.landed` node. Additive: nodes of
    /// other types and nodes written by older Knit versions omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing: Option<NodeLanding>,
    /// Source head observed when a branch receipt was recorded. This is not a
    /// new commit on the bundle branch and must not advance its recorded head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publication_urls: Vec<String>,
    /// On a `pr.revert` node: the merged review each repository's revert undoes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reverted_reviews: BTreeMap<String, String>,
    /// On a `feature.landed` node that landed revert reviews: whether each
    /// landed revert is the exact inverse of the change it undoes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_verification: Option<RevertVerification>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<CommitRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_changes: Vec<RepoChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevertVerification {
    pub verified: bool,
    /// Files whose revert is not the exact inverse of the original change, by repository.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mismatched: BTreeMap<String, Vec<String>>,
}

/// Ambient session identity for ledger attribution, from KNIT_SESSION.
fn ambient_session_id() -> Option<String> {
    std::env::var("KNIT_SESSION")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Ambient acting-human identity, from the T3_ACTOR_* contract.
fn ambient_actor() -> Option<NodeActor> {
    non_empty_env("T3_ACTOR_SESSION").map(|session| NodeActor {
        session,
        label: non_empty_env("T3_ACTOR_LABEL"),
        email: non_empty_env("T3_ACTOR_EMAIL"),
    })
}

/// Attribution for newly written nodes. Never backfill old nodes while reading.
pub fn ambient_origin() -> NodeOrigin {
    let hostname = non_empty_env("HOSTNAME")
        .or_else(|| non_empty_env("COMPUTERNAME"))
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".into());
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    NodeOrigin {
        environment_id: non_empty_env("KNIT_ENVIRONMENT_ID"),
        hostname,
        platform: format!("{os}/{arch}"),
    }
}

impl BundleNode {
    /// Every node starts here so cross-cutting attribution (session id)
    /// is recorded uniformly regardless of which command created it.
    fn base(id: String, node_type: &str, created_at: String) -> Self {
        Self {
            id,
            node_type: node_type.to_string(),
            created_at,
            session_id: ambient_session_id(),
            actor: ambient_actor(),
            origin: Some(ambient_origin()),
            handoff: None,
            rewrite: None,
            title: None,
            repo_ids: None,
            commit_group_id: None,
            message: None,
            target_node_id: None,
            plan_id: None,
            run_id: None,
            provider: None,
            landing: None,
            source_commit: None,
            publication_urls: Vec::new(),
            reverted_reviews: BTreeMap::new(),
            revert_verification: None,
            commits: Vec::new(),
            repo_changes: Vec::new(),
        }
    }

    pub fn feature_created(feature_id: String, created_at: String, title: String) -> Self {
        Self {
            title: Some(title),
            ..Self::base(feature_id, "feature.created", created_at)
        }
    }

    pub fn checkpoint(
        id: String,
        created_at: String,
        message: String,
        repo_ids: Vec<String>,
        commit_group_id: String,
    ) -> Self {
        Self {
            message: Some(message),
            repo_ids: Some(repo_ids),
            commit_group_id: Some(commit_group_id),
            ..Self::base(id, "checkpoint", created_at)
        }
    }

    pub fn handoff_out(
        id: String,
        created_at: String,
        title: Option<String>,
        message: Option<String>,
        repo_ids: Vec<String>,
        handoff: NodeHandoff,
    ) -> Self {
        Self {
            title,
            message,
            repo_ids: Some(repo_ids),
            handoff: Some(handoff),
            ..Self::base(id, "handoff.out", created_at)
        }
    }

    pub fn handoff_in(
        id: String,
        created_at: String,
        title: Option<String>,
        message: Option<String>,
        repo_ids: Vec<String>,
        handoff: NodeHandoff,
    ) -> Self {
        Self {
            title,
            message,
            repo_ids: Some(repo_ids),
            target_node_id: handoff.out_node_id.clone(),
            handoff: Some(handoff),
            ..Self::base(id, "handoff.in", created_at)
        }
    }

    pub fn repos_added(id: String, created_at: String, repo_ids: Vec<String>) -> Self {
        Self {
            repo_ids: Some(repo_ids),
            ..Self::base(id, "repo.added", created_at)
        }
    }

    pub fn repos_removed(id: String, created_at: String, repo_ids: Vec<String>) -> Self {
        Self {
            repo_ids: Some(repo_ids),
            ..Self::base(id, "repo.removed", created_at)
        }
    }

    pub fn worktrees_materialized(id: String, created_at: String, repo_ids: Vec<String>) -> Self {
        Self {
            repo_ids: Some(repo_ids),
            ..Self::base(id, "worktree.materialized", created_at)
        }
    }

    pub fn commit_group(
        group_id: String,
        created_at: String,
        message: String,
        commits: Vec<CommitRef>,
        repo_changes: Vec<RepoChange>,
    ) -> Self {
        Self {
            commit_group_id: Some(group_id.clone()),
            message: Some(message),
            commits,
            repo_changes,
            ..Self::base(group_id, "commit.group", created_at)
        }
    }

    pub fn revert_group(
        group_id: String,
        created_at: String,
        target_node_id: String,
        message: String,
        commits: Vec<CommitRef>,
        repo_changes: Vec<RepoChange>,
    ) -> Self {
        Self {
            commit_group_id: Some(group_id.clone()),
            message: Some(message),
            target_node_id: Some(target_node_id),
            commits,
            repo_changes,
            ..Self::base(group_id, "revert.group", created_at)
        }
    }

    pub fn git_observed(id: String, created_at: String, repo_changes: Vec<RepoChange>) -> Self {
        Self {
            repo_changes,
            ..Self::base(id, "git.observed", created_at)
        }
    }

    pub fn land_update(
        id: String,
        created_at: String,
        provider: String,
        repo_changes: Vec<RepoChange>,
    ) -> Self {
        Self {
            message: Some("updated feature branches from base".to_string()),
            provider: Some(provider),
            repo_changes,
            ..Self::base(id, "land.update", created_at)
        }
    }

    /// A recorded check verdict: a named check (`ci`, `functional`, ...)
    /// passed or failed against the exact per-repo heads in `pins`. `title`
    /// carries the check name, `message` the verdict (`pass — ...` /
    /// `fail — ...`), and `commits` the head pins the verdict applies to.
    pub fn check_recorded(
        id: String,
        created_at: String,
        name: String,
        message: String,
        pins: Vec<CommitRef>,
    ) -> Self {
        Self {
            title: Some(name),
            message: Some(message),
            commits: pins,
            ..Self::base(id, "check.recorded", created_at)
        }
    }

    /// A cross-repo known-good marker. `title` carries the tag name (exported
    /// as git tag `knit/<title>` in each repo), `message` the full annotation
    /// text with provenance and evidence, and `commits` the per-repo
    /// origin-base SHAs the tags point at.
    pub fn tag_created(
        id: String,
        created_at: String,
        name: String,
        message: String,
        pins: Vec<CommitRef>,
    ) -> Self {
        Self {
            title: Some(name),
            message: Some(message),
            commits: pins,
            ..Self::base(id, "tag.created", created_at)
        }
    }

    pub fn feature_archived(id: String, created_at: String, reason: Option<String>) -> Self {
        Self {
            message: reason,
            ..Self::base(id, "feature.archived", created_at)
        }
    }

    /// A completed landing run. `landing` records which destination the run
    /// merged into and whether that destination finishes the bundle; only a
    /// terminal landing closes the bundle's life.
    // Mirrors the node's own fields; grouping them would just rename the list.
    #[allow(clippy::too_many_arguments)]
    pub fn feature_landed(
        id: String,
        created_at: String,
        plan_id: String,
        run_id: String,
        provider: String,
        repo_ids: Vec<String>,
        publication_urls: Vec<String>,
        landing: Option<NodeLanding>,
    ) -> Self {
        Self {
            repo_ids: Some(repo_ids),
            plan_id: Some(plan_id),
            run_id: Some(run_id),
            provider: Some(provider),
            // Only annotate landings that went somewhere other than the plain
            // configured bases, so existing artifacts stay byte-stable.
            message: landing
                .as_ref()
                .filter(|landing| !landing.terminal || landing.lane.is_some())
                .map(NodeLanding::describe),
            landing,
            publication_urls,
            ..Self::base(id, "feature.landed", created_at)
        }
    }

    /// Evidence of one successful branch merge. Bundle completion and
    /// deployment success are recorded separately.
    pub fn branch_landed(
        id: String,
        created_at: String,
        repo_id: String,
        target_branch: String,
        source_commit: Option<String>,
        run_id: String,
        lane: Option<String>,
    ) -> Self {
        Self {
            repo_ids: Some(vec![repo_id.clone()]),
            message: Some(format!("Landed into {target_branch}")),
            source_commit,
            run_id: Some(run_id),
            landing: Some(NodeLanding {
                merge_mode: None,
                branch_only: None,
                terminal: false,
                lane,
                target_branch: Some(target_branch),
            }),
            ..Self::base(id, "branch.landed", created_at)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pr_revert(
        id: String,
        created_at: String,
        target_node_id: String,
        message: String,
        provider: String,
        repo_ids: Vec<String>,
        publication_urls: Vec<String>,
        reverted_reviews: BTreeMap<String, String>,
    ) -> Self {
        Self {
            repo_ids: Some(repo_ids),
            message: Some(message),
            target_node_id: Some(target_node_id),
            provider: Some(provider),
            publication_urls,
            reverted_reviews,
            ..Self::base(id, "pr.revert", created_at)
        }
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;

    fn origin(host: &str) -> NodeOrigin {
        NodeOrigin {
            environment_id: Some(host.into()),
            hostname: host.into(),
            platform: "linux/amd64".into(),
        }
    }
    fn outgoing(id: &str, predecessor: Option<&str>) -> BundleNode {
        let mut node = BundleNode::handoff_out(
            id.into(),
            "2026-09-05T00:00:00Z".into(),
            None,
            None,
            vec![],
            NodeHandoff {
                id: format!("handoff-{id}"),
                source: origin("laptop"),
                destination: Some("vps".into()),
                checkpoint_commit_group_ids: vec![],
                size_mib: Some(128),
                out_node_id: None,
            },
        );
        node.target_node_id = predecessor.map(str::to_string);
        node
    }
    fn incoming(id: &str, out: &BundleNode, host: &str) -> BundleNode {
        let mut payload = out.handoff.clone().unwrap();
        payload.out_node_id = Some(out.id.clone());
        let mut node = BundleNode::handoff_in(
            id.into(),
            "2026-09-04T00:00:00Z".into(),
            None,
            None,
            vec![],
            payload,
        );
        node.origin = Some(origin(host));
        node
    }
    #[test]
    fn handoff_location_follows_causality_despite_order_and_clock_skew() {
        let mut bundle = ChangeGroup::new("bundle".into(), "test".into(), "now".into());
        assert!(bundle.handoff_location().is_none());
        let out = outgoing("out", None);
        bundle.nodes.push(out.clone());
        assert_eq!(
            bundle.handoff_location().unwrap().state,
            HandoffLocationState::Pending
        );
        let accepted = incoming("in", &out, "vps");
        bundle.nodes.insert(0, accepted);
        let location = bundle.handoff_location().unwrap();
        assert_eq!(location.state, HandoffLocationState::Active);
        assert_eq!(location.label, "vps");
        let returning = outgoing("return-out", Some("in"));
        let returned = incoming("return-in", &returning, "laptop");
        bundle.nodes.insert(0, returned);
        bundle.nodes.insert(0, returning);
        assert_eq!(bundle.handoff_location().unwrap().label, "laptop");
    }
    #[test]
    fn competing_acceptances_are_a_conflict_even_after_one_moves_again() {
        let out = outgoing("out", None);
        let mut bundle = ChangeGroup::new("bundle".into(), "test".into(), "now".into());
        bundle.nodes.extend([
            out.clone(),
            incoming("in-a", &out, "vps-a"),
            incoming("in-b", &out, "vps-b"),
        ]);
        assert_eq!(
            bundle.handoff_location().unwrap().state,
            HandoffLocationState::Conflict
        );
        bundle.nodes.push(outgoing("return", Some("in-a")));
        assert_eq!(
            bundle.handoff_location().unwrap().state,
            HandoffLocationState::Conflict
        );
    }
    #[test]
    fn origin_is_additive_and_checkpoint_references_normal_commit_group() {
        let node: BundleNode = serde_json::from_value(
            serde_json::json!({"id":"old","type":"checkpoint","createdAt":"then","message":"old"}),
        )
        .unwrap();
        assert!(node.origin.is_none());
        assert!(node.handoff.is_none());
        let checkpoint = BundleNode::checkpoint(
            "cp".into(),
            "now".into(),
            "saved".into(),
            vec!["repo".into()],
            "kg".into(),
        );
        assert_eq!(checkpoint.commit_group_id.as_deref(), Some("kg"));
        assert!(!checkpoint.origin.unwrap().platform.is_empty());
        let encoded = serde_json::to_value(outgoing("out", None)).unwrap();
        assert_eq!(encoded["handoff"]["sizeMib"], 128);
        assert_eq!(encoded["handoff"]["source"]["environmentId"], "laptop");
    }
    #[test]
    fn handoff_payload_matches_published_schema() {
        let mut bundle = ChangeGroup::new("bundle".into(), "test".into(), "now".into());
        let out = outgoing("out", None);
        bundle
            .nodes
            .extend([out.clone(), incoming("in", &out, "vps")]);
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../schemas/bundle.schema.json")).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let value = serde_json::to_value(bundle).unwrap();
        assert!(validator.is_valid(&value));
        let mut invalid = value;
        invalid["nodes"][1]["handoff"]["sizeMib"] = serde_json::json!(-1);
        assert!(!validator.is_valid(&invalid));
    }
}

#[cfg(test)]
mod sync_target_tests {
    use super::*;

    fn bundle() -> ChangeGroup {
        ChangeGroup::new(
            "venue-capacity".into(),
            "venue capacity".into(),
            "2026-01-01T00:00:00Z".into(),
        )
    }

    #[test]
    fn web_url_serializes_camel_case_and_stays_optional() {
        let mut group = bundle();
        assert!(group.record_sync_target_with_web_url(
            "hosted",
            "rb-1",
            "https://sync.example.test/",
            Some("https://app.example.test/bundles/rb-1"),
            None,
        ));
        let encoded = serde_json::to_value(&group).unwrap();
        assert_eq!(
            encoded["syncTargets"][0]["webUrl"],
            serde_json::json!("https://app.example.test/bundles/rb-1")
        );
        // The api URL keeps its normalized trailing-slash-free form.
        assert_eq!(
            encoded["syncTargets"][0]["apiUrl"],
            serde_json::json!("https://sync.example.test")
        );

        // An older artifact without webUrl decodes to None, and one that
        // carries it round-trips.
        let without: ChangeGroup = serde_json::from_value(serde_json::json!({
            "schemaVersion": "0.1",
            "kind": "ChangeGroup",
            "id": "venue-capacity",
            "title": "venue capacity",
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "repos": [],
            "commitGroups": [],
            "nodes": [],
            "syncTargets": [{
                "remote": "hosted",
                "bundleId": "rb-1",
                "apiUrl": "https://sync.example.test",
            }],
        }))
        .unwrap();
        assert_eq!(without.sync_targets[0].web_url, None);
        let round: ChangeGroup = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            round.sync_targets[0].web_url.as_deref(),
            Some("https://app.example.test/bundles/rb-1")
        );
    }

    #[test]
    fn a_response_without_web_url_retains_the_known_one() {
        let mut group = bundle();
        assert!(group.record_sync_target_with_web_url(
            "hosted",
            "rb-1",
            "https://sync.example.test",
            Some("https://app.example.test/bundles/rb-1"),
            None,
        ));
        // An older server answers the next upsert without a URL: identity
        // unchanged, so the known URL survives.
        assert!(!group.record_sync_target_with_web_url(
            "hosted",
            "rb-1",
            "https://sync.example.test",
            None,
            None,
        ));
        assert_eq!(
            group.sync_targets[0].web_url.as_deref(),
            Some("https://app.example.test/bundles/rb-1")
        );
        // The plain identity-only recording keeps it too.
        assert!(!group.record_sync_target("hosted", "rb-1", "https://sync.example.test"));
        assert_eq!(
            group.sync_targets[0].web_url.as_deref(),
            Some("https://app.example.test/bundles/rb-1")
        );
    }

    #[test]
    fn a_changed_hosted_identity_never_carries_a_stale_url() {
        let mut group = bundle();
        assert!(group.record_sync_target_with_web_url(
            "hosted",
            "rb-1",
            "https://sync.example.test",
            Some("https://app.example.test/bundles/rb-1"),
            None,
        ));
        // Same remote name, different hosted bundle: the old URL described a
        // different bundle record and must not survive.
        assert!(group.record_sync_target_with_web_url(
            "hosted",
            "rb-2",
            "https://sync.example.test",
            None,
            None,
        ));
        assert_eq!(group.sync_targets[0].web_url, None);

        // A changed API URL is a different hosted identity the same way.
        assert!(group.record_sync_target_with_web_url(
            "hosted",
            "rb-2",
            "https://other.example.test",
            Some("https://other.example.test/bundles/rb-2"),
            None,
        ));
        assert!(group.record_sync_target_with_web_url(
            "hosted",
            "rb-2",
            "https://third.example.test",
            None,
            None,
        ));
        assert_eq!(group.sync_targets[0].web_url, None);
    }

    #[test]
    fn a_new_url_replaces_the_previous_one() {
        let mut group = bundle();
        assert!(group.record_sync_target_with_web_url(
            "hosted",
            "rb-1",
            "https://sync.example.test",
            Some("https://app.example.test/bundles/rb-1"),
            None,
        ));
        assert!(group.record_sync_target_with_web_url(
            "hosted",
            "rb-1",
            "https://sync.example.test",
            Some("https://app.example.test/bundles/rb-1?v=2"),
            None,
        ));
        assert_eq!(group.sync_targets.len(), 1);
        assert_eq!(
            group.sync_targets[0].web_url.as_deref(),
            Some("https://app.example.test/bundles/rb-1?v=2")
        );
    }

    fn local_with_cached_url(bundle_id: &str, api: &str) -> ChangeGroup {
        let mut group = bundle();
        group.record_sync_target_with_web_url(
            "hosted",
            bundle_id,
            api,
            Some("https://app.example.test/bundles/cached"),
            Some("hash-old"),
        );
        group
    }

    fn incoming_remote_copy(bundle_id: &str, api: &str) -> ChangeGroup {
        // The remote payload's own sync target never learned a URL.
        let mut group = bundle();
        group.record_sync_target_with_artifact("hosted", bundle_id, api, Some("hash-old"));
        group
    }

    #[test]
    fn a_replacement_pull_keeps_the_cached_url_for_the_same_identity() {
        let previous = local_with_cached_url("rb-1", "https://sync.example.test");
        let mut incoming = incoming_remote_copy("rb-1", "https://sync.example.test");
        // The pull's record call with no server-reported URL keeps nothing
        // (the incoming copy has no URL to retain), and the previous local
        // artifact fills the gap.
        incoming.inherit_local_sync_targets(&previous);
        assert_eq!(
            incoming.sync_targets[0].web_url.as_deref(),
            Some("https://app.example.test/bundles/cached")
        );
    }

    #[test]
    fn a_replacement_pull_keeps_targets_for_remotes_the_incoming_copy_does_not_name() {
        let mut previous = local_with_cached_url("rb-1", "https://sync.example.test");
        previous.record_sync_target_with_artifact(
            "mirror",
            "rb-9",
            "https://mirror.example.test",
            Some("hash-mirror"),
        );
        let mut incoming = incoming_remote_copy("rb-1", "https://sync.example.test");
        incoming.inherit_local_sync_targets(&previous);
        assert_eq!(incoming.sync_targets.len(), 2);
        assert_eq!(incoming.synced_artifact_hash("hosted"), Some("hash-old"));
        assert_eq!(incoming.synced_artifact_hash("mirror"), Some("hash-mirror"));
    }

    #[test]
    fn inheritance_refuses_changed_identities_and_reported_urls() {
        let previous = local_with_cached_url("rb-1", "https://sync.example.test");

        // Different hosted bundle id: no inheritance.
        let mut incoming = incoming_remote_copy("rb-2", "https://sync.example.test");
        incoming.inherit_local_sync_targets(&previous);
        assert_eq!(incoming.sync_targets[0].web_url, None);

        // Different API URL: a different hosted record the same way.
        let mut incoming = incoming_remote_copy("rb-1", "https://other.example.test");
        incoming.inherit_local_sync_targets(&previous);
        assert_eq!(incoming.sync_targets[0].web_url, None);

        // A URL the incoming copy already carries is never replaced.
        let mut incoming = incoming_remote_copy("rb-1", "https://sync.example.test");
        incoming.sync_targets[0].web_url =
            Some("https://app.example.test/bundles/fresh".to_string());
        incoming.inherit_local_sync_targets(&previous);
        assert_eq!(
            incoming.sync_targets[0].web_url.as_deref(),
            Some("https://app.example.test/bundles/fresh")
        );
    }

    #[test]
    fn a_ledger_merge_fills_a_missing_local_url_from_the_remote_copy() {
        let local = incoming_remote_copy("rb-1", "https://sync.example.test");
        let mut remote = incoming_remote_copy("rb-1", "https://sync.example.test");
        remote.sync_targets[0].web_url =
            Some("https://app.example.test/bundles/remote-known".to_string());

        let merged = merge_ledgers(&local, &remote, "2026-01-02T00:00:00Z".into());
        assert_eq!(
            merged.sync_targets[0].web_url.as_deref(),
            Some("https://app.example.test/bundles/remote-known")
        );

        // Same remote name but a different bundle id keeps the local target
        // untouched — no cross-identity inheritance.
        let mut other_id = incoming_remote_copy("rb-9", "https://sync.example.test");
        other_id.sync_targets[0].web_url =
            Some("https://app.example.test/bundles/other".to_string());
        let merged = merge_ledgers(&local, &other_id, "2026-01-02T00:00:00Z".into());
        assert_eq!(merged.sync_targets[0].web_url, None);
    }
}

fn contribution_remote<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = String::deserialize(d)?;
    if value.trim().is_empty() {
        return Err(serde::de::Error::custom("empty contribution remote"));
    }
    Ok(Some(value))
}

/// Preserve extension fields across typed bundle updates. Known fields still
/// follow the new model (including deliberate removals); identified array
/// entries retain their own extensions across reorder, append and removal.
pub(crate) fn preserve_bundle_extensions(
    original: &serde_json::Value,
    updated: serde_json::Value,
) -> serde_json::Result<serde_json::Value> {
    use serde_json::Value;
    fn identity(value: &Value) -> Option<Value> {
        if value["id"].is_string() {
            return Some(serde_json::json!(["id", value["id"]]));
        }
        if value["repoId"].is_string() {
            return Some(serde_json::json!([
                "repoId",
                value["repoId"],
                value.get("url"),
                value.get("sha")
            ]));
        }
        None
    }
    fn preserve(original: &Value, known: &Value, updated: &mut Value) {
        match (original, known, updated) {
            (Value::Object(original), Value::Object(known), Value::Object(updated)) => {
                for (key, value) in original {
                    match known.get(key) {
                        None => {
                            updated.entry(key.clone()).or_insert_with(|| value.clone());
                        }
                        Some(known) => {
                            if let Some(updated) = updated.get_mut(key) {
                                preserve(value, known, updated);
                            }
                        }
                    }
                }
            }
            (Value::Array(original), Value::Array(known), Value::Array(updated)) => {
                for (index, updated) in updated.iter_mut().enumerate() {
                    let id = identity(updated);
                    let find = |values: &[Value]| match &id {
                        Some(id) => values.iter().position(|v| identity(v).as_ref() == Some(id)),
                        None => (index < values.len()).then_some(index),
                    };
                    if let (Some(old), Some(typed)) = (find(original), find(known)) {
                        preserve(&original[old], &known[typed], updated);
                    }
                }
            }
            _ => {}
        }
    }
    let typed: ChangeGroup = serde_json::from_value(original.clone())?;
    let known = serde_json::to_value(typed)?;
    let mut updated = updated;
    preserve(original, &known, &mut updated);
    Ok(updated)
}

#[cfg(test)]
mod landing_record_extension_tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn landing_record_extension_overlay_matches_ids_and_honors_known_removals() {
        let mut original = serde_json::to_value(ChangeGroup::new(
            "sample".into(),
            "Synthetic bundle".into(),
            "2026-01-01T00:00:00Z".into(),
        ))
        .unwrap();
        original["repos"] = json!([
            {"id":"api","path":"api","baseBranch":"main","worktreePath":"old","headSha":"old-head","custom":{"owner":"api"}},
            {"id":"web","path":"web","baseBranch":"main","custom":{"owner":"web"}}
        ]);
        original["nodes"][0]["custom"] = json!({"owner":"created"});
        original["nodes"].as_array_mut().unwrap().push(json!({"id":"checkpoint","type":"checkpoint","createdAt":"2026-01-01T00:00:00Z","message":"Original","custom":{"owner":"checkpoint"}}));
        let mut typed: ChangeGroup = serde_json::from_value(original.clone()).unwrap();
        typed.repos[0].worktree_path = None;
        typed.repos[0].head_sha = None;
        typed.repos.reverse();
        typed.nodes.reverse();
        typed.nodes.push(BundleNode::feature_archived(
            "archive".into(),
            "2026-01-02T00:00:00Z".into(),
            None,
        ));
        let result =
            preserve_bundle_extensions(&original, serde_json::to_value(typed).unwrap()).unwrap();
        assert_eq!(result["repos"][0]["custom"], json!({"owner":"web"}));
        assert_eq!(result["repos"][1]["custom"], json!({"owner":"api"}));
        assert!(result["repos"][1]["worktreePath"].is_null());
        assert!(result["repos"][1].get("headSha").is_none());
        assert_eq!(result["nodes"][0]["custom"], json!({"owner":"checkpoint"}));
        assert_eq!(result["nodes"][1]["custom"], json!({"owner":"created"}));
        assert!(result["nodes"][2].get("custom").is_none());
        assert_eq!(result["nodes"][2]["id"], Value::String("archive".into()));
    }
}
