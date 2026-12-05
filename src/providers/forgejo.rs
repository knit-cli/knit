use super::{
    cli_output, parse_pr_url, repo_scoped_args, CheckRun, Forge, PrTarget, PullRequest,
    PULL_REQUEST_KIND,
};
use crate::bounded_http::send_for_text;
use crate::model::ForgeAuthor;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::ffi::OsString;

const CLI: &str = "tea";
/// One native API attempt finishes or fails within this. ureq applies it to
/// the socket; `send_for_text` holds the whole exchange to it on the clock.
const API_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const LIST_FIELDS: &str = "index,state,title,head,base,url";

/// Codeberg / Forgejo / Gitea adapter, backed by the `tea` CLI.
///
/// `tea` exposes pull requests; its `--output json` keys vary across versions, so
/// the JSON model below accepts several aliases. Commit-status checks are not
/// surfaced by `tea`, so landing treats Forgejo PRs as having no required checks.
pub struct Forgejo;

#[derive(Debug, Default, Deserialize)]
struct TeaPr {
    #[serde(default, alias = "Index", alias = "number", alias = "Number")]
    index: Option<u64>,
    #[serde(default, alias = "URL", alias = "html_url", alias = "HTMLURL")]
    url: Option<String>,
    #[serde(default, alias = "State")]
    state: Option<String>,
    #[serde(default, alias = "Title")]
    title: Option<String>,
    #[serde(default, alias = "Head")]
    head: Option<String>,
    #[serde(default, alias = "Base")]
    base: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MergeRevision {
    merged: Option<bool>,
    merge_commit_sha: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ForgejoApiPr {
    #[serde(default, alias = "index")]
    number: u64,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    head: ForgejoApiRef,
    base: ForgejoApiRef,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    mergeable: Option<bool>,
    #[serde(default)]
    user: Option<ForgejoApiUser>,
}

#[derive(Debug, Deserialize)]
struct ForgejoApiUser {
    login: String,
    #[serde(default)]
    full_name: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ForgejoApiRef {
    #[serde(rename = "ref")]
    ref_name: String,
    #[serde(default)]
    sha: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ForgejoReview {
    #[serde(default)]
    state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ForgejoStatusCollection {
    #[serde(default)]
    statuses: Option<Vec<ForgejoStatus>>,
    #[serde(default)]
    total_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ForgejoStatus {
    #[serde(default)]
    context: Option<String>,
    state: String,
    #[serde(default)]
    target_url: Option<String>,
}

impl Forge for Forgejo {
    fn id(&self) -> &'static str {
        "forgejo"
    }

    fn review_kind(&self) -> &'static str {
        PULL_REQUEST_KIND
    }

    fn cli(&self) -> &'static str {
        CLI
    }

    fn repo_full_name(&self, remote: &str) -> Option<String> {
        full_name(remote)
    }

    // Forgejo reports `mergeable: false` while it is still checking a review,
    // the same answer it gives for a real conflict.
    fn mergeability_provisional(&self, pr: &PullRequest) -> bool {
        pr.mergeability_computing() || pr.is_conflicting()
    }

    fn find_existing(
        &self,
        target: &PrTarget,
        head: &str,
        base: &str,
    ) -> Result<Option<PullRequest>> {
        let api = use_api(target)?;
        let repo = if api {
            resolve_repo(target)?
        } else {
            TEA_REPO.to_string()
        };
        let Some(pr) = find_review(&|endpoint| get(target, api, endpoint), &repo, head, base)?
        else {
            return Ok(None);
        };
        if api {
            enrich_api_pr(target, &repo, pr).map(Some)
        } else {
            Ok(Some(api_pull_request(pr, false)))
        }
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
        let title = if draft && !title.starts_with("Draft:") {
            format!("Draft: {title}")
        } else {
            title.to_string()
        };
        if use_api(target)? {
            let repo = resolve_repo(target)?;
            let payload = serde_json::to_string(&json!({
                "head": head,
                "base": base,
                "title": title,
                "body": body,
            }))
            .context("failed to encode Forgejo pull request payload")?;
            let output = api_output(
                target,
                "POST",
                &format!("repos/{repo}/pulls"),
                Some(&payload),
            )?;
            let pr: ForgejoApiPr = serde_json::from_str(&output)
                .context("failed to parse Forgejo pull create JSON")?;
            return Ok(pr.html_url);
        }
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("pr"),
                OsString::from("create"),
                OsString::from("--head"),
                OsString::from(head),
                OsString::from("--base"),
                OsString::from(base),
                OsString::from("--title"),
                OsString::from(&title),
                OsString::from("--description"),
                OsString::from(body),
            ],
        );
        let output = cli_output(CLI, target, args, None)?;
        if let Some(url) = parse_pr_url(&output) {
            return Ok(url);
        }
        // Some `tea` versions print only a confirmation; recover the URL by listing.
        self.find_existing(target, head, base)?
            .map(|pr| pr.url)
            .context("`tea pr create` did not print a PR URL")
    }

    fn view(&self, target: &PrTarget, selector: &str) -> Result<PullRequest> {
        if target.repo_full_name.is_some()
            && super::target_credential(target, "forgejo")?.is_none()
            && api_token().is_none()
        {
            return tea_explicit_view(target, selector);
        }
        if use_api(target)? {
            let repo = resolve_repo(target)?;
            let output = api_output(
                target,
                "GET",
                &format!("repos/{repo}/pulls/{}", selector_index(selector)),
                None,
            )?;
            let pr: ForgejoApiPr =
                serde_json::from_str(&output).context("failed to parse Forgejo pull JSON")?;
            return enrich_api_pr(target, &repo, pr);
        }
        let index = selector_index(selector);
        self.list(target, "all")?
            .into_iter()
            .find(|pr| pr.index.map(|value| value.to_string()).as_deref() == Some(&index))
            .map(into_pull_request)
            .with_context(|| format!("no Forgejo PR found for selector `{selector}`"))
    }

    fn merged_revision(&self, target: &PrTarget, publication_url: &str) -> Result<Option<String>> {
        let review: MergeRevision = if use_api(target)? {
            let repo = resolve_repo(target)?;
            let output = api_output(
                target,
                "GET",
                &format!("repos/{repo}/pulls/{}", selector_index(publication_url)),
                None,
            )?;
            serde_json::from_str(&output).context("failed to parse Forgejo merged revision JSON")?
        } else {
            tea_merge_metadata(target, publication_url)?
        };
        Ok(if review.merged == Some(true) {
            review.merge_commit_sha.filter(|sha| !sha.trim().is_empty())
        } else {
            None
        })
    }

    fn edit_body(&self, target: &PrTarget, selector: &str, body: &str) -> Result<()> {
        if use_api(target)? {
            return edit_api_pr(target, selector, &json!({ "body": body }));
        }
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("pr"),
                OsString::from("edit"),
                OsString::from(selector_index(selector)),
                OsString::from("--description"),
                OsString::from(body),
            ],
        );
        cli_output(CLI, target, args, None)?;
        Ok(())
    }

    fn edit_title(&self, target: &PrTarget, selector: &str, title: &str) -> Result<()> {
        edit_api_pr(target, selector, &json!({ "title": title }))
    }

    fn edit_base(&self, target: &PrTarget, selector: &str, base: &str) -> Result<()> {
        edit_api_pr(target, selector, &json!({ "base": base }))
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
                        "Forgejo PR {selector} head `{actual}` does not match expected `{expected}`; refusing to merge."
                    );
                }
            }
        }
        let style = match method {
            "merge" => "merge",
            "squash" => "squash",
            "rebase" => "rebase",
            other => bail!("unknown Forgejo merge method `{other}`"),
        };
        if use_api(target)? {
            let repo = resolve_repo(target)?;
            let payload = serde_json::to_string(&json!({
                "Do": style,
                "delete_branch_after_merge": delete_branch,
            }))
            .context("failed to encode Forgejo merge payload")?;
            api_output(
                target,
                "POST",
                &format!("repos/{repo}/pulls/{}/merge", selector_index(selector)),
                Some(&payload),
            )?;
            return Ok(());
        }
        // Older tea list JSON contains branch names, not a merged commit identity.
        // Check the authenticated raw metadata capability before any source mutation.
        tea_merge_metadata(target, selector)?;
        let mut args = vec![
            OsString::from("pr"),
            OsString::from("merge"),
            OsString::from(selector_index(selector)),
            OsString::from("--style"),
            OsString::from(style),
        ];
        if delete_branch {
            args.push(OsString::from("--delete-branch"));
        }
        let args = repo_scoped_args(target, "--repo", args);
        cli_output(CLI, target, args, None)?;
        Ok(())
    }

    fn check_runs(
        &self,
        target: &PrTarget,
        selector: &str,
        _required_only: bool,
    ) -> Result<Vec<CheckRun>> {
        if use_api(target)? {
            let repo = resolve_repo(target)?;
            let sha = self
                .view(target, selector)?
                .head_ref_oid
                .filter(|sha| !sha.is_empty())
                .with_context(|| format!("could not determine Forgejo PR head for `{selector}`"))?;
            return commit_check_runs(target, &repo, &sha);
        }
        // Without an API token the statuses are read through tea's own login.
        let read = || -> Result<Vec<CheckRun>> {
            let output = get(
                target,
                false,
                &format!("repos/{TEA_REPO}/pulls/{}", selector_index(selector)),
            )?;
            let pr: serde_json::Value =
                serde_json::from_str(&output).context("failed to parse Forgejo pull JSON")?;
            let sha = pr["head"]["sha"]
                .as_str()
                .filter(|sha| !sha.is_empty())
                .with_context(|| format!("could not determine Forgejo PR head for `{selector}`"))?;
            read_statuses(&|endpoint| get(target, false, endpoint), TEA_REPO, sha)
        };
        read().map_err(|error| {
            if error
                .chain()
                .any(|cause| cause.downcast_ref::<super::ChecksNotRead>().is_some())
            {
                return error;
            }
            anyhow::Error::new(super::ChecksNotRead(format!(
                "`tea api` could not read the commit statuses ({error:#}). Use a tea version with `tea api`, or set KNIT_FORGEJO_TOKEN (or save a credential with `knit auth add <name> --provider forgejo`) so Knit reads them through the API."
            )))
        })
    }
}

impl Forgejo {
    fn list(&self, target: &PrTarget, state: &str) -> Result<Vec<TeaPr>> {
        let args = repo_scoped_args(
            target,
            "--repo",
            vec![
                OsString::from("pr"),
                OsString::from("list"),
                OsString::from("--state"),
                OsString::from(state),
                OsString::from("--fields"),
                OsString::from(LIST_FIELDS),
                OsString::from("--output"),
                OsString::from("json"),
            ],
        );
        let output = cli_output(CLI, target, args, None)?;
        if output.trim().is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str(&output).context("failed to parse `tea pr list` JSON")
    }
}

fn tea_explicit_view(target: &PrTarget, selector: &str) -> Result<PullRequest> {
    let remote = target.repo_remote.as_deref().context(
        "Explicit Forgejo CLI reads require a repository URL to select a saved tea login",
    )?;
    let (host, _) = crate::auth::remote_target(remote)?;
    let output = cli_output(CLI, target, ["logins", "list", "--output", "json"], None)?;
    let login = tea_login_for_host(&output, &host)?;
    let endpoint = format!(
        "repos/{}/pulls/{}",
        resolve_repo(target)?,
        selector_index(selector)
    );
    let output = cli_output(
        CLI,
        target,
        ["api", "--method", "GET", "--login", &login, &endpoint],
        None,
    )?;
    let pr: ForgejoApiPr =
        serde_json::from_str(&output).context("failed to parse Forgejo pull JSON")?;
    Ok(api_pull_request(pr, false))
}

fn tea_login_for_host(output: &str, host: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Login {
        #[serde(alias = "Name")]
        name: String,
        #[serde(alias = "URL")]
        url: String,
    }
    let logins: Vec<Login> =
        serde_json::from_str(output).context("failed to parse tea login metadata")?;
    let matches = logins
        .iter()
        .filter(|login| {
            // Match the API server, not SSHHost or the default-login flag.
            crate::auth::remote_target(&format!("{}/owner/repo", login.url.trim_end_matches('/')))
                .is_ok_and(|(server, path)| server == host && path == "owner/repo")
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [login] if !login.name.trim().is_empty() => Ok(login.name.clone()),
        [] => bail!("No saved tea login matches the explicit Forgejo host `{host}`"),
        _ => bail!("Ambiguous saved tea logins for explicit Forgejo host `{host}`"),
    }
}

/// `tea api` uses tea's saved login and repository context. List fields such as
/// `head` and `base-commit` are not evidence of the commit produced by a merge.
fn tea_merge_metadata(target: &PrTarget, selector: &str) -> Result<MergeRevision> {
    let endpoint = format!(
        "repos/{{owner}}/{{repo}}/pulls/{}",
        selector_index(selector)
    );
    let output = cli_output(CLI, target, ["api", "--method", "GET", &endpoint], None)
        .context("cannot establish authoritative Forgejo merge metadata before merging; use a tea version with authenticated `tea api` support, or configure native Forgejo credentials")?;
    let review: MergeRevision = serde_json::from_str(&output)
        .context("tea api did not return valid Forgejo merge metadata")?;
    if review.merged.is_none() {
        bail!("tea api response lacks confirmed merge state; refusing to infer a merged revision from branch or feature heads");
    }
    Ok(review)
}

fn use_api(target: &PrTarget) -> Result<bool> {
    Ok(super::target_credential(target, "forgejo")?.is_some()
        || target.repo_full_name.is_some()
        || api_token().is_some())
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
                "could not resolve Forgejo repository: no origin remote in {}",
                target.cwd.display()
            )
        })?;
    full_name(&remote).with_context(|| {
        format!(
            "could not parse a Forgejo owner/repository from origin `{}`",
            remote.trim()
        )
    })
}

fn enrich_api_pr(target: &PrTarget, repo: &str, pr: ForgejoApiPr) -> Result<PullRequest> {
    let index = pr.number;
    let approved = api_output(
        target,
        "GET",
        &format!("repos/{repo}/pulls/{index}/reviews"),
        None,
    )
    .ok()
    .and_then(|output| serde_json::from_str::<Vec<ForgejoReview>>(&output).ok())
    .is_some_and(|reviews| {
        reviews.iter().any(|review| {
            review
                .state
                .as_deref()
                .is_some_and(|state| state.eq_ignore_ascii_case("APPROVED"))
        })
    });
    Ok(api_pull_request(pr, approved))
}

fn api_pull_request(pr: ForgejoApiPr, approved: bool) -> PullRequest {
    PullRequest {
        source_repository: None,
        number: pr.number,
        url: pr.html_url,
        state: Some(if pr.merged {
            "MERGED".to_string()
        } else {
            normalize_state(pr.state.as_deref())
        }),
        title: pr.title,
        base_ref_name: Some(pr.base.ref_name),
        head_ref_name: Some(pr.head.ref_name),
        body: pr.body,
        is_draft: pr.draft,
        head_ref_oid: pr.head.sha,
        mergeable: pr.mergeable.map(|mergeable| {
            if mergeable {
                "MERGEABLE".to_string()
            } else {
                "CONFLICTING".to_string()
            }
        }),
        merge_state_status: None,
        review_decision: approved.then(|| "APPROVED".to_string()),
        author: pr.user.map(|user| ForgeAuthor {
            login: user.login,
            name: user.full_name,
            avatar_url: user.avatar_url,
            url: user.html_url,
        }),
    }
}

fn edit_api_pr(target: &PrTarget, selector: &str, value: &serde_json::Value) -> Result<()> {
    let repo = resolve_repo(target)?;
    let payload =
        serde_json::to_string(value).context("failed to encode Forgejo pull edit payload")?;
    api_output(
        target,
        "PATCH",
        &format!("repos/{repo}/pulls/{}", selector_index(selector)),
        Some(&payload),
    )?;
    Ok(())
}

pub(crate) fn commit_check_runs(target: &PrTarget, repo: &str, sha: &str) -> Result<Vec<CheckRun>> {
    read_statuses(&|endpoint| get(target, true, endpoint), repo, sha)
}

/// The repository path `tea api` fills in from its own repository context.
const TEA_REPO: &str = "{owner}/{repo}";
const PULL_PAGE_SIZE: usize = 50;

/// A Forgejo API read, through the native API or through `tea api`.
fn get(target: &PrTarget, api: bool, endpoint: &str) -> Result<String> {
    if api {
        api_output(target, "GET", endpoint, None)
    } else {
        cli_output(CLI, target, ["api", "--method", "GET", endpoint], None)
    }
}

/// The review from `head` into `base`, however old. The exact-match endpoint
/// answers at once where the server has it; otherwise every page is read.
fn find_review(
    get: &dyn Fn(&str) -> Result<String>,
    repo: &str,
    head: &str,
    base: &str,
) -> Result<Option<ForgejoApiPr>> {
    let matches = |pr: &ForgejoApiPr| pr.head.ref_name == head && pr.base.ref_name == base;
    if !base.contains('/') {
        let exact = format!(
            "repos/{repo}/pulls/{}/{}",
            encode_path_component(base),
            encode_path_allow_slash(head)
        );
        match get(&exact) {
            Ok(output) => {
                if let Some(pr) = serde_json::from_str::<ForgejoApiPr>(&output)
                    .ok()
                    .filter(matches)
                {
                    return Ok(Some(pr));
                }
            }
            Err(error) if is_not_found(&error) => {
                if get("version")
                    .ok()
                    .is_some_and(|output| exact_lookup_supported(&output))
                {
                    return Ok(None);
                }
            }
            Err(error) => return Err(error),
        }
    }
    for page in 1.. {
        let output = get(&format!(
            "repos/{repo}/pulls?state=all&limit={PULL_PAGE_SIZE}&page={page}"
        ))?;
        let prs: Vec<ForgejoApiPr> =
            serde_json::from_str(&output).context("failed to parse Forgejo pull list JSON")?;
        // A server may cap pages below the requested size, so only an empty
        // page ends the list.
        if prs.is_empty() {
            break;
        }
        if let Some(pr) = prs.into_iter().find(matches) {
            return Ok(Some(pr));
        }
    }
    Ok(None)
}

fn is_not_found(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    message.contains("http 404") || message.contains("404 not found")
}

/// Whether `GET /version` names a server with the base/head lookup: Gitea
/// 1.17 and later, and every Forgejo on its own numbering (7.0 onwards).
fn exact_lookup_supported(output: &str) -> bool {
    #[derive(Deserialize)]
    struct Version {
        version: String,
    }
    let Ok(Version { version }) = serde_json::from_str(output) else {
        return false;
    };
    let mut numbers = version
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse::<u64>().ok());
    match (numbers.next().flatten(), numbers.next().flatten()) {
        (Some(major), _) if major >= 2 => true,
        (Some(1), Some(minor)) => minor >= 17,
        _ => false,
    }
}

fn read_statuses(
    get: &dyn Fn(&str) -> Result<String>,
    repo: &str,
    sha: &str,
) -> Result<Vec<CheckRun>> {
    let mut seen = 0;
    let statuses = super::read_check_pages(|page| {
        let output = get(&format!(
            "repos/{repo}/commits/{}/status?limit={PULL_PAGE_SIZE}&page={page}",
            encode_path_component(sha)
        ))?;
        let collection: ForgejoStatusCollection =
            serde_json::from_str(&output).context("failed to parse Forgejo commit status JSON")?;
        let statuses = collection.statuses.unwrap_or_default();
        seen += statuses.len();
        // Servers that ignore `page` answer every page with the full list;
        // the total stops the reading after the first.
        let more = !statuses.is_empty()
            && collection
                .total_count
                .map_or(statuses.len() >= PULL_PAGE_SIZE, |total| {
                    seen < total as usize
                });
        Ok((statuses, more))
    })?;
    Ok(statuses.into_iter().map(Into::into).collect())
}

impl From<ForgejoStatus> for CheckRun {
    fn from(status: ForgejoStatus) -> Self {
        let (state, bucket) = forgejo_status_bucket(&status.state);
        CheckRun {
            name: status.context.unwrap_or_else(|| "status".to_string()),
            state: Some(state.to_string()),
            bucket: Some(bucket.to_string()),
            url: status.target_url.filter(|url| !url.is_empty()),
        }
    }
}

fn forgejo_status_bucket(status: &str) -> (&'static str, &'static str) {
    match status.to_ascii_lowercase().as_str() {
        "success" => ("SUCCESS", "pass"),
        "failure" | "error" => ("FAILURE", "fail"),
        "cancelled" | "canceled" => ("CANCELLED", "cancel"),
        "warning" => ("SKIPPED", "skipping"),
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
    let credential = super::target_credential(target, "forgejo")?;
    let token = credential
        .as_ref()
        .map(|value| value.token.clone())
        .or_else(api_token)
        .context(
            "Forgejo API access requires KNIT_FORGEJO_TOKEN, CODEBERG_TOKEN, or GITEA_TOKEN",
        )?;
    let base = match &credential {
        Some(value) => super::bound_api_base(value)?,
        None => api_base(target)?,
    };
    let endpoint = endpoint.trim_start_matches('/');
    let operation = format!("{method} /{endpoint}");
    let agent = ureq::AgentBuilder::new()
        .redirects(if credential.is_some() { 0 } else { 5 })
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout(API_TIMEOUT)
        .resolver(ipv4_first_resolver as fn(&str) -> std::io::Result<Vec<std::net::SocketAddr>>)
        .build();
    for attempt in 0..3 {
        let mut request = agent
            .request(method, &format!("{base}/{endpoint}"))
            .set("Accept", "application/json")
            .set("User-Agent", "knit")
            .set("Authorization", &format!("token {token}"));
        if body.is_some() {
            request = request.set("Content-Type", "application/json");
        }
        match send_for_text(request, body, API_TIMEOUT) {
            Ok(reply) if !reply.rejected => {
                return reply.body.with_context(|| {
                    format!("failed to read Forgejo API response for {operation}")
                });
            }
            Ok(reply) => {
                let status = reply.status;
                let detail = reply.body.unwrap_or_default();
                let detail = credential
                    .as_ref()
                    .map(|value| value.redact(&detail))
                    .unwrap_or(detail);
                if (500..=599).contains(&status) && attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(250 * (attempt + 1)));
                    continue;
                }
                if status == 401 || status == 403 {
                    bail!(
                        "Forgejo API request failed during {operation}: HTTP {status}: {}\n{}",
                        detail.trim(),
                        super::rejected_token_hint(
                            credential.as_ref(),
                            "KNIT_FORGEJO_TOKEN, CODEBERG_TOKEN, or GITEA_TOKEN"
                        )
                    );
                }
                bail!(
                    "Forgejo API request failed during {operation}: HTTP {status}: {}",
                    detail.trim()
                );
            }
            Err(error) => {
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(250 * (attempt + 1)));
                    continue;
                }
                bail!("Forgejo API request failed during {operation}: {error}")
            }
        }
    }
    unreachable!("Forgejo API retry loop always returns or errors")
}

fn api_base(target: &PrTarget) -> Result<String> {
    if let Some(base) = std::env::var("KNIT_FORGEJO_API_BASE")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
    {
        return Ok(base);
    }
    if let Some(remote) = &target.repo_remote {
        return super::remote_api_base(remote, "/api/v1");
    }
    if target.repo_full_name.is_none() {
        if let Some(remote) =
            crate::git::git_output_optional(&target.cwd, ["remote", "get-url", "origin"])?
        {
            if crate::auth::remote_origin(&remote).is_ok() {
                return super::remote_api_base(&remote, "/api/v1");
            }
            if let Some(host) = super::remote_host(&remote) {
                return Ok(format!("https://{host}/api/v1"));
            }
        }
    }
    Ok("https://codeberg.org/api/v1".to_string())
}

fn api_token() -> Option<String> {
    ["KNIT_FORGEJO_TOKEN", "CODEBERG_TOKEN", "GITEA_TOKEN"]
        .into_iter()
        .find_map(|name| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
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

fn encode_path_component(input: &str) -> String {
    encode_path(input, false)
}

fn encode_path_allow_slash(input: &str) -> String {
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

fn into_pull_request(pr: TeaPr) -> PullRequest {
    PullRequest {
        source_repository: None,
        number: pr.index.unwrap_or(0),
        url: pr.url.unwrap_or_default(),
        state: Some(normalize_state(pr.state.as_deref())),
        title: pr.title,
        base_ref_name: pr.base,
        head_ref_name: pr.head,
        body: None,
        is_draft: Some(false),
        head_ref_oid: None,
        mergeable: None,
        merge_state_status: None,
        review_decision: None,
        author: None,
    }
}

/// Map Forgejo/Gitea PR state onto Knit's canonical uppercase states.
fn normalize_state(state: Option<&str>) -> String {
    match state.unwrap_or("").to_ascii_lowercase().as_str() {
        "open" => "OPEN",
        "merged" => "MERGED",
        "closed" => "CLOSED",
        _ => "UNKNOWN",
    }
    .to_string()
}

fn selector_index(selector: &str) -> String {
    if !selector.is_empty() && selector.chars().all(|ch| ch.is_ascii_digit()) {
        return selector.to_string();
    }
    selector
        .trim_start_matches('#')
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .map(|segment| segment.trim_start_matches('#').to_string())
        .unwrap_or_else(|| selector.to_string())
}

/// Parse `owner/name` from a Codeberg/Forgejo remote URL.
pub(crate) fn full_name(remote: &str) -> Option<String> {
    let remote = remote.trim().trim_end_matches(".git");
    let host = super::remote_host(remote)?;
    let index = remote.find(&host)?;
    let suffix = remote[index + host.len()..].trim_start_matches([':', '/']);
    let (owner, rest) = suffix.split_once('/')?;
    let name = rest.split('/').next().unwrap_or(rest);
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_name() {
        assert_eq!(
            full_name("https://codeberg.org/acme/backend.git").as_deref(),
            Some("acme/backend")
        );
        assert_eq!(
            full_name("git@codeberg.org:acme/backend.git").as_deref(),
            Some("acme/backend")
        );
    }

    #[test]
    fn maps_tea_json_with_aliased_keys() {
        let json = r#"[{"Index":4,"State":"open","Title":"t","Head":"knit/x","Base":"main","URL":"https://codeberg.org/acme/backend/pulls/4"}]"#;
        let prs: Vec<TeaPr> = serde_json::from_str(json).unwrap();
        let pr = into_pull_request(prs.into_iter().next().unwrap());
        assert_eq!(pr.number, 4);
        assert_eq!(pr.state.as_deref(), Some("OPEN"));
        assert_eq!(pr.head_ref_name.as_deref(), Some("knit/x"));
    }

    #[test]
    fn selector_index_recovers_from_url() {
        assert_eq!(
            selector_index("https://codeberg.org/acme/backend/pulls/4"),
            "4"
        );
        assert_eq!(selector_index("#9"), "9");
        assert_eq!(selector_index("5"), "5");
    }

    fn api_pr(number: u64, head: &str, base: &str) -> serde_json::Value {
        serde_json::json!({
            "number": number,
            "html_url": format!("https://codeberg.org/acme/backend/pulls/{number}"),
            "state": "closed",
            "head": {"ref": head},
            "base": {"ref": base},
        })
    }

    #[test]
    fn an_old_review_is_found_past_the_first_page() {
        let pages: Vec<Vec<serde_json::Value>> = vec![
            (0..50)
                .map(|n| api_pr(200 - n, &format!("other/{n}"), "main"))
                .collect(),
            (0..10)
                .map(|n| api_pr(150 - n, &format!("knit/x{n}"), "main"))
                .collect(),
            Vec::new(),
        ];
        let calls = std::cell::RefCell::new(Vec::new());
        let get = |endpoint: &str| -> Result<String> {
            calls.borrow_mut().push(endpoint.to_string());
            if endpoint == "repos/acme/backend/pulls/main/knit/x7" {
                bail!("Forgejo API request failed during GET /{endpoint}: HTTP 404: not found");
            }
            if endpoint == "version" {
                return Ok(r#"{"version":"1.16.9"}"#.to_string());
            }
            let page: usize = endpoint
                .rsplit("page=")
                .next()
                .and_then(|page| page.parse().ok())
                .unwrap();
            Ok(serde_json::Value::from(pages[page - 1].clone()).to_string())
        };
        let found = find_review(&get, "acme/backend", "knit/x7", "main")
            .unwrap()
            .expect("the review on page 2");
        assert_eq!(found.number, 143);
        assert!(calls
            .borrow()
            .contains(&"repos/acme/backend/pulls?state=all&limit=50&page=2".to_string()));
    }

    #[test]
    fn the_exact_lookup_answers_without_listing() {
        let calls = std::cell::RefCell::new(Vec::new());
        let get = |endpoint: &str| -> Result<String> {
            calls.borrow_mut().push(endpoint.to_string());
            match endpoint {
                "repos/acme/backend/pulls/main/knit/x" => {
                    Ok(api_pr(9, "knit/x", "main").to_string())
                }
                "repos/acme/backend/pulls/main/knit/y" => {
                    bail!("HTTP 404: The target couldn't be found.")
                }
                "version" => Ok(r#"{"version":"9.0.3+gitea-1.22.0"}"#.to_string()),
                other => bail!("unexpected {other}"),
            }
        };
        assert_eq!(
            find_review(&get, "acme/backend", "knit/x", "main")
                .unwrap()
                .map(|pr| pr.number),
            Some(9)
        );
        assert!(find_review(&get, "acme/backend", "knit/y", "main")
            .unwrap()
            .is_none());
        assert!(!calls.borrow().iter().any(|call| call.contains("state=all")));
    }

    #[test]
    fn statuses_are_read_across_pages_and_stop_at_the_total() {
        let get = |endpoint: &str| -> Result<String> {
            let page: usize = endpoint
                .rsplit("page=")
                .next()
                .and_then(|page| page.parse().ok())
                .unwrap();
            let state = if page == 2 { "failure" } else { "success" };
            Ok(serde_json::json!({
                "total_count": 60,
                "statuses": (0..if page == 2 { 10 } else { 50 })
                    .map(|n| serde_json::json!({"context": format!("ci-{page}-{n}"), "state": state}))
                    .collect::<Vec<_>>(),
            })
            .to_string())
        };
        let runs = read_statuses(&get, "acme/backend", "abc").unwrap();
        assert_eq!(runs.len(), 60);
        assert!(runs.iter().any(|run| run.bucket.as_deref() == Some("fail")));

        let endless = |_: &str| -> Result<String> {
            Ok(serde_json::json!({
                "statuses": (0..50)
                    .map(|n| serde_json::json!({"context": format!("ci-{n}"), "state": "success"}))
                    .collect::<Vec<_>>(),
            })
            .to_string())
        };
        let error = read_statuses(&endless, "acme/backend", "abc").unwrap_err();
        assert!(error.to_string().starts_with("checks not read:"), "{error}");
    }

    #[test]
    fn null_commit_statuses_are_treated_as_empty() {
        let collection: ForgejoStatusCollection =
            serde_json::from_str(r#"{"statuses":null}"#).unwrap();
        assert!(collection.statuses.unwrap_or_default().is_empty());
    }
}

#[cfg(test)]
mod published_host_tests {
    use super::*;

    #[test]
    fn native_base_uses_explicit_remote_host() {
        let mut target = PrTarget::explicit(".", "upstream/widget");
        target.repo_remote = Some("https://review.example.test/upstream/widget.git".into());
        let override_base = std::env::var("KNIT_FORGEJO_API_BASE")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty());
        assert_eq!(
            api_base(&target).unwrap(),
            override_base
                .clone()
                .unwrap_or_else(|| "https://review.example.test/api/v1".into())
        );
        target.repo_remote = Some("https://review.example.test:8443/upstream/widget.git".into());
        assert_eq!(
            api_base(&target).unwrap(),
            override_base
                .clone()
                .unwrap_or_else(|| "https://review.example.test:8443/api/v1".into())
        );
        target.repo_remote = None;
        assert_eq!(
            api_base(&target).unwrap(),
            override_base.unwrap_or_else(|| "https://codeberg.org/api/v1".into())
        );
    }
}
