//! Writing what a sync remote taught us back onto local bundle artifacts.
//! Network work runs on a snapshot; the result is applied to the bundle file
//! as it is when the work ends, under the bundle lock, so a commit made in the
//! meantime is never overwritten.

use crate::model::ChangeGroup;
use crate::store::{acquire_named_lock, bundle_path, read_json, try_named_lock, write_json};
use crate::store::{save_active_bundle, ActiveBundle};
use anyhow::Result;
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
