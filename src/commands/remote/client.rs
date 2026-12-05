//! Sync remote HTTP client: native HTTP request transport, remote/token/config
//! resolution, project-export fetching, and localizing remote bundles onto the
//! local project's repos.

use super::{HttpResponse, RemoteBundleDetail, RemoteExportBundle, RemoteProjectExport};
use crate::bounded_http::{
    is_timeout, run_with_stall_limit, seconds, transport_timed_out, ProgressReader, Stalled,
};
use crate::checkout::is_in_place;
use crate::git::{
    branch_exists, current_branch, git_output, git_output_with_env, is_ancestor, ref_exists,
    rev_parse,
};
use crate::ids::slugify;
use crate::model::{
    BundleState, ChangeGroup, KnitConfig, KnitProject, KnitRemote, ProjectRepoEntry, RepoEntry,
};
use crate::store::{
    find_knit_root, load_config, load_effective_config, project_path, read_json, ActiveBundle,
};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiEnvelope<T> {
    data: T,
}

pub(super) fn workspace_config() -> Result<(PathBuf, KnitConfig)> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let root = find_knit_root(&cwd).context("No Knit workspace found.")?;
    let config = load_config(&root)?;
    Ok((root, config))
}

pub(super) fn effective_workspace_config() -> Result<(PathBuf, KnitConfig)> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let root = find_knit_root(&cwd).context("No Knit workspace found.")?;
    let config = load_effective_config(&root)?;
    Ok((root, config))
}

pub(super) fn resolve_project_id(
    root: &Path,
    config: &KnitConfig,
    name: Option<&str>,
) -> Result<String> {
    let project_id = name
        .map(slugify)
        .or_else(|| config.active_project.clone())
        .context("No project selected. Pass a project name or run `knit init <name>`.")?;
    if !project_path(root, &project_id).exists() {
        bail!("No local Knit project named `{project_id}`.");
    }
    Ok(project_id)
}

pub(crate) fn resolve_remote<'a>(config: &'a KnitConfig, name: &str) -> Result<&'a KnitRemote> {
    let remote_name = slugify(name);
    config.remotes.get(&remote_name).with_context(|| {
        format!("No remote named `{remote_name}`. Run `knit remote add {remote_name} <url>` first.")
    })
}

pub(crate) fn resolve_token(name: &str, remote: &KnitRemote) -> Result<String> {
    token_from_env(&slugify(name))
        .or_else(|| remote.token.clone())
        .context("No remote token configured. Set KNIT_REMOTE_<NAME>_TOKEN, KNIT_REMOTE_TOKEN, or `knit remote token <name> <token>`.")
}

pub(super) fn token_from_env(name: &str) -> Option<String> {
    let env_name = format!(
        "KNIT_REMOTE_{}_TOKEN",
        name.chars()
            .map(|ch| if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase()
            } else {
                '_'
            })
            .collect::<String>()
    );
    std::env::var(env_name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("KNIT_REMOTE_TOKEN").ok())
        .filter(|value| !value.trim().is_empty())
}

/// Return the sync remotes in priority order. By default the remotes list
/// itself is the sync set: every configured remote participates, names carry no
/// special meaning. An explicit `syncRemotes` (or legacy `syncRemote`) narrows
/// that set for configs that want some remotes excluded from routine sync.
pub fn configured_sync_remote_names(config: &KnitConfig) -> Vec<String> {
    let mut names = Vec::new();
    if !config.sync_remotes.is_empty() {
        for name in &config.sync_remotes {
            push_unique_remote_name(&mut names, name);
        }
    }
    if names.is_empty() {
        if let Some(name) = config.sync_remote.as_deref() {
            push_unique_remote_name(&mut names, name);
        }
    }
    if names.is_empty() {
        for name in config.remotes.keys() {
            push_unique_remote_name(&mut names, name);
        }
    }
    names
}

/// Run `attempt` against each configured sync remote in priority order and
/// return the first success. An unreachable remote is reported and skipped; the
/// last candidate's error (or an explicit override's error) propagates, so the
/// call only fails when no remote could serve it. Read paths (pull, fetch,
/// history) use this; push paths fan out over every remote instead.
pub(super) fn with_first_available_remote<T>(
    config: &KnitConfig,
    remote_override: Option<&str>,
    attempt: impl Fn(&SyncClient) -> Result<T>,
) -> Result<T> {
    first_available_client(config, remote_override, attempt).map(|(_, value)| value)
}

/// [`with_first_available_remote`], also handing back the client that answered.
pub(super) fn first_available_client<T>(
    config: &KnitConfig,
    remote_override: Option<&str>,
    attempt: impl Fn(&SyncClient) -> Result<T>,
) -> Result<(SyncClient, T)> {
    let candidates = SyncClient::for_remotes(config, remote_override);
    if candidates.is_empty() {
        bail!("No sync remote configured. Run `knit remote add <name> <url>` first.");
    }
    let explicit = remote_override.is_some();
    let last = candidates.len() - 1;
    for (index, (remote_name, client)) in candidates.into_iter().enumerate() {
        match client.and_then(|client| attempt(&client).map(|value| (client, value))) {
            Ok(found) => return Ok(found),
            Err(error) => {
                if explicit || index == last {
                    return Err(error);
                }
                println!(
                    "{} {error:#}",
                    crate::output::warn(format!("remote {remote_name} unavailable, trying next:"))
                );
            }
        }
    }
    unreachable!("candidates checked non-empty above")
}

pub(super) fn explicit_remote_names(remote_overrides: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    for name in remote_overrides {
        push_unique_remote_name(&mut names, name);
    }
    names
}

pub(super) fn resolve_sync_remote_names(
    config: &KnitConfig,
    remote_overrides: &[String],
) -> Vec<String> {
    if remote_overrides.is_empty() {
        configured_sync_remote_names(config)
    } else {
        explicit_remote_names(remote_overrides)
    }
}

fn push_unique_remote_name(names: &mut Vec<String>, name: &str) {
    let name = slugify(name);
    if !name.is_empty() && !names.contains(&name) {
        names.push(name);
    }
}

/// Resolve the primary sync remote: the first name `configured_sync_remote_names`
/// returns. Callers that can address only one remote (per-record deletes,
/// archive-by-id) use this; fan-out callers iterate the full list instead.
pub(super) fn resolve_sync_remote_name(config: &KnitConfig) -> Result<String> {
    configured_sync_remote_names(config).into_iter().next().context(
        "No sync remote configured. Run `knit remote add <name> <url>`, `knit config set sync-remote <name>`, or use explicit prune flags instead of --all.",
    )
}

pub(super) fn load_project_if_present(
    root: &Path,
    project_id: &str,
) -> Result<Option<KnitProject>> {
    let path = project_path(root, project_id);
    if path.exists() {
        read_json(&path).map(Some)
    } else {
        Ok(None)
    }
}

/// Fetch the project export. The request is always for the slim shape: bundle
/// records with artifact metadata but no payloads, and no history events. One
/// response carrying every bundle payload plus the whole history ledger is
/// what a large project cannot serve without exhausting the server's memory;
/// payloads are fetched per bundle (see [`fetch_bundle_artifact`]) and history
/// through its own endpoint. A server that ignores the parameters still
/// answers with the full shape, and callers use whatever it inlined.
pub(super) fn fetch_project_export(
    client: &SyncClient,
    project_identifier: &str,
) -> Result<RemoteProjectExport> {
    let (owner, slug) = split_project_identifier(project_identifier);
    let path = match owner {
        Some(owner) => {
            format!("/projects/{slug}/export?artifacts=none&history=false&owner={owner}")
        }
        None => format!("/projects/{slug}/export?artifacts=none&history=false"),
    };
    let raw: Value = client.request_json("GET", &path, None)?;
    let landing_recipe_hash = raw
        .get("knitProject")
        .filter(|project| project.is_object())
        .map(|project| {
            let landing = project
                .get("landing")
                .filter(|landing| !matches!(landing, Value::Null | Value::Bool(false)))
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            super::landing::document_hash(&landing)
        });
    let mut export: RemoteProjectExport =
        serde_json::from_value(raw).context("failed to decode the project export")?;
    export.landing_recipe_hash = landing_recipe_hash;
    drop_records_contradicting_membership(&mut export);
    Ok(export)
}

/// A bundle pushed from a fork checkout leaves the fork in the server's
/// repository inventory under the member's id. Membership names the
/// repository everyone clones, so a record that shares a member's id but not
/// its remote is that fork, never a second copy of the member.
fn drop_records_contradicting_membership(export: &mut RemoteProjectExport) {
    let Some(membership) = export.knit_project.as_ref() else {
        return;
    };
    let remotes: BTreeMap<&str, &str> = membership
        .repos
        .iter()
        .filter_map(|entry| Some((entry.id.as_str(), entry.remote.as_deref()?)))
        .collect();
    export.repositories.retain(|record| {
        let local_id = super::clone::export_repo_local_id(record);
        match (remotes.get(local_id.as_str()), record.remote_url.as_deref()) {
            (Some(member), Some(url)) => super::handoff::same_repository_url(member, url),
            _ => true,
        }
    });
}

/// Fetch one bundle's current artifact by remote bundle id, returning the
/// decoded payload and the artifact's hash. The server builds each payload in
/// memory, so callers fetch them one at a time or with a small concurrency.
pub(super) fn fetch_bundle_artifact(
    client: &SyncClient,
    remote_bundle_id: &str,
    bundle_slug: &str,
) -> Result<(ChangeGroup, String)> {
    let detail: RemoteBundleDetail = client
        .request_json(
            "GET",
            &format!("/bundles/{remote_bundle_id}?include=artifact"),
            None,
        )
        .with_context(|| {
            format!("failed to fetch the artifact for remote bundle `{bundle_slug}`")
        })?;
    let artifact = detail
        .current_artifact
        .with_context(|| format!("Remote bundle `{bundle_slug}` has no current artifact."))?;
    let payload = artifact
        .payload
        .with_context(|| format!("Remote bundle `{bundle_slug}` returned no artifact payload."))?;
    Ok((
        decode_bundle_payload(&payload, bundle_slug)?,
        artifact.artifact_hash,
    ))
}

/// Resolve an export entry's bundle payload: use the payload the server
/// inlined when it ignored the slim request (older deployments), otherwise
/// fetch that one bundle's artifact.
pub(super) fn resolve_export_bundle_payload(
    client: &SyncClient,
    entry: &RemoteExportBundle,
) -> Result<(ChangeGroup, String)> {
    let artifact = entry
        .current_artifact
        .as_ref()
        .with_context(|| format!("Remote bundle `{}` has no current artifact.", entry.slug))?;
    match artifact.payload.as_ref() {
        Some(payload) => Ok((
            decode_bundle_payload(payload, &entry.slug)?,
            artifact.artifact_hash.clone(),
        )),
        None => fetch_bundle_artifact(client, &entry.id, &entry.slug),
    }
}

/// Split an `owner/slug` clone reference into its parts. A bare identifier (no
/// `/`) resolves by slug alone, preserving the historical behavior used by
/// local project ids. Each segment is slugified so it is URL-safe and matches
/// how the hosted server stores usernames, org slugs, and project slugs.
pub(super) fn split_project_identifier(identifier: &str) -> (Option<String>, String) {
    match identifier.split_once('/') {
        Some((owner, slug)) if !owner.trim().is_empty() && !slug.trim().is_empty() => {
            (Some(slugify(owner)), slugify(slug))
        }
        _ => (None, slugify(identifier)),
    }
}

pub(super) fn decode_bundle_payload(payload: &Value, bundle_slug: &str) -> Result<ChangeGroup> {
    serde_json::from_value(payload.clone()).with_context(|| {
        format!("Remote bundle `{bundle_slug}` does not contain a supported Knit bundle payload.")
    })
}

/// The local project repo a bundle repo entry stands for: the same id, or the
/// same repository under an older id (a repo renamed in the project keeps its
/// forge URL in the bundles recorded before the rename).
pub(super) fn project_repo_for<'a>(
    repo: &RepoEntry,
    project: &'a KnitProject,
) -> Option<&'a ProjectRepoEntry> {
    project
        .repos
        .iter()
        .find(|project_repo| project_repo.id == repo.id)
        .or_else(|| {
            let remote = repo.remote.as_deref()?;
            project.repos.iter().find(|project_repo| {
                project_repo.remote.as_deref().is_some_and(|local| {
                    super::handoff::same_repository_url(
                        &local.to_ascii_lowercase(),
                        &remote.to_ascii_lowercase(),
                    )
                })
            })
        })
}

/// True for bundles that are finished history: nothing is checked out for
/// them, so they import even when a repo they touched is gone.
pub(super) fn is_history_bundle(bundle: &ChangeGroup) -> bool {
    crate::commands::bundle::bundle_state(bundle) != crate::commands::bundle::BundleStatus::Open
}

/// Apply the remote record's lifecycle to a payload that still reads open: a
/// bundle archived on the remote (a delete elsewhere archives only the record)
/// is finished history even when its last artifact predates that.
pub(super) fn adopt_remote_lifecycle(bundle: &mut ChangeGroup, lifecycle_state: &str) {
    if is_history_bundle(bundle) {
        return;
    }
    bundle.state = match lifecycle_state {
        "open" | "deleted" => return,
        "closed" => Some(BundleState::Closed),
        _ => Some(BundleState::Archived),
    };
}

pub(super) fn localize_bundle(
    mut bundle: ChangeGroup,
    project: &KnitProject,
) -> Result<ChangeGroup> {
    bundle.project_id = Some(project.id.clone());
    let history = is_history_bundle(&bundle);
    for repo in &mut bundle.repos {
        repo.worktree_path = None;
        let Some(local) = project_repo_for(repo, project) else {
            if history {
                continue;
            }
            bail!(
                "{}: remote bundle references a repo that is not in local project `{}`.",
                repo.id,
                project.id
            );
        };
        repo.path = local.path.clone();
        if !crate::contribution::configured(repo) {
            repo.remote = local.remote.clone().or_else(|| repo.remote.clone());
            repo.base_branch = local.base_branch.clone();
        }
        repo.checkout_mode = local.checkout_mode;
    }
    Ok(bundle)
}

#[derive(Debug)]
pub(super) struct MissingRemoteBranch {
    pub(super) repo_id: String,
    pub(super) branch: String,
    detail: String,
}

impl MissingRemoteBranch {
    pub(super) fn summary(&self) -> String {
        format!("{}: origin has no branch {}", self.repo_id, self.branch)
    }
}

#[derive(Debug)]
pub(super) struct MissingRemoteBranches(pub(super) Vec<MissingRemoteBranch>);

impl std::fmt::Display for MissingRemoteBranches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let details = self
            .0
            .iter()
            .map(|entry| {
                format!(
                    "{}: failed to fetch origin/{}: {}",
                    entry.repo_id, entry.branch, entry.detail
                )
            })
            .collect::<Vec<_>>();
        write!(f, "{}", details.join("; "))
    }
}

impl std::error::Error for MissingRemoteBranches {}

/// Feature branches fetched from origin before a pull walks its bundles: one
/// `git fetch` per source repository instead of one per bundle and repository.
#[derive(Default)]
pub(super) struct FetchedBranches(BTreeMap<PathBuf, BTreeMap<String, Option<String>>>);

impl FetchedBranches {
    pub(super) fn fetch(bundles: &[ChangeGroup]) -> Result<Self> {
        let mut wanted: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
        for repo in bundles.iter().flat_map(|bundle| &bundle.repos) {
            if crate::contribution::configured(repo) {
                continue;
            }
            if let Some(branch) = repo.feature_branch.as_deref() {
                wanted
                    .entry(PathBuf::from(&repo.path))
                    .or_default()
                    .insert(branch.to_string());
            }
        }
        let jobs: Vec<(PathBuf, BTreeSet<String>)> = wanted.into_iter().collect();
        let results = crate::parallel::fan_out(
            &jobs,
            crate::parallel::git_jobs()?,
            |(path, _)| path.display().to_string(),
            |(path, branches)| Ok(fetch_origin_branches(path, branches)),
            |_, _| {},
        );
        Ok(Self(
            jobs.into_iter()
                .zip(results)
                .filter_map(|((path, _), result)| Some((path, result.ok()?)))
                .collect(),
        ))
    }

    /// `Some(None)` when `branch` arrived, `Some(Some(detail))` when origin
    /// lacks it, `None` when it was not fetched here.
    fn get(&self, repo_path: &Path, branch: &str) -> Option<Option<&str>> {
        self.0
            .get(repo_path)?
            .get(branch)
            .map(|outcome| outcome.as_deref())
    }
}

/// One `git fetch origin <branches>`; a branch origin lacks fails the whole
/// fetch, so it is set aside and the rest fetched again. Branches left out of
/// the result are fetched by each bundle on its own, which reports the error.
fn fetch_origin_branches(
    repo_path: &Path,
    branches: &BTreeSet<String>,
) -> BTreeMap<String, Option<String>> {
    let mut outcome = BTreeMap::new();
    if git_output(repo_path, ["remote", "get-url", "origin"]).is_err() {
        return outcome;
    }
    let mut pending: Vec<&str> = branches.iter().map(String::as_str).collect();
    while !pending.is_empty() {
        let mut args = vec!["fetch", "origin"];
        args.extend(&pending);
        let detail = match git_output_with_env(repo_path, args, &[("LC_ALL", "C")]) {
            Ok(_) => {
                outcome.extend(pending.iter().map(|branch| (branch.to_string(), None)));
                break;
            }
            Err(error) => format!("{error:#}"),
        };
        let absent: Vec<&str> = pending
            .iter()
            .copied()
            .filter(|branch| {
                let fatal = format!("fatal: couldn't find remote ref {branch}");
                detail.lines().any(|line| line.trim() == fatal)
                    && origin_lacks_ref(repo_path, branch)
            })
            .collect();
        if absent.is_empty() {
            break;
        }
        for branch in &absent {
            outcome.insert(
                branch.to_string(),
                Some(format!("fatal: couldn't find remote ref {branch}")),
            );
        }
        pending.retain(|branch| !absent.contains(branch));
    }
    outcome
}

fn origin_lacks_ref(repo_path: &Path, branch: &str) -> bool {
    match git_output_with_env(
        repo_path,
        [
            "ls-remote".to_string(),
            "origin".to_string(),
            format!("refs/heads/{branch}"),
        ],
        &[("LC_ALL", "C")],
    ) {
        Ok(refs) => refs.trim().is_empty(),
        Err(_) => false,
    }
}

// Confirm the exact Git diagnostic against the remote before allowing clone to recover.
fn origin_lacks_branch(repo_path: &Path, branch: &str, fetch_error: &str) -> bool {
    let wrapper = format!(
        "git fetch origin {branch} failed in {}: ",
        repo_path.display()
    );
    let Some(stderr_text) = fetch_error.strip_prefix(&wrapper) else {
        return false;
    };
    let fatal = format!("fatal: couldn't find remote ref {branch}");
    stderr_text.lines().any(|line| line.trim() == fatal) && origin_lacks_ref(repo_path, branch)
}

/// Fetch and create each repository's feature branch. Branches in `fetched`
/// are not fetched again.
pub(super) fn prepare_feature_branches(
    bundle: &ChangeGroup,
    fetched: Option<&FetchedBranches>,
) -> Result<()> {
    crate::contribution::validate_bundle(bundle)?;
    // Fetch every repo before creating local branches: a skipped bundle stays unmaterialized.
    let mut missing = Vec::new();
    for repo in &bundle.repos {
        let Some(branch) = repo.feature_branch.as_deref() else {
            continue;
        };
        let repo_path = PathBuf::from(&repo.path);
        if crate::contribution::configured(repo) {
            crate::contribution::fetch_ref(&repo_path, repo, branch, true)?;
            continue;
        }
        if git_output(&repo_path, ["remote", "get-url", "origin"]).is_err() {
            continue;
        }
        match fetched.and_then(|fetched| fetched.get(&repo_path, branch)) {
            Some(Some(detail)) => {
                missing.push(MissingRemoteBranch {
                    repo_id: repo.id.clone(),
                    branch: branch.to_string(),
                    detail: detail.to_string(),
                });
                continue;
            }
            Some(None) => {}
            // Authentication comes from the installed Git credential helpers.
            None => {
                if let Err(error) =
                    git_output_with_env(&repo_path, ["fetch", "origin", branch], &[("LC_ALL", "C")])
                {
                    let detail = format!("{error:#}");
                    if origin_lacks_branch(&repo_path, branch, &detail) {
                        missing.push(MissingRemoteBranch {
                            repo_id: repo.id.clone(),
                            branch: branch.to_string(),
                            detail,
                        });
                        continue;
                    }
                    let error = if super::clone::is_auth_shaped_failure(&detail) {
                        anyhow::anyhow!("{error:#}; {}", super::credentials::NO_ACCESS_HINT)
                    } else {
                        error
                    };
                    return Err(
                        error.context(format!("{}: failed to fetch origin/{branch}", repo.id))
                    );
                }
            }
        }
        let remote_ref = format!("origin/{branch}");
        if !ref_exists(&repo_path, &remote_ref) {
            bail!("{}: fetched branch {remote_ref} was not found.", repo.id);
        }
    }
    if !missing.is_empty() {
        return Err(MissingRemoteBranches(missing).into());
    }

    for repo in &bundle.repos {
        let Some(branch) = repo.feature_branch.as_deref() else {
            continue;
        };
        let repo_path = PathBuf::from(&repo.path);
        if crate::contribution::configured(repo) {
            let reference = crate::contribution::role_ref(repo, branch, true)?;
            if !branch_exists(&repo_path, branch) {
                git_output(&repo_path, ["branch", "--no-track", branch, &reference])?;
            }
            crate::contribution::track_source(&repo_path, repo, branch)?;
            continue;
        }
        if git_output(&repo_path, ["remote", "get-url", "origin"]).is_err() {
            continue;
        }
        let remote_ref = format!("origin/{branch}");
        if !branch_exists(&repo_path, branch) {
            git_output(
                &repo_path,
                [
                    OsString::from("branch"),
                    OsString::from("--track"),
                    OsString::from(branch),
                    OsString::from(&remote_ref),
                ],
            )
            .with_context(|| format!("{}: failed to create local branch {branch}", repo.id))?;
        } else {
            let _ = git_output(
                &repo_path,
                [
                    OsString::from("branch"),
                    OsString::from("--set-upstream-to"),
                    OsString::from(&remote_ref),
                    OsString::from(branch),
                ],
            );
        }
    }
    Ok(())
}

pub(super) fn ensure_remote_bundle_fast_forward(
    local: &ChangeGroup,
    remote: &ChangeGroup,
) -> Result<()> {
    crate::contribution::compatible(local, remote)?;
    for remote_repo in &remote.repos {
        let Some(remote_head) = remote_repo.head_sha.as_deref() else {
            continue;
        };
        let Some(local_repo) = local.repos.iter().find(|repo| repo.id == remote_repo.id) else {
            continue;
        };
        let Some(local_head) = local_repo.head_sha.as_deref() else {
            continue;
        };
        if local_head == remote_head {
            continue;
        }
        let repo_path = PathBuf::from(&remote_repo.path);
        if !is_ancestor(&repo_path, local_head, remote_head) {
            bail!(
                "{}: remote bundle head {} is not a fast-forward from local head {}. Push or reconcile local work before remote pull.",
                remote_repo.id,
                &remote_head[..remote_head.len().min(12)],
                &local_head[..local_head.len().min(12)]
            );
        }
    }
    Ok(())
}

pub(super) fn fast_forward_feature_checkouts(active: &mut ActiveBundle) -> Result<()> {
    let root = active.root.clone();
    let jobs: Vec<(usize, crate::model::RepoEntry, PathBuf, String)> = active
        .bundle
        .repos
        .iter()
        .enumerate()
        .filter_map(|(repo_index, repo)| {
            let branch = repo.feature_branch.as_deref()?;
            let checkout = remote_checkout_dir(&root, repo)?;
            Some((repo_index, repo.clone(), checkout, branch.to_string()))
        })
        .collect();

    if jobs.is_empty() {
        return Ok(());
    }

    let results: Vec<(String, Result<(usize, String)>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|(repo_index, repo, checkout, branch)| {
                let repo_index = *repo_index;
                let repo = repo.clone();
                let repo_id = repo.id.clone();
                let checkout = checkout.clone();
                let branch = branch.clone();
                scope.spawn(move || {
                    (
                        repo_id.clone(),
                        fast_forward_one_checkout(repo_index, &repo, &checkout, &branch),
                    )
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|handle| handle.join().expect("fast-forward worker thread panicked"))
            .collect()
    });

    let mut failures = Vec::new();
    for (repo_id, result) in results {
        match result {
            Ok((repo_index, head_sha)) => {
                active.bundle.repos[repo_index].head_sha = Some(head_sha);
            }
            Err(error) => failures.push(format!("{repo_id}: {error:#}")),
        }
    }

    if !failures.is_empty() {
        bail!("fast-forward failed:\n{}", failures.join("\n"));
    }

    active.bundle.updated_at = now_iso();
    Ok(())
}

fn fast_forward_one_checkout(
    repo_index: usize,
    repo: &crate::model::RepoEntry,
    checkout: &Path,
    branch: &str,
) -> Result<(usize, String)> {
    let repo_id = &repo.id;
    let actual = current_branch(checkout)?.unwrap_or_else(|| "(detached HEAD)".to_string());
    if actual != branch {
        bail!(
            "{repo_id}: expected feature checkout branch `{branch}`, found `{actual}` in {}.",
            checkout.display()
        );
    }
    let remote_ref = if crate::contribution::configured(repo) {
        crate::contribution::role_ref(repo, branch, true)?
    } else {
        format!("origin/{branch}")
    };
    if ref_exists(checkout, &remote_ref) {
        git_output(checkout, ["merge", "--ff-only", &remote_ref])
            .with_context(|| format!("{repo_id}: failed to fast-forward {branch}"))?;
    }
    let head_sha = rev_parse(checkout, "HEAD")
        .with_context(|| format!("{repo_id}: failed to read feature checkout HEAD"))?;
    Ok((repo_index, head_sha))
}

fn remote_checkout_dir(root: &Path, repo: &RepoEntry) -> Option<PathBuf> {
    if let Some(path) = &repo.worktree_path {
        let path = PathBuf::from(path);
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        return path.exists().then_some(path);
    }
    if is_in_place(repo) {
        let path = PathBuf::from(&repo.path);
        return path.exists().then_some(path);
    }
    None
}

pub(super) fn decode_response<T: DeserializeOwned>(response: HttpResponse) -> Result<T> {
    if !(200..300).contains(&response.status) {
        bail!(
            "Sync remote returned HTTP {}: {}",
            response.status,
            response.body.trim()
        );
    }
    let envelope: ApiEnvelope<T> =
        serde_json::from_str(&response.body).context("failed to parse remote response")?;
    Ok(envelope.data)
}

const MAX_RESPONSE_BYTES: u64 = 512 * 1024 * 1024;

/// How long a sync remote may make no progress before the request fails:
/// from the start of the request until the response head has arrived, and
/// between any two reads of the body after that. There is deliberately no
/// limit on the whole transfer, so a large export on a slow link finishes as
/// long as bytes keep arriving.
const REMOTE_STALL_LIMIT: Duration = Duration::from_secs(120);
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How one exchange with a sync remote ended short of a response.
enum ExchangeFailure {
    Transport { message: String, timed_out: bool },
    Body(std::io::Error),
}

/// One sync remote: its name, URL and token, and one pooled connection agent
/// every request to it shares.
pub(crate) struct SyncClient {
    pub(crate) name: String,
    pub(crate) url: String,
    token: Option<String>,
    agent: ureq::Agent,
    stall_limit: Duration,
    requests: AtomicUsize,
}

impl SyncClient {
    pub(crate) fn new(name: &str, remote: &KnitRemote, token: Option<String>) -> Self {
        Self::with_stall_limit(name, remote, token, REMOTE_STALL_LIMIT)
    }

    fn with_stall_limit(
        name: &str,
        remote: &KnitRemote,
        token: Option<String>,
        stall_limit: Duration,
    ) -> Self {
        // The socket timeouts make an idle connection fail on its own. ureq
        // applies them to one read or write at a time and not at all to name
        // resolution, so `run_with_stall_limit` enforces the same limit on the
        // clock, whatever the socket is doing.
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(REMOTE_CONNECT_TIMEOUT.min(stall_limit))
            .timeout_read(stall_limit)
            .timeout_write(stall_limit)
            .build();
        Self {
            name: name.to_string(),
            url: remote.url.clone(),
            token: token.filter(|token| !token.trim().is_empty()),
            agent,
            stall_limit,
            requests: AtomicUsize::new(0),
        }
    }

    /// The configured remote `name` with its token resolved.
    pub(crate) fn resolve(config: &KnitConfig, name: &str) -> Result<Self> {
        let remote = resolve_remote(config, name)?;
        let token = resolve_token(name, remote)?;
        Ok(Self::new(&slugify(name), remote, Some(token)))
    }

    /// A client for each sync remote in priority order (or only the named
    /// override), with the reason when one cannot be set up.
    pub(super) fn for_remotes(
        config: &KnitConfig,
        remote_override: Option<&str>,
    ) -> Vec<(String, Result<Self>)> {
        let names = match remote_override {
            Some(name) => vec![slugify(name)],
            None => configured_sync_remote_names(config),
        };
        names
            .into_iter()
            .map(|name| {
                let client = Self::resolve(config, &name);
                (name, client)
            })
            .collect()
    }

    /// How many HTTP exchanges this client has made, retries included.
    #[cfg(test)]
    pub(crate) fn requests(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }

    /// One request. GETs that meet a busy or restarting remote (429, 502,
    /// 503, 504, a reset connection) are repeated; other methods are not.
    pub(super) fn request(
        &self,
        method: &str,
        path: &str,
        payload: Option<&Value>,
    ) -> Result<HttpResponse> {
        if method == "GET" {
            self.request_retrying(method, path, payload)
        } else {
            self.exchange(method, path, payload)
        }
    }

    pub(super) fn request_json<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        payload: Option<&Value>,
    ) -> Result<T> {
        decode_response(self.request(method, path, payload)?)
    }

    /// [`Self::request`] with the transient-failure retries for a write the
    /// server deduplicates, such as a content-addressed artifact upload.
    pub(super) fn request_retrying(
        &self,
        method: &str,
        path: &str,
        payload: Option<&Value>,
    ) -> Result<HttpResponse> {
        let mut busy = None;
        let result = crate::retry::retry_transient(
            &format!("{method} {path}"),
            crate::retry::FORGE_ATTEMPTS,
            classify_sync_failure,
            || {
                let response = self.exchange(method, path, payload)?;
                if matches!(response.status, 429 | 502 | 503 | 504) {
                    let failure = crate::retry::HttpFailure {
                        status: response.status,
                        retry_after: None,
                        detail: response.body.clone(),
                        message: format!("Sync remote returned HTTP {}", response.status),
                    };
                    busy = Some(response);
                    return Err(failure.into());
                }
                Ok(response)
            },
        );
        match (result, busy) {
            (Ok(response), _) => Ok(response),
            (Err(error), Some(response))
                if error.downcast_ref::<crate::retry::HttpFailure>().is_some() =>
            {
                Ok(response)
            }
            (Err(error), _) => Err(error),
        }
    }

    fn exchange(&self, method: &str, path: &str, payload: Option<&Value>) -> Result<HttpResponse> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let stall_limit = self.stall_limit;
        let url = format!("{}{}", api_base_url(&self.url), path);
        let body = payload
            .map(serde_json::to_string)
            .transpose()
            .context("failed to serialize request body")?;
        let request = self
            .agent
            .request(method, &url)
            .set("content-type", "application/json");
        let request = match self.token.as_deref() {
            Some(token) => request.set("authorization", &format!("Bearer {token}")),
            None => request,
        };
        let exchange = run_with_stall_limit(stall_limit, move |heartbeat| {
            let result = match &body {
                Some(body) => request.send_string(body),
                None => request.call(),
            };
            let response = match result {
                Ok(response) => response,
                // Non-2xx responses still carry the API's error envelope;
                // surface them as an HttpResponse so callers keep their
                // status-based error paths.
                Err(ureq::Error::Status(_, response)) => response,
                Err(ureq::Error::Transport(transport)) => {
                    return Err(ExchangeFailure::Transport {
                        timed_out: transport_timed_out(&transport),
                        message: transport.to_string(),
                    })
                }
            };
            let status = response.status();
            // `into_string` stops at 10 MB, which a project's landing history
            // passes. Every chunk counts as progress, so only a body that
            // stops arriving is a stall.
            let mut body = String::new();
            ProgressReader::new(response.into_reader(), heartbeat)
                .take(MAX_RESPONSE_BYTES + 1)
                .read_to_string(&mut body)
                .map_err(ExchangeFailure::Body)?;
            Ok(HttpResponse { status, body })
        });
        let limit = seconds(stall_limit);
        let response = match exchange {
            Ok(Ok(response)) => response,
            Ok(Err(ExchangeFailure::Transport {
                message,
                timed_out: false,
            })) => bail!("Remote request failed for {url}: {message}"),
            Ok(Err(ExchangeFailure::Transport { message, .. })) => {
                // ureq leads with the URL as it parsed it; the message has it already.
                let detail = message
                    .split_once(": ")
                    .filter(|(prefix, _)| prefix.starts_with("http"))
                    .map_or(message.as_str(), |(_, detail)| detail);
                bail!("Remote request timed out for {url}: {detail}\n{STALLED_HINT}")
            }
            Ok(Err(ExchangeFailure::Body(error))) if is_timeout(&error) => bail!(
                "Remote request timed out for {url}: the response stopped arriving for {limit}\n{STALLED_HINT}"
            ),
            Ok(Err(ExchangeFailure::Body(error))) => {
                return Err(error).context("failed to read remote response body")
            }
            Err(Stalled { progress: 0, .. }) => {
                bail!("Remote request timed out for {url}: no response within {limit}\n{STALLED_HINT}")
            }
            Err(Stalled { progress, .. }) => bail!(
                "Remote request timed out for {url}: the response stopped arriving for {limit} after {progress} bytes\n{STALLED_HINT}"
            ),
        };
        if response.body.len() as u64 > MAX_RESPONSE_BYTES {
            bail!(
                "Remote response from {url} is larger than {} MB",
                MAX_RESPONSE_BYTES / (1024 * 1024)
            );
        }
        Ok(response)
    }
}

/// A busy remote and a dropped connection are worth another try; a stall is
/// not, since the caller already waited the whole stall limit for it.
fn classify_sync_failure(error: &anyhow::Error) -> crate::retry::Retryable {
    if let Some(failure) = error.downcast_ref::<crate::retry::HttpFailure>() {
        return crate::retry::Retryable::Yes {
            reason: format!("HTTP {}", failure.status),
            retry_after: failure.retry_after,
        };
    }
    let message = format!("{error:#}").to_ascii_lowercase();
    match [
        ("connection reset", "a reset connection"),
        ("connection closed", "a closed connection"),
        ("connection aborted", "an aborted connection"),
        ("broken pipe", "a broken pipe"),
        ("unexpected eof", "an unexpected EOF"),
    ]
    .into_iter()
    .find(|(marker, _)| message.contains(marker))
    {
        Some((_, reason)) => crate::retry::Retryable::Yes {
            reason: reason.to_string(),
            retry_after: None,
        },
        None => crate::retry::Retryable::No,
    }
}

/// Knit does not repeat a stalled request by itself: the caller decides.
const STALLED_HINT: &str =
    "Hint: the connection to the sync remote stalled. Run the command again to retry.";

pub(super) fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

pub(super) fn api_base_url(url: &str) -> String {
    let url = normalize_base_url(url);
    if url.ends_with("/api/v1") {
        url
    } else {
        format!("{url}/api/v1")
    }
}

/// The environment variable that overrides a named remote's stored token
/// (the name is slugified, like `token_from_env` builds it).
pub(super) fn remote_token_env_name(name: &str) -> String {
    format!(
        "KNIT_REMOTE_{}_TOKEN",
        name.chars()
            .map(|ch| if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase()
            } else {
                '_'
            })
            .collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("knit-client-test-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_git(cwd: &Path, args: &[&str]) {
        let status = crate::git::git_command(cwd).args(args).status().unwrap();
        assert!(status.success(), "git {args:?} failed in {}", cwd.display());
    }

    fn clone_repo(source: &Path, target: &Path, bare: bool) {
        let output = crate::git::git_command(Path::new("."))
            .args(["clone", "-q"])
            .args(bare.then_some("--bare"))
            .arg(source)
            .arg(target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_source_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        run_git(path, &["init", "-q", "-b", "main"]);
        run_git(path, &["config", "user.email", "test@example.com"]);
        run_git(path, &["config", "user.name", "Test"]);
        run_git(path, &["commit", "--allow-empty", "-q", "-m", "init"]);
    }

    fn repo_entry(id: &str, path: &Path, branch: &str) -> RepoEntry {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "path": path,
            "baseBranch": "main",
            "featureBranch": branch,
        }))
        .unwrap()
    }

    fn bundle_with(repo: RepoEntry) -> ChangeGroup {
        let mut bundle = ChangeGroup::new(
            "feature".into(),
            "Feature".into(),
            "2026-01-01T00:00:00Z".into(),
        );
        bundle.repos.push(repo);
        bundle
    }

    #[test]
    fn splits_owner_and_slug() {
        assert_eq!(
            split_project_identifier("marc/knit-tools"),
            (Some("marc".to_string()), "knit-tools".to_string())
        );
    }

    #[test]
    fn bare_slug_has_no_owner() {
        assert_eq!(
            split_project_identifier("knit-tools"),
            (None, "knit-tools".to_string())
        );
    }

    #[test]
    fn slugifies_each_segment() {
        assert_eq!(
            split_project_identifier("Ada Lovelace/Knit Tools"),
            (Some("ada-lovelace".to_string()), "knit-tools".to_string())
        );
    }

    #[test]
    fn empty_side_falls_back_to_bare_slug() {
        // A leading or trailing slash is not a valid owner/slug pair; treat the
        // whole thing as a bare identifier and slugify it.
        assert_eq!(
            split_project_identifier("/knit-tools"),
            (None, "knit-tools".to_string())
        );
        assert_eq!(
            split_project_identifier("marc/"),
            (None, "marc".to_string())
        );
    }

    #[test]
    fn missing_remote_branch_is_classified_without_partial_local_branches() {
        let root = temp_dir("missing-remote");
        let seed = root.join("seed");
        init_source_repo(&seed);
        let origin = root.join("origin.git");
        clone_repo(&seed, &origin, true);
        run_git(&origin, &["branch", "knit/kept", "main"]);
        let kept = root.join("kept");
        let gone = root.join("gone");
        clone_repo(&origin, &kept, false);
        clone_repo(&origin, &gone, false);

        let mut bundle = bundle_with(repo_entry("kept-repo", &kept, "knit/kept"));
        bundle
            .repos
            .push(repo_entry("gone-repo", &gone, "knit/gone"));

        let error = prepare_feature_branches(&bundle, None).unwrap_err();
        let missing = error
            .downcast_ref::<MissingRemoteBranches>()
            .map(|missing| missing.0.as_slice())
            .expect("a genuinely absent branch classifies as missing");
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].repo_id, "gone-repo");
        assert_eq!(missing[0].branch, "knit/gone");
        assert_eq!(
            missing[0].summary(),
            "gone-repo: origin has no branch knit/gone"
        );
        let message = format!("{error:#}");
        assert!(
            message.contains("couldn't find remote ref knit/gone"),
            "{message}"
        );
        assert!(!branch_exists(&kept, "knit/kept"));
        assert!(!branch_exists(&gone, "knit/gone"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn missing_ref_phrase_in_a_checkout_path_never_swallows_an_auth_failure() {
        let root = temp_dir("phrase-auth");
        let seed = root.join("seed");
        init_source_repo(&seed);
        run_git(&seed, &["branch", "knit/example-feature"]);
        let origin = root.join("origin.git");
        clone_repo(&seed, &origin, true);
        let checkout = root.join("couldn't find remote ref");
        clone_repo(&origin, &checkout, false);

        let script = root.join("fake-uploadpack.sh");
        fs::write(
            &script,
            "#!/bin/sh\necho 'fatal: Authentication failed for the repository' >&2\nexit 1\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&script, permissions).unwrap();
        }
        run_git(
            &checkout,
            &[
                "config",
                "remote.origin.uploadpack",
                script.to_str().unwrap(),
            ],
        );

        let error = prepare_feature_branches(
            &bundle_with(repo_entry("app", &checkout, "knit/example-feature")),
            None,
        )
        .unwrap_err();
        assert!(
            error
                .downcast_ref::<MissingRemoteBranches>()
                .map(|missing| missing.0.as_slice())
                .is_none(),
            "an authentication failure must not classify as a missing branch"
        );
        let message = format!("{error:#}");
        assert!(message.contains("Authentication failed"), "{message}");
        assert!(
            message.contains(super::super::credentials::NO_ACCESS_HINT),
            "the auth-shaped failure keeps its access hint: {message}"
        );

        fs::remove_dir_all(root).unwrap();
    }

    // -----------------------------------------------------------------------
    // Stalled sync remotes. Each server accepts the connection and then
    // misbehaves in one way; the request must come back with a timeout that
    // names the URL instead of blocking. `HANG_BOUND` turns a request that
    // never returns into a failed test instead of a hung suite.
    // -----------------------------------------------------------------------

    use std::io::Write;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::time::Instant;

    const STALL_LIMIT: Duration = Duration::from_secs(1);
    const HANG_BOUND: Duration = Duration::from_secs(20);

    fn loopback_server(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let serve = std::sync::Arc::new(serve);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let serve = serve.clone();
                std::thread::spawn(move || serve(stream));
            }
        });
        address
    }

    fn read_request(stream: &mut TcpStream) {
        let mut buffer = [0u8; 4096];
        let _ = stream.read(&mut buffer);
    }

    /// Hold the connection open without another byte, for longer than any
    /// test waits.
    fn go_silent(stream: TcpStream) {
        std::thread::sleep(HANG_BOUND * 3);
        drop(stream);
    }

    /// One byte every 100 ms until the client goes away: never idle long
    /// enough for a socket read timeout, never finished.
    fn trickle(mut stream: TcpStream, byte: u8) {
        while stream.write_all(&[byte]).is_ok() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn request_on_a_thread(
        base_url: String,
        stall_limit: Duration,
    ) -> (Result<HttpResponse>, Duration) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let remote = KnitRemote {
                url: base_url,
                token: None,
            };
            let client = SyncClient::with_stall_limit("test", &remote, None, stall_limit);
            let _ = sender.send(client.request("GET", "/projects/demo/export", None));
        });
        let result = receiver.recv_timeout(HANG_BOUND).unwrap_or_else(|_| {
            panic!(
                "the request was still blocked after {HANG_BOUND:?}; its limit was {stall_limit:?}"
            )
        });
        (result, started.elapsed())
    }

    fn assert_times_out(base_url: String) {
        let url = format!("{base_url}/api/v1/projects/demo/export");
        let (result, elapsed) = request_on_a_thread(base_url, STALL_LIMIT);
        let message = match result {
            Ok(response) => panic!("a stalled remote answered HTTP {}", response.status),
            Err(error) => format!("{error:#}"),
        };
        assert!(message.contains("timed out"), "{message}");
        assert!(message.contains(&url), "{message}");
        assert!(
            elapsed < STALL_LIMIT * 5,
            "a {STALL_LIMIT:?} limit took {elapsed:?}: {message}"
        );
    }

    #[test]
    fn a_remote_that_accepts_and_never_answers_times_out() {
        let address = loopback_server(go_silent);
        assert_times_out(format!("http://{address}"));
    }

    #[test]
    fn an_https_remote_that_never_starts_the_tls_handshake_times_out() {
        let address = loopback_server(go_silent);
        assert_times_out(format!("https://{address}"));
    }

    #[test]
    fn a_tls_handshake_that_only_trickles_times_out() {
        let address = loopback_server(|mut stream| {
            read_request(&mut stream);
            // The header of a 16000-byte TLS handshake record and the start
            // of a ServerHello of matching length; the rest never completes.
            let _ = stream.write_all(&[0x16, 0x03, 0x03, 0x3e, 0x80, 0x02, 0x00, 0x3e, 0x7c]);
            trickle(stream, 0);
        });
        assert_times_out(format!("https://{address}"));
    }

    #[test]
    fn a_response_head_that_only_trickles_times_out() {
        let address = loopback_server(|mut stream| {
            read_request(&mut stream);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nx-padding: ");
            trickle(stream, b'a');
        });
        assert_times_out(format!("http://{address}"));
    }

    #[test]
    fn a_response_body_that_stops_midway_times_out() {
        let address = loopback_server(|mut stream| {
            read_request(&mut stream);
            let _ =
                stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100000\r\n\r\n{\"data\":");
            go_silent(stream);
        });
        assert_times_out(format!("http://{address}"));
    }

    #[test]
    fn a_slow_download_that_keeps_arriving_outlives_the_stall_limit() {
        // 50 chunks 50 ms apart: about 2.5 s in total against a 1 s limit,
        // with no gap anywhere near the limit.
        const CHUNKS: usize = 50;
        let chunk = "x".repeat(1000);
        let expected = chunk.repeat(CHUNKS);
        let address = loopback_server(move |mut stream| {
            read_request(&mut stream);
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                chunk.len() * CHUNKS
            );
            let _ = stream.write_all(head.as_bytes());
            for _ in 0..CHUNKS {
                std::thread::sleep(Duration::from_millis(50));
                if stream.write_all(chunk.as_bytes()).is_err() {
                    return;
                }
            }
        });
        let (result, elapsed) = request_on_a_thread(format!("http://{address}"), STALL_LIMIT);
        let response = result.unwrap_or_else(|error| {
            panic!("a download that kept arriving failed after {elapsed:?}: {error:#}")
        });
        assert_eq!(response.status, 200);
        assert_eq!(response.body, expected);
        assert!(
            elapsed > STALL_LIMIT,
            "the download finished in {elapsed:?}, so it never outlived the limit"
        );
    }

    #[test]
    fn a_get_that_meets_a_busy_remote_is_repeated_on_the_same_client() {
        let served = std::sync::Arc::new(AtomicU32::new(0));
        let count = served.clone();
        let address = loopback_server(move |mut stream| {
            read_request(&mut stream);
            let response = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                "HTTP/1.1 503 Service Unavailable\r\nconnection: close\r\ncontent-length: 0\r\n\r\n"
                    .to_string()
            } else {
                let body = r#"{"data":{"ok":true}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = stream.write_all(response.as_bytes());
        });
        let remote = KnitRemote {
            url: format!("http://{address}"),
            token: None,
        };
        let client = SyncClient::new("test", &remote, None);
        let value: Value = client.request_json("GET", "/projects/demo", None).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(client.requests(), 2);
        assert_eq!(served.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_write_that_meets_a_busy_remote_is_not_repeated() {
        let address = loopback_server(|mut stream| {
            read_request(&mut stream);
            let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nconnection: close\r\ncontent-length: 0\r\n\r\n");
        });
        let remote = KnitRemote {
            url: format!("http://{address}"),
            token: None,
        };
        let client = SyncClient::new("test", &remote, None);
        let response = client.request("PATCH", "/projects/demo", None).unwrap();
        assert_eq!(response.status, 503);
        assert_eq!(client.requests(), 1);
    }
}
