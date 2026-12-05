//! GitHub REST API operations, used whenever the target carries a repo full
//! name. Each operation goes through [`transport::github_api_output`], which
//! picks between `gh api` and the native HTTP client.

use super::transport::{github_api_output, native_github_api_output, use_native_github_api};
use super::CLI;
use crate::model::ForgeAuthor;
use crate::providers::{
    cli_output, parse_pr_url, pr_number_from_url, BranchMergeStatus, CheckRun, PrTarget,
    PullRequest,
};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::ffi::OsString;

#[derive(Debug, Deserialize)]
struct GitHubApiPullRequest {
    number: u64,
    html_url: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    head: Option<GitHubApiRef>,
    #[serde(default)]
    base: Option<GitHubApiRef>,
    #[serde(default)]
    merged: Option<bool>,
    #[serde(default)]
    mergeable: Option<bool>,
    #[serde(default)]
    mergeable_state: Option<String>,
    #[serde(default)]
    user: Option<GitHubApiUser>,
}

#[derive(Debug, Deserialize)]
struct GitHubApiUser {
    login: String,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct GitHubApiRef {
    #[serde(default)]
    repo: Option<GitHubApiRepository>,
    #[serde(rename = "ref")]
    ref_name: Option<String>,
    #[serde(default)]
    sha: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubApiRepository {
    full_name: String,
}

fn verify_review(target: &PrTarget, pr: &GitHubApiPullRequest) -> Result<()> {
    let Some(id) = &target.contribution else {
        return Ok(());
    };
    crate::contribution::publication_url(id, &pr.html_url)?;
    if selector_pr_number(&pr.html_url) != Some(pr.number) {
        bail!("PR URL and number disagree");
    }
    let head = pr.head.as_ref().context("PR has no head identity")?;
    let base = pr.base.as_ref().context("PR has no base identity")?;
    if !head
        .repo
        .as_ref()
        .is_some_and(|r| r.full_name.eq_ignore_ascii_case(&id.source))
        || !base
            .repo
            .as_ref()
            .is_some_and(|r| r.full_name.eq_ignore_ascii_case(&id.target))
        || head.ref_name.as_deref() != Some(&id.branch)
        || (target.verify_head && head.sha.as_deref() != Some(&id.sha))
        || head
            .sha
            .as_deref()
            .is_none_or(|sha| sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()))
        || base.ref_name.as_deref() != Some(&id.base)
    {
        bail!("PR source repository, branch, SHA or base contradicts the contribution");
    }
    Ok(())
}

fn source_target(target: &PrTarget) -> PrTarget {
    match &target.contribution {
        Some(id) => {
            let mut source = PrTarget::explicit(&target.cwd, &id.source);
            source.repo_remote = Some(format!("https://github.com/{}", id.source));
            source
        }
        None => target.clone(),
    }
}

pub(crate) fn preflight_contribution(target: &PrTarget, verify_head: bool) -> Result<()> {
    let Some(id) = &target.contribution else {
        return Ok(());
    };
    // Source access resolves independently; target credentials must not be reused for it.
    let source_target = source_target(target);
    let source: serde_json::Value = serde_json::from_str(&github_api_output(
        &source_target,
        "GET",
        &format!("repos/{}", id.source),
        None,
    )?)?;
    let target_repo: serde_json::Value = serde_json::from_str(&github_api_output(
        target,
        "GET",
        &format!("repos/{}", id.target),
        None,
    )?)?;
    if !source["full_name"]
        .as_str()
        .is_some_and(|n| n.eq_ignore_ascii_case(&id.source))
        || !target_repo["full_name"]
            .as_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(&id.target))
    {
        bail!("GitHub repository identity differs from recorded contribution");
    }
    if !(id.source.eq_ignore_ascii_case(&id.target) || is_direct_fork(&source, &target_repo)) {
        bail!("sourceRemote is not a verified direct fork of targetRemote");
    }
    let base = encode_query_component(&id.base);
    let _: serde_json::Value = serde_json::from_str(&github_api_output(
        target,
        "GET",
        &format!("repos/{}/git/ref/heads/{base}", id.target),
        None,
    )?)?;
    if verify_head {
        let branch = encode_query_component(&id.branch);
        let head: serde_json::Value = serde_json::from_str(&github_api_output(
            &source_target,
            "GET",
            &format!("repos/{}/git/ref/heads/{branch}", id.source),
            None,
        )?)?;
        if head["object"]["sha"].as_str() != Some(&id.sha) {
            bail!("source branch SHA differs from recorded headSha");
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct GitHubApiCheckRunCollection {
    #[serde(default)]
    check_runs: Vec<GitHubApiCheckRun>,
}

#[derive(Debug, Deserialize)]
struct GitHubApiCheckRun {
    name: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubApiStatusCollection {
    #[serde(default)]
    statuses: Vec<GitHubApiStatus>,
}

#[derive(Debug, Deserialize)]
struct GitHubApiStatus {
    #[serde(default)]
    context: Option<String>,
    state: String,
    #[serde(default)]
    target_url: Option<String>,
}

impl GitHubApiPullRequest {
    fn into_pull_request(self) -> PullRequest {
        let head = self.head.unwrap_or_default();
        let base = self.base.unwrap_or_default();
        let merged = self.merged.unwrap_or(false);
        PullRequest {
            source_repository: head.repo.map(|r| r.full_name),
            number: self.number,
            url: self.html_url,
            state: github_api_state(self.state.as_deref(), merged),
            title: self.title,
            base_ref_name: base.ref_name,
            head_ref_name: head.ref_name,
            body: self.body,
            is_draft: self.draft,
            head_ref_oid: head.sha,
            mergeable: github_api_mergeable(self.mergeable, self.mergeable_state.as_deref()),
            merge_state_status: self.mergeable_state.map(|state| state.to_ascii_uppercase()),
            review_decision: None,
            author: self.user.map(|user| ForgeAuthor {
                login: user.login,
                name: None,
                avatar_url: user.avatar_url,
                url: user.html_url,
            }),
        }
    }
}

pub(super) fn find_existing(
    target: &PrTarget,
    repo_full_name: &str,
    head: &str,
    base: &str,
) -> Result<Option<PullRequest>> {
    let endpoint = pull_request_search_api_endpoint(repo_full_name, head, base)?;
    if let Some(id) = &target.contribution {
        // Owner:branch alone is ambiguous when one owner has several forks.
        for page in 1..=100 {
            let endpoint = format!(
                "{}&page={page}",
                endpoint.replace("per_page=1", "per_page=100")
            );
            let output = github_api_output(target, "GET", &endpoint, None)?;
            let prs: Vec<GitHubApiPullRequest> = serde_json::from_str(&output)?;
            let count = prs.len();
            for pr in prs {
                let repo = pr
                    .head
                    .as_ref()
                    .and_then(|h| h.repo.as_ref())
                    .context("PR has no source repository")?;
                if !repo.full_name.eq_ignore_ascii_case(&id.source) {
                    continue;
                }
                verify_review(target, &pr)?;
                return Ok(Some(pr.into_pull_request()));
            }
            if count < 100 {
                return Ok(None);
            }
        }
        bail!("PR search exceeded the verification limit; refusing an ambiguous publication");
    }
    let output = github_api_output(target, "GET", &endpoint, None)?;
    let prs: Vec<GitHubApiPullRequest> =
        serde_json::from_str(&output).context("failed to parse GitHub pulls API JSON")?;
    Ok(prs
        .into_iter()
        .next()
        .map(GitHubApiPullRequest::into_pull_request))
}

pub(super) fn create(
    target: &PrTarget,
    repo_full_name: &str,
    base: &str,
    head: &str,
    title: &str,
    body: &str,
    draft: bool,
) -> Result<String> {
    preflight_contribution(target, true)?;
    let payload = create_pull_request_payload(base, head, title, body, draft)?;
    let payload = if let Some(id) = &target.contribution {
        let mut value: serde_json::Value = serde_json::from_str(&payload)?;
        value["head_repo"] = json!(id.source.split('/').nth(1).unwrap());
        serde_json::to_string(&value)?
    } else {
        payload
    };
    if use_native_github_api(target) {
        let output = native_github_api_output(
            target,
            "POST",
            &pull_request_api_endpoint(repo_full_name),
            Some(&payload),
        )?;
        let pr: GitHubApiPullRequest =
            serde_json::from_str(&output).context("failed to parse GitHub pull create API JSON")?;
        return Ok(pr.html_url);
    }

    let args = vec![
        OsString::from("api"),
        OsString::from("--method"),
        OsString::from("POST"),
        OsString::from(pull_request_api_endpoint(repo_full_name)),
        OsString::from("--input"),
        OsString::from("-"),
        OsString::from("--jq"),
        OsString::from(".html_url"),
    ];
    let output = cli_output(CLI, target, args, Some(&payload))?;
    parse_pr_url(&output)
        .or_else(|| {
            let trimmed = output.trim();
            trimmed.starts_with("http").then(|| trimmed.to_string())
        })
        .context("`gh api` did not return a PR URL")
}

pub(super) fn view(target: &PrTarget, repo_full_name: &str, selector: &str) -> Result<PullRequest> {
    if let Some(id) = &target.contribution {
        crate::contribution::publication_url(id, selector)?;
    }
    let number = selector_pr_number(selector)
        .with_context(|| format!("could not determine GitHub PR number from `{selector}`"))?;
    let endpoint = pull_request_api_item_endpoint(repo_full_name, number);
    let output = github_api_output(target, "GET", &endpoint, None)?;
    let pr: GitHubApiPullRequest =
        serde_json::from_str(&output).context("failed to parse GitHub pull API JSON")?;
    if target.contribution.is_some() && pr.number != number {
        bail!("PR response number differs from requested review");
    }
    verify_review(target, &pr)?;
    Ok(pr.into_pull_request())
}

pub(super) fn merged_revision(
    target: &PrTarget,
    repo: &str,
    publication_url: &str,
) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Review {
        merged: Option<bool>,
        merge_commit_sha: Option<String>,
    }
    let number =
        selector_pr_number(publication_url).context("could not determine GitHub PR number")?;
    let output = github_api_output(
        target,
        "GET",
        &pull_request_api_item_endpoint(repo, number),
        None,
    )?;
    let review: Review =
        serde_json::from_str(&output).context("failed to parse GitHub merged revision JSON")?;
    // An open GitHub PR may have a synthetic test-merge SHA in this field.
    Ok(if review.merged == Some(true) {
        review.merge_commit_sha.filter(|sha| !sha.trim().is_empty())
    } else {
        None
    })
}

pub(super) fn can_merge(target: &PrTarget, repo_full_name: &str) -> Result<Option<bool>> {
    let output = github_api_output(target, "GET", &format!("repos/{repo_full_name}"), None)?;
    let repository: serde_json::Value =
        serde_json::from_str(&output).context("failed to decode GitHub repository")?;
    Ok(repository["permissions"]["push"].as_bool())
}

pub(super) fn edit_body(
    target: &PrTarget,
    repo_full_name: &str,
    selector: &str,
    body: &str,
) -> Result<()> {
    edit(target, repo_full_name, selector, json!({ "body": body }))
}

pub(super) fn edit_title(
    target: &PrTarget,
    repo_full_name: &str,
    selector: &str,
    title: &str,
) -> Result<()> {
    edit(target, repo_full_name, selector, json!({ "title": title }))
}

fn edit(
    target: &PrTarget,
    repo_full_name: &str,
    selector: &str,
    fields: serde_json::Value,
) -> Result<()> {
    if target.contribution.is_some() {
        if !target.verify_head {
            bail!("PR mutation requires exact head verification");
        }
        view(target, repo_full_name, selector)?;
    }
    let number = selector_pr_number(selector)
        .with_context(|| format!("could not determine GitHub PR number from `{selector}`"))?;
    let payload = serde_json::to_string(&fields)
        .context("failed to encode GitHub pull request edit payload")?;
    let endpoint = pull_request_api_item_endpoint(repo_full_name, number);
    github_api_output(target, "PATCH", &endpoint, Some(&payload))?;
    Ok(())
}

pub(super) fn edit_base(
    target: &PrTarget,
    repo_full_name: &str,
    selector: &str,
    base: &str,
) -> Result<()> {
    if target.contribution.is_some() {
        if !target.verify_head {
            bail!("PR mutation requires exact head verification");
        }
        view(target, repo_full_name, selector)?;
    }
    let number = selector_pr_number(selector)
        .with_context(|| format!("could not determine GitHub PR number from `{selector}`"))?;
    let payload = serde_json::to_string(&json!({ "base": base }))
        .context("failed to encode GitHub pull request target payload")?;
    let endpoint = pull_request_api_item_endpoint(repo_full_name, number);
    github_api_output(target, "PATCH", &endpoint, Some(&payload))?;
    Ok(())
}

/// Merge `head` into `base` on the host with GitHub's branch merge endpoint,
/// which needs no checkout. 201 created a merge commit, 204 means `base`
/// already contained `head`, and 409 is a real conflict a human must resolve.
pub(super) fn merge_branch(
    target: &PrTarget,
    repo_full_name: &str,
    base: &str,
    head: &str,
) -> Result<BranchMergeStatus> {
    let payload = serde_json::to_string(&json!({
        "base": base,
        "head": head,
        "commit_message": format!("Merge {head} into {base}"),
    }))
    .context("failed to encode GitHub branch merge payload")?;
    let endpoint = format!("repos/{repo_full_name}/merges");
    match github_api_output(target, "POST", &endpoint, Some(&payload)) {
        // A 204 has no body, which is how the host says there was nothing to
        // merge: this environment already has the feature branch.
        Ok(body) if body.trim().is_empty() => Ok(BranchMergeStatus::AlreadyContained),
        Ok(_) => Ok(BranchMergeStatus::Merged),
        Err(error) if is_merge_conflict(&error) => Err(anyhow::anyhow!(
            "{head} conflicts with {base} in {repo_full_name}. Merge {base} into the feature branch first (`knit land update`), then land again. Details: {error:#}"
        )),
        Err(error) => Err(error),
    }
}

/// Both transports report the host's status in their message: the native one
/// formats `HTTP 409`, `gh api` prints `(HTTP 409)`. Only that status marker
/// counts; a bare `409` can be part of a branch or bundle name in the message.
fn is_merge_conflict(error: &anyhow::Error) -> bool {
    is_merge_conflict_text(&format!("{error:#}"))
}

fn is_merge_conflict_text(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("http 409") || text.contains("merge conflict")
}

pub(super) fn merge(
    target: &PrTarget,
    repo_full_name: &str,
    selector: &str,
    method: &str,
    delete_branch: bool,
    match_head: Option<&str>,
) -> Result<()> {
    if !matches!(method, "merge" | "rebase" | "squash") {
        bail!("unknown GitHub merge method `{method}`");
    }
    let number = selector_pr_number(selector)
        .with_context(|| format!("could not determine GitHub PR number from `{selector}`"))?;
    let pr_before_merge = if delete_branch {
        Some(view(target, repo_full_name, selector)?)
    } else {
        None
    };

    let cleanup_target = source_target(target);
    if delete_branch {
        // Resolve source access before merging, without borrowing target credentials.
        crate::providers::target_credential(&cleanup_target, "github")?;
    }
    let mut payload = json!({ "merge_method": method });
    if let Some(sha) = match_head {
        payload["sha"] = json!(sha);
    }
    let payload = serde_json::to_string(&payload)
        .context("failed to encode GitHub pull request merge payload")?;
    let endpoint = format!(
        "{}/{number}/merge",
        pull_request_api_endpoint(repo_full_name)
    );
    github_api_output(target, "PUT", &endpoint, Some(&payload))?;

    if let Some(pr) = pr_before_merge {
        if let Some(branch) = pr
            .head_ref_name
            .as_deref()
            .filter(|branch| !branch.is_empty())
        {
            let source = cleanup_target
                .repo_full_name
                .as_deref()
                .unwrap_or(repo_full_name);
            let endpoint = git_ref_api_endpoint(source, "heads", branch);
            if let Err(error) = github_api_output(&cleanup_target, "DELETE", &endpoint, None) {
                let absent = error
                    .downcast_ref::<crate::retry::HttpFailure>()
                    .is_some_and(|failure| failure.status == 404);
                if !absent {
                    return Err(error).with_context(|| {
                        format!("PR merged, but failed to delete GitHub branch `{source}:{branch}`")
                    });
                }
            }
        }
    }

    Ok(())
}

pub(super) fn check_runs(
    target: &PrTarget,
    repo_full_name: &str,
    selector: &str,
    required_only: bool,
) -> Result<Vec<CheckRun>> {
    let pr = view(target, repo_full_name, selector)?;
    if required_only {
        let post = |body: &str| github_api_output(target, "POST", "graphql", Some(body));
        return required_check_runs(&post, repo_full_name, pr.number);
    }
    let sha = pr
        .head_ref_oid
        .as_deref()
        .filter(|sha| !sha.is_empty())
        .with_context(|| format!("could not determine head SHA for GitHub PR `{selector}`"))?;

    commit_check_runs(target, repo_full_name, sha)
}

pub(super) fn commit_check_runs(
    target: &PrTarget,
    repo_full_name: &str,
    sha: &str,
) -> Result<Vec<CheckRun>> {
    let get = |endpoint: &str| github_api_output(target, "GET", endpoint, None);
    read_commit_checks(&get, repo_full_name, sha)
}

const CHECKS_PAGE_SIZE: usize = 100;

const REQUIRED_CHECKS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!, $after: String) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 100, after: $after) { pageInfo { hasNextPage endCursor } nodes { __typename ... on CheckRun { name status conclusion detailsUrl isRequired(pullRequestNumber: $number) } ... on StatusContext { context state targetUrl isRequired(pullRequestNumber: $number) } } } } } } } } } }";

/// The review's required checks, as `gh pr checks --required` reads them:
/// the head commit's rollup filtered by GitHub's own `isRequired`.
fn required_check_runs(
    post: &dyn Fn(&str) -> Result<String>,
    repo_full_name: &str,
    number: u64,
) -> Result<Vec<CheckRun>> {
    let (owner, name) = repo_full_name
        .split_once('/')
        .with_context(|| format!("invalid GitHub repository name `{repo_full_name}`"))?;
    let mut after: Option<String> = None;
    let contexts = crate::providers::read_check_pages(|_| {
        let body = json!({
            "query": REQUIRED_CHECKS_QUERY,
            "variables": {"owner": owner, "name": name, "number": number, "after": after},
        })
        .to_string();
        let reply: serde_json::Value = serde_json::from_str(&post(&body)?)
            .context("failed to parse GitHub required checks JSON")?;
        if let Some(errors) = reply["errors"].as_array().filter(|e| !e.is_empty()) {
            let messages: Vec<&str> = errors
                .iter()
                .filter_map(|error| error["message"].as_str())
                .collect();
            return Err(anyhow::Error::new(crate::providers::ChecksNotRead(format!(
                "GitHub refused the required-checks query ({}). Give the token read access to checks and commit statuses, then retry.",
                messages.join("; ")
            ))));
        }
        let contexts = &reply["data"]["repository"]["pullRequest"]["commits"]["nodes"][0]["commit"]
            ["statusCheckRollup"]["contexts"];
        let nodes = contexts["nodes"].as_array().cloned().unwrap_or_default();
        let more = contexts["pageInfo"]["hasNextPage"].as_bool() == Some(true);
        after = contexts["pageInfo"]["endCursor"]
            .as_str()
            .map(str::to_string);
        Ok((nodes, more))
    })?;
    let lower =
        |node: &serde_json::Value, key: &str| node[key].as_str().map(str::to_ascii_lowercase);
    Ok(contexts
        .iter()
        .filter(|node| node["isRequired"].as_bool() == Some(true))
        .map(|node| match node["__typename"].as_str() {
            Some("StatusContext") => GitHubApiStatus {
                context: node["context"].as_str().map(str::to_string),
                state: lower(node, "state").unwrap_or_default(),
                target_url: node["targetUrl"].as_str().map(str::to_string),
            }
            .into(),
            _ => GitHubApiCheckRun {
                name: node["name"].as_str().unwrap_or("check").to_string(),
                status: lower(node, "status"),
                conclusion: lower(node, "conclusion"),
                html_url: node["detailsUrl"].as_str().map(str::to_string),
            }
            .into(),
        })
        .collect())
}

fn read_commit_checks(
    get: &dyn Fn(&str) -> Result<String>,
    repo_full_name: &str,
    sha: &str,
) -> Result<Vec<CheckRun>> {
    let sha = encode_path_component(sha);
    let mut runs: Vec<CheckRun> = crate::providers::read_check_pages(|page| {
        let output = get(&format!(
            "repos/{repo_full_name}/commits/{sha}/check-runs?per_page={CHECKS_PAGE_SIZE}&page={page}"
        ))?;
        let collection: GitHubApiCheckRunCollection =
            serde_json::from_str(&output).context("failed to parse GitHub check-runs API JSON")?;
        let more = collection.check_runs.len() == CHECKS_PAGE_SIZE;
        Ok((collection.check_runs, more))
    })?
    .into_iter()
    .map(Into::into)
    .collect();
    let statuses = crate::providers::read_check_pages(|page| {
        let output = get(&format!(
            "repos/{repo_full_name}/commits/{sha}/status?per_page={CHECKS_PAGE_SIZE}&page={page}"
        ))?;
        let collection: GitHubApiStatusCollection =
            serde_json::from_str(&output).context("failed to parse GitHub statuses API JSON")?;
        let more = collection.statuses.len() == CHECKS_PAGE_SIZE;
        Ok((collection.statuses, more))
    })?;
    runs.extend(statuses.into_iter().map(Into::into));
    Ok(runs)
}

fn pull_request_api_endpoint(repo_full_name: &str) -> String {
    format!("repos/{repo_full_name}/pulls")
}

fn pull_request_api_item_endpoint(repo_full_name: &str, number: u64) -> String {
    format!("{}/{number}", pull_request_api_endpoint(repo_full_name))
}

fn git_ref_api_endpoint(repo_full_name: &str, namespace: &str, name: &str) -> String {
    format!(
        "repos/{repo_full_name}/git/refs/{}/{}",
        encode_path_component(namespace),
        encode_path_allow_slash(name)
    )
}

fn pull_request_search_api_endpoint(
    repo_full_name: &str,
    head: &str,
    base: &str,
) -> Result<String> {
    let head_owner = repo_owner(repo_full_name)?;
    let head = if head.contains(':') {
        head.to_string()
    } else {
        format!("{head_owner}:{head}")
    };
    Ok(format!(
        "{}?state=all&head={}&base={}&per_page=1",
        pull_request_api_endpoint(repo_full_name),
        encode_query_component(&head),
        encode_query_component(base)
    ))
}

fn create_pull_request_payload(
    base: &str,
    head: &str,
    title: &str,
    body: &str,
    draft: bool,
) -> Result<String> {
    serde_json::to_string(&json!({
        "base": base,
        "head": head,
        "title": title,
        "body": body,
        "draft": draft,
    }))
    .context("failed to encode GitHub pull request payload")
}

fn repo_owner(repo_full_name: &str) -> Result<&str> {
    repo_full_name
        .split_once('/')
        .map(|(owner, _repo)| owner)
        .filter(|owner| !owner.is_empty())
        .with_context(|| format!("invalid GitHub repository name `{repo_full_name}`"))
}

fn selector_pr_number(selector: &str) -> Option<u64> {
    selector
        .trim()
        .parse()
        .ok()
        .or_else(|| pr_number_from_url(selector))
}

fn github_api_state(state: Option<&str>, merged: bool) -> Option<String> {
    if merged {
        return Some("MERGED".to_string());
    }
    state.map(|state| state.to_ascii_uppercase())
}

fn github_api_mergeable(mergeable: Option<bool>, mergeable_state: Option<&str>) -> Option<String> {
    // GitHub answers `null` / `unknown` while it computes mergeability.
    match (mergeable, mergeable_state) {
        (Some(true), _) => Some("MERGEABLE".to_string()),
        (None, _) | (_, Some("unknown" | "UNKNOWN")) => Some("UNKNOWN".to_string()),
        (Some(false), _) => Some("CONFLICTING".to_string()),
    }
}

impl From<GitHubApiCheckRun> for CheckRun {
    fn from(run: GitHubApiCheckRun) -> Self {
        let conclusion = run.conclusion.as_deref().unwrap_or("");
        let status = run.status.as_deref().unwrap_or("");
        let (state, bucket) = match (status, conclusion) {
            (_, "success") => (Some("SUCCESS".to_string()), Some("pass".to_string())),
            (_, "skipped" | "neutral") => {
                (Some("SKIPPED".to_string()), Some("skipping".to_string()))
            }
            (_, "failure" | "timed_out" | "action_required") => {
                (Some("FAILURE".to_string()), Some("fail".to_string()))
            }
            (_, "cancelled") => (Some("CANCELLED".to_string()), Some("cancel".to_string())),
            ("completed", _) => (Some("FAILURE".to_string()), Some("fail".to_string())),
            _ => (run.status.map(|state| state.to_ascii_uppercase()), None),
        };
        CheckRun {
            name: run.name,
            state,
            bucket,
            url: run.html_url,
        }
    }
}

impl From<GitHubApiStatus> for CheckRun {
    fn from(status: GitHubApiStatus) -> Self {
        let (state, bucket) = match status.state.as_str() {
            "success" => (Some("SUCCESS".to_string()), Some("pass".to_string())),
            "failure" | "error" => (Some("FAILURE".to_string()), Some("fail".to_string())),
            _ => (Some(status.state.to_ascii_uppercase()), None),
        };
        CheckRun {
            name: status.context.unwrap_or_else(|| "status".to_string()),
            state,
            bucket,
            url: status.target_url.filter(|url| !url.is_empty()),
        }
    }
}

pub(super) fn encode_query_component(input: &str) -> String {
    let mut encoded = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                write!(&mut encoded, "%{byte:02X}").expect("writing to a string cannot fail");
            }
        }
    }
    encoded
}

fn encode_path_component(input: &str) -> String {
    encode_path(input, false)
}

pub(super) fn encode_path_allow_slash(input: &str) -> String {
    encode_path(input, true)
}

fn encode_path(input: &str, allow_slash: bool) -> String {
    let mut encoded = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            b'/' if allow_slash => encoded.push('/'),
            _ => {
                use std::fmt::Write as _;
                write!(&mut encoded, "%{byte:02X}").expect("writing to a string cannot fail");
            }
        }
    }
    encoded
}

fn is_direct_fork(source: &serde_json::Value, upstream: &serde_json::Value) -> bool {
    source["fork"] == true
        && source["parent"]["id"].as_u64().is_some()
        && source["parent"]["id"] == upstream["id"]
}

pub(super) fn can_push(target: &PrTarget) -> Result<Option<bool>> {
    let name = target
        .repo_full_name
        .as_deref()
        .context("missing repository")?;
    let output = github_api_output(target, "GET", &format!("repos/{name}"), None)?;
    let repo: serde_json::Value =
        serde_json::from_str(&output).context("failed to parse GitHub repository JSON")?;
    Ok(repo["permissions"]["push"].as_bool())
}

pub(super) fn ensure_fork(
    target: &PrTarget,
    owner: Option<&str>,
    dry_run: bool,
) -> Result<crate::providers::ForkRepository> {
    let upstream_name = target
        .repo_full_name
        .as_deref()
        .context("missing upstream repository")?;
    let get = |endpoint: &str| -> Result<serde_json::Value> {
        Ok(serde_json::from_str(&github_api_output(
            target, "GET", endpoint, None,
        )?)?)
    };
    let upstream = get(&format!("repos/{upstream_name}"))?;
    let explicit_owner = owner.is_some();
    let owner = match owner {
        Some(owner) => owner.to_owned(),
        None => get("user")?["login"]
            .as_str()
            .context("GitHub user has no login")?
            .to_owned(),
    };
    let name = upstream["name"]
        .as_str()
        .context("GitHub repository has no name")?;
    let expected = format!("{owner}/{name}");
    match get(&format!("repos/{expected}")) {
        Ok(repo) if is_direct_fork(&repo, &upstream) => {
            return fork_repository(&repo, &owner, &upstream, true)
        }
        Ok(_) => {}
        Err(error) if is_not_found(&error) => {}
        Err(error) => return Err(error),
    }
    if dry_run {
        return Ok(crate::providers::ForkRepository {
            clone_url: format!("https://github.com/{expected}.git"),
            ssh_url: format!("git@github.com:{expected}.git"),
            full_name: expected,
            existed: false,
        });
    }
    let payload = match explicit_owner {
        true => json!({ "organization": owner }),
        false => json!({}),
    };
    // Returns the caller's existing fork, even a renamed one, instead of a second copy.
    let created: serde_json::Value = serde_json::from_str(&github_api_output(
        target,
        "POST",
        &format!("repos/{upstream_name}/forks"),
        Some(&payload.to_string()),
    )?)?;
    let full_name = created["full_name"]
        .as_str()
        .context("GitHub fork response has no full_name")?;
    let interval = std::time::Duration::from_millis(
        std::env::var("KNIT_FORK_POLL_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1000),
    );
    for _ in 0..60 {
        match get(&format!("repos/{full_name}")) {
            Ok(repo) => return fork_repository(&repo, &owner, &upstream, false),
            Err(error) if is_not_found(&error) => std::thread::sleep(interval),
            Err(error) => return Err(error),
        }
    }
    bail!("timed out waiting for GitHub to create {full_name}")
}

fn fork_repository(
    repo: &serde_json::Value,
    owner: &str,
    upstream: &serde_json::Value,
    existed: bool,
) -> Result<crate::providers::ForkRepository> {
    let full_name = repo["full_name"]
        .as_str()
        .context("fork has no full_name")?;
    let upstream_name = upstream["full_name"].as_str().unwrap_or_default();
    if !full_name
        .split_once('/')
        .is_some_and(|(login, _)| login.eq_ignore_ascii_case(owner))
        || !is_direct_fork(repo, upstream)
    {
        bail!("{full_name} is not a direct fork of {upstream_name} owned by {owner}");
    }
    Ok(crate::providers::ForkRepository {
        full_name: full_name.into(),
        clone_url: repo["clone_url"]
            .as_str()
            .context("fork has no clone_url")?
            .into(),
        ssh_url: repo["ssh_url"]
            .as_str()
            .context("fork has no ssh_url")?
            .into(),
        existed,
    })
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::retry::HttpFailure>()
        .is_some_and(|failure| failure.status == 404)
        || format!("{error:#}").contains("HTTP 404")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computing_mergeability_maps_to_unknown_not_conflict() {
        assert_eq!(
            github_api_mergeable(None, Some("unknown")).as_deref(),
            Some("UNKNOWN")
        );
        assert_eq!(github_api_mergeable(None, None).as_deref(), Some("UNKNOWN"));
        assert_eq!(
            github_api_mergeable(Some(false), Some("unknown")).as_deref(),
            Some("UNKNOWN")
        );
        assert_eq!(
            github_api_mergeable(Some(false), Some("dirty")).as_deref(),
            Some("CONFLICTING")
        );
        assert_eq!(
            github_api_mergeable(Some(true), Some("clean")).as_deref(),
            Some("MERGEABLE")
        );
    }

    #[test]
    fn maps_api_pull_request_user_to_author() {
        let json = r#"{"number":5,"html_url":"https://github.com/acme/backend/pull/5","user":{"login":"dana","avatar_url":"https://avatars.githubusercontent.com/u/1","html_url":"https://github.com/dana"}}"#;
        let pr: GitHubApiPullRequest = serde_json::from_str(json).unwrap();
        let author = pr.into_pull_request().author.expect("author");
        assert_eq!(author.login, "dana");
        assert_eq!(
            author.avatar_url.as_deref(),
            Some("https://avatars.githubusercontent.com/u/1")
        );
        assert_eq!(author.url.as_deref(), Some("https://github.com/dana"));
    }

    #[test]
    fn artifact_create_uses_repo_scoped_api_payload() {
        assert_eq!(
            pull_request_api_endpoint("acme/backend"),
            "repos/acme/backend/pulls"
        );
        assert_eq!(
            pull_request_search_api_endpoint("acme/backend", "knit/testbun", "main").unwrap(),
            "repos/acme/backend/pulls?state=all&head=acme%3Aknit%2Ftestbun&base=main&per_page=1"
        );

        let payload = create_pull_request_payload(
            "main",
            "knit/testbun",
            "feature title",
            "Body line one\nBody line two",
            true,
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();

        assert_eq!(value["base"], "main");
        assert_eq!(value["head"], "knit/testbun");
        assert_eq!(value["title"], "feature title");
        assert_eq!(value["body"], "Body line one\nBody line two");
        assert_eq!(value["draft"], true);
    }

    fn page_of(endpoint: &str) -> usize {
        endpoint
            .rsplit("page=")
            .next()
            .and_then(|page| page.parse().ok())
            .unwrap()
    }

    #[test]
    fn a_failing_status_past_the_first_page_fails_the_checks() {
        let get = |endpoint: &str| -> Result<String> {
            let page = page_of(endpoint);
            if endpoint.contains("/check-runs") {
                return Ok(r#"{"check_runs":[]}"#.to_string());
            }
            let statuses: Vec<serde_json::Value> = if page == 1 {
                (0..100)
                    .map(|n| json!({"context": format!("ci-{n}"), "state": "success"}))
                    .collect()
            } else {
                vec![json!({"context": "late", "state": "failure"})]
            };
            Ok(json!({ "statuses": statuses }).to_string())
        };
        let runs = read_commit_checks(&get, "acme/backend", "abc").unwrap();
        assert_eq!(runs.len(), 101);
        assert!(matches!(
            crate::providers::checks_state(&runs),
            crate::providers::ChecksState::Failed(name) if name == "late"
        ));
    }

    #[test]
    fn endless_check_pages_leave_the_checks_unread() {
        let get = |endpoint: &str| -> Result<String> {
            let runs: Vec<serde_json::Value> = (0..100)
                .map(|n| json!({"name": format!("{endpoint}-{n}"), "status": "completed", "conclusion": "success"}))
                .collect();
            Ok(json!({ "check_runs": runs }).to_string())
        };
        let error = read_commit_checks(&get, "acme/backend", "abc").unwrap_err();
        assert!(error.to_string().starts_with("checks not read:"), "{error}");
    }

    #[test]
    fn required_only_keeps_what_github_marks_required() {
        let calls = std::cell::RefCell::new(Vec::new());
        let post = |body: &str| -> Result<String> {
            let request: serde_json::Value = serde_json::from_str(body).unwrap();
            calls
                .borrow_mut()
                .push(request["variables"]["after"].clone());
            let (nodes, next) = if request["variables"]["after"].is_null() {
                (
                    json!([
                        {"__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "FAILURE", "isRequired": false},
                        {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS", "isRequired": true},
                    ]),
                    true,
                )
            } else {
                (
                    json!([{"__typename": "StatusContext", "context": "deploy", "state": "PENDING", "isRequired": true}]),
                    false,
                )
            };
            Ok(json!({"data": {"repository": {"pullRequest": {"commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {
                "pageInfo": {"hasNextPage": next, "endCursor": "c1"},
                "nodes": nodes,
            }}}}]}}}}})
            .to_string())
        };
        let runs = required_check_runs(&post, "acme/backend", 7).unwrap();
        let names: Vec<&str> = runs.iter().map(|run| run.name.as_str()).collect();
        assert_eq!(names, ["build", "deploy"]);
        assert_eq!(calls.borrow()[1], json!("c1"));
        assert!(matches!(
            crate::providers::checks_state(&runs),
            crate::providers::ChecksState::Pending
        ));

        let refused = |_: &str| -> Result<String> {
            Ok(json!({"errors": [{"message": "Resource not accessible by personal access token"}]}).to_string())
        };
        let error = required_check_runs(&refused, "acme/backend", 7).unwrap_err();
        assert!(error.to_string().starts_with("checks not read:"), "{error}");
    }

    #[test]
    fn merge_conflict_detection_matches_the_status_not_a_bare_409() {
        assert!(is_merge_conflict_text(
            "GitHub API request failed during merge: HTTP 409: Merge conflict"
        ));
        assert!(is_merge_conflict_text("gh: Merge conflict (HTTP 409)"));
        assert!(!is_merge_conflict_text(
            "GitHub API request failed during merge: HTTP 404: Branch knit/mgx-61409 not found"
        ));
    }
}
