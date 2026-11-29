mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

const BUNDLE: &str = "venue-capacity";

/// A three-repository project. `backend` and `frontend` have origins and are
/// part of every bundle; `docs` is observed, so bundles leave it alone, and it
/// has an origin only when `docs_has_origin` is set.
fn project(root: &Path, docs_has_origin: bool) -> PathBuf {
    let (_remote, backend, _collaborator) = init_remote_repo(root, "backend");
    let (_remote, frontend, _collaborator) = init_remote_repo(root, "frontend");
    let docs = root.join("docs");
    if docs_has_origin {
        init_remote_repo(root, "docs");
    } else {
        init_repo(&docs, "docs");
    }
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
    knit(
        &workspace,
        [
            "project",
            "add",
            "docs",
            docs.to_str().unwrap(),
            "--observe",
        ],
    );
    workspace
}

/// Commit a change to both bundle repositories and open their reviews on a
/// forge that merges for real, so each base branch gets a merge commit.
fn publish_bundle(root: &Path, workspace: &Path) -> (PathBuf, PathBuf) {
    knit(workspace, ["bundle", "venue capacity"]);
    for repo in ["backend", "frontend"] {
        append_line(
            &workspace.join(format!(".knit/worktrees/{BUNDLE}/{repo}/app.txt")),
            &format!("{repo} landed change"),
        );
    }
    knit(workspace, ["commit", "--all", "-m", "Landing change"]);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    for repo in bundle(workspace)["repos"].as_array().unwrap() {
        let id = repo["id"].as_str().unwrap();
        fs::write(
            fake_gh_dir.join(format!("head-{id}")),
            repo["headSha"].as_str().unwrap(),
        )
        .unwrap();
        fs::write(
            fake_gh_dir.join(format!("clone-{id}")),
            root.join(format!("{id}-collaborator")).to_str().unwrap(),
        )
        .unwrap();
    }
    (fake_bin, fake_gh_dir)
}

fn bundle(workspace: &Path) -> Value {
    serde_json::from_str(
        &fs::read_to_string(workspace.join(format!(".knit/bundles/{BUNDLE}.bundle.json"))).unwrap(),
    )
    .unwrap()
}

fn snapshots_file(workspace: &Path) -> PathBuf {
    workspace.join(".knit/snapshots/demo.snapshots.jsonl")
}

fn snapshots(workspace: &Path) -> Vec<Value> {
    let path = snapshots_file(workspace);
    if !path.exists() {
        return Vec::new();
    }
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn pin<'a>(snapshot: &'a Value, repo: &str) -> &'a Value {
    snapshot["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == repo)
        .unwrap_or_else(|| panic!("{repo} missing from {snapshot}"))
}

fn remote_main(root: &Path, repo: &str) -> String {
    git(
        &root.join(format!("{repo}.git")),
        ["rev-parse", "refs/heads/main"],
    )
    .trim()
    .to_string()
}

fn latest_run(workspace: &Path) -> Value {
    let mut runs: Vec<PathBuf> = fs::read_dir(workspace.join(".knit/land-runs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    runs.sort();
    serde_json::from_str(&fs::read_to_string(runs.last().unwrap()).unwrap()).unwrap()
}

fn landed_node(workspace: &Path) -> Value {
    bundle(workspace)["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|node| node["type"] == "feature.landed")
        .cloned()
        .expect("feature.landed node")
}

#[test]
fn recording_by_hand_pins_every_project_repository_and_links_the_records() {
    let root = unique_temp_dir();
    let workspace = project(&root, false);

    let empty = knit(&workspace, ["snapshot"]);
    assert!(empty.contains("No snapshot recorded"), "{empty}");
    assert!(empty.contains("knit snapshot record"), "{empty}");

    let first_output = knit(&workspace, ["snapshot", "record"]);
    assert!(first_output.contains("Snapshot:"), "{first_output}");
    let recorded = snapshots(&workspace);
    assert_eq!(recorded.len(), 1);
    let first = &recorded[0];
    assert_eq!(first["kind"], "KnitProjectSnapshot");
    assert_eq!(first["projectId"], "demo");
    assert_eq!(first["cause"]["kind"], "observed");
    assert_eq!(first["complete"], true);
    assert_eq!(first["parents"], json!([]));
    assert_eq!(first["repos"].as_array().unwrap().len(), 3);
    assert_eq!(pin(first, "backend")["sha"], remote_main(&root, "backend"));
    assert_eq!(pin(first, "backend")["source"], "fetched");
    assert_eq!(pin(first, "backend")["baseBranch"], "main");
    // A repository without an origin is pinned at its local base and says so.
    assert_eq!(pin(first, "docs")["source"], "local");
    assert!(first["stateId"].as_str().unwrap().starts_with("ks_"));

    let unchanged = knit(&workspace, ["snapshot", "record"]);
    assert!(unchanged.contains("Nothing changed"), "{unchanged}");
    assert_eq!(snapshots(&workspace).len(), 1);

    // Someone pushes to backend outside Knit.
    let collaborator = root.join("backend-collaborator");
    append_line(&collaborator.join("app.txt"), "outside change");
    git(&collaborator, ["commit", "-am", "Outside change"]);
    git(&collaborator, ["push", "-q", "origin", "main"]);

    let json_output = knit(&workspace, ["snapshot", "record", "--json"]);
    let result: Value = serde_json::from_str(&json_output).unwrap();
    assert_eq!(result["appended"], true);
    let recorded = snapshots(&workspace);
    assert_eq!(recorded.len(), 2);
    let second = &recorded[1];
    assert_eq!(second["parents"], json!([first["id"]]));
    assert_ne!(second["stateId"], first["stateId"]);
    assert_eq!(pin(second, "backend")["sha"], remote_main(&root, "backend"));
    assert_eq!(
        pin(second, "frontend")["sha"],
        pin(first, "frontend")["sha"]
    );

    let latest: Value = serde_json::from_str(&knit(&workspace, ["snapshot", "--json"])).unwrap();
    assert_eq!(latest["snapshot"]["id"], second["id"]);
    assert_eq!(latest["heads"], json!([second["id"]]));

    // A record is found by a prefix of its state id.
    let prefix = &first["stateId"].as_str().unwrap()[..10];
    let shown: Value =
        serde_json::from_str(&knit(&workspace, ["snapshot", "show", prefix, "--json"])).unwrap();
    assert_eq!(shown["id"], first["id"]);

    let diff: Value = serde_json::from_str(&knit(
        &workspace,
        [
            "snapshot",
            "diff",
            first["stateId"].as_str().unwrap(),
            second["stateId"].as_str().unwrap(),
            "--json",
        ],
    ))
    .unwrap();
    let moved = diff["repos"].as_array().unwrap();
    assert_eq!(moved.len(), 1, "{diff}");
    assert_eq!(moved[0]["id"], "backend");
    assert_eq!(moved[0]["commits"], 1);
    assert_eq!(diff["records"].as_array().unwrap().len(), 1);
    let human = knit(
        &workspace,
        [
            "snapshot",
            "diff",
            first["stateId"].as_str().unwrap(),
            second["stateId"].as_str().unwrap(),
        ],
    );
    assert!(human.contains("backend"), "{human}");
    assert!(human.contains("1 commit"), "{human}");
    assert!(!human.contains("frontend"), "{human}");
}

#[test]
fn a_terminal_landing_records_the_state_it_produced() {
    let root = unique_temp_dir();
    let workspace = project(&root, true);
    let docs_before = remote_main(&root, "docs");
    let backend_before = remote_main(&root, "backend");
    let (fake_bin, fake_gh_dir) = publish_bundle(&root, &workspace);

    knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);
    assert!(snapshots(&workspace).is_empty());
    let apply = knit_with_fake_gh(
        &workspace,
        ["land", "apply", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(apply.contains("Snapshot:"), "{apply}");

    let recorded = snapshots(&workspace);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    let snapshot = &recorded[0];
    let run = latest_run(&workspace);
    assert_eq!(snapshot["cause"]["kind"], "landing");
    assert_eq!(snapshot["cause"]["bundleId"], BUNDLE);
    assert_eq!(snapshot["cause"]["runId"], run["id"]);
    assert_eq!(snapshot["complete"], true);
    assert_eq!(snapshot["repos"].as_array().unwrap().len(), 3);

    // The merged repositories are pinned at their merge commits, with the
    // receipts that say what the landing did.
    for repo in ["backend", "frontend"] {
        let entry = pin(snapshot, repo);
        let tip = remote_main(&root, repo);
        assert_eq!(entry["sha"], tip, "{repo}");
        assert_eq!(entry["landed"]["revision"], tip, "{repo}");
        assert_eq!(entry["source"], "fetched");
    }
    assert_eq!(pin(snapshot, "backend")["landed"]["before"], backend_before);
    // The repository the bundle never touched is part of the state too.
    let docs = pin(snapshot, "docs");
    assert_eq!(docs["sha"], docs_before);
    assert!(docs.get("landed").is_none());

    // The landing node and the run both point at the state.
    let node = landed_node(&workspace);
    assert_eq!(node["snapshot"]["stateId"], snapshot["stateId"]);
    assert_eq!(snapshot["cause"]["nodeId"], node["id"]);
    assert_eq!(run["finalization"]["snapshot"], "succeeded");
    assert_eq!(run["finalization"]["snapshotStateId"], snapshot["stateId"]);

    // The record reaches the project history ledger, which is what syncs.
    let history = fs::read_to_string(workspace.join(".knit/history/demo.history.jsonl")).unwrap();
    let events: Vec<Value> = history
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|event: &Value| event["kind"] == "project.snapshot")
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["metadata"]["snapshot"]["id"], snapshot["id"]);

    // Nothing in the record identifies the machine or a person.
    let text = fs::read_to_string(snapshots_file(&workspace)).unwrap();
    assert!(!text.contains(root.to_str().unwrap()), "{text}");
    assert!(!text.contains('@'), "{text}");
    assert!(!text.contains("hostname"), "{text}");

    // The state did not change after the landing, so a manual record adds none.
    let again = knit(&workspace, ["snapshot", "record"]);
    assert!(again.contains("Nothing changed"), "{again}");
    assert_eq!(snapshots(&workspace).len(), 1);

    let shown = knit(&workspace, ["snapshot"]);
    assert!(
        shown.contains(snapshot["stateId"].as_str().unwrap()),
        "{shown}"
    );
    assert!(shown.contains("landing of venue-capacity"), "{shown}");
    assert!(shown.contains("landed"), "{shown}");
}

#[test]
fn a_failed_snapshot_never_fails_the_landing() {
    let root = unique_temp_dir();
    let workspace = project(&root, true);
    let (fake_bin, fake_gh_dir) = publish_bundle(&root, &workspace);
    knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);

    // The untouched repository's origin stops answering before the landing.
    let docs = root.join("docs");
    let docs_origin = git(&docs, ["remote", "get-url", "origin"]);
    git(
        &docs,
        [
            "remote",
            "set-url",
            "origin",
            root.join("gone.git").to_str().unwrap(),
        ],
    );

    let all = knit_with_fake_gh(
        &workspace,
        ["land", "apply", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(all.contains("project snapshot was not recorded"), "{all}");
    assert!(all.contains("knit snapshot record"), "{all}");
    assert!(snapshots(&workspace).is_empty());
    let run = latest_run(&workspace);
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["finalization"]["snapshot"], "failed");
    // The failure text names local paths; the run, which syncs, keeps none of it.
    assert!(
        !run["finalization"].to_string().contains("gone.git"),
        "{run}"
    );
    assert!(landed_node(&workspace).get("snapshot").is_none());

    // Once the repository answers again, a manual record captures the state.
    git(&docs, ["remote", "set-url", "origin", docs_origin.trim()]);
    knit(&workspace, ["snapshot", "record"]);
    let recorded = snapshots(&workspace);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["cause"]["kind"], "observed");
    assert_eq!(
        pin(&recorded[0], "backend")["sha"],
        remote_main(&root, "backend")
    );
}

#[test]
fn a_snapshot_reaches_the_sync_remote_as_a_history_event() {
    let root = unique_temp_dir();
    let workspace = project(&root, false);
    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);

    knit(&workspace, ["snapshot", "record"]);
    let recorded = snapshots(&workspace);
    let pushed = knit_with_env(
        &workspace,
        ["sync", "push", "--history"],
        &[("KNIT_REMOTE_TOKEN", "owner-token")],
    );
    assert!(pushed.contains("pushed history"), "{pushed}");

    let events: Vec<Value> = fs::read_to_string(fake_dir.join("history-pushes.jsonl"))
        .unwrap()
        .lines()
        .flat_map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["events"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|event| event["kind"] == "project.snapshot")
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["metadata"]["snapshot"], recorded[0]);
    // The event that leaves the machine names no path on it.
    let sent = events[0].to_string();
    assert!(!sent.contains(root.to_str().unwrap()), "{sent}");

    // The scope lists the sequence through the ordinary log.
    let log = knit(&workspace, ["log", "--all", "--scope", "snapshots"]);
    assert!(log.contains("[snapshot]"), "{log}");
    assert!(
        log.contains(recorded[0]["stateId"].as_str().unwrap()),
        "{log}"
    );
    let base = knit(&workspace, ["log", "--all"]);
    assert!(!base.contains("[snapshot]"), "{base}");
}

#[test]
fn a_bundle_records_the_snapshot_it_started_from() {
    let root = unique_temp_dir();
    let workspace = project(&root, false);

    // No snapshot yet: the bundle has nothing to point at.
    knit(&workspace, ["bundle", "before any snapshot"]);
    let early: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/before-any-snapshot.bundle.json"))
            .unwrap(),
    )
    .unwrap();
    assert!(early["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|node| node.get("snapshot").is_none()));

    knit(&workspace, ["snapshot", "record"]);
    let first = snapshots(&workspace)[0].clone();
    knit(&workspace, ["bundle", "venue capacity"]);
    let added = |workspace: &Path, slug: &str| -> Value {
        let bundle: Value = serde_json::from_str(
            &fs::read_to_string(workspace.join(format!(".knit/bundles/{slug}.bundle.json")))
                .unwrap(),
        )
        .unwrap();
        bundle["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["type"] == "repo.added")
            .cloned()
            .unwrap()
    };
    let node = added(&workspace, BUNDLE);
    assert_eq!(node["snapshot"]["stateId"], first["stateId"]);
    assert_eq!(node["snapshot"]["exact"], true);

    // A push outside Knit moves backend past the snapshot: the next bundle
    // starts from the fresh tip and says its snapshot is no longer exact.
    let collaborator = root.join("backend-collaborator");
    append_line(&collaborator.join("app.txt"), "outside change");
    git(&collaborator, ["commit", "-am", "Outside change"]);
    git(&collaborator, ["push", "-q", "origin", "main"]);
    knit(&workspace, ["bundle", "later work"]);
    let node = added(&workspace, "later-work");
    assert_eq!(node["snapshot"]["stateId"], first["stateId"]);
    assert_eq!(node["snapshot"]["exact"], false);
}

#[test]
fn a_bundle_created_during_a_landing_starts_from_the_last_snapshot() {
    let root = unique_temp_dir();
    let workspace = project(&root, false);
    knit(&workspace, ["snapshot", "record"]);
    let first = snapshots(&workspace)[0].clone();
    let held_base = pin(&first, "backend")["sha"].as_str().unwrap().to_string();

    // A landing of this project is running: it has merged backend and has not
    // reached frontend yet.
    let collaborator = root.join("backend-collaborator");
    append_line(&collaborator.join("app.txt"), "half-landed change");
    git(&collaborator, ["commit", "-am", "Half-landed change"]);
    git(&collaborator, ["push", "-q", "origin", "main"]);
    let fresh_tip = remote_main(&root, "backend");
    assert_ne!(fresh_tip, held_base);
    let ownership = PathBuf::from(isolated_knit_home()).join("landing-ownership");
    fs::create_dir_all(&ownership).unwrap();
    let generation = ownership.join(format!("{}.generation.json", project_hash("demo")));
    fs::write(
        &generation,
        json!({"runId": "land-run-test", "planHash": "x", "quiescent": false,
               "repos": ["backend", "frontend"]})
        .to_string(),
    )
    .unwrap();

    let output = knit(&workspace, ["bundle", "venue capacity"]);
    assert!(output.contains("held:"), "{output}");
    let created = bundle(&workspace);
    let base = |id: &str| {
        created["repos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|repo| repo["id"] == id)
            .unwrap()["baseSha"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(base("backend"), held_base);
    let worktree_head = git(
        &workspace.join(format!(".knit/worktrees/{BUNDLE}/backend")),
        ["rev-parse", "HEAD"],
    );
    assert_eq!(worktree_head.trim(), held_base);

    // Once the landing is over, a new bundle starts from the fresh tip again.
    fs::write(
        &generation,
        json!({"runId": "land-run-test", "planHash": "x", "quiescent": true,
               "repos": ["backend", "frontend"]})
        .to_string(),
    )
    .unwrap();
    let output = knit(&workspace, ["bundle", "after the landing"]);
    assert!(!output.contains("held:"), "{output}");
    let after: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/after-the-landing.bundle.json")).unwrap(),
    )
    .unwrap();
    let backend = after["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|repo| repo["id"] == "backend")
        .unwrap();
    assert_eq!(backend["baseSha"], fresh_tip);
}

/// The landing generation file is named by a hash of the project id.
fn project_hash(project_id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&json!(project_id)).unwrap())
    )
}

#[test]
fn a_tag_names_the_snapshot_of_the_state_it_pins() {
    let root = unique_temp_dir();
    let workspace = project(&root, false);
    knit(&workspace, ["bundle", "venue capacity"]);

    knit(&workspace, ["tag", "v1", "--no-push"]);
    let recorded = snapshots(&workspace);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["cause"]["kind"], "observed");
    assert_eq!(recorded[0]["cause"]["bundleId"], BUNDLE);
    assert_eq!(recorded[0]["repos"].as_array().unwrap().len(), 3);
    let tag = bundle(&workspace)["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["type"] == "tag.created")
        .cloned()
        .unwrap();
    assert_eq!(tag["snapshot"]["stateId"], recorded[0]["stateId"]);
    assert!(tag["message"].as_str().unwrap().contains(&format!(
        "snapshot: {}",
        recorded[0]["stateId"].as_str().unwrap()
    )));
    // The tag's own pins and the snapshot agree.
    for commit in tag["commits"].as_array().unwrap() {
        let repo = commit["repoId"].as_str().unwrap();
        assert_eq!(pin(&recorded[0], repo)["sha"], commit["sha"], "{repo}");
    }

    // The tag name finds its snapshot, and a second tag of the same state
    // reuses the record.
    let shown: Value =
        serde_json::from_str(&knit(&workspace, ["snapshot", "show", "v1", "--json"])).unwrap();
    assert_eq!(shown["id"], recorded[0]["id"]);
    knit(&workspace, ["tag", "v2", "--no-push"]);
    assert_eq!(snapshots(&workspace).len(), 1);
}

#[test]
fn doctor_reports_a_snapshot_whose_content_was_changed() {
    let root = unique_temp_dir();
    let workspace = project(&root, false);
    knit(&workspace, ["snapshot", "record"]);
    assert!(knit(&workspace, ["doctor"]).contains("ok"));
    assert!(knit(&workspace, ["schema", "print", "snapshot"]).contains("KnitProjectSnapshot"));

    let path = snapshots_file(&workspace);
    let mut record: Value =
        serde_json::from_str(fs::read_to_string(&path).unwrap().trim()).unwrap();
    record["repos"][0]["sha"] = json!("0000000000000000000000000000000000000000");
    fs::write(&path, format!("{record}\n")).unwrap();
    let report = knit_fails(&workspace, ["doctor"]);
    assert!(report.contains("stateId"), "{report}");
}
