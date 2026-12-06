//! Personal forge credentials and explicit project/repository assignments.
//!
//! These files are deliberately separate from portable project and bundle artifacts.
use crate::model::{ChangeGroup, KnitProject};
use crate::store;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// What credential selection needs beyond a checkout path: an explicitly
/// selected project, and while a clone runs, the workspace being created
/// (its project decides, whatever the caller's cwd or `--project`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CredentialContext {
    pub project: Option<String>,
    pub clone_root: Option<PathBuf>,
}

// Git and forge calls reach credential selection from code that carries no
// context, so the running command's context lives here and is read once by
// each entry point of this module and `auth_git`.
static COMMAND_CONTEXT: Mutex<CredentialContext> = Mutex::new(CredentialContext {
    project: None,
    clone_root: None,
});

fn command_slot() -> MutexGuard<'static, CredentialContext> {
    COMMAND_CONTEXT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The running command's credential context.
pub fn command_context() -> CredentialContext {
    command_slot().clone()
}

/// Select the project the running command resolves credentials for.
pub fn set_project_override(project: Option<String>) {
    command_slot().project = project;
}

/// Repo id → remote URL for repositories the project's full membership knows
/// but this workspace has not materialized: out of a clone scope, or a pull
/// add that failed before the checkout existed. Local-only bookkeeping that
/// keeps those references discoverable — guided setup validates against
/// them and the credential resolver can serve them once a binding exists —
/// without ever creating an assignment silently. Never exported, and never
/// a place for secrets.
pub fn known_pending_repos_path(root: &Path, project: &str) -> PathBuf {
    store::project_path(root, project).with_file_name(format!("{project}.known-repos.json"))
}

pub fn load_known_pending_repos(root: &Path, project: &str) -> BTreeMap<String, String> {
    #[derive(serde::Deserialize, Default)]
    struct Known {
        #[serde(default)]
        repos: BTreeMap<String, String>,
    }
    fs::read(known_pending_repos_path(root, project))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Known>(&bytes).ok())
        .map(|known| known.repos)
        .unwrap_or_default()
}

pub fn save_known_pending_repos(
    root: &Path,
    project: &str,
    repos: &BTreeMap<String, String>,
) -> Result<()> {
    #[derive(serde::Serialize)]
    struct Known<'a> {
        repos: &'a BTreeMap<String, String>,
    }
    let path = known_pending_repos_path(root, project);
    if repos.is_empty() {
        // Absent file and empty file mean the same thing; keep the
        // workspace free of bookkeeping nobody needs.
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    store::write_json(&path, &Known { repos })
}

/// Resolve the running command's credentials in the clone destination
/// `root` until the guard drops.
pub fn activate_clone_root(root: PathBuf) -> CloneCredentialGuard {
    let previous = command_slot().clone_root.replace(root);
    CloneCredentialGuard { previous }
}

pub struct CloneCredentialGuard {
    previous: Option<PathBuf>,
}

impl Drop for CloneCredentialGuard {
    fn drop(&mut self) {
        command_slot().clone_root = self.previous.take();
    }
}

/// Validate `--credential` names before a clone changes anything: each name
/// must exist, its token must be resolvable now, and no two names may claim
/// the same host. Returns the deduplicated (name, host) selection. With no
/// names, the private credential registry is not read at all, so ordinary
/// clones are unaffected.
pub fn validate_clone_credentials(names: &[String]) -> Result<Vec<(String, String)>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let registry = load()?;
    let selection = validated_clone_selection(&registry, names)?;
    for (name, _) in &selection {
        // Fail before any clone starts when the token is determinably
        // missing (unsaved token, unset environment reference). A token the
        // forge refuses surfaces at clone time with the credential named.
        credential(name)
            .with_context(|| format!("Credential `{name}` cannot be used for this clone"))?;
    }
    Ok(selection)
}

fn validated_clone_selection(
    registry: &AuthStore,
    names: &[String],
) -> Result<Vec<(String, String)>> {
    let mut selection: Vec<(String, String)> = Vec::new();
    for name in names {
        if selection.iter().any(|(selected, _)| selected == name) {
            continue;
        }
        validate_name(name)?;
        let spec = registry.credentials.get(name).with_context(|| {
            let available: Vec<&str> = registry.credentials.keys().map(String::as_str).collect();
            format!(
                "Credential `{name}` is not configured; run `knit auth add` first. {}",
                if available.is_empty() {
                    "No credentials are saved on this machine.".to_string()
                } else {
                    format!("Saved credentials: {}.", available.join(", "))
                }
            )
        })?;
        validate_spec(spec)?;
        let host = spec.host.to_ascii_lowercase();
        if let Some((other, _)) = selection
            .iter()
            .find(|(_, selected)| selected.eq_ignore_ascii_case(&host))
        {
            bail!(
                "Credentials `{other}` and `{name}` are both for {host}; a clone can select only one credential per host"
            );
        }
        selection.push((name.clone(), host));
    }
    Ok(selection)
}

/// Serialize read-modify-write operations across Knit processes.
pub fn lock() -> Result<store::KnitLock> {
    let path = personal_path("forge-auth.json")?;
    let parent = path.parent().context("private config has no parent")?;
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    store::acquire_named_lock(parent, "forge-auth")
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialSpec {
    pub provider: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// Which of the provider's token kinds this credential is, when known.
    /// Never inferred from the opaque token value: an unknown stays `None`
    /// until the person who owns the credential classifies it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStore {
    #[serde(default)]
    pub credentials: BTreeMap<String, CredentialSpec>,
    /// Canonical project artifact path -> repository id -> credential name.
    #[serde(default)]
    pub projects: BTreeMap<String, BTreeMap<String, String>>,
    /// Canonical project artifact path -> repository id -> normalized remote
    /// target ("host/path") that already works with ambient Git access: it
    /// was cloned or verified without any Knit credential (public HTTPS, or
    /// an SSH key). Once a project has assignments the resolver refuses to
    /// send its other forge repositories through unknown ambient credentials
    /// — this allowance is the recorded exception, and it is bound to the
    /// exact remote: a URL change revokes it until the new remote is
    /// verified again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ambient: BTreeMap<String, BTreeMap<String, String>>,
    /// Lowercase forge host -> credential name chosen as that host's default.
    /// The default serves every operation on the host — Git and forge API,
    /// any project, with or without repository assignments — unless an
    /// explicit repository assignment or operation selection overrides it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub defaults: BTreeMap<String, String>,
    /// Credentials created for one project only (for example `knit auth
    /// --project` token collection). Guided setup never offers them to other
    /// groups and they never become a host default on their own; an explicit
    /// `knit auth default` choice clears the marker. A marker naming a
    /// missing credential is pruned at validation so the set cannot rot.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub scoped_credentials: BTreeSet<String>,
    /// Canonical remote target ("host/path", `.git` stripped, host
    /// lowercase — the same shape as recorded ambient allowances) → the
    /// preference that ordinary Git fall back to NATIVE credentials
    /// (ambient Git helpers, or the SSH transport for bitbucket.org) for
    /// that target when the recorded host default's HTTPS authentication is
    /// rejected. The credential names only which default the preference
    /// belongs to — reads re-verify it against the live selection, so the
    /// preference dies with a changed default or an explicit override. It
    /// is never used to authenticate anything itself, and never holds a
    /// secret.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) git_fallbacks: BTreeMap<String, GitFallback>,
    /// Lowercase forge hosts (`host[:port]`) that may receive saved or
    /// environment tokens over plain HTTP. Loopback hosts never need an entry.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub plain_http_hosts: BTreeSet<String>,
    /// Store format; older stores (0) still carry implicit host defaults.
    #[serde(default)]
    pub version: u32,
}

/// The first store format in which every host default is an explicit entry.
pub(crate) const STORE_VERSION: u32 = 1;

/// The transport an ordinary-Git fallback should retry over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum GitFallbackTransport {
    Ambient,
    Ssh,
}

/// One recorded Git fallback: the host-default credential ordinary Git may
/// retry with, and over which transport.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GitFallback {
    pub(crate) credential: String,
    pub(crate) transport: GitFallbackTransport,
}

impl AuthStore {
    /// Whether anything here can make Knit take over a Git remote: without
    /// credentials, defaults, assignments or Git fallbacks every selection is
    /// ambient, so no checkout needs a generated include.
    pub(crate) fn has_git_policy(&self) -> bool {
        !self.credentials.is_empty()
            || !self.defaults.is_empty()
            || self.projects.values().any(|bindings| !bindings.is_empty())
            || !self.git_fallbacks.is_empty()
    }

    /// The explicit default credential for one exact host. An entry is
    /// validated at load and save; if one ever slips through, resolution
    /// fails closed on it rather than silently selecting a different token.
    pub fn default_for_host(&self, host: &str) -> Option<String> {
        self.defaults.get(&host.to_ascii_lowercase()).cloned()
    }
}

/// Give every host that has no default and exactly one credential that is
/// not project-only that credential as its default. Runs on every load, so a
/// store written by an older Knit or edited by hand reads the same as one
/// this Knit saved, and the rest of the code only ever sees written defaults.
pub(crate) fn upgrade(store: &mut AuthStore) {
    let hosts: BTreeSet<String> = store
        .credentials
        .values()
        .map(|spec| spec.host.clone())
        .collect();
    for host in hosts {
        if store.defaults.contains_key(&host) {
            continue;
        }
        let mut candidates = store
            .credentials
            .iter()
            .filter(|(name, spec)| spec.host == host && !store.scoped_credentials.contains(*name));
        if let (Some((name, _)), None) = (candidates.next(), candidates.next()) {
            let name = name.clone();
            store.defaults.insert(host, name);
        }
    }
    store.version = STORE_VERSION;
}

/// Promote `name` to the host's default only when the host has no default
/// and no other credential that is not project-only. Adding a second token
/// never displaces an existing default. Call after `name` is in
/// `credentials`; caller holds the auth lock and saves.
pub fn stage_default_if_absent(store: &mut AuthStore, host: &str, name: &str) -> bool {
    let host = host.to_ascii_lowercase();
    // An implicit staging never promotes a scoped (project-only) credential;
    // explicit `knit auth default` is the deliberate path and clears the
    // marker itself.
    if store.scoped_credentials.contains(name) {
        return false;
    }
    if store.defaults.contains_key(&host) {
        return false;
    }
    let has_other = store.credentials.iter().any(|(existing, spec)| {
        spec.host == host
            && existing.as_str() != name
            && !store.scoped_credentials.contains(existing)
    });
    if has_other {
        return false;
    }
    store.defaults.insert(host, name.to_owned());
    true
}

/// Intentionally does not implement Debug or Serialize: it contains a secret.
pub struct ResolvedCredential {
    pub name: String,
    pub provider: String,
    pub host: String,
    pub username: String,
    /// The credential's classified token kind, when the owner recorded one.
    /// Authentication schemes that differ per token kind (Bitbucket's two)
    /// follow this; an unclassified credential keeps its legacy heuristic.
    pub token_type: Option<String>,
    pub token: String,
    /// The resolved remote is plain HTTP and its origin may receive the token.
    pub plain_http: bool,
}

impl ResolvedCredential {
    pub fn scheme(&self) -> &'static str {
        if self.plain_http {
            "http"
        } else {
            "https"
        }
    }

    pub fn redact(&self, text: &str) -> String {
        if self.token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.token, "[REDACTED]")
        }
    }

    pub fn git_username(&self) -> String {
        if self.provider == "github" {
            "x-access-token".into()
        } else if self.provider == "bitbucket" {
            match self.token_type.as_deref() {
                // A classified token decides the scheme directly, even when
                // the recorded username disagrees: an Atlassian API token
                // authenticates as x-bitbucket-api-token-auth, a
                // repository/project/workspace access token as x-token-auth.
                Some("atlassian_api_token") => "x-bitbucket-api-token-auth".into(),
                Some("access_token") => "x-token-auth".into(),
                // Unclassified (legacy) credentials keep the recorded
                // username heuristic: any nonempty username selects the
                // API-token scheme, an empty one the access-token scheme.
                _ if self.username.is_empty() => "x-token-auth".into(),
                _ => "x-bitbucket-api-token-auth".into(),
            }
        } else if !self.username.is_empty() {
            self.username.clone()
        } else {
            "oauth2".into()
        }
    }
}

/// Whether a recorded Bitbucket username is usable as the Atlassian account
/// email: exactly the shape the interactive prompt accepts. Shared by
/// interactive setup and REST authentication; Git uses the token kind alone.
pub(crate) fn is_bitbucket_account_email(value: &str) -> bool {
    value.contains('@') && !value.contains(char::is_whitespace)
}

fn personal_path(name: &str) -> Result<PathBuf> {
    Ok(store::global_config_path()?
        .parent()
        .context("global config has no parent directory")?
        .join(name))
}

pub fn load() -> Result<AuthStore> {
    load_store(&personal_path("forge-auth.json")?)
}

fn load_store(path: &Path) -> Result<AuthStore> {
    let mut store: AuthStore = load_file(path)?;
    // Persisted host defaults are validated at load like any other binding:
    // a broken entry fails every operation actionably rather than silently
    // sending the host to ambient credentials or a different token.
    validate_store(&mut store).context("Invalid personal forge credential configuration")?;
    upgrade(&mut store);
    Ok(store)
}

/// `knit migrate` for the personal credential store: the store's path when
/// the file lacks a default that loading fills in or predates
/// [`STORE_VERSION`], saved in the current form unless `check`.
pub fn migrate_store(check: bool) -> Result<Option<PathBuf>> {
    let path = personal_path("forge-auth.json")?;
    if !path.exists() {
        return Ok(None);
    }
    let _lock = (!check).then(lock).transpose()?;
    let stored: AuthStore = load_file(&path)?;
    let current = load_store(&path)?;
    if stored.version >= STORE_VERSION && stored.defaults == current.defaults {
        return Ok(None);
    }
    if !check {
        save_store(&path, &current)?;
    }
    Ok(Some(path))
}

/// Record that one repository already works with ambient Git access, bound
/// to the exact normalized remote target. Best-effort and caller-friendly:
/// an unparseable remote is skipped, not an error.
pub fn record_ambient_access(
    root: &Path,
    project: &str,
    repo_id: &str,
    remote: &str,
) -> Result<()> {
    let target = remote_target(remote).ok();
    let _lock = lock()?;
    let mut store = load()?;
    let key = project_key(root, project)?;
    let mut projects = store.ambient.remove(&key).unwrap_or_default();
    match target {
        Some((host, path)) => {
            projects.insert(repo_id.to_owned(), format!("{host}/{path}"));
        }
        None => {
            projects.remove(repo_id);
        }
    }
    if projects.is_empty() {
        store.ambient.remove(&key);
    } else {
        store.ambient.insert(key, projects);
    }
    save(&store)
}

/// The ambient allowance for this project, for the resolver's strict gate.
fn ambient_for<'a>(store: &'a AuthStore, key: &str) -> &'a BTreeMap<String, String> {
    store.ambient.get(key).unwrap_or(&EMPTY_MAP)
}

/// Whether this repository's recorded ambient allowance still matches the
/// exact remote target being resolved. The allowance is bound to one
/// host/path, so a URL change revokes it until the new remote is verified.
pub(crate) fn ambient_allows(
    ambient: &BTreeMap<String, String>,
    repo_id: &str,
    host: &str,
    path: &str,
) -> bool {
    ambient.get(repo_id).map(String::as_str) == Some(format!("{host}/{path}").as_str())
}

static EMPTY_MAP: BTreeMap<String, String> = BTreeMap::new();

// ---------------------------------------------------------------------------
// Bitbucket host-default Git fallback preferences. These record that
// ordinary Git should BYPASS a rejected host default and fall back to its
// native routes — ambient Git credential helpers, or SSH on bitbucket.org —
// never that the default's own token be retried. The stored credential name
// only binds the preference to one default for invalidation: every read
// re-verifies eligibility against the live selection, so a changed default
// or an explicit assignment voids it, and nothing here holds or logs a
// token.
// ---------------------------------------------------------------------------

/// The canonical store key for a Git fallback entry: the normalized
/// host/path target (`.git` stripped, host lowercase) — the same shape as
/// recorded ambient allowances.
fn fallback_key(target: &(String, String)) -> String {
    format!("{}/{}", target.0, target.1)
}

/// Repository ids whose remote is exactly `target`: materialized membership
/// first, pending membership only when nothing materialized matches.
fn target_repo_ids(
    project: &KnitProject,
    target: &(String, String),
    pending: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut matches: Vec<String> = project
        .repos
        .iter()
        .filter(|repo| {
            repo.remote
                .as_deref()
                .and_then(|remote| remote_target(remote).ok())
                .as_ref()
                == Some(target)
        })
        .map(|repo| repo.id.clone())
        .collect();
    if matches.is_empty() {
        matches.extend(
            pending
                .iter()
                .filter(|(_, remote)| remote_target(remote).ok().as_ref() == Some(target))
                .map(|(id, _)| id.clone()),
        );
    }
    matches
}

/// Whether an explicit per-repository assignment covers exactly this target
/// in the given project. An explicit assignment disables the host-default
/// fallback for that target — whatever credential it names, including the
/// default itself (a clone `--credential` selection also lands here, as a
/// persisted binding).
fn explicit_binding_for(
    registry: &AuthStore,
    root: &Path,
    project: &KnitProject,
    target: &(String, String),
) -> Result<bool> {
    let key = project_key(root, &project.id)?;
    let empty = BTreeMap::new();
    let bindings = registry.projects.get(&key).unwrap_or(&empty);
    let matches = target_repo_ids(
        project,
        target,
        &load_known_pending_repos(root, &project.id),
    );
    Ok(matches.iter().any(|id| bindings.contains_key(id)))
}

/// The eligibility core shared by [`bitbucket_host_default`] and
/// [`git_fallback_with_context`]: under `context`, the effective selection
/// for `target` ([`select_credential_with_context`], so ambiguity and
/// strict-gate errors propagate instead of being flattened) must be exactly
/// the target host's validated default, no explicit per-repository
/// assignment may cover the target (even one naming that same default), and
/// that default's provider must be Bitbucket.
fn bitbucket_default_eligibility(
    registry: &AuthStore,
    context: Option<(&Path, &KnitProject)>,
    target: &(String, String),
) -> Result<Option<String>> {
    if let Some((root, project)) = context {
        if explicit_binding_for(registry, root, project, target)? {
            return Ok(None);
        }
    }
    let default = default_binding(registry, &target.0)?;
    let selected = select_credential_with_context(registry, context, target)?;
    match (selected.as_deref(), default) {
        (Some(name), Some(default)) if name == default => {
            let bitbucket = registry
                .credentials
                .get(name)
                .is_some_and(|spec| spec.provider == "bitbucket");
            Ok(bitbucket.then(|| name.to_owned()))
        }
        _ => Ok(None),
    }
}

/// The Bitbucket host default whose HTTPS rejection may send ordinary Git
/// to its native routes for `remote`. Returns the selected credential name
/// only when the effective selection for the target — resolved with the
/// same context as [`select_credential`], the active clone root included —
/// is that host's exact default with a Bitbucket provider, and no explicit
/// per-repository assignment (project binding or persisted clone
/// `--credential` selection) covers the target, even when the assignment
/// names the same default.
pub(crate) fn bitbucket_host_default(cwd: &Path, remote: &str) -> Result<Option<String>> {
    bitbucket_host_default_in(&command_context(), cwd, remote)
}

fn bitbucket_host_default_in(
    ctx: &CredentialContext,
    cwd: &Path,
    remote: &str,
) -> Result<Option<String>> {
    if is_local_remote(remote) {
        return Ok(None);
    }
    let target = remote_target(remote)?;
    let registry = load()?;
    let context = credential_context(&registry, ctx, cwd)?;
    bitbucket_default_eligibility(
        &registry,
        context
            .as_ref()
            .map(|(root, project)| (root.as_path(), project)),
        &target,
    )
}

/// The recorded Git fallback preference for `target`, evaluated against an
/// explicit `(workspace, project)` context — the installer's shape, which
/// may differ from the process cwd — with a caller-owned registry (no
/// reload). Answers `Some` only when the stored entry's credential is still
/// the exact default the effective selection resolves to under `context`
/// (Bitbucket provider, no explicit assignment covering the target), and an
/// SSH transport is served only for bitbucket.org. Stale or shadowed
/// entries answer `None`; a preference never overrides the live selection.
pub(crate) fn git_fallback_with_context(
    registry: &AuthStore,
    context: Option<(&Path, &KnitProject)>,
    target: &(String, String),
) -> Result<Option<GitFallback>> {
    let Some(entry) = registry.git_fallbacks.get(&fallback_key(target)) else {
        return Ok(None);
    };
    let Some(name) = bitbucket_default_eligibility(registry, context, target)? else {
        return Ok(None);
    };
    if entry.credential != name {
        return Ok(None);
    }
    if entry.transport == GitFallbackTransport::Ssh && target.0 != "bitbucket.org" {
        return Ok(None);
    }
    Ok(Some(GitFallback {
        credential: name,
        transport: entry.transport,
    }))
}

/// The recorded Git fallback preference for `remote`, resolved from the
/// process context: loads the registry and the same context
/// [`select_credential`] would use (active clone root included), then
/// delegates to [`git_fallback_with_context`].
pub(crate) fn git_fallback(cwd: &Path, remote: &str) -> Result<Option<GitFallback>> {
    git_fallback_in(&command_context(), cwd, remote)
}

pub(crate) fn git_fallback_in(
    ctx: &CredentialContext,
    cwd: &Path,
    remote: &str,
) -> Result<Option<GitFallback>> {
    if is_local_remote(remote) {
        return Ok(None);
    }
    let target = remote_target(remote)?;
    let registry = load()?;
    let context = credential_context(&registry, ctx, cwd)?;
    git_fallback_with_context(
        &registry,
        context
            .as_ref()
            .map(|(root, project)| (root.as_path(), project)),
        &target,
    )
}

/// Record the preference that ordinary Git fall back to its native routes
/// — ambient Git credential helpers, or SSH on bitbucket.org — for
/// `remote` when `credential` (the Bitbucket host default) has its HTTPS
/// authentication rejected. The stored name only binds the preference to
/// that default for invalidation. Runs under the auth lock and rechecks
/// eligibility on reload — the credential must still be the effectively
/// selected Bitbucket host default with no explicit assignment for the
/// target — then stores the entry under the exact canonical host/path.
/// Tokens, defaults, projects, and every other stored entry are preserved.
pub(crate) fn record_git_fallback(
    cwd: &Path,
    remote: &str,
    credential: &str,
    transport: GitFallbackTransport,
) -> Result<()> {
    if is_local_remote(remote) {
        bail!("A Git fallback requires a forge remote");
    }
    let target = remote_target(remote)?;
    if transport == GitFallbackTransport::Ssh && target.0 != "bitbucket.org" {
        bail!(
            "An SSH Git fallback is supported only for bitbucket.org, not {}",
            target.0
        );
    }
    let _lock = lock()?;
    let registry = load()?;
    let context = credential_context(&registry, &command_context(), cwd)?;
    let selected = bitbucket_default_eligibility(
        &registry,
        context
            .as_ref()
            .map(|(root, project)| (root.as_path(), project)),
        &target,
    )?;
    if selected.as_deref() != Some(credential) {
        bail!(
            "Credential `{credential}` is not the selected Bitbucket host default for this repository"
        );
    }
    let mut store = registry;
    store.git_fallbacks.insert(
        fallback_key(&target),
        GitFallback {
            credential: credential.to_owned(),
            transport,
        },
    );
    save(&store)
}

/// Remove any recorded Git fallback preference for `remote`'s exact
/// canonical target (for example, when even the native routes stop
/// working).
pub(crate) fn clear_git_fallback(_cwd: &Path, remote: &str) -> Result<()> {
    if is_local_remote(remote) {
        return Ok(());
    }
    let target = remote_target(remote)?;
    let _lock = lock()?;
    let mut store = load()?;
    if store.git_fallbacks.remove(&fallback_key(&target)).is_some() {
        save(&store)?;
    }
    Ok(())
}

fn load_file<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid personal forge credential configuration")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error).context("Cannot read personal forge credential configuration"),
    }
}

/// Hosts are case-insensitive domain names; store the canonical lowercase
/// form so exact comparisons elsewhere stay sound, whatever case a group,
/// CLI flag, or older store entry carried.
fn normalize_store(value: &mut AuthStore) {
    for spec in value.credentials.values_mut() {
        spec.host = spec.host.to_ascii_lowercase();
    }
    let lowered = value
        .defaults
        .iter()
        .map(|(host, name)| (host.to_ascii_lowercase(), name.clone()))
        .collect::<BTreeMap<_, _>>();
    value.defaults = lowered;
    value.plain_http_hosts = std::mem::take(&mut value.plain_http_hosts)
        .into_iter()
        .map(|host| host.to_ascii_lowercase())
        .collect();
}

fn validate_store(value: &mut AuthStore) -> Result<()> {
    normalize_store(value);
    for (name, spec) in &value.credentials {
        validate_name(name)?;
        validate_spec(spec)?;
    }
    // Scoped markers are hygiene metadata, not load-bearing bindings: one
    // naming a removed credential is pruned here (the remove path also
    // cleans up) instead of failing operations.
    let stale: Vec<String> = value
        .scoped_credentials
        .iter()
        .filter(|name| !value.credentials.contains_key(*name))
        .cloned()
        .collect();
    for name in stale {
        value.scoped_credentials.remove(&name);
    }
    // Git fallback entries are hygiene metadata for the Git retry path:
    // reads re-verify every entry against the live default, so entries that
    // cannot be served — a missing credential, a non-Bitbucket provider, a
    // host that does not match the entry's key, or SSH off bitbucket.org —
    // are pruned here instead of failing operations or bypassing anything.
    let stale_fallbacks: Vec<String> = value
        .git_fallbacks
        .iter()
        .filter(|(key, entry)| {
            let host = key.split('/').next().unwrap_or_default();
            let servable = value
                .credentials
                .get(&entry.credential)
                .is_some_and(|spec| spec.provider == "bitbucket" && spec.host == host);
            !servable || (entry.transport == GitFallbackTransport::Ssh && host != "bitbucket.org")
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in stale_fallbacks {
        value.git_fallbacks.remove(&key);
    }
    // Persisted defaults are load-bearing personal state, validated exactly
    // like bindings: an entry naming a missing credential, or a credential on
    // a different host, fails actionably instead of being silently dropped
    // (which would send the host's Git operations to ambient credentials or
    // a different token without the person choosing that).
    for (host, name) in &value.defaults {
        validate_name(name)?;
        let spec = value.credentials.get(name).with_context(|| {
            format!("Default credential `{name}` for {host} is not configured; run `knit auth default` to choose one")
        })?;
        if &spec.host != host {
            bail!(
                "Default credential `{name}` is for {}, not {host}; run `knit auth default` to choose one",
                spec.host
            );
        }
    }
    Ok(())
}

pub fn save(value: &AuthStore) -> Result<()> {
    save_store(&personal_path("forge-auth.json")?, value)
}

fn save_store(path: &Path, value: &AuthStore) -> Result<()> {
    let mut normalized = value.clone();
    validate_store(&mut normalized)?;
    write_private(path, &normalized)
}

/// Save one credential and its token-source transition while the caller holds
/// the auth lock. Validate and stage everything before changing either file.
/// The secret is replaced last: a failed save leaves the old token untouched.
pub fn save_credential(value: &AuthStore, name: &str, token: Option<&str>) -> Result<()> {
    let mut normalized = value.clone();
    validate_store(&mut normalized)?;
    validate_name(name)?;
    let spec = normalized
        .credentials
        .get(name)
        .context("Credential is not configured")?;
    if spec.token_env.is_some() == token.is_some() {
        bail!("Credential must use either an environment reference or a saved token");
    }
    if let Some(token) = token {
        validate_token(token)?;
    }
    let registry_path = personal_path("forge-auth.json")?;
    let secrets_path = personal_path("forge-secrets.json")?;
    let mut secrets: BTreeMap<String, String> = load_file(&secrets_path)?;
    match token {
        Some(token) => {
            secrets.insert(name.to_owned(), token.to_owned());
        }
        None => {
            secrets.remove(name);
        }
    }
    let rollback = match fs::read(&registry_path) {
        Ok(bytes) => Some(prepare_private_bytes(&registry_path, &bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).context("Cannot read previous forge credential configuration")
        }
    };
    let registry = prepare_private(&registry_path, &normalized)?;
    let secrets = prepare_private(&secrets_path, &secrets)?;
    commit_registry_and_secret(registry, secrets, rollback)
}

fn commit_registry_and_secret(
    registry: PreparedPrivate,
    secrets: PreparedPrivate,
    rollback: Option<PreparedPrivate>,
) -> Result<()> {
    registry.commit()?;
    if let Err(error) = secrets.commit() {
        let restored = match rollback {
            Some(previous) => previous.commit(),
            None => fs::remove_file(&registry.path)
                .context("Cannot remove new forge credential configuration"),
        };
        if restored.is_err() {
            bail!("Could not save forge credentials. The previous token is unchanged, but restoring credential metadata failed; check personal forge configuration before retrying");
        }
        return Err(error)
            .context("Could not save forge credentials; previous credentials were restored");
    }
    Ok(())
}

pub fn save_token(name: &str, token: &str) -> Result<()> {
    validate_name(name)?;
    validate_token(token)?;
    let path = personal_path("forge-secrets.json")?;
    let mut secrets: BTreeMap<String, String> = load_file(&path)?;
    secrets.insert(name.to_owned(), token.to_owned());
    write_private(&path, &secrets)
}

pub fn remove_token(name: &str) -> Result<()> {
    let path = personal_path("forge-secrets.json")?;
    let mut secrets: BTreeMap<String, String> = load_file(&path)?;
    secrets.remove(name);
    write_private(&path, &secrets)
}

struct PreparedPrivate {
    path: PathBuf,
    temporary: PathBuf,
}

impl PreparedPrivate {
    fn commit(&self) -> Result<()> {
        // rename replaces files atomically, including on Windows. Never remove
        // the destination first: a failed rename must retain the old token.
        fs::rename(&self.temporary, &self.path).context("Cannot save private forge config")
    }
}

impl Drop for PreparedPrivate {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temporary);
    }
}

fn write_private<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value).context("Cannot serialize forge config")?;
    bytes.push(b'\n');
    create_private_dir(path)?;
    crate::store::atomic_write(path, &bytes, crate::store::WriteMode::Private)
        .context("Cannot save private forge config")
}

fn create_private_dir(path: &Path) -> Result<()> {
    let parent = path.parent().context("private config has no parent")?;
    fs::create_dir_all(parent).context("Cannot create personal forge credential directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn prepare_private<T: Serialize>(path: &Path, value: &T) -> Result<PreparedPrivate> {
    let mut bytes = serde_json::to_vec_pretty(value).context("Cannot serialize forge config")?;
    bytes.push(b'\n');
    prepare_private_bytes(path, &bytes)
}

fn prepare_private_bytes(path: &Path, bytes: &[u8]) -> Result<PreparedPrivate> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    create_private_dir(path)?;
    let temporary = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .context("Cannot create private forge config")?;
    let prepared = PreparedPrivate {
        path: path.to_owned(),
        temporary,
    };
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    result?;
    Ok(prepared)
}

#[cfg(test)]
mod storage_transaction_tests {
    use super::*;

    #[test]
    fn failed_staged_commit_restores_registry_and_preserves_secret() {
        // Exercise real rename failures after staging, without environment
        // overrides or a production failure-injection hook.
        let root =
            std::env::temp_dir().join(format!("knit-auth-transaction-{}", std::process::id()));
        for existed in [false, true] {
            for fail_registry in [false, true] {
                let directory = root.join(format!("{existed}-{fail_registry}"));
                fs::create_dir_all(&directory).unwrap();
                let registry_path = directory.join("forge-auth.json");
                let secrets_path = directory.join("forge-secrets.json");
                let old_registry = b"{\"credentials\": {}}\n";
                let old_secret = b"{\"selected\":\"old-synthetic-secret\"}\n";
                if existed {
                    fs::write(&registry_path, old_registry).unwrap();
                }
                fs::write(&secrets_path, old_secret).unwrap();
                let rollback =
                    existed.then(|| prepare_private_bytes(&registry_path, old_registry).unwrap());
                let registry = prepare_private_bytes(&registry_path, b"new-registry").unwrap();
                let secrets =
                    prepare_private_bytes(&secrets_path, b"new-synthetic-secret").unwrap();
                fs::remove_file(if fail_registry {
                    &registry.temporary
                } else {
                    &secrets.temporary
                })
                .unwrap();
                let error = commit_registry_and_secret(registry, secrets, rollback).unwrap_err();
                assert!(!format!("{error:#}").contains("synthetic-secret"));
                assert_eq!(fs::read(&secrets_path).unwrap(), old_secret);
                if existed {
                    assert_eq!(fs::read(&registry_path).unwrap(), old_registry);
                } else {
                    assert!(!registry_path.exists());
                }
                assert!(fs::read_dir(&directory).unwrap().all(|entry| entry
                    .unwrap()
                    .path()
                    .extension()
                    .unwrap()
                    == "json"));
            }
        }
        fs::remove_dir_all(root).unwrap();
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        bail!("Credential names must contain only letters, digits, '.', '_' and '-'");
    }
    Ok(())
}

pub fn validate_spec(spec: &CredentialSpec) -> Result<()> {
    if !matches!(
        spec.provider.as_str(),
        "github" | "gitlab" | "bitbucket" | "forgejo" | "codeberg"
    ) {
        bail!("Unsupported forge credential provider");
    }
    validate_host(&spec.host)?;
    if spec
        .username
        .as_deref()
        .is_some_and(|v| v.contains(':') || v.chars().any(char::is_control))
    {
        bail!("Credential username contains invalid characters");
    }
    if let Some(env) = &spec.token_env {
        if env.is_empty()
            || env.starts_with(|c: char| c.is_ascii_digit())
            || !env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            bail!("Token environment variable must be a valid environment variable name");
        }
    }
    if let Some(token_type) = &spec.token_type {
        let supported = crate::model::token_types_for_provider(&spec.provider);
        if !supported.contains(&token_type.as_str()) {
            bail!(
                "Token type `{token_type}` is not one of the {} token kinds this provider offers",
                spec.provider
            );
        }
    }
    Ok(())
}

/// Full semantic validation of a project's auth requirements: structure, plus
/// resolution of every referenced repository against the project's repos.
/// Repository references must exist and sit on the group's forge (matching
/// host, and matching provider whenever the remote identifies one — the URL
/// is authoritative for known forges, a declared provider covers custom
/// hosts). Callers that import a deliberately partial project — a scoped
/// clone, or a pull whose new repo failed to clone — validate against the
/// full membership instead, via [`validate_project_auth_with_pending`].
pub fn validate_project_auth(project: &KnitProject) -> Result<()> {
    validate_project_auth_with_pending(project, &BTreeMap::new())
}

/// Like [`validate_project_auth`], but repository references missing from
/// the local project may resolve against `pending`: repo id → remote URL for
/// repositories known to the project's full membership but not present in
/// this workspace yet (out of clone scope, or not yet cloned). A reference
/// that is neither local nor pending is a typo and fails loudly.
pub fn validate_project_auth_with_pending(
    project: &KnitProject,
    pending: &BTreeMap<String, String>,
) -> Result<()> {
    let Some(auth) = &project.auth else {
        return Ok(());
    };
    auth.validate_structure()
        .map_err(|error| anyhow::anyhow!("Invalid project auth requirements: {error}"))?;
    // A project with ambiguous local ids can never match a group reliably.
    let mut local_ids = std::collections::BTreeSet::new();
    for repo in &project.repos {
        if !local_ids.insert(repo.id.clone()) {
            bail!(
                "Invalid project auth requirements: project lists repository `{}` more than once",
                repo.id
            );
        }
    }
    for group in &auth.groups {
        for repo_id in &group.repos {
            let remote = match project.repos.iter().find(|repo| &repo.id == repo_id) {
                Some(repo) => match &repo.remote {
                    Some(remote) => Some(remote.clone()),
                    None => bail!(
                        "Invalid project auth requirements: group `{}` references repository `{repo_id}`, which has no forge remote",
                        group.id
                    ),
                },
                None => pending.get(repo_id).cloned(),
            };
            let Some(remote) = remote else {
                bail!(
                    "Invalid project auth requirements: group `{}` references unknown repository `{repo_id}`; this workspace lists {}",
                    group.id,
                    if project.repos.is_empty() {
                        "no repositories".to_string()
                    } else {
                        project.repos.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(", ")
                    }
                );
            };
            validate_auth_group_remote(group, repo_id, &remote)?;
        }
    }
    Ok(())
}

fn validate_auth_group_remote(
    group: &crate::model::ProjectAuthGroup,
    repo_id: &str,
    remote: &str,
) -> Result<()> {
    let target = remote_target(remote).map_err(|_| {
        anyhow::anyhow!(
            "Invalid project auth requirements: group `{}` references repository `{repo_id}`, whose remote is not a supported forge remote",
            group.id
        )
    })?;
    if !target.0.eq_ignore_ascii_case(&group.host) {
        bail!(
            "Invalid project auth requirements: group `{}` is for host `{}` but repository `{repo_id}` is on `{}`",
            group.id,
            group.host,
            target.0
        );
    }
    let declared = crate::providers::for_remote(remote)
        .map(|forge| forge.id().to_owned())
        .unwrap_or_default();
    let declared = match declared.as_str() {
        "codeberg" | "gitea" => "forgejo".to_owned(),
        value => value.to_owned(),
    };
    // Known forges identify themselves by host; a custom host with no
    // recognizable name trusts the group's declared provider.
    if !declared.is_empty() && declared != group.provider {
        bail!(
            "Invalid project auth requirements: group `{}` declares provider `{}` but repository `{repo_id}` is a `{declared}` remote",
            group.id,
            group.provider
        );
    }
    Ok(())
}

fn validate_token(token: &str) -> Result<()> {
    if token.trim().is_empty() || token.chars().any(char::is_whitespace) || token.contains('\0') {
        bail!("Forge token must be nonempty and contain no whitespace or NUL characters");
    }
    Ok(())
}

pub fn credential(name: &str) -> Result<ResolvedCredential> {
    validate_name(name)?;
    let registry = load()?;
    let spec = registry
        .credentials
        .get(name)
        .with_context(|| format!("Credential `{name}` is not configured; run `knit auth add`"))?;
    validate_spec(spec)?;
    let token = if let Some(variable) = &spec.token_env {
        std::env::var(variable).with_context(|| {
            format!("Credential `{name}` requires environment variable `{variable}`")
        })?
    } else {
        let secrets: BTreeMap<String, String> = load_file(&personal_path("forge-secrets.json")?)?;
        secrets.get(name).cloned().with_context(|| {
            format!("Credential `{name}` has no saved token; run `knit auth add`")
        })?
    };
    validate_token(&token)?;
    Ok(ResolvedCredential {
        name: name.to_owned(),
        provider: spec.provider.clone(),
        host: spec.host.to_ascii_lowercase(),
        username: spec.username.clone().unwrap_or_default(),
        token_type: spec.token_type.clone(),
        token,
        plain_http: false,
    })
}

pub fn project_key(root: &Path, project: &str) -> Result<String> {
    validate_name(project).context("Invalid project id")?;
    Ok(store::project_path(root, project)
        .canonicalize()
        .context("Cannot locate Knit project artifact")?
        .to_string_lossy()
        .into_owned())
}

pub fn project_context(cwd: &Path, explicit: Option<&str>) -> Result<(PathBuf, KnitProject)> {
    optional_project_context(cwd, explicit)?.context("No active Knit project; pass --project <id>")
}

pub(crate) fn optional_project_context(
    cwd: &Path,
    explicit: Option<&str>,
) -> Result<Option<(PathBuf, KnitProject)>> {
    optional_project_context_in(&command_context(), cwd, explicit)
}

pub(crate) fn optional_project_context_in(
    ctx: &CredentialContext,
    cwd: &Path,
    explicit: Option<&str>,
) -> Result<Option<(PathBuf, KnitProject)>> {
    let root = context_root(cwd).context("No Knit workspace found for forge credential setup")?;
    let config = store::load_config(&root)?;
    let selected = explicit.map(str::to_owned).or_else(|| ctx.project.clone());
    let project = if let Some(project) = selected {
        project
    } else {
        let process_cwd = std::env::current_dir()?;
        let process_root = store::find_knit_root(&process_cwd);
        let context_cwd = if store::infer_worktree_bundle(&root, cwd).is_some() {
            cwd.to_path_buf()
        } else if process_root.as_ref() == Some(&root) {
            // Git may operate on a source checkout while Knit was invoked from
            // a bundle worktree. Keep that invocation's project selection.
            process_cwd
        } else {
            cwd.to_path_buf()
        };
        let bundle_project = match store::resolve_bundle_id(&root, &context_cwd, &config) {
            Ok((id, source)) if source != store::BundleResolutionSource::Config => {
                let bundle: ChangeGroup = store::read_json(&store::bundle_path(&root, &id))?;
                Some(bundle.project_id)
            }
            Ok(_) => None,
            Err(error) if error.to_string().starts_with("No active Knit bundle") => None,
            Err(error) => return Err(error),
        };
        let Some(project) = project_from_bundle(bundle_project, config.active_project) else {
            return Ok(None);
        };
        project
    };
    validate_name(&project).context("Invalid project id")?;
    let value = store::read_json(&store::project_path(&root, &project))?;
    Ok(Some((root, value)))
}

fn project_from_bundle(
    bundle_project: Option<Option<String>>,
    active_project: Option<String>,
) -> Option<String> {
    // An explicitly selected ad-hoc bundle has no project, even if the
    // workspace also happens to have an active reusable project.
    bundle_project.unwrap_or(active_project)
}

fn context_root(cwd: &Path) -> Option<PathBuf> {
    store::find_knit_root(cwd).or_else(|| {
        std::env::current_dir()
            .ok()
            .and_then(|p| store::find_knit_root(&p))
    })
}

/// A forge remote's credential identity and the transport a token rides on.
/// `host` is the identity `host[:port]`: a non-default HTTP(S) port is part of
/// the origin, while an SSH port is not (credentialed Git and the forge API
/// both use the web origin). `scheme` is `http` only for plain-HTTP remotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteOrigin {
    pub scheme: &'static str,
    pub host: String,
    pub path: String,
}

impl RemoteOrigin {
    pub fn base_url(&self) -> String {
        format!("{}://{}", self.scheme, self.host)
    }
}

/// Normalize a remote to (host, repository path), rejecting embedded secrets and
/// ambiguous paths. Invalid inputs are never included in error messages.
pub fn remote_target(remote: &str) -> Result<(String, String)> {
    remote_origin(remote).map(|origin| (origin.host, origin.path))
}

pub fn remote_origin(remote: &str) -> Result<RemoteOrigin> {
    if remote.chars().any(char::is_whitespace) || remote.contains(['\\', '%', '?', '#', '\0']) {
        bail!("Invalid forge remote URL");
    }
    let (scheme, host, path) = if remote.contains("://") {
        // Reject traversal before URL parsing can normalize it away.
        if remote.split('/').any(|s| s == "." || s == "..") {
            bail!("Invalid forge remote path");
        }
        let url =
            url::Url::parse(remote).map_err(|_| anyhow::anyhow!("Invalid forge remote URL"))?;
        if !matches!(url.scheme(), "https" | "http" | "ssh")
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !(url.username().is_empty() || url.scheme() == "ssh" && url.username() == "git")
        {
            bail!("Forge remotes must use HTTPS, HTTP, or SSH without embedded credentials");
        }
        let name = url.host_str().context("Forge remote has no host")?;
        let host = match url.port() {
            Some(port) if url.scheme() != "ssh" => format!("{name}:{port}"),
            _ => name.to_owned(),
        };
        let scheme = if url.scheme() == "http" {
            "http"
        } else {
            "https"
        };
        (scheme, host, url.path().to_owned())
    } else {
        let (authority, path) = remote
            .split_once(':')
            .context("Expected an HTTPS, HTTP, or SSH forge remote")?;
        let host = authority.strip_prefix("git@").unwrap_or(authority);
        if host.contains('@') {
            bail!("SSH forge remotes may use only the git username");
        }
        ("https", host.to_owned(), path.to_owned())
    };
    validate_host(&host)?;
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if path.split('/').count() < 2
        || path.split('/').any(|segment| {
            segment.is_empty()
                || segment == "."
                || segment == ".."
                || !segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    {
        bail!("Invalid forge repository path");
    }
    Ok(RemoteOrigin {
        scheme,
        host: host.to_ascii_lowercase(),
        path: path.to_owned(),
    })
}

/// Split an identity host into its name and optional port; IPv6 literals keep
/// their brackets.
fn split_host_port(host: &str) -> (&str, Option<&str>) {
    if host.starts_with('[') {
        return match host.split_once(']') {
            Some((name, rest)) => (&host[..=name.len()], rest.strip_prefix(':')),
            None => (host, None),
        };
    }
    match host.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    }
}

/// The host name of an identity host, without its port.
pub(crate) fn host_name(host: &str) -> &str {
    split_host_port(host).0
}

pub(crate) fn validate_host(host: &str) -> Result<()> {
    let (name, port) = split_host_port(host);
    let valid_port = port.is_none_or(|port| {
        !port.is_empty()
            && !port.starts_with('0')
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok()
    });
    let valid_name = if let Some(literal) = name.strip_prefix('[') {
        literal
            .strip_suffix(']')
            .is_some_and(|literal| literal.parse::<std::net::Ipv6Addr>().is_ok())
    } else {
        !(name.is_empty()
            || name.starts_with('.')
            || name.ends_with('.')
            || name
                .split('.')
                .any(|s| s.is_empty() || s.starts_with('-') || s.ends_with('-'))
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)))
    };
    if !valid_name || !valid_port {
        bail!(
            "Invalid forge host; provide a hostname with an optional :port, without scheme or path"
        );
    }
    Ok(())
}

/// Loopback hosts never leave the machine, so plain HTTP cannot expose a token.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let name = host_name(host).to_ascii_lowercase();
    if name == "localhost" || name.ends_with(".localhost") {
        return true;
    }
    if let Ok(address) = name.parse::<std::net::Ipv4Addr>() {
        return address.is_loopback();
    }
    name.strip_prefix('[')
        .and_then(|literal| literal.strip_suffix(']'))
        .and_then(|literal| literal.parse::<std::net::Ipv6Addr>().ok())
        .is_some_and(|address| address.is_loopback())
}

/// A forge token may travel to `origin` only over HTTPS, to a loopback host,
/// or to an origin the user explicitly allowed with `knit auth allow-http`.
pub(crate) fn ensure_token_transport(registry: &AuthStore, origin: &RemoteOrigin) -> Result<()> {
    if origin.scheme == "https"
        || is_loopback_host(&origin.host)
        || registry.plain_http_hosts.contains(&origin.host)
    {
        return Ok(());
    }
    bail!(
        "Refusing to send a forge token over plain HTTP to {}; use an HTTPS remote, or allow this origin with `knit auth allow-http {}`",
        origin.base_url(),
        origin.host
    )
}

/// Resolve a host-less explicit forge target against the selected project's
/// recorded remotes. Repository paths are not globally unique: matching paths
/// on two hosts require a full remote, never a guess from the checkout origin.
pub fn resolve_repository(
    cwd: &Path,
    provider: &str,
    repository: &str,
) -> Result<Option<ResolvedCredential>> {
    let ctx = command_context();
    let registry = load()?;
    // With no Knit credentials or assignments, preserve the provider's own
    // authentication path. A process launched from a workspace must not make
    // an unrelated explicit API target require project membership.
    if registry.credentials.is_empty() && registry.projects.values().all(BTreeMap::is_empty) {
        return Ok(None);
    }

    let canonical_provider = |value: &str| match value {
        "codeberg" | "gitea" => "forgejo".to_owned(),
        value => value.to_owned(),
    };
    let wanted = canonical_provider(provider);
    // Project membership decides even with zero assignments: every tracked
    // repository (and pending membership) is a candidate, so an explicit
    // target resolves from a plain workspace root with no `.git`, instead of
    // guessing from a checkout origin. An assignments-empty registry is no
    // reason to skip membership — the host defaults carry the credentials.
    let project_matches: Option<String> = (|| -> anyhow::Result<Option<String>> {
        if context_root(cwd).is_none() {
            return Ok(None);
        }
        let Some((root, project)) = optional_project_context_in(&ctx, cwd, None)? else {
            return Ok(None);
        };
        let key = project_key(&root, &project.id)?;
        let bindings = registry.projects.get(&key);
        let pending = load_known_pending_repos(&root, &project.id);
        let mut matches = Vec::new();
        let mut candidates: Vec<(&str, &str)> = project
            .repos
            .iter()
            .filter_map(|repo| {
                repo.remote
                    .as_deref()
                    .map(|remote| (repo.id.as_str(), remote))
            })
            .collect();
        candidates.extend(
            pending
                .iter()
                .map(|(id, remote)| (id.as_str(), remote.as_str())),
        );
        for (repo_id, remote) in candidates {
            let Ok((_, path)) = remote_target(remote) else {
                continue;
            };
            if path != repository {
                continue;
            }
            // Known hosts identify their provider directly. An explicitly
            // assigned provider identifies custom hosts; an unassigned
            // unknown host remains a candidate so a partial assignment
            // cannot hide an ambiguity.
            let repo_provider = crate::providers::for_remote(remote)
                .map(|forge| forge.id().to_owned())
                .or_else(|| {
                    bindings
                        .and_then(|bindings| bindings.get(repo_id))
                        .and_then(|name| registry.credentials.get(name))
                        .map(|spec| canonical_provider(&spec.provider))
                });
            if repo_provider.is_some_and(|value| value != wanted) {
                continue;
            }
            matches.push(remote.to_owned());
        }
        match matches.as_slice() {
            [remote] => Ok(Some(remote.clone())),
            [] => bail!(
                "Explicit repository is not configured for this forge in the selected project; refusing to select a credential"
            ),
            _ => bail!(
                "Several project remotes match this explicit repository; credential assignment is ambiguous"
            ),
        }
    })()?;
    if let Some(remote) = project_matches {
        return resolve_in(&ctx, cwd, Some(&remote));
    }
    // No project context: the checkout's actual origin is the only permitted
    // evidence, and only when it IS the explicit provider/repository target.
    // Nothing is guessed from the origin's host alone.
    let Some(origin) = checkout_origin(cwd)? else {
        return Ok(None);
    };
    if is_local_remote(&origin) {
        return Ok(None);
    }
    let (host, path) = remote_target(&origin)?;
    let origin_provider = crate::providers::for_remote(&origin)
        .map(|forge| forge.id().to_owned())
        .map(|value| canonical_provider(&value));
    if origin_provider.as_deref() == Some(wanted.as_str()) && path == repository {
        return resolve_in(&ctx, cwd, Some(&origin));
    }
    bail!(
        "Checkout origin ({host}/{path}) does not match the explicit {provider} target \
         `{repository}`; refusing to select the origin's credential. Run inside the \
         project workspace, or assign a credential for that repository"
    );
}

/// The checkout's `origin` remote, when the directory is a Git repository at
/// all. `None` for a plain workspace root; a spawn failure is an error.
fn checkout_origin(cwd: &Path) -> Result<Option<String>> {
    let output = crate::git::git_command(cwd)
        .args(["remote", "get-url", "origin"])
        .output()
        .context("Cannot inspect repository origin for forge credentials")?;
    if !output.status.success() {
        return Ok(None);
    }
    let origin = String::from_utf8(output.stdout).context("Repository origin is not UTF-8")?;
    Ok(Some(origin.trim().to_owned()))
}

/// Filesystem remotes never consume forge credentials, including Windows drive paths.
pub fn is_local_remote(remote: &str) -> bool {
    !remote.contains(':')
        || remote.starts_with("file://")
        || Path::new(remote).is_absolute()
        || (remote.as_bytes().get(1) == Some(&b':')
            && remote
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
            && remote
                .as_bytes()
                .get(2)
                .is_some_and(|b| *b == b'/' || *b == b'\\'))
}

/// Select metadata first, so adapter discovery never reads a secret.
pub(crate) fn provider_for_remote(cwd: &Path, remote: &str) -> Result<Option<String>> {
    if is_local_remote(remote) {
        return Ok(None);
    }
    let registry = load()?;
    let target = remote_target(remote)?;
    Ok(
        select_credential(&registry, &command_context(), cwd, &target)?
            .map(|name| registry.credentials[&name].provider.clone()),
    )
}

/// A token for one GitHub repository from `KNIT_GITHUB_TOKENS`: a JSON object
/// mapping an account (`acme`) or a repository (`acme/widget`) to its token.
/// A service running Knit for a bundle whose repositories belong to several
/// GitHub accounts passes each account's own token this way; a match wins over
/// `GH_TOKEN`, which still covers every repository the map does not name.
pub(crate) fn github_account_credential(repository: &str) -> Option<ResolvedCredential> {
    let raw = std::env::var("KNIT_GITHUB_TOKENS").ok()?;
    github_account_token(&raw, repository).map(|token| ResolvedCredential {
        name: "KNIT_GITHUB_TOKENS".to_string(),
        provider: "github".to_string(),
        host: "github.com".to_string(),
        username: "x-access-token".to_string(),
        token_type: None,
        token,
        plain_http: false,
    })
}

fn github_account_token(raw: &str, repository: &str) -> Option<String> {
    let tokens: BTreeMap<String, String> = serde_json::from_str(raw).ok()?;
    let repository = repository
        .trim_matches('/')
        .trim_end_matches(".git")
        .to_ascii_lowercase();
    let account = repository.split('/').next()?.to_string();
    let lookup = |wanted: &str| {
        tokens
            .iter()
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(wanted))
            .map(|(_, token)| token.trim().to_string())
            .filter(|token| !token.is_empty())
    };
    lookup(&repository).or_else(|| lookup(&account))
}

pub fn resolve(cwd: &Path, remote: Option<&str>) -> Result<Option<ResolvedCredential>> {
    resolve_in(&command_context(), cwd, remote)
}

pub(crate) fn resolve_in(
    ctx: &CredentialContext,
    cwd: &Path,
    remote: Option<&str>,
) -> Result<Option<ResolvedCredential>> {
    let origin;
    let remote = match remote {
        Some(remote) => remote,
        None => {
            origin = checkout_origin(cwd)?;
            let Some(origin) = origin.as_deref() else {
                return Ok(None);
            };
            origin
        }
    };
    if is_local_remote(remote) {
        return Ok(None);
    }
    let origin = remote_origin(remote)?;
    let target = (origin.host.clone(), origin.path.clone());
    let registry = load()?;
    let Some(name) = select_credential(&registry, ctx, cwd, &target)? else {
        return Ok(None);
    };
    ensure_token_transport(&registry, &origin)?;
    let mut resolved = credential(&name)?;
    // Recheck after loading: another process could have replaced the record.
    if resolved.host != target.0 {
        bail!("Assigned credential host does not match the repository host");
    }
    resolved.plain_http = origin.scheme == "http";
    Ok(Some(resolved))
}

/// Project override, host default, then permitted
/// ambient access. A clone pins context to its destination, never its parent.
pub(crate) fn select_credential(
    registry: &AuthStore,
    ctx: &CredentialContext,
    cwd: &Path,
    target: &(String, String),
) -> Result<Option<String>> {
    if registry.projects.values().all(BTreeMap::is_empty) {
        return default_binding(registry, &target.0).map(|name| name.map(str::to_owned));
    }
    let context = credential_context(registry, ctx, cwd)?;
    select_credential_with_context(
        registry,
        context
            .as_ref()
            .map(|(root, project)| (root.as_path(), project)),
        target,
    )
}

/// The project context credential selection resolves in: the clone root's
/// project while a clone is in flight (ignoring outer `--project` and
/// bundle context), else the context of `cwd` itself when it sits in a
/// workspace. Factored out of [`select_credential`] so derived queries —
/// like Bitbucket host-default fallback eligibility — resolve the exact
/// same context instead of diverging.
fn credential_context(
    registry: &AuthStore,
    ctx: &CredentialContext,
    cwd: &Path,
) -> Result<Option<(PathBuf, KnitProject)>> {
    if registry.projects.values().all(BTreeMap::is_empty) {
        return Ok(None);
    }
    match ctx.clone_root.clone() {
        Some(root) => {
            // The clone's active project ignores outer --project and bundle context.
            let project = store::load_config(&root)?
                .active_project
                .map(|id| -> Result<Option<KnitProject>> {
                    validate_name(&id).context("Invalid project id")?;
                    let path = store::project_path(&root, &id);
                    if path.exists() {
                        Ok(Some(store::read_json(&path)?))
                    } else {
                        Ok(None)
                    }
                })
                .transpose()?
                .flatten();
            Ok(project.map(|project| (root, project)))
        }
        None if context_root(cwd).is_some() => optional_project_context_in(ctx, cwd, None),
        None => Ok(None),
    }
}

/// The context tail of [`select_credential`] as a pure function, so callers
/// holding an explicit workspace/project (installer passes, dynamic helpers
/// with persisted context) select identically without touching process-global
/// state: nonempty project bindings win over the host default, and a `None`
/// context or a project without bindings falls through to the host default.
pub(crate) fn select_credential_with_context(
    registry: &AuthStore,
    context: Option<(&Path, &KnitProject)>,
    target: &(String, String),
) -> Result<Option<String>> {
    decide(registry, context, target).credential()
}

/// Where a selected credential comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialSource {
    Assigned,
    HostDefault,
}

/// Why a repository is served by ambient Git/forge access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AmbientReason {
    /// No assignment applies and the host has no default.
    NoPolicy,
    /// The project has assignments, and this exact remote was recorded as
    /// working without a Knit credential.
    RecordedAllowance,
}

/// Why no credential, and no ambient access either, may serve a repository.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// Several project repositories share the remote.
    Ambiguous,
    Unassigned {
        project: String,
        repo: String,
        pending: bool,
    },
    NotInProject,
    /// The assigned or default credential is missing or invalid.
    BadCredential {
        name: String,
        source: CredentialSource,
        error: anyhow::Error,
    },
    Other(anyhow::Error),
}

/// The one answer to "which credential serves this repository": used by the
/// resolver, the plain-Git installer and `knit auth status`.
#[derive(Debug)]
pub(crate) enum Decision {
    Credential {
        name: String,
        source: CredentialSource,
    },
    Ambient {
        reason: AmbientReason,
    },
    Refused {
        reason: Refusal,
    },
}

impl Decision {
    /// The resolver's view: a credential name, `None` for ambient access, or
    /// the refusal as an error.
    pub(crate) fn credential(self) -> Result<Option<String>> {
        match self {
            Decision::Credential { name, .. } => Ok(Some(name)),
            Decision::Ambient { .. } => Ok(None),
            Decision::Refused { reason } => Err(match reason {
                Refusal::Ambiguous => anyhow::anyhow!(
                    "Several project repositories match this forge remote; credential assignment is ambiguous"
                ),
                Refusal::Unassigned {
                    project,
                    repo,
                    pending,
                } => anyhow::anyhow!(
                    "Project `{project}` repository `{repo}` has no assigned credential; run `knit auth setup`{}",
                    if pending {
                        ", then `knit pull` to clone it"
                    } else {
                        ""
                    }
                ),
                Refusal::NotInProject => anyhow::anyhow!(
                    "Remote is not a configured repository in this project; refusing to select a forge credential"
                ),
                Refusal::BadCredential { error, .. } | Refusal::Other(error) => error,
            }),
        }
    }
}

/// Decide which credential serves `target` under `context`: nonempty project
/// assignments win over the host default, and a `None` context or a project
/// without assignments falls through to the host default.
pub(crate) fn decide(
    registry: &AuthStore,
    context: Option<(&Path, &KnitProject)>,
    target: &(String, String),
) -> Decision {
    if registry.projects.values().all(BTreeMap::is_empty) {
        return host_default_decision(registry, &target.0);
    }
    if let Some((root, project)) = context {
        let key = match project_key(root, &project.id) {
            Ok(key) => key,
            Err(error) => {
                return Decision::Refused {
                    reason: Refusal::Other(error),
                }
            }
        };
        if let Some(bindings) = registry
            .projects
            .get(&key)
            .filter(|bindings| !bindings.is_empty())
        {
            return decide_in_project(
                registry,
                bindings,
                project,
                target,
                &load_known_pending_repos(root, &project.id),
                ambient_for(registry, &key),
            );
        }
    }
    host_default_decision(registry, &target.0)
}

fn host_default_decision(registry: &AuthStore, host: &str) -> Decision {
    let Some(name) = registry.default_for_host(host) else {
        return Decision::Ambient {
            reason: AmbientReason::NoPolicy,
        };
    };
    let source = CredentialSource::HostDefault;
    match validated_binding(registry, &name, host) {
        Ok(_) => Decision::Credential { name, source },
        Err(error) => Decision::Refused {
            reason: Refusal::BadCredential {
                name,
                source,
                error,
            },
        },
    }
}

/// Shared project policy for Git/API resolution and clone helper coverage.
/// `Ok(None)` means an exact recorded ambient allowance; errors mean missing
/// or invalid access, including when the project has no assignments yet.
pub(crate) fn project_credential_name(
    registry: &AuthStore,
    root: &Path,
    project: &KnitProject,
    target: &(String, String),
) -> Result<Option<String>> {
    let key = project_key(root, &project.id)?;
    let empty = BTreeMap::new();
    binding_for_target(
        registry,
        registry.projects.get(&key).unwrap_or(&empty),
        project,
        target,
        &load_known_pending_repos(root, &project.id),
        ambient_for(registry, &key),
    )
    .map(|name| name.map(str::to_owned))
}

/// Whether a declared auth group claims this repository id (membership can
/// also be a pending repository the workspace has not materialized). A
/// declared member must authenticate through its group's credential: an
/// ambient allowance recorded while it was still ungrouped is stale the
/// moment the group claims it, and never satisfies the gate.
fn declared_group_member(project: &KnitProject, repo_id: &str) -> bool {
    project.auth.as_ref().is_some_and(|auth| {
        auth.groups
            .iter()
            .any(|group| group.repos.iter().any(|repo| repo == repo_id))
    })
}

fn binding_for_target<'a>(
    registry: &'a AuthStore,
    bindings: &BTreeMap<String, String>,
    project: &KnitProject,
    target: &(String, String),
    pending: &BTreeMap<String, String>,
    ambient: &BTreeMap<String, String>,
) -> Result<Option<&'a str>> {
    Ok(
        decide_in_project(registry, bindings, project, target, pending, ambient)
            .credential()?
            .and_then(|name| registry_name(registry, &name)),
    )
}

fn registry_name<'a>(registry: &'a AuthStore, name: &str) -> Option<&'a str> {
    registry
        .credentials
        .get_key_value(name)
        .map(|(key, _)| key.as_str())
}

fn decide_in_project(
    registry: &AuthStore,
    bindings: &BTreeMap<String, String>,
    project: &KnitProject,
    target: &(String, String),
    pending: &BTreeMap<String, String>,
    ambient: &BTreeMap<String, String>,
) -> Decision {
    // Materialized membership is authoritative; pending entries are used
    // only when no materialized repository matches the target.
    let mut matches: Vec<&str> = project
        .repos
        .iter()
        .filter(|repo| {
            repo.remote
                .as_deref()
                .and_then(|remote| remote_target(remote).ok())
                .as_ref()
                == Some(target)
        })
        .map(|repo| repo.id.as_str())
        .collect();
    let pending_only = matches.is_empty();
    if pending_only {
        matches.extend(
            pending
                .iter()
                .filter(|(_, remote)| remote_target(remote).ok().as_ref() == Some(target))
                .map(|(id, _)| id.as_str()),
        );
    }
    if matches.len() > 1 {
        return Decision::Refused {
            reason: Refusal::Ambiguous,
        };
    }
    if let Some(id) = matches.first() {
        if let Some(name) = bindings.get(*id) {
            let source = CredentialSource::Assigned;
            return match validated_binding(registry, name, &target.0) {
                Ok(_) => Decision::Credential {
                    name: name.clone(),
                    source,
                },
                Err(error) => Decision::Refused {
                    reason: Refusal::BadCredential {
                        name: name.clone(),
                        source,
                        error,
                    },
                },
            };
        }
    }
    match host_default_decision(registry, &target.0) {
        Decision::Ambient { .. } => {}
        decision => return decision,
    }
    if let Some(id) = matches.first() {
        if !declared_group_member(project, id) && ambient_allows(ambient, id, &target.0, &target.1)
        {
            return Decision::Ambient {
                reason: AmbientReason::RecordedAllowance,
            };
        }
        return Decision::Refused {
            reason: Refusal::Unassigned {
                project: project.id.clone(),
                repo: (*id).to_owned(),
                pending: pending_only,
            },
        };
    }
    Decision::Refused {
        reason: Refusal::NotInProject,
    }
}

/// The host's default credential, host-validated, when one resolves.
fn default_binding<'a>(registry: &'a AuthStore, host: &str) -> Result<Option<&'a str>> {
    Ok(host_default_decision(registry, host)
        .credential()?
        .and_then(|name| registry_name(registry, &name)))
}

fn validated_binding<'a>(
    registry: &'a AuthStore,
    name: &'a str,
    host: &str,
) -> Result<Option<&'a str>> {
    validate_name(name)?;
    let spec = registry
        .credentials
        .get(name)
        .with_context(|| format!("Assigned credential `{name}` is not configured"))?;
    validate_spec(spec)?;
    if !spec.host.eq_ignore_ascii_case(host) {
        bail!("Assigned credential host does not match the repository host");
    }
    Ok(Some(name))
}

#[cfg(test)]
mod tests {
    #[test]
    fn github_account_tokens_match_a_repository_before_its_account() {
        let raw = r#"{"acme": "account-token", "Acme/Widget": "repo-token", "empty": " "}"#;

        assert_eq!(
            super::github_account_token(raw, "acme/widget").as_deref(),
            Some("repo-token")
        );
        assert_eq!(
            super::github_account_token(raw, "ACME/other.git").as_deref(),
            Some("account-token")
        );
        assert_eq!(super::github_account_token(raw, "empty/repo"), None);
        assert_eq!(super::github_account_token(raw, "else/repo"), None);
        assert_eq!(super::github_account_token("not json", "acme/widget"), None);
    }

    use super::*;

    fn project() -> KnitProject {
        serde_json::from_value(serde_json::json!({
            "schemaVersion": "1", "kind": "KnitProject", "id": "one", "createdAt": "", "updatedAt": "",
            "repos": [{"id":"app", "path":"app", "remote":"git@github.com:org/app.git", "baseBranch":"main"},
                      {"id":"lib", "path":"lib", "remote":"https://github.com/org/lib", "baseBranch":"main"}]
        })).unwrap()
    }

    #[test]
    fn ambient_allowance_lets_recorded_remotes_through_the_strict_gate() {
        // The project has one assignment (`app` -> work), so the strict gate
        // applies to `lib`. A recorded ambient allowance bound to the exact
        // remote lets `lib` resolve to ambient; anything else still fails.
        let mut registry = AuthStore::default();
        registry.credentials.insert(
            "work".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        // A second credential on the host keeps it default-less, so the
        // strict gate (not an implicit host default) is what these
        // assertions exercise.

        registry.credentials.insert(
            "other".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        let bindings = BTreeMap::from([("app".to_string(), "work".to_string())]);
        let target = remote_target("https://github.com/org/lib").unwrap();
        let ambient = BTreeMap::from([("lib".to_string(), "github.com/org/lib".to_string())]);
        // Exact recorded remote: ambient access, no credential.
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &target,
            &BTreeMap::new(),
            &ambient
        )
        .unwrap()
        .is_none());
        // A different repository with no allowance stays strict.
        let app_target = remote_target("git@github.com:org/app.git").unwrap();
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &app_target,
            &BTreeMap::new(),
            &ambient
        )
        .unwrap()
        .is_some());
        // A URL change (renamed repository) revokes the allowance: the
        // recorded target no longer matches, so the gate fails closed.
        let moved = remote_target("https://github.com/org/lib-renamed").unwrap();
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &moved,
            &BTreeMap::new(),
            &ambient
        )
        .is_err());
    }

    #[test]
    fn pending_repositories_get_the_same_ambient_allowance_as_materialized_ones() {
        // A repository the membership knows but this workspace has not
        // materialized (the pending sidecar) follows the same precedence as a
        // tracked repo: binding first, exact ambient allowance second, strict
        // error otherwise.
        let mut registry = AuthStore::default();
        registry.credentials.insert(
            "work".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        // A second credential on the host keeps it default-less, so the
        // strict gate (not an implicit host default) is what these
        // assertions exercise.

        registry.credentials.insert(
            "other".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        let bindings = BTreeMap::from([("app".to_string(), "work".to_string())]);
        let target = remote_target("https://github.com/org/pend.git").unwrap();
        let pending = BTreeMap::from([(
            "pend".to_string(),
            "https://github.com/org/pend.git".to_string(),
        )]);
        let ambient = BTreeMap::from([("pend".to_string(), "github.com/org/pend".to_string())]);
        // Ambient allowance, no binding: through, no credential selected.
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &target,
            &pending,
            &ambient
        )
        .unwrap()
        .is_none());
        // An existing binding wins over the recorded allowance.
        let mut bound = bindings.clone();
        bound.insert("pend".to_string(), "work".to_string());
        assert_eq!(
            binding_for_target(&registry, &bound, &project(), &target, &pending, &ambient).unwrap(),
            Some("work")
        );
        // A URL change revokes the allowance: the pending remote moved, the
        // allowance still names the old target, so the gate fails closed.
        let moved = remote_target("https://github.com/org/pend-renamed.git").unwrap();
        let pending_moved = BTreeMap::from([(
            "pend".to_string(),
            "https://github.com/org/pend-renamed.git".to_string(),
        )]);
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &moved,
            &pending_moved,
            &ambient
        )
        .is_err());
    }

    #[test]
    fn declared_group_members_never_accept_stale_ambient_allowances() {
        // `lib` was public and cloned ambient (allowance recorded); the
        // remote later added it to a declared group. The allowance is stale:
        // the gate must demand the group's credential, in the tracked and
        // the pending shape alike, while an existing binding keeps winning.
        let grouped = serde_json::from_value::<KnitProject>(serde_json::json!({
            "schemaVersion": "1", "kind": "KnitProject", "id": "one", "createdAt": "", "updatedAt": "",
            "repos": [{"id":"app", "path":"app", "remote":"git@github.com:org/app.git", "baseBranch":"main"},
                      {"id":"lib", "path":"lib", "remote":"https://github.com/org/lib", "baseBranch":"main"}],
            "auth": {"groups": [{
                "id": "lib-group", "name": "Library", "provider": "github",
                "host": "github.com", "repos": ["lib"], "tokenTypes": ["fine_grained_pat"]
            }]}
        }))
        .unwrap();
        let mut registry = AuthStore::default();
        registry.credentials.insert(
            "work".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        // A second credential on the host keeps it default-less, so the
        // strict gate (not an implicit host default) is what these
        // assertions exercise.

        registry.credentials.insert(
            "other".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        let bindings = BTreeMap::from([("app".to_string(), "work".to_string())]);
        let target = remote_target("https://github.com/org/lib").unwrap();
        let ambient = BTreeMap::from([("lib".to_string(), "github.com/org/lib".to_string())]);
        // Tracked member: the exact-match allowance no longer applies.
        let error = binding_for_target(
            &registry,
            &bindings,
            &grouped,
            &target,
            &BTreeMap::new(),
            &ambient,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("no assigned credential"),
            "{error}"
        );
        // An explicit binding for the member still wins over the stale
        // allowance and over the strict error.
        let mut bound = bindings.clone();
        bound.insert("lib".to_string(), "work".to_string());
        assert_eq!(
            binding_for_target(
                &registry,
                &bound,
                &grouped,
                &target,
                &BTreeMap::new(),
                &ambient
            )
            .unwrap(),
            Some("work")
        );
        // Pending member: same rule. `pend` sits only in the membership
        // sidecar but is declared in the group.
        let pending = BTreeMap::from([(
            "pend".to_string(),
            "https://github.com/org/pend.git".to_string(),
        )]);
        let pending_target = remote_target("https://github.com/org/pend.git").unwrap();
        let mut grouped_pending = grouped.clone();
        grouped_pending.auth.as_mut().unwrap().groups[0]
            .repos
            .push("pend".into());
        let pending_ambient =
            BTreeMap::from([("pend".to_string(), "github.com/org/pend".to_string())]);
        assert!(
            binding_for_target(
                &registry,
                &bindings,
                &grouped_pending,
                &pending_target,
                &pending,
                &pending_ambient
            )
            .is_err(),
            "declared pending member must not resolve through a stale allowance"
        );
        // The same pending repository without group coverage keeps its
        // allowance.
        assert!(binding_for_target(
            &registry,
            &bindings,
            &grouped,
            &pending_target,
            &pending,
            &pending_ambient
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn scoped_project_credentials_never_become_host_defaults() {
        let spec = || CredentialSpec {
            provider: "github".into(),
            host: "github.com".into(),
            username: None,
            token_type: None,
            token_env: None,
        };
        // Sole credential on the host, but project-scoped: the upgrade gives
        // the host no default, so the token cannot leak into other projects.
        let mut store = AuthStore::default();
        store.credentials.insert("project-token".into(), spec());
        store.scoped_credentials.insert("project-token".into());
        upgrade(&mut store);
        assert!(store.default_for_host("github.com").is_none());
        // An explicit deliberate choice promotes it and is served.
        store
            .defaults
            .insert("github.com".into(), "project-token".into());
        assert_eq!(
            store.default_for_host("github.com").as_deref(),
            Some("project-token")
        );

        // A marked token beside an ordinary one: the ordinary credential is
        // the only candidate the upgrade makes the default.
        let mut store = AuthStore::default();
        store.credentials.insert("project-token".into(), spec());
        store.credentials.insert("global-token".into(), spec());
        store.scoped_credentials.insert("project-token".into());
        upgrade(&mut store);
        assert_eq!(
            store.default_for_host("github.com").as_deref(),
            Some("global-token")
        );

        // Staging never picks a scoped name, and a global addition still
        // becomes the default despite a scoped sibling on the host.
        let mut store = AuthStore::default();
        store.credentials.insert("project-token".into(), spec());
        store.scoped_credentials.insert("project-token".into());
        assert!(!stage_default_if_absent(
            &mut store,
            "github.com",
            "project-token"
        ));
        assert!(store.defaults.is_empty());
        store.credentials.insert("global-token".into(), spec());
        assert!(stage_default_if_absent(
            &mut store,
            "github.com",
            "global-token"
        ));
        assert_eq!(
            store.default_for_host("github.com").as_deref(),
            Some("global-token")
        );
    }

    #[test]
    fn scoped_markers_naming_missing_credentials_are_pruned_at_validation() {
        let mut store = AuthStore::default();
        store.credentials.insert(
            "live".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        store.scoped_credentials.insert("live".into());
        store.scoped_credentials.insert("ghost".into());
        validate_store(&mut store).unwrap();
        assert!(store.scoped_credentials.contains("live"));
        assert!(!store.scoped_credentials.contains("ghost"));
        // The marker round-trips through serialization (camelCase, skipped
        // when empty).
        let json = serde_json::to_value(AuthStore::default()).unwrap();
        assert!(json.get("scopedCredentials").is_none());
        let mut marked = AuthStore::default();
        marked.scoped_credentials.insert("x".into());
        let json = serde_json::to_value(&marked).unwrap();
        assert_eq!(json["scopedCredentials"], serde_json::json!(["x"]));
    }

    #[test]
    fn equivalent_https_and_ssh_remotes() {
        let expected = ("github.com".into(), "org/app".into());
        for remote in [
            "https://GitHub.com/org/app.git",
            "git@github.com:org/app.git",
            "ssh://git@github.com/org/app/",
        ] {
            assert_eq!(remote_target(remote).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_secret_bearing_and_ambiguous_remotes_without_echo() {
        for remote in [
            "https://SECRET@github.com/org/app",
            "https://u:SECRET@github.com/org/app",
            "https://github.com/org/../app",
            "https://github.com/org/%2e%2e/app",
            "https://github.com:0/org/app",
            "https://github.com/org/app?SECRET",
            "http://SECRET@forge.example.test:3000/org/app",
            "http://forge.example.test:3000/org/app#SECRET",
            "http://forge.example.test:3000/org/../app",
            "ssh://SECRET@forge.example.test:2222/org/app",
            "ftp://github.com/org/app",
            "user@github.com:org/app",
            "https://github.com/org//app",
        ] {
            let error = remote_target(remote).unwrap_err().to_string();
            assert!(!error.contains("SECRET"));
        }
    }

    #[test]
    fn custom_ports_and_plain_http_are_part_of_the_origin() {
        let origin = |remote: &str| {
            let origin = remote_origin(remote).unwrap();
            (origin.scheme, origin.host, origin.path)
        };
        for (remote, expected) in [
            (
                "https://GitLab.Company.test:8443/group/repo.git",
                ("https", "gitlab.company.test:8443", "group/repo"),
            ),
            (
                "https://github.com:443/org/app",
                ("https", "github.com", "org/app"),
            ),
            (
                "http://forgejo.example.internal:3000/org/repo.git",
                ("http", "forgejo.example.internal:3000", "org/repo"),
            ),
            (
                "http://forgejo.example.internal:80/org/repo",
                ("http", "forgejo.example.internal", "org/repo"),
            ),
            (
                "http://[::1]:3000/org/repo.git",
                ("http", "[::1]:3000", "org/repo"),
            ),
            // SSH transport ports are not the forge's web origin.
            (
                "ssh://git@forge.company.test:2222/org/repo.git",
                ("https", "forge.company.test", "org/repo"),
            ),
            (
                "git@forge.company.test:org/repo.git",
                ("https", "forge.company.test", "org/repo"),
            ),
        ] {
            let (scheme, host, path) = expected;
            assert_eq!(origin(remote), (scheme, host.to_owned(), path.to_owned()));
        }
        assert_eq!(
            remote_origin("http://forgejo.example.internal:3000/org/repo")
                .unwrap()
                .base_url(),
            "http://forgejo.example.internal:3000"
        );
    }

    #[test]
    fn credential_hosts_accept_ports_and_ipv6_literals() {
        for host in [
            "gitlab.company.test:8443",
            "127.0.0.1:3000",
            "[::1]",
            "[::1]:3000",
        ] {
            validate_host(host).unwrap();
        }
        for host in [
            "gitlab.company.test:",
            "gitlab.company.test:0",
            "gitlab.company.test:08443",
            "gitlab.company.test:65536",
            "gitlab.company.test:84a3",
            "https://gitlab.company.test",
            "gitlab.company.test/path",
            "user@gitlab.company.test",
            "[::1",
            "[not-ipv6]:3000",
        ] {
            assert!(validate_host(host).is_err(), "{host}");
        }
    }

    #[test]
    fn plain_http_tokens_go_only_to_loopback_or_allowed_origins() {
        for host in [
            "localhost",
            "localhost:3000",
            "forge.localhost:3000",
            "127.0.0.1:3000",
            "127.8.9.10",
            "[::1]:3000",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "forge.example.test:3000",
            "localhost.example.test",
            "10.0.0.1:3000",
            "128.0.0.1",
            "[::2]:3000",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
        let mut registry = AuthStore::default();
        let origin = |remote: &str| remote_origin(remote).unwrap();
        ensure_token_transport(&registry, &origin("https://forge.example.test/org/app")).unwrap();
        ensure_token_transport(&registry, &origin("http://127.0.0.1:3000/org/app")).unwrap();
        let error =
            ensure_token_transport(&registry, &origin("http://forge.example.test:3000/org/app"))
                .unwrap_err()
                .to_string();
        assert!(error.contains("http://forge.example.test:3000"), "{error}");
        assert!(
            error.contains("knit auth allow-http forge.example.test:3000"),
            "{error}"
        );
        registry
            .plain_http_hosts
            .insert("forge.example.test:3000".into());
        ensure_token_transport(&registry, &origin("http://forge.example.test:3000/org/app"))
            .unwrap();
        // The allowance names one origin: another port or the default port is
        // a different one.
        assert!(ensure_token_transport(
            &registry,
            &origin("http://forge.example.test:3001/org/app")
        )
        .is_err());
        assert!(
            ensure_token_transport(&registry, &origin("http://forge.example.test/org/app"))
                .is_err()
        );
    }

    #[test]
    fn host_defaults_are_keyed_by_host_and_port() {
        let spec = |host: &str| CredentialSpec {
            provider: "gitlab".into(),
            host: host.into(),
            username: None,
            token_env: None,
            token_type: None,
        };
        let mut registry = AuthStore::default();
        registry
            .credentials
            .insert("ported".into(), spec("gitlab.company.test:8443"));
        registry
            .credentials
            .insert("legacy".into(), spec("gitlab.company.test"));
        upgrade(&mut registry);
        let cwd = std::env::temp_dir();
        let selected = |remote: &str| {
            select_credential(
                &registry,
                &CredentialContext::default(),
                &cwd,
                &remote_target(remote).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            selected("https://gitlab.company.test:8443/group/app.git").as_deref(),
            Some("ported")
        );
        for remote in [
            "https://gitlab.company.test/group/app.git",
            "https://gitlab.company.test:443/group/app.git",
            "ssh://git@gitlab.company.test:2222/group/app.git",
            "git@gitlab.company.test:group/app.git",
        ] {
            assert_eq!(selected(remote).as_deref(), Some("legacy"), "{remote}");
        }
        assert_eq!(
            selected("https://gitlab.company.test:9443/group/app.git"),
            None
        );
    }

    #[test]
    fn partial_project_assignments_never_fall_back() {
        let mut registry = AuthStore::default();
        registry.credentials.insert(
            "work".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_env: None,
                token_type: None,
            },
        );
        // A second credential on the host keeps it default-less, so the
        // strict gate (not an implicit host default) is what these
        // assertions exercise.

        registry.credentials.insert(
            "other".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        let bindings = BTreeMap::from([("app".into(), "work".into())]);
        assert_eq!(
            binding_for_target(
                &registry,
                &bindings,
                &project(),
                &remote_target("https://github.com/org/app").unwrap(),
                &BTreeMap::new(),
                &BTreeMap::new()
            )
            .unwrap(),
            Some("work")
        );
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &remote_target("https://github.com/org/lib").unwrap(),
            &BTreeMap::new(),
            &BTreeMap::new()
        )
        .is_err());
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &remote_target("https://gitlab.com/other/app").unwrap(),
            &BTreeMap::new(),
            &BTreeMap::new()
        )
        .is_err());
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &remote_target("https://github.com/other/app").unwrap(),
            &BTreeMap::new(),
            &BTreeMap::new()
        )
        .is_err());
    }

    #[test]
    fn same_remote_uses_only_its_projects_assignment() {
        let spec = CredentialSpec {
            provider: "github".into(),
            host: "github.com".into(),
            username: None,
            token_env: None,
            token_type: None,
        };
        let mut registry = AuthStore::default();
        registry.credentials.insert("narrow".into(), spec.clone());
        registry.credentials.insert("classic".into(), spec);
        let target = remote_target("https://github.com/org/app").unwrap();
        for name in ["narrow", "classic"] {
            let bindings = BTreeMap::from([("app".into(), name.into())]);
            assert_eq!(
                binding_for_target(
                    &registry,
                    &bindings,
                    &project(),
                    &target,
                    &BTreeMap::new(),
                    &BTreeMap::new()
                )
                .unwrap(),
                Some(name)
            );
        }
        let bindings = BTreeMap::from([("app".into(), "missing".into())]);
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &target,
            &BTreeMap::new(),
            &BTreeMap::new()
        )
        .is_err());
        registry.credentials.get_mut("narrow").unwrap().host = "gitlab.com".into();
        let bindings = BTreeMap::from([("app".into(), "narrow".into())]);
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project(),
            &target,
            &BTreeMap::new(),
            &BTreeMap::new()
        )
        .is_err());
    }

    #[test]
    fn duplicate_remote_assignment_is_ambiguous() {
        let mut project = project();
        project.repos.push(project.repos[0].clone());
        assert!(binding_for_target(
            &AuthStore::default(),
            &BTreeMap::new(),
            &project,
            &remote_target("https://github.com/org/app").unwrap(),
            &BTreeMap::new(),
            &BTreeMap::new()
        )
        .is_err());
    }

    fn authed_project() -> KnitProject {
        let mut project = project();
        project.auth = Some(
            serde_json::from_value(serde_json::json!({
                "groups": [{
                    "id": "gh", "name": "GitHub", "provider": "github", "host": "github.com",
                    "repos": ["app"], "tokenTypes": ["classic_pat"]
                }]
            }))
            .unwrap(),
        );
        project
    }

    #[test]
    fn project_auth_validation_rejects_unknown_mismatched_and_ambiguous_refs() {
        let valid = authed_project();
        assert!(validate_project_auth(&valid).is_ok());

        // Unknown repository: a typo, never silently treated as scoped.
        let mut typo = authed_project();
        typo.auth.as_mut().unwrap().groups[0].repos = vec!["appp".into()];
        let error = validate_project_auth(&typo).unwrap_err().to_string();
        assert!(error.contains("unknown repository `appp`"), "{error}");

        // Host mismatch: group host must be the repository's host.
        let mut wrong_host = authed_project();
        wrong_host.auth.as_mut().unwrap().groups[0].host = "ghe.example.com".into();
        assert!(validate_project_auth(&wrong_host)
            .unwrap_err()
            .to_string()
            .contains("is for host"));

        // Provider mismatch on a known forge: the URL is authoritative.
        let mut wrong_provider = authed_project();
        wrong_provider.auth.as_mut().unwrap().groups[0].provider = "gitlab".into();
        wrong_provider.auth.as_mut().unwrap().groups[0].token_types =
            vec!["personal_access_token".into()];
        assert!(validate_project_auth(&wrong_provider)
            .unwrap_err()
            .to_string()
            .contains("declares provider `gitlab`"));

        // A custom host trusts the declared provider (URL says nothing).
        let mut custom = project();
        custom.repos[0].remote = Some("https://git.example.test/org/app.git".into());
        custom.auth = Some(serde_json::from_value(serde_json::json!({
            "groups": [{
                "id": "g", "name": "Self-hosted", "provider": "gitlab", "host": "git.example.test",
                "repos": ["app"], "tokenTypes": ["personal_access_token"]
            }]
        }))
        .unwrap());
        assert!(validate_project_auth(&custom).is_ok());

        // Ambiguous local ids never match any candidate.
        let mut ambiguous = authed_project();
        ambiguous.repos.push(ambiguous.repos[0].clone());
        assert!(validate_project_auth(&ambiguous)
            .unwrap_err()
            .to_string()
            .contains("more than once"));

        // Host comparison is case-insensitive.
        let mut case = authed_project();
        case.auth.as_mut().unwrap().groups[0].host = "GitHub.com".into();
        assert!(validate_project_auth(&case).is_ok());

        // Several groups may share one host as long as repos do not overlap.
        let mut shared = authed_project();
        shared.auth.as_mut().unwrap().groups.push(
            serde_json::from_value(serde_json::json!({
                "id": "gh2", "name": "Second GitHub", "provider": "github", "host": "github.com",
                "repos": ["lib"], "tokenTypes": ["fine_grained_pat"]
            }))
            .unwrap(),
        );
        assert!(validate_project_auth(&shared).is_ok());
    }

    #[test]
    fn pending_membership_references_validate_and_resolve() {
        // Scoped workspace: `lib` was never cloned, but the membership knows
        // it, so the reference validates and a binding can serve its URL.
        let mut project = authed_project();
        project.repos.truncate(1); // only `app` exists locally
        project.auth.as_mut().unwrap().groups[0].repos = vec!["app".into(), "lib".into()];
        let pending = BTreeMap::from([(
            "lib".to_string(),
            "https://github.com/org/lib.git".to_string(),
        )]);
        assert!(validate_project_auth_with_pending(&project, &pending).is_ok());
        // Without the membership record the same reference is a typo.
        assert!(validate_project_auth(&project).is_err());

        // A pending reference must still sit on the group's forge.
        let mut off_host = project.clone();
        off_host.auth.as_mut().unwrap().groups[0].repos = vec!["lib".into()];
        let wrong = BTreeMap::from([(
            "lib".to_string(),
            "https://gitlab.com/org/lib.git".to_string(),
        )]);
        assert!(validate_project_auth_with_pending(&off_host, &wrong).is_err());

        // The resolver serves a pending repository once it has a binding,
        // fails actionably without one, and refuses ambiguity.
        let mut registry = AuthStore::default();
        registry.credentials.insert(
            "work".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_env: None,
                token_type: None,
            },
        );
        // A second credential on the host keeps it default-less, so the
        // strict gate (not an implicit host default) is what these
        // assertions exercise.

        registry.credentials.insert(
            "other".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        let target = remote_target("https://github.com/org/lib").unwrap();
        let no_binding = BTreeMap::new();
        assert!(binding_for_target(
            &registry,
            &no_binding,
            &project,
            &target,
            &pending,
            &BTreeMap::new()
        )
        .unwrap_err()
        .to_string()
        .contains("run `knit auth setup`, then `knit pull`"));
        let bindings = BTreeMap::from([("lib".into(), "work".into())]);
        assert_eq!(
            binding_for_target(
                &registry,
                &bindings,
                &project,
                &target,
                &pending,
                &BTreeMap::new()
            )
            .unwrap(),
            Some("work")
        );
        let mut two = pending.clone();
        two.insert(
            "lib2".to_string(),
            "https://github.com/org/lib.git".to_string(),
        );
        assert!(binding_for_target(
            &registry,
            &bindings,
            &project,
            &target,
            &two,
            &BTreeMap::new()
        )
        .unwrap_err()
        .to_string()
        .contains("ambiguous"));
    }

    #[test]
    fn bitbucket_git_username_follows_the_recorded_token_type() {
        let credential =
            |provider: &str, token_type: Option<&str>, username: Option<&str>| ResolvedCredential {
                name: "synthetic".into(),
                provider: provider.into(),
                host: "exampleforge.test".into(),
                username: username.unwrap_or_default().into(),
                token_type: token_type.map(str::to_owned),
                token: "synthetic-secret".into(),
                plain_http: false,
            };
        // Known kinds decide the scheme even when the recorded username
        // disagrees or is missing.
        assert_eq!(
            credential("bitbucket", Some("atlassian_api_token"), None).git_username(),
            "x-bitbucket-api-token-auth"
        );
        assert_eq!(
            credential(
                "bitbucket",
                Some("atlassian_api_token"),
                Some("dev@example.org")
            )
            .git_username(),
            "x-bitbucket-api-token-auth"
        );
        assert_eq!(
            credential("bitbucket", Some("access_token"), Some("dev@example.org")).git_username(),
            "x-token-auth"
        );
        assert_eq!(
            credential("bitbucket", Some("access_token"), None).git_username(),
            "x-token-auth"
        );
        // Old legacy credentials without a classification keep the recorded
        // username heuristic.
        assert_eq!(
            credential("bitbucket", None, Some("dev@example.org")).git_username(),
            "x-bitbucket-api-token-auth"
        );
        assert_eq!(
            credential("bitbucket", None, None).git_username(),
            "x-token-auth"
        );
        // Other providers never consult the token kind.
        assert_eq!(
            credential("github", Some("classic_pat"), None).git_username(),
            "x-access-token"
        );
        assert_eq!(
            credential(
                "gitlab",
                Some("personal_access_token"),
                Some("dev@example.org")
            )
            .git_username(),
            "dev@example.org"
        );
        assert_eq!(credential("gitlab", None, None).git_username(), "oauth2");
    }

    #[test]
    fn token_type_metadata_is_validated_against_the_provider() {
        let mut spec = CredentialSpec {
            provider: "bitbucket".into(),
            host: "bitbucket.org".into(),
            username: None,
            token_env: None,
            token_type: Some("atlassian_api_token".into()),
        };
        assert!(validate_spec(&spec).is_ok());
        spec.token_type = Some("fine_grained_pat".into());
        assert!(validate_spec(&spec).is_err());
        spec.provider = "forgejo".into();
        spec.host = "codeberg.org".into();
        spec.token_type = Some("access_token".into());
        assert!(validate_spec(&spec).is_ok());
        // Forgejo aliases share the same token kinds.
        spec.provider = "codeberg".into();
        assert!(validate_spec(&spec).is_ok());
    }

    #[test]
    fn clone_selection_rejects_unknown_and_duplicate_hosts() {
        let mut registry = AuthStore::default();
        registry.credentials.insert(
            "work".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "GitHub.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        registry.credentials.insert(
            "legacy".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        registry.credentials.insert(
            "cloud".into(),
            CredentialSpec {
                provider: "bitbucket".into(),
                host: "bitbucket.org".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );

        // Repeating one name is idempotent; different providers coexist.
        assert_eq!(
            validated_clone_selection(
                &registry,
                &["work".to_string(), "work".to_string(), "cloud".to_string()]
            )
            .unwrap(),
            vec![
                ("work".to_string(), "github.com".to_string()),
                ("cloud".to_string(), "bitbucket.org".to_string())
            ]
        );

        let error = validated_clone_selection(&registry, &["missing".to_string()])
            .unwrap_err()
            .to_string();
        assert!(error.contains("`missing` is not configured"), "{error}");
        assert!(
            error.contains("Saved credentials: cloud, legacy, work"),
            "{error}"
        );

        let error =
            validated_clone_selection(&registry, &["work".to_string(), "legacy".to_string()])
                .unwrap_err()
                .to_string();
        assert!(
            error.contains("`work` and `legacy` are both for github.com"),
            "{error}"
        );

        assert_eq!(
            validated_clone_selection(&registry, &[]).unwrap(),
            Vec::<(String, String)>::new()
        );
    }

    #[test]
    fn adhoc_context_keeps_legacy_auth_without_borrowing_another_project() {
        assert_eq!(project_from_bundle(None, None), None);
        assert_eq!(
            project_from_bundle(Some(None), Some("unrelated".into())),
            None
        );
        assert_eq!(
            project_from_bundle(Some(Some("bundle".into())), Some("active".into())),
            Some("bundle".into())
        );
        assert_eq!(
            project_from_bundle(None, Some("active".into())),
            Some("active".into())
        );
    }

    #[test]
    fn project_keys_do_not_collide_across_workspaces() {
        let temporary = std::env::temp_dir().join(format!("knit-auth-{}", std::process::id()));
        for root in [temporary.join("one"), temporary.join("two")] {
            fs::create_dir_all(root.join(".knit/projects")).unwrap();
            fs::write(store::project_path(&root, "same"), "{}").unwrap();
        }
        assert_ne!(
            project_key(&temporary.join("one"), "same").unwrap(),
            project_key(&temporary.join("two"), "same").unwrap()
        );
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn upgrading_an_old_store_keeps_every_decision() {
        let temporary =
            std::env::temp_dir().join(format!("knit-auth-upgrade-{}", std::process::id()));
        let root = temporary.join("workspace");
        fs::create_dir_all(root.join(".knit/projects")).unwrap();
        fs::write(store::project_path(&root, "one"), "{}").unwrap();
        let key = project_key(&root, "one").unwrap();
        let project = project();
        let github = serde_json::json!({"provider": "github", "host": "github.com"});
        let gitlab = serde_json::json!({"provider": "gitlab", "host": "gitlab.com"});
        // Targets: app and lib (both project members on github.com) without
        // and with the project context, then a gitlab.com repository.
        let targets = [
            ("git@github.com:org/app.git", false),
            ("https://github.com/org/lib", false),
            ("git@github.com:org/app.git", true),
            ("https://github.com/org/lib", true),
            ("https://gitlab.com/org/tool.git", false),
        ];
        // Each expected row is what the implicit-default rules of older Knit
        // decided for the targets above.
        let cases = [
            (
                "one credential",
                serde_json::json!({"credentials": {"solo": github}}),
                ["solo", "solo", "solo", "solo", "ambient"],
            ),
            (
                "several credentials",
                serde_json::json!({"credentials": {"a": github, "b": github}}),
                ["ambient", "ambient", "ambient", "ambient", "ambient"],
            ),
            (
                "several credentials, explicit default",
                serde_json::json!({
                    "credentials": {"a": github, "b": github},
                    "defaults": {"github.com": "b"}
                }),
                ["b", "b", "b", "b", "ambient"],
            ),
            (
                "scoped credential only",
                serde_json::json!({
                    "credentials": {"p": github},
                    "scopedCredentials": ["p"]
                }),
                ["ambient", "ambient", "ambient", "ambient", "ambient"],
            ),
            (
                "scoped plus one normal",
                serde_json::json!({
                    "credentials": {"p": github, "g": github},
                    "scopedCredentials": ["p"]
                }),
                ["g", "g", "g", "g", "ambient"],
            ),
            (
                "explicit default naming a scoped credential",
                serde_json::json!({
                    "credentials": {"p": github, "g": github},
                    "scopedCredentials": ["p"],
                    "defaults": {"github.com": "p"}
                }),
                ["p", "p", "p", "p", "ambient"],
            ),
            (
                "project binding beside a sole normal credential",
                serde_json::json!({
                    "credentials": {"solo": github, "proj": github},
                    "scopedCredentials": ["proj"],
                    "projects": {key.clone(): {"app": "proj"}}
                }),
                ["solo", "solo", "proj", "solo", "ambient"],
            ),
            (
                "project binding without a host default",
                serde_json::json!({
                    "credentials": {"a": github, "b": github},
                    "projects": {key.clone(): {"app": "a"}}
                }),
                ["ambient", "ambient", "a", "refused", "ambient"],
            ),
            (
                "one credential on each of two hosts",
                serde_json::json!({"credentials": {"solo": github, "lab": gitlab}}),
                ["solo", "solo", "solo", "solo", "lab"],
            ),
        ];
        let decisions = |store: &AuthStore| -> Vec<String> {
            targets
                .iter()
                .map(|(remote, in_project)| {
                    let context = in_project.then_some((root.as_path(), &project));
                    match decide(store, context, &remote_target(remote).unwrap()).credential() {
                        Ok(Some(name)) => name,
                        Ok(None) => "ambient".into(),
                        Err(_) => "refused".into(),
                    }
                })
                .collect()
        };
        let path = temporary.join("forge-auth.json");
        for (case, old, expected) in cases {
            fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
            let loaded = load_store(&path).unwrap();
            assert_eq!(decisions(&loaded), expected, "{case}: after loading");
            save_store(&path, &loaded).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved["version"], STORE_VERSION, "{case}");
            assert_eq!(
                decisions(&load_store(&path).unwrap()),
                expected,
                "{case}: after saving"
            );
        }
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn a_sole_token_is_the_host_default_however_the_store_was_written() {
        let temporary =
            std::env::temp_dir().join(format!("knit-auth-sole-token-{}", std::process::id()));
        fs::create_dir_all(&temporary).unwrap();
        let path = temporary.join("forge-auth.json");
        let target = remote_target("https://github.com/org/app.git").unwrap();
        let credential = |store: &AuthStore| decide(store, None, &target).credential().unwrap();

        // Edited by hand after this Knit saved it: the version is current, the default is gone.
        fs::write(
            &path,
            r#"{"version": 1, "credentials": {"solo": {"provider": "github", "host": "github.com"}}}"#,
        )
        .unwrap();
        let store = load_store(&path).unwrap();
        assert_eq!(
            store.default_for_host("github.com").as_deref(),
            Some("solo")
        );
        assert_eq!(credential(&store).as_deref(), Some("solo"));

        // Two tokens and no choice stay undecided.
        fs::write(
            &path,
            r#"{"version": 1, "credentials": {
                "one": {"provider": "github", "host": "github.com"},
                "two": {"provider": "github", "host": "github.com"}}}"#,
        )
        .unwrap();
        let store = load_store(&path).unwrap();
        assert_eq!(store.default_for_host("github.com"), None);
        assert_eq!(credential(&store), None);
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn private_store_keeps_secrets_out_of_registry_and_restricts_modes() {
        let temporary =
            std::env::temp_dir().join(format!("knit-auth-private-{}", std::process::id()));
        let path = temporary.join("secrets.json");
        write_private(&path, &BTreeMap::from([("work", "SECRET")])).unwrap();
        let read: BTreeMap<String, String> = load_file(&path).unwrap();
        assert_eq!(read["work"], "SECRET");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&temporary).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        fs::remove_dir_all(temporary).unwrap();
    }

    /// Child body for the clone-root resolver test; runs with an isolated
    /// KNIT_HOME and a cwd inside the outer workspace.
    #[test]
    fn clone_root_resolver_child() {
        let Ok(outer) = std::env::var("KNIT_CLONE_ROOT_OUTER") else {
            return;
        };
        let outer = PathBuf::from(outer);
        let clone_root = PathBuf::from(std::env::var("KNIT_CLONE_ROOT_TARGET").unwrap());
        let key_outer = project_key(&outer, "outerproj").unwrap();
        let key_clone = project_key(&clone_root, "cloneproj").unwrap();
        let mut store = AuthStore::default();
        store.credentials.insert(
            "work".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        save_credential(&store, "work", Some("synthetic-child-token")).unwrap();
        store.projects.insert(
            key_outer,
            BTreeMap::from([("o-r".to_string(), "work".to_string())]),
        );
        store.projects.insert(
            key_clone,
            BTreeMap::from([("c-r".to_string(), "work".to_string())]),
        );
        store.ambient.clear();
        save(&store).unwrap();

        // The outer context selects the outer project (as a command run from
        // a parent bundle worktree would). A clone root pins assignments to
        // the clone's project: it must answer, not the selected project —
        // the outer project has no `c-r` repository at all.
        let cloning = CredentialContext {
            project: Some("outerproj".into()),
            clone_root: Some(clone_root.clone()),
        };
        let resolved = resolve_in(&cloning, &outer, Some("https://github.com/org/c.git"))
            .expect("clone root assignment resolution failed");
        assert_eq!(
            resolved.as_ref().map(|credential| credential.name.as_str()),
            Some("work"),
            "clone root's own project must resolve the clone repositories"
        );

        // Normal (non-clone) context is unchanged: the outer project's own
        // repository resolves through the regular path.
        let resolved = resolve_in(
            &CredentialContext::default(),
            &outer,
            Some("https://github.com/org/o.git"),
        )
        .expect("outer assignment resolution failed")
        .expect("outer repository should resolve");
        assert_eq!(resolved.name, "work");
    }

    #[test]
    fn clone_root_assignments_ignore_outer_bundle_context() {
        let temporary =
            std::env::temp_dir().join(format!("knit-clone-root-{}", std::process::id()));
        let outer = temporary.join("outer");
        let clone_root = temporary.join("clonetarget");
        for (root, project_id, repo_id, remote) in [
            (&outer, "outerproj", "o-r", "https://github.com/org/o.git"),
            (
                &clone_root,
                "cloneproj",
                "c-r",
                "https://github.com/org/c.git",
            ),
        ] {
            fs::create_dir_all(root.join(".knit/projects")).unwrap();
            fs::write(
                root.join(".knit/config.json"),
                format!(r#"{{"schemaVersion":"0.1","activeProject":"{project_id}"}}"#),
            )
            .unwrap();
            fs::write(
                root.join(format!(".knit/projects/{project_id}.project.json")),
                serde_json::json!({
                    "schemaVersion": "1", "kind": "KnitProject", "id": project_id,
                    "createdAt": "", "updatedAt": "",
                    "repos": [{"id": repo_id, "path": repo_id, "remote": remote,
                               "baseBranch": "main"}]
                })
                .to_string(),
            )
            .unwrap();
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "auth::tests::clone_root_resolver_child",
                "--nocapture",
            ])
            .current_dir(&outer)
            .env("KNIT_CLONE_ROOT_OUTER", &outer)
            .env("KNIT_CLONE_ROOT_TARGET", &clone_root)
            .env("KNIT_HOME", temporary.join("home"))
            .env_remove("KNIT_BUNDLE")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        fs::remove_dir_all(temporary).unwrap();
    }

    /// Child body for the resolve_repository regression: project membership
    /// resolves explicit targets from a workspace root with zero assignments,
    /// and a checkout origin only counts when it IS the explicit target.
    #[test]
    fn resolve_repository_child() {
        let Ok(workspace) = std::env::var("KNIT_RESOLVE_REPO_ROOT") else {
            return;
        };
        let workspace = PathBuf::from(workspace);
        let outside = PathBuf::from(std::env::var("KNIT_RESOLVE_REPO_OUTSIDE").unwrap());
        let key = project_key(&workspace, "proj").unwrap();
        let mut store = AuthStore::default();
        store.credentials.insert(
            "gh-def".into(),
            CredentialSpec {
                provider: "github".into(),
                host: "github.com".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        store.credentials.insert(
            "bb-def".into(),
            CredentialSpec {
                provider: "bitbucket".into(),
                host: "bitbucket.org".into(),
                username: Some("dev@example.org".into()),
                // A known kind decides the Git username even though the
                // recorded email disagrees with it.
                token_type: Some("access_token".into()),
                token_env: None,
            },
        );
        save_credential(&store, "gh-def", Some("synthetic-gh")).unwrap();
        save_credential(&store, "bb-def", Some("synthetic-bb")).unwrap();
        // Zero assignments: the per-host defaults must serve both providers
        // from the plain workspace root (no .git anywhere in scope).
        store.projects.insert(key.clone(), BTreeMap::new());
        save(&store).unwrap();

        let resolved = resolve_repository(&workspace, "github", "org/tool")
            .unwrap()
            .expect("github default must resolve from the workspace root");
        assert_eq!(resolved.name, "gh-def");
        assert_eq!(resolved.git_username(), "x-access-token");
        let resolved = resolve_repository(&workspace, "bitbucket", "team/tool")
            .unwrap()
            .expect("bitbucket default must resolve from the workspace root");
        assert_eq!(resolved.name, "bb-def");
        assert_eq!(resolved.token_type.as_deref(), Some("access_token"));
        assert_eq!(resolved.git_username(), "x-token-auth");

        // A second remote with the same repository path on an unassigned
        // custom host keeps the explicit target ambiguous, never guessed.
        let project_path = workspace.join(".knit/projects/proj.project.json");
        let mut project: KnitProject = serde_json::from_slice(&fs::read(&project_path).unwrap())
            .unwrap_or_else(|_| serde_json::from_value(serde_json::json!({
                "schemaVersion": "1", "kind": "KnitProject", "id": "proj",
                "createdAt": "", "updatedAt": "",
                "repos": [
                    {"id": "gh", "path": "gh", "remote": "https://github.com/org/tool.git", "baseBranch": "main"},
                    {"id": "bb", "path": "bb", "remote": "https://bitbucket.org/team/tool.git", "baseBranch": "main"}
                ]
            })).unwrap());
        project.repos.push(
            serde_json::from_value(serde_json::json!({
                "id": "ghes", "path": "ghes", "remote": "https://ghes.example.com/org/tool.git",
                "baseBranch": "main"
            }))
            .unwrap(),
        );
        fs::write(&project_path, serde_json::to_vec(&project).unwrap()).unwrap();
        let error = resolve_repository(&workspace, "github", "org/tool")
            .map(|_| ())
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("ambiguous"), "{error}");

        // Outside any workspace, the checkout origin is the only evidence and
        // must match the explicit provider AND repository path exactly. Move
        // the process cwd out there too: context_root falls back to it.
        let sibling = |name: &str, origin: &str| {
            let path = outside.join(name);
            fs::create_dir_all(&path).unwrap();
            for args in [
                vec!["init", "--quiet"],
                vec!["remote", "add", "origin", origin],
            ] {
                assert!(crate::git::git_command(&path)
                    .args(&args)
                    .status()
                    .unwrap()
                    .success());
            }
            std::env::set_current_dir(&path).unwrap();
            path
        };
        let wrong_provider = sibling("wrong-provider", "https://gitlab.com/other/thing.git");
        let error = resolve_repository(&wrong_provider, "github", "org/tool")
            .map(|_| ())
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("does not match the explicit"), "{error}");
        let wrong_path = sibling("wrong-path", "https://github.com/org/other.git");
        let error = resolve_repository(&wrong_path, "github", "org/tool")
            .map(|_| ())
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("does not match the explicit"), "{error}");
        let matching = sibling("matching", "https://github.com/org/tool.git");
        let resolved = resolve_repository(&matching, "github", "org/tool")
            .unwrap()
            .expect("matching origin must resolve the host default");
        assert_eq!(resolved.name, "gh-def");
    }

    #[test]
    fn resolve_repository_membership_and_origin_rules() {
        let temporary =
            std::env::temp_dir().join(format!("knit-resolve-repo-{}", std::process::id()));
        let workspace = temporary.join("workspace");
        let outside = temporary.join("outside");
        fs::create_dir_all(workspace.join(".knit/projects")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            workspace.join(".knit/config.json"),
            r#"{"schemaVersion":"0.1","activeProject":"proj"}"#,
        )
        .unwrap();
        fs::write(
            workspace.join(".knit/projects/proj.project.json"),
            serde_json::json!({
                "schemaVersion": "1", "kind": "KnitProject", "id": "proj",
                "createdAt": "", "updatedAt": "",
                "repos": [
                    {"id": "gh", "path": "gh", "remote": "https://github.com/org/tool.git", "baseBranch": "main"},
                    {"id": "bb", "path": "bb", "remote": "https://bitbucket.org/team/tool.git", "baseBranch": "main"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "auth::tests::resolve_repository_child",
                "--nocapture",
            ])
            .current_dir(&workspace)
            .env("KNIT_RESOLVE_REPO_ROOT", &workspace)
            .env("KNIT_RESOLVE_REPO_OUTSIDE", &outside)
            .env("KNIT_HOME", temporary.join("home"))
            .env_remove("KNIT_BUNDLE")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn git_fallback_entries_validate_and_serialize() {
        let spec = |provider: &str, host: &str| CredentialSpec {
            provider: provider.into(),
            host: host.into(),
            username: None,
            token_type: None,
            token_env: None,
        };
        let mut store = AuthStore::default();
        store
            .credentials
            .insert("bb".into(), spec("bitbucket", "bitbucket.org"));
        store.credentials.insert(
            "bb-self".into(),
            spec("bitbucket", "bitbucket.example.test"),
        );
        store
            .credentials
            .insert("gh".into(), spec("github", "github.com"));
        let entry = |credential: &str, transport: GitFallbackTransport| GitFallback {
            credential: credential.into(),
            transport,
        };
        // Servable entries: ambient wherever Bitbucket is the host default,
        // SSH only on bitbucket.org.
        store.git_fallbacks.insert(
            "bitbucket.org/team/app".into(),
            entry("bb", GitFallbackTransport::Ssh),
        );
        store.git_fallbacks.insert(
            "bitbucket.example.test/team/amb".into(),
            entry("bb-self", GitFallbackTransport::Ambient),
        );
        // Unservable entries are pruned at validation: a missing
        // credential, a foreign provider, a host that does not match the
        // entry's key, and SSH off bitbucket.org.
        store.git_fallbacks.insert(
            "bitbucket.org/team/gone".into(),
            entry("ghost", GitFallbackTransport::Ambient),
        );
        store.git_fallbacks.insert(
            "github.com/org/repo".into(),
            entry("gh", GitFallbackTransport::Ambient),
        );
        store.git_fallbacks.insert(
            "bitbucket.org/team/wrong".into(),
            entry("gh", GitFallbackTransport::Ambient),
        );
        store.git_fallbacks.insert(
            "bitbucket.example.test/team/ssh".into(),
            entry("bb-self", GitFallbackTransport::Ssh),
        );
        validate_store(&mut store).unwrap();
        upgrade(&mut store);
        assert_eq!(
            store.git_fallbacks.keys().collect::<Vec<_>>(),
            vec!["bitbucket.example.test/team/amb", "bitbucket.org/team/app"]
        );
        // Serialization shape: camelCase map name, lowercase transports,
        // absent when empty, and a faithful round trip.
        let json = serde_json::to_value(&store).unwrap();
        assert_eq!(
            json["gitFallbacks"]["bitbucket.org/team/app"],
            serde_json::json!({"credential": "bb", "transport": "ssh"})
        );
        let back: AuthStore = serde_json::from_value(json).unwrap();
        assert_eq!(back.git_fallbacks, store.git_fallbacks);
        assert!(serde_json::to_value(AuthStore::default())
            .unwrap()
            .get("gitFallbacks")
            .is_none());
        // Entries are metadata only: default resolution is untouched.
        assert_eq!(
            store.default_for_host("bitbucket.org").as_deref(),
            Some("bb")
        );
        assert_eq!(
            default_binding(&store, "bitbucket.org").unwrap(),
            Some("bb")
        );
        assert_eq!(default_binding(&store, "github.com").unwrap(), Some("gh"));
    }

    #[test]
    fn git_fallback_with_context_honors_explicit_installer_context() {
        // The installer's shape: an explicit (workspace, project) context
        // resolved from a process cwd that is not itself a workspace. A
        // same-name explicit override inside that context voids the
        // preference; without the override the entry serves — no cwd
        // workspace is consulted at all.
        let temporary = std::env::temp_dir().join(format!("knit-bb-fb-ctx-{}", std::process::id()));
        let root = temporary.join("installer-workspace");
        fs::create_dir_all(root.join(".knit/projects")).unwrap();
        fs::write(
            root.join(".knit/projects/inst.project.json"),
            serde_json::json!({
                "schemaVersion": "1", "kind": "KnitProject", "id": "inst",
                "createdAt": "", "updatedAt": "",
                "repos": [{"id": "svc", "path": "svc",
                           "remote": "https://bitbucket.org/team/svc.git", "baseBranch": "main"}]
            })
            .to_string(),
        )
        .unwrap();
        let project: KnitProject = serde_json::from_slice(
            &fs::read(root.join(".knit/projects/inst.project.json")).unwrap(),
        )
        .unwrap();

        let mut registry = AuthStore::default();
        registry.credentials.insert(
            "bb".into(),
            CredentialSpec {
                provider: "bitbucket".into(),
                host: "bitbucket.org".into(),
                username: None,
                token_type: None,
                token_env: None,
            },
        );
        registry
            .defaults
            .insert("bitbucket.org".into(), "bb".into());
        let target = remote_target("https://bitbucket.org/team/svc.git").unwrap();
        registry.git_fallbacks.insert(
            fallback_key(&target),
            GitFallback {
                credential: "bb".into(),
                transport: GitFallbackTransport::Ambient,
            },
        );
        let context = Some((root.as_path(), &project));
        assert_eq!(
            git_fallback_with_context(&registry, context, &target).unwrap(),
            Some(GitFallback {
                credential: "bb".into(),
                transport: GitFallbackTransport::Ambient,
            })
        );
        // An explicit assignment in the passed context — even one naming
        // the very same default — voids the preference.
        let key = project_key(&root, "inst").unwrap();
        registry
            .projects
            .insert(key, BTreeMap::from([("svc".to_string(), "bb".to_string())]));
        assert_eq!(
            git_fallback_with_context(&registry, context, &target).unwrap(),
            None,
            "a same-name explicit override in the explicit context must void the entry"
        );
        fs::remove_dir_all(temporary).unwrap();
    }

    /// Child body for the Bitbucket fallback selection rules; runs with an
    /// isolated KNIT_HOME and a cwd inside the outer workspace.
    #[test]
    fn bitbucket_fallback_selection_child() {
        let (Some(outer), Some(clone_root)) = (
            std::env::var("KNIT_FALLBACK_ROOT").ok().map(PathBuf::from),
            std::env::var("KNIT_FALLBACK_CLONE").ok().map(PathBuf::from),
        ) else {
            return;
        };
        let spec = |provider: &str, host: &str| CredentialSpec {
            provider: provider.into(),
            host: host.into(),
            username: None,
            token_type: None,
            token_env: None,
        };
        let mut store = AuthStore::default();
        store
            .credentials
            .insert("bb-def".into(), spec("bitbucket", "bitbucket.org"));
        store
            .credentials
            .insert("bb-two".into(), spec("bitbucket", "bitbucket.org"));
        store
            .credentials
            .insert("gh-def".into(), spec("github", "github.com"));
        store.credentials.insert(
            "bb-self".into(),
            spec("bitbucket", "bitbucket.example.test"),
        );
        save_credential(&store, "bb-def", Some("synthetic-bb")).unwrap();
        let mut store = load().unwrap();
        store
            .defaults
            .insert("bitbucket.org".into(), "bb-def".into());
        store.defaults.insert("github.com".into(), "gh-def".into());
        store
            .defaults
            .insert("bitbucket.example.test".into(), "bb-self".into());
        save(&store).unwrap();

        let o = "https://bitbucket.org/team/o.git";
        // The exact host default qualifies when its provider is Bitbucket.
        assert_eq!(
            bitbucket_host_default(&outer, o).unwrap().as_deref(),
            Some("bb-def")
        );
        // Foreign provider (a GitHub default) and a foreign host (no
        // default at all) never qualify.
        assert_eq!(
            bitbucket_host_default(&outer, "https://github.com/org/web.git").unwrap(),
            None
        );
        assert_eq!(
            bitbucket_host_default(&outer, "https://gitlab.com/team/x.git").unwrap(),
            None
        );
        // A custom-host Bitbucket default qualifies for ambient fallbacks
        // only; SSH is a bitbucket.org-only affordance.
        let custom = "https://bitbucket.example.test/team/x.git";
        assert_eq!(
            bitbucket_host_default(&outer, custom).unwrap().as_deref(),
            Some("bb-self")
        );
        assert!(record_git_fallback(&outer, custom, "bb-self", GitFallbackTransport::Ssh).is_err());
        record_git_fallback(&outer, custom, "bb-self", GitFallbackTransport::Ambient).unwrap();
        assert_eq!(
            git_fallback(&outer, custom).unwrap(),
            Some(GitFallback {
                credential: "bb-self".into(),
                transport: GitFallbackTransport::Ambient,
            })
        );
        // Recording rejects a name that is not the selected default.
        assert!(record_git_fallback(&outer, o, "bb-two", GitFallbackTransport::Ambient).is_err());

        // Fallback entries are invisible to ordinary credential resolution:
        // the API resolve path never consults the preferences.
        assert_eq!(
            resolve(&outer, Some(o))
                .unwrap()
                .map(|credential| credential.name),
            Some("bb-def".to_string())
        );
        record_git_fallback(&outer, o, "bb-def", GitFallbackTransport::Ambient).unwrap();
        assert_eq!(
            resolve(&outer, Some(o))
                .unwrap()
                .map(|credential| credential.name),
            Some("bb-def".to_string())
        );
        assert_eq!(
            git_fallback(&outer, o).unwrap().unwrap().transport,
            GitFallbackTransport::Ambient
        );
        record_git_fallback(
            &outer,
            "https://bitbucket.org/team/ssh.git",
            "bb-def",
            GitFallbackTransport::Ssh,
        )
        .unwrap();
        assert_eq!(
            git_fallback(&outer, "https://bitbucket.org/team/ssh.git")
                .unwrap()
                .unwrap()
                .transport,
            GitFallbackTransport::Ssh
        );

        // A changed host default shadows the stored entry.
        let mut store = load().unwrap();
        store
            .defaults
            .insert("bitbucket.org".into(), "bb-two".into());
        save(&store).unwrap();
        assert_eq!(git_fallback(&outer, o).unwrap(), None);
        let mut store = load().unwrap();
        store
            .defaults
            .insert("bitbucket.org".into(), "bb-def".into());
        save(&store).unwrap();
        assert!(git_fallback(&outer, o).unwrap().is_some());

        // An explicit per-repository assignment blocks eligibility and
        // reads — even when it names the very same default.
        let key = project_key(&outer, "outerproj").unwrap();
        let bind = |repo: &str, name: Option<&str>| {
            let mut store = load().unwrap();
            match name {
                Some(name) => {
                    store
                        .projects
                        .entry(key.clone())
                        .or_default()
                        .insert(repo.to_string(), name.to_string());
                }
                None => {
                    if let Some(bindings) = store.projects.get_mut(&key) {
                        bindings.remove(repo);
                    }
                }
            }
            save(&store).unwrap();
        };
        bind("o-bb", Some("bb-def"));
        assert_eq!(
            bitbucket_host_default(&outer, o).unwrap(),
            None,
            "a same-name explicit override must block the fallback"
        );
        assert_eq!(git_fallback(&outer, o).unwrap(), None);
        bind("o-bb", None);
        assert_eq!(
            bitbucket_host_default(&outer, o).unwrap().as_deref(),
            Some("bb-def")
        );

        // Clone context: while a clone root is active, an outer binding for
        // the shared remote is ignored — the clone's own project decides.
        let shared = "https://bitbucket.org/team/shared.git";
        bind("shared", Some("bb-def"));
        assert_eq!(bitbucket_host_default(&outer, shared).unwrap(), None);
        let cloning = CredentialContext {
            project: None,
            clone_root: Some(clone_root),
        };
        assert_eq!(
            bitbucket_host_default_in(&cloning, &outer, shared)
                .unwrap()
                .as_deref(),
            Some("bb-def"),
            "the clone root context must win over the outer binding"
        );
        assert_eq!(bitbucket_host_default(&outer, shared).unwrap(), None);

        // Clearing removes exactly the canonical entry.
        clear_git_fallback(&outer, o).unwrap();
        assert_eq!(git_fallback(&outer, o).unwrap(), None);
        assert!(git_fallback(&outer, "https://bitbucket.org/team/ssh.git")
            .unwrap()
            .is_some());
    }

    #[test]
    fn bitbucket_fallback_selection_and_clone_context() {
        let temporary =
            std::env::temp_dir().join(format!("knit-bb-fallback-{}", std::process::id()));
        let outer = temporary.join("outer");
        let clone_root = temporary.join("clonetarget");
        for (root, project_id, repos) in [
            (
                &outer,
                "outerproj",
                vec![
                    ("o-bb", "https://bitbucket.org/team/o.git"),
                    ("shared", "https://bitbucket.org/team/shared.git"),
                ],
            ),
            (
                &clone_root,
                "cloneproj",
                vec![
                    ("c-bb", "https://bitbucket.org/team/c.git"),
                    ("s-c", "https://bitbucket.org/team/shared.git"),
                ],
            ),
        ] {
            fs::create_dir_all(root.join(".knit/projects")).unwrap();
            fs::write(
                root.join(".knit/config.json"),
                format!(r#"{{"schemaVersion":"0.1","activeProject":"{project_id}"}}"#),
            )
            .unwrap();
            let repos_json: Vec<_> = repos
                .iter()
                .map(|(id, remote)| {
                    serde_json::json!({
                        "id": id, "path": id, "remote": remote, "baseBranch": "main"
                    })
                })
                .collect();
            fs::write(
                root.join(format!(".knit/projects/{project_id}.project.json")),
                serde_json::json!({
                    "schemaVersion": "1", "kind": "KnitProject", "id": project_id,
                    "createdAt": "", "updatedAt": "", "repos": repos_json
                })
                .to_string(),
            )
            .unwrap();
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "auth::tests::bitbucket_fallback_selection_child",
                "--nocapture",
            ])
            .current_dir(&outer)
            .env("KNIT_FALLBACK_ROOT", &outer)
            .env("KNIT_FALLBACK_CLONE", &clone_root)
            .env("KNIT_HOME", temporary.join("home"))
            .env_remove("KNIT_BUNDLE")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        fs::remove_dir_all(temporary).unwrap();
    }
}
