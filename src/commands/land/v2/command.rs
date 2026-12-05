//! Command steps: where they run, how they are invoked, and their receipts.
use super::graph::{canonical_hash, effect, strings};
use super::{checkouts::*, journal::*, runtime::*};
use crate::store::read_json;
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) fn cwd(step: &Value, spec: &Value, roots: &Roots) -> Result<PathBuf> {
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
pub(super) fn executable(step: &Value, spec: &Value, dir: &Path) -> Result<()> {
    command_path(step, spec, dir).map(|_| ())
}

pub(super) fn run_command(
    step: &Value,
    spec: &Value,
    roots: &Roots,
    journal: &Journal,
    phase: &str,
    capture: Option<&Value>,
) -> Result<Value> {
    run_command_bound(step, spec, roots, journal, phase, capture, None)
}

pub(super) fn run_command_bound(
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

pub(super) fn record_git_commands(journal: &Journal, id: &str, records: Vec<Value>) -> Result<()> {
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

pub(super) fn run_command_inner(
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
pub(super) fn require_success(receipt: &Value) -> Result<()> {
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

pub(super) fn latest_environment_step(
    journal: &Journal,
    id: &str,
    key: &str,
) -> Result<Option<Value>> {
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

pub(super) fn manual_checkpoint(step: &Value) -> Result<Value> {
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
