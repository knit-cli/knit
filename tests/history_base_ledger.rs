mod common;
use common::*;
use serde_json::Value;
use std::fs;

fn events(workspace: &std::path::Path, scope: &str) -> Vec<Value> {
    let output = knit(workspace, ["log", "--all", "--scope", scope, "--json"]);
    let groups: Vec<Value> = serde_json::from_str(&output).unwrap();
    groups
        .into_iter()
        .flat_map(|g| g["events"].as_array().unwrap().clone())
        .collect()
}

#[test]
fn base_ledger_records_direct_commits_and_keeps_open_work_separate() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    setup_three_repo_project(&workspace, &root);
    let backend = root.join("backend");
    append_line(&backend.join("app.txt"), "direct base change");
    git(&backend, ["commit", "-am", "Direct base change"]);
    let base_sha = git(&backend, ["rev-parse", "HEAD"]).trim().to_string();
    knit(
        &workspace,
        ["bundle", "ongoing change", "--repo", "backend"],
    );
    let checkout = workspace.join(".knit/worktrees/ongoing-change/backend");
    append_line(&checkout.join("app.txt"), "ongoing change");
    knit(&checkout, ["commit", "--all", "-m", "Ongoing change"]);
    let ongoing_sha = git(&checkout, ["rev-parse", "HEAD"]).trim().to_string();
    knit(&workspace, ["history", "refresh"]);
    let base = events(&workspace, "base");
    assert!(base
        .iter()
        .any(|e| e["kind"] == "base.commit" && e["commit"] == base_sha));
    assert!(!base.iter().any(|e| e["commit"] == ongoing_sha));
    let default_history = knit(&workspace, ["log", "--all", "--json"]);
    let explicit_base = knit(&workspace, ["log", "--all", "--scope", "base", "--json"]);
    assert_eq!(default_history, explicit_base);
    assert!(knit(&checkout, ["log", "--json"]).contains(&ongoing_sha));
    let ongoing = events(&workspace, "ongoing");
    assert!(ongoing.iter().any(|e| e["commit"] == ongoing_sha));
    assert!(!ongoing.iter().any(|e| e["kind"] == "base.commit"));
    let both = events(&workspace, "base-and-ongoing");
    assert!(both.iter().any(|e| e["commit"] == base_sha));
    assert!(both.iter().any(|e| e["commit"] == ongoing_sha));
    let first = fs::read(workspace.join(".knit/history/demo.history.jsonl")).unwrap();
    knit(&workspace, ["history", "refresh"]);
    assert_eq!(
        first,
        fs::read(workspace.join(".knit/history/demo.history.jsonl")).unwrap()
    );
    // Archiving an ongoing bundle must neither turn it into base history nor
    // leave it in the open overlay. Its authoring history remains inspectable.
    knit(
        &workspace,
        ["bundle", "archive", "ongoing-change", "--keep-worktrees"],
    );
    assert!(events(&workspace, "ongoing").is_empty());
    assert!(!events(&workspace, "base")
        .iter()
        .any(|e| e["commit"] == ongoing_sha));
    assert!(events(&workspace, "activity")
        .iter()
        .any(|e| e["commit"] == ongoing_sha));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_base_does_not_fall_back_to_unpushed_local_commits() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let remote_sha = git(&backend, ["rev-parse", "origin/main"])
        .trim()
        .to_string();
    append_line(&backend.join("app.txt"), "not pushed");
    git(&backend, ["commit", "-am", "Unpushed base change"]);
    let local_sha = git(&backend, ["rev-parse", "HEAD"]).trim().to_string();
    knit(&workspace, ["history", "refresh"]);
    let base = events(&workspace, "base");
    assert!(base.iter().any(|e| e["commit"] == remote_sha));
    assert!(!base.iter().any(|e| e["commit"] == local_sha));
    // Refresh also works without a single bundle in the project.
    git(&backend, ["push", "origin", "main"]);
    knit(&workspace, ["history", "refresh"]);
    assert!(events(&workspace, "base")
        .iter()
        .any(|e| e["commit"] == local_sha));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn configured_base_tracks_external_merges_but_not_an_intermediate_branch() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    setup_three_repo_project(&workspace, &root);
    let backend = root.join("backend");
    git(&backend, ["branch", "stable"]);
    knit(&workspace, ["project", "set-base", "backend", "stable"]);
    knit(
        &workspace,
        ["bundle", "external merge", "--repo", "backend"],
    );
    let checkout = workspace.join(".knit/worktrees/external-merge/backend");
    append_line(&checkout.join("app.txt"), "external work");
    knit(&checkout, ["commit", "--all", "-m", "External work"]);
    git(&backend, ["checkout", "-b", "staging"]);
    git(
        &backend,
        [
            "merge",
            "--no-ff",
            "knit/external-merge",
            "-m",
            "Stage work",
        ],
    );
    let staging_sha = git(&backend, ["rev-parse", "HEAD"]).trim().to_string();
    knit(&workspace, ["history", "refresh"]);
    assert!(!events(&workspace, "base")
        .iter()
        .any(|e| e["commit"] == staging_sha));
    git(&backend, ["checkout", "stable"]);
    git(
        &backend,
        [
            "merge",
            "--no-ff",
            "knit/external-merge",
            "-m",
            "Integrate work into stable",
        ],
    );
    let merged_sha = git(&backend, ["rev-parse", "HEAD"]).trim().to_string();
    knit(&workspace, ["history", "refresh"]);
    let base = events(&workspace, "base");
    assert!(base
        .iter()
        .any(|e| e["commit"] == merged_sha && e["branch"] == "stable"));
    assert!(!base.iter().any(|e| e["commit"] == staging_sha));
    let display = knit(&workspace, ["log", "--all", "--oneline"]);
    assert!(display.contains("[base]"));
    assert!(!display.contains("[bundle activity]"));
    let combined = knit(
        &workspace,
        ["log", "--all", "--scope", "base-and-ongoing", "--oneline"],
    );
    assert!(combined.contains("[bundle activity]"));
    fs::remove_dir_all(root).unwrap();
}

/// `knit land apply` merges a review through the code host, which puts the
/// merge on the remote base without anything fetching it. The landing already
/// reads the merged revision from the provider and fetches that commit to pin
/// its receipt, so it records the base commits from there: `knit log --all`
/// lists the merge right after the landing, without a refresh and without a
/// note that the ledger is behind, and a refresh after fetching adds none of
/// those base commits again.
#[test]
fn a_landing_records_the_base_commits_its_merges_created() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let project_path = workspace.join(".knit/projects/demo.project.json");
    let mut project: Value =
        serde_json::from_str(&fs::read_to_string(&project_path).unwrap()).unwrap();
    project["landing"] = serde_json::json!({"provider": "github", "merge": {"method": "merge"}});
    fs::write(
        &project_path,
        serde_json::to_string_pretty(&project).unwrap(),
    )
    .unwrap();
    knit(&workspace, ["bundle", "venue capacity"]);
    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/backend/app.txt"),
        "landed change",
    );
    knit(&workspace, ["commit", "--all", "-m", "Landing change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    let bundle: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/venue-capacity.bundle.json")).unwrap(),
    )
    .unwrap();
    fs::write(
        fake_gh_dir.join("head-backend"),
        bundle["repos"][0]["headSha"].as_str().unwrap(),
    )
    .unwrap();
    // The fake host really merges, from a clone of its own.
    fs::write(
        fake_gh_dir.join("clone-backend"),
        root.join("backend-collaborator").to_str().unwrap(),
    )
    .unwrap();

    knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        &workspace,
        ["land", "apply", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    let merged = fs::read_to_string(fake_gh_dir.join("merged-backend.sha"))
        .unwrap()
        .trim()
        .to_owned();

    let base = events(&workspace, "base");
    assert!(
        base.iter()
            .any(|e| e["kind"] == "base.commit" && e["commit"] == merged),
        "{base:?}"
    );
    let (stdout, stderr, ok) = knit_split_output(&workspace, &["log", "--all", "--oneline"], &[]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains(&merged[..7]), "{stdout}");
    assert!(!stderr.contains("history refresh"), "{stderr}");

    let base_ids = |workspace: &std::path::Path| {
        let mut ids = events(workspace, "base")
            .iter()
            .filter(|e| e["kind"] == "base.commit")
            .map(|e| e["eventId"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    let recorded = base_ids(&workspace);
    git(&backend, ["fetch", "origin"]);
    assert_eq!(git(&backend, ["rev-parse", "origin/main"]).trim(), merged);
    knit(&workspace, ["history", "refresh"]);
    assert_eq!(base_ids(&workspace), recorded);
    fs::remove_dir_all(root).unwrap();
}
