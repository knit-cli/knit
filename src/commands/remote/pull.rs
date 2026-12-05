//! Pull recorded bundle state from a sync remote (one bundle or workspace
//! wide), list/fetch remote bundles, and delete remote bundle records.

use super::client::{
    configured_sync_remote_names, decode_bundle_payload, effective_workspace_config,
    ensure_remote_bundle_fast_forward, fast_forward_feature_checkouts, fetch_bundle_artifact,
    fetch_project_export, load_project_if_present, localize_bundle, prepare_feature_branches,
    request_json, resolve_export_bundle_payload, resolve_project_id, resolve_remote,
    resolve_sync_remote_name, resolve_token, with_first_available_remote,
};
use super::clone::{
    apply_membership_base_branches, clone_export_repositories, export_repo_forge_missing,
    export_repo_local_id, materialize_imported_bundle, project_repo_entry_from_export,
    FORGE_MISSING_REASON,
};
use super::credentials::NO_ACCESS_HINT;
use super::{
    print_json_error_envelope, RemoteBundle, RemoteErrorKind, RemoteExportBundle,
    RemoteExportRepository, RemoteProjectExport, RemoteViews,
};
use crate::commands::worktree::materialize_repos;
use crate::ids::slugify;
use crate::model::{
    ledger_relation, merge_ledgers, ChangeGroup, KnitConfig, KnitProject, KnitProjectViews,
    KnitRemote, LedgerRelation,
};
use crate::output as out;
use crate::store::{
    acquire_named_lock, bundle_path, load_active_bundle, project_path, read_json,
    save_active_bundle, write_json, ActiveBundle,
};
use crate::time::now_iso;
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Pull the current user's saved views for a project from the sync remote,
/// replacing the local views artifact.
pub fn pull_views_from_remote(name: Option<&str>, remote_name: &str) -> Result<()> {
    let (root, config) = effective_workspace_config()?;
    let project_id = resolve_project_id(&root, &config, name)?;
    let remote = resolve_remote(&config, remote_name)?;
    let token = resolve_token(remote_name, remote)?;
    let (personal, templates) = pull_views_into(&root, remote, &token, &project_id)?;
    println!(
        "{} {} {}{}",
        out::movement("pulled views"),
        out::repo(&project_id),
        out::muted(format!("{personal} view(s)")),
        out::muted(if templates > 0 {
            format!(", {templates} shared template(s)")
        } else {
            String::new()
        })
    );
    Ok(())
}

/// Fetch a project's saved views from the remote and write the local artifact at
/// `root`, returning the number of personal views and shared templates
/// written. Reused by `knit clone`.
pub(super) fn pull_views_into(
    root: &Path,
    remote: &KnitRemote,
    token: &str,
    project_id: &str,
) -> Result<(usize, usize)> {
    let remote_views = fetch_remote_views(remote, token, project_id)?;
    let views = views_from_remote(project_id, remote_views);
    let counts = (views.views.len(), views.templates.len());
    crate::store::save_views(root, &views)?;
    Ok(counts)
}

/// Fetch the current user's saved views for a project without touching the
/// workspace. `knit clone --view` resolves against this before cloning.
pub(super) fn fetch_remote_views(
    remote: &KnitRemote,
    token: &str,
    project_id: &str,
) -> Result<RemoteViews> {
    request_json(
        remote,
        token,
        "GET",
        &format!("/projects/{project_id}/view"),
        None,
    )
}

/// The local views artifact a remote views response becomes. Personal views
/// and the shared template cache are carried side by side; the personal
/// `defaultView` is only ever sourced from the personal document, so admin
/// template changes never move a user's default.
pub(super) fn views_from_remote(project_id: &str, remote_views: RemoteViews) -> KnitProjectViews {
    let mut views = KnitProjectViews::new(project_id.to_string(), now_iso());
    views.default_view = remote_views.default_view;
    views.views = remote_views.views;
    views.templates = remote_views.templates;
    views.updated_at = now_iso();
    views
}

/// The local project plus the remote project export, fetched once so many
/// bundles can be localized and pulled without repeating the network round-trip.
/// The export is slim (no artifact payloads), so the context also carries the
/// remote it came from: payloads are fetched one bundle at a time, on demand.
pub struct RemotePullContext {
    project: KnitProject,
    export: RemoteProjectExport,
    remote_name: String,
    remote: KnitRemote,
    token: Option<String>,
    /// Serializes per-bundle artifact fetches. `knit pull` walks the open
    /// bundles on parallel threads, and bounded server memory — one payload
    /// built at a time — is the entire point of the incremental fetch.
    fetch_gate: Mutex<()>,
    /// Serializes per-bundle landing plan syncs. Each takes the workspace
    /// `landing-sync` file lock, which refuses a second holder outright, even
    /// a sibling thread of this same pull.
    plans_gate: Mutex<()>,
}

impl RemotePullContext {
    /// The remote bundle's payload plus its artifact hash: the inlined copy
    /// when the server sent one, otherwise a single sequential fetch.
    fn bundle_payload(&self, entry: &RemoteExportBundle) -> Result<(ChangeGroup, String)> {
        let _gate = self
            .fetch_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        resolve_export_bundle_payload(&self.remote, self.token.as_deref(), entry)
    }

    fn pull_bundle_plans(&self, bundle_id: &str) -> Result<()> {
        let _gate = self
            .plans_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        super::landing::pull_plans_scoped(
            Some(&self.project.id),
            &self.remote_name,
            false,
            Some(bundle_id),
        )
    }
}

/// Outcome of pulling a single bundle's recorded state from the remote.
pub enum RemoteBundleOutcome {
    /// The artifact was applied; carries its hash.
    Pulled(String),
    /// Diverged ledgers were union-merged into the local artifact; carries the
    /// remote artifact hash that was merged in.
    Merged(String),
    /// The artifact was already current but local checkouts were materialized
    /// and/or fast-forwarded; carries a human-readable summary.
    Refreshed(String),
    /// Nothing to apply; carries a human-readable reason.
    Skipped(String),
}

/// A bundle as it exists on the configured sync remote. `payload` is filled
/// only when the export inlined one (an older server); with the slim export it
/// stays `None` and callers that need the payload fetch it per bundle with
/// [`fetch_remote_bundle_payload`], for the records they actually care about.
pub struct RemoteBundleRecord {
    pub remote_id: String,
    pub slug: String,
    pub lifecycle_state: String,
    pub payload: Option<ChangeGroup>,
}

/// Resolve a sync remote and fetch the project export a single time. Returns
/// `None` when the pull opts out (`--no-remote`), no remote is configured, or
/// no configured remote is reachable, so callers can skip the artifact step
/// without it being an error — the git side of a pull never depends on a
/// remote answering. Implicit resolution walks the configured sync remotes in
/// order and uses the first one that responds; each unreachable remote is
/// reported and skipped. An explicit `--remote` override still fails hard,
/// because the caller named exactly the remote they wanted.
pub fn prepare_remote_pull(
    remote_override: Option<&str>,
    skip_remote: bool,
) -> Result<Option<RemotePullContext>> {
    if skip_remote {
        return Ok(None);
    }
    let (root, config) = effective_workspace_config()?;
    let candidates: Vec<String> = match remote_override {
        Some(name) => vec![crate::ids::slugify(name)],
        None => configured_sync_remote_names(&config),
    };
    if candidates.is_empty() {
        return Ok(None);
    }
    let explicit = remote_override.is_some();
    let project_id = config
        .active_project
        .clone()
        .context("No active project selected for remote pull. Run `knit init <name>`.")?;
    let mut project = load_project_if_present(&root, &project_id)?
        .with_context(|| format!("No local Knit project named `{project_id}`."))?;
    for remote_name in candidates {
        let attempt = resolve_remote(&config, &remote_name)
            .and_then(|remote| Ok((remote.clone(), resolve_token(&remote_name, remote)?)))
            .and_then(|(remote, token)| {
                let export = fetch_project_export(&remote, Some(&token), &project_id)?;
                Ok((remote, token, export))
            });
        match attempt {
            Ok((remote, token, export)) => {
                crate::history::append_history_events(
                    &root,
                    &project_id,
                    &export.decoded_history_events(&project_id),
                )?;
                // The pending known-repos map is written before any reconcile
                // step that might fail: a pull that errors on invalid auth
                // requirements or a half-failed repository reconcile must
                // still leave the out-of-scope membership discoverable for
                // local setup and credential resolution.
                reconcile_known_pending(&root, &project, &export)?;
                // Auth requirements land before the repository reconcile so a
                // private repo whose fetch fails cannot block receiving its
                // own new requirements: the next pull needs both the group
                // and the failed repo's project entry to recover.
                reconcile_project_auth(&root, &mut project, &export)?;
                reconcile_project_publish(&root, &mut project, &export)?;
                reconcile_project_repositories(&root, &mut project, &export)?;
                // Refresh again after a successful reconcile: entries the
                // reconcile added (or kept for failed adds) leave the pending
                // map naming exactly the membership still absent locally.
                reconcile_known_pending(&root, &project, &export)?;
                return Ok(Some(RemotePullContext {
                    project,
                    export,
                    remote_name,
                    remote,
                    token: Some(token),
                    fetch_gate: Mutex::new(()),
                    plans_gate: Mutex::new(()),
                }));
            }
            Err(error) => {
                if explicit {
                    return Err(error);
                }
                println!(
                    "{} {error:#}",
                    out::warn(format!("remote {remote_name} unavailable, skipping:"))
                );
            }
        }
    }
    println!(
        "{}",
        out::warn("No sync remote reachable; continuing without remote sync.")
    );
    Ok(None)
}

/// Whether a reconcile failure should enter guided credential setup: a Git
/// authentication-shaped error, or Knit's own strict-gate error for a
/// repository a declared group covers without an assigned credential (the
/// pending-map variant names `knit pull` in its hint).
fn needs_guided_auth(reason: &str) -> bool {
    super::clone::is_auth_shaped_failure(reason) || reason.contains("no assigned credential")
}

/// Reconcile the local project's tracked repositories with the remote
/// project's *membership* — the deliberate repo list in the exported
/// `knitProject` payload — so repos added or removed on the remote flow into
/// an existing workspace. The export's `repositories` array is observed
/// inventory (bundle pushes register records there) and is only consulted to
/// enrich clones; an inventory record no membership entry claims — e.g. one
/// projected from a since-deleted bundle — must never mutate the local
/// project. A degenerate export with no membership is ignored so a
/// transient/empty response never wipes the local repo list.
///
/// Verify-then-apply: planned additions are probed before anything mutates,
/// successful additions are always persisted, and removals are persisted only
/// when every planned addition succeeded — a reconcile that failed half-way
/// must not leave the local project matching neither side.
fn repository_from_entry(entry: &crate::model::ProjectRepoEntry) -> RemoteExportRepository {
    RemoteExportRepository {
        local_id: Some(entry.id.clone()),
        name: entry.id.clone(),
        default_branch: Some(entry.base_branch.clone()),
        remote_url: entry.remote.clone(),
        visibility: None,
        metadata: serde_json::json!({
            "checkoutMode": entry.checkout_mode.as_str(),
            "includeByDefault": entry.include_by_default,
        }),
    }
}

fn reconcile_project_repositories(
    root: &Path,
    project: &mut KnitProject,
    export: &RemoteProjectExport,
) -> Result<()> {
    // Legacy exports have no portable membership. They cannot reshape this
    // project, but its existing entries still need failed-checkout recovery.
    let authoritative = export
        .knit_project
        .as_ref()
        .is_some_and(|p| !p.repos.is_empty());
    let fallback;
    let membership = match export.knit_project.as_ref().filter(|p| !p.repos.is_empty()) {
        Some(membership) => membership,
        None => {
            fallback = project.clone();
            &fallback
        }
    };

    let membership_ids: BTreeSet<&str> = membership
        .repos
        .iter()
        .map(|repo| repo.id.as_str())
        .collect();

    // When the server withheld private repos from this export, an absent repo
    // is indistinguishable from a hidden one — never drop local project repos
    // on an admittedly incomplete export.
    let export_complete = export.omitted_repository_count.unwrap_or(0) == 0;
    let planned_removals: Vec<String> = if export_complete {
        project
            .repos
            .iter()
            .filter(|repo| !membership_ids.contains(repo.id.as_str()))
            .map(|repo| repo.id.clone())
            .collect()
    } else {
        Vec::new()
    };

    // Plan additions: membership entries absent locally, joined to inventory
    // records for clone detail (remote URL, visibility, forge state). A
    // membership entry without a record still reconciles from its own fields.
    let existing: BTreeSet<String> = project.repos.iter().map(|repo| repo.id.clone()).collect();
    // Without authoritative membership, recovery uses local identity and
    // configuration, never possibly stale inventory with the same local id.
    // With it, the membership's configured base branches overlay the
    // inventory's forge-owned defaults before anything is planned or persisted:
    // additions, retries, and recovery entries must record the project's base
    // (forge `main` vs configured `release`), and a retry must never refresh an
    // explicit local base down to the forge default.
    let local_records: Vec<_>;
    let enriched_records: Vec<_>;
    let inventory = if authoritative {
        let mut records = export.repositories.clone();
        apply_membership_base_branches(&mut records, export.knit_project.as_ref());
        enriched_records = records;
        &enriched_records
    } else {
        local_records = project.repos.iter().map(repository_from_entry).collect();
        &local_records
    };
    let records: BTreeMap<String, &RemoteExportRepository> = inventory
        .iter()
        .map(|repository| (export_repo_local_id(repository), repository))
        .collect();

    // A scoped workspace (`knit clone --view`) only takes membership repos its
    // scope view resolves to; the rest stay on the remote until the view is
    // extended. Out-of-scope repos are neither added nor treated as removals.
    let scope = workspace_scope(root, &project.id, membership)?;
    let mut skipped_by_scope = Vec::new();
    let planned_adds: Vec<RemoteExportRepository> = membership
        .repos
        .iter()
        .filter(|entry| !existing.contains(&entry.id))
        .filter(|entry| match &scope {
            Some(scope) if !scope.repo_ids.contains(&entry.id) => {
                skipped_by_scope.push(entry.id.clone());
                false
            }
            _ => true,
        })
        .map(|entry| match records.get(entry.id.as_str()) {
            Some(record) => (*record).clone(),
            None => repository_from_entry(entry),
        })
        .collect();

    // Existing project repos whose checkout is gone — a clone that failed for
    // a missing credential kept the entry, or a checkout deleted since — are
    // retried like additions. The entry is the recovery contract: setup maps
    // credentials onto it, and this reconcile re-clones it. Only the standard
    // layout (checkout at `<root>/<id>`, what clone and reconcile write) is
    // retried automatically; an entry with a custom path is reported instead
    // of silently moving the checkout.
    let mut planned_retries: Vec<RemoteExportRepository> = Vec::new();
    let mut retry_ids: BTreeSet<String> = BTreeSet::new();
    for repo in &project.repos {
        if !membership_ids.contains(repo.id.as_str()) {
            continue;
        }
        let recorded = PathBuf::from(&repo.path);
        let recorded = if recorded.is_absolute() {
            recorded
        } else {
            root.join(recorded)
        };
        if recorded.exists() && crate::git::is_git_worktree(&recorded) {
            continue;
        }
        if recorded != root.join(&repo.id) {
            println!(
                "{} {}: checkout missing at {} is outside the standard layout; not re-cloned automatically",
                out::warn("Project repo:"),
                out::repo(&repo.id),
                recorded.display()
            );
            continue;
        }
        let record = records
            .get(repo.id.as_str())
            .map(|record| (*record).clone())
            .unwrap_or_else(|| repository_from_entry(repo));
        if record
            .remote_url
            .as_deref()
            .is_none_or(|url| url.trim().is_empty())
        {
            println!(
                "{} {}: checkout missing and no clone URL recorded; cannot retry",
                out::warn("Project repo:"),
                out::repo(&repo.id)
            );
            continue;
        }
        retry_ids.insert(repo.id.clone());
        planned_retries.push(record);
    }

    if let (Some(scope), false) = (&scope, skipped_by_scope.is_empty()) {
        println!(
            "{} {} outside scope view {}: {} (extend with `knit view include {} <repo>`)",
            out::heading("Project repos:"),
            out::muted("not cloned"),
            out::repo(&scope.view_name),
            skipped_by_scope.join(", "),
            scope.view_name
        );
    }
    if planned_adds.is_empty() && planned_removals.is_empty() && planned_retries.is_empty() {
        return Ok(());
    }

    let mut membership_summary = format!(
        "syncing membership from remote (+{} / -{})",
        planned_adds.len(),
        planned_removals.len()
    );
    if !planned_retries.is_empty() {
        membership_summary.push_str(&format!(
            ", retrying {} missing checkout(s)",
            planned_retries.len()
        ));
    }

    println!(
        "{} {}",
        out::heading("Project repos:"),
        out::muted(membership_summary)
    );

    // Verify phase: fail additions and retries before any clone touches the
    // workspace, and blame the right thing while doing it.
    let mut verified = Vec::new();
    let mut failed = Vec::new();
    // Additions that failed for reasons a credential may fix keep their
    // repository record: the entry written below is what setup maps a
    // credential onto and what the next pull retries.
    let mut unresolved = Vec::new();
    for repository in planned_adds.into_iter().chain(planned_retries) {
        let local_id = export_repo_local_id(&repository);
        let is_retry = retry_ids.contains(&local_id);
        if export_repo_forge_missing(&repository) {
            failed.push((local_id, FORGE_MISSING_REASON.to_string()));
            continue;
        }
        let Some(url) = repository
            .remote_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
        else {
            failed.push((local_id, "remote export has no clone URL".to_string()));
            continue;
        };
        match crate::git::remote_repo_reachable(root, url) {
            Ok(()) => verified.push(repository),
            Err(error) => {
                // An anonymous probe cannot tell a private repo from a
                // nonexistent one, so only a public repo's failure rules out
                // credentials; everything else keeps the access hint.
                let reason = if repository.visibility.as_deref() == Some("public") {
                    format!("repository not found on the forge (or network error): {error}")
                } else {
                    format!("repository not found or no access: {error}; {NO_ACCESS_HINT}")
                };
                failed.push((local_id, reason));
                // Only a failure credentials may fix keeps the entry; a
                // public repo that was not found is genuinely gone, and old
                // behavior (no local trace) stands.
                if !is_retry && repository.visibility.as_deref() != Some("public") {
                    unresolved.push(repository);
                }
            }
        }
    }

    // Guided auth for repositories the anonymous probe could not reach, in a
    // terminal. Two failure shapes reach it: authentication-shaped Git errors
    // (a private repository without working access — Knit disables raw Git
    // prompts, so it surfaces as "terminal prompts disabled" or "could not
    // read Username"), and Knit's own strict-gate error for a repository a
    // declared group covers but no credential is assigned to yet (including
    // old partial clones whose missing repositories live only in the pending
    // map). Missing credentials enter setup right here — the project's
    // declared groups projected onto the failing repositories first, then one
    // inferred group per remaining host — and every linked repository is
    // re-probed before the apply phase clones anything. A public repository
    // that only hit the strict gate needs no token: its exact remote is
    // recorded as ambient access and re-probed. Existing checkouts —
    // successful or dirty — are never touched; only repositories that
    // already failed are retried. Noninteractive pulls keep the reported
    // failure and the `knit auth setup` + rerun path.
    if std::io::stdin().is_terminal() {
        let needs_auth: Vec<RemoteExportRepository> = failed
            .iter()
            .filter(|(_, reason)| needs_guided_auth(reason))
            .filter_map(|(local_id, _)| {
                records
                    .get(local_id.as_str())
                    .map(|record| (*record).clone())
            })
            .filter(|record| {
                record
                    .remote_url
                    .as_deref()
                    .is_some_and(|url| !url.trim().is_empty())
            })
            .collect();
        // A repository a declared group covers is never given ambient
        // access, public or not: the group is the project's statement that a
        // credential is required, so it takes the guided group path.
        let group_members: BTreeSet<String> = project
            .auth
            .iter()
            .flat_map(|auth| auth.groups.iter().flat_map(|g| g.repos.clone()))
            .collect();
        // Public repositories whose only problem is the missing assignment —
        // and that no group covers — are recorded as ambient access instead
        // of prompting.
        let (public_gate, prompt): (Vec<RemoteExportRepository>, Vec<RemoteExportRepository>) =
            needs_auth.into_iter().partition(|record| {
                !group_members.contains(&export_repo_local_id(record))
                    && record.visibility.as_deref() == Some("public")
                    && failed.iter().any(|(id, reason)| {
                        *id == export_repo_local_id(record)
                            && reason.contains("no assigned credential")
                    })
            });
        for record in &public_gate {
            let local_id = export_repo_local_id(record);
            // A host default serves this repository; ambient access is not
            // what it will use.
            if let (Ok((host, _)), Ok(store)) = (
                crate::auth::remote_target(record.remote_url.as_deref().unwrap_or_default()),
                crate::auth::load(),
            ) {
                if store.default_for_host(&host).is_some() {
                    continue;
                }
            }
            if let Err(error) = crate::auth::record_ambient_access(
                root,
                &project.id,
                &local_id,
                record.remote_url.as_deref().unwrap_or_default(),
            ) {
                println!(
                    "{} {local_id}: {error:#}",
                    out::warn("ambient access not recorded:")
                );
            }
        }
        if !prompt.is_empty() {
            println!(
                "{} {} repo(s) failed with the current authentication; reviewing setup:",
                out::heading("Git authentication:"),
                prompt.len()
            );
            let failing: Vec<(String, String)> = prompt
                .iter()
                .map(|record| {
                    (
                        export_repo_local_id(record),
                        record.remote_url.clone().unwrap_or_default(),
                    )
                })
                .collect();
            let mut setup_project = project.clone();
            setup_project.repos.extend(prompt.iter().map(|record| {
                project_repo_entry_from_export(record, &root.join(export_repo_local_id(record)))
            }));
            let guided = crate::commands::auth::repair_credentials(root, &setup_project, &failing);
            if let Err(error) = guided {
                println!(
                    "{} {error:#}",
                    out::warn("Guided setup failed; repositories keep their recovery entries:")
                );
            }
        }
        // Re-probe everything the gate or setup may have unblocked: public
        // ambient recordings and newly linked repositories alike.
        let reprobe = public_gate
            .iter()
            .chain(prompt.iter())
            .cloned()
            .collect::<Vec<_>>();
        for repository in reprobe {
            let local_id = export_repo_local_id(&repository);
            let url = repository.remote_url.as_deref().unwrap_or_default();
            match crate::git::remote_repo_reachable(root, url) {
                Ok(()) => {
                    failed.retain(|(id, _)| *id != local_id);
                    verified.push(repository);
                }
                Err(error) => {
                    failed.retain(|(id, _)| *id != local_id);
                    failed.push((
                        local_id.clone(),
                        format!("repository not found or no access: {error}; {NO_ACCESS_HINT}"),
                    ));
                }
            }
        }
    }

    let membership_entry = |repository: &RemoteExportRepository, path: &Path| {
        let mut entry = project_repo_entry_from_export(repository, path);
        entry.publish = membership
            .repos
            .iter()
            .find(|source| source.id == entry.id)
            .and_then(|source| source.publish.clone());
        entry
    };

    // Apply phase: clone verified additions and retries, and record them.
    let mut added = Vec::new();
    let mut recovered = Vec::new();
    for repository in &verified {
        let local_id = export_repo_local_id(repository);
        match clone_export_repositories(root, std::slice::from_ref(repository)) {
            Ok(paths) => {
                if let Some(repo_path) = paths.get(&local_id) {
                    if retry_ids.contains(&local_id) {
                        // A retry refreshes the entry in place; the repo was
                        // already a project member whose checkout had gone.
                        if let Some(entry) =
                            project.repos.iter_mut().find(|repo| repo.id == local_id)
                        {
                            if authoritative {
                                *entry = membership_entry(repository, repo_path);
                            }
                        }
                        recovered.push(local_id);
                    } else {
                        project.repos.push(membership_entry(repository, repo_path));
                        added.push(local_id);
                    }
                }
            }
            Err(error) => {
                failed.push((local_id.clone(), format!("{error:#}")));
                if !retry_ids.contains(&local_id)
                    && repository.visibility.as_deref() != Some("public")
                {
                    unresolved.push(repository.clone());
                }
            }
        }
    }

    // An intended member whose add failed keeps a project entry at the
    // projected path (absent on disk), exactly like a clone that failed for a
    // missing credential: the entry is the recovery contract for
    // `knit auth setup` + the next pull. Out-of-scope repos never get one —
    // they stay in the pending map instead.
    let mut unresolved_ids = Vec::new();
    for repository in &unresolved {
        let local_id = export_repo_local_id(repository);
        if project.repos.iter().any(|repo| repo.id == local_id) {
            continue;
        }
        project
            .repos
            .push(membership_entry(repository, &root.join(&local_id)));
        unresolved_ids.push(local_id);
    }

    // Repositories with working ambient access (no credential involved) get
    // their exact remote recorded, so the project's strict
    // assigned-credentials gate keeps letting them through later: the ones
    // this pull cloned, and — the recovery path for older partial clones —
    // any member that already has a standard-layout checkout but no binding.
    // A repository a declared group covers is never recorded ambient: the
    // group is the project's statement that a credential is required. The
    // strict gate only exists once the project has assignments; with none,
    // ambient repositories resolve fine untouched and no personal state is
    // written at all.
    {
        let bindings = crate::auth::load()
            .ok()
            .and_then(|store| {
                crate::auth::project_key(root, &project.id)
                    .ok()
                    .and_then(|key| store.projects.get(&key).cloned())
            })
            .unwrap_or_default();
        let group_members: BTreeSet<String> = project
            .auth
            .iter()
            .flat_map(|auth| auth.groups.iter().flat_map(|g| g.repos.clone()))
            .collect();
        if !bindings.is_empty() {
            let mut ambient_ids: Vec<String> =
                added.iter().chain(recovered.iter()).cloned().collect();
            for repo in &project.repos {
                if !bindings.contains_key(&repo.id)
                    && !group_members.contains(&repo.id)
                    && crate::git::is_git_worktree(&root.join(&repo.id))
                {
                    ambient_ids.push(repo.id.clone());
                }
            }
            for id in ambient_ids {
                if group_members.contains(&id) {
                    continue;
                }
                let Some(remote) = project
                    .repos
                    .iter()
                    .find(|repo| repo.id == id)
                    .and_then(|repo| repo.remote.clone())
                else {
                    continue;
                };
                if bindings.contains_key(&id) {
                    continue;
                }
                if crate::auth::is_local_remote(&remote) {
                    continue;
                }
                if let Err(error) =
                    crate::auth::record_ambient_access(root, &project.id, &id, &remote)
                {
                    println!(
                        "{} {id}: {error:#}",
                        out::warn("ambient access not recorded:")
                    );
                }
            }
        }
    }

    // Removals are destructive under uncertainty: apply them only when every
    // planned addition made it, so a half-failed reconcile keeps the local
    // repo list intact instead of matching neither side.
    let mut removed = Vec::new();
    if failed.is_empty() {
        project.repos.retain(|repo| {
            let keep = membership_ids.contains(repo.id.as_str());
            if !keep {
                removed.push(repo.id.clone());
            }
            keep
        });
    }

    if added.is_empty()
        && removed.is_empty()
        && failed.is_empty()
        && recovered.is_empty()
        && unresolved_ids.is_empty()
    {
        return Ok(());
    }

    if !added.is_empty()
        || !removed.is_empty()
        || !recovered.is_empty()
        || !unresolved_ids.is_empty()
    {
        project.repos.sort_by(|a, b| a.id.cmp(&b.id));
        project.updated_at = now_iso();
        write_json(&project_path(root, &project.id), project)?;
    }

    // Maintain saved views at the removal point: a membership removal must
    // prune the repo from the user's views, not leave stale entries that
    // resolution has to skip around.
    let pruned_from_views = if removed.is_empty() {
        Vec::new()
    } else {
        crate::commands::view::prune_removed_repos_from_views(root, &project.id, &removed)?
    };

    for id in &added {
        println!(
            "{} {} {}",
            out::heading("Project repo:"),
            out::movement("added"),
            out::repo(id)
        );
    }
    for id in &recovered {
        println!(
            "{} {} {}",
            out::heading("Project repo:"),
            out::movement("recovered"),
            out::repo(id)
        );
    }
    for id in &removed {
        println!(
            "{} {} {}",
            out::heading("Project repo:"),
            out::movement("removed"),
            out::repo(id)
        );
    }
    for id in &pruned_from_views {
        println!(
            "{} {} {} {}",
            out::heading("Views:"),
            out::movement("pruned"),
            out::repo(id),
            out::muted("from saved view(s)")
        );
    }
    for (id, reason) in &failed {
        let (label, hint) = if retry_ids.contains(id) {
            ("Project repo retry failed:", "")
        } else if unresolved_ids.contains(id) {
            (
                "Project repo add failed:",
                " (kept in the project without a checkout; link a credential with `knit auth setup`, then `knit pull --bundles` retries it)",
            )
        } else {
            ("Project repo add failed:", "")
        };
        println!(
            "{} {}: {}{}",
            out::warn(label),
            out::repo(id),
            out::muted(reason),
            out::muted(hint)
        );
    }
    if !failed.is_empty() && !planned_removals.is_empty() {
        println!(
            "{}",
            out::warn(format!(
                "Project repos: reconcile incomplete — {} add(s) failed; keeping {} removed repo(s) locally: {}",
                failed.len(),
                planned_removals.len(),
                planned_removals.join(", ")
            ))
        );
    }

    Ok(())
}

/// Complete project exports are authoritative, including policy removal.
/// Partial exports never replace a whole policy.
fn reconcile_project_publish(
    root: &Path,
    project: &mut KnitProject,
    export: &RemoteProjectExport,
) -> Result<()> {
    let Some(incoming) = export.knit_project.as_ref() else {
        return Ok(());
    };
    if export.omitted_repository_count.unwrap_or(0) > 0 {
        return Ok(());
    }
    let before = serde_json::to_value(&*project)?;
    project.publish = incoming.publish.clone();
    for repo in &mut project.repos {
        if let Some(remote) = incoming.repos.iter().find(|r| r.id == repo.id) {
            repo.publish = remote.publish.clone();
        }
    }
    if serde_json::to_value(&*project)? != before {
        project.updated_at = now_iso();
        write_json(&project_path(root, &project.id), project)?;
    }
    Ok(())
}

/// Sync the project's auth requirements from the remote membership. The
/// requirements are shared project metadata, so they converge the same way
/// the repo membership does — but personal credential assignments are never
/// touched: pulling new groups never expands what a local credential is
/// assigned to. Validated against the remote's full membership before import
/// so a scoped local project (fewer repos cloned) still accepts groups that
/// reference repos outside its scope.
///
/// Partial exports (the server withheld private repos from this token) carry
/// a *projection*: groups covering withheld repos are absent, and an empty
/// `groups` there means "nothing visible", not an intentional clear. A
/// partial export never erases local groups: a workspace with no local auth
/// takes the valid projected groups, and a workspace that already has auth
/// keeps its document (a safe merge cannot distinguish a withheld group from
/// a deleted one) with a message pointing at a full-export token. Only a
/// complete export is authoritative: its explicit `groups: []` clears.
fn reconcile_project_auth(
    root: &Path,
    project: &mut KnitProject,
    export: &RemoteProjectExport,
) -> Result<()> {
    let Some(incoming) = export
        .knit_project
        .as_ref()
        .and_then(|membership| membership.auth.clone())
    else {
        return Ok(());
    };
    if project.auth.as_ref() == Some(&incoming) {
        return Ok(());
    }
    let partial = export.omitted_repository_count.unwrap_or(0) > 0;
    if partial && project.auth.is_some() {
        let kept = project
            .auth
            .as_ref()
            .map(|auth| auth.groups.len())
            .unwrap_or(0);
        println!(
            "{} the export is partial (repos were withheld from this token), so its projected auth requirements were not applied; keeping {kept} local group(s). Pull with a token that can see the whole project to update them.",
            out::warn("Auth requirements:")
        );
        return Ok(());
    }
    let mut membership = export.knit_project.clone().unwrap_or_else(|| {
        let mut synthetic = KnitProject::new(project.id.clone(), now_iso());
        synthetic.repos = project.repos.clone();
        synthetic
    });
    membership.auth = Some(incoming.clone());
    crate::auth::validate_project_auth(&membership)
        .context("Refusing to import invalid project auth requirements from the remote")?;
    let count = incoming.groups.len();
    project.auth = Some(incoming);
    project.updated_at = now_iso();
    write_json(&project_path(root, &project.id), project)?;
    println!(
        "{} {} group(s); local credential assignments were not changed (run `knit auth setup` to review them)",
        out::heading("Auth requirements:"),
        count
    );
    Ok(())
}

/// Maintain the local-only known-pending map from the authoritative remote
/// membership: every membership repo no local project entry covers (a scope
/// this workspace deliberately left out) maps to its remote URL. Grouped setup
/// validates group references against this map, and the credential resolver
/// can serve a binding for a pending repo once the person who owns it made
/// one. It never creates or widens an assignment by itself.
///
/// Only a complete export is authoritative over absent keys: it rebuilds the
/// map from the membership, pruning entries the membership no longer lists.
/// A partial export (repos withheld from this token) cannot tell a withheld
/// repo from a deleted one, and the auth document is preserved on partial
/// exports — so its retained hidden-group references would stop resolving if
/// the pending map were rebuilt. A partial export therefore starts from the
/// previous map, removes ids that are local now, and updates each explicitly
/// visible membership entry from its current remote URL (removing it when
/// that URL is empty); absent keys survive.
fn reconcile_known_pending(
    root: &Path,
    project: &KnitProject,
    export: &RemoteProjectExport,
) -> Result<()> {
    let Some(membership) = export
        .knit_project
        .as_ref()
        .filter(|membership| !membership.repos.is_empty())
    else {
        // No authoritative membership to reconcile against: an absent or
        // degenerate export must not wipe bookkeeping an earlier, complete
        // export recorded.
        return Ok(());
    };
    let previous = crate::auth::load_known_pending_repos(root, &project.id);
    let mut pending = if export.omitted_repository_count.unwrap_or(0) > 0 {
        previous.clone()
    } else {
        BTreeMap::new()
    };
    for repo in &project.repos {
        pending.remove(&repo.id);
    }
    let local: BTreeSet<&str> = project.repos.iter().map(|repo| repo.id.as_str()).collect();
    let records: BTreeMap<String, &RemoteExportRepository> = export
        .repositories
        .iter()
        .map(|repository| (export_repo_local_id(repository), repository))
        .collect();
    for entry in &membership.repos {
        if local.contains(entry.id.as_str()) {
            continue;
        }
        let url = records
            .get(&entry.id)
            .and_then(|record| record.remote_url.clone())
            .or_else(|| entry.remote.clone())
            .filter(|url| !url.trim().is_empty());
        match url {
            Some(url) => {
                pending.insert(entry.id.clone(), url);
            }
            None => {
                pending.remove(&entry.id);
            }
        }
    }
    if previous != pending {
        crate::auth::save_known_pending_repos(root, &project.id, &pending)?;
    }
    Ok(())
}

/// The repo ids a scoped workspace is allowed to carry, resolved from its
/// scope view against the remote membership.
pub(super) struct WorkspaceScope {
    pub(super) view_name: String,
    pub(super) repo_ids: BTreeSet<String>,
}

/// Resolve the workspace's scope view (if any) against `membership`. A scope
/// view that no longer exists locally resolves to an empty set — the safe
/// answer, since cloning the whole project behind the user's back is exactly
/// what a scoped workspace exists to avoid.
pub(super) fn workspace_scope(
    root: &Path,
    local_project_id: &str,
    membership: &KnitProject,
) -> Result<Option<WorkspaceScope>> {
    resolve_workspace_scope(root, local_project_id, membership, true)
}

fn resolve_workspace_scope(
    root: &Path,
    local_project_id: &str,
    membership: &KnitProject,
    warn_missing: bool,
) -> Result<Option<WorkspaceScope>> {
    let config = crate::store::load_config(root)?;
    let Some(view_name) = config.scope_view else {
        return Ok(None);
    };
    // Views are keyed by the local (slugified) project id, which is not
    // always the id the remote membership carries. The scope view itself may
    // be a personal view or — for a `clone --view <template>` workspace — a
    // shared template, so resolution uses the effective overlay.
    let views = crate::store::load_views(root, local_project_id)?;
    let Some(view) = views.effective_view(&view_name) else {
        if warn_missing {
            println!(
                "{} scope view {} is not saved locally; no project repos will be added until it is restored (`knit sync pull --views`) or recreated (`knit view save {} --base none --include <repo>...`).",
                out::warn("warning:"),
                out::repo(&view_name),
                view_name
            );
        }
        return Ok(Some(WorkspaceScope {
            view_name,
            repo_ids: BTreeSet::new(),
        }));
    };
    let repo_ids = crate::commands::init::resolve_view_repos(
        membership,
        &[],
        false,
        Some((view_name.as_str(), view)),
        &[],
        &[],
    )?
    .into_iter()
    .map(|repo| repo.id)
    .collect();
    Ok(Some(WorkspaceScope {
        view_name,
        repo_ids,
    }))
}

/// Remote artifacts a sweep skipped because their bundle touches repos not
/// cloned here, keyed by bundle slug. The slim export does not name a
/// bundle's repos, so without this the same artifact would be downloaded on
/// every sync just to be skipped again — and a scoped workspace is exactly
/// where several such bundles live.
#[derive(serde::Deserialize, Serialize)]
#[serde(untagged)]
enum SkippedArtifact {
    Current {
        artifact_hash: String,
        missing_repos: Vec<String>,
    },
    // Old caches lack repository identities. Re-fetch once to upgrade them.
    Legacy(String),
}

type SkippedArtifacts = BTreeMap<String, SkippedArtifact>;

fn skipped_artifacts_path(root: &Path) -> std::path::PathBuf {
    root.join(".knit/sync-skipped.json")
}

fn load_skipped_artifacts(root: &Path) -> SkippedArtifacts {
    let path = skipped_artifacts_path(root);
    if !path.exists() {
        return SkippedArtifacts::new();
    }
    read_json(&path).unwrap_or_default()
}

fn save_skipped_artifacts(root: &Path, skipped: &SkippedArtifacts) -> Result<()> {
    let path = skipped_artifacts_path(root);
    if skipped.is_empty() {
        if path.exists() {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
        }
        return Ok(());
    }
    write_json(&path, skipped)
}

/// Repo ids `bundle` references that the local project does not carry.
fn repos_missing_locally(root: &Path, bundle: &ChangeGroup, project: &KnitProject) -> Vec<String> {
    let mut available = project.clone();
    available
        .repos
        .retain(|repo| crate::git::is_git_worktree(&root.join(&repo.path)));
    super::clone::missing_bundle_repos(bundle, &available)
}

/// Pull one named bundle's recorded state from a prepared remote context:
/// localize the remote artifact, fast-forward its feature checkouts, and save.
/// Works for any bundle by id, not just the resolved one, so a workspace-wide
/// pull can process every open bundle. Callers must serialize git work that
/// touches shared source repos; this function only mutates the named bundle's
/// own artifact and checkouts.
///
/// With `merge` set, diverged ledgers are union-merged (`merge_ledgers`)
/// instead of skipped: the saved artifact records both sides' nodes, and any
/// feature checkout that cannot fast-forward onto origin is reported for
/// manual git-level merging without failing the artifact merge.
/// With `materialize` set (the resolved/active bundle), an artifact that is
/// already current still gets its feature branches fetched, missing worktrees
/// created, and checkouts fast-forwarded — `knit fetch` advances the artifact
/// without touching checkouts, so pull must close that gap or a fetched bundle
/// never becomes usable. Without `materialize`, only checkouts that already
/// exist on disk are refreshed; none are created.
pub fn pull_bundle_remote_state(
    root: &Path,
    context: &RemotePullContext,
    bundle_id: &str,
    merge: bool,
    materialize: bool,
) -> Result<RemoteBundleOutcome> {
    let path = bundle_path(root, bundle_id);
    if !path.exists() {
        return Ok(RemoteBundleOutcome::Skipped(
            "no local bundle artifact".to_string(),
        ));
    }
    // Hold the same per-bundle lock mutating commands take, so a pull cannot
    // interleave with a concurrent commit/sync in another knit process.
    let _lock = acquire_named_lock(root, bundle_id)?;
    let local: ChangeGroup = read_json(&path)?;
    let Some(remote_bundle) = context
        .export
        .bundles
        .iter()
        .find(|bundle| bundle.slug == bundle_id)
    else {
        return Ok(RemoteBundleOutcome::Skipped(
            "not present on remote".to_string(),
        ));
    };
    let Some(artifact) = remote_bundle.current_artifact.as_ref() else {
        return Ok(RemoteBundleOutcome::Skipped(
            "no remote artifact".to_string(),
        ));
    };
    context.pull_bundle_plans(bundle_id)?;
    // The export only carries artifact metadata. When its hash is the one this
    // artifact was last reconciled with, the remote holds nothing new and the
    // payload is never downloaded — only the checkouts are refreshed.
    if artifact.payload.is_none()
        && local.synced_artifact_hash(&context.remote_name) == Some(artifact.artifact_hash.as_str())
    {
        return refresh_bundle_checkouts(root, path, local, materialize, "up to date");
    }
    let (remote_payload, artifact_hash) = context.bundle_payload(remote_bundle)?;
    match ledger_relation(
        &local.node_id_sequence(),
        &remote_payload.node_id_sequence(),
    ) {
        LedgerRelation::Equal => {
            let local =
                record_synced_artifact(&path, local, context, remote_bundle, &artifact_hash)?;
            return refresh_bundle_checkouts(root, path, local, materialize, "up to date");
        }
        LedgerRelation::LocalAhead => {
            let local =
                record_synced_artifact(&path, local, context, remote_bundle, &artifact_hash)?;
            return refresh_bundle_checkouts(
                root,
                path,
                local,
                materialize,
                "local is ahead of remote",
            );
        }
        LedgerRelation::Diverged if !merge => {
            return Ok(RemoteBundleOutcome::Skipped(format!(
                "bundle {bundle_id}: {}",
                super::divergence_message(&local)
            )));
        }
        LedgerRelation::Diverged => {
            let localized = localize_bundle(remote_payload, &context.project)?;
            prepare_feature_branches(&localized)?;
            crate::contribution::compatible(&local, &localized)?;
            let mut merged = merge_ledgers(&local, &localized, now_iso());
            merged.record_sync_target_with_web_url(
                &context.remote_name,
                &remote_bundle.id,
                &context.remote.url,
                remote_bundle.web_url.as_deref(),
                Some(&artifact_hash),
            );
            let mut active = ActiveBundle::unlocked(root.to_path_buf(), path, merged);
            materialize_repos(&mut active, None)?;
            // The artifact merge stands on its own: checkouts that cannot
            // fast-forward have genuinely diverged git branches and need a
            // manual merge in the worktree, after which `knit sync` and the
            // next push reconcile the recorded heads.
            if let Err(error) = fast_forward_feature_checkouts(&mut active) {
                println!(
                    "{} {error:#}",
                    out::warn("feature checkouts did not fast-forward:")
                );
                println!(
                    "{}",
                    out::muted(
                        "Merged ledger saved. Merge origin/<branch> in the affected worktrees, then commit and `knit push`."
                    )
                );
            }
            save_active_bundle(&active)?;
            return Ok(RemoteBundleOutcome::Merged(artifact_hash));
        }
        LedgerRelation::RemoteAhead => {}
    }
    let mut localized = localize_bundle(remote_payload, &context.project)?;
    localized.record_sync_target_with_web_url(
        &context.remote_name,
        &remote_bundle.id,
        &context.remote.url,
        remote_bundle.web_url.as_deref(),
        Some(&artifact_hash),
    );
    // The replaced artifact knew this remote already; keep its hosted URL
    // when the incoming copy predates it.
    localized.inherit_missing_sync_target_web_urls(&local);
    prepare_feature_branches(&localized)?;
    ensure_remote_bundle_fast_forward(&local, &localized)?;
    let mut active = ActiveBundle::unlocked(root.to_path_buf(), path, localized);
    materialize_repos(&mut active, None)?;
    fast_forward_feature_checkouts(&mut active)?;
    save_active_bundle(&active)?;
    Ok(RemoteBundleOutcome::Pulled(artifact_hash))
}

/// Record on the local artifact which remote artifact it is in sync with, so
/// the next pull can decide from the slim export alone that there is nothing
/// to download. Persists only when the recording changed something; the
/// bundle's own `updatedAt` is deliberately left alone, since nothing about
/// the recorded work changed.
fn record_synced_artifact(
    path: &Path,
    mut bundle: ChangeGroup,
    context: &RemotePullContext,
    remote_bundle: &RemoteExportBundle,
    artifact_hash: &str,
) -> Result<ChangeGroup> {
    if bundle.record_sync_target_with_web_url(
        &context.remote_name,
        &remote_bundle.id,
        &context.remote.url,
        remote_bundle.web_url.as_deref(),
        Some(artifact_hash),
    ) {
        write_json(path, &bundle)?;
    }
    Ok(bundle)
}

/// Refresh a bundle whose artifact needs no update. Fetches feature branches,
/// materializes missing worktrees when `materialize` is set, re-records
/// checkouts that exist on disk but are missing from the artifact (a
/// remote-localized artifact carries no worktree paths), and fast-forwards
/// every checkout onto origin. Returns `Skipped(reason)` when there was
/// nothing to touch, so callers keep today's quiet no-op behavior.
fn refresh_bundle_checkouts(
    root: &Path,
    path: std::path::PathBuf,
    bundle: ChangeGroup,
    materialize: bool,
    reason: &str,
) -> Result<RemoteBundleOutcome> {
    let mut existing_dirs: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut unrecorded_on_disk = Vec::new();
    let mut absent = Vec::new();
    for repo in &bundle.repos {
        if repo.feature_branch.is_none() {
            continue;
        }
        if let Some(dir) = recorded_checkout_dir(root, repo) {
            existing_dirs.push((repo.id.clone(), dir));
            continue;
        }
        // A worktree can exist at the conventional location even though the
        // artifact does not record it — the state a remote-localized artifact
        // leaves behind for checkouts created earlier. Re-record it.
        let conventional = root.join(".knit/worktrees").join(&bundle.id).join(&repo.id);
        if conventional.exists() {
            existing_dirs.push((repo.id.clone(), conventional));
            unrecorded_on_disk.push(repo.id.clone());
        } else {
            absent.push(repo.id.clone());
        }
    }

    let mut to_materialize = unrecorded_on_disk;
    if materialize {
        to_materialize.extend(absent.iter().cloned());
    }
    if existing_dirs.is_empty() && to_materialize.is_empty() {
        return Ok(RemoteBundleOutcome::Skipped(reason.to_string()));
    }

    let checkout_head = |dir: &Path| crate::git::git_output(dir, ["rev-parse", "HEAD"]).ok();
    let heads_before: Vec<Option<String>> = existing_dirs
        .iter()
        .map(|(_, dir)| checkout_head(dir))
        .collect();
    prepare_feature_branches(&bundle)?;
    let mut active = ActiveBundle::unlocked(root.to_path_buf(), path, bundle);
    let mut created = 0usize;
    if !to_materialize.is_empty() {
        materialize_repos(&mut active, Some(&to_materialize))?;
        if materialize {
            created = absent.len();
        }
        if created > 0 {
            crate::commands::agents::write_bundle_worktree_agents_md(&active)?;
        }
    }
    fast_forward_feature_checkouts(&mut active)?;

    let advanced = existing_dirs
        .iter()
        .zip(heads_before.iter())
        .filter(|((_, dir), before)| checkout_head(dir) != **before)
        .count();
    let rerecorded = to_materialize.len() - created;
    if created == 0 && advanced == 0 && rerecorded == 0 {
        return Ok(RemoteBundleOutcome::Skipped(reason.to_string()));
    }

    save_active_bundle(&active)?;
    let mut parts = Vec::new();
    if created > 0 {
        parts.push(format!("materialized {created} checkout(s)"));
    }
    if advanced > 0 {
        parts.push(format!("fast-forwarded {advanced} checkout(s)"));
    }
    if parts.is_empty() {
        parts.push("re-recorded existing checkout(s)".to_string());
    }
    Ok(RemoteBundleOutcome::Refreshed(parts.join(", ")))
}

/// The checkout dir (worktree path or in-place) the artifact records, when it
/// exists on disk.
fn recorded_checkout_dir(
    root: &Path,
    repo: &crate::model::RepoEntry,
) -> Option<std::path::PathBuf> {
    if let Some(worktree_path) = &repo.worktree_path {
        let path = std::path::PathBuf::from(worktree_path);
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        return path.exists().then_some(path);
    }
    if crate::checkout::is_in_place(repo) {
        let path = std::path::PathBuf::from(&repo.path);
        return path.exists().then_some(path);
    }
    None
}

pub fn pull_remote_state(remote_name: Option<&str>, skip_remote: bool, merge: bool) -> Result<()> {
    let Some(context) = prepare_remote_pull(remote_name, skip_remote)? else {
        return Ok(());
    };
    let active = load_active_bundle()?;
    match pull_bundle_remote_state(&active.root, &context, &active.bundle.id, merge, true)? {
        RemoteBundleOutcome::Pulled(hash) => println!(
            "{} {} {}",
            out::movement("pulled"),
            out::repo(&active.bundle.id),
            out::muted(&hash)
        ),
        RemoteBundleOutcome::Merged(hash) => println!(
            "{} {} {}",
            out::movement("merged ledgers"),
            out::repo(&active.bundle.id),
            out::muted(&hash)
        ),
        RemoteBundleOutcome::Refreshed(summary) => println!(
            "{} {} {}",
            out::movement("refreshed"),
            out::repo(&active.bundle.id),
            out::muted(&summary)
        ),
        RemoteBundleOutcome::Skipped(reason) => println!(
            "{} {}",
            out::warn("remote pull skipped:"),
            out::muted(reason)
        ),
    }
    Ok(())
}

/// Look up a bundle slug on the primary sync remote, returning the remote
/// record's lifecycle state when a non-deleted bundle with that slug already
/// exists. Used at bundle creation to catch two users independently picking
/// the same title for different features. Callers treat any error (no remote,
/// no token, offline) as "unknown" so creation keeps working offline.
pub fn remote_bundle_lifecycle(
    config: &KnitConfig,
    project_id: &str,
    bundle_id: &str,
) -> Result<Option<String>> {
    let mut last_error: Option<anyhow::Error> = None;
    for remote_name in configured_sync_remote_names(config) {
        let attempt = resolve_remote(config, &remote_name)
            .and_then(|remote| Ok((remote, resolve_token(&remote_name, remote)?)))
            .and_then(|(remote, token)| fetch_project_export(remote, Some(&token), project_id));
        match attempt {
            Ok(export) => {
                return Ok(export
                    .bundles
                    .into_iter()
                    .find(|bundle| bundle.slug == bundle_id && bundle.lifecycle_state != "deleted")
                    .map(|bundle| bundle.lifecycle_state));
            }
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

/// List the bundle records the sync remote holds for `project_id`. Payloads are
/// carried over only when the server inlined them; the slim export leaves them
/// out, and callers fetch the few they need one at a time.
pub fn list_remote_bundles(
    config: &KnitConfig,
    project_id: &str,
) -> Result<Vec<RemoteBundleRecord>> {
    let export = with_first_available_remote(config, None, |_, remote, token| {
        fetch_project_export(remote, Some(token), project_id)
    })?;
    Ok(export
        .bundles
        .into_iter()
        .map(|bundle| {
            let payload = bundle.current_artifact.as_ref().and_then(|artifact| {
                artifact
                    .payload
                    .as_ref()
                    .and_then(|payload| decode_bundle_payload(payload, &bundle.slug).ok())
            });
            RemoteBundleRecord {
                remote_id: bundle.id,
                slug: bundle.slug,
                lifecycle_state: bundle.lifecycle_state,
                payload,
            }
        })
        .collect())
}

/// Fetch one listed remote bundle's artifact payload by its remote id. Callers
/// walk their candidates sequentially: the server builds one payload at a time.
pub fn fetch_remote_bundle_payload(
    config: &KnitConfig,
    remote_id: &str,
    slug: &str,
) -> Result<ChangeGroup> {
    with_first_available_remote(config, None, |_, remote, token| {
        fetch_bundle_artifact(remote, Some(token), remote_id, slug)
    })
    .map(|(payload, _)| payload)
}

/// Delete a single bundle record from the sync remote by its remote id, returning the
/// deleted bundle's slug.
/// Archive a remote bundle record in place. Used by prune's remote-orphan
/// cleanup: a record whose local artifact is gone is finished history, not
/// noise, so the remote keeps it (hidden from active views) instead of
/// tombstoning it. Rides the everyday `bundle:push` scope.
pub fn archive_remote_bundle_by_id(config: &KnitConfig, remote_id: &str) -> Result<String> {
    let remote_name = resolve_sync_remote_name(config)?;
    let remote = resolve_remote(config, &remote_name)?;
    let token = resolve_token(&remote_name, remote)?;
    let archived: RemoteBundle = request_json(
        remote,
        &token,
        "PATCH",
        &format!("/bundles/{remote_id}/archive"),
        None,
    )?;
    Ok(archived.slug)
}

pub fn delete_remote_bundle_by_id(config: &KnitConfig, remote_id: &str) -> Result<String> {
    let remote_name = resolve_sync_remote_name(config)?;
    let remote = resolve_remote(config, &remote_name)?;
    let token = resolve_token(&remote_name, remote)?;
    let deleted: RemoteBundle = request_json(
        remote,
        &token,
        "DELETE",
        &format!("/bundles/{remote_id}"),
        None,
    )?;
    Ok(deleted.slug)
}

pub fn delete_bundle_from_remote(
    _root: &Path,
    config: &KnitConfig,
    bundle: &ChangeGroup,
) -> Result<()> {
    let remote_name = resolve_sync_remote_name(config)?;
    let remote = resolve_remote(config, &remote_name)?;
    let token = resolve_token(&remote_name, remote)?;
    let project_id = bundle
        .project_id
        .clone()
        .or_else(|| config.active_project.clone())
        .context("No project selected for remote bundle cleanup. Set activeProject or record projectId on the bundle.")?;
    let export = fetch_project_export(remote, Some(&token), &project_id)?;
    let Some(remote_bundle) = export.bundles.iter().find(|remote_bundle| {
        remote_bundle.slug == bundle.id && remote_bundle.lifecycle_state != "deleted"
    }) else {
        println!(
            "{}: {}",
            out::node(&bundle.id),
            out::muted("remote bundle already missing")
        );
        return Ok(());
    };

    let deleted: RemoteBundle = request_json(
        remote,
        &token,
        "DELETE",
        &format!("/bundles/{}", remote_bundle.id),
        None,
    )?;
    println!(
        "{}: {} {}",
        out::node(&bundle.id),
        out::movement("deleted remote bundle"),
        out::muted(format!("{remote_name}/{}", deleted.slug))
    );
    Ok(())
}

/// Archive a bundle's record on every configured sync remote after its local
/// artifact was deleted, so hosted dashboards stop counting deleted work as
/// open. Archive, never delete: the record stays as durable history, and true
/// remote deletion remains the explicit `--remote-bundles` door. Records
/// already archived or tombstoned on a remote are left alone, and a bundle
/// with no resolvable project is a silent no-op.
pub fn archive_deleted_bundle_on_remotes(config: &KnitConfig, bundle: &ChangeGroup) -> Result<()> {
    let Some(project_id) = bundle
        .project_id
        .clone()
        .or_else(|| config.active_project.clone())
    else {
        return Ok(());
    };
    let mut failures = Vec::new();
    for remote_name in configured_sync_remote_names(config) {
        match archive_bundle_record_on_remote(config, &remote_name, &project_id, &bundle.id) {
            Ok(Some(slug)) => println!(
                "{}: {} {}",
                out::node(&bundle.id),
                out::movement("archived remote bundle"),
                out::muted(format!("{remote_name}/{slug}"))
            ),
            Ok(None) => {}
            Err(error) => failures.push(format!("{remote_name}: {error:#}")),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!(
            "failed to archive the remote bundle record on {} remote(s):\n{}",
            failures.len(),
            failures.join("\n")
        )
    }
}

fn archive_bundle_record_on_remote(
    config: &KnitConfig,
    remote_name: &str,
    project_id: &str,
    bundle_id: &str,
) -> Result<Option<String>> {
    let remote = resolve_remote(config, remote_name)?;
    let token = resolve_token(remote_name, remote)?;
    let export = fetch_project_export(remote, Some(&token), project_id)?;
    let Some(record) = export.bundles.iter().find(|record| {
        record.slug == bundle_id
            && record.lifecycle_state != "deleted"
            && record.lifecycle_state != "archived"
    }) else {
        return Ok(None);
    };
    let archived: RemoteBundle = request_json(
        remote,
        &token,
        "PATCH",
        &format!("/bundles/{}/archive", record.id),
        None,
    )?;
    Ok(Some(archived.slug))
}

pub fn fetch_bundles_from_remote(
    root: &Path,
    config: &KnitConfig,
    remote_name: Option<&str>,
) -> Result<()> {
    fetch_bundles_with_options(root, config, remote_name, None, true)
}

pub(super) fn sync_project_from_remote(
    root: &Path,
    config: &KnitConfig,
    remote_name: Option<&str>,
    repos: bool,
    bundles: bool,
) -> Result<()> {
    fetch_bundles_with_options(root, config, remote_name, Some(repos), bundles)
}

fn print_membership_discrepancies(
    root: &Path,
    project: &KnitProject,
    export: &RemoteProjectExport,
) {
    let remote_membership = export.knit_project.as_ref().filter(|p| !p.repos.is_empty());
    let membership = remote_membership.unwrap_or(project);
    // Keep diagnostics quiet and best-effort, while sharing reconciliation's
    // personal/template overlay and conservative missing-view semantics.
    let Ok(scope) = resolve_workspace_scope(root, &project.id, membership, false) else {
        return;
    };
    let missing: BTreeSet<&str> = membership
        .repos
        .iter()
        .filter(|remote| {
            project
                .repos
                .iter()
                .find(|local| local.id == remote.id)
                .map_or_else(
                    || {
                        scope
                            .as_ref()
                            .is_none_or(|scope| scope.repo_ids.contains(&remote.id))
                    },
                    |local| {
                        let path = root.join(&local.path);
                        !path.exists() || !crate::git::is_git_worktree(&path)
                    },
                )
        })
        .map(|repo| repo.id.as_str())
        .collect();
    let removed: BTreeSet<&str> =
        if remote_membership.is_some() && export.omitted_repository_count.unwrap_or(0) == 0 {
            project
                .repos
                .iter()
                .filter(|local| !membership.repos.iter().any(|remote| remote.id == local.id))
                .map(|repo| repo.id.as_str())
                .collect()
        } else {
            BTreeSet::new()
        };
    let mut fragments = Vec::new();
    if !missing.is_empty() {
        fragments.push(format!(
            "{} repo(s) not set up here ({})",
            missing.len(),
            missing.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !removed.is_empty() {
        fragments.push(format!(
            "{} local repo(s) it no longer lists ({})",
            removed.len(),
            removed.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !fragments.is_empty() {
        let subject = if remote_membership.is_some() {
            "Remote project lists"
        } else {
            "Local project lists"
        };
        println!(
            "{subject} {}. Run `knit sync pull --repos` to apply.",
            fragments.join(" and ")
        );
    }
}

fn fetch_bundles_with_options(
    root: &Path,
    config: &KnitConfig,
    remote_name: Option<&str>,
    repos: Option<bool>,
    bundles: bool,
) -> Result<()> {
    let project_id = config
        .active_project
        .clone()
        .context("Bundle fetch requires active_project. Set with `knit init <name>`.")?;

    let (remote_name, remote, token, export) =
        with_first_available_remote(config, remote_name, |name, remote, token| {
            Ok((
                name.to_string(),
                remote.clone(),
                token.to_string(),
                fetch_project_export(remote, Some(token), &project_id)?,
            ))
        })?;

    let Some(mut local_project) = load_project_if_present(root, &project_id)? else {
        bail!("No local project `{project_id}` found. Cannot localize bundles.");
    };

    reconcile_project_publish(root, &mut local_project, &export)?;
    match repos {
        Some(true) => {
            reconcile_known_pending(root, &local_project, &export)?;
            reconcile_project_auth(root, &mut local_project, &export)?;
            reconcile_project_repositories(root, &mut local_project, &export)?;
            reconcile_known_pending(root, &local_project, &export)?;
            // Reconsider previously skipped artifacts after repositories become available.
            save_skipped_artifacts(root, &SkippedArtifacts::new())?;
        }
        Some(false) => print_membership_discrepancies(root, &local_project, &export),
        None => {}
    }
    if !bundles {
        return Ok(());
    }

    crate::history::append_history_events(
        root,
        &project_id,
        &export.decoded_history_events(&project_id),
    )?;

    let bundles_dir = root.join(".knit/bundles");
    fs::create_dir_all(&bundles_dir).with_context(|| {
        format!(
            "failed to create bundles directory {}",
            bundles_dir.display()
        )
    })?;

    let mut fetched_count = 0;
    let mut quarantined_count = 0;
    let mut busy_count = 0;
    let mut failures = Vec::new();
    let mut skipped_artifacts = load_skipped_artifacts(root);
    for remote_bundle in &export.bundles {
        if remote_bundle.lifecycle_state == "deleted" {
            continue;
        }
        let Some(artifact) = remote_bundle.current_artifact.as_ref() else {
            continue;
        };
        let bundle_path = bundles_dir.join(format!("{}.bundle.json", remote_bundle.slug));
        let result = (|| -> Result<SweepStep> {
            // Everything that can be decided from the slim export alone is
            // decided before taking the bundle lock or downloading a payload.
            let snapshot: Option<ChangeGroup> = if bundle_path.exists() {
                Some(read_json(&bundle_path).with_context(|| {
                    format!("failed to read local bundle `{}`", remote_bundle.slug)
                })?)
            } else {
                None
            };
            // Discovery is for bundles you might act on: a remote bundle with
            // no local artifact is only localized while it is open.
            // Resurrecting the project's full landed/archived history would
            // flood the workspace and undo `knit bundle prune` on every sync.
            // Existing local artifacts still fast-forward whatever their
            // state, so work landed or archived on another machine is
            // reflected here.
            match snapshot.as_ref() {
                None => {
                    if remote_bundle.lifecycle_state != "open" {
                        return Ok(SweepStep::Ignored);
                    }
                    // The remote lifecycle can still read "open" for a bundle
                    // that was deleted here (the delete-time remote archive is
                    // best-effort and can be skipped offline), so the local
                    // delete quarantine is the authority.
                    if root
                        .join(".knit/deleted/bundles")
                        .join(format!("{}.bundle.json", remote_bundle.slug))
                        .exists()
                    {
                        return Ok(SweepStep::Quarantined);
                    }
                }
                Some(local) => {
                    if artifact.payload.is_none()
                        && local.synced_artifact_hash(&remote_name)
                            == Some(artifact.artifact_hash.as_str())
                    {
                        return Ok(SweepStep::Line(
                            bundle_branch_mapping(local),
                            out::muted("up to date").to_string(),
                        ));
                    }
                }
            }

            // An unchanged artifact is still unusable only while a previously
            // missing repository remains unavailable. Restoring a checkout or
            // reconciling membership must make it eligible without a new hash.
            if skipped_artifacts
                .get(&remote_bundle.slug)
                .is_some_and(|cached| match cached {
                    SkippedArtifact::Current {
                        artifact_hash,
                        missing_repos,
                    } => {
                        artifact_hash == &artifact.artifact_hash
                            && missing_repos.iter().any(|id| {
                                !local_project.repos.iter().any(|repo| {
                                    repo.id == *id
                                        && crate::git::is_git_worktree(&root.join(&repo.path))
                                })
                            })
                    }
                    SkippedArtifact::Legacy(_) => false,
                })
            {
                return Ok(SweepStep::Line(
                    String::new(),
                    out::muted(format!(
                        "skipped: touches repos not cloned here (unchanged); run `knit bundle pull {}`",
                        remote_bundle.slug
                    ))
                    .to_string(),
                ));
            }

            // Background artifact convergence must serialize with commits and
            // other pulls; a bundle another command holds is left for the next
            // sync instead of waiting on it.
            let Some(_lock) = crate::store::try_named_lock(root, &remote_bundle.slug)? else {
                return Ok(SweepStep::Busy);
            };
            let local: Option<ChangeGroup> = if bundle_path.exists() {
                Some(read_json(&bundle_path).with_context(|| {
                    format!("failed to read local bundle `{}`", remote_bundle.slug)
                })?)
            } else {
                None
            };

            let (mut bundle, artifact_hash) =
                resolve_export_bundle_payload(&remote, Some(&token), remote_bundle)
                    .with_context(|| format!("failed to fetch bundle `{}`", remote_bundle.slug))?;
            super::client::adopt_remote_lifecycle(&mut bundle, &remote_bundle.lifecycle_state);
            let branch_mapping = bundle_branch_mapping(&bundle);

            // A bundle touching repos this workspace does not carry (a scoped
            // clone, or a repo that failed to clone) cannot be localized. That
            // is expected for a scoped workspace, so skip it and keep going.
            let missing = repos_missing_locally(root, &bundle, &local_project);
            if !missing.is_empty() {
                let status = out::muted(format!(
                    "skipped: repo {} not cloned here; run `knit bundle pull {}`",
                    missing.join(", "),
                    remote_bundle.slug
                ))
                .to_string();
                skipped_artifacts.insert(
                    remote_bundle.slug.clone(),
                    SkippedArtifact::Current {
                        artifact_hash,
                        missing_repos: missing,
                    },
                );
                return Ok(SweepStep::Line(branch_mapping, status));
            }
            skipped_artifacts.remove(&remote_bundle.slug);

            let status;
            if let Some(mut local) = local {
                // An existing local artifact is only refreshed when the remote
                // ledger is strictly ahead (a fast-forward). Equal/local-ahead
                // artifacts are left untouched; diverged ledgers keep local.
                //
                // Record which remote artifact the local one is in sync with,
                // so the next sweep can skip this download entirely. A diverged
                // ledger is deliberately not recorded: it must keep reporting
                // divergence until the user combines the two.
                let record_synced = |local: &mut ChangeGroup| -> Result<()> {
                    if local.record_sync_target_with_web_url(
                        &remote_name,
                        &remote_bundle.id,
                        &remote.url,
                        remote_bundle.web_url.as_deref(),
                        Some(&artifact_hash),
                    ) {
                        crate::store::write_json(&bundle_path, local).with_context(|| {
                            format!("failed to write bundle `{}`", remote_bundle.slug)
                        })?;
                    }
                    Ok(())
                };
                match ledger_relation(&local.node_id_sequence(), &bundle.node_id_sequence()) {
                    LedgerRelation::Equal => {
                        record_synced(&mut local)?;
                        status = out::muted("up to date").to_string();
                    }
                    LedgerRelation::LocalAhead => {
                        record_synced(&mut local)?;
                        status = out::muted("local ahead").to_string();
                    }
                    LedgerRelation::Diverged => {
                        status = out::warn(super::divergence_message(&local)).to_string()
                    }
                    LedgerRelation::RemoteAhead => {
                        bundle = localize_bundle(bundle, &local_project).with_context(|| {
                            format!("failed to localize bundle `{}`", remote_bundle.slug)
                        })?;
                        // Localizing wipes checkout recordings (they are per
                        // machine); carry over this workspace's so an artifact
                        // fast-forward does not orphan existing worktrees.
                        for repo in &mut bundle.repos {
                            if repo.worktree_path.is_none() {
                                repo.worktree_path = local
                                    .repos
                                    .iter()
                                    .find(|local_repo| local_repo.id == repo.id)
                                    .and_then(|local_repo| local_repo.worktree_path.clone());
                            }
                        }
                        bundle.record_sync_target_with_web_url(
                            &remote_name,
                            &remote_bundle.id,
                            &remote.url,
                            remote_bundle.web_url.as_deref(),
                            Some(&artifact_hash),
                        );
                        // The replaced local artifact may know the hosted URL
                        // from before this copy left the remote.
                        bundle.inherit_missing_sync_target_web_urls(&local);
                        if crate::commands::bundle::bundle_state(&local)
                            == crate::commands::bundle::BundleStatus::Open
                            && crate::commands::bundle::bundle_state(&bundle)
                                == crate::commands::bundle::BundleStatus::Archived
                        {
                            bundle = remove_finished_worktrees(root, &bundle_path, bundle);
                        }
                        crate::store::write_json(&bundle_path, &bundle).with_context(|| {
                            format!("failed to write bundle `{}`", remote_bundle.slug)
                        })?;
                        status = out::movement("updated").to_string();
                        return Ok(SweepStep::Fetched(branch_mapping, status));
                    }
                }
            } else {
                bundle = localize_bundle(bundle, &local_project).with_context(|| {
                    format!("failed to localize bundle `{}`", remote_bundle.slug)
                })?;
                bundle.record_sync_target_with_web_url(
                    &remote_name,
                    &remote_bundle.id,
                    &remote.url,
                    remote_bundle.web_url.as_deref(),
                    Some(&artifact_hash),
                );
                crate::store::write_json(&bundle_path, &bundle)
                    .with_context(|| format!("failed to write bundle `{}`", remote_bundle.slug))?;
                return Ok(SweepStep::Fetched(
                    branch_mapping,
                    out::movement("new").to_string(),
                ));
            }
            Ok(SweepStep::Line(branch_mapping, status))
        })();
        let print = |mapping: &str, status: &str| {
            if mapping.is_empty() {
                println!(
                    "  {} {} [{status}]",
                    out::node(&remote_bundle.slug),
                    out::muted(&remote_bundle.lifecycle_state)
                );
            } else {
                println!(
                    "  {} {} {mapping} [{status}]",
                    out::node(&remote_bundle.slug),
                    out::muted(&remote_bundle.lifecycle_state)
                );
            }
        };
        match result {
            Ok(SweepStep::Ignored) => {}
            Ok(SweepStep::Quarantined) => quarantined_count += 1,
            Ok(SweepStep::Busy) => {
                busy_count += 1;
                print("", &out::muted("busy, skipped").to_string());
            }
            Ok(SweepStep::Line(mapping, status)) => print(&mapping, &status),
            Ok(SweepStep::Fetched(mapping, status)) => {
                fetched_count += 1;
                print(&mapping, &status);
            }
            Err(error) => {
                print(
                    "",
                    &out::danger(format!("failed: {}", condensed(&error))).to_string(),
                );
                failures.push(format!("{}: {error:#}", remote_bundle.slug));
            }
        }
    }

    if quarantined_count > 0 {
        println!(
            "  {}",
            out::muted(format!(
                "{quarantined_count} locally deleted bundle(s) left deleted"
            ))
        );
    }
    save_skipped_artifacts(root, &skipped_artifacts)?;
    if busy_count > 0 {
        println!(
            "  {}",
            out::muted(format!(
                "{busy_count} bundle(s) busy in another Knit command; the next sync picks them up"
            ))
        );
    }
    if fetched_count > 0 {
        println!(
            "{} {} bundle(s) from {}",
            out::movement("fetched"),
            out::ok(fetched_count),
            out::repo(&remote_name)
        );
    } else if failures.is_empty() {
        println!(
            "{} no bundles to fetch from {}",
            out::muted("already up-to-date"),
            out::repo(&remote_name)
        );
    }
    if !failures.is_empty() {
        bail!(
            "{} bundle(s) could not be pulled from {remote_name}; the others were:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    Ok(())
}

/// What the pull sweep did with one remote bundle.
enum SweepStep {
    Ignored,
    Quarantined,
    Busy,
    /// Printed as `<slug> <state> <mapping> [<status>]`.
    Line(String, String),
    /// A local artifact was written.
    Fetched(String, String),
}

/// One line of an error chain, for a per-bundle status.
fn condensed(error: &anyhow::Error) -> String {
    format!("{error:#}")
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Machine-readable `knit bundle pull --json` result document. The shape is a
/// contract with external drivers (ivaldi); change it only deliberately.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BundlePullDocument {
    bundle: String,
    repos: Vec<BundlePullRepo>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BundlePullRepo {
    id: String,
    feature_branch: Option<String>,
    head_sha: Option<String>,
    status: &'static str,
    worktree_path: Option<String>,
}

/// `knit bundle pull <slug>`: one verb that refreshes a single bundle's
/// artifact from the sync remote, fetches its feature branches (the installed
/// credential helpers apply), and materializes fast-forwarded worktrees.
pub fn pull_bundle_by_slug(slug: &str, json: bool) -> Result<()> {
    if json {
        crate::output::route_human_lines_to_stderr();
    }
    match pull_bundle_by_slug_classified(slug) {
        Ok(document) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&document)
                        .context("failed to serialize bundle pull document")?
                );
            }
            Ok(())
        }
        Err((kind, error)) => {
            if json {
                print_json_error_envelope(kind, &error);
            }
            Err(error)
        }
    }
}

fn pull_bundle_by_slug_classified(
    slug: &str,
) -> std::result::Result<BundlePullDocument, (RemoteErrorKind, anyhow::Error)> {
    let other = |error: anyhow::Error| (RemoteErrorKind::Other, error);
    let slug = slugify(slug);

    let (root, config) = effective_workspace_config().map_err(other)?;
    let project_id = config
        .active_project
        .clone()
        .context("Bundle pull requires an active project. Run `knit init <name>` or clone one.")
        .map_err(other)?;
    let (remote_name, remote, token, export) =
        with_first_available_remote(&config, None, |name, remote, token| {
            Ok((
                name.to_string(),
                remote.clone(),
                token.to_string(),
                fetch_project_export(remote, Some(token), &project_id)?,
            ))
        })
        .map_err(|error| (RemoteErrorKind::Http, error))?;
    crate::history::append_history_events(
        &root,
        &project_id,
        &export.decoded_history_events(&project_id),
    )
    .map_err(other)?;
    let mut local_project = load_project_if_present(&root, &project_id)
        .map_err(other)?
        .with_context(|| format!("No local Knit project named `{project_id}`."))
        .map_err(other)?;

    let Some(remote_bundle) = export
        .bundles
        .iter()
        .find(|bundle| bundle.slug == slug && bundle.lifecycle_state != "deleted")
    else {
        return Err((
            RemoteErrorKind::NotFound,
            anyhow!("Remote has no bundle named `{slug}`."),
        ));
    };
    if remote_bundle.current_artifact.is_none() {
        return Err((
            RemoteErrorKind::NotFound,
            anyhow!("Remote bundle `{slug}` has no artifact to pull."),
        ));
    }
    // One named bundle, one artifact fetch (or the payload an older server
    // already inlined in the export).
    let (mut bundle, artifact_hash) =
        resolve_export_bundle_payload(&remote, Some(&token), remote_bundle)
            .map_err(|error| (RemoteErrorKind::Http, error))?;
    super::helpers::ensure_helpers_for_git(&remote_name);
    super::handoff::ensure_bundle_repositories(&root, &mut local_project, &export, &bundle)
        .map_err(other)?;
    let bundle_id = bundle.id.clone();
    if root
        .join(".knit/deleted/bundles")
        .join(format!("{bundle_id}.bundle.json"))
        .exists()
    {
        return Err((
            RemoteErrorKind::Other,
            anyhow!("Bundle `{bundle_id}` was deleted locally; restore it before pulling."),
        ));
    }

    let path = bundle_path(&root, &bundle_id);
    {
        let _lock = acquire_named_lock(&root, &bundle_id).map_err(other)?;
        if !path.exists() {
            bundle = localize_bundle(bundle, &local_project).map_err(other)?;
            bundle.record_sync_target_with_web_url(
                &remote_name,
                &remote_bundle.id,
                &remote.url,
                remote_bundle.web_url.as_deref(),
                Some(&artifact_hash),
            );
            write_json(&path, &bundle).map_err(other)?;
            crate::human!(
                "{} {} {}",
                out::node(&bundle_id),
                out::movement("fetched"),
                out::muted("bundle artifact")
            );
        } else {
            let mut local: ChangeGroup = read_json(&path).map_err(other)?;
            match ledger_relation(&local.node_id_sequence(), &bundle.node_id_sequence()) {
                LedgerRelation::Equal | LedgerRelation::LocalAhead => {
                    // The downloaded artifact is an accepted synchronization
                    // base even when the local ledger already contains it.
                    // Persist its receipt for the next force-with-lease push.
                    if local.record_sync_target_with_web_url(
                        &remote_name,
                        &remote_bundle.id,
                        &remote.url,
                        remote_bundle.web_url.as_deref(),
                        Some(&artifact_hash),
                    ) {
                        write_json(&path, &local).map_err(other)?;
                    }

                    crate::human!(
                        "{} {}",
                        out::node(&bundle_id),
                        out::muted("artifact already current")
                    );
                }
                LedgerRelation::Diverged => {
                    crate::human!(
                        "{} {}",
                        out::node(&bundle_id),
                        out::warn(super::divergence_message(&local))
                    );
                }
                LedgerRelation::RemoteAhead => {
                    let mut localized = localize_bundle(bundle, &local_project).map_err(other)?;
                    // Localizing wipes per-machine checkout recordings; carry
                    // this workspace's over so the refresh does not orphan
                    // existing worktrees.
                    for repo in &mut localized.repos {
                        if repo.worktree_path.is_none() {
                            repo.worktree_path = local
                                .repos
                                .iter()
                                .find(|local_repo| local_repo.id == repo.id)
                                .and_then(|local_repo| local_repo.worktree_path.clone());
                        }
                    }
                    localized.record_sync_target_with_web_url(
                        &remote_name,
                        &remote_bundle.id,
                        &remote.url,
                        remote_bundle.web_url.as_deref(),
                        Some(&artifact_hash),
                    );
                    localized.inherit_missing_sync_target_web_urls(&local);
                    write_json(&path, &localized).map_err(other)?;
                    crate::human!(
                        "{} {} {}",
                        out::node(&bundle_id),
                        out::movement("advanced"),
                        out::muted("bundle artifact")
                    );
                }
            }
        }
    }

    // Fetch feature branches, create missing worktrees, fast-forward to the
    // recorded heads — the same machinery a clone-time materialize uses. The
    // installed exact-host credential helpers carry non-public repo access.
    super::helpers::ensure_helpers_for_git(&remote_name);
    materialize_imported_bundle(&root, &bundle_id).map_err(other)?;
    super::landing::pull_plans_scoped(Some(&project_id), &remote_name, false, Some(&bundle_id))
        .map_err(other)?;

    let saved: ChangeGroup = read_json(&path).map_err(other)?;
    let repos = saved
        .repos
        .iter()
        .map(|repo| BundlePullRepo {
            id: repo.id.clone(),
            feature_branch: repo.feature_branch.clone(),
            head_sha: repo.head_sha.clone(),
            status: "pulled",
            worktree_path: repo.worktree_path.as_ref().map(|worktree_path| {
                let candidate = std::path::PathBuf::from(worktree_path);
                if candidate.is_absolute() {
                    candidate.display().to_string()
                } else {
                    root.join(candidate).display().to_string()
                }
            }),
        })
        .collect::<Vec<_>>();

    crate::human!(
        "{} {} {} repo(s) ready",
        out::movement("pulled"),
        out::node(&bundle_id),
        repos.len()
    );

    Ok(BundlePullDocument {
        bundle: bundle_id,
        repos,
    })
}

/// Render a bundle's repo -> feature-branch mapping for fetch/list output, so
/// discovery answers "which branches does this bundle map to" without opening
/// the artifact.
fn bundle_branch_mapping(bundle: &ChangeGroup) -> String {
    bundle
        .repos
        .iter()
        .map(|repo| {
            let branch = repo
                .feature_branch
                .clone()
                .unwrap_or_else(|| format!("knit/{}", bundle.id));
            format!("{} -> {}", out::repo(&repo.id), out::branch(&branch))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A bundle closed on the remote leaves its clean checkouts behind here the
/// same way a local archive would; checkouts with changes are kept.
fn remove_finished_worktrees(root: &Path, path: &Path, bundle: ChangeGroup) -> ChangeGroup {
    let mut active =
        crate::store::ActiveBundle::unlocked(root.to_path_buf(), path.to_path_buf(), bundle);
    if let Err(error) = crate::commands::clean::clean_worktrees_for_bundle(&mut active, false) {
        println!(
            "  {} {error:#}",
            out::warn(format!(
                "{} closed remotely; checkouts kept:",
                active.bundle.id
            ))
        );
    }
    active.bundle
}

#[cfg(test)]
mod publishing_roundtrip_tests {
    use super::*;
    #[test]
    fn complete_pull_imports_policy_extensions_but_partial_export_preserves_local() {
        let root = std::env::temp_dir().join(format!(
            "knit-policy-pull-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".knit/projects")).unwrap();
        let mut project = KnitProject::new("example".into(), now_iso());
        let policy = serde_json::json!({"draft":"dependents","future":{"keep":true}});
        let mut incoming = project.clone();
        incoming.publish = Some(serde_json::from_value(policy.clone()).unwrap());
        let mut export:RemoteProjectExport=serde_json::from_value(serde_json::json!({"project":{"slug":"example"},"knitProject":incoming,"repositories":[],"bundles":[]})).unwrap();
        reconcile_project_publish(&root, &mut project, &export).unwrap();
        let saved: KnitProject = read_json(&project_path(&root, "example")).unwrap();
        assert_eq!(serde_json::to_value(saved.publish).unwrap(), policy);
        export.omitted_repository_count = Some(1);
        export.knit_project.as_mut().unwrap().publish =
            Some(serde_json::from_value(serde_json::json!({"draft":"all"})).unwrap());
        reconcile_project_publish(&root, &mut project, &export).unwrap();
        assert_eq!(serde_json::to_value(&project.publish).unwrap(), policy);
        export.omitted_repository_count = Some(0);
        for incoming in [serde_json::json!({}), serde_json::json!({"publish":null})] {
            project.publish = Some(serde_json::from_value(policy.clone()).unwrap());
            let mut document = serde_json::to_value(export.knit_project.as_ref().unwrap()).unwrap();
            document.as_object_mut().unwrap().remove("publish");
            if incoming.get("publish").is_some() {
                document["publish"] = serde_json::Value::Null;
            }
            export.knit_project = Some(serde_json::from_value(document).unwrap());
            reconcile_project_publish(&root, &mut project, &export).unwrap();
            let saved: KnitProject = read_json(&project_path(&root, "example")).unwrap();
            assert!(project.publish.is_none());
            assert!(saved.publish.is_none());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
