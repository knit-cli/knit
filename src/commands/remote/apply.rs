//! Writing what a sync remote taught us back onto local bundle artifacts.
//! Network work runs on a snapshot; the result is applied to the bundle file
//! as it is when the work ends, under the bundle lock, so a commit made in the
//! meantime is never overwritten.

use super::client::{
    ensure_remote_bundle_fast_forward, localize_bundle, prepare_feature_branches, FetchedBranches,
};
use crate::commands::bundle::{bundle_state, BundleStatus};
use crate::model::{ledger_relation, merge_ledgers, ChangeGroup, KnitProject, LedgerRelation};
use crate::output as out;
use crate::store::{acquire_named_lock, bundle_path, read_json, try_named_lock, write_json};
use crate::store::{save_active_bundle, ActiveBundle, KnitLock};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use std::path::Path;

/// The hosted identity and artifact a push or pull reconciled a bundle with.
pub(super) struct SyncReceipt<'a> {
    pub(super) remote_name: &'a str,
    pub(super) remote_bundle_id: &'a str,
    pub(super) api_url: &'a str,
    pub(super) web_url: Option<&'a str>,
    pub(super) artifact_hash: Option<&'a str>,
    /// [`pushed_content_hash`] of what was pushed as `artifact_hash`.
    pub(super) content_hash: Option<&'a str>,
}

impl SyncReceipt<'_> {
    /// Record the receipt on `bundle`; returns whether it changed.
    pub(super) fn apply(&self, bundle: &mut ChangeGroup) -> bool {
        let mut changed = false;
        // A hash recorded for another hosted record is no lease for this one.
        for target in bundle.sync_targets.iter_mut().filter(|target| {
            target.remote == self.remote_name
                && (target.bundle_id != self.remote_bundle_id
                    || target.api_url.trim_end_matches('/') != self.api_url.trim_end_matches('/'))
        }) {
            changed |= target.artifact_hash.take().is_some();
            target.content_hash = None;
        }
        changed |= bundle.record_sync_target_with_web_url(
            self.remote_name,
            self.remote_bundle_id,
            self.api_url,
            self.web_url,
            self.artifact_hash,
        );
        if let (Some(hash), Some(target)) = (
            self.content_hash,
            bundle
                .sync_targets
                .iter_mut()
                .find(|target| target.remote == self.remote_name),
        ) {
            changed |= target.content_hash.as_deref() != Some(hash);
            target.content_hash = Some(hash.to_string());
        }
        changed
    }
}

/// The artifact a push sends: the bundle without this workspace's sync
/// targets, which only mean something here.
pub(super) fn pushed_artifact(bundle: &ChangeGroup) -> ChangeGroup {
    let mut shared = bundle.clone();
    shared.sync_targets.clear();
    shared
}

pub(super) fn pushed_content_hash(bundle: &ChangeGroup) -> Result<String> {
    Ok(super::landing::document_hash(&serde_json::to_value(
        pushed_artifact(bundle),
    )?))
}

/// Whether `remote` already holds exactly what a push of `bundle` would send.
pub(super) fn already_pushed(bundle: &ChangeGroup, remote: &str, api_url: &str) -> Result<bool> {
    let Some(target) = bundle.sync_targets.iter().find(|target| {
        target.remote == remote
            && target.api_url.trim_end_matches('/') == api_url.trim_end_matches('/')
            && target.artifact_hash.is_some()
    }) else {
        return Ok(false);
    };
    Ok(target.content_hash.as_deref() == Some(pushed_content_hash(bundle)?.as_str()))
}

/// Lock the bundle, re-read it, record `receipt` on that fresh copy and write
/// it. Returns the bundle as saved.
pub(super) fn record_sync_target_locked(
    root: &Path,
    bundle_id: &str,
    receipt: &SyncReceipt,
) -> Result<ChangeGroup> {
    let _lock = acquire_named_lock(root, bundle_id)?;
    write_receipt(root, bundle_id, receipt)
}

fn write_receipt(root: &Path, bundle_id: &str, receipt: &SyncReceipt) -> Result<ChangeGroup> {
    let path = bundle_path(root, bundle_id);
    let mut bundle: ChangeGroup = read_json(&path)?;
    if receipt.apply(&mut bundle) {
        write_json(&path, &bundle)?;
        crate::history::record_bundle_history(root, &bundle)?;
    }
    Ok(bundle)
}

/// Record `receipt` for a bundle a command already has in memory. A caller
/// that loaded it for update owns the file; otherwise the receipt goes onto a
/// fresh copy, and when another holder (possibly this very command) has the
/// lock it stays in memory only: a missing receipt costs one redundant push
/// later, an overwrite would lose work.
pub(super) fn record_sync_target_for_active(
    active: &mut ActiveBundle,
    receipt: &SyncReceipt,
) -> Result<()> {
    let changed = receipt.apply(&mut active.bundle);
    if active.holds_lock() {
        if changed {
            save_active_bundle(active)?;
        }
        return Ok(());
    }
    if !bundle_path(&active.root, &active.bundle.id).exists() {
        return Ok(());
    }
    if let Some(_lock) = try_named_lock(&active.root, &active.bundle.id)? {
        write_receipt(&active.root, &active.bundle.id, receipt)?;
    }
    Ok(())
}

/// How the local artifact of a bundle stands against the remote one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Relation {
    /// Another Knit command holds the bundle.
    Busy,
    /// There is no local artifact.
    Missing,
    /// There is no local artifact because this workspace deleted the bundle.
    DeletedHere,
    /// The local artifact was last reconciled with this very remote artifact,
    /// so its payload is not downloaded.
    Synced,
    /// The remote artifact is not the one last reconciled; only its payload can tell more.
    NeedsPayload,
    Equal,
    LocalAhead,
    RemoteAhead,
    /// The remote is ahead and has archived a bundle that is open here.
    RemoteClosed,
    Diverged,
}

/// What a flow lets [`apply_remote_artifact`] do.
#[derive(Default)]
pub(super) struct ApplyPolicy<'a> {
    pub(super) wait_for_lock: bool,
    pub(super) create_missing: bool,
    pub(super) merge_diverged: bool,
    /// Take the remote ledger into a finished local bundle, merging diverged
    /// ledgers; an open one is left as it is.
    pub(super) merge_finished: bool,
    pub(super) stop_on_divergence: bool,
    /// Feature branches this pull fetched. When set, the remote heads must
    /// fast-forward the local ones before the ledger is replaced or merged.
    pub(super) fetched: Option<&'a FetchedBranches>,
}

/// What [`apply_remote_artifact`] found and did.
pub(super) struct Applied {
    pub(super) relation: Relation,
    /// The local artifact took the remote ledger: created, replaced or merged.
    pub(super) took_remote: bool,
    /// The local artifact as saved, when there is one.
    pub(super) bundle: Option<ChangeGroup>,
    /// The bundle lock, held for the flow's checkout work until dropped.
    pub(super) lock: Option<KnitLock>,
}

/// Compare the local artifact of `bundle_id` with the remote one under the
/// bundle lock, then record, create, replace, merge or keep it as `policy`
/// allows. Without `payload` the decision stops at
/// [`Relation::NeedsPayload`] unless the recorded hash already settles it.
pub(super) fn apply_remote_artifact(
    root: &Path,
    bundle_id: &str,
    project: &KnitProject,
    receipt: &SyncReceipt,
    payload: Option<ChangeGroup>,
    policy: &ApplyPolicy,
) -> Result<Applied> {
    let lock = if policy.wait_for_lock {
        acquire_named_lock(root, bundle_id)?
    } else {
        let Some(lock) = try_named_lock(root, bundle_id)? else {
            // The holder's copy may already match the remote; then nothing would be written.
            let synced = read_json::<ChangeGroup>(&bundle_path(root, bundle_id))
                .ok()
                .filter(|local| {
                    payload.is_none()
                        && classify(root, bundle_id, Some(local), receipt, None, false)
                            == Relation::Synced
                });
            return Ok(Applied {
                relation: if synced.is_some() {
                    Relation::Synced
                } else {
                    Relation::Busy
                },
                took_remote: false,
                bundle: synced,
                lock: None,
            });
        };
        lock
    };
    let path = bundle_path(root, bundle_id);
    let local: Option<ChangeGroup> = if path.exists() {
        Some(
            read_json(&path)
                .with_context(|| format!("failed to read local bundle `{bundle_id}`"))?,
        )
    } else {
        None
    };
    let mut applied = apply_locked(root, bundle_id, local, project, receipt, payload, policy)?;
    applied.lock = Some(lock);
    Ok(applied)
}

/// [`apply_remote_artifact`] for a caller that already holds the bundle lock
/// and has `local` as the bundle stands under it.
pub(super) fn apply_remote_artifact_held(
    root: &Path,
    local: ChangeGroup,
    project: &KnitProject,
    receipt: &SyncReceipt,
    payload: Option<ChangeGroup>,
    policy: &ApplyPolicy,
) -> Result<Applied> {
    let bundle_id = local.id.clone();
    apply_locked(
        root,
        &bundle_id,
        Some(local),
        project,
        receipt,
        payload,
        policy,
    )
}

fn apply_locked(
    root: &Path,
    bundle_id: &str,
    local: Option<ChangeGroup>,
    project: &KnitProject,
    receipt: &SyncReceipt,
    payload: Option<ChangeGroup>,
    policy: &ApplyPolicy,
) -> Result<Applied> {
    let path = bundle_path(root, bundle_id);
    let relation = classify(
        root,
        bundle_id,
        local.as_ref(),
        receipt,
        payload.as_ref(),
        policy.create_missing,
    );
    let mut applied = Applied {
        relation,
        took_remote: false,
        bundle: None,
        lock: None,
    };
    let (mut local, remote) = match (local, payload) {
        (None, Some(remote)) if relation == Relation::Missing && policy.create_missing => {
            let mut created = localize_bundle(remote, project)?;
            receipt.apply(&mut created);
            write_json(&path, &created)?;
            applied.took_remote = true;
            applied.bundle = Some(created);
            return Ok(applied);
        }
        (Some(local), Some(remote))
            if !policy.merge_finished || bundle_state(&local) != BundleStatus::Open =>
        {
            (local, remote)
        }
        (local, _) => {
            applied.bundle = local;
            return Ok(applied);
        }
    };
    match relation {
        // The downloaded artifact is an accepted base for the next
        // force-with-lease push even when the local ledger already has it.
        Relation::Equal | Relation::LocalAhead if receipt.apply(&mut local) => {
            write_json(&path, &local)?;
        }
        Relation::Diverged if policy.stop_on_divergence => bail!(
            "Local and remote ledgers diverged; run `knit --bundle {bundle_id} pull --merge` in {} and retry handoff in.",
            root.display()
        ),
        Relation::Diverged if policy.merge_diverged || policy.merge_finished => {
            let remote = localize_bundle(remote, project)?;
            if let Some(fetched) = policy.fetched {
                prepare_feature_branches(&remote, Some(fetched))?;
            }
            crate::contribution::compatible(&local, &remote)?;
            local = merge_ledgers(&local, &remote, now_iso());
            receipt.apply(&mut local);
            write_json(&path, &local)?;
            applied.took_remote = true;
        }
        Relation::RemoteAhead | Relation::RemoteClosed => {
            let mut replaced = localize_bundle(remote, project)?;
            // Localizing drops checkout recordings, which are per machine;
            // keep this workspace's so its worktrees stay known.
            for repo in &mut replaced.repos {
                repo.worktree_path = local
                    .repos
                    .iter()
                    .find(|local_repo| local_repo.id == repo.id)
                    .and_then(|local_repo| local_repo.worktree_path.clone());
            }
            receipt.apply(&mut replaced);
            replaced.inherit_local_sync_targets(&local);
            if let Some(fetched) = policy.fetched {
                prepare_feature_branches(&replaced, Some(fetched))?;
                ensure_remote_bundle_fast_forward(&local, &replaced)?;
            }
            write_json(&path, &replaced)?;
            applied.took_remote = true;
            local = replaced;
        }
        _ => {}
    }
    applied.bundle = Some(local);
    Ok(applied)
}

fn classify(
    root: &Path,
    bundle_id: &str,
    local: Option<&ChangeGroup>,
    receipt: &SyncReceipt,
    payload: Option<&ChangeGroup>,
    create_missing: bool,
) -> Relation {
    let Some(local) = local else {
        if !create_missing {
            return Relation::Missing;
        }
        // The remote can still list a bundle deleted here as open: the
        // delete-time remote archive is best-effort.
        if root
            .join(".knit/deleted/bundles")
            .join(format!("{bundle_id}.bundle.json"))
            .exists()
        {
            return Relation::DeletedHere;
        }
        return if payload.is_some() {
            Relation::Missing
        } else {
            Relation::NeedsPayload
        };
    };
    let Some(remote) = payload else {
        if receipt.artifact_hash.is_some()
            && local.synced_artifact_hash(receipt.remote_name) == receipt.artifact_hash
        {
            return Relation::Synced;
        }
        return Relation::NeedsPayload;
    };
    match ledger_relation(&local.node_id_sequence(), &remote.node_id_sequence()) {
        LedgerRelation::Equal => Relation::Equal,
        LedgerRelation::LocalAhead => Relation::LocalAhead,
        LedgerRelation::Diverged => Relation::Diverged,
        LedgerRelation::RemoteAhead
            if bundle_state(local) == BundleStatus::Open
                && bundle_state(remote) == BundleStatus::Archived =>
        {
            Relation::RemoteClosed
        }
        LedgerRelation::RemoteAhead => Relation::RemoteAhead,
    }
}

/// What to tell someone who pulls a bundle this workspace deleted.
pub(super) fn deleted_here(bundle_id: &str) -> String {
    format!(
        "Bundle `{bundle_id}` was deleted in this workspace. To bring it back, move .knit/deleted/bundles/{bundle_id}.bundle.json to .knit/bundles/ and pull again."
    )
}

/// The status phrase every pull flow prints for `applied`.
pub(super) fn describe(applied: &Applied) -> String {
    match applied.relation {
        Relation::Busy => "busy, skipped",
        Relation::Missing if applied.took_remote => "new",
        Relation::Missing => "no local bundle artifact",
        Relation::DeletedHere => "deleted in this workspace",
        Relation::NeedsPayload => "remote artifact not downloaded",
        Relation::Synced | Relation::Equal => "up to date",
        Relation::LocalAhead => "local ahead of remote",
        Relation::RemoteAhead => "updated",
        Relation::RemoteClosed => "updated, archived remotely",
        Relation::Diverged if applied.took_remote => "merged ledgers",
        Relation::Diverged => {
            return applied.bundle.as_ref().map_or_else(
                || "local and remote ledgers have diverged".to_string(),
                super::divergence_message,
            )
        }
    }
    .to_string()
}

/// [`describe`] coloured for a terminal line.
pub(super) fn describe_styled(applied: &Applied) -> String {
    let text = describe(applied);
    if applied.took_remote {
        out::movement(&text)
    } else if applied.relation == Relation::Diverged {
        out::warn(text)
    } else {
        out::muted(text)
    }
}

/// The stable name of `applied` in JSON documents.
pub(super) fn artifact_state(applied: &Applied) -> &'static str {
    match applied.relation {
        Relation::Busy => "busy",
        Relation::Missing if applied.took_remote => "created",
        Relation::Missing => "missing",
        Relation::DeletedHere => "deletedHere",
        Relation::NeedsPayload => "notDownloaded",
        Relation::Synced | Relation::Equal => "upToDate",
        Relation::LocalAhead => "localAhead",
        Relation::RemoteAhead | Relation::RemoteClosed => "updated",
        Relation::Diverged if applied.took_remote => "merged",
        Relation::Diverged => "diverged",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BundleState, KnitProject};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    const ID: &str = "feature";

    /// Removed when dropped, which is after the locks a test still holds on it.
    struct Scratch(PathBuf);

    impl std::ops::Deref for Scratch {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn workspace() -> Scratch {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("knit-apply-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(root.join(".knit/bundles")).unwrap();
        Scratch(root)
    }

    fn project() -> KnitProject {
        let mut project = KnitProject::new("demo".into(), "2026-01-01T00:00:00Z".into());
        project.repos.push(
            serde_json::from_value(serde_json::json!({
                "id": "backend", "path": "/src/backend", "baseBranch": "main"
            }))
            .unwrap(),
        );
        project
    }

    /// The bundle with the shared creation node plus `extra` nodes.
    fn bundle(extra: &[&str]) -> ChangeGroup {
        let mut bundle =
            ChangeGroup::new(ID.into(), "Feature".into(), "2026-01-01T00:00:00Z".into());
        bundle.nodes[0].id = "created".into();
        bundle.project_id = Some("demo".into());
        bundle.repos.push(
            serde_json::from_value(serde_json::json!({
                "id": "backend", "path": "/src/backend", "baseBranch": "main",
                "featureBranch": "knit/feature"
            }))
            .unwrap(),
        );
        for id in extra {
            bundle.nodes.push(
                serde_json::from_value(serde_json::json!({
                    "id": id, "type": "checkpoint", "createdAt": "2026-01-02T00:00:00Z"
                }))
                .unwrap(),
            );
        }
        bundle
    }

    fn local_with_worktree(extra: &[&str]) -> ChangeGroup {
        let mut local = bundle(extra);
        local.repos[0].worktree_path = Some(".knit/worktrees/feature/backend".into());
        local
    }

    fn receipt(hash: &str) -> SyncReceipt<'_> {
        SyncReceipt {
            remote_name: "hosted",
            remote_bundle_id: "rb-1",
            api_url: "https://sync.example.test/api",
            web_url: None,
            artifact_hash: Some(hash),
            content_hash: None,
        }
    }

    fn waiting() -> ApplyPolicy<'static> {
        ApplyPolicy {
            wait_for_lock: true,
            ..ApplyPolicy::default()
        }
    }

    fn save(root: &Path, bundle: &ChangeGroup) {
        write_json(&bundle_path(root, ID), bundle).unwrap();
    }

    fn saved(root: &Path) -> Option<ChangeGroup> {
        let path = bundle_path(root, ID);
        path.exists().then(|| read_json(&path).unwrap())
    }

    fn nodes(bundle: &ChangeGroup) -> Vec<String> {
        let mut ids = bundle.node_id_sequence();
        ids.sort();
        ids
    }

    fn apply(
        root: &Path,
        hash: &str,
        payload: Option<ChangeGroup>,
        policy: &ApplyPolicy,
    ) -> Applied {
        apply_remote_artifact(root, ID, &project(), &receipt(hash), payload, policy).unwrap()
    }

    #[test]
    fn missing_local_is_left_alone_unless_the_flow_creates_it() {
        let root = workspace();
        let applied = apply(&root, "h1", Some(bundle(&["a"])), &waiting());
        assert_eq!(applied.relation, Relation::Missing);
        assert!(!applied.took_remote);
        assert!(saved(&root).is_none());
        assert_eq!(describe(&applied), "no local bundle artifact");
    }

    #[test]
    fn missing_local_needs_the_payload_before_it_is_created() {
        let root = workspace();
        let policy = ApplyPolicy {
            create_missing: true,
            ..waiting()
        };
        let applied = apply(&root, "h1", None, &policy);
        assert_eq!(applied.relation, Relation::NeedsPayload);
        assert!(saved(&root).is_none());
        drop(applied);

        let applied = apply(&root, "h1", Some(bundle(&["a"])), &policy);
        assert_eq!(applied.relation, Relation::Missing);
        assert!(applied.took_remote);
        assert_eq!(describe(&applied), "new");
        assert_eq!(artifact_state(&applied), "created");
        let created = saved(&root).unwrap();
        assert_eq!(nodes(&created), ["a", "created"]);
        assert_eq!(created.synced_artifact_hash("hosted"), Some("h1"));
    }

    #[test]
    fn a_bundle_deleted_here_is_not_recreated() {
        let root = workspace();
        let deleted = root.join(".knit/deleted/bundles");
        std::fs::create_dir_all(&deleted).unwrap();
        write_json(&deleted.join("feature.bundle.json"), &bundle(&[])).unwrap();
        let policy = ApplyPolicy {
            create_missing: true,
            ..waiting()
        };
        let applied = apply(&root, "h1", Some(bundle(&["a"])), &policy);
        assert_eq!(applied.relation, Relation::DeletedHere);
        assert!(saved(&root).is_none());
    }

    #[test]
    fn a_recorded_hash_keeps_local_without_a_download() {
        let root = workspace();
        let mut local = bundle(&["a"]);
        receipt("h1").apply(&mut local);
        save(&root, &local);
        let before = std::fs::read(bundle_path(&root, ID)).unwrap();
        let applied = apply(&root, "h1", None, &waiting());
        assert_eq!(applied.relation, Relation::Synced);
        assert_eq!(describe(&applied), "up to date");
        assert!(applied.bundle.is_some());
        drop(applied);
        assert_eq!(std::fs::read(bundle_path(&root, ID)).unwrap(), before);

        let applied = apply(&root, "h2", None, &waiting());
        assert_eq!(applied.relation, Relation::NeedsPayload);
        assert_eq!(std::fs::read(bundle_path(&root, ID)).unwrap(), before);
    }

    #[test]
    fn equal_and_local_ahead_keep_local_and_record_the_receipt() {
        for (local_nodes, relation) in [
            (&["a"][..], Relation::Equal),
            (&["a", "local"][..], Relation::LocalAhead),
        ] {
            let root = workspace();
            let local = local_with_worktree(local_nodes);
            save(&root, &local);
            let applied = apply(&root, "h1", Some(bundle(&["a"])), &waiting());
            assert_eq!(applied.relation, relation);
            assert!(!applied.took_remote);
            let kept = saved(&root).unwrap();
            assert_eq!(nodes(&kept), nodes(&local));
            assert_eq!(
                serde_json::to_value(&kept.repos).unwrap(),
                serde_json::to_value(&local.repos).unwrap()
            );
            assert_eq!(kept.synced_artifact_hash("hosted"), Some("h1"));
        }
    }

    #[test]
    fn remote_ahead_replaces_local_and_keeps_its_checkouts() {
        let root = workspace();
        save(&root, &local_with_worktree(&["a"]));
        let applied = apply(&root, "h1", Some(bundle(&["a", "b"])), &waiting());
        assert_eq!(applied.relation, Relation::RemoteAhead);
        assert!(applied.took_remote);
        assert_eq!(describe(&applied), "updated");
        let replaced = saved(&root).unwrap();
        assert_eq!(nodes(&replaced), ["a", "b", "created"]);
        assert_eq!(
            replaced.repos[0].worktree_path.as_deref(),
            Some(".knit/worktrees/feature/backend")
        );
        assert_eq!(replaced.synced_artifact_hash("hosted"), Some("h1"));
    }

    #[test]
    fn remote_ahead_that_archives_an_open_bundle_is_told_apart() {
        let root = workspace();
        save(&root, &local_with_worktree(&["a"]));
        let mut remote = bundle(&["a", "archive"]);
        remote.state = Some(BundleState::Archived);
        let applied = apply(&root, "h1", Some(remote), &waiting());
        assert_eq!(applied.relation, Relation::RemoteClosed);
        assert!(applied.took_remote);
        assert_eq!(saved(&root).unwrap().state, Some(BundleState::Archived));
    }

    #[test]
    fn diverged_ledgers_keep_local_without_a_receipt() {
        let root = workspace();
        save(&root, &local_with_worktree(&["local"]));
        let before = std::fs::read(bundle_path(&root, ID)).unwrap();
        let applied = apply(&root, "h1", Some(bundle(&["remote"])), &waiting());
        assert_eq!(applied.relation, Relation::Diverged);
        assert!(!applied.took_remote);
        assert!(describe(&applied).contains("diverged"));
        assert_eq!(std::fs::read(bundle_path(&root, ID)).unwrap(), before);
    }

    #[test]
    fn diverged_ledgers_stop_a_flow_that_cannot_merge() {
        let root = workspace();
        save(&root, &local_with_worktree(&["local"]));
        let before = std::fs::read(bundle_path(&root, ID)).unwrap();
        let policy = ApplyPolicy {
            stop_on_divergence: true,
            ..waiting()
        };
        let error = apply_remote_artifact(
            &root,
            ID,
            &project(),
            &receipt("h1"),
            Some(bundle(&["remote"])),
            &policy,
        )
        .err()
        .unwrap();
        assert!(format!("{error:#}").contains("pull --merge"), "{error:#}");
        assert_eq!(std::fs::read(bundle_path(&root, ID)).unwrap(), before);
    }

    #[test]
    fn diverged_ledgers_merge_when_the_flow_allows_it() {
        let root = workspace();
        save(&root, &local_with_worktree(&["local"]));
        let policy = ApplyPolicy {
            merge_diverged: true,
            ..waiting()
        };
        let applied = apply(&root, "h1", Some(bundle(&["remote"])), &policy);
        assert_eq!(applied.relation, Relation::Diverged);
        assert!(applied.took_remote);
        assert_eq!(describe(&applied), "merged ledgers");
        let merged = saved(&root).unwrap();
        assert_eq!(nodes(&merged), ["created", "local", "remote"]);
        assert_eq!(
            merged.repos[0].worktree_path.as_deref(),
            Some(".knit/worktrees/feature/backend")
        );
        assert_eq!(merged.synced_artifact_hash("hosted"), Some("h1"));
    }

    #[test]
    fn a_finished_bundle_takes_in_what_the_host_recorded() {
        let root = workspace();
        let mut local = local_with_worktree(&["landed", "archived-here"]);
        local.state = Some(BundleState::Archived);
        save(&root, &local);
        let policy = ApplyPolicy {
            merge_finished: true,
            ..ApplyPolicy::default()
        };
        let applied = apply_remote_artifact_held(
            &root,
            local,
            &project(),
            &receipt("h1"),
            Some(bundle(&["archived-on-host"])),
            &policy,
        )
        .unwrap();
        assert_eq!(applied.relation, Relation::Diverged);
        assert!(applied.took_remote);
        let merged = saved(&root).unwrap();
        assert_eq!(
            nodes(&merged),
            ["archived-here", "archived-on-host", "created", "landed"]
        );
        assert_eq!(merged.state, Some(BundleState::Archived));
        assert_eq!(merged.synced_artifact_hash("hosted"), Some("h1"));
    }

    #[test]
    fn an_open_bundle_takes_nothing_under_the_finished_policy() {
        for remote in [bundle(&["remote"]), bundle(&["local", "remote"])] {
            let root = workspace();
            save(&root, &local_with_worktree(&["local"]));
            let before = std::fs::read(bundle_path(&root, ID)).unwrap();
            let policy = ApplyPolicy {
                merge_finished: true,
                ..waiting()
            };
            let applied = apply(&root, "h1", Some(remote), &policy);
            assert!(!applied.took_remote);
            assert_eq!(std::fs::read(bundle_path(&root, ID)).unwrap(), before);
        }
    }

    #[test]
    fn a_held_bundle_is_busy_for_a_flow_that_does_not_wait() {
        let root = workspace();
        save(&root, &bundle(&["a"]));
        let before = std::fs::read(bundle_path(&root, ID)).unwrap();
        let held = acquire_named_lock(&root, ID).unwrap();
        let applied = apply(
            &root,
            "h1",
            Some(bundle(&["a", "b"])),
            &ApplyPolicy::default(),
        );
        assert_eq!(applied.relation, Relation::Busy);
        assert!(applied.lock.is_none());
        drop(held);
        assert_eq!(std::fs::read(bundle_path(&root, ID)).unwrap(), before);
    }

    #[test]
    fn a_held_bundle_that_already_matches_the_remote_is_up_to_date() {
        let root = workspace();
        let mut local = bundle(&["a"]);
        receipt("h1").apply(&mut local);
        save(&root, &local);
        let held = acquire_named_lock(&root, ID).unwrap();
        let same = apply(&root, "h1", None, &ApplyPolicy::default());
        assert_eq!(same.relation, Relation::Synced);
        assert!(same.lock.is_none());
        let newer = apply(&root, "h2", None, &ApplyPolicy::default());
        assert_eq!(newer.relation, Relation::Busy);
        drop(held);
    }

    #[test]
    fn a_pull_racing_a_local_write_reads_the_artifact_under_the_lock() {
        let root = workspace();
        save(&root, &bundle(&["a"]));
        let held = acquire_named_lock(&root, ID).unwrap();
        let (started, wait_started) = std::sync::mpsc::channel();
        let pull = {
            let root = root.to_path_buf();
            std::thread::spawn(move || {
                started.send(()).unwrap();
                let applied = apply(&root, "h1", Some(bundle(&["a", "b"])), &waiting());
                (applied.relation, applied.took_remote)
            })
        };
        wait_started.recv().unwrap();
        save(&root, &bundle(&["a", "local"]));
        drop(held);
        let (relation, took_remote) = pull.join().unwrap();
        assert_eq!(relation, Relation::Diverged);
        assert!(!took_remote);
        assert_eq!(nodes(&saved(&root).unwrap()), ["a", "created", "local"]);
    }
}
