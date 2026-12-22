//! Remote configuration commands (add/list/show/remove/token) and pushing the
//! local project and bundle artifact to a sync remote, including the implicit
//! sync-on-push.

use super::apply::{
    already_pushed, apply_remote_artifact, apply_remote_artifact_held, pushed_artifact,
    pushed_content_hash, record_sync_target_for_active, record_sync_target_locked, ApplyPolicy,
    SyncReceipt,
};
use super::client::{
    configured_sync_remote_names, decode_response, effective_workspace_config,
    fetch_bundle_artifact, fetch_project_export, load_project_if_present, normalize_base_url,
    remote_token_env_name, resolve_project_id, resolve_remote, resolve_sync_remote_names,
    resolve_token, token_from_env, workspace_config, SyncClient,
};
use super::{RemoteArtifact, RemoteBundle, RemoteProject};
use crate::commands::bundle::{bundle_state, BundleStatus};
use crate::commands::push::{OriginHeads, PushForce};
use crate::ids::slugify;
use crate::model::{ChangeGroup, KnitConfig, KnitProject, KnitRemote, ProjectRepoEntry};
use crate::output as out;
use crate::store::{
    find_knit_root, load_active_bundle_for_update, load_config, load_effective_config,
    load_global_config, save_config, save_global_config, ActiveBundle,
};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, IsTerminal};
use std::path::Path;

pub fn add_remote(
    name: &str,
    url: &str,
    token: Option<&str>,
    token_stdin: bool,
    global: bool,
) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let workspace_root = find_knit_root(&cwd);
    // A remote configured outside a workspace must be user-level so it can
    // bootstrap `knit clone`. Inside a workspace, preserve workspace scope
    // unless the user explicitly asks for `--global`.
    let use_global = global || workspace_root.is_none();
    if token_stdin && !use_global {
        bail!("--token-stdin requires --global so a user credential is never stored in workspace config");
    }
    let (root, mut config) = if use_global {
        (None, load_global_config()?)
    } else {
        let root = workspace_root.expect("workspace presence checked above");
        let config = load_config(&root)?;
        (Some(root), config)
    };
    let remote_name = slugify(name);
    // Resolve the target config before asking for the secret, so a broken or
    // wrong-scoped setup never collects a token it cannot save.
    let stdin_token = token_stdin
        .then(|| read_token_input(&token_prompt(&remote_name)))
        .transpose()?;
    let token = token.or(stdin_token.as_deref());
    config.remotes.insert(
        remote_name.clone(),
        KnitRemote {
            url: normalize_base_url(url),
            token: token.map(ToString::to_string),
        },
    );
    let global_config_path = if root.is_none() {
        Some(crate::store::global_config_path()?)
    } else {
        None
    };
    if let Some(root) = root {
        save_config(&root, &config)?;
    } else {
        save_global_config(&config)?;
    }
    let scope = if use_global { "global " } else { "" };
    println!(
        "{} {}{}",
        out::movement("configured"),
        scope,
        out::repo(&remote_name)
    );
    if let (true, Some(path)) = (use_global, global_config_path.as_deref()) {
        if token.is_some() {
            print_token_saved_guidance(&remote_name, path);
        }
    } else if token.is_some() {
        warn_workspace_scoped_token(&remote_name);
    }
    Ok(())
}

/// The hidden-prompt text for terminal token entry. Says explicitly that
/// Enter submits, so nobody waits on Ctrl-D (which a terminal read-to-EOF
/// would otherwise require).
fn token_prompt(remote_name: &str) -> String {
    format!("Token for remote `{remote_name}` (input hidden, press Enter to submit): ")
}

/// Read a remote token from stdin through the shared token reader: at a
/// terminal a hidden prompt that completes as soon as Enter is pressed — no
/// Ctrl-D; piped or redirected stdin the bounded read-to-EOF contract used
/// by secret managers (`printf '%s\n' "$TOKEN" | knit remote add …`).
fn read_token_input(prompt: &str) -> Result<String> {
    crate::token_entry::read_token(prompt, "remote token")
}

/// Where a just-saved token lives and how to check or replace it. Saving the
/// token never validates it against the remote, so say so and point at
/// `remote auth-status`; never print the token itself. When an environment
/// override is active it wins over the stored token, so name it (no value).
fn print_token_saved_guidance(remote_name: &str, config_path: &Path) {
    println!(
        "{} {}",
        out::heading("Token saved to:"),
        config_path.display()
    );
    println!("{}", out::muted("Authentication has not been checked."));
    println!(
        "{} knit remote auth-status {remote_name}",
        out::heading("Verify:")
    );
    println!(
        "{} knit remote token {remote_name} --global",
        out::heading("Replace:")
    );
    if token_from_env(remote_name).is_some() {
        let specific = remote_token_env_name(remote_name);
        let active = if std::env::var(&specific)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .is_some()
        {
            specific
        } else {
            "KNIT_REMOTE_TOKEN".to_string()
        };
        println!(
            "{}",
            out::muted(format!(
                "{active} overrides the stored token from the environment."
            ))
        );
    }
}

/// Workspace config can end up shared (committed, templated, copied between
/// collaborators); tokens belong in per-user storage instead.
fn warn_workspace_scoped_token(remote_name: &str) {
    println!(
        "{} token stored in workspace .knit/config.json. Prefer `--global` or the {} environment variable so credentials never live in files a collaborator might receive.",
        out::warn("warning:"),
        remote_token_env_name(remote_name)
    );
}

pub fn list_remotes(global: bool) -> Result<()> {
    let (config, sources) = remote_listing(global)?;
    if config.remotes.is_empty() {
        println!("{}", out::muted("No remotes configured."));
        return Ok(());
    }

    let sync_remotes = configured_sync_remote_names(&config);
    for (name, remote) in config.remotes {
        let source = sources
            .get(&name)
            .map(String::as_str)
            .unwrap_or("workspace");
        let token_label = if token_from_env(&name).is_some() {
            "token from env"
        } else if remote.token.is_some() {
            "stored token"
        } else {
            "no token"
        };
        let sync_label = if sync_remotes.contains(&name) {
            "sync"
        } else {
            "not sync"
        };
        println!(
            "{} {} {} {} {}",
            out::repo(name),
            remote.url,
            out::muted(source),
            out::muted(token_label),
            out::muted(sync_label)
        );
    }
    Ok(())
}

pub fn show_remote(name: &str, global: bool) -> Result<()> {
    let (config, sources) = remote_listing(global)?;
    let remote_name = slugify(name);
    let remote = config
        .remotes
        .get(&remote_name)
        .with_context(|| format!("No remote named `{remote_name}`."))?;
    let sync_remotes = configured_sync_remote_names(&config);
    println!("{} {}", out::heading("Remote:"), out::repo(&remote_name));
    println!("{} {}", out::heading("URL:"), remote.url);
    println!(
        "{} {}",
        out::heading("Scope:"),
        sources
            .get(&remote_name)
            .map(String::as_str)
            .unwrap_or("workspace")
    );
    println!(
        "{} {}",
        out::heading("Sync:"),
        if sync_remotes.contains(&remote_name) {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "{} {}",
        out::heading("Token:"),
        if token_from_env(&remote_name).is_some() {
            "from environment"
        } else if remote.token.is_some() {
            "stored"
        } else {
            "not configured"
        }
    );
    Ok(())
}

/// Install this remote's exact-host Git credential helpers into the global
/// Git config and drop stale knit-shaped entries. The one owner of helper
/// state: environment runtimes call this instead of writing Git config
/// themselves.
pub fn sync_remote_helpers_command(name: &str) -> Result<()> {
    // Same boundary as the credential helper itself: only the private
    // user-level config may name the remote that brokers forge credentials.
    let config = load_global_config()?;
    let remote_name = slugify(name);
    let remote = resolve_remote(&config, &remote_name)?;
    let token = resolve_token(&remote_name, remote)?;
    let hosts = super::helpers::sync_remote_helpers(&remote_name, remote, &token)?;
    if hosts.is_empty() {
        println!(
            "{} {}",
            out::heading("Credential helpers:"),
            out::muted("no connected forge hosts; stale entries removed")
        );
    } else {
        println!(
            "{} {}",
            out::heading("Credential helpers:"),
            hosts.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    Ok(())
}

pub fn remove_remote(name: &str, global: bool, revoke: bool) -> Result<()> {
    let (root, mut config) = if global {
        (None, load_global_config()?)
    } else {
        let (root, config) = workspace_config()?;
        (Some(root), config)
    };
    let remote_name = slugify(name);
    let revoke_error = if revoke {
        config
            .remotes
            .get(&remote_name)
            .map(|remote| revoke_remote_token(&remote_name, remote))
            .transpose()
            .err()
    } else {
        None
    };
    if config.remotes.remove(&remote_name).is_none() {
        bail!("No remote named `{remote_name}`.");
    }
    config
        .sync_remotes
        .retain(|entry| slugify(entry) != remote_name);
    let removed_sync_remote = config
        .sync_remote
        .as_deref()
        .map(slugify)
        .unwrap_or_default()
        == remote_name;
    if removed_sync_remote {
        config.sync_remote = config.sync_remotes.first().cloned();
    }
    if let Some(root) = root {
        save_config(&root, &config)?;
    } else {
        save_global_config(&config)?;
    }
    // A removed global remote must not leave Git invoking a helper that can
    // no longer resolve it.
    if global {
        if let Err(error) = super::helpers::remove_remote_helpers(Some(&remote_name)) {
            println!(
                "{} {error:#}",
                out::warn("could not remove its git credential helper entries:")
            );
        }
    }
    let scope = if global { "global " } else { "" };
    println!(
        "{} {}{}",
        out::movement("removed"),
        scope,
        out::repo(remote_name)
    );
    if let Some(error) = revoke_error {
        bail!("remote removed locally, but its token could not be revoked: {error:#}");
    }
    Ok(())
}

fn revoke_remote_token(name: &str, remote: &KnitRemote) -> Result<()> {
    let client = &SyncClient::new(name, remote, Some(resolve_token(name, remote)?));
    let status: Value = client.request_json("GET", "/me/access-token", None)?;
    let token_id = status
        .get("id")
        .and_then(Value::as_str)
        .context("remote token introspection returned no token id")?;
    let response = client.request("DELETE", &format!("/tokens/{token_id}"), None)?;
    if !(200..300).contains(&response.status) {
        bail!(
            "Sync remote returned HTTP {}: {}",
            response.status,
            response.body.trim()
        );
    }
    Ok(())
}

pub fn set_remote_token(
    name: &str,
    token: Option<&str>,
    clear: bool,
    token_stdin: bool,
    global: bool,
) -> Result<()> {
    if token_stdin && !global {
        bail!("--token-stdin requires --global so a user credential is never stored in workspace config");
    }
    let (root, mut config) = if global {
        (None, load_global_config()?)
    } else {
        let (root, config) = workspace_config()?;
        (Some(root), config)
    };
    let remote_name = slugify(name);
    // Resolve the remote before collecting a secret, so a typo never prompts.
    let remote = config
        .remotes
        .get_mut(&remote_name)
        .with_context(|| format!("No remote named `{remote_name}`."))?;

    if clear {
        remote.token = None;
    } else {
        // An explicit token value keeps its historical meaning (including
        // workspace scope, with its warning). Everything hidden — prompt or
        // stdin — is a per-user secret and requires `--global`.
        let token = match (token, token_stdin) {
            (Some(token), _) => token.to_string(),
            (None, true) => read_token_input(&token_prompt(&remote_name))?,
            (None, false) => {
                if !io::stdin().is_terminal() || !global {
                    bail!(
                        "no token provided. Pass a token value, use `--clear`, or pipe one with `--token-stdin --global` (EOF ends input). At a terminal, `knit remote token {remote_name} --global` prompts for it with input hidden."
                    );
                }
                read_token_input(&token_prompt(&remote_name))?
            }
        };
        remote.token = Some(token);
    }

    let global_config_path = if root.is_none() {
        Some(crate::store::global_config_path()?)
    } else {
        None
    };
    if let Some(root) = root {
        save_config(&root, &config)?;
    } else {
        save_global_config(&config)?;
    }

    // Report success only after the save actually succeeded, so a write
    // failure never claims a token was stored or cleared.
    if clear {
        println!("{} {}", out::movement("cleared"), out::repo(&remote_name));
    } else {
        println!("{} {}", out::movement("stored"), out::repo(&remote_name));
        if !global {
            warn_workspace_scoped_token(&remote_name);
        }
        if let Some(path) = global_config_path {
            print_token_saved_guidance(&remote_name, &path);
        }
    }
    Ok(())
}

pub fn push_project_to_remote(
    name: Option<&str>,
    remote_name: Option<&str>,
    prune: bool,
) -> Result<()> {
    let (root, config) = effective_workspace_config()?;
    let project_id = resolve_project_id(&root, &config, name)?;
    if prune {
        if let Some(scope_view) = config.scope_view.as_deref() {
            bail!(
                "This workspace is scoped to view `{scope_view}`, so its project lists only the repos cloned here; `--prune` would delete the other repos' records on the remote. Run `knit project push --prune` from a whole-project clone."
            );
        }
    }
    let remote_names = match remote_name {
        Some(remote_name) => vec![slugify(remote_name)],
        None => configured_sync_remote_names(&config),
    };
    if remote_names.is_empty() {
        bail!("No sync remote configured. Run `knit remote add <name> <url>` first.");
    }
    let project = load_project_if_present(&root, &project_id)?;
    let multiple = remote_names.len() > 1;
    let mut failures = Vec::new();
    for remote_name in &remote_names {
        if multiple {
            println!("{} {}", out::heading("Remote:"), out::repo(remote_name));
        }
        if let Err(error) = push_project_to_one_remote(
            &config,
            remote_name,
            &root,
            &project_id,
            project.as_ref(),
            prune,
        ) {
            println!(
                "{} {error:#}",
                out::warn(format!("push failed ({remote_name}):"))
            );
            failures.push(remote_name.clone());
        }
    }
    if failures.len() == remote_names.len() {
        bail!(
            "project push failed for every remote: {}",
            failures.join(", ")
        );
    }
    Ok(())
}

fn push_project_to_one_remote(
    config: &KnitConfig,
    remote_name: &str,
    root: &Path,
    project_id: &str,
    project: Option<&KnitProject>,
    prune: bool,
) -> Result<()> {
    let client = &SyncClient::resolve(config, remote_name)?;
    let pushed = upsert_project(root, client, project_id, project)?;
    let repo_count = match project {
        Some(project) => push_repositories(client, &pushed.slug, &project.repos)?,
        None => 0,
    };

    println!(
        "{} {} {} {}",
        out::movement("pushed"),
        out::repo(&pushed.slug),
        out::muted(&pushed.id),
        out::muted(format!("{repo_count} repo(s)"))
    );

    // After the upsert, drop remote repo records the local shape no longer has.
    if prune {
        let keep_ids: Vec<String> = project
            .map(|project| project.repos.iter().map(|repo| repo.id.clone()).collect())
            .unwrap_or_default();
        prune_remote_repositories(client, &pushed.slug, &keep_ids)?;
    }

    // Best-effort: also upload the user's saved views for this project. A server
    // without the views endpoint must not fail the project push.
    if let Err(error) = upload_views(client, root, &pushed.slug) {
        println!("{} {error:#}", out::warn("views not synced:"));
    }
    Ok(())
}

/// The `PUT /projects/:id/view` body for a local views artifact. The upload
/// is the user's personal document only: shared admin-managed templates are
/// cached beside it in the artifact but must never ride along — the server
/// owns them, and re-uploading them would clobber admin edits.
pub(super) fn views_upload_payload(views: &crate::model::KnitProjectViews) -> Value {
    json!({
        "defaultView": views.default_view,
        "views": views.views,
    })
}

/// Upload the local saved views for a project to the remote, if any exist.
pub(super) fn upload_views(client: &SyncClient, root: &Path, project_slug: &str) -> Result<()> {
    let views = crate::store::load_views(root, project_slug)?;
    if views.views.is_empty() && views.default_view.is_none() {
        return Ok(());
    }
    let payload = views_upload_payload(&views);
    client.request_json::<Value>(
        "PUT",
        &format!("/projects/{project_slug}/view"),
        Some(&payload),
    )?;
    Ok(())
}

/// Push the current user's saved views for a project to the sync remote.
pub fn push_views_to_remote(name: Option<&str>, remote_name: &str) -> Result<()> {
    let (root, config) = effective_workspace_config()?;
    let project_id = resolve_project_id(&root, &config, name)?;
    let client = &SyncClient::resolve(&config, remote_name)?;
    let views = crate::store::load_views(&root, &project_id)?;
    let payload = views_upload_payload(&views);
    client.request_json::<Value>(
        "PUT",
        &format!("/projects/{project_id}/view"),
        Some(&payload),
    )?;
    println!(
        "{} {} {}",
        out::movement("pushed views"),
        out::repo(&project_id),
        out::muted(format!("{} view(s)", views.views.len()))
    );
    Ok(())
}

/// Push the project architecture artifact (repo-level rollup produced by
/// `urdir kg architecture`) to a sync remote. Reads the conventional
/// `.urdir/kg/<slug>/architecture.json`; a missing file is a soft skip with a
/// hint, not an error, so `knit sync push` (everything) stays safe.
pub fn push_architecture_to_remote(name: Option<&str>, remote_name: &str) -> Result<()> {
    let (root, config) = effective_workspace_config()?;
    let project_id = resolve_project_id(&root, &config, name)?;
    let path = root
        .join(".urdir")
        .join("kg")
        .join(&project_id)
        .join("architecture.json");
    let raw = match read_graph_artifact(
        &path,
        "architecture",
        "urdir kg architecture --project <slug>",
    )? {
        Some(v) => v,
        None => return Ok(()),
    };
    let client = &SyncClient::resolve(&config, remote_name)?;
    client.request_json::<Value>(
        "PUT",
        &format!("/projects/{project_id}/architecture"),
        Some(&raw),
    )?;
    let repos = raw
        .get("repos")
        .and_then(|v| v.as_array())
        .map(Vec::len)
        .unwrap_or(0);
    let edges = raw
        .get("edges")
        .and_then(|v| v.as_array())
        .map(Vec::len)
        .unwrap_or(0);
    println!(
        "{} {} {}",
        out::movement("pushed architecture"),
        out::repo(&project_id),
        out::muted(format!("{repos} repo(s), {edges} edge(s)"))
    );
    Ok(())
}

/// Push the knowledge-graph viz slice (produced by `urdir kg viz`) to a
/// sync remote. Reads `.urdir/kg/<slug>/viz.json`; missing file is a soft
/// skip with a hint.
pub fn push_kg_graph_to_remote(name: Option<&str>, remote_name: &str) -> Result<()> {
    let (root, config) = effective_workspace_config()?;
    let project_id = resolve_project_id(&root, &config, name)?;
    let path = root
        .join(".urdir")
        .join("kg")
        .join(&project_id)
        .join("viz.json");
    let raw = match read_graph_artifact(&path, "knowledge graph", "urdir kg viz --project <slug>")?
    {
        Some(v) => v,
        None => return Ok(()),
    };
    let client = &SyncClient::resolve(&config, remote_name)?;
    client.request_json::<Value>(
        "PUT",
        &format!("/projects/{project_id}/kg-graph"),
        Some(&raw),
    )?;
    let nodes = raw.get("nodeCount").and_then(|v| v.as_u64()).unwrap_or(0);
    let edges = raw.get("edgeCount").and_then(|v| v.as_u64()).unwrap_or(0);
    let truncated = raw
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    println!(
        "{} {} {}",
        out::movement("pushed kg graph"),
        out::repo(&project_id),
        out::muted(format!(
            "{nodes} node(s), {edges} edge(s){}",
            if truncated { " (truncated)" } else { "" }
        ))
    );
    Ok(())
}

/// Load a graph artifact JSON, with a soft-skip note when it is absent (so a
/// bare `knit sync push` does not hard-fail on workspaces that have not run the
/// producing urdir command). Returns `Ok(None)` after printing a hint.
fn read_graph_artifact(path: &Path, label: &str, hint: &str) -> Result<Option<Value>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).with_context(|| {
            format!("failed to parse {label} artifact at {}", path.display())
        })?)),
        Err(_) => {
            println!(
                "{}",
                out::muted(format!(
                    "no {label} artifact at {}; skipped (run `{hint}` to produce one)",
                    path.display()
                ))
            );
            Ok(None)
        }
    }
}

pub fn push_bundle_to_remote(
    remote_name: &str,
    project: Option<&str>,
    force: PushForce,
) -> Result<()> {
    let mut active = load_active_bundle_for_update()?;
    push_active_bundle_to_remote(remote_name, project, &mut active, force)
}

pub(crate) fn push_active_bundle_to_remote(
    remote_name: &str,
    project: Option<&str>,
    active: &mut ActiveBundle,
    force: PushForce,
) -> Result<()> {
    push_active_bundle_to_remote_impl(remote_name, project, active, force, true, true, &[])
}

/// Handoff moves one bundle; it must not reshape an existing hosted project.
pub(crate) fn push_handoff_bundle_to_remote(
    remote_name: &str,
    active: &mut ActiveBundle,
) -> Result<()> {
    push_active_bundle_to_remote_impl(remote_name, None, active, PushForce::No, false, true, &[])
}

fn push_active_bundle_to_remote_impl(
    remote_name: &str,
    project: Option<&str>,
    active: &mut ActiveBundle,
    force: PushForce,
    publish_project_shape: bool,
    history: bool,
    pushed: &[String],
) -> Result<()> {
    // An open bundle's artifact must never reach a sync remote unless its
    // feature branches are on git origin: pushing a bundle means branches +
    // artifact, always. Terminal-state bundles are pushed artifact-only.
    let branch_lines = crate::commands::push::ensure_open_bundle_branches_on_origin(
        &active.root,
        &active.bundle,
        None,
        pushed,
    )
    .context("feature branches not pushed; artifact not synced")?;
    for line in &branch_lines {
        crate::human!("{line}");
    }

    let config = load_effective_config(&active.root)?;
    let project_id = project
        .map(slugify)
        .or_else(|| active.bundle.project_id.clone())
        .or_else(|| config.active_project.clone())
        .context("No project selected. Pass --project or run `knit init <name>`.")?;
    // Say that the sync has started: the branch pushes above finish in
    // seconds, and a silent minute after them read as a hang.
    crate::human!(
        "{}",
        out::muted(format!("syncing {} to {remote_name}…", active.bundle.id))
    );
    let client = &SyncClient::resolve(&config, remote_name)?;
    let local_project = load_project_if_present(&active.root, &project_id)?;
    let (pushed_project, shape_push) = if publish_project_shape {
        upsert_or_fetch_project(&active.root, client, &project_id, local_project.as_ref())?
    } else {
        let response = client.request("GET", &format!("/projects/{project_id}"), None)?;
        if response.status == 404 {
            upsert_or_fetch_project(&active.root, client, &project_id, local_project.as_ref())?
        } else {
            (decode_response(response)?, ProjectShapePush::ReadOnly)
        }
    };
    if let (Some(project), ProjectShapePush::Pushed) = (local_project.as_ref(), &shape_push) {
        push_repositories(client, &pushed_project.slug, &project.repos)?;
    }

    let pushed_bundle = upsert_bundle(client, &pushed_project.slug, &active.bundle)?;
    let mut receipt = SyncReceipt {
        remote_name,
        remote_bundle_id: &pushed_bundle.id,
        api_url: &client.url,
        web_url: pushed_bundle.web_url.as_deref(),
        artifact_hash: None,
        content_hash: None,
    };
    record_sync_target_for_active(active, &receipt)?;
    let held = active.holds_lock();
    let artifact = match push_artifact_taking_host_entries(
        client,
        &active.root,
        &project_id,
        &receipt,
        &mut active.bundle,
        force,
        held,
    )? {
        ArtifactPushOutcome::Pushed(artifact) => artifact,
        ArtifactPushOutcome::RemoteAhead(gap) => {
            bail!("{}", rejected_artifact_message(&active.bundle, gap))
        }
        ArtifactPushOutcome::LeaseMismatch { current } => {
            bail!(
                "{}",
                lease_mismatch_message(&active.bundle.id, current.as_deref())
            )
        }
    };
    let content_hash = pushed_content_hash(&active.bundle)?;
    receipt.artifact_hash = Some(&artifact.artifact_hash);
    receipt.content_hash = Some(&content_hash);
    record_sync_target_for_active(active, &receipt)?;
    // The artifact is already on the remote. A refused landing plan must not
    // report the whole sync as skipped or stop history from following it.
    let plans_result = super::landing::push_plans_scoped_at(
        &active.root,
        &config,
        Some(&project_id),
        remote_name,
        false,
        Some(&active.bundle.id),
    );
    let history_result = if history {
        super::history::push_history_events(
            client,
            &pushed_project.slug,
            &active.root,
            &project_id,
            remote_name,
            active
                .resolution_source
                .is_selected()
                .then_some(&active.bundle),
        )
    } else {
        Ok(0)
    };

    crate::human!(
        "{} {} -> {}",
        out::movement(if force.is_force() {
            "pushed (forced)"
        } else {
            "pushed"
        }),
        out::repo(&active.bundle.id),
        out::repo(&pushed_bundle.slug)
    );
    crate::human!(
        "{} {} {}",
        out::heading("Artifact:"),
        artifact.id,
        out::muted(artifact.artifact_hash)
    );
    if let Err(error) = plans_result {
        crate::human!("{} {error:#}", out::warn("Landing plans not synced:"));
    }
    match history_result {
        Ok(history_count) if history_count > 0 => {
            crate::human!(
                "{} {}",
                out::heading("History:"),
                out::muted(format!("{history_count} new event(s) synced"))
            );
        }
        Ok(_) => {}
        Err(error) => {
            crate::human!("{} {error:#}", out::warn("History sync skipped:"));
        }
    }
    Ok(())
}

/// Push the resolved bundle artifact to configured sync remote(s) alongside a
/// git push, when enabled.
///
/// Resolution order for remotes: repeated explicit `--remote`, then
/// `syncRemotes`, then legacy `sync_remote`, then the sole configured remote.
/// With no remote configured this is a silent no-op. The `push_sync` config
/// disables implicit sync, but explicit `--remote` still forces it. `--no-remote`
/// always skips. A failed sync to a configured remote is a warning: the git
/// work that already succeeded stands. A remote named with `--remote` was asked
/// for, so its failure is returned. A forced git push (`knit push --force*`)
/// carries the same force mode into this artifact sync so branches and ledger
/// move together.
pub fn maybe_sync_bundle_to_remote(
    active: &mut ActiveBundle,
    remote_overrides: &[String],
    no_remote: bool,
    force: PushForce,
) -> Result<()> {
    let failures =
        sync_bundle_to_remote_inner(active, remote_overrides, no_remote, force, true, true, &[])?
            .failures;
    for (remote_name, error) in &failures {
        println!(
            "{} {error}",
            out::warn(format!("remote sync skipped ({remote_name}):"))
        );
    }
    if !remote_overrides.is_empty() && !failures.is_empty() {
        bail!(
            "bundle not synced to {}",
            failures
                .iter()
                .map(|(remote_name, _)| remote_name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

/// The sync remotes `maybe_sync_bundle_to_remote` pushes to; empty when it would skip.
pub fn planned_sync_remote_names(remote_overrides: &[String], no_remote: bool) -> Vec<String> {
    if no_remote {
        return Vec::new();
    }
    let Ok((_, config)) = effective_workspace_config() else {
        return Vec::new();
    };
    if !config.push_sync && remote_overrides.is_empty() {
        return Vec::new();
    }
    resolve_sync_remote_names(&config, remote_overrides)
}

/// The artifact half of `knit push`: the same sync as
/// [`maybe_sync_bundle_to_remote`], but the `push_sync` config never turns it
/// off and a failure fails the command. `knit push` moves the branches *and*
/// the hosted copy every time — a workspace that opted out of sync-on-push
/// would otherwise leave the bundle page every review links to silently
/// stale. `--no-remote` stays the explicit opt-out for one invocation, and the
/// note about `push_sync` only appears when a sync actually ran. `pushed`
/// names the repositories whose feature branch this command already pushed.
pub fn sync_bundle_to_remote_after_push(
    active: &mut ActiveBundle,
    remote_overrides: &[String],
    no_remote: bool,
    force: PushForce,
    history: bool,
    pushed: &[String],
) -> Result<()> {
    let push_sync_off = remote_overrides.is_empty() && !no_remote && {
        effective_workspace_config()
            .map(|(_, config)| !config.push_sync)
            .unwrap_or(false)
    };
    let report = sync_bundle_to_remote_inner(
        active,
        remote_overrides,
        no_remote,
        force,
        history,
        false,
        pushed,
    )?;
    if push_sync_off && report.synced > 0 {
        crate::human!(
            "{}",
            out::muted(
                "(push-sync is off; `knit push` synced anyway so the hosted copy cannot trail — `knit push --no-remote` skips it)"
            )
        );
    }
    if !report.failures.is_empty() {
        let lines = report
            .failures
            .iter()
            .map(|(remote_name, error)| {
                format!("branches pushed; bundle not synced to {remote_name}: {error}.")
            })
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "{lines}\nRun `knit push` again, or `knit sync push --bundles --bundle {}`.",
            active.bundle.id
        );
    }
    Ok(())
}

struct SyncReport {
    synced: usize,
    /// `(remote, reason)` for every remote that did not receive the artifact.
    failures: Vec<(String, String)>,
}

/// Sync the resolved bundle to its sync remotes and report which received it.
fn sync_bundle_to_remote_inner(
    active: &mut ActiveBundle,
    remote_overrides: &[String],
    no_remote: bool,
    force: PushForce,
    history: bool,
    respect_push_sync: bool,
    pushed: &[String],
) -> Result<SyncReport> {
    let mut report = SyncReport {
        synced: 0,
        failures: Vec::new(),
    };
    if no_remote {
        return Ok(report);
    }
    let Ok((_, config)) = effective_workspace_config() else {
        return Ok(report);
    };
    if respect_push_sync && !config.push_sync && remote_overrides.is_empty() {
        return Ok(report);
    }
    let remote_names = resolve_sync_remote_names(&config, remote_overrides);
    let explicit = !remote_overrides.is_empty();
    let multiple = remote_names.len() > 1;

    for remote_name in remote_names {
        if let Err(error) = resolve_remote(&config, &remote_name) {
            // An explicitly requested remote that does not exist is an error
            // before anything is pushed.
            if explicit {
                return Err(error);
            }
            report.failures.push((remote_name, format!("{error:#}")));
            continue;
        }
        if multiple {
            println!("{} {}", out::heading("Remote:"), out::repo(&remote_name));
        }
        match push_active_bundle_to_remote_impl(
            &remote_name,
            None,
            active,
            force,
            true,
            history,
            pushed,
        ) {
            Ok(()) => report.synced += 1,
            Err(error) => report.failures.push((remote_name, format!("{error:#}"))),
        }
    }
    Ok(report)
}

/// Push the resolved bundle artifact to the sync remotes when push-sync is enabled.
///
/// Unlike `maybe_sync_bundle_to_remote`, sync failures are returned to the
/// caller. This is used after landing so a stale remote lifecycle state is
/// visible instead of being hidden behind a best-effort warning.
pub fn sync_bundle_to_remote_if_enabled(
    remote_overrides: &[String],
    no_remote: bool,
) -> Result<()> {
    if no_remote {
        return Ok(());
    }
    let Ok((_, config)) = effective_workspace_config() else {
        return Ok(());
    };
    if !config.push_sync && remote_overrides.is_empty() {
        return Ok(());
    }
    let remote_names = resolve_sync_remote_names(&config, remote_overrides);
    if remote_names.is_empty() {
        return Ok(());
    }

    for_each_remote(&config, &remote_names, |remote_name| {
        push_bundle_to_remote(remote_name, None, PushForce::No)
    })
}

pub fn sync_active_bundle_to_remote_if_enabled(
    active: &mut ActiveBundle,
    remote_overrides: &[String],
    no_remote: bool,
) -> Result<()> {
    if no_remote {
        return Ok(());
    }
    let config = load_effective_config(&active.root)?;
    if !config.push_sync && remote_overrides.is_empty() {
        return Ok(());
    }
    let remote_names = resolve_sync_remote_names(&config, remote_overrides);
    if remote_names.is_empty() {
        return Ok(());
    }

    for_each_remote(&config, &remote_names, |remote_name| {
        push_active_bundle_to_remote(remote_name, None, active, PushForce::No)
    })
}

/// Run `push` for each named remote, then report every remote it failed for.
fn for_each_remote(
    config: &KnitConfig,
    remote_names: &[String],
    mut push: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let multiple = remote_names.len() > 1;
    let mut failures = Vec::new();
    for remote_name in remote_names {
        if let Err(error) = resolve_remote(config, remote_name) {
            failures.push(format!("{remote_name}: {error:#}"));
            continue;
        }
        if multiple {
            crate::human!("{} {}", out::heading("Remote:"), out::repo(remote_name));
        }
        if let Err(error) = push(remote_name) {
            failures.push(format!("{remote_name}: {error:#}"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!(
            "Sync failed for {} remote(s):\n{}",
            failures.len(),
            failures.join("\n")
        )
    }
}

/// The project shape this workspace may publish. The remote treats the pushed
/// `knitProject.repos` as the shared membership every collaborator reconciles
/// against, and a scoped workspace's local project lists only the repos cloned
/// here — pushing that short list would make every teammate's next pull drop
/// the other repos from their project and their saved views. So a scoped
/// workspace merges its entries over the remote's current membership, and
/// publishes no shape at all when that membership cannot be read.
pub(super) fn publishable_project(
    root: &Path,
    client: &SyncClient,
    project_id: &str,
    project: Option<&KnitProject>,
) -> Result<Option<KnitProject>> {
    let Some(project) = project else {
        return Ok(None);
    };
    let scope_view = crate::store::load_config(root)
        .ok()
        .and_then(|config| config.scope_view);
    let Some(scope_view) = scope_view else {
        return Ok(Some(project.clone()));
    };
    let membership = fetch_project_export(client, project_id)
        .ok()
        .filter(|export| export.omitted_repository_count.unwrap_or(0) == 0)
        .and_then(|export| export.knit_project)
        .filter(|membership| !membership.repos.is_empty());
    let Some(membership) = membership else {
        crate::human!(
            "{} this workspace is scoped to view {} and the remote's project membership could not be read; the local repo list is partial, so the project shape was not pushed.",
            out::warn("project shape not pushed:"),
            out::repo(&scope_view)
        );
        return Ok(None);
    };
    let mut merged = project.clone();
    merged.repos = membership
        .repos
        .iter()
        .map(|remote_repo| {
            project
                .repos
                .iter()
                .find(|repo| repo.id == remote_repo.id)
                .cloned()
                .unwrap_or_else(|| remote_repo.clone())
        })
        .collect();
    for repo in &project.repos {
        if !merged.repos.iter().any(|existing| existing.id == repo.id) {
            merged.repos.push(repo.clone());
        }
    }
    // The same asymmetry covers the auth definitions. The remote's groups are
    // the shared whole; a scoped workspace's local copy may be stale or
    // absent, so it must never shrink or clear hosted requirements. Publish
    // the local definitions only when the remote carries none. Concretely:
    // while scoped, local edits to the auth groups (including an intentional
    // clear) are ignored — make them from a whole-project clone. (An unscoped
    // workspace skips this merge entirely: its push is the authoritative
    // shape, so an explicit empty `groups` clears and an absent field
    // preserves, per the remote's compatibility contract.)
    merged.auth = membership.auth.clone().or_else(|| project.auth.clone());
    // Publishing defaults govern the whole project. A scoped clone cannot
    // replace other repositories' policy or resurrect a removed policy.
    merged.publish = membership.publish.clone();
    Ok(Some(merged))
}

/// The explicit `knit project push` upsert. Reshaping a hosted project is an
/// owner/admin action on the remote, so a 403 is the permission problem it
/// is: reported clearly, never silently skipped (the caller asked for the
/// shared shape to move) and never answered by POST-creating a personal
/// duplicate of a project someone else owns. Only a 404 — the project does
/// not exist — falls through to creation.
fn upsert_project(
    root: &Path,
    client: &SyncClient,
    project_id: &str,
    project: Option<&KnitProject>,
) -> Result<RemoteProject> {
    let project = publishable_project(root, client, project_id, project)?;
    let payload = project_payload_with_raw_landing(root, project_id, project.as_ref())?;
    let path = format!("/projects/{project_id}");
    let response = client.request("PATCH", &path, Some(&payload))?;
    match response.status {
        404 => decode_response(client.request("POST", "/projects", Some(&payload))?),
        403 => bail!(
            "the sync remote refused to update project `{project_id}` (HTTP 403): `knit project push` requires project owner/admin permission and a token with project:write scope. Use `knit sync push` to upload bundle work and history with a writable project token."
        ),
        _ => decode_response(response),
    }
}

/// Whether the sweep may also push the project shape and repository records,
/// or only address the project. Only the owner reshapes a project; a
/// collaborator pushing a bundle must not fail on that, and must never
/// POST-create a personal duplicate of a project someone else owns.
pub(super) enum ProjectShapePush {
    Pushed,
    ReadOnly,
}

fn upsert_or_fetch_project(
    root: &Path,
    client: &SyncClient,
    project_id: &str,
    local: Option<&KnitProject>,
) -> Result<(RemoteProject, ProjectShapePush)> {
    // Existing recipe-capable projects own landing metadata through recipe
    // CAS. An ordinary bundle/history push must not PATCH an older local
    // knitProject over a web edit before that CAS runs. Explicit project push
    // remains the operation for replacing the shared project shape.
    let recipes = client.request(
        "GET",
        &format!("/projects/{project_id}/landing-recipes"),
        None,
    )?;
    if recipes.status != 404 {
        let _: Value = decode_response(recipes)?;
        let project = client.request("GET", &format!("/projects/{project_id}"), None)?;
        if project.status != 404 {
            let hosted: Value = decode_response(project)?;
            add_missing_hosted_repos(root, client, project_id, local, &hosted)?;
            return Ok((serde_json::from_value(hosted)?, ProjectShapePush::ReadOnly));
        }
    }
    let project = publishable_project(root, client, project_id, local)?;
    let payload = project_payload_with_raw_landing(root, project_id, project.as_ref())?;
    let path = format!("/projects/{project_id}");
    let response = client.request("PATCH", &path, Some(&payload))?;
    match response.status {
        404 => Ok((
            decode_response(client.request("POST", "/projects", Some(&payload))?)?,
            ProjectShapePush::Pushed,
        )),
        403 => Ok((
            decode_response(client.request("GET", &path, None)?)?,
            ProjectShapePush::ReadOnly,
        )),
        _ => Ok((decode_response(response)?, ProjectShapePush::Pushed)),
    }
}

/// The sync remote validates landing plans against its copy of the project's
/// repositories, so a repository missing there refuses every plan that names
/// it. Add the local repositories it lacks. Hosted entries are never removed
/// or rewritten here: a collaborator's older local project must not undo a
/// newer shape. `knit project push` remains the way to replace the shape.
fn add_missing_hosted_repos(
    root: &Path,
    client: &SyncClient,
    project_id: &str,
    local: Option<&KnitProject>,
    hosted: &Value,
) -> Result<()> {
    let Some(mut shape) = hosted["metadata"]["knitProject"].as_object().cloned() else {
        return Ok(());
    };
    let mut repos = shape
        .get("repos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let missing: Vec<ProjectRepoEntry> = local
        .map(|local| {
            local
                .repos
                .iter()
                .filter(|repo| !repos.iter().any(|hosted| hosted["id"] == repo.id.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if missing.is_empty() {
        return Ok(());
    }
    let Some(local) = publishable_project(root, client, project_id, local)? else {
        return Ok(());
    };
    let missing: Vec<ProjectRepoEntry> = local
        .repos
        .into_iter()
        .filter(|repo| missing.iter().any(|m| m.id == repo.id))
        .map(|mut repo| {
            repo.path = String::new();
            repo
        })
        .collect();
    for repo in &missing {
        repos.push(serde_json::to_value(repo)?);
    }
    let count = repos.len();
    shape.insert("repos".into(), Value::Array(repos));
    let payload = json!({
        "name": project_id,
        "slug": project_id,
        "metadata": {"knitProject": shape, "repoCount": count, "pushedBy": "knit"}
    });
    let response = client.request("PATCH", &format!("/projects/{project_id}"), Some(&payload))?;
    if response.status == 403 {
        return Ok(());
    }
    let updated: RemoteProject = decode_response(response)?;
    push_repositories(client, &updated.slug, &missing)?;
    crate::human!(
        "Added {} to the hosted project {project_id}",
        missing
            .iter()
            .map(|repo| repo.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

/// Bring the hosted project's repositories up to the local project before
/// landing plans that name them are uploaded.
pub(super) fn add_missing_hosted_repos_for_landing(
    root: &Path,
    client: &SyncClient,
    project_id: &str,
) -> Result<()> {
    let response = client.request("GET", &format!("/projects/{project_id}"), None)?;
    if response.status == 404 {
        return Ok(());
    }
    let hosted: Value = decode_response(response)?;
    let local = load_project_if_present(root, project_id)?;
    add_missing_hosted_repos(root, client, project_id, local.as_ref(), &hosted)
}

pub(super) fn upsert_project_for_history(
    root: &Path,
    client: &SyncClient,
    project_id: &str,
    project: Option<&KnitProject>,
) -> Result<(RemoteProject, ProjectShapePush)> {
    upsert_or_fetch_project(root, client, project_id, project)
}

/// A repository record as the sync remote lists it. `local_id` is the id the
/// local project shape uses; the server may carry it top-level, in metadata, or
/// fall back to the repo name (mirroring its own `local_repo_id`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteRepositoryRecord {
    id: String,
    #[serde(default)]
    local_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    metadata: Value,
}

impl RemoteRepositoryRecord {
    fn local_id(&self) -> Option<String> {
        self.local_id
            .clone()
            .or_else(|| {
                self.metadata
                    .get("localId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| self.name.clone())
    }
}

/// Delete remote repository records whose local id is not in `keep_ids`, so the
/// remote repo set converges on the local project shape. Per-repo delete
/// failures are collected and reported; the sweep fails only if any delete did.
fn prune_remote_repositories(
    client: &SyncClient,
    project_slug: &str,
    keep_ids: &[String],
) -> Result<()> {
    let records: Vec<RemoteRepositoryRecord> = client.request_json(
        "GET",
        &format!("/projects/{project_slug}/repositories"),
        None,
    )?;

    let mut failures = Vec::new();
    for record in &records {
        let local_id = record.local_id();
        if local_id
            .as_deref()
            .is_some_and(|id| keep_ids.iter().any(|keep| keep == id))
        {
            continue;
        }
        let label = local_id.as_deref().unwrap_or(&record.id);
        match client.request(
            "DELETE",
            &format!("/projects/{project_slug}/repositories/{}", record.id),
            None,
        ) {
            Ok(response) if (200..300).contains(&response.status) || response.status == 404 => {
                println!(
                    "{} {} {}",
                    out::movement("pruned"),
                    out::repo(label),
                    out::muted(&record.id)
                );
            }
            Ok(response) => failures.push(format!(
                "{label}: HTTP {} {}",
                response.status,
                response.body.trim()
            )),
            Err(error) => failures.push(format!("{label}: {error:#}")),
        }
    }

    if !failures.is_empty() {
        bail!(
            "failed to prune remote repositories:\n{}",
            failures.join("\n")
        );
    }
    Ok(())
}

fn push_repositories(
    client: &SyncClient,
    project_slug: &str,
    repos: &[ProjectRepoEntry],
) -> Result<usize> {
    for repo in repos {
        let payload = repository_payload(repo);
        client.request_json::<Value>(
            "POST",
            &format!("/projects/{project_slug}/repositories"),
            Some(&payload),
        )?;
    }
    Ok(repos.len())
}

pub(super) fn push_repositories_for_history(
    client: &SyncClient,
    project_slug: &str,
    repos: &[ProjectRepoEntry],
) -> Result<usize> {
    push_repositories(client, project_slug, repos)
}

fn upsert_bundle(
    client: &SyncClient,
    project_slug: &str,
    bundle: &ChangeGroup,
) -> Result<RemoteBundle> {
    let payload = bundle_payload(bundle);
    client.request_json(
        "POST",
        &format!("/projects/{project_slug}/bundles"),
        Some(&payload),
    )
}

enum ArtifactPushOutcome {
    Pushed(RemoteArtifact),
    /// The remote ledger has entries this one lacks; the gap when the remote
    /// copy could be read.
    RemoteAhead(Option<LedgerGap>),
    /// A forced-with-lease push was refused: the remote's current artifact no
    /// longer matches the hash fetched for the lease (someone pushed
    /// meanwhile). Carries the hash the remote reported as current, when it
    /// sent one.
    LeaseMismatch {
        current: Option<String>,
    },
}

/// Add the artifact-plane force fields to a POST body, mirroring the sync
/// remote's contract: `force: true` alone is an unconditional replace;
/// `force: true` plus `expectedArtifactHash` is a compare-and-swap against the
/// remote's current artifact. A lease force with no known remote artifact
/// sends a plain body: without a saved expectation, only the normal
/// fast-forward gate can safely authorize the write.
fn apply_artifact_force_fields(payload: &mut Value, force: PushForce, lease: Option<&str>) {
    let Some(fields) = payload.as_object_mut() else {
        return;
    };
    match force {
        PushForce::No => {}
        PushForce::Unconditional => {
            fields.insert("force".to_string(), Value::Bool(true));
        }
        PushForce::WithLease => {
            if let Some(lease) = lease {
                fields.insert("force".to_string(), Value::Bool(true));
                fields.insert(
                    "expectedArtifactHash".to_string(),
                    Value::String(lease.to_string()),
                );
            }
        }
    }
}

/// The error envelope a sync remote sends with a refused artifact push. Only
/// the `kind` and lease details matter here; unknown shapes decode to `None`s
/// and fall back to the plain fast-forward interpretation.
#[derive(Debug, serde::Deserialize)]
struct RemotePushErrorEnvelope {
    #[serde(default)]
    error: Option<RemotePushError>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemotePushError {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    current_artifact_hash: Option<String>,
}

fn push_bundle_artifact_outcome(
    client: &SyncClient,
    bundle_id: &str,
    bundle: &ChangeGroup,
    force: PushForce,
) -> Result<ArtifactPushOutcome> {
    // Lease only state accepted by a previous push/pull. The artifact index
    // includes tool artifacts and does not identify the current bundle pointer;
    // even fetching that pointer here would authorize overwriting unseen work.
    let lease = if force.wants_lease() {
        bundle
            .sync_targets
            .iter()
            .find(|target| {
                target.remote == client.name
                    && target.bundle_id == bundle_id
                    && target.api_url.trim_end_matches('/') == client.url.trim_end_matches('/')
            })
            .and_then(|target| target.artifact_hash.clone())
    } else {
        None
    };
    let mut payload = json!({
        "kind": "bundle",
        "schema_version": bundle.schema_version,
        "producer": "knit",
        "producer_version": env!("CARGO_PKG_VERSION"),
        "payload": pushed_artifact(bundle)
    });
    apply_artifact_force_fields(&mut payload, force, lease.as_deref());
    let response = client.request_retrying(
        "POST",
        &format!("/bundles/{bundle_id}/artifacts"),
        Some(&payload),
    )?;
    // The remote refuses any artifact whose ledger would drop nodes the
    // current remote artifact records: another user (or another machine)
    // pushed work this workspace has not seen yet. Under a force lease the
    // same status instead means the remote artifact changed since the lease
    // hash was last pushed or pulled.
    if response.status == 409 {
        let envelope: RemotePushErrorEnvelope =
            serde_json::from_str(&response.body).unwrap_or(RemotePushErrorEnvelope { error: None });
        if let Some(error) = envelope.error {
            if error.kind.as_deref() == Some("leaseMismatch") {
                return Ok(ArtifactPushOutcome::LeaseMismatch {
                    current: error.current_artifact_hash,
                });
            }
        }
        return Ok(ArtifactPushOutcome::RemoteAhead(None));
    }
    decode_response(response).map(ArtifactPushOutcome::Pushed)
}

/// Ledger entries only one side records.
#[derive(Clone, Copy)]
struct LedgerGap {
    remote_only: usize,
    local_only: usize,
}

impl LedgerGap {
    fn between(local: &ChangeGroup, remote: &ChangeGroup) -> Self {
        let only = |side: &ChangeGroup, other: &ChangeGroup| {
            side.nodes
                .iter()
                .filter(|node| !other.nodes.iter().any(|known| known.id == node.id))
                .count()
        };
        Self {
            remote_only: only(remote, local),
            local_only: only(local, remote),
        }
    }
}

/// Merge-and-upload rounds before a refused upload is reported: each round
/// takes in one more write that reached the remote meanwhile.
const HOST_ENTRY_ROUNDS: usize = 3;

/// Upload `bundle`. When the remote refuses a finished bundle because the host
/// recorded ledger entries of its own (it archives a bundle whose reviews
/// merged), take those entries in under the bundle lock and upload the union.
/// `held` says whether the caller already holds that lock.
fn push_artifact_taking_host_entries(
    client: &SyncClient,
    root: &Path,
    project_id: &str,
    receipt: &SyncReceipt,
    bundle: &mut ChangeGroup,
    force: PushForce,
    held: bool,
) -> Result<ArtifactPushOutcome> {
    let mut lock = None;
    let mut taken = 0;
    for round in 0..=HOST_ENTRY_ROUNDS {
        let outcome =
            push_bundle_artifact_outcome(client, receipt.remote_bundle_id, bundle, force)?;
        if !matches!(outcome, ArtifactPushOutcome::RemoteAhead(_)) {
            if taken > 0 && matches!(outcome, ArtifactPushOutcome::Pushed(_)) {
                crate::human!(
                    "{} {} had recorded {} for {} that this workspace lacked",
                    out::movement("merged ledgers:"),
                    receipt.remote_name,
                    entries(taken),
                    out::repo(&bundle.id)
                );
            }
            return Ok(outcome);
        }
        let Ok((remote, hash)) =
            fetch_bundle_artifact(client, receipt.remote_bundle_id, &bundle.id)
        else {
            return Ok(outcome);
        };
        let gap = LedgerGap::between(bundle, &remote);
        if round == HOST_ENTRY_ROUNDS || bundle_state(bundle) == BundleStatus::Open {
            return Ok(ArtifactPushOutcome::RemoteAhead(Some(gap)));
        }
        let project = load_project_if_present(root, project_id)?
            .unwrap_or_else(|| KnitProject::new(project_id.to_string(), crate::time::now_iso()));
        let fetched = SyncReceipt {
            remote_name: receipt.remote_name,
            remote_bundle_id: receipt.remote_bundle_id,
            api_url: receipt.api_url,
            web_url: receipt.web_url,
            artifact_hash: Some(&hash),
            content_hash: None,
        };
        let policy = ApplyPolicy {
            merge_finished: true,
            ..ApplyPolicy::default()
        };
        let applied = if held || lock.is_some() {
            apply_remote_artifact_held(
                root,
                bundle.clone(),
                &project,
                &fetched,
                Some(remote),
                &policy,
            )?
        } else {
            apply_remote_artifact(root, &bundle.id, &project, &fetched, Some(remote), &policy)?
        };
        lock = lock.or(applied.lock);
        match applied.bundle {
            Some(merged) if applied.took_remote => *bundle = merged,
            _ => return Ok(ArtifactPushOutcome::RemoteAhead(Some(gap))),
        }
        taken += gap.remote_only;
    }
    unreachable!("the last round returns")
}

fn entries(count: usize) -> String {
    if count == 1 {
        "1 ledger entry".to_string()
    } else {
        format!("{count} ledger entries")
    }
}

/// The per-bundle failure message for a refused force lease. Kept in one place
/// so the single push and the sweep report the same thing.
fn lease_mismatch_message(bundle_id: &str, current: Option<&str>) -> String {
    let current = current
        .map(|hash| format!(" (remote artifact is now {hash})"))
        .unwrap_or_default();
    format!(
        "{bundle_id}: remote artifact changed since the last successful push or pull{current}. Run `knit sync pull --bundles` to see the new state, then force-push again."
    )
}

fn rejected_artifact_message(bundle: &ChangeGroup, gap: Option<LedgerGap>) -> String {
    let id = &bundle.id;
    if super::has_local_rewrite(bundle) {
        return format!("{id}: local rewrite: the remote ledger still has entries this workspace removed. To publish the rewrite, run `knit sync push --bundles --force-with-lease --bundle {id}`; `knit --bundle {id} pull --merge` keeps both ledgers instead.");
    }
    let sides = match gap {
        Some(gap) => format!(
            "the remote ledger has {} this workspace lacks, and this workspace has {} the remote lacks",
            entries(gap.remote_only),
            entries(gap.local_only)
        ),
        None => "the remote ledger has entries this workspace lacks".to_string(),
    };
    format!("{id}: {sides}. Run `knit --bundle {id} pull --merge` to merge the two ledgers, then push again. Only to publish an intentional rewrite that removed ledger entries, run `knit sync push --bundles --force-with-lease --bundle {id}`.")
}

/// Push every local bundle artifact — open, landed, and archived alike — to a
/// sync remote so the remote's lifecycle state converges on the local
/// ledger. Bundles whose remote ledger is ahead of this workspace are skipped
/// with a warning (catching up is `knit sync pull`'s job); other per-bundle
/// failures are collected and fail the sweep at the end.
///
/// Returns what the sweep did. It deliberately prints no
/// total: `exclude_bundle` hands the resolved bundle to a richer push, and a
/// sweep that reported only its own share contradicted the "pushed <bundle>"
/// line the caller had just printed. The caller owns the total.
pub fn push_all_bundles_to_remote(
    remote_name: &str,
    project: Option<&str>,
    exclude_bundle: Option<&str>,
    force: PushForce,
) -> Result<SweepSummary> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let root = find_knit_root(&cwd).context("No Knit workspace found.")?;
    let config = load_effective_config(&root)?;
    let client = &SyncClient::resolve(&config, remote_name)?;

    let dir = root.join(".knit/bundles");
    if !dir.exists() {
        return Ok(SweepSummary::default());
    }
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .with_context(|| format!("failed to read {}", dir.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension() == Some(std::ffi::OsStr::new("json")))
        .collect();
    paths.sort();

    let mut project_slugs: BTreeMap<String, String> = BTreeMap::new();
    let mut pushed = 0usize;
    let mut busy = 0usize;
    let mut unchanged = 0usize;
    let mut origin_heads: BTreeMap<String, OriginHeads> = BTreeMap::new();
    let mut remote_ahead = Vec::new();
    let mut failures = Vec::new();

    for path in paths {
        let Some(bundle_id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".bundle.json"))
            .map(str::to_string)
        else {
            continue;
        };
        if exclude_bundle == Some(bundle_id.as_str()) {
            continue;
        }
        // A command working on this bundle right now owns it; the next sweep
        // picks it up.
        let mut bundle: ChangeGroup = match crate::store::try_named_lock(&root, &bundle_id) {
            Ok(Some(_lock)) => match crate::store::read_json(&path) {
                Ok(bundle) => bundle,
                Err(error) => {
                    failures.push(format!("{}: {error:#}", path.display()));
                    continue;
                }
            },
            Ok(None) => {
                println!(
                    "  {} {}",
                    out::node(&bundle_id),
                    out::muted("busy, skipped")
                );
                busy += 1;
                continue;
            }
            Err(error) => {
                failures.push(format!("{bundle_id}: {error:#}"));
                continue;
            }
        };
        let Some(project_id) = bundle
            .project_id
            .clone()
            .or_else(|| project.map(slugify))
            .or_else(|| config.active_project.clone())
        else {
            failures.push(format!("{}: no project recorded on the bundle", bundle.id));
            continue;
        };
        let heads = match bundle.state {
            None | Some(crate::model::BundleState::Open) => {
                if !origin_heads.contains_key(&project_id) {
                    let listed = match load_project_if_present(&root, &project_id)? {
                        Some(project) => OriginHeads::list(&project)?,
                        None => OriginHeads::default(),
                    };
                    origin_heads.insert(project_id.clone(), listed);
                }
                origin_heads.get(&project_id)
            }
            _ => None,
        };
        // Open bundles are gated on their feature branches being on git
        // origin; one that cannot satisfy that is warn-skipped so the rest of
        // the sweep continues. Terminal-state bundles sweep artifact-only.
        match crate::commands::push::ensure_open_bundle_branches_on_origin(
            &root,
            &bundle,
            heads,
            &[],
        ) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
            }
            Err(error) => {
                println!(
                    "{} {error:#}",
                    out::warn(format!("sync skipped ({}):", bundle.id))
                );
                continue;
            }
        }
        if !force.is_force() && already_pushed(&bundle, remote_name, &client.url)? {
            unchanged += 1;
            if let Err(error) = super::landing::push_plans_scoped(
                Some(&project_id),
                remote_name,
                false,
                Some(&bundle.id),
            ) {
                failures.push(format!("{} landing plans: {error:#}", bundle.id));
            }
            continue;
        }
        let project_slug = match project_slugs.get(&project_id) {
            Some(slug) => slug.clone(),
            None => {
                let local_project = load_project_if_present(&root, &project_id)?;
                let (upserted, shape_push) =
                    upsert_or_fetch_project(&root, client, &project_id, local_project.as_ref())?;
                if let (Some(local), ProjectShapePush::Pushed) =
                    (local_project.as_ref(), &shape_push)
                {
                    push_repositories(client, &upserted.slug, &local.repos)?;
                }
                project_slugs.insert(project_id.clone(), upserted.slug.clone());
                upserted.slug
            }
        };
        let outcome = (|| -> Result<ArtifactPushOutcome> {
            let remote_bundle = upsert_bundle(client, &project_slug, &bundle)?;
            let mut receipt = SyncReceipt {
                remote_name,
                remote_bundle_id: &remote_bundle.id,
                api_url: &client.url,
                web_url: remote_bundle.web_url.as_deref(),
                artifact_hash: None,
                content_hash: None,
            };
            record_sync_target_locked(&root, &bundle.id, &receipt)?;
            receipt.apply(&mut bundle);
            let outcome = push_artifact_taking_host_entries(
                client,
                &root,
                &project_id,
                &receipt,
                &mut bundle,
                force,
                false,
            )?;
            let content_hash = pushed_content_hash(&bundle)?;
            if let ArtifactPushOutcome::Pushed(artifact) = &outcome {
                receipt.artifact_hash = Some(&artifact.artifact_hash);
                receipt.content_hash = Some(&content_hash);
                record_sync_target_locked(&root, &bundle.id, &receipt)?;
            }
            Ok(outcome)
        })();
        match outcome {
            Ok(ArtifactPushOutcome::Pushed(_)) => {
                if let Err(error) = super::landing::push_plans_scoped(
                    Some(&project_id),
                    remote_name,
                    false,
                    Some(&bundle.id),
                ) {
                    failures.push(format!("{} landing plans: {error:#}", bundle.id));
                }
                pushed += 1;
                if force.is_force() {
                    println!(
                        "{} {}",
                        out::movement("pushed (forced)"),
                        out::repo(&bundle.id)
                    );
                }
            }
            Ok(ArtifactPushOutcome::RemoteAhead(gap)) => {
                remote_ahead.push(rejected_artifact_message(&bundle, gap))
            }
            Ok(ArtifactPushOutcome::LeaseMismatch { current }) => {
                failures.push(lease_mismatch_message(&bundle.id, current.as_deref()));
            }
            Err(error) => failures.push(format!("{}: {error:#}", bundle.id)),
        }
    }

    for message in remote_ahead {
        println!("{} {message}", out::warn("Skipped"));
    }
    Ok(SweepSummary {
        pushed,
        unchanged,
        busy,
        failures,
    })
}

/// What one bundle sweep did. Failures are listed per bundle; the sweep itself
/// went on past each of them.
#[derive(Default)]
pub struct SweepSummary {
    pub pushed: usize,
    pub unchanged: usize,
    pub busy: usize,
    pub failures: Vec<String>,
}

// Recipe fingerprints and CAS use the authored JSON, including empty arrays and
// extension fields. Typed serialization is only suitable for the project shape.
fn project_payload_with_raw_landing(
    root: &Path,
    project_id: &str,
    project: Option<&KnitProject>,
) -> Result<Value> {
    let mut payload = project_payload(project_id, project);
    let path = crate::store::project_path(root, project_id);
    if project.is_some() && path.exists() {
        let raw: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let shared = payload["metadata"]["knitProject"].as_object_mut().unwrap();
        if let Some(landing) = raw.get("landing") {
            shared.insert("landing".into(), landing.clone());
        } else {
            shared.remove("landing");
        }
    }
    Ok(payload)
}

fn project_payload(project_id: &str, project: Option<&KnitProject>) -> Value {
    let repo_count = project
        .map(|project| project.repos.len())
        .unwrap_or_default();
    let (schema_version, kind) = project
        .map(|project| (project.schema_version.as_str(), project.kind.as_str()))
        .unwrap_or((crate::model::SCHEMA_VERSION, "KnitProject"));
    let mut metadata = json!({
        "schemaVersion": schema_version,
        "kind": kind,
        "repoCount": repo_count,
        "pushedBy": "knit"
    });
    if let Some(project) = project {
        // The shared project record must not carry this machine's filesystem
        // layout: every collaborator pushes the same project, and pulls
        // rebuild paths from their own clones.
        let mut shared = project.clone();
        for repo in &mut shared.repos {
            repo.path = String::new();
        }
        metadata["knitProject"] = serde_json::to_value(&shared).unwrap_or(Value::Null);
    }

    // No `visibility` here, ever: the server defaults new projects to private
    // and the owner changes visibility on the remote. Resending a fixed value
    // on push would overwrite that choice.
    json!({
        "name": project_id,
        "slug": project_id,
        "metadata": metadata
    })
}

fn repository_payload(repo: &ProjectRepoEntry) -> Value {
    let identity = repo_identity(&repo.id, repo.remote.as_deref());
    // No `path` here: repository records are shared across collaborators and
    // a machine-local checkout path would just be whoever pushed last.
    json!({
        "provider": identity.provider,
        "owner": identity.owner,
        "name": identity.name,
        "full_name": identity.full_name,
        "remote_url": repo.remote,
        "metadata": {
            "localId": repo.id,
            "checkoutMode": repo.checkout_mode,
            "includeByDefault": repo.include_by_default,
            // These records mirror the local project's deliberate repo list;
            // the stamp keeps them distinguishable from records bundle
            // projection observed, which the server may garbage-collect.
            "source": "project_push"
        }
    })
}

fn bundle_payload(bundle: &ChangeGroup) -> Value {
    json!({
        "title": bundle.title,
        "slug": bundle.id,
        "source": "pushed",
        "lifecycle_state": bundle.state.unwrap_or(crate::model::BundleState::Open).as_str(),
        "metadata": {
            "schemaVersion": bundle.schema_version,
            "kind": bundle.kind,
            "repoCount": bundle.repos.len(),
            "commitGroupCount": bundle.commit_groups.len(),
            "nodeCount": bundle.nodes.len(),
            "publicationCount": bundle.publications.len(),
            "pushedBy": "knit"
        }
    })
}

struct RepoIdentity {
    provider: &'static str,
    owner: Option<String>,
    name: String,
    full_name: String,
}

fn repo_identity(repo_id: &str, remote: Option<&str>) -> RepoIdentity {
    let Some(remote) = remote else {
        return fallback_repo_identity(repo_id);
    };
    // The forge adapters own remote parsing: the same host detection publish
    // uses decides the provider id, and the adapter's parser yields the host
    // path (nested GitLab groups included). This identity must match what the
    // sync remote derives from bundle artifacts — a repo pushed under its
    // local id instead of its host path splits into a second repository
    // record there, and ambiguous records hide the repo's history.
    let Some(forge) = crate::providers::for_remote(remote) else {
        return fallback_repo_identity(repo_id);
    };
    let Some(full_name) = forge.repo_full_name(remote) else {
        return fallback_repo_identity(repo_id);
    };
    // The final segment is the repository; every leading segment is the owner.
    let (owner, name) = match full_name.rsplit_once('/') {
        Some((owner, name)) if !owner.is_empty() && !name.is_empty() => {
            (owner.to_string(), name.to_string())
        }
        _ => return fallback_repo_identity(repo_id),
    };
    RepoIdentity {
        provider: forge.id(),
        owner: Some(owner),
        full_name,
        name,
    }
}

fn fallback_repo_identity(repo_id: &str) -> RepoIdentity {
    RepoIdentity {
        provider: "git",
        owner: None,
        name: repo_id.to_string(),
        full_name: repo_id.to_string(),
    }
}

fn remote_listing(global: bool) -> Result<(KnitConfig, BTreeMap<String, String>)> {
    if global {
        let config = load_global_config()?;
        let sources = config
            .remotes
            .keys()
            .map(|name| (name.clone(), "global".to_string()))
            .collect();
        return Ok((config, sources));
    }

    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let Some(root) = find_knit_root(&cwd) else {
        let config = load_global_config()?;
        let sources = config
            .remotes
            .keys()
            .map(|name| (name.clone(), "global".to_string()))
            .collect();
        return Ok((config, sources));
    };

    let global_config = load_global_config()?;
    let workspace_config = load_config(&root)?;
    let mut sources = BTreeMap::new();
    for name in global_config.remotes.keys() {
        sources.insert(name.clone(), "global".to_string());
    }
    for name in workspace_config.remotes.keys() {
        sources.insert(name.clone(), "workspace".to_string());
    }

    let effective = crate::store::merge_effective_config(global_config, workspace_config);

    Ok((effective, sources))
}

#[cfg(test)]
mod tests {
    use super::{apply_artifact_force_fields, lease_mismatch_message, repo_identity};
    use crate::commands::push::PushForce;
    use serde_json::json;

    #[test]
    fn views_upload_payload_carries_the_personal_document_only() {
        let mut views =
            crate::model::KnitProjectViews::new("demo".to_string(), "2026-01-01T00:00:00Z".into());
        views.default_view = Some("backend".to_string());
        views.views.insert(
            "backend".to_string(),
            crate::model::ProjectView {
                base: crate::model::ViewBase::Default,
                include: vec![],
                exclude: vec!["frontend".to_string()],
            },
        );
        views.templates.insert(
            "all-frontend".to_string(),
            crate::model::ProjectView {
                base: crate::model::ViewBase::None,
                include: vec!["frontend".to_string()],
                exclude: vec![],
            },
        );
        let payload = super::views_upload_payload(&views);
        assert_eq!(
            payload,
            json!({
                "defaultView": "backend",
                "views": {"backend": {"exclude": ["frontend"]}},
            })
        );
        // The shared template cache must never ride along in the PUT body.
        assert!(payload.get("templates").is_none());
    }

    #[test]
    fn repository_payload_omits_default_branch_while_project_payload_keeps_base() {
        let entry = crate::model::ProjectRepoEntry {
            source_remote: None,
            target_remote: None,
            id: "backend".to_string(),
            path: "../backend".to_string(),
            remote: Some("https://github.com/acme/backend.git".to_string()),
            base_branch: "release".to_string(),
            checkout_mode: crate::model::CheckoutMode::Worktree,
            include_by_default: true,
            publish: None,
        };
        let repository = super::repository_payload(&entry);
        assert!(repository.get("default_branch").is_none());
        assert_eq!(repository["metadata"]["localId"], json!("backend"));

        let mut project =
            crate::model::KnitProject::new("demo".to_string(), "2026-01-01T00:00:00Z".into());
        project.repos.push(entry);
        let pushed = super::project_payload("demo", Some(&project));
        assert_eq!(
            pushed["metadata"]["knitProject"]["repos"][0]["baseBranch"],
            json!("release")
        );
    }

    fn base_payload() -> serde_json::Value {
        json!({"kind": "bundle", "payload": {}})
    }

    #[test]
    fn repo_identity_parses_every_supported_forge() {
        for (remote, provider, owner, name) in [
            (
                "https://github.com/acme/backend.git",
                "github",
                "acme",
                "backend",
            ),
            (
                "https://gitlab.com/acme/backend.git",
                "gitlab",
                "acme",
                "backend",
            ),
            (
                "https://codeberg.org/acme/backend.git",
                "forgejo",
                "acme",
                "backend",
            ),
            (
                "https://bitbucket.org/acme/backend.git",
                "bitbucket",
                "acme",
                "backend",
            ),
            (
                "git@gitlab.com:acme/backend.git",
                "gitlab",
                "acme",
                "backend",
            ),
        ] {
            let identity = repo_identity("local-id", Some(remote));
            assert_eq!(identity.provider, provider, "{remote}");
            assert_eq!(identity.owner.as_deref(), Some(owner), "{remote}");
            assert_eq!(identity.name, name, "{remote}");
            assert_eq!(identity.full_name, format!("{owner}/{name}"), "{remote}");
        }
    }

    #[test]
    fn repo_identity_keeps_nested_gitlab_groups_in_the_owner() {
        let identity = repo_identity("local-id", Some("https://gitlab.com/acme/team/backend.git"));
        assert_eq!(identity.provider, "gitlab");
        assert_eq!(identity.owner.as_deref(), Some("acme/team"));
        assert_eq!(identity.name, "backend");
        assert_eq!(identity.full_name, "acme/team/backend");
    }

    #[test]
    fn repo_identity_falls_back_to_the_local_id_for_unknown_hosts() {
        for remote in [None, Some("https://git.example.com/acme/backend.git")] {
            let identity = repo_identity("backend", remote);
            assert_eq!(identity.provider, "git");
            assert_eq!(identity.owner, None);
            assert_eq!(identity.name, "backend");
            assert_eq!(identity.full_name, "backend");
        }
    }

    #[test]
    fn no_force_leaves_the_payload_untouched() {
        let mut payload = base_payload();
        apply_artifact_force_fields(&mut payload, PushForce::No, None);
        assert!(payload.get("force").is_none());
        assert!(payload.get("expectedArtifactHash").is_none());
    }

    #[test]
    fn unconditional_force_sends_force_without_a_lease() {
        let mut payload = base_payload();
        apply_artifact_force_fields(&mut payload, PushForce::Unconditional, None);
        assert_eq!(payload["force"], json!(true));
        assert!(payload.get("expectedArtifactHash").is_none());
    }

    #[test]
    fn lease_force_sends_force_and_the_fetched_hash() {
        let mut payload = base_payload();
        apply_artifact_force_fields(&mut payload, PushForce::WithLease, Some("hash-1"));
        assert_eq!(payload["force"], json!(true));
        assert_eq!(payload["expectedArtifactHash"], json!("hash-1"));
    }

    #[test]
    fn lease_force_without_a_saved_hash_sends_a_plain_push() {
        // No known lease: never fetch an unseen remote hash to authorize
        // an overwrite. The plain fast-forward gate remains authoritative.
        let mut payload = base_payload();
        apply_artifact_force_fields(&mut payload, PushForce::WithLease, None);
        assert!(payload.get("force").is_none());
        assert!(payload.get("expectedArtifactHash").is_none());
    }

    #[test]
    fn lease_mismatch_message_names_the_bundle_and_current_hash() {
        let message = lease_mismatch_message("feature-a", Some("abc123"));
        assert!(message
            .contains("feature-a: remote artifact changed since the last successful push or pull"));
        assert!(message.contains("abc123"));
        let without = lease_mismatch_message("feature-a", None);
        assert!(without.contains("remote artifact changed since the last successful push or pull"));
    }
}
