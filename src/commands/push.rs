use crate::checkout::checkout_dir;
use crate::contribution::CheckoutRemotes;
use crate::git::{git_output, ref_commit_sha, remote_ref_sha, rev_parse};
use crate::ids::short_sha;
use crate::model::{BundleState, ChangeGroup, KnitProject, RepoEntry};
use crate::output as out;
use crate::repo_selectors::resolve_repo_indexes;
use crate::store::{load_active_bundle_for_update, save_active_bundle, ActiveBundle};
use crate::tracking::latest_recorded_head_sha;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

struct PushSuccess {
    upstream: String,
    sha: String,
}

/// How `git push` may move the remote branch. Mirrors git's own flags:
/// `WithLease` pins an accepted remote tip before the first push attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushForce {
    No,
    WithLease,
    Unconditional,
}

impl PushForce {
    pub fn from_flags(force_with_lease: bool, force: bool) -> Self {
        match (force_with_lease, force) {
            (true, _) => Self::WithLease,
            (_, true) => Self::Unconditional,
            _ => Self::No,
        }
    }

    fn git_arg(self) -> Option<&'static str> {
        match self {
            Self::No => None,
            Self::WithLease => None, // Resolved explicitly before the retry loop.
            Self::Unconditional => Some("--force"),
        }
    }

    /// Whether this mode forces at all. Shared by the git plane and the
    /// bundle-artifact plane: the same flag pair covers both, so one
    /// `knit push --force-with-lease` moves rewritten branches and the
    /// rewritten ledger together.
    pub fn is_force(self) -> bool {
        !matches!(self, Self::No)
    }

    /// Whether the force is guarded by a lease: the overwrite must only be
    /// accepted if the remote still holds the state this client last saw.
    pub fn wants_lease(self) -> bool {
        matches!(self, Self::WithLease)
    }
}

fn ensure_no_pending_rewrite(root: &Path, bundle: &ChangeGroup) -> Result<()> {
    if root
        .join(".knit/rebase")
        .join(format!("{}.json", bundle.id))
        .exists()
    {
        bail!("A bundle rewrite is pending. Run knit rebase --continue or knit rebase --abort before pushing.");
    }
    Ok(())
}

// Command entry point: these arguments correspond directly to CLI flags.
#[allow(clippy::too_many_arguments)]
pub fn push_repos(
    selectors: &[String],
    all: bool,
    set_upstream: bool,
    force: PushForce,
    allow_foreign_author: bool,
    remote: &[String],
    no_remote: bool,
    no_history: bool,
) -> Result<()> {
    let mut active = load_active_bundle_for_update()?;
    ensure_no_pending_rewrite(&active.root, &active.bundle)?;
    if active.bundle.repos.is_empty() {
        bail!("The resolved bundle has no repos. Run `knit bundle add <repo-path>` first.");
    }

    let indexes = resolve_repo_indexes(&active, selectors, all)?;
    let selected: Vec<String> = indexes
        .iter()
        .map(|&index| active.bundle.repos[index].id.clone())
        .collect();
    let limit = crate::parallel::git_jobs()?;
    let reads = crate::parallel::fan_out(
        &indexes,
        limit,
        |&index| active.bundle.repos[index].id.clone(),
        |&index| {
            checkout_dir(&active, &active.bundle.repos[index])
                .map(|cwd| Ok((CheckoutRemotes::read(&cwd)?, cwd)))
                .transpose()
        },
        |_, _| {},
    );
    // Pushing moves no HEAD, so these stay true for the whole command.
    let heads: BTreeMap<String, String> = indexes
        .iter()
        .zip(&reads)
        .filter_map(|(&index, read)| {
            let head = read.as_ref().ok()?.as_ref()?.0.head.clone()?;
            Some((active.bundle.repos[index].id.clone(), head))
        })
        .collect();
    // Before anything is pushed: a checkout that is behind the ledger would
    // publish an older head. Git rejects that as a non-fast-forward, but a
    // forced push replaces commits made elsewhere, on origin and then, with
    // the ledger that follows, on the sync remote.
    let unrecorded =
        crate::tracking::ensure_checkouts_not_behind_at(&active, Some(&selected), &heads)?;
    let mut checkouts = Vec::new();
    for read in reads {
        checkouts.push(read?);
    }
    let mut discovered = false;
    for (&index, checkout) in indexes.iter().zip(&checkouts) {
        if let Some((remotes, _)) = checkout {
            discovered |= remotes.discover(&mut active.bundle.repos[index])?;
        }
    }
    crate::contribution::validate_bundle(&active.bundle)?;
    for (&index, checkout) in indexes.iter().zip(&checkouts) {
        let repo = &active.bundle.repos[index];
        if crate::contribution::configured(repo) {
            if force == PushForce::Unconditional && crate::contribution::cross_repository(repo)? {
                bail!("force push is not supported for cross-repository contributions");
            }
            let (remotes, _) = checkout.as_ref().context("missing contribution checkout")?;
            remotes.push_remote(repo)?;
        }
    }
    // Validate every selected repository before starting any parallel push.
    let jobs: Vec<(usize, Option<(CheckoutRemotes, PathBuf)>)> =
        indexes.iter().copied().zip(checkouts).collect();
    let mut pushes = Vec::new();
    for (preflight, (index, checkout)) in crate::parallel::fan_out(
        &jobs,
        limit,
        |(index, _)| active.bundle.repos[*index].id.clone(),
        |(index, checkout)| {
            let repo = &active.bundle.repos[*index];
            let (remotes, cwd) = checkout.as_ref().context("missing feature checkout")?;
            let remote = remotes.push_remote(repo)?;
            crate::author::preflight_push(cwd, remotes, repo, &remote, allow_foreign_author)
        },
        |_, _| {},
    )
    .into_iter()
    .zip(jobs)
    {
        let remote_tip = preflight?;
        if let Some((remotes, _)) = checkout {
            pushes.push((index, remotes, remote_tip));
        }
    }
    if discovered {
        save_active_bundle(&active)?;
    }
    let total = indexes.len();
    if total > 1 {
        let bound = if total > limit {
            format!(", {limit} at a time")
        } else {
            String::new()
        };
        println!("{}", out::muted(format!("pushing {total} repo(s){bound}…")));
    }

    // Report each repo the moment its push finishes rather than after the
    // slowest one: with many repos and a slow origin, a report batched after
    // the last join reads as a hang.
    let mut failures = Vec::new();
    let mut done = 0;
    crate::parallel::fan_out(
        &pushes,
        limit,
        |(index, _, _)| active.bundle.repos[*index].id.clone(),
        |(index, remotes, remote_tip)| {
            let repo = &active.bundle.repos[*index];
            let dropped = unrecorded
                .iter()
                .find(|change| change.repo_id == repo.id)
                .map(|change| change.dropped_commits.as_slice())
                .unwrap_or_default();
            push_repo(
                &active,
                repo,
                remotes,
                remote_tip.as_deref(),
                dropped,
                set_upstream,
                force,
            )
        },
        |(index, _, _), result| {
            let repo_id = &active.bundle.repos[*index].id;
            done += 1;
            let progress = out::progress(done, total);
            match result {
                Ok(success) => {
                    println!(
                        "{}: {} {} {}{progress}",
                        out::repo(repo_id),
                        out::movement("pushed"),
                        out::branch(&success.upstream),
                        out::sha(short_sha(&success.sha))
                    );
                }
                Err(error) => {
                    println!(
                        "{}: {}{progress}",
                        out::repo(repo_id),
                        out::danger("push failed")
                    );
                    failures.push(format!("{repo_id}: {error:#}"));
                }
            }
        },
    );

    if !failures.is_empty() {
        let advice = if force.wants_lease() {
            "Fetch and inspect the remote branch before retrying a rejected lease; integrate any unrecorded work before forcing."
        } else {
            "re-run the same `knit push` to retry only these repos; branches already on origin are up to date."
        };
        bail!("push failed:\n{}\n\n{advice}", failures.join("\n"));
    }

    // A successful push may publish commits authored or rewritten outside
    // Knit. Record those heads before uploading the bundle artifact, so its
    // ledger and contribution identity describe the branches just published.
    let changes = crate::tracking::sync_observed_changes_at(&mut active, Some(&selected), &heads)?;
    if !changes.is_empty() {
        save_active_bundle(&active)?;
    }

    // After git branches are pushed, sync the bundle artifact and history to
    // the configured sync remotes. `knit push` means both planes every time:
    // the branches move and the hosted copy follows, whatever `push_sync`
    // says (that setting only governs syncs Knit starts on its own, such as
    // landing). The force mode carries over: a forced branch push implies the
    // ledger rewrite must be forced onto the sync remote too. `--no-remote`
    // is the explicit opt-out.
    crate::commands::remote::sync_bundle_to_remote_after_push(
        &mut active,
        remote,
        no_remote,
        force,
        !no_history,
        &selected,
    )?;

    Ok(())
}

/// `dropped` holds the commits an unrecorded rewrite in this checkout replaced.
fn push_repo(
    active: &ActiveBundle,
    repo: &RepoEntry,
    remotes: &CheckoutRemotes,
    remote_tip: Option<&str>,
    dropped: &[String],
    set_upstream: bool,
    force: PushForce,
) -> Result<PushSuccess> {
    let branch = repo.feature_branch.as_deref().with_context(|| {
        format!(
            "{}: no feature branch recorded. Run `knit bundle worktree`.",
            repo.id
        )
    })?;
    let Some(cwd) = checkout_dir(active, repo) else {
        bail!("{}: no feature checkout is recorded.", repo.id);
    };
    ensure_feature_branch(repo, branch, &cwd, remotes)?;
    if !crate::contribution::configured(repo) && !remotes.has_url("origin") {
        bail!(
            "{}: no `origin` remote configured in {}",
            repo.id,
            cwd.display()
        );
    }

    let sha = remotes
        .head
        .clone()
        .with_context(|| format!("{}: failed to read feature branch HEAD", repo.id))?;
    let remote = remotes.push_remote(repo)?;
    run_push_to_source(
        &cwd,
        remotes,
        &remote,
        branch,
        set_upstream,
        force,
        Some((&active.bundle, repo, dropped)),
        remote_tip,
    )
    .with_context(|| format!("{}: failed to push {branch}", repo.id))?;

    if set_upstream {
        crate::contribution::track_source(&cwd, repo, branch)?;
    }
    let upstream = if crate::contribution::configured(repo) {
        format!("{remote}/{branch}")
    } else if set_upstream {
        read_upstream(&cwd).unwrap_or_else(|| format!("origin/{branch}"))
    } else {
        format!("origin/{branch}")
    };
    Ok(PushSuccess { upstream, sha })
}

fn ensure_feature_branch(
    repo: &RepoEntry,
    expected: &str,
    cwd: &Path,
    remotes: &CheckoutRemotes,
) -> Result<()> {
    let actual = remotes.branch.as_deref().unwrap_or("(detached HEAD)");
    if actual != expected {
        bail!(
            "{}: push expected feature branch `{expected}`, found `{actual}` in {}.",
            repo.id,
            cwd.display()
        );
    }

    Ok(())
}

/// The one `git push` door for Knit's fan-out commands (`knit push`,
/// `knit publish create`, the branch/artifact coupling below).
///
/// Every push is bounded by `KNIT_GIT_NETWORK_TIMEOUT` (default 300s) so a
/// stalled connection cannot hold the command open, and a push that failed on
/// the way to the remote — a reset connection, a hung-up remote, a timeout —
/// is retried up to [`crate::retry::GIT_PUSH_ATTEMPTS`] times. A push the
/// remote *answered* (rejected, stale lease, refused credentials) is returned
/// immediately: that is an answer, and repeating it only delays it.
pub(crate) fn run_push_to(
    cwd: &Path,
    remote: &str,
    branch: &str,
    set_upstream: bool,
    force: PushForce,
) -> Result<()> {
    let remotes = CheckoutRemotes::read(cwd)?;
    run_push_to_source(
        cwd,
        &remotes,
        remote,
        branch,
        set_upstream,
        force,
        None,
        None,
    )
}

/// Push a branch that exists only in `cwd`, with the same transient-retry and
/// timeout handling as bundle pushes.
pub(crate) fn push_new_branch(cwd: &Path, remote: &str, branch: &str) -> Result<()> {
    run_push_to(cwd, remote, branch, false, PushForce::No)
}

/// `remote_tip` is the branch tip a preflight just found on the push URL: a
/// plain push of that same commit, whose receipt is already recorded, is skipped.
#[allow(clippy::too_many_arguments)]
fn run_push_to_source(
    cwd: &Path,
    remotes: &CheckoutRemotes,
    remote: &str,
    branch: &str,
    set_upstream: bool,
    force: PushForce,
    context: Option<(&ChangeGroup, &RepoEntry, &[String])>,
    remote_tip: Option<&str>,
) -> Result<()> {
    let recorded_source = match context {
        Some((_, repo, _)) if crate::contribution::cross_repository(repo)? => {
            crate::contribution::source(repo)
        }
        _ => None,
    };
    let tracking =
        crate::contribution::push_tracking(cwd, remotes, remote, branch, recorded_source)?;
    let pushed_sha = match (&tracking, remotes.branch_head(branch)) {
        (None, _) => None,
        (Some(_), Some(head)) => Some(head.to_owned()),
        (Some(_), None) => Some(rev_parse(cwd, &format!("refs/heads/{branch}"))?),
    };
    if force == PushForce::No
        && !set_upstream
        && pushed_sha.is_some()
        && remote_tip == pushed_sha.as_deref()
        && tracking
            .as_ref()
            .and_then(|tracking| tracking.expected.as_deref())
            == remote_tip
    {
        return Ok(());
    }
    // Resolve and validate once: a retry must never acquire a newer lease.
    let lease = if force.wants_lease() {
        Some(resolve_push_lease(
            cwd,
            remotes,
            remote,
            branch,
            tracking.as_ref(),
            context,
        )?)
    } else {
        None
    };
    let result = crate::retry::retry_transient(
        "push",
        crate::retry::GIT_PUSH_ATTEMPTS,
        crate::retry::classify_git_push,
        || {
            let mut args = vec![OsString::from("push")];
            if set_upstream {
                args.push(OsString::from("--set-upstream"));
            }
            if let Some(force_arg) = lease
                .as_ref()
                .map(|lease| lease.argument.as_str())
                .or_else(|| force.git_arg())
            {
                args.push(OsString::from(force_arg));
            }
            args.push(OsString::from(remote));
            args.push(OsString::from(branch));

            git_output(cwd, args)?;
            Ok(())
        },
    );
    result.map_err(|error| {
        if let Some(lease) = &lease {
            let message = format!("{error:#}");
            let lower = message.to_ascii_lowercase();
            if lower.contains("stale info") || lower.contains("cannot lock ref")
                || lower.contains("lease rejected") || lower.contains("lease rejection")
            {
                return anyhow!(
                    "remote branch {branch} changed; fetch and inspect it with `git fetch {} {branch}` and integrate it before forcing: {}",
                    lease.push_url,
                    message.replace(&lease.raw_push_url, &lease.push_url)
                );
            }
        }
        error
    })?;
    if let (Some(tracking), Some(sha)) = (tracking, pushed_sha) {
        git_output(cwd, ["update-ref", &tracking.reference, &sha])?;
        git_output(cwd, ["update-ref", &tracking.role_reference, &sha])?;
    }
    Ok(())
}

struct PushLease {
    argument: String,
    raw_push_url: String,
    push_url: String,
}

fn resolve_push_lease(
    cwd: &Path,
    remotes: &CheckoutRemotes,
    remote: &str,
    branch: &str,
    tracking: Option<&crate::contribution::PushTracking>,
    context: Option<(&ChangeGroup, &RepoEntry, &[String])>,
) -> Result<PushLease> {
    let raw_push_url = remotes.git_remote_url(remote, true)?;
    let push_url = sanitized_push_url(&raw_push_url);
    let reference = format!("refs/heads/{branch}");
    let tip = remote_ref_sha(cwd, &raw_push_url, &reference)
        .map_err(|error| anyhow!("{}", format!("{error:#}").replace(&raw_push_url, &push_url)))?;
    if let Some(tip) = tip.as_deref() {
        let receipt = tracking.and_then(|tracking| tracking.expected.as_deref());
        let recorded = context.filter(|(bundle, repo, _)| bundle_recorded_tip(bundle, repo, tip));
        // A fetch also writes the receipt, so a recorded tip needs proof that
        // this checkout held it: otherwise it is another machine's work.
        if let Some((bundle, repo, dropped)) = recorded {
            if !held_here(cwd, &reference, bundle, repo, dropped, tip)? {
                let commits = match never_had(cwd, bundle, repo, tip) {
                    Some(count) => format!("{count} recorded commit(s)"),
                    None => "recorded commits".to_string(),
                };
                bail!(
                    "{}: {branch} on {push_url} has {commits} this checkout never had (up to {}); a forced push would drop them. Bring them in with `knit pull --feature --rebase {}`, then push again.",
                    repo.id,
                    short_sha(tip),
                    repo.id
                );
            }
        } else if receipt != Some(tip) && !reflog_names(cwd, &reference, tip)? {
            let repo_id = context
                .map(|(_, repo, _)| repo.id.as_str())
                .unwrap_or(remote);
            bail!("{repo_id}: {branch} on {push_url} is at {tip}, which this bundle never recorded and this checkout never had — someone else may have pushed. Inspect it with `git fetch {push_url} {branch}` and integrate it before forcing.");
        }
        if receipt != Some(tip) {
            crate::retry::note(format!(
                "no Knit push receipt for {branch}; leasing against the remote tip {} this bundle recorded",
                short_sha(tip)
            ));
        }
    }
    Ok(PushLease {
        argument: format!(
            "--force-with-lease={reference}:{}",
            tip.as_deref().unwrap_or_default()
        ),
        raw_push_url,
        push_url,
    })
}

fn reflog_names(cwd: &Path, reference: &str, tip: &str) -> Result<bool> {
    Ok(git_output(cwd, ["log", "-g", "--format=%H", reference])?
        .lines()
        .any(|sha| sha == tip))
}

/// Whether this checkout held the recorded commit `tip`: an unrecorded
/// rewrite here replaced it (`dropped`), a rewrite the ledger records from
/// this machine did, the branch was on it, or HEAD still contains it.
fn held_here(
    cwd: &Path,
    reference: &str,
    bundle: &ChangeGroup,
    repo: &RepoEntry,
    dropped: &[String],
    tip: &str,
) -> Result<bool> {
    if dropped.iter().any(|sha| sha == tip) {
        return Ok(true);
    }
    let mut rewrites = bundle
        .nodes
        .iter()
        .filter(|node| {
            node.repo_changes.iter().any(|change| {
                change.repo_id == repo.id && change.dropped_commits.iter().any(|sha| sha == tip)
            })
        })
        .filter_map(|node| node.origin.as_ref())
        .peekable();
    if rewrites.peek().is_some() {
        let here = crate::model::ambient_origin();
        if rewrites.any(|origin| crate::commands::handoff::same_origin(origin, &here)) {
            return Ok(true);
        }
    }
    Ok(reflog_names(cwd, reference, tip)? || crate::git::is_ancestor(cwd, tip, "HEAD"))
}

/// How many commits up to `tip` that this checkout's HEAD lacks the bundle
/// records. `None` when `tip` is not in this repository.
fn never_had(cwd: &Path, bundle: &ChangeGroup, repo: &RepoEntry, tip: &str) -> Option<usize> {
    let listed = git_output(cwd, ["rev-list", tip, "--not", "HEAD"]).ok()?;
    Some(
        listed
            .lines()
            .filter(|sha| bundle_recorded_tip(bundle, repo, sha))
            .count(),
    )
}

fn bundle_recorded_tip(bundle: &ChangeGroup, repo: &RepoEntry, tip: &str) -> bool {
    repo.head_sha.as_deref() == Some(tip)
        || repo.base_sha.as_deref() == Some(tip)
        || bundle
            .commit_groups
            .iter()
            .flat_map(|group| &group.commits)
            .any(|commit| commit.repo_id == repo.id && commit.sha == tip)
        || bundle.nodes.iter().any(|node| {
            node.commits
                .iter()
                .any(|commit| commit.repo_id == repo.id && commit.sha == tip)
                || node.repo_changes.iter().any(|change| {
                    change.repo_id == repo.id
                        && (change.before_sha.as_deref() == Some(tip)
                            || change.after_sha == tip
                            || change
                                .commits
                                .iter()
                                .chain(&change.dropped_commits)
                                .any(|sha| sha == tip))
                })
        })
}

pub(crate) fn sanitized_push_url(remote: &str) -> String {
    if let Ok(mut url) = url::Url::parse(remote) {
        if url.has_host() {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            return url.to_string();
        }
    }
    remote.to_owned()
}

fn read_upstream(cwd: &Path) -> Option<String> {
    git_output(
        cwd,
        ["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .ok()
}

/// The `knit/*` branch tips on the origin of each project source checkout,
/// keyed by origin URL: one `git ls-remote` per repository instead of one per
/// bundle and repository.
#[derive(Default)]
pub(crate) struct OriginHeads(BTreeMap<String, BTreeMap<String, String>>);

impl OriginHeads {
    /// A repository whose origin cannot be listed is left out; its bundles
    /// ask origin themselves and report the failure there.
    pub(crate) fn list(project: &KnitProject) -> Result<Self> {
        let sources: Vec<PathBuf> = project
            .repos
            .iter()
            .map(|repo| PathBuf::from(&repo.path))
            .filter(|path| path.exists())
            .collect();
        let listed = crate::parallel::fan_out(
            &sources,
            crate::parallel::git_jobs()?,
            |path| path.display().to_string(),
            |path| {
                let url = git_output(path, ["remote", "get-url", "origin"])?;
                let listing = git_output(path, ["ls-remote", "origin", "refs/heads/knit/*"])?;
                let heads = listing
                    .lines()
                    .filter_map(|line| {
                        let mut parts = line.split_whitespace();
                        let sha = parts.next()?;
                        Some((parts.next()?.to_string(), sha.to_string()))
                    })
                    .collect();
                Ok((url.trim().to_string(), heads))
            },
            |_, _| {},
        );
        Ok(Self(listed.into_iter().flatten().collect()))
    }

    /// `Some` with the tip of `reference` on `url` (`None` when absent) if
    /// the listing covers it.
    fn tip(&self, url: &str, reference: &str) -> Option<Option<String>> {
        let name = reference.strip_prefix("refs/heads/knit/")?;
        if name.contains('/') {
            return None;
        }
        self.0.get(url).map(|heads| heads.get(reference).cloned())
    }
}

/// Ensure an open bundle's feature branches are on git `origin` before its
/// artifact is allowed onto a sync remote: "pushing a bundle" always means
/// branches and artifact together. Branches that are missing or stale on origin are
/// pushed (plain, never forced) from the bundle's checkout; when no checkout
/// exists the branch is only verified against the bundle's recorded head.
/// Terminal-state bundles (closed/archived/deleted) are a no-op — their
/// branches were published before landing/archiving.
///
/// Returns one human-readable line per branch that was actually pushed, in
/// the same shape as `knit push` output, so callers can print them. Branch
/// tips found in `origin` are not asked for again, and neither are the
/// branches of the repositories in `pushed`, which the calling command just
/// pushed from their checkouts.
pub(crate) fn ensure_open_bundle_branches_on_origin(
    root: &Path,
    bundle: &ChangeGroup,
    origin: Option<&OriginHeads>,
    pushed: &[String],
) -> Result<Vec<String>> {
    if !matches!(bundle.state, None | Some(BundleState::Open)) {
        return Ok(Vec::new());
    }

    ensure_no_pending_rewrite(root, bundle)?;
    crate::contribution::validate_bundle(bundle)?;
    let repos: Vec<&RepoEntry> = bundle
        .repos
        .iter()
        .filter(|repo| !pushed.contains(&repo.id))
        .collect();
    let mut checkouts = Vec::new();
    for &repo in &repos {
        let checkout = match branch_push_dir(root, repo) {
            Some(cwd) => {
                let remotes = CheckoutRemotes::read(&cwd)?;
                let mut resolved = repo.clone();
                if remotes.discover(&mut resolved)? {
                    bail!("{}: contribution identity is not recorded; run knit push or publish create for this repository before syncing", repo.id);
                }
                if crate::contribution::configured(repo) {
                    remotes.push_remote(repo)?;
                }
                Some((cwd, remotes))
            }
            None => None,
        };
        checkouts.push(checkout);
    }
    let mut pending = Vec::new();
    for (repo, checkout) in repos.into_iter().zip(checkouts) {
        // No git remote recorded: the branch/artifact coupling cannot apply.
        let Some(remote_url) = crate::contribution::source(repo) else {
            continue;
        };
        let Some(branch) = repo.feature_branch.as_deref() else {
            continue;
        };
        let reference = format!("refs/heads/{branch}");

        let Some((cwd, remotes)) = checkout else {
            // Artifact-only workspace (e.g. a pulled bundle without local
            // checkouts): nothing to push from, so verification-only against
            // the recorded remote URL.
            let remote_sha = match origin.and_then(|heads| heads.tip(remote_url, &reference)) {
                Some(tip) => tip,
                None => remote_ref_sha(root, remote_url, &reference).with_context(|| {
                    format!(
                        "repo {}: git remote is unreachable, so feature branch {branch} cannot be verified on origin",
                        repo.id
                    )
                })?,
            };
            verify_branch_at_recorded_head(bundle, repo, branch, remote_sha)?;
            continue;
        };

        let local_tip = match remotes.branch_head(branch) {
            Some(head) => Some(head.to_owned()),
            None => ref_commit_sha(&cwd, branch).with_context(|| {
                format!(
                    "repo {}: failed to resolve feature branch {branch}",
                    repo.id
                )
            })?,
        };
        let push_remote = remotes.push_remote(repo)?;
        let verify_remote = if crate::contribution::configured(repo) {
            remote_url
        } else {
            "origin"
        };
        let remote_sha = match origin.and_then(|heads| heads.tip(remote_url, &reference)) {
            Some(tip) => tip,
            None => remote_ref_sha(&cwd, verify_remote, &reference).with_context(|| {
                format!(
                    "repo {}: origin is unreachable, so feature branch {branch} cannot be verified",
                    repo.id
                )
            })?,
        };

        let Some(local_tip) = local_tip else {
            // The checkout exists but the branch does not (yet): fall back to
            // verifying origin against the recorded head.
            verify_branch_at_recorded_head(bundle, repo, branch, remote_sha)?;
            continue;
        };
        if remote_sha.as_deref() == Some(local_tip.as_str()) {
            continue;
        }
        pending.push((repo, cwd, remotes, push_remote, branch, local_tip));
    }
    for (repo, cwd, remotes, push_remote, _, _) in &pending {
        crate::author::preflight_push(cwd, remotes, repo, push_remote, false)?;
    }
    let mut pushed = Vec::new();
    for (repo, cwd, remotes, push_remote, branch, local_tip) in pending {
        run_push_to_source(
            &cwd,
            &remotes,
            &push_remote,
            branch,
            true,
            PushForce::No,
            None,
            None,
        )
        .map_err(|error| {
            anyhow!(
                "repo {}: feature branch {branch} is not on origin and could not be pushed: {error:#}",
                repo.id
            )
        })?;
        crate::contribution::track_source(&cwd, repo, branch)?;
        pushed.push(format!(
            "{}: {} {} {}",
            out::repo(&repo.id),
            out::movement("pushed"),
            out::branch(format!("origin/{branch}")),
            out::sha(short_sha(&local_tip))
        ));
    }

    Ok(pushed)
}

/// Where a bundle repo's feature branch can be pushed from: the recorded
/// worktree when it exists, else the source repo checkout (git worktree
/// branches live in the shared ref store, so pushing from the source repo
/// moves the same branch).
fn branch_push_dir(root: &Path, repo: &RepoEntry) -> Option<PathBuf> {
    if let Some(path) = &repo.worktree_path {
        let path = PathBuf::from(path);
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        if path.exists() {
            return Some(path);
        }
    }
    if repo.path.is_empty() {
        return None;
    }
    let path = PathBuf::from(&repo.path);
    path.exists().then_some(path)
}

/// Verification-only branch gate for repos without a pushable checkout: the
/// branch must exist on origin at the bundle's recorded head.
fn verify_branch_at_recorded_head(
    bundle: &ChangeGroup,
    repo: &RepoEntry,
    branch: &str,
    remote_sha: Option<String>,
) -> Result<()> {
    let Some(remote_sha) = remote_sha else {
        bail!(
            "repo {}: feature branch {branch} is missing on origin and there is no local checkout to push it from",
            repo.id
        );
    };
    match latest_recorded_head_sha(bundle, repo) {
        Some(recorded) if recorded != remote_sha => bail!(
            "repo {}: feature branch {branch} on origin is at {} but the bundle records {}, and there is no local checkout to push from",
            repo.id,
            short_sha(&remote_sha),
            short_sha(&recorded)
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{bundle_recorded_tip, sanitized_push_url, PushForce};
    use crate::model::ChangeGroup;
    use serde_json::json;

    const TIP: &str = "1111111111111111111111111111111111111111";
    const LEDGER_LOCATIONS: &[&str] = &[
        "headSha",
        "baseSha",
        "commitGroups",
        "nodeCommits",
        "commits",
        "droppedCommits",
        "beforeSha",
        "afterSha",
    ];

    fn recorded_tip_fixture(location: &str, recording_repo: &str) -> ChangeGroup {
        let repo = |id| {
            json!({
                "id": id,
                "path": "",
                "remote": null,
                "baseBranch": "main",
                "featureBranch": "knit/example",
                "worktreePath": null
            })
        };
        let mut bundle = json!({
            "schemaVersion": "0.1",
            "kind": "ChangeGroup",
            "id": "example",
            "title": "Example",
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "repos": [repo("api"), repo("web")],
            "commitGroups": [],
            "nodes": []
        });
        let commit = json!({"repoId": recording_repo, "sha": TIP});
        let mut node = json!({
            "id": "observation",
            "type": "repo.observed",
            "createdAt": "2026-01-01T00:00:00Z",
            "commits": [],
            "repoChanges": []
        });
        match location {
            "headSha" | "baseSha" => {
                let index = if recording_repo == "api" { 0 } else { 1 };
                bundle["repos"][index][location] = json!(TIP);
            }
            "commitGroups" => {
                bundle["commitGroups"] = json!([{
                    "id": "group",
                    "message": "Recorded commit",
                    "createdAt": "2026-01-01T00:00:00Z",
                    "commits": [commit]
                }]);
            }
            "nodeCommits" => node["commits"] = json!([commit]),
            "commits" | "droppedCommits" | "beforeSha" | "afterSha" => {
                let mut change = json!({
                    "repoId": recording_repo,
                    "beforeSha": null,
                    "afterSha": "2222222222222222222222222222222222222222",
                    "commits": [],
                    "droppedCommits": []
                });
                change[location] = if matches!(location, "commits" | "droppedCommits") {
                    json!([TIP])
                } else {
                    json!(TIP)
                };
                node["repoChanges"] = json!([change]);
            }
            _ => panic!("unknown ledger location: {location}"),
        }
        bundle["nodes"] = json!([node]);
        serde_json::from_value(bundle).unwrap()
    }

    #[test]
    fn recorded_tip_accepts_each_ledger_location() {
        for &location in LEDGER_LOCATIONS {
            let bundle = recorded_tip_fixture(location, "api");
            assert!(
                bundle_recorded_tip(&bundle, &bundle.repos[0], TIP),
                "did not accept {location}"
            );
            assert!(
                !bundle_recorded_tip(&bundle, &bundle.repos[0], "unrecorded"),
                "accepted an unrecorded tip in {location}"
            );
        }
    }

    #[test]
    fn recorded_tip_rejects_each_ledger_location_for_another_repo() {
        for &location in LEDGER_LOCATIONS {
            let bundle = recorded_tip_fixture(location, "web");
            assert!(
                !bundle_recorded_tip(&bundle, &bundle.repos[0], TIP),
                "accepted another repo's {location}"
            );
        }
    }

    #[test]
    fn push_url_sanitization_removes_credentials_and_query() {
        for remote in [
            "https://username@example.test/team/repo.git",
            "https://:password@example.test/team/repo.git",
            "https://example.test/team/repo.git?token=secret",
            "https://username:password@example.test/team/repo.git?token=secret#secret",
        ] {
            assert_eq!(
                sanitized_push_url(remote),
                "https://example.test/team/repo.git"
            );
        }
        assert_eq!(
            sanitized_push_url("git@example.test:team/repo.git"),
            "git@example.test:team/repo.git"
        );
    }

    #[test]
    fn from_flags_maps_the_flag_pair() {
        assert_eq!(PushForce::from_flags(false, false), PushForce::No);
        assert_eq!(PushForce::from_flags(true, false), PushForce::WithLease);
        assert_eq!(PushForce::from_flags(false, true), PushForce::Unconditional);
    }

    #[test]
    fn force_and_lease_predicates() {
        assert!(!PushForce::No.is_force());
        assert!(PushForce::WithLease.is_force());
        assert!(PushForce::Unconditional.is_force());
        assert!(PushForce::WithLease.wants_lease());
        assert!(!PushForce::Unconditional.wants_lease());
        assert!(!PushForce::No.wants_lease());
    }
}
