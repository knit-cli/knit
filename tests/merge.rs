mod common;

use common::*;
use serde_json::Value;
use std::fs;

#[test]
fn merge_bundle_into_branch_rolls_back_on_conflict_by_default() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    init_repo(&backend, "backend");
    git(&backend, ["branch", "staging"]);

    knit(&workspace, ["bundle", "feature x"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    fs::write(
        workspace.join(".knit/worktrees/feature-x/backend/app.txt"),
        "feature x\n",
    )
    .unwrap();
    knit(
        &workspace,
        [
            "--bundle",
            "feature-x",
            "commit",
            "--all",
            "-m",
            "Feature X",
        ],
    );

    knit(&workspace, ["bundle", "feature y"]);
    knit(
        &workspace,
        [
            "--bundle",
            "feature-y",
            "bundle",
            "add",
            backend.to_str().unwrap(),
        ],
    );
    fs::write(
        workspace.join(".knit/worktrees/feature-y/backend/app.txt"),
        "feature y\n",
    )
    .unwrap();
    knit(
        &workspace,
        [
            "--bundle",
            "feature-y",
            "commit",
            "--all",
            "-m",
            "Feature Y",
        ],
    );

    let first_merge = knit(&workspace, ["merge", "feature-x", "--into", "staging"]);
    assert!(first_merge.contains("Merged"));
    let staging = workspace.join(".knit/merge-worktrees/staging/backend");
    assert_eq!(
        fs::read_to_string(staging.join("app.txt")).unwrap(),
        "feature x\n"
    );

    let failed = knit_fails(&workspace, ["merge", "feature-y", "--into", "staging"]);
    assert!(failed.contains("Merge aborted and this run was rolled back"));
    assert_eq!(
        fs::read_to_string(staging.join("app.txt")).unwrap(),
        "feature x\n"
    );
    assert!(git(&staging, ["diff", "--name-only", "--diff-filter=U"])
        .trim()
        .is_empty());
    assert!(git(&staging, ["status", "--porcelain"]).trim().is_empty());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn merge_manual_conflict_can_continue_and_merge_can_target_bundle() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    init_repo(&backend, "backend");
    git(&backend, ["branch", "staging"]);

    knit(&workspace, ["bundle", "feature x"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    fs::write(
        workspace.join(".knit/worktrees/feature-x/backend/app.txt"),
        "feature x\n",
    )
    .unwrap();
    knit(
        &workspace,
        [
            "--bundle",
            "feature-x",
            "commit",
            "--all",
            "-m",
            "Feature X",
        ],
    );

    knit(&workspace, ["bundle", "feature y"]);
    knit(
        &workspace,
        [
            "--bundle",
            "feature-y",
            "bundle",
            "add",
            backend.to_str().unwrap(),
        ],
    );
    fs::write(
        workspace.join(".knit/worktrees/feature-y/backend/app.txt"),
        "feature y\n",
    )
    .unwrap();
    knit(
        &workspace,
        [
            "--bundle",
            "feature-y",
            "commit",
            "--all",
            "-m",
            "Feature Y",
        ],
    );

    knit(&workspace, ["merge", "feature-x", "--into", "staging"]);
    let staging = workspace.join(".knit/merge-worktrees/staging/backend");
    let manual = knit_fails(
        &workspace,
        ["merge", "feature-y", "--into", "staging", "--manual"],
    );
    assert!(manual.contains("manual conflict resolution"));
    assert!(manual.contains("Next:"));
    assert!(!git(&staging, ["diff", "--name-only", "--diff-filter=U"])
        .trim()
        .is_empty());
    let status = knit(&workspace, ["merge", "status"]);
    assert!(status.contains("Merge run"));
    assert!(status.contains("feature-y"));
    assert!(status.contains("knit merge --continue"));
    let quiet_status = knit_with_env(&workspace, ["merge", "status"], &[("KNIT_ADVICE", "0")]);
    assert!(!quiet_status.contains("Next:"));
    let show = knit(&workspace, ["merge", "show"]);
    assert!(show.contains("\"kind\": \"KnitMergeRun\""));

    fs::write(staging.join("app.txt"), "resolved staging\n").unwrap();
    git(&staging, ["add", "app.txt"]);
    let continued = knit(&workspace, ["merge", "--continue"]);
    assert!(continued.contains("resolved"));
    assert!(continued.contains("Merged"));
    assert_eq!(
        fs::read_to_string(staging.join("app.txt")).unwrap(),
        "resolved staging\n"
    );

    knit(&workspace, ["bundle", "x y compat"]);
    knit(
        &workspace,
        [
            "--bundle",
            "x-y-compat",
            "bundle",
            "add",
            backend.to_str().unwrap(),
        ],
    );
    assert!(workspace
        .join(".knit/worktrees/x-y-compat/backend")
        .exists());
    let compat_merge = knit(&workspace, ["merge", "feature-x", "--into", "x-y-compat"]);
    assert!(compat_merge.contains("Merged"));
    assert_eq!(
        fs::read_to_string(workspace.join(".knit/worktrees/x-y-compat/backend/app.txt")).unwrap(),
        "feature x\n"
    );
    let compat_conflict = knit_fails(
        &workspace,
        ["merge", "feature-y", "--into", "x-y-compat", "--manual"],
    );
    assert!(compat_conflict.contains("manual conflict resolution"));
    let compat_checkout = workspace.join(".knit/worktrees/x-y-compat/backend");
    fs::write(compat_checkout.join("app.txt"), "feature x + feature y\n").unwrap();
    git(&compat_checkout, ["add", "app.txt"]);
    git(&compat_checkout, ["commit", "-m", "Resolve compat"]);
    let compat_continued = knit(&workspace, ["merge", "--continue"]);
    assert!(compat_continued.contains("resolved"));
    assert!(compat_continued.contains("Merged"));
    assert_eq!(
        fs::read_to_string(compat_checkout.join("app.txt")).unwrap(),
        "feature x + feature y\n"
    );

    let compat_bundle: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/x-y-compat.bundle.json")).unwrap(),
    )
    .unwrap();
    assert!(compat_bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["type"] == "git.observed"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn merge_fetch_push_status_and_target_locks_work() {
    let root = unique_temp_dir();
    let (remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    git(&backend, ["branch", "staging"]);
    git(&backend, ["push", "origin", "staging"]);
    git(&collaborator, ["fetch", "origin", "staging"]);
    git(
        &collaborator,
        ["checkout", "-b", "staging", "origin/staging"],
    );
    append_line(&collaborator.join("app.txt"), "remote staging base");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Remote staging"]);
    git(&collaborator, ["push", "origin", "staging"]);

    knit(&workspace, ["bundle", "merge push"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    fs::write(
        workspace.join(".knit/worktrees/merge-push/backend/feature.txt"),
        "feature merge push\n",
    )
    .unwrap();
    knit(&workspace, ["commit", "--all", "-m", "Feature merge push"]);

    fs::create_dir_all(workspace.join(".knit/locks")).unwrap();
    fs::write(workspace.join(".knit/locks/merge-staging-backend.lock"), "").unwrap();
    let locked = knit_fails(
        &workspace,
        ["merge", "merge-push", "--into", "staging", "--fetch"],
    );
    assert!(locked.contains("Another Knit process"));
    fs::remove_file(workspace.join(".knit/locks/merge-staging-backend.lock")).unwrap();

    let merged = knit(
        &workspace,
        [
            "merge",
            "merge-push",
            "--into",
            "staging",
            "--fetch",
            "--push",
        ],
    );
    assert!(merged.contains("pushed"));
    let staging = workspace.join(".knit/merge-worktrees/staging/backend");
    let staging_text = fs::read_to_string(staging.join("app.txt")).unwrap();
    assert!(staging_text.contains("remote staging base"));
    assert_eq!(
        fs::read_to_string(staging.join("feature.txt")).unwrap(),
        "feature merge push\n"
    );
    assert_eq!(
        git(&remote, ["rev-parse", "refs/heads/staging"]),
        git(&staging, ["rev-parse", "HEAD"])
    );
    let status = knit(&workspace, ["merge", "status"]);
    assert!(status.contains("pushed"));
    assert!(status.contains("backend"));

    fs::remove_dir_all(root).unwrap();
}

fn bundle_with_feature_commit(
    root: &std::path::Path,
    backend: &std::path::Path,
) -> std::path::PathBuf {
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "feature x"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    fs::write(
        workspace.join(".knit/worktrees/feature-x/backend/app.txt"),
        "feature x\n",
    )
    .unwrap();
    knit(
        &workspace,
        [
            "--bundle",
            "feature-x",
            "commit",
            "--all",
            "-m",
            "Feature X",
        ],
    );
    workspace
}

/// A branch target merges in a detached managed checkout. When the local
/// branch exists and no checkout holds it, the merge still moves the branch,
/// so `knit merge --into <local-branch>` without `--push` keeps its meaning.
#[test]
fn a_local_merge_target_moves_when_no_checkout_holds_it() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    init_repo(&backend, "backend");
    git(&backend, ["branch", "staging"]);
    let workspace = bundle_with_feature_commit(&root, &backend);
    let staging_before = git(&backend, ["rev-parse", "refs/heads/staging"]);
    let source_head_before = git(&backend, ["rev-parse", "HEAD"]);

    let merged = knit(&workspace, ["merge", "feature-x", "--into", "staging"]);
    assert!(merged.contains("Merged"), "{merged}");
    assert!(!merged.contains("left alone"), "{merged}");

    let managed = workspace.join(".knit/merge-worktrees/staging/backend");
    assert_eq!(git(&managed, ["branch", "--show-current"]).trim(), "");
    let merge_sha = git(&managed, ["rev-parse", "HEAD"]);
    assert_ne!(merge_sha, staging_before);
    assert_eq!(
        git(&backend, ["rev-parse", "refs/heads/staging"]),
        merge_sha
    );
    assert_eq!(
        git(&backend, ["show", "refs/heads/staging:app.txt"]),
        "feature x\n"
    );

    // The source clone stayed on main where it was.
    assert_eq!(git(&backend, ["branch", "--show-current"]).trim(), "main");
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), source_head_before);

    fs::remove_dir_all(root).unwrap();
}

/// When the user's own clone has the target branch checked out, the merge is
/// made in the detached managed checkout and the clone is left exactly as it
/// was, dirty working tree included, with one line saying so.
#[test]
fn a_local_merge_target_is_left_alone_when_a_checkout_holds_it() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    init_repo(&backend, "backend");
    git(&backend, ["branch", "staging"]);
    let workspace = bundle_with_feature_commit(&root, &backend);

    git(&backend, ["checkout", "staging"]);
    let source_head_before = git(&backend, ["rev-parse", "HEAD"]);
    append_line(&backend.join("app.txt"), "uncommitted local edit");
    let source_app_before = fs::read_to_string(backend.join("app.txt")).unwrap();

    let merged = knit(&workspace, ["merge", "feature-x", "--into", "staging"]);
    assert!(merged.contains("Merged"), "{merged}");
    assert!(
        merged.contains("local staging is checked out in") && merged.contains("left alone"),
        "{merged}"
    );
    assert!(merged.contains("the merge lives only in"), "{merged}");
    // Not pushed, so no pull can bring the checkout to the merge.
    assert!(!merged.contains("knit pull --current"), "{merged}");

    let managed = workspace.join(".knit/merge-worktrees/staging/backend");
    assert_eq!(git(&managed, ["branch", "--show-current"]).trim(), "");
    assert_eq!(
        fs::read_to_string(managed.join("app.txt")).unwrap(),
        "feature x\n"
    );

    assert_eq!(
        git(&backend, ["branch", "--show-current"]).trim(),
        "staging"
    );
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), source_head_before);
    assert_eq!(
        git(&backend, ["rev-parse", "refs/heads/staging"]),
        source_head_before
    );
    assert_eq!(
        fs::read_to_string(backend.join("app.txt")).unwrap(),
        source_app_before
    );
    assert!(git(&backend, ["status", "--porcelain"]).contains(" M app.txt"));

    fs::remove_dir_all(root).unwrap();
}

/// Commit SHAs of the recorded `base.commit` events, read without refreshing.
fn base_commits(workspace: &std::path::Path) -> Vec<String> {
    let output = knit(workspace, ["log", "--all", "--json"]);
    let groups: Vec<Value> = serde_json::from_str(&output).unwrap();
    groups
        .iter()
        .flat_map(|group| group["events"].as_array().unwrap())
        .filter(|event| event["kind"] == "base.commit")
        .map(|event| event["commit"].as_str().unwrap().to_owned())
        .collect()
}

fn project_bundle_with_file(workspace: &std::path::Path, title: &str, slug: &str, file: &str) {
    knit(workspace, ["bundle", title, "--repo", "backend"]);
    let checkout = workspace.join(format!(".knit/worktrees/{slug}/backend"));
    fs::write(checkout.join(file), format!("{title}\n")).unwrap();
    knit(&checkout, ["commit", "--all", "-m", title]);
}

/// A merge pushed into a repository's configured base records the base commits
/// it created, so `knit log --all` lists the merge at once, says nothing about
/// a ledger that is behind, and a later refresh records none of them again. A
/// merge that was not pushed is not on the remote base and is not recorded
/// until `knit merge push` puts it there.
#[test]
fn a_merge_pushed_into_the_base_records_its_base_commits() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let managed = workspace.join(".knit/merge-worktrees/main/backend");

    project_bundle_with_file(&workspace, "First landing", "first-landing", "first.txt");
    knit(
        &workspace,
        ["merge", "first-landing", "--into", "main", "--push"],
    );
    let first = git(&managed, ["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(git(&remote, ["rev-parse", "main"]).trim(), first);
    assert!(base_commits(&workspace).contains(&first));
    let (stdout, stderr, ok) = knit_split_output(&workspace, &["log", "--all", "--oneline"], &[]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("[base]"), "{stdout}");
    assert!(!stderr.contains("history refresh"), "{stderr}");
    let recorded = base_commits(&workspace);
    knit(&workspace, ["history", "refresh"]);
    assert_eq!(base_commits(&workspace), recorded);

    project_bundle_with_file(&workspace, "Second landing", "second-landing", "second.txt");
    knit(&workspace, ["merge", "second-landing", "--into", "main"]);
    let second = git(&managed, ["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(second, first);
    assert!(!base_commits(&workspace).contains(&second));
    knit(&workspace, ["merge", "push"]);
    assert_eq!(git(&remote, ["rev-parse", "main"]).trim(), second);
    assert!(base_commits(&workspace).contains(&second));

    // Recording is bookkeeping: a ledger it cannot read leaves the merge and
    // its push standing, and the warning says how to catch up.
    project_bundle_with_file(&workspace, "Third landing", "third-landing", "third.txt");
    let ledger = workspace.join(".knit/history/demo.history.jsonl");
    append_line(&ledger, "not a history event");
    let (stdout, stderr, ok) = knit_split_output(
        &workspace,
        &["merge", "third-landing", "--into", "main", "--push"],
        &[],
    );
    assert!(ok, "{stdout}{stderr}");
    assert!(stdout.contains("Merged"), "{stdout}");
    assert!(
        stdout.contains("warning:") && stdout.contains("knit history refresh"),
        "{stdout}"
    );
    assert_eq!(
        git(&remote, ["rev-parse", "main"]),
        git(&managed, ["rev-parse", "HEAD"])
    );

    fs::remove_dir_all(root).unwrap();
}

/// A pushed merge into the base a clean source checkout holds leaves that
/// checkout behind origin. The merge says which command brings it up, the
/// workspace base keeps saying so until it has been run, and the inspection
/// commands neither fetch nor move the checkout.
#[test]
fn a_pushed_merge_into_a_checked_out_base_is_reported_at_the_root_until_pulled() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(&workspace, ["bundle", "feature x"]);
    fs::write(
        workspace.join(".knit/worktrees/feature-x/backend/app.txt"),
        "feature x\n",
    )
    .unwrap();
    knit(
        &workspace,
        [
            "--bundle",
            "feature-x",
            "commit",
            "--all",
            "-m",
            "Feature X",
        ],
    );
    let source_head_before = git(&backend, ["rev-parse", "HEAD"]);

    let merged = knit(
        &workspace,
        ["merge", "feature-x", "--into", "main", "--push"],
    );
    assert!(
        merged.contains("local main is checked out in")
            && merged.contains("left alone; origin/main has the merge"),
        "{merged}"
    );
    assert!(
        merged.contains("`knit pull --current` fast-forwards that checkout to the merge"),
        "{merged}"
    );
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), source_head_before);
    let origin_main = git(&backend, ["rev-parse", "refs/remotes/origin/main"]);
    assert_eq!(origin_main, git(&remote, ["rev-parse", "refs/heads/main"]));

    let stale = "backend: source checkout is on main, 2 commits behind origin/main as of the last fetch; run `knit pull --current` to fast-forward it.";
    let workspace_status = knit(&workspace, ["workspace", "status"]);
    assert!(
        workspace_status.contains("stale: source checkout is on main, 2 commits behind origin/main as of the last fetch; run `knit pull --current`"),
        "{workspace_status}"
    );
    let status = knit(&workspace, ["status"]);
    assert!(
        status.contains("Source checkouts behind their base:"),
        "{status}"
    );
    assert!(status.contains(stale), "{status}");
    // Inside the bundle worktree the source checkouts are not the code at hand.
    let in_bundle = knit(&workspace.join(".knit/worktrees/feature-x"), ["status"]);
    assert!(
        !in_bundle.contains("Source checkouts behind"),
        "{in_bundle}"
    );
    // Inspection moved nothing and fetched nothing.
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), source_head_before);
    assert_eq!(
        git(&backend, ["rev-parse", "refs/remotes/origin/main"]),
        origin_main
    );

    let pulled = knit(&workspace, ["pull", "--current"]);
    assert!(pulled.contains("advanced"), "{pulled}");
    assert_eq!(git(&backend, ["rev-parse", "HEAD"]), origin_main);
    assert!(!knit(&workspace, ["status"]).contains("Source checkouts behind"));
    assert!(!knit(&workspace, ["workspace", "status"]).contains("stale:"));

    fs::remove_dir_all(root).unwrap();
}
