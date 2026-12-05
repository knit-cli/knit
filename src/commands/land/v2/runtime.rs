use super::super::ownership::{Holder, Owner};
use super::graph::{canonical_hash, compile, effect, recovery, strings, validation};
use crate::store::read_json;
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

type Roots = BTreeMap<String, PathBuf>;

pub(super) fn unique_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{prefix}-{:x}-{nanos:x}-{:x}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

/// Local ownership locks and latest-run generations live in the user's Knit
/// config directory. The OS temp directory is cleaned behind Knit's back, which
/// would drop a crash-surviving lock or an unresolved generation, and a shared
/// `/tmp` folder is writable only by the user who created it. Unit tests run
/// landings in-process and must not write into the developer's real config.
fn ownership_dir() -> Result<PathBuf> {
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
fn legacy_ownership_dir() -> PathBuf {
    std::env::temp_dir().join("knit-landing-ownership")
}

fn owned_error(path: &Path) -> String {
    format!(
        "landing resource is owned; reconcile and verify process quiescence before removing {}",
        path.display()
    )
}

fn held_error(path: &Path, holder: &Holder) -> String {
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
struct Lock(PathBuf);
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
        let contents = json!({"pid": std::process::id(), "key": key, "owner": owner.file_name(), "liveness": super::super::ownership::LIVENESS});
        let mut f = match create_lock(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let assessed = fs::read(&path).unwrap_or_default();
                let holder = super::super::ownership::assess(&path);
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

fn create_lock(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Locks for one landing and the owner record they name. Fields drop in
/// order, so the locks are released before their owner record disappears.
struct Ownership {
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
        let holder = super::super::ownership::assess(path);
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
    super::super::ownership::sweep_owner_records(&dir);
    println!("Released {released} lock(s); {kept} still held.");
    if !confirm_quiescent
        && locks.iter().any(|path| {
            path.exists()
                && matches!(
                    super::super::ownership::assess(path),
                    Holder::Unverified { pid: Some(_), .. }
                )
        })
    {
        println!("Once you have checked that nothing those processes started is still running, run `knit land unlock --confirm-quiescent`.");
    }
    Ok(())
}

/// Report landing runs whose effects are unresolved. A run file decides its
/// own state, so only records whose run cannot be found are released, and
/// only when the operator confirms nothing they started still runs.
fn release_generations(generations: &[(PathBuf, Value)], confirm_quiescent: bool) -> Result<()> {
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

pub(super) fn durable(path: &Path, value: &Value) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = path.with_extension(format!("{}.tmp", unique_id("write")));
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&temp)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    // Close our writer before Windows replaces the destination. std::fs::rename
    // uses MoveFileExW(REPLACE_EXISTING); never delete the durable old receipt.
    drop(file);
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error)
            .with_context(|| format!("failed to replace landing receipt {}", path.display()));
    }
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

struct Journal {
    value: Mutex<Value>,
    path: PathBuf,
    bundle: Mutex<Value>,
    bundle_out: PathBuf,
    workspace: PathBuf,
    pins: Mutex<()>,
    no_cache: bool,
    /// The merge and gate receipts the bundle file was last written from.
    sources: Mutex<Value>,
}
impl Journal {
    fn edit(&self, f: impl FnOnce(&mut Value)) -> Result<()> {
        let mut r = self.value.lock().unwrap();
        f(&mut r);
        r["updatedAt"] = json!(now_iso());
        durable(&self.path, &r)?;
        let receipts = source_receipts(&r);
        let mut written = self.sources.lock().unwrap();
        if *written != receipts {
            self.persist_sources(&r)?;
            *written = receipts;
        }
        Ok(())
    }
    fn persist_sources(&self, run: &Value) -> Result<()> {
        let mut bundle = self.bundle.lock().unwrap();
        let mut typed: crate::model::ChangeGroup = serde_json::from_value(bundle.clone())?;
        let run_id = run["id"].as_str().context("run id required")?;
        for s in run["steps"].as_array().context("run steps required")? {
            if s["type"] == "await_update"
                && s["status"] == "succeeded"
                && s["output"]["observation"].is_object()
            {
                let node_id = format!("gate-{}", canonical_hash(&json!([run_id, s["id"]])));
                if !typed.nodes.iter().any(|node| node.id == node_id) {
                    let change: crate::model::RepoChange =
                        serde_json::from_value(s["output"]["observation"].clone())?;
                    typed.nodes.push(crate::model::BundleNode::git_observed(
                        node_id,
                        now_iso(),
                        vec![change],
                    ));
                    if let Some(repo) = typed
                        .repos
                        .iter_mut()
                        .find(|repo| Some(repo.id.as_str()) == s["repoId"].as_str())
                    {
                        repo.head_sha = s["output"]["revision"].as_str().map(str::to_owned);
                    }
                }
            }
            if s["type"] == "merge_pr" {
                if let Some(base) = s["reviewBefore"]["targetBranch"].as_str() {
                    for publication in &mut typed.publications {
                        if Some(publication.repo_id.as_str()) == s["repoId"].as_str() {
                            publication.base_branch = base.to_owned();
                        }
                    }
                }
            }
            if !matches!(s["type"].as_str(), Some("merge_pr" | "merge_branch"))
                || !matches!(
                    s["attribution"].as_str(),
                    Some("performed" | "already_satisfied")
                )
            {
                continue;
            }
            let repo = s["repoId"].as_str().context("merge repo required")?;
            let node_id = format!("receipt-{}", canonical_hash(&json!([run_id, s["id"]])));
            if typed.nodes.iter().any(|n| n.id == node_id) {
                continue;
            }
            if let Some(branch) = s["output"]["targetBranch"].as_str() {
                typed.nodes.push(crate::model::BundleNode::branch_landed(
                    node_id,
                    now_iso(),
                    repo.into(),
                    branch.into(),
                    s["output"]["source"].as_str().map(str::to_owned),
                    run_id.into(),
                    run["plan"]["lane"].as_str().map(str::to_owned),
                ));
            }
            if s["type"] == "merge_pr" {
                for publication in &mut typed.publications {
                    if publication.repo_id == repo {
                        publication.state = "MERGED".into();
                        publication.updated_at = now_iso();
                        if let Some(branch) = s["output"]["targetBranch"].as_str() {
                            publication.base_branch = branch.into();
                        }
                    }
                }
            }
        }
        typed.head_node_id = typed.nodes.last().map(|n| n.id.clone());
        *bundle = crate::model::preserve_bundle_extensions(&bundle, serde_json::to_value(typed)?)?;
        durable(&self.bundle_out, &bundle)
    }
    fn snapshot(&self) -> Value {
        self.value.lock().unwrap().clone()
    }
    fn step(&self, id: &str) -> Value {
        self.snapshot()["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap()
            .clone()
    }
    fn edit_step(&self, id: &str, f: impl FnOnce(&mut Value)) -> Result<()> {
        self.edit(|r| {
            let s = r["steps"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|s| s["id"] == id)
                .unwrap();
            f(s)
        })
    }
}

/// The parts of a run that `Journal::persist_sources` writes into the bundle.
fn source_receipts(run: &Value) -> Value {
    run["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| {
            matches!(
                s["type"].as_str(),
                Some("await_update" | "merge_pr" | "merge_branch")
            )
        })
        .map(|s| {
            json!([
                s["id"],
                s["status"],
                s["attribution"],
                s["output"],
                s["reviewBefore"]["targetBranch"]
            ])
        })
        .collect()
}

fn absolute(p: &Path) -> Result<PathBuf> {
    Ok(if p.is_absolute() {
        p.into()
    } else {
        std::env::current_dir()?.join(p)
    })
}
fn roots_from_file(path: Option<&Path>) -> Result<Roots> {
    path.map(read_json)
        .transpose()
        .map(Option::unwrap_or_default)
}
fn cwd(step: &Value, spec: &Value, roots: &Roots) -> Result<PathBuf> {
    let repo = step["repoId"]
        .as_str()
        .context("command needs repoId and runner repo-root binding")?;
    let root = roots
        .get(repo)
        .with_context(|| format!("missing repo-root binding for {repo}"))?;
    let sub = spec["cwd"].as_str().or(step["cwd"].as_str()).unwrap_or(".");
    let result = dunce::canonicalize(root.join(sub))
        .with_context(|| format!("cwd unavailable for {}", step["id"]))?;
    if !result.starts_with(dunce::canonicalize(root)?) {
        bail!("cwd escapes runner checkout");
    }
    Ok(result)
}
pub(super) fn command_path(step: &Value, spec: &Value, dir: &Path) -> Result<PathBuf> {
    let name = spec["command"][0]
        .as_str()
        .context("command argv required")?;
    let child_path = [&spec["env"], &step["env"]].into_iter().find_map(|env| {
        env.as_object()?
            .iter()
            .find(|(key, _)| {
                if cfg!(windows) {
                    key.eq_ignore_ascii_case("PATH")
                } else {
                    key.as_str() == "PATH"
                }
            })
            .and_then(|(_, value)| value.as_str())
            .map(std::ffi::OsString::from)
    });
    let parent_path = std::env::var_os("PATH").unwrap_or_default();
    let explicit =
        name.contains('/') || cfg!(windows) && (name.contains('\\') || name.contains(':'));
    let mut candidates = Vec::new();
    if explicit {
        let path = dir.join(name);
        #[cfg(windows)]
        if !name.to_ascii_lowercase().ends_with(".exe") {
            let mut exe = path.as_os_str().to_owned();
            exe.push(".exe");
            candidates.push(PathBuf::from(exe));
        }
        candidates.push(path);
    } else {
        let mut directories = Vec::new();
        #[cfg(windows)]
        {
            // Rust Command searches child PATH, application/system directories,
            // then parent PATH. Only .exe is inferred (not shell PATHEXT).
            if let Some(path) = &child_path {
                directories
                    .extend(std::env::split_paths(path).filter(|p| !p.as_os_str().is_empty()));
            }
            if let Some(parent) = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
            {
                directories.push(parent);
            }
            if let Some(windows) = std::env::var_os("SystemRoot") {
                let windows = PathBuf::from(windows);
                directories.push(windows.join("System32"));
                directories.push(windows);
            }
            directories
                .extend(std::env::split_paths(&parent_path).filter(|p| !p.as_os_str().is_empty()));
        }
        #[cfg(not(windows))]
        directories.extend(std::env::split_paths(
            child_path.as_ref().unwrap_or(&parent_path),
        ));
        for directory in directories {
            let candidate = dir.join(directory).join(name);
            #[cfg(windows)]
            let candidate = if name.contains('.') {
                candidate
            } else {
                candidate.with_extension("exe")
            };
            candidates.push(candidate);
        }
    }
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if path.metadata()?.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        return Ok(path);
    }
    bail!("runner missing executable {name} in {}", dir.display())
}
fn executable(step: &Value, spec: &Value, dir: &Path) -> Result<()> {
    command_path(step, spec, dir).map(|_| ())
}

fn preflight(
    plan: &Value,
    steps: &[Value],
    roots: &Roots,
    bundle: &Value,
    skip_checks: bool,
    existing: Option<&Value>,
) -> Result<()> {
    // Required checks must speak for the sources actually being integrated;
    // see effective_required_checks_bundle.
    let effective_bundle = super::mergeability::effective_required_checks_bundle(plan, bundle);
    let check_bundle = crate::store::ActiveBundle::unlocked(
        std::env::current_dir()?,
        PathBuf::new(),
        serde_json::from_value(effective_bundle)?,
    );
    if !skip_checks {
        super::super::validate::preflight_required_checks(
            &check_bundle,
            &strings(&plan["requireChecks"]),
            false,
        )?;
    }
    for (repo, root) in roots {
        if let Some(pin) = plan["bundleHeads"][repo].as_str() {
            // Source-only runners may not yet have the fork's feature object.
            if git(root, &["cat-file", "-e", &format!("{pin}^{{commit}}")]).is_err() {
                let remote = super::mergeability::bundle_remote(bundle, repo, None, true);
                git(root, &["fetch", "--no-tags", remote, pin])?;
            }
            // Verify object availability without switching or modifying the checkout.
            let resolved = git(root, &["rev-parse", &format!("{pin}^{{commit}}")])?;
            if resolved != pin {
                bail!("{repo}: source pin is not an exact commit SHA");
            }
        }
    }
    let mut suffixes = BTreeSet::new();
    for repo in roots.keys() {
        let suffix: String = repo
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        if !suffixes.insert(suffix) {
            bail!("repo IDs collide in canonical KNIT_CHECKOUT bindings");
        }
    }
    for root in roots.values() {
        if !root.is_absolute() || !root.is_dir() {
            bail!("repo roots must be existing absolute paths");
        }
    }
    if let Some(caps) = plan.get("requiredCapabilities") {
        for cap in strings(caps) {
            if ![
                "commands",
                "recovery",
                "workflow",
                "wave-v1",
                "source-merges",
                "repository-sequence",
                "mergeability-preflight",
                "integration-sources",
                super::branch_checkout::CAPABILITY,
                super::gates::CAPABILITY,
            ]
            .contains(&cap.as_str())
            {
                bail!("runner lacks capability {cap}");
            }
        }
    }
    super::branch_checkout::preflight(steps, roots, bundle, plan)?;
    // Branch merges are authored locally with the git-config identity.
    crate::author::require_identity(
        steps
            .iter()
            .filter(|step| step["type"] == "merge_branch")
            .filter_map(|step| step["repoId"].as_str())
            .filter_map(|repo| roots.get(repo).map(|root| (repo, root))),
    )?;
    for step in steps {
        if matches!(step["type"].as_str(), Some("merge_pr" | "merge_branch"))
            && !step["repoId"]
                .as_str()
                .is_some_and(|id| roots.contains_key(id))
        {
            bail!("source mutation requires a repo-root binding for before-state capture and exact merge pins");
        }
        if matches!(step["type"].as_str(), Some("run" | "deploy"))
            && step["deploymentMode"] != "push"
        {
            executable(step, step, &cwd(step, step, roots)?)?;
            let r = recovery(step);
            if r["mode"] == "command" {
                for spec in [&r["capture"], &r, &r["verify"]] {
                    executable(step, spec, &cwd(step, spec, roots)?)?;
                }
                if let Some(p) = r.get("probe") {
                    executable(step, p, &cwd(step, p, roots)?)?;
                }
            }
        } else if step["type"] == "manual" {
            let r = recovery(step);
            if r["mode"] == "command" {
                for spec in [&r["capture"], &r, &r["verify"]] {
                    executable(step, spec, &cwd(step, spec, roots)?)?;
                }
                if let Some(probe) = r.get("probe") {
                    executable(step, probe, &cwd(step, probe, roots)?)?;
                }
            }
        }
    }
    let reviews: Vec<&Value> = steps
        .iter()
        .filter(|step| matches!(step["type"].as_str(), Some("merge_pr" | "wait_checks")))
        .collect();
    super::super::in_order(&reviews, crate::parallel::forge_jobs()?, |step| {
        preflight_review(step, plan, bundle, roots, existing)
    })
    .into_iter()
    .collect()
}

/// The live review reads of one merge or check-wait step's preflight.
fn preflight_review(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    existing: Option<&Value>,
) -> Result<()> {
    let typed: crate::model::ChangeGroup = serde_json::from_value(bundle.clone())?;
    let id = step["repoId"].as_str().context("repoId required")?;
    let repo = typed
        .repos
        .iter()
        .find(|r| r.id == id)
        .context("unknown repo")?;
    let forge = crate::providers::for_repo(repo)?;
    let mut target = provider_target(
        roots,
        forge.as_ref(),
        repo,
        crate::providers::publication_for_repo(&typed, &repo.id)
            .map(|p| p.base_branch.as_str())
            .unwrap_or(&repo.base_branch),
    )?;
    gate_merge_target(plan, step, repo, forge.as_ref(), &mut target)?;
    restore_gated_target_base(plan, existing, id, &mut target);
    if super::gates::gated_repos(plan).contains(id) {
        // Before acceptance the gate owns SHA validation. Contribution
        // adapters still validate repository, branch and base identity.
        let accepted = existing.and_then(|run| accepted_gate_pin(run, id));
        target.verify_head = accepted.is_some();
        if let (Some(identity), Some(pin)) = (target.contribution.as_mut(), accepted) {
            identity.sha = pin;
        }
    }
    // Maintainers may rebase or squash the branch before they merge it.
    // Knit merges nothing here, so only the review's identity must match.
    if super::gates::upstream_merge(step) {
        target.verify_head = false;
    }
    if existing.is_some_and(|run| {
        run["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s["type"] == "await_update" && s["repoId"] == id && s["status"] == "succeeded")
    }) {
        let root = roots.get(id).context("update gate needs a checkout")?;
        let local = update_git(root, &["rev-parse", "HEAD"])?;
        let pin = plan["bundleHeads"][id]
            .as_str()
            .context("accepted update pin required")?;
        update_changes(root, local.trim(), pin)
            .context("local checkout changed after the update gate accepted its head")?;
    }
    let pub_ = crate::providers::publication_for_repo(&typed, id).context("missing publication")?;
    let pr = forge.view(&target, &pub_.url)?;
    gated_review_identity(plan, repo, pub_, &pr, existing)?;
    if super::gates::upstream_merge(step) {
        if !super::super::state_is_merged(&pr) && pr.state.as_deref() != Some("OPEN") {
            bail!("{id}: PR #{} was closed without being merged", pr.number);
        }
    } else if !super::super::state_is_merged(&pr) {
        let pr = crate::providers::settle_mergeability(
            forge.as_ref(),
            &target,
            &pub_.url,
            id,
            pr.clone(),
        )?;
        super::super::ensure_open_and_ready(id, &pr)?;
    }
    // A gated repository's head legitimately moves when its update
    // lands; the gate verifies it and the merge is pinned to it.
    if let Some(pin) = plan["bundleHeads"][id].as_str().filter(|_| {
        !super::gates::upstream_merge(step)
            && (!super::gates::gated_repos(plan).contains(id)
                || existing.is_some_and(|run| {
                    run["steps"].as_array().is_some_and(|steps| {
                        steps.iter().any(|s| {
                            s["type"] == "await_update"
                                && s["repoId"] == id
                                && s["status"] == "succeeded"
                        })
                    })
                }))
    }) {
        if pr.head_ref_oid.as_deref().is_some_and(|head| head != pin) {
            bail!("{id}: live review head differs from reviewed plan");
        }
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    crate::git::git_output(root, args).map(|output| output.trim().into())
}

/// Isolated commands use immutable revisions. Explicit branch commands use
/// the registered checkout and record its observed HEAD without pinning it.
fn pinned_roots(step: &Value, roots: &Roots, journal: &Journal, phase: &str) -> Result<Roots> {
    let id = step["id"].as_str().unwrap();
    let _pin_guard = journal.pins.lock().unwrap();
    let record = journal.step(id);
    let snapshot = journal.snapshot();
    let (steps, _) = compile(&snapshot["plan"])?;
    fn visit(id: &str, steps: &[Value], all: &mut BTreeSet<String>) {
        if !all.insert(id.into()) {
            return;
        }
        if let Some(s) = steps.iter().find(|s| s["id"] == id) {
            for n in strings(&s["needs"]) {
                visit(&n, steps, all);
            }
        }
    }
    let mut ancestors = BTreeSet::new();
    for n in strings(&step["needs"]) {
        visit(&n, &steps, &mut ancestors);
    }
    let mut revisions = record["sourceRevisions"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    if revisions.is_empty() {
        for ancestor in ancestors {
            let producer = steps.iter().find(|s| s["id"] == ancestor).unwrap();
            if matches!(producer["type"].as_str(), Some("merge_pr" | "merge_branch")) {
                // Sequence ordering alone does not make another repository
                // an input to a command running in its own branch checkout.
                if super::branch_checkout::enabled(step)
                    && producer["repoId"] != step["repoId"]
                    && !strings(&step["sourceRepos"])
                        .iter()
                        .any(|r| producer["repoId"] == *r)
                {
                    continue;
                }
                let prior = journal.step(&ancestor);
                let revision = prior["output"]["revision"].as_str().context(
                    "required merge did not produce a pinned revision; supply repo roots",
                )?;
                revisions.insert(producer["repoId"].as_str().unwrap().into(), json!(revision));
            }
        }
        if let Some(branch) = step["checkout"]["branch"].as_str() {
            let repo = step["repoId"]
                .as_str()
                .context("checkout repoId required")?;
            if !revisions.contains_key(repo) {
                let root = roots.get(repo).context("checkout binding missing")?;
                let routed = super::branch_checkout::routed_step(
                    step,
                    &snapshot["plan"],
                    &snapshot["sourceBundle"],
                );
                let remote = routed["checkout"]["remote"].as_str().unwrap_or("origin");
                git(root, &["fetch", "--no-tags", remote, branch])?;
                revisions.insert(repo.into(), json!(git(root, &["rev-parse", "FETCH_HEAD"])?));
            }
        }
        if let Some(repo) = step["repoId"].as_str() {
            if !revisions.contains_key(repo) {
                // A new command follows an accepted gate rather than another
                // step's older pin. Its own receipt and authored/merge sources
                // have already taken precedence above.
                let accepted = accepted_gate_pin(&snapshot, repo);
                let previous = snapshot["steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|s| s["sourceRevisions"][repo].as_str());
                let fallback = effective_pin(&snapshot["plan"], journal, repo);
                if let Some(rev) = accepted.as_deref().or(previous).or(fallback.as_deref()) {
                    revisions.insert(repo.into(), json!(rev));
                }
            }
        }
        if let Some(repo) = step["repoId"].as_str() {
            if !revisions.contains_key(repo) {
                if let Some(branch) = snapshot["plan"]["recipeBases"][repo].as_str() {
                    let root = roots.get(repo).context("consumer binding required")?;
                    git(
                        root,
                        &[
                            "fetch",
                            "--no-tags",
                            super::mergeability::recorded_remote(
                                &snapshot["plan"]["repositoryIdentities"][&repo],
                                Some(branch),
                                false,
                            ),
                            branch,
                        ],
                    )?;
                    revisions.insert(repo.into(), json!(git(root, &["rev-parse", "FETCH_HEAD"])?));
                }
            }
        }
        for repo in strings(&step["sourceRepos"]) {
            if revisions.contains_key(&repo) {
                continue;
            }
            let root = roots.get(&repo).context("sourceRepos binding missing")?;
            let previous = snapshot["steps"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|s| s["sourceRevisions"][&repo].as_str());
            let accepted = effective_pin(&snapshot["plan"], journal, &repo);
            let gated = accepted_gate_pin(&snapshot, &repo);
            let revision = if let Some(rev) = gated.as_deref().or(previous).or(accepted.as_deref())
            {
                rev.to_owned()
            } else {
                let branch = snapshot["plan"]["recipeBases"][&repo]
                    .as_str()
                    .context("sourceRepos requires an immutable source or project base")?;
                git(
                    root,
                    &[
                        "fetch",
                        "--no-tags",
                        super::mergeability::recorded_remote(
                            &snapshot["plan"]["repositoryIdentities"][&repo],
                            Some(branch),
                            false,
                        ),
                        branch,
                    ],
                )?;
                git(root, &["rev-parse", "FETCH_HEAD"])?
            };
            revisions.insert(repo, json!(revision));
        }
        journal.edit_step(id, |s| s["sourceRevisions"] = json!(revisions))?;
    }
    let branch_repo = if super::branch_checkout::enabled(step) {
        let repo = step["repoId"]
            .as_str()
            .context("branch checkout repo required")?;
        let root = roots.get(repo).context("branch checkout binding missing")?;
        // Forks and portable plans fetch the checkout branch from the remote
        // recorded for the repository, so the reuse probe and the command
        // checkout must read the same routed remote.
        let routed =
            super::branch_checkout::routed_step(step, &snapshot["plan"], &snapshot["sourceBundle"]);
        let cache_probe = phase == "forward"
            && record["status"] == "pending"
            && step["cache"] == "unchanged"
            && !journal.no_cache;
        let revision = if cache_probe {
            super::branch_checkout::inspect(root, &routed["checkout"])?
        } else {
            super::branch_checkout::command_revision(
                root,
                &routed,
                phase,
                record["sourceRevisions"][repo].as_str(),
            )?
        };
        revisions.insert(repo.into(), json!(revision));
        journal.edit_step(id, |s| s["sourceRevisions"] = json!(revisions))?;
        Some(repo)
    } else {
        None
    };
    let mut bound = roots.clone();
    for (repo, rev) in revisions {
        if branch_repo == Some(repo.as_str()) {
            continue;
        }
        let root = roots
            .get(&repo)
            .context("pinned checkout binding missing")?;
        let rev = rev.as_str().context("revision must be string")?;
        // Keep the checkout directory short: this path sits deep under the
        // workspace, and a full 64-character hash pushes it past Windows'
        // 260-character limit (`fatal: '$GIT_DIR' too big`). Twelve hex
        // characters still separate every repo and revision in one run.
        let checkout = super::checkouts::dir_for(&journal.path)
            .join(&canonical_hash(&json!([repo, rev]))[..12]);
        if !checkout.exists() {
            if git(root, &["cat-file", "-e", &format!("{rev}^{{commit}}")]).is_err() {
                let identity = super::mergeability::repo_identity(&snapshot["sourceBundle"], &repo);
                let identity = if identity.is_null() {
                    &snapshot["plan"]["repositoryIdentities"][&repo]
                } else {
                    identity
                };
                let feature_checkout = step["repoId"] == repo
                    && step["checkout"]["branch"].is_string()
                    && step["checkout"]["branch"] == identity["featureBranch"];
                let source = snapshot["plan"]["bundleHeads"][&repo].as_str() == Some(rev)
                    || feature_checkout;
                let remote = super::mergeability::recorded_remote(identity, None, source);
                git(root, &["fetch", "--no-tags", remote, rev])?;
            }
            fs::create_dir_all(checkout.parent().unwrap())?;
            git(
                root,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    checkout.to_str().context("checkout path invalid")?,
                    rev,
                ],
            )?;
        }
        if git(&checkout, &["rev-parse", "HEAD"])? != rev {
            bail!("pinned checkout changed outside the runner");
        }
        bound.insert(repo, dunce::canonicalize(checkout)?);
    }
    Ok(bound)
}

fn run_command(
    step: &Value,
    spec: &Value,
    roots: &Roots,
    journal: &Journal,
    phase: &str,
    capture: Option<&Value>,
) -> Result<Value> {
    run_command_bound(step, spec, roots, journal, phase, capture, None)
}

fn run_command_bound(
    step: &Value,
    spec: &Value,
    roots: &Roots,
    journal: &Journal,
    phase: &str,
    capture: Option<&Value>,
    bound: Option<&Roots>,
) -> Result<Value> {
    let id = step["id"].as_str().unwrap();
    let (result, records) = super::super::git_progress::scope(&format!("{id}/{phase}"), || {
        run_command_inner(step, spec, roots, journal, phase, capture, bound)
    });
    record_git_commands(journal, id, records)?;
    result
}

fn record_git_commands(journal: &Journal, id: &str, records: Vec<Value>) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    journal.edit_step(id, |s| {
        let attempts = s
            .as_object_mut()
            .unwrap()
            .entry("attempts")
            .or_insert(json!([]));
        attempts.as_array_mut().unwrap().extend(records);
    })
}

fn run_command_inner(
    step: &Value,
    spec: &Value,
    roots: &Roots,
    journal: &Journal,
    phase: &str,
    capture: Option<&Value>,
    bound: Option<&Roots>,
) -> Result<Value> {
    let id = step["id"].as_str().unwrap();
    let snapshot = journal.snapshot();
    let operation = format!("{}:{id}", snapshot["id"].as_str().unwrap());
    let attempt = unique_id("attempt");
    let dir = journal.path.with_extension("outputs");
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let output = dir.join(format!("{attempt}.json"));
    let capture_file = dir.join(format!(
        "{}.capture.json",
        canonical_hash(&json!(operation))
    ));
    if let Some(capture) = capture {
        durable(&capture_file, capture)?;
    }
    let resolved;
    let bound_roots = if let Some(bound) = bound {
        bound
    } else {
        resolved = pinned_roots(step, roots, journal, phase)?;
        &resolved
    };
    let mut cmd = Command::new(command_path(step, spec, &cwd(step, spec, bound_roots)?)?);
    cmd.args(strings(&spec["command"]).into_iter().skip(1))
        .current_dir(cwd(step, spec, bound_roots)?);
    for env in [&step["env"], &spec["env"]] {
        if let Some(env) = env.as_object() {
            for (k, v) in env {
                cmd.env(k, v.as_str().context("env values must be strings")?);
            }
        }
    }
    // Authoritative run contract, gated behind executor 0.4 so older plans'
    // recipe environments are untouched. Applied after recipe env so a recipe
    // can supplement the environment but never rewrite the landing's own
    // pins: the environment being landed into (the lane or target name), the
    // selected integration input (the override SHA or the reviewed bundle
    // head — distinct from the merge output), the revision the checkout
    // actually runs from (the merged revision), and the resolved target
    // branch (the repository's own merge destination for this plan).
    if matches!(
        snapshot["plan"]["requiredExecutorVersion"].as_str(),
        Some("0.4" | "0.5" | "0.6")
    ) {
        if let Some(repo) = step["repoId"].as_str() {
            let resolved = journal.step(id);
            let input_source = snapshot["plan"]["integrationSources"][repo]["sha"]
                .as_str()
                .or_else(|| snapshot["plan"]["bundleHeads"][repo].as_str());
            if let Some(source) = input_source {
                cmd.env("KNIT_SOURCE_SHA", source);
            }
            let revision = resolved["sourceRevisions"][repo].as_str();
            if let Some(revision) = revision {
                cmd.env("KNIT_REV", revision);
            }
            let environment = snapshot["plan"]["lane"]
                .as_str()
                .or_else(|| snapshot["plan"]["targetBranch"].as_str())
                .unwrap_or("");
            cmd.env("KNIT_LAND_ENVIRONMENT", environment);
            let repo_target = snapshot["plan"]["steps"].as_array().and_then(|steps| {
                steps
                    .iter()
                    .find(|s| s["type"] == "merge_branch" && s["repoId"].as_str() == Some(repo))
            });
            let target = step["targetBranch"]
                .as_str()
                .or_else(|| repo_target.and_then(|s| s["targetBranch"].as_str()))
                .or_else(|| snapshot["plan"]["targetBranches"][repo].as_str())
                .or_else(|| snapshot["plan"]["targetBranch"].as_str());
            cmd.env("KNIT_TARGET_BRANCH", target.unwrap_or(""));
        }
    }
    cmd.env("KNIT_LAND_OPERATION_ID", &operation)
        .env("KNIT_LAND_ATTEMPT_ID", &attempt)
        .env("KNIT_LAND_RUN_FILE", &journal.path)
        .env("KNIT_LAND_OUTPUT_FILE", &output)
        .env("KNIT_LAND_PHASE", phase);
    if let Some(capture) = capture {
        cmd.env("KNIT_LAND_CAPTURE", serde_json::to_string(capture)?)
            .env("KNIT_LAND_CAPTURE_FILE", &capture_file);
    }
    // Every command consumes the pinned receipts of prerequisite merges.
    let outputs: BTreeMap<String, Value> = snapshot["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| {
            s.get("reusedOutput")
                .or_else(|| s.get("output"))
                .map(|o| (s["id"].as_str().unwrap().to_owned(), o.clone()))
        })
        .collect();
    cmd.env("KNIT_LAND_INPUTS", serde_json::to_string(&outputs)?);
    let mut suffixes = BTreeSet::new();
    for (repo, root) in bound_roots {
        let suffix: String = repo
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        if !suffixes.insert(suffix.clone()) {
            bail!("repo IDs collide in canonical KNIT_CHECKOUT bindings");
        }
        cmd.env(format!("KNIT_CHECKOUT_{suffix}"), root);
        cmd.env(format!("KNIT_CHECKOUT_{repo}"), root);
    }
    let working = cwd(step, spec, bound_roots)?;
    cmd.env("KNIT_DEPLOY_CHECKOUT", &working)
        .env("KNIT_BUNDLE", snapshot["bundleId"].as_str().unwrap_or(""));
    if let Some(repo) = step["repoId"].as_str() {
        cmd.env("KNIT_REPO", repo);
    }
    cmd.env("KNIT_ROOT", &journal.workspace);
    journal.edit_step(id, |s| {
        let attempts = s
            .as_object_mut()
            .unwrap()
            .entry("attempts")
            .or_insert(json!([]));
        attempts
            .as_array_mut()
            .unwrap()
            .push(json!({"id":attempt,"phase":phase,"status":"running","startedAt":now_iso()}));
    })?;
    let timeout = Some(spec["timeoutSeconds"].as_u64().unwrap_or(1800));
    // Identify arbitrary recipes without echoing inline scripts, secret argv,
    // or the environment. The full authored command remains in the plan.
    eprintln!("[{id}/{phase}] $ {}", cmd.get_program().to_string_lossy());
    let logs = ["stdout", "stderr"].map(|stream| dir.join(format!("{attempt}.{stream}.log")));
    let mut logged = false;
    let result = if phase == "forward" && step["interactive"] == true {
        super::super::process::run_attached(&mut cmd, timeout)
    } else if phase == "capture" {
        super::super::process::run_captured(&mut cmd, timeout)
    } else {
        logged = true;
        super::super::process::run_streamed_logged(&mut cmd, timeout, [&logs[0], &logs[1]])
    };
    let receipt = match result {
        Ok(o) => {
            json!({"id":attempt,"phase":phase,"status":if o.status.success() && !o.timed_out && !o.cancelled {"succeeded"}else{"failed"},"stdout":o.stdout,"stderr":o.stderr,"exitCode":o.status.code(),"timedOut":o.timed_out,"cancelled":o.cancelled,"finishedAt":now_iso(),"output":if output.exists(){read_json::<Value>(&output).unwrap_or(Value::Null)}else{Value::Null}})
        }
        Err(e) => {
            json!({"id":attempt,"phase":phase,"status":"failed","error":format!("{e:#}"),"finishedAt":now_iso()})
        }
    };
    let mut receipt = receipt;
    receipt["stepId"] = json!(id);
    // The forward output is kept once, on the step; the run file holds only
    // a tail of any output, and the log files hold all of it.
    let mut recorded = receipt.clone();
    for stream in ["stdout", "stderr"] {
        if phase == "forward" {
            recorded.as_object_mut().map(|r| r.remove(stream));
        } else if let Some(text) = receipt[stream].as_str() {
            recorded[stream] = json!(super::super::process::tail(
                text,
                super::super::process::RECORDED_OUTPUT_BYTES
            ));
        }
    }
    if logged && receipt.get("exitCode").is_some() {
        let outputs = dir.file_name().unwrap_or_default().to_string_lossy();
        recorded["logs"] = json!({
            "stdout": format!("{outputs}/{attempt}.stdout.log"),
            "stderr": format!("{outputs}/{attempt}.stderr.log"),
        });
    }
    journal.edit_step(id, |s| {
        let a = s["attempts"].as_array_mut().unwrap();
        let prev = a.iter_mut().find(|a| a["id"] == attempt).unwrap();
        *prev = recorded;
    })?;
    Ok(receipt)
}
fn require_success(receipt: &Value) -> Result<()> {
    if receipt["status"] != "succeeded" {
        bail!(
            "step {} phase {} failed (exit {}, timeout {}, cancelled {}): {} {}",
            receipt["stepId"],
            receipt["phase"],
            receipt["exitCode"],
            receipt["timedOut"],
            receipt["cancelled"],
            receipt["error"].as_str().unwrap_or(""),
            super::super::process::tail(receipt["stderr"].as_str().unwrap_or(""), 4096)
        );
    }
    Ok(())
}

pub(super) fn command_fingerprint(step: &Value, record: &Value) -> String {
    canonical_hash(&json!({
        "id":step["id"], "repoId":step["repoId"], "type":step["type"],
        "deploymentMode":step["deploymentMode"], "argv":step["command"],
        "env":step["env"], "cwd":step["cwd"], "checkout":step["checkout"],
        "sourceRepos":step["sourceRepos"], "sourceRevisions":record["sourceRevisions"],
    }))
}

pub(super) fn environment_key(plan: &Value, step: &Value, bundle: &Value) -> Result<String> {
    let project = plan["sourceProjectId"]
        .as_str()
        .or_else(|| plan["id"].as_str())
        .unwrap_or("local");
    if let Some(lane) = plan["lane"].as_str() {
        return Ok(format!("{project}/lane:{lane}"));
    }
    let repo = step["repoId"]
        .as_str()
        .context("cache environment requires repoId")?;
    let branch = step["targetBranch"]
        .as_str()
        .or_else(|| {
            plan["steps"]
                .as_array()?
                .iter()
                .find(|s| s["repoId"] == repo && s["type"] == "merge_branch")?["targetBranch"]
                .as_str()
        })
        .or_else(|| plan["targetBranches"][repo].as_str())
        .or_else(|| plan["targetBranch"].as_str())
        .or_else(|| plan["recipeBases"][repo].as_str())
        .or_else(|| {
            bundle["repos"]
                .as_array()?
                .iter()
                .find(|r| r["id"] == repo)?["baseBranch"]
                .as_str()
        })
        .context("cache environment requires a resolved target branch")?;
    Ok(format!("{project}/target:{branch}"))
}

fn latest_environment_step(journal: &Journal, id: &str, key: &str) -> Result<Option<Value>> {
    let directory = journal.workspace.join(".knit/land-runs");
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let current = journal.snapshot();
    let project = &current["plan"]["sourceProjectId"];
    let mut latest: Option<Value> = None;
    let mut latest_at = String::new();
    for entry in entries {
        let path = entry?.path();
        if path == journal.path
            || !path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.ends_with(".run.json"))
        {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        if !raw.contains(&serde_json::to_string(id)?) {
            continue;
        }
        let Ok(run) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if run["kind"] != "KnitLandRun"
            || run["id"] == current["id"]
            || run["plan"]["sourceProjectId"] != *project
        {
            continue;
        }
        let Some(record) = run["steps"]
            .as_array()
            .and_then(|steps| steps.iter().find(|s| s["id"].as_str() == Some(id)))
        else {
            continue;
        };
        if record["environmentKey"] != key {
            continue;
        }
        let Some(at) = record["startedAt"]
            .as_str()
            .or_else(|| record["intentAt"].as_str())
        else {
            continue;
        };
        if latest.is_none() || at > latest_at.as_str() {
            let mut found = record.clone();
            found["sourceRunId"] = run["id"].clone();
            found["sourceRecoveryStarted"] = json!(run["recoveryStartedAt"].is_string());
            latest = Some(found);
            latest_at = at.to_owned();
        }
    }
    Ok(latest)
}

fn provider_target(
    roots: &Roots,
    forge: &dyn crate::providers::Forge,
    repo: &crate::model::RepoEntry,
    base: &str,
) -> Result<crate::providers::PrTarget> {
    if let Some(root) = roots.get(&repo.id) {
        crate::contribution::target(root, repo, forge, base, false)
    } else {
        crate::contribution::target(&std::env::current_dir()?, repo, forge, base, true)
    }
}

/// A gate may change only the reviewed SHA, never the review's identity.
fn gated_review_identity(
    plan: &Value,
    repo: &crate::model::RepoEntry,
    publication: &crate::model::PublicationEntry,
    pr: &crate::providers::PullRequest,
    run: Option<&Value>,
) -> Result<()> {
    if !super::gates::gated_repos(plan).contains(&repo.id) {
        return Ok(());
    }
    let check = || -> Result<()> {
        let id = &repo.id;
        if pr.number != publication.number
            || pr.url != publication.url
            || pr.head_ref_name.as_deref() != Some(publication.head_branch.as_str())
        {
            bail!("{id}: gated review identity or source branch changed");
        }
        let desired = plan["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["type"] == "merge_pr" && s["repoId"] == *id)
            .and_then(|s| s["targetBranch"].as_str())
            .or(plan["targetBranches"][id].as_str())
            .or(plan["targetBranch"].as_str())
            .unwrap_or(&publication.base_branch);
        let retargeted = run
            .and_then(|r| r["steps"].as_array())
            .and_then(|steps| {
                steps
                    .iter()
                    .find(|s| s["type"] == "merge_pr" && s["repoId"] == *id)
            })
            .and_then(|s| s["reviewBefore"]["targetBranch"].as_str());
        let base = pr
            .base_ref_name
            .as_deref()
            .context("gated review has no base identity")?;
        if retargeted.is_some_and(|b| base != b)
            || (retargeted.is_none() && base != publication.base_branch && base != desired)
        {
            bail!("{id}: gated review base changed outside the authorized landing destination");
        }
        let source = pr
            .source_repository
            .as_deref()
            .filter(|s| !s.is_empty())
            .context("gated review has no source repository identity")?;
        if publication.provider == "github" {
            if let Some((_, name)) = crate::contribution::source(repo)
                .and_then(|remote| crate::auth::remote_target(remote).ok())
            {
                if !source.eq_ignore_ascii_case(&name) {
                    bail!(
                        "{id}: gated review source repository differs from the recorded repository"
                    );
                }
            }
        }
        if let Some(receipt) = run.and_then(|r| r["steps"].as_array()).and_then(|steps| {
            steps.iter().find(|s| {
                s["type"] == "await_update" && s["repoId"] == *id && s["status"] == "succeeded"
            })
        }) {
            if receipt["output"]["sourceRepository"].as_str() != Some(source) {
                bail!("{id}: gated review source repository changed after acceptance");
            }
        }
        Ok(())
    };
    check().map_err(|e| super::mergeability::KnownNoEffect(format!("{e:#}")).into())
}

// Contribution adapters validate the base while reading the review. On resume,
// use the confirmed retarget receipt, never an unverified live destination.
fn restore_gated_target_base(
    plan: &Value,
    run: Option<&Value>,
    repo: &str,
    target: &mut crate::providers::PrTarget,
) {
    if !super::gates::gated_repos(plan).contains(repo) {
        return;
    }
    if let (Some(identity), Some(base)) = (
        target.contribution.as_mut(),
        run.and_then(|r| r["steps"].as_array())
            .and_then(|steps| {
                steps
                    .iter()
                    .find(|s| s["type"] == "merge_pr" && s["repoId"] == repo)
            })
            .and_then(|s| s["reviewBefore"]["targetBranch"].as_str()),
    ) {
        identity.base = base.to_owned();
    }
}

/// Require adapters that send the accepted head in the host's merge operation.
fn gate_merge_target(
    plan: &Value,
    step: &Value,
    repo: &crate::model::RepoEntry,
    forge: &dyn crate::providers::Forge,
    target: &mut crate::providers::PrTarget,
) -> Result<()> {
    if step["type"] != "merge_pr" || !super::gates::gated_repos(plan).contains(&repo.id) {
        return Ok(());
    }
    if forge.id() == "github" {
        return Ok(());
    }
    if forge.id() == "gitlab" && step["method"] != "rebase" {
        if target.repo_full_name.is_none() {
            target.repo_full_name = crate::contribution::destination(repo)
                .and_then(|remote| forge.repo_full_name(remote));
        }
        if target.repo_full_name.is_some() {
            return Ok(());
        }
    }
    bail!("{}: await_update requires atomic head-conditional merge support; supported routes are GitHub and GitLab API merge/squash, not this {} route", repo.id, forge.id())
}

/// The forge, its target and the bundle a review step of `step`'s repository
/// is read and merged through.
fn review_context(
    step: &Value,
    plan: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<(
    crate::model::ChangeGroup,
    Box<dyn crate::providers::Forge>,
    crate::providers::PrTarget,
)> {
    let typed: crate::model::ChangeGroup =
        serde_json::from_value(journal.bundle.lock().unwrap().clone())?;
    let id = step["repoId"].as_str().context("repoId required")?;
    let repo = typed
        .repos
        .iter()
        .find(|r| r.id == id)
        .context("unknown repo")?;
    let forge = crate::providers::for_repo(repo)?;
    let mut target = provider_target(
        roots,
        forge.as_ref(),
        repo,
        crate::providers::publication_for_repo(&typed, &repo.id)
            .map(|p| p.base_branch.as_str())
            .unwrap_or(&repo.base_branch),
    )?;
    gate_merge_target(plan, step, repo, forge.as_ref(), &mut target)?;
    restore_gated_target_base(plan, Some(&journal.snapshot()), id, &mut target);
    if super::gates::gated_repos(plan).contains(id) {
        if let (Some(identity), Some(pin)) = (
            target.contribution.as_mut(),
            effective_pin(plan, journal, id),
        ) {
            identity.sha = pin;
        }
    }
    Ok((typed, forge, target))
}

/// Run one merge call. The step is uncertain only while the call is in
/// flight; once it returns, whatever it returned, nothing of it still runs.
fn merge_call<T>(journal: &Journal, id: &str, call: impl FnOnce() -> Result<T>) -> Result<T> {
    journal.edit_step(id, |s| {
        s["attribution"] = json!("uncertain");
        s["intentAt"] = json!(now_iso());
        s["quiesced"] = json!(false);
    })?;
    let result = call();
    journal.edit_step(id, |s| s["quiesced"] = json!(true))?;
    result
}

enum Probed {
    Applied(Value),
    Absent,
    Operator(String),
}

/// Ask where an uncertain step's effect stands. Merges read the review or the
/// target branch; commands run their declared probe.
fn probe(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
    record: &Value,
) -> Result<Probed> {
    let id = step["id"].as_str().unwrap();
    match step["type"].as_str() {
        Some("merge_pr") => probe_review_merge(step, plan, roots, journal, record),
        Some("merge_branch") => probe_branch_merge(step, plan, bundle, roots, journal, record),
        _ => {
            let probe = recovery(step)
                .get("probe")
                .cloned()
                .context("step declares no probe")?;
            let receipt =
                run_command(step, &probe, roots, journal, "probe", record.get("capture"))?;
            require_success(&receipt)?;
            let observed: Value = serde_json::from_str(receipt["stdout"].as_str().unwrap_or(""))
                .with_context(|| format!("{id}: probe output is not JSON"))?;
            if observed["quiesced"] != true {
                bail!("{id}: its probe has not confirmed quiescence; resume again once what the step started has finished");
            }
            journal.edit_step(id, |s| s["quiesced"] = json!(true))?;
            Ok(match observed["status"].as_str() {
                Some("applied") => {
                    let mut output = observed.clone();
                    output["attribution"] = json!("performed");
                    Probed::Applied(output)
                }
                Some("absent") => Probed::Absent,
                other => Probed::Operator(format!(
                    "its probe reported {}",
                    other.unwrap_or("no status")
                )),
            })
        }
    }
}

fn probe_review_merge(
    step: &Value,
    plan: &Value,
    roots: &Roots,
    journal: &Journal,
    record: &Value,
) -> Result<Probed> {
    let (typed, forge, mut target) = review_context(step, plan, roots, journal)?;
    let id = step["repoId"].as_str().context("repoId required")?;
    let publication =
        crate::providers::publication_for_repo(&typed, id).context("missing review")?;
    let before = &record["reviewBefore"];
    restore_review_receipt_target(&mut target, before)?;
    let pr = forge.view(&target, &publication.url)?;
    let desired = before["targetBranch"]
        .as_str()
        .unwrap_or(&publication.base_branch);
    let pin = before["source"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| effective_pin(plan, journal, id));
    if super::super::state_is_merged(&pr) {
        let head = pr.head_ref_oid.as_deref();
        let base = pr
            .base_ref_name
            .as_deref()
            .unwrap_or(&publication.base_branch);
        if pin.is_some() && head != pin.as_deref() {
            return Ok(Probed::Operator(format!(
                "review {} was merged at {}, not at the pinned head {}",
                publication.url,
                head.unwrap_or("an unknown head"),
                pin.as_deref().unwrap_or_default()
            )));
        }
        if base != desired {
            return Ok(Probed::Operator(format!(
                "review {} was merged into {base}, not {desired}",
                publication.url
            )));
        }
        return Ok(Probed::Applied(
            json!({"attribution":"performed","publicationUrl":publication.url,"source":pin,"targetBranch":desired}),
        ));
    }
    if pr.state.as_deref() == Some("OPEN") {
        return Ok(Probed::Absent);
    }
    Ok(Probed::Operator(format!(
        "review {} is closed without being merged",
        publication.url
    )))
}

fn probe_branch_merge(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
    record: &Value,
) -> Result<Probed> {
    let id = step["repoId"].as_str().context("repoId required")?;
    let (Some(root), Some(before), Some(branch)) = (
        roots.get(id),
        record["before"]["revision"].as_str(),
        record["before"]["targetBranch"].as_str(),
    ) else {
        return Ok(Probed::Operator(
            "the target branch it merged into cannot be read from this machine".into(),
        ));
    };
    let Some((source_branch, head)) = super::mergeability::merge_source(plan, bundle, id) else {
        bail!("{id}: pinned source SHA required");
    };
    let typed: crate::model::ChangeGroup =
        serde_json::from_value(journal.bundle.lock().unwrap().clone())?;
    let repo = typed
        .repos
        .iter()
        .find(|r| r.id == id)
        .context("unknown repo")?;
    let remote = crate::commands::merge::destination_remote(repo);
    let Some(tip) = crate::git::remote_ref_sha(root, remote, &format!("refs/heads/{branch}"))?
    else {
        return Ok(Probed::Operator(format!(
            "target branch {branch} is missing from {remote}"
        )));
    };
    let output = |attribution: &str, revision: &str| json!({"attribution":attribution,"source":head,"sourceBranch":source_branch,"revision":revision,"targetBranch":branch});
    if tip == before {
        if crate::git::is_ancestor(root, &head, before) {
            return Ok(Probed::Applied(output("already_satisfied", before)));
        }
        return Ok(Probed::Absent);
    }
    git(root, &["fetch", "--no-tags", remote, &tip])?;
    if !crate::git::is_ancestor(root, &head, &tip) {
        return Ok(Probed::Absent);
    }
    // The merge result is the first commit on the target's first-parent line
    // that is the source or has it as a parent.
    let lines = git(
        root,
        &[
            "rev-list",
            "--reverse",
            "--first-parent",
            "--parents",
            &format!("{before}..{tip}"),
        ],
    )?;
    let revision = lines
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|ids| ids.iter().any(|id| *id == head))
        .and_then(|ids| ids.first().map(|id| id.to_string()))
        .unwrap_or(tip);
    Ok(Probed::Applied(output("performed", &revision)))
}

/// Complete the receipt of a step whose effect is known to have happened.
fn finish_done(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
    record: &Value,
) -> Result<()> {
    if record["status"] == "succeeded" {
        return Ok(());
    }
    let id = step["id"].as_str().unwrap();
    let mut output = record["output"].clone();
    if step["type"] == "merge_branch" && !output["revision"].is_string() {
        // An operator said the merge happened; find the commit it made.
        match probe_branch_merge(step, plan, bundle, roots, journal, record)? {
            Probed::Applied(found) => output = found,
            Probed::Absent => bail!(
                "{id}: step was marked applied, but {} does not contain its source; resume with `--mark {id}=absent` instead",
                output["targetBranch"].as_str().unwrap_or("the target branch")
            ),
            Probed::Operator(reason) => bail!("{id}: {reason}"),
        }
    }
    pin_merge_result(step, bundle, roots, &mut output)?;
    journal.edit_step(id, |s| {
        s["status"] = json!("succeeded");
        s["output"] = output;
        s["quiesced"] = json!(true);
        s["finishedAt"] = json!(now_iso());
        if let Some(record) = s.as_object_mut() {
            record.remove("error");
        }
    })
}

/// Poll a review's checks until they pass, one fails, or `timeout_seconds`
/// pass. A failed reading counts as still pending until
/// `FAILED_READINGS_TOLERATED` fail in a row.
pub(super) fn wait_for_checks(
    forge: &dyn crate::providers::Forge,
    target: &crate::providers::PrTarget,
    selector: &str,
    required_only: bool,
    timeout_seconds: u64,
    interval_seconds: u64,
) -> Result<()> {
    use crate::providers::gates::{check_outcome, CheckOutcome};
    let tolerated = super::super::wait::FAILED_READINGS_TOLERATED;
    let started = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(timeout_seconds);
    let interval = std::time::Duration::from_secs(interval_seconds.max(1));
    let mut failed_in_a_row = 0;
    loop {
        match forge.check_runs(target, selector, required_only) {
            Ok(runs) => {
                failed_in_a_row = 0;
                if let Some(run) = runs
                    .iter()
                    .find(|run| matches!(check_outcome(run), CheckOutcome::Failed))
                {
                    bail!("check `{}` failed for {selector}", run.name);
                }
                if runs
                    .iter()
                    .all(|run| matches!(check_outcome(run), CheckOutcome::Passed))
                {
                    return Ok(());
                }
            }
            Err(error)
                if forge.id() == "github"
                    && crate::providers::is_gh_checks_access_error(&error) =>
            {
                return Ok(())
            }
            Err(error) => {
                failed_in_a_row += 1;
                if failed_in_a_row >= tolerated {
                    return Err(error.context(format!(
                        "reading the checks of {selector} failed {tolerated} times in a row"
                    )));
                }
                if started.elapsed() >= timeout {
                    return Err(error.context(format!(
                        "timed out waiting for checks on {selector}; the last reading failed"
                    )));
                }
                crate::human!("Reading the checks of {selector} failed; trying again: {error:#}");
            }
        }
        if started.elapsed() >= timeout {
            bail!("timed out waiting for checks on {selector}");
        }
        std::thread::sleep(interval);
    }
}

fn provider_step(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<Value> {
    let (typed, forge, mut target) = review_context(step, plan, roots, journal)?;
    let id = step["repoId"].as_str().context("repoId required")?;
    let repo = typed
        .repos
        .iter()
        .find(|r| r.id == id)
        .context("unknown repo")?;
    let sid = step["id"].as_str().unwrap();
    if matches!(step["type"].as_str(), Some("merge_pr" | "merge_branch")) {
        let branch = step["targetBranch"]
            .as_str()
            .or(plan["targetBranches"][id].as_str())
            .or(plan["targetBranch"].as_str())
            .or_else(|| {
                crate::providers::publication_for_repo(&typed, id).map(|p| p.base_branch.as_str())
            })
            .context("source destination required")?;
        if let Some(root) = roots.get(id) {
            // Read-only pre-mutation state. A target that disappeared or a
            // transport that cannot answer refused the step before any
            // effect: a known no-effect failure, not an uncertain one.
            let before = crate::git::remote_ref_sha(
                root,
                crate::commands::merge::destination_remote(repo),
                &format!("refs/heads/{branch}"),
            )
            .map_err(|e| {
                super::mergeability::KnownNoEffect(format!(
                    "{id}: reading target branch {branch} from origin failed: {e:#}"
                ))
            })?
            .ok_or_else(|| {
                super::mergeability::KnownNoEffect(format!(
                    "{id}: target branch {branch} is missing from origin; nothing was merged"
                ))
            })?;
            journal.edit_step(sid, |s| {
                s["before"] = json!({"targetBranch":branch,"revision":before})
            })?;
        }
    }
    if step["type"] == "merge_branch" {
        let branch = step["targetBranch"]
            .as_str()
            .context("branch target required")?;
        if let Some(pub_) = crate::providers::publication_for_repo(&typed, id) {
            let pr = forge.view(&target, &pub_.url)?;
            if pr.base_ref_name.as_deref() == Some(branch) {
                bail!("branch merge would close review; use terminal review merge");
            }
        }
        // The integrated source is the plan's pinned integration source when
        // present, otherwise the reviewed bundle head. Integration sources
        // never change the recorded bundle pins.
        let Some((source_branch, head)) = super::mergeability::merge_source(plan, bundle, id)
        else {
            bail!("{id}: pinned source SHA required");
        };
        let integration = plan["integrationSources"][id].as_object().is_some();
        if let Some(root) = roots.get(id) {
            // An integration source is certified by its own provenance check,
            // never by the original review's green checks. A provenance
            // failure refuses before any effect: record it as safely
            // retryable, not uncertain.
            if integration {
                if let Some(reviewed) = plan["bundleHeads"][id].as_str() {
                    let branch = source_branch
                        .as_deref()
                        .context("integration source branch required")?;
                    super::mergeability::verify_integration_source(
                        root, id, branch, &head, reviewed, bundle,
                    )
                    .map_err(|e| super::mergeability::KnownNoEffect(format!("{e:#}")))?;
                }
            }
            // Expected-target contract: when the mergeability preflight
            // recorded the tip this merge was planned against, the merge
            // fetches the target, requires it to be exactly that tip, and
            // publishes with a conditional (force-with-lease) update, so
            // intervening work is refused rather than overwritten.
            let expected = journal
                .step(sid)
                .get("expectedTarget")
                .cloned()
                .unwrap_or(Value::Null);
            let expected_sha = expected["sha"]
                .as_str()
                .filter(|_| expected["branch"].as_str() == Some(branch));
            let mut bound = repo.clone();
            bound.path = root.to_string_lossy().into();
            let workspace = journal.path.parent().context("run parent required")?;
            let outcome = merge_call(journal, sid, || {
                if super::branch_checkout::enabled(step) {
                    super::branch_checkout::merge(
                        root,
                        &super::branch_checkout::routed_step(step, plan, bundle),
                        &head,
                        source_branch.as_deref(),
                        expected_sha,
                    )
                } else {
                    crate::commands::merge::merge_branch_into_target(
                        workspace,
                        &bound,
                        &head,
                        source_branch.as_deref(),
                        branch,
                        true,
                        expected_sha,
                    )
                }
            })?;
            return Ok(
                json!({"attribution":if outcome.merged {"performed"}else{"already_satisfied"},"source":head,"sourceBranch":source_branch,"revision":outcome.after_sha,"targetBranch":branch}),
            );
        }
        let status = merge_call(journal, sid, || forge.merge_branch(&target, branch, &head))?;
        return Ok(
            json!({"attribution":if matches!(status,crate::providers::BranchMergeStatus::Merged){"performed"}else{"already_satisfied"},"source":head,"sourceBranch":source_branch,"targetBranch":branch}),
        );
    }
    if step["type"] == "deploy" && step["deploymentMode"] == "push" {
        return Ok(
            json!({"attribution":"already_satisfied","detail":"push completed by prerequisite merge"}),
        );
    }
    let pub_ = crate::providers::publication_for_repo(&typed, id).context("missing review")?;
    let mut pr = forge.view(&target, &pub_.url)?;
    gated_review_identity(plan, repo, pub_, &pr, Some(&journal.snapshot()))?;
    let desired = step["targetBranch"]
        .as_str()
        .or(plan["targetBranches"][id].as_str())
        .or(plan["targetBranch"].as_str())
        .unwrap_or(&pub_.base_branch);
    if step["type"] == "wait_checks" {
        wait_for_checks(
            forge.as_ref(),
            &target,
            &pub_.url,
            step["requiredOnly"].as_bool().unwrap_or(true),
            step["timeoutSeconds"].as_u64().unwrap_or(1800),
            step["intervalSeconds"].as_u64().unwrap_or(10),
        )?;
        return Ok(json!({"attribution":"already_satisfied"}));
    }
    if super::super::state_is_merged(&pr) {
        if super::gates::gated_repos(plan).contains(id)
            && effective_pin(plan, journal, id)
                .as_deref()
                .is_some_and(|pin| pr.head_ref_oid.as_deref() != Some(pin))
        {
            bail!("{id}: merged review head differs from accepted landing head");
        }
        if pr.base_ref_name.as_deref().unwrap_or(&pub_.base_branch) != desired {
            bail!("review merged into another destination");
        }
        return Ok(
            json!({"attribution":"already_satisfied","publicationUrl":pub_.url,"source":pr.head_ref_oid,"targetBranch":desired}),
        );
    }
    if pr.base_ref_name.as_deref().unwrap_or(&pub_.base_branch) != desired {
        forge.edit_base(&target, &pub_.url, desired)?;
        if let Some(identity) = &mut target.contribution {
            identity.base = desired.to_owned();
        }
        pr = forge.view(&target, &pub_.url)?;
        gated_review_identity(plan, repo, pub_, &pr, Some(&journal.snapshot()))?;
        if pr.base_ref_name.as_deref() != Some(desired) {
            bail!("review retarget not confirmed");
        }
        // Keep the confirmed base even if readiness now reports a conflict;
        // land update must fetch the base the review actually targets.
        journal.edit_step(sid, |s| s["reviewBefore"] = json!({"publicationUrl":pub_.url,"state":pr.state,"source":pr.head_ref_oid,"targetBranch":desired}))?;
    }
    let gated = super::gates::gated_repos(plan).contains(id);
    let pr = crate::providers::settle_mergeability(forge.as_ref(), &target, &pub_.url, id, pr)?;
    super::super::ensure_open_and_ready(id, &pr)?;
    let effective = effective_pin(plan, journal, id);
    if super::gates::gated_repos(plan).contains(id)
        && effective
            .as_deref()
            .is_some_and(|pin| pr.head_ref_oid.as_deref() != Some(pin))
    {
        return Err(super::mergeability::KnownNoEffect(format!(
            "{id}: live review head differs from accepted landing head"
        ))
        .into());
    }
    if step["waitForChecks"].as_bool().unwrap_or(true) {
        wait_for_checks(
            forge.as_ref(),
            &target,
            &pub_.url,
            step["requiredChecksOnly"].as_bool().unwrap_or(true),
            step["timeoutSeconds"].as_u64().unwrap_or(1800),
            step["intervalSeconds"].as_u64().unwrap_or(10),
        )?;
    }
    if super::gates::gated_repos(plan).contains(id) {
        let mut checked = plan.clone();
        let current = journal.bundle.lock().unwrap().clone();
        let run = journal.snapshot();
        for repo in super::gates::gated_repos(plan) {
            let accepted = run["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|s| {
                    s["type"] == "await_update" && s["repoId"] == repo && s["status"] == "succeeded"
                })
                .and_then(|s| s["output"]["revision"].as_str());
            let recorded = current["repos"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["id"] == repo)
                .and_then(|r| r["headSha"].as_str());
            if let Some(pin) = accepted.or(recorded) {
                checked["bundleHeads"][&repo] = json!(pin);
            }
        }
        let check_bundle =
            super::mergeability::effective_required_checks_bundle(&checked, &current);
        let active = crate::store::ActiveBundle::unlocked(
            journal.workspace.clone(),
            PathBuf::new(),
            serde_json::from_value(check_bundle)?,
        );
        super::super::validate::preflight_required_checks(
            &active,
            &strings(&plan["requireChecks"]),
            journal.snapshot()["checksSkipped"] == true,
        )?;
    }
    if gated {
        let refreshed = forge.view(&target, &pub_.url).and_then(|pr| {
            crate::providers::settle_mergeability(forge.as_ref(), &target, &pub_.url, id, pr)
        })?;
        gated_review_identity(plan, repo, pub_, &refreshed, Some(&journal.snapshot()))?;
        super::super::ensure_open_and_ready(id, &refreshed)?;
        if refreshed.head_ref_oid.as_deref() != effective.as_deref() {
            return Err(super::mergeability::KnownNoEffect(format!(
                "{id}: live review head changed after checks"
            ))
            .into());
        }
    }
    let pin = effective.as_deref().or(pr.head_ref_oid.as_deref());
    journal.edit_step(sid,|s|s["reviewBefore"]=json!({"publicationUrl":pub_.url,"state":pr.state,"source":pin,"targetBranch":desired}))?;
    merge_call(journal, sid, || {
        forge.merge(
            &target,
            &pub_.url,
            step["method"].as_str().unwrap_or("merge"),
            step["deleteBranch"].as_bool().unwrap_or(false),
            pin,
        )
    })?;
    // Persist accepted effect before making any further provider call.
    let output = json!({"attribution":"performed","publicationUrl":pub_.url,"source":pin,"targetBranch":desired});
    journal.edit_step(sid, |s| {
        s["attribution"] = json!("performed");
        s["output"] = output.clone();
    })?;
    Ok(output)
}

/// The revision a repository's review merge must land: the head a satisfied
/// `await_update` gate accepted, otherwise the reviewed head.
fn effective_pin(plan: &Value, journal: &Journal, repo: &str) -> Option<String> {
    accepted_gate_pin(&journal.snapshot(), repo)
        .or_else(|| plan["bundleHeads"][repo].as_str().map(str::to_owned))
}

fn accepted_gate_pin(run: &Value, repo: &str) -> Option<String> {
    run["steps"]
        .as_array()
        .and_then(|steps| {
            steps.iter().find(|s| {
                s["type"] == "await_update" && s["repoId"] == repo && s["status"] == "succeeded"
            })
        })
        .and_then(|s| s["output"]["revision"].as_str().map(str::to_owned))
}

/// Evaluate a landing gate. A satisfied gate succeeds with a receipt; an
/// unsatisfied one pauses the run and leaves the step pending.
fn gate(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<()> {
    let id = step["id"].as_str().unwrap();
    journal.edit_step(id, |s| {
        s["status"] = json!("running");
        s["startedAt"] = json!(now_iso());
    })?;
    match gate_outcome(step, plan, bundle, roots, journal) {
        Ok(output) => journal.edit_step(id, |s| {
            s["status"] = json!("succeeded");
            s["attribution"] = json!("already_satisfied");
            s["quiesced"] = json!(true);
            s["output"] = output;
            s["finishedAt"] = json!(now_iso());
            if let Some(record) = s.as_object_mut() {
                record.remove("waiting");
                record.remove("error");
            }
        }),
        Err(e) => {
            let paused = e.downcast_ref::<super::gates::LandingPaused>().is_some();
            journal.edit_step(id, |s| {
                if paused {
                    s["status"] = json!("pending");
                    s.as_object_mut().unwrap().remove("error");
                    s.as_object_mut().unwrap().remove("finishedAt");
                    s["waiting"] = json!({"since": now_iso(), "reason": format!("{e}")});
                } else {
                    s["status"] = json!("failed");
                    s["error"] = json!(format!("{e:#}"));
                    s["finishedAt"] = json!(now_iso());
                }
            })?;
            Err(e)
        }
    }
}

fn upstream_merge_outcome(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<Value> {
    let id = step["id"].as_str().unwrap();
    let repo_id = step["repoId"].as_str().context("merge repo required")?;
    let typed: crate::model::ChangeGroup =
        serde_json::from_value(journal.bundle.lock().unwrap().clone())?;
    let repo = typed
        .repos
        .iter()
        .find(|r| r.id == repo_id)
        .with_context(|| format!("{repo_id}: not tracked by this bundle"))?;
    let publication = crate::providers::publication_for_repo(&typed, repo_id)
        .with_context(|| format!("{repo_id}: {id} waits for a review, but none is recorded"))?;
    let forge = crate::providers::for_repo(repo)?;
    let mut target = provider_target(roots, forge.as_ref(), repo, &publication.base_branch)?;
    target.verify_head = false;
    let pr = forge.view(&target, &publication.url)?;
    let reviewed = plan["bundleHeads"][repo_id]
        .as_str()
        .map(str::to_owned)
        .or_else(|| target.contribution.as_ref().map(|c| c.sha.clone()))
        .or_else(|| repo.head_sha.clone());
    let rewritten = matches!(
        (reviewed.as_deref(), pr.head_ref_oid.as_deref()),
        (Some(reviewed), Some(live)) if reviewed != live
    );
    let desired = step["targetBranch"]
        .as_str()
        .or(plan["targetBranches"][repo_id].as_str())
        .or(plan["targetBranch"].as_str())
        .unwrap_or(&publication.base_branch);
    if super::super::state_is_merged(&pr) {
        if pr
            .base_ref_name
            .as_deref()
            .unwrap_or(&publication.base_branch)
            != desired
        {
            bail!("{repo_id}: the review merged into another destination");
        }
        let mut output = json!({"attribution":"already_satisfied","mergedBy":"upstream","publicationUrl":publication.url,"source":pr.head_ref_oid,"targetBranch":desired,"reviewedHead":reviewed,"mergedHead":pr.head_ref_oid});
        pin_merge_result(step, bundle, roots, &mut output)?;
        if rewritten {
            let matches = rewritten_patch_matches(repo_id, bundle, roots, &output, &pr);
            output["patchMatches"] = json!(matches);
            let short = |sha: &Value| {
                sha.as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(7)
                    .collect::<String>()
            };
            let (from, to) = (short(&output["reviewedHead"]), short(&output["mergedHead"]));
            match matches {
                Some(true) => eprintln!(
                    "{repo_id}: the maintainers rewrote the review before merging it ({from} became {to}); the change is the same."
                ),
                Some(false) => eprintln!(
                    "{repo_id}: the maintainers merged a different change than the one reviewed ({from} became {to}); recorded as landed, check {}.",
                    publication.url
                ),
                None => eprintln!(
                    "{repo_id}: the maintainers rewrote the review before merging it ({from} became {to}); Knit could not compare the two changes."
                ),
            }
        }
        return Ok(output);
    }
    if pr.state.as_deref() != Some("OPEN") {
        bail!(
            "{repo_id}: {} was closed without being merged",
            publication.url
        );
    }
    let updated = if rewritten {
        " (a maintainer updated its branch)"
    } else {
        ""
    };
    let next = "Run `knit land resume` after they merge it; `knit land check` shows where each review stands.";
    Err(super::gates::LandingPaused {
        step: id.to_owned(),
        instructions: step["instructions"].as_str().unwrap_or_default().to_owned(),
        waiting_for: format!(
            "{repo_id}'s maintainers to merge {}{updated}",
            publication.url
        ),
        next: if rewritten {
            format!("A maintainer updated its branch; Knit records whatever they merge. {next}")
        } else {
            next.to_owned()
        },
    }
    .into())
}

/// Whether a review the maintainers rewrote still carries the reviewed change,
/// or `None` when the commits cannot be compared.
fn rewritten_patch_matches(
    repo_id: &str,
    bundle: &Value,
    roots: &Roots,
    output: &Value,
    pr: &crate::providers::PullRequest,
) -> Option<bool> {
    let root = roots.get(repo_id)?;
    let reviewed = output["reviewedHead"].as_str()?;
    let merged = output["mergedHead"].as_str()?;
    let revision = output["revision"].as_str()?;
    let source = super::mergeability::bundle_remote(bundle, repo_id, None, true);
    let destination = super::mergeability::destination(bundle, repo_id);
    let available = |sha: &str| {
        let object = format!("{sha}^{{commit}}");
        git(root, &["cat-file", "-e", &object]).is_ok()
            || [
                (source, sha.to_owned()),
                (destination, sha.to_owned()),
                (destination, format!("pull/{}/head", pr.number)),
            ]
            .iter()
            .any(|(remote, spec)| {
                git(root, &["fetch", "--no-tags", remote, spec]).is_ok()
                    && git(root, &["cat-file", "-e", &object]).is_ok()
            })
    };
    if !available(reviewed) || !available(merged) {
        return None;
    }
    // The destination just before the merge tells each branch apart from the
    // upstream history it was based on, whatever merge method was used.
    let upstream = git(root, &["rev-parse", &format!("{revision}^1")])
        .ok()
        .or_else(|| repo_base(bundle, repo_id))?;
    let reviewed = patch_id(root, &upstream, reviewed)?;
    let merged = patch_id(root, &upstream, merged)?;
    Some(reviewed == merged)
}

fn repo_base(bundle: &Value, repo_id: &str) -> Option<String> {
    bundle["repos"]
        .as_array()?
        .iter()
        .find(|r| r["id"] == repo_id)?["baseSha"]
        .as_str()
        .map(str::to_owned)
}

fn patch_id(root: &Path, upstream: &str, head: &str) -> Option<String> {
    use std::process::Stdio;
    let base = git(root, &["merge-base", upstream, head]).ok()?;
    let mut diff = crate::git::git_command(root)
        .args(["diff", "--binary", &base, head])
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let output = crate::git::git_command(root)
        .args(["patch-id", "--stable"])
        .stdin(diff.stdout.take()?)
        .output()
        .ok()?;
    if !diff.wait().ok()?.success() || !output.status.success() {
        return None;
    }
    let id = String::from_utf8_lossy(&output.stdout);
    Some(id.split_whitespace().next().unwrap_or_default().to_owned())
}

fn gate_outcome(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<Value> {
    if super::gates::upstream_merge(step) {
        return upstream_merge_outcome(step, plan, bundle, roots, journal);
    }
    let id = step["id"].as_str().unwrap();
    let instructions = step["instructions"].as_str().unwrap_or_default().to_owned();
    let acknowledgement = journal.snapshot()["acknowledgements"][id].clone();
    let acknowledged = acknowledgement.is_object();
    if step["type"] == "manual" {
        if acknowledged {
            return Ok(
                json!({"acknowledged":true,"notes":acknowledgement["notes"],"acknowledgedAt":acknowledgement["at"]}),
            );
        }
        return Err(super::gates::LandingPaused {
            step: id.to_owned(),
            instructions,
            waiting_for: "a person to confirm it".to_owned(),
            next: format!("When that is done, run `knit land resume --acknowledge {id}`."),
        }
        .into());
    }
    let repo_id = step["repoId"]
        .as_str()
        .context("await_update requires repoId")?;
    let typed: crate::model::ChangeGroup =
        serde_json::from_value(journal.bundle.lock().unwrap().clone())?;
    let repo = typed
        .repos
        .iter()
        .find(|r| r.id == repo_id)
        .with_context(|| format!("{repo_id}: not tracked by this bundle"))?;
    let publication =
        crate::providers::publication_for_repo(&typed, repo_id).with_context(|| {
            format!("{repo_id}: {id} watches the repository's review, but none is recorded")
        })?;
    let forge = crate::providers::for_repo(repo)?;
    let mut target = provider_target(roots, forge.as_ref(), repo, &publication.base_branch)?;
    // Read the proposed SHA, then validate ancestry and paths below. Keep the
    // contribution adapter's source repository, branch and base checks enabled.
    target.verify_head = false;
    let pr = forge.view(&target, &publication.url)?;
    gated_review_identity(plan, repo, publication, &pr, Some(&journal.snapshot()))?;
    if super::super::state_is_merged(&pr) {
        bail!("{repo_id}: the review merged before {id} accepted an update; reconcile the landing by hand");
    }
    let pr = crate::providers::settle_mergeability(
        forge.as_ref(),
        &target,
        &publication.url,
        repo_id,
        pr,
    )?;
    super::super::ensure_open_and_ready(repo_id, &pr)?;
    if pr.head_ref_name.as_deref() != Some(publication.head_branch.as_str()) {
        bail!("{repo_id}: review source branch differs from the recorded publication");
    }
    let planned_base = plan["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["type"] == "merge_pr" && s["repoId"] == repo_id)
        .and_then(|s| s["targetBranch"].as_str())
        .or(plan["targetBranches"][repo_id].as_str())
        .or(plan["targetBranch"].as_str())
        .unwrap_or(&publication.base_branch);
    if !pr
        .base_ref_name
        .as_deref()
        .is_some_and(|base| base == publication.base_branch || base == planned_base)
    {
        bail!("{repo_id}: review base differs from the recorded or planned destination");
    }
    let live = pr
        .head_ref_oid
        .clone()
        .with_context(|| format!("{repo_id}: the provider did not report the review head"))?;
    let reviewed = plan["bundleHeads"][repo_id]
        .as_str()
        .with_context(|| format!("{repo_id}: the plan has no reviewed head"))?
        .to_owned();
    if !super::mergeability::is_commit_sha(&live) || !super::mergeability::is_commit_sha(&reviewed)
    {
        bail!("{repo_id}: exact review commit SHAs are required");
    }
    if live == reviewed {
        if crate::tracking::latest_recorded_head_sha(&typed, repo)
            .is_some_and(|head| head != reviewed)
        {
            bail!("{repo_id}: recorded bundle head differs from the unchanged review; push and verify the recorded update first");
        }
        if acknowledged {
            let root = roots.get(repo_id).context("update gate needs a checkout")?;
            let local = update_git(root, &["rev-parse", "HEAD"])?;
            update_changes(root, local.trim(), &live)
                .context("local checkout contains work outside the accepted review head")?;
            return Ok(
                json!({"sourceRepository":pr.source_repository,"previous":reviewed,"revision":reviewed,"commits":[],"files":[],"acknowledged":true,"notes":acknowledgement["notes"]}),
            );
        }
        let branch = repo
            .feature_branch
            .as_deref()
            .unwrap_or("the feature branch");
        return Err(super::gates::LandingPaused {
            step: id.to_owned(),
            instructions,
            waiting_for: format!(
                "a new commit on {repo_id}'s review (its head is still the reviewed {})",
                crate::ids::short_sha(&reviewed)
            ),
            next: format!(
                "Push the update to {branch} (for example `knit commit` then `knit push` in the {repo_id} checkout), then run `knit land resume`. If the reviewed head already contains it, run `knit land resume --acknowledge {id}`."
            ),
        }
        .into());
    }
    let root = roots
        .get(repo_id)
        .with_context(|| format!("{repo_id}: {id} needs a checkout to verify the update"))?;
    if git(root, &["cat-file", "-e", &format!("{live}^{{commit}}")]).is_err() {
        let remote = super::mergeability::bundle_remote(bundle, repo_id, None, true);
        if git(root, &["fetch", "--no-tags", remote, &live]).is_err() {
            let branch = repo
                .feature_branch
                .as_deref()
                .context("feature branch required to fetch the update")?;
            git(
                root,
                &[
                    "fetch",
                    "--no-tags",
                    remote,
                    &format!("refs/heads/{branch}"),
                ],
            )?;
        }
    }
    let local = update_git(root, &["rev-parse", "HEAD"])?;
    update_changes(root, local.trim(), &live)
        .context("local checkout contains work outside the accepted review head")?;
    let (commits, files) = update_changes(root, &reviewed, &live)?;
    if let Some(patterns) = step["paths"].as_array() {
        let patterns: Vec<&str> = patterns.iter().filter_map(Value::as_str).collect();
        let outside: Vec<&String> = files
            .iter()
            .filter(|f| !patterns.iter().any(|p| super::gates::path_matches(p, f)))
            .collect();
        if !outside.is_empty() {
            bail!(
                "{repo_id}: the update touches files outside the allowed paths ({}): {}",
                patterns.join(", "),
                outside
                    .iter()
                    .map(|f| f.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    let observation = gate_observation(journal, root, repo_id, &reviewed, &live, &commits)?;
    Ok(
        json!({"sourceRepository":pr.source_repository,"previous":reviewed,"revision":live,"commits":commits,"files":files,"observation":observation,"acknowledged":acknowledged}),
    )
}

/// Security-sensitive local plumbing: preserve path delimiters and refuse
/// non-UTF-8 names instead of lossily matching them against allowed globs.
fn update_git(root: &Path, args: &[&str]) -> Result<String> {
    let output = crate::git::git_command(root)
        .arg("--no-replace-objects")
        .args(args)
        .output()?;
    if !output.status.success() {
        bail!(
            "update verification failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8(output.stdout).context("update paths must be valid UTF-8")
}

fn update_changes(root: &Path, reviewed: &str, live: &str) -> Result<(Vec<String>, Vec<String>)> {
    for sha in [reviewed, live] {
        if !super::mergeability::is_commit_sha(sha) {
            bail!("update requires exact commit SHAs");
        }
    }
    let grafts = update_git(root, &["rev-parse", "--git-path", "info/grafts"])?;
    if root.join(grafts.trim()).exists() || std::env::var_os("GIT_GRAFT_FILE").is_some() {
        bail!("update verification refuses grafted history");
    }
    if update_git(root, &["rev-parse", "--is-shallow-repository"])?.trim() == "true" {
        bail!("update verification requires complete history; unshallow the checkout first");
    }
    update_git(root, &["merge-base", "--is-ancestor", reviewed, live]).context(
        "update must contain the reviewed head and append commits, not rewrite reviewed work",
    )?;
    let commits: Vec<String> = update_git(
        root,
        &["rev-list", "--reverse", &format!("{reviewed}..{live}")],
    )?
    .lines()
    .map(str::to_owned)
    .collect();
    let mut touched = BTreeSet::new();
    for commit in &commits {
        let output = update_git(
            root,
            &[
                "diff-tree",
                "--root",
                "-m",
                "--no-commit-id",
                "--name-only",
                "--no-renames",
                "-r",
                "-z",
                commit,
            ],
        )?;
        touched.extend(
            output
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_owned),
        );
    }
    Ok((commits, touched.into_iter().collect()))
}

/// Record commits a gate accepted in the bundle ledger when this workspace
/// has not recorded them yet (the update may come from another machine).
fn gate_observation(
    journal: &Journal,
    root: &Path,
    repo_id: &str,
    reviewed: &str,
    live: &str,
    commits: &[String],
) -> Result<Value> {
    let bundle = journal.bundle.lock().unwrap();
    let typed: crate::model::ChangeGroup = serde_json::from_value(bundle.clone())?;
    let Some(repo) = typed.repos.iter().find(|r| r.id == repo_id) else {
        return Ok(Value::Null);
    };
    let recorded = crate::tracking::latest_recorded_head_sha(&typed, repo)
        .unwrap_or_else(|| reviewed.to_owned());
    if recorded == live {
        return Ok(Value::Null);
    }
    update_changes(root, reviewed, &recorded)
        .context("recorded bundle head rewrote reviewed work")?;
    let (remaining, _) = update_changes(root, &recorded, live)
        .context("live review does not contain the recorded bundle head")?;
    let commits = if recorded == reviewed {
        commits
    } else {
        &remaining
    };
    Ok(json!({
        "repoId": repo_id, "movement": "advanced", "beforeSha": recorded,
        "afterSha": live, "commits": commits, "droppedCommits": [],
        "commitDetails": crate::git::commit_details(root, commits),
    }))
}

// Reconciliation and recovery must verify the source actually merged, which
// may be an update gate's accepted SHA rather than the immutable plan's SHA.
fn restore_review_receipt_target(
    target: &mut crate::providers::PrTarget,
    output: &Value,
) -> Result<()> {
    if let Some(identity) = target.contribution.as_mut() {
        if let Some(base) = output["targetBranch"].as_str() {
            identity.base = base.to_owned();
        }
        if let Some(source) = output["source"].as_str() {
            if !super::mergeability::is_commit_sha(source) {
                bail!("merge receipt source must be an exact commit SHA");
            }
            identity.sha = source.to_owned();
        }
    }
    Ok(())
}

fn pin_merge_result(step: &Value, bundle: &Value, roots: &Roots, output: &mut Value) -> Result<()> {
    if !matches!(step["type"].as_str(), Some("merge_pr" | "merge_branch")) {
        return Ok(());
    }
    let id = step["repoId"].as_str().context("merge repo required")?;
    if !output["revision"].is_string() {
        if step["type"] != "merge_pr" {
            bail!("branch merge receipt lacks an immutable commit identity; reconcile before resuming");
        }
        let typed: crate::model::ChangeGroup = serde_json::from_value(bundle.clone())?;
        let repo = typed
            .repos
            .iter()
            .find(|r| r.id == id)
            .context("unknown merge repo")?;
        let forge = crate::providers::for_repo(repo)?;
        let mut target = provider_target(
            roots,
            forge.as_ref(),
            repo,
            crate::providers::publication_for_repo(&typed, &repo.id)
                .map(|p| p.base_branch.as_str())
                .unwrap_or(&repo.base_branch),
        )?;
        let publication =
            crate::providers::publication_for_repo(&typed, id).context("missing review")?;
        restore_review_receipt_target(&mut target, output)?;
        if target.contribution.is_some() {
            forge.view(&target, &publication.url)?;
        }
        output["revision"] = json!(forge.merged_revision(&target, &publication.url)?.context(
            "provider has not reported an immutable merged revision; resume after reconciliation"
        )?);
    }
    let revision = output["revision"].as_str().unwrap();
    if ![40, 64].contains(&revision.len()) || !revision.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("provider returned invalid merged commit identity");
    }
    if let Some(root) = roots.get(id) {
        let remote = super::mergeability::destination(bundle, id);
        let object = format!("{revision}^{{commit}}");
        if git(root, &["cat-file", "-e", &object]).is_err()
            && git(root, &["fetch", "--no-tags", remote, revision]).is_err()
        {
            let branch = output["targetBranch"]
                .as_str()
                .context("merge destination required")?;
            git(root, &["fetch", "--no-tags", remote, branch])?;
        }
        if git(root, &["rev-parse", &object])? != revision {
            bail!("merge object identity mismatch");
        }
    }
    Ok(())
}

fn needs_terminal(step: &Value) -> bool {
    step["interactive"] == true || (step["type"] == "manual" && !super::gates::is_gate(step))
}

fn terminal_preflight(plan: &Value, local: bool) -> Result<()> {
    use std::io::IsTerminal;
    let (steps, _) = compile(plan)?;
    if !local && super::gates::uses_gates(plan) {
        bail!("landing gates pause the run for a person; run this plan locally with `knit land apply` and continue it with `knit land resume`");
    }
    if steps.iter().any(needs_terminal) {
        if !local {
            bail!("interactive/manual steps require local execution; hosted/artifact runners cannot acknowledge them");
        }
        if !std::io::stdin().is_terminal()
            || !std::io::stdout().is_terminal()
            || !std::io::stderr().is_terminal()
        {
            bail!("interactive/manual steps require a local terminal (TTY) before any landing mutations");
        }
        #[cfg(unix)]
        {
            // A tty descriptor alone is insufficient: this process must own
            // its foreground before any earlier merge or external effect.
            let foreground = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
            if foreground < 0 || foreground != unsafe { libc::getpgrp() } {
                bail!("interactive/manual steps require the controlling foreground terminal before any landing mutations");
            }
        }
    }
    Ok(())
}

fn manual_checkpoint(step: &Value) -> Result<Value> {
    #[cfg(not(unix))]
    use std::io::Read;
    use std::io::Write;
    eprintln!(
        "\nManual checkpoint {}: {}",
        step["id"].as_str().unwrap(),
        step["instructions"].as_str().unwrap()
    );
    eprint!("Type acknowledge to confirm completion, optionally followed by a space and notes (max 4096 bytes): ");
    std::io::stderr().flush()?;
    let mut answer = Vec::new();
    // Read a bounded line; never retain a terminal transcript or synthesize an answer.
    #[cfg(not(unix))]
    let stdin = std::io::stdin();
    #[cfg(not(unix))]
    let mut input = stdin.lock();
    while answer.len() <= 4096 {
        if super::super::process::cancellation_requested() {
            bail!("manual checkpoint cancelled; effect requires reconciliation");
        }
        #[cfg(unix)]
        {
            let mut fd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll receives a valid single stack-owned descriptor.
            let ready = unsafe { libc::poll(&mut fd, 1, 100) };
            if ready < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                bail!("manual terminal read failed");
            }
            if ready <= 0 {
                continue;
            }
        }
        let mut byte = [0];
        #[cfg(unix)]
        let count = unsafe { libc::read(libc::STDIN_FILENO, byte.as_mut_ptr().cast(), 1) };
        #[cfg(not(unix))]
        let count = input.read(&mut byte)? as isize;
        if count < 0 {
            bail!("manual terminal read failed");
        }
        if count == 0 {
            bail!(
                "manual checkpoint ended without acknowledgement; effect requires reconciliation"
            );
        }
        if byte[0] == b'\n' {
            break;
        }
        answer.push(byte[0]);
    }
    if answer.len() > 4096 {
        bail!("manual checkpoint notes exceed 4096 bytes");
    }
    let answer = String::from_utf8(answer).context("manual acknowledgement must be UTF-8")?;
    let answer = answer.trim();
    let notes = answer
        .strip_prefix("acknowledge")
        .filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
        .context("manual checkpoint not acknowledged; effect requires reconciliation")?
        .trim();
    Ok(
        json!({"attribution":if effect(step) == "read_only" {"already_satisfied"} else {"performed"},"acknowledged":true,"notes":notes}),
    )
}

/// What a later run does with a step an earlier run left unfinished.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Done,
    Retry,
    Probe,
    NeedsOperator(String),
}

fn is_merge(step: &Value) -> bool {
    matches!(step["type"].as_str(), Some("merge_pr" | "merge_branch"))
}

pub(crate) fn reconcile(step: &Value, record: &Value) -> Decision {
    if record["status"] == "succeeded" {
        return Decision::Done;
    }
    if let Some(reason) = record["needsDecision"].as_str() {
        return Decision::NeedsOperator(reason.to_owned());
    }
    match record["attribution"].as_str() {
        None => Decision::Retry,
        Some("performed" | "already_satisfied") if record["output"].is_object() => Decision::Done,
        Some("performed" | "already_satisfied") => Decision::Retry,
        Some(_) if is_merge(step) => {
            if step["type"] == "merge_branch" && !record["before"]["revision"].is_string() {
                Decision::NeedsOperator(
                    "the branch merge was started, but the target tip before it was not recorded, so Knit cannot compare"
                        .into(),
                )
            } else {
                Decision::Probe
            }
        }
        // The command returned, so it is not running any more: run it again,
        // as a fresh apply would.
        Some(_) if record["quiesced"] == true => Decision::Retry,
        Some(_) if recovery(step).get("probe").is_some() => Decision::Probe,
        Some(_) => Decision::NeedsOperator(
            "it was still running when Knit stopped, and the step declares no probe that could tell what it changed"
                .into(),
        ),
    }
}

/// True when nothing an earlier run started can still be running and every
/// step can be decided by Knit or has been decided by an operator.
pub(crate) fn run_is_quiescent(run: &Value) -> bool {
    let planned = run["plan"]["steps"].as_array().cloned().unwrap_or_default();
    run["steps"].as_array().into_iter().flatten().all(|record| {
        let step = planned
            .iter()
            .find(|step| step["id"] == record["id"])
            .unwrap_or(record);
        !matches!(reconcile(step, record), Decision::NeedsOperator(_))
            && !matches!(
                record["recovery"]["status"].as_str(),
                Some("running" | "uncertain")
            )
            && !record["attempts"]
                .as_array()
                .is_some_and(|attempts| attempts.iter().any(|a| a["status"] == "running"))
    })
}

fn bundle_command(run: &Value) -> String {
    match run["bundleId"].as_str() {
        Some(bundle) => format!("knit --bundle {bundle} land"),
        None => "knit land".into(),
    }
}

fn mark_advice(run: &Value, run_path: &Path, id: &str, reason: &str) -> String {
    let resume = format!(
        "{} resume --run {} --mark {id}",
        bundle_command(run),
        run_path.display()
    );
    format!(
        "Knit cannot tell whether step {id} took effect: {reason}. Check it, then run `{resume}=applied` if it did, or `{resume}=absent` if it did not"
    )
}

/// The one command that continues `run`, or why nothing does.
pub(crate) fn next_line(run: &Value, run_path: &Path) -> String {
    let land = bundle_command(run);
    let path = run_path.display();
    let planned = run["plan"]["steps"].as_array().cloned().unwrap_or_default();
    for record in run["steps"].as_array().into_iter().flatten() {
        let step = planned
            .iter()
            .find(|step| step["id"] == record["id"])
            .unwrap_or(record);
        if let (Decision::NeedsOperator(reason), Some(id)) =
            (reconcile(step, record), record["id"].as_str())
        {
            return format!("Next: {}.", mark_advice(run, run_path, id, &reason));
        }
    }
    if run["recoveryStartedAt"].is_string() {
        if run["recoveryStatus"] == "restored" {
            return format!("Next: nothing continues this run: it was recovered. Start a new landing with `{land} apply`.");
        }
        return format!("Next: `{land} recover --run {path} --apply` retries the unfinished recovery; forward resume is blocked once recovery has started.");
    }
    format!("Next: `{land} resume --run {path}` continues this landing.")
}

/// Record an operator's answer for steps Knit cannot decide.
fn apply_marks(run: &mut Value, plan: &Value, marks: &[String]) -> Result<()> {
    let (steps, _) = compile(plan)?;
    for mark in marks {
        let (id, state) = mark
            .split_once('=')
            .filter(|(_, state)| matches!(*state, "applied" | "absent"))
            .with_context(|| format!("--mark {mark}: write it as STEP=applied or STEP=absent"))?;
        let step = steps
            .iter()
            .find(|s| s["id"] == id)
            .with_context(|| format!("--mark {mark}: this run's plan has no step {id}"))?;
        let record = run["steps"]
            .as_array_mut()
            .and_then(|records| records.iter_mut().find(|s| s["id"] == id))
            .with_context(|| format!("--mark {mark}: this run has no step {id}"))?;
        if record["status"] == "succeeded" {
            bail!("--mark {mark}: step {id} already succeeded, so there is nothing to decide");
        }
        let at = now_iso();
        if state == "applied" {
            let output = match step["type"].as_str() {
                Some("merge_pr") if record["reviewBefore"]["targetBranch"].is_string() => {
                    let before = &record["reviewBefore"];
                    json!({"attribution":"performed","publicationUrl":before["publicationUrl"],"source":before["source"],"targetBranch":before["targetBranch"]})
                }
                Some("merge_branch") if record["before"]["revision"].is_string() => {
                    json!({"attribution":"performed","targetBranch":record["before"]["targetBranch"]})
                }
                Some("merge_pr" | "merge_branch") => bail!(
                    "--mark {mark}: step {id} never started its merge, so it cannot have merged; resume without --mark"
                ),
                _ => json!({"attribution":"performed","operatorMark":true}),
            };
            record["attribution"] = json!("performed");
            record["output"] = output;
        } else if let Some(fields) = record.as_object_mut() {
            fields.remove("attribution");
            fields.remove("output");
        }
        if let Some(fields) = record.as_object_mut() {
            fields.remove("needsDecision");
        }
        record["quiesced"] = json!(true);
        record["operatorMark"] = json!({"state": state, "at": at});
    }
    Ok(())
}

/// Holding the landing locks proves that the previous owner and every
/// process group it started are gone, so an attempt it left `running` was
/// interrupted. Restorations keep theirs for their own reconciliation probe.
fn interrupt_dead_attempts(run: &mut Value) -> bool {
    let mut changed = false;
    for step in run["steps"].as_array_mut().into_iter().flatten() {
        let attempts = step.get_mut("attempts").and_then(Value::as_array_mut);
        for attempt in attempts.into_iter().flatten() {
            if attempt["status"] == "running"
                && !matches!(
                    attempt["phase"].as_str(),
                    Some("restore" | "verify-restored")
                )
            {
                attempt["status"] = json!("interrupted");
                changed = true;
            }
        }
    }
    changed
}

fn forward_step(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<()> {
    let id = step["id"].as_str().unwrap();
    let (result, records) = super::super::git_progress::scope(&format!("{id}/forward"), || {
        forward_step_inner(step, plan, bundle, roots, journal)
    });
    record_git_commands(journal, id, records)?;
    result
}

fn forward_step_inner(
    step: &Value,
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<()> {
    if super::super::process::cancellation_requested() {
        bail!("landing cancelled before scheduling another effect");
    }
    let id = step["id"].as_str().unwrap();
    let r = recovery(step);
    let mut old = journal.step(id);
    match reconcile(step, &old) {
        Decision::Done => return finish_done(step, plan, bundle, roots, journal, &old),
        Decision::Retry => {}
        Decision::Probe => match probe(step, plan, bundle, roots, journal, &old)? {
            Probed::Applied(output) => {
                journal.edit_step(id, |s| {
                    s["attribution"] = output["attribution"].clone();
                    s["output"] = output;
                    s["quiesced"] = json!(true);
                })?;
                return finish_done(step, plan, bundle, roots, journal, &journal.step(id));
            }
            Probed::Absent => {}
            Probed::Operator(reason) => {
                journal.edit_step(id, |s| s["needsDecision"] = json!(reason))?;
                bail!("{id}: Knit cannot tell whether it took effect: {reason}")
            }
        },
        Decision::NeedsOperator(reason) => {
            bail!("{id}: Knit cannot tell whether it took effect: {reason}")
        }
    }
    if old["attribution"].is_string() {
        // The earlier attempt stays in `attempts`; this one starts clean.
        journal.edit_step(id, |s| {
            if let Some(record) = s.as_object_mut() {
                record.remove("attribution");
                record.remove("output");
            }
            s["quiesced"] = json!(true);
        })?;
        old = journal.step(id);
    }
    if super::gates::is_gate(step) {
        return gate(step, plan, bundle, roots, journal);
    }
    let command_roots = if matches!(step["type"].as_str(), Some("run" | "deploy"))
        && step["repoId"].is_string()
        && step["deploymentMode"] != "push"
    {
        let bound = pinned_roots(step, roots, journal, "forward")?;
        let record = journal.step(id);
        let fingerprint = command_fingerprint(step, &record);
        let key = environment_key(plan, step, bundle)?;
        journal.edit_step(id, |s| {
            s["fingerprint"] = json!(fingerprint);
            s["environmentKey"] = json!(key);
        })?;
        if old["status"] == "pending" && step["cache"] == "unchanged" && !journal.no_cache {
            if let Some(previous) = latest_environment_step(journal, id, &key)? {
                if previous["status"] == "succeeded"
                    && previous["fingerprint"] == fingerprint
                    && previous["sourceRecoveryStarted"] != true
                    && previous["recovery"]["status"].is_null()
                {
                    let reused = json!({"runId":previous["sourceRunId"],"stepId":id,
                        "finishedAt":previous["finishedAt"],"fingerprint":fingerprint});
                    let revisions = record["sourceRevisions"].clone();
                    let short: Vec<String> = revisions
                        .as_object()
                        .into_iter()
                        .flat_map(|m| m.iter())
                        .filter_map(|(repo, sha)| {
                            sha.as_str()
                                .map(|sha| format!("{repo}:{}", &sha[..sha.len().min(12)]))
                        })
                        .collect();
                    journal.edit_step(id, |s| {
                        s["status"] = json!("succeeded");
                        s["startedAt"] = json!(now_iso());
                        s["finishedAt"] = json!(now_iso());
                        s["attribution"] = json!("already_satisfied");
                        s["sourceRevisions"] = revisions;
                        s["quiesced"] = json!(true);
                        s["reusedOutput"] = previous
                            .get("reusedOutput")
                            .cloned()
                            .unwrap_or_else(|| previous["output"].clone());
                        s["output"] = json!({"attribution":"already_satisfied","reused":reused});
                    })?;
                    eprintln!(
                        "[{id}] unchanged since run {} ({}); reused",
                        previous["sourceRunId"],
                        short.join(", ")
                    );
                    return Ok(());
                }
            }
        }
        if old["status"] == "pending"
            && step["cache"] == "unchanged"
            && !journal.no_cache
            && super::branch_checkout::enabled(step)
        {
            let repo = step["repoId"].as_str().unwrap();
            let root = roots.get(repo).context("branch checkout binding missing")?;
            let revision = record["sourceRevisions"][repo]
                .as_str()
                .context("branch checkout revision missing")?;
            // Check out the tip the probe recorded, from the remote it read.
            let snapshot = journal.snapshot();
            let routed = super::branch_checkout::routed_step(
                step,
                &snapshot["plan"],
                &snapshot["sourceBundle"],
            );
            super::branch_checkout::prepare(root, &routed["checkout"], Some(revision))?;
        }
        Some(bound)
    } else {
        None
    };
    journal.edit_step(id, |s| {
        s["status"] = json!("running");
        s["startedAt"] = json!(now_iso());
    })?;
    if r["mode"] == "command" && !old["capture"].is_object() {
        let receipt = run_command_bound(
            step,
            &r["capture"],
            roots,
            journal,
            "capture",
            None,
            command_roots.as_ref(),
        )?;
        require_success(&receipt)?;
        let capture: Value = serde_json::from_str(receipt["stdout"].as_str().unwrap_or(""))?;
        if !capture.is_object() {
            bail!("{id}: capture stdout must be JSON object");
        }
        journal.edit_step(id, |s| s["capture"] = capture)?;
    }
    if super::super::process::cancellation_requested() {
        bail!("landing cancelled before forward effect");
    }
    // Merge steps record their intent immediately before the merge call: all
    // they do before it only reads.
    if !is_merge(step) {
        journal.edit_step(id, |s| {
            s["attribution"] = json!(if effect(step) == "read_only" {
                "already_satisfied"
            } else {
                "uncertain"
            });
            s["intentAt"] = json!(now_iso());
            s["quiesced"] = json!(false);
        })?;
    }
    let result = if step["type"] == "manual" {
        manual_checkpoint(step)
    } else if matches!(step["type"].as_str(), Some("run" | "deploy"))
        && step["deploymentMode"] != "push"
    {
        let capture = journal.step(id).get("capture").cloned();
        let receipt = run_command_bound(
            step,
            step,
            roots,
            journal,
            "forward",
            capture.as_ref(),
            command_roots.as_ref(),
        );
        journal.edit_step(id, |s| {
            if let Ok(receipt) = &receipt {
                for stream in ["stdout", "stderr"] {
                    s[stream] = receipt[stream].as_str().map_or(Value::Null, |text| {
                        json!(super::super::process::tail(
                            text,
                            super::super::process::RECORDED_OUTPUT_BYTES
                        ))
                    });
                }
                s["exitCode"] = receipt["exitCode"].clone();
            }
            s["quiesced"] = json!(true);
        })?;
        let receipt = receipt?;
        require_success(&receipt).map(|()|json!({"attribution":if effect(step)=="read_only" || receipt["output"]["attribution"]=="already_satisfied" {"already_satisfied"}else{"performed"},"receipt":receipt["output"]}))
    } else {
        provider_step(step, plan, bundle, roots, journal)
    };
    match result {
        Ok(mut output) => {
            journal.edit_step(id, |s| {
                s["attribution"] = output["attribution"].clone();
                s["output"] = output.clone();
                s["quiesced"] = json!(true);
            })?;
            pin_merge_result(step, bundle, roots, &mut output)?;
            journal.edit_step(id, |s| {
                s["status"] = json!("succeeded");
                s["output"] = output;
                s["finishedAt"] = json!(now_iso());
            })
        }
        Err(e) => {
            // A typed no-effect refusal (target drift guard, integration
            // source provenance) happened before anything the step did: it is
            // safely retryable, so it must not linger as an uncertain,
            // unquiesced effect that only a recovery probe could clear.
            let known_no_effect = e
                .downcast_ref::<super::mergeability::KnownNoEffect>()
                .is_some();
            // Every call this step made has returned, so nothing of it runs.
            journal.edit_step(id, |s| {
                s["status"] = json!("failed");
                s["error"] = json!(format!("{e:#}"));
                s["finishedAt"] = json!(now_iso());
                if known_no_effect {
                    if let Some(record) = s.as_object_mut() {
                        record.remove("attribution");
                    }
                }
                s["quiesced"] = json!(true);
            })?;
            Err(e)
        }
    }
}

fn resources(step: &Value, roots: &Roots, steps: &[Value]) -> BTreeSet<String> {
    let mut locks: BTreeSet<_> = strings(&step["locks"]).into_iter().collect();
    fn visit(
        id: &str,
        steps: &[Value],
        roots: &Roots,
        seen: &mut BTreeSet<String>,
        locks: &mut BTreeSet<String>,
    ) {
        if !seen.insert(id.into()) {
            return;
        }
        if let Some(s) = steps.iter().find(|s| s["id"] == id) {
            for source in strings(&s["sourceRepos"]) {
                if let Some(root) = roots.get(&source) {
                    locks.insert(format!("checkout:{}", root.display()));
                }
            }
            if let Some(root) = s["repoId"].as_str().and_then(|r| roots.get(r)) {
                locks.insert(format!("checkout:{}", root.display()));
            }
            for n in strings(&s["needs"]) {
                visit(&n, steps, roots, seen, locks);
            }
        }
    }
    for source in strings(&step["sourceRepos"]) {
        if let Some(root) = roots.get(&source) {
            locks.insert(format!("checkout:{}", root.display()));
        }
    }
    for need in strings(&step["needs"]) {
        visit(&need, steps, roots, &mut BTreeSet::new(), &mut locks);
    }

    for need in strings(&step["requires"]) {
        if let Some(repo) = need.strip_prefix("merge-") {
            if let Some(root) = roots.get(repo) {
                locks.insert(format!("checkout:{}", root.display()));
            }
        }
    }
    if let Some(root) = step["repoId"].as_str().and_then(|r| roots.get(r)) {
        locks.insert(format!("checkout:{}", root.display()));
    }
    locks
}
fn forward(plan: &Value, bundle: &Value, roots: &Roots, journal: &Journal) -> Result<()> {
    if journal.snapshot()["recoveryStartedAt"].is_string() {
        bail!("recovery has started; forward resume is permanently blocked");
    }
    let (steps, waves) = compile(plan)?;
    let max = usize::try_from(plan["maxParallel"].as_u64().unwrap_or(4))
        .context("maxParallel exceeds runner capacity range")?;
    for wave in waves {
        let mut pending: Vec<_> = wave
            .iter()
            .filter_map(|id| steps.iter().find(|s| s["id"] == *id))
            .filter(|s| journal.step(s["id"].as_str().unwrap())["status"] != "succeeded")
            .collect();
        while !pending.is_empty() {
            let mut used = BTreeSet::new();
            let mut batch = vec![];
            let mut rest = vec![];
            let mut exclusive = false;
            for s in pending {
                let locks = resources(s, roots, &steps);
                let terminal = needs_terminal(s);
                if !exclusive
                    && (!terminal || batch.is_empty())
                    && batch.len() < max
                    && used.is_disjoint(&locks)
                {
                    exclusive = terminal;
                    used.extend(locks);
                    batch.push(s);
                } else {
                    rest.push(s);
                }
            }
            pending = rest;
            let results = std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .into_iter()
                    .map(|s| {
                        scope.spawn(move || {
                            let result = forward_step(s, plan, bundle, roots, journal);
                            if let Some(e) = result.as_ref().err().filter(|e| {
                                e.downcast_ref::<super::gates::LandingPaused>().is_none()
                            }) {
                                journal.edit_step(s["id"].as_str().unwrap(), |r| {
                                    r["status"] = json!("failed");
                                    r["error"] = json!(format!("{e:#}"));
                                })?;
                            }
                            result
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("landing worker panicked")))
                    })
                    .collect::<Vec<_>>()
            });
            // Joining the entire batch is mandatory before compensation. A
            // real failure outranks a gate that paused in the same batch.
            let mut paused = None;
            for result in results {
                if let Err(e) = result {
                    if e.downcast_ref::<super::gates::LandingPaused>().is_some() {
                        paused.get_or_insert(e);
                    } else {
                        return Err(e);
                    }
                }
            }
            if let Some(paused) = paused {
                return Err(paused);
            }
            if super::super::process::cancellation_requested() {
                bail!("landing cancelled");
            }
        }
    }
    Ok(())
}

/// Steps recovery would have to undo whose effect nobody can decide yet.
fn undecidable_for_recovery(plan: &Value, run: &Value) -> Result<Vec<(String, String)>> {
    let (steps, _) = compile(plan)?;
    let mut found = Vec::new();
    for step in &steps {
        let Some(record) = run["steps"]
            .as_array()
            .and_then(|a| a.iter().find(|s| s["id"] == step["id"]))
        else {
            continue;
        };
        if record["attribution"] != "uncertain"
            || effect(step) == "read_only"
            || record["recovery"]["status"] == "succeeded"
        {
            continue;
        }
        if let Decision::NeedsOperator(reason) = reconcile(step, record) {
            found.push((step["id"].as_str().unwrap_or_default().to_owned(), reason));
        }
    }
    Ok(found)
}

fn compensation(plan: &Value, bundle: &Value, roots: &Roots, journal: &Journal) -> Result<()> {
    if journal.snapshot()["recoveryStartedAt"].is_null() {
        // Settle uncertain merges first: reading a review or a branch changes
        // nothing, and recovery must not start on an effect it cannot decide.
        let (steps, _) = compile(plan)?;
        for step in steps.iter().filter(|step| is_merge(step)) {
            let id = step["id"].as_str().unwrap();
            let record = journal.step(id);
            if record["attribution"] != "uncertain" || reconcile(step, &record) != Decision::Probe {
                continue;
            }
            match probe(step, plan, bundle, roots, journal, &record)? {
                Probed::Applied(output) => journal.edit_step(id, |s| {
                    s["attribution"] = output["attribution"].clone();
                    s["output"] = output;
                    s["quiesced"] = json!(true);
                })?,
                Probed::Absent => journal.edit_step(id, |s| {
                    if let Some(record) = s.as_object_mut() {
                        record.remove("attribution");
                    }
                    s["quiesced"] = json!(true);
                })?,
                Probed::Operator(reason) => {
                    journal.edit_step(id, |s| s["needsDecision"] = json!(reason))?
                }
            }
        }
        let undecided = undecidable_for_recovery(plan, &journal.snapshot())?;
        if !undecided.is_empty() {
            bail!(
                "Recovery did not start, and nothing was changed: Knit cannot decide what {}",
                undecided
                    .iter()
                    .map(|(id, reason)| format!("{id} did: {reason}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        }
    }
    journal.edit(|r| {
        if r.get("recoveryStartedAt").is_none() {
            r["recoveryStartedAt"] = json!(now_iso());
        }
        r["recoveryStatus"] = json!("running");
    })?;
    let (steps, waves) = compile(plan)?;
    let mut manual: Vec<String> = vec![];
    let mut failures: Vec<String> = vec![];
    let mut restored = 0;
    let mut service_unresolved = false;
    for id in waves.iter().rev().flatten() {
        let step = steps.iter().find(|s| s["id"] == *id).unwrap();
        let record = journal.step(id);
        let r = recovery(step);
        if record["recovery"]["status"] == "succeeded" {
            if matches!(effect(step), "deployment" | "external") {
                restored += 1;
            }
            continue;
        }
        if matches!(
            record["attribution"].as_str(),
            None | Some("already_satisfied")
        ) || effect(step) == "read_only"
        {
            continue;
        }
        fn depends_on(
            candidate: &str,
            required: &str,
            steps: &[Value],
            seen: &mut BTreeSet<String>,
        ) -> bool {
            if !seen.insert(candidate.into()) {
                return false;
            }
            steps
                .iter()
                .find(|s| s["id"] == candidate)
                .is_some_and(|s| {
                    strings(&s["needs"])
                        .iter()
                        .any(|n| n == required || depends_on(n, required, steps, seen))
                })
        }
        let blockers: Vec<String> = failures
            .iter()
            .chain(manual.iter())
            .filter(|other| depends_on(other, id, &steps, &mut BTreeSet::new()))
            .cloned()
            .collect();
        if !blockers.is_empty() {
            failures.push(id.clone());
            if matches!(effect(step), "deployment" | "external") {
                service_unresolved = true;
            }
            journal.edit_step(id, |s| {
                s["recovery"] = json!({"status":"blocked","blockedBy":blockers})
            })?;
            continue;
        }
        let attempt = (|| -> Result<()> {
            let mut record = record.clone();
            if record["attribution"] == "uncertain" {
                match reconcile(step, &record) {
                    Decision::Probe if !is_merge(step) => {
                        let probe = r.get("probe").context("step declares no probe")?;
                        let receipt = run_command(
                            step,
                            probe,
                            roots,
                            journal,
                            "probe",
                            record.get("capture"),
                        )?;
                        require_success(&receipt)?;
                        let observed: Value =
                            serde_json::from_str(receipt["stdout"].as_str().unwrap_or(""))?;
                        if observed["quiesced"] != true {
                            bail!("probe has not confirmed quiescence");
                        }
                        journal.edit_step(id, |s| s["quiesced"] = json!(true))?;
                        match observed["status"].as_str() {
                            Some("absent") => {
                                journal.edit_step(id, |s| {
                                    s["attribution"] = json!("already_satisfied")
                                })?;
                                return Ok(());
                            }
                            Some("applied" | "partial") => (),
                            _ => bail!("probe cannot attribute effect"),
                        }
                    }
                    Decision::Probe => match probe(step, plan, bundle, roots, journal, &record)? {
                        Probed::Applied(output) => {
                            journal.edit_step(id, |s| {
                                s["attribution"] = output["attribution"].clone();
                                s["output"] = output;
                                s["quiesced"] = json!(true);
                            })?;
                            record = journal.step(id);
                        }
                        Probed::Absent => {
                            journal.edit_step(id, |s| {
                                s["attribution"] = json!("already_satisfied");
                                s["quiesced"] = json!(true);
                            })?;
                            return Ok(());
                        }
                        Probed::Operator(reason) => {
                            journal.edit_step(id, |s| s["needsDecision"] = json!(reason))?;
                            bail!("{reason}")
                        }
                    },
                    Decision::NeedsOperator(reason) => bail!("{reason}"),
                    Decision::Done | Decision::Retry => {}
                }
            }
            match r["mode"].as_str() {
                Some("command") => {
                    let outstanding: Vec<Value> = record["attempts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|a| {
                            matches!(a["phase"].as_str(), Some("restore" | "verify-restored"))
                                && a["status"] == "running"
                        })
                        .cloned()
                        .collect();
                    for prior in &outstanding {
                        let probe = r.get("probe").context("interrupted restore needs its own quiescence reconciliation before retry")?;
                        let mut probe = probe.clone();
                        if !probe["env"].is_object() {
                            probe["env"] = json!({});
                        }
                        probe["env"]["KNIT_LAND_RECONCILE_ATTEMPT_ID"] = prior["id"].clone();
                        let receipt = run_command(
                            step,
                            &probe,
                            roots,
                            journal,
                            "probe-restore",
                            record.get("capture"),
                        )?;
                        require_success(&receipt)?;
                        let observed: Value =
                            serde_json::from_str(receipt["stdout"].as_str().unwrap_or(""))?;
                        if observed["quiesced"] != true
                            || observed["phase"] != prior["phase"]
                            || observed["attemptId"] != prior["id"]
                        {
                            bail!("interrupted restore probe must confirm this reverse attempt is quiescent");
                        }
                        journal.edit_step(id, |s| {
                            let a = s["attempts"]
                                .as_array_mut()
                                .unwrap()
                                .iter_mut()
                                .find(|a| a["id"] == prior["id"])
                                .unwrap();
                            a["status"] = json!("reconciled");
                            a["reconciliation"] = observed;
                        })?;
                    }
                    let capture = record
                        .get("capture")
                        .filter(|v| v.is_object())
                        .context("no durable before-state capture")?;
                    journal.edit_step(id, |s| {
                        s["recovery"] = json!({"status":"running","startedAt":now_iso()})
                    })?;
                    let result = run_command(step, &r, roots, journal, "restore", Some(capture))?;
                    require_success(&result)?;
                    let verify = run_command(
                        step,
                        &r["verify"],
                        roots,
                        journal,
                        "verify-restored",
                        Some(capture),
                    )?;
                    require_success(&verify)?;
                    journal.edit_step(id,|s|s["recovery"]=json!({"status":"succeeded","finishedAt":now_iso(),"verification":verify}))?;
                    if matches!(effect(step), "deployment" | "external") {
                        restored += 1;
                    }
                }
                Some("revert_pr") if record["attribution"] == "performed" => {
                    let typed: crate::model::ChangeGroup = serde_json::from_value(bundle.clone())?;
                    let repo = typed
                        .repos
                        .iter()
                        .find(|r| Some(r.id.as_str()) == step["repoId"].as_str())
                        .context("unknown repo")?;
                    let forge = crate::providers::for_repo(repo)?;
                    let mut target = provider_target(
                        roots,
                        forge.as_ref(),
                        repo,
                        crate::providers::publication_for_repo(&typed, &repo.id)
                            .map(|p| p.base_branch.as_str())
                            .unwrap_or(&repo.base_branch),
                    )?;
                    restore_review_receipt_target(&mut target, &record["output"])?;
                    let pub_ = crate::providers::publication_for_repo(&typed, &repo.id)
                        .context("missing publication")?;
                    // A crash while proposing a revert requires explicit reconciliation;
                    // never blindly create a second compensation PR.
                    if matches!(
                        record["recovery"]["status"].as_str(),
                        Some("running" | "uncertain")
                    ) {
                        bail!("source revert proposal needs reconciliation before retry");
                    }
                    journal.edit_step(id, |s| s["recovery"] = json!({"status":"running"}))?;
                    let (url, _) = crate::commands::revert::create_review(forge.as_ref(), &target, repo, &pub_.url, "Revert landing change", "Source compensation for a landing run; deployment restoration is recorded separately.")?;
                    journal.edit_step(id, |s| {
                        s["recovery"] =
                            json!({"status":"succeeded","sourceStatus":"revert_proposed","url":url})
                    })?;
                    journal.edit(|r| r["sourceStatus"] = json!("revert_proposed"))?;
                }
                _ => {
                    manual.push(id.clone());
                    if matches!(effect(step), "deployment" | "external") {
                        service_unresolved = true;
                    } else {
                        journal.edit(|r| r["sourceStatus"] = json!("partial"))?;
                    }
                    journal.edit_step(id, |s| {
                        s["recovery"] = json!({"status":"manual","reason":r["reason"]})
                    })?;
                }
            }
            Ok(())
        })();
        if let Err(e) = attempt {
            if matches!(effect(step), "deployment" | "external") {
                service_unresolved = true;
            } else {
                journal.edit(|r| r["sourceStatus"] = json!("partial"))?;
            }
            failures.push(id.clone());
            journal.edit_step(id,|s|{
            let uncertain=(r["mode"]=="revert_pr" && matches!(s["recovery"]["status"].as_str(),Some("running"|"uncertain"))) || s["attempts"].as_array().is_some_and(|a| a.iter().any(|a| matches!(a["phase"].as_str(),Some("restore"|"verify-restored")) && a["status"]=="running"));
            s["recovery"]=json!({"status":if uncertain{"uncertain"}else{"failed"},"error":format!("{e:#}")});
        })?;
        }
    }
    journal.edit(|r| {
        r["recoveryStatus"] = json!(if !failures.is_empty() {
            "failed"
        } else if !manual.is_empty() {
            "manual"
        } else {
            "restored"
        });
        r["serviceStatus"] = json!(if !service_unresolved {
            if restored > 0 {
                "restored"
            } else {
                "unchanged"
            }
        } else if restored > 0 {
            "partially_restored"
        } else {
            "unknown"
        });
    })?;
    if !failures.is_empty() || !manual.is_empty() {
        bail!(
            "recovery incomplete; failed: {}; manual: {}",
            failures.join(", "),
            manual.join(", ")
        );
    }
    Ok(())
}

/// The exclusion domain of a landing: its project in this workspace, or its
/// bundle when the plan has no project.
fn landing_scope(plan: &Value, workspace: &Path) -> String {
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
fn legacy_scope(plan: &Value) -> &str {
    plan["sourceProjectId"].as_str().unwrap_or("local")
}

fn lock_name(key: &str) -> String {
    format!("{}.lock", canonical_hash(&json!(key)))
}

fn generation_name(scope: &str) -> String {
    format!("{}.generation.json", canonical_hash(&json!(scope)))
}

/// Generation records earlier releases wrote for this plan's domain.
fn legacy_generations(plan: &Value) -> Result<Vec<PathBuf>> {
    let name = generation_name(legacy_scope(plan));
    Ok(vec![
        ownership_dir()?.join(&name),
        legacy_ownership_dir().join(name),
    ])
}

/// Why a new landing cannot start while `record` is unresolved, ending with
/// the command that resolves it.
fn unresolved_generation(file: &Path, record: &Value, workspace: &Path) -> String {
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

fn lock_resources(plan: &Value, roots: &Roots, scope: &str) -> Result<Ownership> {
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
        let holder = super::super::ownership::assess(&earlier);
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
    super::super::ownership::sweep_owner_records(&dir);
    Ok(Ownership {
        _locks: locks,
        _owner: owner,
    })
}
fn new_run(plan: &Value, plan_path: &Path, bundle: &Value) -> Value {
    json!({"schemaVersion":"0.2","kind":"KnitLandRun","id":unique_id("land-run"),"planId":plan["id"],"bundleId":plan["bundleId"],"provider":plan["provider"],"planPath":absolute(plan_path).unwrap_or_else(|_|plan_path.into()),"planHash":canonical_hash(plan),"plan":plan,"sourceBundle":bundle,"status":"pending","createdAt":now_iso(),"updatedAt":now_iso(),"serviceStatus":"unchanged","sourceStatus":"unchanged","finalization":{},"steps":plan["steps"].as_array().unwrap().iter().map(|s|json!({"id":s["id"],"type":s["type"],"repoId":s["repoId"],"status":"pending"})).collect::<Vec<_>>()})
}
pub(super) fn verify_run(run: &Value, plan: &Value) -> Result<()> {
    if run["schemaVersion"] != "0.2"
        || run["kind"] != "KnitLandRun"
        || !run["id"].is_string()
        || run["bundleId"] != plan["bundleId"]
        || run["planId"] != plan["id"]
    {
        bail!("run identity does not match its immutable plan");
    }
    let planned = plan["steps"].as_array().context("plan steps required")?;
    let recorded = run["steps"].as_array().context("run steps required")?;
    let ids: BTreeSet<_> = recorded.iter().filter_map(|s| s["id"].as_str()).collect();
    if ids.len() != recorded.len() || planned.len() != recorded.len() {
        bail!("run steps differ from immutable plan");
    }
    for step in planned {
        let receipt = recorded
            .iter()
            .find(|s| s["id"] == step["id"])
            .context("run steps differ from immutable plan")?;
        if receipt["type"] != step["type"]
            || receipt["repoId"] != step["repoId"]
            || !matches!(
                receipt["status"].as_str(),
                Some("pending" | "running" | "failed" | "succeeded")
            )
        {
            bail!("run step identity/status does not match immutable plan");
        }
        if let Some(attribution) = receipt.get("attribution") {
            if !matches!(
                attribution.as_str(),
                Some("performed" | "already_satisfied" | "uncertain")
            ) {
                bail!("unknown effect attribution in run");
            }
        }
    }

    if run["planHash"] != canonical_hash(plan) || run["planHash"] != canonical_hash(&run["plan"]) {
        bail!(
            "saved plan changed after this run started; resume requires the exact immutable plan"
        );
    }
    Ok(())
}
fn finalize(plan: &Value, bundle: &mut Value, journal: &Journal, out: &Path) -> Result<()> {
    let r = journal.snapshot();
    *bundle = journal.bundle.lock().unwrap().clone();
    let mut typed: crate::model::ChangeGroup = serde_json::from_value(bundle.clone())?;
    let run_id = r["id"].as_str().unwrap();
    let merges = super::ledger::completed_merges(&r, bundle)?;
    let repos = super::ledger::merge_repos(&merges);
    let urls = super::ledger::merge_urls(&merges);
    let no_merges = super::ledger::no_source_merges(&r);
    anyhow::ensure!(
        !merges.is_empty() || no_merges,
        "landing lacks completed source merge receipts"
    );
    let mut verification = None;
    if let Some(node) = typed
        .nodes
        .iter_mut()
        .find(|n| n.node_type == "feature.landed" && n.run_id.as_deref() == Some(run_id))
    {
        verification = node.revert_verification.clone();
        // A crash or old version may have persisted the summary before cleanup.
        // Resume repairs only missing evidence; it never appends a second landing.
        anyhow::ensure!(
            node.plan_id.as_deref() == plan["id"].as_str(),
            "landing node plan differs from run"
        );
        anyhow::ensure!(
            node.repo_ids
                .as_ref()
                .map(|ids| ids.iter().collect::<BTreeSet<_>>())
                == Some(repos.iter().collect()),
            "landing node repositories differ from run"
        );
        anyhow::ensure!(
            node.publication_urls.is_empty()
                || node.publication_urls.iter().collect::<BTreeSet<_>>() == urls.iter().collect(),
            "landing node publications differ from run"
        );
        anyhow::ensure!(
            node.landing
                .as_ref()
                .is_none_or(|landing| landing.branch_only != Some(true))
                || super::ledger::branch_only(&merges),
            "branch-only landing node differs from review merge receipts"
        );
        anyhow::ensure!(
            node.landing
                .as_ref()
                .and_then(|l| l.merge_mode.as_deref())
                .is_none()
                || (no_merges
                    && node.landing.as_ref().and_then(|l| l.merge_mode.as_deref()) == Some("none")),
            "landing merge mode differs from run"
        );
        if no_merges {
            node.landing
                .as_mut()
                .context("no-merge node lacks landing destination")?
                .merge_mode = Some("none".into());
        }
        if node.publication_urls.is_empty() {
            node.publication_urls = urls;
        }
        if super::ledger::branch_only(&merges) {
            let landing = node
                .landing
                .as_mut()
                .context("branch-only node lacks landing destination")?;
            landing.branch_only = Some(true);
        }
    } else {
        if plan["terminal"] != false {
            if let Some(compensation) =
                crate::commands::revert::compensation_landed(&typed, &urls).cloned()
            {
                if let Ok(started) =
                    chrono::DateTime::parse_from_rfc3339(r["createdAt"].as_str().unwrap_or(""))
                {
                    let seconds = (chrono::Utc::now() - started.with_timezone(&chrono::Utc))
                        .num_milliseconds() as f64
                        / 1000.0;
                    println!(
                        "Merged {} revert review{} in {seconds:.1}s",
                        urls.len(),
                        if urls.len() == 1 { "" } else { "s" }
                    );
                }
                verification = Some(crate::commands::revert::verify_landed_revert(
                    &journal.workspace,
                    &typed,
                    &compensation,
                    &urls,
                )?);
            }
        }
        let mut node = crate::model::BundleNode::feature_landed(
            unique_id("land"),
            now_iso(),
            plan["id"].as_str().unwrap().into(),
            run_id.into(),
            plan["provider"].as_str().unwrap_or("github").into(),
            repos,
            urls,
            Some(crate::model::NodeLanding {
                merge_mode: no_merges.then(|| "none".into()),
                branch_only: super::ledger::branch_only(&merges).then_some(true),
                terminal: plan["terminal"] != false,
                lane: plan["lane"].as_str().map(str::to_owned),
                target_branch: plan["targetBranch"].as_str().map(str::to_owned),
            }),
        );
        node.revert_verification = verification.clone();
        typed.nodes.push(node);
    }
    let unverified = verification.as_ref().is_some_and(|v| !v.verified);
    let bundle_id = typed.id.clone();
    if plan["terminal"] != false
        && !unverified
        && typed.state != Some(crate::model::BundleState::Archived)
    {
        typed.state = Some(crate::model::BundleState::Archived);
        typed.archived_at = Some(now_iso());
        typed.nodes.push(crate::model::BundleNode::feature_archived(
            unique_id("archive"),
            now_iso(),
            Some("landed".into()),
        ));
    }
    typed.head_node_id = typed.nodes.last().map(|n| n.id.clone());
    typed.updated_at = now_iso();
    *bundle = crate::model::preserve_bundle_extensions(bundle, serde_json::to_value(typed)?)?;
    *journal.bundle.lock().unwrap() = bundle.clone();
    durable(out, bundle)?;
    journal.edit(|r| {
        r["finalization"]["ledger"] = json!("succeeded");
        r["finalization"]["archive"] = json!(if unverified { "skipped" } else { "succeeded" });
        r["status"] = json!("succeeded");
    })?;
    if unverified {
        bail!(
            "The revert PRs merged, but at least one is not the exact inverse of the change it reverts (files listed above). The bundle was not archived; fix the base branch by hand, then archive it with `knit bundle archive {bundle_id}`.",
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn apply(
    plan_path: &Path,
    artifact: &Path,
    project_file: Option<&Path>,
    roots_file: Option<&Path>,
    run_out: &Path,
    out: &Path,
    resume: bool,
    json_output: bool,
) -> Result<()> {
    apply_with_checks(
        plan_path,
        artifact,
        project_file,
        roots_file,
        run_out,
        out,
        resume,
        json_output,
        false,
        None,
        false,
    )
}
#[allow(clippy::too_many_arguments)]
pub fn apply_with_checks(
    plan_path: &Path,
    artifact: &Path,
    project_file: Option<&Path>,
    roots_file: Option<&Path>,
    run_out: &Path,
    out: &Path,
    resume: bool,
    json_output: bool,
    skip_checks: bool,
    expected_plan_hash: Option<&str>,
    no_cache: bool,
) -> Result<()> {
    let plan: Value = read_json(plan_path)?;
    super::verify_expected_hash(&plan, expected_plan_hash)?;
    let bundle: Value = read_json(artifact)?;
    let project = project_file.map(read_json::<Value>).transpose()?;
    if project.is_none()
        && plan["projectFingerprint"] != super::graph::project_fingerprint(&Value::Null)
    {
        bail!("--project-file is required to verify the saved recipe fingerprint before execution");
    }
    let roots = roots_from_file(roots_file)?;
    execute(
        plan_path,
        &plan,
        bundle,
        project.as_ref(),
        roots,
        run_out,
        out,
        resume,
        false,
        json_output,
        None,
        skip_checks,
        no_cache,
    )
}
#[allow(clippy::too_many_arguments)]
fn execute(
    plan_path: &Path,
    plan: &Value,
    bundle: Value,
    project: Option<&Value>,
    roots: Roots,
    run_out: &Path,
    out: &Path,
    resume: bool,
    recovering: bool,
    json_output: bool,
    local: Option<(
        &mut crate::store::ActiveBundle,
        Option<&super::super::FinishLandOptions<'_>>,
    )>,
    skip_checks: bool,
    no_cache: bool,
) -> Result<()> {
    let artifact = local.is_none();
    execute_run(
        plan_path,
        plan,
        bundle,
        project,
        roots,
        run_out,
        out,
        resume,
        recovering,
        json_output,
        local,
        skip_checks,
        no_cache,
    )
    .map_err(|error| {
        let message = format!("{error:#}");
        if message.contains("\nNext: ") {
            return error;
        }
        let next = match read_json::<Value>(run_out) {
            Ok(run) if artifact => format!(
                "Next: run the same `knit land apply` again with --resume and --run-out {} to continue run {}.",
                run_out.display(),
                run["id"]
            ),
            Ok(run) => next_line(&run, run_out),
            Err(_) => "Next: no landing run was started, so nothing needs continuing; fix the problem above and run the same command again.".into(),
        };
        anyhow::anyhow!("{message}\n{next}")
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_run(
    plan_path: &Path,
    plan: &Value,
    mut bundle: Value,
    project: Option<&Value>,
    roots: Roots,
    run_out: &Path,
    out: &Path,
    resume: bool,
    recovering: bool,
    json_output: bool,
    local: Option<(
        &mut crate::store::ActiveBundle,
        Option<&super::super::FinishLandOptions<'_>>,
    )>,
    skip_checks: bool,
    no_cache: bool,
) -> Result<()> {
    terminal_preflight(plan, local.is_some())?;
    let (acknowledge, note, marks) = local
        .as_ref()
        .and_then(|(_, options)| *options)
        .map(|options| (options.acknowledge, options.note, options.mark))
        .unwrap_or((&[], None, &[]));
    if note.is_some_and(|note| note.len() > 4096) {
        bail!("acknowledgement note exceeds 4096 bytes");
    }
    if note.is_some() && acknowledge.is_empty() {
        bail!("--note requires --acknowledge");
    }
    for id in acknowledge {
        if !plan["steps"].as_array().is_some_and(|steps| {
            steps
                .iter()
                .any(|step| step["id"] == *id && super::gates::is_gate(step))
        }) {
            bail!("{id}: --acknowledge must name a landing gate in this immutable plan");
        }
    }
    if json_output {
        crate::output::route_human_lines_to_stderr();
    }
    if !resume && run_out.exists() {
        bail!("run output already exists; use --resume or a new path");
    }
    let mut existing = if resume {
        Some(read_json::<Value>(run_out)?)
    } else {
        None
    };
    if !marks.is_empty() && existing.is_none() {
        bail!("--mark answers for a step of an existing run; name it with --run");
    }
    if let Some(run) = &existing {
        verify_run(run, plan)?;
        if !recovering && run["recoveryStartedAt"].is_string() {
            bail!("recovery has started; forward resume is permanently blocked");
        }
    }
    if let Some(result) = existing.as_ref().and_then(|r| r.get("resultBundle")) {
        let incoming: crate::model::ChangeGroup = serde_json::from_value(bundle.clone())?;
        let prior: crate::model::ChangeGroup = serde_json::from_value(result.clone())?;
        let merged =
            serde_json::to_value(crate::model::merge_ledgers(&incoming, &prior, now_iso()))?;
        // Current extensions are authoritative. Restore them first, then fill
        // only missing extensions from the saved result (including prior-only nodes).
        let merged = crate::model::preserve_bundle_extensions(&bundle, merged)?;
        bundle = crate::model::preserve_bundle_extensions(result, merged)?;
    }
    let source = existing
        .as_ref()
        .map(|r| &r["sourceBundle"])
        .unwrap_or(&bundle);
    let finalization_only = !recovering
        && existing.as_ref().is_some_and(|r| {
            r["steps"]
                .as_array()
                .is_some_and(|steps| steps.iter().all(|s| s["status"] == "succeeded"))
        });
    let validation = validation(
        plan,
        Some(source),
        if finalization_only { None } else { project },
    );
    let mut comparable = bundle.clone();
    if let Some(run) = &existing {
        // get_mut, not index: indexing a bundle without a publications key
        // would insert `null`, and the typed round-trip inside the
        // fingerprint would then fail and silently change the scope.
        if let Some(publications) = comparable
            .get_mut("publications")
            .and_then(Value::as_array_mut)
        {
            for publication in publications {
                if let Some(receipt) = run["steps"].as_array().and_then(|a| {
                    a.iter().find(|s| {
                        s["repoId"] == publication["repoId"]
                            && s["type"] == "merge_pr"
                            && (s["reviewBefore"]["targetBranch"].is_string()
                                || matches!(
                                    s["attribution"].as_str(),
                                    Some("performed" | "already_satisfied")
                                ))
                    })
                }) {
                    if publication["baseBranch"] == receipt["output"]["targetBranch"]
                        || publication["baseBranch"] == receipt["reviewBefore"]["targetBranch"]
                    {
                        if let Some(original) = source["publications"]
                            .as_array()
                            .and_then(|a| a.iter().find(|p| p["repoId"] == publication["repoId"]))
                        {
                            publication["baseBranch"] = original["baseBranch"].clone();
                        }
                    }
                }
            }
        }
    }
    if resume {
        for receipt in existing
            .as_ref()
            .into_iter()
            .flat_map(|run| run["steps"].as_array().into_iter().flatten())
            .filter(|s| s["type"] == "await_update" && s["status"] == "succeeded")
        {
            let id = receipt["repoId"].as_str().context("gate repo required")?;
            if let Some(repo) = bundle["repos"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["id"] == id)
            {
                if repo["headSha"] != receipt["output"]["revision"]
                    && repo["headSha"] != plan["bundleHeads"][id]
                {
                    bail!("{id}: bundle head changed after the update gate accepted its immutable head; review a new plan");
                }
            }
        }
        // Only the reviewed head is mutable at an update gate. All other
        // repository, publication and changed-scope identity remains pinned.
        for repo in comparable["repos"].as_array_mut().into_iter().flatten() {
            if let Some(id) = repo["id"]
                .as_str()
                .filter(|id| super::gates::gated_repos(plan).contains(*id))
            {
                if let Some(original) = source["repos"]
                    .as_array()
                    .and_then(|repos| repos.iter().find(|r| r["id"] == id))
                {
                    repo["headSha"] = original["headSha"].clone();
                }
            }
        }
    }
    if super::graph::bundle_fingerprint(&super::branch_checkout::reviewed_identity(
        plan,
        &comparable,
    )) != super::graph::bundle_fingerprint(&super::branch_checkout::reviewed_identity(
        plan, source,
    )) {
        bail!("bundle changed since this run started");
    }
    if validation["valid"] != true {
        bail!("{}", validation["errors"]);
    }
    if plan["schemaVersion"] != "0.2" {
        bail!("exact-plan artifact execution requires v0.2");
    }
    let (execution_plan, resolved_sources) =
        super::branch_checkout::execution_sources(plan, source, &roots, existing.as_ref())?;
    let (steps, _) = compile(plan)?;
    for step in &steps {
        for repo in strings(&step["sourceRepos"]) {
            if !roots.contains_key(&repo) {
                bail!("sourceRepos requires repo-root binding for {repo}");
            }
        }
    }
    let forward_complete = existing.as_ref().is_some_and(|r| {
        r["steps"]
            .as_array()
            .is_some_and(|a| a.iter().all(|s| s["status"] == "succeeded"))
    });
    let mut pending_expectations: Vec<super::mergeability::MergeCheck> = Vec::new();
    if recovering {
        for step in &steps {
            let r = recovery(step);
            let record = existing
                .as_ref()
                .and_then(|r| r["steps"].as_array())
                .and_then(|a| a.iter().find(|s| s["id"] == step["id"]));
            if record.is_some_and(|s| {
                s["attribution"] != "already_satisfied" && s["recovery"]["status"] != "succeeded"
            }) && r["mode"] == "command"
            {
                for spec in [&r, &r["verify"]] {
                    executable(step, spec, &cwd(step, spec, &roots)?)?;
                }
            }
        }
    } else if !forward_complete {
        // Mergeability preflight runs first, before any remote ref is read for
        // mutation, any lock is claimed, or any effectful command executes:
        // every pending branch merge is simulated against a freshly resolved
        // target tip in an isolated temp checkout. On resume the still-pending
        // merges are revalidated; successful steps keep their receipts, and a
        // durably performed merge (receipt persisted, status not yet marked
        // succeeded) is reconciled by the executor from its recorded revision
        // rather than replayed against the tip its own merge moved.
        let done = |id: &str| {
            let step = steps.iter().find(|s| s["id"] == id);
            existing
                .as_ref()
                .and_then(|r| r["steps"].as_array())
                .and_then(|a| a.iter().find(|s| s["id"] == id))
                .zip(step)
                .is_some_and(|(record, step)| reconcile(step, record) == Decision::Done)
        };
        let (checks, errors) = super::mergeability::mergeability_checks(
            &execution_plan,
            &roots,
            &bundle,
            &done,
            super::mergeability::CheckMode::Apply,
        );
        if !errors.is_empty() {
            bail!(
                "landing mergeability preflight failed:\n{}\n{}",
                errors.join("\n"),
                serde_json::to_string(&super::mergeability::checks_to_json(&checks))?
            );
        }
        pending_expectations = checks;
        let mut checked_plan = execution_plan.clone();
        if let Some(run) = &existing {
            // Pending gates validate these incoming heads themselves. Named
            // checks refreshed after a recorded bump must not be compared to
            // the old plan head before the gate can accept that bump.
            for repo in bundle["repos"].as_array().into_iter().flatten() {
                if let Some(id) = repo["id"]
                    .as_str()
                    .filter(|id| super::gates::gated_repos(plan).contains(*id))
                {
                    checked_plan["bundleHeads"][id] = repo["headSha"].clone();
                }
            }
            for receipt in run["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| s["type"] == "await_update" && s["status"] == "succeeded")
            {
                let id = receipt["repoId"]
                    .as_str()
                    .context("gate receipt repo required")?;
                checked_plan["bundleHeads"][id] = receipt["output"]["revision"].clone();
            }
        }
        preflight(
            &checked_plan,
            &steps,
            &roots,
            &bundle,
            skip_checks,
            existing.as_ref(),
        )?;
    }
    let current = std::env::current_dir()?;
    let plan_directory = absolute(plan_path)?
        .parent()
        .context("plan directory required")?
        .to_path_buf();
    let workspace = crate::store::find_knit_root(&plan_directory)
        .or_else(|| crate::store::find_knit_root(&current))
        .unwrap_or(current);
    let scope = landing_scope(plan, &workspace);
    let _locks = lock_resources(plan, &roots, &scope)?;
    if let Some(run) = existing.as_mut().filter(|_| !recovering) {
        if interrupt_dead_attempts(run) {
            durable(run_out, run)?;
        }
    }
    if let Some(run) = existing.as_mut().filter(|_| !marks.is_empty()) {
        apply_marks(run, plan, marks)?;
        durable(run_out, run)?;
    }
    let generation = ownership_dir()?.join(generation_name(&scope));
    let legacy_generations = legacy_generations(plan)?;
    let recorded_generation = std::iter::once(&generation)
        .chain(&legacy_generations)
        .find(|path| path.exists())
        .cloned();
    let local_sync = local.as_ref().and_then(|(active, options)| {
        options.map(|options| {
            (
                active.root.clone(),
                options.remote.to_vec(),
                options.no_remote,
            )
        })
    });
    if existing.is_none() && !recovering {
        if let Some((root, remotes, no_remote)) = &local_sync {
            crate::commands::remote::landing::sync_bundle_landing(root, plan, remotes, *no_remote)
                .context("push the landing plan to the sync remotes before running it (pass --no-remote to land without hosted ownership)")?;
        }
    }
    let claim = crate::commands::remote::landing::claim_for_run(
        &workspace,
        plan,
        existing.as_ref(),
        run_out,
        recovering,
    )?;
    if claim.is_none() && existing.is_none() {
        for recorded in std::iter::once(&generation)
            .chain(&legacy_generations)
            .filter(|path| path.exists())
        {
            let latest: Value = read_json(recorded)?;
            if latest["quiescent"] == false {
                bail!(unresolved_generation(recorded, &latest, &workspace));
            }
        }
    }
    if claim.is_none() {
        if let Some(prior) = &existing {
            if let Some(recorded) = &recorded_generation {
                let latest: Value = read_json(recorded)?;
                if latest["runId"] != prior["id"] {
                    bail!("landing run has been superseded; old resume/recovery cannot overwrite a newer environment generation");
                }
            }
        }
    }
    let journal = Journal {
        value: Mutex::new(existing.unwrap_or_else(|| {
            let snapshot = super::branch_checkout::source_snapshot(&bundle, &resolved_sources);
            let mut run = new_run(plan, plan_path, &snapshot);
            if let Some(project) = project {
                run["sourceProject"] = project.clone();
            }
            run
        })),
        path: absolute(run_out)?,
        bundle: Mutex::new(bundle.clone()),
        bundle_out: absolute(out)?,
        workspace: workspace.clone(),
        pins: Mutex::new(()),
        no_cache,
        sources: Mutex::new(Value::Null),
    };
    journal.edit(|r| {
        r["finalization"]["synchronization"] = json!("pending");
        for id in acknowledge {
            if r["acknowledgements"][id].is_null() {
                r["acknowledgements"][id] = json!({"at":now_iso(),"notes":note});
            }
        }
        r["checksSkipped"] = json!(skip_checks);
    })?;
    // Pin the tips the mergeability preflight planned against onto the run's
    // step receipts, durably, before the first merge executes. The drift
    // guard re-checks them immediately before each actual merge/push.
    for check in &pending_expectations {
        if let Some(sha) = &check.target_sha {
            let step_id = check.step_id.clone();
            let branch = check.target_branch.clone();
            let pinned = sha.clone();
            journal.edit_step(&step_id, |s| {
                s["expectedTarget"] =
                    json!({"branch": branch, "sha": pinned, "source": check.source_sha});
            })?;
        }
    }
    let generation_record = |run: &Value, quiescent: bool| {
        json!({"runId":run["id"],"planHash":canonical_hash(plan),"quiescent":quiescent,
            "runPath":journal.path,"workspace":workspace,"bundleId":plan["bundleId"],"scope":scope})
    };
    durable(&generation, &generation_record(&journal.snapshot(), false))?;
    super::super::process::begin_execution()?;
    let result = if recovering {
        compensation(&execution_plan, &bundle, &roots, &journal)
    } else {
        journal.edit(|r| {
            r["status"] = json!("running");
            r.as_object_mut().unwrap().remove("pause");
            r.as_object_mut().unwrap().remove("error");
        })?;
        let forward_result = forward(&execution_plan, &bundle, &roots, &journal);
        match forward_result {
            Ok(()) => finalize(plan, &mut bundle, &journal, out),
            Err(e) if e.downcast_ref::<super::gates::LandingPaused>().is_some() => {
                let pause = e.downcast_ref::<super::gates::LandingPaused>().unwrap();
                journal.edit(|r| {
                    r["status"] = json!("paused");
                    r["pause"] = json!({"step":pause.step,"instructions":pause.instructions,
                        "since":now_iso(),"waitingFor":pause.waiting_for,"next":pause.next});
                })?;
                Ok(())
            }
            Err(e) => {
                journal.edit(|r| {
                    r["status"] = json!("failed");
                    r["error"] = json!(format!("{e:#}"));
                    r["serviceStatus"] = json!("unknown");
                })?;
                if plan["onFailure"] == "recover"
                    && !super::super::process::cancellation_requested()
                {
                    let _ = compensation(&execution_plan, &bundle, &roots, &journal);
                }
                Err(e)
            }
        }
    };
    if let Some((active, _)) = local.as_ref() {
        super::base_commits::record(active, &journal.snapshot());
    }
    let result = result.and_then(|()| {
        if !recovering && journal.snapshot()["status"] != "paused" {
            if let Some((active, options)) = local {
                finish_local(active, plan, &journal, options)?;
            }
        }
        Ok(())
    });
    if let Err(e) = &result {
        journal.edit(|r| r["finalization"]["error"] = json!(format!("{e:#}")))?;
    }
    let result_bundle = journal.bundle.lock().unwrap().clone();
    journal.edit(|r| {
        r["resultBundle"] = result_bundle;
        r["finalization"]["synchronization"] = json!("succeeded");
    })?;
    durable(out, &journal.bundle.lock().unwrap().clone())?;
    let snapshot = journal.snapshot();
    let quiescent = run_is_quiescent(&snapshot);
    durable(&generation, &generation_record(&snapshot, quiescent))?;
    if quiescent {
        // This run, started by an earlier release, is resolved now.
        for legacy in &legacy_generations {
            if read_json::<Value>(legacy).is_ok_and(|latest| latest["runId"] == snapshot["id"]) {
                fs::remove_file(legacy)
                    .with_context(|| format!("failed to remove {}", legacy.display()))?;
            }
        }
    }
    if quiescent {
        // Still inside this project's landing ownership, so no other run of
        // the project is executing in the checkouts being removed.
        super::checkouts::after_run(&journal.path, &snapshot, Some(&workspace));
    }
    let completion = crate::commands::remote::landing::finish_for_plan(claim, &snapshot, quiescent);
    if let Err(e) = &completion {
        journal.edit(|r| {
            r["finalization"]["synchronization"] = json!("failed");
            r["finalization"]["syncError"] = json!(format!("{e:#}"));
        })?;
    }
    // Once the authority accepts the final receipt, keep it immutable even if
    // a secondary sync destination fails. Ordinary sync can retry those bytes.
    let completion = completion.and_then(|()| {
        if let Some((root, remotes, no_remote)) = local_sync {
            crate::commands::remote::landing::sync_bundle_landing(
                &root, plan, &remotes, no_remote,
            )?;
        }
        Ok(())
    });
    if json_output {
        println!("{}", serde_json::to_string(&journal.snapshot())?);
    } else {
        eprintln!(
            "Landing run {}: {} ({})",
            journal.snapshot()["id"],
            journal.snapshot()["status"],
            run_out.display()
        );
        for step in journal.snapshot()["steps"].as_array().into_iter().flatten() {
            if let (Some(id), Some(source)) = (
                step["id"].as_str(),
                step["output"]["reused"]["runId"].as_str(),
            ) {
                eprintln!("{id}: reused from run {source}");
            }
        }
    }
    if !json_output && journal.snapshot()["status"] == "paused" {
        let pause = journal.snapshot()["pause"].clone();
        eprintln!(
            "{}\n{}",
            pause["instructions"].as_str().unwrap_or(""),
            pause["next"].as_str().unwrap_or("")
        );
    }
    result.and(completion)
}
pub(crate) fn immutable_plan_path(root: &Path, run: &Value) -> Result<PathBuf> {
    if let Some(stored) = run["planPath"].as_str() {
        let path = PathBuf::from(stored);
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        if path.exists()
            && read_json::<Value>(&path)
                .is_ok_and(|plan| canonical_hash(&plan) == run["planHash"].as_str().unwrap_or(""))
        {
            return Ok(path);
        }
    }
    verify_run(run, &run["plan"])?;
    let hash = canonical_hash(&run["plan"]);
    let bundle = crate::ids::slugify(run["bundleId"].as_str().context("run bundle id required")?);
    let path = root
        .join(".knit/land-plans/revisions")
        .join(bundle)
        .join(format!("{hash}.land.json"));
    if path.exists() {
        if canonical_hash(&read_json::<Value>(&path)?) != hash {
            bail!("immutable plan revision has been modified");
        }
    } else {
        durable(&path, &run["plan"])?;
    }
    Ok(path)
}

#[allow(clippy::too_many_arguments)]
pub fn recover(
    plan_path: Option<&Path>,
    run_path: &Path,
    artifact: Option<&Path>,
    roots_file: Option<&Path>,
    run_out: Option<&Path>,
    out: Option<&Path>,
    apply: bool,
    json_output: bool,
) -> Result<()> {
    let run: Value = read_json(run_path)?;
    let plan = plan_path
        .map(read_json::<Value>)
        .transpose()?
        .unwrap_or_else(|| run["plan"].clone());
    verify_run(&run, &plan)?;
    if !apply {
        let mut coverage = validation(&plan, None, None)["recovery"].clone();
        let undecided = undecidable_for_recovery(&plan, &run)?;
        if !undecided.is_empty() {
            coverage["automatic"] = json!(false);
            let listed = coverage["manualSteps"]
                .as_array_mut()
                .context("recovery coverage lists no manual steps")?;
            for (id, _) in &undecided {
                if !listed.iter().any(|step| step == id) {
                    listed.push(json!(id));
                }
            }
            coverage["needsDecision"] = json!(undecided
                .iter()
                .map(|(id, reason)| json!({"step": id, "reason": mark_advice(&run, run_path, id, reason)}))
                .collect::<Vec<_>>());
        }
        println!(
            "{}",
            json!({"planHash":run["planHash"],"recovery":coverage,"steps":run["steps"]})
        );
        return Ok(());
    }
    if artifact.is_none() && roots_file.is_none() {
        let mut active = crate::store::load_active_bundle_for_update()?;
        let stored = immutable_plan_path(&active.root, &run)?;
        return local_apply(
            &mut active,
            plan_path.unwrap_or(&stored),
            Some(run_path),
            true,
            None,
            false,
            json_output,
            None,
            false,
        );
    }
    let out_run = run_out.unwrap_or(run_path);
    if out_run != run_path {
        durable(out_run, &run)?;
    }
    let bundle = artifact
        .map(read_json::<Value>)
        .transpose()?
        .or_else(|| run.get("resultBundle").cloned())
        .unwrap_or_else(|| run["sourceBundle"].clone());
    let default_out = run_path.with_extension("bundle.json");
    let roots = roots_from_file(roots_file)?;
    execute(
        plan_path.unwrap_or(Path::new("embedded-plan")),
        &plan,
        bundle,
        None,
        roots,
        out_run,
        out.unwrap_or(&default_out),
        true,
        true,
        json_output,
        None,
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn local_apply(
    active: &mut crate::store::ActiveBundle,
    plan_path: &Path,
    run_path: Option<&Path>,
    recovering: bool,
    options: Option<&super::super::FinishLandOptions<'_>>,
    skip_checks: bool,
    json_output: bool,
    expected_plan_hash: Option<&str>,
    no_cache: bool,
) -> Result<()> {
    let plan: Value = read_json(plan_path)?;
    super::verify_expected_hash(&plan, expected_plan_hash)?;
    let held = match run_path {
        None if !recovering => {
            crate::commands::remote::landing::held_run_for_plan(&active.root, &plan)?
        }
        _ => None,
    };
    if let Some(path) = &held {
        let run: Value = read_json(path)?;
        if run["planHash"] != canonical_hash(&plan).as_str() {
            eprintln!(
                "Continuing the earlier landing run {} with the plan it started from: it still holds this bundle's landing lock, and the plan was regenerated since.",
                crate::output::path(path.display())
            );
            let stored = immutable_plan_path(&active.root, &run)?;
            return local_apply(
                active,
                &stored,
                Some(path),
                false,
                options,
                skip_checks,
                json_output,
                None,
                no_cache,
            );
        }
    }
    let project = super::generate::local_project(active)?;
    let mut roots: Roots = active
        .bundle
        .repos
        .iter()
        .filter_map(|r| crate::checkout::checkout_dir(active, r).map(|p| (r, p)))
        .map(|(r, p)| Ok((r.id.clone(), dunce::canonicalize(p)?)))
        .collect::<Result<_>>()?;
    if let Some(repos) = project["repos"].as_array() {
        for r in repos {
            if let (Some(id), Some(path)) = (r["id"].as_str(), r["path"].as_str()) {
                if !roots.contains_key(id) {
                    let path = PathBuf::from(path);
                    let path = if path.is_absolute() {
                        path
                    } else {
                        active.root.join(path)
                    };
                    if path.is_dir() {
                        roots.insert(id.into(), dunce::canonicalize(path)?);
                    }
                }
            }
        }
    }
    super::branch_checkout::local_roots(&plan, &project, active, &mut roots)?;
    let finalization_only = run_path
        .filter(|p| p.exists())
        .map(read_json::<Value>)
        .transpose()?
        .is_some_and(|r| {
            r["steps"]
                .as_array()
                .is_some_and(|steps| steps.iter().all(|s| s["status"] == "succeeded"))
        });
    if !recovering && !finalization_only {
        let mut live = super::branch_checkout::live_sources(&plan);
        if run_path.is_some() {
            live.extend(super::gates::gated_repos(&plan));
        }
        let unrecorded: Vec<_> = crate::tracking::detect_unrecorded_changes(active)?
            .into_iter()
            .filter(|change| !live.contains(&change.repo_id))
            .collect();
        if !unrecorded.is_empty() {
            bail!("worktree heads changed; run knit sync and regenerate the plan");
        }
        let checked: Vec<String> = active
            .bundle
            .repos
            .iter()
            .map(|repo| repo.id.clone())
            .filter(|repo_id| !live.contains(repo_id))
            .collect();
        crate::tracking::ensure_checkouts_not_behind(active, Some(&checked))?;
        // Required checks are evaluated against the same effective heads the
        // executor uses: with an integration source, freshness speaks for the
        // pinned source, not the reviewed feature head.
        if live.is_empty() && super::mergeability::has_integration_sources(&plan) {
            let effective = super::mergeability::effective_required_checks_bundle(
                &plan,
                &serde_json::to_value(&active.bundle)?,
            );
            let check = crate::store::ActiveBundle::unlocked(
                active.root.clone(),
                active.bundle_path.clone(),
                serde_json::from_value(effective)?,
            );
            super::super::validate::preflight_required_checks(
                &check,
                &strings(&plan["requireChecks"]),
                skip_checks,
            )?;
        } else if live.is_empty() {
            super::super::validate::preflight_required_checks(
                active,
                &strings(&plan["requireChecks"]),
                skip_checks,
            )?;
        }
    }
    if options.is_some_and(|o| o.tag.is_some()) && plan["terminal"] == false {
        bail!("tag requires a terminal destination");
    }
    if let Some(path) = &held {
        eprintln!(
            "Continuing the earlier landing run {}: it still holds this plan's landing lock.",
            crate::output::path(path.display())
        );
    }
    let run_path = run_path.map(PathBuf::from).or(held).unwrap_or_else(|| {
        active.root.join(".knit/land-runs").join(format!(
            "land-{}-{}.run.json",
            active.bundle.id,
            unique_id("run")
        ))
    });
    let resume = run_path.exists();
    let raw_bundle: Value = read_json(&active.bundle_path)?;
    let bundle = crate::model::preserve_bundle_extensions(
        &raw_bundle,
        serde_json::to_value(&active.bundle)?,
    )?;
    let output = active.bundle_path.clone();
    execute(
        plan_path,
        &plan,
        bundle,
        if recovering { None } else { Some(&project) },
        roots,
        &run_path,
        &output,
        resume,
        recovering,
        json_output,
        Some((active, options)),
        skip_checks,
        no_cache,
    )
}

fn finish_local(
    active: &mut crate::store::ActiveBundle,
    plan: &Value,
    journal: &Journal,
    options: Option<&super::super::FinishLandOptions<'_>>,
) -> Result<()> {
    active.bundle = read_json(&active.bundle_path)?;
    let run = journal.snapshot();
    if run["finalization"]["cleanup"] != "succeeded" {
        journal.edit(|r| r["finalization"]["cleanup"] = json!("pending"))?;
        if plan["terminal"] != false && !options.is_some_and(|o| o.keep_worktrees) {
            crate::commands::clean::clean_worktrees_for_bundle(active, false)?;
            crate::store::save_active_bundle(active)?;
            let mut raw = journal.bundle.lock().unwrap();
            *raw = crate::model::preserve_bundle_extensions(
                &raw,
                serde_json::to_value(&active.bundle)?,
            )?;
            durable(&active.bundle_path, &raw)?;
        }
        if plan["terminal"] != false {
            crate::commands::bundle::clear_workspace_active_if_matches(
                &active.root,
                &active.bundle.id,
            )?;
        }
        journal.edit(|r| r["finalization"]["cleanup"] = json!("succeeded"))?;
    }
    if let Some(options) = options {
        if run["finalization"]["bundleSynchronization"] != "succeeded" {
            crate::commands::remote::sync_active_bundle_to_remote_if_enabled(
                active,
                options.remote,
                options.no_remote,
            )?;
            let mut raw = journal.bundle.lock().unwrap();
            *raw = crate::model::preserve_bundle_extensions(
                &raw,
                serde_json::to_value(&active.bundle)?,
            )?;
            durable(&active.bundle_path, &raw)?;
            drop(raw);
            journal.edit(|r| r["finalization"]["bundleSynchronization"] = json!("succeeded"))?;
        }
        if run["finalization"]["tag"] != "succeeded" {
            super::super::tag_landed_bundle(
                active,
                options.tag.clone(),
                options.no_tag,
                options.remote,
                options.no_remote,
            );
            journal.edit(|r| r["finalization"]["tag"] = json!("succeeded"))?;
        }
    }
    journal.edit(|r| r["finalized"] = json!(true))
}

#[cfg(test)]
mod gate_history_tests {
    use super::*;
    #[test]
    fn updates_include_transient_edits_rename_sources_and_newline_names_and_refuse_rewrites() {
        let root = std::env::temp_dir().join(unique_id("gate-history"));
        fs::create_dir_all(&root).unwrap();
        let run = |args: &[&str]| update_git(&root, args).unwrap().trim().to_owned();
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "Synthetic Test"]);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "commit.gpgsign", "false"]);
        fs::write(root.join("source.txt"), "original").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "Reviewed work"]);
        let reviewed = run(&["rev-parse", "HEAD"]);
        fs::write(root.join("source.txt"), "temporary forbidden edit").unwrap();
        run(&["commit", "-am", "Transient edit"]);
        fs::write(root.join("source.txt"), "original").unwrap();
        run(&["commit", "-am", "Revert transient edit"]);
        run(&["mv", "source.txt", "Cargo.toml"]);
        #[cfg(unix)]
        fs::write(root.join("Cargo.lock\nsource.rs"), "not a manifest").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "Rename to manifest"]);
        let live = run(&["rev-parse", "HEAD"]);
        let (commits, paths) = update_changes(&root, &reviewed, &live).unwrap();
        assert_eq!(commits.len(), 3);
        assert!(paths.contains(&"source.txt".into()));
        assert!(paths.contains(&"Cargo.toml".into()));
        #[cfg(unix)]
        assert!(paths.contains(&"Cargo.lock\nsource.rs".into()));
        run(&["checkout", "--orphan", "rewritten"]);
        run(&["commit", "-am", "Unrelated replacement"]);
        let replacement = run(&["rev-parse", "HEAD"]);
        assert!(update_changes(&root, &reviewed, &replacement).is_err());
        // A replacement ref must not manufacture the required ancestry.
        run(&["replace", "--graft", &replacement, &reviewed]);
        assert!(update_changes(&root, &reviewed, &replacement).is_err());
        assert!(update_changes(&root, "HEAD", &live).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod landing_record_tests {
    use super::*;
    use crate::commands::bundle::validate_change_group;

    fn fixture(steps: Value, terminal: bool) -> (Value, Value, Journal, PathBuf) {
        let root = std::env::temp_dir().join(unique_id("landing-record"));
        fs::create_dir_all(&root).unwrap();
        let mut bundle = serde_json::to_value(crate::model::ChangeGroup::new(
            "sample".into(),
            "Synthetic landing".into(),
            "2026-01-01T00:00:00Z".into(),
        ))
        .unwrap();
        bundle["repos"] = json!([
            {"id":"api","path":"api","baseBranch":"main"},
            {"id":"web","path":"web","baseBranch":"main"},
            {"id":"docs","path":"docs","baseBranch":"main"}
        ]);
        let plan = json!({"id":"plan-sample","bundleId":"sample","provider":"github","terminal":terminal,"steps":steps});
        let run = json!({"id":"run-sample","plan":plan,"steps":steps});
        let journal = Journal {
            value: Mutex::new(run),
            path: root.join("run.json"),
            bundle: Mutex::new(bundle.clone()),
            bundle_out: root.join("bundle.json"),
            workspace: root.clone(),
            pins: Mutex::new(()),
            no_cache: false,
            sources: Mutex::new(Value::Null),
        };
        (plan, bundle, journal, root)
    }
    fn assert_valid(bundle: &Value) {
        let typed = serde_json::from_value(bundle.clone()).unwrap();
        assert_eq!(validate_change_group(&typed), Vec::<String>::new());
        assert!(!bundle.to_string().contains("landingMerges"));
        let schema: Value =
            serde_json::from_str(include_str!("../../../../schemas/bundle.schema.json")).unwrap();
        assert!(jsonschema::validator_for(&schema).unwrap().is_valid(bundle));
    }
    fn summary(bundle: &Value) -> &Value {
        bundle["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["type"] == "feature.landed")
            .unwrap()
    }

    #[test]
    fn landing_record_finalize_review_and_mixed_merges_validate_and_resume_repairs() {
        let steps = json!([
            {"id":"web","type":"merge_pr","repoId":"web","status":"succeeded","output":{"publicationUrl":"https://example.invalid/web/pull/2","targetBranch":"main"}},
            {"id":"api","type":"merge_pr","repoId":"api","status":"succeeded","output":{"publicationUrl":"https://example.invalid/api/pull/1","targetBranch":"main"}},
            {"id":"api-again","type":"merge_pr","repoId":"api","status":"succeeded","output":{"publicationUrl":"https://example.invalid/api/pull/1","targetBranch":"main"}}
        ]);
        for mixed in [false, true] {
            let mut steps = steps.clone();
            if mixed {
                steps.as_array_mut().unwrap().push(json!({"id":"docs","type":"merge_branch","repoId":"docs","status":"succeeded","output":{"targetBranch":"main"}}));
            }
            let (plan, mut bundle, journal, root) = fixture(steps, true);
            finalize(&plan, &mut bundle, &journal, &journal.bundle_out).unwrap();
            assert_valid(&bundle);
            assert_eq!(
                summary(&bundle)["publicationUrls"],
                json!([
                    "https://example.invalid/api/pull/1",
                    "https://example.invalid/web/pull/2"
                ])
            );
            assert!(summary(&bundle)["landing"]["branchOnly"].is_null());
            assert_eq!(bundle["state"], "archived");
            let original = summary(&bundle).clone();
            {
                let mut prior = journal.bundle.lock().unwrap();
                let node = prior["nodes"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|n| n["type"] == "feature.landed")
                    .unwrap();
                node.as_object_mut().unwrap().remove("publicationUrls");
            }
            finalize(&plan, &mut bundle, &journal, &journal.bundle_out).unwrap();
            assert_valid(&bundle);
            assert_eq!(summary(&bundle), &original);
            assert_eq!(
                bundle["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|n| n["type"] == "feature.landed")
                    .count(),
                1
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn landing_record_finalize_and_resume_preserve_extensions_across_appended_nodes() {
        let (plan, mut bundle, journal, root) = fixture(
            json!([
                {"id":"api","type":"merge_pr","repoId":"api","status":"succeeded","attribution":"performed","output":{"publicationUrl":"https://example.invalid/api/pull/1","targetBranch":"main"}}
            ]),
            true,
        );
        bundle["custom"] = json!({"bundle":1});
        bundle["repos"][0]["custom"] = json!({"repo":"api"});
        bundle["repos"][1]["custom"] = json!({"repo":"web"});
        bundle["nodes"][0]["custom"] = json!({"node":1});
        bundle["nodes"][0]["landing"] = json!({"terminal":false,"custom":{"nested":1}});
        let original_node = bundle["nodes"][0].clone();
        *journal.bundle.lock().unwrap() = bundle.clone();
        // Receipt persistence runs before finalize and itself appends a node.
        journal.edit(|_| {}).unwrap();
        finalize(&plan, &mut bundle, &journal, &journal.bundle_out).unwrap();
        assert_eq!(bundle["nodes"][0], original_node);
        assert_eq!(bundle["custom"], json!({"bundle":1}));
        assert_eq!(bundle["repos"][0]["custom"], json!({"repo":"api"}));
        assert_eq!(bundle["repos"][1]["custom"], json!({"repo":"web"}));
        assert_valid(&bundle);
        let expected;
        {
            let mut prior = journal.bundle.lock().unwrap();
            let node = prior["nodes"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|n| n["type"] == "feature.landed")
                .unwrap();
            node["custom"] = json!({"audit":"keep"});
            node["landing"]["custom"] = json!({"destination":"keep"});
            expected = node.clone();
            node.as_object_mut().unwrap().remove("publicationUrls");
        }
        finalize(&plan, &mut bundle, &journal, &journal.bundle_out).unwrap();
        assert_eq!(summary(&bundle), &expected);
        assert_eq!(bundle["nodes"][0], original_node);
        assert_eq!(bundle["custom"], json!({"bundle":1}));
        assert_eq!(read_json::<Value>(&journal.bundle_out).unwrap(), bundle);
        assert_valid(&bundle);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn landing_record_no_merge_completion_keeps_lifecycle_without_source_claims() {
        for terminal in [false, true] {
            let (plan, mut bundle, journal, root) = fixture(
                json!([
                    {"id":"deploy","type":"run","repoId":"api","status":"succeeded"}
                ]),
                terminal,
            );
            finalize(&plan, &mut bundle, &journal, &journal.bundle_out).unwrap();
            assert_valid(&bundle);
            let node = summary(&bundle);
            assert_eq!(node["landing"]["mergeMode"], "none");
            assert_eq!(node["repoIds"], json!([]));
            assert!(node["publicationUrls"].is_null());
            assert!(node["landing"]["branchOnly"].is_null());
            let typed_node = serde_json::from_value(node.clone()).unwrap();
            assert_eq!(crate::model::is_terminal_landed_node(&typed_node), terminal);
            assert_eq!(bundle["state"] == "archived", terminal);
            let schema: Value =
                serde_json::from_str(include_str!("../../../../schemas/bundle.schema.json"))
                    .unwrap();
            let schema = jsonschema::validator_for(&schema).unwrap();
            for field in ["repoIds", "publicationUrls", "branchOnly", "mergeMode"] {
                let mut bad = bundle.clone();
                let node = bad["nodes"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|n| n["type"] == "feature.landed")
                    .unwrap();
                match field {
                    "repoIds" => node[field] = json!(["api"]),
                    "publicationUrls" => {
                        node[field] = json!(["https://example.invalid/api/pull/1"])
                    }
                    "branchOnly" => node["landing"][field] = json!(true),
                    _ => node["landing"][field] = json!("unknown"),
                }
                assert!(!schema.is_valid(&bad));
                assert!(!validate_change_group(&serde_json::from_value(bad).unwrap()).is_empty());
            }
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn landing_record_validation_rejects_missing_review_urls_and_contradictory_mode() {
        let (plan, mut bundle, journal, root) = fixture(
            json!([
                {"id":"api","type":"merge_pr","repoId":"api","status":"succeeded","output":{"publicationUrl":"https://example.invalid/api/pull/1","targetBranch":"main"}}
            ]),
            true,
        );
        finalize(&plan, &mut bundle, &journal, &journal.bundle_out).unwrap();
        let schema: Value =
            serde_json::from_str(include_str!("../../../../schemas/bundle.schema.json")).unwrap();
        let schema = jsonschema::validator_for(&schema).unwrap();
        for case in 0..4 {
            let mut malformed = bundle.clone();
            let node = malformed["nodes"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|n| n["type"] == "feature.landed")
                .unwrap();
            match case {
                0 => {
                    node.as_object_mut().unwrap().remove("publicationUrls");
                }
                1 => {
                    node["publicationUrls"] = json!([]);
                    node["landing"]["branchOnly"] = json!(false);
                }
                2 => node["publicationUrls"] = json!([""]),
                3 => node["landing"]["branchOnly"] = json!(true),
                _ => unreachable!(),
            }
            assert!(!schema.is_valid(&malformed), "case {case}");
            assert!(
                !validate_change_group(&serde_json::from_value(malformed).unwrap()).is_empty(),
                "case {case}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn landing_record_branch_only_terminal_and_intermediate_validate_without_urls() {
        for terminal in [false, true] {
            let (plan, mut bundle, journal, root) = fixture(
                json!([
                    {"id":"api","type":"merge_branch","repoId":"api","status":"succeeded","output":{"targetBranch":"staging"}}
                ]),
                terminal,
            );
            finalize(&plan, &mut bundle, &journal, &journal.bundle_out).unwrap();
            assert_valid(&bundle);
            assert_eq!(summary(&bundle)["landing"]["branchOnly"], true);
            assert!(summary(&bundle)["publicationUrls"].is_null());
            assert_eq!(bundle["state"] == "archived", terminal);
            let mut malformed = bundle.clone();
            let node = malformed["nodes"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|n| n["type"] == "feature.landed")
                .unwrap();
            node["landing"]
                .as_object_mut()
                .unwrap()
                .remove("branchOnly");
            assert!(
                validate_change_group(&serde_json::from_value(malformed).unwrap())
                    .iter()
                    .any(|e| e.contains("publicationUrls"))
            );
            fs::remove_dir_all(root).unwrap();
        }
    }
}
