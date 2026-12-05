use crate::model::{CommitAuthor, CommitDetail};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn git_root(path: &Path) -> Result<PathBuf> {
    let path = crate::paths::canonicalize(path)
        .with_context(|| format!("failed to resolve {}", path.display()))?;
    let output = git_output(&path, ["rev-parse", "--show-toplevel"])?;
    crate::paths::canonicalize(PathBuf::from(output.trim()))
        .with_context(|| format!("failed to resolve git root {}", output.trim()))
}

pub fn current_branch(repo: &Path) -> Result<Option<String>> {
    let branch = git_output(repo, ["branch", "--show-current"])?;
    let branch = branch.trim();
    if branch.is_empty() {
        Ok(None)
    } else {
        Ok(Some(branch.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseBranchInference {
    pub branch: String,
    pub source: String,
}

pub fn infer_base_branch(repo: &Path, current_branch: Option<&str>) -> Result<BaseBranchInference> {
    if let Some(remote_head) = git_output_optional(
        repo,
        [
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )? {
        if let Some(branch) = remote_head.trim().strip_prefix("origin/") {
            if !branch.is_empty() && ref_exists(repo, &remote_head) {
                return Ok(BaseBranchInference {
                    branch: branch.to_string(),
                    source: "cached origin/HEAD".to_string(),
                });
            }
        }
    }

    if git_output_optional(repo, ["remote", "get-url", "origin"])?.is_some() {
        if let Ok(remote_head) = git_output_with_env(
            repo,
            ["ls-remote", "--symref", "origin", "HEAD"],
            &[("GIT_TERMINAL_PROMPT", "0")],
        ) {
            if let Some(branch) = parse_remote_head(&remote_head) {
                return Ok(BaseBranchInference {
                    branch,
                    source: "origin's default branch".to_string(),
                });
            }
        }
    }

    let clean = git_output(repo, ["status", "--short"])?.trim().is_empty();
    if clean {
        if let Some(current) = current_branch {
            let upstream = git_output_optional(
                repo,
                [
                    "rev-parse",
                    "--abbrev-ref",
                    "--symbolic-full-name",
                    "@{upstream}",
                ],
            )?;
            if upstream.as_deref() == Some(format!("origin/{current}").as_str()) {
                return Ok(BaseBranchInference {
                    branch: current.to_string(),
                    source: format!("current branch tracking origin/{current}"),
                });
            }
        }
    }

    let conventional = ["main", "master"]
        .into_iter()
        .filter(|branch| ref_exists(repo, branch) || ref_exists(repo, &format!("origin/{branch}")))
        .collect::<Vec<_>>();

    if clean {
        if let Some(current) = current_branch {
            if !matches!(current, "main" | "master") {
                if conventional.is_empty() {
                    return Ok(BaseBranchInference {
                        branch: current.to_string(),
                        source: "only plausible clean current branch".to_string(),
                    });
                }
                bail!(
                    "Could not infer a base branch safely: clean current branch `{current}` conflicts with existing `{}`. Pass --base <branch>.",
                    conventional.join("` and `")
                );
            }
        }
    }

    if conventional.len() == 1 {
        return Ok(BaseBranchInference {
            branch: conventional[0].to_string(),
            source: "only conventional branch".to_string(),
        });
    }
    if conventional.len() > 1 {
        bail!(
            "Could not infer a base branch safely: both `main` and `master` exist. Pass --base <branch>."
        );
    }

    bail!("Could not infer a base branch. Pass --base <branch>.");
}

fn parse_remote_head(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let line = line.trim();
        let branch = line
            .strip_prefix("ref: refs/heads/")?
            .strip_suffix("\tHEAD")?;
        (!branch.is_empty()).then(|| branch.to_string())
    })
}

pub fn resolve_base_ref(repo: &Path, base_branch: &str) -> String {
    if ref_exists(repo, base_branch) {
        base_branch.to_string()
    } else if ref_exists(repo, &format!("origin/{base_branch}")) {
        format!("origin/{base_branch}")
    } else {
        base_branch.to_string()
    }
}

pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    git_success(
        repo,
        [
            OsString::from("show-ref"),
            OsString::from("--verify"),
            OsString::from("--quiet"),
            OsString::from(format!("refs/heads/{branch}")),
        ],
    )
}

pub fn ref_exists(repo: &Path, reference: &str) -> bool {
    git_success(
        repo,
        [
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from("--quiet"),
            OsString::from(format!("{reference}^{{commit}}")),
        ],
    )
}

pub fn is_git_worktree(path: &Path) -> bool {
    git_success(path, ["rev-parse", "--is-inside-work-tree"])
}

/// The worktree (main checkout or linked worktree) that currently has
/// `refs/heads/<branch>` checked out, if any. Parses `git worktree list
/// --porcelain`, whose `branch` line names the checked-out ref; detached
/// worktrees carry no such line. A branch held by a worktree must not be
/// moved with `update-ref`/`branch -f`: git refuses the checkout later and
/// the working copy silently disagrees with its ref.
pub fn branch_checkout_path(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let output = git_output(repo, ["worktree", "list", "--porcelain"])?;
    let wanted = format!("refs/heads/{branch}");
    let mut current: Option<PathBuf> = None;
    for line in output.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(PathBuf::from(path));
        } else if line.strip_prefix("branch ") == Some(wanted.as_str()) {
            return Ok(current);
        }
    }
    Ok(None)
}

pub fn rev_parse(cwd: &Path, reference: &str) -> Result<String> {
    Ok(git_output(cwd, ["rev-parse", reference])?
        .trim()
        .to_string())
}

/// Preserve Git's ordinary branch merge subject even when the actual input
/// is an exact reviewed commit and the executor uses an isolated checkout.
pub(crate) fn branch_merge_message(
    root: &Path,
    source: &str,
    name: &str,
    target: &str,
) -> Result<String> {
    use std::io::Write;
    git_output(root, ["check-ref-format", &format!("refs/heads/{name}")])?;
    let sha = rev_parse(root, &format!("{source}^{{commit}}"))?;
    let mut child = Command::new("git")
        .args(["fmt-merge-msg", "--into-name", target])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to format branch merge message")?;
    child
        .stdin
        .take()
        .context("merge message input unavailable")?
        .write_all(format!("{sha}\t\tbranch '{name}' of .\n").as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "git fmt-merge-msg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Reads the recorded Git author (name + email) of a commit. Reads the actual
/// commit, so it reflects per-repo `user.name`/`user.email` rather than guessing.
pub fn commit_author(cwd: &Path, sha: &str) -> Result<CommitAuthor> {
    let output = git_output(
        cwd,
        [
            OsString::from("show"),
            OsString::from("-s"),
            OsString::from("--format=%an%n%ae"),
            OsString::from(sha),
        ],
    )?;

    let mut lines = output.lines();
    let name = lines.next().unwrap_or_default().trim().to_string();
    let email = lines.next().unwrap_or_default().trim().to_string();

    Ok(CommitAuthor { name, email })
}

/// Subject line and author date of each requested commit that this repo still
/// has. Best effort: unknown or unreadable commits are simply absent from the
/// result, and a repo that is not a usable checkout yields an empty map.
/// Batched so naming a long commit list costs a bounded number of git calls.
pub fn commit_details(cwd: &Path, shas: &[String]) -> BTreeMap<String, CommitDetail> {
    let wanted = shas.iter().cloned().collect::<BTreeSet<_>>();
    let mut details = BTreeMap::new();
    // Chunked so a large batch cannot overflow the platform argument limit.
    for chunk in wanted.iter().cloned().collect::<Vec<_>>().chunks(200) {
        let mut args = vec![
            OsString::from("log"),
            OsString::from("--no-walk"),
            // Missing commits must not fail the whole batch; without this a
            // single pruned sha would cost every other commit its detail.
            OsString::from("--ignore-missing"),
            // Author dates keep the author's UTC offset, but ledger timestamps
            // are compared as strings, so mixed offsets would misorder events.
            // format-local under TZ=UTC pins every date to the ledger's form.
            OsString::from("--date=format-local:%Y-%m-%dT%H:%M:%SZ"),
            OsString::from("--format=%H %ad %s"),
        ];
        args.extend(chunk.iter().map(OsString::from));
        let Ok(output) = git_output_with_env(cwd, args, &[("TZ", "UTC")]) else {
            continue;
        };
        for line in output.lines() {
            let mut parts = line.trim_end().splitn(3, ' ');
            let (Some(sha), Some(authored_at)) = (parts.next(), parts.next()) else {
                continue;
            };
            // With every requested sha missing, git log falls back to HEAD, so
            // only commits that were actually asked for are recorded.
            if !wanted.contains(sha) {
                continue;
            }
            let subject = parts.next().unwrap_or_default();
            details.insert(
                sha.to_string(),
                CommitDetail {
                    subject: subject.lines().next().unwrap_or_default().to_string(),
                    authored_at: authored_at.to_string(),
                },
            );
        }
    }
    details
}

pub fn rev_list(cwd: &Path, before_sha: &str, after_sha: &str) -> Result<Vec<String>> {
    rev_list_with(cwd, before_sha, after_sha, false)
}

/// `before..after` along the first-parent line only: the commits made on the
/// branch itself, oldest first. A merge commit is listed and stands for
/// whatever it brought in, so merging the base branch into a feature branch
/// adds one commit to the list rather than the base's whole recent history.
///
/// This reads the commit graph alone. It needs no ref for the base branch, so
/// the answer is the same on every machine whatever each has fetched.
pub fn rev_list_first_parent(cwd: &Path, before_sha: &str, after_sha: &str) -> Result<Vec<String>> {
    rev_list_with(cwd, before_sha, after_sha, true)
}

fn rev_list_with(
    cwd: &Path,
    before_sha: &str,
    after_sha: &str,
    first_parent: bool,
) -> Result<Vec<String>> {
    if before_sha == after_sha {
        return Ok(Vec::new());
    }

    let mut args = vec![OsString::from("rev-list"), OsString::from("--reverse")];
    if first_parent {
        args.push(OsString::from("--first-parent"));
    }
    args.push(OsString::from(format!("{before_sha}..{after_sha}")));
    let output = git_output(cwd, args)?;

    Ok(output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect())
}

/// Whether this repository has the commit `sha` in its object store.
pub fn commit_exists(cwd: &Path, sha: &str) -> bool {
    git_success(cwd, ["cat-file", "-e", &format!("{sha}^{{commit}}")])
}

/// One move of a reference, as its reflog remembers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflogEntry {
    /// The value the reference left. `None` when it was created by this
    /// entry, or when the log does not say.
    pub old: Option<String>,
    /// Whether this entry created the reference.
    pub created: bool,
    /// The value the reference took.
    pub new: String,
}

/// The reflog of `reference`, oldest entry first. Empty when it has none.
///
/// Each entry holds the value the reference left as well as the one it took.
/// git expires the entry for reaching a commit after 90 days, so on a branch
/// left alone for months only the entry for leaving its head still names that
/// head. `git reflog show` prints the values taken; the values left are read
/// from the log file, where the repository keeps one. Where it does not (the
/// reftable backend), the value an entry left is taken to be the one the entry
/// before it took, and the oldest entry's is unknown.
pub fn reflog(cwd: &Path, reference: &str) -> Vec<ReflogEntry> {
    if let Some(log) = reflog_file(cwd, reference) {
        return log
            .lines()
            .filter_map(|line| {
                let mut values = line.split([' ', '\t']);
                let (old, new) = (values.next()?, values.next()?);
                let created = old.bytes().all(|byte| byte == b'0');
                Some(ReflogEntry {
                    old: (!created).then(|| old.to_string()),
                    created,
                    new: new.to_string(),
                })
            })
            .collect();
    }
    let taken = git_output(cwd, ["reflog", "show", "--format=%H", reference]).unwrap_or_default();
    let mut entries: Vec<ReflogEntry> = Vec::new();
    for new in taken.lines().rev().map(str::trim).filter(|l| !l.is_empty()) {
        entries.push(ReflogEntry {
            old: entries.last().map(|entry| entry.new.clone()),
            created: false,
            new: new.to_string(),
        });
    }
    entries
}

/// The raw reflog of `reference`: one `<old> <new> <who> <when>\t<why>` line
/// per entry. `None` when there is no log, or the ref backend keeps it
/// somewhere other than a file.
fn reflog_file(cwd: &Path, reference: &str) -> Option<String> {
    let path = git_output(
        cwd,
        ["rev-parse", "--git-path", &format!("logs/{reference}")],
    )
    .ok()?;
    let path = PathBuf::from(path.trim());
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    std::fs::read_to_string(path).ok()
}

pub fn is_ancestor(cwd: &Path, ancestor: &str, descendant: &str) -> bool {
    git_success(cwd, ["merge-base", "--is-ancestor", ancestor, descendant])
}

/// Commit SHA a reference resolves to (peeling annotated tags); `None` when the
/// reference does not exist.
pub fn ref_commit_sha(cwd: &Path, reference: &str) -> Result<Option<String>> {
    git_output_optional(
        cwd,
        ["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )
}

/// Commit SHA a ref points to on `remote` via ls-remote; prefers the peeled
/// `^{}` line so annotated tags resolve to their commit. `None` when the ref is
/// absent on the remote; `Err` when the remote is unreachable.
pub fn remote_ref_sha(cwd: &Path, remote: &str, reference: &str) -> Result<Option<String>> {
    // The peeled line is only emitted for patterns that explicitly request it,
    // so ask for both the ref and its `^{}` form.
    let peeled = format!("{reference}^{{}}");
    let output = git_output(cwd, ["ls-remote", remote, reference, &peeled])?;
    let mut plain = None;
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name.ends_with("^{}") {
            return Ok(Some(sha.to_string()));
        }
        plain = Some(sha.to_string());
    }
    Ok(plain)
}

/// Probe whether a remote repository URL answers `git ls-remote` at all, using
/// the project's assigned credential when configured. `Err` carries redacted
/// git error text.
/// `GIT_TERMINAL_PROMPT=0` keeps a missing credential from turning the probe
/// into an interactive hang.
pub fn remote_repo_reachable(cwd: &Path, url: &str) -> std::result::Result<(), String> {
    match git_output_with_env(
        cwd,
        ["ls-remote", url, "HEAD"],
        &[("GIT_TERMINAL_PROMPT", "0")],
    ) {
        Ok(_) => Ok(()),
        Err(error) => Err(format!("{error:#}")),
    }
}

pub fn merge_base(cwd: &Path, left: &str, right: &str) -> Result<Option<String>> {
    git_output_optional(cwd, ["merge-base", left, right])
}

/// `--color` flag for git display output (diff, show) that knit captures and
/// reprints. The capture pipe hides the terminal from git, so git's auto mode
/// would strip color even when knit itself is coloring; forcing here keeps
/// git's color decision aligned with knit's. The flag route is deliberate:
/// since git 2.17, `color.ui=always` in config behaves like `auto`.
pub fn display_color_args() -> Vec<OsString> {
    if crate::output::should_color() {
        vec![OsString::from("--color=always")]
    } else {
        Vec::new()
    }
}

pub fn git_output<I, S>(cwd: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_output_inner(cwd, collect_args(args), true)
}

/// Inspection fetches use existing credentials without repairing persisted auth state.
pub(crate) fn git_output_without_recovery<I, S>(cwd: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_output_inner(cwd, collect_args(args), false)
}

fn git_output_inner(cwd: &Path, args: Vec<OsString>, allow_recovery: bool) -> Result<String> {
    let mut command = Command::new("git");
    let credentials = match crate::auth_git::configure(cwd, &args, &mut command) {
        Ok(credentials) => credentials,
        Err(error) => {
            if allow_recovery && crate::git_fallback::recover(cwd, &args, &format!("{error:#}"))? {
                return git_output_inner(cwd, args, false);
            }
            return Err(error);
        }
    };
    crate::author::configure(&args, &mut command)?;
    command.args(&args).current_dir(cwd);
    let output = if crate::commands::land::git_progress::active(&args) {
        crate::commands::land::git_progress::run(&mut command, &args, &credentials)
    } else {
        command.output().map_err(anyhow::Error::from)
    }
    .with_context(|| format!("failed to run git in {}", cwd.display()))?;

    if output.status.success() {
        return Ok(crate::auth_git::redact(
            &credentials,
            String::from_utf8_lossy(&output.stdout).trim_end(),
        ));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if allow_recovery && crate::git_fallback::recover(cwd, &args, detail)? {
        return git_output_inner(cwd, args, false);
    }
    bail!(
        "git {} failed in {}: {}",
        crate::auth_git::redact(&credentials, &display_args(&args)),
        cwd.display(),
        crate::auth_git::redact(&credentials, detail)
    );
}

/// Like `git_output`, but bounded in time: the child is killed when `timeout`
/// expires and the failure names the command, the directory and the limit.
///
/// `Command::output()` waits forever. That is fine for local plumbing and
/// wrong for anything that talks to a remote: one stalled TCP connection to a
/// code host would hold a whole fan-out command open with nothing to show for
/// it. Output is drained by reader threads so a chatty child cannot deadlock
/// on a full pipe, and stdin is closed so git can never sit waiting for a
/// credential prompt.
pub fn git_output_with_timeout<I, S>(
    cwd: &Path,
    args: I,
    timeout: std::time::Duration,
) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_output_timeout_inner(cwd, collect_args(args), timeout, true)
}

fn git_output_timeout_inner(
    cwd: &Path,
    args: Vec<OsString>,
    timeout: std::time::Duration,
    allow_recovery: bool,
) -> Result<String> {
    use std::io::Read;
    let mut command = Command::new("git");
    let credentials = match crate::auth_git::configure(cwd, &args, &mut command) {
        Ok(credentials) => credentials,
        Err(error) => {
            if allow_recovery && crate::git_fallback::recover(cwd, &args, &format!("{error:#}"))? {
                return git_output_timeout_inner(cwd, args, timeout, false);
            }
            return Err(error);
        }
    };
    let mut child = command
        .args(&args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run git in {}", cwd.display()))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child
            .try_wait()
            .with_context(|| format!("failed to wait for git in {}", cwd.display()))?
        {
            Some(status) => break Some(status),
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    };

    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let Some(status) = status else {
        bail!(
            "git {} in {} timed out after {}s",
            crate::auth_git::redact(&credentials, &display_args(&args)),
            cwd.display(),
            timeout.as_secs()
        );
    };

    if status.success() {
        return Ok(crate::auth_git::redact(
            &credentials,
            String::from_utf8_lossy(&stdout).trim_end(),
        ));
    }

    let stderr = String::from_utf8_lossy(&stderr);
    let stdout = String::from_utf8_lossy(&stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if allow_recovery && crate::git_fallback::recover(cwd, &args, detail)? {
        return git_output_timeout_inner(cwd, args, timeout, false);
    }
    bail!(
        "git {} failed in {}: {}",
        crate::auth_git::redact(&credentials, &display_args(&args)),
        cwd.display(),
        crate::auth_git::redact(&credentials, detail)
    );
}

/// Like `git_output`, but with extra environment variables set for the child
/// git process only (e.g. `GIT_TERMINAL_PROMPT=0` for non-interactive remote
/// queries). Never used to pass credentials.
pub fn git_output_with_env<I, S>(cwd: &Path, args: I, envs: &[(&str, &str)]) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_output_env_inner(cwd, collect_args(args), envs, true)
}

fn git_output_env_inner(
    cwd: &Path,
    args: Vec<OsString>,
    envs: &[(&str, &str)],
    allow_recovery: bool,
) -> Result<String> {
    let mut command = Command::new("git");
    for (key, value) in envs {
        command.env(key, value);
    }
    let credentials = match crate::auth_git::configure(cwd, &args, &mut command) {
        Ok(credentials) => credentials,
        Err(error) => {
            if allow_recovery && crate::git_fallback::recover(cwd, &args, &format!("{error:#}"))? {
                return git_output_env_inner(cwd, args, envs, false);
            }
            return Err(error);
        }
    };
    crate::author::configure(&args, &mut command)?;
    command.args(&args).current_dir(cwd);
    let output = command
        .output()
        .with_context(|| format!("failed to run git in {}", cwd.display()))?;

    if output.status.success() {
        return Ok(crate::auth_git::redact(
            &credentials,
            String::from_utf8_lossy(&output.stdout).trim_end(),
        ));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if allow_recovery && crate::git_fallback::recover(cwd, &args, detail)? {
        return git_output_env_inner(cwd, args, envs, false);
    }
    bail!(
        "git {} failed in {}: {}",
        crate::auth_git::redact(&credentials, &display_args(&args)),
        cwd.display(),
        crate::auth_git::redact(&credentials, detail)
    );
}

pub fn git_output_optional<I, S>(cwd: &Path, args: I) -> Result<Option<String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args = collect_args(args);
    let mut command = Command::new("git");
    let credentials = crate::auth_git::configure(cwd, &args, &mut command)?;
    let output = command
        .args(&args)
        .current_dir(cwd)
        .output()
        .with_context(|| format!("failed to run git in {}", cwd.display()))?;

    if output.status.success() {
        let stdout =
            crate::auth_git::redact(&credentials, String::from_utf8_lossy(&output.stdout).trim());
        return Ok((!stdout.is_empty()).then_some(stdout));
    }

    Ok(None)
}

fn git_success<I, S>(cwd: &Path, args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args = collect_args(args);
    let mut command = Command::new("git");
    if crate::auth_git::configure(cwd, &args, &mut command).is_err() {
        return false;
    }
    command
        .args(&args)
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn collect_args<I, S>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    args.into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect()
}

fn display_args(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shields a test's git (or re-executed test) from the developer's or agent
/// session's environment: injected config, system config, identity, editor.
#[cfg(test)]
pub(crate) fn hermetic_test_env(command: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if key.starts_with("GIT_AUTHOR_") || key.starts_with("GIT_COMMITTER_") {
            command.env_remove(key.as_ref());
        }
    }
    command
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_EDITOR")
        .env_remove("KNIT_BUNDLE")
        .env_remove("KNIT_SESSION")
        .env_remove("ELECTRON_RUN_AS_NODE")
}
