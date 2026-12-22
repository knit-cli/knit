//! A sync remote that records ledger entries of its own (it archives a bundle
//! once every review merged) while this workspace finishes the same bundle.

mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const TOKEN: [(&str, &str); 1] = [("KNIT_REMOTE_TOKEN", "test-token")];

struct Setup {
    root: PathBuf,
    workspace: PathBuf,
    remote: PathBuf,
    fake_bin: PathBuf,
    fake_gh: PathBuf,
    collaborator: PathBuf,
}

/// A project with one repository, a ledger-keeping sync remote and an open
/// bundle titled `title` with one commit, already uploaded.
fn setup(title: &str) -> Setup {
    let root = unique_temp_dir();
    let (_origin, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let remote = root.join("fake-remote");
    let url = spawn_fake_remote_push_api(&remote);
    fs::write(remote.join("ledger-artifacts"), "").unwrap();
    fs::write(remote.join("landing-authority"), "").unwrap();
    knit(&workspace, ["remote", "add", "hosted", &url]);
    knit_with_env(&workspace, ["bundle", title, "--repo", "backend"], &TOKEN);
    let slug = slug_of(title);
    append_line(
        &workspace.join(format!(".knit/worktrees/{slug}/backend/app.txt")),
        "change",
    );
    knit_with_env(
        &workspace,
        ["--bundle", &slug, "commit", "--all", "-m", "Change"],
        &TOKEN,
    );
    knit_with_env(&workspace, ["sync", "push", "--bundles"], &TOKEN);
    let fake_bin = root.join("fake-bin");
    let fake_gh = root.join("fake-gh");
    write_fake_gh(&fake_bin, &fake_gh);
    Setup {
        root,
        workspace,
        remote,
        fake_bin,
        fake_gh,
        collaborator,
    }
}

fn slug_of(title: &str) -> String {
    title.replace(' ', "-")
}

/// Run `command` and return whether it succeeded plus stdout and stderr together.
fn outcome(mut command: Command) -> (bool, String) {
    let output = command.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!text.contains("panicked at"), "{text}");
    (output.status.success(), text)
}

fn knit_outcome(setup: &Setup, args: &[&str]) -> (bool, String) {
    outcome(knit_command_with_fake_gh(
        &setup.workspace,
        args,
        &setup.fake_bin,
        &setup.fake_gh,
        &TOKEN,
    ))
}

fn host_archive(id: &str) -> Value {
    json!({
        "id": id,
        "type": "feature.archived",
        "message": "every review merged on the host",
        "origin": {"hostname": "sync-host", "platform": "linux/amd64"}
    })
}

/// Queue entries the remote records on its own when the next uploads carry `after`.
fn host_records(setup: &Setup, slug: &str, after: &str, entries: Vec<Value>) {
    fs::write(
        setup.remote.join(format!("host-entries-{slug}.json")),
        json!({"after": after, "entries": entries}).to_string(),
    )
    .unwrap();
}

/// Put `entry` into the remote's stored ledger now.
fn host_recorded(setup: &Setup, slug: &str, mut entry: Value) {
    let path = setup.remote.join(format!("ledger-{slug}.json"));
    let mut ledger: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    entry["createdAt"] = json!("2026-01-02T00:00:00.000Z");
    ledger["nodes"].as_array_mut().unwrap().push(entry);
    if ledger["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["type"] == "feature.archived")
    {
        ledger["state"] = json!("archived");
    }
    fs::write(&path, ledger.to_string()).unwrap();
}

fn node_ids(bundle: &Value) -> Vec<String> {
    let mut ids: Vec<String> = bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

fn local_bundle(setup: &Setup, slug: &str) -> Value {
    serde_json::from_slice(
        &fs::read(
            setup
                .workspace
                .join(format!(".knit/bundles/{slug}.bundle.json")),
        )
        .unwrap(),
    )
    .unwrap()
}

fn artifact_posts(setup: &Setup, slug: &str) -> usize {
    recorded_requests(&setup.remote)
        .iter()
        .filter(|line| *line == &format!("POST /api/v1/bundles/rb-{slug}/artifacts"))
        .count()
}

/// Publish and plan the landing of `slug`; the fake forge merges into the
/// repository's origin for real, as it does only for `venue-capacity`.
fn land(setup: &Setup, slug: &str) {
    fs::write(
        setup.fake_gh.join("clone-backend"),
        setup.collaborator.to_str().unwrap(),
    )
    .unwrap();
    knit_with_fake_gh_env(
        &setup.workspace,
        [
            "--bundle",
            slug,
            "publish",
            "create",
            "--github",
            "--no-sync",
        ],
        &setup.fake_bin,
        &setup.fake_gh,
        &TOKEN,
    );
    knit_with_fake_gh_env(
        &setup.workspace,
        ["--bundle", slug, "land"],
        &setup.fake_bin,
        &setup.fake_gh,
        &TOKEN,
    );
}

fn count_types(bundle: &Value, kind: &str) -> usize {
    bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["type"] == kind)
        .count()
}

fn assert_remote_holds_local(setup: &Setup, slug: &str) {
    assert_eq!(
        node_ids(&stored_ledger(&setup.remote, slug)),
        node_ids(&local_bundle(setup, slug))
    );
}

/// A second `knit sync push --bundles` uploads nothing for `slug`.
fn assert_second_sweep_uploads_nothing(setup: &Setup, slug: &str) {
    let before = artifact_posts(setup, slug);
    let (ok, sweep) = knit_outcome(setup, &["sync", "push", "--bundles"]);
    assert!(ok, "{sweep}");
    assert!(!sweep.contains("Skipped"), "{sweep}");
    assert_eq!(artifact_posts(setup, slug), before, "{sweep}");
}

#[test]
fn a_landing_takes_in_the_archive_the_host_recorded_before_its_last_upload() {
    let setup = setup("venue capacity");
    let slug = "venue-capacity";
    land(&setup, slug);
    let mut early = host_archive("host-archive-1");
    early["createdAt"] =
        json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    host_records(&setup, slug, "feature.landed", vec![early]);

    let (ok, apply) = knit_outcome(&setup, &["--bundle", slug, "land", "apply"]);
    assert!(ok, "{apply}");
    assert!(
        apply.contains("merged ledgers: hosted had recorded 1 ledger entry for venue-capacity"),
        "{apply}"
    );
    assert!(!apply.contains("land resume"), "{apply}");

    let local = local_bundle(&setup, slug);
    assert!(node_ids(&local).contains(&"host-archive-1".to_string()));
    assert_eq!(count_types(&local, "feature.archived"), 2);
    assert_eq!(count_types(&local, "feature.landed"), 1);
    assert_remote_holds_local(&setup, slug);
    assert_second_sweep_uploads_nothing(&setup, slug);
    assert_finished_once(&setup, slug);

    fs::remove_dir_all(&setup.root).unwrap();
}

#[test]
fn a_landing_merges_again_when_the_host_records_once_more_before_the_retry() {
    let setup = setup("venue capacity");
    let slug = "venue-capacity";
    land(&setup, slug);
    host_records(
        &setup,
        slug,
        "feature.landed",
        vec![
            host_archive("host-archive-1"),
            host_archive("host-archive-2"),
        ],
    );

    let (ok, apply) = knit_outcome(&setup, &["--bundle", slug, "land", "apply"]);
    assert!(ok, "{apply}");
    assert!(
        apply.contains("merged ledgers: hosted had recorded 2 ledger entries for venue-capacity"),
        "{apply}"
    );
    let local = local_bundle(&setup, slug);
    assert!(node_ids(&local).contains(&"host-archive-2".to_string()));
    assert_remote_holds_local(&setup, slug);

    fs::remove_dir_all(&setup.root).unwrap();
}

#[test]
fn a_host_that_keeps_recording_ends_in_the_refusal_after_three_rounds() {
    let setup = setup("busy host");
    let slug = "busy-host";
    host_records(
        &setup,
        slug,
        "feature.archived",
        (1..=4)
            .map(|n| host_archive(&format!("host-archive-{n}")))
            .collect(),
    );

    let (ok, archive) = knit_outcome(&setup, &["bundle", "archive", slug]);
    assert!(ok, "{archive}");
    assert!(archive.contains("remote sync skipped"), "{archive}");
    assert!(
        archive.contains("the remote ledger has 1 ledger entry this workspace lacks"),
        "{archive}"
    );
    assert_eq!(artifact_posts(&setup, slug), 1 + 4);

    fs::remove_dir_all(&setup.root).unwrap();
}

#[test]
fn archiving_takes_in_the_archive_the_host_recorded_meanwhile() {
    let setup = setup("archive race");
    let slug = "archive-race";
    host_records(
        &setup,
        slug,
        "feature.archived",
        vec![host_archive("host-archive-1")],
    );

    let (ok, archive) = knit_outcome(&setup, &["bundle", "archive", slug]);
    assert!(ok, "{archive}");
    assert!(
        archive.contains("merged ledgers: hosted had recorded 1 ledger entry for archive-race"),
        "{archive}"
    );
    assert!(!archive.contains("remote sync skipped"), "{archive}");
    assert_remote_holds_local(&setup, slug);
    assert_second_sweep_uploads_nothing(&setup, slug);
    assert_finished_once(&setup, slug);
    let (_, status) = knit_outcome(&setup, &["--bundle", slug, "status"]);
    assert!(status.contains("State: open"), "{status}");

    fs::remove_dir_all(&setup.root).unwrap();
}

#[test]
fn the_sweep_repairs_a_finished_bundle_whose_ledgers_diverged_earlier() {
    let setup = setup("old finished");
    let slug = "old-finished";
    // Archived while the remote could not be reached, then the host archived it too.
    let (ok, archive) = outcome(knit_command(
        &setup.workspace,
        ["bundle", "archive", slug],
        &[],
    ));
    assert!(ok, "{archive}");
    assert!(archive.contains("remote sync skipped"), "{archive}");
    host_recorded(&setup, slug, host_archive("host-archive-1"));

    let (ok, sweep) = knit_outcome(&setup, &["sync", "push", "--bundles"]);
    assert!(ok, "{sweep}");
    assert!(
        sweep.contains("merged ledgers: hosted had recorded 1 ledger entry for old-finished"),
        "{sweep}"
    );
    assert!(!sweep.contains("Skipped"), "{sweep}");
    assert_remote_holds_local(&setup, slug);
    assert_second_sweep_uploads_nothing(&setup, slug);

    fs::remove_dir_all(&setup.root).unwrap();
}

#[test]
fn an_open_bundle_with_a_diverged_ledger_is_refused_until_pull_merge() {
    let setup = setup("open diverged");
    let slug = "open-diverged";
    host_recorded(
        &setup,
        slug,
        json!({"id": "host-note-1", "type": "checkpoint", "message": "recorded elsewhere"}),
    );
    append_line(
        &setup
            .workspace
            .join(format!(".knit/worktrees/{slug}/backend/app.txt")),
        "more",
    );
    knit_with_env(
        &setup.workspace,
        ["--bundle", slug, "commit", "--all", "-m", "More"],
        &TOKEN,
    );

    let (_, sweep) = knit_outcome(&setup, &["sync", "push", "--bundles"]);
    assert!(
        sweep.contains("open-diverged: the remote ledger has 1 ledger entry this workspace lacks, and this workspace has"),
        "{sweep}"
    );
    assert!(
        sweep.contains("Run `knit --bundle open-diverged pull --merge` to merge the two ledgers"),
        "{sweep}"
    );
    assert!(!sweep.contains("merged ledgers:"), "{sweep}");
    assert!(!node_ids(&local_bundle(&setup, slug)).contains(&"host-note-1".to_string()));

    stage_export(&setup, slug);
    let (ok, merged) = knit_outcome(&setup, &["--bundle", slug, "pull", "--merge"]);
    assert!(ok, "{merged}");
    assert!(node_ids(&local_bundle(&setup, slug)).contains(&"host-note-1".to_string()));
    let (ok, pushed) = knit_outcome(&setup, &["sync", "push", "--bundles"]);
    assert!(ok, "{pushed}");
    assert!(!pushed.contains("Skipped"), "{pushed}");
    assert_remote_holds_local(&setup, slug);

    fs::remove_dir_all(&setup.root).unwrap();
}

#[test]
fn a_landing_whose_last_upload_fails_says_only_the_upload_is_pending() {
    let setup = setup("venue capacity");
    let slug = "venue-capacity";
    land(&setup, slug);
    fs::write(setup.remote.join(format!("fail-artifact-{slug}")), "500").unwrap();

    let (ok, apply) = knit_outcome(&setup, &["--bundle", slug, "land", "apply"]);
    assert!(!ok, "{apply}");
    assert!(apply.contains("\"succeeded\""), "{apply}");
    assert!(
        apply.contains("The landing succeeded; only the upload of bundle `venue-capacity` to the sync remote is pending."),
        "{apply}"
    );
    assert!(
        apply.contains(
            "Next: `knit sync push --bundles --bundle venue-capacity` finishes the upload."
        ),
        "{apply}"
    );
    assert!(!apply.contains("land resume"), "{apply}");
    assert_eq!(
        local_bundle(&setup, slug)["state"].as_str(),
        Some("archived")
    );

    fs::remove_file(setup.remote.join(format!("fail-artifact-{slug}"))).unwrap();
    let (ok, sweep) = knit_outcome(&setup, &["sync", "push", "--bundles"]);
    assert!(ok, "{sweep}");
    assert_remote_holds_local(&setup, slug);

    fs::remove_dir_all(&setup.root).unwrap();
}

/// The export a pull reads: the bundle with its current artifact, payload fetched separately.
fn stage_export(setup: &Setup, slug: &str) {
    fs::write(
        setup.remote.join("export.json"),
        json!({"data": {
            "project": {"slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": format!("rb-{slug}"), "slug": slug, "lifecycleState": "open",
                "currentArtifact": {"artifactHash": "listed"}
            }],
            "historyEvents": []
        }})
        .to_string(),
    )
    .unwrap();
}

/// The readers of the lifecycle entries show the merged bundle finished once,
/// and restoring it reopens it.
fn assert_finished_once(setup: &Setup, slug: &str) {
    let (_, list) = knit_outcome(setup, &["bundle", "list", "--archived"]);
    assert_eq!(list.matches(slug).count(), 1, "{list}");
    let (_, status) = knit_outcome(setup, &["--bundle", slug, "status"]);
    assert_eq!(status.matches("State: ").count(), 1, "{status}");
    assert!(status.contains("State: archived"), "{status}");
    let (_, log) = knit_outcome(setup, &["--bundle", slug, "log"]);
    assert_eq!(
        log.matches("every review merged on the host").count(),
        1,
        "{log}"
    );
    assert_eq!(log.matches("bundle.created").count(), 1, "{log}");
    let (_, prune) = knit_outcome(setup, &["bundle", "prune", "--no-refresh"]);
    assert!(prune.contains("Kept 1 finished"), "{prune}");

    let (ok, restore) = knit_outcome(setup, &["bundle", "restore", slug]);
    assert!(ok, "{restore}");
    assert_eq!(local_bundle(setup, slug)["state"].as_str(), Some("open"));
    assert_eq!(
        stored_ledger(&setup.remote, slug)["state"].as_str(),
        Some("open")
    );
    let (_, list) = knit_outcome(setup, &["bundle", "list"]);
    assert_eq!(list.matches(slug).count(), 1, "{list}");
}
