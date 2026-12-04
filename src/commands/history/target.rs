//! Resolve what `knit related` was asked about: which project repo a path
//! belongs to (explicit `--repo`, `repo/path` prefix, or cwd inference) and
//! the repo-relative git pathspecs to query.

use crate::ids::slugify;
use crate::model::{KnitProject, ProjectRepoEntry};
use anyhow::{bail, Context, Result};
use std::path::{Component, Path, PathBuf};

pub(super) struct RelatedTarget {
    pub(super) repo_id: String,
    pub(super) checkout: PathBuf,
    pub(super) paths: Vec<String>,
    /// For `--repo <repo> <repo>/<path>` where only `<path>` exists in the
    /// repository: the command that queries it, offered when nothing matched.
    pub(super) prefix_hints: Vec<String>,
}

/// Three input forms, one rule each:
///
/// - `--repo <repo> <path>`: the path is inside that repository, from its
///   root, exactly as given. A leading folder named like the repository is a
///   folder. Only a path starting with `./` or `../` is read from the current
///   directory, when that directory is inside the repository's checkout.
/// - `<repo>/<path>` from outside every checkout: repository `<repo>`,
///   `<path>` from its root.
/// - `<path>` from inside a checkout: relative to the current directory. When
///   it also starts with a project repo id, both readings are possible; the
///   one that names a path (on disk or in that checkout's Git history) wins,
///   and when both do, the query stops and says how to pick one rather than
///   guess. When neither does, the repository reading is kept.
pub(super) fn resolve_related_target(
    root: &Path,
    project: &KnitProject,
    explicit_repo: Option<&str>,
    paths: &[PathBuf],
    cwd: &Path,
) -> Result<RelatedTarget> {
    if let Some(repo_id) = explicit_repo {
        let repo = find_project_repo(project, repo_id)
            .with_context(|| format!("No project repo found for `{repo_id}`."))?;
        let checkout = checkout_for_related_repo(root, repo, cwd);
        let mut specs = Vec::new();
        let mut prefix_hints = Vec::new();
        for path in paths {
            let spec = repo_relative_path(root, repo, &checkout, cwd, path, starts_at_cwd(path))?;
            if let Some(rest) = repo_prefix_path(repo, path) {
                let rest = path_to_git_pathspec(&rest);
                if !checkout.join(&spec).exists() && checkout.join(&rest).exists() {
                    prefix_hints.push(format!("knit related --repo {} {rest}", repo.id));
                }
            }
            specs.push(spec);
        }
        return Ok(RelatedTarget {
            repo_id: repo.id.clone(),
            checkout,
            paths: specs,
            prefix_hints,
        });
    }

    let cwd_repo = repo_from_cwd(root, project, cwd);
    let mut repo: Option<&ProjectRepoEntry> = None;
    let mut resolved = Vec::new();
    for path in paths {
        let found = resolve_unqualified_path(root, project, cwd_repo, cwd, path)?;
        if let Some((path_repo, _)) = &found {
            if repo.is_some_and(|repo| repo.id != path_repo.id) {
                bail!("Related history queries can inspect one repo at a time. Pass paths for one repo or use --repo.");
            }
            repo = Some(path_repo);
        }
        resolved.push(found.map(|(_, spec)| spec));
    }
    let Some(repo) = repo else {
        bail!("Could not infer the repo to query. Pass --repo <repo-id> or prefix the path with a project repo id.");
    };
    let checkout = checkout_for_related_repo(root, repo, cwd);
    let specs = paths
        .iter()
        .zip(resolved)
        .map(|(path, spec)| match spec {
            Some(spec) => Ok(spec),
            // Outside every checkout, a path without a repo id prefix belongs
            // to the repository the other paths named, from its root.
            None => repo_relative_path(root, repo, &checkout, cwd, path, true),
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(RelatedTarget {
        repo_id: repo.id.clone(),
        checkout,
        paths: specs,
        prefix_hints: Vec::new(),
    })
}

/// One path given without `--repo`: its repository and pathspec, or `None`
/// when neither a repo id prefix nor the current directory says which
/// repository it belongs to.
fn resolve_unqualified_path<'a>(
    root: &Path,
    project: &'a KnitProject,
    cwd_repo: Option<&'a ProjectRepoEntry>,
    cwd: &Path,
    path: &Path,
) -> Result<Option<(&'a ProjectRepoEntry, String)>> {
    let from_cwd = match cwd_repo {
        Some(repo) => {
            let checkout = checkout_for_related_repo(root, repo, cwd);
            let spec = repo_relative_path(root, repo, &checkout, cwd, path, true)?;
            Some((repo, spec, checkout))
        }
        None => None,
    };
    let Some((prefix_repo, rest)) = repo_prefix(project, path) else {
        return Ok(from_cwd.map(|(repo, spec, _)| (repo, spec)));
    };
    let prefix_spec = path_to_git_pathspec(&rest);
    let Some((cwd_repo, cwd_spec, cwd_checkout)) = from_cwd else {
        return Ok(Some((prefix_repo, prefix_spec)));
    };
    if cwd_repo.id == prefix_repo.id && cwd_spec == prefix_spec {
        return Ok(Some((prefix_repo, prefix_spec)));
    }

    let prefix_checkout = checkout_for_related_repo(root, prefix_repo, cwd);
    let prefix_named = names_path(&prefix_checkout, &prefix_spec);
    let cwd_named = names_path(&cwd_checkout, &cwd_spec);
    match (prefix_named, cwd_named) {
        (true, true) => bail!(
            "`{given}` could mean `{prefix_spec}` in repo `{prefix}` or `{cwd_spec}` in repo `{current}` (from the current directory), and both exist. Run `knit related --repo {prefix} {prefix_spec}` for the first, or `knit related ./{given}` for the second.",
            given = path_to_git_pathspec(path),
            prefix = prefix_repo.id,
            current = cwd_repo.id,
        ),
        (false, true) => Ok(Some((cwd_repo, cwd_spec))),
        _ => Ok(Some((prefix_repo, prefix_spec))),
    }
}

/// Whether a pathspec names something in a checkout: a file or directory in
/// its working tree, or a path its Git history touched (a deleted file).
fn names_path(checkout: &Path, spec: &str) -> bool {
    if checkout.join(spec).symlink_metadata().is_ok() {
        return true;
    }
    crate::git::git_output(checkout, ["log", "-1", "--format=%H", "--", spec])
        .is_ok_and(|output| !output.trim().is_empty())
}

/// `./x` and `../x` are written from the current directory.
fn starts_at_cwd(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::CurDir | Component::ParentDir)
    )
}

fn find_project_repo<'a>(project: &'a KnitProject, repo_id: &str) -> Option<&'a ProjectRepoEntry> {
    project
        .repos
        .iter()
        .find(|repo| repo.id == repo_id)
        .or_else(|| {
            let slug = slugify(repo_id);
            project.repos.iter().find(|repo| repo.id == slug)
        })
}

fn repo_prefix<'a>(
    project: &'a KnitProject,
    path: &Path,
) -> Option<(&'a ProjectRepoEntry, PathBuf)> {
    if path.is_absolute() {
        return None;
    }
    let mut components = path.components();
    let Some(Component::Normal(first)) = components.next() else {
        return None;
    };
    let first = first.to_string_lossy();
    let repo = find_project_repo(project, &first)?;
    let rest = components.collect::<PathBuf>();
    Some((repo, rest))
}

fn repo_from_cwd<'a>(
    root: &Path,
    project: &'a KnitProject,
    cwd: &Path,
) -> Option<&'a ProjectRepoEntry> {
    let cwd = crate::paths::canonicalize(cwd).ok()?;
    for repo in &project.repos {
        let repo_path = absolute_path(root, &repo.path);
        if cwd.starts_with(&repo_path) {
            return Some(repo);
        }
    }

    let worktrees = root.join(".knit/worktrees");
    let relative = cwd.strip_prefix(worktrees).ok()?;
    let mut components = relative.components();
    components.next()?;
    let Some(Component::Normal(repo_id)) = components.next() else {
        return None;
    };
    find_project_repo(project, &repo_id.to_string_lossy())
}

fn checkout_for_related_repo(root: &Path, repo: &ProjectRepoEntry, cwd: &Path) -> PathBuf {
    let source = absolute_path(root, &repo.path);
    let Ok(cwd) = crate::paths::canonicalize(cwd) else {
        return source;
    };
    if cwd.starts_with(&source) {
        return source;
    }

    let worktrees = root.join(".knit/worktrees");
    let Ok(relative) = cwd.strip_prefix(&worktrees) else {
        return source;
    };
    let mut components = relative.components();
    let Some(bundle_id) = components.next() else {
        return source;
    };
    let Some(Component::Normal(repo_id)) = components.next() else {
        return source;
    };
    if repo_id.to_string_lossy() != repo.id {
        return source;
    }

    worktrees.join(bundle_id).join(repo_id)
}

/// A path inside `repo`, as a pathspec from its root. A relative path is
/// read from the current directory when `from_cwd` is set and the current
/// directory is inside the repository's checkout, otherwise from the root.
fn repo_relative_path(
    root: &Path,
    repo: &ProjectRepoEntry,
    checkout: &Path,
    cwd: &Path,
    path: &Path,
    from_cwd: bool,
) -> Result<String> {
    let path = path.to_path_buf();
    let repo_path = absolute_path(root, &repo.path);

    let relative = if path.is_absolute() {
        strip_path_prefix(&path, checkout)
            .or_else(|| strip_path_prefix(&path, &repo_path))
            .with_context(|| {
                format!(
                    "{} is not inside repo `{}` ({})",
                    path.display(),
                    repo.id,
                    repo_path.display()
                )
            })?
    } else if !from_cwd {
        path
    } else {
        let cwd = crate::paths::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        if cwd.starts_with(checkout) {
            let cwd_relative = cwd.strip_prefix(checkout).unwrap_or(Path::new(""));
            cwd_relative.join(path)
        } else if cwd.starts_with(&repo_path) {
            let cwd_relative = cwd.strip_prefix(&repo_path).unwrap_or(Path::new(""));
            cwd_relative.join(path)
        } else {
            path
        }
    };

    Ok(path_to_git_pathspec(&relative))
}

fn repo_prefix_path(repo: &ProjectRepoEntry, path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return None;
    }
    let mut components = path.components();
    let Some(Component::Normal(first)) = components.next() else {
        return None;
    };
    if first.to_string_lossy() != repo.id {
        return None;
    }
    Some(components.collect())
}

fn strip_path_prefix(path: &Path, prefix: &Path) -> Option<PathBuf> {
    let path = crate::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let prefix = crate::paths::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    crate::paths::strip_path_prefix(&path, &prefix)
}

fn path_to_git_pathspec(path: &Path) -> String {
    let path = path
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect::<PathBuf>();
    let text = path.to_string_lossy().replace('\\', "/");
    if text.is_empty() {
        ".".to_string()
    } else {
        text
    }
}

pub(super) fn absolute_path(root: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}
