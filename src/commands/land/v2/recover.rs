//! Recovery: compensating the effects of a failed landing run.
use super::graph::{canonical_hash, compile, effect, recovery, strings, validation};
use super::{command::*, journal::*, merge::*, runtime::*};
use crate::store::read_json;
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Steps recovery would have to undo whose effect nobody can decide yet.
pub(super) fn undecidable_for_recovery(plan: &Value, run: &Value) -> Result<Vec<(String, String)>> {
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

pub(super) fn compensation(
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<()> {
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
                    let (url, _) = crate::commands::revert::create_review(forge.as_ref(), &target, repo, &pub_.url, "Revert landing change", "Source compensation for a landing run; deployment restoration is recorded separately.", &typed.id)?;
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
            LocalApply {
                plan_path: plan_path.unwrap_or(&stored),
                run_path: Some(run_path),
                recovering: true,
                options: None,
                expected_plan_hash: None,
                flags: RunFlags {
                    json_output,
                    ..RunFlags::default()
                },
            },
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
    execute(RunRequest {
        plan_path: plan_path.unwrap_or(Path::new("embedded-plan")),
        plan: &plan,
        bundle,
        project: None,
        roots,
        run_out: out_run,
        out: out.unwrap_or(&default_out),
        mode: RunMode::Recover,
        flags: RunFlags {
            json_output,
            ..RunFlags::default()
        },
        local: None,
        regenerate: None,
    })
}
