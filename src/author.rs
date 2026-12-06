//! Configured author identity and outgoing feature commit policy.
use crate::{
    contribution::CheckoutRemotes,
    git::{git_output, git_output_optional, ref_commit_sha, remote_ref_sha, remote_ref_shas},
    model::RepoEntry,
};
use anyhow::{bail, Context, Result};
use std::{
    ffi::OsString,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

const SET_IDENTITY: &str = "Set them with `git config --global user.name \"Your Name\"` and `git config --global user.email you@example.com` (or without --global, inside one repository)";

/// The configured `user.name` and `user.email`, from any git config scope.
/// Knit treats this pair as the usable identity: commits it creates are
/// authored with it, and outgoing commits are checked against it.
pub(crate) fn identity(cwd: &Path) -> Result<(String, String)> {
    match read_identity(cwd)? {
        (Some(name), Some(email)) => Ok((name, email)),
        (name, email) => bail!(
            "Configure {} in git config before creating or pushing commits. {SET_IDENTITY}.",
            missing_keys(&name, &email)
        ),
    }
}

fn read_identity(cwd: &Path) -> Result<(Option<String>, Option<String>)> {
    let listing = git_output_optional(
        cwd,
        ["config", "-z", "--get-regexp", r"^user\.(name|email)$"],
    )?
    .unwrap_or_default();
    let (mut name, mut email) = (None, None);
    for entry in listing.split('\0') {
        let Some((key, value)) = entry.split_once('\n') else {
            continue;
        };
        let value = (!value.trim().is_empty()).then(|| value.to_string());
        match key {
            "user.name" => name = value,
            "user.email" => email = value,
            _ => {}
        }
    }
    Ok((name, email))
}

fn missing_keys(name: &Option<String>, email: &Option<String>) -> &'static str {
    match (name, email) {
        (None, None) => "user.name and user.email",
        (None, Some(_)) => "user.name",
        _ => "user.email",
    }
}

/// Refuse before Knit creates any commit when a checkout it is about to commit
/// in has no usable identity. Without `user.name` and `user.email`, git would
/// make one up from the operating-system user and this computer's host name,
/// and that invented identity would end up in the commit and in the bundle's
/// record. Every checkout is checked first, so a refusal never leaves some
/// repositories committed and others not.
pub(crate) fn require_identity<S, P>(checkouts: impl IntoIterator<Item = (S, P)>) -> Result<()>
where
    S: AsRef<str>,
    P: AsRef<Path>,
{
    let mut failures = Vec::new();
    for (repo_id, cwd) in checkouts {
        let (name, email) = read_identity(cwd.as_ref())?;
        if name.is_none() || email.is_none() {
            failures.push(format!(
                "{}: missing {}",
                repo_id.as_ref(),
                missing_keys(&name, &email)
            ));
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    bail!(
        "Git config does not set user.name and user.email for every repository below, so git would make up an identity from this computer's user and host name. Stopped before creating any commit.\n{}\n{SET_IDENTITY}, then run the command again.",
        failures.join("\n")
    )
}

/// Ignore ambient author overrides without changing process-global environment.
pub(crate) fn configure(args: &[OsString], command: &mut Command) -> Result<()> {
    if args.first().and_then(|arg| arg.to_str()) != Some("commit") {
        return Ok(());
    }
    static WARNED: AtomicBool = AtomicBool::new(false);
    if (std::env::var_os("GIT_AUTHOR_NAME").is_some()
        || std::env::var_os("GIT_AUTHOR_EMAIL").is_some())
        && !WARNED.swap(true, Ordering::Relaxed)
    {
        eprintln!("warning: ignoring GIT_AUTHOR_NAME/GIT_AUTHOR_EMAIL; Knit uses git-config identity for commits it creates");
    }
    command
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL");
    Ok(())
}

/// Fetch a remote tip's objects when this checkout lacks them. `local` holds
/// commits already known to be here.
fn fetch_missing(cwd: &Path, remote: &str, tip: Option<&str>, local: &[&str]) -> Result<()> {
    let Some(sha) = tip else {
        return Ok(());
    };
    if local.contains(&sha) || ref_commit_sha(cwd, sha)?.is_some() {
        return Ok(());
    }
    // Fetch objects only: never replace source tracking refs or lease receipts.
    git_output(
        cwd,
        ["fetch", "--no-tags", "--no-write-fetch-head", remote, sha],
    )?;
    Ok(())
}

/// Check commits introduced by this push, using the actual push URL (not its
/// potentially unrelated fetch URL). Exclude the pinned base, the current
/// remote base and commits already reachable from the remote feature tip.
/// Rewritten commits have new IDs and are checked even after an earlier push.
/// The explicit bypass permits foreign authors, but never bypasses signing.
/// This does not change tracking refs, push receipts or force-with-lease policy.
/// Returns the feature branch tip found on the push URL.
pub fn preflight_push(
    cwd: &Path,
    remotes: &CheckoutRemotes,
    repo: &RepoEntry,
    push_remote: &str,
    allow_foreign_author: bool,
) -> Result<Option<String>> {
    preflight(
        cwd,
        remotes,
        repo,
        push_remote,
        None,
        allow_foreign_author,
        true,
    )
}

/// Check the complete review feature set, including commits already pushed by
/// other tools. Unlike push preflight, the remote feature tip is NOT excluded.
/// `target_override` is the effective target/lane branch on the review's
/// destination remote; None uses the recorded base branch. The pinned bundle
/// base remains excluded in either case. An explicit target must exist.
/// Author bypass never bypasses the configured signing requirement.
pub fn preflight_publish(
    cwd: &Path,
    repo: &RepoEntry,
    push_remote: &str,
    target_override: Option<&str>,
    allow_foreign_author: bool,
) -> Result<()> {
    preflight(
        cwd,
        &CheckoutRemotes::read_config(cwd)?,
        repo,
        push_remote,
        target_override,
        allow_foreign_author,
        false,
    )?;
    Ok(())
}

fn preflight(
    cwd: &Path,
    remotes: &CheckoutRemotes,
    repo: &RepoEntry,
    push_remote: &str,
    target_override: Option<&str>,
    allow_foreign_author: bool,
    outgoing_only: bool,
) -> Result<Option<String>> {
    let branch = repo
        .feature_branch
        .as_deref()
        .context("missing feature branch")?;
    let feature_ref = format!("refs/heads/{branch}");
    let head = match remotes.branch_head(branch) {
        Some(head) => head.to_owned(),
        None => ref_commit_sha(cwd, &feature_ref)?.context("missing local feature branch")?,
    };
    let mut exclusions = Vec::new();
    if let Some(base) = &repo.base_sha {
        exclusions.push(ref_commit_sha(cwd, base)?.context("recorded bundle base is unavailable")?);
    }
    let known = [head.clone()]
        .into_iter()
        .chain(exclusions.clone())
        .collect::<Vec<_>>();
    let local: Vec<&str> = known.iter().map(String::as_str).collect();
    let base_remote = if crate::contribution::configured(repo) {
        crate::contribution::destination(repo)
            .context("missing contribution destination")?
            .to_owned()
    } else {
        remotes.git_remote_url(push_remote, false)?
    };
    let base_branch = target_override.unwrap_or(&repo.base_branch);
    if base_branch == branch {
        bail!("feature branch must differ from the bundle base for author preflight");
    }
    let base_ref = format!("refs/heads/{base_branch}");
    let push_url = if outgoing_only {
        Some(remotes.git_remote_url(push_remote, true)?)
    } else {
        None
    };
    // One round trip when the base and the feature branch live at one URL.
    let (base_tip, feature_tip) = match &push_url {
        Some(push_url) if *push_url == base_remote => {
            let mut tips =
                remote_ref_shas(cwd, &base_remote, &[&base_ref, &feature_ref])?.into_iter();
            (tips.next().flatten(), tips.next().flatten())
        }
        Some(push_url) => (
            remote_ref_sha(cwd, &base_remote, &base_ref)?,
            remote_ref_sha(cwd, push_url, &feature_ref)?,
        ),
        None => (remote_ref_sha(cwd, &base_remote, &base_ref)?, None),
    };
    fetch_missing(cwd, &base_remote, base_tip.as_deref(), &local)?;
    if let Some(base) = base_tip {
        exclusions.push(base);
    } else if target_override.is_some() {
        bail!("review target {base_branch} is unavailable for author preflight");
    }
    if exclusions.is_empty() {
        bail!("cannot determine bundle base for author preflight");
    }
    if let Some(push_url) = &push_url {
        fetch_missing(cwd, push_url, feature_tip.as_deref(), &local)?;
        exclusions.extend(feature_tip.clone());
    }
    let mut args = vec![
        "rev-list".to_owned(),
        AUTHOR_FORMAT.to_owned(),
        head,
        "--not".to_owned(),
    ];
    args.extend(exclusions);
    args.push("--".into());
    let commits = commit_authors(&git_output(cwd, args)?);
    if commits.is_empty() {
        return Ok(feature_tip);
    }
    let configured = if allow_foreign_author {
        None
    } else {
        Some(identity(cwd)?)
    };
    let signed = git_output_optional(cwd, ["config", "--bool", "--get", "commit.gpgsign"])?
        .as_deref()
        == Some("true");
    let mut failures = Vec::new();
    for (sha, author_name, author_email) in &commits {
        let mut reasons = Vec::new();
        if configured
            .as_ref()
            .is_some_and(|(name, email)| author_name != name || author_email != email)
        {
            reasons.push(format!(
                "author {author_name} <{author_email}> differs from git-config identity"
            ));
        }
        if signed {
            let object = git_output(cwd, ["cat-file", "commit", sha])?;
            let headers = object.split("\n\n").next().unwrap_or_default();
            if !headers
                .lines()
                .any(|line| line.starts_with("gpgsig ") || line.starts_with("gpgsig-sha256 "))
            {
                reasons.push("unsigned while commit.gpgsign is true".into());
            }
        }
        if !reasons.is_empty() {
            failures.push(format!("{sha}: {}", reasons.join("; ")));
        }
    }
    if !failures.is_empty() {
        let scope = if outgoing_only { "outgoing" } else { "review" };
        bail!("{}: {scope} commit preflight failed:\n{}\nUse --allow-foreign-author to explicitly permit other authors; signing requirements still apply.", repo.id, failures.join("\n"));
    }
    Ok(feature_tip)
}

/// Only inspect the commits selected by the rewrite range.
pub(crate) fn needs_reauthor(cwd: &Path, base: &str, head: &str) -> Result<bool> {
    let (name, email) = identity(cwd)?;
    let listing = git_output(cwd, ["rev-list", AUTHOR_FORMAT, &format!("{base}..{head}")])?;
    Ok(commit_authors(&listing)
        .iter()
        .any(|(_, author_name, author_email)| *author_name != name || *author_email != email))
}

const AUTHOR_FORMAT: &str = "--format=%an%x1f%ae";

/// `(sha, author name, author email)` for each commit of a `rev-list` run with [`AUTHOR_FORMAT`].
fn commit_authors(listing: &str) -> Vec<(String, String, String)> {
    let mut commits = Vec::new();
    let mut lines = listing.lines();
    while let Some(line) = lines.next() {
        let Some(sha) = line.strip_prefix("commit ") else {
            continue;
        };
        let (name, email) = lines
            .next()
            .and_then(|author| author.split_once('\x1f'))
            .unwrap_or_default();
        commits.push((sha.to_string(), name.to_string(), email.to_string()));
    }
    commits
}
