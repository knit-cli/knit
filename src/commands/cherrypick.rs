use crate::checkout::{checkout_dir, ensure_mutable_checkouts};
use crate::commands::revert::mainline_args;
use crate::git::{git_output, git_output_optional, rev_parse};
use crate::ids::short_sha;
use crate::model::{BundleNode, ChangeGroup, CommitRef, RepoEntry};
use crate::output as out;
use crate::repo_selectors::resolve_repo_indexes;
use crate::store::{bundle_path, read_json, save_active_bundle, ActiveBundle};
use crate::tracking::{sync_note, sync_observed_changes_for_repo_ids};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;

pub fn cherrypick_from_bundle(
    source_bundle_id: &str,
    targets: &[String],
    repo_selectors: &[String],
    dry_run: bool,
) -> Result<()> {
    if targets.is_empty() {
        bail!("Pass at least one source bundle selector to cherry-pick.");
    }

    let mut active = crate::store::load_active_bundle_for_update()?;
    ensure_mutable_checkouts(&active)?;
    let source = load_source_bundle(&active.root, source_bundle_id)?;
    let selected = selected_source_commits(&source, targets, repo_selectors, Some(&active))?;
    if selected.is_empty() {
        bail!("No source commits matched the requested selectors.");
    }

    print_plan(&selected, dry_run);
    if dry_run {
        return Ok(());
    }

    let repo_ids = apply_cherrypicks(&active, &selected, source_bundle_id)?;
    let changes = sync_observed_changes_for_repo_ids(&mut active, Some(&repo_ids))?;
    if changes.is_empty() {
        println!("{}", out::ok("No new commits were recorded."));
    } else {
        for change in &changes {
            println!(
                "{}: {}",
                out::repo(&change.repo_id),
                out::warn(sync_note(change))
            );
        }
        save_active_bundle(&active)?;
    }

    Ok(())
}

fn load_source_bundle(root: &Path, source_bundle_id: &str) -> Result<ChangeGroup> {
    let path = bundle_path(root, source_bundle_id);
    read_json(&path).with_context(|| format!("failed to load source bundle {}", path.display()))
}

#[derive(Debug, Clone)]
struct SourceCommit {
    repo_id: String,
    sha: String,
    selector: String,
}

fn selected_source_commits(
    source: &ChangeGroup,
    targets: &[String],
    repo_selectors: &[String],
    destination: Option<&ActiveBundle>,
) -> Result<Vec<SourceCommit>> {
    let allowed_repos = if repo_selectors.is_empty() {
        None
    } else if let Some(active) = destination {
        Some(
            resolve_repo_indexes(active, repo_selectors, false)?
                .into_iter()
                .map(|index| active.bundle.repos[index].id.clone())
                .collect::<BTreeSet<_>>(),
        )
    } else {
        Some(resolve_source_repo_ids(source, repo_selectors)?)
    };

    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for target in targets {
        let refs = resolve_source_target(source, target)?;
        for commit in refs {
            if allowed_repos
                .as_ref()
                .is_some_and(|repo_ids| !repo_ids.contains(&commit.repo_id))
            {
                continue;
            }
            let key = (commit.repo_id.clone(), commit.sha.clone());
            if seen.insert(key) {
                selected.push(SourceCommit {
                    repo_id: commit.repo_id,
                    sha: commit.sha,
                    selector: target.clone(),
                });
            }
        }
    }
    Ok(selected)
}

fn resolve_source_repo_ids(source: &ChangeGroup, selectors: &[String]) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for selector in selectors {
        let matches = source
            .repos
            .iter()
            .filter(|repo| source_repo_matches(repo, selector))
            .map(|repo| repo.id.clone())
            .collect::<Vec<_>>();
        if matches.is_empty() {
            bail!("No source repo matched `{selector}`.");
        }
        ids.extend(matches);
    }
    Ok(ids)
}

fn source_repo_matches(repo: &RepoEntry, selector: &str) -> bool {
    selector == repo.id
        || selector == repo.path
        || repo
            .worktree_path
            .as_ref()
            .is_some_and(|worktree_path| selector == worktree_path)
}

fn resolve_source_target(source: &ChangeGroup, target: &str) -> Result<Vec<CommitRef>> {
    let loggable = source
        .nodes
        .iter()
        .filter(|node| crate::selectors::is_loggable_node(node))
        .collect::<Vec<_>>();
    if loggable.is_empty() {
        bail!("Source bundle has no loggable entries.");
    }

    if target == "HEAD" || target.starts_with("HEAD~") {
        let offset = if target == "HEAD" {
            0
        } else {
            target
                .strip_prefix("HEAD~")
                .and_then(|raw| raw.parse::<usize>().ok())
                .with_context(|| format!("Invalid log selector `{target}`."))?
        };
        let Some(index) = loggable.len().checked_sub(1 + offset) else {
            bail!("Log selector `{target}` is before the start of the source bundle log.");
        };
        return commits_for_node(source, loggable[index]);
    }

    let named = loggable
        .iter()
        .filter(|node| node_is_named_match(node, target))
        .copied()
        .collect::<Vec<_>>();
    match named.as_slice() {
        [node] => return commits_for_node(source, node),
        [] => {}
        _ => bail!("`{target}` is ambiguous; use a longer bundle node id."),
    }

    // The same git commit can legitimately appear in more than one ledger
    // node (for example an old artifact may contain both its original commit
    // group and a later git.observed repair). Resolve by distinct git commit,
    // not by the number of nodes that mention it. A longer SHA only helps when
    // the prefix actually matches different SHAs.
    let mut matching = Vec::new();
    let mut seen_refs = HashSet::new();
    let mut matching_shas = BTreeSet::new();
    for node in loggable {
        let Ok(commits) = commits_for_node(source, node) else {
            continue;
        };
        for commit in commits {
            if commit.sha == target || commit.sha.starts_with(target) {
                matching_shas.insert(commit.sha.clone());
                if seen_refs.insert((commit.repo_id.clone(), commit.sha.clone())) {
                    matching.push(commit);
                }
            }
        }
    }

    match matching_shas.len() {
        0 => bail!("No source bundle log entry or recorded git commit matched `{target}`."),
        1 => Ok(matching),
        _ => bail!("`{target}` is ambiguous; use a longer git SHA."),
    }
}

fn node_is_named_match(node: &BundleNode, target: &str) -> bool {
    node.id == target
        || node.id.starts_with(target)
        || node
            .commit_group_id
            .as_deref()
            .is_some_and(|id| id == target || id.starts_with(target))
}

fn commits_for_node(source: &ChangeGroup, node: &BundleNode) -> Result<Vec<CommitRef>> {
    if !node.commits.is_empty() {
        return Ok(node.commits.clone());
    }
    if let Some(group_id) = &node.commit_group_id {
        if let Some(group) = source
            .commit_groups
            .iter()
            .find(|group| &group.id == group_id)
        {
            return Ok(group.commits.clone());
        }
    }

    let commits = node
        .repo_changes
        .iter()
        .flat_map(|change| {
            change.commits.iter().map(|sha| CommitRef {
                repo_id: change.repo_id.clone(),
                sha: sha.clone(),
            })
        })
        .collect::<Vec<_>>();
    if commits.is_empty() {
        bail!(
            "Source selector `{}` does not contain cherry-pickable commits.",
            node.id
        );
    }
    Ok(commits)
}

fn print_plan(selected: &[SourceCommit], dry_run: bool) {
    if dry_run {
        println!("{}", out::heading("Cherry-pick plan"));
    }
    for commit in selected {
        println!(
            "{}: {} {} ({})",
            out::repo(&commit.repo_id),
            if dry_run {
                out::movement("would pick")
            } else {
                out::movement("picking")
            },
            out::sha(short_sha(&commit.sha)),
            commit.selector
        );
    }
}

/// Pick every selected commit, repository by repository. On a conflict it
/// stops and says which repositories were not attempted and which command
/// picks the commits that are left.
fn apply_cherrypicks(
    active: &ActiveBundle,
    selected: &[SourceCommit],
    source_bundle_id: &str,
) -> Result<Vec<String>> {
    let repo_by_id = active
        .bundle
        .repos
        .iter()
        .map(|repo| (repo.id.clone(), repo))
        .collect::<HashMap<_, _>>();
    let grouped = group_by_repo(selected);
    let mut changed_repo_ids = Vec::new();

    for (position, (repo_id, commits)) in grouped.iter().enumerate() {
        let repo_id = repo_id.clone();
        let repo = repo_by_id.get(&repo_id).with_context(|| {
            format!(
                "{} is not tracked in the destination bundle. Add it first with `knit bundle include`.",
                out::repo(&repo_id)
            )
        })?;
        let Some(cwd) = checkout_dir(active, repo) else {
            bail!("{}: no destination checkout is recorded.", repo_id);
        };
        ensure_clean_checkout(&repo_id, &cwd)?;

        let mut repo_changed = false;
        for (index, commit) in commits.iter().enumerate() {
            ensure_commit_exists(&repo_id, &cwd, &commit.sha)?;
            let outcome = cherry_pick_one(&repo_id, &cwd, &commit.sha).map_err(|error| {
                let untouched: Vec<&str> = grouped[position + 1..]
                    .iter()
                    .map(|(id, _)| id.as_str())
                    .collect();
                let left: Vec<&str> = commits[index + 1..]
                    .iter()
                    .chain(grouped[position + 1..].iter().flat_map(|(_, c)| c))
                    .map(|commit| commit.sha.as_str())
                    .collect();
                let mut message = format!("{error:#}");
                if !untouched.is_empty() {
                    message.push_str(&format!(
                        "\nNot attempted yet: {}.",
                        untouched.join(", ")
                    ));
                }
                message.push_str(&format!(
                    "\nResolve the conflict in {} and run `git cherry-pick --continue` (or `git cherry-pick --abort`), then ",
                    cwd.display()
                ));
                if left.is_empty() {
                    message.push_str("run `knit sync` to record the result.");
                } else {
                    message.push_str(&format!(
                        "run `knit cherrypick --from {source_bundle_id} {}` to pick the {} commit(s) that are left.",
                        left.join(" "),
                        left.len()
                    ));
                }
                anyhow::anyhow!(message)
            })?;
            match outcome {
                PickOutcome::Picked => repo_changed = true,
                PickOutcome::SkippedEmpty => println!(
                    "{}: {} {}",
                    out::repo(&repo_id),
                    out::muted("already applied"),
                    out::sha(short_sha(&commit.sha))
                ),
            }
        }
        if repo_changed {
            changed_repo_ids.push(repo_id);
        }
    }

    Ok(changed_repo_ids)
}

fn group_by_repo(selected: &[SourceCommit]) -> Vec<(String, Vec<SourceCommit>)> {
    let mut order = Vec::new();
    let mut grouped: HashMap<String, Vec<SourceCommit>> = HashMap::new();
    for commit in selected {
        if !grouped.contains_key(&commit.repo_id) {
            order.push(commit.repo_id.clone());
        }
        grouped
            .entry(commit.repo_id.clone())
            .or_default()
            .push(commit.clone());
    }
    order
        .into_iter()
        .filter_map(|repo_id| grouped.remove(&repo_id).map(|commits| (repo_id, commits)))
        .collect()
}

fn ensure_clean_checkout(repo_id: &str, cwd: &Path) -> Result<()> {
    let status = git_output(cwd, ["--no-optional-locks", "status", "--porcelain"])?;
    if !status.trim().is_empty() {
        bail!(
            "{}: destination checkout has uncommitted changes in {}.",
            repo_id,
            cwd.display()
        );
    }
    Ok(())
}

fn ensure_commit_exists(repo_id: &str, cwd: &Path, sha: &str) -> Result<()> {
    rev_parse(cwd, &format!("{sha}^{{commit}}"))
        .with_context(|| format!("{}: commit {} is not available locally", repo_id, sha))?;
    Ok(())
}

enum PickOutcome {
    Picked,
    SkippedEmpty,
}

fn cherry_pick_one(repo_id: &str, cwd: &Path, sha: &str) -> Result<PickOutcome> {
    let mut args = vec![OsString::from("cherry-pick")];
    args.extend(mainline_args(cwd, sha)?.iter().map(OsString::from));
    args.push(OsString::from(sha));
    match git_output(cwd, args) {
        Ok(_) => Ok(PickOutcome::Picked),
        Err(_) if is_empty_cherry_pick(cwd)? => {
            git_output(cwd, ["cherry-pick", "--skip"])?;
            Ok(PickOutcome::SkippedEmpty)
        }
        Err(error) => bail!(
            "{}: cherry-pick {} failed in {}.\n{}",
            repo_id,
            short_sha(sha),
            cwd.display(),
            error
        ),
    }
}

fn is_empty_cherry_pick(cwd: &Path) -> Result<bool> {
    if git_output_optional(cwd, ["rev-parse", "--verify", "CHERRY_PICK_HEAD"])?.is_none() {
        return Ok(false);
    }
    Ok(
        git_output(cwd, ["--no-optional-locks", "status", "--porcelain"])?
            .trim()
            .is_empty(),
    )
}
