//! Merge steps: forge reviews and branch merges, and their probes on resume.
use super::graph::{recovery, strings};
use super::{command::*, gates::*, journal::*, runtime::*};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

pub(super) fn provider_target(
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
pub(super) fn gated_review_identity(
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
pub(super) fn restore_gated_target_base(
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
pub(super) fn gate_merge_target(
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
pub(super) fn review_context(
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
pub(super) fn merge_call<T>(
    journal: &Journal,
    id: &str,
    call: impl FnOnce() -> Result<T>,
) -> Result<T> {
    journal.edit_step(id, |s| {
        s["attribution"] = json!("uncertain");
        s["intentAt"] = json!(now_iso());
        s["quiesced"] = json!(false);
    })?;
    let result = call();
    journal.edit_step(id, |s| s["quiesced"] = json!(true))?;
    result
}

pub(super) enum Probed {
    Applied(Value),
    Absent,
    Operator(String),
}

/// Ask where an uncertain step's effect stands. Merges read the review or the
/// target branch; commands run their declared probe.
pub(super) fn probe(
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

pub(super) fn probe_review_merge(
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

pub(super) fn probe_branch_merge(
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
pub(super) fn finish_done(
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
                if error
                    .chain()
                    .any(|cause| cause.is::<crate::providers::ChecksNotRead>()) =>
            {
                return Err(error.context(format!("cannot land {selector} without its checks")));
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

pub(super) fn provider_step(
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
pub(super) fn effective_pin(plan: &Value, journal: &Journal, repo: &str) -> Option<String> {
    accepted_gate_pin(&journal.snapshot(), repo)
        .or_else(|| plan["bundleHeads"][repo].as_str().map(str::to_owned))
}

// Reconciliation and recovery must verify the source actually merged, which
// may be an update gate's accepted SHA rather than the immutable plan's SHA.
pub(super) fn restore_review_receipt_target(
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

pub(super) fn pin_merge_result(
    step: &Value,
    bundle: &Value,
    roots: &Roots,
    output: &mut Value,
) -> Result<()> {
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
