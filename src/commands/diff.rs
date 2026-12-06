use crate::checkout::{checkout_dir, checkout_display_path};
use crate::git::{
    contained_base, current_branch, display_color_args, git_output, resolve_base_ref,
};
use crate::ids::short_sha;
use crate::model::{BundleState, RepoEntry};
use crate::output as out;
use crate::store::{load_active_bundle, ActiveBundle};
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

macro_rules! emit {
    ($text:expr, $($arg:tt)*) => {{
        $text.push_str(&format!($($arg)*));
        $text.push('\n');
    }};
}

pub fn show_diff(selectors: &[String], stat: bool, published: bool) -> Result<()> {
    let active = load_active_bundle()?;
    if active.bundle.repos.is_empty() {
        bail!("The resolved bundle has no repos. Run `knit bundle add <repo-path>` first.");
    }
    println!(
        "{} {} ({})\n",
        out::heading("Bundle:"),
        out::node(&active.bundle.id),
        active.resolution_source.label()
    );

    let repos = resolve_repos(&active, selectors)?;
    let selected = !selectors.is_empty();
    let limit = if published {
        crate::parallel::forge_jobs()?
    } else {
        crate::parallel::local_jobs()?
    };
    let rendered = crate::parallel::fan_out(
        &repos,
        limit,
        |repo| repo.id.clone(),
        |repo| {
            if published {
                render_published(&active, repo, stat, selected)
            } else {
                render_repo_diff(&active, repo, stat, selected)
            }
        },
        |_, _| {},
    );
    let mut shown = 0usize;
    let mut failed = 0usize;
    for (repo, result) in repos.iter().zip(rendered) {
        match result {
            Ok(diff) => {
                print!("{}", diff.text);
                shown += usize::from(diff.shown);
            }
            Err(error) => {
                failed += 1;
                println!(
                    "{}: {} {}",
                    out::repo(&repo.id),
                    out::danger("diff failed:"),
                    format!("{error:#}").lines().next().unwrap_or_default()
                );
                println!("  {}", diff_repair(&active, repo));
            }
        }
    }

    if shown == 0 && !selected && failed == 0 {
        if published {
            println!(
                "No published reviews recorded in bundle {}",
                out::node(&active.bundle.id)
            );
        } else {
            println!(
                "{} {}",
                out::ok("No diffs found in bundle"),
                out::node(&active.bundle.id)
            );
        }
    }
    match failed {
        0 => Ok(()),
        1 => bail!("1 repository could not be diffed; its lines above say why."),
        _ => bail!("{failed} repositories could not be diffed; their lines above say why."),
    }
}

/// One repository's part of `knit diff`, rendered without printing so the
/// repositories can be read in parallel and still print in bundle order.
struct RenderedDiff {
    text: String,
    shown: bool,
}

/// What to run when a repository's diff could not be read.
fn diff_repair(active: &ActiveBundle, repo: &RepoEntry) -> String {
    if !Path::new(&repo.path).exists() {
        format!(
            "Its source repository {} is missing; move it back there (`knit doctor` lists every missing path).",
            repo.path
        )
    } else if repo.worktree_path.is_some() && checkout_dir(active, repo).is_none() {
        format!(
            "Its worktree is missing; run `knit --bundle {} bundle worktree`.",
            active.bundle.id
        )
    } else {
        "Run `knit doctor` to diagnose.".to_string()
    }
}

fn render_published(
    active: &ActiveBundle,
    repo: &RepoEntry,
    stat: bool,
    selected: bool,
) -> Result<RenderedDiff> {
    let mut text = String::new();
    let shown = show_published_diff(&mut text, active, repo, stat)
        .with_context(|| format!("{}: published diff failed", repo.id))?
        .is_some();
    if !shown {
        if selected {
            bail!("{}: published diff failed: no recorded PR/MR", repo.id);
        }
        emit!(
            text,
            "{}",
            out::muted(format!("{}: not published (no recorded PR/MR)", repo.id))
        );
    }
    Ok(RenderedDiff { text, shown })
}

fn render_repo_diff(
    active: &ActiveBundle,
    repo: &RepoEntry,
    stat: bool,
    selected: bool,
) -> Result<RenderedDiff> {
    let mut text = String::new();
    // An archived bundle is finished: its change is what was committed, not
    // what a kept worktree or an in-place source checkout holds now.
    let checkout = if active.bundle.state == Some(BundleState::Archived) {
        None
    } else {
        checkout_dir(active, repo)
    };
    let Some(checkout) = checkout else {
        let shown = show_committed_diff(&mut text, active, repo, stat, selected)?;
        return Ok(RenderedDiff { text, shown });
    };
    let base = contained_base(&checkout, &diff_base(repo, &checkout)?, "HEAD")?;
    let output = run_diff(&checkout, &base, stat)
        .with_context(|| format!("{}: failed to diff against {base}", repo.id))?;

    if output.trim().is_empty() {
        if selected {
            emit!(text, "{}: {}", out::repo(&repo.id), out::muted("no diff"));
            print_no_diff_context(&mut text, repo, &checkout)?;
        }
        return Ok(RenderedDiff { text, shown: false });
    }

    emit!(
        text,
        "== {} {} {} ==",
        out::repo(&repo.id),
        out::muted("against"),
        out::sha(short_sha(&base))
    );
    emit!(
        text,
        "{} {}",
        out::muted("checkout:"),
        out::path(checkout_display_path(repo))
    );
    emit!(text, "{output}");
    Ok(RenderedDiff { text, shown: true })
}

fn show_published_diff(
    text: &mut String,
    active: &ActiveBundle,
    repo: &RepoEntry,
    stat: bool,
) -> Result<Option<()>> {
    let checkout = checkout_dir(active, repo).context("bundle checkout unavailable")?;
    if crate::git::git_root(&checkout).ok() != canonical(&checkout) {
        bail!("bundle checkout unavailable: not a Git checkout root");
    }
    let local_head = git_output(&checkout, ["rev-parse", "--verify", "HEAD^{commit}"])
        .context("bundle checkout has no resolvable local HEAD")?;
    let Some(publication) = crate::providers::publication_for_repo(&active.bundle, &repo.id) else {
        return Ok(None);
    };
    let forge = crate::providers::by_id(&publication.provider)
        .with_context(|| format!("unknown publication provider `{}`", publication.provider))?;
    let target = published_target(&checkout, &publication.url, forge.id())?;
    let review = forge
        .view(&target, &publication.url)
        .with_context(|| format!("cannot resolve published review {}", publication.url))?;
    let sha = review
        .head_ref_oid
        .as_deref()
        .context("published review has no head SHA")?;
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("published review has no valid full head SHA");
    }

    let remote = if crate::contribution::configured(repo) {
        match crate::contribution::push_remote(&checkout, repo) {
            Ok(name) => crate::contribution::git_remote_url(&checkout, &name, true)?,
            Err(_) => crate::contribution::source(repo)
                .context("missing source remote")?
                .to_owned(),
        }
    } else {
        let name = crate::auth_git::default_remote(&checkout, true);
        crate::contribution::git_remote_url(&checkout, &name, true)?
    };
    // A URL and an empty refmap prevent configured fetch refspecs from updating
    // tracking/lease refs. The immutable host SHA is the only requested object.
    crate::git::git_output_without_recovery(
        &checkout,
        [
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            "--refmap=",
            "--",
            &remote,
            sha,
        ],
    )
    .with_context(|| format!("cannot fetch published head {sha} for {}", publication.url))?;
    git_output(&checkout, ["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .context("published head is not an available commit")?;
    let mut args = vec![
        OsString::from("--no-optional-locks"),
        OsString::from("diff"),
    ];
    args.extend(display_color_args());
    args.extend(["--no-ext-diff", "--no-textconv"].map(OsString::from));
    if stat {
        args.push(OsString::from("--stat"));
    }
    args.extend([OsString::from(sha), OsString::from("--")]);
    let output = git_output(&checkout, args)?;
    emit!(text, "== {} against published ==", out::repo(&repo.id));
    emit!(text, "review: {}", publication.url);
    emit!(text, "published: {sha}");
    emit!(text, "local HEAD: {local_head}");
    emit!(text, "checkout: {}", out::path(checkout_display_path(repo)));
    emit!(
        text,
        "{}",
        if output.trim().is_empty() {
            "no diff"
        } else {
            &output
        }
    );
    Ok(Some(()))
}

fn published_target(
    checkout: &Path,
    review_url: &str,
    provider: &str,
) -> Result<crate::providers::PrTarget> {
    let mut url = url::Url::parse(review_url).context("invalid recorded review URL")?;
    let marker = match provider {
        "github" => "/pull/",
        "gitlab" => "/-/merge_requests/",
        "forgejo" => "/pulls/",
        "bitbucket" => "/pull-requests/",
        _ => bail!("unsupported review provider `{provider}`"),
    };
    let (repo, number) = url
        .path()
        .rsplit_once(marker)
        .context("invalid recorded review URL path")?;
    if repo.trim_matches('/').is_empty() || number.parse::<u64>().is_err() {
        bail!("invalid recorded review URL path");
    }
    let repo = repo.trim_start_matches('/').to_owned();
    url.set_path(&format!("/{repo}"));
    url.set_query(None);
    url.set_fragment(None);
    // Resolve auth from the recorded review destination, not the checkout's
    // origin or the ledger's (possibly rewritten) contribution head.
    let mut target = crate::providers::PrTarget::explicit(checkout, repo);
    target.repo_remote = Some(url.to_string());
    Ok(target)
}

fn print_no_diff_context(text: &mut String, repo: &RepoEntry, checkout: &Path) -> Result<()> {
    emit!(
        text,
        "  {} {}",
        out::muted("bundle checkout:"),
        out::path(checkout.display())
    );

    let checkout_status = git_output(checkout, ["--no-optional-locks", "status", "--short"])?;
    if checkout_status.lines().any(|line| line.starts_with("??")) {
        emit!(text,
            "  {} bundle checkout has untracked files; `knit diff` follows `git diff` and does not include them",
            out::warn("Note:")
        );
    }

    let source = PathBuf::from(&repo.path);
    if canonical(&source) == canonical(checkout) {
        return Ok(());
    }

    let source_status = git_output(&source, ["--no-optional-locks", "status", "--short"])?;
    let source_head = git_output(&source, ["rev-parse", "HEAD"])?;
    let checkout_head = git_output(checkout, ["rev-parse", "HEAD"])?;
    if source_status.trim().is_empty() && source_head == checkout_head {
        return Ok(());
    }

    let source_branch = current_branch(&source)?.unwrap_or_else(|| "detached".to_string());
    let checkout_branch = current_branch(checkout)?.unwrap_or_else(|| "detached".to_string());
    let source_state = if source_status.trim().is_empty() {
        "clean"
    } else {
        "modified"
    };
    emit!(
        text,
        "  {} source checkout {} is {} on {} at {}; bundle checkout is on {} at {}",
        out::warn("Note:"),
        out::path(source.display()),
        source_state,
        out::branch(source_branch),
        out::sha(short_sha(&source_head)),
        out::branch(checkout_branch),
        out::sha(short_sha(&checkout_head))
    );
    Ok(())
}

/// Git environment for reading only what is already in a local object store:
/// no lazy fetch from a partial clone's promisor remote, no credential prompt.
const LOCAL_OBJECTS_ONLY: [(&str, &str); 2] =
    [("GIT_NO_LAZY_FETCH", "1"), ("GIT_TERMINAL_PROMPT", "0")];

/// Shows a repository's committed change when the bundle has no checkout for
/// it: the bundle is archived, or its worktrees were removed after landing.
/// The commits stay in the source repository's object store (worktrees share
/// it), so this diffs the recorded base against the bundle's last commit
/// there, reading only local objects and never fetching. Returns whether
/// anything about the repository was printed besides "checkout missing".
fn show_committed_diff(
    text: &mut String,
    active: &ActiveBundle,
    repo: &RepoEntry,
    stat: bool,
    selected: bool,
) -> Result<bool> {
    let source = PathBuf::from(&repo.path);
    let tip = source
        .exists()
        .then(|| committed_tip(active, repo, &source))
        .flatten();
    let Some((tip, tip_label)) = tip else {
        emit!(
            text,
            "{}: {}",
            out::repo(&repo.id),
            out::danger("checkout missing")
        );
        return Ok(false);
    };
    let base = diff_base(repo, &source)?;
    for sha in [&tip, &base] {
        if !local_commit_exists(&source, sha) {
            emit!(
                text,
                "{}: {}",
                out::repo(&repo.id),
                out::danger(format!(
                    "commit {} is not in the local repository {}, so its change cannot be shown",
                    short_sha(sha),
                    source.display()
                ))
            );
            emit!(text, "  {}", fetch_hint(&source, sha));
            return Ok(true);
        }
    }

    let mut args = vec![OsString::from("diff")];
    args.extend(display_color_args());
    if stat {
        args.push(OsString::from("--stat"));
    }
    args.extend([
        OsString::from(format!("{base}...{tip}")),
        OsString::from("--"),
    ]);
    let output = crate::git::git_output_with_env(&source, args, &LOCAL_OBJECTS_ONLY)
        .with_context(|| format!("{}: failed to diff {base}...{tip}", repo.id))?;
    if output.trim().is_empty() {
        if selected {
            emit!(text, "{}: {}", out::repo(&repo.id), out::muted("no diff"));
        }
        return Ok(false);
    }
    emit!(
        text,
        "== {} {} {} ==",
        out::repo(&repo.id),
        out::muted("against"),
        out::sha(short_sha(&base))
    );
    emit!(
        text,
        "{} none; committed change up to {} ({tip_label}), read from {}",
        out::muted("checkout:"),
        out::sha(short_sha(&tip)),
        out::path(source.display())
    );
    emit!(text, "{output}");
    Ok(true)
}

/// The bundle's last commit in a repository without a checkout: the local
/// feature branch while it exists, otherwise the last commit the bundle
/// recorded (the branch may be deleted after a squash landing while its
/// commits are still in the object store).
fn committed_tip(
    active: &ActiveBundle,
    repo: &RepoEntry,
    source: &Path,
) -> Option<(String, String)> {
    if let Some(branch) = &repo.feature_branch {
        if let Ok(Some(sha)) = crate::git::ref_commit_sha(source, &format!("refs/heads/{branch}")) {
            return Some((sha, format!("branch {branch}")));
        }
    }
    crate::tracking::ledger_recorded_head_sha(&active.bundle, repo)
        .or_else(|| repo.head_sha.clone())
        .map(|sha| (sha, "last recorded commit".to_string()))
}

pub(crate) fn local_commit_exists(repo_dir: &Path, sha: &str) -> bool {
    crate::git::git_output_with_env(
        repo_dir,
        ["cat-file", "-e", &format!("{sha}^{{commit}}")],
        &LOCAL_OBJECTS_ONLY,
    )
    .is_ok()
}

/// What would bring a missing commit into `repo_dir`. Inspection never
/// fetches, so this names the command instead of running it.
pub(crate) fn fetch_hint(repo_dir: &Path, sha: &str) -> String {
    let remotes = crate::git::git_output_with_env(repo_dir, ["remote"], &LOCAL_OBJECTS_ONLY)
        .unwrap_or_default();
    let remotes = remotes
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>();
    let Some(first) = remotes.first() else {
        return "Knit reads only local Git objects, and this repository has no remote to fetch it from."
            .to_string();
    };
    let preferred = crate::auth_git::default_remote(repo_dir, false);
    let remote = if remotes.contains(&preferred.as_str()) {
        preferred.as_str()
    } else {
        first
    };
    let dir = repo_dir.display().to_string();
    let dir = if dir.contains(char::is_whitespace) {
        format!("'{dir}'")
    } else {
        dir
    };
    format!(
        "Knit reads only local Git objects. `git -C {dir} fetch {remote} {sha}` fetches it if {remote} still has it; after a branch is deleted, its review often still holds the commits."
    )
}

fn run_diff(checkout: &Path, base: &str, stat: bool) -> Result<String> {
    let mut args = vec![OsString::from("diff")];
    args.extend(display_color_args());
    if stat {
        args.push(OsString::from("--stat"));
    }
    args.push(OsString::from(base));
    git_output(checkout, args)
}

fn diff_base(repo: &RepoEntry, checkout: &Path) -> Result<String> {
    if let Some(base_sha) = &repo.base_sha {
        return Ok(base_sha.clone());
    }

    let repo_root = PathBuf::from(&repo.path);
    let base_ref = resolve_base_ref(&repo_root, &repo.base_branch);
    git_output(checkout, ["rev-parse", &base_ref]).map(|sha| sha.trim().to_string())
}

fn resolve_repos<'a>(active: &'a ActiveBundle, selectors: &[String]) -> Result<Vec<&'a RepoEntry>> {
    if selectors.is_empty() {
        return Ok(active.bundle.repos.iter().collect());
    }

    let mut indexes = BTreeSet::new();
    for selector in selectors {
        let matches = active
            .bundle
            .repos
            .iter()
            .enumerate()
            .filter_map(|(index, repo)| repo_matches(active, repo, selector).then_some(index))
            .collect::<Vec<_>>();

        if matches.is_empty() {
            bail!("No tracked repo matched `{selector}`.");
        }

        indexes.extend(matches);
    }

    Ok(indexes
        .into_iter()
        .map(|index| &active.bundle.repos[index])
        .collect())
}

fn repo_matches(active: &ActiveBundle, repo: &RepoEntry, selector: &str) -> bool {
    if selector == repo.id || selector == repo.path {
        return true;
    }

    if repo
        .worktree_path
        .as_ref()
        .is_some_and(|worktree_path| selector == worktree_path)
    {
        return true;
    }

    let selector_path = Path::new(selector);
    if !selector_path.exists() {
        return false;
    }

    let Some(selector_abs) = canonical(selector_path) else {
        return false;
    };

    canonical(Path::new(&repo.path)).is_some_and(|path| path == selector_abs)
        || repo
            .worktree_path
            .as_ref()
            .and_then(|path| canonical(&active.root.join(path)))
            .is_some_and(|path| path == selector_abs)
}

fn canonical(path: &Path) -> Option<PathBuf> {
    crate::paths::canonicalize(path).ok()
}
