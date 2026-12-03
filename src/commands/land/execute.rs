//! Executes a land plan: schedules steps into dependency waves, runs each step
//! (merge PR, wait for checks, run command, deploy), and records progress into
//! the land run file and bundle ledger.

use super::process::{begin_execution, cancellation_requested, run_streamed};
use super::{
    display_path_for_storage, ensure_open_and_ready, non_empty, repo_context, required_repo_id,
    resolve_stored_path, resolve_subdir, run_step, safe_timestamp, state_is_merged, LandCheckout,
    LandPlan, LandRun, LandRunStep, LandStatus, LandStep, LandStepKind, PublicationUpdate,
    StepOutcome, LAND_RUN_KIND,
};
use crate::git::{git_output, is_git_worktree, rev_parse};
use crate::ids::{node_id, slugify};
use crate::model::{
    BundleNode, DeployCheckoutUpdate, DeployMode, PublicationEntry, SCHEMA_VERSION,
};
use crate::output as out;
use crate::providers::{self, publication_for_repo, PullRequest};
use crate::store::{save_active_bundle, write_json, ActiveBundle};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) fn execute_run(
    active: &mut ActiveBundle,
    plan: &LandPlan,
    order: &[String],
    run: &mut LandRun,
    run_path: &Path,
) -> Result<()> {
    preflight_branch_merge_identity(active, plan)?;
    begin_execution()?;
    let waves = step_waves(&plan.steps, order)?;

    for wave in &waves {
        let mut pending: Vec<(&LandStep, usize)> = Vec::new();
        for step_id in wave {
            let Some(step) = plan.steps.iter().find(|s| &s.id == step_id) else {
                bail!(
                    "land plan order references step `{step_id}`, which the plan does not contain"
                );
            };
            let Some(run_index) = run.steps.iter().position(|run_step| run_step.id == step.id)
            else {
                bail!(
                    "land run does not record step `{}`; the plan was changed after the run started, so start a new landing with `knit land apply`",
                    step.id
                );
            };
            if run.steps[run_index].status == LandStatus::Succeeded {
                continue;
            }
            ensure_needs_succeeded(run, step)?;
            run.steps[run_index].status = LandStatus::Running;
            run.steps[run_index].started_at = Some(now_iso());
            run.steps[run_index].finished_at = None;
            run.steps[run_index].detail = None;
            run.steps[run_index].stdout = None;
            run.steps[run_index].stderr = None;
            run.steps[run_index].exit_code = None;
            pending.push((step, run_index));
        }

        if pending.is_empty() {
            continue;
        }

        run.status = LandStatus::Running;
        run.updated_at = now_iso();
        write_json(run_path, run)?;

        for (step, _) in &pending {
            println!("{} {}", out::movement("running"), out::node(&step.id));
        }

        let active_shared: &ActiveBundle = active;
        let results: Vec<(String, StepOutcome)> = if pending.len() == 1 {
            let (step, _) = &pending[0];
            let outcome = match execute_step(active_shared, plan, step) {
                Ok(outcome) => outcome,
                Err(error) => StepOutcome {
                    success: false,
                    detail: error.to_string(),
                    publication_url: step_publication(active_shared, step)
                        .map(|publication| publication.url),
                    stdout: None,
                    stderr: None,
                    exit_code: None,
                    publication_update: None,
                },
            };
            vec![(step.id.clone(), outcome)]
        } else {
            let mut results = Vec::with_capacity(pending.len());
            std::thread::scope(|scope| {
                let handles: Vec<_> = pending
                    .iter()
                    .map(|(step, _)| {
                        let step_id = step.id.clone();
                        scope.spawn(move || {
                            let outcome = match execute_step(active_shared, plan, step) {
                                Ok(outcome) => outcome,
                                Err(error) => StepOutcome {
                                    success: false,
                                    detail: error.to_string(),
                                    publication_url: step_publication(active_shared, step)
                                        .map(|publication| publication.url),
                                    stdout: None,
                                    stderr: None,
                                    exit_code: None,
                                    publication_update: None,
                                },
                            };
                            (step_id, outcome)
                        })
                    })
                    .collect();
                for handle in handles {
                    results.push(handle.join().expect("land step thread panicked"));
                }
            });
            results
        };

        let mut bundle_dirty = false;
        let mut any_failed = false;
        for (step_id, outcome) in &results {
            let run_index = run
                .steps
                .iter()
                .position(|run_step| &run_step.id == step_id)
                .expect("run contains every plan step");
            let run_step = &mut run.steps[run_index];
            run_step.status = if outcome.success {
                LandStatus::Succeeded
            } else {
                LandStatus::Failed
            };
            run_step.finished_at = Some(now_iso());
            run_step.detail = Some(outcome.detail.clone());
            run_step.publication_url = outcome.publication_url.clone();
            run_step.stdout = outcome.stdout.clone();
            run_step.stderr = outcome.stderr.clone();
            run_step.exit_code = outcome.exit_code;

            if outcome.success {
                println!(
                    "{} {} {}",
                    out::ok("succeeded"),
                    out::node(step_id),
                    out::muted(&outcome.detail)
                );
            } else {
                any_failed = true;
                println!(
                    "{} {} {}",
                    out::danger("failed"),
                    out::node(step_id),
                    outcome.detail
                );
            }

            if outcome.success {
                let step = plan
                    .steps
                    .iter()
                    .find(|step| &step.id == step_id)
                    .expect("plan step");
                if matches!(
                    step.step_type,
                    LandStepKind::MergePr | LandStepKind::MergeBranch
                ) {
                    if let Some(repo_id) = &step.repo_id {
                        let destination = outcome
                            .publication_update
                            .as_ref()
                            .and_then(|update| update.pr.base_ref_name.clone())
                            .or_else(|| step.target_branch.clone());
                        if let Some(destination) = destination.filter(|target| !target.is_empty()) {
                            if active.bundle.nodes.iter().any(|node| {
                                node.node_type == "branch.landed"
                                    && node.run_id.as_deref() == Some(run.id.as_str())
                                    && node
                                        .repo_ids
                                        .as_ref()
                                        .is_some_and(|ids| ids.contains(repo_id))
                                    && node
                                        .landing
                                        .as_ref()
                                        .and_then(|landing| landing.target_branch.as_ref())
                                        == Some(&destination)
                            }) {
                                continue;
                            }
                            let source = outcome
                                .publication_update
                                .as_ref()
                                .and_then(|update| update.pr.head_ref_oid.clone())
                                .or_else(|| plan.bundle_heads.get(repo_id).cloned());
                            active.bundle.nodes.push(BundleNode::branch_landed(
                                node_id("landing"),
                                now_iso(),
                                repo_id.clone(),
                                destination,
                                source,
                                run.id.clone(),
                                plan.lane.clone(),
                            ));
                            active.bundle.head_node_id =
                                active.bundle.nodes.last().map(|n| n.id.clone());
                            active.bundle.updated_at = now_iso();
                            bundle_dirty = true;
                        }
                    }
                }
            }

            if let Some(update) = &outcome.publication_update {
                let forge = providers::for_repo(&update.repo)?;
                providers::upsert_publication(
                    &mut active.bundle,
                    &update.repo,
                    forge.as_ref(),
                    &update.pr,
                );
                bundle_dirty = true;
            }
        }

        run.updated_at = now_iso();
        run.status = if any_failed {
            LandStatus::Failed
        } else {
            LandStatus::Running
        };
        // Save receipts before marking these steps durably succeeded. A retry
        // can recover an already-merged review, but must not skip its receipt.
        if bundle_dirty {
            save_active_bundle(active)?;
        }
        write_json(run_path, run)?;

        if any_failed {
            print_failed_output_excerpts(&results, &active.root, run_path);
            let failed_ids: Vec<_> = results
                .iter()
                .filter(|(_, o)| !o.success)
                .map(|(id, _)| id.as_str())
                .collect();
            let label = if failed_ids.len() == 1 {
                "step"
            } else {
                "steps"
            };
            let stopped = format!(
                "Land run {} stopped at {} {}.",
                run.id,
                label,
                failed_ids.join(", ")
            );
            let full_output = format!(
                "Full output: {}.",
                out::path(display_path_for_storage(&active.root, run_path))
            );

            if plan.on_failure == Some(crate::model::LandOnFailure::Rollback) {
                println!(
                    "{} creating revert PRs for already-merged steps (onFailure: rollback)",
                    out::movement("rolling back")
                );
                match super::rollback::rollback_merged_steps(active, run, run_path) {
                    Ok(Some(group_id)) => bail!(
                        "{stopped} {full_output} Rolled back: revert group {group_id} opened revert PRs for the merged steps."
                    ),
                    Ok(None) => bail!(
                        "{stopped} {full_output} No PRs had merged yet; nothing to roll back."
                    ),
                    Err(error) => bail!(
                        "{stopped} {full_output} Automatic rollback failed: {error:#}. Run `knit land rollback` to retry it."
                    ),
                };
            }
            bail!("{stopped} {full_output} Fix the issue and run `knit land resume`, or run `knit land rollback` to revert the steps that already merged.");
        }
    }

    run.status = LandStatus::Succeeded;
    run.updated_at = now_iso();
    write_json(run_path, run)?;
    append_landed_node(active, plan, run)?;
    save_active_bundle(active)?;
    println!("{} {}", out::heading("Feature landed"), out::node(&run.id));
    Ok(())
}

fn print_failed_output_excerpts(results: &[(String, StepOutcome)], root: &Path, run_path: &Path) {
    for (step_id, outcome) in results.iter().filter(|(_, outcome)| !outcome.success) {
        let Some(excerpt) = failure_output_excerpt(outcome) else {
            continue;
        };
        println!(
            "  {} {} output excerpt:",
            out::node(step_id),
            out::danger("failed")
        );
        println!("{excerpt}");
    }
    println!(
        "  {} {}",
        out::heading("Full output:"),
        out::path(display_path_for_storage(root, run_path))
    );
}

fn failure_output_excerpt(outcome: &StepOutcome) -> Option<String> {
    let mut sections = Vec::new();
    if let Some(stderr) = outcome.stderr.as_deref().and_then(stream_excerpt) {
        sections.push(format!("    stderr:\n{}", indent(&stderr, "      ")));
    }
    if let Some(stdout) = outcome.stdout.as_deref().and_then(stream_excerpt) {
        sections.push(format!("    stdout:\n{}", indent(&stdout, "      ")));
    }
    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n"))
    }
}

fn stream_excerpt(output: &str) -> Option<String> {
    const DIAGNOSTIC_SEARCH_LINES: usize = 80;
    const CONTEXT_BEFORE: usize = 4;
    const CONTEXT_AFTER: usize = 20;
    const TAIL_LINES: usize = 24;
    const MAX_LINE_CHARS: usize = 220;

    let normalized = output.replace('\r', "\n");
    let lines: Vec<_> = normalized
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    let search_start = lines.len().saturating_sub(DIAGNOSTIC_SEARCH_LINES);
    let recent = &lines[search_start..];
    let diagnostic_index = recent
        .iter()
        .position(|line| is_strong_diagnostic_line(line))
        .or_else(|| recent.iter().position(|line| is_weak_diagnostic_line(line)))
        .map(|offset| search_start + offset);
    let (start, end) = if let Some(index) = diagnostic_index {
        (
            index.saturating_sub(CONTEXT_BEFORE),
            lines.len().min(index + CONTEXT_AFTER + 1),
        )
    } else {
        (lines.len().saturating_sub(TAIL_LINES), lines.len())
    };

    let mut excerpt = Vec::new();
    if start > 0 {
        excerpt.push(format!("... {} earlier line(s) omitted", start));
    }
    excerpt.extend(
        lines[start..end]
            .iter()
            .map(|line| truncate_line(line, MAX_LINE_CHARS)),
    );
    if end < lines.len() {
        excerpt.push(format!("... {} later line(s) omitted", lines.len() - end));
    }
    Some(excerpt.join("\n"))
}

fn is_strong_diagnostic_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error:")
        || lower.contains("fatal:")
        || lower.contains("traceback")
        || lower.contains("exception")
        || lower.contains("panic")
}

fn is_weak_diagnostic_line(line: &str) -> bool {
    line.to_ascii_lowercase().contains("failed")
}

fn truncate_line(line: &str, max_chars: usize) -> String {
    let mut chars = line.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn indent(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|line| format!("{prefix}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn step_waves(steps: &[LandStep], order: &[String]) -> Result<Vec<Vec<String>>> {
    let mut waves = Vec::new();
    let mut satisfied = BTreeSet::new();
    let mut remaining: BTreeSet<String> = order.iter().cloned().collect();

    while !remaining.is_empty() {
        let mut wave = Vec::new();
        for step_id in order {
            if !remaining.contains(step_id) {
                continue;
            }
            let Some(step) = steps.iter().find(|s| &s.id == step_id) else {
                bail!(
                    "land plan order references step `{step_id}`, which the plan does not contain"
                );
            };
            if step.needs.iter().all(|need| satisfied.contains(need)) {
                wave.push(step_id.clone());
            }
        }
        if wave.is_empty() {
            bail!("land plan contains a dependency cycle among remaining steps");
        }
        for id in &wave {
            remaining.remove(id);
            satisfied.insert(id.clone());
        }
        waves.push(wave);
    }

    Ok(waves)
}

fn execute_step(active: &ActiveBundle, plan: &LandPlan, step: &LandStep) -> Result<StepOutcome> {
    if cancellation_requested() {
        bail!("landing cancelled before step `{}`", step.id);
    }
    match step.step_type {
        LandStepKind::MergePr => execute_merge_pr(active, plan, step),
        LandStepKind::MergeBranch => execute_merge_branch(active, step),
        LandStepKind::WaitChecks => execute_wait_checks(active, step),
        LandStepKind::Manual => bail!("manual steps require schemaVersion 0.2"),
        LandStepKind::AwaitUpdate => bail!("await_update steps require schemaVersion 0.2"),
        LandStepKind::Run => execute_run_command(active, step),
        LandStepKind::Deploy => execute_deployment(active, step),
    }
}

/// Branch merges are authored locally with the git-config identity; refuse
/// before any step runs when a repository they merge in has none.
fn preflight_branch_merge_identity(active: &ActiveBundle, plan: &LandPlan) -> Result<()> {
    crate::author::require_identity(
        plan.steps
            .iter()
            .filter(|step| step.step_type == LandStepKind::MergeBranch)
            .filter_map(|step| step.repo_id.as_deref())
            .filter_map(|repo_id| {
                active
                    .bundle
                    .repos
                    .iter()
                    .find(|repo| repo.id == repo_id)
                    .map(|repo| (repo_id, PathBuf::from(&repo.path)))
            }),
    )
}

/// Put the bundle's feature branch on a destination branch it passes through.
/// No review object is spent: the bundle's PR stays open against the
/// destination that ends its life, and this branch merge is what an
/// environment actually deploys from.
fn execute_merge_branch(active: &ActiveBundle, step: &LandStep) -> Result<StepOutcome> {
    let repo_id = required_repo_id(step)?;
    let repo = active
        .bundle
        .repos
        .iter()
        .find(|repo| repo.id == repo_id)
        .with_context(|| format!("{repo_id}: not tracked in this bundle"))?
        .clone();
    let branch = step
        .target_branch
        .as_deref()
        .with_context(|| format!("{}: merge_branch step has no targetBranch", step.id))?;
    let feature_branch = repo.feature_branch.as_deref().with_context(|| {
        format!("{repo_id}: no feature branch recorded. Run `knit bundle worktree`.")
    })?;

    let outcome = crate::commands::merge::merge_branch_into_target(
        &active.root,
        &repo,
        if crate::contribution::configured(&repo) {
            repo.head_sha
                .as_deref()
                .context("missing recorded source SHA")?
        } else {
            feature_branch
        },
        Some(feature_branch),
        branch,
        true,
        None,
    )?;
    let detail = if outcome.merged {
        format!(
            "merged {feature_branch} into {branch} ({}) and pushed",
            &outcome.after_sha[..outcome.after_sha.len().min(8)]
        )
    } else {
        format!("{branch} already contains {feature_branch}")
    };
    Ok(StepOutcome {
        success: true,
        detail,
        publication_url: None,
        stdout: None,
        stderr: None,
        exit_code: None,
        publication_update: None,
    })
}

fn execute_merge_pr(
    active: &ActiveBundle,
    plan: &LandPlan,
    step: &LandStep,
) -> Result<StepOutcome> {
    let repo_id = required_repo_id(step)?;
    let (_, repo, cwd) = repo_context(active, repo_id)?;
    let forge = providers::for_repo(&repo)?;
    let target = crate::contribution::target(
        &cwd,
        &repo,
        forge.as_ref(),
        &publication_for_repo(&active.bundle, repo_id)
            .context("missing review")?
            .base_branch,
        false,
    )?;
    let publication = publication_for_repo(&active.bundle, repo_id)
        .with_context(|| format!("{repo_id}: no review publication recorded"))?
        .clone();
    let pr = forge.view(&target, &publication.url)?;
    if state_is_merged(&pr) {
        return Ok(StepOutcome {
            success: true,
            detail: "already merged".to_string(),
            publication_url: Some(publication.url),
            stdout: None,
            stderr: None,
            exit_code: None,
            publication_update: Some(PublicationUpdate { repo, pr }),
        });
    }
    let pr =
        providers::settle_mergeability(forge.as_ref(), &target, &publication.url, repo_id, pr)?;
    ensure_open_and_ready(repo_id, &pr)?;

    let mut detail = Vec::new();
    if step.wait_for_checks.unwrap_or(true) {
        let summary = forge.wait_for_checks(
            &target,
            &publication.url,
            step.required_checks_only.unwrap_or(true),
            step.timeout_seconds.unwrap_or(1800),
            step.interval_seconds.unwrap_or(10),
        )?;
        detail.push(format!("checks {}", summary.status));
    }

    let method = step.method.unwrap_or_default();
    forge.merge(
        &target,
        &publication.url,
        method.as_str(),
        step.delete_branch.unwrap_or(false),
        pr.head_ref_oid.as_deref(),
    )?;
    let refreshed = forge
        .view(&target, &publication.url)
        .unwrap_or_else(|_| PullRequest {
            state: Some("MERGED".to_string()),
            ..pr.clone()
        });
    detail.push(format!("merged with {method}"));
    let _ = plan;

    Ok(StepOutcome {
        success: true,
        detail: detail.join("; "),
        publication_url: Some(publication.url),
        stdout: None,
        stderr: None,
        exit_code: None,
        publication_update: Some(PublicationUpdate {
            repo,
            pr: refreshed,
        }),
    })
}

fn execute_wait_checks(active: &ActiveBundle, step: &LandStep) -> Result<StepOutcome> {
    let repo_id = required_repo_id(step)?;
    let (_, repo, cwd) = repo_context(active, repo_id)?;
    let forge = providers::for_repo(&repo)?;
    let target = crate::contribution::target(
        &cwd,
        &repo,
        forge.as_ref(),
        &publication_for_repo(&active.bundle, repo_id)
            .context("missing review")?
            .base_branch,
        false,
    )?;
    let publication = publication_for_repo(&active.bundle, repo_id)
        .with_context(|| format!("{repo_id}: no review publication recorded"))?;
    let summary = forge.wait_for_checks(
        &target,
        &publication.url,
        step.required_only.unwrap_or(true),
        step.timeout_seconds.unwrap_or(1800),
        step.interval_seconds.unwrap_or(10),
    )?;
    let detail = if summary.runs.is_empty() {
        summary.status
    } else {
        format!("{} ({} check(s))", summary.status, summary.runs.len())
    };

    Ok(StepOutcome {
        success: true,
        detail,
        publication_url: Some(publication.url.clone()),
        stdout: None,
        stderr: None,
        exit_code: None,
        publication_update: None,
    })
}

fn execute_run_command(active: &ActiveBundle, step: &LandStep) -> Result<StepOutcome> {
    if step.command.is_empty() {
        bail!("run step `{}` has an empty command", step.id);
    }
    let cwd = step
        .cwd
        .as_deref()
        .map(|cwd| resolve_stored_path(&active.root, cwd))
        .unwrap_or_else(|| active.root.clone());
    let output = run_streamed(
        Command::new(&step.command[0])
            .args(&step.command[1..])
            .current_dir(&cwd)
            .envs(&step.env),
        step.timeout_seconds,
    )
    .with_context(|| {
        format!(
            "failed to run `{}` in {}",
            step.command.join(" "),
            cwd.display()
        )
    })?;
    let stdout = output.stdout;
    let stderr = output.stderr;
    let exit_code = output.status.code();
    let success = output.status.success() && !output.timed_out && !output.cancelled;
    let detail = if output.cancelled {
        format!("`{}` cancelled", step.command.join(" "))
    } else if output.timed_out {
        format!(
            "`{}` timed out after {} seconds",
            step.command.join(" "),
            step.timeout_seconds
                .unwrap_or(super::process::DEFAULT_COMMAND_TIMEOUT_SECONDS)
        )
    } else if success {
        format!("ran `{}`", step.command.join(" "))
    } else {
        format!(
            "`{}` exited with {}",
            step.command.join(" "),
            exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string())
        )
    };

    Ok(StepOutcome {
        success,
        detail,
        publication_url: None,
        stdout: non_empty(stdout),
        stderr: non_empty(stderr),
        exit_code,
        publication_update: None,
    })
}

fn execute_deployment(active: &ActiveBundle, step: &LandStep) -> Result<StepOutcome> {
    let mode = step.deployment_mode.unwrap_or(if step.command.is_empty() {
        DeployMode::Push
    } else {
        DeployMode::Command
    });
    let repo_id = required_repo_id(step)?;

    if mode == DeployMode::Push {
        if !step.command.is_empty() {
            bail!(
                "deploy step `{}` uses push mode and must not provide command",
                step.id
            );
        }
        return Ok(StepOutcome {
            success: true,
            detail: format!("{repo_id} deployment triggered by merge"),
            publication_url: None,
            stdout: None,
            stderr: None,
            exit_code: None,
            publication_update: None,
        });
    }

    if step.command.is_empty() {
        bail!(
            "deploy step `{}` must provide command in command mode",
            step.id
        );
    }

    let (cwd, checkout_detail) = deployment_cwd(active, repo_id, step)?;
    let output = run_streamed(
        Command::new(&step.command[0])
            .args(&step.command[1..])
            .current_dir(&cwd)
            .envs(&step.env)
            .env("KNIT_ROOT", &active.root)
            .env("KNIT_BUNDLE", &active.bundle.id)
            .env("KNIT_REPO", repo_id)
            .env("KNIT_DEPLOY_CHECKOUT", &cwd),
        step.timeout_seconds,
    )
    .with_context(|| {
        format!(
            "failed to run deploy `{}` in {}",
            step.command.join(" "),
            cwd.display()
        )
    })?;
    let stdout = output.stdout;
    let stderr = output.stderr;
    let exit_code = output.status.code();
    let success = output.status.success() && !output.timed_out && !output.cancelled;
    let detail = if output.cancelled {
        format!("deploy `{}` cancelled", step.command.join(" "))
    } else if output.timed_out {
        format!(
            "deploy `{}` timed out after {} seconds",
            step.command.join(" "),
            step.timeout_seconds
                .unwrap_or(super::process::DEFAULT_COMMAND_TIMEOUT_SECONDS)
        )
    } else if success {
        format!("deployed {repo_id} from {checkout_detail}")
    } else {
        format!(
            "deploy `{}` exited with {}",
            step.command.join(" "),
            exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string())
        )
    };

    Ok(StepOutcome {
        success,
        detail,
        publication_url: None,
        stdout: non_empty(stdout),
        stderr: non_empty(stderr),
        exit_code,
        publication_update: None,
    })
}

fn deployment_cwd(
    active: &ActiveBundle,
    repo_id: &str,
    step: &LandStep,
) -> Result<(PathBuf, String)> {
    let (base, detail) = if let Some(checkout) = &step.checkout {
        let path = prepare_deployment_checkout(active, repo_id, checkout)?;
        let remote = checkout.remote.as_deref().unwrap_or("origin");
        (path, format!("{remote}/{}", checkout.branch))
    } else {
        let (_, _, cwd) = repo_context(active, repo_id)?;
        (cwd, "bundle checkout".to_string())
    };
    let cwd = step
        .cwd
        .as_deref()
        .map(|cwd| resolve_subdir(&base, cwd))
        .unwrap_or(base);
    if !cwd.exists() {
        bail!(
            "deploy step `{}` cwd does not exist: {}",
            step.id,
            cwd.display()
        );
    }
    Ok((cwd, detail))
}

fn prepare_deployment_checkout(
    active: &ActiveBundle,
    repo_id: &str,
    checkout: &LandCheckout,
) -> Result<PathBuf> {
    if checkout.branch.trim().is_empty() {
        bail!("deploy checkout branch must not be empty");
    }
    let repo = active
        .bundle
        .repos
        .iter()
        .find(|repo| repo.id == repo_id)
        .with_context(|| format!("{repo_id}: repo is not tracked in this bundle"))?;
    let repo_root = PathBuf::from(&repo.path);
    if !repo_root.exists() {
        bail!(
            "{}: original repo path is missing: {}",
            repo_id,
            repo_root.display()
        );
    }

    let remote = if crate::contribution::configured(repo) {
        if repo.feature_branch.as_deref() == Some(checkout.branch.as_str()) {
            crate::contribution::source(repo).context("missing source remote")?
        } else {
            crate::contribution::destination(repo).context("missing target remote")?
        }
    } else {
        checkout.remote.as_deref().unwrap_or("origin")
    };
    let update = checkout.update.unwrap_or_default();
    let path = active
        .root
        .join(".knit/land-worktrees")
        .join(&active.bundle.id)
        .join(repo_id)
        .join(slugify(&checkout.branch));

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let target_ref = if update == DeployCheckoutUpdate::None {
        if crate::contribution::configured(repo) {
            let feature = repo.feature_branch.as_deref() == Some(checkout.branch.as_str());
            crate::contribution::role_ref(repo, &checkout.branch, feature)?
        } else {
            format!("{remote}/{}", checkout.branch)
        }
    } else {
        if crate::contribution::configured(repo) {
            let feature = repo.feature_branch.as_deref() == Some(checkout.branch.as_str());
            crate::contribution::fetch_ref(&repo_root, repo, &checkout.branch, feature)?;
        } else {
            fetch_deploy_branch(&repo_root, remote, &checkout.branch)?;
        }
        // FETCH_HEAD belongs to the worktree where fetch ran. Resolve it before
        // operating in a managed deployment worktree that already exists.
        rev_parse(&repo_root, "FETCH_HEAD")?
    };

    if path.exists() {
        if !is_git_worktree(&path) {
            bail!(
                "{}: deployment checkout path exists but is not a git worktree: {}",
                repo_id,
                path.display()
            );
        }
        ensure_deploy_checkout_clean(repo_id, &path)?;
        git_output(
            &path,
            [
                OsString::from("checkout"),
                OsString::from("--detach"),
                OsString::from(&target_ref),
            ],
        )?;
    } else {
        git_output(
            &repo_root,
            [
                OsString::from("worktree"),
                OsString::from("add"),
                OsString::from("--detach"),
                path.as_os_str().to_os_string(),
                OsString::from(&target_ref),
            ],
        )?;
    }

    Ok(path)
}

fn fetch_deploy_branch(repo_root: &Path, remote: &str, branch: &str) -> Result<()> {
    git_output(
        repo_root,
        [
            OsString::from("fetch"),
            OsString::from(remote),
            OsString::from(branch),
        ],
    )?;
    Ok(())
}

fn ensure_deploy_checkout_clean(repo_id: &str, path: &Path) -> Result<()> {
    let status = git_output(path, ["status", "--porcelain"])?;
    if !status.trim().is_empty() {
        bail!(
            "{}: deployment checkout has uncommitted changes in {}",
            repo_id,
            path.display()
        );
    }
    Ok(())
}

pub(super) fn ensure_needs_succeeded(run: &LandRun, step: &LandStep) -> Result<()> {
    for need in &step.needs {
        let Some(run_step) = run_step(run, need) else {
            bail!("run is missing dependency step `{need}`");
        };
        if run_step.status != LandStatus::Succeeded {
            bail!(
                "step `{}` is waiting for `{need}`, which is {}",
                step.id,
                run_step.status
            );
        }
    }
    Ok(())
}

fn append_landed_node(active: &mut ActiveBundle, plan: &LandPlan, run: &LandRun) -> Result<()> {
    if active.bundle.nodes.iter().any(|node| {
        node.node_type == "feature.landed" && node.run_id.as_deref() == Some(run.id.as_str())
    }) {
        return Ok(());
    }

    let repo_ids = plan
        .steps
        .iter()
        .filter_map(|step| step.repo_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let publication_urls = repo_ids
        .iter()
        .filter_map(|repo_id| publication_for_repo(&active.bundle, repo_id))
        .map(|publication| publication.url.clone())
        .chain(
            run.steps
                .iter()
                .filter(|step| step.repo_id.is_some())
                .filter_map(|step| step.publication_url.clone()),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let verification =
        match crate::commands::revert::compensation_landed(&active.bundle, &publication_urls) {
            Some(compensation) if plan.terminal => {
                let compensation = compensation.clone();
                Some(crate::commands::revert::verify_landed_revert(
                    &active.root,
                    &active.bundle,
                    &compensation,
                    &publication_urls,
                )?)
            }
            _ => None,
        };
    let mut node = BundleNode::feature_landed(
        node_id("land"),
        now_iso(),
        plan.id.clone(),
        run.id.clone(),
        plan.provider.clone(),
        repo_ids,
        publication_urls,
        Some(crate::model::NodeLanding {
            merge_mode: None,
            branch_only: None,
            terminal: plan.terminal,
            lane: plan.lane.clone(),
            target_branch: plan.target_branch.clone(),
        }),
    );
    node.revert_verification = verification;
    active.bundle.nodes.push(node);
    active.bundle.head_node_id = active.bundle.nodes.last().map(|node| node.id.clone());
    active.bundle.updated_at = now_iso();
    Ok(())
}

pub(super) fn new_run(active: &ActiveBundle, plan: &LandPlan, plan_path: &Path) -> LandRun {
    let now = now_iso();
    LandRun {
        plan_hash: Some(super::v2::canonical_hash(
            &serde_json::to_value(plan).expect("plan JSON"),
        )),
        finalized: false,
        schema_version: SCHEMA_VERSION.to_string(),
        kind: LAND_RUN_KIND.to_string(),
        id: format!("run-{}", safe_timestamp()),
        plan_id: plan.id.clone(),
        bundle_id: active.bundle.id.clone(),
        provider: plan.provider.clone(),
        plan_path: display_path_for_storage(&active.root, plan_path),
        status: LandStatus::Running,
        lane: plan.lane.clone(),
        lane_absent: plan.lane_absent.clone(),
        deployments_skipped: plan.deployments_skipped.clone(),
        changed_repos: plan.changed_repos.clone(),
        bundle_heads: plan.bundle_heads.clone(),
        created_at: now.clone(),
        updated_at: now,
        rolled_back_at: None,
        steps: plan
            .steps
            .iter()
            .map(|step| LandRunStep {
                id: step.id.clone(),
                step_type: step.step_type,
                status: LandStatus::Pending,
                repo_id: step.repo_id.clone(),
                target_branch: step.target_branch.clone(),
                publication_url: step_publication(active, step).map(|publication| publication.url),
                started_at: None,
                finished_at: None,
                detail: None,
                stdout: None,
                stderr: None,
                exit_code: None,
            })
            .collect(),
    }
}

fn step_publication(active: &ActiveBundle, step: &LandStep) -> Option<PublicationEntry> {
    let repo_id = step.repo_id.as_deref()?;
    publication_for_repo(&active.bundle, repo_id).cloned()
}

#[cfg(test)]
mod tests {
    use super::stream_excerpt;

    #[test]
    fn stream_excerpt_prefers_early_diagnostic_in_recent_output() {
        let mut output = String::new();
        for index in 0..20 {
            output.push_str(&format!("#{index} compiling dependency\n"));
        }
        output.push_str("#21 14.95 error: cannot find macro `cfg_select` in this scope\n");
        output.push_str("#21 15.02 error: could not compile `libsqlite3-sys`\n");
        for index in 0..50 {
            output.push_str(&format!("#{index} later build output\n"));
        }
        output.push_str("Error: failed to fetch an image or build from source: error building\n");

        let excerpt = stream_excerpt(&output).expect("excerpt");

        assert!(excerpt.contains("cannot find macro `cfg_select`"));
        assert!(excerpt.contains("later line(s) omitted"));
        assert!(!excerpt.contains("Error: failed to fetch an image"));
    }
}
