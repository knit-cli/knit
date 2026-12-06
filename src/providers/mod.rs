pub mod bitbucket;
pub mod forgejo;
pub(crate) mod gates;
pub mod github;
pub mod gitlab;

use crate::ids::short_sha;
use crate::model::{
    ChangeGroup, CheckRecord, ForgeAuthor, Gate, PublicationEntry, RepoEntry, ReviewChecks,
    ReviewGates,
};
use crate::output as out;
use crate::time::now_iso;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Once;
use std::thread;
use std::time::{Duration, Instant};

/// Review object kinds recorded in `publications`.
pub const PULL_REQUEST_KIND: &str = "pull_request";
pub const MERGE_REQUEST_KIND: &str = "merge_request";

/// Canonical, provider-neutral view of a host review object (PR / MR).
///
/// The GitHub adapter deserializes `gh` JSON straight into this shape; other
/// adapters parse their own CLI JSON and build it explicitly.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    /// Host-reported source repository identity (not the review destination).
    #[serde(
        default,
        rename = "headRepository",
        deserialize_with = "review_source_repository"
    )]
    pub source_repository: Option<String>,
    pub number: u64,
    pub url: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub base_ref_name: Option<String>,
    #[serde(default)]
    pub head_ref_name: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub is_draft: Option<bool>,
    #[serde(default)]
    pub head_ref_oid: Option<String>,
    /// Mergeability as reported by the host: `MERGEABLE`, `CONFLICTING`, `UNKNOWN`.
    #[serde(default)]
    pub mergeable: Option<String>,
    /// Finer merge-state hint (`CLEAN`, `DIRTY`, `BLOCKED`, `BEHIND`, ...). GitHub only.
    #[serde(default)]
    pub merge_state_status: Option<String>,
    /// Review decision: `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`, or empty.
    #[serde(default)]
    pub review_decision: Option<String>,
    /// Who opened it. `gh` reports `{login, name}`; other adapters map their
    /// own user object onto this.
    #[serde(default)]
    pub author: Option<ForgeAuthor>,
}

fn review_source_repository<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(d)?;
    Ok(value.and_then(|v| v["nameWithOwner"].as_str().map(str::to_owned)))
}

impl PullRequest {
    /// True when the host reports the PR conflicts with its base branch.
    pub fn is_conflicting(&self) -> bool {
        self.mergeable.as_deref() == Some("CONFLICTING")
            || self.merge_state_status.as_deref() == Some("DIRTY")
    }

    /// True when the host reports it is still computing mergeability.
    pub fn mergeability_computing(&self) -> bool {
        self.mergeable.as_deref() == Some("UNKNOWN")
    }
}

/// How long landing keeps re-reading a review whose mergeability the host has
/// not settled before it trusts the last answer.
pub const MERGEABILITY_SETTLE_SECONDS: u64 = 45;
const MERGEABILITY_RECHECK_MAX: Duration = Duration::from_secs(8);

/// Re-read an open review until its host settles mergeability. A review that is
/// mergeable on the first read returns at once; after the bounded wait the last
/// answer stands, so a real conflict still fails where the caller checks it.
pub fn settle_mergeability(
    forge: &dyn Forge,
    target: &PrTarget,
    selector: &str,
    label: &str,
    pr: PullRequest,
) -> Result<PullRequest> {
    if !mergeability_unsettled(forge, &pr) {
        return Ok(pr);
    }
    // Tests shorten the wait with `KNIT_MERGEABILITY_SETTLE_MS`.
    let cap = Duration::from_millis(crate::parallel::env_number(
        "KNIT_MERGEABILITY_SETTLE_MS",
        MERGEABILITY_SETTLE_SECONDS * 1000,
        true,
    )?);
    settle_mergeability_within(forge, target, selector, label, pr, cap)
}

fn mergeability_unsettled(forge: &dyn Forge, pr: &PullRequest) -> bool {
    pr.state.as_deref() == Some("OPEN")
        && pr.is_draft != Some(true)
        && forge.mergeability_provisional(pr)
}

fn settle_mergeability_within(
    forge: &dyn Forge,
    target: &PrTarget,
    selector: &str,
    label: &str,
    mut pr: PullRequest,
    cap: Duration,
) -> Result<PullRequest> {
    if !mergeability_unsettled(forge, &pr) {
        return Ok(pr);
    }
    crate::human!(
        "{}: PR #{} mergeability still being computed by the forge; re-checking…",
        label,
        pr.number
    );
    let started = Instant::now();
    let mut delay = (cap / 10).min(Duration::from_secs(1));
    while mergeability_unsettled(forge, &pr) {
        let remaining = cap.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(delay.min(remaining));
        delay = (delay * 2).min(MERGEABILITY_RECHECK_MAX);
        pr = forge.view(target, selector)?;
    }
    Ok(pr)
}

/// How long Knit keeps re-reading a review whose host still shows the head
/// from before Knit's push.
pub const PUSHED_HEAD_WAIT_SECONDS: u32 = 30;
const PUSHED_HEAD_RECHECK_MAX: u32 = 8;

/// The host still showed an older head of the review when the wait ran out.
#[derive(Debug)]
pub struct PushedHeadNotShown(pub String);

impl std::fmt::Display for PushedHeadNotShown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PushedHeadNotShown {}

/// Read a review Knit just pushed `pushed` to, re-reading while the host
/// still shows an ancestor of it.
pub fn view_pushed_head(
    forge: &dyn Forge,
    target: &PrTarget,
    selector: &str,
    label: &str,
    pushed: &str,
) -> Result<PullRequest> {
    let step = crate::retry::base_delay()?;
    let mut lookup = target.clone();
    lookup.verify_head = false;
    let mut waited = 0;
    let mut delay = 1;
    loop {
        let pr = forge.view(&lookup, selector)?;
        let shown = pr.head_ref_oid.clone().unwrap_or_default();
        let behind = !shown.is_empty()
            && shown.bytes().all(|b| b.is_ascii_hexdigit())
            && shown != pushed
            && crate::git::is_ancestor(&target.cwd, &shown, pushed);
        if !behind {
            if shown == pushed || !target.verify_head || target.contribution.is_none() {
                return Ok(pr);
            }
            return forge.view(target, selector);
        }
        if waited >= PUSHED_HEAD_WAIT_SECONDS {
            return Err(anyhow::Error::new(PushedHeadNotShown(format!(
                "{label}: pushed {} to review {selector}, but after {PUSHED_HEAD_WAIT_SECONDS}s the host still shows {} as its head. The push succeeded; once the host shows {}, run `knit publish sync` to record the review.",
                short_sha(pushed),
                short_sha(&shown),
                short_sha(pushed)
            ))));
        }
        let pause = delay.min(PUSHED_HEAD_WAIT_SECONDS - waited);
        if !step.is_zero() {
            thread::sleep(step * pause);
        }
        waited += pause;
        delay = (delay * 2).min(PUSHED_HEAD_RECHECK_MAX);
    }
}

/// Knit could not read a review's checks, so the checks gate is open rather
/// than passed. The text says why and what to grant or set.
#[derive(Debug)]
pub struct ChecksNotRead(pub String);

impl std::fmt::Display for ChecksNotRead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "checks not read: {}", self.0)
    }
}

impl std::error::Error for ChecksNotRead {}

/// The checks gate when reading the checks failed. A [`ChecksNotRead`] needs
/// the user to grant or set something; any other failure may pass by itself.
pub(crate) fn unread_checks_gate(error: &anyhow::Error) -> Gate {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ChecksNotRead>())
    {
        Some(unread) => gates::gate(
            "checks",
            crate::model::GateState::Unknown,
            crate::model::GateActor::You,
            unread.to_string(),
        ),
        None => gates::gate(
            "checks",
            crate::model::GateState::Unknown,
            crate::model::GateActor::Host,
            "checks could not be read".to_string(),
        ),
    }
}

/// Most pages of checks Knit reads for one review before it gives up.
pub(crate) const MAX_CHECK_PAGES: u32 = 20;

/// Read numbered pages of checks; `read` returns a page's items and whether
/// another page follows. Running out of pages leaves the checks unread.
pub(crate) fn read_check_pages<T>(
    mut read: impl FnMut(u32) -> Result<(Vec<T>, bool)>,
) -> Result<Vec<T>> {
    let mut items = Vec::new();
    for page in 1..=MAX_CHECK_PAGES {
        let (found, more) = read(page)?;
        items.extend(found);
        if !more {
            return Ok(items);
        }
    }
    Err(anyhow::Error::new(ChecksNotRead(format!(
        "the host lists more than {MAX_CHECK_PAGES} pages of checks for this review, and Knit stops reading there"
    ))))
}

/// A single status/check result for a review object.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckRun {
    pub name: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub bucket: Option<String>,
    #[serde(default, alias = "link")]
    pub url: Option<String>,
}

pub struct CheckWaitSummary {
    pub status: String,
    pub runs: Vec<CheckRun>,
}

/// Where a forge operation should run.
///
/// `cwd` is a git checkout used to resolve the repository. `repo_full_name` is
/// set in artifact mode (no local feature checkout), so the adapter can target
/// the repo explicitly (e.g. `gh --repo owner/name`).
#[derive(Clone)]
pub struct PrTarget {
    /// Read-only pre-push inspection may accept the previous remote head.
    pub verify_head: bool,
    pub contribution: Option<crate::contribution::Identity>,
    pub cwd: PathBuf,
    pub repo_full_name: Option<String>,
    /// Precise portable URL, when the caller has an explicit repository identity.
    pub repo_remote: Option<String>,
}

impl PrTarget {
    pub fn checkout(cwd: impl Into<PathBuf>) -> Self {
        Self {
            contribution: None,
            repo_remote: None,
            verify_head: true,
            cwd: cwd.into(),
            repo_full_name: None,
        }
    }

    pub fn explicit(cwd: impl Into<PathBuf>, repo_full_name: impl Into<String>) -> Self {
        Self {
            contribution: None,
            repo_remote: None,
            verify_head: true,
            cwd: cwd.into(),
            repo_full_name: Some(repo_full_name.into()),
        }
    }
}

/// What a host-side branch merge did. Landing into the same environment twice
/// is a no-op, not an error, so "already contained" is an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchMergeStatus {
    Merged,
    AlreadyContained,
}

#[derive(Debug, Clone)]
pub struct ForkRepository {
    pub full_name: String,
    pub clone_url: String,
    pub ssh_url: String,
    pub existed: bool,
}

/// A code host that exposes review objects through a CLI tool.
pub trait Forge {
    fn can_push(&self, _target: &PrTarget) -> Result<Option<bool>> {
        Ok(None)
    }

    fn ensure_fork(
        &self,
        _target: &PrTarget,
        _owner: Option<&str>,
        _dry_run: bool,
    ) -> Result<ForkRepository> {
        bail!("{} forks cannot be created by Knit yet", self.id())
    }

    /// Stable provider id recorded on publications, e.g. `github`.
    fn id(&self) -> &'static str;
    /// Review object kind recorded on publications.
    fn review_kind(&self) -> &'static str;
    /// CLI binary this adapter shells out to, e.g. `gh`.
    fn cli(&self) -> &'static str;
    /// Parse the host project path (`owner/name`) from a git remote URL.
    fn repo_full_name(&self, remote: &str) -> Option<String>;

    fn find_existing(
        &self,
        target: &PrTarget,
        head: &str,
        base: &str,
    ) -> Result<Option<PullRequest>>;
    fn create(
        &self,
        target: &PrTarget,
        base: &str,
        head: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<String>;
    fn view(&self, target: &PrTarget, selector: &str) -> Result<PullRequest>;
    /// The immutable commit recorded by the host for a merged review. Never
    /// substitutes the current destination branch tip or the feature head.
    /// Returns `None` for an unmerged review or unavailable merge identity;
    /// transport and decoding failures remain errors.
    fn merged_revision(&self, target: &PrTarget, publication_url: &str) -> Result<Option<String>>;

    fn edit_body(&self, target: &PrTarget, selector: &str, body: &str) -> Result<()>;
    fn edit_title(&self, target: &PrTarget, selector: &str, title: &str) -> Result<()>;
    /// Whether this account may merge reviews into the target repository;
    /// `None` when the host does not say.
    fn can_merge(&self, _target: &PrTarget) -> Result<Option<bool>> {
        Ok(None)
    }
    /// Change the destination branch of an existing open review object.
    fn edit_base(&self, _target: &PrTarget, _selector: &str, _base: &str) -> Result<()> {
        bail!(
            "{} does not support changing an existing review object's target branch in Knit yet; publish it against the intended branch instead.",
            self.id()
        )
    }
    fn merge(
        &self,
        target: &PrTarget,
        selector: &str,
        method: &str,
        delete_branch: bool,
        match_head: Option<&str>,
    ) -> Result<()>;
    /// Merge one branch into another on the host, without a review object and
    /// without a local checkout. How a bundle reaches an environment when the
    /// caller has only the bundle artifact: the feature branch goes into the
    /// environment branch and the review stays open where it is.
    fn merge_branch(
        &self,
        _target: &PrTarget,
        _base: &str,
        _head: &str,
    ) -> Result<BranchMergeStatus> {
        bail!(
            "{} cannot merge one branch into another from a bundle artifact in Knit yet. Land this lane from a workspace with `knit land --lane`, which merges in a local checkout instead.",
            self.id()
        )
    }
    /// Whether `revert_pull_request` is implemented by the host itself.
    /// Without it, Knit reverts the merged commits in a disposable clone.
    fn native_revert(&self) -> bool {
        false
    }
    /// Open a review reverting `selector`. `branch` is the revert branch
    /// Knit asks for; a host that names the branch itself ignores it.
    fn revert_pull_request(
        &self,
        _target: &PrTarget,
        _selector: &str,
        _branch: &str,
        _title: &str,
        _body: &str,
    ) -> Result<String> {
        bail!(
            "{} does not support provider-native PR revert in Knit yet.",
            self.id()
        );
    }
    fn check_runs(
        &self,
        target: &PrTarget,
        selector: &str,
        required_only: bool,
    ) -> Result<Vec<CheckRun>>;

    /// Whether this review's mergeability may still change without anyone
    /// pushing: the host reports it is computing. Hosts without such a signal
    /// override this to treat a conflict as provisional too.
    fn mergeability_provisional(&self, pr: &PullRequest) -> bool {
        pr.mergeability_computing()
    }

    /// What still stands between an open review and its merge.
    fn gates(&self, target: &PrTarget, pr: &PullRequest) -> Result<Vec<Gate>> {
        let runs = self.check_runs(target, &pr.url, true);
        let can_merge = self.can_merge(target).ok().flatten();
        let mut gates = gates::from_review(pr, runs.as_deref().ok(), can_merge);
        if let Err(error) = &runs {
            if let Some(gate) = gates.iter_mut().find(|gate| {
                gate.kind == "checks" && gate.state == crate::model::GateState::Unknown
            }) {
                *gate = unread_checks_gate(error);
            }
        }
        Ok(gates)
    }

    /// Poll `check_runs` until checks pass, fail, or time out. Shared by all adapters.
    fn wait_for_checks(
        &self,
        target: &PrTarget,
        selector: &str,
        required_only: bool,
        timeout_seconds: u64,
        interval_seconds: u64,
    ) -> Result<CheckWaitSummary> {
        let started = Instant::now();
        let timeout = Duration::from_secs(timeout_seconds);
        let interval = Duration::from_secs(interval_seconds.max(1));

        loop {
            let runs = self
                .check_runs(target, selector, required_only)
                .with_context(|| format!("cannot land {selector} without its checks"))?;
            match checks_state(&runs) {
                ChecksState::NoChecks => {
                    return Ok(CheckWaitSummary {
                        status: "passed (no required checks)".to_string(),
                        runs,
                    })
                }
                ChecksState::Passed => {
                    return Ok(CheckWaitSummary {
                        status: "passed".to_string(),
                        runs,
                    })
                }
                ChecksState::Failed(name) => bail!("check `{name}` failed for {selector}"),
                ChecksState::Pending => {
                    if started.elapsed() >= timeout {
                        bail!("timed out waiting for checks on {selector}");
                    }
                    thread::sleep(interval);
                }
            }
        }
    }
}

/// Resolve a forge adapter from a git remote URL.
pub fn for_remote(remote: &str) -> Option<Box<dyn Forge>> {
    by_host(&remote_host(remote)?)
}

/// Resolve the forge adapter for a tracked repo, using its recorded remote.
///
/// An explicit project credential selects the adapter using metadata only.
/// Without assignments, detect known hosts and default to GitHub for other
/// remotes, preserving Knit's original `gh`-backed behavior.
pub fn for_repo(repo: &RepoEntry) -> Result<Box<dyn Forge>> {
    if crate::contribution::cross_repository(repo)? {
        crate::contribution::identity(repo, &repo.base_branch)?;
        return Ok(Box::new(github::GitHub));
    }
    if let Some(remote) = crate::contribution::destination(repo) {
        if let Some(provider) = crate::auth::provider_for_remote(&std::env::current_dir()?, remote)?
        {
            return by_id(&provider)
                .with_context(|| format!("unsupported credential provider `{provider}`"));
        }
    }
    Ok(crate::contribution::destination(repo)
        .and_then(for_remote)
        .unwrap_or_else(|| Box::new(github::GitHub)))
}

/// Resolve a forge adapter from a stored provider id.
pub fn by_id(id: &str) -> Option<Box<dyn Forge>> {
    match id {
        "github" => Some(Box::new(github::GitHub)),
        "gitlab" => Some(Box::new(gitlab::GitLab)),
        "forgejo" | "codeberg" | "gitea" => Some(Box::new(forgejo::Forgejo)),
        "bitbucket" => Some(Box::new(bitbucket::Bitbucket)),
        _ => None,
    }
}

fn by_host(host: &str) -> Option<Box<dyn Forge>> {
    let host = crate::auth::host_name(host).to_ascii_lowercase();
    if host == "github.com" || host.starts_with("github.") {
        Some(Box::new(github::GitHub))
    } else if host == "gitlab.com" || host.contains("gitlab") {
        Some(Box::new(gitlab::GitLab))
    } else if host == "codeberg.org" || host.contains("forgejo") || host.contains("gitea") {
        Some(Box::new(forgejo::Forgejo))
    } else if host == "bitbucket.org" || host.contains("bitbucket") {
        Some(Box::new(bitbucket::Bitbucket))
    } else {
        None
    }
}

/// Extract the host from common git remote URL forms (https, ssh, scp-like).
pub(crate) fn remote_host(remote: &str) -> Option<String> {
    let remote = remote.trim();
    if remote.is_empty() {
        return None;
    }
    // scp-like form: git@host:owner/repo.git
    if let Some(rest) = remote.strip_prefix("git@") {
        return rest
            .split(':')
            .next()
            .map(str::to_string)
            .filter(|host| !host.is_empty());
    }
    // scheme://[user@]host[:port]/path
    let after_scheme = remote.split("://").nth(1).unwrap_or(remote);
    let after_at = after_scheme.rsplit('@').next().unwrap_or(after_scheme);
    let host = after_at.split(['/', ':']).next()?;
    (!host.is_empty()).then(|| host.to_string())
}

/// Drops an author the host reported without a login, and blank optional
/// fields (`gh` sends `"name": ""` for accounts without a display name).
fn clean_author(author: ForgeAuthor) -> Option<ForgeAuthor> {
    let blank_to_none = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
    (!author.login.trim().is_empty()).then(|| ForgeAuthor {
        login: author.login,
        name: blank_to_none(author.name),
        avatar_url: blank_to_none(author.avatar_url),
        url: blank_to_none(author.url),
    })
}

pub fn is_review_kind(kind: &str) -> bool {
    kind == PULL_REQUEST_KIND || kind == MERGE_REQUEST_KIND
}

/// Find the recorded review publication for a repo, regardless of provider.
///
/// Knit records at most one review object per repo per bundle, so a repo id is a
/// sufficient key.
pub fn publication_for_repo<'a>(
    bundle: &'a ChangeGroup,
    repo_id: &str,
) -> Option<&'a PublicationEntry> {
    bundle
        .publications
        .iter()
        .find(|publication| publication.repo_id == repo_id && is_review_kind(&publication.kind))
}

/// Whether `sha` is a full commit id: 40 (SHA-1) or 64 (SHA-256) lowercase hex characters.
pub fn is_full_commit_id(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Insert or update the recorded review publication for a repo. Returns
/// whether the bundle actually changed: a refresh that reports exactly the
/// recorded review leaves the artifact untouched (including its timestamps),
/// so callers can skip rewriting it.
pub fn upsert_publication(
    bundle: &mut ChangeGroup,
    repo: &RepoEntry,
    forge: &dyn Forge,
    pr: &PullRequest,
) -> bool {
    let entry = PublicationEntry {
        repo_id: repo.id.clone(),
        provider: forge.id().to_string(),
        kind: forge.review_kind().to_string(),
        number: pr.number,
        url: pr.url.clone(),
        base_branch: pr
            .base_ref_name
            .clone()
            .unwrap_or_else(|| repo.base_branch.clone()),
        head_branch: pr
            .head_ref_name
            .clone()
            .or_else(|| repo.feature_branch.clone())
            .unwrap_or_default(),
        state: pr.state.clone().unwrap_or_else(|| "UNKNOWN".to_string()),
        title: pr.title.clone(),
        head_sha: pr.head_ref_oid.clone().filter(|sha| is_full_commit_id(sha)),
        author: pr.author.clone().and_then(clean_author),
        applied: None,
        gates: None,
        checks: None,
        updated_at: now_iso(),
    };

    if let Some(existing) = bundle
        .publications
        .iter_mut()
        .find(|publication| publication.repo_id == repo.id && is_review_kind(&publication.kind))
    {
        let mut entry = entry;
        // A host answer without the author (an older adapter path, a
        // trimmed response) keeps the one already recorded.
        if entry.author.is_none() && existing.number == entry.number {
            entry.author = existing.author.clone();
        }
        if entry.head_sha.is_none() && existing.number == entry.number {
            entry.head_sha = existing.head_sha.clone();
        }
        if existing.number == entry.number {
            entry.applied = existing.applied.clone();
            entry.gates = existing.gates.clone();
            entry.checks = existing.checks.clone();
        }
        let unchanged = existing.provider == entry.provider
            && existing.kind == entry.kind
            && existing.number == entry.number
            && existing.url == entry.url
            && existing.base_branch == entry.base_branch
            && existing.head_branch == entry.head_branch
            && existing.state == entry.state
            && existing.title == entry.title
            && existing.head_sha == entry.head_sha
            && existing.author == entry.author;
        if unchanged {
            return false;
        }
        *existing = entry;
    } else {
        bundle.publications.push(entry);
    }
    bundle.updated_at = now_iso();
    true
}

/// Record a review's gates. An empty list clears them; unchanged gates keep
/// their timestamp. Returns whether the bundle changed.
pub fn record_gates(bundle: &mut ChangeGroup, repo_id: &str, items: Vec<Gate>) -> bool {
    let Some(publication) = bundle
        .publications
        .iter_mut()
        .find(|publication| publication.repo_id == repo_id && is_review_kind(&publication.kind))
    else {
        return false;
    };
    let next = (!items.is_empty()).then(|| ReviewGates {
        updated_at: now_iso(),
        items,
    });
    if publication.gates.as_ref().map(|g| &g.items) == next.as_ref().map(|g| &g.items) {
        return false;
    }
    publication.gates = next;
    bundle.updated_at = now_iso();
    true
}

/// Record a review's check runs. An empty list clears them; unchanged runs
/// keep their timestamp. Returns whether the bundle changed.
pub fn record_checks(bundle: &mut ChangeGroup, repo_id: &str, runs: &[CheckRun]) -> bool {
    let Some(publication) = bundle
        .publications
        .iter_mut()
        .find(|publication| publication.repo_id == repo_id && is_review_kind(&publication.kind))
    else {
        return false;
    };
    let items: Vec<CheckRecord> = runs
        .iter()
        .map(|run| CheckRecord {
            name: run.name.clone(),
            state: check_record_state(run).to_string(),
            url: run.url.clone(),
        })
        .collect();
    let next = (!items.is_empty()).then(|| ReviewChecks {
        updated_at: now_iso(),
        items,
    });
    if publication.checks.as_ref().map(|c| &c.items) == next.as_ref().map(|c| &c.items) {
        return false;
    }
    publication.checks = next;
    bundle.updated_at = now_iso();
    true
}

fn check_record_state(run: &CheckRun) -> &'static str {
    match (run.bucket.as_deref(), run.state.as_deref()) {
        (Some("skipping"), _) | (_, Some("SKIPPED")) => "skipped",
        (Some("cancel"), _) | (_, Some("CANCELLED")) => "cancelled",
        _ => match gates::check_outcome(run) {
            gates::CheckOutcome::Passed => "success",
            gates::CheckOutcome::Failed => "failure",
            gates::CheckOutcome::Pending => "pending",
        },
    }
}

pub fn pr_number_from_url(url: &str) -> Option<u64> {
    url.rsplit('/').next()?.parse().ok()
}

pub(crate) enum ChecksState {
    NoChecks,
    Passed,
    Pending,
    Failed(String),
}

pub(crate) fn checks_state(runs: &[CheckRun]) -> ChecksState {
    if runs.is_empty() {
        return ChecksState::NoChecks;
    }
    let mut has_pending = false;
    for run in runs {
        let bucket = run.bucket.as_deref().unwrap_or("");
        let state = run.state.as_deref().unwrap_or("");
        if matches!(bucket, "fail" | "cancel") || matches!(state, "FAILURE" | "CANCELLED") {
            return ChecksState::Failed(run.name.clone());
        }
        if !matches!(bucket, "pass" | "skipping") && !matches!(state, "SUCCESS" | "SKIPPED") {
            has_pending = true;
        }
    }
    if has_pending {
        ChecksState::Pending
    } else {
        ChecksState::Passed
    }
}

/// Resolve the actual operation target, including artifact-mode repositories.
/// An explicit repository must never inherit the checkout origin's binding.
pub(crate) fn target_credential(
    target: &PrTarget,
    provider: &str,
) -> Result<Option<crate::auth::ResolvedCredential>> {
    if provider == "github" {
        let repository = match (&target.repo_full_name, &target.repo_remote) {
            (Some(name), _) => Some(name.clone()),
            (None, Some(remote)) => match crate::auth::remote_target(remote)? {
                (host, path) if host == "github.com" => Some(path),
                _ => None,
            },
            (None, None) => None,
        };
        if let Some(credential) = repository
            .as_deref()
            .and_then(crate::auth::github_account_credential)
        {
            return Ok(Some(credential));
        }
    }
    let credential = if let Some(remote) = &target.repo_remote {
        let (_, path) = crate::auth::remote_target(remote)?;
        if target
            .repo_full_name
            .as_deref()
            .is_none_or(|name| !name.eq_ignore_ascii_case(&path))
        {
            bail!("Explicit forge repository disagrees with its credential URL");
        }
        crate::auth::resolve(&target.cwd, Some(remote))?
    } else {
        match &target.repo_full_name {
            Some(repo) => crate::auth::resolve_repository(&target.cwd, provider, repo)?,
            None => crate::auth::resolve(&target.cwd, None)?,
        }
    };
    if let Some(credential) = &credential {
        if credential.provider != provider {
            bail!(
                "credential `{}` is for {}, but this operation uses {provider}",
                credential.name,
                credential.provider
            );
        }
    }
    Ok(credential)
}

/// The hint under a 401/403 from a forge API: the saved credential that was
/// sent, by name, or else the environment variables Knit read the token from.
pub(crate) fn rejected_token_hint(
    credential: Option<&crate::auth::ResolvedCredential>,
    variables: &str,
) -> String {
    match credential {
        Some(credential) => format!(
            "Hint: {} rejected the saved credential `{}`. Replace its token with `knit auth add {} --provider {} --host {} --replace`.",
            credential.host, credential.name, credential.name, credential.provider, credential.host
        ),
        None => format!(
            "Hint: the token in {variables} was rejected. Set it to a token that can access this repository."
        ),
    }
}

/// Bound secrets only go to the expected API origin: the credential's host and
/// port, over HTTPS unless resolution permitted plain HTTP for that origin.
/// Environment API overrides remain supported for legacy authentication, but
/// cannot redirect a project's saved token to another server.
pub(crate) fn bound_api_base(credential: &crate::auth::ResolvedCredential) -> Result<String> {
    let host = &credential.host;
    let scheme = credential.scheme();
    let base = match credential.provider.as_str() {
        "github" if host == "github.com" => "https://api.github.com".to_string(),
        "github" => format!("{scheme}://{host}/api/v3"),
        "gitlab" => format!("{scheme}://{host}/api/v4"),
        "bitbucket" if host == "bitbucket.org" => "https://api.bitbucket.org/2.0".to_string(),
        "bitbucket" => {
            bail!("project credentials currently support Bitbucket Cloud (bitbucket.org)")
        }
        "forgejo" => format!("{scheme}://{host}/api/v1"),
        provider => bail!("unsupported credential provider `{provider}`"),
    };
    let parsed = url::Url::parse(&base).context("invalid credential API host")?;
    let expected = match (credential.provider.as_str(), host.as_str()) {
        ("github", "github.com") => "api.github.com".to_string(),
        ("bitbucket", "bitbucket.org") => "api.bitbucket.org".to_string(),
        _ => host.clone(),
    };
    let actual = match (parsed.host_str(), parsed.port()) {
        (Some(name), Some(port)) => format!("{name}:{port}"),
        (Some(name), None) => name.to_string(),
        (None, _) => String::new(),
    };
    if actual != expected || !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("invalid credential API host");
    }
    Ok(base)
}

/// The API base of the forge serving `remote`, keeping its port and scheme.
/// Every API call carries a token, so a plain-HTTP base must pass the same
/// transport rule as saved credentials.
pub(crate) fn remote_api_base(remote: &str, path: &str) -> Result<String> {
    let origin = crate::auth::remote_origin(remote)?;
    if origin.scheme == "http" {
        crate::auth::ensure_token_transport(&crate::auth::load()?, &origin)?;
    }
    Ok(format!("{}{path}", origin.base_url()))
}

fn configure_cli_credential(
    command: &mut Command,
    bin: &str,
    credential: &crate::auth::ResolvedCredential,
) -> Result<()> {
    match bin {
        "gh" => {
            command
                .env("GH_HOST", &credential.host)
                .env_remove("GH_TOKEN")
                .env_remove("GITHUB_TOKEN")
                .env_remove("GH_ENTERPRISE_TOKEN")
                .env_remove("GITHUB_ENTERPRISE_TOKEN")
                .env_remove("GH_REPO");
            if credential.host == "github.com" || credential.host.ends_with(".ghe.com") {
                command
                    .env("GH_TOKEN", &credential.token)
                    .env("GITHUB_TOKEN", &credential.token);
            } else {
                command
                    .env("GH_ENTERPRISE_TOKEN", &credential.token)
                    .env("GITHUB_ENTERPRISE_TOKEN", &credential.token);
            }
        }
        "glab" => {
            let scheme = credential.scheme();
            command
                .env("GITLAB_HOST", &credential.host)
                .env("GL_HOST", &credential.host)
                .env("GITLAB_TOKEN", &credential.token)
                .env("GLAB_TOKEN", &credential.token)
                .env("OAUTH_TOKEN", &credential.token)
                .env("GITLAB_API_HOST", &credential.host)
                .env("GLAB_API_PROTOCOL", scheme)
                .env("API_PROTOCOL", scheme)
                .env_remove("GITLAB_REPO")
                .env_remove("GITLAB_GROUP")
                .env_remove("GLAB_REPO");
        }
        _ => bail!("project credentials require the native API for `{bin}`"),
    }
    Ok(())
}

/// Run a forge CLI and capture stdout, returning a helpful error when the tool
/// is missing or exits non-zero.
///
/// For `gh`, an invalid `GITHUB_TOKEN` or `GH_TOKEN` in the environment overrides
/// `gh auth login`. When a host-token call fails with an auth error, Knit retries
/// once without those variables so interactive credentials can succeed. Explicit
/// project credentials never take this fallback path.
///
/// Calls that fail because the host was momentarily unavailable are retried
/// with backoff; see [`crate::retry`] for what counts as transient.
pub(crate) fn cli_output<I, S>(
    bin: &str,
    target: &PrTarget,
    args: I,
    stdin: Option<&str>,
) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect::<Vec<_>>();

    let provider = match bin {
        "gh" => "github",
        "glab" => "gitlab",
        "tea" => "forgejo",
        _ => bail!("unsupported forge CLI `{bin}`"),
    };
    let credential = target_credential(target, provider)?;
    if matches!(bin, "gh" | "glab") && args.first().is_some_and(|arg| arg == "api") {
        let host = credential
            .as_ref()
            .map(|value| value.host.clone())
            .or(target
                .repo_remote
                .as_deref()
                .map(crate::auth::remote_target)
                .transpose()?
                .map(|(host, _)| host));
        if let Some(host) = host {
            args.push(OsString::from("--hostname"));
            args.push(OsString::from(host));
        }
    }
    if let Some(credential) = &credential {
        if (bin == "gh" && args.first().is_some_and(|arg| arg == "pr"))
            || (bin == "glab" && args.first().is_some_and(|arg| arg == "mr"))
        {
            let repository = if let Some(repository) = &target.repo_full_name {
                repository.clone()
            } else {
                // Use origin, as credential resolution does. Forge CLIs may
                // otherwise choose an upstream remote in a fork checkout.
                let output = crate::git::git_command(&target.cwd)
                    .args(["remote", "get-url", "origin"])
                    .output()
                    .context("Cannot inspect origin for the assigned forge target")?;
                if !output.status.success() {
                    bail!("Cannot resolve origin for the assigned forge target");
                }
                let remote = std::str::from_utf8(&output.stdout)
                    .context("Repository origin is not UTF-8")?;
                let (host, repository) = crate::auth::remote_target(remote.trim())?;
                if host != credential.host {
                    bail!("Repository origin changed after credential resolution");
                }
                repository
            };
            let repository = if bin == "gh" {
                format!("{}/{repository}", credential.host)
            } else {
                format!("{}://{}/{repository}", credential.scheme(), credential.host)
            };
            if let Some(index) = args.iter().position(|arg| arg == "--repo") {
                let value = args
                    .get_mut(index + 1)
                    .context("Missing forge repository argument")?;
                *value = OsString::from(repository);
            } else {
                args.push(OsString::from("--repo"));
                args.push(OsString::from(repository));
            }
        }
    }

    // Forge CLIs are the single door to every code host Knit talks to, so
    // this is where a host that is briefly unavailable (5xx, a rate limit, a
    // dropped connection) is given another chance. Anything the host actually
    // decided — bad credentials, a missing repo, a rejected payload — is
    // returned on the first attempt.
    let call = CliCall::new(bin, target, &args)?;
    crate::retry::retry_transient(
        &cli_action_label(bin, &args),
        crate::retry::FORGE_ATTEMPTS,
        |error| match error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ForgeCliTimeout>())
        {
            Some(timeout) if timeout.writes => crate::retry::Retryable::No,
            Some(_) => crate::retry::Retryable::Yes {
                reason: "a timeout".to_string(),
                retry_after: None,
            },
            None => crate::retry::classify_forge(error),
        },
        || cli_output_once(bin, &target.cwd, &args, stdin, credential.as_ref(), &call),
    )
}

/// The default deadline for one forge CLI call; merges get longer because
/// hosts may run merge checks synchronously.
const FORGE_CLI_TIMEOUT_SECONDS: u64 = 120;
const FORGE_CLI_MERGE_TIMEOUT_SECONDS: u64 = 600;

/// How one forge CLI call is named in errors and how long it may run.
struct CliCall {
    action: String,
    repository: String,
    writes: bool,
    timeout: Duration,
}

impl CliCall {
    fn new(bin: &str, target: &PrTarget, args: &[OsString]) -> Result<Self> {
        let words: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        let api = words.first().is_some_and(|word| word == "api");
        let flag_value = |names: &[&str]| {
            words
                .iter()
                .position(|word| names.contains(&word.as_str()))
                .and_then(|at| words.get(at + 1))
        };
        let endpoint = api
            .then(|| {
                let mut rest = words.iter().skip(1);
                while let Some(word) = rest.next() {
                    if word.starts_with('-') {
                        if !word.contains('=') {
                            rest.next();
                        }
                        continue;
                    }
                    return Some(word.split('?').next().unwrap_or(word).to_string());
                }
                None
            })
            .flatten();
        let writes = if api {
            match flag_value(&["--method", "-X"]) {
                Some(method) => !method.eq_ignore_ascii_case("GET"),
                None => words.iter().any(|word| {
                    matches!(
                        word.as_str(),
                        "--input" | "-f" | "-F" | "--field" | "--raw-field"
                    )
                }),
            }
        } else {
            !matches!(
                words.get(1).map(String::as_str),
                Some("list" | "view" | "checks" | "status" | "diff")
            )
        };
        let merge = if api {
            endpoint
                .as_deref()
                .is_some_and(|endpoint| endpoint.ends_with("/merge"))
        } else {
            words.get(1).is_some_and(|word| word == "merge")
        };
        let action = match &endpoint {
            Some(endpoint) => format!("{bin} api {endpoint}"),
            None => cli_action_label(bin, args),
        };
        let repository = flag_value(&["--repo", "-R"])
            .cloned()
            .or_else(|| target.repo_full_name.clone())
            .unwrap_or_else(|| target.cwd.display().to_string());
        let seconds = crate::parallel::env_number(
            "KNIT_FORGE_CLI_TIMEOUT",
            if merge {
                FORGE_CLI_MERGE_TIMEOUT_SECONDS
            } else {
                FORGE_CLI_TIMEOUT_SECONDS
            },
            false,
        )?;
        Ok(Self {
            action,
            repository,
            writes,
            timeout: Duration::from_secs(seconds),
        })
    }
}

/// A forge CLI call that ran past its deadline and was stopped.
#[derive(Debug)]
pub struct ForgeCliTimeout {
    pub action: String,
    pub repository: String,
    pub seconds: u64,
    pub writes: bool,
}

impl std::fmt::Display for ForgeCliTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "`{}` for {} timed out after {}s and was stopped.",
            self.action, self.repository, self.seconds
        )?;
        if self.writes {
            formatter.write_str(" The host may still have applied it; running the same knit command again picks up what the host made instead of repeating it.")?;
        }
        formatter.write_str(" Set KNIT_FORGE_CLI_TIMEOUT=<seconds> to allow slower calls.")
    }
}

impl std::error::Error for ForgeCliTimeout {}

/// Whether a forge write was stopped at its deadline, so the host may have
/// applied it without Knit hearing back.
pub(crate) fn is_write_timeout(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<ForgeCliTimeout>())
        .any(|timeout| timeout.writes)
}

/// A create failed. When the failure may have come after the host stored the
/// review (a retry told it already exists, or a write stopped at its
/// deadline), return the review found for `head` into `base`; otherwise the
/// original error.
pub(crate) fn adopt_after_failed_create(
    forge: &dyn Forge,
    target: &PrTarget,
    head: &str,
    base: &str,
    error: anyhow::Error,
) -> Result<PullRequest> {
    if is_existing_review_error(&error) || is_write_timeout(&error) {
        if let Ok(Some(existing)) = forge.find_existing(target, head, base) {
            return Ok(existing);
        }
    }
    Err(error)
}

/// How a retried forge call names itself in the streamed retry line:
/// `gh pr create`, `glab mr list`, `gh api`.
fn cli_action_label(bin: &str, args: &[OsString]) -> String {
    let words = args
        .iter()
        .map(|arg| arg.to_string_lossy().to_string())
        .take_while(|arg| !arg.starts_with('-'))
        .take(2)
        .collect::<Vec<_>>();
    if words.is_empty() {
        bin.to_string()
    } else {
        format!("{bin} {}", words.join(" "))
    }
}

fn cli_output_once(
    bin: &str,
    cwd: &Path,
    args: &[OsString],
    stdin: Option<&str>,
    credential: Option<&crate::auth::ResolvedCredential>,
    call: &CliCall,
) -> Result<String> {
    match run_cli_output(bin, cwd, args, stdin, false, credential, call) {
        Ok(output) => Ok(output),
        Err(first) if credential.is_none() && should_retry_gh_without_env_token(bin, &first) => {
            match run_cli_output(bin, cwd, args, stdin, true, None, call) {
                Ok(output) => {
                    warn_gh_env_token_override();
                    Ok(output)
                }
                Err(retry) => Err(enhance_gh_auth_error(retry)),
            }
        }
        Err(err) => Err(if let Some(credential) = credential {
            anyhow::anyhow!("{err:#}\nProject credential: `{}`. Update its token or project assignment with `knit project auth`.", credential.name)
        } else if bin == "gh" {
            enhance_gh_auth_error(err)
        } else {
            err
        }),
    }
}

/// Spawn a forge CLI by name. On Windows, `Command::new` resolves `.exe` only,
/// missing `.cmd`/`.bat` shims (common for npm- or scoop-installed CLIs) — and
/// probing extensions globally would let a real `gh.exe` late in PATH shadow a
/// `gh.cmd` early in PATH. Resolve PATH ourselves so directory order wins.
/// Prefer a native executable, but also support extensionless shell scripts
/// through Git for Windows' `sh`; unlike batch shims, that path preserves
/// multiline PR bodies as a single argument.
fn forge_cli_command(bin: &str) -> Command {
    #[cfg(windows)]
    {
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let executable = dir.join(format!("{bin}.exe"));
                if executable.is_file() {
                    return Command::new(executable);
                }
                let shell_script = dir.join(bin);
                if shell_script.is_file() {
                    let mut command = Command::new("sh");
                    command.arg(shell_script);
                    return command;
                }
                for extension in ["cmd", "bat"] {
                    let shim = dir.join(format!("{bin}.{extension}"));
                    if shim.is_file() {
                        return Command::new(shim);
                    }
                }
            }
        }
    }
    Command::new(bin)
}

fn run_cli_output(
    bin: &str,
    cwd: &Path,
    args: &[OsString],
    stdin: Option<&str>,
    strip_host_tokens: bool,
    credential: Option<&crate::auth::ResolvedCredential>,
    call: &CliCall,
) -> Result<String> {
    use crate::commands::land::process as children;
    use std::io::Read;

    let mut command = forge_cli_command(bin);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own group lets a timeout or Ctrl-C stop everything the CLI started.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    if bin == "gh" {
        command
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1");
        if strip_host_tokens {
            command.env_remove("GH_TOKEN").env_remove("GITHUB_TOKEN");
        }
    }
    if let Some(credential) = credential {
        configure_cli_credential(&mut command, bin, credential)?;
    }
    children::ensure_cancellation_handler()?;
    let mut child = command
        .spawn()
        .with_context(|| {
            format!(
                "failed to run `{bin} {}` in {}. Install and authenticate `{bin}` to use this Knit code host provider.",
                display_args(args),
                cwd.display()
            )
        })?;
    let registered = children::ActiveChild::register(child.id());

    let writer = stdin.map(|input| {
        let pipe = child.stdin.take();
        let input = input.to_string();
        thread::spawn(move || -> std::io::Result<()> {
            if let Some(mut pipe) = pipe {
                pipe.write_all(input.as_bytes())?;
            }
            Ok(())
        })
    });
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buffer);
            }
            buffer
        })
    };
    let stdout_reader = drain(
        child
            .stdout
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    );
    let stderr_reader = drain(
        child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    );

    let deadline = Instant::now() + call.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = children::terminate_process_tree(&mut child);
                #[cfg(unix)]
                // SAFETY: the child leads its own process group, so the
                // negative id signals only what this call started.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.wait();
                drop(registered);
                // A grandchild that escaped the group could hold the pipes
                // open, so the readers are left to finish on their own.
                return Err(anyhow::Error::new(ForgeCliTimeout {
                    action: call.action.clone(),
                    repository: call.repository.clone(),
                    seconds: call.timeout.as_secs(),
                    writes: call.writes,
                }));
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error)
                    .with_context(|| format!("failed to wait for `{bin} {}`", display_args(args)));
            }
        }
    };
    drop(registered);
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let written = writer.map(|writer| {
        writer
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("stdin writer panicked")))
    });

    if status.success() {
        if let Some(Err(error)) = written {
            return Err(error).with_context(|| format!("failed to write input to `{bin}`"));
        }
        return Ok(String::from_utf8_lossy(&stdout).trim_end().to_string());
    }

    let stderr = String::from_utf8_lossy(&stderr);
    let stdout = String::from_utf8_lossy(&stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    bail!(
        "{bin} {} failed in {}: {}",
        display_args(args),
        cwd.display(),
        credential
            .map(|credential| credential.redact(detail))
            .unwrap_or_else(|| detail.to_string())
    );
}

fn gh_env_token_vars() -> Vec<&'static str> {
    let mut vars = Vec::new();
    if std::env::var_os("GH_TOKEN").is_some_and(|value| !value.is_empty()) {
        vars.push("GH_TOKEN");
    }
    if std::env::var_os("GITHUB_TOKEN").is_some_and(|value| !value.is_empty()) {
        vars.push("GITHUB_TOKEN");
    }
    vars
}

fn should_retry_gh_without_env_token(bin: &str, err: &anyhow::Error) -> bool {
    bin == "gh" && !gh_env_token_vars().is_empty() && looks_like_gh_auth_failure(&err.to_string())
}

/// Whether a failed review creation means "this review already exists".
///
/// A create that is retried after a lost reply hits this: the first attempt
/// did reach the host. Publishing then adopts the existing review instead of
/// reporting a failure for work that succeeded.
pub(crate) fn is_existing_review_error(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    message.contains("already exists")
        || message.contains("a pull request for these commits already exists")
}

fn looks_like_gh_auth_failure(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    mentions_http_status(&lower, "401")
        || lower.contains("bad credentials")
        || lower.contains("authentication failed")
        || lower.contains("not authenticated")
        || (mentions_http_status(&lower, "403") && lower.contains("denied"))
}

/// Whether `detail` mentions `status` as a standalone number — `HTTP 401:` —
/// rather than as part of something else. Forge CLI errors echo the failing
/// command, so a review URL ending in `/pull/401`, a commit sha, or a larger
/// number must not read as an authentication failure.
fn mentions_http_status(lower: &str, status: &str) -> bool {
    lower.match_indices(status).any(|(start, _)| {
        let before = lower[..start].chars().next_back();
        let after = lower[start + status.len()..].chars().next();
        let is_boundary = |c: Option<char>| {
            c.is_none_or(|c| {
                !(c.is_ascii_alphanumeric() || matches!(c, '/' | '#' | '.' | '-' | '_'))
            })
        };
        is_boundary(before) && is_boundary(after)
    })
}

/// Whether `err` looks like a host rejecting our credentials — or Knit having
/// none to offer — regardless of which forge produced it: gh-style failures,
/// raw HTTP 401/403 responses, each adapter's missing-token message, and
/// `tea` with no logged-in Forgejo host.
pub(crate) fn is_likely_host_auth_failure(err: &anyhow::Error) -> bool {
    let detail = format!("{err:#}").to_ascii_lowercase();
    looks_like_gh_auth_failure(&detail)
        || detail.contains("authentication requires")
        || detail.contains("api access requires")
        || detail.contains("no available login")
        || detail.contains("unauthorized")
}

fn enhance_gh_auth_error(err: anyhow::Error) -> anyhow::Error {
    let vars = gh_env_token_vars();
    if vars.is_empty() || !looks_like_gh_auth_failure(&err.to_string()) {
        return err;
    }
    let names = vars.join(" and ");
    anyhow::anyhow!(
        "{err:#}\nHint: `{names}` override `gh auth login`. Run `unset GH_TOKEN GITHUB_TOKEN`, then `gh auth login -h github.com`, or fix the token value."
    )
}

static GH_ENV_TOKEN_WARNING: Once = Once::new();

fn warn_gh_env_token_override() {
    GH_ENV_TOKEN_WARNING.call_once(|| {
        let vars = gh_env_token_vars().join(" and ");
        eprintln!(
            "{}",
            out::warn(format!(
                "Ignored invalid {vars} for `gh`; retried with `gh auth login` credentials. Unset {vars} in your shell profile to avoid this."
            ))
        );
    });
}

/// Build CLI args, optionally suffixed with a `<repo_flag> <full_name>` pair.
pub(crate) fn repo_scoped_args(
    target: &PrTarget,
    repo_flag: &str,
    args: Vec<OsString>,
) -> Vec<OsString> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend(args);
    if let Some(full_name) = &target.repo_full_name {
        full.push(OsString::from(repo_flag));
        full.push(OsString::from(full_name));
    }
    full
}

pub(crate) fn parse_pr_url(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .rev()
        .find(|token| token.starts_with("https://") || token.starts_with("http://"))
        .map(|token| token.trim_matches(|ch| ch == '"' || ch == '\'').to_string())
}

fn display_args(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_saved_credential_is_named_with_the_command_that_replaces_it() {
        let credential = crate::auth::ResolvedCredential {
            name: "work-gitlab".to_string(),
            provider: "gitlab".to_string(),
            host: "gitlab.example.test".to_string(),
            username: String::new(),
            token_type: None,
            token: "secret".to_string(),
            plain_http: false,
        };
        let hint = rejected_token_hint(Some(&credential), "KNIT_GITLAB_TOKEN or GITLAB_TOKEN");
        assert!(hint.contains("saved credential `work-gitlab`"), "{hint}");
        assert!(
            hint.contains(
                "knit auth add work-gitlab --provider gitlab --host gitlab.example.test --replace"
            ),
            "{hint}"
        );
        assert!(!hint.contains("GITLAB_TOKEN"), "{hint}");
        let hint = rejected_token_hint(None, "KNIT_GITLAB_TOKEN or GITLAB_TOKEN");
        assert!(hint.contains("KNIT_GITLAB_TOKEN or GITLAB_TOKEN"), "{hint}");
    }

    #[test]
    fn forge_cli_calls_are_classified_as_reads_or_writes() {
        let target = PrTarget::explicit(".", "acme/backend");
        let call = |bin: &str, args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            CliCall::new(bin, &target, &args).unwrap()
        };
        let list = call("gh", &["pr", "list", "--head", "knit/x"]);
        assert!(!list.writes);
        assert_eq!(list.timeout, Duration::from_secs(FORGE_CLI_TIMEOUT_SECONDS));
        assert_eq!(list.repository, "acme/backend");
        assert!(call("gh", &["pr", "create", "--title", "t"]).writes);
        let merge = call("gh", &["pr", "merge", "7", "--merge"]);
        assert!(merge.writes);
        assert_eq!(
            merge.timeout,
            Duration::from_secs(FORGE_CLI_MERGE_TIMEOUT_SECONDS)
        );
        let get = call(
            "glab",
            &[
                "api",
                "--method",
                "GET",
                "projects/1/merge_requests?state=all",
            ],
        );
        assert!(!get.writes);
        assert_eq!(get.action, "glab api projects/1/merge_requests");
        let put = call(
            "gh",
            &[
                "api",
                "--method",
                "PUT",
                "repos/acme/backend/pulls/7/merge",
                "--input",
                "-",
            ],
        );
        assert!(put.writes);
        assert_eq!(
            put.timeout,
            Duration::from_secs(FORGE_CLI_MERGE_TIMEOUT_SECONDS)
        );
        assert!(
            !call(
                "tea",
                &["api", "--method", "GET", "--login", "work", "version"]
            )
            .writes
        );
    }

    fn publication_bundle() -> (ChangeGroup, RepoEntry) {
        let bundle: ChangeGroup = serde_json::from_value(serde_json::json!({
            "schemaVersion": "knit.bundle.v1",
            "kind": "change-group",
            "id": "b",
            "title": "b",
            "createdAt": "2026-05-05T00:00:00.000Z",
            "updatedAt": "2026-05-05T00:00:00.000Z",
            "repos": [],
            "commitGroups": []
        }))
        .unwrap();
        let repo: RepoEntry = serde_json::from_value(serde_json::json!({
            "id": "backend",
            "path": "backend",
            "remote": null,
            "baseBranch": "main",
            "featureBranch": "knit/b",
            "worktreePath": null
        }))
        .unwrap();
        (bundle, repo)
    }

    fn pr_with_author(author: Option<ForgeAuthor>) -> PullRequest {
        let mut pr: PullRequest = serde_json::from_value(serde_json::json!({
            "number": 9,
            "url": "https://github.com/acme/backend/pull/9",
            "state": "OPEN"
        }))
        .unwrap();
        pr.author = author;
        pr
    }

    #[test]
    fn publication_records_the_host_author_and_keeps_it_when_a_refresh_omits_it() {
        let (mut bundle, repo) = publication_bundle();
        let forge = github::GitHub;
        let dana = ForgeAuthor {
            login: "dana".into(),
            name: Some(" ".into()),
            avatar_url: Some("https://github.com/dana.png".into()),
            url: None,
        };

        assert!(upsert_publication(
            &mut bundle,
            &repo,
            &forge,
            &pr_with_author(Some(dana))
        ));
        let recorded = bundle.publications[0].author.clone().expect("author");
        assert_eq!(recorded.login, "dana");
        assert_eq!(recorded.name, None, "blank names are dropped");

        assert!(!upsert_publication(
            &mut bundle,
            &repo,
            &forge,
            &pr_with_author(None)
        ));
        assert_eq!(bundle.publications[0].author, Some(recorded));

        let json = serde_json::to_value(&bundle.publications[0]).unwrap();
        assert_eq!(json["author"]["login"], "dana");
        assert_eq!(json["author"]["avatarUrl"], "https://github.com/dana.png");
    }

    #[test]
    fn publication_records_the_head_commit_and_keeps_it_when_a_refresh_omits_it() {
        let (mut bundle, repo) = publication_bundle();
        let forge = github::GitHub;
        let with_head = |head: Option<&str>| {
            let mut pr = pr_with_author(None);
            pr.head_ref_oid = head.map(str::to_string);
            pr
        };

        assert!(upsert_publication(
            &mut bundle,
            &repo,
            &forge,
            &with_head(Some(""))
        ));
        assert_eq!(bundle.publications[0].head_sha, None);
        let json = serde_json::to_value(&bundle.publications[0]).unwrap();
        assert!(
            json.get("headSha").is_none(),
            "unknown heads are not written"
        );

        assert!(upsert_publication(
            &mut bundle,
            &repo,
            &forge,
            &with_head(Some("1111111111111111111111111111111111111111"))
        ));
        assert!(!upsert_publication(
            &mut bundle,
            &repo,
            &forge,
            &with_head(None)
        ));
        assert_eq!(
            bundle.publications[0].head_sha.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );

        assert!(upsert_publication(
            &mut bundle,
            &repo,
            &forge,
            &with_head(Some("2222222222222222222222222222222222222222"))
        ));
        let json = serde_json::to_value(&bundle.publications[0]).unwrap();
        assert_eq!(json["headSha"], "2222222222222222222222222222222222222222");
    }

    #[test]
    fn only_full_lowercase_commit_ids_are_recorded_as_the_review_head() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        let sha256 = "0123456789abcdef".repeat(4);
        assert!(is_full_commit_id(sha1));
        assert!(is_full_commit_id(&sha256));
        for invalid in [
            "",
            "deadbeefcafe",
            &sha1[..39],
            &format!("{sha1}0"),
            &sha1.to_uppercase(),
            &format!(" {}", &sha1[1..]),
            "g123456789abcdef0123456789abcdef01234567",
        ] {
            assert!(!is_full_commit_id(invalid), "{invalid:?}");
        }

        let (mut bundle, repo) = publication_bundle();
        let forge = github::GitHub;
        let with_head = |head: &str| {
            let mut pr = pr_with_author(None);
            pr.head_ref_oid = Some(head.to_string());
            pr
        };
        upsert_publication(&mut bundle, &repo, &forge, &with_head(sha1));
        for invalid in ["deadbeefcafe", "not a commit", &sha1.to_uppercase()] {
            upsert_publication(&mut bundle, &repo, &forge, &with_head(invalid));
            assert_eq!(bundle.publications[0].head_sha.as_deref(), Some(sha1));
        }
        upsert_publication(&mut bundle, &repo, &forge, &with_head(&sha256));
        assert_eq!(
            bundle.publications[0].head_sha.as_deref(),
            Some(sha256.as_str())
        );
    }

    fn credential(provider: &str, host: &str, token: &str) -> crate::auth::ResolvedCredential {
        crate::auth::ResolvedCredential {
            name: "test".into(),
            provider: provider.into(),
            host: host.into(),
            username: String::new(),
            token_type: None,
            token: token.into(),
            plain_http: false,
        }
    }

    #[test]
    fn bound_api_destinations_follow_credential_hosts() {
        for (provider, host, expected) in [
            ("github", "github.com", "https://api.github.com"),
            (
                "github",
                "github.example.test",
                "https://github.example.test/api/v3",
            ),
            (
                "gitlab",
                "gitlab.example.test",
                "https://gitlab.example.test/api/v4",
            ),
            (
                "bitbucket",
                "bitbucket.org",
                "https://api.bitbucket.org/2.0",
            ),
            (
                "forgejo",
                "forgejo.example.test",
                "https://forgejo.example.test/api/v1",
            ),
        ] {
            assert_eq!(
                bound_api_base(&credential(provider, host, "secret")).unwrap(),
                expected
            );
        }
        assert!(bound_api_base(&credential("github", "github.com@evil.test", "secret")).is_err());
    }

    #[test]
    fn bound_api_destinations_keep_ports_and_permitted_plain_http() {
        for (provider, host, plain_http, expected) in [
            (
                "github",
                "github.example.test:8443",
                false,
                "https://github.example.test:8443/api/v3",
            ),
            (
                "gitlab",
                "gitlab.company.test:8443",
                false,
                "https://gitlab.company.test:8443/api/v4",
            ),
            (
                "forgejo",
                "forgejo.example.internal:3000",
                true,
                "http://forgejo.example.internal:3000/api/v1",
            ),
            ("forgejo", "[::1]:3000", true, "http://[::1]:3000/api/v1"),
            ("github", "github.com", true, "https://api.github.com"),
        ] {
            let mut value = credential(provider, host, "secret");
            value.plain_http = plain_http;
            assert_eq!(bound_api_base(&value).unwrap(), expected);
        }
        for host in [
            "gitlab.company.test:8443@evil.test",
            "gitlab.company.test:8443/evil",
            "gitlab.company.test:443",
        ] {
            assert!(
                bound_api_base(&credential("gitlab", host, "secret")).is_err(),
                "{host}"
            );
        }
    }

    #[test]
    fn remote_api_bases_follow_the_remote_origin() {
        for (remote, path, expected) in [
            (
                "https://gitlab.company.test:8443/group/repo.git",
                "/api/v4",
                "https://gitlab.company.test:8443/api/v4",
            ),
            (
                "ssh://git@forgejo.company.test:2222/org/repo.git",
                "/api/v1",
                "https://forgejo.company.test/api/v1",
            ),
            (
                "http://127.0.0.1:3000/org/repo.git",
                "/api/v1",
                "http://127.0.0.1:3000/api/v1",
            ),
        ] {
            assert_eq!(remote_api_base(remote, path).unwrap(), expected);
        }
        let error = remote_api_base(
            "http://forgejo.example.internal:3000/org/repo.git",
            "/api/v1",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("knit auth allow-http forgejo.example.internal:3000"));
    }

    #[test]
    fn forge_detection_ignores_ports() {
        for (remote, id) in [
            ("https://gitlab.company.test:8443/group/repo.git", "gitlab"),
            (
                "http://forgejo.example.internal:3000/org/repo.git",
                "forgejo",
            ),
            ("ssh://git@github.example.test:2222/org/repo.git", "github"),
        ] {
            assert_eq!(for_remote(remote).unwrap().id(), id);
        }
        assert_eq!(by_host("gitea.example.test:3000").unwrap().id(), "forgejo");
    }

    #[test]
    fn cli_credentials_are_scoped_to_each_child_and_host_class() {
        let mut public = Command::new("gh");
        configure_cli_credential(
            &mut public,
            "gh",
            &credential("github", "github.com", "public-secret"),
        )
        .unwrap();
        let mut enterprise = Command::new("gh");
        configure_cli_credential(
            &mut enterprise,
            "gh",
            &credential("github", "github.example.test", "enterprise-secret"),
        )
        .unwrap();
        let public_env: std::collections::BTreeMap<_, _> = public.get_envs().collect();
        let enterprise_env: std::collections::BTreeMap<_, _> = enterprise.get_envs().collect();
        assert_eq!(
            public_env[OsStr::new("GH_TOKEN")],
            Some(OsStr::new("public-secret"))
        );
        assert_eq!(public_env[OsStr::new("GH_ENTERPRISE_TOKEN")], None);
        assert_eq!(enterprise_env[OsStr::new("GH_TOKEN")], None);
        assert_eq!(
            enterprise_env[OsStr::new("GH_ENTERPRISE_TOKEN")],
            Some(OsStr::new("enterprise-secret"))
        );
    }

    #[test]
    fn detects_host_from_remote_forms() {
        assert_eq!(
            remote_host("https://github.com/acme/backend.git").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            remote_host("git@github.com:acme/backend.git").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            remote_host("ssh://git@gitlab.example.com:2222/acme/backend.git").as_deref(),
            Some("gitlab.example.com")
        );
        assert_eq!(remote_host("").as_deref(), None);
    }

    #[test]
    fn maps_known_hosts_to_providers() {
        assert_eq!(
            for_remote("https://github.com/acme/x.git").map(|f| f.id()),
            Some("github")
        );
        assert_eq!(
            for_remote("git@gitlab.com:acme/x.git").map(|f| f.id()),
            Some("gitlab")
        );
        assert_eq!(
            for_remote("https://codeberg.org/acme/x.git").map(|f| f.id()),
            Some("forgejo")
        );
        assert_eq!(
            for_remote("https://bitbucket.org/acme/x.git").map(|f| f.id()),
            Some("bitbucket")
        );
        assert!(for_remote("https://example.com/acme/x.git").is_none());
    }

    #[test]
    fn by_id_resolves_aliases() {
        assert_eq!(by_id("github").map(|f| f.id()), Some("github"));
        assert_eq!(by_id("codeberg").map(|f| f.id()), Some("forgejo"));
        assert_eq!(by_id("bitbucket").map(|f| f.id()), Some("bitbucket"));
    }

    #[test]
    fn detects_gh_auth_failures() {
        assert!(looks_like_gh_auth_failure(
            "HTTP 401: Bad credentials (https://api.github.com/graphql)"
        ));
        assert!(looks_like_gh_auth_failure("authentication failed"));
        assert!(!looks_like_gh_auth_failure(
            "graphQL: Could not resolve to a PullRequest"
        ));
        // gh echoes the failing command: a review numbered 401, a sha or a
        // path containing the digits is not a credential problem.
        assert!(!looks_like_gh_auth_failure(
            "gh pr view https://github.com/acme/backend/pull/401 failed in /work/backend: GraphQL: Could not resolve to a PullRequest"
        ));
        assert!(!looks_like_gh_auth_failure(
            "commit 7ab401c is not on the base branch"
        ));
        assert!(!looks_like_gh_auth_failure("HTTP 4010 is not a status"));
        assert!(looks_like_gh_auth_failure(
            "gh pr view https://github.com/acme/backend/pull/7 failed: HTTP 401: Requires authentication"
        ));
        assert!(looks_like_gh_auth_failure("HTTP 403: Resource denied"));
        assert!(!looks_like_gh_auth_failure(
            "gh pr view https://github.com/acme/backend/pull/403 failed: access denied to draft"
        ));
    }
}

#[cfg(test)]
mod mergeability_tests {
    use super::*;
    use std::cell::RefCell;

    /// Serves scripted `mergeable` answers, one per `view`, repeating the last.
    struct ScriptedForge {
        answers: RefCell<Vec<&'static str>>,
        reads: RefCell<usize>,
        plain_bool: bool,
    }

    impl ScriptedForge {
        fn new(answers: &[&'static str], plain_bool: bool) -> Self {
            Self {
                answers: RefCell::new(answers.to_vec()),
                reads: RefCell::new(0),
                plain_bool,
            }
        }

        fn review(mergeable: &str) -> PullRequest {
            PullRequest {
                source_repository: None,
                number: 1,
                url: "https://forge.example/acme/app/pulls/1".to_string(),
                state: Some("OPEN".to_string()),
                title: None,
                base_ref_name: None,
                head_ref_name: None,
                body: None,
                is_draft: Some(false),
                head_ref_oid: None,
                mergeable: Some(mergeable.to_string()),
                merge_state_status: None,
                review_decision: None,
                author: None,
            }
        }
    }

    impl Forge for ScriptedForge {
        fn id(&self) -> &'static str {
            "scripted"
        }
        fn review_kind(&self) -> &'static str {
            "pull_request"
        }
        fn cli(&self) -> &'static str {
            "scripted"
        }
        fn repo_full_name(&self, _remote: &str) -> Option<String> {
            None
        }
        fn find_existing(&self, _: &PrTarget, _: &str, _: &str) -> Result<Option<PullRequest>> {
            unimplemented!()
        }
        fn create(
            &self,
            _: &PrTarget,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: bool,
        ) -> Result<String> {
            unimplemented!()
        }
        fn view(&self, _: &PrTarget, _: &str) -> Result<PullRequest> {
            *self.reads.borrow_mut() += 1;
            let mut answers = self.answers.borrow_mut();
            let answer = if answers.len() > 1 {
                answers.remove(0)
            } else {
                answers[0]
            };
            Ok(Self::review(answer))
        }
        fn merged_revision(&self, _: &PrTarget, _: &str) -> Result<Option<String>> {
            unimplemented!()
        }
        fn edit_body(&self, _: &PrTarget, _: &str, _: &str) -> Result<()> {
            unimplemented!()
        }
        fn edit_title(&self, _: &PrTarget, _: &str, _: &str) -> Result<()> {
            unimplemented!()
        }
        fn merge(&self, _: &PrTarget, _: &str, _: &str, _: bool, _: Option<&str>) -> Result<()> {
            unimplemented!()
        }
        fn check_runs(&self, _: &PrTarget, _: &str, _: bool) -> Result<Vec<CheckRun>> {
            unimplemented!()
        }
        fn mergeability_provisional(&self, pr: &PullRequest) -> bool {
            pr.mergeability_computing() || (self.plain_bool && pr.is_conflicting())
        }
    }

    fn settle(forge: &ScriptedForge, cap_ms: u64) -> PullRequest {
        let first = forge.view(&PrTarget::checkout("."), "1").unwrap();
        settle_mergeability_within(
            forge,
            &PrTarget::checkout("."),
            "1",
            "app",
            first,
            Duration::from_millis(cap_ms),
        )
        .unwrap()
    }

    #[test]
    fn mergeable_first_read_is_not_read_again() {
        let forge = ScriptedForge::new(&["MERGEABLE"], true);
        assert_eq!(
            settle(&forge, 60_000).mergeable.as_deref(),
            Some("MERGEABLE")
        );
        assert_eq!(*forge.reads.borrow(), 1);
    }

    #[test]
    fn plain_bool_conflict_is_rechecked_until_mergeable() {
        let forge = ScriptedForge::new(&["CONFLICTING", "CONFLICTING", "MERGEABLE"], true);
        assert_eq!(
            settle(&forge, 1_000).mergeable.as_deref(),
            Some("MERGEABLE")
        );
        assert_eq!(*forge.reads.borrow(), 3);
    }

    #[test]
    fn persistent_conflict_stands_after_the_bounded_wait() {
        let forge = ScriptedForge::new(&["CONFLICTING"], true);
        let started = Instant::now();
        let pr = settle(&forge, 200);
        assert!(pr.is_conflicting());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(*forge.reads.borrow() > 1);
    }

    #[test]
    fn computing_signal_waits_until_the_host_decides() {
        let forge = ScriptedForge::new(&["UNKNOWN", "UNKNOWN", "CONFLICTING", "MERGEABLE"], false);
        assert!(settle(&forge, 1_000).is_conflicting());
        assert_eq!(*forge.reads.borrow(), 3);
    }

    #[test]
    fn decided_conflict_with_a_computing_signal_is_final() {
        let forge = ScriptedForge::new(&["CONFLICTING", "MERGEABLE"], false);
        assert!(settle(&forge, 60_000).is_conflicting());
        assert_eq!(*forge.reads.borrow(), 1);
    }
}
