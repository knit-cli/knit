use super::command::{cwd, executable};
use super::graph::{compile, recovery, strings, validation};
use super::journal::{reconcile, verify_run, Decision};
use super::mergeability::MergeCheck;
use super::runtime::{preflight, terminal_preflight, Roots, RunRequest};
use crate::store::read_json;
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde_json::Value;

pub(super) struct Prepared {
    pub(super) existing: Option<Value>,
    pub(super) bundle: Value,
    pub(super) execution_plan: Value,
    pub(super) resolved_sources: Value,
    pub(super) expectations: Vec<MergeCheck>,
}

pub(super) fn prepare(request: &RunRequest) -> Result<Prepared> {
    let plan = request.plan;
    let recovering = request.mode.recovering();
    terminal_preflight(plan, request.local.is_some())?;
    check_acknowledgements(request)?;
    if request.flags.json_output {
        crate::output::route_human_lines_to_stderr();
    }
    let existing = existing_run(request)?;
    let bundle = merged_bundle(&request.bundle, existing.as_ref())?;
    let source = existing
        .as_ref()
        .map(|r| &r["sourceBundle"])
        .unwrap_or(&bundle);
    let forward_complete = existing.as_ref().is_some_and(|r| {
        r["steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().all(|s| s["status"] == "succeeded"))
    });
    let finalization_only = !recovering && forward_complete;
    let validation = validation(
        plan,
        Some(source),
        if finalization_only {
            None
        } else {
            request.project
        },
    );
    check_reviewed_identity(request, &bundle, source, existing.as_ref())?;
    if validation["valid"] != true {
        return Err(super::graph::invalid_plan(
            &validation,
            Some(request.plan_path),
            request.regenerate.as_deref(),
        ));
    }
    if plan["schemaVersion"] != "0.2" {
        bail!("exact-plan artifact execution requires v0.2");
    }
    let (execution_plan, resolved_sources) =
        super::branch_checkout::execution_sources(plan, source, &request.roots, existing.as_ref())?;
    let (steps, _) = compile(plan)?;
    for step in &steps {
        for repo in strings(&step["sourceRepos"]) {
            if !request.roots.contains_key(&repo) {
                bail!("sourceRepos requires repo-root binding for {repo}");
            }
        }
    }
    let expectations = if recovering {
        check_recovery_commands(&steps, &request.roots, existing.as_ref())?;
        Vec::new()
    } else if !forward_complete {
        check_pending_merges(request, &steps, &execution_plan, &bundle, existing.as_ref())?
    } else {
        Vec::new()
    };
    Ok(Prepared {
        existing,
        bundle,
        execution_plan,
        resolved_sources,
        expectations,
    })
}

fn check_acknowledgements(request: &RunRequest) -> Result<()> {
    let (acknowledge, note) = (request.acknowledge(), request.note());
    if note.is_some_and(|note| note.len() > 4096) {
        bail!("acknowledgement note exceeds 4096 bytes");
    }
    if note.is_some() && acknowledge.is_empty() {
        bail!("--note requires --acknowledge");
    }
    for id in acknowledge {
        if !request.plan["steps"].as_array().is_some_and(|steps| {
            steps
                .iter()
                .any(|step| step["id"] == *id && super::gates::is_gate(step))
        }) {
            bail!("{id}: --acknowledge must name a landing gate in this immutable plan");
        }
    }
    Ok(())
}

fn existing_run(request: &RunRequest) -> Result<Option<Value>> {
    let resume = request.mode.resume();
    if !resume && request.run_out.exists() {
        bail!("run output already exists; use --resume or a new path");
    }
    let existing = if resume {
        Some(read_json::<Value>(request.run_out)?)
    } else {
        None
    };
    if !request.marks().is_empty() && existing.is_none() {
        bail!("--mark answers for a step of an existing run; name it with --run");
    }
    if let Some(run) = &existing {
        verify_run(run, request.plan)?;
        if !request.mode.recovering() && run["recoveryStartedAt"].is_string() {
            bail!("recovery has started; forward resume is permanently blocked");
        }
    }
    Ok(existing)
}

fn merged_bundle(bundle: &Value, existing: Option<&Value>) -> Result<Value> {
    let Some(result) = existing.and_then(|r| r.get("resultBundle")) else {
        return Ok(bundle.clone());
    };
    let incoming: crate::model::ChangeGroup = serde_json::from_value(bundle.clone())?;
    let prior: crate::model::ChangeGroup = serde_json::from_value(result.clone())?;
    let merged = serde_json::to_value(crate::model::merge_ledgers(&incoming, &prior, now_iso()))?;
    // Current extensions are authoritative. Restore them first, then fill
    // only missing extensions from the saved result (including prior-only nodes).
    let merged = crate::model::preserve_bundle_extensions(bundle, merged)?;
    Ok(crate::model::preserve_bundle_extensions(result, merged)?)
}

fn check_reviewed_identity(
    request: &RunRequest,
    bundle: &Value,
    source: &Value,
    existing: Option<&Value>,
) -> Result<()> {
    let plan = request.plan;
    let mut comparable = bundle.clone();
    if let Some(run) = existing {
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
    if request.mode.resume() {
        for receipt in existing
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
    Ok(())
}

fn check_recovery_commands(steps: &[Value], roots: &Roots, existing: Option<&Value>) -> Result<()> {
    for step in steps {
        let r = recovery(step);
        let record = existing
            .and_then(|r| r["steps"].as_array())
            .and_then(|a| a.iter().find(|s| s["id"] == step["id"]));
        if record.is_some_and(|s| {
            s["attribution"] != "already_satisfied" && s["recovery"]["status"] != "succeeded"
        }) && r["mode"] == "command"
        {
            for spec in [&r, &r["verify"]] {
                executable(step, spec, &cwd(step, spec, roots)?)?;
            }
        }
    }
    Ok(())
}

// Mergeability preflight runs first, before any remote ref is read for
// mutation, any lock is claimed, or any effectful command executes:
// every pending branch merge is simulated against a freshly resolved
// target tip in an isolated temp checkout. On resume the still-pending
// merges are revalidated; successful steps keep their receipts, and a
// durably performed merge (receipt persisted, status not yet marked
// succeeded) is reconciled by the executor from its recorded revision
// rather than replayed against the tip its own merge moved.
fn check_pending_merges(
    request: &RunRequest,
    steps: &[Value],
    execution_plan: &Value,
    bundle: &Value,
    existing: Option<&Value>,
) -> Result<Vec<MergeCheck>> {
    let plan = request.plan;
    let done = |id: &str| {
        let step = steps.iter().find(|s| s["id"] == id);
        existing
            .and_then(|r| r["steps"].as_array())
            .and_then(|a| a.iter().find(|s| s["id"] == id))
            .zip(step)
            .is_some_and(|(record, step)| reconcile(step, record) == Decision::Done)
    };
    let (checks, errors) = super::mergeability::mergeability_checks(
        execution_plan,
        &request.roots,
        bundle,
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
    let mut checked_plan = execution_plan.clone();
    if let Some(run) = existing {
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
        steps,
        &request.roots,
        bundle,
        request.flags.skip_checks,
        existing,
    )?;
    Ok(checks)
}
