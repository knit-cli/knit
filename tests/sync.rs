mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};

struct BehindBundle {
    root: PathBuf,
    workspace: PathBuf,
    backend: PathBuf,
    feature: PathBuf,
    collaborator: PathBuf,
    first_base: String,
}

/// A one-repo bundle with two commits on `app.txt` whose base then gained a
/// commit adding `base.txt` that the feature branch does not contain.
fn bundle_behind_its_base() -> BehindBundle {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&feature.join("app.txt"), "first feature step");
    knit(&workspace, ["commit", "--all", "-m", "First feature step"]);
    append_line(&feature.join("app.txt"), "second feature step");
    knit(&workspace, ["commit", "--all", "-m", "Second feature step"]);
    let first_base = read_bundle(&workspace)["repos"][0]["baseSha"]
        .as_str()
        .unwrap()
        .to_owned();

    fs::write(collaborator.join("base.txt"), "upstream change\n").unwrap();
    git(&collaborator, ["add", "base.txt"]);
    git(&collaborator, ["commit", "-m", "Upstream change"]);
    git(&collaborator, ["push", "origin", "main"]);
    BehindBundle {
        root,
        workspace,
        backend,
        feature,
        collaborator,
        first_base,
    }
}

fn set_recorded_base(workspace: &Path, sha: &str) {
    let path = workspace.join(".knit/bundles/venue-capacity.bundle.json");
    let mut bundle = read_bundle(workspace);
    bundle["repos"][0]["baseSha"] = serde_json::json!(sha);
    fs::write(&path, serde_json::to_vec_pretty(&bundle).unwrap()).unwrap();
}

fn assert_diff_shows_only_bundle_work(workspace: &Path) {
    let stat = knit(workspace, ["diff", "--stat"]);
    assert!(
        stat.contains("app.txt") && !stat.contains("base.txt"),
        "{stat}"
    );
}

#[test]
fn pull_updates_the_base_checkout_and_keeps_the_base_the_branch_contains() {
    let f = bundle_behind_its_base();
    let feature_head_before = git(&f.feature, ["rev-parse", "HEAD"]);
    let remote_sha = git(&f.collaborator, ["rev-parse", "HEAD"]);

    let pull = knit(&f.workspace, ["pull", "backend"]);
    assert!(pull.contains("backend"));
    assert!(pull.contains(&remote_sha[..7]));
    assert_eq!(git(&f.backend, ["rev-parse", "HEAD"]), remote_sha);
    assert_eq!(
        read_bundle(&f.workspace)["repos"][0]["baseSha"].as_str(),
        Some(&*f.first_base)
    );
    assert_eq!(git(&f.feature, ["rev-parse", "HEAD"]), feature_head_before);

    assert_diff_shows_only_bundle_work(&f.workspace);
    knit(&f.workspace, ["squash", "-m", "Venue capacity"]);
    let range = format!("{}..HEAD", f.first_base);
    assert_eq!(git(&f.feature, ["rev-list", "--count", &range]).trim(), "1");

    append_line(&f.collaborator.join("app.txt"), "second remote base update");
    git(&f.collaborator, ["add", "app.txt"]);
    git(
        &f.collaborator,
        ["commit", "-m", "Second remote base update"],
    );
    git(&f.collaborator, ["push", "origin", "main"]);
    append_line(&f.backend.join("app.txt"), "local dirty base checkout");

    let dirty_pull = knit_fails(&f.workspace, ["pull", "backend"]);
    assert!(dirty_pull.contains("Refusing to pull with uncommitted changes"));
    assert!(dirty_pull.contains("backend"));

    fs::remove_dir_all(f.root).unwrap();
}

#[test]
fn a_recorded_base_the_branch_lacks_falls_back_to_the_fork_point_and_is_repaired() {
    let f = bundle_behind_its_base();
    git(&f.backend, ["pull", "--ff-only"]);
    let pulled = git(&f.backend, ["rev-parse", "HEAD"]).trim().to_owned();
    // What an older Knit wrote after `knit pull` inside the bundle.
    set_recorded_base(&f.workspace, &pulled);

    assert_diff_shows_only_bundle_work(&f.workspace);
    knit(&f.workspace, ["squash", "-m", "Venue capacity"]);
    assert_eq!(
        read_bundle(&f.workspace)["repos"][0]["baseSha"].as_str(),
        Some(&*f.first_base)
    );
    let range = format!("{}..HEAD", f.first_base);
    assert_eq!(git(&f.feature, ["rev-list", "--count", &range]).trim(), "1");

    set_recorded_base(&f.workspace, &pulled);
    knit(&f.workspace, ["pull", "backend"]);
    assert_eq!(
        read_bundle(&f.workspace)["repos"][0]["baseSha"].as_str(),
        Some(&*f.first_base)
    );

    fs::remove_dir_all(f.root).unwrap();
}

#[test]
fn sync_repairs_a_recorded_base_the_branch_lacks() {
    let f = bundle_behind_its_base();
    let upstream = git(&f.collaborator, ["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    append_line(&f.collaborator.join("app.txt"), "second upstream change");
    git(&f.collaborator, ["commit", "-am", "Second upstream change"]);
    git(&f.collaborator, ["push", "origin", "main"]);
    git(&f.backend, ["pull", "--ff-only"]);
    let pulled = git(&f.backend, ["rev-parse", "HEAD"]).trim().to_owned();

    // An outside commit on top of a base an older Knit recorded after `knit pull`.
    set_recorded_base(&f.workspace, &pulled);
    append_line(&f.feature.join("app.txt"), "third feature step");
    git(&f.feature, ["commit", "-am", "Third feature step"]);
    knit(&f.workspace, ["sync"]);
    assert_eq!(
        read_bundle(&f.workspace)["repos"][0]["baseSha"].as_str(),
        Some(&*f.first_base)
    );

    // A hand merge of an older base commit than the one recorded.
    set_recorded_base(&f.workspace, &pulled);
    git(&f.feature, ["merge", "--no-ff", "--no-edit", &upstream]);
    knit(&f.workspace, ["sync"]);
    let bundle = read_bundle(&f.workspace);
    assert_eq!(bundle["repos"][0]["baseSha"].as_str(), Some(&*upstream));
    let change = &bundle["nodes"].as_array().unwrap().last().unwrap()["repoChanges"][0];
    assert_eq!(change["baseAfterSha"].as_str(), Some(&*upstream));
    assert_diff_shows_only_bundle_work(&f.workspace);

    fs::remove_dir_all(f.root).unwrap();
}

#[test]
fn pull_current_fast_forwards_project_repos_and_reports() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, backend_collab) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _frontend_collab) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(
        &workspace,
        ["project", "add", "frontend", frontend.to_str().unwrap()],
    );

    // Advance backend's origin main; leave frontend with a local dirty edit.
    append_line(&backend_collab.join("app.txt"), "remote main update");
    git(&backend_collab, ["add", "app.txt"]);
    git(&backend_collab, ["commit", "-m", "Remote main update"]);
    git(&backend_collab, ["push", "origin", "main"]);
    let backend_sha = git(&backend_collab, ["rev-parse", "HEAD"]);
    append_line(&frontend.join("app.txt"), "local uncommitted edit");

    let report = knit(&workspace, ["pull", "--current"]);
    assert!(report.contains("Current checkouts:"));
    assert!(report.contains("backend"));
    assert!(report.contains(&backend_sha[..7]));
    assert!(report.contains("frontend"));
    assert!(report.contains("skipped"));

    // Backend's source checkout fast-forwarded; the dirty repo was left alone.
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), backend_sha);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_base_updates_configured_base_without_switching_current_checkout() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    git(&backend, ["checkout", "-b", "topic"]);
    let topic_head = git(&backend, ["rev-parse", "HEAD"]);

    append_line(&collaborator.join("app.txt"), "remote base update");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Remote base update"]);
    git(&collaborator, ["push", "origin", "main"]);
    let remote_head = git(&collaborator, ["rev-parse", "HEAD"]);

    let report = knit(&workspace, ["pull", "--base"]);
    assert!(report.contains("Base branches:"), "{report}");
    assert!(report.contains("backend"), "{report}");
    assert_eq!(git(&backend, ["branch", "--show-current"]).trim(), "topic");
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), topic_head);
    assert_eq!(git(&backend, ["rev-parse", "main"]), remote_head);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_base_refuses_to_discard_divergent_local_base_commits() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    append_line(&backend.join("app.txt"), "local base commit");
    git(&backend, ["add", "app.txt"]);
    git(&backend, ["commit", "-m", "Local base commit"]);
    let local_base = git(&backend, ["rev-parse", "main"]);
    git(&backend, ["checkout", "-b", "topic"]);
    let topic_head = git(&backend, ["rev-parse", "HEAD"]);

    append_line(&collaborator.join("app.txt"), "remote base commit");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Remote base commit"]);
    git(&collaborator, ["push", "origin", "main"]);
    let remote_base = git(&collaborator, ["rev-parse", "HEAD"]);

    let report = knit_fails(&workspace, ["pull", "--base"]);
    assert!(report.contains("Base branches:"), "{report}");
    assert!(report.contains("has diverged"), "{report}");
    assert_eq!(git(&backend, ["rev-parse", "main"]), local_base);
    assert_eq!(git(&backend, ["rev-parse", "origin/main"]), remote_base);
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), topic_head);
    assert_eq!(git(&backend, ["branch", "--show-current"]).trim(), "topic");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn workspace_status_distinguishes_current_checkout_from_configured_base() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    git(&backend, ["checkout", "-b", "topic"]);
    append_line(&backend.join("app.txt"), "dirty topic checkout");

    append_line(&collaborator.join("app.txt"), "remote base update");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Remote base update"]);
    git(&collaborator, ["push", "origin", "main"]);
    git(&backend, ["fetch", "origin", "main"]);

    let status = knit(&workspace, ["workspace", "status"]);
    assert!(status.contains("Project: demo"), "{status}");
    assert!(status.contains("backend"), "{status}");
    assert!(status.contains("current=topic"), "{status}");
    assert!(status.contains("base=main"), "{status}");
    assert!(status.contains("behind=1"), "{status}");
    assert!(status.contains("dirty"), "{status}");

    fs::remove_dir_all(root).unwrap();
}

/// Project files written by `knit clone` before it recorded one entry per
/// local id can list a repository twice. Every command reading the project
/// must see it once.
#[test]
fn status_commands_list_each_repo_once_when_the_project_file_repeats_an_entry() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collab) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _frontend_collab) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(
        &workspace,
        ["project", "add", "frontend", frontend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "some feature"]);

    let project_path = workspace.join(".knit/projects/demo.project.json");
    let mut project: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&project_path).unwrap()).unwrap();
    let repos = project["repos"].as_array_mut().unwrap();
    let mut repeated = repos.clone();
    for entry in &mut repeated {
        entry["remote"] = serde_json::json!("https://github.com/contributor/fork.git");
    }
    repos.extend(repeated);
    fs::write(
        &project_path,
        format!("{}\n", serde_json::to_string_pretty(&project).unwrap()),
    )
    .unwrap();

    let bundle_root = workspace.join(".knit/worktrees/some-feature");
    for args in [&["workspace", "status"][..], &["auth", "status"][..]] {
        let output = knit(&bundle_root, args);
        for id in ["backend", "frontend"] {
            let rows = output
                .lines()
                .filter(|line| line.split_whitespace().next() == Some(id))
                .count();
            assert_eq!(rows, 1, "{args:?} lists {id} {rows} times:\n{output}");
        }
    }

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn plain_pull_updates_project_without_an_active_bundle() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    // Both a new project and a clone containing only archived history have
    // source checkouts to pull, even though neither has an active bundle.
    for archived_history in [false, true] {
        if archived_history {
            knit(&workspace, ["bundle", "finished work"]);
            knit(&workspace, ["bundle", "archive", "finished-work"]);
        }
        let before = git(&backend, ["rev-parse", "HEAD"]);
        append_line(&collaborator.join("app.txt"), "remote update");
        git(&collaborator, ["commit", "-am", "Remote update"]);
        git(&collaborator, ["push", "origin", "main"]);
        let expected = git(&collaborator, ["rev-parse", "HEAD"]);

        // Invalid explicit contexts must still fail, never silently broaden
        // the operation to the entire project.
        knit_fails(&workspace, ["--bundle", "missing", "pull"]);
        knit_fails_with_env(&workspace, ["pull"], &[("KNIT_BUNDLE", "missing")]);
        assert_eq!(git(&backend, ["rev-parse", "HEAD"]), before);

        let report = knit(&workspace, ["pull"]);
        assert!(report.contains("Current checkouts:"), "{report}");
        assert!(report.contains(&expected[..7]), "{report}");
        assert_eq!(git(&backend, ["rev-parse", "HEAD"]), expected);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_everything_at_root_reports_without_refusing_multiple_bundles() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collab) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    // Two open bundles: the old workspace-fallback guard refused a bare pull at
    // the root. The new aggregate pull reports instead.
    knit(&workspace, ["bundle", "feature one"]);
    knit(&workspace, ["bundle", "feature two"]);

    let report = knit(&workspace, ["pull"]);
    assert!(!report.contains("Refusing"));
    assert!(report.contains("Current checkouts:"));
    assert!(report.contains("Bundles:"));
    assert!(report.contains("feature-one"));
    assert!(report.contains("feature-two"));
    assert!(report.contains("Pulled:"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_bundles_without_remote_reports_each_bundle_skipped() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "feature one"]);
    knit(&workspace, ["bundle", "feature two"]);

    let report = knit(&workspace, ["pull", "--bundles"]);
    assert!(report.contains("Bundles:"));
    assert!(report.contains("feature-one"));
    assert!(report.contains("feature-two"));
    assert!(report.contains("no sync remote available"));
    // --bundles alone does not touch project main repos.
    assert!(!report.contains("Current checkouts:"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn fetch_updates_remote_refs_without_moving_checkout_or_bundle_base() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let initial_head = git(&backend, ["rev-parse", "HEAD"]);
    let initial_bundle = read_bundle(&workspace);
    let initial_base_sha = initial_bundle["repos"][0]["baseSha"]
        .as_str()
        .unwrap()
        .to_string();

    append_line(&collaborator.join("app.txt"), "remote base fetch");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Remote base fetch"]);
    git(&collaborator, ["push", "origin", "main"]);
    let remote_sha = git(&collaborator, ["rev-parse", "HEAD"]);

    let fetch = knit(&workspace, ["fetch", "backend"]);
    assert!(fetch.contains("backend"));
    assert!(fetch.contains("origin/main"));
    assert!(fetch.contains(&remote_sha[..7]));
    assert_eq!(git(&backend, ["rev-parse", "origin/main"]), remote_sha);
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), initial_head);

    let bundle = read_bundle(&workspace);
    assert_eq!(
        bundle["repos"][0]["baseSha"].as_str(),
        Some(initial_base_sha.as_str())
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn push_sends_feature_branch_and_can_set_upstream() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");

    append_line(&feature.join("app.txt"), "feature push");
    knit(&workspace, ["commit", "--all", "-m", "Feature push"]);
    let first_sha = git(&feature, ["rev-parse", "HEAD"]);

    let push = knit(&workspace, ["push", "backend"]);
    assert!(push.contains("backend"));
    assert!(push.contains("origin/knit/venue-capacity"));
    assert!(push.contains(&first_sha[..7]));
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/knit/venue-capacity"]),
        first_sha
    );

    append_line(&feature.join("app.txt"), "feature push with upstream");
    knit(
        &workspace,
        ["commit", "--all", "-m", "Feature push with upstream"],
    );
    let second_sha = git(&feature, ["rev-parse", "HEAD"]);

    let push_upstream = knit(&workspace, ["push", "--set-upstream", "backend"]);
    assert!(push_upstream.contains("backend"));
    assert!(push_upstream.contains(&second_sha[..7]));
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/knit/venue-capacity"]),
        second_sha
    );
    assert_eq!(
        git(
            &feature,
            ["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        )
        .trim(),
        "origin/knit/venue-capacity"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn push_force_with_lease_updates_rewritten_feature_branch() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");

    append_line(&feature.join("app.txt"), "feature push");
    knit(&workspace, ["commit", "--all", "-m", "Feature push"]);
    knit(&workspace, ["push", "--set-upstream", "backend"]);

    // Rewrite the pushed history: a plain push must be rejected, the leased
    // force push must move the remote branch to the new head.
    git(
        &feature,
        ["commit", "--amend", "-m", "Feature push, reworded"],
    );
    let rewritten_sha = git(&feature, ["rev-parse", "HEAD"]);

    let plain = knit_fails(&workspace, ["push", "backend"]);
    assert!(plain.contains("push failed"), "{plain}");

    let forced = knit(&workspace, ["push", "--force-with-lease", "backend"]);
    assert!(forced.contains(&rewritten_sha[..7]), "{forced}");
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/knit/venue-capacity"]),
        rewritten_sha
    );

    // The two force flags are mutually exclusive.
    let conflict = knit_fails(
        &workspace,
        ["push", "--force-with-lease", "--force", "backend"],
    );
    assert!(conflict.contains("--force"), "{conflict}");

    // Rewrite again and verify the unconditional flag also works.
    git(
        &feature,
        ["commit", "--amend", "-m", "Feature push, reworded again"],
    );
    let rewritten_again = git(&feature, ["rev-parse", "HEAD"]);
    let forced_unconditional = knit(&workspace, ["push", "--force", "backend"]);
    assert!(
        forced_unconditional.contains(&rewritten_again[..7]),
        "{forced_unconditional}"
    );
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/knit/venue-capacity"]),
        rewritten_again
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn push_force_with_lease_checks_push_url_without_a_receipt() {
    for concurrent_update in [false, true] {
        let root = unique_temp_dir();
        let (upstream, local, _collaborator) = init_remote_repo(&root, "upstream");
        let fork = root.join("fork.git");
        git(
            &root,
            [
                "clone",
                "--bare",
                upstream.to_str().unwrap(),
                fork.to_str().unwrap(),
            ],
        );
        git(
            &local,
            ["config", "remote.origin.pushurl", fork.to_str().unwrap()],
        );
        let workspace = root.join("workspace");
        let home = root.join("home");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&home).unwrap();
        let env = [("HOME", home.to_str().unwrap())];

        knit_with_env(&workspace, ["bundle", "push URL lease"], &env);
        knit_with_env(&workspace, ["bundle", "add", local.to_str().unwrap()], &env);
        let feature = workspace.join(".knit/worktrees/push-url-lease/upstream");
        let branch = "knit/push-url-lease";
        let reference = "refs/heads/knit/push-url-lease";
        let upstream_sha = git(&upstream, ["rev-parse", "main"]);

        append_line(&feature.join("app.txt"), "feature push");
        knit_with_env(&workspace, ["commit", "--all", "-m", "Feature push"], &env);
        let original_sha = git(&feature, ["rev-parse", "HEAD"]);
        // Publish through Git so Knit has no push receipt for the fork.
        git(&feature, ["push", "origin", branch]);
        assert_eq!(git(&fork, ["rev-parse", reference]), original_sha);

        // The fetch-side tracking ref deliberately disagrees with the push URL.
        git(&upstream, ["branch", branch, "main"]);
        git(&feature, ["fetch", "origin"]);
        let tracking_sha = git(&feature, ["rev-parse", "origin/knit/push-url-lease"]);
        assert_eq!(tracking_sha, upstream_sha);
        assert_ne!(tracking_sha, original_sha);
        git(
            &feature,
            ["commit", "--amend", "-m", "Feature push, reworded"],
        );
        let rewritten_sha = git(&feature, ["rev-parse", "HEAD"]);
        assert_ne!(rewritten_sha, original_sha);

        if concurrent_update {
            let collaborator = root.join("fork-collaborator");
            git(
                &root,
                [
                    "clone",
                    "--config",
                    "core.autocrlf=false",
                    "--branch",
                    branch,
                    fork.to_str().unwrap(),
                    collaborator.to_str().unwrap(),
                ],
            );
            configure_git_user(&collaborator);
            append_line(&collaborator.join("app.txt"), "concurrent fork update");
            git(&collaborator, ["add", "app.txt"]);
            git(&collaborator, ["commit", "-m", "Concurrent fork update"]);
            git(&collaborator, ["push", "origin", branch]);
            let concurrent_sha = git(&collaborator, ["rev-parse", "HEAD"]);
            assert_ne!(concurrent_sha, original_sha);
            assert_eq!(git(&fork, ["rev-parse", reference]), concurrent_sha);

            let refused =
                knit_fails_with_env(&workspace, ["push", "--force-with-lease", "upstream"], &env);
            assert!(
                refused.contains("this bundle never recorded and this checkout never had"),
                "{refused}"
            );
            assert!(refused.contains(concurrent_sha.trim()), "{refused}");
            assert_eq!(git(&fork, ["rev-parse", reference]), concurrent_sha);
        } else {
            let pushed =
                knit_with_env(&workspace, ["push", "--force-with-lease", "upstream"], &env);
            assert!(pushed.contains(&rewritten_sha[..7]), "{pushed}");
            assert_eq!(git(&fork, ["rev-parse", reference]), rewritten_sha);
        }
        assert_eq!(git(&upstream, ["rev-parse", reference]), upstream_sha);

        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn push_fails_when_the_configured_sync_remote_is_missing_after_the_branch_push() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "stale remote"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/stale-remote/backend");

    append_line(
        &feature.join("app.txt"),
        "feature push with stale sync remote",
    );
    knit(&workspace, ["commit", "--all", "-m", "Feature push"]);
    let sha = git(&feature, ["rev-parse", "HEAD"]);

    let config_path = workspace.join(".knit/config.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["syncRemote"] = serde_json::json!("remote");
    config["syncRemotes"] = serde_json::json!(["remote"]);
    fs::write(
        &config_path,
        format!("{}\n", serde_json::to_string_pretty(&config).unwrap()),
    )
    .unwrap();

    let push = knit_fails(&workspace, ["push", "backend"]);
    assert!(push.contains("backend"), "{push}");
    assert!(
        push.contains("branches pushed; bundle not synced to remote:"),
        "{push}"
    );
    assert!(push.contains("knit sync push --bundles"), "{push}");
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/knit/stale-remote"]),
        sha
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn push_syncs_the_hosted_copy_even_when_push_sync_is_off() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    knit(&workspace, ["bundle", "hosted copy", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/hosted-copy/backend");
    append_line(&feature.join("app.txt"), "work after the hosted push");
    knit(
        &workspace,
        ["commit", "--all", "-m", "Work after the hosted push"],
    );

    // The workspace opted out of sync-on-push. `knit push` must not leave the
    // hosted copy — the page every review links to — silently stale because
    // of it: the same command moves the branches and the artifact.
    let config_path = workspace.join(".knit/config.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["pushSync"] = serde_json::json!(false);
    fs::write(
        &config_path,
        format!("{}\n", serde_json::to_string_pretty(&config).unwrap()),
    )
    .unwrap();

    let push = knit_with_env(&workspace, ["push", "backend"], &env);
    assert!(push.contains("pushed"), "{push}");
    assert!(push.contains("syncing hosted-copy to hosted"), "{push}");
    assert!(push.contains("push-sync is off"), "{push}");

    // The hosted copy followed the branches.
    let states = fs::read_to_string(fake_dir.join("artifact-hosted-copy.states")).unwrap();
    assert_eq!(states.lines().last(), Some("open"), "{states}");

    // `--no-remote` is the explicit opt-out: branches only, nothing hosted.
    append_line(&feature.join("app.txt"), "second round");
    knit(&workspace, ["commit", "--all", "-m", "Second round"]);
    let quiet = knit_with_env(&workspace, ["push", "backend", "--no-remote"], &env);
    assert!(quiet.contains("pushed"), "{quiet}");
    assert!(!quiet.contains("syncing"), "{quiet}");
    assert!(!quiet.contains("push-sync is off"), "{quiet}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn push_without_a_sync_remote_is_a_git_push_only() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "local only", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/local-only/backend");
    append_line(&feature.join("app.txt"), "purely local work");
    knit(&workspace, ["commit", "--all", "-m", "Purely local work"]);

    let config_path = workspace.join(".knit/config.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["pushSync"] = serde_json::json!(false);
    fs::write(
        &config_path,
        format!("{}\n", serde_json::to_string_pretty(&config).unwrap()),
    )
    .unwrap();

    // No sync remote is configured, so there is nothing to sync and no note
    // about one.
    let push = knit(&workspace, ["push", "backend"]);
    assert!(push.contains("pushed"), "{push}");
    assert!(!push.contains("syncing"), "{push}");
    assert!(!push.contains("push-sync is off"), "{push}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn push_sends_selected_feature_branches_in_parallel() {
    let root = unique_temp_dir();
    let (backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let (frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
        ],
    );
    let backend_feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    let frontend_feature = workspace.join(".knit/worktrees/venue-capacity/frontend");

    append_line(&backend_feature.join("app.txt"), "parallel backend push");
    append_line(&frontend_feature.join("app.txt"), "parallel frontend push");
    knit(&workspace, ["commit", "--all", "-m", "Parallel push"]);
    let backend_sha = git(&backend_feature, ["rev-parse", "HEAD"]);
    let frontend_sha = git(&frontend_feature, ["rev-parse", "HEAD"]);

    let gate = root.join("push-gate");
    install_parallel_push_hook(&backend_feature, &gate, "backend", "frontend");
    install_parallel_push_hook(&frontend_feature, &gate, "frontend", "backend");

    let push = knit(&workspace, ["push", "backend", "frontend"]);
    assert!(push.contains("backend"));
    assert!(push.contains("frontend"));
    // Multi-repo pushes stream: a header up front and a done/total tail on
    // each repo's line as it finishes, so a slow origin never looks like a hang.
    assert!(push.contains("pushing 2 repo(s)"), "{push}");
    assert!(push.contains("(1/2)"), "{push}");
    assert!(push.contains("(2/2)"), "{push}");
    assert_eq!(
        git(
            &backend_remote,
            ["rev-parse", "refs/heads/knit/venue-capacity"],
        ),
        backend_sha
    );
    assert_eq!(
        git(
            &frontend_remote,
            ["rev-parse", "refs/heads/knit/venue-capacity"],
        ),
        frontend_sha
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn commit_stages_and_commits_repos_in_parallel() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
        ],
    );
    let backend_feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    let frontend_feature = workspace.join(".knit/worktrees/venue-capacity/frontend");

    append_line(&backend_feature.join("app.txt"), "parallel backend commit");
    append_line(
        &frontend_feature.join("app.txt"),
        "parallel frontend commit",
    );

    let gate = root.join("commit-gate");
    install_parallel_gate_hook(&backend_feature, "pre-commit", &gate, "backend", "frontend");
    install_parallel_gate_hook(
        &frontend_feature,
        "pre-commit",
        &gate,
        "frontend",
        "backend",
    );

    let commit = knit(&workspace, ["commit", "--all", "-m", "Parallel commit"]);
    assert!(commit.contains("backend"));
    assert!(commit.contains("frontend"));
    assert!(commit.contains("Recorded commit group"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn commit_records_a_resolved_merge_even_when_the_index_matches_head() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "resolved merge"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/resolved-merge/backend");

    append_line(&feature.join("app.txt"), "same resolved content");
    knit(&workspace, ["commit", "--all", "-m", "Feature content"]);

    append_line(&collaborator.join("app.txt"), "same resolved content");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Base content"]);
    git(&collaborator, ["push", "origin", "main"]);
    git(&feature, ["fetch", "origin"]);
    git(&feature, ["merge", "--no-commit", "--no-ff", "origin/main"]);

    assert!(git(&feature, ["status", "--short"]).is_empty());
    assert!(!git(&feature, ["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_empty());

    let committed = knit(&workspace, ["commit", "-m", "Record resolved merge"]);
    assert!(committed.contains("backend: committed"));
    assert_eq!(
        git(&feature, ["rev-list", "--parents", "-n", "1", "HEAD"])
            .split_whitespace()
            .count(),
        3
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_feature_checkout_records_observed_git_movement() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    git(&feature, ["push", "-u", "origin", "knit/venue-capacity"]);

    git(
        &collaborator,
        ["fetch", "origin", "knit/venue-capacity:knit/venue-capacity"],
    );
    git(&collaborator, ["checkout", "knit/venue-capacity"]);
    append_line(&collaborator.join("app.txt"), "remote feature update");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Remote feature update"]);
    git(&collaborator, ["push", "origin", "knit/venue-capacity"]);
    let remote_feature_sha = git(&collaborator, ["rev-parse", "HEAD"]);

    let pull = knit(&workspace, ["pull", "--feature", "backend"]);
    assert!(pull.contains("backend"));
    assert!(pull.contains(&remote_feature_sha[..7]));
    assert!(pull.contains("observed 1 unrecorded commit(s)"));
    assert_eq!(git(&feature, ["rev-parse", "HEAD"]), remote_feature_sha);

    let bundle = read_bundle(&workspace);
    assert_eq!(
        bundle["repos"][0]["headSha"].as_str(),
        Some(remote_feature_sha.trim())
    );
    let latest = bundle["nodes"].as_array().unwrap().last().unwrap();
    assert_eq!(latest["type"].as_str(), Some("git.observed"));
    assert_eq!(latest["repoChanges"][0]["repoId"].as_str(), Some("backend"));
    assert_eq!(
        latest["repoChanges"][0]["movement"].as_str(),
        Some("advanced")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn in_place_repos_operate_in_original_checkout_and_guard_branch() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(
        &workspace,
        ["bundle", "add", "--in-place", backend.to_str().unwrap()],
    );

    assert!(!workspace
        .join(".knit/worktrees/venue-capacity/backend")
        .exists());
    assert_eq!(
        git(&backend, ["branch", "--show-current"]).trim(),
        "knit/venue-capacity"
    );

    let bundle = read_bundle(&workspace);
    let repo = &bundle["repos"][0];
    assert_eq!(repo["checkoutMode"].as_str(), Some("inPlace"));
    assert_eq!(repo["worktreePath"].as_str(), repo["path"].as_str());

    append_line(&backend.join("app.txt"), "in-place feature");
    let status = knit(&workspace, ["status"]);
    assert!(status.contains("in-place"));
    assert!(status.contains("modified"));
    let diff = knit(&workspace, ["diff", "--stat", "backend"]);
    assert!(diff.contains("backend"));
    assert!(diff.contains("app.txt"));

    knit(&workspace, ["commit", "--all", "-m", "In-place feature"]);
    assert!(git(&backend, ["log", "-1", "--pretty=%B"]).contains("In-place feature"));

    git(&backend, ["checkout", "main"]);
    let wrong_branch_status = knit(&workspace, ["status"]);
    assert!(wrong_branch_status.contains("wrong branch"));
    let stage_failure = knit_fails(&workspace, ["add"]);
    assert!(stage_failure.contains("expected `knit/venue-capacity`"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn worktree_materialization_tracks_collaborator_pushed_feature_branch() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    // A collaborator already pushed this bundle's feature branch to origin.
    git(&collaborator, ["checkout", "-b", "knit/venue-capacity"]);
    append_line(&collaborator.join("app.txt"), "collaborator feature work");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Collaborator feature work"]);
    git(&collaborator, ["push", "origin", "knit/venue-capacity"]);
    let collaborator_sha = git(&collaborator, ["rev-parse", "HEAD"]);

    // The local clone has not fetched since that push, so materialization must
    // discover the branch itself instead of forking a new one from base.
    knit(&workspace, ["bundle", "venue capacity"]);
    let add = knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    assert!(add.contains("origin/knit/venue-capacity"));

    let worktree = workspace.join(".knit/worktrees/venue-capacity/backend");
    assert_eq!(git(&worktree, ["rev-parse", "HEAD"]), collaborator_sha);
    assert_eq!(
        git(&worktree, ["rev-parse", "--abbrev-ref", "@{u}"]).trim(),
        "origin/knit/venue-capacity"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn in_place_materialization_tracks_collaborator_pushed_feature_branch() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    git(&collaborator, ["checkout", "-b", "knit/venue-capacity"]);
    append_line(&collaborator.join("app.txt"), "collaborator feature work");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Collaborator feature work"]);
    git(&collaborator, ["push", "origin", "knit/venue-capacity"]);
    let collaborator_sha = git(&collaborator, ["rev-parse", "HEAD"]);

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(
        &workspace,
        ["bundle", "add", "--in-place", backend.to_str().unwrap()],
    );

    assert_eq!(
        git(&backend, ["branch", "--show-current"]).trim(),
        "knit/venue-capacity"
    );
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), collaborator_sha);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_merge_unions_diverged_bundle_ledgers() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(
        &workspace,
        ["bundle", "venue capacity", "--repo", "backend"],
    );

    // This user records local work in the bundle ledger.
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&feature.join("app.txt"), "local ledger work");
    knit(&workspace, ["commit", "--all", "-m", "Local ledger work"]);

    // A collaborator pushed their own commit to the shared feature branch.
    git(&collaborator, ["checkout", "-b", "knit/venue-capacity"]);
    append_line(&collaborator.join("app.txt"), "remote ledger work");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Remote ledger work"]);
    git(&collaborator, ["push", "origin", "knit/venue-capacity"]);
    let collaborator_sha = git(&collaborator, ["rev-parse", "HEAD"]);
    let collaborator_sha = collaborator_sha.trim();

    // Build the remote artifact the collaborator would have pushed: the same
    // ledger prefix, but with this user's commit node replaced by one only the
    // remote records — diverged ledgers.
    let mut remote_payload = read_bundle(&workspace);
    let local_commit_node_id = remote_payload["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["type"] == "commit.group")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut remote_nodes: Vec<serde_json::Value> = remote_payload["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["id"].as_str() != Some(local_commit_node_id.as_str()))
        .cloned()
        .collect();
    remote_nodes.push(serde_json::json!({
        "id": "kg_20990101_remote",
        "type": "commit.group",
        "createdAt": "2099-01-01T00:00:00.000Z",
        "commitGroupId": "kg_20990101_remote",
        "message": "Remote ledger work",
        "commits": [{"repoId": "backend", "sha": collaborator_sha}],
    }));
    remote_payload["nodes"] = serde_json::Value::Array(remote_nodes);
    remote_payload["commitGroups"] = serde_json::json!([{
        "id": "kg_20990101_remote",
        "message": "Remote ledger work",
        "createdAt": "2099-01-01T00:00:00.000Z",
        "commits": [{"repoId": "backend", "sha": collaborator_sha}],
    }]);
    remote_payload["headNodeId"] = serde_json::json!("kg_20990101_remote");
    remote_payload["repos"][0]["headSha"] = serde_json::json!(collaborator_sha);

    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-1",
                "slug": "venue-capacity",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "remotehash123", "payload": remote_payload},
            }],
            "historyEvents": [],
        }
    });
    let base_url = spawn_fake_remote_with_body(export.to_string());
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    // Without --merge, diverged ledgers are kept local and reported.
    let plain = knit_with_env(&workspace, ["pull"], &env);
    assert!(plain.contains("diverged"));
    assert!(plain.contains("--merge"));
    assert!(plain.contains("local rewrite"), "{plain}");
    assert!(
        plain.contains("knit sync push --force-with-lease"),
        "{plain}"
    );

    // A locally observed rewrite gets an explicit rewrite diagnostic in both
    // active-bundle pull and the project-wide artifact pull.
    let path = workspace.join(".knit/bundles/venue-capacity.bundle.json");
    let mut local = read_bundle(&workspace);
    local["nodes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "local-rewrite", "type": "git.observed", "createdAt": "2098-01-02T00:00:00Z",
            "repoChanges": [{"repoId": "backend", "movement": "rewound",
                "beforeSha": "old", "afterSha": "new", "commits": []}]
        }));
    fs::write(&path, serde_json::to_vec_pretty(&local).unwrap()).unwrap();
    for args in [vec!["pull"], vec!["sync", "pull", "--bundles"]] {
        let report = knit_with_env(&workspace, args, &env);
        assert!(report.contains("after a local rewrite"), "{report}");
        assert!(
            report.contains("knit sync push --force-with-lease"),
            "{report}"
        );
    }

    // With --merge, the union ledger is saved even though the git branches
    // themselves still need a manual merge.
    let merged_run = knit_with_env(&workspace, ["pull", "--merge"], &env);
    assert!(merged_run.contains("merged ledgers"));

    let bundle = read_bundle(&workspace);
    let node_ids: Vec<&str> = bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap())
        .collect();
    assert!(node_ids.contains(&local_commit_node_id.as_str()));
    assert!(node_ids.contains(&"kg_20990101_remote"));
    assert_eq!(bundle["commitGroups"].as_array().unwrap().len(), 2);
    assert_eq!(bundle["headNodeId"].as_str(), Some("kg_20990101_remote"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_discovers_remote_bundles_project_wide() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    // Author a bundle with a commit and capture its artifact — the payload
    // another machine would have pushed to remote — then erase it locally as
    // if it had never existed here.
    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/remote-made/backend");
    append_line(&feature.join("app.txt"), "work from another machine");
    knit(&workspace, ["commit", "--all", "-m", "Remote-machine work"]);
    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    fs::remove_file(&artifact_path).unwrap();
    fs::remove_dir_all(workspace.join(".knit/worktrees/remote-made")).unwrap();

    // Two other open bundles make the source-root fallback ambiguous — the
    // situation where the old active-bundle-only sync pull broke.
    knit(&workspace, ["bundle", "other work", "--repo", "backend"]);
    knit(&workspace, ["bundle", "third work", "--repo", "backend"]);

    let mut archived_payload = payload.clone();
    archived_payload["id"] = serde_json::json!("old-landed");
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [
                {
                    "id": "rb-1",
                    "slug": "remote-made",
                    "lifecycleState": "open",
                    "currentArtifact": {"artifactHash": "hash-remote", "payload": payload},
                },
                {
                    "id": "rb-2",
                    "slug": "dead-bundle",
                    "lifecycleState": "deleted",
                    "currentArtifact": null,
                },
                {
                    "id": "rb-3",
                    "slug": "old-landed",
                    "lifecycleState": "archived",
                    "currentArtifact": {"artifactHash": "hash-old", "payload": archived_payload},
                },
            ],
            "historyEvents": [],
        }
    });
    let base_url = spawn_fake_remote_with_body(export.to_string());
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(
        &workspace,
        ["sync", "pull", "--bundles", "--remote", "hosted"],
        &env,
    );
    assert!(output.contains("fetched"), "{output}");

    // The open remote-only bundle is localized as an artifact; deleted and
    // archived remote records are not — discovery never resurrects the
    // project's dead-work history.
    assert!(artifact_path.exists());
    let list = knit(&workspace, ["bundle", "list"]);
    assert!(list.contains("remote-made"), "{list}");
    assert!(!list.contains("dead-bundle"), "{list}");
    assert!(!list.contains("old-landed"), "{list}");
    assert!(!workspace
        .join(".knit/bundles/old-landed.bundle.json")
        .exists());

    // `knit fetch --mode knit` shares the project-wide path and must also work
    // from the source root while several open bundles exist.
    let fetch_output = knit_with_env(&workspace, ["fetch", "--mode", "knit"], &env);
    assert!(
        fetch_output.contains("up-to-date") || fetch_output.contains("fetched"),
        "{fetch_output}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_does_not_resurrect_locally_deleted_bundles() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    // Author a bundle and capture the artifact the remote still holds — the
    // copy pushed at publish time, before the bundle was landed and pruned
    // here. Nothing pushes terminal state back, so the remote says "open".
    knit(&workspace, ["bundle", "pruned work", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/pruned-work/backend");
    append_line(&feature.join("app.txt"), "work later landed and pruned");
    knit(&workspace, ["commit", "--all", "-m", "Landed work"]);
    let artifact_path = workspace.join(".knit/bundles/pruned-work.bundle.json");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    knit(&workspace, ["bundle", "delete", "pruned-work", "--force"]);
    assert!(!artifact_path.exists());
    assert!(workspace
        .join(".knit/deleted/bundles/pruned-work.bundle.json")
        .exists());

    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-1",
                "slug": "pruned-work",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "hash-stale-open", "payload": payload},
            }],
            "historyEvents": [],
        }
    });
    let base_url = spawn_fake_remote_with_body(export.to_string());
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(
        &workspace,
        ["sync", "pull", "--bundles", "--remote", "hosted"],
        &env,
    );
    assert!(output.contains("up-to-date"), "{output}");

    // The local delete quarantine is the authority: the stale-open remote
    // record must not come back as an open, worktree-less bundle.
    assert!(!artifact_path.exists());
    let list = knit(&workspace, ["bundle", "list"]);
    assert!(!list.contains("pruned-work"), "{list}");

    fs::remove_dir_all(root).unwrap();
}

/// A collaborator workspace with no local bundle at all (fresh `knit init` +
/// `knit project add`, or every bundle erased) must still be able to run a
/// bare `knit fetch`: the git side falls back to the project's repos and the
/// remote side lists each remote bundle with its repo -> branch mapping.
#[test]
fn fetch_without_resolvable_bundle_falls_back_to_project_and_lists_remote_bundles() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    // Author the bundle another machine would have pushed, then erase every
    // local trace of it: no bundle resolves in this workspace anymore.
    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/remote-made/backend");
    append_line(&feature.join("app.txt"), "work from another machine");
    knit(&workspace, ["commit", "--all", "-m", "Remote-machine work"]);
    knit(&workspace, ["push", "--set-upstream"]);
    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    fs::remove_file(&artifact_path).unwrap();
    fs::remove_dir_all(workspace.join(".knit/worktrees/remote-made")).unwrap();
    git(&backend, ["worktree", "prune"]);
    git(&backend, ["branch", "-D", "knit/remote-made"]);

    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-1",
                "slug": "remote-made",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "hash-1", "payload": payload},
            }],
            "historyEvents": [],
        }
    });
    let base_url = spawn_fake_remote_with_body(export.to_string());
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["fetch"], &env);
    assert!(output.contains("origin/main"), "{output}");
    assert!(output.contains("backend -> knit/remote-made"), "{output}");
    assert!(output.contains("fetched"), "{output}");
    assert!(artifact_path.exists());

    fs::remove_dir_all(root).unwrap();
}

/// `knit fetch` + `knit switch` + `knit pull` is the cross-machine flow: after
/// fetch localizes a remote bundle's artifact, pointing the workspace at it
/// and pulling must materialize its worktrees from origin — an artifact that
/// is "up to date" is not the same as a usable checkout.
#[test]
fn pull_materializes_the_pointed_at_bundle_after_fetch() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/remote-made/backend");
    append_line(&feature.join("app.txt"), "work from another machine");
    knit(&workspace, ["commit", "--all", "-m", "Remote-machine work"]);
    knit(&workspace, ["push", "--set-upstream"]);
    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    fs::remove_file(&artifact_path).unwrap();
    fs::remove_dir_all(workspace.join(".knit/worktrees/remote-made")).unwrap();
    git(&backend, ["worktree", "prune"]);
    git(&backend, ["branch", "-D", "knit/remote-made"]);

    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-1",
                "slug": "remote-made",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "hash-1", "payload": payload},
            }],
            "historyEvents": [],
        }
    });
    let base_url = spawn_fake_remote_with_body(export.to_string());
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let fetch_output = knit_with_env(&workspace, ["fetch", "--mode", "knit"], &env);
    assert!(fetch_output.contains("new"), "{fetch_output}");
    knit(&workspace, ["switch", "remote-made", "--workspace"]);

    let pull = knit_with_env(&workspace, ["pull"], &env);
    assert!(pull.contains("materialized 1 checkout(s)"), "{pull}");
    let text = fs::read_to_string(feature.join("app.txt")).unwrap();
    assert!(text.contains("work from another machine"), "{text}");

    // A second pull has nothing left to do.
    let again = knit_with_env(&workspace, ["pull"], &env);
    assert!(again.contains("up to date"), "{again}");

    fs::remove_dir_all(root).unwrap();
}

/// `knit fetch` fast-forwards the bundle artifact without touching checkouts.
/// The following `knit pull` must still fast-forward the feature checkout onto
/// origin instead of treating the already-current artifact as "nothing to do".
#[test]
fn pull_fast_forwards_checkouts_after_fetch_advanced_the_artifact() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/remote-made/backend");
    append_line(&feature.join("app.txt"), "first line");
    knit(&workspace, ["commit", "--all", "-m", "First"]);
    knit(&workspace, ["push", "--set-upstream"]);
    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let artifact_v1 = fs::read_to_string(&artifact_path).unwrap();

    // The second commit plays the collaborator: origin and the remote artifact
    // advance past the state this workspace is then rewound to.
    append_line(&feature.join("app.txt"), "second line");
    knit(&workspace, ["commit", "--all", "-m", "Second"]);
    knit(&workspace, ["push"]);
    let payload_v2: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    fs::write(&artifact_path, artifact_v1).unwrap();
    git(&feature, ["reset", "--hard", "HEAD~1"]);

    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-1",
                "slug": "remote-made",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "hash-2", "payload": payload_v2},
            }],
            "historyEvents": [],
        }
    });
    let base_url = spawn_fake_remote_with_body(export.to_string());
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let fetch_output = knit_with_env(&workspace, ["fetch", "--mode", "knit"], &env);
    assert!(fetch_output.contains("updated"), "{fetch_output}");
    let stale = fs::read_to_string(feature.join("app.txt")).unwrap();
    assert!(!stale.contains("second line"), "{stale}");

    let pull = knit_with_env(&workspace, ["pull"], &env);
    assert!(pull.contains("fast-forwarded 1 checkout(s)"), "{pull}");
    let text = fs::read_to_string(feature.join("app.txt")).unwrap();
    assert!(text.contains("second line"), "{text}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_and_restore_sync_lifecycle_state_to_remote() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    knit(&workspace, ["bundle", "quick fix", "--repo", "backend"]);
    knit_with_env(&workspace, ["bundle", "archive", "quick-fix"], &env);

    let record = fake_dir.join("artifact-quick-fix.states");
    let states = fs::read_to_string(&record).expect("archive should push the artifact");
    assert_eq!(states.lines().last(), Some("archived"), "{states}");

    knit_with_env(&workspace, ["bundle", "restore", "quick-fix"], &env);
    let states = fs::read_to_string(&record).unwrap();
    assert_eq!(states.lines().last(), Some("open"), "{states}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_bundles_as_collaborator_skips_project_shape() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "collaborator-token")];

    // The remote refuses the project-shape upsert: this caller reaches the
    // project as a collaborator, not its owner.
    fs::write(fake_dir.join("project-shape-forbidden"), "").unwrap();

    knit(&workspace, ["bundle", "alpha work", "--repo", "backend"]);
    let output = knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    assert!(output.contains("bundle artifact(s)"), "{output}");

    let alpha = fs::read_to_string(fake_dir.join("artifact-alpha-work.states"))
        .expect("the bundle artifact must still be pushed");
    assert_eq!(alpha.lines().last(), Some("open"), "{alpha}");

    // The refusal must not degrade into creating a personal duplicate of the
    // project, and must not push repository records either.
    assert!(
        !fake_dir.join("project-created.txt").exists(),
        "collaborator push must not POST-create a duplicate project"
    );
    assert!(
        !fake_dir.join("repositories-pushed.txt").exists(),
        "collaborator push must not reshape repository records"
    );

    fs::remove_dir_all(root).unwrap();
}

/// A collaborator's `knit sync push --history` must reach the writable plane
/// (history events) without reshaping the shared project: the PATCH refusal
/// falls back to a read-only fetch, and repository records — part of the
/// project shape — stay untouched.
#[test]
fn sync_push_history_as_collaborator_pushes_events_without_reshaping_the_project() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "collaborator-token")];

    // The remote refuses the project-shape upsert: this caller reaches the
    // project as a collaborator, not its owner.
    fs::write(fake_dir.join("project-shape-forbidden"), "").unwrap();

    // Creating a bundle records local history events for the push to carry.
    knit(&workspace, ["bundle", "alpha work", "--repo", "backend"]);

    let output = knit_with_env(&workspace, ["sync", "push", "--history"], &env);
    assert!(output.contains("pushed history"), "{output}");

    // History events landed on the writable plane...
    let pushes = fs::read_to_string(fake_dir.join("history-pushes.jsonl"))
        .expect("the collaborator's history events must be pushed");
    assert!(
        pushes.contains("alpha-work"),
        "pushed events must mention the bundle: {pushes}"
    );
    // ...while the refused shape upsert never degraded into reshaping the
    // shared membership or creating a personal duplicate.
    assert!(
        !fake_dir.join("repositories-pushed.txt").exists(),
        "collaborator history push must not push repository records"
    );
    assert!(
        !fake_dir.join("project-created.txt").exists(),
        "collaborator history push must not POST-create a duplicate project"
    );

    fs::remove_dir_all(root).unwrap();
}

/// `knit project push` deliberately changes the shared project shape, so a
/// collaborator's refusal must fail loudly with the permission problem —
/// never report success with the shape silently skipped — and must not leave
/// any remote mutation behind (no duplicate project, no repository records,
/// no prune).
#[test]
fn project_push_as_collaborator_fails_with_a_permission_error_and_no_mutations() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "collaborator-token")];
    fs::write(fake_dir.join("project-shape-forbidden"), "").unwrap();

    let output = knit_fails_with_env(&workspace, ["project", "push"], &env);
    assert!(
        output.contains("HTTP 403"),
        "the refusal must be named for what it is: {output}"
    );
    assert!(
        output.contains("knit project push") && output.contains("knit sync push"),
        "the error must point at the owner remedy and the unaffected member path: {output}"
    );
    assert!(
        !fake_dir.join("project-created.txt").exists(),
        "a 403 must never fall through to POST-creating a duplicate project"
    );
    assert!(
        !fake_dir.join("repositories-pushed.txt").exists(),
        "a refused project push must not push repository records"
    );
    assert!(
        !fake_dir.join("deleted-repositories.txt").exists(),
        "a refused project push must not prune remote repositories"
    );

    fs::remove_dir_all(root).unwrap();
}

/// The 403 refusal must not poison the genuine new-project path: a project
/// that truly does not exist (PATCH 404) is still POST-created by its
/// rightful first pusher, repository records included.
#[test]
fn project_push_creates_a_genuinely_missing_project() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "owner-token")];
    fs::write(fake_dir.join("project-shape-missing"), "").unwrap();

    let output = knit_with_env(&workspace, ["project", "push"], &env);
    assert!(output.contains("pushed"), "{output}");
    assert!(
        fake_dir.join("project-created.txt").exists(),
        "a 404 must still take the genuine create-the-missing-project path"
    );
    assert!(
        fake_dir.join("repositories-pushed.txt").exists(),
        "the first pusher of a new project also publishes its repository records"
    );

    fs::remove_dir_all(root).unwrap();
}

/// The member end-to-end flow for a renamed-but-retained project: clone
/// `example-org/example-project` (hosted display name Renamed Project, technical slug and exported
/// knitProject.id example-project), then push bundles and history as a writable org
/// member who may not reshape the project. Everything must sync onto the
/// existing hosted project — no personal duplicate, no membership rewrite.
#[test]
fn cloned_member_workspace_pushes_bundles_and_history_without_duplicates() {
    let root = unique_temp_dir();
    let (remote, _backend, _collaborator) = init_remote_repo(&root, "backend");
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);

    let export = serde_json::json!({
        "data": {
            "project": {
                "slug": "example-project",
                "name": "Renamed Project",
                "organization": {"slug": "example-org"},
            },
            "knitProject": {
                "schemaVersion": "0.1",
                "kind": "KnitProject",
                "id": "example-project",
                "createdAt": "2026-01-01T00:00:00.000Z",
                "updatedAt": "2026-01-01T00:00:00.000Z",
                "repos": [
                    {"id": "backend", "path": "", "remote": remote.to_str().unwrap(), "baseBranch": "main"},
                ],
            },
            "repositories": [
                {"localId": "backend", "name": "backend", "remoteUrl": remote.to_str().unwrap(), "metadata": {}},
            ],
            "bundles": [],
            "historyEvents": [],
        }
    });
    fs::write(fake_dir.join("export.json"), export.to_string()).unwrap();
    // The hosted project exists; this clone's token belongs to a writable
    // org member who may push bundles and history but not reshape the project.
    fs::write(fake_dir.join("project-shape-forbidden"), "").unwrap();

    let target = root.join("member-workspace");
    let env = [("KNIT_REMOTE_TOKEN", "member-token")];
    let output = knit_with_env(
        &root,
        [
            "clone",
            "example-org/example-project",
            target.to_str().unwrap(),
            "--remote",
            "hosted",
            "--url",
            &base_url,
        ],
        &env,
    );
    assert!(output.contains("cloned"), "{output}");
    // The local project id is the exported knitProject.id — the technical
    // slug existing clones already use, not the hosted display name.
    assert!(
        target
            .join(".knit/projects/example-project.project.json")
            .exists(),
        "clone must keep the example-project project id"
    );
    configure_git_user(&target.join("backend"));

    knit(&target, ["bundle", "member work", "--repo", "backend"]);
    append_line(
        &target.join(".knit/worktrees/member-work/backend/app.txt"),
        "member change",
    );
    knit(&target, ["commit", "--all", "-m", "Member change"]);

    let output = knit_with_env(&target, ["sync", "push", "--bundles"], &env);
    assert!(output.contains("bundle artifact(s)"), "{output}");
    let states = fs::read_to_string(fake_dir.join("artifact-member-work.states"))
        .expect("the member's bundle artifact must be pushed");
    assert_eq!(states.lines().last(), Some("open"), "{states}");

    let output = knit_with_env(&target, ["sync", "push", "--history"], &env);
    assert!(output.contains("pushed history"), "{output}");
    assert!(
        fake_dir.join("history-pushes.jsonl").exists(),
        "the member's history events must be pushed"
    );

    assert!(
        !fake_dir.join("project-created.txt").exists(),
        "the member's pushes must never POST-create a personal duplicate of the hosted project"
    );
    assert!(
        !fake_dir.join("repositories-pushed.txt").exists(),
        "the member's pushes must not rewrite the hosted membership"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_bundles_sweeps_open_and_archived_artifacts() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    knit(&workspace, ["bundle", "alpha work", "--repo", "backend"]);
    knit(&workspace, ["bundle", "beta work", "--repo", "backend"]);
    // No token in the environment here, so the archive's own remote sync
    // warn-skips and the later sweep is what carries the state.
    knit(&workspace, ["bundle", "archive", "beta-work"]);

    let output = knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    assert!(output.contains("bundle artifact(s)"), "{output}");

    let alpha = fs::read_to_string(fake_dir.join("artifact-alpha-work.states")).unwrap();
    assert_eq!(alpha.lines().last(), Some("open"), "{alpha}");
    let beta = fs::read_to_string(fake_dir.join("artifact-beta-work.states")).unwrap();
    assert_eq!(beta.lines().last(), Some("archived"), "{beta}");

    // A successful upsert records the server-owned bundle id locally and in
    // the uploaded artifact, so UI clients never substitute the local slug.
    let alpha_bundle: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/alpha-work.bundle.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(alpha_bundle["syncTargets"][0]["remote"], "hosted");
    assert_eq!(alpha_bundle["syncTargets"][0]["bundleId"], "rb-alpha-work");
    assert_eq!(alpha_bundle["syncTargets"][0]["apiUrl"], base_url);
    let pushed_body: serde_json::Value = serde_json::from_str(
        fs::read_to_string(fake_dir.join("artifact-alpha-work.bodies"))
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    // Sync targets are this workspace's own record; the artifact leaves without them.
    assert!(
        pushed_body["payload"].get("syncTargets").is_none(),
        "{pushed_body}"
    );

    // The open bundle's feature branch went to git origin with the artifact;
    // the archived bundle stayed artifact-only.
    assert!(
        git_success(
            &remote,
            ["rev-parse", "--verify", "refs/heads/knit/alpha-work"]
        ),
        "open bundle branch should be on origin after the sweep"
    );
    assert!(
        !git_success(
            &remote,
            ["rev-parse", "--verify", "refs/heads/knit/beta-work"]
        ),
        "archived bundle sweep must not push branches"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_counts_the_resolved_bundle_in_its_artifact_total() {
    // One bundle resolves, so the rich per-bundle push covers it and the
    // project-wide sweep has nothing left. The total must not contradict the
    // "pushed <bundle>" line above it.
    let (root, workspace, _fake_dir) = force_push_scaffold(&["only bundle"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    assert!(output.contains("pushed"), "{output}");
    assert!(output.contains("only-bundle"), "{output}");
    assert!(output.contains("pushed 1 bundle artifact(s)"), "{output}");
    assert!(!output.contains("pushed 0 bundle artifact(s)"), "{output}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_pushes_open_bundle_branches_before_artifact() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    knit(&workspace, ["bundle", "alpha work", "--repo", "backend"]);
    let checkout = workspace.join(".knit/worktrees/alpha-work/backend");
    append_line(&checkout.join("app.txt"), "alpha change");
    knit(&workspace, ["commit", "--all", "-m", "Alpha change"]);
    let feature_head = git(&checkout, ["rev-parse", "HEAD"]);
    assert!(
        !git_success(
            &remote,
            ["rev-parse", "--verify", "refs/heads/knit/alpha-work"]
        ),
        "the feature branch must not be on origin before the sync push"
    );

    let output = knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    assert!(output.contains("origin/knit/alpha-work"), "{output}");

    // Branch first: origin now holds the recorded head.
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/knit/alpha-work"]),
        feature_head
    );
    // ...and the artifact still made it to the sync remote.
    let states = fs::read_to_string(fake_dir.join("artifact-alpha-work.states")).unwrap();
    assert_eq!(states.lines().last(), Some("open"), "{states}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_skips_open_bundle_artifact_when_branch_push_fails() {
    let root = unique_temp_dir();
    let (backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(
        &workspace,
        ["project", "add", "frontend", frontend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    // The bad bundle is created first so the workspace fallback resolves the
    // healthy bundle as active and the broken one is reached by the sweep.
    knit(&workspace, ["bundle", "bad work", "--repo", "frontend"]);
    knit(&workspace, ["bundle", "good work", "--repo", "backend"]);
    // Break the bad bundle's git origin after creation, so its branch can
    // neither be verified nor pushed. The generated worktree shares the
    // source checkout's remote config.
    git(
        &frontend,
        [
            "remote",
            "set-url",
            "origin",
            root.join("missing.git").to_str().unwrap(),
        ],
    );

    let output = knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    assert!(output.contains("sync skipped (bad-work)"), "{output}");

    // The unreachable bundle's artifact never reached the sync remote...
    assert!(
        !fake_dir.join("artifact-bad-work.states").exists(),
        "bad-work artifact must not be uploaded when its branches cannot be pushed"
    );
    // ...while the healthy bundle in the same sweep pushed branch + artifact.
    let states = fs::read_to_string(fake_dir.join("artifact-good-work.states")).unwrap();
    assert_eq!(states.lines().last(), Some("open"), "{states}");
    assert!(
        git_success(
            &backend_remote,
            ["rev-parse", "--verify", "refs/heads/knit/good-work"]
        ),
        "healthy bundle branch should be on origin after the sweep"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_walks_sync_remotes_past_unreachable_one() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "feature one", "--repo", "backend"]);

    // With no sync-remotes config, every configured remote is a sync remote.
    // `dead` sorts first and refuses connections; `live` serves a valid export.
    let dead_url = unreachable_remote_url();
    let live_url = spawn_fake_remote_with_body(
        "{\"data\":{\"project\":{\"slug\":\"demo\"},\"knitProject\":null,\"repositories\":[],\"bundles\":[],\"historyEvents\":[]}}".to_string(),
    );
    knit(&workspace, ["remote", "add", "dead", &dead_url]);
    knit(&workspace, ["remote", "add", "live", &live_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    // The fixture checkout has no upstream, so its pull fails and the run
    // exits non-zero after reporting everything else.
    let report = knit_fails_with_env(&workspace, ["pull", "--main", "--bundles"], &env);
    assert!(report.contains("remote dead unavailable"), "{report}");
    assert!(report.contains("Current checkouts:"), "{report}");
    assert!(report.contains("feature-one"), "{report}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_continues_when_every_sync_remote_is_unreachable() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "feature one", "--repo", "backend"]);
    knit(
        &workspace,
        ["remote", "add", "dead", &unreachable_remote_url()],
    );
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    // The offline remote is reported, and the git side still runs.
    // The fixture checkout has no upstream, so its pull fails and the run
    // exits non-zero after reporting everything else.
    let report = knit_fails_with_env(&workspace, ["pull", "--main", "--bundles"], &env);
    assert!(report.contains("No sync remote reachable"), "{report}");
    assert!(report.contains("Current checkouts:"), "{report}");
    assert!(report.contains("no sync remote available"), "{report}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_with_explicit_remote_still_fails_hard() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "feature one", "--repo", "backend"]);
    knit(
        &workspace,
        ["remote", "add", "dead", &unreachable_remote_url()],
    );
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let failure = knit_fails_with_env(
        &workspace,
        ["pull", "--main", "--bundles", "--remote", "dead"],
        &env,
    );
    assert!(failure.contains("Remote request failed"), "{failure}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_fans_out_to_every_configured_remote_by_default() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_a = root.join("fake-a");
    let fake_b = root.join("fake-b");
    let url_a = spawn_fake_remote_push_api(&fake_a);
    let url_b = spawn_fake_remote_push_api(&fake_b);
    knit(&workspace, ["remote", "add", "alpha", &url_a]);
    knit(&workspace, ["remote", "add", "beta", &url_b]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    knit(&workspace, ["bundle", "quick fix", "--repo", "backend"]);
    let output = knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    assert!(output.contains("alpha"), "{output}");
    assert!(output.contains("beta"), "{output}");

    let alpha = fs::read_to_string(fake_a.join("artifact-quick-fix.states")).unwrap();
    assert_eq!(alpha.lines().last(), Some("open"), "{alpha}");
    let beta = fs::read_to_string(fake_b.join("artifact-quick-fix.states")).unwrap();
    assert_eq!(beta.lines().last(), Some("open"), "{beta}");

    fs::remove_dir_all(root).unwrap();
}

/// The last artifact body the fake sync remote received for a bundle slug.
fn last_artifact_body(dir: &std::path::Path, slug: &str) -> serde_json::Value {
    let raw = fs::read_to_string(dir.join(format!("artifact-{slug}.bodies"))).unwrap();
    serde_json::from_str(raw.lines().last().unwrap()).unwrap()
}

/// Scaffold a workspace with one project repo and a fake sync remote, ready
/// for artifact force-push tests. Returns (root, workspace, fake_dir).
fn force_push_scaffold(
    with_bundles: &[&str],
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    for title in with_bundles {
        knit(&workspace, ["bundle", title, "--repo", "backend"]);
    }
    (root, workspace, fake_dir)
}

#[test]
fn project_push_prune_deletes_remote_repos_absent_from_local_shape() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);

    // Remote lists backend (kept) plus two orphan records absent locally: one
    // carrying localId in metadata, one only a name.
    fs::write(
        fake_dir.join("repositories.json"),
        "{\"data\":[\
           {\"id\":\"uuid-backend\",\"localId\":\"backend\",\"name\":\"backend\",\"metadata\":{}},\
           {\"id\":\"uuid-oldrepo\",\"localId\":null,\"name\":\"oldrepo\",\"metadata\":{\"localId\":\"oldrepo\"}},\
           {\"id\":\"uuid-legacy\",\"localId\":null,\"name\":\"legacy\",\"metadata\":{}}]}",
    )
    .unwrap();

    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    let output = knit_with_env(&workspace, ["project", "push", "--prune"], &env);
    assert!(output.contains("pruned"), "{output}");
    assert!(output.contains("oldrepo"), "{output}");
    assert!(output.contains("legacy"), "{output}");

    let deleted = fs::read_to_string(fake_dir.join("deleted-repositories.txt")).unwrap();
    let mut deleted_ids: Vec<&str> = deleted.lines().collect();
    deleted_ids.sort();
    assert_eq!(deleted_ids, vec!["uuid-legacy", "uuid-oldrepo"]);
    // backend is in the local shape, so it must never be deleted.
    assert!(!deleted.contains("uuid-backend"), "{deleted}");

    // Without --prune, no deletes happen.
    let _ = fs::remove_file(fake_dir.join("deleted-repositories.txt"));
    knit_with_env(&workspace, ["project", "push"], &env);
    assert!(!fake_dir.join("deleted-repositories.txt").exists());

    fs::remove_dir_all(root).unwrap();
}

fn seed_artifact_lease(workspace: &std::path::Path, slug: &str, hash: &str) {
    let path = workspace.join(format!(".knit/bundles/{slug}.bundle.json"));
    let mut bundle: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(workspace.join(".knit/config.json")).unwrap()).unwrap();
    bundle["syncTargets"] = serde_json::json!([{
        "remote": "hosted", "bundleId": format!("rb-{slug}"),
        "apiUrl": config["remotes"]["hosted"]["url"], "artifactHash": hash
    }]);
    fs::write(path, serde_json::to_vec_pretty(&bundle).unwrap()).unwrap();
}

#[test]
fn sync_push_without_force_hits_409_and_hints_at_force_with_lease() {
    let (root, workspace, fake_dir) = force_push_scaffold(&["quick fix"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    fs::write(fake_dir.join("enforce-fast-forward"), "").unwrap();

    let failure = knit_fails_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    assert!(
        failure.contains("knit sync push --bundles --force-with-lease"),
        "{failure}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_force_overwrites_remote_ledger_unconditionally() {
    let (root, workspace, fake_dir) = force_push_scaffold(&["quick fix"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    // A remote whose ledger is ahead refuses every non-forced push.
    fs::write(fake_dir.join("enforce-fast-forward"), "").unwrap();

    let output = knit_with_env(&workspace, ["sync", "push", "--bundles", "--force"], &env);
    assert!(output.contains("pushed (forced)"), "{output}");

    let body = last_artifact_body(&fake_dir, "quick-fix");
    assert_eq!(body["force"], serde_json::json!(true), "{body}");
    assert!(body.get("expectedArtifactHash").is_none(), "{body}");
    assert_eq!(body["kind"], serde_json::json!("bundle"), "{body}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_force_with_lease_uses_saved_hash_and_cas_accepts() {
    let (root, workspace, fake_dir) = force_push_scaffold(&["quick fix"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    fs::write(fake_dir.join("enforce-fast-forward"), "").unwrap();
    seed_artifact_lease(&workspace, "quick-fix", "lease-hash-1");
    fs::write(
        fake_dir.join("current-artifact-hash"),
        "unrelated-index-hash",
    )
    .unwrap();
    fs::write(fake_dir.join("post-current-artifact-hash"), "lease-hash-1").unwrap();

    let output = knit_with_env(
        &workspace,
        ["sync", "push", "--bundles", "--force-with-lease"],
        &env,
    );
    assert!(output.contains("pushed (forced)"), "{output}");

    let body = last_artifact_body(&fake_dir, "quick-fix");
    assert_eq!(body["force"], serde_json::json!(true), "{body}");
    assert_eq!(
        body["expectedArtifactHash"],
        serde_json::json!("lease-hash-1"),
        "{body}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_force_with_lease_mismatch_fails_each_bundle() {
    // Two open bundles from the workspace root: no active bundle resolves and
    // the project-wide sweep carries both, so the per-bundle lease failures
    // are collected instead of aborting the run at the first one.
    let (root, workspace, fake_dir) = force_push_scaffold(&["alpha work", "beta work"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    // The saved lease is hash-a, but unseen remote work has advanced to hash-b.
    seed_artifact_lease(&workspace, "alpha-work", "hash-a");
    seed_artifact_lease(&workspace, "beta-work", "hash-a");
    fs::write(fake_dir.join("current-artifact-hash"), "hash-a").unwrap();
    fs::write(fake_dir.join("post-current-artifact-hash"), "hash-b").unwrap();

    let failure = knit_fails_with_env(
        &workspace,
        ["sync", "push", "--bundles", "--force-with-lease"],
        &env,
    );
    assert!(
        failure
            .contains("alpha-work: remote artifact changed since the last successful push or pull"),
        "{failure}"
    );
    assert!(
        failure
            .contains("beta-work: remote artifact changed since the last successful push or pull"),
        "{failure}"
    );
    assert!(failure.contains("hash-b"), "{failure}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_saved_leases_persist_for_single_and_sweep_and_reject_unseen_changes() {
    for titles in [vec!["alpha work"], vec!["alpha work", "beta work"]] {
        let (root, workspace, fake_dir) = force_push_scaffold(&titles);
        let env = [("KNIT_REMOTE_TOKEN", "test-token")];
        knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
        for title in &titles {
            let slug = title.replace(' ', "-");
            let path = workspace.join(format!(".knit/bundles/{slug}.bundle.json"));
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(saved["syncTargets"][0]["artifactHash"], "fakehash");
        }
        fs::write(fake_dir.join("current-artifact-hash"), "unseen-work").unwrap();
        let failure = knit_fails_with_env(
            &workspace,
            ["sync", "push", "--bundles", "--force-with-lease"],
            &env,
        );
        assert!(failure.contains("remote artifact changed"), "{failure}");
        for title in &titles {
            let slug = title.replace(' ', "-");
            let body = last_artifact_body(&fake_dir, &slug);
            assert_eq!(body["expectedArtifactHash"], "fakehash");
            let path = workspace.join(format!(".knit/bundles/{slug}.bundle.json"));
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(saved["syncTargets"][0]["artifactHash"], "fakehash");
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn sync_push_lease_without_saved_hash_does_not_authorize_remote_overwrite() {
    let (root, workspace, fake_dir) = force_push_scaffold(&["quick fix"]);
    fs::write(fake_dir.join("current-artifact-hash"), "unseen-work").unwrap();
    fs::write(fake_dir.join("enforce-fast-forward"), "").unwrap();
    let failure = knit_fails_with_env(
        &workspace,
        ["sync", "push", "--bundles", "--force-with-lease"],
        &[("KNIT_REMOTE_TOKEN", "test-token")],
    );
    assert!(
        failure.contains("the remote ledger has entries this workspace lacks"),
        "{failure}"
    );
    let body = last_artifact_body(&fake_dir, "quick-fix");
    assert!(body.get("force").is_none());
    assert!(body.get("expectedArtifactHash").is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_force_flags_conflict() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    let failure = knit_fails(
        &workspace,
        ["sync", "push", "--bundles", "--force", "--force-with-lease"],
    );
    assert!(failure.contains("cannot be used with"), "{failure}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_force_requires_a_bundle_target() {
    let (root, workspace, _fake_dir) = force_push_scaffold(&["quick fix"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let failure = knit_fails_with_env(&workspace, ["sync", "push", "--views", "--force"], &env);
    assert!(
        failure.contains("apply only to bundle artifacts"),
        "{failure}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn push_force_with_lease_propagates_into_the_artifact_sync() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _collab) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    knit(&workspace, ["bundle", "quick fix", "--repo", "backend"]);

    // A plain push sends a plain artifact body: no force fields.
    knit_with_env(&workspace, ["push", "--set-upstream"], &env);
    let body = last_artifact_body(&fake_dir, "quick-fix");
    assert!(body.get("force").is_none(), "{body}");
    assert!(body.get("expectedArtifactHash").is_none(), "{body}");

    // A forced branch push carries the same force mode into the artifact
    // sync: compare-and-swap against the previous successful push.
    fs::write(fake_dir.join("current-artifact-hash"), "fakehash").unwrap();
    let output = knit_with_env(&workspace, ["push", "--force-with-lease"], &env);
    assert!(output.contains("pushed (forced)"), "{output}");
    let body = last_artifact_body(&fake_dir, "quick-fix");
    assert_eq!(body["force"], serde_json::json!(true), "{body}");
    assert_eq!(
        body["expectedArtifactHash"],
        serde_json::json!("fakehash"),
        "{body}"
    );

    fs::remove_dir_all(root).unwrap();
}

/// The slim project export carries artifact metadata only, so a project-wide
/// bundle pull downloads each payload it needs on its own — and never touches
/// the payloads of records it skips.
#[test]
fn sync_pull_fetches_each_bundle_artifact_from_the_slim_export() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );

    // Author the bundle another machine would have pushed, then erase it here.
    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/remote-made/backend");
    append_line(&feature.join("app.txt"), "work from another machine");
    knit(&workspace, ["commit", "--all", "-m", "Remote-machine work"]);
    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    fs::remove_file(&artifact_path).unwrap();
    fs::remove_dir_all(workspace.join(".knit/worktrees/remote-made")).unwrap();

    let mut archived_payload = payload.clone();
    archived_payload["id"] = serde_json::json!("old-landed");

    // The export identifies each bundle's current artifact but carries no
    // payload — exactly what a server serving `artifacts=none` returns.
    let fake_dir = root.join("fake-remote");
    fs::create_dir_all(&fake_dir).unwrap();
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [
                {
                    "id": "rb-1",
                    "slug": "remote-made",
                    "lifecycleState": "open",
                    "currentArtifact": {"artifactHash": "hash-remote", "sizeBytes": 42},
                },
                {
                    "id": "rb-3",
                    "slug": "old-landed",
                    "lifecycleState": "archived",
                    "currentArtifact": {"artifactHash": "hash-old", "sizeBytes": 42},
                },
            ],
            "historyEvents": [],
        }
    });
    fs::write(fake_dir.join("export.json"), export.to_string()).unwrap();
    fs::write(
        fake_dir.join("bundle-rb-1.json"),
        serde_json::json!({
            "data": {
                "id": "rb-1",
                "slug": "remote-made",
                "currentArtifact": {"artifactHash": "hash-remote", "payload": payload},
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        fake_dir.join("bundle-rb-3.json"),
        serde_json::json!({
            "data": {
                "id": "rb-3",
                "slug": "old-landed",
                "currentArtifact": {"artifactHash": "hash-old", "payload": archived_payload},
            }
        })
        .to_string(),
    )
    .unwrap();

    let base_url = spawn_fake_remote_bundle_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(
        &workspace,
        ["sync", "pull", "--bundles", "--remote", "hosted"],
        &env,
    );
    assert!(output.contains("fetched"), "{output}");
    assert!(artifact_path.exists(), "{output}");

    // Only the bundle that had to be localized was downloaded; the archived
    // record with no local artifact is skipped before any payload is asked for.
    assert_eq!(
        recorded_artifact_fetches(&fake_dir),
        vec!["rb-1".to_string()]
    );

    // The pulled artifact records which remote artifact it is in sync with.
    let localized: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    assert_eq!(
        localized["syncTargets"][0]["artifactHash"],
        serde_json::json!("hash-remote")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_terminal_landing_archives_existing_bundle_and_preserves_dirty_worktree() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(
        &workspace,
        ["bundle", "remote landing", "--repo", "backend"],
    );
    let feature = workspace.join(".knit/worktrees/remote-landing/backend");
    append_line(&feature.join("app.txt"), "published feature");
    knit(&workspace, ["commit", "--all", "-m", "Published feature"]);
    let artifact_path = workspace.join(".knit/bundles/remote-landing.bundle.json");
    let original: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    // The remote feature branch is absent, as when the host deletes it after merge.
    let original_head = git(&feature, ["rev-parse", "HEAD"]);
    append_line(&feature.join("app.txt"), "uncommitted local work");
    fs::write(feature.join("notes.txt"), "untracked local notes").unwrap();
    let dirty_contents = fs::read_to_string(feature.join("app.txt")).unwrap();

    // Hosted landing extends the shared ledger and archives its artifact.
    // It cannot clean another machine's checkout, including unfinished work.
    let mut landed = original.clone();
    let landed_at = "2099-01-01T00:00:00.000Z";
    landed["nodes"].as_array_mut().unwrap().extend([
        serde_json::json!({
            "id": "land_remote", "type": "feature.landed", "createdAt": landed_at,
            "planId": "land-remote-landing", "runId": "run-hosted", "provider": "github",
            "repoIds": ["backend"], "landing": {"terminal": true},
        }),
        serde_json::json!({
            "id": "archive_remote", "type": "feature.archived", "createdAt": landed_at,
            "message": "landed",
        }),
    ]);
    landed["headNodeId"] = serde_json::json!("archive_remote");
    landed["state"] = serde_json::json!("archived");
    landed["archivedAt"] = serde_json::json!(landed_at);
    landed["updatedAt"] = serde_json::json!(landed_at);
    // Foreign checkout paths must never replace this machine's paths.
    landed["repos"][0]["worktreePath"] = serde_json::json!("/other-machine/backend");

    let fake_dir = root.join("fake-remote");
    fs::create_dir_all(&fake_dir).unwrap();
    fs::write(
        fake_dir.join("export.json"),
        serde_json::json!({"data": {
            "project": {"slug": "demo"}, "knitProject": null, "repositories": [],
            "bundles": [
                {"id": "rb-1", "slug": "remote-landing", "lifecycleState": "archived",
                 "currentArtifact": {"artifactHash": "hash-landed", "sizeBytes": 42}},
                {"id": "rb-old", "slug": "old-landed", "lifecycleState": "archived",
                 "currentArtifact": {"artifactHash": "hash-old", "sizeBytes": 42}},
            ], "historyEvents": [],
        }})
        .to_string(),
    )
    .unwrap();
    fs::write(
        fake_dir.join("bundle-rb-1.json"),
        serde_json::json!({"data": {
            "id": "rb-1", "slug": "remote-landing",
            "currentArtifact": {"artifactHash": "hash-landed", "payload": landed},
        }})
        .to_string(),
    )
    .unwrap();
    let base_url = spawn_fake_remote_bundle_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    knit(&workspace, ["init", "unrelated"]);
    let config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(workspace.join(".knit/config.json")).unwrap())
            .unwrap();
    assert_eq!(config["activeProject"], "unrelated");
    assert_eq!(original["projectId"], "demo");
    // An automatic sweep must yield to an authoring operation on this bundle.
    let lock_path = workspace.join(".knit/locks/remote-landing.lock");
    let held = hold_knit_lock(&lock_path);
    let mut locked_env = env.to_vec();
    locked_env.push(("KNIT_LOCK_WAIT_SECONDS", "1"));
    let before_locked_pull = fs::read(&artifact_path).unwrap();
    let blocked = knit_with_env(
        &workspace,
        [
            "--bundle",
            "remote-landing",
            "sync",
            "pull",
            "--bundles",
            "--artifacts-only",
            "--remote",
            "hosted",
        ],
        &locked_env,
    );
    assert!(blocked.contains("busy, skipped"), "{blocked}");
    assert_eq!(fs::read(&artifact_path).unwrap(), before_locked_pull);
    assert_eq!(
        fs::read_to_string(feature.join("app.txt")).unwrap(),
        dirty_contents
    );
    assert_eq!(
        fs::read_to_string(feature.join("notes.txt")).unwrap(),
        "untracked local notes"
    );
    assert!(lock_path.exists());
    drop(held);

    let output = knit_with_env(
        &workspace,
        [
            "--bundle",
            "remote-landing",
            "sync",
            "pull",
            "--bundles",
            "--artifacts-only",
            "--remote",
            "hosted",
        ],
        &env,
    );
    assert!(output.contains("remote-landing"), "{output}");
    let local: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    assert_eq!(local["state"], "archived");
    assert_eq!(local["archivedAt"], landed_at);
    assert_eq!(local["headNodeId"], "archive_remote");
    assert_eq!(local["nodes"], landed["nodes"]);
    assert_eq!(local["commitGroups"], original["commitGroups"]);
    assert_eq!(
        local["repos"][0]["worktreePath"],
        original["repos"][0]["worktreePath"]
    );
    assert_eq!(git(&feature, ["rev-parse", "HEAD"]), original_head);
    assert_eq!(
        fs::read_to_string(feature.join("app.txt")).unwrap(),
        dirty_contents
    );
    assert_eq!(
        fs::read_to_string(feature.join("notes.txt")).unwrap(),
        "untracked local notes"
    );
    assert!(!workspace
        .join(".knit/bundles/old-landed.bundle.json")
        .exists());
    assert!(!workspace
        .join(".knit/deleted/bundles/remote-landing.bundle.json")
        .exists());
    assert_eq!(
        recorded_artifact_fetches(&fake_dir),
        vec!["rb-1".to_string()]
    );

    knit_with_env(
        &workspace,
        [
            "--bundle",
            "remote-landing",
            "sync",
            "pull",
            "--bundles",
            "--artifacts-only",
            "--remote",
            "hosted",
        ],
        &env,
    );
    assert_eq!(
        recorded_artifact_fetches(&fake_dir),
        vec!["rb-1".to_string()]
    );
    let repeated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    assert_eq!(repeated, local);
    let projects = fs::read_to_string(fake_dir.join("project-export-fetches.txt")).unwrap();
    assert!(!projects.is_empty());
    assert!(
        projects.lines().all(|project| project == "demo"),
        "{projects}"
    );
    fs::remove_dir_all(root).unwrap();
}

/// Once a bundle records the remote artifact hash it is in sync with, later
/// pulls decide "nothing new" from the slim export alone: the payload is never
/// downloaded again.
#[test]
fn pull_skips_the_artifact_fetch_when_the_recorded_hash_matches() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/remote-made/backend");
    append_line(&feature.join("app.txt"), "shared work");
    knit(&workspace, ["commit", "--all", "-m", "Shared work"]);
    knit(&workspace, ["push", "--set-upstream"]);

    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();

    let fake_dir = root.join("fake-remote");
    fs::create_dir_all(&fake_dir).unwrap();
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-1",
                "slug": "remote-made",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "hash-same", "sizeBytes": 42},
            }],
            "historyEvents": [],
        }
    });
    fs::write(fake_dir.join("export.json"), export.to_string()).unwrap();
    fs::write(
        fake_dir.join("bundle-rb-1.json"),
        serde_json::json!({
            "data": {
                "id": "rb-1",
                "slug": "remote-made",
                "currentArtifact": {"artifactHash": "hash-same", "payload": payload},
            }
        })
        .to_string(),
    )
    .unwrap();

    let base_url = spawn_fake_remote_bundle_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    // First pull: nothing is recorded yet, so the payload is downloaded once
    // and the hash it came with is written onto the local artifact.
    knit_with_env(&workspace, ["pull"], &env);
    assert_eq!(
        recorded_artifact_fetches(&fake_dir),
        vec!["rb-1".to_string()]
    );
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    assert_eq!(
        saved["syncTargets"][0]["artifactHash"],
        serde_json::json!("hash-same")
    );

    // Second pull: the export's hash is the recorded one, so no payload is
    // fetched at all.
    let again = knit_with_env(&workspace, ["pull"], &env);
    assert!(again.contains("up to date"), "{again}");
    assert_eq!(
        recorded_artifact_fetches(&fake_dir),
        vec!["rb-1".to_string()],
        "a matching hash must not download the payload again"
    );

    fs::remove_dir_all(root).unwrap();
}

/// A server that ignores the slim request (an older deployment) still inlines
/// every payload in the export. The client must use those and never issue a
/// per-bundle fetch — here the fake serves no bundle route at all, so a fetch
/// would fail the pull.
#[test]
fn sync_pull_uses_the_payload_an_older_server_inlined() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/remote-made/backend");
    append_line(&feature.join("app.txt"), "work from another machine");
    knit(&workspace, ["commit", "--all", "-m", "Remote-machine work"]);
    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    fs::remove_file(&artifact_path).unwrap();
    fs::remove_dir_all(workspace.join(".knit/worktrees/remote-made")).unwrap();

    let fake_dir = root.join("fake-remote");
    fs::create_dir_all(&fake_dir).unwrap();
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-1",
                "slug": "remote-made",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "hash-inline", "payload": payload},
            }],
            "historyEvents": [],
        }
    });
    fs::write(fake_dir.join("export.json"), export.to_string()).unwrap();

    let base_url = spawn_fake_remote_bundle_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(
        &workspace,
        ["sync", "pull", "--bundles", "--remote", "hosted"],
        &env,
    );
    assert!(output.contains("fetched"), "{output}");
    assert!(artifact_path.exists(), "{output}");
    assert!(
        recorded_artifact_fetches(&fake_dir).is_empty(),
        "an inlined payload must not trigger a per-bundle fetch"
    );

    fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// Pull-side project reconcile: membership vs observed inventory
// ---------------------------------------------------------------------------

/// Export body whose `knitProject.repos` (deliberate membership) and
/// `repositories` (observed inventory) can diverge — the situation orphaned
/// bundle-projected records used to create.
fn membership_export(
    membership_repos: serde_json::Value,
    repositories: serde_json::Value,
    omitted: u64,
) -> String {
    serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": {
                "schemaVersion": "0.1",
                "kind": "KnitProject",
                "id": "demo",
                "createdAt": "2026-01-01T00:00:00.000Z",
                "updatedAt": "2026-01-01T00:00:00.000Z",
                "repos": membership_repos,
            },
            "repositories": repositories,
            "omittedRepositoryCount": omitted,
            "bundles": [],
            "historyEvents": [],
        }
    })
    .to_string()
}

fn project_repo_ids(workspace: &Path) -> Vec<String> {
    let project: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/projects/demo.project.json")).unwrap(),
    )
    .unwrap();
    project["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|repo| repo["id"].as_str().unwrap().to_string())
        .collect()
}

fn reconcile_scaffold(root: &Path, repos: &[&str]) -> PathBuf {
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    for label in repos {
        let repo = root.join(label);
        init_repo(&repo, label);
        knit(
            &workspace,
            ["project", "add", label, repo.to_str().unwrap()],
        );
    }
    knit(&workspace, ["bundle", "seed work", "--repo", repos[0]]);
    workspace
}

#[test]
fn pull_reconcile_ignores_inventory_records_outside_membership() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);

    // The incident shape: a ghost record in the inventory (projected by a
    // since-deleted bundle, its GitHub repo never created) that membership
    // does not claim. It must be neither cloned nor added — nor even probed.
    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            {"localId": "ghost", "name": "ghost", "remoteUrl": "https://github.com/nobody/ghost.git", "visibility": "private", "metadata": {"source": "bundle_projection"}},
        ]),
        0,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(!output.contains("ghost"), "{output}");
    assert!(!output.contains("Project repo add failed"), "{output}");
    assert!(!workspace.join("ghost").exists());
    assert_eq!(project_repo_ids(&workspace), vec!["backend"]);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_reconcile_keeps_removals_when_an_add_fails() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend", "oldrepo"]);

    // Membership says: drop oldrepo, add newrepo — but newrepo's remote does
    // not exist. The failed add must keep the removal from being persisted,
    // and a public repo's failure must not be blamed on credentials.
    let missing_remote = root.join("does-not-exist");
    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
            {"id": "newrepo", "path": "", "remote": missing_remote.to_str().unwrap(), "baseBranch": "main"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            {"localId": "newrepo", "name": "newrepo", "remoteUrl": missing_remote.to_str().unwrap(), "visibility": "public", "metadata": {}},
        ]),
        0,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(output.contains("Project repo add failed:"), "{output}");
    assert!(
        output.contains("repository not found on the forge"),
        "{output}"
    );
    assert!(!output.contains("no HTTPS git access"), "{output}");
    assert!(
        output.contains("keeping 1 removed repo(s) locally: oldrepo"),
        "{output}"
    );

    let mut ids = project_repo_ids(&workspace);
    ids.sort();
    assert_eq!(ids, vec!["backend", "oldrepo"]);
    assert!(!workspace.join("newrepo").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_reconcile_applies_adds_and_removals_together() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend", "oldrepo"]);

    let newrepo = root.join("newrepo");
    init_repo(&newrepo, "newrepo");

    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
            {"id": "newrepo", "path": "", "remote": newrepo.to_str().unwrap(), "baseBranch": "main"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            {"localId": "newrepo", "name": "newrepo", "remoteUrl": newrepo.to_str().unwrap(), "defaultBranch": "main", "visibility": "public", "metadata": {}},
        ]),
        0,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(
        output.contains("syncing membership from remote (+1 / -1)"),
        "{output}"
    );
    assert!(output.contains("added"), "{output}");
    assert!(output.contains("newrepo"), "{output}");
    assert!(output.contains("removed"), "{output}");
    assert!(output.contains("oldrepo"), "{output}");

    let mut ids = project_repo_ids(&workspace);
    ids.sort();
    assert_eq!(ids, vec!["backend", "newrepo"]);
    assert!(workspace.join("newrepo").join("app.txt").exists());
    // The removed repo's checkout on disk is left alone.
    assert!(root.join("oldrepo").join("app.txt").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_reconcile_adds_record_the_membership_base_over_the_forge_default() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);

    let newrepo = root.join("newrepo");
    init_repo(&newrepo, "newrepo");
    git(&newrepo, ["checkout", "-b", "release"]);
    fs::write(newrepo.join("release.txt"), "release\n").unwrap();
    git(&newrepo, ["add", "release.txt"]);
    git(&newrepo, ["commit", "-m", "Release base"]);
    git(&newrepo, ["checkout", "main"]);

    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
            {"id": "newrepo", "path": "", "remote": newrepo.to_str().unwrap(), "baseBranch": "release"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            {"localId": "newrepo", "name": "newrepo", "remoteUrl": newrepo.to_str().unwrap(), "defaultBranch": "main", "visibility": "public", "metadata": {}},
        ]),
        0,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(
        output.contains("syncing membership from remote (+1 / -0)"),
        "{output}"
    );

    let project: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/projects/demo.project.json")).unwrap(),
    )
    .unwrap();
    let newrepo_entry = project["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|repo| repo["id"] == "newrepo")
        .unwrap();
    assert_eq!(newrepo_entry["baseBranch"], "release");
    assert_eq!(
        git(&workspace.join("newrepo"), ["branch", "--show-current"]).trim(),
        "release"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_reconcile_prunes_removed_repos_from_saved_views() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend", "oldrepo"]);

    // A saved view references oldrepo; the membership removal below must
    // prune it, not leave a stale entry resolution has to skip around.
    knit(&workspace, ["view", "save", "core", "--exclude", "oldrepo"]);

    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
        ]),
        0,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(output.contains("removed"), "{output}");
    assert!(output.contains("oldrepo"), "{output}");
    assert!(output.contains("pruned"), "{output}");

    let views_path = workspace.join(".knit/views/demo.views.json");
    let views: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&views_path).unwrap()).unwrap();
    let raw = views.to_string();
    assert!(!raw.contains("oldrepo"), "{raw}");

    // The pruned view starts bundles without warnings.
    let started = knit(&workspace, ["bundle", "post pull feature"]);
    assert!(!started.contains("no longer tracks"), "{started}");
    assert_eq!(project_repo_ids(&workspace), vec!["backend"]);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_reconcile_skips_removals_on_incomplete_export() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend", "oldrepo"]);

    // The server admits it withheld a repo from this viewer: an absent repo is
    // indistinguishable from a hidden one, so nothing may be dropped.
    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
        ]),
        1,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(!output.contains("Project repo:"), "{output}");

    let mut ids = project_repo_ids(&workspace);
    ids.sort();
    assert_eq!(ids, vec!["backend", "oldrepo"]);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_reconcile_skipped_without_membership_payload() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);

    // Degenerate/old-server export without a knitProject payload: inventory
    // records alone must not mutate the local project.
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [
                {"localId": "ghost", "name": "ghost", "remoteUrl": "https://github.com/nobody/ghost.git", "metadata": {}},
            ],
            "bundles": [],
            "historyEvents": [],
        }
    })
    .to_string();
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(!output.contains("ghost"), "{output}");
    assert_eq!(project_repo_ids(&workspace), vec!["backend"]);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_reconcile_reports_forge_missing_repos_honestly() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);

    // The sync remote's owner-credentialed visibility refresh marked the repo
    // missing on its forge: fail fast, with no credentials hint.
    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
            {"id": "doomed", "path": "", "remote": "https://github.com/nobody/doomed.git", "baseBranch": "main"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            {"localId": "doomed", "name": "doomed", "remoteUrl": "https://github.com/nobody/doomed.git", "visibility": "private", "metadata": {"forgeState": "missing"}},
        ]),
        0,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(
        output.contains("repository does not exist on its forge"),
        "{output}"
    );
    assert!(!output.contains("no HTTPS git access"), "{output}");
    assert_eq!(project_repo_ids(&workspace), vec!["backend"]);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_history_sends_only_what_the_remote_does_not_have_yet() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "owner-token")];

    knit(&workspace, ["bundle", "ledger work", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/ledger-work/backend");
    append_line(&feature.join("app.txt"), "first");
    knit(&workspace, ["commit", "--all", "-m", "First"]);

    // The first push sends the whole ledger.
    let first = knit_with_env(&workspace, ["sync", "push", "--history"], &env);
    assert!(first.contains("pushed history"), "{first}");
    let pushes = common::recorded_history_pushes(&fake_dir);
    assert_eq!(pushes.len(), 1, "{pushes:?}");
    let initial: Vec<String> = pushes[0].clone();
    assert!(!initial.is_empty());
    assert!(
        first.contains(&format!(
            "syncing history to hosted: {} event(s) in 1 request(s)…",
            initial.len()
        )),
        "{first}"
    );

    // Nothing changed: the second push makes no history request at all, and
    // reports zero new events.
    let second = knit_with_env(
        &workspace,
        ["sync", "push", "--history"],
        &[
            ("KNIT_REMOTE_TOKEN", "owner-token"),
            ("KNIT_BUNDLE", "missing"),
        ],
    );
    assert!(second.contains("0 new event(s)"), "{second}");
    assert!(!second.contains("syncing history to"), "{second}");
    assert_eq!(
        common::recorded_history_pushes(&fake_dir).len(),
        1,
        "an unchanged ledger was pushed again"
    );

    // One more commit: only the events it added ride in the third push.
    append_line(&feature.join("app.txt"), "second");
    knit(&workspace, ["commit", "--all", "-m", "Second"]);
    let third = knit_with_env(&workspace, ["sync", "push", "--history"], &env);
    let pushes = common::recorded_history_pushes(&fake_dir);
    assert_eq!(pushes.len(), 2, "{pushes:?}");
    assert!(!pushes[1].is_empty(), "the new commit produced no event");
    assert!(
        pushes[1].iter().all(|id| !initial.contains(id)),
        "already-synced events rode again: {:?}",
        pushes[1]
    );
    assert!(
        third.contains(&format!("{} new event(s)", pushes[1].len())),
        "{third}"
    );

    // A second remote starts from nothing: it gets the whole ledger, and the
    // first remote's cursor is untouched.
    let other_dir = root.join("other-remote");
    let other_url = spawn_fake_remote_push_api(&other_dir);
    knit(&workspace, ["remote", "add", "mirror", &other_url]);
    knit_with_env(
        &workspace,
        ["sync", "push", "--history", "--remote", "mirror"],
        &env,
    );
    let mirror = common::recorded_history_pushes(&other_dir);
    assert_eq!(mirror.len(), 1, "{mirror:?}");
    assert_eq!(mirror[0].len(), initial.len() + pushes[1].len());
    assert_eq!(common::recorded_history_pushes(&fake_dir).len(), 2);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_history_bounds_upstream_commits_without_bundle_anchors() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let tree = git(&backend, ["rev-parse", "HEAD^{tree}"]);
    let mut head = git(&backend, ["rev-parse", "HEAD"]);
    for index in 0..215 {
        head = git(
            &backend,
            [
                "commit-tree",
                tree.trim(),
                "-p",
                head.trim(),
                "-m",
                &format!("Upstream {index}"),
            ],
        );
    }
    // The refresh reads cached origin/main, not HEAD or a live remote.
    git(
        &backend,
        ["update-ref", "refs/remotes/origin/main", head.trim()],
    );
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let output = knit_with_env(
        &workspace,
        ["sync", "push", "--history"],
        &[("KNIT_REMOTE_TOKEN", "owner-token")],
    );
    let pushes = recorded_history_pushes(&fake_dir);
    assert_eq!(pushes.iter().map(Vec::len).sum::<usize>(), 200);
    assert!(
        output.contains("syncing history to hosted: 200 event(s) in 1 request(s)…"),
        "{output}"
    );
    let bodies = fs::read_to_string(fake_dir.join("history-pushes.jsonl")).unwrap();
    for line in bodies.lines() {
        let body: serde_json::Value = serde_json::from_str(line).unwrap();
        assert!(body["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["kind"] == "base.commit"));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_history_bundle_subset_preserves_project_cursor() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "selected", "--repo", "backend"]);
    knit(&workspace, ["bundle", "other", "--repo", "backend"]);
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "owner-token")];
    let cursor = workspace.join(".knit/history/demo.history-sync.json");

    let subset = knit_with_env(
        &workspace,
        ["sync", "push", "--history", "--bundle", "selected"],
        &env,
    );
    assert!(
        !cursor.exists(),
        "a subset must not create a project cursor"
    );
    let initial = recorded_history_pushes(&fake_dir);
    assert_eq!(initial.len(), 1);
    assert!(!initial[0].is_empty());
    assert!(
        subset.contains(&format!(
            "syncing history to hosted: {} event(s) in 1 request(s)…",
            initial[0].len()
        )),
        "{subset}"
    );

    knit_with_env(&workspace, ["sync", "push", "--history"], &env);
    let saved_cursor = fs::read(&cursor).unwrap();
    let all = recorded_history_pushes(&fake_dir);
    assert!(all[1].len() > initial[0].len());
    let feature = workspace.join(".knit/worktrees/selected/backend");
    append_line(&feature.join("app.txt"), "new selected work");
    knit(
        &workspace,
        [
            "--bundle",
            "selected",
            "commit",
            "--all",
            "-m",
            "Selected work",
        ],
    );
    knit_with_env(
        &workspace,
        ["--bundle", "selected", "sync", "push", "--history"],
        &env,
    );
    assert_eq!(
        fs::read(&cursor).unwrap(),
        saved_cursor,
        "subset changed the cursor bytes"
    );
    let pushes = recorded_history_pushes(&fake_dir);
    assert_eq!(pushes.len(), 3);
    assert!(pushes[2].len() > initial[0].len());
    let bodies = fs::read_to_string(fake_dir.join("history-pushes.jsonl")).unwrap();
    for index in [0, 2] {
        let body: serde_json::Value =
            serde_json::from_str(bodies.lines().nth(index).unwrap()).unwrap();
        assert!(body["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["bundleId"] == "selected" && event["kind"] != "base.commit"));
    }
    // The full push still sends the new events, even after their subset upsert.
    knit_with_env(&workspace, ["sync", "push", "--history"], &env);
    let pushes = recorded_history_pushes(&fake_dir);
    assert_eq!(pushes.len(), 4);
    let expected: Vec<_> = pushes[2].iter().filter(|id| !all[1].contains(id)).collect();
    assert_eq!(pushes[3].iter().collect::<Vec<_>>(), expected);
    fs::remove_dir_all(root).unwrap();
}

/// One bundle, one repo, committed and ready to push. The shared setup for
/// the push-resilience tests below.
#[cfg(unix)]
fn one_repo_ready_to_push(root: &Path) -> (PathBuf, PathBuf, PathBuf, String) {
    let (remote, backend, _collaborator) = init_remote_repo(root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&feature.join("app.txt"), "push resilience");
    knit(&workspace, ["commit", "--all", "-m", "Push resilience"]);
    let sha = git(&feature, ["rev-parse", "HEAD"]);
    (workspace, feature, remote, sha)
}

#[test]
#[cfg(unix)]
fn push_bounds_how_many_repos_are_pushed_at_once() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let names = ["one", "two", "three", "four", "five"];
    let mut remotes = Vec::new();
    let mut paths = Vec::new();
    for name in names {
        let (remote, repo, _collaborator) = init_remote_repo(&root, name);
        remotes.push(remote);
        paths.push(repo);
    }

    knit(&workspace, ["bundle", "venue capacity"]);
    let mut add: Vec<String> = vec!["bundle".to_string(), "add".to_string()];
    add.extend(paths.iter().map(|path| path.to_str().unwrap().to_string()));
    knit(&workspace, &add);
    for name in names {
        let feature = workspace.join(format!(".knit/worktrees/venue-capacity/{name}"));
        append_line(&feature.join("app.txt"), "bounded push");
    }
    knit(&workspace, ["commit", "--all", "-m", "Bounded push"]);

    // Every repo's pre-push hook reports into one shared counter, so the
    // probe measures how many pushes the pool really ran side by side.
    let probe = root.join("push-probe");
    for name in names {
        install_concurrency_probe_hook(
            &workspace.join(format!(".knit/worktrees/venue-capacity/{name}")),
            &probe,
        );
    }

    let push = knit_with_env(&workspace, ["push", "--all"], &[("KNIT_GIT_JOBS", "2")]);
    assert!(push.contains("pushing 5 repo(s), 2 at a time"), "{push}");
    assert_eq!(push.matches(": pushed ").count(), 5, "{push}");
    assert!(push.contains("(5/5)"), "{push}");
    let peak = read_counter(&probe, "peak");
    assert_eq!(peak, 2, "peak concurrency was {peak}");
    for (name, remote) in names.iter().zip(remotes) {
        let feature = workspace.join(format!(".knit/worktrees/venue-capacity/{name}"));
        assert_eq!(
            git(&remote, ["rev-parse", "refs/heads/knit/venue-capacity"]),
            git(&feature, ["rev-parse", "HEAD"]),
            "{name}"
        );
    }

    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn push_rejects_a_job_limit_that_is_not_a_positive_number() {
    let root = unique_temp_dir();
    let (workspace, _feature, _remote, _sha) = one_repo_ready_to_push(&root);

    let zero = knit_fails_with_env(&workspace, ["push", "backend"], &[("KNIT_GIT_JOBS", "0")]);
    assert!(
        zero.contains("KNIT_GIT_JOBS must be a positive whole number"),
        "{zero}"
    );
    let words = knit_fails_with_env(
        &workspace,
        ["push", "backend"],
        &[("KNIT_GIT_JOBS", "lots")],
    );
    assert!(
        words.contains("KNIT_GIT_JOBS must be a positive whole number"),
        "{words}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn a_stalled_push_is_killed_and_names_the_repo_branch_and_limit() {
    let root = unique_temp_dir();
    let (workspace, feature, _remote, _sha) = one_repo_ready_to_push(&root);
    install_slow_push_hook(&feature, 10);

    let push = knit_fails_with_env(
        &workspace,
        ["push", "backend"],
        &[("KNIT_GIT_PUSH_TIMEOUT", "1"), ("KNIT_RETRY_BASE_MS", "0")],
    );
    assert!(push.contains("timed out after 1s"), "{push}");
    assert!(push.contains("backend"), "{push}");
    assert!(push.contains("knit/venue-capacity"), "{push}");
    // A timeout is a bad moment, not an answer: it is retried, and the
    // failure still names what to do next.
    assert!(
        push.contains("retrying push (2/3) after a timeout"),
        "{push}"
    );
    assert!(push.contains("re-run the same `knit push`"), "{push}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn a_dropped_push_is_retried_until_it_lands() {
    let root = unique_temp_dir();
    let (workspace, feature, remote, sha) = one_repo_ready_to_push(&root);
    let state = root.join("push-state");
    install_flaky_push_hook(
        &feature,
        &state,
        "fatal: the remote end hung up unexpectedly",
        1,
    );

    let push = knit_with_env(
        &workspace,
        ["push", "backend"],
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    assert!(
        push.contains("backend: retrying push (2/3) after the remote end hanging up"),
        "{push}"
    );
    assert!(push.contains("pushed"), "{push}");
    assert_eq!(read_counter(&state, "count"), 2);
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/knit/venue-capacity"]),
        sha
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn a_rejected_push_is_reported_without_retrying() {
    let root = unique_temp_dir();
    let (workspace, feature, _remote, _sha) = one_repo_ready_to_push(&root);
    let state = root.join("push-state");
    install_flaky_push_hook(
        &feature,
        &state,
        "! [rejected] knit/venue-capacity -> knit/venue-capacity (non-fast-forward)",
        99,
    );

    let push = knit_fails_with_env(
        &workspace,
        ["push", "backend"],
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    // The remote answered. Asking again would only be told the same thing.
    assert_eq!(read_counter(&state, "count"), 1, "{push}");
    assert!(push.contains("push failed"), "{push}");
    assert!(!push.contains("retrying"), "{push}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn one_failing_repo_does_not_stop_the_others_and_a_rerun_finishes_the_job() {
    let root = unique_temp_dir();
    let (backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let (frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "venue capacity"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
        ],
    );
    let backend_feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    let frontend_feature = workspace.join(".knit/worktrees/venue-capacity/frontend");
    append_line(&backend_feature.join("app.txt"), "partial backend");
    append_line(&frontend_feature.join("app.txt"), "partial frontend");
    knit(&workspace, ["commit", "--all", "-m", "Partial push"]);

    let state = root.join("frontend-state");
    install_flaky_push_hook(
        &frontend_feature,
        &state,
        "! [rejected] knit/venue-capacity -> knit/venue-capacity (non-fast-forward)",
        99,
    );

    let push = knit_fails_with_env(
        &workspace,
        ["push", "--all"],
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    assert!(push.contains("backend"), "{push}");
    assert!(push.contains("push failed"), "{push}");
    assert!(push.contains("re-run the same `knit push`"), "{push}");
    // The healthy repo still reached origin.
    assert_eq!(
        git(
            &backend_remote,
            ["rev-parse", "refs/heads/knit/venue-capacity"]
        ),
        git(&backend_feature, ["rev-parse", "HEAD"])
    );

    // Re-running after the cause is fixed only does the work that is missing:
    // the already-pushed repo is a no-op, the failed one lands.
    install_flaky_push_hook(&frontend_feature, &state, "unused", 0);
    let again = knit_with_env(
        &workspace,
        ["push", "--all"],
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    assert_eq!(again.matches(": pushed ").count(), 2, "{again}");
    assert_eq!(
        git(
            &frontend_remote,
            ["rev-parse", "refs/heads/knit/venue-capacity"]
        ),
        git(&frontend_feature, ["rev-parse", "HEAD"])
    );

    fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// Scoped workspaces (`knit clone --view`): reconcile, bundle sync, prune
// ---------------------------------------------------------------------------

/// Turn a reconcile scaffold into a scoped workspace: an absolute `scope`
/// view over `repos`, recorded as the workspace's scope in config.json.
fn scope_workspace(workspace: &Path, repos: &[&str]) {
    let include = repos.join(",");
    knit(
        workspace,
        [
            "view",
            "save",
            "scope",
            "--base",
            "none",
            "--include",
            &include,
        ],
    );
    let config_path = workspace.join(".knit/config.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["scopeView"] = serde_json::json!("scope");
    fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
}

#[test]
fn pull_reconcile_adds_only_membership_repos_inside_the_scope_view() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);
    scope_workspace(&workspace, &["backend"]);
    let newrepo = root.join("newrepo");
    init_repo(&newrepo, "newrepo");

    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
            {"id": "newrepo", "path": "", "remote": newrepo.to_str().unwrap(), "baseBranch": "main"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            {"localId": "newrepo", "name": "newrepo", "remoteUrl": newrepo.to_str().unwrap(), "metadata": {}},
        ]),
        0,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    // Outside the scope: named, not cloned, not treated as a removal either.
    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(
        output.contains("outside scope view scope: newrepo"),
        "{output}"
    );
    assert!(!workspace.join("newrepo").exists());
    assert_eq!(project_repo_ids(&workspace), vec!["backend"]);

    // Extending the scope is the documented two-step: include, then pull.
    knit(&workspace, ["view", "include", "scope", "newrepo"]);
    let output = knit_with_env(&workspace, ["pull", "--bundles"], &env);
    assert!(output.contains("added"), "{output}");
    assert!(workspace.join("newrepo").exists());
    assert_eq!(project_repo_ids(&workspace), vec!["backend", "newrepo"]);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_skips_bundles_that_touch_repos_not_cloned_here() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);

    // No membership in the export, so reconcile has nothing to add; the
    // remote bundle spans a repo this workspace simply does not carry.
    let payload = |id: &str, repos: &[&str]| {
        serde_json::json!({
            "schemaVersion": "1",
            "kind": "knit.bundle",
            "id": id,
            "title": id,
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "repos": repos.iter().map(|repo| serde_json::json!({
                "id": repo, "path": format!("/tmp/{repo}"), "baseBranch": "main",
            })).collect::<Vec<_>>(),
            "commitGroups": [],
        })
    };
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [
                {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            ],
            "bundles": [
                {
                    "id": "rb-1",
                    "slug": "elsewhere",
                    "lifecycleState": "open",
                    "currentArtifact": {"artifactHash": "h1", "payload": payload("elsewhere", &["backend", "frontend"])},
                },
                {
                    "id": "rb-2",
                    "slug": "mine",
                    "lifecycleState": "open",
                    "currentArtifact": {"artifactHash": "h2", "payload": payload("mine", &["backend"])},
                },
            ],
            "historyEvents": [],
        }
    })
    .to_string();
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["sync", "pull", "--bundles"], &env);
    assert!(
        output.contains("skipped: repo frontend not cloned here"),
        "{output}"
    );
    assert!(!workspace
        .join(".knit/bundles/elsewhere.bundle.json")
        .exists());
    // The other bundle still syncs: one foreign bundle must not stop the sweep.
    assert!(workspace.join(".knit/bundles/mine.bundle.json").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn project_push_prune_is_refused_in_a_scoped_workspace() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);
    scope_workspace(&workspace, &["backend"]);
    knit(
        &workspace,
        ["remote", "add", "hosted", "http://127.0.0.1:9"],
    );

    let output = knit_fails_with_env(
        &workspace,
        ["project", "push", "--prune"],
        &[("KNIT_REMOTE_TOKEN", "test-token")],
    );
    assert!(output.contains("scoped to view `scope`"), "{output}");
    assert!(output.contains("--prune"), "{output}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_start_names_the_scope_when_a_selected_repo_is_not_cloned() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);

    // A membership entry whose checkout does not exist on this machine, the
    // shape a scoped clone leaves behind for the repos it left out.
    let project_path = workspace.join(".knit/projects/demo.project.json");
    let mut project: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&project_path).unwrap()).unwrap();
    let mut docs = project["repos"][0].clone();
    docs["id"] = serde_json::json!("docs");
    docs["path"] = serde_json::json!(root.join("docs").to_str().unwrap());
    project["repos"].as_array_mut().unwrap().push(docs);
    fs::write(
        &project_path,
        serde_json::to_string_pretty(&project).unwrap(),
    )
    .unwrap();

    let output = knit_fails(&workspace, ["bundle", "needs docs", "--repo", "docs"]);
    assert!(output.contains("has no checkout"), "{output}");

    scope_workspace(&workspace, &["backend"]);
    let output = knit_fails(&workspace, ["bundle", "needs docs too", "--repo", "docs"]);
    assert!(output.contains("not cloned in this workspace"), "{output}");
    assert!(output.contains("knit view include scope docs"), "{output}");

    // The scope's own repos still bundle fine.
    let output = knit(&workspace, ["bundle", "just backend", "--repo", "backend"]);
    assert!(!output.contains("not cloned"), "{output}");

    fs::remove_dir_all(root).unwrap();
}

/// Export served by `spawn_fake_remote_api` for scoped-push tests: the
/// project's shared membership is backend + newrepo, and one open bundle
/// spans both.
fn scoped_push_export(root: &Path) -> String {
    let newrepo = root.join("newrepo");
    if !newrepo.exists() {
        init_repo(&newrepo, "newrepo");
    }
    let payload = |id: &str, repos: &[&str]| {
        serde_json::json!({
            "schemaVersion": "1",
            "kind": "knit.bundle",
            "id": id,
            "title": id,
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "repos": repos.iter().map(|repo| serde_json::json!({
                "id": repo, "path": format!("/tmp/{repo}"), "baseBranch": "main",
            })).collect::<Vec<_>>(),
            "commitGroups": [],
        })
    };
    serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": {
                "schemaVersion": "0.1",
                "kind": "KnitProject",
                "id": "demo",
                "createdAt": "2026-01-01T00:00:00.000Z",
                "updatedAt": "2026-01-01T00:00:00.000Z",
                "repos": [
                    {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
                    {"id": "newrepo", "path": "", "remote": newrepo.to_str().unwrap(), "baseBranch": "main"},
                ],
            },
            "repositories": [
                {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
                {"localId": "newrepo", "name": "newrepo", "remoteUrl": newrepo.to_str().unwrap(), "metadata": {}},
            ],
            "omittedRepositoryCount": 0,
            "bundles": [
                {
                    "id": "rb-1",
                    "slug": "elsewhere",
                    "lifecycleState": "open",
                    "currentArtifact": {"artifactHash": "h1", "payload": payload("elsewhere", &["backend", "newrepo"])},
                },
            ],
            "historyEvents": [],
        }
    })
    .to_string()
}

#[test]
fn project_push_from_a_scoped_workspace_keeps_the_shared_membership_whole() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);
    scope_workspace(&workspace, &["backend"]);
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_api(&fake_dir, scoped_push_export(&root));
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["project", "push"], &env);
    assert!(output.contains("pushed"), "{output}");

    // The pushed `knitProject.repos` is what every collaborator reconciles
    // against, so it must carry the remote's full membership, not just the
    // repo cloned here.
    let upserts = recorded_project_upserts(&fake_dir);
    assert!(!upserts.is_empty(), "no project upsert recorded");
    let pushed_repos: Vec<&str> = upserts.last().unwrap()["metadata"]["knitProject"]["repos"]
        .as_array()
        .expect("knitProject.repos in the pushed payload")
        .iter()
        .map(|repo| repo["id"].as_str().unwrap())
        .collect();
    assert_eq!(pushed_repos, vec!["backend", "newrepo"], "{upserts:?}");
    // The local project itself stays scoped.
    assert_eq!(project_repo_ids(&workspace), vec!["backend"]);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_remembers_skipped_bundles_and_does_not_refetch_them() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);
    scope_workspace(&workspace, &["backend"]);
    let fake_dir = root.join("fake-remote");
    fs::create_dir_all(&fake_dir).unwrap();

    // Slim export: the artifact has to be fetched to learn which repos the
    // bundle touches — exactly once.
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [
                {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            ],
            "bundles": [{
                "id": "rb-1",
                "slug": "elsewhere",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "h1", "sizeBytes": 42},
            }],
            "historyEvents": [],
        }
    });
    fs::write(fake_dir.join("export.json"), export.to_string()).unwrap();
    fs::write(
        fake_dir.join("bundle-rb-1.json"),
        serde_json::json!({
            "data": {
                "id": "rb-1",
                "slug": "elsewhere",
                "currentArtifact": {
                    "artifactHash": "h1",
                    "payload": {
                        "schemaVersion": "1",
                        "kind": "knit.bundle",
                        "id": "elsewhere",
                        "title": "elsewhere",
                        "createdAt": "2026-01-01T00:00:00Z",
                        "updatedAt": "2026-01-01T00:00:00Z",
                        "repos": [
                            {"id": "backend", "path": "/tmp/backend", "baseBranch": "main"},
                            {"id": "frontend", "path": "/tmp/frontend", "baseBranch": "main"},
                        ],
                        "commitGroups": [],
                    },
                },
            }
        })
        .to_string(),
    )
    .unwrap();
    let base_url = spawn_fake_remote_bundle_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let first = knit_with_env(&workspace, ["sync", "pull", "--bundles"], &env);
    assert!(
        first.contains("skipped: repo frontend not cloned here"),
        "{first}"
    );
    assert!(first.contains("knit bundle pull elsewhere"), "{first}");
    assert_eq!(recorded_artifact_fetches(&fake_dir), vec!["rb-1"]);

    let second = knit_with_env(&workspace, ["sync", "pull", "--bundles"], &env);
    assert!(second.contains("knit bundle pull elsewhere"), "{second}");
    assert!(second.contains("unchanged"), "{second}");
    assert_eq!(
        recorded_artifact_fetches(&fake_dir),
        vec!["rb-1"],
        "the unchanged artifact must not be downloaded again"
    );
    assert!(!workspace
        .join(".knit/bundles/elsewhere.bundle.json")
        .exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_pull_by_name_extends_the_scope_view_with_what_it_cloned() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);
    scope_workspace(&workspace, &["backend"]);
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_api(&fake_dir, scoped_push_export(&root));
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    // Asking for this bundle by name is an explicit opt-in to its repos.
    let output = knit_with_env(&workspace, ["bundle", "pull", "elsewhere"], &env);
    assert!(
        output.contains("scope view scope extended with newrepo"),
        "{output}"
    );
    assert!(workspace.join("newrepo").exists());
    let views: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/views/demo.views.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        views["views"]["scope"]["include"],
        serde_json::json!(["backend", "newrepo"])
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_push_sweep_records_and_retains_the_hosted_bundle_url() {
    // Two open bundles from the workspace root: nothing resolves as the
    // active bundle, so `sync push --bundles` is the pure project-wide sweep.
    let (root, workspace, fake_dir) = force_push_scaffold(&["hosted url work", "second work"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    let hosted_url = "https://app.example.test/bundles/rb-hosted-url-work";
    fs::write(fake_dir.join("bundle-web-url"), format!("{hosted_url}\n")).unwrap();

    let pushed = knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    assert!(pushed.contains("pushed 2 bundle artifact(s)"), "{pushed}");
    let bundle_path = workspace.join(".knit/bundles/hosted-url-work.bundle.json");
    let bundle: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(
        bundle["syncTargets"][0]["webUrl"],
        serde_json::json!(hosted_url),
        "{bundle}"
    );
    // The swept sibling learned the same URL from the same server.
    let sibling: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/second-work.bundle.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        sibling["syncTargets"][0]["webUrl"],
        serde_json::json!(hosted_url),
        "{sibling}"
    );
    // The server owns the URL; the artifact does not repeat it.
    let body = last_artifact_body(&fake_dir, "hosted-url-work");
    assert!(body["payload"].get("syncTargets").is_none(), "{body}");

    // An older server that stops reporting a URL must not erase the known
    // one on the next sweep.
    fs::remove_file(fake_dir.join("bundle-web-url")).unwrap();
    knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    let bundle: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(
        bundle["syncTargets"][0]["webUrl"],
        serde_json::json!(hosted_url),
        "{bundle}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn branch_push_sync_records_the_hosted_bundle_url() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _collab) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let hosted_url = "https://app.example.test/bundles/rb-quick-fix";
    fs::write(fake_dir.join("bundle-web-url"), format!("{hosted_url}\n")).unwrap();

    knit(&workspace, ["bundle", "quick fix", "--repo", "backend"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    let output = knit_with_env(&workspace, ["push", "--set-upstream"], &env);
    assert!(output.contains("syncing quick-fix"), "{output}");

    let bundle: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/quick-fix.bundle.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        bundle["syncTargets"][0]["webUrl"],
        serde_json::json!(hosted_url),
        "{bundle}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_remote_ahead_pull_keeps_the_locally_cached_hosted_url() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/remote-made/backend");
    append_line(&feature.join("app.txt"), "work from another machine");
    knit(&workspace, ["commit", "--all", "-m", "Remote-machine work"]);
    // The feature branch is on origin, so the pull can refresh checkouts.
    git(&backend, ["push", "origin", "knit/remote-made"]);

    // The local artifact already reconciled with an older hosted server that
    // reported the canonical web URL; its ledger is behind the remote's.
    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let local: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();

    // The remote is a newer copy made before the URL existed: one extra node,
    // no syncTargets, and an export entry whose server never reports webUrl.
    let mut payload = local.clone();
    payload["syncTargets"] = serde_json::json!([]);
    payload["nodes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "node-extra",
            "type": "git.observed",
            "createdAt": "2026-06-01T00:00:00.000Z",
            "repoChanges": [],
        }));
    let fake_dir = root.join("fake-remote");
    fs::create_dir_all(&fake_dir).unwrap();
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-1",
                "slug": "remote-made",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "hash-new"},
            }],
            "historyEvents": [],
        }
    });
    fs::write(fake_dir.join("export.json"), export.to_string()).unwrap();
    fs::write(
        fake_dir.join("bundle-rb-1.json"),
        serde_json::json!({
            "data": {
                "id": "rb-1",
                "slug": "remote-made",
                "currentArtifact": {"artifactHash": "hash-new", "payload": payload},
            }
        })
        .to_string(),
    )
    .unwrap();

    let base_url = spawn_fake_remote_bundle_api(&fake_dir);
    // The local artifact's sync target carries the cached URL against this
    // exact hosted identity (remote name, bundle id, API URL).
    let mut local: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    local["syncTargets"] = serde_json::json!([{
        "remote": "hosted",
        "bundleId": "rb-1",
        "apiUrl": base_url,
        "artifactHash": "hash-old",
        "webUrl": "https://app.example.test/bundles/cached",
    }]);
    fs::write(
        &artifact_path,
        serde_json::to_string_pretty(&local).unwrap(),
    )
    .unwrap();
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["pull"], &env);
    assert!(output.contains("pulled hash-new"), "{output}");

    // The remote-ahead copy replaced the artifact without losing the cached
    // hosted URL, and the reconciliation hash moved to the remote's.
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    assert_eq!(
        saved["syncTargets"][0]["webUrl"],
        serde_json::json!("https://app.example.test/bundles/cached"),
        "{saved}"
    );
    assert_eq!(
        saved["syncTargets"][0]["artifactHash"],
        serde_json::json!("hash-new"),
        "{saved}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_repos_applies_adds_and_removals_together() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend", "oldrepo"]);

    let newrepo = root.join("newrepo");
    init_repo(&newrepo, "newrepo");

    let export = membership_export(
        serde_json::json!([
            {"id": "backend", "path": "", "remote": root.join("backend").to_str().unwrap(), "baseBranch": "main"},
            {"id": "newrepo", "path": "", "remote": newrepo.to_str().unwrap(), "baseBranch": "main"},
        ]),
        serde_json::json!([
            {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            {"localId": "newrepo", "name": "newrepo", "remoteUrl": newrepo.to_str().unwrap(), "defaultBranch": "main", "visibility": "public", "metadata": {}},
        ]),
        0,
    );
    let base_url = spawn_fake_remote_with_body(export);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let output = knit_with_env(&workspace, ["sync", "pull", "--bundles", "--repos"], &env);
    assert!(
        output.contains("syncing membership from remote (+1 / -1)"),
        "{output}"
    );
    assert!(output.contains("added"), "{output}");
    assert!(output.contains("newrepo"), "{output}");
    assert!(output.contains("removed"), "{output}");
    assert!(output.contains("oldrepo"), "{output}");

    let mut ids = project_repo_ids(&workspace);
    ids.sort();
    assert_eq!(ids, vec!["backend", "newrepo"]);
    assert!(workspace.join("newrepo").join("app.txt").exists());
    // The removed repo's checkout on disk is left alone.
    assert!(root.join("oldrepo").join("app.txt").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_default_preserves_membership_and_reports_missing_checkouts() {
    for flags in [
        vec![],
        vec!["--all"],
        vec!["--bundles"],
        vec!["--artifacts-only", "--bundles"],
        vec!["--history"],
        vec!["--views"],
        vec!["--plans"],
        vec!["--architecture"],
        vec!["--kg"],
        vec!["--history", "--views"],
    ] {
        let root = unique_temp_dir();
        let workspace = reconcile_scaffold(&root, &["backend", "oldrepo", "missing"]);
        fs::remove_dir_all(root.join("missing")).unwrap();
        let newrepo = root.join("newrepo-origin");
        init_repo(&newrepo, "newrepo");
        let export = membership_export(
            serde_json::json!([
                {"id": "backend", "path": "", "baseBranch": "main"},
                {"id": "missing", "path": "", "baseBranch": "main"},
                {"id": "newrepo", "path": "", "remote": newrepo, "baseBranch": "main"}
            ]),
            serde_json::json!([]),
            0,
        );
        let (base_url, exports) = spawn_membership_sync_remote(export);
        knit(&workspace, ["remote", "add", "hosted", &base_url]);
        let before = fs::read(workspace.join(".knit/projects/demo.project.json")).unwrap();
        knit(&workspace, ["view", "save", "core", "--exclude", "oldrepo"]);
        let views_path = workspace.join(".knit/views/demo.views.json");
        let views_before = fs::read(&views_path).unwrap();
        let bundles_only = flags == vec!["--bundles"];
        let mut args = vec!["sync", "pull"];
        args.extend(flags);
        let output = knit_with_env(&workspace, args, &[("KNIT_REMOTE_TOKEN", "test-token")]);
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            output.matches("Remote project lists").count(),
            1,
            "{output}"
        );
        assert!(output.contains("2 repo(s) not set up here (missing, newrepo) and 1 local repo(s) it no longer lists (oldrepo). Run `knit sync pull --repos` to apply."), "{output}");
        assert_eq!(
            before,
            fs::read(workspace.join(".knit/projects/demo.project.json")).unwrap()
        );
        if bundles_only {
            assert_eq!(
                views_before,
                fs::read(&views_path).unwrap(),
                "saved views were pruned"
            );
        }
        assert!(!workspace.join("newrepo").exists());
        assert!(!root.join("missing").exists());
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn push_no_history_still_pushes_branches_and_artifacts() {
    let root = unique_temp_dir();
    let (origin, backend, _) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "sample work", "--repo", "backend"]);
    let fake_dir = root.join("fake-remote");
    let url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &url]);
    let output = knit_with_env(
        &workspace,
        ["push", "--no-history"],
        &[("KNIT_REMOTE_TOKEN", "owner-token")],
    );
    assert!(output.contains("Artifact:"), "{output}");
    assert!(!output.contains("syncing history"), "{output}");
    assert!(common::recorded_history_pushes(&fake_dir).is_empty());
    assert!(!git(&origin, ["rev-parse", "refs/heads/knit/sample-work"]).is_empty());
    let output = knit_with_env(
        &workspace,
        ["push"],
        &[("KNIT_REMOTE_TOKEN", "owner-token")],
    );
    let pushes = common::recorded_history_pushes(&fake_dir);
    assert_eq!(pushes.len(), 1);
    assert!(
        output.contains(&format!(
            "syncing history to hosted: {} event(s) in 1 request(s)…",
            pushes[0].len()
        )),
        "{output}"
    );
    assert!(
        output.contains(&format!("{} new event(s) synced", pushes[0].len())),
        "{output}"
    );
    let unchanged = knit_with_env(
        &workspace,
        ["push"],
        &[("KNIT_REMOTE_TOKEN", "owner-token")],
    );
    assert!(!unchanged.contains("syncing history to"), "{unchanged}");
    assert!(!unchanged.contains("event(s) synced"), "{unchanged}");
    assert_eq!(common::recorded_history_pushes(&fake_dir).len(), 1);
    fs::remove_dir_all(root).unwrap();
}

fn spawn_membership_sync_remote(
    export: String,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let (url, exports, _) = spawn_membership_sync_remote_with_failure(export, 200, None);
    (url, exports)
}

type MembershipSyncRequests = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

fn spawn_membership_sync_remote_with_failure(
    export: String,
    export_status: u16,
    failed_path: Option<&'static str>,
) -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    MembershipSyncRequests,
) {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let exports = Arc::new(AtomicUsize::new(0));
    let count = exports.clone();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded_requests = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
            }
            recorded_requests.lock().unwrap().push(request.clone());
            let (status, body) = if failed_path.is_some_and(|path| request.contains(path)) {
                (403, r#"{"errors":{"detail":"artifact unavailable"}}"#)
            } else if request.contains("/export") {
                count.fetch_add(1, Ordering::SeqCst);
                (export_status, export.as_str())
            } else if request.contains("/history-events") {
                (200, r#"{"data":[]}"#)
            } else if request.contains("/landing-artifacts") {
                (200, r#"{"data":{"plans":[],"runs":[]}}"#)
            } else if request.contains("/landing-recipes") {
                (
                    200,
                    r#"{"data":{"landing":{},"hash":"44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"}}"#,
                )
            } else if request.contains("/view ") {
                (200, r#"{"data":{"views":{}}}"#)
            } else {
                (404, r#"{"errors":{"detail":"not available"}}"#)
            };
            write!(stream, "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    (url, exports, requests)
}

#[test]
fn sync_pull_summary_handles_incomplete_and_legacy_membership() {
    for legacy in [false, true] {
        let root = unique_temp_dir();
        let workspace = reconcile_scaffold(&root, &["backend", "legacy", "worker"]);
        fs::remove_dir_all(root.join("worker")).unwrap();
        let mut export: serde_json::Value = serde_json::from_str(&membership_export(
            serde_json::json!([
                {"id": "worker", "path": "", "baseBranch": "main"},
                {"id": "backend", "path": "", "baseBranch": "main"},
                {"id": "api", "path": "", "baseBranch": "main"}
            ]),
            serde_json::json!([]),
            1,
        ))
        .unwrap();
        if legacy {
            export["data"]
                .as_object_mut()
                .unwrap()
                .remove("knitProject");
        }
        let (url, _) = spawn_membership_sync_remote(export.to_string());
        knit(&workspace, ["remote", "add", "hosted", &url]);
        let output = knit_with_env(
            &workspace,
            ["sync", "pull", "--bundles"],
            &[("KNIT_REMOTE_TOKEN", "test-token")],
        );
        let expected = if legacy {
            "Local project lists 1 repo(s) not set up here (worker). Run `knit sync pull --repos` to apply."
        } else {
            "Remote project lists 2 repo(s) not set up here (api, worker). Run `knit sync pull --repos` to apply."
        };
        assert_eq!(output.matches(expected).count(), 1, "{output}");
        assert!(!output.contains("no longer lists"), "{output}");
        assert_eq!(
            project_repo_ids(&workspace),
            vec!["backend", "legacy", "worker"]
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn sync_pull_views_with_repos_does_not_import_export_history() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend"]);
    let mut export: serde_json::Value = serde_json::from_str(&membership_export(
        serde_json::json!([{"id":"backend", "path":"", "baseBranch":"main"}]),
        serde_json::json!([]),
        0,
    ))
    .unwrap();
    export["data"]["historyEvents"] = serde_json::json!([{
        "schemaVersion":"knit.history.event.v1", "eventId":"export-only-event",
        "projectId":"demo", "kind":"bundle_created", "recordedAt":"2026-01-01T00:00:00Z",
        "recordedBy":"synthetic"
    }]);
    let (url, exports) = spawn_membership_sync_remote(export.to_string());
    knit(&workspace, ["remote", "add", "hosted", &url]);
    let history = workspace.join(".knit/history/demo.history.jsonl");
    let before = fs::read(&history).unwrap_or_default();
    for flags in [
        vec!["--views", "--repos"],
        vec!["--views"],
        vec!["--history"],
        vec!["--plans"],
        vec!["--architecture"],
        vec!["--kg"],
    ] {
        let mut args = vec!["sync", "pull"];
        args.extend(flags);
        knit_with_env(&workspace, args, &[("KNIT_REMOTE_TOKEN", "test-token")]);
        assert_eq!(before, fs::read(&history).unwrap_or_default());
    }
    assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 6);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_restored_checkout_invalidates_skipped_artifact_cache() {
    let root = unique_temp_dir();
    let workspace = reconcile_scaffold(&root, &["backend", "frontend"]);
    fs::rename(root.join("frontend"), root.join("frontend-parked")).unwrap();
    let fake_dir = root.join("fake-remote");
    fs::create_dir_all(&fake_dir).unwrap();

    // Slim export: the artifact has to be fetched to learn which repos the
    // bundle touches — exactly once.
    let export = serde_json::json!({
        "data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [
                {"localId": "backend", "name": "backend", "remoteUrl": root.join("backend").to_str().unwrap(), "metadata": {}},
            ],
            "bundles": [{
                "id": "rb-1",
                "slug": "elsewhere",
                "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "h1", "sizeBytes": 42},
            }],
            "historyEvents": [],
        }
    });
    fs::write(fake_dir.join("export.json"), export.to_string()).unwrap();
    fs::write(
        fake_dir.join("bundle-rb-1.json"),
        serde_json::json!({
            "data": {
                "id": "rb-1",
                "slug": "elsewhere",
                "currentArtifact": {
                    "artifactHash": "h1",
                    "payload": {
                        "schemaVersion": "1",
                        "kind": "knit.bundle",
                        "id": "elsewhere",
                        "title": "elsewhere",
                        "createdAt": "2026-01-01T00:00:00Z",
                        "updatedAt": "2026-01-01T00:00:00Z",
                        "repos": [
                            {"id": "backend", "path": "/tmp/backend", "baseBranch": "main"},
                            {"id": "frontend", "path": "/tmp/frontend", "baseBranch": "main"},
                        ],
                        "commitGroups": [],
                    },
                },
            }
        })
        .to_string(),
    )
    .unwrap();
    let base_url = spawn_fake_remote_bundle_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let first = knit_with_env(&workspace, ["sync", "pull", "--bundles"], &env);
    assert!(
        first.contains("skipped: repo frontend not cloned here"),
        "{first}"
    );
    assert!(first.contains("knit bundle pull elsewhere"), "{first}");
    assert_eq!(recorded_artifact_fetches(&fake_dir), vec!["rb-1"]);

    let second = knit_with_env(&workspace, ["sync", "pull", "--bundles"], &env);
    assert!(second.contains("knit bundle pull elsewhere"), "{second}");
    assert!(second.contains("unchanged"), "{second}");
    assert_eq!(
        recorded_artifact_fetches(&fake_dir),
        vec!["rb-1"],
        "the unchanged artifact must not be downloaded again"
    );
    assert!(!workspace
        .join(".knit/bundles/elsewhere.bundle.json")
        .exists());

    // Hash-only caches from earlier versions upgrade on the next pull.
    fs::write(
        workspace.join(".knit/sync-skipped.json"),
        r#"{"elsewhere":"h1"}"#,
    )
    .unwrap();
    let legacy = knit_with_env(&workspace, ["sync", "pull", "--bundles"], &env);
    assert!(legacy.contains("knit bundle pull elsewhere"), "{legacy}");
    assert_eq!(recorded_artifact_fetches(&fake_dir), vec!["rb-1", "rb-1"]);
    let cache: serde_json::Value =
        serde_json::from_slice(&fs::read(workspace.join(".knit/sync-skipped.json")).unwrap())
            .unwrap();
    assert_eq!(
        cache["elsewhere"]["missing_repos"],
        serde_json::json!(["frontend"])
    );

    // A manually restored checkout must unblock an unchanged remote artifact.
    fs::rename(root.join("frontend-parked"), root.join("frontend")).unwrap();
    let restored = knit_with_env(&workspace, ["sync", "pull", "--bundles"], &env);
    assert!(!restored.contains("skipped:"), "{restored}");
    assert_eq!(
        recorded_artifact_fetches(&fake_dir),
        vec!["rb-1", "rb-1", "rb-1"]
    );
    assert!(workspace
        .join(".knit/bundles/elsewhere.bundle.json")
        .exists());
    assert!(!workspace.join(".knit/sync-skipped.json").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_narrow_artifacts_succeed_when_membership_export_is_unavailable() {
    for flags in [
        vec!["--history"],
        vec!["--views"],
        vec!["--plans"],
        vec!["--history", "--views", "--plans"],
    ] {
        let root = unique_temp_dir();
        let workspace = reconcile_scaffold(&root, &["backend"]);
        let (url, exports, requests) = spawn_membership_sync_remote_with_failure(
            r#"{"errors":{"detail":"export unavailable"}}"#.to_string(),
            403,
            None,
        );
        knit(&workspace, ["remote", "add", "hosted", &url]);
        let mut args = vec!["sync", "pull"];
        args.extend(flags.iter().copied());
        let output = knit_with_env(&workspace, args, &[("KNIT_REMOTE_TOKEN", "test-token")]);
        assert_eq!(exports.load(std::sync::atomic::Ordering::SeqCst), 1);
        let requests = requests.lock().unwrap();
        for (flag, endpoint, success) in [
            ("--history", "/history-events", Some("pulled history")),
            ("--views", "/view ", Some("pulled views")),
            ("--plans", "/landing-artifacts", None),
        ] {
            assert_eq!(
                requests.iter().any(|request| request.contains(endpoint)),
                flags.contains(&flag),
                "{flags:?}: {requests:?}"
            );
            if flags.contains(&flag) {
                if let Some(success) = success {
                    assert!(output.contains(success), "{output}");
                }
            }
        }
        if flags.contains(&"--plans") {
            assert!(
                requests
                    .iter()
                    .any(|request| request.contains("/landing-recipes")),
                "{requests:?}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn sync_pull_required_export_and_requested_artifact_failures_remain_fatal() {
    for (flags, failed_path, expected) in [
        (vec!["--bundles"], None, "bundles:"),
        (vec!["--history", "--repos"], None, "bundles:"),
        (vec!["--views", "--repos"], None, "bundles:"),
        (vec!["--plans", "--repos"], None, "bundles:"),
        (vec!["--history"], Some("/history-events"), "history:"),
        (vec!["--views"], Some("/view "), "views:"),
        (
            vec!["--plans"],
            Some("/landing-artifacts"),
            "landing plans:",
        ),
    ] {
        let root = unique_temp_dir();
        let workspace = reconcile_scaffold(&root, &["backend"]);
        let (url, _, requests) = spawn_membership_sync_remote_with_failure(
            r#"{"errors":{"detail":"export unavailable"}}"#.to_string(),
            403,
            failed_path,
        );
        knit(&workspace, ["remote", "add", "hosted", &url]);
        let mut args = vec!["sync", "pull"];
        args.extend(flags);
        let output = knit_fails_with_env(&workspace, args, &[("KNIT_REMOTE_TOKEN", "test-token")]);
        assert!(
            output.contains("Sync pull failed for 1 target(s)"),
            "{output}"
        );
        assert!(output.contains(expected), "{output}");
        if let Some(path) = failed_path {
            assert!(requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.contains(path)));
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn sync_pull_scoped_summary_ignores_omissions_but_reports_checkout_and_removal() {
    for view_kind in ["personal", "template", "missing"] {
        for damaged in [false, true] {
            let root = unique_temp_dir();
            let repos = if damaged {
                vec!["backend", "oldrepo"]
            } else {
                vec!["backend"]
            };
            let workspace = reconcile_scaffold(&root, &repos);
            scope_workspace(&workspace, &["backend"]);
            let views_path = workspace.join(".knit/views/demo.views.json");
            let mut views: serde_json::Value =
                serde_json::from_slice(&fs::read(&views_path).unwrap()).unwrap();
            if view_kind != "personal" {
                let scope = views["views"]
                    .as_object_mut()
                    .unwrap()
                    .remove("scope")
                    .unwrap();
                if view_kind == "template" {
                    views["templates"] = serde_json::json!({"scope": scope});
                }
                fs::write(&views_path, serde_json::to_vec_pretty(&views).unwrap()).unwrap();
            }
            if damaged {
                fs::remove_dir_all(root.join("backend")).unwrap();
            }
            let export = membership_export(
                serde_json::json!([
                    {"id":"backend", "path":"", "baseBranch":"main"},
                    {"id":"frontend", "path":"", "baseBranch":"main"}
                ]),
                serde_json::json!([]),
                0,
            );
            let (url, _) = spawn_membership_sync_remote(export);
            knit(&workspace, ["remote", "add", "hosted", &url]);
            let before = fs::read(workspace.join(".knit/projects/demo.project.json")).unwrap();
            let output = knit_with_env(
                &workspace,
                ["sync", "pull", "--bundles"],
                &[("KNIT_REMOTE_TOKEN", "test-token")],
            );
            assert!(!output.contains("frontend"), "{view_kind}: {output}");
            assert!(!output.contains("scope view"), "{view_kind}: {output}");
            if damaged {
                assert!(output.contains("1 repo(s) not set up here (backend) and 1 local repo(s) it no longer lists (oldrepo). Run `knit sync pull --repos` to apply."), "{view_kind}: {output}");
            } else {
                assert!(!output.contains("--repos"), "{view_kind}: {output}");
                assert!(
                    !output.contains("Remote project lists"),
                    "{view_kind}: {output}"
                );
            }
            assert_eq!(
                before,
                fs::read(workspace.join(".knit/projects/demo.project.json")).unwrap()
            );
            fs::remove_dir_all(root).unwrap();
        }
    }
}

#[test]
fn sync_push_history_retries_tail_after_rejected_batch() {
    assert_history_batch_retry("rejected", 2000);
}

#[test]
fn sync_push_history_retries_tail_after_http_failure() {
    assert_history_batch_retry("http", 2000);
}

#[test]
fn sync_push_history_rejected_batch_stops_unattempted_groups() {
    assert_history_batch_retry("rejected", 3000);
}

fn assert_history_batch_retry(failure: &str, event_count: usize) {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    let history_dir = workspace.join(".knit/history");
    fs::create_dir_all(&history_dir).unwrap();
    let events: Vec<serde_json::Value> = (0..event_count)
        .map(|i| {
            serde_json::json!({
                "schemaVersion": "knit.history.event.v1",
                "eventId": format!("e{i:04}"), "projectId": "demo", "kind": "test",
                "recordedAt": "2026-01-01T00:00:00Z", "recordedBy": "synthetic"
            })
        })
        .collect();
    let ledger = events
        .iter()
        .map(|event| format!("{event}\n"))
        .collect::<String>();
    fs::write(history_dir.join("demo.history.jsonl"), ledger).unwrap();
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    fs::write(
        fake_dir.join("history-batches.json"),
        serde_json::json!({
            "e0000": {"delayMs": 150},
            "e0500": {"delayMs": 10, "failure": failure},
            "e1000": {"delayMs": 40},
            "e1500": {"delayMs": 60}
        })
        .to_string(),
    )
    .unwrap();
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "synthetic-token")];
    let args = ["sync", "push", "--history", "--remote", "hosted"];
    let first = knit_fails_with_env(&workspace, args, &env);
    let batch_count = event_count / 500;
    let rejected = usize::from(failure == "rejected");
    assert!(first.contains("incomplete history sync"), "{first}");
    assert!(
        first.contains(&format!("{rejected} event(s) rejected")),
        "{first}"
    );
    assert!(
        first.contains(&format!("{} event(s) unattempted", event_count - 2000)),
        "{first}"
    );
    assert!(!first.contains("pushed history"), "{first}");
    if failure == "http" {
        assert!(first.contains("synthetic batch failure"), "{first}");
    }
    assert!(
        first.contains(&format!(
            "syncing history to hosted: {event_count} event(s) in {batch_count} request(s)"
        )),
        "{first}"
    );
    assert!(
        first.contains(&format!("4/{batch_count} request(s) completed")),
        "{first}"
    );
    let pushes = recorded_history_pushes(&fake_dir);
    assert_eq!(pushes.len(), 4);
    assert!(pushes.iter().all(|batch| batch.len() == 500));
    let mut attempted: Vec<String> = pushes.iter().flatten().cloned().collect();
    attempted.sort();
    assert_eq!(
        attempted,
        (0..2000).map(|i| format!("e{i:04}")).collect::<Vec<_>>()
    );
    let cursor_path = history_dir.join("demo.history-sync.json");
    let cursor: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cursor_path).unwrap()).unwrap();
    assert_eq!(cursor["hosted"]["eventCount"], 500);
    assert!(cursor["hosted"]["fingerprint"]
        .as_str()
        .unwrap()
        .starts_with("fnv1a64:"));

    fs::remove_file(fake_dir.join("history-batches.json")).unwrap();
    let retry = knit_with_env(&workspace, args, &env);
    assert!(
        retry.contains(&format!(
            "{} event(s) in {} request(s)",
            event_count - 500,
            batch_count - 1
        )),
        "{retry}"
    );
    assert!(
        retry.contains(&format!("{} new event(s)", event_count - 500)),
        "{retry}"
    );
    let pushes = recorded_history_pushes(&fake_dir);
    assert_eq!(pushes.len(), 4 + batch_count - 1);
    let mut retried: Vec<String> = pushes[4..].iter().flatten().cloned().collect();
    retried.sort();
    assert_eq!(
        retried,
        (500..event_count)
            .map(|i| format!("e{i:04}"))
            .collect::<Vec<_>>()
    );
    let cursor: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cursor_path).unwrap()).unwrap();
    assert_eq!(cursor["hosted"]["eventCount"], event_count);
    knit_with_env(&workspace, args, &env);
    assert_eq!(
        recorded_history_pushes(&fake_dir).len(),
        4 + batch_count - 1
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_pull_by_name_records_equal_and_local_ahead_leases_for_next_push() {
    for local_ahead in [false, true] {
        let root = unique_temp_dir();
        let (_origin, backend, _collaborator) = init_remote_repo(&root, "backend");
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        knit(&workspace, ["init", "demo"]);
        knit(
            &workspace,
            ["project", "add", "backend", backend.to_str().unwrap()],
        );
        knit(&workspace, ["bundle", "lease work", "--repo", "backend"]);
        git(&backend, ["push", "origin", "knit/lease-work"]);
        let fake_dir = root.join("fake-remote");
        let base_url = spawn_fake_remote_push_api(&fake_dir);
        knit(&workspace, ["remote", "add", "hosted", &base_url]);
        let path = workspace.join(".knit/bundles/lease-work.bundle.json");
        let read_local =
            || -> serde_json::Value { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() };
        let payload = read_local();
        fs::write(fake_dir.join("export.json"), serde_json::json!({
            "data": {
                "project": {"slug": "demo"}, "knitProject": null, "repositories": [],
                "bundles": [{"id": "rb-lease-work", "slug": "lease-work", "lifecycleState": "open",
                    "currentArtifact": {"artifactHash": "downloaded-hash", "payload": payload}}],
                "historyEvents": []
            }
        }).to_string()).unwrap();
        seed_artifact_lease(&workspace, "lease-work", "stale-hash");
        if local_ahead {
            let mut local = read_local();
            local["nodes"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "id": "local-only", "type": "checkpoint", "createdAt": "2099-01-01T00:00:00Z"
                }));
            fs::write(&path, serde_json::to_vec_pretty(&local).unwrap()).unwrap();
        }
        let nodes_before = read_local()["nodes"].clone();
        let env = [("KNIT_REMOTE_TOKEN", "test-token")];
        let report = knit_with_env(&workspace, ["bundle", "pull", "lease-work"], &env);
        let status = if local_ahead {
            "local ahead of remote"
        } else {
            "up to date"
        };
        assert!(report.contains(status), "{report}");
        let pulled = read_local();
        assert_eq!(pulled["syncTargets"][0]["artifactHash"], "downloaded-hash");
        assert_eq!(pulled["nodes"], nodes_before);
        fs::write(
            fake_dir.join("current-artifact-hash"),
            "unrelated-index-hash",
        )
        .unwrap();
        fs::write(
            fake_dir.join("post-current-artifact-hash"),
            "downloaded-hash",
        )
        .unwrap();
        knit_with_env(
            &workspace,
            ["sync", "push", "--bundles", "--force-with-lease"],
            &env,
        );
        assert_eq!(
            last_artifact_body(&fake_dir, "lease-work")["expectedArtifactHash"],
            "downloaded-hash"
        );
        assert_eq!(read_local()["syncTargets"][0]["artifactHash"], "fakehash");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn scoped_history_retry_preserves_all_project_cursors() {
    for existing_cursor in [false, true] {
        let root = unique_temp_dir();
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        knit(&workspace, ["init", "demo"]);
        knit(&workspace, ["bundle", "selected"]);
        let history_dir = workspace.join(".knit/history");
        fs::create_dir_all(&history_dir).unwrap();
        let ledger = (0..2000)
            .map(|i| {
                format!(
                    "{}\n",
                    serde_json::json!({
                        "schemaVersion": "knit.history.event.v1",
                        "eventId": format!("e{i:04}"), "projectId": "demo",
                        "bundleId": "selected", "kind": "test",
                        "recordedAt": "2026-01-01T00:00:00Z", "recordedBy": "synthetic"
                    })
                )
            })
            .collect::<String>();
        fs::write(history_dir.join("demo.history.jsonl"), ledger).unwrap();
        let cursor = history_dir.join("demo.history-sync.json");
        let saved = br#"{"hosted":{"eventCount":17,"fingerprint":"synthetic"},"mirror":{"eventCount":9,"fingerprint":"other"}}"#;
        if existing_cursor {
            fs::write(&cursor, saved).unwrap();
        }
        let fake_dir = root.join("fake-remote");
        let url = spawn_fake_remote_push_api(&fake_dir);
        knit(&workspace, ["remote", "add", "hosted", &url]);
        fs::write(
            fake_dir.join("history-batches.json"),
            serde_json::json!({
                "e0000": {"delayMs": 10},
                "e0500": {"delayMs": 50, "failure": "http"}
            })
            .to_string(),
        )
        .unwrap();
        let args = [
            "--bundle",
            "selected",
            "sync",
            "push",
            "--history",
            "--remote",
            "hosted",
        ];
        let env = [("KNIT_REMOTE_TOKEN", "synthetic-token")];
        let failed = knit_fails_with_env(&workspace, args, &env);
        assert!(failed.contains("incomplete history sync"), "{failed}");
        let assert_cursor = || {
            if existing_cursor {
                assert_eq!(fs::read(&cursor).unwrap(), saved);
            } else {
                assert!(!cursor.exists(), "scoped upload created a project cursor");
            }
        };
        assert_cursor();
        let first_count = recorded_history_pushes(&fake_dir).len();
        fs::remove_file(fake_dir.join("history-batches.json")).unwrap();
        knit_with_env(&workspace, args, &env);
        assert_cursor();
        let pushes = recorded_history_pushes(&fake_dir);
        let retried = pushes[first_count..].iter().flatten().collect::<Vec<_>>();
        for i in 0..2000 {
            assert!(
                retried.contains(&&format!("e{i:04}")),
                "scoped retry skipped {i}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}

/// Source checkouts the workspace base reports as behind their base: each
/// line says what brings that checkout up to date, nothing is fetched or
/// moved, the lines survive a root `knit status` that refuses to pick a
/// bundle, and `--json` keeps them out of the document.
#[test]
fn root_status_names_how_to_update_each_stale_source_checkout() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    let mut repos = Vec::new();
    for label in ["backend", "frontend", "worker"] {
        let (_remote, local, collaborator) = init_remote_repo(&root, label);
        knit(
            &workspace,
            ["project", "add", label, local.to_str().unwrap()],
        );
        repos.push((local, collaborator));
    }
    knit(&workspace, ["bundle", "first"]);
    knit(&workspace, ["bundle", "second"]);

    let push_base = |collaborator: &Path, line: &str| {
        append_line(&collaborator.join("app.txt"), line);
        git(collaborator, ["commit", "-am", line]);
        git(collaborator, ["push", "origin", "main"]);
    };
    for (local, collaborator) in &repos {
        push_base(collaborator, "landed elsewhere");
        git(local, ["fetch", "origin", "main"]);
    }
    let (backend, backend_collaborator) = &repos[0];
    let (frontend, _) = &repos[1];
    let (worker, _) = &repos[2];
    append_line(&backend.join("app.txt"), "uncommitted local edit");
    git(frontend, ["checkout", "-b", "topic"]);
    fs::write(worker.join("notes.txt"), "local commit\n").unwrap();
    git(worker, ["add", "notes.txt"]);
    git(worker, ["commit", "-m", "Local commit"]);
    // Never fetched here, so it is not counted: the report is as of the last fetch.
    push_base(backend_collaborator, "not fetched yet");

    let heads_before: Vec<_> = repos
        .iter()
        .map(|(local, _)| {
            (
                git(local, ["rev-parse", "HEAD"]),
                git(local, ["rev-parse", "refs/remotes/origin/main"]),
            )
        })
        .collect();

    let refused = knit_fails(&workspace, ["status"]);
    assert!(refused.contains("open bundles"), "{refused}");
    assert!(
        refused.contains("Source checkouts behind their base:"),
        "{refused}"
    );
    assert!(
        refused.contains("backend: source checkout is on main, 1 commit behind origin/main as of the last fetch, and has uncommitted changes; commit or stash them, then run `knit pull --current`."),
        "{refused}"
    );
    assert!(
        refused.contains("frontend: source checkout is on topic, 1 commit behind origin/main as of the last fetch; Knit leaves it there. Switch it to main and run `knit pull --current`"),
        "{refused}"
    );
    assert!(
        refused.contains("worker: source checkout is on main, 1 commit behind origin/main as of the last fetch, with 1 commit of its own; run `knit pull --current --rebase`"),
        "{refused}"
    );

    let workspace_status = knit(&workspace, ["workspace", "status"]);
    assert_eq!(
        workspace_status
            .matches("stale: source checkout is")
            .count(),
        3,
        "{workspace_status}"
    );

    let (stdout, stderr, ok) =
        knit_split_output(&workspace, &["--bundle", "first", "status", "--json"], &[]);
    assert!(ok, "{stdout}{stderr}");
    let document: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(document["bundle"], "first");
    assert!(
        stderr.contains("Source checkouts behind their base:"),
        "{stderr}"
    );

    // Inspection fetched nothing and moved nothing.
    for ((local, _), before) in repos.iter().zip(&heads_before) {
        assert_eq!(&git(local, ["rev-parse", "HEAD"]), &before.0);
        assert_eq!(
            &git(local, ["rev-parse", "refs/remotes/origin/main"]),
            &before.1
        );
    }
    assert!(git(backend, ["status", "--porcelain"]).contains(" M app.txt"));
    assert_eq!(git(frontend, ["branch", "--show-current"]).trim(), "topic");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_sweep_keeps_a_commit_made_while_its_artifact_is_uploading() {
    let (root, workspace, fake_dir) = force_push_scaffold(&["held work", "other work"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    fs::write(fake_dir.join("hold-artifact-held-work"), "").unwrap();

    let sweep = knit_command(&workspace, ["sync", "push", "--bundles"], &env)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_path(&fake_dir.join("held-artifact-held-work"));

    let checkout = workspace.join(".knit/worktrees/held-work/backend");
    append_line(&checkout.join("app.txt"), "work during sync");
    knit(&checkout, ["commit", "--all", "-m", "Work during sync"]);
    fs::write(fake_dir.join("release-artifact-held-work"), "").unwrap();

    let output = sweep.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    let bundle: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/held-work.bundle.json")).unwrap(),
    )
    .unwrap();
    let groups = bundle["commitGroups"].as_array().unwrap();
    assert!(
        groups
            .iter()
            .any(|group| group["message"] == "Work during sync"),
        "the sweep erased the commit made during its upload: {bundle:#}"
    );
    assert_eq!(bundle["syncTargets"][0]["bundleId"], "rb-held-work");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_sweep_skips_a_bundle_another_command_holds() {
    let (root, workspace, fake_dir) = force_push_scaffold(&["busy work", "free work"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    let held = hold_knit_lock(&workspace.join(".knit/locks/busy-work.lock"));

    let output = knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);
    drop(held);
    assert!(output.contains("busy-work"), "{output}");
    assert!(output.contains("busy, skipped"), "{output}");
    assert!(
        output.contains("pushed 1 bundle artifact(s), 0 unchanged, 1 skipped busy, 0 failed"),
        "{output}"
    );
    assert!(!fake_dir.join("artifact-busy-work.states").exists());
    assert!(fake_dir.join("artifact-free-work.states").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_pull_sweep_goes_on_past_a_bundle_it_cannot_fetch() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "remote made", "--repo", "backend"]);
    let artifact_path = workspace.join(".knit/bundles/remote-made.bundle.json");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    fs::remove_file(&artifact_path).unwrap();
    fs::remove_dir_all(workspace.join(".knit/worktrees/remote-made")).unwrap();

    let fake_dir = root.join("fake-remote");
    fs::create_dir_all(&fake_dir).unwrap();
    let mut records = Vec::new();
    for index in 1..=3 {
        let slug = format!("bundle-{index}");
        records.push(serde_json::json!({
            "id": format!("rb-{index}"), "slug": slug, "lifecycleState": "open",
            "currentArtifact": {"artifactHash": format!("hash-{index}"), "sizeBytes": 42},
        }));
        if index == 2 {
            continue;
        }
        let mut staged = payload.clone();
        staged["id"] = serde_json::json!(slug);
        fs::write(
            fake_dir.join(format!("bundle-rb-{index}.json")),
            serde_json::json!({"data": {
                "id": format!("rb-{index}"), "slug": slug,
                "currentArtifact": {"artifactHash": format!("hash-{index}"), "payload": staged},
            }})
            .to_string(),
        )
        .unwrap();
    }
    fs::write(
        fake_dir.join("export.json"),
        serde_json::json!({"data": {
            "project": {"slug": "demo"}, "knitProject": null, "repositories": [],
            "bundles": records, "historyEvents": [],
        }})
        .to_string(),
    )
    .unwrap();
    let base_url = spawn_fake_remote_bundle_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);

    let output = expect_failure(knit_command(
        &workspace,
        ["sync", "pull", "--bundles", "--remote", "hosted"],
        &[("KNIT_REMOTE_TOKEN", "test-token")],
    ));
    assert!(
        workspace
            .join(".knit/bundles/bundle-1.bundle.json")
            .exists(),
        "{output}"
    );
    assert!(
        workspace
            .join(".knit/bundles/bundle-3.bundle.json")
            .exists(),
        "{output}"
    );
    assert!(
        !workspace
            .join(".knit/bundles/bundle-2.bundle.json")
            .exists(),
        "{output}"
    );
    assert!(
        output.contains("1 bundle(s) could not be pulled from hosted"),
        "{output}"
    );
    assert!(
        output.contains("bundle-2: failed to fetch bundle"),
        "{output}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn push_exits_non_zero_when_the_artifact_is_refused_after_the_branches_moved() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "stub", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    knit(&workspace, ["bundle", "refused copy", "--repo", "backend"]);
    let feature = workspace.join(".knit/worktrees/refused-copy/backend");
    append_line(&feature.join("app.txt"), "pushed work");
    knit(&workspace, ["commit", "--all", "-m", "Pushed work"]);
    fs::write(fake_dir.join("fail-artifact-refused-copy"), "422").unwrap();

    let push = expect_failure(knit_command(&workspace, ["push"], &env));
    assert!(
        push.contains("branches pushed; bundle not synced to stub: Sync remote returned HTTP 422"),
        "{push}"
    );
    assert!(
        push.contains(
            "Run `knit push` again, or `knit sync push --bundles --bundle refused-copy`."
        ),
        "{push}"
    );
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/knit/refused-copy"]),
        git(&feature, ["rev-parse", "HEAD"])
    );

    let skipped = knit_with_env(&workspace, ["push", "--no-remote"], &env);
    assert!(!skipped.contains("not synced"), "{skipped}");

    fs::remove_file(fake_dir.join("fail-artifact-refused-copy")).unwrap();
    knit_with_env(&workspace, ["push"], &env);

    fs::remove_dir_all(root).unwrap();
}

/// `git` first on PATH that logs each invocation's arguments to `log`.
#[cfg(unix)]
fn logging_git(dir: &Path, log: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let real = run({
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "command -v git"]);
        command
    });
    fs::create_dir_all(dir).unwrap();
    let wrapper = dir.join("git");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexec {} \"$@\"\n",
            shell_quote(log.to_str().unwrap()),
            shell_quote(real.trim())
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&path)))
        .unwrap()
        .into_string()
        .unwrap()
}

#[cfg(unix)]
fn network_git_calls(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| {
            line.split_whitespace()
                .take(4)
                .any(|word| matches!(word, "ls-remote" | "fetch" | "push" | "clone"))
        })
        .map(str::to_string)
        .collect()
}

#[cfg(unix)]
#[test]
fn a_sync_push_with_nothing_new_posts_no_artifact_and_asks_each_origin_once() {
    const BUNDLES: usize = 4;
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    for label in ["backend", "frontend", "docs"] {
        let (_remote, local, _) = init_remote_repo(&root, label);
        knit(
            &workspace,
            ["project", "add", label, local.to_str().unwrap()],
        );
    }
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    for index in 0..BUNDLES {
        knit(&workspace, ["bundle", &format!("work {index}")]);
    }
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);

    fs::remove_file(fake_dir.join("requests.log")).unwrap();
    let git_log = root.join("git.log");
    let path = logging_git(&root.join("bin"), &git_log);
    let started = std::time::Instant::now();
    let output = knit_with_env(
        &workspace,
        ["sync", "push", "--bundles"],
        &[("KNIT_REMOTE_TOKEN", "test-token"), ("PATH", &path)],
    );
    let elapsed = started.elapsed();
    let requests = recorded_requests(&fake_dir);
    let artifact_posts = requests
        .iter()
        .filter(|line| line.starts_with("POST") && line.ends_with("/artifacts"))
        .count();
    let network = network_git_calls(&git_log);
    eprintln!(
        "no-op sync push of {BUNDLES} bundles: {} requests ({artifact_posts} artifact POSTs), {} network git calls, {} git calls, {elapsed:?}",
        requests.len(),
        network.len(),
        fs::read_to_string(&git_log).unwrap_or_default().lines().count(),
    );
    assert_eq!(artifact_posts, 0, "{requests:#?}\n{output}");
    assert!(network.len() <= 3, "{network:#?}");
    assert!(
        output.contains(&format!("pushed 0 bundle artifact(s), {BUNDLES} unchanged")),
        "{output}"
    );

    fs::remove_dir_all(root).unwrap();
}

/// Three repositories with origins, `bundles` open bundles pushed to the
/// stub, and an export that lists them all as up to date.
fn pulled_bundles_scaffold(bundles: usize) -> (PathBuf, PathBuf, PathBuf) {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    for label in ["backend", "frontend", "docs"] {
        let (_remote, local, _) = init_remote_repo(&root, label);
        knit(
            &workspace,
            ["project", "add", label, local.to_str().unwrap()],
        );
    }
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let mut slugs = Vec::new();
    for index in 0..bundles {
        knit(&workspace, ["bundle", &format!("work {index}")]);
        slugs.push(format!("work-{index}"));
    }
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    knit_with_env(&workspace, ["sync", "push", "--bundles"], &env);

    let project: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/projects/demo.project.json")).unwrap(),
    )
    .unwrap();
    let repositories: Vec<serde_json::Value> = project["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|repo| {
            serde_json::json!({
                "localId": repo["id"], "name": repo["id"], "remoteUrl": repo["remote"], "metadata": {},
            })
        })
        .collect();
    let bundles: Vec<serde_json::Value> = slugs
        .iter()
        .map(|slug| {
            serde_json::json!({
                "id": format!("rb-{slug}"), "slug": slug, "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "fakehash", "sizeBytes": 42},
            })
        })
        .collect();
    fs::write(
        fake_dir.join("export.json"),
        serde_json::json!({"data": {
            "project": {"slug": "demo"},
            "knitProject": project,
            "repositories": repositories,
            "bundles": bundles,
            "historyEvents": [],
        }})
        .to_string(),
    )
    .unwrap();

    (root, workspace, fake_dir)
}

#[cfg(unix)]
#[test]
fn a_bundle_pull_with_nothing_new_fetches_each_repository_once() {
    const BUNDLES: usize = 4;
    let (root, workspace, fake_dir) = pulled_bundles_scaffold(BUNDLES);
    fs::write(
        fake_dir.join("landing-plans.json"),
        r#"{"data":{"plans":[],"runs":[]}}"#,
    )
    .unwrap();

    fs::remove_file(fake_dir.join("requests.log")).unwrap();
    let git_log = root.join("git.log");
    let path = logging_git(&root.join("bin"), &git_log);
    let started = std::time::Instant::now();
    let output = knit_with_env(
        &workspace,
        ["pull", "--bundles"],
        &[("KNIT_REMOTE_TOKEN", "test-token"), ("PATH", &path)],
    );
    let elapsed = started.elapsed();
    let requests = recorded_requests(&fake_dir);
    let network = network_git_calls(&git_log);
    eprintln!(
        "no-op bundle pull of {BUNDLES} bundles: {} requests, {} network git calls, {} git calls, {elapsed:?}\n{requests:#?}",
        requests.len(),
        network.len(),
        fs::read_to_string(&git_log).unwrap_or_default().lines().count(),
    );
    assert!(network.len() <= 3, "{network:#?}\n{output}");
    assert!(
        requests
            .iter()
            .filter(|line| line.ends_with("/landing-artifacts"))
            .count()
            <= 1,
        "{requests:#?}"
    );
    // The export says the recipes did not move.
    assert!(
        !requests
            .iter()
            .any(|line| line.ends_with("/landing-recipes")),
        "{requests:#?}"
    );
    assert!(output.contains("0 failed"), "{output}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_bundle_pull_fetches_the_other_branches_when_origin_lost_one() {
    let (root, workspace, fake_dir) = pulled_bundles_scaffold(3);
    fs::write(
        fake_dir.join("landing-plans.json"),
        r#"{"data":{"plans":[],"runs":[]}}"#,
    )
    .unwrap();
    git(&root.join("frontend.git"), ["branch", "-D", "knit/work-1"]);
    let backend = root.join("backend");
    let worktree = workspace.join(".knit/worktrees/work-2/backend");
    fs::write(backend.join("moved.txt"), "moved\n").unwrap();
    git(
        &backend,
        ["checkout", "-q", "-b", "moved", "origin/knit/work-2"],
    );
    git(&backend, ["add", "moved.txt"]);
    git(&backend, ["commit", "-q", "-m", "moved"]);
    git(&backend, ["push", "-q", "origin", "HEAD:knit/work-2"]);

    let output = expect_failure(knit_command(
        &workspace,
        ["pull", "--bundles"],
        &[("KNIT_REMOTE_TOKEN", "test-token")],
    ));
    assert!(
        output.contains("couldn't find remote ref knit/work-1"),
        "{output}"
    );
    assert!(output.contains("1 failed"), "{output}");
    assert_eq!(
        git(&worktree, ["rev-parse", "HEAD"]),
        git(&backend, ["rev-parse", "HEAD"]),
        "{output}"
    );

    fs::remove_dir_all(root).unwrap();
}

/// A collaborator clone checks out the bundle's feature branch, commits on it
/// and pushes; returns the pushed commit.
fn push_feature_commit_from(collaborator: &Path, branch: &str, line: &str) -> String {
    git(collaborator, ["fetch", "origin"]);
    git(
        collaborator,
        ["checkout", "-B", branch, &format!("origin/{branch}")],
    );
    append_line(&collaborator.join("app.txt"), line);
    git(collaborator, ["commit", "--all", "-m", line]);
    git(collaborator, ["push", "origin", branch]);
    git(collaborator, ["rev-parse", "HEAD"]).trim().to_string()
}

#[test]
fn pull_feature_needs_no_upstream_on_the_feature_branch() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&feature.join("app.txt"), "local change");
    knit(&workspace, ["commit", "--all", "-m", "Local change"]);
    knit(&workspace, ["push"]);
    assert!(!git_success(
        &feature,
        ["config", "branch.knit/venue-capacity.remote"]
    ));

    let pushed = push_feature_commit_from(&collaborator, "knit/venue-capacity", "from elsewhere");
    let pull = knit(&workspace, ["pull", "--feature", "backend"]);
    assert!(pull.contains(&pushed[..7]), "{pull}");
    assert_eq!(git(&feature, ["rev-parse", "HEAD"]).trim(), pushed);

    fs::write(feature.join("other.txt"), "local follow-up\n").unwrap();
    git(&feature, ["add", "other.txt"]);
    git(&feature, ["commit", "-m", "Local follow-up"]);
    let pushed = push_feature_commit_from(
        &collaborator,
        "knit/venue-capacity",
        "second from elsewhere",
    );
    knit(&workspace, ["pull", "--feature", "--rebase", "backend"]);
    assert_eq!(git(&feature, ["rev-parse", "HEAD~1"]).trim(), pushed);
    assert_eq!(
        git(&feature, ["log", "-1", "--format=%s"]).trim(),
        "Local follow-up"
    );

    push_feature_commit_from(&collaborator, "knit/venue-capacity", "third from elsewhere");
    let diverged = knit_fails(&workspace, ["pull", "--feature", "backend"]);
    assert!(
        diverged.contains("Run `knit pull --feature --rebase backend`."),
        "{diverged}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_feature_reports_a_branch_that_is_not_on_the_remote_yet() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    let head = git(&feature, ["rev-parse", "HEAD"]);

    let pull = knit(&workspace, ["pull", "--feature", "backend"]);
    assert!(
        pull.contains("backend: knit/venue-capacity is not on origin yet; nothing to pull."),
        "{pull}"
    );
    assert_eq!(git(&feature, ["rev-parse", "HEAD"]), head);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_sync_push_never_sweeps_other_bundles() {
    let root = unique_temp_dir();
    let (remote, backend, _) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    for slug in ["selected", "other", "finished"] {
        knit(&workspace, ["bundle", slug]);
    }
    knit(&workspace, ["bundle", "archive", "finished"]);
    let dir = root.join("fake-remote");
    let url = spawn_fake_remote_push_api(&dir);
    knit(&workspace, ["remote", "add", "hosted", &url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    seed_artifact_lease(&workspace, "other", "diverged");
    fs::write(dir.join("fail-artifact-other"), "409").unwrap();
    let other = workspace.join(".knit/bundles/other.bundle.json");
    let before = fs::read(&other).unwrap();
    for (slug, mode) in [
        ("finished", None),
        ("selected", None),
        ("selected", Some("--force")),
        ("selected", Some("--force-with-lease")),
    ] {
        let mut args = vec!["--bundle", slug, "sync", "push", "--bundles", "--history"];
        if let Some(flag) = mode {
            args.push(flag);
            seed_artifact_lease(&workspace, slug, "lease");
            fs::write(dir.join("post-current-artifact-hash"), "lease").unwrap();
        }
        let output = knit_with_env(&workspace, args, &env);
        assert!(dir.join(format!("artifact-{slug}.bodies")).exists());
        let artifact = last_artifact_body(&dir, slug);
        assert_eq!(artifact["force"] == true, mode.is_some());
        if mode == Some("--force-with-lease") {
            assert_eq!(artifact["expectedArtifactHash"], "lease");
        }
        assert!(!dir.join("artifact-other.bodies").exists(), "{output}");
        assert_eq!(fs::read(&other).unwrap(), before);
        assert!(!git_success(
            &remote,
            ["rev-parse", "--verify", "refs/heads/knit/other"]
        ));
        assert_eq!(
            git_success(
                &remote,
                ["rev-parse", "--verify", "refs/heads/knit/selected"]
            ),
            slug == "selected"
        );
        assert!(output.contains("pushed 1 bundle artifact(s)"), "{output}");
        let history = fs::read_to_string(dir.join("history-pushes.jsonl")).unwrap();
        let body: serde_json::Value =
            serde_json::from_str(history.lines().last().unwrap()).unwrap();
        assert!(
            body["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["bundleId"] == slug),
            "{body}"
        );
        assert!(!workspace
            .join(".knit/history/demo.history-sync.json")
            .exists());
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_explicit_bundle_stops_before_sync_requests() {
    let (root, workspace, dir) = force_push_scaffold(&["one", "two"]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    let _ = fs::remove_file(dir.join("requests.log"));
    let failure = knit_fails_with_env(
        &workspace,
        ["--bundle", "absent", "sync", "push", "--bundles", "--force"],
        &env,
    );
    assert!(failure.contains("absent"), "{failure}");
    assert!(!dir.join("requests.log").exists());
    let env = [
        ("KNIT_REMOTE_TOKEN", "test-token"),
        ("KNIT_BUNDLE", "absent"),
    ];
    knit_fails_with_env(
        &workspace,
        ["sync", "push", "--bundles", "--force-with-lease"],
        &env,
    );
    assert!(!dir.join("requests.log").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn scoped_push_refuses_an_artifact_naming_a_different_bundle() {
    let (root, workspace, dir) = force_push_scaffold(&["one", "two"]);
    let bundles = workspace.join(".knit/bundles");
    fs::copy(
        bundles.join("two.bundle.json"),
        bundles.join("one.bundle.json"),
    )
    .unwrap();
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];
    let _ = fs::remove_file(dir.join("requests.log"));
    let error = knit_fails_with_env(
        &workspace,
        ["--bundle", "one", "sync", "push", "--bundles", "--force"],
        &env,
    );
    assert!(error.contains("one") && error.contains("two"), "{error}");
    assert!(!dir.join("requests.log").exists());
    fs::remove_dir_all(root).unwrap();
}
