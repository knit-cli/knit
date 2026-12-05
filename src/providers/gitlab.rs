use super::{
    cli_output, parse_pr_url, repo_scoped_args, CheckRun, Forge, PrTarget, PullRequest,
    MERGE_REQUEST_KIND,
};
use crate::bounded_http::send_for_text;
use crate::model::ForgeAuthor;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::ffi::OsString;

const CLI: &str = "glab";
/// One native API exchange finishes or fails within this. ureq applies it to
/// the socket; `send_for_text` holds the whole exchange to it on the clock.
const API_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// GitLab forge adapter, backed by the `glab` CLI. Review objects are merge requests.
pub struct GitLab;

#[derive(Debug, Deserialize)]
struct GitLabBranch {
    commit: GitLabBranchCommit,
}

#[derive(Debug, Deserialize)]
struct GitLabBranchCommit {
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct GlabMr {
    #[serde(default)]
    source_project_id: Option<u64>,
    iid: u64,
    web_url: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    target_branch: Option<String>,
    #[serde(default)]
    source_branch: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    work_in_progress: Option<bool>,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    detailed_merge_status: Option<String>,
    #[serde(default)]
    merge_status: Option<String>,
    #[serde(default)]
    merge_commit_sha: Option<String>,
    #[serde(default)]
    head_pipeline: Option<GlabPipeline>,
    #[serde(default)]
    pipeline: Option<GlabPipeline>,
    #[serde(default)]
    author: Option<GlabUser>,
}

#[derive(Debug, Deserialize)]
struct GlabUser {
    username: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    web_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GlabPipeline {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitLabApprovals {
    #[serde(default)]
    approved: bool,
}

#[derive(Debug, Deserialize)]
struct GitLabJob {
    #[serde(default)]
    name: Option<String>,
    status: String,
    #[serde(default)]
    web_url: Option<String>,
}

impl Forge for GitLab {
    fn id(&self) -> &'static str {
        "gitlab"
    }

    fn review_kind(&self) -> &'static str {
        MERGE_REQUEST_KIND
    }

    fn cli(&self) -> &'static str {
        CLI
    }

    fn repo_full_name(&self, remote: &str) -> Option<String> {
        full_name(remote)
    }

    fn find_existing(
        &self,
        target: &PrTarget,
        head: &str,
        base: &str,
    ) -> Result<Option<PullRequest>> {
        if target.repo_full_name.is_some() {
            let repo = resolve_repo(target)?;
            let endpoint = format!(
                "projects/{}/merge_requests?scope=all&source_branch={}&target_branch={}&per_page=1",
                encode_path_component(&repo),
                encode_query_component(head),
                encode_query_component(base)
            );
            let output = api_output(target, "GET", &endpoint, None)?;
            let mrs: Vec<GlabMr> =
                serde_json::from_str(&output).context("failed to parse GitLab MR list JSON")?;
            return mrs
                .into_iter()
                .next()
                .map(|mr| enrich_pull_request(target, &repo, mr))
                .transpose();
        }
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("mr"),
                OsString::from("list"),
                OsString::from("--source-branch"),
                OsString::from(head),
                OsString::from("--target-branch"),
                OsString::from(base),
                OsString::from("--all"),
                OsString::from("--output"),
                OsString::from("json"),
                OsString::from("--per-page"),
                OsString::from("1"),
            ],
        );
        let output = cli_output(CLI, target, args, None)?;
        if output.trim().is_empty() {
            return Ok(None);
        }
        let mrs: Vec<GlabMr> =
            serde_json::from_str(&output).context("failed to parse `glab mr list` JSON")?;
        let repo = resolve_repo(target)?;
        mrs.into_iter()
            .next()
            .map(|mr| enrich_pull_request(target, &repo, mr))
            .transpose()
    }

    fn create(
        &self,
        target: &PrTarget,
        base: &str,
        head: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<String> {
        if target.repo_full_name.is_some() {
            let repo = resolve_repo(target)?;
            let title = if draft && !title.starts_with("Draft:") {
                format!("Draft: {title}")
            } else {
                title.to_string()
            };
            let payload = serde_json::to_string(&json!({
                "source_branch": head,
                "target_branch": base,
                "title": title,
                "description": body,
            }))
            .context("failed to encode GitLab merge request payload")?;
            let output = api_output(
                target,
                "POST",
                &format!("projects/{}/merge_requests", encode_path_component(&repo)),
                Some(&payload),
            )?;
            let mr: GlabMr =
                serde_json::from_str(&output).context("failed to parse GitLab MR create JSON")?;
            return Ok(mr.web_url);
        }
        let mut args = vec![
            OsString::from("mr"),
            OsString::from("create"),
            OsString::from("--source-branch"),
            OsString::from(head),
            OsString::from("--target-branch"),
            OsString::from(base),
            OsString::from("--title"),
            OsString::from(title),
            OsString::from("--description"),
            OsString::from(body),
            OsString::from("--yes"),
        ];
        if draft {
            args.push(OsString::from("--draft"));
        }
        let args = repo_scoped_args(target, "--repo", args);
        let output = cli_output(CLI, target, args, None)?;
        parse_pr_url(&output).context("`glab mr create` did not print an MR URL")
    }

    fn view(&self, target: &PrTarget, selector: &str) -> Result<PullRequest> {
        let repo = resolve_repo(target)?;
        if target.repo_full_name.is_some() {
            let output = api_output(
                target,
                "GET",
                &format!(
                    "projects/{}/merge_requests/{}",
                    encode_path_component(&repo),
                    selector_iid(selector)
                ),
                None,
            )?;
            let mr: GlabMr =
                serde_json::from_str(&output).context("failed to parse GitLab MR API JSON")?;
            return enrich_pull_request(target, &repo, mr);
        }
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("mr"),
                OsString::from("view"),
                OsString::from(selector_iid(selector)),
                OsString::from("--output"),
                OsString::from("json"),
            ],
        );
        let output = cli_output(CLI, target, args, None)?;
        let mr: GlabMr =
            serde_json::from_str(&output).context("failed to parse `glab mr view` JSON")?;
        enrich_pull_request(target, &repo, mr)
    }

    fn merged_revision(&self, target: &PrTarget, publication_url: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Review {
            state: Option<String>,
            merge_commit_sha: Option<String>,
        }
        let output = if target.repo_full_name.is_some() {
            let repo = resolve_repo(target)?;
            api_output(
                target,
                "GET",
                &format!(
                    "projects/{}/merge_requests/{}",
                    encode_path_component(&repo),
                    selector_iid(publication_url)
                ),
                None,
            )?
        } else {
            // Keep checkout-mode authentication in glab, just like view/merge.
            cli_output(
                CLI,
                target,
                [
                    "mr",
                    "view",
                    &selector_iid(publication_url),
                    "--output",
                    "json",
                ],
                None,
            )?
        };
        let review: Review =
            serde_json::from_str(&output).context("failed to parse GitLab merged revision JSON")?;
        Ok(if review.state.as_deref() == Some("merged") {
            review.merge_commit_sha.filter(|sha| !sha.trim().is_empty())
        } else {
            None
        })
    }

    fn edit_body(&self, target: &PrTarget, selector: &str, body: &str) -> Result<()> {
        if target.repo_full_name.is_some() {
            return edit_merge_request(target, selector, &json!({ "description": body }), "body");
        }
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("mr"),
                OsString::from("update"),
                OsString::from(selector_iid(selector)),
                OsString::from("--description"),
                OsString::from(body),
            ],
        );
        cli_output(CLI, target, args, None)?;
        Ok(())
    }

    fn edit_title(&self, target: &PrTarget, selector: &str, title: &str) -> Result<()> {
        if target.repo_full_name.is_some() {
            return edit_merge_request(target, selector, &json!({ "title": title }), "title");
        }
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("mr"),
                OsString::from("update"),
                OsString::from(selector_iid(selector)),
                OsString::from("--title"),
                OsString::from(title),
            ],
        );
        cli_output(CLI, target, args, None)?;
        Ok(())
    }

    fn edit_base(&self, target: &PrTarget, selector: &str, base: &str) -> Result<()> {
        if target.repo_full_name.is_some() {
            return edit_merge_request(
                target,
                selector,
                &json!({ "target_branch": base }),
                "target",
            );
        }
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("mr"),
                OsString::from("update"),
                OsString::from(selector_iid(selector)),
                OsString::from("--target-branch"),
                OsString::from(base),
            ],
        );
        cli_output(CLI, target, args, None)?;
        Ok(())
    }

    fn merge(
        &self,
        target: &PrTarget,
        selector: &str,
        method: &str,
        delete_branch: bool,
        match_head: Option<&str>,
    ) -> Result<()> {
        if let Some(expected) = match_head.filter(|sha| !sha.is_empty()) {
            if let Some(actual) = self.view(target, selector)?.head_ref_oid {
                if !sha_matches(expected, &actual) {
                    bail!(
                        "GitLab MR {selector} head `{actual}` does not match expected `{expected}`; refusing to merge."
                    );
                }
            }
        }
        if target.repo_full_name.is_some() {
            let repo = resolve_repo(target)?;
            if method == "rebase" {
                api_output(
                    target,
                    "PUT",
                    &format!(
                        "projects/{}/merge_requests/{}/rebase",
                        encode_path_component(&repo),
                        selector_iid(selector)
                    ),
                    None,
                )?;
            } else if !matches!(method, "merge" | "squash") {
                bail!("unknown GitLab merge method `{method}`");
            }
            let mut payload = json!({
                "should_remove_source_branch": delete_branch,
                "squash": method == "squash",
            });
            if let Some(sha) = match_head {
                payload["sha"] = json!(sha);
            }
            let payload =
                serde_json::to_string(&payload).context("failed to encode GitLab merge payload")?;
            api_output(
                target,
                "PUT",
                &format!(
                    "projects/{}/merge_requests/{}/merge",
                    encode_path_component(&repo),
                    selector_iid(selector)
                ),
                Some(&payload),
            )?;
            return Ok(());
        }
        let mut args = vec![
            OsString::from("mr"),
            OsString::from("merge"),
            OsString::from(selector_iid(selector)),
            OsString::from("--yes"),
        ];
        match method {
            "merge" => {}
            "squash" => args.push(OsString::from("--squash")),
            "rebase" => args.push(OsString::from("--rebase")),
            other => bail!("unknown GitLab merge method `{other}`"),
        }
        if delete_branch {
            args.push(OsString::from("--remove-source-branch"));
        }
        let args = repo_scoped_args(target, "--repo", args);
        cli_output(CLI, target, args, None)?;
        Ok(())
    }

    fn native_revert(&self) -> bool {
        true
    }

    fn revert_pull_request(
        &self,
        target: &PrTarget,
        selector: &str,
        branch: &str,
        title: &str,
        body: &str,
    ) -> Result<String> {
        let repo = resolve_repo(target)?;
        let iid = selector_iid(selector);
        let mr = api_merge_request(target, &repo, &iid)?;
        let commit = mr
            .merge_commit_sha
            .as_deref()
            .filter(|sha| !sha.is_empty())
            .with_context(|| format!("GitLab MR {selector} has no merge commit to revert"))?;
        let target_branch = mr
            .target_branch
            .as_deref()
            .filter(|branch| !branch.is_empty())
            .context("GitLab MR has no target branch")?;
        let payload = serde_json::to_string(&json!({
            "branch": branch,
            "ref": target_branch,
        }))
        .context("failed to encode GitLab revert branch payload")?;
        let branches = format!(
            "projects/{}/repository/branches",
            encode_path_component(&repo)
        );
        // The branch name belongs to this revert: an earlier run that stopped
        // after creating it, or after reverting onto it, is continued.
        let reverted = match api_output(target, "POST", &branches, Some(&payload)) {
            Ok(_) => false,
            Err(error) if format!("{error:#}").contains("already exists") => {
                let output = api_output(
                    target,
                    "GET",
                    &format!("{branches}/{}", encode_path_component(branch)),
                    None,
                )?;
                let existing: GitLabBranch =
                    serde_json::from_str(&output).context("failed to parse GitLab branch JSON")?;
                existing
                    .commit
                    .message
                    .contains(&format!("This reverts commit {commit}"))
            }
            Err(error) => return Err(error),
        };
        if !reverted {
            let payload = serde_json::to_string(&json!({ "branch": branch }))
                .context("failed to encode GitLab commit revert payload")?;
            api_output(
                target,
                "POST",
                &format!(
                    "projects/{}/repository/commits/{}/revert",
                    encode_path_component(&repo),
                    encode_path_component(commit)
                ),
                Some(&payload),
            )?;
        }
        let payload = serde_json::to_string(&json!({
            "source_branch": branch,
            "target_branch": target_branch,
            "title": title,
            "description": body,
        }))
        .context("failed to encode GitLab revert MR payload")?;
        let output = api_output(
            target,
            "POST",
            &format!("projects/{}/merge_requests", encode_path_component(&repo)),
            Some(&payload),
        )?;
        let revert: GlabMr =
            serde_json::from_str(&output).context("failed to parse GitLab revert MR JSON")?;
        Ok(revert.web_url)
    }

    fn check_runs(
        &self,
        target: &PrTarget,
        selector: &str,
        _required_only: bool,
    ) -> Result<Vec<CheckRun>> {
        let repo = resolve_repo(target)?;
        let iid = selector_iid(selector);
        let endpoint = format!(
            "projects/{}/merge_requests/{iid}/pipelines?per_page=1",
            encode_path_component(&repo)
        );
        let pipelines_output = match api_output(target, "GET", &endpoint, None) {
            Ok(output) => Some(output),
            // Only access-shaped failures may use the synthetic CLI fallback;
            // transient API errors must not degrade into a passed CI gate.
            Err(error) if is_pipeline_access_error(&error) => None,
            Err(error) => return Err(error),
        };
        if let Some(output) = pipelines_output {
            let pipelines: Vec<GlabPipeline> = serde_json::from_str(&output)
                .context("failed to parse GitLab MR pipelines JSON")?;
            if let Some(pipeline) = pipelines.into_iter().next() {
                if let Some(id) = pipeline.id {
                    let jobs = read_pages(
                        target,
                        &format!(
                            "projects/{}/pipelines/{id}/jobs",
                            encode_path_component(&repo)
                        ),
                        "GitLab pipeline jobs",
                    )?;
                    if jobs.is_empty() {
                        // Trigger-only (parent/child) pipelines list no regular
                        // jobs; report the pipeline itself so an existing
                        // pipeline never reads as "no required checks".
                        return Ok(pipeline_check(Some(pipeline)));
                    }
                    return Ok(jobs.into_iter().map(Into::into).collect());
                }
                return Ok(pipeline_check(Some(pipeline)));
            }
            return Ok(Vec::new());
        }

        // Older `glab` versions or tokens without pipeline API access still
        // provide a useful single synthetic pipeline result.
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("mr"),
                OsString::from("view"),
                OsString::from(&iid),
                OsString::from("--output"),
                OsString::from("json"),
            ],
        );
        let output = cli_output(CLI, target, args, None)?;
        let mr: GlabMr =
            serde_json::from_str(&output).context("failed to parse `glab mr view` JSON")?;
        Ok(pipeline_check(mr.head_pipeline.or(mr.pipeline)))
    }
}

fn resolve_repo(target: &PrTarget) -> Result<String> {
    if let Some(repo) = target
        .repo_full_name
        .as_deref()
        .map(str::trim)
        .filter(|repo| !repo.is_empty())
    {
        return Ok(repo.to_string());
    }
    let remote = crate::git::git_output_optional(&target.cwd, ["remote", "get-url", "origin"])?
        .with_context(|| {
            format!(
                "could not resolve GitLab repository: no origin remote in {}",
                target.cwd.display()
            )
        })?;
    full_name(&remote).with_context(|| {
        format!(
            "could not parse a GitLab project path from origin `{}`",
            remote.trim()
        )
    })
}

fn api_merge_request(target: &PrTarget, repo: &str, iid: &str) -> Result<GlabMr> {
    let output = api_output(
        target,
        "GET",
        &format!(
            "projects/{}/merge_requests/{iid}",
            encode_path_component(repo)
        ),
        None,
    )?;
    serde_json::from_str(&output).context("failed to parse GitLab MR API JSON")
}

fn enrich_pull_request(target: &PrTarget, repo: &str, mr: GlabMr) -> Result<PullRequest> {
    let iid = mr.iid.to_string();
    let approval = api_output(
        target,
        "GET",
        &format!(
            "projects/{}/merge_requests/{iid}/approvals",
            encode_path_component(repo)
        ),
        None,
    )
    .ok()
    .and_then(|output| serde_json::from_str::<GitLabApprovals>(&output).ok())
    .is_some_and(|approval| approval.approved);
    let mut pr = into_pull_request(mr);
    if approval {
        pr.review_decision = Some("APPROVED".to_string());
    }
    Ok(pr)
}

fn edit_merge_request(
    target: &PrTarget,
    selector: &str,
    value: &serde_json::Value,
    label: &str,
) -> Result<()> {
    let repo = resolve_repo(target)?;
    let payload = serde_json::to_string(value)
        .with_context(|| format!("failed to encode GitLab MR {label} payload"))?;
    api_output(
        target,
        "PUT",
        &format!(
            "projects/{}/merge_requests/{}",
            encode_path_component(&repo),
            selector_iid(selector)
        ),
        Some(&payload),
    )?;
    Ok(())
}

pub(crate) fn commit_check_runs(target: &PrTarget, repo: &str, sha: &str) -> Result<Vec<CheckRun>> {
    let statuses = read_pages(
        target,
        &format!(
            "projects/{}/repository/commits/{}/statuses",
            encode_path_component(repo),
            encode_path_component(sha)
        ),
        "GitLab commit statuses",
    )?;
    Ok(statuses.into_iter().map(Into::into).collect())
}

const PAGE_SIZE: usize = 100;

/// Every page of a GitLab job or status list; GitLab always honours a page
/// size of 100, so a shorter page is the last one.
fn read_pages(target: &PrTarget, endpoint: &str, label: &str) -> Result<Vec<GitLabJob>> {
    super::read_check_pages(|page| {
        let output = api_output(
            target,
            "GET",
            &format!("{endpoint}?per_page={PAGE_SIZE}&page={page}"),
            None,
        )?;
        let items: Vec<GitLabJob> = serde_json::from_str(&output)
            .with_context(|| format!("failed to parse {label} JSON"))?;
        let more = items.len() == PAGE_SIZE;
        Ok((items, more))
    })
}

impl From<GitLabJob> for CheckRun {
    fn from(job: GitLabJob) -> Self {
        let (state, bucket) = gitlab_status_bucket(&job.status);
        CheckRun {
            name: job.name.unwrap_or_else(|| "job".to_string()),
            state: Some(state.to_string()),
            bucket: Some(bucket.to_string()),
            url: job.web_url,
        }
    }
}

fn gitlab_status_bucket(status: &str) -> (&'static str, &'static str) {
    match status.to_ascii_lowercase().as_str() {
        "success" => ("SUCCESS", "pass"),
        "failed" => ("FAILURE", "fail"),
        "canceled" | "cancelled" => ("CANCELLED", "cancel"),
        "skipped" | "manual" => ("SKIPPED", "skipping"),
        _ => ("RUNNING", "pending"),
    }
}

fn sha_matches(expected: &str, actual: &str) -> bool {
    expected.starts_with(actual) || actual.starts_with(expected)
}

fn api_output(
    target: &PrTarget,
    method: &str,
    endpoint: &str,
    body: Option<&str>,
) -> Result<String> {
    if target.repo_full_name.is_some()
        && (super::target_credential(target, "gitlab")?.is_some()
            || ["KNIT_GITLAB_TOKEN", "GITLAB_TOKEN"]
                .into_iter()
                .find_map(non_empty_env)
                .is_some())
    {
        return native_api_output(target, method, endpoint, body);
    }
    let mut args = vec![
        OsString::from("api"),
        OsString::from("--method"),
        OsString::from(method),
        OsString::from(endpoint),
    ];
    if body.is_some() {
        args.push(OsString::from("--input"));
        args.push(OsString::from("-"));
    }
    cli_output(CLI, target, args, body)
}

fn api_base(target: &PrTarget) -> Result<String> {
    if let Some(base) = std::env::var("KNIT_GITLAB_API_BASE")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
    {
        return Ok(base);
    }
    match target.repo_remote.as_deref() {
        Some(remote) => super::remote_api_base(remote, "/api/v4"),
        None => Ok("https://gitlab.com/api/v4".to_string()),
    }
}

fn native_api_output(
    target: &PrTarget,
    method: &str,
    endpoint: &str,
    body: Option<&str>,
) -> Result<String> {
    let credential = super::target_credential(target, "gitlab")?;
    let token = credential
        .as_ref()
        .map(|value| value.token.clone())
        .or_else(|| {
            ["KNIT_GITLAB_TOKEN", "GITLAB_TOKEN"]
                .into_iter()
                .find_map(non_empty_env)
        })
        .context("GitLab API access requires KNIT_GITLAB_TOKEN or GITLAB_TOKEN")?;
    let base = match &credential {
        Some(value) => super::bound_api_base(value)?,
        None => api_base(target)?,
    };
    let endpoint = endpoint.trim_start_matches('/');
    let operation = format!("{method} /{endpoint}");
    let agent = ureq::AgentBuilder::new()
        .redirects(if credential.is_some() { 0 } else { 5 })
        .timeout_connect(std::time::Duration::from_secs(5))
        .timeout(API_TIMEOUT)
        .resolver(ipv4_first_resolver as fn(&str) -> std::io::Result<Vec<std::net::SocketAddr>>)
        .build();
    let mut request = agent
        .request(method, &format!("{base}/{endpoint}"))
        .set("Accept", "application/json")
        .set("User-Agent", "knit")
        .set("PRIVATE-TOKEN", &token);
    if body.is_some() {
        request = request.set("Content-Type", "application/json");
    }
    match send_for_text(request, body, API_TIMEOUT) {
        Ok(reply) if !reply.rejected => reply
            .body
            .with_context(|| format!("failed to read GitLab API response for {operation}")),
        Ok(reply) => {
            let status = reply.status;
            let detail = reply.body.unwrap_or_default();
            let detail = credential
                .as_ref()
                .map(|value| value.redact(&detail))
                .unwrap_or(detail);
            if status == 401 || status == 403 {
                bail!(
                    "GitLab API request failed during {operation}: HTTP {status}: {}\n{}",
                    detail.trim(),
                    super::rejected_token_hint(
                        credential.as_ref(),
                        "KNIT_GITLAB_TOKEN or GITLAB_TOKEN"
                    )
                );
            }
            bail!(
                "GitLab API request failed during {operation}: HTTP {status}: {}",
                detail.trim()
            );
        }
        Err(error) => bail!("GitLab API request failed during {operation}: {error}"),
    }
}

fn is_pipeline_access_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let message = cause.to_string().to_ascii_lowercase();
        message.contains("http 401")
            || message.contains("http 403")
            || message.contains("http 404")
            || message.contains("unauthorized")
            || message.contains("forbidden")
            || message.contains("not found")
            || message.contains("insufficient_scope")
    })
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn ipv4_first_resolver(netloc: &str) -> std::io::Result<Vec<std::net::SocketAddr>> {
    use std::net::ToSocketAddrs;
    let all = netloc.to_socket_addrs()?.collect::<Vec<_>>();
    let v4 = all
        .iter()
        .copied()
        .filter(std::net::SocketAddr::is_ipv4)
        .collect::<Vec<_>>();
    Ok(if v4.is_empty() { all } else { v4 })
}

fn encode_query_component(input: &str) -> String {
    encode(input)
}

fn encode_path_component(input: &str) -> String {
    encode(input)
}

fn encode(input: &str) -> String {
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

fn pipeline_check(pipeline: Option<GlabPipeline>) -> Vec<CheckRun> {
    let Some(status) = pipeline.and_then(|pipeline| pipeline.status) else {
        return Vec::new();
    };
    let (state, bucket) = match status.as_str() {
        "success" => ("SUCCESS", "pass"),
        "failed" => ("FAILURE", "fail"),
        "canceled" | "cancelled" => ("CANCELLED", "cancel"),
        "skipped" | "manual" => ("SKIPPED", "skipping"),
        _ => ("RUNNING", "pending"),
    };
    vec![CheckRun {
        name: format!("pipeline ({status})"),
        state: Some(state.to_string()),
        bucket: Some(bucket.to_string()),
        url: None,
    }]
}

fn into_pull_request(mr: GlabMr) -> PullRequest {
    let draft = mr.draft.or(mr.work_in_progress).unwrap_or(false);
    let merge_status = mr.detailed_merge_status.or(mr.merge_status);
    PullRequest {
        source_repository: mr.source_project_id.map(|id| format!("project:{id}")),
        number: mr.iid,
        url: mr.web_url,
        state: Some(normalize_state(mr.state.as_deref())),
        title: mr.title,
        base_ref_name: mr.target_branch,
        head_ref_name: mr.source_branch,
        body: mr.description,
        is_draft: Some(draft),
        head_ref_oid: mr.sha,
        mergeable: gitlab_mergeable(merge_status.as_deref()),
        merge_state_status: merge_status.map(|status| status.to_ascii_uppercase()),
        review_decision: None,
        author: mr.author.map(|user| ForgeAuthor {
            login: user.username,
            name: user.name,
            avatar_url: user.avatar_url,
            url: user.web_url,
        }),
    }
}

fn gitlab_mergeable(status: Option<&str>) -> Option<String> {
    match status?.to_ascii_lowercase().as_str() {
        "mergeable" | "can_be_merged" => Some("MERGEABLE".to_string()),
        "conflict" | "conflicts" | "cannot_be_merged" => Some("CONFLICTING".to_string()),
        "checking" | "unchecked" | "preparing" | "cannot_be_merged_recheck" => {
            Some("UNKNOWN".to_string())
        }
        _ => None,
    }
}

/// Map GitLab MR state onto Knit's canonical uppercase states.
fn normalize_state(state: Option<&str>) -> String {
    match state.unwrap_or("").to_ascii_lowercase().as_str() {
        "opened" => "OPEN",
        "merged" => "MERGED",
        "closed" => "CLOSED",
        "locked" => "LOCKED",
        _ => "UNKNOWN",
    }
    .to_string()
}

/// `glab` accepts an MR IID; recover it from a recorded URL when needed.
fn selector_iid(selector: &str) -> String {
    if selector.chars().all(|ch| ch.is_ascii_digit()) && !selector.is_empty() {
        return selector.to_string();
    }
    selector
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| selector.to_string())
}

/// Parse `group/project` (including nested subgroups) from a GitLab remote URL.
pub(crate) fn full_name(remote: &str) -> Option<String> {
    let remote = remote.trim().trim_end_matches(".git");
    let host = super::remote_host(remote)?;
    let index = remote.find(&host)?;
    let suffix = remote[index + host.len()..].trim_start_matches([':', '/']);
    if suffix.is_empty() || !suffix.contains('/') {
        return None;
    }
    Some(suffix.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checking_merge_status_maps_to_unknown_not_conflict() {
        for status in [
            "checking",
            "unchecked",
            "preparing",
            "cannot_be_merged_recheck",
        ] {
            assert_eq!(
                gitlab_mergeable(Some(status)).as_deref(),
                Some("UNKNOWN"),
                "{status}"
            );
        }
        assert_eq!(
            gitlab_mergeable(Some("conflict")).as_deref(),
            Some("CONFLICTING")
        );
    }

    #[test]
    fn maps_mr_author() {
        let json = r#"{"iid":3,"web_url":"https://gitlab.com/acme/backend/-/merge_requests/3","author":{"username":"dana","name":"Dana Ruiz","avatar_url":"https://gitlab.com/uploads/dana.png","web_url":"https://gitlab.com/dana"}}"#;
        let pr = into_pull_request(serde_json::from_str(json).unwrap());
        let author = pr.author.expect("author");
        assert_eq!(author.login, "dana");
        assert_eq!(author.name.as_deref(), Some("Dana Ruiz"));
        assert_eq!(
            author.avatar_url.as_deref(),
            Some("https://gitlab.com/uploads/dana.png")
        );
        assert_eq!(author.url.as_deref(), Some("https://gitlab.com/dana"));
    }

    #[test]
    fn parses_nested_full_name() {
        assert_eq!(
            full_name("https://gitlab.com/acme/team/backend.git").as_deref(),
            Some("acme/team/backend")
        );
        assert_eq!(
            full_name("git@gitlab.com:acme/backend.git").as_deref(),
            Some("acme/backend")
        );
    }

    #[test]
    fn maps_mr_json_to_pull_request() {
        let json = r#"{"source_project_id":42,"iid":12,"web_url":"https://gitlab.com/acme/backend/-/merge_requests/12","state":"opened","title":"t","target_branch":"main","source_branch":"knit/x","description":"body","draft":true,"sha":"deadbeef","head_pipeline":{"status":"running"}}"#;
        let mr: GlabMr = serde_json::from_str(json).unwrap();
        let pr = into_pull_request(mr);
        assert_eq!(pr.number, 12);
        assert_eq!(pr.source_repository.as_deref(), Some("project:42"));
        assert_eq!(pr.state.as_deref(), Some("OPEN"));
        assert_eq!(pr.base_ref_name.as_deref(), Some("main"));
        assert_eq!(pr.is_draft, Some(true));
        assert_eq!(pr.head_ref_oid.as_deref(), Some("deadbeef"));
    }

    #[test]
    fn pipeline_status_maps_to_check_bucket() {
        let runs = pipeline_check(Some(GlabPipeline {
            id: None,
            status: Some("failed".to_string()),
        }));
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].bucket.as_deref(), Some("fail"));
        assert!(pipeline_check(None).is_empty());
    }

    #[test]
    fn selector_iid_recovers_from_url() {
        assert_eq!(
            selector_iid("https://gitlab.com/acme/backend/-/merge_requests/12"),
            "12"
        );
        assert_eq!(selector_iid("7"), "7");
    }
}

#[cfg(test)]
mod published_host_tests {
    use super::*;

    #[test]
    fn native_base_uses_explicit_remote_host() {
        let mut target = PrTarget::explicit(".", "upstream/widget");
        target.repo_remote = Some("https://review.example.test/upstream/widget.git".into());
        let override_base = std::env::var("KNIT_GITLAB_API_BASE")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty());
        assert_eq!(
            api_base(&target).unwrap(),
            override_base
                .clone()
                .unwrap_or_else(|| "https://review.example.test/api/v4".into())
        );
        target.repo_remote = Some("https://review.example.test:8443/upstream/widget.git".into());
        assert_eq!(
            api_base(&target).unwrap(),
            override_base
                .clone()
                .unwrap_or_else(|| "https://review.example.test:8443/api/v4".into())
        );
        target.repo_remote = None;
        assert_eq!(
            api_base(&target).unwrap(),
            override_base.unwrap_or_else(|| "https://gitlab.com/api/v4".into())
        );
    }
}
