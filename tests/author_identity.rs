mod common;
use common::*;
use std::{fs, path::PathBuf, process::Command};

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    checkout: PathBuf,
    remote: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = unique_temp_dir();
        let (remote, local, _) = init_remote_repo(&root, "repo");
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        knit(&workspace, ["init", "example"]);
        knit(
            &workspace,
            ["project", "add", "repo", local.to_str().unwrap()],
        );
        knit(&workspace, ["bundle", "identity"]);
        let checkout = workspace.join(".knit/worktrees/identity/repo");
        git(&checkout, ["config", "commit.gpgsign", "false"]);
        Self {
            root,
            workspace,
            checkout,
            remote,
        }
    }
    fn injected(&self, args: &[&str]) -> (String, String, bool) {
        knit_split_output(
            &self.workspace,
            args,
            &[
                ("GIT_AUTHOR_NAME", "Injected Actor"),
                ("GIT_AUTHOR_EMAIL", "injected@example.test"),
            ],
        )
    }
    fn commit(&self, name: &str) {
        fs::write(self.checkout.join(name), name).unwrap();
        let (out, err, ok) = self.injected(&["commit", "--all", "-m", name]);
        assert!(ok, "{out}\n{err}");
        assert!(err.contains("ignoring GIT_AUTHOR_NAME"), "{err}");
        assert_eq!(
            git(&self.checkout, ["show", "-s", "--format=%an <%ae>", "HEAD"]).trim(),
            "Knit Smoke <knit@example.test>"
        );
    }
    fn foreign(&self) -> String {
        fs::write(self.checkout.join("foreign.txt"), "foreign change").unwrap();
        git(&self.checkout, ["add", "foreign.txt"]);
        // Model an already-polluted commit from a harness, without changing
        // the repository's configured identity.
        let output = Command::new("git")
            .args(["commit", "--allow-empty", "-m", "Foreign change"])
            .current_dir(&self.checkout)
            .env("GIT_AUTHOR_NAME", "Other Author")
            .env("GIT_AUTHOR_EMAIL", "other@example.test")
            .env("GIT_CONFIG_GLOBAL", isolated_git_config_global())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        git(&self.checkout, ["rev-parse", "HEAD"]).trim().into()
    }
}

#[test]
fn injected_author_is_ignored_for_commit_and_squash() {
    let f = Fixture::new();
    f.commit("one");
    f.commit("two");
    let (out, err, ok) = f.injected(&["squash", "-m", "Combined change"]);
    assert!(ok, "{out}\n{err}");
    assert!(err.contains("ignoring GIT_AUTHOR_NAME"));
    assert_eq!(
        git(&f.checkout, ["show", "-s", "--format=%an <%ae>", "HEAD"]).trim(),
        "Knit Smoke <knit@example.test>"
    );
}

#[test]
fn push_lists_foreign_authors_and_explicit_bypass_preserves_signing_gate() {
    let f = Fixture::new();
    let sha = f.foreign();
    let (_, err, ok) = f.injected(&["push", "--no-remote"]);
    assert!(!ok);
    assert!(err.contains(&sha), "{err}");
    git(&f.checkout, ["config", "commit.gpgsign", "true"]);
    let (_, err, ok) = f.injected(&["push", "--no-remote", "--allow-foreign-author"]);
    assert!(!ok);
    assert!(err.contains("unsigned"), "{err}");
    git(&f.checkout, ["config", "commit.gpgsign", "false"]);
    let (out, err, ok) = f.injected(&["push", "--no-remote", "--allow-foreign-author"]);
    assert!(ok, "{out}\n{err}");
    // Already-published foreign history is not newly outgoing work.
    f.commit("own");
    let (out, err, ok) = f.injected(&["push", "--no-remote"]);
    assert!(ok, "{out}\n{err}");
}

#[test]
fn split_push_destination_and_rewritten_history_are_checked() {
    let f = Fixture::new();
    let fork = f.root.join("fork.git");
    git(
        &f.root,
        [
            "clone",
            "--bare",
            f.remote.to_str().unwrap(),
            fork.to_str().unwrap(),
        ],
    );
    git(
        &f.checkout,
        [
            "remote",
            "set-url",
            "--push",
            "origin",
            fork.to_str().unwrap(),
        ],
    );
    let sha = f.foreign();
    // Upstream has this commit, but the push fork does not: it must be checked.
    git(
        &f.checkout,
        [
            "push",
            f.remote.to_str().unwrap(),
            "HEAD:refs/heads/knit/identity",
        ],
    );
    let (_, err, ok) = f.injected(&["push", "--no-remote"]);
    assert!(!ok);
    assert!(err.contains(&sha), "{err}");
    let (out, err, ok) = f.injected(&["push", "--no-remote", "--allow-foreign-author"]);
    assert!(ok, "{out}\n{err}");
    git(
        &f.checkout,
        ["commit", "--amend", "-m", "Rewritten foreign change"],
    );
    let rewritten = git(&f.checkout, ["rev-parse", "HEAD"]);
    let (_, err, ok) = f.injected(&["push", "--no-remote", "--force-with-lease"]);
    assert!(!ok);
    assert!(err.contains(rewritten.trim()), "{err}");
}

#[test]
fn ssh_signed_configured_commit_passes_preflight_with_injected_author() {
    let f = Fixture::new();
    let key = f.root.join("signing-key");
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(status.success());
    git(&f.checkout, ["config", "gpg.format", "ssh"]);
    git(
        &f.checkout,
        ["config", "user.signingkey", key.to_str().unwrap()],
    );
    git(&f.checkout, ["config", "commit.gpgsign", "true"]);
    f.commit("signed");
    assert!(git(&f.checkout, ["cat-file", "commit", "HEAD"])
        .contains("gpgsig -----BEGIN SSH SIGNATURE-----"));
    let (out, err, ok) = f.injected(&["push", "--no-remote"]);
    assert!(ok, "{out}\n{err}");
}

#[test]
fn moved_base_rebase_preserves_original_author() {
    let f = Fixture::new();
    fs::write(f.checkout.join("foreign.txt"), "foreign change").unwrap();
    git(&f.checkout, ["add", "foreign.txt"]);
    git(
        &f.checkout,
        [
            "commit",
            "--author=Other Person <other@example.com>",
            "-m",
            "Foreign change",
        ],
    );
    let original = git(&f.checkout, ["rev-parse", "HEAD"]);
    knit(&f.workspace, ["sync"]);
    let collaborator = f.root.join("repo-collaborator");
    fs::write(collaborator.join("upstream.txt"), "upstream change").unwrap();
    git(&collaborator, ["add", "upstream.txt"]);
    git(&collaborator, ["commit", "-m", "Upstream change"]);
    git(&collaborator, ["push", "origin", "main"]);
    let new_base = git(&collaborator, ["rev-parse", "HEAD"]);
    let (out, err, ok) = f.injected(&["rebase"]);
    assert!(ok, "{out}\n{err}");
    assert!(!err.contains("ignoring GIT_AUTHOR_NAME"), "{err}");
    assert_ne!(git(&f.checkout, ["rev-parse", "HEAD"]), original);
    assert_eq!(git(&f.checkout, ["rev-parse", "HEAD^"]), new_base);
    assert_eq!(
        git(&f.checkout, ["show", "-s", "--format=%an <%ae>", "HEAD"]).trim(),
        "Other Person <other@example.com>"
    );
    assert_eq!(
        fs::read_to_string(f.checkout.join("foreign.txt")).unwrap(),
        "foreign change"
    );
}

#[test]
fn merged_upstream_history_is_excluded_from_outgoing_author_checks() {
    let f = Fixture::new();
    f.commit("feature");
    let collaborator = f.root.join("repo-collaborator");
    fs::write(collaborator.join("upstream.txt"), "upstream\n").unwrap();
    git(&collaborator, ["add", "upstream.txt"]);
    git(
        &collaborator,
        [
            "-c",
            "user.name=Upstream Author",
            "-c",
            "user.email=upstream@example.test",
            "commit",
            "-m",
            "Upstream edit",
        ],
    );
    git(&collaborator, ["push", "origin", "main"]);
    git(&f.checkout, ["fetch", "origin"]);
    git(&f.checkout, ["merge", "--no-edit", "origin/main"]);
    let (out, err, ok) = f.injected(&["push", "--no-remote"]);
    assert!(ok, "{out}\n{err}");
}

#[test]
fn single_commit_squash_corrects_pollution_even_when_message_is_unchanged() {
    let f = Fixture::new();
    let base = git(&f.checkout, ["rev-parse", "HEAD"]);
    f.foreign();
    let (out, err, ok) = f.injected(&["squash", "-m", "Foreign change"]);
    assert!(ok, "{out}\n{err}");
    assert_eq!(git(&f.checkout, ["rev-parse", "HEAD^"]), base);
    assert_eq!(
        git(&f.checkout, ["show", "-s", "--format=%an <%ae>", "HEAD"]).trim(),
        "Knit Smoke <knit@example.test>"
    );
}

fn recorded_repo(f: &Fixture) -> knit::model::RepoEntry {
    let bundle: knit::model::ChangeGroup = serde_json::from_slice(
        &fs::read(f.workspace.join(".knit/bundles/identity.bundle.json")).unwrap(),
    )
    .unwrap();
    bundle.repos.into_iter().next().unwrap()
}

#[test]
fn publication_checks_pre_pushed_pollution_and_author_override_cannot_bypass_signing() {
    let f = Fixture::new();
    let sha = f.foreign();
    let repo = recorded_repo(&f);
    git(
        &f.checkout,
        ["push", "origin", "HEAD:refs/heads/knit/identity"],
    );
    // A push has no new outgoing work; a new review still introduces this commit.
    let remotes = knit::contribution::CheckoutRemotes::read(&f.checkout).unwrap();
    knit::author::preflight_push(&f.checkout, &remotes, &repo, "origin", false).unwrap();
    let error = knit::author::preflight_publish(&f.checkout, &repo, "origin", None, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains(&sha) && error.contains("author"), "{error}");
    knit::author::preflight_publish(&f.checkout, &repo, "origin", None, true).unwrap();
    git(&f.checkout, ["config", "commit.gpgsign", "true"]);
    let remotes = knit::contribution::CheckoutRemotes::read(&f.checkout).unwrap();
    knit::author::preflight_push(&f.checkout, &remotes, &repo, "origin", false).unwrap();
    let error = knit::author::preflight_publish(&f.checkout, &repo, "origin", None, true)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&sha) && error.contains("unsigned"),
        "{error}"
    );
}

#[test]
fn publication_uses_effective_named_target_and_rejects_missing_target() {
    let f = Fixture::new();
    let sha = f.foreign();
    let repo = recorded_repo(&f);
    git(&f.checkout, ["push", "origin", "HEAD:refs/heads/release"]);
    let error = knit::author::preflight_publish(&f.checkout, &repo, "origin", None, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains(&sha), "{error}");
    // The foreign commit is already in this review's selected upstream base.
    knit::author::preflight_publish(&f.checkout, &repo, "origin", Some("release"), false).unwrap();
    let error = knit::author::preflight_publish(
        &f.checkout,
        &repo,
        "origin",
        Some("missing-target"),
        false,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("missing-target") && error.contains("unavailable"),
        "{error}"
    );
}

/// No system config either, so no scope supplies an identity and git would
/// fall back to the operating-system user and host name.
const NO_SYSTEM_CONFIG: &[(&str, &str)] = &[("GIT_CONFIG_NOSYSTEM", "1")];

fn unset_identity(repo: &std::path::Path) {
    git(repo, ["config", "--unset", "user.name"]);
    git(repo, ["config", "--unset", "user.email"]);
}

fn head(checkout: &std::path::Path) -> String {
    git(checkout, ["rev-parse", "HEAD"]).trim().to_owned()
}

#[test]
fn commit_refuses_before_any_repository_when_git_would_invent_an_identity() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let (api, web, docs) = (root.join("api"), root.join("web"), root.join("docs"));
    init_repo(&api, "api");
    init_repo(&web, "web");
    init_repo(&docs, "docs");
    knit(&workspace, ["bundle", "identity"]);
    for repo in [&api, &web, &docs] {
        knit(&workspace, ["bundle", "add", repo.to_str().unwrap()]);
    }
    unset_identity(&web);
    git(&docs, ["config", "--unset", "user.email"]);
    let checkouts: Vec<_> = ["api", "web", "docs"]
        .iter()
        .map(|id| workspace.join(".knit/worktrees/identity").join(id))
        .collect();
    let before: Vec<_> = checkouts.iter().map(|c| head(c)).collect();
    for checkout in &checkouts {
        append_line(&checkout.join("app.txt"), "change");
    }

    let (out, err, ok) = knit_split_output(
        &workspace,
        &["commit", "--all", "-m", "Change"],
        NO_SYSTEM_CONFIG,
    );
    assert!(!ok, "{out}\n{err}");
    assert!(err.contains("git would make up an identity"), "{err}");
    assert!(
        err.contains("web: missing user.name and user.email"),
        "{err}"
    );
    assert!(err.contains("docs: missing user.email"), "{err}");
    assert!(!err.contains("api:"), "{err}");
    assert!(err.contains("git config --global user.email"), "{err}");
    // Nothing was committed anywhere, including the repository that has an
    // identity, and the bundle records no commit group.
    let after: Vec<_> = checkouts.iter().map(|c| head(c)).collect();
    assert_eq!(before, after);
    let bundle: serde_json::Value = serde_json::from_slice(
        &fs::read(workspace.join(".knit/bundles/identity.bundle.json")).unwrap(),
    )
    .unwrap();
    assert!(bundle["commitGroups"]
        .as_array()
        .is_none_or(|groups| groups.is_empty()));

    configure_git_user(&web);
    configure_git_user(&docs);
    let (out, err, ok) = knit_split_output(
        &workspace,
        &["commit", "--all", "-m", "Change"],
        NO_SYSTEM_CONFIG,
    );
    assert!(ok, "{out}\n{err}");
    for checkout in &checkouts {
        assert_eq!(
            git(checkout, ["show", "-s", "--format=%an <%ae>", "HEAD"]).trim(),
            "Knit Smoke <knit@example.test>"
        );
    }
}

#[test]
fn push_names_every_missing_identity_key() {
    let f = Fixture::new();
    f.foreign();
    unset_identity(&f.root.join("repo"));
    let (out, err, ok) =
        knit_split_output(&f.workspace, &["push", "--no-remote"], NO_SYSTEM_CONFIG);
    assert!(!ok, "{out}\n{err}");
    assert!(
        err.contains("Configure user.name and user.email in git config"),
        "{err}"
    );
}

#[test]
fn merge_refuses_before_merging_when_git_would_invent_an_identity() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let backend = root.join("backend");
    init_repo(&backend, "backend");
    git(&backend, ["branch", "staging"]);
    knit(&workspace, ["bundle", "identity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let checkout = workspace.join(".knit/worktrees/identity/backend");
    append_line(&checkout.join("app.txt"), "feature");
    knit(&workspace, ["commit", "--all", "-m", "Feature"]);
    let staging = git(&backend, ["rev-parse", "staging"]);
    unset_identity(&backend);

    let (out, err, ok) = knit_split_output(
        &workspace,
        &["merge", "identity", "--into", "staging"],
        NO_SYSTEM_CONFIG,
    );
    assert!(!ok, "{out}\n{err}");
    assert!(
        err.contains("backend: missing user.name and user.email"),
        "{err}"
    );
    assert_eq!(git(&backend, ["rev-parse", "staging"]), staging);
    let merge_worktree = workspace.join(".knit/merge-worktrees/staging/backend");
    assert_eq!(git(&merge_worktree, ["rev-parse", "HEAD"]), staging);
    assert!(fs::read_dir(workspace.join(".knit/merge-runs"))
        .map(|entries| entries.count() == 0)
        .unwrap_or(true));
}

#[test]
fn land_update_refuses_before_merging_the_base_when_git_would_invent_an_identity() {
    let f = Fixture::new();
    f.commit("feature");
    write_bundle_publications(&f.workspace, "identity", "OPEN");
    let collaborator = f.root.join("repo-collaborator");
    fs::write(collaborator.join("upstream.txt"), "upstream change").unwrap();
    git(&collaborator, ["add", "upstream.txt"]);
    git(&collaborator, ["commit", "-m", "Upstream change"]);
    git(&collaborator, ["push", "origin", "main"]);
    let before = head(&f.checkout);
    unset_identity(&f.root.join("repo"));

    let (out, err, ok) = knit_split_output(&f.workspace, &["land", "update"], NO_SYSTEM_CONFIG);
    assert!(!ok, "{out}\n{err}");
    assert!(
        err.contains("repo: missing user.name and user.email"),
        "{err}"
    );
    assert_eq!(head(&f.checkout), before);
}

#[test]
fn squash_and_revert_refuse_before_committing_when_git_would_invent_an_identity() {
    let f = Fixture::new();
    f.commit("one");
    f.commit("two");
    knit(&f.workspace, ["revert", "HEAD"]);
    let before = head(&f.checkout);
    unset_identity(&f.root.join("repo"));

    let (out, err, ok) = knit_split_output(
        &f.workspace,
        &["squash", "-m", "Combined"],
        NO_SYSTEM_CONFIG,
    );
    assert!(!ok, "{out}\n{err}");
    assert!(
        err.contains("repo: missing user.name and user.email"),
        "{err}"
    );
    assert_eq!(head(&f.checkout), before);

    let (out, err, ok) = knit_split_output(
        &f.workspace,
        &["revert", "HEAD", "--apply"],
        NO_SYSTEM_CONFIG,
    );
    assert!(!ok, "{out}\n{err}");
    assert!(
        err.contains("repo: missing user.name and user.email"),
        "{err}"
    );
    assert_eq!(head(&f.checkout), before);
    assert!(git(&f.checkout, ["status", "--short"]).trim().is_empty());
}
