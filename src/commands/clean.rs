use crate::checkout::is_in_place;
use crate::commands::bundle::BundleStatus;
use crate::git::git_output;
use crate::model::ChangeGroup;
use crate::output as out;
use crate::store::{
    find_knit_root, load_active_bundle_for_update, read_json, save_active_bundle, write_json,
    ActiveBundle,
};
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

// Command entry point: these arguments are the subcommand's flags.
#[allow(clippy::too_many_arguments)]
pub fn clean_generated(
    plans: bool,
    worktrees: bool,
    archived: bool,
    merge_worktrees: bool,
    land_runs: bool,
    all: bool,
    force: bool,
    leftovers: bool,
) -> Result<()> {
    if all && (plans || worktrees || archived || merge_worktrees || land_runs) {
        bail!("Use either --all or specific clean targets, not both.");
    }
    if leftovers && !(archived && worktrees) {
        bail!("--leftovers only applies to `knit clean --archived --worktrees --leftovers`.");
    }
    let clean_plans = all || plans;
    let clean_worktrees = all || worktrees;
    let clean_merge_worktrees = all || merge_worktrees;
    let clean_land_runs = all || land_runs;
    if !clean_plans && !clean_worktrees && !clean_merge_worktrees && !clean_land_runs {
        bail!(
            "Choose what to clean: --plans, --worktrees, --merge-worktrees, --land-runs, or --all."
        );
    }

    if clean_plans {
        let active = load_active_bundle_for_update()?;
        clean_revert_plans(&active)?;
    }
    if clean_worktrees {
        if archived {
            clean_archived_bundle_worktrees(force, leftovers)?;
        } else {
            let mut active = load_active_bundle_for_update()?;
            clean_worktrees_for_bundle(&mut active, force)?;
            active.bundle.updated_at = now_iso();
            save_active_bundle(&active)?;
        }
    }
    if clean_merge_worktrees {
        clean_merge_worktrees_for_completed_runs(force)?;
    }
    if clean_land_runs {
        let cwd = std::env::current_dir().context("failed to read current directory")?;
        let root = find_knit_root(&cwd).context("No Knit workspace found.")?;
        crate::commands::land::v2::checkouts::clean(&root, force)?;
    }

    Ok(())
}

fn clean_revert_plans(active: &ActiveBundle) -> Result<()> {
    let path = active.root.join(".knit/revert-plans");
    if !path.exists() {
        crate::human!("{}", out::muted("No revert plans to clean."));
        return Ok(());
    }

    fs::remove_dir_all(&path).with_context(|| format!("failed to remove {}", path.display()))?;
    crate::human!("{} {}", out::movement("removed"), out::path(path.display()));
    Ok(())
}

pub(crate) fn clean_worktrees_for_bundle(active: &mut ActiveBundle, force: bool) -> Result<usize> {
    clean_bundle_worktrees(active, force, true)
}

/// `strays` decides whether directories that are not git checkouts are
/// handled here; `knit clean --archived` leaves them to its leftover sweep.
fn clean_bundle_worktrees(active: &mut ActiveBundle, force: bool, strays: bool) -> Result<usize> {
    if active.bundle.repos.is_empty() {
        crate::human!("{}", out::muted("No repos are tracked in this bundle."));
        // Still sweep the container: a checkout for a repo that was since
        // removed from the bundle is exactly the leftover this catches.
        let removed =
            clean_bundle_container_leftovers(&active.root, &active.bundle.id, force, strays)?;
        remove_bundle_worktree_container(&active.root, &active.bundle.id);
        return Ok(removed);
    }

    // A bundle whose worktrees are being discarded cannot resume its runtime.
    // Purge while the checkouts and recorded state still identify zero-config
    // stacks, but keep cleanup best-effort: Docker may be unavailable during
    // archive/land and must not block a terminal bundle transition.
    if let Err(error) = crate::commands::runtime::purge_active_runtime(active) {
        crate::human!(
            "{} bundle runtime resources were not removed: {error:#}. Retry with `knit --bundle {} run down --purge`.",
            out::warn("Warn:"),
            active.bundle.id
        );
    }

    let mut removed = 0usize;
    let mut failures = Vec::new();
    for repo in &mut active.bundle.repos {
        if is_in_place(repo) {
            crate::human!(
                "{}: {}",
                out::repo(&repo.id),
                out::muted("in-place checkout preserved")
            );
            continue;
        }

        let Some(path) = cleanable_worktree_path(&active.root, &active.bundle.id, repo) else {
            crate::human!(
                "{}: {}",
                out::repo(&repo.id),
                out::muted("no generated worktree recorded")
            );
            continue;
        };

        if !path.exists() {
            crate::human!(
                "{}: {} {}",
                out::repo(&repo.id),
                out::muted("worktree already missing"),
                out::path(path.display())
            );
            repo.worktree_path = None;
            // The checkout was deleted by hand, so git still lists it as a
            // worktree until pruned; a stale entry keeps the branch "checked
            // out" and blocks later `git worktree add`/branch deletion.
            let repo_root = PathBuf::from(&repo.path);
            if repo_root.exists() {
                prune_git_worktrees(&repo_root);
            }
            continue;
        }

        let repo_root = PathBuf::from(&repo.path);
        if !is_checkout(&path) {
            // Its checkout is gone; what is left is swept with the container.
            repo.worktree_path = None;
            if repo_root.exists() {
                prune_git_worktrees(&repo_root);
            }
            continue;
        }
        if !repo_root.exists() {
            failures.push(format!(
                "{}: original repo path is missing, cannot run git worktree remove",
                repo.id
            ));
            continue;
        }

        match remove_git_worktree(&repo_root, &path, force) {
            Ok(()) => {
                crate::human!(
                    "{}: {} {}",
                    out::repo(&repo.id),
                    out::movement("removed"),
                    out::path(path.display())
                );
                repo.worktree_path = None;
                removed += 1;
            }
            Err(error) => failures.push(format!("{}: {error:#}", repo.id)),
        }
    }

    if !failures.is_empty() {
        bail!("failed to clean worktrees:\n{}", failures.join("\n"));
    }

    removed += clean_bundle_container_leftovers(&active.root, &active.bundle.id, force, strays)?;
    remove_bundle_worktree_container(&active.root, &active.bundle.id);
    remove_runtime_run_dir(&active.root, &active.bundle.id);
    Ok(removed)
}

/// Sweep what the per-repo pass cannot see inside `.knit/worktrees/<bundle>/`:
/// checkouts for repos the bundle no longer tracks, and stray files an agent
/// or a bundle created without a recorded worktree left behind. Without
/// these the container directory survives archive/prune forever, and the
/// finished bundle keeps showing up as on-disk residue. Leftover git
/// worktrees are removed like any generated checkout (dirty ones need
/// `force`); stray files are only discarded with `force`, since nothing
/// else records them.
fn clean_bundle_container_leftovers(
    root: &Path,
    bundle_id: &str,
    force: bool,
    strays: bool,
) -> Result<usize> {
    let dir = root.join(".knit/worktrees").join(bundle_id);
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut removed = 0usize;
    let mut failures = Vec::new();
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .with_context(|| format!("failed to read {}", dir.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    entries.sort();
    for path in entries {
        if is_checkout(&path) {
            match remove_git_worktree_from_self(&path, force) {
                Ok(()) => {
                    crate::human!(
                        "{} {}",
                        out::movement("removed leftover worktree"),
                        out::path(path.display())
                    );
                    removed += 1;
                }
                Err(error) => failures.push(format!(
                    "{}: failed to remove leftover worktree (pass --force to discard uncommitted work): {error:#}",
                    path.display()
                )),
            }
            continue;
        }
        if !strays {
            continue;
        }
        if !force {
            crate::human!(
                "{} {} {}",
                out::warn("stray files preserved:"),
                out::path(path.display()),
                out::muted("(pass --force to discard)")
            );
            continue;
        }
        fs::remove_dir_all(&path)
            .with_context(|| format!("failed to remove {}", path.display()))?;
        crate::human!(
            "{} {}",
            out::movement("removed stray files"),
            out::path(path.display())
        );
        removed += 1;
    }
    if !failures.is_empty() {
        bail!("failed to clean worktrees:\n{}", failures.join("\n"));
    }
    Ok(removed)
}

/// A `.git` entry distinguishes a real checkout from stray files that merely
/// sit inside a workspace that is itself a git repo.
fn is_checkout(path: &Path) -> bool {
    path.join(".git").exists() && crate::git::is_git_worktree(path)
}

/// Clean one finished bundle's generated worktrees by artifact path,
/// persisting the cleared `worktreePath`s. Shared by the `clean --archived`
/// sweep and `bundle prune --apply --worktrees`.
pub(crate) fn clean_finished_bundle_worktrees(
    root: &Path,
    bundle_id: &str,
    force: bool,
) -> Result<usize> {
    let path = crate::store::bundle_path(root, bundle_id);
    let bundle: ChangeGroup = read_json(&path)?;
    let mut active = ActiveBundle::unlocked(root.to_path_buf(), path.clone(), bundle);
    let removed = clean_worktrees_for_bundle(&mut active, force)?;
    active.bundle.updated_at = now_iso();
    write_json(&path, &active.bundle)?;
    Ok(removed)
}

/// Remove the bundle's `.knit/runtime-runs/<bundle>/` artifacts (generated
/// compose files and run state). They describe stacks built from the
/// worktrees being torn down, and the generated files carry resolved app
/// configuration; `knit run down` still works without them by resolving
/// containers via compose project labels.
fn remove_runtime_run_dir(root: &Path, bundle_id: &str) {
    let run_dir = root.join(".knit/runtime-runs").join(bundle_id);
    if !run_dir.exists() {
        return;
    }
    match std::fs::remove_dir_all(&run_dir) {
        Ok(()) => crate::human!(
            "{} {}",
            out::movement("removed"),
            out::path(run_dir.display())
        ),
        Err(error) => crate::human!(
            "{} could not remove {}: {error:#}",
            out::warn("Warn:"),
            run_dir.display()
        ),
    }
}

/// Tear down a single repo's generated worktree, clearing its recorded
/// `worktreePath`. `git worktree remove` refuses to remove a dirty checkout
/// unless `force` is set, which is the guard against discarding uncommitted work.
pub(crate) fn remove_repo_worktree(
    root: &Path,
    bundle_id: &str,
    repo: &mut crate::model::RepoEntry,
    force: bool,
) -> Result<()> {
    if is_in_place(repo) {
        crate::human!(
            "{}: {}",
            out::repo(&repo.id),
            out::muted("in-place checkout preserved")
        );
        return Ok(());
    }
    let Some(path) = cleanable_worktree_path(root, bundle_id, repo) else {
        return Ok(());
    };
    if !path.exists() {
        repo.worktree_path = None;
        return Ok(());
    }
    let repo_root = PathBuf::from(&repo.path);
    if !repo_root.exists() {
        bail!(
            "{}: original repo path is missing, cannot run git worktree remove",
            repo.id
        );
    }
    remove_git_worktree(&repo_root, &path, force).with_context(|| {
        format!(
            "{}: failed to remove worktree (pass --force to discard uncommitted work)",
            repo.id
        )
    })?;
    crate::human!(
        "{}: {} {}",
        out::repo(&repo.id),
        out::movement("removed"),
        out::path(path.display())
    );
    repo.worktree_path = None;
    remove_bundle_worktree_container(root, bundle_id);
    Ok(())
}

fn cleanable_worktree_path(
    root: &Path,
    bundle_id: &str,
    repo: &crate::model::RepoEntry,
) -> Option<PathBuf> {
    let clean_root = root.join(".knit/worktrees").join(bundle_id);
    if let Some(recorded) = repo.worktree_path.as_deref() {
        let path = resolve_path(root, recorded);
        return path.starts_with(&clean_root).then_some(path);
    }
    // The recorded worktree path can be lost while the checkout survives — for
    // example when a bundle is synced back from a remote and localized, which
    // clears the local-only `worktreePath`. Fall back to the conventional
    // location so cleanup still removes the generated worktree (and frees its
    // branch) instead of leaving it to block later branch deletion.
    let conventional = clean_root.join(&repo.id);
    crate::git::is_git_worktree(&conventional).then_some(conventional)
}

fn resolve_path(root: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

fn remove_git_worktree(repo_root: &Path, worktree: &Path, force: bool) -> Result<()> {
    let mut args = vec![OsString::from("worktree"), OsString::from("remove")];
    if force {
        args.push(OsString::from("--force"));
    }
    args.push(worktree.as_os_str().to_os_string());
    crate::auth_git::uninstall(worktree);
    if let Err(error) = git_output(repo_root, args) {
        finish_interrupted_removal(repo_root, worktree).map_err(|finish| match finish {
            Some(finish) => finish,
            None => error,
        })?;
    }
    prune_git_worktrees(repo_root);
    Ok(())
}

/// `git worktree remove` first checks the checkout is clean, then deletes its
/// files, then drops git's record of it — even when deleting the files
/// failed. A process still writing into the checkout (a dev server, a file
/// watcher, a language server) recreates files mid-delete, so git stops with
/// "Directory not empty" after it has already removed the `.git` link and
/// its own record, leaving a partial tree behind. Every later `git worktree
/// remove` of that path then fails with "not a working tree", so without
/// this the directory is never removed.
///
/// When git no longer knows the path as a worktree and it holds no
/// repository of its own, git already decided to delete it: finish the job,
/// retrying while the writer settles. `Err(None)` means this was not an
/// interrupted removal and git's own error stands.
fn finish_interrupted_removal(
    repo_root: &Path,
    worktree: &Path,
) -> std::result::Result<(), Option<anyhow::Error>> {
    if !worktree.exists() {
        return Ok(());
    }
    if worktree.join(".git").is_dir() || is_registered_worktree(repo_root, worktree) != Some(false)
    {
        return Err(None);
    }
    let mut last = None;
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(200 * attempt));
        }
        match fs::remove_dir_all(worktree) {
            Ok(()) => return Ok(()),
            Err(_) if !worktree.exists() => return Ok(()),
            Err(error) => last = Some(error),
        }
    }
    Err(Some(anyhow::anyhow!(
        "git removed the worktree but could not delete {}: a process is still writing into it (for example a dev server or file watcher). Stop it, then run `knit clean --archived --worktrees --leftovers` (`knit clean --worktrees --force` while the bundle is open). Last error: {}",
        worktree.display(),
        last.map(|error| error.to_string()).unwrap_or_default()
    )))
}

/// Whether `repo_root` lists `worktree` among its worktrees; `None` when git
/// cannot say.
fn is_registered_worktree(repo_root: &Path, worktree: &Path) -> Option<bool> {
    let listing = git_output(repo_root, ["worktree", "list", "--porcelain"]).ok()?;
    let wanted = dunce::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
    Some(
        listing
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|listed| {
                let listed = PathBuf::from(listed);
                dunce::canonicalize(&listed).unwrap_or(listed) == wanted
            }),
    )
}

/// Remove a linked worktree whose source repo is only known through the
/// worktree itself (orphan dirs, leftovers for repos a bundle no longer
/// tracks). The source repo is resolved first so the removal can run from
/// there instead of inside the target directory — a process cwd inside the
/// checkout blocks its deletion on Windows — and so its worktree list can be
/// pruned once the directory is gone.
pub(crate) fn remove_git_worktree_from_self(worktree: &Path, force: bool) -> Result<()> {
    let common_dir = git_output(
        worktree,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map(|dir| PathBuf::from(dir.trim()))
    .context("failed to resolve the git common dir from the worktree")?;
    remove_git_worktree(&common_dir, worktree, force)
}

/// Drop git's bookkeeping for worktrees whose directories are gone. Best
/// effort: a failed prune leaves a cosmetic stale entry, never lost work.
pub(crate) fn prune_git_worktrees(repo_root: &Path) {
    let _ = git_output(repo_root, ["worktree", "prune"]);
}

fn remove_empty_dirs(path: PathBuf) {
    if !path.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(&path) else {
        return;
    };
    for entry in entries.flatten() {
        remove_empty_dirs(entry.path());
    }
    let _ = fs::remove_dir(path);
}

fn remove_bundle_worktree_container(root: &Path, bundle_id: &str) {
    let dir = root.join(".knit/worktrees").join(bundle_id);
    if !dir.is_dir() {
        return;
    }
    let has_checkout = fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .any(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
        })
        .unwrap_or(false);
    if has_checkout {
        return;
    }
    let _ = fs::remove_file(dir.join("AGENTS.md"));
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "PR.md" || (name.starts_with("PR-") && name.ends_with(".md")) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    remove_empty_dirs(dir);
}

fn clean_archived_bundle_worktrees(force: bool, leftovers: bool) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let root = find_knit_root(&cwd).context("No Knit workspace found.")?;
    let dir = root.join(".knit/bundles");
    let mut cleaned = 0usize;
    let mut failures = Vec::new();
    let mut open = BTreeSet::new();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries.collect::<Vec<_>>(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", dir.display()))
        }
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let bundle: ChangeGroup = match read_json(&path) {
            Ok(bundle) => bundle,
            Err(error) => {
                eprintln!("skipped {}: {error:#}", path.display());
                continue;
            }
        };
        let state = crate::commands::bundle::bundle_state(&bundle);
        // `Landed` is derived from the ledger and never written to the
        // artifact, so a landed bundle whose worktrees were kept (for example
        // `knit land apply --keep-worktrees`) is finished work too — skipping
        // it here would leave its checkouts behind forever.
        if !matches!(
            state,
            BundleStatus::Closed | BundleStatus::Archived | BundleStatus::Landed
        ) {
            open.insert(bundle.id.clone());
            continue;
        }
        let id = bundle.id.clone();
        let mut active = ActiveBundle::unlocked(root.clone(), path.clone(), bundle);
        // One bundle's dirty checkout must not stop the others being cleaned.
        let result = clean_bundle_worktrees(&mut active, force, false);
        active.bundle.updated_at = now_iso();
        write_json(&path, &active.bundle)?;
        if let Err(error) = result {
            failures.push(format!("{id}: {error:#}"));
        }
        cleaned += 1;
    }
    let swept = sweep_leftover_directories(&root, &open, leftovers)?;
    if !failures.is_empty() {
        bail!("{}", failures.join("\n"));
    }
    if cleaned == 0 && swept == 0 {
        crate::human!("{}", out::muted("No archived bundle worktrees to clean."));
    }
    Ok(())
}

/// Directories under `.knit/worktrees/<bundle>/` of bundles that are no longer
/// open (finished, or whose artifact was deleted) that are not git checkouts.
/// Git cannot say whether their files are still needed, so only empty ones
/// are removed unless `remove` is set. Real checkouts are never touched.
/// Returns how many directories were looked at.
fn sweep_leftover_directories(root: &Path, open: &BTreeSet<String>, remove: bool) -> Result<usize> {
    let worktrees = root.join(".knit/worktrees");
    let mut containers: Vec<PathBuf> = match fs::read_dir(&worktrees) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect(),
        Err(_) => return Ok(0),
    };
    containers.sort();
    let mut seen = 0usize;
    let mut kept = 0usize;
    for container in containers {
        let Some(bundle_id) = container.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if open.contains(bundle_id) {
            continue;
        }
        let mut dirs: Vec<PathBuf> = fs::read_dir(&container)
            .with_context(|| format!("failed to read {}", container.display()))?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir() && !is_checkout(path))
            .collect();
        dirs.sort();
        for path in dirs {
            seen += 1;
            let (files, bytes) = measure(&path);
            if files == 0 {
                fs::remove_dir_all(&path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
                crate::human!(
                    "{} {}",
                    out::movement("removed empty leftover directory"),
                    out::path(path.display())
                );
            } else if remove {
                fs::remove_dir_all(&path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
                crate::human!(
                    "{} {} {}",
                    out::movement("removed leftover directory"),
                    out::path(path.display()),
                    out::muted(contents(files, bytes))
                );
            } else {
                kept += 1;
                crate::human!(
                    "{} {} {}",
                    out::warn("leftover directory kept, not a git checkout:"),
                    out::path(path.display()),
                    out::muted(contents(files, bytes))
                );
            }
        }
        remove_bundle_worktree_container(root, bundle_id);
    }
    if kept > 0 {
        crate::human!(
            "Nothing records what is in {}. When none of it is needed, remove {} with `knit clean --archived --worktrees --leftovers`.",
            if kept == 1 { "this directory" } else { "these directories" },
            if kept == 1 { "it" } else { "them" }
        );
    }
    Ok(seen)
}

/// Files under `path` and their total size, without following symlinks.
fn measure(path: &Path) -> (u64, u64) {
    let mut files = 0;
    let mut bytes = 0;
    let Ok(entries) = fs::read_dir(path) else {
        return (files, bytes);
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            let (inner_files, inner_bytes) = measure(&entry.path());
            files += inner_files;
            bytes += inner_bytes;
        } else {
            files += 1;
            bytes += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        }
    }
    (files, bytes)
}

fn contents(files: u64, bytes: u64) -> String {
    let size = match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    };
    format!(
        "({files} file{}, {size})",
        if files == 1 { "" } else { "s" }
    )
}

fn clean_merge_worktrees_for_completed_runs(force: bool) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let root = find_knit_root(&cwd).context("No Knit workspace found.")?;
    let runs_dir = root.join(".knit/merge-runs");
    if !runs_dir.exists() {
        crate::human!("{}", out::muted("No merge runs to clean."));
        return Ok(());
    }
    let mut removed = 0usize;
    for entry in
        fs::read_dir(&runs_dir).with_context(|| format!("failed to read {}", runs_dir.display()))?
    {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let value: serde_json::Value = read_json(&path)?;
        let status = value["status"].as_str().unwrap_or("");
        if !matches!(status, "succeeded" | "aborted") {
            continue;
        }
        let Some(steps) = value["steps"].as_array() else {
            continue;
        };
        for step in steps {
            if step["targetKind"].as_str() != Some("branch") {
                continue;
            }
            let Some(checkout_path) = step["checkoutPath"].as_str() else {
                continue;
            };
            let Some(repo_path) = step["repoPath"].as_str() else {
                continue;
            };
            let checkout = resolve_path(&root, checkout_path);
            if !checkout.exists() {
                continue;
            }
            let status = git_output(&checkout, ["status", "--porcelain"])?;
            if !status.trim().is_empty() && !force {
                crate::human!(
                    "{} {}",
                    out::warn("dirty merge worktree preserved:"),
                    out::path(checkout.display())
                );
                continue;
            }
            remove_git_worktree(std::path::Path::new(repo_path), &checkout, force)?;
            crate::human!(
                "{} {}",
                out::movement("removed"),
                out::path(checkout.display())
            );
            removed += 1;
        }
    }
    remove_empty_dirs(root.join(".knit/merge-worktrees"));
    if removed == 0 {
        crate::human!("{}", out::muted("No clean merge worktrees to remove."));
    }
    Ok(())
}
