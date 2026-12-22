use crate::model::{BundleState, ChangeGroup, KnitConfig};
use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static BUNDLE_OVERRIDE: Mutex<Option<String>> = Mutex::new(None);

pub struct ActiveBundle {
    pub root: PathBuf,
    pub bundle_path: PathBuf,
    pub bundle: ChangeGroup,
    pub resolution_source: BundleResolutionSource,
    _lock: Option<KnitLock>,
}

impl ActiveBundle {
    pub fn unlocked(root: PathBuf, bundle_path: PathBuf, bundle: ChangeGroup) -> Self {
        Self {
            root,
            bundle_path,
            bundle,
            resolution_source: BundleResolutionSource::Config,
            _lock: None,
        }
    }

    pub fn holds_lock(&self) -> bool {
        self._lock.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleResolutionSource {
    Explicit,
    Env,
    Worktree,
    Config,
}

impl BundleResolutionSource {
    pub(crate) fn is_selected(&self) -> bool {
        matches!(self, Self::Explicit | Self::Env)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Env => "env",
            Self::Worktree => "cwd",
            Self::Config => "workspace",
        }
    }
}

/// An exclusive OS file lock; the kernel releases it when the file closes or the process dies.
pub struct KnitLock {
    file: fs::File,
    path: PathBuf,
}

pub fn set_bundle_override(bundle_id: Option<String>) {
    *BUNDLE_OVERRIDE
        .lock()
        .expect("bundle override lock poisoned") = bundle_id;
}

/// The explicit CLI selector, excluding environment, cwd and workspace fallback.
pub(crate) fn explicit_bundle_override() -> Option<String> {
    BUNDLE_OVERRIDE
        .lock()
        .expect("bundle override lock poisoned")
        .clone()
}

pub fn load_active_bundle() -> Result<ActiveBundle> {
    load_active_bundle_inner(false)
}

pub fn load_active_bundle_for_update() -> Result<ActiveBundle> {
    load_active_bundle_inner(true)
}

fn load_active_bundle_inner(lock_for_update: bool) -> Result<ActiveBundle> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let root = find_knit_root(&cwd)
        .context("No Knit workspace found. Run `knit bundle \"feature title\"` first.")?;
    let config = load_config(&root)?;
    let (bundle_id, resolution_source) = resolve_bundle_id(&root, &cwd, &config)?;
    let bundle_path = root
        .join(".knit/bundles")
        .join(format!("{bundle_id}.bundle.json"));
    let lock = if lock_for_update {
        Some(acquire_bundle_lock(&root, &bundle_id)?)
    } else {
        None
    };
    let bundle: ChangeGroup = read_json(&bundle_path)?;
    if resolution_source.is_selected() && bundle.id != bundle_id {
        bail!(
            "Selected bundle `{bundle_id}` contains an artifact for `{}`.",
            bundle.id
        );
    }
    if lock_for_update {
        ensure_root_workspace_fallback_is_unambiguous(
            &root,
            &cwd,
            &bundle_id,
            &resolution_source,
            &bundle,
            "update",
        )?;
    }

    Ok(ActiveBundle {
        root,
        bundle_path,
        bundle,
        resolution_source,
        _lock: lock,
    })
}

pub fn save_active_bundle(active: &ActiveBundle) -> Result<()> {
    write_json(&active.bundle_path, &active.bundle)?;
    crate::history::record_bundle_history_or_warn(&active.root, &active.bundle);
    Ok(())
}

pub fn load_config(root: &Path) -> Result<KnitConfig> {
    read_json(&root.join(".knit/config.json"))
}

pub fn save_config(root: &Path, config: &KnitConfig) -> Result<()> {
    write_json(&root.join(".knit/config.json"), config)
}

pub fn global_config_path() -> Result<PathBuf> {
    if let Some(home) = env::var_os("KNIT_HOME") {
        return Ok(PathBuf::from(home).join("config.json"));
    }
    if let Some(config_home) = env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(config_home).join("knit/config.json"));
    }
    if let Some(home) = env::var_os("HOME") {
        return Ok(PathBuf::from(home).join(".config/knit/config.json"));
    }
    if cfg!(windows) {
        if let Some(appdata) = env::var_os("APPDATA") {
            return Ok(PathBuf::from(appdata).join("knit/config.json"));
        }
        if let Some(profile) = env::var_os("USERPROFILE") {
            return Ok(PathBuf::from(profile).join(".config/knit/config.json"));
        }
    }
    bail!(
        "No home directory found. Set KNIT_HOME, HOME, or APPDATA before using global Knit config."
    )
}

pub fn load_global_config() -> Result<KnitConfig> {
    let path = global_config_path()?;
    if path.exists() {
        read_json(&path)
    } else {
        Ok(KnitConfig::empty())
    }
}

pub fn save_global_config(config: &KnitConfig) -> Result<()> {
    let path = global_config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).with_context(|| {
                format!("failed to restrict global config dir {}", parent.display())
            })?;
        }
    }
    write_private_json(&path, config)
}

fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value).context("failed to serialize JSON")?;
    atomic_write(path, format!("{text}\n").as_bytes(), WriteMode::Private)
}

/// Merge user-global config with workspace config. Workspace remotes override global
/// remotes of the same name; workspace sync targets override global sync targets when set.
pub fn merge_effective_config(global: KnitConfig, workspace: KnitConfig) -> KnitConfig {
    let mut effective = global;

    effective.active_bundle = workspace.active_bundle;
    effective.active_project = workspace.active_project;

    if !workspace.sync_remotes.is_empty() {
        effective.sync_remotes = workspace.sync_remotes;
        effective.sync_remote = workspace
            .sync_remote
            .or_else(|| effective.sync_remotes.first().cloned());
    } else if workspace.sync_remote.is_some() {
        effective.sync_remote = workspace.sync_remote.clone();
        effective.sync_remotes = effective.sync_remote.iter().cloned().collect();
    }

    effective.advice = workspace.advice;
    if workspace.stealth.is_some() {
        effective.stealth = workspace.stealth;
    }
    if workspace.auto_tag.is_some() {
        effective.auto_tag = workspace.auto_tag;
    }
    effective.push_sync = workspace.push_sync;
    // The scope is a property of this checkout, never of the user.
    effective.scope_view = workspace.scope_view;
    effective.remotes.extend(workspace.remotes);

    effective
}

pub fn load_effective_config(root: &Path) -> Result<KnitConfig> {
    Ok(merge_effective_config(
        load_global_config()?,
        load_config(root)?,
    ))
}

pub fn bundle_path(root: &Path, bundle_id: &str) -> PathBuf {
    root.join(".knit/bundles")
        .join(format!("{bundle_id}.bundle.json"))
}

/// True for a project document in `.knit/projects/`. Per-project sidecars
/// (known repos, history sync state) share that directory under other names.
pub fn is_project_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".project.json"))
}

pub fn project_path(root: &Path, project_id: &str) -> PathBuf {
    root.join(".knit/projects")
        .join(format!("{project_id}.project.json"))
}

pub fn views_path(root: &Path, project_id: &str) -> PathBuf {
    root.join(".knit/views")
        .join(format!("{project_id}.views.json"))
}

pub fn history_path(root: &Path, project_id: &str) -> PathBuf {
    root.join(".knit/history")
        .join(format!("{project_id}.history.jsonl"))
}

/// Load the current user's views artifact for a project, returning an empty
/// document when none exists yet.
pub fn load_views(root: &Path, project_id: &str) -> Result<crate::model::KnitProjectViews> {
    let path = views_path(root, project_id);
    if path.exists() {
        read_json(&path)
    } else {
        Ok(crate::model::KnitProjectViews::new(
            project_id.to_string(),
            crate::time::now_iso(),
        ))
    }
}

pub fn save_views(root: &Path, views: &crate::model::KnitProjectViews) -> Result<()> {
    let dir = root.join(".knit/views");
    fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    write_json(&views_path(root, &views.project_id), views)
}

pub fn bundle_exists(root: &Path, bundle_id: &str) -> bool {
    bundle_path(root, bundle_id).exists()
}

pub fn infer_worktree_bundle(root: &Path, cwd: &Path) -> Option<String> {
    let worktrees = root.join(".knit/worktrees");
    let relative = crate::paths::strip_path_prefix(cwd, &worktrees)?;
    let mut components = relative.components();
    match components.next()? {
        Component::Normal(bundle) => Some(bundle.to_string_lossy().to_string()),
        _ => None,
    }
}

/// Paths inside JSON artifacts always use forward slashes so bundles written
/// on Windows stay readable on Unix and vice versa. `PathBuf::from` accepts
/// `/`-separated relative paths on every platform when resolving them back.
pub fn relative_path_for_storage(root: &Path, path: &Path) -> String {
    let stored = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string();
    if cfg!(windows) {
        stored.replace('\\', "/")
    } else {
        stored
    }
}

pub fn set_workspace_active_bundle(root: &Path, bundle_id: &str) -> Result<()> {
    let mut config = load_config(root)?;
    config.active_bundle = Some(bundle_id.to_string());
    save_config(root, &config)
}

/// Hold an exclusive lock on `.knit/locks/<name>.lock`, waiting up to a minute for another holder.
pub fn acquire_named_lock(root: &Path, name: &str) -> Result<KnitLock> {
    acquire_lock(root, name, Duration::from_secs(60))
}

pub(crate) fn acquire_history_lock(root: &Path, project_id: &str) -> Result<KnitLock> {
    acquire_lock(
        root,
        &format!("history-{project_id}"),
        Duration::from_secs(30),
    )
}

pub(crate) fn acquire_lock(root: &Path, name: &str, wait: Duration) -> Result<KnitLock> {
    // Debug builds only: lets tests exercise the timeout without waiting a minute.
    #[cfg(debug_assertions)]
    let wait = match env::var("KNIT_LOCK_WAIT_SECONDS") {
        Ok(value) if !wait.is_zero() => value.parse().map_or(wait, Duration::from_secs),
        _ => wait,
    };
    let dir = root.join(".knit/locks");
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create Knit lock directory {}", dir.display()))?;
    let path = dir.join(format!("{name}.lock"));
    let started = Instant::now();
    let mut pause = Duration::from_millis(5);
    let mut announced = false;
    loop {
        let file = open_lock_file(&path, true)
            .with_context(|| format!("failed to open Knit lock {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {
                // The file is removed on release; a lock on an unlinked file
                // would not exclude anyone, so lock the current one.
                if !lock_file_is_current(&file, &path) {
                    continue;
                }
                // A Knit older than file locks holds a lock by its pid alone.
                if recorded_holder(&path).is_none_or(|pid| !holds_without_file_lock(pid)) {
                    record_lock_holder(&file);
                    return Ok(KnitLock { file, path });
                }
            }
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("failed to lock {}", path.display()));
            }
        }
        drop(file);
        let waited = started.elapsed();
        if waited >= wait {
            bail!(
                "Gave up after {}s waiting for {} to finish; it holds {}. Run the command again once it is done, or stop that process if it is stuck.",
                wait.as_secs(),
                describe_lock_holder(&path),
                path.display()
            );
        }
        if !announced && waited >= Duration::from_secs(1) {
            eprintln!("waiting for {} to finish…", describe_lock_holder(&path));
            announced = true;
        }
        std::thread::sleep(pause.min(wait.saturating_sub(waited)));
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

/// Take `.knit/locks/<name>.lock` only when nobody holds it; `None` when someone does.
pub(crate) fn try_named_lock(root: &Path, name: &str) -> Result<Option<KnitLock>> {
    if let Ok(lock) = acquire_lock(root, name, Duration::ZERO) {
        return Ok(Some(lock));
    }
    let path = root.join(".knit/locks").join(format!("{name}.lock"));
    if held_lock_holder(&path)?.is_some() {
        return Ok(None);
    }
    acquire_lock(root, name, Duration::ZERO).map(Some)
}

/// Describe who holds the lock at `path`, or `None` when nobody holds it right now.
pub(crate) fn held_lock_holder(path: &Path) -> Result<Option<String>> {
    let file = match open_lock_file(path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to open {}", path.display()))
        }
    };
    match file.try_lock() {
        Ok(()) if recorded_holder(path).is_some_and(holds_without_file_lock) => {
            Ok(Some(describe_lock_holder(path)))
        }
        Ok(()) => Ok(None),
        Err(fs::TryLockError::WouldBlock) => Ok(Some(describe_lock_holder(path))),
        Err(fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("failed to lock {}", path.display()))
        }
    }
}

fn open_lock_file(path: &Path, create: bool) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Without FILE_SHARE_DELETE an older Knit cannot delete a held lock file.
        options.share_mode(0x1 | 0x2);
    }
    options.open(path)
}

#[cfg(unix)]
fn lock_file_is_current(file: &fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), fs::metadata(path)) {
        (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(windows)]
fn lock_file_is_current(_file: &fs::File, path: &Path) -> bool {
    path.exists()
}

/// The lock file holds the holder's pid and nothing else: Knit versions
/// without file locks read it to tell a live holder from a crashed one.
fn record_lock_holder(mut file: &fs::File) {
    let _ = file.set_len(0);
    let _ = file.write_all(std::process::id().to_string().as_bytes());
}

fn recorded_holder(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether `pid` is another live process, which then holds the lock the old
/// way: a holder with a file lock would have made `try_lock` fail.
#[cfg(unix)]
fn holds_without_file_lock(pid: u32) -> bool {
    if pid == std::process::id() {
        return false;
    }
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Signal 0 only checks that the process exists.
    let exists = unsafe { libc::kill(pid, 0) == 0 };
    exists || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn holds_without_file_lock(_pid: u32) -> bool {
    false
}

fn describe_lock_holder(path: &Path) -> String {
    let Some(pid) = recorded_holder(path) else {
        return "another Knit process".to_string();
    };
    match holder_command(pid) {
        Some(command) => format!("`{command}` (pid {pid})"),
        None => format!("another Knit process (pid {pid})"),
    }
}

#[cfg(unix)]
fn holder_command(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let command = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!command.is_empty()).then_some(command)
}

#[cfg(not(unix))]
fn holder_command(_pid: u32) -> Option<String> {
    None
}

impl Drop for KnitLock {
    fn drop(&mut self) {
        // Removed while still locked, so no later holder can lose its file.
        // Windows cannot remove an open file; there it stays, naming a pid
        // that is gone.
        #[cfg(unix)]
        if lock_file_is_current(&self.file, &self.path) {
            let _ = fs::remove_file(&self.path);
        }
        #[cfg(not(unix))]
        let _ = (&self.file, &self.path);
    }
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let text = through_a_replace(|| fs::read_to_string(path))
        .with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

/// Windows denies access to a file for a moment while another process renames
/// a new version over it; try again instead of failing the command.
fn through_a_replace<T>(mut action: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut attempts = if cfg!(windows) { 50 } else { 1 };
    loop {
        match action() {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied && attempts > 1 => {
                attempts -= 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Write JSON atomically, so a reader never sees a torn artifact.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value).context("failed to serialize JSON")?;
    atomic_write(path, format!("{text}\n").as_bytes(), WriteMode::Shared)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteMode {
    Shared,
    /// Readable and writable by the owner only (0600 on Unix).
    Private,
}

/// Replace `path` with `bytes` through a synced sibling temp file and a rename.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8], mode: WriteMode) -> Result<()> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "knit".to_string());
    let temp_path = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    #[cfg(not(unix))]
    let _ = mode;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if mode == WriteMode::Private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&temp_path).and_then(|mut file| {
        #[cfg(unix)]
        if mode == WriteMode::Private {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(error) = written {
        let _ = fs::remove_file(&temp_path);
        return Err(error).with_context(|| format!("failed to write {}", temp_path.display()));
    }
    // rename replaces the destination on Windows too; a failed rename leaves
    // the previous file in place.
    if let Err(error) = through_a_replace(|| fs::rename(&temp_path, path)) {
        let _ = fs::remove_file(&temp_path);
        return Err(error).with_context(|| format!("failed to write {}", path.display()));
    }
    // The rename is durable only once the directory entry reaches the disk.
    #[cfg(unix)]
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

pub fn find_knit_root(start: &Path) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        if current.join(".knit/config.json").exists() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

pub(crate) fn resolve_bundle_id(
    root: &Path,
    cwd: &Path,
    config: &KnitConfig,
) -> Result<(String, BundleResolutionSource)> {
    if let Some(resolved) = resolve_optional_bundle_id(root, cwd, config)? {
        return Ok(resolved);
    }

    // No fallback is set. Whether that is "make a bundle" or "say which one"
    // depends on what exists: telling a person with four open bundles to
    // create one is wrong advice.
    let open_bundles = open_bundle_ids(root)?;
    match open_bundles.as_slice() {
        [] => match latest_finished_bundle_id(root)? {
            Some(latest) => bail!(
                "No active Knit bundle found. Landed and archived bundles are reached with `--bundle <slug>`; the most recent is `{latest}`: run the same command with `--bundle {latest}`, or start new work with `knit bundle \"feature title\"`."
            ),
            None => {
                bail!("No active Knit bundle found. Run `knit bundle \"feature title\"` first.")
            }
        },
        [only] => bail!(
            "No active Knit bundle is selected. Bundle `{only}` is open: run the same command with `--bundle {only}`, run it from `.knit/worktrees/{only}/<repo>/`, or select it with `knit switch {only} --workspace`."
        ),
        many => bail!(
            "No active Knit bundle is selected and {} bundles are open: {}. Run the same command with `--bundle <bundle>`, or run it from `.knit/worktrees/<bundle>/<repo>/`.",
            many.len(),
            many.join(", ")
        ),
    }
}

pub(crate) fn resolve_optional_bundle_id(
    root: &Path,
    cwd: &Path,
    config: &KnitConfig,
) -> Result<Option<(String, BundleResolutionSource)>> {
    if let Some(bundle_id) = explicit_bundle_override() {
        ensure_bundle_exists(root, &bundle_id)?;
        return Ok(Some((bundle_id, BundleResolutionSource::Explicit)));
    }

    if let Ok(bundle_id) = std::env::var("KNIT_BUNDLE") {
        let bundle_id = bundle_id.trim().to_string();
        if !bundle_id.is_empty() {
            if let Some(cwd_bundle) =
                infer_worktree_bundle(root, cwd).filter(|cwd_bundle| *cwd_bundle != bundle_id)
            {
                bail!(
                    "KNIT_BUNDLE is set to `{bundle_id}`, but the current directory is inside bundle `{cwd_bundle}`'s worktree. Pass `--bundle {cwd_bundle}` (or `--bundle {bundle_id}`) to choose, or unset KNIT_BUNDLE."
                );
            }
            ensure_bundle_exists(root, &bundle_id)?;
            return Ok(Some((bundle_id, BundleResolutionSource::Env)));
        }
    }

    if let Some(bundle_id) = infer_worktree_bundle(root, cwd) {
        ensure_bundle_exists(root, &bundle_id)?;
        return Ok(Some((bundle_id, BundleResolutionSource::Worktree)));
    }

    if let Some(bundle_id) = &config.active_bundle {
        ensure_bundle_exists(root, bundle_id)?;
        return Ok(Some((bundle_id.clone(), BundleResolutionSource::Config)));
    }

    Ok(None)
}

pub fn ensure_workspace_fallback_status_is_unambiguous(active: &ActiveBundle) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    ensure_root_workspace_fallback_is_unambiguous(
        &active.root,
        &cwd,
        &active.bundle.id,
        &active.resolution_source,
        &active.bundle,
        "show status for",
    )
}

fn ensure_root_workspace_fallback_is_unambiguous(
    root: &Path,
    cwd: &Path,
    bundle_id: &str,
    resolution_source: &BundleResolutionSource,
    bundle: &ChangeGroup,
    action: &str,
) -> Result<()> {
    if resolution_source != &BundleResolutionSource::Config || cwd != root {
        return Ok(());
    }
    if bundle.repos.is_empty() {
        return Ok(());
    }

    let open_bundles = open_bundle_ids(root)?;
    if open_bundles.len() <= 1 {
        return Ok(());
    }

    bail!(
        "Refusing to {action} bundle `{bundle_id}` from the workspace root via the shared workspace fallback because multiple open bundles exist: {}. Use the same command with `--bundle {bundle_id}`, run from `.knit/worktrees/{bundle_id}/<repo>/`, or close/archive bundles you are not using.",
        open_bundles.join(", ")
    )
}

fn open_bundle_ids(root: &Path) -> Result<Vec<String>> {
    let dir = root.join(".knit/bundles");
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut ids = Vec::new();
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("failed to read bundle directory {}", dir.display()))?
    {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let bundle: ChangeGroup = read_json(&path)?;
        if is_open_bundle(&bundle) {
            ids.push(bundle.id);
        }
    }
    ids.sort();
    Ok(ids)
}

/// The landed or archived bundle that finished most recently, by its archive
/// time or latest landing.
fn latest_finished_bundle_id(root: &Path) -> Result<Option<String>> {
    let dir = root.join(".knit/bundles");
    if !dir.exists() {
        return Ok(None);
    }

    let mut latest: Option<(String, String)> = None;
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("failed to read bundle directory {}", dir.display()))?
    {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let bundle: ChangeGroup = read_json(&path)?;
        if bundle.state == Some(BundleState::Deleted) || is_open_bundle(&bundle) {
            continue;
        }
        let landed_at = bundle
            .nodes
            .iter()
            .filter(|node| node.node_type == "feature.landed")
            .map(|node| node.created_at.clone())
            .max();
        let Some(finished_at) = bundle.archived_at.clone().max(landed_at) else {
            continue;
        };
        if latest
            .as_ref()
            .is_none_or(|(latest_at, _)| finished_at > *latest_at)
        {
            latest = Some((finished_at, bundle.id));
        }
    }
    Ok(latest.map(|(_, id)| id))
}

/// Whether a bundle artifact is still open (not archived/closed/deleted, and
/// not landed without an open publication). Shared with project bookkeeping.
pub fn bundle_is_open(bundle: &ChangeGroup) -> bool {
    is_open_bundle(bundle)
}

fn is_open_bundle(bundle: &ChangeGroup) -> bool {
    if let Some(BundleState::Archived | BundleState::Closed | BundleState::Deleted) = bundle.state {
        return false;
    }
    let explicitly_open = bundle.state == Some(BundleState::Open);
    if !explicitly_open
        && bundle
            .nodes
            .iter()
            .any(|node| node.node_type == "feature.closed")
    {
        return false;
    }
    let has_landed_node = bundle
        .nodes
        .iter()
        .any(crate::model::is_terminal_landed_node);
    let has_open_publication = bundle.publications.iter().any(|publication| {
        !publication.state.eq_ignore_ascii_case("merged")
            && !publication.state.eq_ignore_ascii_case("closed")
    });
    !has_landed_node || has_open_publication
}

fn ensure_bundle_exists(root: &Path, bundle_id: &str) -> Result<()> {
    if bundle_exists(root, bundle_id) {
        Ok(())
    } else {
        bail!("No Knit bundle named `{bundle_id}` found.")
    }
}

fn acquire_bundle_lock(root: &Path, bundle_id: &str) -> Result<BundleLock> {
    acquire_named_lock(root, bundle_id)
}

type BundleLock = KnitLock;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_atomic_writes_to_one_path_always_leave_a_whole_file() {
        let dir = std::env::temp_dir().join(crate::ids::node_id("atomic-write"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shared.json");
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    for round in 0..25 {
                        let value = serde_json::json!({"writer": writer, "round": round, "pad": "x".repeat(4096)});
                        write_json(path, &value).unwrap();
                        let read: serde_json::Value = read_json(path).unwrap();
                        assert!(read["writer"].is_number());
                    }
                });
            }
        });
        let leftovers = fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
