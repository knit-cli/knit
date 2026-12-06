use crate::model::{CommitAuthor, CommitDetail};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
    let mut child = git_command(root)
        .args(["fmt-merge-msg", "--into-name", target])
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
    Ok(remote_ref_shas(cwd, remote, &[reference])?
        .into_iter()
        .next()
        .flatten())
}

/// [`remote_ref_sha`] for several refs of one remote with a single
/// `git ls-remote`, in the order given.
pub fn remote_ref_shas(
    cwd: &Path,
    remote: &str,
    references: &[&str],
) -> Result<Vec<Option<String>>> {
    // The peeled line is only emitted for patterns that explicitly request it,
    // so ask for both the ref and its `^{}` form.
    let mut args = vec!["ls-remote".to_string(), remote.to_string()];
    for reference in references {
        args.push(reference.to_string());
        args.push(format!("{reference}^{{}}"));
    }
    let output = git_output(cwd, args)?;
    let mut plain = vec![None; references.len()];
    let mut peeled = vec![None; references.len()];
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (name, is_peeled) = match name.strip_suffix("^{}") {
            Some(name) => (name, true),
            None => (name, false),
        };
        for (index, reference) in references.iter().enumerate() {
            // Git's own pattern rule: the whole name, or its tail after a `/`.
            let matches = name == *reference
                || name
                    .strip_suffix(reference)
                    .is_some_and(|head| head.ends_with('/'));
            if !matches {
                continue;
            }
            if is_peeled {
                peeled[index].get_or_insert_with(|| sha.to_string());
            } else {
                plain[index] = Some(sha.to_string());
            }
        }
    }
    Ok(peeled
        .into_iter()
        .zip(plain)
        .map(|(peeled, plain)| peeled.or(plain))
        .collect())
}

/// Probe whether a remote repository URL answers `git ls-remote` at all, using
/// the project's assigned credential when configured. `Err` carries redacted
/// git error text.
pub fn remote_repo_reachable(cwd: &Path, url: &str) -> std::result::Result<(), String> {
    match git_output(cwd, ["ls-remote", url, "HEAD"]) {
        Ok(_) => Ok(()),
        Err(error) => Err(format!("{error:#}")),
    }
}

pub fn merge_base(cwd: &Path, left: &str, right: &str) -> Result<Option<String>> {
    git_output_optional(cwd, ["merge-base", left, right])
}

/// The bundle's recorded base when `head` contains it, otherwise where `head`
/// forked from it: older Knit versions recorded pulled base tips the branch lacks.
pub fn contained_base(cwd: &Path, recorded: &str, head: &str) -> Result<String> {
    if is_ancestor(cwd, recorded, head) {
        return Ok(recorded.to_owned());
    }
    Ok(merge_base(cwd, recorded, head)?.unwrap_or_else(|| recorded.to_owned()))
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

/// Variables git exports to hooks and `rebase --exec` that would point every
/// child at the caller's repository instead of `cwd`.
const REPOSITORY_LOCATION_VARIABLES: [&str; 12] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
];

/// Clones fetch a whole repository, so they get this many network timeouts.
const CLONE_TIMEOUT_FACTOR: u32 = 12;

/// A `git` child that runs in `cwd`, whatever repository the caller's environment names.
pub(crate) fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    for name in REPOSITORY_LOCATION_VARIABLES {
        command.env_remove(name);
    }
    command
}

pub fn git_output<I, S>(cwd: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git(cwd, &collect_args(args), &[], true, None)
}

/// Inspection fetches use existing credentials without repairing persisted auth state.
pub(crate) fn git_output_without_recovery<I, S>(cwd: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git(cwd, &collect_args(args), &[], false, None)
}

/// Like `git_output`, with `timeout` instead of the network timeout from the environment.
pub fn git_output_with_timeout<I, S>(cwd: &Path, args: I, timeout: Duration) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git(cwd, &collect_args(args), &[], true, Some(timeout))
}

/// Like `git_output`, but with extra environment variables set for the child
/// git process only (e.g. `GIT_TERMINAL_PROMPT=0` for non-interactive remote
/// queries). Never used to pass credentials.
pub fn git_output_with_env<I, S>(cwd: &Path, args: I, envs: &[(&str, &str)]) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git(cwd, &collect_args(args), envs, true, None)
}

pub fn git_output_optional<I, S>(cwd: &Path, args: I) -> Result<Option<String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args = collect_args(args);
    let (mut command, credentials) = prepare(cwd, &args, &[])?;
    let output = execute(cwd, &args, &mut command, &credentials, None)?;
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
    let Ok((mut command, credentials)) = prepare(cwd, &args, &[]) else {
        return false;
    };
    execute(cwd, &args, &mut command, &credentials, None)
        .is_ok_and(|output| output.status.success())
}

fn run_git(
    cwd: &Path,
    args: &[OsString],
    envs: &[(&str, &str)],
    allow_recovery: bool,
    timeout: Option<Duration>,
) -> Result<String> {
    let (mut command, credentials) = match prepare(cwd, args, envs) {
        Ok(prepared) => prepared,
        Err(error) => {
            if allow_recovery && crate::git_fallback::recover(cwd, args, &format!("{error:#}"))? {
                return run_git(cwd, args, envs, false, timeout);
            }
            return Err(error);
        }
    };
    let output = execute(cwd, args, &mut command, &credentials, timeout)?;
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
    if allow_recovery && crate::git_fallback::recover(cwd, args, detail)? {
        return run_git(cwd, args, envs, false, timeout);
    }
    bail!(
        "git {} failed in {}: {}{}",
        crate::auth_git::redact(&credentials, &display_args(args)),
        cwd.display(),
        crate::auth_git::redact(&credentials, detail),
        if needed_a_prompt(detail) {
            "\nGit needed credentials it could not ask for; set them up with `knit auth`."
        } else {
            ""
        }
    );
}

fn prepare(
    cwd: &Path,
    args: &[OsString],
    envs: &[(&str, &str)],
) -> Result<(Command, Vec<crate::auth::ResolvedCredential>)> {
    let mut command = git_command(cwd);
    command.envs(envs.iter().copied());
    let credentials = crate::auth_git::configure(cwd, args, &mut command)?;
    crate::author::configure(args, &mut command)?;
    command.args(args);
    Ok((command, credentials))
}

/// Runs the prepared child with stdin closed and both pipes drained on
/// threads. Network commands never prompt and are killed, with their whole
/// process group, when their time runs out.
fn execute(
    cwd: &Path,
    args: &[OsString],
    command: &mut Command,
    credentials: &[crate::auth::ResolvedCredential],
    timeout: Option<Duration>,
) -> Result<std::process::Output> {
    let network = network_operation(args);
    if network.is_some() {
        command.env("GIT_TERMINAL_PROMPT", "0");
    }
    if crate::commands::land::git_progress::active(args) {
        return crate::commands::land::git_progress::run(command, args, credentials)
            .with_context(|| format!("failed to run git in {}", cwd.display()));
    }
    let limit = match (timeout, network) {
        (Some(timeout), _) => Some((timeout, false)),
        (None, Some(Network::Clone)) => Some((
            crate::retry::git_network_timeout()? * CLONE_TIMEOUT_FACTOR,
            true,
        )),
        (None, Some(Network::Other)) => Some((crate::retry::git_network_timeout()?, true)),
        (None, None) => None,
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // In a terminal the child stays in Knit's process group, so ssh can still
    // ask on the terminal and Ctrl-C reaches it.
    #[cfg(unix)]
    let detached = limit.is_some() && !at_a_terminal();
    #[cfg(unix)]
    if detached {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        crate::commands::land::process::ensure_cancellation_handler()?;
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to run git in {}", cwd.display()))?;
    #[cfg(unix)]
    let _interruptible =
        detached.then(|| crate::commands::land::process::ActiveChild::register(child.id()));
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let status = match limit {
        None => child.wait(),
        Some((limit, from_environment)) => match wait_until(&mut child, Instant::now() + limit) {
            Ok(Some(status)) => Ok(status),
            Ok(None) => bail!(timeout_message(
                cwd,
                args,
                credentials,
                limit,
                from_environment.then_some(network == Some(Network::Clone)),
            )),
            Err(error) => Err(error),
        },
    }
    .with_context(|| format!("failed to wait for git in {}", cwd.display()))?;
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn drain(pipe: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    })
}

/// `None` when the deadline passed; the child's process group is killed by then.
fn wait_until(
    child: &mut std::process::Child,
    deadline: Instant,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            kill_process_group(child);
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(unix)]
fn at_a_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() || std::io::stderr().is_terminal()
}

fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if !at_a_terminal() {
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// `clone` is `Some(is_clone)` when the limit came from the environment.
fn timeout_message(
    cwd: &Path,
    args: &[OsString],
    credentials: &[crate::auth::ResolvedCredential],
    limit: Duration,
    clone: Option<bool>,
) -> String {
    let variable = crate::retry::GIT_NETWORK_TIMEOUT;
    let raise = match clone {
        Some(true) => format!(
            "; clones may run {CLONE_TIMEOUT_FACTOR} times {variable} seconds, raise it to wait longer"
        ),
        Some(false) => format!("; raise {variable} (seconds) to wait longer"),
        None => String::new(),
    };
    format!(
        "git {} in {} timed out after {}s waiting for {}{raise}",
        crate::auth_git::redact(credentials, &display_args(args)),
        cwd.display(),
        limit.as_secs(),
        crate::auth_git::redact(credentials, &remote_label(args)),
    )
}

fn needed_a_prompt(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("terminal prompts disabled")
        || detail.contains("could not read username")
        || detail.contains("could not read password")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Network {
    Clone,
    Other,
}

fn subcommand_index(args: &[OsString]) -> Option<usize> {
    let mut index = 0;
    loop {
        let arg = args.get(index)?.to_str()?;
        if !arg.starts_with('-') {
            return Some(index);
        }
        index += if matches!(
            arg,
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env"
        ) {
            2
        } else {
            1
        };
    }
}

fn network_operation(args: &[OsString]) -> Option<Network> {
    let index = subcommand_index(args)?;
    match args[index].to_str()? {
        "clone" => Some(Network::Clone),
        "fetch" | "pull" | "push" | "ls-remote" => Some(Network::Other),
        "remote" if args.get(index + 1).is_some_and(|arg| arg == "update") => Some(Network::Other),
        _ => None,
    }
}

/// The remote a network command talks to, for the timeout message.
fn remote_label(args: &[OsString]) -> String {
    const VALUED: &[&str] = &[
        "--depth",
        "--deepen",
        "--shallow-since",
        "--shallow-exclude",
        "--filter",
        "--upload-pack",
        "--receive-pack",
        "--exec",
        "--refmap",
        "--negotiation-tip",
        "--server-option",
        "--push-option",
        "--origin",
        "--branch",
        "--reference",
        "--template",
        "--separate-git-dir",
        "--config",
        "--jobs",
        "-o",
        "-b",
        "-c",
        "-j",
    ];
    let Some(index) = subcommand_index(args) else {
        return "its remote".to_string();
    };
    if args[index] == "remote" {
        return "its remotes".to_string();
    }
    let mut rest = args[index + 1..].iter();
    while let Some(arg) = rest.next() {
        let text = arg.to_string_lossy();
        if text == "--" {
            continue;
        }
        if text.starts_with('-') {
            if VALUED.contains(&text.as_ref()) {
                rest.next();
            }
            continue;
        }
        return text.into_owned();
    }
    "its default remote".to_string()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_command_removes_repository_location_and_keeps_configuration() {
        let mut command = git_command(Path::new("."));
        command.env("GIT_CONFIG_COUNT", "1");
        let envs: BTreeMap<_, _> = command.get_envs().collect();
        for name in REPOSITORY_LOCATION_VARIABLES {
            assert_eq!(envs.get(OsStr::new(name)), Some(&None), "{name}");
        }
        assert_eq!(
            envs.get(OsStr::new("GIT_CONFIG_COUNT")),
            Some(&Some(OsStr::new("1")))
        );
        for name in [
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_GLOBAL",
        ] {
            assert!(!envs.contains_key(OsStr::new(name)), "{name}");
        }
        assert_eq!(command.get_current_dir(), Some(Path::new(".")));
    }

    #[test]
    fn network_commands_and_their_remotes_are_recognised() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(network_operation(&args(&["-c", "a=b", "clone", "url"])) == Some(Network::Clone));
        for command in [
            &["fetch", "origin"][..],
            &["push", "origin", "main"],
            &["ls-remote", "origin", "HEAD"],
            &["pull", "--ff-only"],
            &["remote", "update"],
        ] {
            assert!(
                network_operation(&args(command)) == Some(Network::Other),
                "{command:?}"
            );
        }
        assert!(network_operation(&args(&["remote", "get-url", "origin"])).is_none());
        assert!(network_operation(&args(&["rev-parse", "HEAD"])).is_none());
        assert_eq!(
            remote_label(&args(&[
                "push",
                "--set-upstream",
                "-o",
                "ci.skip",
                "upstream",
                "b"
            ])),
            "upstream"
        );
        assert_eq!(
            remote_label(&args(&["fetch", "--depth", "1"])),
            "its default remote"
        );
    }
}
