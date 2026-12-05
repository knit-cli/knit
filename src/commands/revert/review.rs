//! Shared, identity-checked compensation for legacy rollback and saved-plan recovery.
use crate::{
    contribution,
    git::{git_output, is_ancestor, rev_parse},
    model::RepoEntry,
    providers::{self, Forge, PrTarget, PullRequest},
};
use anyhow::{bail, Context, Result};
use std::path::Path;

/// Return the new review and its own identity; the original contribution's
/// branch/SHA must never be reused to verify a compensation review. A re-run
/// with the same `key` (the reverted node or run) adopts the review it opened.
pub(crate) fn create_review(
    forge: &dyn Forge,
    target: &PrTarget,
    repo: &RepoEntry,
    selector: &str,
    title: &str,
    body: &str,
    key: &str,
) -> Result<(String, PrTarget)> {
    providers::target_credential(target, forge.id())?;
    let original = forge.view(target, selector)?;
    if original.state.as_deref() != Some("MERGED") {
        bail!("only a verified merged review can be reverted");
    }
    if target.contribution.is_none() {
        let branch = format!("knit/revert-{}-{key}", original.number);
        let base = original
            .base_ref_name
            .clone()
            .unwrap_or_else(|| repo.base_branch.clone());
        let head = native_revert_head(forge, &original).unwrap_or_else(|| branch.clone());
        if let Some(existing) = forge
            .find_existing(target, &head, &base)?
            .filter(|review| !is_closed(review))
        {
            return Ok((existing.url, target.clone()));
        }
        let created = if forge.native_revert() {
            forge.revert_pull_request(target, selector, &branch, title, body)
        } else {
            super::fallback::create_revert_review(
                forge, target, repo, &original, selector, &branch, title, body,
            )
        };
        let url = match created {
            Ok(url) => url,
            Err(error) => {
                return providers::adopt_after_failed_create(forge, target, &head, &base, error)
                    .map(|existing| (existing.url, target.clone()))
            }
        };
        return Ok((url, target.clone()));
    }
    if forge.id() != "github" {
        bail!("cross-repository compensation requires GitHub");
    }
    let identity = target.contribution.as_ref().unwrap();
    contribution::publication_url(identity, selector)?;
    let revision = forge
        .merged_revision(target, selector)?
        .context("merged review has no immutable merge revision")?;
    if revision.len() != 40 || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid merged revision");
    }
    let cwd = &target.cwd;
    git_output(cwd, ["rev-parse", "--git-dir"])
        .context("fork compensation requires a local repository binding")?;
    // The compensation commit is authored with the git-config identity.
    crate::author::identity(cwd)?;
    let source = contribution::source(repo).context("missing source remote")?;
    let destination = contribution::destination(repo).context("missing target remote")?;
    let mut source_target = PrTarget::explicit(cwd, &identity.source);
    source_target.repo_remote = Some(source.to_owned());
    providers::target_credential(&source_target, forge.id())?;
    // Check both repository identities and fork relationship before any push.
    providers::github::preflight_contribution(target, false)?;
    let base_ref = contribution::fetch_ref(cwd, repo, &identity.base, false)?;
    let base = rev_parse(cwd, &base_ref)?;
    if git_output(cwd, ["cat-file", "-e", &format!("{revision}^{{commit}}")]).is_err() {
        git_output(cwd, ["fetch", "--no-tags", destination, &revision])?;
    }
    if !is_ancestor(cwd, &revision, &base) {
        bail!("merged revision is not contained in the recorded target base");
    }
    let parents = git_output(cwd, ["rev-list", "--parents", "-n", "1", &revision])?;
    let parents: Vec<_> = parents.split_whitespace().skip(1).collect();
    if parents.len() == 1 {
        // Squash/single-commit merges are safe only when this commit contains
        // the complete reviewed change. Never silently undo only the last
        // commit of a multi-commit rebase merge.
        if git_output(cwd, ["cat-file", "-e", &identity.sha]).is_err() {
            git_output(cwd, ["fetch", "--no-tags", source, &identity.sha])?;
        }
        let before = repo
            .base_sha
            .as_deref()
            .context("single-parent compensation requires the recorded source base revision")?;
        if !is_ancestor(cwd, before, &identity.sha) {
            bail!("recorded source base is not an ancestor of the reviewed contribution");
        }
        let reviewed = git_output(
            cwd,
            ["diff", "--binary", "--no-ext-diff", before, &identity.sha],
        )?;
        let merged = git_output(
            cwd,
            ["diff", "--binary", "--no-ext-diff", parents[0], &revision],
        )?;
        if reviewed != merged {
            bail!("merged commit does not represent the complete reviewed change; author a compensation branch explicitly for this rebase or resolved squash merge");
        }
    } else if parents.len() != 2 || parents[1] != identity.sha {
        bail!("merged commit parents do not identify the reviewed contribution");
    }
    let branch = format!("knit/revert-{}-{key}", original.number);
    // An earlier run may have pushed this branch, and opened its review,
    // before its reply was lost; the branch name is this revert's own.
    if let Some(sha) = remote_branch_sha(cwd, source, &branch)? {
        let (new_target, head) = compensation_target(cwd, repo, forge, identity, &branch, &sha)?;
        if let Some(existing) = forge
            .find_existing(&new_target, &head, &identity.base)?
            .filter(|review| !is_closed(review))
        {
            return Ok((existing.url, new_target));
        }
        let url = open_compensation(forge, &new_target, identity, &head, title, body)?;
        return Ok((url, new_target));
    }
    let worktree = std::env::temp_dir().join(format!("knit-{}", crate::ids::revert_group_id()));
    git_output(
        cwd,
        [
            "worktree",
            "add",
            "--detach",
            worktree
                .to_str()
                .context("invalid compensation checkout path")?,
            &base,
        ],
    )?;
    let result = (|| {
        let mut args = vec!["revert", "--no-commit"];
        if parents.len() == 2 {
            args.extend(["-m", "1"]);
        }
        args.push(&revision);
        git_output(&worktree, args)
            .context("compensation conflicts with the target base; no branch was pushed")?;
        git_output(&worktree, ["commit", "-m", title])?;
        let sha = rev_parse(&worktree, "HEAD")?;
        let (new_target, head) = compensation_target(cwd, repo, forge, identity, &branch, &sha)?;
        // Require absence atomically: never overwrite a same-named remote ref.
        git_output(
            cwd,
            [
                "push",
                &format!("--force-with-lease=refs/heads/{branch}:"),
                source,
                &format!("{sha}:refs/heads/{branch}"),
            ],
        )?;
        let url = open_compensation(forge, &new_target, identity, &head, title, body)?;
        Ok((url, new_target))
    })();
    // This checkout was created solely for this attempt; the user's feature
    // checkout and branch remain untouched even if revert conflicts.
    let cleanup = git_output(
        cwd,
        ["worktree", "remove", "--force", worktree.to_str().unwrap()],
    );
    match (result, cleanup) {
        (Ok(value), Ok(_)) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error.context(
            "compensation review was created but its temporary checkout could not be removed",
        )),
    }
}

/// The tip of `branch` on `remote`, if the branch exists there.
fn remote_branch_sha(cwd: &Path, remote: &str, branch: &str) -> Result<Option<String>> {
    let listing = git_output(
        cwd,
        [
            "ls-remote",
            "--heads",
            remote,
            &format!("refs/heads/{branch}"),
        ],
    )?;
    Ok(listing
        .split_whitespace()
        .next()
        .filter(|sha| !sha.is_empty())
        .map(str::to_owned))
}

/// The review target and head for the compensation branch at `sha`, so the
/// review found or opened is verified against exactly that commit.
fn compensation_target(
    cwd: &Path,
    repo: &RepoEntry,
    forge: &dyn Forge,
    identity: &contribution::Identity,
    branch: &str,
    sha: &str,
) -> Result<(PrTarget, String)> {
    let mut compensation = repo.clone();
    compensation.feature_branch = Some(branch.to_owned());
    compensation.head_sha = Some(sha.to_owned());
    compensation.base_branch = identity.base.clone();
    let target = contribution::target(cwd, &compensation, forge, &identity.base, true)?;
    Ok((target, contribution::head(&compensation, branch)?))
}

fn open_compensation(
    forge: &dyn Forge,
    target: &PrTarget,
    identity: &contribution::Identity,
    head: &str,
    title: &str,
    body: &str,
) -> Result<String> {
    let url = match forge.create(target, &identity.base, head, title, body, false) {
        Ok(url) => url,
        Err(error) => {
            providers::adopt_after_failed_create(forge, target, head, &identity.base, error)?.url
        }
    };
    forge.view(target, &url)?;
    Ok(url)
}

/// The branch a host that reverts reviews itself names its revert after.
/// GitHub names it `revert-<number>-<head branch>`; other hosts take Knit's.
fn native_revert_head(forge: &dyn Forge, original: &PullRequest) -> Option<String> {
    if !forge.native_revert() || forge.id() != "github" {
        return None;
    }
    let head = original.head_ref_name.as_deref()?;
    Some(format!("revert-{}-{head}", original.number))
}

pub(super) fn is_closed(review: &PullRequest) -> bool {
    review
        .state
        .as_deref()
        .is_some_and(|state| state.eq_ignore_ascii_case("closed"))
}
