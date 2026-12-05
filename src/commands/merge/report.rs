//! Read-side merge commands: `knit merge status` / `show`, and pushing a
//! recorded merge run's branch-target steps to their remotes.

use super::run::{record_landed_bases, settle_local_branches};
use super::{
    acquire_run_locks, latest_merge_run, resolve_stored_path, short_or_dash, short_sha, MergeRun,
    MergeRunStatus, MergeRunStep, MergeStepStatus, MergeTargetKind,
};
use crate::advice;
use crate::git::{branch_exists, git_output, rev_parse};
use crate::ids::slugify;
use crate::output as out;
use crate::store::{read_json, write_json};
use crate::time::now_iso;
use anyhow::{bail, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(super) fn show_merge_status(root: &Path, run_selector: Option<&str>) -> Result<()> {
    let (path, run) = resolve_merge_run(root, run_selector, &[])?;
    println!(
        "{} {} {}",
        out::heading("Merge run"),
        out::node(&run.id),
        out::status(run.status.as_str())
    );
    println!("{} {} -> {}", out::heading("Flow:"), run.source, run.into);
    println!(
        "{} {}",
        out::heading("Run file:"),
        out::path(path.display())
    );
    println!();
    println!(
        "{}  {}  {}  {}  {}  {}",
        out::header_field("repo", 14),
        out::header_field("target", 18),
        out::header_field("status", 12),
        out::header_field("before", 8),
        out::header_field("after", 8),
        out::heading("checkout")
    );
    for step in &run.steps {
        println!(
            "{}  {}  {}  {}  {}  {}",
            out::repo_field(&step.repo_id, 14),
            out::branch_field(&step.target, 18),
            out::status(&format!("{:<12}", step.status)),
            out::sha(short_or_dash(&step.before_sha)),
            out::sha(step.after_sha.as_deref().map(short_sha).unwrap_or("-")),
            out::path(&step.checkout_path)
        );
        if let Some(pushed_sha) = &step.pushed_sha {
            println!(
                "  pushed {} {}",
                out::sha(short_sha(pushed_sha)),
                step.pushed_at.as_deref().unwrap_or("")
            );
        } else if step.target_kind == MergeTargetKind::Branch
            && step.status == MergeStepStatus::Succeeded
        {
            println!("  {}", out::muted("not pushed"));
        }
        if let Some(message) = &step.message {
            println!(
                "  {}",
                out::danger(message.lines().next().unwrap_or(message))
            );
        }
    }
    if run.status == MergeRunStatus::Conflicted {
        advice::print(
            root,
            "`knit merge --continue` after resolving conflicts, or `knit merge --abort`.",
        );
    }
    Ok(())
}

pub(super) fn show_merge_run_json(root: &Path, run_selector: Option<&str>) -> Result<()> {
    let (_, run) = resolve_merge_run(root, run_selector, &[])?;
    println!("{}", serde_json::to_string_pretty(&run)?);
    Ok(())
}

pub(super) fn push_recorded_merge_run(
    root: &Path,
    run_selector: Option<&str>,
    repos: &[String],
    set_upstream: bool,
) -> Result<()> {
    let (path, mut run) = resolve_merge_run(
        root,
        run_selector,
        &[MergeRunStatus::Succeeded, MergeRunStatus::PushFailed],
    )?;
    let _locks = acquire_run_locks(root, &run)?;
    let pushed = push_merge_run_steps(root, &mut run, repos, set_upstream);
    if pushed.is_err() {
        // Steps that did push put their merges on the remote base all the same.
        record_landed_bases(root, &run);
    }
    pushed?;
    settle_local_branches(root, &run)?;
    run.status = MergeRunStatus::Succeeded;
    run.updated_at = now_iso();
    write_json(&path, &run)?;
    record_landed_bases(root, &run);
    Ok(())
}

pub(super) fn push_merge_run_steps(
    root: &Path,
    run: &mut MergeRun,
    repos: &[String],
    set_upstream: bool,
) -> Result<()> {
    let repo_filter = repos
        .iter()
        .map(|repo| slugify(repo))
        .collect::<BTreeSet<_>>();
    let mut failures = Vec::new();
    let mut pushable = Vec::new();
    let mut eligible = 0usize;
    for (index, step) in run.steps.iter().enumerate() {
        if step.target_kind != MergeTargetKind::Branch {
            continue;
        }
        if !repo_filter.is_empty() && !repo_filter.contains(&step.repo_id) {
            continue;
        }
        eligible += 1;
        if step.status != MergeStepStatus::Succeeded {
            failures.push(format!(
                "{}: step is {}, expected succeeded",
                step.repo_id, step.status
            ));
            continue;
        }
        let Some(after_sha) = step.after_sha.clone() else {
            failures.push(format!("{}: no afterSha recorded", step.repo_id));
            continue;
        };
        pushable.push((index, after_sha));
    }
    let steps = &run.steps;
    let results = crate::parallel::fan_out(
        &pushable,
        crate::parallel::git_jobs()?,
        |(index, _)| steps[*index].repo_id.clone(),
        |(index, after_sha)| push_merge_step(root, &steps[*index], after_sha, set_upstream),
        |_, _| {},
    );
    for ((index, after_sha), result) in pushable.iter().zip(results) {
        let step = &mut run.steps[*index];
        match result {
            Ok((remote, upstream)) => {
                step.pushed_at = Some(now_iso());
                step.pushed_sha = Some(after_sha.clone());
                step.push_remote = Some(remote);
                if let Err(error) = upstream {
                    failures.push(format!(
                        "{}: pushed, but failed to set upstream of {}: {error:#}",
                        step.repo_id, step.target
                    ));
                    continue;
                }
                println!(
                    "{}: {} origin/{} {}",
                    out::repo(&step.repo_id),
                    out::movement("pushed"),
                    step.target,
                    out::sha(short_sha(after_sha))
                );
            }
            Err(error) => failures.push(format!("{}: {error:#}", step.repo_id)),
        }
    }
    if !failures.is_empty() {
        bail!("merge push failed:\n{}", failures.join("\n"));
    }
    if eligible == 0 {
        bail!("Merge run has no branch-target steps to push.");
    }
    Ok(())
}

/// Push one merged step and, when asked, record upstream tracking. Returns the
/// remote it pushed to and whether setting the upstream worked.
fn push_merge_step(
    root: &Path,
    step: &MergeRunStep,
    after_sha: &str,
    set_upstream: bool,
) -> Result<(String, Result<()>)> {
    let checkout = resolve_stored_path(root, &step.checkout_path);
    let head = rev_parse(&checkout, "HEAD")?;
    if head != after_sha {
        bail!(
            "checkout HEAD {} does not match merge run afterSha {}",
            short_sha(&head),
            short_sha(after_sha)
        );
    }
    // The managed checkout is detached: push its HEAD to the branch on
    // origin. `push -u` sets nothing from a detached HEAD, so upstream
    // tracking is recorded on the local branch by hand below.
    let refspec = format!("HEAD:refs/heads/{}", step.target);
    let remote = step
        .push_remote
        .clone()
        .unwrap_or_else(|| "origin".to_owned());
    git_output(&checkout, ["push", &remote, refspec.as_str()])?;
    let mut upstream = Ok(());
    if set_upstream && remote == "origin" {
        let repo_root = Path::new(&step.repo_path);
        if branch_exists(repo_root, &step.target) {
            let flag = format!("--set-upstream-to=origin/{}", step.target);
            upstream =
                git_output(repo_root, ["branch", flag.as_str(), step.target.as_str()]).map(|_| ());
        }
    }
    Ok((remote, upstream))
}

fn resolve_merge_run(
    root: &Path,
    selector: Option<&str>,
    statuses: &[MergeRunStatus],
) -> Result<(PathBuf, MergeRun)> {
    if let Some(selector) = selector {
        let path = resolve_merge_run_selector(root, selector);
        let run: MergeRun = read_json(&path)?;
        if !statuses.is_empty() && !statuses.contains(&run.status) {
            bail!(
                "Merge run {} is {}, expected one of {}.",
                run.id,
                run.status,
                statuses
                    .iter()
                    .map(|status| status.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        return Ok((path, run));
    }
    latest_merge_run(root, statuses)
}

fn resolve_merge_run_selector(root: &Path, selector: &str) -> PathBuf {
    let path = PathBuf::from(selector);
    if path.exists() {
        return path;
    }
    root.join(".knit/merge-runs")
        .join(format!("{}.json", selector.trim_end_matches(".json")))
}
