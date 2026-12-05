//! The run file of a landing: durable writes, receipts, and how a step left
//! unfinished is reconciled on resume.
use super::graph::{canonical_hash, compile, recovery};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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

pub(super) struct Journal {
    pub(super) value: Mutex<Value>,
    pub(super) path: PathBuf,
    pub(super) bundle: Mutex<Value>,
    pub(super) bundle_out: PathBuf,
    pub(super) workspace: PathBuf,
    pub(super) pins: Mutex<()>,
    pub(super) no_cache: bool,
    /// The merge and gate receipts the bundle file was last written from.
    pub(super) sources: Mutex<Value>,
}
impl Journal {
    pub(super) fn edit(&self, f: impl FnOnce(&mut Value)) -> Result<()> {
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
    pub(super) fn persist_sources(&self, run: &Value) -> Result<()> {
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
    pub(super) fn snapshot(&self) -> Value {
        self.value.lock().unwrap().clone()
    }
    pub(super) fn step(&self, id: &str) -> Value {
        self.snapshot()["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap()
            .clone()
    }
    pub(super) fn edit_step(&self, id: &str, f: impl FnOnce(&mut Value)) -> Result<()> {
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
pub(super) fn source_receipts(run: &Value) -> Value {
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

pub(super) fn absolute(p: &Path) -> Result<PathBuf> {
    Ok(if p.is_absolute() {
        p.into()
    } else {
        std::env::current_dir()?.join(p)
    })
}
/// What a later run does with a step an earlier run left unfinished.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Done,
    Retry,
    Probe,
    NeedsOperator(String),
}

pub(super) fn is_merge(step: &Value) -> bool {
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

pub(super) fn bundle_command(run: &Value) -> String {
    match run["bundleId"].as_str() {
        Some(bundle) => format!("knit --bundle {bundle} land"),
        None => "knit land".into(),
    }
}

pub(super) fn mark_advice(run: &Value, run_path: &Path, id: &str, reason: &str) -> String {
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
pub(super) fn apply_marks(run: &mut Value, plan: &Value, marks: &[String]) -> Result<()> {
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
pub(super) fn interrupt_dead_attempts(run: &mut Value) -> bool {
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

pub(super) fn new_run(plan: &Value, plan_path: &Path, bundle: &Value) -> Value {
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
