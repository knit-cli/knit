use super::super::ownership::*;
use super::graph::{canonical_hash, compile, effect, recovery, strings};
use super::prepare::Prepared;
use super::{checkouts::*, command::*, gates::*, journal::*, merge::*, recover::*};
use crate::store::read_json;
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(super) type Roots = BTreeMap<String, PathBuf>;

pub(super) fn roots_from_file(path: Option<&Path>) -> Result<Roots> {
    path.map(read_json)
        .transpose()
        .map(Option::unwrap_or_default)
}
pub(super) fn preflight(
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
    super::super::in_order(
        &reviews,
        crate::parallel::forge_jobs()?,
        |step| step["id"].as_str().unwrap_or_default().to_string(),
        |step| preflight_review(step, plan, bundle, roots, existing),
    )
    .into_iter()
    .collect()
}

/// The live review reads of one merge or check-wait step's preflight.
pub(super) fn preflight_review(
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

pub(super) fn git(root: &Path, args: &[&str]) -> Result<String> {
    crate::git::git_output(root, args).map(|output| output.trim().into())
}

pub(super) fn needs_terminal(step: &Value) -> bool {
    step["interactive"] == true || (step["type"] == "manual" && !super::gates::is_gate(step))
}

pub(super) fn terminal_preflight(plan: &Value, local: bool) -> Result<()> {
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

pub(super) fn forward_step(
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

pub(super) fn forward_step_inner(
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

pub(super) fn resources(step: &Value, roots: &Roots, steps: &[Value]) -> BTreeSet<String> {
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
pub(super) fn forward(
    plan: &Value,
    bundle: &Value,
    roots: &Roots,
    journal: &Journal,
) -> Result<()> {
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
            let results = crate::parallel::fan_out(
                &batch,
                batch.len(),
                |s| s["id"].as_str().unwrap_or_default().to_string(),
                |s| {
                    let result = forward_step(s, plan, bundle, roots, journal);
                    if let Some(e) = result
                        .as_ref()
                        .err()
                        .filter(|e| e.downcast_ref::<super::gates::LandingPaused>().is_none())
                    {
                        journal.edit_step(s["id"].as_str().unwrap(), |r| {
                            r["status"] = json!("failed");
                            r["error"] = json!(format!("{e:#}"));
                        })?;
                    }
                    result
                },
                |_, _| {},
            );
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

pub(super) fn finalize(
    plan: &Value,
    bundle: &mut Value,
    journal: &Journal,
    out: &Path,
) -> Result<()> {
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

#[derive(Clone, Copy, Default)]
pub struct RunFlags {
    pub json_output: bool,
    pub skip_checks: bool,
    pub no_cache: bool,
}

/// A saved plan applied to a bundle artifact, without local checkouts.
pub struct ArtifactApply<'a> {
    pub plan: &'a Path,
    pub artifact: &'a Path,
    pub project_file: Option<&'a Path>,
    pub roots_file: Option<&'a Path>,
    pub run_out: &'a Path,
    pub out: &'a Path,
    pub resume: bool,
    pub expected_plan_hash: Option<&'a str>,
    pub flags: RunFlags,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RunMode {
    Start,
    Resume,
    Recover,
}

impl RunMode {
    pub(super) fn resume(self) -> bool {
        self != RunMode::Start
    }
    pub(super) fn recovering(self) -> bool {
        self == RunMode::Recover
    }
}

pub(super) struct LocalRun<'a> {
    pub(super) active: &'a mut crate::store::ActiveBundle,
    pub(super) options: Option<&'a super::super::FinishLandOptions<'a>>,
}

pub(super) struct RunRequest<'a> {
    pub(super) plan_path: &'a Path,
    pub(super) plan: &'a Value,
    pub(super) bundle: Value,
    pub(super) project: Option<&'a Value>,
    pub(super) roots: Roots,
    pub(super) run_out: &'a Path,
    pub(super) out: &'a Path,
    pub(super) mode: RunMode,
    pub(super) flags: RunFlags,
    pub(super) local: Option<LocalRun<'a>>,
    /// The command that writes a current plan when a fresh run's plan no
    /// longer matches the bundle; runs that continue keep their plan.
    pub(super) regenerate: Option<String>,
}

impl<'a> RunRequest<'a> {
    fn options(&self) -> Option<&'a super::super::FinishLandOptions<'a>> {
        self.local.as_ref().and_then(|local| local.options)
    }
    pub(super) fn acknowledge(&self) -> &'a [String] {
        self.options().map_or(&[], |options| options.acknowledge)
    }
    pub(super) fn note(&self) -> Option<&'a str> {
        self.options().and_then(|options| options.note)
    }
    pub(super) fn marks(&self) -> &'a [String] {
        self.options().map_or(&[], |options| options.mark)
    }
}

pub fn apply(request: ArtifactApply<'_>) -> Result<()> {
    let plan: Value = read_json(request.plan)?;
    super::verify_expected_hash(&plan, request.expected_plan_hash)?;
    let bundle: Value = read_json(request.artifact)?;
    let project = request.project_file.map(read_json::<Value>).transpose()?;
    if project.is_none()
        && plan["projectFingerprint"] != super::graph::project_fingerprint(&Value::Null)
    {
        bail!("--project-file is required to verify the saved recipe fingerprint before execution");
    }
    let roots = roots_from_file(request.roots_file)?;
    execute(RunRequest {
        plan_path: request.plan,
        plan: &plan,
        bundle,
        project: project.as_ref(),
        roots,
        run_out: request.run_out,
        out: request.out,
        mode: if request.resume {
            RunMode::Resume
        } else {
            RunMode::Start
        },
        flags: request.flags,
        local: None,
        regenerate: (!request.resume).then(|| {
            format!(
                "knit land plan --from-artifact {}{} --out {} --force",
                request.artifact.display(),
                request
                    .project_file
                    .map(|p| format!(" --project-file {}", p.display()))
                    .unwrap_or_default(),
                request.plan.display()
            )
        }),
    })
}

pub(super) fn execute(request: RunRequest<'_>) -> Result<()> {
    let artifact = request.local.is_none();
    let run_out = request.run_out;
    execute_run(request).map_err(|error| {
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

fn execute_run(mut request: RunRequest<'_>) -> Result<()> {
    let prepared = super::prepare::prepare(&request)?;
    // Holds the locks and the owner's `.alive` marker until this returns,
    // whichever way it returns.
    let mut acquired = acquire(&request, prepared)?;
    let ran = run_steps(&request, &acquired)?;
    finish(&mut request, &mut acquired, ran)
}

type LocalSync = (PathBuf, Vec<String>, bool);

struct Acquired {
    journal: Journal,
    bundle: Value,
    execution_plan: Value,
    workspace: PathBuf,
    scope: String,
    generation: PathBuf,
    legacy_generations: Vec<PathBuf>,
    claim: Option<crate::commands::remote::landing::LandingOwnership>,
    local_sync: Option<LocalSync>,
    _ownership: Ownership,
}

impl Acquired {
    fn record_generation(&self, plan: &Value, run: &Value, quiescent: bool) -> Result<()> {
        durable(
            &self.generation,
            &json!({"runId":run["id"],"planHash":canonical_hash(plan),"quiescent":quiescent,
                "runPath":self.journal.path,"workspace":self.workspace,"bundleId":plan["bundleId"],"scope":self.scope}),
        )
    }
}

fn acquire(request: &RunRequest<'_>, prepared: Prepared) -> Result<Acquired> {
    let plan = request.plan;
    let Prepared {
        mut existing,
        bundle,
        execution_plan,
        resolved_sources,
        expectations,
    } = prepared;
    let current = std::env::current_dir()?;
    let plan_directory = absolute(request.plan_path)?
        .parent()
        .context("plan directory required")?
        .to_path_buf();
    let workspace = crate::store::find_knit_root(&plan_directory)
        .or_else(|| crate::store::find_knit_root(&current))
        .unwrap_or(current);
    let scope = landing_scope(plan, &workspace);
    let ownership = lock_resources(plan, &request.roots, &scope)?;
    if let Some(run) = existing.as_mut().filter(|_| !request.mode.recovering()) {
        if interrupt_dead_attempts(run) {
            durable(request.run_out, run)?;
        }
    }
    if let Some(run) = existing.as_mut().filter(|_| !request.marks().is_empty()) {
        apply_marks(run, plan, request.marks())?;
        durable(request.run_out, run)?;
    }
    let generation = ownership_dir()?.join(generation_name(&scope));
    let legacy_generations = legacy_generations(plan)?;
    let local_sync = request.local.as_ref().and_then(|local| {
        local.options.map(|options| {
            (
                local.active.root.clone(),
                options.remote.to_vec(),
                options.no_remote,
            )
        })
    });
    let claim = claim_hosted(
        request,
        existing.as_ref(),
        &workspace,
        &generation,
        &legacy_generations,
        local_sync.as_ref(),
    )?;
    let journal = open_journal(
        request,
        existing,
        &bundle,
        &resolved_sources,
        &workspace,
        &expectations,
    )?;
    let acquired = Acquired {
        journal,
        bundle,
        execution_plan,
        workspace,
        scope,
        generation,
        legacy_generations,
        claim,
        local_sync,
        _ownership: ownership,
    };
    acquired.record_generation(plan, &acquired.journal.snapshot(), false)?;
    super::super::process::begin_execution()?;
    Ok(acquired)
}

fn claim_hosted(
    request: &RunRequest<'_>,
    existing: Option<&Value>,
    workspace: &Path,
    generation: &Path,
    legacy_generations: &[PathBuf],
    local_sync: Option<&LocalSync>,
) -> Result<Option<crate::commands::remote::landing::LandingOwnership>> {
    let (plan, recovering) = (request.plan, request.mode.recovering());
    let generations =
        || std::iter::once(generation).chain(legacy_generations.iter().map(PathBuf::as_path));
    let recorded_generation = generations().find(|path| path.exists());
    if existing.is_none() && !recovering {
        if let Some((root, remotes, no_remote)) = local_sync {
            crate::commands::remote::landing::sync_bundle_landing(root, plan, remotes, *no_remote)
                .context("push the landing plan to the sync remotes before running it (pass --no-remote to land without hosted ownership)")?;
        }
    }
    let claim = crate::commands::remote::landing::claim_for_run(
        workspace,
        plan,
        existing,
        request.run_out,
        recovering,
    )?;
    if claim.is_none() && existing.is_none() {
        for recorded in generations().filter(|path| path.exists()) {
            let latest: Value = read_json(recorded)?;
            if latest["quiescent"] == false {
                bail!(unresolved_generation(recorded, &latest, workspace));
            }
        }
    }
    if claim.is_none() {
        if let (Some(prior), Some(recorded)) = (existing, recorded_generation) {
            let latest: Value = read_json(recorded)?;
            if latest["runId"] != prior["id"] {
                bail!("landing run has been superseded; old resume/recovery cannot overwrite a newer environment generation");
            }
        }
    }
    Ok(claim)
}

fn open_journal(
    request: &RunRequest<'_>,
    existing: Option<Value>,
    bundle: &Value,
    resolved_sources: &Value,
    workspace: &Path,
    expectations: &[super::mergeability::MergeCheck],
) -> Result<Journal> {
    let journal = Journal {
        value: Mutex::new(existing.unwrap_or_else(|| {
            let snapshot = super::branch_checkout::source_snapshot(bundle, resolved_sources);
            let mut run = new_run(request.plan, request.plan_path, &snapshot);
            if let Some(project) = request.project {
                run["sourceProject"] = project.clone();
            }
            run
        })),
        path: absolute(request.run_out)?,
        bundle: Mutex::new(bundle.clone()),
        bundle_out: absolute(request.out)?,
        workspace: workspace.to_path_buf(),
        pins: Mutex::new(()),
        no_cache: request.flags.no_cache,
        sources: Mutex::new(Value::Null),
    };
    let (acknowledge, note) = (request.acknowledge(), request.note());
    journal.edit(|r| {
        r["finalization"]["synchronization"] = json!("pending");
        for id in acknowledge {
            if r["acknowledgements"][id].is_null() {
                r["acknowledgements"][id] = json!({"at":now_iso(),"notes":note});
            }
        }
        r["checksSkipped"] = json!(request.flags.skip_checks);
    })?;
    // Pin the tips the mergeability preflight planned against onto the run's
    // step receipts, durably, before the first merge executes. The drift
    // guard re-checks them immediately before each actual merge/push.
    for check in expectations {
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
    Ok(journal)
}

/// What the run stage leaves to finish: a completed forward run still needs its ledger entry.
enum Ran {
    Completed,
    Ended(Result<()>),
}

/// An error here means the run file could not be written, so nothing is finished.
fn run_steps(request: &RunRequest<'_>, acquired: &Acquired) -> Result<Ran> {
    let (execution_plan, journal) = (&acquired.execution_plan, &acquired.journal);
    let (bundle, roots) = (&acquired.bundle, &request.roots);
    if request.mode.recovering() {
        return Ok(Ran::Ended(compensation(
            execution_plan,
            bundle,
            roots,
            journal,
        )));
    }
    journal.edit(|r| {
        r["status"] = json!("running");
        r.as_object_mut().unwrap().remove("pause");
        r.as_object_mut().unwrap().remove("error");
    })?;
    let error = match forward(execution_plan, bundle, roots, journal) {
        Ok(()) => return Ok(Ran::Completed),
        Err(error) => error,
    };
    if let Some(pause) = error.downcast_ref::<super::gates::LandingPaused>() {
        journal.edit(|r| {
            r["status"] = json!("paused");
            r["pause"] = json!({"step":pause.step,"instructions":pause.instructions,
                "since":now_iso(),"waitingFor":pause.waiting_for,"next":pause.next});
        })?;
        return Ok(Ran::Ended(Ok(())));
    }
    journal.edit(|r| {
        r["status"] = json!("failed");
        r["error"] = json!(format!("{error:#}"));
        r["serviceStatus"] = json!("unknown");
    })?;
    if request.plan["onFailure"] == "recover" && !super::super::process::cancellation_requested() {
        let _ = compensation(execution_plan, bundle, roots, journal);
    }
    Ok(Ran::Ended(Err(error)))
}

fn finish(request: &mut RunRequest<'_>, acquired: &mut Acquired, ran: Ran) -> Result<()> {
    let plan = request.plan;
    let recovering = request.mode.recovering();
    let journal = &acquired.journal;
    let result = match ran {
        Ran::Completed => finalize(plan, &mut acquired.bundle, journal, request.out),
        Ran::Ended(result) => result,
    };
    if let Some(local) = request.local.as_ref() {
        super::base_commits::record(local.active, &journal.snapshot());
    }
    let result = result.and_then(|()| {
        if !recovering && journal.snapshot()["status"] != "paused" {
            if let Some(local) = request.local.as_mut() {
                finish_local(local.active, plan, journal, local.options)?;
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
    durable(request.out, &journal.bundle.lock().unwrap().clone())?;
    let snapshot = journal.snapshot();
    let quiescent = run_is_quiescent(&snapshot);
    acquired.record_generation(plan, &snapshot, quiescent)?;
    if quiescent {
        // This run, started by an earlier release, is resolved now.
        for legacy in &acquired.legacy_generations {
            if read_json::<Value>(legacy).is_ok_and(|latest| latest["runId"] == snapshot["id"]) {
                fs::remove_file(legacy)
                    .with_context(|| format!("failed to remove {}", legacy.display()))?;
            }
        }
        // Still inside this project's landing ownership, so no other run of
        // the project is executing in the checkouts being removed.
        super::checkouts::after_run(&journal.path, &snapshot, Some(&acquired.workspace));
    }
    let completion = crate::commands::remote::landing::finish_for_plan(
        acquired.claim.take(),
        &snapshot,
        quiescent,
    );
    if let Err(e) = &completion {
        journal.edit(|r| {
            r["finalization"]["synchronization"] = json!("failed");
            r["finalization"]["syncError"] = json!(format!("{e:#}"));
        })?;
    }
    // Once the authority accepts the final receipt, keep it immutable even if
    // a secondary sync destination fails. Ordinary sync can retry those bytes.
    let completion = completion.and_then(|()| {
        if let Some((root, remotes, no_remote)) = &acquired.local_sync {
            crate::commands::remote::landing::sync_bundle_landing(root, plan, remotes, *no_remote)?;
        }
        Ok(())
    });
    report(journal, request.run_out, request.flags.json_output)?;
    result.and(completion)
}

fn report(journal: &Journal, run_out: &Path, json_output: bool) -> Result<()> {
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
    Ok(())
}

pub(crate) struct LocalApply<'a> {
    pub(crate) plan_path: &'a Path,
    pub(crate) run_path: Option<&'a Path>,
    pub(crate) recovering: bool,
    pub(crate) options: Option<&'a super::super::FinishLandOptions<'a>>,
    pub(crate) expected_plan_hash: Option<&'a str>,
    pub(crate) flags: RunFlags,
}

/// Refuses commits in the bundle's checkouts that Knit has not recorded: the
/// plan does not describe them. A resumed run also allows the repositories
/// whose landing gate moves them.
pub(crate) fn refuse_unrecorded_commits(
    active: &crate::store::ActiveBundle,
    plan: &Value,
    plan_path: &Path,
    resuming: bool,
) -> Result<()> {
    let mut live = super::branch_checkout::live_sources(plan);
    if resuming {
        live.extend(super::gates::gated_repos(plan));
    }
    let unrecorded: Vec<String> = crate::tracking::detect_unrecorded_changes(active)?
        .into_iter()
        .map(|change| change.repo_id)
        .filter(|repo| !live.contains(repo))
        .collect();
    if unrecorded.is_empty() {
        return Ok(());
    }
    let bundle = &active.bundle.id;
    bail!(
        "{} {} commits Knit has not recorded, so the landing plan does not describe them and nothing was landed.\nNext: run, in this order, `knit --bundle {bundle} sync` to record them, `knit --bundle {bundle} push` to put them on the reviews, and `{}` to make a plan that includes them; then apply again.",
        unrecorded.join(", "),
        if unrecorded.len() == 1 { "has" } else { "have" },
        super::freshness::regenerate_command(active, plan, plan_path)
    )
}

pub(crate) fn local_apply(
    active: &mut crate::store::ActiveBundle,
    request: LocalApply<'_>,
) -> Result<()> {
    let plan: Value = read_json(request.plan_path)?;
    super::verify_expected_hash(&plan, request.expected_plan_hash)?;
    let held = match request.run_path {
        None if !request.recovering => {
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
                LocalApply {
                    plan_path: &stored,
                    run_path: Some(path),
                    recovering: false,
                    expected_plan_hash: None,
                    ..request
                },
            );
        }
    }
    let project = super::generate::local_project(active)?;
    let roots = bound_roots(active, &plan, &project)?;
    let finalization_only = request
        .run_path
        .filter(|p| p.exists())
        .map(read_json::<Value>)
        .transpose()?
        .is_some_and(|r| {
            r["steps"]
                .as_array()
                .is_some_and(|steps| steps.iter().all(|s| s["status"] == "succeeded"))
        });
    let skip_checks = request.flags.skip_checks;
    if !request.recovering && !finalization_only {
        refuse_unrecorded_commits(active, &plan, request.plan_path, request.run_path.is_some())?;
        let mut live = super::branch_checkout::live_sources(&plan);
        if request.run_path.is_some() {
            live.extend(super::gates::gated_repos(&plan));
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
    if request.options.is_some_and(|o| o.tag.is_some()) && plan["terminal"] == false {
        bail!("tag requires a terminal destination");
    }
    if let Some(path) = &held {
        eprintln!(
            "Continuing the earlier landing run {}: it still holds this plan's landing lock.",
            crate::output::path(path.display())
        );
    }
    let run_path = request
        .run_path
        .map(PathBuf::from)
        .or(held)
        .unwrap_or_else(|| {
            active.root.join(".knit/land-runs").join(format!(
                "land-{}-{}.run.json",
                active.bundle.id,
                unique_id("run")
            ))
        });
    let mode = if request.recovering {
        RunMode::Recover
    } else if run_path.exists() {
        RunMode::Resume
    } else {
        RunMode::Start
    };
    let raw_bundle: Value = read_json(&active.bundle_path)?;
    let bundle = crate::model::preserve_bundle_extensions(
        &raw_bundle,
        serde_json::to_value(&active.bundle)?,
    )?;
    let output = active.bundle_path.clone();
    let regenerate = (mode == RunMode::Start)
        .then(|| super::freshness::regenerate_command(active, &plan, request.plan_path));
    execute(RunRequest {
        plan_path: request.plan_path,
        plan: &plan,
        bundle,
        project: if request.recovering {
            None
        } else {
            Some(&project)
        },
        roots,
        run_out: &run_path,
        out: &output,
        mode,
        flags: request.flags,
        local: Some(LocalRun {
            active,
            options: request.options,
        }),
        regenerate,
    })
}

fn bound_roots(
    active: &crate::store::ActiveBundle,
    plan: &Value,
    project: &Value,
) -> Result<Roots> {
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
    super::branch_checkout::local_roots(plan, project, active, &mut roots)?;
    Ok(roots)
}

pub(super) fn finish_local(
    active: &mut crate::store::ActiveBundle,
    plan: &Value,
    journal: &Journal,
    options: Option<&super::super::FinishLandOptions<'_>>,
) -> Result<()> {
    active.bundle = read_json(&active.bundle_path)?;
    let run = journal.snapshot();
    let mut upload = Ok(());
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
            let synced = super::super::sync_landed_bundle(active, options);
            let mut raw = journal.bundle.lock().unwrap();
            *raw = crate::model::preserve_bundle_extensions(
                &raw,
                serde_json::to_value(&active.bundle)?,
            )?;
            durable(&active.bundle_path, &raw)?;
            drop(raw);
            let state = if synced.is_ok() {
                "succeeded"
            } else {
                "failed"
            };
            journal.edit(|r| r["finalization"]["bundleSynchronization"] = json!(state))?;
            upload = synced;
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
    journal.edit(|r| r["finalized"] = json!(true))?;
    upload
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
