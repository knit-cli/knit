mod common;

use common::*;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

fn history_path(workspace: &Path) -> PathBuf {
    workspace.join(".knit/history/demo.history.jsonl")
}

fn history_events(workspace: &Path) -> Vec<Value> {
    let text = fs::read_to_string(history_path(workspace)).unwrap();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn event_of_kind<'a>(events: &'a [Value], kind: &str) -> &'a Value {
    events
        .iter()
        .find(|event| event["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("no {kind} event in {events:#?}"))
}

fn bundle_artifact(workspace: &Path, slug: &str) -> Value {
    let path = workspace
        .join(".knit/bundles")
        .join(format!("{slug}.bundle.json"));
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn write_bundle_artifact(workspace: &Path, slug: &str, artifact: &Value) {
    let path = workspace
        .join(".knit/bundles")
        .join(format!("{slug}.bundle.json"));
    fs::write(path, serde_json::to_string_pretty(artifact).unwrap()).unwrap();
}

/// A bundle with one Knit commit and one commit made outside Knit, dated well
/// before the sweep that records it.
fn workspace_with_recorded_and_observed_commits(root: &Path) -> PathBuf {
    let workspace = root.join("workspace");
    setup_three_repo_project(&workspace, root);
    knit(
        &workspace,
        ["bundle", "venue capacity", "--repo", "backend"],
    );

    let checkout = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&checkout.join("app.txt"), "capacity form");
    knit(
        &workspace,
        [
            "commit",
            "--all",
            "-m",
            "Add capacity form\n\nBody paragraph nobody wants in a listing.",
        ],
    );

    append_line(&checkout.join("app.txt"), "outside knit");
    git(&checkout, ["add", "app.txt"]);
    git(
        &checkout,
        [
            "commit",
            "--date",
            "2026-03-04T09:15:00+00:00",
            "-m",
            "Fix seat map rounding",
        ],
    );
    knit(&workspace, ["sync"]);

    workspace
}

#[test]
fn observed_commits_are_named_and_timed_by_the_commit_itself() {
    let root = unique_temp_dir();
    let workspace = workspace_with_recorded_and_observed_commits(&root);

    // The observe path captures each commit's subject and author date, so the
    // ledger no longer holds bare SHAs.
    let artifact = bundle_artifact(&workspace, "venue-capacity");
    let observed = artifact["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["type"].as_str() == Some("git.observed"))
        .expect("observed node");
    let details = &observed["repoChanges"][0]["commitDetails"];
    let (sha, detail) = details.as_object().unwrap().iter().next().unwrap();
    assert_eq!(sha.len(), 40, "{details}");
    assert_eq!(
        detail["subject"].as_str(),
        Some("Fix seat map rounding"),
        "{details}"
    );
    assert!(
        detail["authoredAt"]
            .as_str()
            .unwrap()
            .starts_with("2026-03-04"),
        "{details}"
    );

    let events = history_events(&workspace);
    let observed = event_of_kind(&events, "commit.observed");
    assert_eq!(
        observed["message"].as_str(),
        Some("Fix seat map rounding"),
        "{observed}"
    );
    // The sweep time must not stand in for when the work happened.
    assert!(
        observed["occurredAt"]
            .as_str()
            .unwrap()
            .starts_with("2026-03-04"),
        "{observed}"
    );

    let queried: Vec<Value> = serde_json::from_str(&knit(
        &workspace,
        [
            "log",
            "--query",
            "repo:backend AND since:2026-03-04 until:2026-03-04",
            "--json",
        ],
    ))
    .unwrap();
    assert_eq!(queried.len(), 1);
    assert_eq!(queried[0]["message"], "Fix seat map rounding");
    assert_eq!(
        queried[0]["events"][0]["occurredAt"],
        observed["occurredAt"]
    );

    let listing = knit(&workspace, ["history", "list", "-n", "50"]);
    assert!(listing.contains("Fix seat map rounding"), "{listing}");
    // The kind string is a fallback, not a message.
    assert!(!listing.contains("commit.observed"), "{listing}");
    // One event is one line: commit bodies stay out of the listing.
    assert!(listing.contains("Add capacity form"), "{listing}");
    assert!(
        !listing.contains("Body paragraph nobody wants in a listing."),
        "{listing}"
    );
}

#[test]
fn lifecycle_nodes_reach_history_and_filters_narrow_the_listing() {
    let root = unique_temp_dir();
    let workspace = workspace_with_recorded_and_observed_commits(&root);
    knit(&workspace, ["bundle", "archive", "venue-capacity"]);
    knit(&workspace, ["bundle", "other work", "--repo", "frontend"]);

    let created = knit(&workspace, ["history", "list", "--kind", "bundle.created"]);
    assert!(created.contains("venue capacity"), "{created}");
    assert!(created.contains("other work"), "{created}");
    // Lifecycle events have no repo or commit of their own.
    assert!(created.contains("-        "), "{created}");

    let archived = knit(&workspace, ["history", "list", "--kind", "bundle.archived"]);
    assert!(archived.contains("venue-capacity"), "{archived}");

    let events = history_events(&workspace);
    let repo_added = event_of_kind(&events, "repo.added");
    assert!(repo_added["repoId"].as_str().is_some(), "{repo_added}");
    assert!(repo_added["commit"].is_null(), "{repo_added}");
    // Materializing a worktree is not history.
    assert!(
        events
            .iter()
            .all(|event| event["nodeType"].as_str() != Some("worktree.materialized")),
        "{events:#?}"
    );

    // Repeated --kind is a union.
    let both = knit(
        &workspace,
        [
            "history",
            "list",
            "-n",
            "50",
            "--kind",
            "bundle.created",
            "--kind",
            "commit.observed",
        ],
    );
    assert!(both.contains("Fix seat map rounding"), "{both}");
    assert!(both.contains("venue capacity"), "{both}");
    assert!(!both.contains("Add capacity form"), "{both}");

    // The parent command's bundle context stands in for the list filter.
    let scoped = knit(
        &workspace,
        ["--bundle", "venue-capacity", "history", "list", "-n", "50"],
    );
    assert!(scoped.contains("Fix seat map rounding"), "{scoped}");
    assert!(!scoped.contains("other work"), "{scoped}");
}

#[test]
fn rebuild_backfills_recorded_events_and_keeps_orphaned_ones() {
    let root = unique_temp_dir();
    let workspace = workspace_with_recorded_and_observed_commits(&root);

    // A ledger as it was recorded before commits carried any detail: no
    // message, and every event stamped with the sweep time.
    let mut events = history_events(&workspace);
    for event in &mut events {
        event.as_object_mut().unwrap().remove("message");
        event["occurredAt"] = Value::String("2026-08-14T09:00:00Z".to_string());
    }
    let mut ghost = events[0].clone();
    ghost["eventId"] = Value::String("khist_ghostevent0001".to_string());
    ghost["bundleId"] = Value::String("deleted-bundle".to_string());
    ghost["message"] = Value::String("Work from a deleted bundle".to_string());
    events.push(ghost);
    let recorded = events.len();
    fs::write(
        history_path(&workspace),
        events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // Plain refresh is append-only: it adds the three configured base roots
    // and leaves the existing bundle events exactly as they are.
    let refreshed = knit(&workspace, ["history", "refresh"]);
    assert!(refreshed.contains("3 new event(s)"), "{refreshed}");
    let after_refresh = history_events(&workspace);
    assert_eq!(after_refresh.len(), recorded + 3);
    assert!(event_of_kind(&after_refresh, "commit.observed")["message"].is_null());

    let rebuilt = knit(&workspace, ["history", "refresh", "--rebuild"]);
    assert!(rebuilt.contains("rebuilt"), "{rebuilt}");
    assert!(rebuilt.contains("1 preserved event(s)"), "{rebuilt}");

    let after_rebuild = history_events(&workspace);
    assert_eq!(after_rebuild.len(), recorded + 3);
    let observed = event_of_kind(&after_rebuild, "commit.observed");
    assert_eq!(observed["message"].as_str(), Some("Fix seat map rounding"));
    assert!(observed["occurredAt"]
        .as_str()
        .unwrap()
        .starts_with("2026-03-04"));
    // The deleted bundle's event is history too, and no artifact can produce
    // it again.
    assert!(
        after_rebuild
            .iter()
            .any(|event| event["eventId"].as_str() == Some("khist_ghostevent0001")),
        "{after_rebuild:#?}"
    );
}

#[test]
fn refresh_covers_archived_bundles_preserves_orphans_and_feeds_related() {
    let root = unique_temp_dir();
    let workspace = workspace_with_recorded_and_observed_commits(&root);
    knit(&workspace, ["bundle", "other work", "--repo", "frontend"]);

    // A partially recorded ledger: the second bundle's events are missing,
    // and an orphan event from a deleted bundle must survive every refresh.
    let mut events = history_events(&workspace);
    events.retain(|event| event["bundleId"].as_str() != Some("other-work"));
    events.push(serde_json::json!({
        "schemaVersion": "knit.history.event.v1",
        "eventId": "khist_ghostevent0002",
        "projectId": "demo",
        "kind": "commit.recorded",
        "bundleId": "deleted-work",
        "message": "Work from a deleted bundle",
        "recordedAt": "2026-08-14T09:00:00Z",
        "recordedBy": "knit",
    }));
    fs::write(
        history_path(&workspace),
        events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let recorded = events.len();

    // `related` refreshes history itself, from a full sweep of every bundle,
    // before joining with Git history. It must record the missing bundle and
    // still answer from the whole ledger.
    let checkout = workspace.join(".knit/worktrees/venue-capacity/backend");
    let related = knit(&checkout, ["related", "app.txt"]);
    assert!(related.contains("History refreshed:"), "{related}");
    assert!(related.contains("venue-capacity"), "{related}");
    assert!(related.contains("Add capacity form"), "{related}");
    let after_related = history_events(&workspace);
    assert!(after_related.len() > recorded);
    assert!(
        after_related
            .iter()
            .any(|event| event["bundleId"] == "other-work" && event["kind"] == "bundle.created"),
        "{after_related:#?}"
    );
    assert!(
        after_related
            .iter()
            .any(|event| event["eventId"] == "khist_ghostevent0002"),
        "{after_related:#?}"
    );

    let refreshed = knit(&workspace, ["history", "refresh"]);
    assert!(refreshed.contains("0 new event(s)"), "{refreshed}");
    assert_eq!(history_events(&workspace).len(), after_related.len());

    // Archived bundles keep their history recorded too.
    knit(
        &workspace,
        ["bundle", "archive", "venue-capacity", "--keep-worktrees"],
    );
    // Remove a matching commit event after archiving. `related` must still
    // recover it from the archived artifact, not just query the current ledger.
    let mut partial = history_events(&workspace);
    partial.retain(|event| event["kind"] != "commit.observed");
    fs::write(
        history_path(&workspace),
        partial
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let recovered = knit(&checkout, ["related", "app.txt"]);
    assert!(recovered.contains("History refreshed:"), "{recovered}");
    assert!(recovered.contains("Fix seat map rounding"), "{recovered}");
    let after_archive = history_events(&workspace);
    assert!(after_archive
        .iter()
        .any(|event| event["kind"] == "commit.observed"));
    assert!(
        after_archive.iter().any(
            |event| event["bundleId"] == "venue-capacity" && event["kind"] == "bundle.archived"
        ),
        "{after_archive:#?}"
    );
    assert!(
        after_archive
            .iter()
            .any(|event| event["eventId"] == "khist_ghostevent0002"),
        "{after_archive:#?}"
    );
    let again = knit(&workspace, ["history", "refresh"]);
    assert!(again.contains("0 new event(s)"), "{again}");
    assert_eq!(history_events(&workspace).len(), after_archive.len());
}

#[test]
fn artifacts_without_commit_details_still_name_their_commits() {
    let root = unique_temp_dir();
    let workspace = workspace_with_recorded_and_observed_commits(&root);

    // An artifact written by an older Knit: no commitDetails anywhere.
    let mut artifact = bundle_artifact(&workspace, "venue-capacity");
    for node in artifact["nodes"].as_array_mut().unwrap() {
        let Some(changes) = node
            .get_mut("repoChanges")
            .and_then(|changes| changes.as_array_mut())
        else {
            continue;
        };
        for change in changes {
            change.as_object_mut().unwrap().remove("commitDetails");
        }
    }
    write_bundle_artifact(&workspace, "venue-capacity", &artifact);
    fs::remove_file(history_path(&workspace)).unwrap();

    // The commit itself is still in the checkout, so history can still name
    // and time it.
    knit(&workspace, ["history", "refresh"]);
    let events = history_events(&workspace);
    let observed = event_of_kind(&events, "commit.observed");
    assert_eq!(
        observed["message"].as_str(),
        Some("Fix seat map rounding"),
        "{observed}"
    );
    assert!(
        observed["occurredAt"]
            .as_str()
            .unwrap()
            .starts_with("2026-03-04"),
        "{observed}"
    );
}

/// The `Bundle:` block of `knit related` output that lists `sha`.
fn related_block<'a>(output: &'a str, sha: &str) -> &'a str {
    output
        .split("\nBundle: ")
        .skip(1)
        .find(|block| block.contains(&sha[..7]))
        .unwrap_or_else(|| panic!("no block lists {sha} in {output}"))
}

#[test]
fn related_takes_repo_paths_as_given_and_never_guesses_between_readings() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    // The source checkout lives in the workspace, so commands run inside it
    // find the workspace.
    let catalog = workspace.join("catalog");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&catalog, "catalog");
    // A package directory named after its repository.
    fs::create_dir_all(catalog.join("catalog")).unwrap();
    fs::write(catalog.join("catalog/schema.py"), "SCHEMA = 1\n").unwrap();
    git(&catalog, ["add", "catalog/schema.py"]);
    git(&catalog, ["commit", "-m", "Add schema"]);
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "catalog", catalog.to_str().unwrap()],
    );

    // With --repo the path is inside that repository, as given.
    let explicit = knit(
        &workspace,
        ["related", "--repo", "catalog", "catalog/schema.py"],
    );
    assert!(
        explicit.contains("Query: catalog catalog/schema.py"),
        "{explicit}"
    );
    assert!(explicit.contains("Git commits: 1"), "{explicit}");
    // The `<repo-id>/<path>` form still names the repository.
    let prefixed = knit(&workspace, ["related", "catalog/catalog/schema.py"]);
    assert!(
        prefixed.contains("Query: catalog catalog/schema.py"),
        "{prefixed}"
    );
    // A repo id doubled after --repo no longer silently means the root path,
    // but the command says what to run instead.
    let doubled = knit(
        &workspace,
        ["related", "--repo", "catalog", "catalog/app.txt"],
    );
    assert!(
        doubled.contains("No Git commits touched those paths."),
        "{doubled}"
    );
    assert!(
        doubled.contains("knit related --repo catalog app.txt"),
        "{doubled}"
    );

    // Inside the checkout only the folder exists, so that reading is taken.
    let in_checkout = knit(&catalog, ["related", "catalog/schema.py"]);
    assert!(
        in_checkout.contains("Query: catalog catalog/schema.py"),
        "{in_checkout}"
    );

    // Once both readings name a file, Knit asks instead of guessing.
    fs::write(catalog.join("schema.py"), "ROOT = 1\n").unwrap();
    git(&catalog, ["add", "schema.py"]);
    git(&catalog, ["commit", "-m", "Add root schema"]);
    let ambiguous = knit_fails(&catalog, ["related", "catalog/schema.py"]);
    assert!(ambiguous.contains("could mean"), "{ambiguous}");
    assert!(
        ambiguous.contains("knit related --repo catalog schema.py"),
        "{ambiguous}"
    );
    assert!(
        ambiguous.contains("knit related ./catalog/schema.py"),
        "{ambiguous}"
    );
    let dotted = knit(&catalog, ["related", "./catalog/schema.py"]);
    assert!(
        dotted.contains("Query: catalog catalog/schema.py"),
        "{dotted}"
    );

    // From a subdirectory, --repo paths are still from the repository root;
    // `./` paths are from the current directory.
    let subdir = catalog.join("catalog");
    let from_root = knit(&subdir, ["related", "--repo", "catalog", "schema.py"]);
    assert!(
        from_root.contains("Query: catalog schema.py"),
        "{from_root}"
    );
    let from_cwd = knit(&subdir, ["related", "--repo", "catalog", "./schema.py"]);
    assert!(
        from_cwd.contains("Query: catalog catalog/schema.py"),
        "{from_cwd}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn related_links_squash_landed_commits_to_their_bundle() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    setup_three_repo_project(&workspace, &root);
    knit(
        &workspace,
        [
            "bundle",
            "venue capacity",
            "--repo",
            "backend",
            "--repo",
            "frontend",
        ],
    );
    let worktrees = workspace.join(".knit/worktrees/venue-capacity");
    append_line(&worktrees.join("backend/app.txt"), "capacity form");
    append_line(&worktrees.join("frontend/app.txt"), "capacity field");
    knit(&workspace, ["commit", "--all", "-m", "Add capacity form"]);
    let feature_message = git(&worktrees.join("backend"), ["log", "-1", "--format=%B"]);
    let trailers = feature_message
        .lines()
        .filter(|line| line.starts_with("Knit-"))
        .collect::<Vec<_>>()
        .join("\n");
    let group = feature_message
        .lines()
        .find_map(|line| line.strip_prefix("Knit-Group: "))
        .unwrap()
        .trim()
        .to_string();
    let frontend_sha = git(&worktrees.join("frontend"), ["rev-parse", "HEAD"]);
    knit(&workspace, ["bundle", "other work", "--repo", "frontend"]);

    // The forge squashes the review into a new commit on the base. Its SHA is
    // not one the bundle recorded; its message carries the trailers.
    let backend = root.join("backend");
    let base_commit = |line: &str, message: &str| {
        append_line(&backend.join("app.txt"), line);
        git(&backend, ["add", "app.txt"]);
        git(&backend, ["commit", "-m", message]);
        git(&backend, ["rev-parse", "HEAD"]).trim().to_string()
    };
    let squash = base_commit(
        "capacity form",
        &format!("Add capacity form (#12)\n\n* Add capacity form\n\n{trailers}"),
    );
    let unknown = base_commit(
        "hotfix",
        "Hotfix (#13)\n\nKnit-Group: kg_elsewhere\nKnit-Bundle: someone-elses-work",
    );
    let not_tracked = base_commit("stray", "Stray (#14)\n\nKnit-Bundle: other-work");
    let merged = base_commit("tweak", "Capacity tweak (#15)");
    let foreign = base_commit("foreign", "Foreign landing (#16)");

    // A landing run here recorded `merged` as the merged revision of the
    // bundle's review; a run of another project names `foreign`.
    let runs = workspace.join(".knit/land-runs");
    fs::create_dir_all(&runs).unwrap();
    for (name, project, revision) in [("here", "demo", &merged), ("there", "elsewhere", &foreign)] {
        let run = serde_json::json!({
            "kind": "KnitLandRun",
            "bundleId": "venue-capacity",
            "plan": { "sourceProjectId": project },
            "steps": [{
                "id": "merge-backend",
                "type": "merge_pr",
                "repoId": "backend",
                "status": "succeeded",
                "attribution": "performed",
                "output": { "revision": revision, "targetBranch": "main" }
            }]
        });
        fs::write(
            runs.join(format!("{name}.run.json")),
            serde_json::to_string_pretty(&run).unwrap(),
        )
        .unwrap();
    }

    let related = knit(&workspace, ["related", "--repo", "backend", "app.txt"]);

    let block = related_block(&related, &squash);
    assert!(block.starts_with("venue-capacity"), "{block}");
    assert!(
        block.contains(&format!("Scope: commit group {group}")),
        "{block}"
    );
    assert!(
        block.contains("Linked by: the Knit-Bundle trailer"),
        "{block}"
    );
    assert!(block.contains("Related in same scope:"), "{block}");
    assert!(block.contains(&frontend_sha.trim()[..7]), "{block}");

    let block = related_block(&related, &unknown);
    assert!(
        block.starts_with("someone-elses-work (not available here)"),
        "{block}"
    );
    assert!(!block.contains("Related in same scope:"), "{block}");

    // A trailer never ties work to a bundle that has none in this repo.
    let block = related_block(&related, &not_tracked);
    assert!(block.starts_with("- untitled bundle"), "{block}");

    let block = related_block(&related, &merged);
    assert!(block.starts_with("venue-capacity"), "{block}");
    assert!(block.contains("Scope: bundle venue-capacity"), "{block}");
    assert!(
        block.contains("Linked by: a landing in this workspace"),
        "{block}"
    );
    assert!(block.contains(&frontend_sha.trim()[..7]), "{block}");

    let block = related_block(&related, &foreign);
    assert!(block.starts_with("- untitled bundle"), "{block}");

    // Inspection never writes the made-up link into the ledger.
    let events = history_events(&workspace);
    assert!(
        !events.iter().any(|event| {
            event["commit"].as_str() == Some(squash.as_str()) && !event["bundleId"].is_null()
        }),
        "{events:#?}"
    );

    fs::remove_dir_all(root).unwrap();
}
