//! Portable contribution identities; Git still owns remotes and transport.
use crate::model::{ChangeGroup, RepoEntry};
use crate::providers::{Forge, PrTarget};
use anyhow::{bail, Context, Result};
use std::path::Path;

pub fn configured(repo: &RepoEntry) -> bool {
    repo.source_remote.is_some() || repo.target_remote.is_some()
}

pub fn source(repo: &RepoEntry) -> Option<&str> {
    repo.source_remote.as_deref().or(repo.remote.as_deref())
}

pub fn destination(repo: &RepoEntry) -> Option<&str> {
    repo.target_remote.as_deref().or_else(|| source(repo))
}

pub fn github_name(remote: &str) -> Result<String> {
    let (host, name) = crate::auth::remote_target(remote)?;
    if host != "github.com" || name.split('/').count() != 2 {
        bail!("explicit contribution publishing currently supports github.com only");
    }
    Ok(name)
}

/// Compare portable identities, independently of transport spelling.
pub fn same_repository(a: &str, b: &str) -> Result<bool> {
    if a == b {
        return Ok(true);
    }
    let a = crate::auth::remote_target(a)?;
    let b = crate::auth::remote_target(b)?;
    Ok(a.0.eq_ignore_ascii_case(&b.0) && a.1.eq_ignore_ascii_case(&b.1))
}

pub fn cross_repository(repo: &RepoEntry) -> Result<bool> {
    if !configured(repo) {
        return Ok(false);
    }
    let source = source(repo).context("missing sourceRemote")?;
    let target = destination(repo).context("missing targetRemote")?;
    if source.trim().is_empty() || target.trim().is_empty() {
        bail!("empty contribution remote");
    }
    Ok(!same_repository(source, target)?)
}

#[derive(Clone, Debug)]
pub struct Identity {
    pub source: String,
    pub target: String,
    pub branch: String,
    pub sha: String,
    pub base: String,
}

pub fn identity(repo: &RepoEntry, base: &str) -> Result<Option<Identity>> {
    if !configured(repo) {
        return Ok(None);
    }
    if !cross_repository(repo)? {
        return Ok(None);
    }
    let source = github_name(source(repo).context("missing sourceRemote")?)?;
    let target = github_name(destination(repo).context("missing targetRemote")?)?;
    let branch = repo
        .feature_branch
        .clone()
        .context("contribution requires featureBranch")?;
    let sha = repo
        .head_sha
        .clone()
        .context("contribution requires recorded headSha; run knit sync")?;
    if branch.is_empty()
        || !matches!(sha.len(), 40 | 64)
        || !sha.bytes().all(|c| c.is_ascii_hexdigit())
    {
        bail!("contribution requires a nonempty feature branch and full headSha");
    }
    Ok(Some(Identity {
        source,
        target,
        branch,
        sha,
        base: base.into(),
    }))
}

pub fn target(
    cwd: &Path,
    repo: &RepoEntry,
    forge: &dyn Forge,
    base: &str,
    artifact: bool,
) -> Result<PrTarget> {
    if let Some(identity) = identity(repo, base)? {
        if base.trim().is_empty() {
            bail!("contribution requires an effective review base branch");
        }
        let mut target = PrTarget::explicit(cwd, &identity.target);
        target.repo_remote = destination(repo).map(str::to_owned);
        target.contribution = Some(identity);
        Ok(target)
    } else if artifact || configured(repo) {
        let name = destination(repo)
            .and_then(|r| forge.repo_full_name(r))
            .context("artifact has no recognized repository remote")?;
        let mut target = PrTarget::explicit(cwd, name);
        if configured(repo) {
            target.repo_remote = destination(repo).map(str::to_owned);
        }
        Ok(target)
    } else {
        Ok(PrTarget::checkout(cwd))
    }
}

pub fn head(repo: &RepoEntry, branch: &str) -> Result<String> {
    if let Some(id) = identity(repo, &repo.base_branch)? {
        Ok(format!("{}:{branch}", id.source.split('/').next().unwrap()))
    } else {
        Ok(branch.into())
    }
}

pub fn publication_url(id: &Identity, value: &str) -> Result<()> {
    let url = url::Url::parse(value).context("contribution needs a full PR URL")?;
    let prefix = format!("/{}/pull/", id.target);
    let valid = url.scheme() == "https"
        && url.host_str() == Some("github.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url
            .path()
            .to_ascii_lowercase()
            .strip_prefix(&prefix.to_ascii_lowercase())
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if !valid {
        bail!("publication URL contradicts targetRemote");
    }
    Ok(())
}

pub fn validate_bundle(bundle: &ChangeGroup) -> Result<()> {
    for repo in &bundle.repos {
        if let Some(id) = identity(repo, &repo.base_branch)? {
            for p in bundle
                .publications
                .iter()
                .filter(|p| p.repo_id == repo.id && crate::providers::is_review_kind(&p.kind))
            {
                publication_url(&id, &p.url)?;
            }
        }
    }
    Ok(())
}

/// One checkout's remotes, their URLs and the config keys that pick a push
/// remote, read with one `git config --list -z`; [`CheckoutRemotes::read`]
/// adds the current branch and commit. Built once per repository per command
/// and passed along; Knit re-reads it only after changing what it records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckoutRemotes {
    /// `None` before the first commit, and when only the config was read.
    pub head: Option<String>,
    /// `None` on a detached HEAD, and when only the config was read.
    pub branch: Option<String>,
    config: Vec<(String, String)>,
}

impl CheckoutRemotes {
    /// The config plus the current branch and its commit: two git processes.
    pub fn read(cwd: &Path) -> Result<Self> {
        let mut remotes = Self::read_config(cwd)?;
        match crate::git::git_output_optional(
            cwd,
            ["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"],
        )? {
            Some(output) => remotes.set_head(&output),
            // Before the first commit HEAD names a branch that has no commit yet.
            None => {
                remotes.branch = crate::git::git_output_optional(
                    cwd,
                    ["symbolic-ref", "--quiet", "--short", "HEAD"],
                )?;
            }
        }
        Ok(remotes)
    }

    /// The config only, for callers that need no branch: one git process.
    pub fn read_config(cwd: &Path) -> Result<Self> {
        Ok(Self::parse(&crate::git::git_output(
            cwd,
            ["config", "--list", "-z"],
        )?))
    }

    fn parse(listing: &str) -> Self {
        Self {
            config: crate::auth_git::parse_config_list(listing),
            ..Self::default()
        }
    }

    /// Takes `git rev-parse HEAD --symbolic-full-name HEAD` output.
    fn set_head(&mut self, output: &str) {
        let mut lines = output.lines();
        self.head = lines.next().map(str::to_owned);
        self.branch = lines
            .next()
            .and_then(|name| name.strip_prefix("refs/heads/"))
            .map(str::to_owned);
    }

    fn values(&self, key: String) -> impl Iterator<Item = &str> + '_ {
        self.config
            .iter()
            .filter(move |(name, _)| *name == key)
            .map(|(_, value)| value.as_str())
    }

    fn last(&self, key: &str) -> Option<&str> {
        self.values(key.to_owned()).last()
    }

    fn branch_config(&self, variable: &str) -> Option<&str> {
        let branch = self.branch.as_deref()?;
        self.last(&format!("branch.{branch}.{variable}"))
    }

    /// The commit `branch` points at, when it is the checked-out branch.
    pub fn branch_head(&self, branch: &str) -> Option<&str> {
        (self.branch.as_deref() == Some(branch))
            .then_some(self.head.as_deref())
            .flatten()
    }

    /// The current branch's `branch.<name>.remote` and `branch.<name>.merge`.
    pub fn upstream(&self) -> Option<(&str, &str)> {
        Some((self.branch_config("remote")?, self.branch_config("merge")?))
    }

    /// Configured remote names, sorted as `git remote` lists them.
    pub fn remote_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .config
            .iter()
            .filter_map(|(key, _)| key.strip_prefix("remote.")?.rsplit_once('.'))
            .map(|(name, _)| name)
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Whether `name` has a fetch URL, as `git remote get-url <name>` requires.
    pub fn has_url(&self, name: &str) -> bool {
        self.values(format!("remote.{name}.url")).next().is_some()
    }

    /// The remote `git push` without a remote argument would use.
    pub fn default_remote(&self, push: bool) -> String {
        if push {
            if let Some(remote) = self
                .branch_config("pushremote")
                .or_else(|| self.last("remote.pushdefault"))
            {
                return remote.to_owned();
            }
        }
        self.branch_config("remote").unwrap_or("origin").to_owned()
    }

    fn configured_url(&self, name: &str, push: bool) -> Result<String> {
        let mut urls: Vec<&str> = Vec::new();
        if push {
            urls.extend(self.values(format!("remote.{name}.pushurl")));
        }
        if urls.is_empty() {
            urls.extend(self.values(format!("remote.{name}.url")));
        }
        if urls.is_empty() {
            bail!("Git remote has no configured URL");
        }
        configured_git_url(urls)
    }

    /// `url` after the longest matching `url.<base>.insteadOf` (or
    /// `pushInsteadOf`) prefix, chosen the way Git chooses it.
    fn rewrite(&self, url: &str, variable: &str) -> Option<String> {
        let suffix = format!(".{variable}");
        let mut bases: Vec<&str> = Vec::new();
        for (key, _) in &self.config {
            if let Some(base) = key
                .strip_prefix("url.")
                .and_then(|rest| rest.strip_suffix(&suffix))
            {
                if !bases.contains(&base) {
                    bases.push(base);
                }
            }
        }
        let mut longest: Option<(&str, usize)> = None;
        for base in bases {
            for prefix in self.values(format!("url.{base}{suffix}")) {
                if url.starts_with(prefix) && longest.is_none_or(|(_, len)| len < prefix.len()) {
                    longest = Some((base, prefix.len()));
                }
            }
        }
        longest.map(|(base, len)| format!("{base}{}", &url[len..]))
    }

    /// What `git ls-remote --get-url <url>` prints for a URL that is no remote name.
    fn fetch_transport(&self, url: &str) -> String {
        self.rewrite(url, "insteadof")
            .unwrap_or_else(|| url.to_owned())
    }

    /// What `git remote get-url --all [--push] <name>` prints.
    fn effective_urls(&self, name: &str, push: bool) -> Vec<String> {
        let mut urls: Vec<&str> = self.values(format!("remote.{name}.url")).collect();
        if urls.is_empty() {
            urls.push(name);
        }
        if push {
            let pushurls: Vec<String> = self
                .values(format!("remote.{name}.pushurl"))
                .map(|url| self.fetch_transport(url))
                .collect();
            if !pushurls.is_empty() {
                return pushurls;
            }
            let rewritten: Vec<String> = urls
                .iter()
                .filter_map(|url| self.rewrite(url, "pushinsteadof"))
                .collect();
            if !rewritten.is_empty() {
                return rewritten;
            }
        }
        urls.iter().map(|url| self.fetch_transport(url)).collect()
    }

    fn effective_url(&self, name: &str, push: bool) -> Result<String> {
        configured_git_url(self.effective_urls(name, push).iter().map(String::as_str))
    }

    /// Resolve a configured forge remote, retaining strict contribution validation.
    pub fn remote_url(&self, name: &str, push: bool) -> Result<String> {
        let url = self.configured_url(name, push)?;
        crate::auth::remote_target(&url)?;
        Ok(url)
    }

    /// Resolve a configured Git transport without imposing forge identity rules.
    /// Local paths, file URLs and custom transports remain Git's responsibility.
    pub fn git_remote_url(&self, name: &str, push: bool) -> Result<String> {
        let raw = self.configured_url(name, push)?;
        if !push {
            return Ok(raw);
        }
        // Keep the raw identity for ordinary insteadOf transport aliases, but
        // detect when pushInsteadOf sends pushes somewhere a query of that raw
        // URL would not go.
        let effective = self.effective_url(name, true)?;
        Ok(push_transport_url(
            &raw,
            &effective,
            &self.fetch_transport(&raw),
        ))
    }

    /// The remote whose push URL is the recorded source, or `origin`.
    pub fn push_remote(&self, repo: &RepoEntry) -> Result<String> {
        if !configured(repo) {
            return Ok("origin".into());
        }
        let expected = source(repo).context("missing source remote")?;
        for name in self.remote_names() {
            if let Ok(url) = self.remote_url(name, true) {
                if same_repository(&url, expected)? {
                    return Ok(name.into());
                }
            }
        }
        bail!("{}: no Git remote with a single push URL matching sourceRemote; configure one before pushing", repo.id)
    }

    /// Only mirror the standard, sole branch mapping. Custom or negative refspecs
    /// stay on the canonical source ref rather than guessing a tracking destination.
    fn native_tracking_ref(&self, remote: &str, branch: &str) -> Option<String> {
        let mut mappings = self.values(format!("remote.{remote}.fetch"));
        let mapping = mappings.next()?;
        let standard = format!("refs/heads/*:refs/remotes/{remote}/*");
        (mappings.next().is_none() && mapping.strip_prefix('+').unwrap_or(mapping) == standard)
            .then(|| format!("refs/remotes/{remote}/{branch}"))
    }

    /// Discover a split origin pushurl or Git push preference; never infer a fork parent.
    pub fn discover(&self, repo: &mut RepoEntry) -> Result<bool> {
        if configured(repo) {
            return Ok(false);
        }
        let selected = self.default_remote(true);
        let forge_name = crate::auth::remote_target(&selected).is_ok();
        if !forge_name {
            let pushurls = self.values(format!("remote.{selected}.pushurl")).count();
            let urls = self.values(format!("remote.{selected}.url")).count();
            if pushurls > 1 || (pushurls == 0 && urls > 1) {
                bail!(
                    "ambiguous Git push destination: configure one source remote before publishing"
                );
            }
        }
        let push = if forge_name {
            Some(selected.clone())
        } else {
            self.remote_url(&selected, true).ok()
        };
        let base = self.remote_url("origin", false).ok();
        if let (Some(push), Some(base)) = (push, base) {
            if !same_repository(&push, &base)? {
                repo.source_remote = Some(push);
                repo.target_remote = Some(base);
                identity(repo, &repo.base_branch)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// [`CheckoutRemotes::remote_url`] for a caller that reads nothing else.
pub fn remote_url(cwd: &Path, name: &str, push: bool) -> Result<String> {
    CheckoutRemotes::read_config(cwd)?.remote_url(name, push)
}

/// [`CheckoutRemotes::git_remote_url`] for a caller that reads nothing else.
pub(crate) fn git_remote_url(cwd: &Path, name: &str, push: bool) -> Result<String> {
    CheckoutRemotes::read_config(cwd)?.git_remote_url(name, push)
}

/// Portable forge identities cannot prove that Git transports reach the same
/// destination. Keep lease observations keyed by the exact expanded URL.
fn destination_ref(destination: &str, branch: &str) -> String {
    legacy_tracking_ref(&format!("destination\0{destination}"), branch)
}

fn push_transport_url(raw: &str, effective: &str, ordinary: &str) -> String {
    if effective == ordinary {
        raw.to_owned()
    } else {
        effective.to_owned()
    }
}

fn configured_git_url<'a>(urls: impl IntoIterator<Item = &'a str>) -> Result<String> {
    let urls: Vec<_> = urls.into_iter().filter(|s| !s.is_empty()).collect();
    if urls.len() != 1 {
        bail!("push requires exactly one Git remote URL");
    }
    Ok(urls[0].into())
}

pub fn configure(
    cwd: &Path,
    repo: &mut RepoEntry,
    source_name: Option<&str>,
    target_name: Option<&str>,
) -> Result<()> {
    if source_name.is_none() && target_name.is_none() {
        return Ok(());
    }
    let remotes = CheckoutRemotes::read(cwd)?;
    let selected = remotes.default_remote(true);
    let source_name = source_name.unwrap_or(&selected);
    repo.source_remote = Some(if crate::auth::remote_target(source_name).is_ok() {
        source_name.into()
    } else {
        remotes.remote_url(source_name, true)?
    });
    repo.target_remote = Some(remotes.remote_url(target_name.unwrap_or("origin"), false)?);
    identity(repo, &repo.base_branch)?;
    Ok(())
}

/// [`CheckoutRemotes::push_remote`] for a caller that reads nothing else.
pub fn push_remote(cwd: &Path, repo: &RepoEntry) -> Result<String> {
    if !configured(repo) {
        return Ok("origin".into());
    }
    CheckoutRemotes::read_config(cwd)?.push_remote(repo)
}

/// Fetch explicit roles by URL so a split fetch/push remote cannot cross them.
pub fn fetch_ref(cwd: &Path, repo: &RepoEntry, branch: &str, feature: bool) -> Result<String> {
    let url = if feature {
        source(repo)
    } else {
        destination(repo)
    }
    .context("missing contribution remote")?;
    let reference = role_ref(repo, branch, feature)?;
    crate::git::git_output(
        cwd,
        [
            "fetch",
            "--no-tags",
            url,
            &format!("+refs/heads/{branch}:{reference}"),
        ],
    )?;
    if feature {
        let sha = crate::git::rev_parse(cwd, &reference)?;
        record_source_observation(cwd, url, branch, &sha)?;
    }
    Ok(reference)
}

/// Save the exact fork tip fetched by Knit, not a local merge/rebase result.
pub(crate) fn record_source_observation(
    cwd: &Path,
    url: &str,
    branch: &str,
    sha: &str,
) -> Result<()> {
    let remotes = CheckoutRemotes::read_config(cwd)?;
    let destination = remotes.fetch_transport(url);
    let reference = tracking_ref(url, branch);
    crate::git::git_output(cwd, ["update-ref", &reference, sha])?;
    crate::git::git_output(
        cwd,
        ["update-ref", &destination_ref(&destination, branch), sha],
    )?;
    for name in remotes.remote_names() {
        let Ok(fetch_url) = remotes.effective_url(name, false) else {
            continue;
        };
        if fetch_url == destination {
            if let Some(native_ref) = remotes.native_tracking_ref(name, branch) {
                crate::git::git_output(cwd, ["update-ref", &native_ref, sha])?;
            }
        }
    }
    Ok(())
}

pub fn role_ref(repo: &RepoEntry, branch: &str, feature: bool) -> Result<String> {
    let url = if feature {
        source(repo)
    } else {
        destination(repo)
    }
    .context("missing contribution remote")?;
    Ok(tracking_ref(url, branch))
}

fn tracking_ref(url: &str, branch: &str) -> String {
    // Portable identity for role readers, not proof of a Git destination:
    // insteadOf can route these aliases to distinct repositories. Lease
    // authorization uses destination_ref rather than this compatibility ref.
    let identity = crate::auth::remote_target(url)
        .map(|(host, path)| {
            format!(
                "{}/{}",
                host.to_ascii_lowercase(),
                path.to_ascii_lowercase()
            )
        })
        .unwrap_or_else(|_| url.to_owned());
    legacy_tracking_ref(&identity, branch)
}

fn legacy_tracking_ref(url: &str, branch: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "refs/knit/contributions/{:x}",
        Sha256::digest(format!("{url}\0{branch}").as_bytes())
    )
}

pub(crate) struct PushTracking {
    pub reference: String,
    // Compatibility for role-ref readers, never an independent lease receipt.
    pub role_reference: String,
    pub expected: Option<String>,
}

/// Read push receipt candidates without fetching. Native tracking refs are
/// candidates only when fetch and push address the same repository.
pub(crate) fn push_tracking(
    cwd: &Path,
    remotes: &CheckoutRemotes,
    remote: &str,
    branch: &str,
    recorded_source: Option<&str>,
) -> Result<Option<PushTracking>> {
    let Ok(push_url) = remotes.git_remote_url(remote, true) else {
        return Ok(None);
    };
    let push_destination = remotes.effective_url(remote, true)?;
    let fetch_destination = remotes.effective_url(remote, false)?;
    if let Some(source) = recorded_source {
        if !same_repository(source, &push_url)? {
            bail!("push remote contradicts recorded sourceRemote");
        }
    }
    let reference = destination_ref(&push_destination, branch);
    let mut candidates = Vec::new();
    if push_destination == fetch_destination {
        candidates.extend(remotes.native_tracking_ref(remote, branch));
    }
    candidates.push(reference.clone());
    // Portable role refs and legacy URL keys have no destination provenance:
    // an upstream alias may have populated the same normalized role ref.
    // Older observations can still be accepted through the bundle/reflog check.
    let mut expected = None;
    for candidate in candidates {
        expected = crate::git::ref_commit_sha(cwd, &candidate)?;
        if expected.is_some() {
            break;
        }
    }
    Ok(Some(PushTracking {
        reference,
        role_reference: tracking_ref(&push_url, branch),
        expected,
    }))
}

pub fn track_source(cwd: &Path, repo: &RepoEntry, branch: &str) -> Result<()> {
    if !configured(repo) {
        return Ok(());
    }
    let url = source(repo).context("missing sourceRemote")?;
    crate::git::git_output(cwd, ["config", &format!("branch.{branch}.remote"), url])?;
    crate::git::git_output(
        cwd,
        [
            "config",
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{branch}"),
        ],
    )?;
    Ok(())
}

/// Union merges must not silently select between two contribution intents.
pub fn compatible(local: &ChangeGroup, remote: &ChangeGroup) -> Result<()> {
    for repo in &local.repos {
        if let Some(other) = remote.repos.iter().find(|r| r.id == repo.id) {
            if configured(repo) && configured(other) {
                for (a, b) in [
                    (source(repo), source(other)),
                    (destination(repo), destination(other)),
                ] {
                    if !same_repository(
                        a.context("missing contribution identity")?,
                        b.context("missing contribution identity")?,
                    )? {
                        bail!("{}: conflicting sourceRemote/targetRemote; reconcile identities before merging ledgers", repo.id);
                    }
                }
            }
        }
    }
    Ok(())
}

/// [`CheckoutRemotes::discover`] for a caller that reads nothing else.
pub fn discover(cwd: &Path, repo: &mut RepoEntry) -> Result<bool> {
    if configured(repo) {
        return Ok(false);
    }
    CheckoutRemotes::read(cwd)?.discover(repo)
}

#[cfg(test)]
mod tests {
    use super::{
        configured_git_url, destination_ref, push_transport_url, tracking_ref, CheckoutRemotes,
    };
    use crate::model::RepoEntry;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn destination_receipts_do_not_normalize_forge_aliases() {
        let https = "https://example.test/team/repo.git";
        let ssh = "git@example.test:team/repo.git";
        assert_eq!(tracking_ref(https, "feature"), tracking_ref(ssh, "feature"));
        assert_ne!(
            destination_ref(https, "feature"),
            destination_ref(ssh, "feature")
        );
        assert_ne!(
            destination_ref(https, "feature"),
            tracking_ref(https, "feature")
        );
        assert_ne!(
            destination_ref("/tmp/fork.git", "feature"),
            destination_ref("/tmp/upstream.git", "feature")
        );
    }

    #[test]
    fn ordinary_rewrite_preserves_raw_identity() {
        let raw = "https://example.test/team/repo.git";
        assert_eq!(
            push_transport_url(raw, "/tmp/repo.git", "/tmp/repo.git"),
            raw
        );
    }

    #[test]
    fn push_only_rewrite_overrides_an_ordinary_fetch_transport() {
        assert_eq!(
            push_transport_url(
                "https://example.test/team/repo.git",
                "/tmp/fork.git",
                "/tmp/upstream.git"
            ),
            "/tmp/fork.git"
        );
    }

    #[test]
    fn configured_git_url_accepts_non_forge_transports_and_requires_one_destination() {
        for url in [
            "/tmp/example.git",
            "../example.git",
            "file:///tmp/example.git",
            "ssh://git@example.test:2222/team/repo.git",
            "custom::example-repository",
        ] {
            assert_eq!(configured_git_url([url]).unwrap(), url);
        }
        assert!(configured_git_url([""]).is_err());
        assert!(configured_git_url(["/tmp/one.git", "/tmp/two.git"]).is_err());
    }

    struct Checkout(PathBuf);

    impl Checkout {
        /// A repository with one commit on `main`, with Git kept away from the
        /// developer's own configuration.
        fn new() -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "knit-checkout-remotes-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(path.join("home")).unwrap();
            std::fs::create_dir_all(path.join("repo")).unwrap();
            let checkout = Self(path);
            checkout.git(&["init", "-q", "-b", "main"]);
            checkout.git(&["config", "user.name", "Test Author"]);
            checkout.git(&["config", "user.email", "author@example.test"]);
            checkout.git(&["commit", "-q", "--allow-empty", "-m", "base"]);
            checkout
        }

        fn git(&self, args: &[&str]) -> String {
            let output =
                crate::git::hermetic_test_env(&mut crate::git::git_command(&self.0.join("repo")))
                    .args(args)
                    .env("HOME", self.0.join("home"))
                    .env("XDG_CONFIG_HOME", self.0.join("home"))
                    .output()
                    .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout)
                .unwrap()
                .trim_end()
                .to_owned()
        }

        fn remotes(&self) -> CheckoutRemotes {
            let mut remotes = CheckoutRemotes::parse(&self.git(&["config", "--list", "-z"]));
            remotes.set_head(&self.git(&["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"]));
            remotes
        }

        /// The snapshot's URLs for every remote and direction match what
        /// `git remote get-url` and `git ls-remote --get-url` print.
        fn assert_urls_match_git(&self, remotes: &CheckoutRemotes) {
            let names = self.git(&["remote"]);
            assert_eq!(remotes.remote_names(), names.lines().collect::<Vec<_>>());
            for name in names.lines() {
                for push in [false, true] {
                    let mut args = vec!["remote", "get-url", "--all"];
                    if push {
                        args.push("--push");
                    }
                    args.push(name);
                    let git = self.git(&args);
                    assert_eq!(
                        remotes.effective_urls(name, push),
                        git.lines().collect::<Vec<_>>(),
                        "{name} push={push}"
                    );
                }
                for url in remotes.values(format!("remote.{name}.url")) {
                    assert_eq!(
                        remotes.fetch_transport(url),
                        self.git(&["ls-remote", "--get-url", url])
                    );
                }
            }
        }
    }

    impl Drop for Checkout {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn contribution(source: &str, target: &str) -> RepoEntry {
        serde_json::from_value(serde_json::json!({
            "id": "app", "path": "app", "baseBranch": "main",
            "sourceRemote": source, "targetRemote": target
        }))
        .unwrap()
    }

    #[test]
    fn snapshot_reads_split_fetch_and_push_urls_and_a_fork_remote() {
        let checkout = Checkout::new();
        checkout.git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example-team/app.git",
        ]);
        checkout.git(&[
            "config",
            "remote.origin.pushurl",
            "https://github.com/example-user/app.git",
        ]);
        checkout.git(&[
            "remote",
            "add",
            "fork",
            "https://github.com/example-user/app.git",
        ]);
        let remotes = checkout.remotes();

        checkout.assert_urls_match_git(&remotes);
        assert_eq!(
            remotes.git_remote_url("origin", false).unwrap(),
            "https://github.com/example-team/app.git"
        );
        assert_eq!(
            remotes.git_remote_url("origin", true).unwrap(),
            "https://github.com/example-user/app.git"
        );
        assert_eq!(
            remotes
                .push_remote(&contribution(
                    "https://github.com/example-user/app.git",
                    "https://github.com/example-team/app.git"
                ))
                .unwrap(),
            "fork"
        );
        assert_eq!(
            remotes.native_tracking_ref("fork", "feature").as_deref(),
            Some("refs/remotes/fork/feature")
        );

        let mut repo: RepoEntry = serde_json::from_value(serde_json::json!({
            "id": "app", "path": "app", "baseBranch": "main", "featureBranch": "feature",
            "headSha": "1111111111111111111111111111111111111111"
        }))
        .unwrap();
        assert!(remotes.discover(&mut repo).unwrap());
        assert_eq!(
            repo.source_remote.as_deref(),
            Some("https://github.com/example-user/app.git")
        );
        assert_eq!(
            repo.target_remote.as_deref(),
            Some("https://github.com/example-team/app.git")
        );
    }

    #[test]
    fn snapshot_follows_branch_push_preferences_and_upstream() {
        let checkout = Checkout::new();
        checkout.git(&[
            "remote",
            "add",
            "origin",
            "https://example.test/team/app.git",
        ]);
        checkout.git(&["remote", "add", "fork", "https://example.test/me/app.git"]);
        let remotes = checkout.remotes();
        assert_eq!(remotes.branch.as_deref(), Some("main"));
        assert_eq!(
            remotes.head.as_deref(),
            Some(checkout.git(&["rev-parse", "HEAD"]).as_str())
        );
        assert_eq!(remotes.upstream(), None);
        assert_eq!(remotes.default_remote(true), "origin");

        checkout.git(&["config", "remote.pushDefault", "fork"]);
        assert_eq!(checkout.remotes().default_remote(true), "fork");
        assert_eq!(checkout.remotes().default_remote(false), "origin");

        checkout.git(&["config", "branch.main.remote", "origin"]);
        checkout.git(&["config", "branch.main.merge", "refs/heads/main"]);
        checkout.git(&["config", "branch.main.pushRemote", "origin"]);
        let remotes = checkout.remotes();
        assert_eq!(remotes.upstream(), Some(("origin", "refs/heads/main")));
        assert_eq!(remotes.default_remote(true), "origin");
        assert_eq!(remotes.branch_head("main"), remotes.head.as_deref());
        assert_eq!(remotes.branch_head("other"), None);
    }

    #[test]
    fn snapshot_of_a_detached_checkout_has_a_head_but_no_branch() {
        let checkout = Checkout::new();
        checkout.git(&["config", "branch.main.remote", "origin"]);
        checkout.git(&["checkout", "-q", "--detach"]);
        let remotes = checkout.remotes();
        assert_eq!(remotes.branch, None);
        assert!(remotes.head.is_some());
        assert_eq!(remotes.upstream(), None);
        assert_eq!(remotes.branch_head("main"), None);
        assert_eq!(remotes.default_remote(true), "origin");
    }

    #[test]
    fn snapshot_keeps_urls_with_spaces_and_non_ascii_characters() {
        let checkout = Checkout::new();
        let path = "/srv/git/équipe partagée/app répo.git";
        checkout.git(&["remote", "add", "origin", path]);
        checkout.git(&[
            "remote",
            "add",
            "ünïcode",
            "https://example.test/ëquipe/app.git",
        ]);
        let remotes = checkout.remotes();

        checkout.assert_urls_match_git(&remotes);
        assert_eq!(remotes.git_remote_url("origin", true).unwrap(), path);
        assert_eq!(remotes.remote_names(), ["origin", "ünïcode"]);
        assert!(remotes.has_url("ünïcode"));
    }

    #[test]
    fn snapshot_rewrites_urls_as_git_does() {
        let checkout = Checkout::new();
        checkout.git(&[
            "remote",
            "add",
            "origin",
            "https://rewrite.test/team/app.git",
        ]);
        checkout.git(&[
            "remote",
            "add",
            "pinned",
            "https://rewrite.test/team/app.git",
        ]);
        checkout.git(&[
            "config",
            "remote.pinned.pushurl",
            "https://rewrite.test/me/app.git",
        ]);
        checkout.git(&["remote", "add", "plain", "https://other.test/team/app.git"]);
        checkout.git(&[
            "config",
            "url.https://mirror.test/.insteadOf",
            "https://rewrite.test/",
        ]);
        checkout.git(&[
            "config",
            "--add",
            "url.https://short.test/.insteadOf",
            "https://rewrite.test/team/",
        ]);
        checkout.git(&[
            "config",
            "url./srv/push/.pushInsteadOf",
            "https://rewrite.test/",
        ]);
        let remotes = checkout.remotes();

        checkout.assert_urls_match_git(&remotes);
        assert_eq!(
            remotes.fetch_transport("https://rewrite.test/team/app.git"),
            "https://short.test/app.git"
        );
        assert_eq!(
            remotes.git_remote_url("origin", true).unwrap(),
            "/srv/push/team/app.git"
        );
        assert_eq!(
            remotes.git_remote_url("pinned", true).unwrap(),
            "https://rewrite.test/me/app.git"
        );
    }
}
