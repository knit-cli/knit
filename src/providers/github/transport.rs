//! Transport for GitHub API calls: either `gh api` (default) or, when
//! `KNIT_GITHUB_API_TRANSPORT` selects it, a built-in HTTP client intended
//! for non-interactive runtimes where provider CLI prompts, credential
//! stores, or default IPv6 routing can hang simple GitHub I/O.

use super::CLI;
use crate::bounded_http::send_for_text;
use crate::providers::{cli_output, PrTarget};
use anyhow::{bail, Context, Result};
use std::ffi::OsString;

/// One native API exchange finishes or fails within this. ureq applies it to
/// the socket; `send_for_text` holds the whole exchange to it on the clock.
const API_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

pub(super) fn github_api_output(
    target: &PrTarget,
    method: &str,
    endpoint: &str,
    body: Option<&str>,
) -> Result<String> {
    if use_native_github_api(target) {
        // Same retry contract as the `gh` path below (which retries inside
        // `cli_output`): a host that was briefly unavailable gets another
        // chance, a host that answered does not.
        let action = format!("GitHub {method} /{}", endpoint.trim_start_matches('/'));
        return crate::retry::retry_transient(
            &action,
            crate::retry::FORGE_ATTEMPTS,
            crate::retry::classify_forge,
            || native_github_api_output(target, method, endpoint, body),
        );
    }

    let mut args = vec![OsString::from("api")];
    if method != "GET" {
        args.push(OsString::from("--method"));
        args.push(OsString::from(method));
    }
    args.push(OsString::from(endpoint));
    if body.is_some() {
        args.push(OsString::from("--input"));
        args.push(OsString::from("-"));
    }
    cli_output(CLI, target, args, body)
}

pub(super) fn use_native_github_api(target: &PrTarget) -> bool {
    target.repo_full_name.is_some()
        && std::env::var("KNIT_GITHUB_API_TRANSPORT")
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    // "curl"/"curl-ipv4"/"ipv4" are the historical values from
                    // when this transport shelled out to `curl --ipv4`; they
                    // keep selecting the same (now native) IPv4-first transport.
                    "curl" | "curl-ipv4" | "ipv4" | "native" | "api"
                )
            })
            .unwrap_or(false)
}

fn github_api_base(target: &PrTarget) -> Result<String> {
    if let Some(base) = std::env::var("KNIT_GITHUB_API_BASE")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
    {
        return Ok(base);
    }
    match target.repo_remote.as_deref() {
        Some(remote) if crate::auth::remote_target(remote)?.0 != "github.com" => {
            crate::providers::remote_api_base(remote, "/api/v3")
        }
        _ => Ok("https://api.github.com".to_string()),
    }
}

/// Resolve hostnames preferring IPv4 addresses. This transport exists for
/// non-interactive runtimes where default IPv6 routing can hang simple GitHub
/// I/O, so v6 addresses are only used when no v4 address resolves.
fn ipv4_first_resolver(netloc: &str) -> std::io::Result<Vec<std::net::SocketAddr>> {
    use std::net::ToSocketAddrs;
    let all: Vec<std::net::SocketAddr> = netloc.to_socket_addrs()?.collect();
    let v4: Vec<std::net::SocketAddr> = all
        .iter()
        .copied()
        .filter(std::net::SocketAddr::is_ipv4)
        .collect();
    Ok(if v4.is_empty() { all } else { v4 })
}

pub(super) fn native_github_api_output(
    target: &PrTarget,
    method: &str,
    endpoint: &str,
    body: Option<&str>,
) -> Result<String> {
    let credential = crate::providers::target_credential(target, "github")?;
    let token = credential
        .as_ref()
        .map(|value| value.token.clone())
        .or_else(github_api_token)
        .context("KNIT_GITHUB_API_TRANSPORT requires GH_TOKEN or GITHUB_TOKEN")?;
    let base = match &credential {
        Some(value) => crate::providers::bound_api_base(value)?,
        None => github_api_base(target)?,
    };
    // GitHub Enterprise serves GraphQL beside the REST base, not under it.
    let base = match base.strip_suffix("/api/v3") {
        Some(root) if endpoint == "graphql" => format!("{root}/api"),
        _ => base,
    };
    let url = format!("{}/{}", base, endpoint.trim_start_matches('/'));
    let operation = format!("{method} /{}", endpoint.trim_start_matches('/'));

    let agent = ureq::AgentBuilder::new()
        .redirects(if credential.is_some() { 0 } else { 5 })
        .timeout_connect(std::time::Duration::from_secs(5))
        .timeout(API_TIMEOUT)
        .resolver(ipv4_first_resolver as fn(&str) -> std::io::Result<Vec<std::net::SocketAddr>>)
        .build();
    let mut request = agent
        .request(method, &url)
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28")
        .set("User-Agent", "knit")
        .set("Authorization", &format!("Bearer {token}"));
    if body.is_some() {
        request = request.set("Content-Type", "application/json");
    }

    match send_for_text(request, body, API_TIMEOUT) {
        Ok(reply) if !reply.rejected => {
            let text = reply
                .body
                .with_context(|| format!("failed to read GitHub API response for {operation}"))?;
            Ok(text.trim_end().to_string())
        }
        Ok(reply) => {
            let status = reply.status;
            // When GitHub says how long to wait, Knit waits exactly that long
            // instead of guessing with its own backoff ladder.
            let retry_after = reply
                .retry_after
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(std::time::Duration::from_secs);
            let detail = reply.body.unwrap_or_default();
            let detail = credential
                .as_ref()
                .map(|value| value.redact(&detail))
                .unwrap_or(detail);
            let detail = detail.trim();
            if status == 401 || looks_like_github_auth_failure(detail) {
                bail!(
                    "GitHub API request failed during {operation}: HTTP {status}: {detail}\n{}",
                    crate::providers::rejected_token_hint(
                        credential.as_ref(),
                        "GH_TOKEN or GITHUB_TOKEN"
                    )
                );
            }
            Err(anyhow::Error::new(crate::retry::HttpFailure {
                status,
                retry_after,
                detail: detail.to_string(),
                message: format!(
                    "GitHub API request failed during {operation}: HTTP {status}: {detail}"
                ),
            }))
        }
        Err(error) => bail!("GitHub API request failed during {operation}: {error}"),
    }
}

fn github_api_token() -> Option<String> {
    ["GH_TOKEN", "GITHUB_TOKEN"].into_iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn looks_like_github_auth_failure(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("bad credentials") || lower.contains("unauthorized")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_auth_failure_detects_bad_credentials() {
        assert!(looks_like_github_auth_failure(
            "{\"message\":\"Bad credentials\"}"
        ));
        assert!(!looks_like_github_auth_failure(
            "{\"message\":\"Not Found\"}"
        ));
    }

    #[test]
    fn ipv4_first_resolver_prefers_v4_addresses() {
        let addrs = ipv4_first_resolver("localhost:80").unwrap();
        assert!(!addrs.is_empty());
        // When any IPv4 address resolves, only IPv4 addresses are returned.
        if addrs.iter().any(std::net::SocketAddr::is_ipv4) {
            assert!(addrs.iter().all(std::net::SocketAddr::is_ipv4));
        }
    }
}

#[cfg(test)]
mod published_host_tests {
    use super::*;

    #[test]
    fn native_base_uses_explicit_remote_host() {
        let mut target = PrTarget::explicit(".", "upstream/widget");
        target.repo_remote = Some("https://review.example.test/upstream/widget.git".into());
        let override_base = std::env::var("KNIT_GITHUB_API_BASE")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty());
        assert_eq!(
            github_api_base(&target).unwrap(),
            override_base
                .clone()
                .unwrap_or_else(|| "https://review.example.test/api/v3".into())
        );
        target.repo_remote = Some("https://review.example.test:8443/upstream/widget.git".into());
        assert_eq!(
            github_api_base(&target).unwrap(),
            override_base
                .clone()
                .unwrap_or_else(|| "https://review.example.test:8443/api/v3".into())
        );
        target.repo_remote = None;
        assert_eq!(
            github_api_base(&target).unwrap(),
            override_base.unwrap_or_else(|| "https://api.github.com".into())
        );
        target.repo_remote = Some("https://github.com/upstream/widget.git".into());
        assert_eq!(
            github_api_base(&target).unwrap(),
            github_api_base(&PrTarget::explicit(".", "upstream/widget")).unwrap()
        );
    }
}
