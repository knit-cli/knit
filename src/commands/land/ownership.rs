//! Who holds a local landing lock, and whether a lock left behind by a
//! process that exited can be proven safe to take over.
//!
//! A lock outlives its process only when that process was killed before it
//! could release it. The owner holds an OS file lock on its `.alive` file for
//! as long as it lives, so "is the owner alive" is "can that file be locked",
//! on every platform and whatever happened to its pid. The owner being gone
//! is not enough to take the lock: a deploy it started may still be running.
//! Every managed step command runs in its own process group, so the owner
//! records each group it starts; a lock is reclaimable once the owner and
//! every recorded group are gone.

use super::v2::{canonical_hash, next_line, strings};
use crate::store::read_json;
use anyhow::bail;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

struct Record {
    path: PathBuf,
    groups: Vec<u32>,
    spawning: usize,
}

impl Record {
    fn persist(&self) -> Result<()> {
        let mut bytes = serde_json::to_vec(&json!({
            "pid": std::process::id(),
            "groups": self.groups,
            "spawning": self.spawning,
        }))?;
        bytes.push(b'\n');
        crate::store::atomic_write(&self.path, &bytes, crate::store::WriteMode::Private)
    }
}

fn records() -> &'static Mutex<Vec<Record>> {
    static RECORDS: OnceLock<Mutex<Vec<Record>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(Vec::new()))
}

fn with_records(f: impl Fn(&mut Record)) -> Result<()> {
    let mut records = records()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for record in records.iter_mut() {
        f(record);
        record.persist()?;
    }
    Ok(())
}

/// The owner record for the locks one landing takes. Dropping it removes the
/// record, so it must be dropped after the locks that name it.
pub(crate) struct Owner {
    path: PathBuf,
    alive: fs::File,
}

impl Owner {
    pub(crate) fn begin(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("owner-{}.json", unique_suffix()));
        let alive_path = path.with_extension("alive");
        let alive = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&alive_path)
            .with_context(|| format!("failed to create {}", alive_path.display()))?;
        alive
            .try_lock()
            .with_context(|| format!("failed to lock {}", alive_path.display()))?;
        let record = Record {
            path: path.clone(),
            groups: Vec::new(),
            spawning: 0,
        };
        record.persist()?;
        records()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(record);
        Ok(Self { path, alive })
    }

    pub(crate) fn file_name(&self) -> String {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string()
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        records()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|record| record.path != self.path);
        let _ = fs::remove_file(&self.path);
        // Removed while still locked, so nobody can find it unlocked.
        let _ = fs::remove_file(self.path.with_extension("alive"));
        let _ = self.alive.unlock();
    }
}

/// Whether the owner whose record is `record` still runs: it holds the OS
/// lock on the record's `.alive` file until it exits, however it exits.
fn owner_alive(record: &Path) -> bool {
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(record.with_extension("alive"))
    else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

/// Called before a managed command is spawned. Until `spawned` records its
/// group, a crash leaves the owner marked as mid-spawn, which no takeover
/// treats as proof of quiescence.
pub(super) fn spawning() -> Result<()> {
    with_records(|record| record.spawning += 1)
}

pub(super) fn spawned(group: Option<u32>) -> Result<()> {
    with_records(|record| {
        record.spawning = record.spawning.saturating_sub(1);
        if let Some(group) = group {
            record.groups.push(group);
        }
    })
}

/// Called once a managed command's group has been terminated and reaped.
pub(super) fn quiesced(group: u32) -> Result<()> {
    with_records(|record| record.groups.retain(|g| *g != group))
}

/// Marks locks whose owner holds an OS lock on its `.alive` file.
pub(crate) const LIVENESS: &str = "owner-file-lock";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Holder {
    /// The owning process is still running.
    Running { pid: u32 },
    /// The owner exited, but something it started may still be running, or
    /// the lock does not say what it started.
    Unverified { pid: Option<u32>, reason: String },
    /// The owner exited and every step process group it recorded is gone.
    Exited { pid: u32 },
}

pub(crate) fn assess(lock: &Path) -> Holder {
    let Ok(text) = fs::read_to_string(lock) else {
        return Holder::Unverified {
            pid: None,
            reason: "the lock cannot be read".into(),
        };
    };
    let text = text.trim();
    if let Ok(pid) = text.parse::<u32>() {
        return Holder::Unverified {
            pid: Some(pid),
            reason: "it was taken by an earlier Knit release, which recorded neither whether it still runs nor the step processes it started".into(),
        };
    }
    let Ok(lock_value) = serde_json::from_str::<Value>(text) else {
        return Holder::Unverified {
            pid: None,
            reason: "the lock does not name its owner".into(),
        };
    };
    let Some(pid) = lock_value["pid"].as_u64().map(|pid| pid as u32) else {
        return Holder::Unverified {
            pid: None,
            reason: "the lock does not name its owner".into(),
        };
    };
    let owner = lock_value["owner"]
        .as_str()
        .and_then(|name| lock.parent().map(|dir| dir.join(name)));
    if lock_value["liveness"] != LIVENESS {
        return Holder::Unverified {
            pid: Some(pid),
            reason: "it was taken by an earlier Knit release, which did not record whether it still runs".into(),
        };
    }
    if owner.as_deref().is_some_and(owner_alive) {
        return Holder::Running { pid };
    }
    let Some(record) = owner
        .as_deref()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return Holder::Unverified {
            pid: Some(pid),
            reason: "its owner record is missing".into(),
        };
    };
    if record["spawning"].as_u64().unwrap_or(0) > 0 {
        return Holder::Unverified {
            pid: Some(pid),
            reason: "it exited while starting a step command".into(),
        };
    }
    let live: Vec<u64> = record["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .filter(|group| group_alive(*group as u32))
        .collect();
    if !live.is_empty() {
        return Holder::Unverified {
            pid: Some(pid),
            reason: format!(
                "step process group(s) {} it started are still running",
                live.iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
    }
    Holder::Exited { pid }
}

/// Remove owner records whose process exited and that no lock names.
pub(crate) fn sweep_owner_records(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    let named: Vec<String> = paths
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
        .filter_map(|path| fs::read_to_string(path).ok())
        .filter_map(|text| serde_json::from_str::<Value>(text.trim()).ok())
        .filter_map(|value| value["owner"].as_str().map(str::to_owned))
        .collect();
    for path in paths {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("owner-")
            || !name.ends_with(".json")
            || named.iter().any(|n| n == name)
            || owner_alive(&path)
        {
            continue;
        }
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("alive"));
    }
}

#[cfg(unix)]
fn group_alive(group: u32) -> bool {
    // EPERM means the group exists but belongs to someone else.
    let result = unsafe { libc::kill(-(group as i32), 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

// Process groups cannot be checked off Unix, so a recorded one counts as running.
#[cfg(not(unix))]
fn group_alive(_group: u32) -> bool {
    true
}

fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{:x}-{nanos:x}-{:x}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("knit-ownership-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn exited_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    fn lock_for(dir: &Path, pid: u32, owner: &str, record: Value) -> PathBuf {
        fs::write(dir.join(owner), record.to_string()).unwrap();
        let lock = dir.join("resource.lock");
        fs::write(
            &lock,
            json!({"pid": pid, "owner": owner, "liveness": LIVENESS}).to_string(),
        )
        .unwrap();
        lock
    }

    #[test]
    fn a_lock_of_a_running_owner_is_held() {
        let dir = dir();
        let owner = Owner::begin(&dir).unwrap();
        let lock = dir.join("resource.lock");
        fs::write(
            &lock,
            json!({"pid": 7, "owner": owner.file_name(), "liveness": LIVENESS}).to_string(),
        )
        .unwrap();
        assert_eq!(assess(&lock), Holder::Running { pid: 7 });
        drop(owner);
        assert_eq!(
            assess(&lock),
            Holder::Unverified {
                pid: Some(7),
                reason: "its owner record is missing".into()
            }
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_owner_record_is_private_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = dir();
        let owner = Owner::begin(&dir).unwrap();
        let record = dir.join(owner.file_name());
        let mode = fs::metadata(&record).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(read_json::<Value>(&record).unwrap()["groups"], json!([]));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        drop(owner);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reused_pid_does_not_keep_a_dead_owners_lock() {
        let dir = dir();
        // The pid now belongs to a live process (this one), but the owner
        // that took the lock holds nothing any more.
        let lock = lock_for(
            &dir,
            std::process::id(),
            "owner-a.json",
            json!({"groups": [], "spawning": 0}),
        );
        assert_eq!(
            assess(&lock),
            Holder::Exited {
                pid: std::process::id()
            }
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_exited_owner_with_no_live_groups_can_be_taken_over() {
        let dir = dir();
        let pid = exited_pid();
        let group = exited_pid();
        let lock = lock_for(
            &dir,
            pid,
            "owner-b.json",
            json!({"groups": [group], "spawning": 0}),
        );
        assert_eq!(assess(&lock), Holder::Exited { pid });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_step_group_that_outlived_its_owner_keeps_the_lock() {
        use std::os::unix::process::CommandExt;
        let dir = dir();
        let mut step = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let lock = lock_for(
            &dir,
            exited_pid(),
            "owner-c.json",
            json!({"groups": [step.id()], "spawning": 0}),
        );
        let holder = assess(&lock);
        step.kill().unwrap();
        step.wait().unwrap();
        assert!(
            matches!(&holder, Holder::Unverified { reason, .. } if reason.contains("still running")),
            "{holder:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_crash_mid_spawn_or_a_bare_pid_cannot_be_verified() {
        let dir = dir();
        let pid = exited_pid();
        let lock = lock_for(
            &dir,
            pid,
            "owner-d.json",
            json!({"groups": [], "spawning": 1}),
        );
        assert!(matches!(assess(&lock), Holder::Unverified { .. }));
        fs::write(&lock, format!("{pid}\n")).unwrap();
        assert!(matches!(
            assess(&lock),
            Holder::Unverified { pid: Some(p), .. } if p == pid
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sweeping_keeps_records_that_a_lock_still_names() {
        let dir = dir();
        let pid = exited_pid();
        let lock = lock_for(
            &dir,
            pid,
            "owner-e.json",
            json!({"pid": pid, "groups": [], "spawning": 0}),
        );
        fs::write(
            dir.join("owner-f.json"),
            json!({"pid": pid, "groups": [], "spawning": 0}).to_string(),
        )
        .unwrap();
        sweep_owner_records(&dir);
        assert!(dir.join("owner-e.json").exists());
        assert!(!dir.join("owner-f.json").exists());
        fs::remove_file(lock).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
}

/// Local ownership locks and latest-run generations live in the user's Knit
/// config directory. The OS temp directory is cleaned behind Knit's back, which
/// would drop a crash-surviving lock or an unresolved generation, and a shared
/// `/tmp` folder is writable only by the user who created it. Unit tests run
/// landings in-process and must not write into the developer's real config.
pub(super) fn ownership_dir() -> Result<PathBuf> {
    if cfg!(test) {
        return Ok(std::env::temp_dir().join("knit-test-landing-ownership"));
    }
    Ok(crate::store::global_config_path()?
        .parent()
        .context("global config has no parent directory")?
        .join("landing-ownership"))
}

/// Where earlier Knit releases kept these records. A landing still
/// running under such a release, or the unresolved generation it left behind,
/// keeps blocking after an upgrade.
pub(super) fn legacy_ownership_dir() -> PathBuf {
    std::env::temp_dir().join("knit-landing-ownership")
}

pub(super) fn owned_error(path: &Path) -> String {
    format!(
        "landing resource is owned; reconcile and verify process quiescence before removing {}",
        path.display()
    )
}

pub(super) fn held_error(path: &Path, holder: &Holder) -> String {
    match holder {
        Holder::Running { pid } => format!(
            "landing resource is owned by running process {pid}; wait for it to finish ({})",
            path.display()
        ),
        Holder::Unverified { pid, reason } => format!(
            "landing resource is owned by {}, and Knit cannot verify that nothing it started is still running: {reason}. Once you have checked, release its locks with `knit land unlock --confirm-quiescent` ({})",
            pid.map_or_else(|| "a process".to_string(), |pid| format!("process {pid}")),
            path.display()
        ),
        Holder::Exited { .. } => owned_error(path),
    }
}

/// Ownership locks intentionally survive a crash. A dead parent does not prove
/// its external effects or children quiesced, so a lock is only taken over
/// when its owner record shows that every step process group is gone too.
pub(super) struct Lock(PathBuf);
impl Lock {
    fn acquire(key: &str, owner: &Owner) -> Result<Self> {
        let name = lock_name(key);
        let legacy = legacy_ownership_dir().join(&name);
        if legacy.exists() {
            bail!(owned_error(&legacy));
        }
        let dir = ownership_dir()?;
        fs::create_dir_all(&dir)?;
        let path = dir.join(name);
        let contents = json!({"pid": std::process::id(), "key": key, "owner": owner.file_name(), "liveness": LIVENESS});
        let mut f = match create_lock(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let assessed = fs::read(&path).unwrap_or_default();
                let holder = assess(&path);
                let Holder::Exited { pid } = holder else {
                    bail!(held_error(&path, &holder));
                };
                // Another landing may have taken the stale lock over since.
                if fs::read(&path).unwrap_or_default() != assessed {
                    bail!(owned_error(&path));
                }
                fs::remove_file(&path).with_context(|| owned_error(&path))?;
                crate::human!(
                    "Took over the landing lock for {key}: process {pid} exited and no step it started is still running."
                );
                create_lock(&path).with_context(|| owned_error(&path))?
            }
            Err(error) => return Err(error).with_context(|| owned_error(&path)),
        };
        writeln!(f, "{contents}")?;
        f.sync_all()?;
        Ok(Self(path))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn create_lock(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Locks for one landing and the owner record they name. Fields drop in
/// order, so the locks are released before their owner record disappears.
pub(super) struct Ownership {
    _locks: Vec<Lock>,
    _owner: Owner,
}

/// List the local landing locks and release the ones whose owner exited.
/// Verified locks go without asking; a lock Knit cannot verify goes only when
/// the operator confirms nothing its owner started is still running. A lock
/// held by a running process is never touched.
pub fn unlock(confirm_quiescent: bool) -> Result<()> {
    let dir = ownership_dir()?;
    let entries: Vec<PathBuf> = [dir.clone(), legacy_ownership_dir()]
        .iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    let mut locks: Vec<PathBuf> = entries
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
        .cloned()
        .collect();
    locks.sort();
    let mut generations: Vec<(PathBuf, Value)> = entries
        .iter()
        .filter(|path| path.to_string_lossy().ends_with(".generation.json"))
        .filter_map(|path| Some((path.clone(), read_json::<Value>(path).ok()?)))
        .filter(|(_, record)| record["quiescent"] == false)
        .collect();
    generations.sort_by(|a, b| a.0.cmp(&b.0));
    if locks.is_empty() && generations.is_empty() {
        println!("No landing locks are held, and no landing run has unresolved effects.");
        return Ok(());
    }
    release_generations(&generations, confirm_quiescent)?;
    if locks.is_empty() {
        return Ok(());
    }
    println!("Landing locks in {}:", dir.display());
    let (mut released, mut kept) = (0usize, 0usize);
    for path in &locks {
        let key = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(text.trim()).ok())
            .and_then(|value| value["key"].as_str().map(str::to_owned))
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let holder = assess(path);
        let release = match &holder {
            Holder::Running { pid } => {
                println!("held      {key}: process {pid} is running");
                false
            }
            Holder::Exited { pid } => {
                println!("released  {key}: process {pid} exited and no step it started is running");
                true
            }
            Holder::Unverified { pid, reason } if confirm_quiescent && pid.is_some() => {
                println!(
                    "released  {key}: process {} exited; {reason} (confirmed quiescent)",
                    pid.unwrap_or_default()
                );
                true
            }
            Holder::Unverified { pid, reason } => {
                let owner =
                    pid.map_or_else(|| "its owner".to_string(), |pid| format!("process {pid}"));
                println!("unverified {key}: {owner}; {reason}");
                false
            }
        };
        if release {
            fs::remove_file(path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            released += 1;
        } else {
            kept += 1;
        }
    }
    sweep_owner_records(&dir);
    println!("Released {released} lock(s); {kept} still held.");
    if !confirm_quiescent
        && locks.iter().any(|path| {
            path.exists() && matches!(assess(path), Holder::Unverified { pid: Some(_), .. })
        })
    {
        println!("Once you have checked that nothing those processes started is still running, run `knit land unlock --confirm-quiescent`.");
    }
    Ok(())
}

/// Report landing runs whose effects are unresolved. A run file decides its
/// own state, so only records whose run cannot be found are released, and
/// only when the operator confirms nothing they started still runs.
pub(super) fn release_generations(
    generations: &[(PathBuf, Value)],
    confirm_quiescent: bool,
) -> Result<()> {
    if generations.is_empty() {
        return Ok(());
    }
    println!("Landing runs with unresolved effects:");
    let mut waiting = false;
    for (path, record) in generations {
        let id = record["runId"].as_str().unwrap_or("an earlier run");
        let run_path = record["runPath"].as_str().map(PathBuf::from);
        if let Some(run) = run_path
            .as_deref()
            .and_then(|run_path| read_json::<Value>(run_path).ok())
        {
            let run_path = run_path.unwrap_or_default();
            println!(
                "unresolved run {id} in {}: {}",
                record["workspace"].as_str().unwrap_or_default(),
                next_line(&run, &run_path)
            );
            continue;
        }
        let what = match &run_path {
            Some(run_path) => format!("its run file {} is gone", run_path.display()),
            None => {
                "it was recorded by an earlier Knit release that did not say where it ran".into()
            }
        };
        if confirm_quiescent {
            fs::remove_file(path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            println!("released  run {id}: {what} (confirmed quiescent)");
        } else {
            println!("unresolved run {id}: {what}");
            waiting = true;
        }
    }
    if waiting {
        println!("If those runs are finished elsewhere, or nothing they started is still running, release them with `knit land unlock --confirm-quiescent`.");
    }
    Ok(())
}

/// The exclusion domain of a landing: its project in this workspace, or its
/// bundle when the plan has no project.
pub(super) fn landing_scope(plan: &Value, workspace: &Path) -> String {
    let workspace = dunce::canonicalize(workspace).unwrap_or_else(|_| workspace.into());
    match plan["sourceProjectId"].as_str() {
        Some(project) => format!("{}#project:{project}", workspace.display()),
        None => format!(
            "{}#bundle:{}",
            workspace.display(),
            plan["bundleId"].as_str().unwrap_or_default()
        ),
    }
}

/// The domain earlier releases used, shared by every workspace on the machine.
pub(super) fn legacy_scope(plan: &Value) -> &str {
    plan["sourceProjectId"].as_str().unwrap_or("local")
}

pub(super) fn lock_name(key: &str) -> String {
    format!("{}.lock", canonical_hash(&json!(key)))
}

pub(super) fn generation_name(scope: &str) -> String {
    format!("{}.generation.json", canonical_hash(&json!(scope)))
}

/// Generation records earlier releases wrote for this plan's domain.
pub(super) fn legacy_generations(plan: &Value) -> Result<Vec<PathBuf>> {
    let name = generation_name(legacy_scope(plan));
    Ok(vec![
        ownership_dir()?.join(&name),
        legacy_ownership_dir().join(name),
    ])
}

/// Why a new landing cannot start while `record` is unresolved, ending with
/// the command that resolves it.
pub(super) fn unresolved_generation(file: &Path, record: &Value, workspace: &Path) -> String {
    let id = record["runId"].as_str().unwrap_or("an earlier run");
    if let Some(run_path) = record["runPath"].as_str().map(PathBuf::from) {
        let place = record["workspace"].as_str().unwrap_or_default();
        return match read_json::<Value>(&run_path) {
            Ok(run) => format!(
                "Landing run {id} in {place} has unresolved effects ({}); finish it before another landing of the same scope starts. Run this in {place}:\n{}",
                run_path.display(),
                next_line(&run, &run_path)
            ),
            Err(_) => format!(
                "Landing run {id} has unresolved effects, but its run file {} cannot be read.\nNext: once you have checked that nothing it started is still running, release it with `knit land unlock --confirm-quiescent`.",
                run_path.display()
            ),
        };
    }
    let found = fs::read_dir(workspace.join(".knit/land-runs"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| read_json::<Value>(path).is_ok_and(|run| run["id"] == id));
    match found.and_then(|path| read_json::<Value>(&path).ok().map(|run| (path, run))) {
        Some((path, run)) => format!(
            "Landing run {id}, started by an earlier Knit release, has unresolved effects ({}).\n{}",
            file.display(),
            next_line(&run, &path)
        ),
        None => format!(
            "Landing run {id}, started by an earlier Knit release in a workspace it did not record, has unresolved effects ({}), and its run file is not in this workspace.\nNext: resume it with `knit land resume` in the workspace where it ran; if that is gone, check that nothing it started is still running and release it with `knit land unlock --confirm-quiescent`.",
            file.display()
        ),
    }
}

pub(super) fn lock_resources(
    plan: &Value,
    roots: &BTreeMap<String, PathBuf>,
    scope: &str,
) -> Result<Ownership> {
    // Aliased lanes and target branches can deploy the same service. Until a
    // recipe proves disjoint resources, ownership is conservatively project-wide.
    let mut keys = BTreeSet::from([format!("project:{scope}")]);
    // A landing an earlier release still runs, or left behind, holds the
    // domain under its old name.
    let legacy = lock_name(&format!("project:{}", legacy_scope(plan)));
    if legacy_ownership_dir().join(&legacy).exists() {
        bail!(owned_error(&legacy_ownership_dir().join(&legacy)));
    }
    let earlier = ownership_dir()?.join(&legacy);
    if earlier.exists() {
        let holder = assess(&earlier);
        if !matches!(holder, Holder::Exited { .. }) {
            bail!(held_error(&earlier, &holder));
        }
    }
    for root in roots.values() {
        keys.insert(format!("checkout:{}", root.canonicalize()?.display()));
    }
    for s in plan["steps"].as_array().context("steps required")? {
        for l in strings(&s["locks"]) {
            keys.insert(format!("resource:{l}"));
        }
    }
    let dir = ownership_dir()?;
    let owner = Owner::begin(&dir)?;
    let locks = keys
        .iter()
        .map(|k| Lock::acquire(k, &owner))
        .collect::<Result<Vec<_>>>()?;
    sweep_owner_records(&dir);
    Ok(Ownership {
        _locks: locks,
        _owner: owner,
    })
}
