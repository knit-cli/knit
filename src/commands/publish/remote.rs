//! Per-repo publish execution: push the feature branch (workspace mode),
//! create or adopt the host review object, and fold the result back into the
//! bundle. The push lives in its own phase ([`push_publish_branch`]) so the
//! hosted bundle sync can run between branch pushes and review-object
//! creation. The `*_from_artifact` variants run without local checkouts.

use super::policy::ResolvedPublish;
use crate::checkout::checkout_dir;
use crate::commands::push::{run_push_to, PushForce};
use crate::git::{current_branch, git_output_optional, rev_parse};
use crate::ids::short_sha;
use crate::model::{ChangeGroup, RepoEntry};
use crate::output as out;
use crate::providers::{
    self, pr_number_from_url, publication_for_repo, Forge, PrTarget, PullRequest,
};
use crate::store::ActiveBundle;
use anyhow::{bail, Context, Result};
use std::path::Path;

#[derive(Clone)]
pub(super) struct PublishJob {
    pub(super) repo_index: usize,
    pub(super) repo: RepoEntry,
    pub(super) base_branch: String,
}

#[derive(Clone)]
pub(super) struct PushedInfo {
    pub(super) sha: String,
    pub(super) branch: String,
}

pub(super) enum PublishStatus {
    ExistsRecorded(String),
    FoundExisting(PullRequest),
    Created(PullRequest),
    /// The recorded open review was moved onto the requested base branch.
    Retargeted {
        summary: PullRequest,
        from_base: String,
    },
}

pub(super) struct PublishRemoteResult {
    pub(super) repo_index: usize,
    repo_id: String,
    status: PublishStatus,
}

pub(super) struct ArtifactPublishResult {
    pub(super) repo_index: usize,
    repo_id: String,
    status: PublishStatus,
}

/// Validate one selected repo's checkout and push its feature branch to
/// origin — publishing's first phase, split from review-object creation so
/// the hosted bundle sync (which needs every open branch on origin) can run
/// between the two and teach the bundle its hosted web URL before any PR
/// body is rendered.
pub(super) fn push_publish_branch(active: &ActiveBundle, job: &PublishJob) -> Result<PushedInfo> {
    let repo = &job.repo;
    let branch = repo.feature_branch.as_deref().with_context(|| {
        format!(
            "{}: no feature branch recorded. Run `knit bundle worktree`.",
            repo.id
        )
    })?;
    let Some(cwd) = checkout_dir(active, repo) else {
        bail!("{}: no feature checkout is recorded.", repo.id);
    };
    ensure_feature_branch(repo, branch, &cwd)?;
    if !crate::contribution::configured(repo) {
        ensure_origin(repo, &cwd)?;
    }
    // Resolve the forge before anything mutates the remote: a repo on an
    // unsupported host must fail here, the way the pre-split publish did,
    // instead of after its branch is already pushed.
    providers::for_repo(repo)?;
    let sha = rev_parse(&cwd, "HEAD")
        .with_context(|| format!("{}: failed to read feature branch HEAD", repo.id))?;
    let remote = crate::contribution::push_remote(&cwd, repo)?;
    // The upstream lets plain `git pull` in the checkout bring in later pushes.
    run_push_to(&cwd, &remote, branch, true, PushForce::No)
        .with_context(|| format!("{}: failed to push {branch}", repo.id))?;
    crate::contribution::track_source(&cwd, repo, branch)?;
    Ok(PushedInfo {
        sha,
        branch: format!("{remote}/{branch}"),
    })
}

pub(super) fn publish_repo_remote(
    active: &ActiveBundle,
    bundle: &ChangeGroup,
    job: &PublishJob,
    resolved: &ResolvedPublish,
    renew: bool,
    pushed_sha: &str,
) -> Result<PublishRemoteResult> {
    let repo = &job.repo;
    let base_branch = &job.base_branch;
    let branch = repo.feature_branch.as_deref().with_context(|| {
        format!(
            "{}: no feature branch recorded. Run `knit bundle worktree`.",
            repo.id
        )
    })?;
    let Some(cwd) = checkout_dir(active, repo) else {
        bail!("{}: no feature checkout is recorded.", repo.id);
    };
    let forge = providers::for_repo(repo)?;
    let target = crate::contribution::target(&cwd, repo, forge.as_ref(), base_branch, false)?;

    let head = crate::contribution::head(repo, branch)?;
    if let Some(existing) = publication_for_repo(bundle, &repo.id) {
        if let Some(status) = reconcile_recorded_base(
            repo,
            forge.as_ref(),
            &target,
            existing,
            base_branch,
            renew,
            Some(pushed_sha),
        )? {
            return Ok(PublishRemoteResult {
                repo_index: job.repo_index,
                repo_id: repo.id.clone(),
                status,
            });
        }
        if !renew {
            if target.contribution.is_some() {
                providers::view_pushed_head(
                    forge.as_ref(),
                    &target,
                    &existing.url,
                    &repo.id,
                    pushed_sha,
                )?;
            }
            return Ok(PublishRemoteResult {
                repo_index: job.repo_index,
                repo_id: repo.id.clone(),
                status: PublishStatus::ExistsRecorded(existing.url.clone()),
            });
        }
        let mut previous = target.clone();
        previous.verify_head = false;
        if let Some(id) = &mut previous.contribution {
            id.base = existing.base_branch.clone();
        }
        let summary = forge.view(&previous, &existing.url).with_context(|| {
            format!(
                "{}: failed to verify recorded review {} before renewal",
                repo.id, existing.url
            )
        })?;
        ensure_review_can_be_renewed(repo, &summary, Some(pushed_sha))?;
    }

    let mut lookup = target.clone();
    lookup.verify_head = false;
    if let Some(existing) = forge.find_existing(&lookup, &head, base_branch)? {
        if renew && review_is_terminal(&existing) {
            ensure_review_has_new_head(repo, &existing, Some(pushed_sha))?;
        } else {
            let existing = if !renew && target.contribution.is_some() {
                providers::view_pushed_head(
                    forge.as_ref(),
                    &target,
                    &existing.url,
                    &repo.id,
                    pushed_sha,
                )?
            } else {
                existing
            };
            return Ok(PublishRemoteResult {
                repo_index: job.repo_index,
                repo_id: repo.id.clone(),
                status: PublishStatus::FoundExisting(existing),
            });
        }
    }

    let status = create_or_adopt(
        forge.as_ref(),
        &target,
        bundle,
        repo,
        base_branch,
        &head,
        resolved,
    )?;
    Ok(PublishRemoteResult {
        repo_index: job.repo_index,
        repo_id: repo.id.clone(),
        status,
    })
}

pub(super) fn publish_repo_remote_from_artifact(
    cwd: &Path,
    bundle: &ChangeGroup,
    job: &PublishJob,
    resolved: &ResolvedPublish,
    renew: bool,
) -> Result<ArtifactPublishResult> {
    let repo = &job.repo;
    let base_branch = &job.base_branch;
    let branch = repo.feature_branch.as_deref().with_context(|| {
        format!(
            "{}: no feature branch recorded in the bundle artifact.",
            repo.id
        )
    })?;
    let forge = providers::for_repo(repo)?;
    let target = crate::contribution::target(cwd, repo, forge.as_ref(), base_branch, true)?;

    let head = crate::contribution::head(repo, branch)?;
    if let Some(existing) = publication_for_repo(bundle, &repo.id) {
        if let Some(status) = reconcile_recorded_base(
            repo,
            forge.as_ref(),
            &target,
            existing,
            base_branch,
            renew,
            None,
        )? {
            return Ok(ArtifactPublishResult {
                repo_index: job.repo_index,
                repo_id: repo.id.clone(),
                status,
            });
        }
        if !renew {
            if target.contribution.is_some() {
                forge.view(&target, &existing.url)?;
            }
            return Ok(ArtifactPublishResult {
                repo_index: job.repo_index,
                repo_id: repo.id.clone(),
                status: PublishStatus::ExistsRecorded(existing.url.clone()),
            });
        }
        let mut previous = target.clone();
        previous.verify_head = false;
        if let Some(id) = &mut previous.contribution {
            id.base = existing.base_branch.clone();
        }
        let summary = forge.view(&previous, &existing.url).with_context(|| {
            format!(
                "{}: failed to verify recorded review {} before renewal",
                repo.id, existing.url
            )
        })?;
        ensure_review_can_be_renewed(repo, &summary, repo.head_sha.as_deref())?;
    }

    let mut lookup = target.clone();
    lookup.verify_head = !renew;
    if let Some(existing) = forge.find_existing(&lookup, &head, base_branch)? {
        if renew && review_is_terminal(&existing) {
            ensure_review_has_new_head(repo, &existing, repo.head_sha.as_deref())?;
        } else {
            return Ok(ArtifactPublishResult {
                repo_index: job.repo_index,
                repo_id: repo.id.clone(),
                status: PublishStatus::FoundExisting(existing),
            });
        }
    }

    let status = create_or_adopt(
        forge.as_ref(),
        &target,
        bundle,
        repo,
        base_branch,
        &head,
        resolved,
    )?;
    Ok(ArtifactPublishResult {
        repo_index: job.repo_index,
        repo_id: repo.id.clone(),
        status,
    })
}

/// Bring a repo's recorded review onto the base this run asked for.
///
/// Without `--renew`, an open review (a draft included) is retargeted in
/// place — the same view/edit/verify flow `knit land --target` applies — and
/// a terminal review is refused with `--renew` named as the way out. With
/// `--renew`, the existing renewal contract holds whatever the destination:
/// an open review is refused untouched, a terminal one falls through so a
/// fresh review is created against the new base.
///
/// Returns `Ok(Some(status))` when this repo is done (retargeted, or the live
/// review already sits on the requested base and only the record was stale)
/// and `Ok(None)` when the caller should continue with the normal
/// find-or-create flow.
fn reconcile_recorded_base(
    repo: &RepoEntry,
    forge: &dyn Forge,
    target: &PrTarget,
    existing: &crate::model::PublicationEntry,
    base_branch: &str,
    renew: bool,
    pushed: Option<&str>,
) -> Result<Option<PublishStatus>> {
    if renew || existing.base_branch == base_branch {
        return Ok(None);
    }
    let mut previous = target.clone();
    if let Some(id) = &mut previous.contribution {
        id.base = existing.base_branch.clone();
    }
    let read = |target: &PrTarget| match pushed {
        Some(pushed) => providers::view_pushed_head(forge, target, &existing.url, &repo.id, pushed),
        None => forge.view(target, &existing.url),
    };
    let current = read(&previous)
        .or_else(|error| {
            if previous.contribution.is_none() || error.is::<providers::PushedHeadNotShown>() {
                return Err(error);
            }
            read(target)
        })
        .with_context(|| {
            format!(
                "{}: failed to verify recorded review {} before retargeting",
                repo.id, existing.url
            )
        })?;
    let live_base = current
        .base_ref_name
        .clone()
        .unwrap_or_else(|| existing.base_branch.clone());
    if live_base == base_branch {
        // The record is stale; the review already sits where this run wants it.
        return Ok(Some(PublishStatus::FoundExisting(current)));
    }
    if review_is_terminal(&current) {
        bail!(
            "{}: review {} is {} against {} and cannot be retargeted to {}. Re-run with --renew to replace it with a fresh review against that branch.",
            repo.id,
            existing.url,
            current.state.as_deref().unwrap_or("unknown").to_ascii_uppercase(),
            out::branch(&live_base),
            out::branch(base_branch)
        );
    }
    if !review_is_open(&current) {
        bail!(
            "{}: review {} has unverifiable state `{}`; refusing to retarget it.",
            repo.id,
            existing.url,
            current.state.as_deref().unwrap_or("unknown")
        );
    }
    forge
        .edit_base(&previous, &existing.url, base_branch)
        .with_context(|| {
            format!(
                "{}: failed to retarget PR #{} from `{live_base}` to `{base_branch}`",
                repo.id, current.number
            )
        })?;
    let refreshed = forge.view(target, &existing.url)?;
    if refreshed.base_ref_name.as_deref() != Some(base_branch) {
        bail!(
            "{}: provider did not retarget PR #{} to `{base_branch}`",
            repo.id,
            current.number
        );
    }
    Ok(Some(PublishStatus::Retargeted {
        summary: refreshed,
        from_base: live_base,
    }))
}

/// Create the review object, or adopt one a previous attempt already created.
///
/// A create can fail *after* the host stored the review: a POST whose reply
/// was lost is retried, and the retry is told the pull request already exists.
/// The review is real, so Knit looks it up and records it instead of failing
/// a run that in fact succeeded. Any other failure is the host's answer and
/// is returned unchanged.
fn create_or_adopt(
    forge: &dyn Forge,
    target: &PrTarget,
    bundle: &ChangeGroup,
    repo: &RepoEntry,
    base_branch: &str,
    branch: &str,
    resolved: &ResolvedPublish,
) -> Result<PublishStatus> {
    for library in &resolved.blocked_on {
        if publication_for_repo(bundle, library).is_none() {
            bail!(
                "{}: dependency {library} has no review link; retry after publishing the library",
                repo.id
            );
        }
    }
    let title = resolved.title.clone();
    let initial_body = resolved.body(bundle, repo, forge.id());
    let draft = resolved.draft;
    let url = match forge.create(target, base_branch, branch, &title, &initial_body, draft) {
        Ok(url) => url,
        Err(error) => {
            return providers::adopt_after_failed_create(forge, target, branch, base_branch, error)
                .map(PublishStatus::FoundExisting)
        }
    };
    let viewed = forge.view(target, &url);
    if target.contribution.is_some() {
        return Ok(PublishStatus::Created(viewed?));
    }
    let summary = viewed.unwrap_or_else(|_| PullRequest {
        source_repository: None,
        number: pr_number_from_url(&url).unwrap_or(0),
        url: url.clone(),
        state: Some("OPEN".to_string()),
        title: Some(title),
        base_ref_name: Some(base_branch.to_string()),
        head_ref_name: Some(branch.to_string()),
        body: None,
        is_draft: None,
        head_ref_oid: None,
        mergeable: None,
        merge_state_status: None,
        review_decision: None,
        author: None,
    });
    Ok(PublishStatus::Created(summary))
}

/// Print the `pushed` line for a repo whose branch just reached origin.
pub(super) fn report_pushed(repo_id: &str, pushed: &PushedInfo) {
    println!(
        "{}: {} {} {}",
        out::repo(repo_id),
        out::movement("pushed"),
        out::branch(&pushed.branch),
        out::sha(short_sha(&pushed.sha))
    );
}

/// Print the review-object line for one repo. `progress` is the streamed
/// ` (done/total)` tail from [`out::progress`].
fn report_status(repo_id: &str, status: &PublishStatus, progress: &str) {
    match status {
        PublishStatus::ExistsRecorded(url) => println!(
            "{}: {} {}{progress}",
            out::repo(repo_id),
            out::movement("exists"),
            url
        ),
        PublishStatus::FoundExisting(summary) => println!(
            "{}: {} {}{progress}",
            out::repo(repo_id),
            out::movement("exists"),
            summary.url
        ),
        PublishStatus::Created(summary) => println!(
            "{}: {} #{} {}{progress}",
            out::repo(repo_id),
            out::movement("created"),
            summary.number,
            summary.url
        ),
        PublishStatus::Retargeted { summary, from_base } => println!(
            "{}: {} #{} {} -> {}{progress}",
            out::repo(repo_id),
            out::movement("retargeted"),
            summary.number,
            out::branch(from_base),
            out::branch(summary.base_ref_name.as_deref().unwrap_or_default())
        ),
    }
}

pub(super) fn report_publish_remote_result(outcome: &PublishRemoteResult, progress: &str) {
    report_status(&outcome.repo_id, &outcome.status, progress);
}

/// Record a worker's outcome on the bundle. Reporting is separate
/// ([`report_publish_remote_result`]) because the bundle is still borrowed by
/// the other workers while results stream in.
pub(super) fn apply_publish_remote_result(
    active: &mut ActiveBundle,
    outcome: &PublishRemoteResult,
    resolved: Option<&ResolvedPublish>,
) -> Result<bool> {
    let repo = active.bundle.repos[outcome.repo_index].clone();
    match &outcome.status {
        PublishStatus::ExistsRecorded(_) => Ok(false),
        PublishStatus::FoundExisting(summary)
        | PublishStatus::Created(summary)
        | PublishStatus::Retargeted { summary, .. } => {
            let forge = providers::for_repo(&repo)?;
            providers::upsert_publication(&mut active.bundle, &repo, forge.as_ref(), summary);
            if let (PublishStatus::Created(summary), Some(resolved)) = (&outcome.status, resolved) {
                if let Some(publication) = active
                    .bundle
                    .publications
                    .iter_mut()
                    .find(|p| p.repo_id == repo.id && p.number == summary.number)
                {
                    publication.applied = Some(resolved.applied());
                }
            }
            Ok(true)
        }
    }
}

fn ensure_review_can_be_renewed(
    repo: &RepoEntry,
    review: &PullRequest,
    current_head: Option<&str>,
) -> Result<()> {
    if review_is_open(review) {
        bail!(
            "{}: recorded review {} is still open; --renew only replaces merged or closed reviews.",
            repo.id,
            review.url
        );
    }
    if !review_is_terminal(review) {
        bail!(
            "{}: recorded review {} has unverifiable state `{}`; refusing to renew it.",
            repo.id,
            review.url,
            review.state.as_deref().unwrap_or("unknown")
        );
    }
    ensure_review_has_new_head(repo, review, current_head)
}

fn ensure_review_has_new_head(
    repo: &RepoEntry,
    review: &PullRequest,
    current_head: Option<&str>,
) -> Result<()> {
    if current_head.is_some() && current_head == review.head_ref_oid.as_deref() {
        bail!(
            "{}: review {} already contains the current feature head; add a new commit before --renew.",
            repo.id,
            review.url
        );
    }
    Ok(())
}

fn review_is_open(review: &PullRequest) -> bool {
    review
        .state
        .as_deref()
        .is_some_and(|state| matches!(state.to_ascii_uppercase().as_str(), "OPEN" | "OPENED"))
}

fn review_is_terminal(review: &PullRequest) -> bool {
    review
        .state
        .as_deref()
        .is_some_and(|state| matches!(state.to_ascii_uppercase().as_str(), "MERGED" | "CLOSED"))
}

pub(super) fn apply_artifact_publish_result(
    bundle: &mut ChangeGroup,
    outcome: &ArtifactPublishResult,
    progress: &str,
) {
    report_status(&outcome.repo_id, &outcome.status, progress);
    let repo = bundle.repos[outcome.repo_index].clone();
    if let PublishStatus::FoundExisting(summary)
    | PublishStatus::Created(summary)
    | PublishStatus::Retargeted { summary, .. } = &outcome.status
    {
        let forge = providers::for_repo(&repo).expect("forge resolves for published repo");
        providers::upsert_publication(bundle, &repo, forge.as_ref(), summary);
    }
}

fn ensure_feature_branch(repo: &RepoEntry, expected: &str, cwd: &Path) -> Result<()> {
    let actual = current_branch(cwd)?.unwrap_or_else(|| "(detached HEAD)".to_string());
    if actual != expected {
        bail!(
            "{}: PR publishing expected feature branch `{expected}`, found `{actual}` in {}.",
            repo.id,
            cwd.display()
        );
    }

    Ok(())
}

fn ensure_origin(repo: &RepoEntry, cwd: &Path) -> Result<()> {
    git_output_optional(cwd, ["remote", "get-url", "origin"])?.with_context(|| {
        format!(
            "{}: no `origin` remote configured in {}",
            repo.id,
            cwd.display()
        )
    })?;
    Ok(())
}
