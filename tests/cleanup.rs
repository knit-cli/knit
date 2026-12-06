mod common;

use common::*;
use serde_json::Value;
use std::fs;

#[test]
fn archive_records_ledger_node_and_preserves_branches() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    let head_before_archive = git(&feature, ["rev-parse", "HEAD"]);

    // A dirty generated worktree blocks archive unless --force discards it.
    append_line(&feature.join("app.txt"), "uncommitted work");
    let dirty = knit_fails(&workspace, ["bundle", "archive", "venue-capacity"]);
    assert!(dirty.contains("--force"));
    git(&feature, ["checkout", "--", "app.txt"]);

    let archive = knit(
        &workspace,
        [
            "bundle",
            "archive",
            "venue-capacity",
            "--reason",
            "merged",
            "--keep-worktrees",
        ],
    );
    assert!(archive.contains("Archived bundle"));
    assert!(archive.contains("Preserved"));
    assert!(feature.exists());

    let bundle = read_bundle(&workspace);
    assert_eq!(bundle["state"].as_str(), Some("archived"));
    let latest = bundle["nodes"].as_array().unwrap().last().unwrap();
    assert_eq!(latest["type"].as_str(), Some("feature.archived"));
    assert_eq!(latest["message"].as_str(), Some("merged"));
    assert_eq!(
        bundle["headNodeId"].as_str(),
        Some(latest["id"].as_str().unwrap())
    );
    assert_eq!(git(&feature, ["rev-parse", "HEAD"]), head_before_archive);
    assert!(
        git(&backend, ["branch", "--list", "knit/venue-capacity"]).contains("knit/venue-capacity")
    );

    // Worktrees kept by --keep-worktrees are cleaned up by `clean --archived`.
    knit(&workspace, ["clean", "--archived", "--worktrees"]);
    assert!(!feature.exists());

    let second_archive = knit_fails(&workspace, ["bundle", "archive", "venue-capacity"]);
    assert!(second_archive.contains("already archived"));

    let default_list = knit(&workspace, ["bundle", "list"]);
    assert!(
        default_list.contains("No open or landed bundles"),
        "{default_list}"
    );
    assert!(knit(&workspace, ["bundle", "list", "--archived"]).contains("venue-capacity"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clean_archived_sweeps_landed_bundle_worktrees() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "landed cleanup"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/landed-cleanup/backend");
    assert!(feature.exists());

    // Mark the bundle landed the way `knit land apply` does: a ledger node,
    // never a persisted state field. The sweep must treat this derived state
    // as finished work, not skip it as open.
    let artifact = workspace.join(".knit/bundles/landed-cleanup.bundle.json");
    let mut bundle: Value = serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    bundle["nodes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "n-landed-test",
            "type": "feature.landed",
            "createdAt": "2026-01-01T00:00:00.000Z"
        }));
    fs::write(&artifact, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();
    assert!(knit(&workspace, ["bundle", "list"]).contains("landed"));

    knit(&workspace, ["clean", "--archived", "--worktrees"]);
    assert!(!feature.exists());
    assert!(
        git(&backend, ["branch", "--list", "knit/landed-cleanup"]).contains("knit/landed-cleanup")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clean_removes_plans_and_generated_worktrees_only() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let worktree = workspace.join(".knit/worktrees/venue-capacity/backend");

    append_line(&worktree.join("app.txt"), "clean test change");
    knit(&workspace, ["commit", "--all", "-m", "Clean test change"]);
    knit(&workspace, ["revert", "HEAD"]);
    assert!(workspace.join(".knit/revert-plans").exists());

    let no_target = knit_fails(&workspace, ["clean"]);
    assert!(no_target.contains("Choose what to clean"));

    let clean_plans = knit(&workspace, ["clean", "--plans"]);
    assert!(clean_plans.contains("removed"));
    assert!(!workspace.join(".knit/revert-plans").exists());

    let clean_worktrees = knit(&workspace, ["clean", "--worktrees"]);
    assert!(clean_worktrees.contains("backend"));
    assert!(clean_worktrees.contains("removed"));
    assert!(!worktree.exists());
    assert!(backend.exists());
    assert!(
        git(&backend, ["branch", "--list", "knit/venue-capacity"]).contains("knit/venue-capacity")
    );

    let bundle = read_bundle(&workspace);
    assert!(bundle["repos"][0]["worktreePath"].is_null());
    let valid = knit(&workspace, ["bundle", "validate"]);
    assert!(valid.contains("Bundle valid"));
    let status_after_clean = knit(&workspace, ["status"]);
    assert!(status_after_clean.contains("(not materialized)"));
    assert!(status_after_clean.contains("missing worktree"));
    let git_after_clean = knit_fails(&workspace, ["git", "status", "--short", "backend"]);
    assert!(git_after_clean.contains("has no active checkout"));

    knit(&workspace, ["bundle", "worktree"]);
    assert!(worktree.exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_delete_can_remove_generated_worktrees_and_force_delete_branches() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "throwaway"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let worktree = workspace.join(".knit/worktrees/throwaway/backend");
    append_line(&worktree.join("app.txt"), "throwaway change");
    knit(&workspace, ["commit", "--all", "-m", "Throwaway change"]);
    assert!(git(&backend, ["branch", "--list", "knit/throwaway"]).contains("knit/throwaway"));

    let safe_delete = knit_fails(
        &workspace,
        [
            "bundle",
            "delete",
            "throwaway",
            "--force",
            "--worktrees",
            "--branches",
        ],
    );
    assert!(safe_delete.contains("failed to delete feature branches"));
    assert!(workspace
        .join(".knit/bundles/throwaway.bundle.json")
        .exists());
    assert!(!worktree.exists());
    assert!(git(&backend, ["branch", "--list", "knit/throwaway"]).contains("knit/throwaway"));

    let forced_delete = knit(
        &workspace,
        [
            "bundle",
            "delete",
            "throwaway",
            "--force",
            "--worktrees",
            "--branches",
            "--force-branches",
        ],
    );
    assert!(forced_delete.contains("Deleted bundle"));
    assert!(!workspace
        .join(".knit/bundles/throwaway.bundle.json")
        .exists());
    assert!(workspace
        .join(".knit/deleted/bundles/throwaway.bundle.json")
        .exists());
    assert!(!git(&backend, ["branch", "--list", "knit/throwaway"]).contains("knit/throwaway"));
    let deleted: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/deleted/bundles/throwaway.bundle.json")).unwrap(),
    )
    .unwrap();
    assert!(deleted["repos"][0]["worktreePath"].is_null());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn delete_recovers_generated_worktree_when_recorded_path_was_lost() {
    // A bundle synced back from a remote is localized, which clears the
    // local-only worktreePath even though the generated checkout still exists
    // and holds its feature branch. Cleanup must fall back to the conventional
    // location so it removes the worktree and frees the branch for deletion.
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "throwaway"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let worktree = workspace.join(".knit/worktrees/throwaway/backend");
    append_line(&worktree.join("app.txt"), "throwaway change");
    knit(&workspace, ["commit", "--all", "-m", "Throwaway change"]);

    // Simulate the post-localize state: the recorded worktree path is gone.
    let bundle_path = workspace.join(".knit/bundles/throwaway.bundle.json");
    let mut bundle: Value =
        serde_json::from_str(&fs::read_to_string(&bundle_path).unwrap()).unwrap();
    bundle["repos"][0]["worktreePath"] = Value::Null;
    fs::write(&bundle_path, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();
    assert!(worktree.exists());
    assert!(git(&backend, ["branch", "--list", "knit/throwaway"]).contains("knit/throwaway"));

    let deleted = knit(
        &workspace,
        [
            "bundle",
            "delete",
            "throwaway",
            "--force",
            "--worktrees",
            "--branches",
            "--force-branches",
        ],
    );
    assert!(deleted.contains("Deleted bundle"));
    assert!(!worktree.exists());
    assert!(!git(&backend, ["branch", "--list", "knit/throwaway"]).contains("knit/throwaway"));
    assert!(!bundle_path.exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_removes_only_bundles_with_all_recorded_prs_merged() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");

    knit(&workspace, ["bundle", "merged cleanup"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
        ],
    );
    write_bundle_publications(&workspace, "merged-cleanup", "MERGED");

    knit(&workspace, ["bundle", "open cleanup"]);
    knit(
        &workspace,
        [
            "--bundle",
            "open-cleanup",
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
        ],
    );
    write_bundle_publications(&workspace, "open-cleanup", "OPEN");

    let preview = knit(&workspace, ["bundle", "prune", "--no-refresh"]);
    assert!(preview.contains("Dead bundle candidates"));
    assert!(preview.contains("merged-cleanup"));
    assert!(!preview.contains("open-cleanup"));
    assert!(workspace
        .join(".knit/bundles/merged-cleanup.bundle.json")
        .exists());

    let pruned = knit(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--apply",
            "--worktrees",
            "--branches",
        ],
    );
    // Dead work whose PRs merged is finished work: archived as history with
    // the dead reason on the ledger, never moved to the delete quarantine.
    assert!(pruned.contains("Archived bundle"));
    assert!(pruned.contains("dead bundle(s) as finished history"));
    let archived_path = workspace.join(".knit/bundles/merged-cleanup.bundle.json");
    assert!(archived_path.exists());
    assert!(!workspace
        .join(".knit/deleted/bundles/merged-cleanup.bundle.json")
        .exists());
    let archived: Value =
        serde_json::from_str(&fs::read_to_string(&archived_path).unwrap()).unwrap();
    assert_eq!(archived["state"].as_str(), Some("archived"));
    let last_node = archived["nodes"].as_array().unwrap().last().unwrap();
    assert_eq!(last_node["type"].as_str(), Some("feature.archived"));
    assert_eq!(
        last_node["message"].as_str(),
        Some("recorded PRs are merged")
    );
    assert!(!workspace
        .join(".knit/worktrees/merged-cleanup/backend")
        .exists());
    assert!(
        !git(&backend, ["branch", "--list", "knit/merged-cleanup"]).contains("knit/merged-cleanup")
    );

    assert!(workspace
        .join(".knit/bundles/open-cleanup.bundle.json")
        .exists());
    assert!(workspace
        .join(".knit/worktrees/open-cleanup/backend")
        .exists());
    assert!(git(&backend, ["branch", "--list", "knit/open-cleanup"]).contains("knit/open-cleanup"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_refreshes_stale_publication_states_by_default() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");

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
    write_bundle_publications(&workspace, "venue-capacity", "OPEN");

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fs::write(fake_gh_dir.join("merged-backend"), "").unwrap();
    fs::write(fake_gh_dir.join("merged-frontend"), "").unwrap();

    let preview = knit_with_fake_gh(&workspace, ["bundle", "prune"], &fake_bin, &fake_gh_dir);
    assert!(preview.contains("Dead bundle candidates"));
    assert!(preview.contains("venue-capacity"));

    let bundle = read_bundle(&workspace);
    assert!(bundle["publications"]
        .as_array()
        .unwrap()
        .iter()
        .all(|publication| publication["state"].as_str() == Some("MERGED")));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_removes_clean_dead_work_with_missing_publications() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");

    knit(&workspace, ["bundle", "partial landed"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
        ],
    );
    write_bundle_publications_for_repos(&workspace, "partial-landed", "MERGED", &["backend"]);

    knit(&workspace, ["bundle", "abandoned cleanup"]);
    knit(
        &workspace,
        [
            "--bundle",
            "abandoned-cleanup",
            "bundle",
            "add",
            backend.to_str().unwrap(),
        ],
    );

    knit(&workspace, ["bundle", "dirty cleanup"]);
    knit(
        &workspace,
        [
            "--bundle",
            "dirty-cleanup",
            "bundle",
            "add",
            frontend.to_str().unwrap(),
        ],
    );
    let dirty_feature = workspace.join(".knit/worktrees/dirty-cleanup/frontend");
    append_line(&dirty_feature.join("app.txt"), "dirty local edit");

    let preview = knit(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--worktrees"],
    );
    assert!(preview.contains("partial-landed"));
    assert!(preview.contains("recorded PRs are merged"));
    assert!(preview.contains("abandoned-cleanup"));
    assert!(preview.contains("no recorded PRs and no pending changes"));
    assert!(!preview.contains("dirty-cleanup"));

    // Explicit --delete keeps the old discard behavior available.
    let pruned = knit(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--apply",
            "--delete",
            "--worktrees",
            "--branches",
            "--force-branches",
        ],
    );
    assert!(pruned.contains("partial-landed"));
    assert!(pruned.contains("abandoned-cleanup"));
    assert!(pruned.contains("Pruned:"));
    assert!(!workspace
        .join(".knit/bundles/partial-landed.bundle.json")
        .exists());
    assert!(!workspace
        .join(".knit/bundles/abandoned-cleanup.bundle.json")
        .exists());
    assert!(workspace
        .join(".knit/deleted/bundles/partial-landed.bundle.json")
        .exists());
    assert!(workspace
        .join(".knit/deleted/bundles/abandoned-cleanup.bundle.json")
        .exists());
    assert!(workspace
        .join(".knit/bundles/dirty-cleanup.bundle.json")
        .exists());
    assert!(dirty_feature.exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_untracked_flag_prunes_untracked_only_dead_work() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");

    // Dead work whose only uncommitted content is an untracked file.
    knit(&workspace, ["bundle", "stray cleanup"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let stray_feature = workspace.join(".knit/worktrees/stray-cleanup/backend");
    fs::write(stray_feature.join("PROOF.md"), "untracked proof\n").unwrap();

    // Dead work with a tracked modification must stay protected even with --untracked.
    knit(&workspace, ["bundle", "dirty cleanup"]);
    knit(
        &workspace,
        [
            "--bundle",
            "dirty-cleanup",
            "bundle",
            "add",
            frontend.to_str().unwrap(),
        ],
    );
    let dirty_feature = workspace.join(".knit/worktrees/dirty-cleanup/frontend");
    append_line(&dirty_feature.join("app.txt"), "dirty local edit");

    // Default prune surfaces the untracked-only bundle separately and does not
    // treat it as a deletable candidate.
    let preview = knit(&workspace, ["bundle", "prune", "--no-refresh"]);
    assert!(preview.contains("Blocked by untracked files"));
    assert!(preview.contains("stray-cleanup"));
    assert!(!preview.contains("Dead bundle candidates"));

    // --report names every bundle and its status, including kept ones.
    let report = knit(&workspace, ["bundle", "prune", "--no-refresh", "--report"]);
    assert!(report.contains("Bundle report:"));
    assert!(report.contains("prunable with --untracked"));
    assert!(report.contains("dirty-cleanup"));
    assert!(report.contains("uncommitted tracked changes"));

    // --untracked promotes the untracked-only bundle to a real candidate while
    // still protecting the tracked-change bundle.
    let untracked_preview = knit(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--untracked"],
    );
    assert!(untracked_preview.contains("Dead bundle candidates"));
    assert!(untracked_preview.contains("stray-cleanup"));
    assert!(untracked_preview.contains("discards untracked files"));
    assert!(!untracked_preview.contains("dirty-cleanup"));

    let pruned = knit(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--untracked",
            "--apply",
            "--worktrees",
            "--branches",
            "--force-branches",
        ],
    );
    assert!(pruned.contains("stray-cleanup"));
    // Archived by default: the artifact stays as history while the generated
    // checkout (and its untracked file) is discarded.
    let stray_path = workspace.join(".knit/bundles/stray-cleanup.bundle.json");
    assert!(stray_path.exists());
    let stray: Value = serde_json::from_str(&fs::read_to_string(&stray_path).unwrap()).unwrap();
    assert_eq!(stray["state"].as_str(), Some("archived"));
    assert!(!workspace
        .join(".knit/deleted/bundles/stray-cleanup.bundle.json")
        .exists());
    assert!(!stray_feature.exists());

    // The tracked-change bundle and its worktree survive.
    assert!(workspace
        .join(".knit/bundles/dirty-cleanup.bundle.json")
        .exists());
    assert!(dirty_feature.exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_removes_orphan_worktree_dirs_without_bundle_artifacts() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "dirty active"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let active_feature = workspace.join(".knit/worktrees/dirty-active/backend");
    append_line(&active_feature.join("app.txt"), "keep me");

    let empty_orphan = workspace.join(".knit/worktrees/empty-orphan/nested/leaf");
    fs::create_dir_all(&empty_orphan).unwrap();
    let dirty_orphan = workspace.join(".knit/worktrees/dirty-orphan");
    fs::create_dir_all(&dirty_orphan).unwrap();
    fs::write(dirty_orphan.join("note.txt"), "untracked work\n").unwrap();

    // Without --worktrees the orphan dirs are still reported — the listing
    // must not claim there is nothing to prune — but nothing is removed,
    // and the suggested apply command picks up the missing flag.
    let listing = knit(&workspace, ["bundle", "prune", "--no-refresh"]);
    assert!(listing.contains("Orphan worktree dirs (pass --worktrees to remove)"));
    assert!(listing.contains("empty-orphan"));
    assert!(listing.contains("--apply --worktrees"));
    let applied_without_flag = knit(&workspace, ["bundle", "prune", "--no-refresh", "--apply"]);
    assert!(!applied_without_flag.contains("removed orphan worktree"));
    assert!(workspace.join(".knit/worktrees/empty-orphan").exists());
    assert!(dirty_orphan.exists());

    let preview = knit(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--worktrees"],
    );
    assert!(preview.contains("Orphan worktree candidates"));
    assert!(preview.contains("empty-orphan"));
    assert!(preview.contains("Blocked orphan worktrees"));
    assert!(preview.contains("dirty-orphan"));
    assert!(preview.contains("--force"));
    assert!(!preview.contains("dirty-active"));

    let pruned = knit(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--apply", "--worktrees"],
    );
    assert!(pruned.contains("removed orphan worktree"));
    assert!(!workspace.join(".knit/worktrees/empty-orphan").exists());
    assert!(dirty_orphan.exists());
    assert!(active_feature.exists());

    let forced = knit(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--apply",
            "--worktrees",
            "--force",
        ],
    );
    assert!(forced.contains("removed orphan worktree"));
    assert!(!dirty_orphan.exists());
    assert!(active_feature.exists());
    assert!(workspace
        .join(".knit/bundles/dirty-active.bundle.json")
        .exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_can_remove_generated_worktrees_local_branches_and_remote_branches() {
    let root = unique_temp_dir();
    let (backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "remote cleanup"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/remote-cleanup/backend");
    append_line(&feature.join("app.txt"), "remote cleanup change");
    knit(
        &workspace,
        ["commit", "--all", "-m", "Remote cleanup change"],
    );
    git(&feature, ["push", "origin", "knit/remote-cleanup"]);
    assert!(git_success(
        &backend_remote,
        ["rev-parse", "--verify", "refs/heads/knit/remote-cleanup"],
    ));
    assert!(git_success(
        &backend,
        [
            "rev-parse",
            "--verify",
            "refs/remotes/origin/knit/remote-cleanup",
        ],
    ));

    write_bundle_publications(&workspace, "remote-cleanup", "MERGED");
    let preview = knit(&workspace, ["bundle", "prune", "--no-refresh", "--all"]);
    assert!(preview.contains("knit bundle prune --apply --all"));

    let pruned = knit(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--apply",
            "--worktrees",
            "--branches",
            "--force-branches",
            "--remote-branches",
        ],
    );
    assert!(pruned.contains("Archived bundle"));
    assert!(pruned.contains("origin/knit/remote-cleanup"));
    assert!(!feature.exists());
    assert!(!git_success(
        &backend,
        ["rev-parse", "--verify", "refs/heads/knit/remote-cleanup"],
    ));
    assert!(!git_success(
        &backend_remote,
        ["rev-parse", "--verify", "refs/heads/knit/remote-cleanup"],
    ));
    assert!(!git_success(
        &backend,
        [
            "rev-parse",
            "--verify",
            "refs/remotes/origin/knit/remote-cleanup",
        ],
    ));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_removes_bundle_worktree_container_dir_and_agents_md() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "container cleanup"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);

    let bundle_root = workspace.join(".knit/worktrees/container-cleanup");
    let feature = bundle_root.join("backend");
    assert!(feature.exists());
    assert!(bundle_root.join("AGENTS.md").exists());
    fs::write(bundle_root.join("PR.md"), "Shared body\n").unwrap();
    fs::write(bundle_root.join("PR-backend.md"), "Backend body\n").unwrap();

    let pruned = knit(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--apply", "--worktrees"],
    );
    assert!(pruned.contains("Archived bundle"));
    assert!(pruned.contains("container-cleanup"));
    assert!(!feature.exists());
    assert!(!bundle_root.join("AGENTS.md").exists());
    assert!(!bundle_root.exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_keeps_bundles_with_unpublished_commits() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");

    // Committed (but never published) local work: clean checkout, no PRs.
    knit(&workspace, ["bundle", "quiet local work"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/quiet-local-work/backend");
    append_line(&feature.join("app.txt"), "committed but unpublished");
    knit(&workspace, ["commit", "--all", "-m", "Unpublished work"]);

    // A second bundle whose only commits live on origin: another user pushed
    // the feature branch, this workspace just tracks the bundle.
    git(&collaborator, ["checkout", "-b", "knit/remote-only-work"]);
    append_line(&collaborator.join("app.txt"), "remote unpublished work");
    git(&collaborator, ["add", "app.txt"]);
    git(&collaborator, ["commit", "-m", "Remote unpublished work"]);
    git(&collaborator, ["push", "origin", "knit/remote-only-work"]);
    knit(&workspace, ["bundle", "remote only work"]);
    knit(
        &workspace,
        [
            "--bundle",
            "remote-only-work",
            "bundle",
            "add",
            backend.to_str().unwrap(),
        ],
    );

    let report = knit(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--report", "--worktrees"],
    );
    assert!(report.contains("quiet-local-work"));
    assert!(report.contains("unpublished commits"));

    let pruned = knit(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--apply",
            "--worktrees",
            "--branches",
            "--force-branches",
        ],
    );
    assert!(!pruned.contains("deleted quiet-local-work"));
    assert!(!pruned.contains("deleted remote-only-work"));
    assert!(workspace
        .join(".knit/bundles/quiet-local-work.bundle.json")
        .exists());
    assert!(workspace
        .join(".knit/bundles/remote-only-work.bundle.json")
        .exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_offers_work_merged_on_the_fetched_base_before_the_local_base_moves() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");

    knit(&workspace, ["bundle", "merged upstream"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let merged = workspace.join(".knit/worktrees/merged-upstream/backend");
    append_line(&merged.join("app.txt"), "merged upstream");
    knit(&workspace, ["commit", "--all", "-m", "Merged upstream"]);

    knit(&workspace, ["bundle", "still open"]);
    knit(
        &workspace,
        [
            "--bundle",
            "still-open",
            "bundle",
            "add",
            backend.to_str().unwrap(),
        ],
    );
    let open = workspace.join(".knit/worktrees/still-open/backend");
    fs::write(open.join("open.txt"), "still open\n").unwrap();
    knit(
        &workspace,
        [
            "--bundle",
            "still-open",
            "commit",
            "--all",
            "-m",
            "Still open",
        ],
    );

    git(
        &collaborator,
        ["fetch", backend.to_str().unwrap(), "knit/merged-upstream"],
    );
    git(
        &collaborator,
        ["merge", "--no-ff", "--no-edit", "FETCH_HEAD"],
    );
    git(&collaborator, ["push", "origin", "main"]);
    git(&backend, ["fetch", "origin"]);
    assert_ne!(
        git(&backend, ["rev-parse", "main"]),
        git(&backend, ["rev-parse", "origin/main"])
    );

    let preview = knit(&workspace, ["bundle", "prune", "--no-refresh", "--report"]);
    let line = |bundle: &str| {
        preview
            .lines()
            .find(|line| line.contains(bundle))
            .unwrap_or_else(|| panic!("{bundle} missing: {preview}"))
            .to_owned()
    };
    assert!(
        !line("merged-upstream").contains("unpublished commits"),
        "{preview}"
    );
    assert!(
        line("still-open").contains("unpublished commits"),
        "{preview}"
    );
    assert!(preview.contains("Dead bundle candidates"), "{preview}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_keeps_finished_bundles_unless_archived_flag() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    // Finished work: archived with no PRs recorded — history, not dead work.
    knit(&workspace, ["bundle", "finished work"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    knit(&workspace, ["bundle", "archive", "finished-work"]);

    // Dead work: open bundle whose recorded PRs are all merged.
    knit(&workspace, ["bundle", "dead work"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    write_bundle_publications(&workspace, "dead-work", "MERGED");

    let preview = knit(&workspace, ["bundle", "prune", "--no-refresh"]);
    assert!(preview.contains("Kept 1 finished"));
    assert!(preview.contains("dead-work"));
    assert!(!preview.contains("finished-work"));

    let pruned = knit(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--apply", "--worktrees"],
    );
    assert!(pruned.contains("dead-work"));
    assert!(workspace
        .join(".knit/bundles/finished-work.bundle.json")
        .exists());
    // The dead bundle is archived in place, joining the finished history.
    let dead_path = workspace.join(".knit/bundles/dead-work.bundle.json");
    assert!(dead_path.exists());
    let dead: Value = serde_json::from_str(&fs::read_to_string(&dead_path).unwrap()).unwrap();
    assert_eq!(dead["state"].as_str(), Some("archived"));

    // Pruning finished bundles discards history, so it demands --delete.
    let missing_delete = knit_fails(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--archived", "--apply"],
    );
    assert!(missing_delete.contains("--delete"), "{missing_delete}");

    // Explicit opt-in discards the finished artifacts too.
    let pruned_finished = knit(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--archived",
            "--delete",
            "--apply",
            "--worktrees",
        ],
    );
    assert!(pruned_finished.contains("finished-work"));
    assert!(!workspace
        .join(".knit/bundles/finished-work.bundle.json")
        .exists());
    assert!(workspace
        .join(".knit/deleted/bundles/finished-work.bundle.json")
        .exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_archives_remote_orphan_records_instead_of_deleting() {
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

    // Author a bundle with merged PRs, capture its artifact as the remote
    // record's payload, then erase it locally: the classic orphan — the
    // remote record is the last remaining trace of this shipped work.
    knit(&workspace, ["bundle", "shipped old", "--repo", "backend"]);
    write_bundle_publications(&workspace, "shipped-old", "MERGED");
    let artifact_path = workspace.join(".knit/bundles/shipped-old.bundle.json");
    let payload = fs::read_to_string(&artifact_path).unwrap();
    knit(
        &workspace,
        ["bundle", "delete", "shipped-old", "--force", "--worktrees"],
    );
    fs::remove_dir_all(workspace.join(".knit/deleted")).ok();

    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    let export = format!(
        "{{\"data\":{{\"project\":{{\"slug\":\"demo\"}},\"knitProject\":null,\"repositories\":[],\"bundles\":[{{\"id\":\"rb-shipped-old\",\"slug\":\"shipped-old\",\"lifecycleState\":\"open\",\"currentArtifact\":{{\"artifactHash\":\"h1\",\"payload\":{payload}}}}}],\"historyEvents\":[]}}}}"
    );
    fs::write(fake_dir.join("export.json"), export).unwrap();
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let pruned = knit_with_env(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--apply",
            "--remote-bundles",
        ],
        &env,
    );
    assert!(pruned.contains("archived remote bundle"), "{pruned}");

    // The record was archived — never deleted.
    assert!(fake_dir.join("archived-rb-shipped-old").exists());
    assert!(!fake_dir.join("deleted-rb-shipped-old").exists());

    fs::remove_dir_all(root).unwrap();
}

/// With the slim export the orphan scan gets no payloads, so it fetches the
/// artifact of each candidate record on its own to classify its PRs.
#[test]
fn prune_fetches_remote_orphan_artifacts_from_a_slim_export() {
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

    knit(&workspace, ["bundle", "shipped old", "--repo", "backend"]);
    write_bundle_publications(&workspace, "shipped-old", "MERGED");
    let artifact_path = workspace.join(".knit/bundles/shipped-old.bundle.json");
    let payload = fs::read_to_string(&artifact_path).unwrap();
    knit(
        &workspace,
        ["bundle", "delete", "shipped-old", "--force", "--worktrees"],
    );
    fs::remove_dir_all(workspace.join(".knit/deleted")).ok();

    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    // The export identifies the artifact but carries no payload; the payload
    // is only available from the per-bundle route.
    let export = "{\"data\":{\"project\":{\"slug\":\"demo\"},\"knitProject\":null,\"repositories\":[],\"bundles\":[{\"id\":\"rb-shipped-old\",\"slug\":\"shipped-old\",\"lifecycleState\":\"open\",\"currentArtifact\":{\"artifactHash\":\"h1\",\"sizeBytes\":42}}],\"historyEvents\":[]}}";
    fs::write(fake_dir.join("export.json"), export).unwrap();
    fs::write(
        fake_dir.join("bundle-rb-shipped-old.json"),
        format!(
            "{{\"data\":{{\"id\":\"rb-shipped-old\",\"slug\":\"shipped-old\",\"currentArtifact\":{{\"artifactHash\":\"h1\",\"payload\":{payload}}}}}}}"
        ),
    )
    .unwrap();
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let pruned = knit_with_env(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--apply",
            "--remote-bundles",
        ],
        &env,
    );
    assert!(pruned.contains("archived remote bundle"), "{pruned}");
    assert!(fake_dir.join("archived-rb-shipped-old").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn delete_archives_the_remote_bundle_record() {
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
    knit(&workspace, ["bundle", "dead work", "--repo", "backend"]);

    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    let export = "{\"data\":{\"project\":{\"slug\":\"demo\"},\"knitProject\":null,\"repositories\":[],\"bundles\":[{\"id\":\"rb-dead-work\",\"slug\":\"dead-work\",\"lifecycleState\":\"open\",\"currentArtifact\":null}],\"historyEvents\":[]}}";
    fs::write(fake_dir.join("export.json"), export).unwrap();
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let deleted = knit_with_env(
        &workspace,
        ["bundle", "delete", "dead-work", "--force", "--worktrees"],
        &env,
    );
    assert!(deleted.contains("archived remote bundle"), "{deleted}");

    // The local delete mirrored as an archive — never a remote deletion.
    assert!(fake_dir.join("archived-rb-dead-work").exists());
    assert!(!fake_dir.join("deleted-rb-dead-work").exists());
    assert!(workspace
        .join(".knit/deleted/bundles/dead-work.bundle.json")
        .exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_archives_quarantined_remote_records_without_recorded_prs() {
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

    // Delete a never-published bundle before any remote exists: the remote
    // record keeps reading "open" and, with no recorded PRs, the publication
    // classifier alone would keep it as possible work in progress forever.
    knit(
        &workspace,
        ["bundle", "abandoned work", "--repo", "backend"],
    );
    knit(
        &workspace,
        [
            "bundle",
            "delete",
            "abandoned-work",
            "--force",
            "--worktrees",
        ],
    );
    assert!(workspace
        .join(".knit/deleted/bundles/abandoned-work.bundle.json")
        .exists());

    let fake_dir = root.join("fake-remote");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    let export = "{\"data\":{\"project\":{\"slug\":\"demo\"},\"knitProject\":null,\"repositories\":[],\"bundles\":[{\"id\":\"rb-abandoned-work\",\"slug\":\"abandoned-work\",\"lifecycleState\":\"open\",\"currentArtifact\":null},{\"id\":\"rb-already-archived\",\"slug\":\"other-work\",\"lifecycleState\":\"archived\",\"currentArtifact\":null}],\"historyEvents\":[]}}";
    fs::write(fake_dir.join("export.json"), export).unwrap();
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    let env = [("KNIT_REMOTE_TOKEN", "test-token")];

    let pruned = knit_with_env(
        &workspace,
        [
            "bundle",
            "prune",
            "--no-refresh",
            "--apply",
            "--remote-bundles",
        ],
        &env,
    );
    assert!(pruned.contains("local bundle was deleted"), "{pruned}");

    // The quarantined record was archived; the already-archived one was left alone.
    assert!(fake_dir.join("archived-rb-abandoned-work").exists());
    assert!(!fake_dir.join("deleted-rb-abandoned-work").exists());
    assert!(!fake_dir.join("archived-rb-already-archived").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_keeps_finished_bundles_unscanned() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");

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
    write_bundle_publications(&workspace, "venue-capacity", "OPEN");
    knit(&workspace, ["bundle", "archive", "venue-capacity"]);

    // The fake host would report both PRs merged — but an archived bundle is
    // finished history, so a default prune must not contact the host for it
    // (or rewrite its artifact) at all.
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fs::write(fake_gh_dir.join("merged-backend"), "").unwrap();
    fs::write(fake_gh_dir.join("merged-frontend"), "").unwrap();

    let artifact_path = workspace.join(".knit/bundles/venue-capacity.bundle.json");
    let before = fs::read_to_string(&artifact_path).unwrap();

    let listing = knit_with_fake_gh(&workspace, ["bundle", "prune"], &fake_bin, &fake_gh_dir);
    assert!(listing.contains("Kept 1 finished"));
    assert!(!listing.contains("venue-capacity"));

    assert_eq!(fs::read_to_string(&artifact_path).unwrap(), before);
    let bundle = read_bundle(&workspace);
    assert!(bundle["publications"]
        .as_array()
        .unwrap()
        .iter()
        .all(|publication| publication["state"].as_str() == Some("OPEN")));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_refresh_rewrites_artifacts_only_when_reviews_changed() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");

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
    write_bundle_publications(&workspace, "venue-capacity", "OPEN");

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fs::write(fake_gh_dir.join("merged-backend"), "").unwrap();
    fs::write(fake_gh_dir.join("merged-frontend"), "").unwrap();

    // The first refresh observes OPEN -> MERGED and must persist it.
    let first = knit_with_fake_gh(&workspace, ["bundle", "prune"], &fake_bin, &fake_gh_dir);
    assert!(first.contains("venue-capacity"));
    let bundle = read_bundle(&workspace);
    assert!(bundle["publications"]
        .as_array()
        .unwrap()
        .iter()
        .all(|publication| publication["state"].as_str() == Some("MERGED")));

    // The second refresh observes exactly the recorded reviews; the artifact
    // (including its timestamps) must stay byte-identical.
    let artifact_path = workspace.join(".knit/bundles/venue-capacity.bundle.json");
    let before = fs::read_to_string(&artifact_path).unwrap();
    knit_with_fake_gh(&workspace, ["bundle", "prune"], &fake_bin, &fake_gh_dir);
    assert_eq!(fs::read_to_string(&artifact_path).unwrap(), before);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bundle_prune_refresh_warns_once_per_forge_on_auth_failure() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");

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

    // Point both repos at Bitbucket with recorded OPEN reviews. With no
    // Bitbucket credentials the refresh fails identically for every PR on the
    // host, so prune must warn once for the forge, not once per repo.
    let artifact_path = workspace.join(".knit/bundles/venue-capacity.bundle.json");
    let mut bundle: Value =
        serde_json::from_str(&fs::read_to_string(&artifact_path).unwrap()).unwrap();
    let mut publications = Vec::new();
    for repo in bundle["repos"].as_array_mut().unwrap() {
        let repo_id = repo["id"].as_str().unwrap().to_string();
        repo["remote"] = serde_json::json!(format!("https://bitbucket.org/acme/{repo_id}.git"));
        publications.push(serde_json::json!({
            "repoId": repo_id,
            "provider": "bitbucket",
            "kind": "pull_request",
            "number": 1,
            "url": format!("https://bitbucket.org/acme/{repo_id}/pull-requests/1"),
            "baseBranch": repo["baseBranch"],
            "headBranch": repo["featureBranch"],
            "state": "OPEN",
            "updatedAt": "2026-05-22T00:00:00.000Z"
        }));
    }
    bundle["publications"] = serde_json::json!(publications);
    fs::write(
        &artifact_path,
        format!("{}\n", serde_json::to_string_pretty(&bundle).unwrap()),
    )
    .unwrap();
    git(
        &backend,
        [
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/backend.git",
        ],
    );
    git(
        &frontend,
        [
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/frontend.git",
        ],
    );

    let (_, warnings, success) = knit_split_output(
        &workspace,
        &["bundle", "prune"],
        &[
            ("KNIT_BITBUCKET_ACCESS_TOKEN", ""),
            ("KNIT_BITBUCKET_EMAIL", ""),
            ("KNIT_BITBUCKET_API_TOKEN", ""),
        ],
    );
    assert!(success, "{warnings}");
    assert_eq!(
        warnings
            .matches("bitbucket: authentication failed during prune refresh")
            .count(),
        1,
        "{warnings}"
    );
    assert!(warnings.contains("Skipping further bitbucket refreshes"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clean_archived_prunes_stale_registrations_and_sweeps_container_leftovers() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "residue sweep"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let container = workspace.join(".knit/worktrees/residue-sweep");
    let feature = container.join("backend");
    assert!(feature.exists());
    knit(
        &workspace,
        ["bundle", "archive", "residue-sweep", "--keep-worktrees"],
    );

    // The checkout is deleted by hand, leaving git with a stale worktree
    // registration, and an agent left notes next to it.
    fs::remove_dir_all(&feature).unwrap();
    assert!(git(&backend, ["worktree", "list", "--porcelain"]).contains("prunable"));
    let notes = container.join("notes");
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join("PORT-REPORT.md"), "findings\n").unwrap();

    // The stale registration is pruned but the stray files are preserved and
    // named, with the command that removes them.
    let cleaned = knit(&workspace, ["clean", "--archived", "--worktrees"]);
    assert!(cleaned.contains("worktree already missing"));
    assert!(cleaned.contains("leftover directory kept"), "{cleaned}");
    // Windows mixes both separators in a joined path.
    let slashes = |text: &str| text.replace('\\', "/");
    assert!(
        slashes(&cleaned).contains(&slashes(&notes.display().to_string())),
        "{cleaned}"
    );
    assert!(cleaned.contains("(1 file, 9 B)"), "{cleaned}");
    assert!(
        cleaned.contains("knit clean --archived --worktrees --leftovers"),
        "{cleaned}"
    );
    assert!(!git(&backend, ["worktree", "list", "--porcelain"]).contains("prunable"));
    assert!(notes.join("PORT-REPORT.md").exists());
    let bundle: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/residue-sweep.bundle.json")).unwrap(),
    )
    .unwrap();
    assert!(bundle["repos"][0]["worktreePath"].is_null());

    // --force is about checkouts; it does not discard stray files.
    knit(
        &workspace,
        ["clean", "--archived", "--worktrees", "--force"],
    );
    assert!(notes.join("PORT-REPORT.md").exists());

    // --leftovers discards the stray files and the container with them.
    let swept = knit(
        &workspace,
        ["clean", "--archived", "--worktrees", "--leftovers"],
    );
    assert!(swept.contains("removed leftover directory"), "{swept}");
    assert!(!container.exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clean_archived_leftovers_never_touch_real_checkouts() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");
    let worktrees = workspace.join(".knit/worktrees");

    // A finished bundle whose recorded checkout lost its `.git` but kept files.
    knit(&workspace, ["bundle", "lost git"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let lost = worktrees.join("lost-git/backend");
    knit(
        &workspace,
        ["bundle", "archive", "lost-git", "--keep-worktrees"],
    );
    fs::remove_file(lost.join(".git")).unwrap();
    fs::write(lost.join("build.log"), "output\n").unwrap();

    // Another finished bundle with a dirty real checkout.
    knit(&workspace, ["bundle", "dirty kept"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let dirty = worktrees.join("dirty-kept/backend");
    knit(
        &workspace,
        ["bundle", "archive", "dirty-kept", "--keep-worktrees"],
    );
    append_line(&dirty.join("app.txt"), "uncommitted");

    // What a deleted bundle left: an empty directory in a container with no artifact.
    let deleted = worktrees.join("deleted-bundle");
    fs::create_dir_all(deleted.join("backend/empty")).unwrap();

    let cleaned = knit_fails(&workspace, ["clean", "--archived", "--worktrees"]);
    assert!(lost.join("build.log").exists(), "{cleaned}");
    // Windows mixes both separators in a joined path.
    let slashes = |text: &str| text.replace('\\', "/");
    assert!(
        slashes(&cleaned).contains(&slashes(&lost.display().to_string())),
        "{cleaned}"
    );
    assert!(cleaned.contains("(2 files, 15 B)"), "{cleaned}");
    assert!(
        cleaned.contains("knit clean --archived --worktrees --leftovers"),
        "{cleaned}"
    );
    assert!(
        cleaned.contains("removed empty leftover directory"),
        "{cleaned}"
    );
    assert!(!deleted.exists(), "{cleaned}");

    let swept = knit_fails(
        &workspace,
        ["clean", "--archived", "--worktrees", "--leftovers"],
    );
    assert!(
        swept.contains("contains modified or untracked files"),
        "{swept}"
    );
    assert!(!worktrees.join("lost-git").exists(), "{swept}");
    assert!(
        fs::read_to_string(dirty.join("app.txt"))
            .unwrap()
            .contains("uncommitted"),
        "{swept}"
    );

    let refused = knit_fails(&workspace, ["clean", "--worktrees", "--leftovers"]);
    assert!(refused.contains("--leftovers only applies"), "{refused}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clean_sweeps_leftover_checkout_of_a_repo_the_bundle_no_longer_tracks() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "untracked leftover"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let container = workspace.join(".knit/worktrees/untracked-leftover");
    let feature = container.join("backend");
    assert!(feature.exists());

    // Drop the repo from the artifact while its checkout survives on disk,
    // the shape an interrupted `bundle remove` or a hand-edited artifact
    // leaves behind.
    let artifact = workspace.join(".knit/bundles/untracked-leftover.bundle.json");
    let mut bundle: Value = serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    bundle["repos"] = serde_json::json!([]);
    fs::write(&artifact, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();

    let cleaned = knit(&workspace, ["clean", "--worktrees"]);
    assert!(cleaned.contains("removed leftover worktree"));
    assert!(!feature.exists());
    assert!(!container.exists());
    assert!(!git(&backend, ["worktree", "list", "--porcelain"]).contains("prunable"));
    assert!(
        git(&backend, ["branch", "--list", "knit/untracked-leftover"])
            .contains("knit/untracked-leftover")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_lists_and_cleans_finished_bundles_with_worktrees_on_disk() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "kept checkout"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let container = workspace.join(".knit/worktrees/kept-checkout");
    assert!(container.join("backend").exists());
    knit(
        &workspace,
        ["bundle", "archive", "kept-checkout", "--keep-worktrees"],
    );

    // The scan names the residue and points at --worktrees, without
    // touching the finished artifact.
    let scan = knit(&workspace, ["bundle", "prune", "--no-refresh"]);
    assert!(scan.contains("Finished bundles with worktrees still on disk"));
    assert!(scan.contains("kept-checkout"));
    assert!(scan.contains("--worktrees"));
    assert!(container.join("backend").exists());

    let applied = knit(
        &workspace,
        ["bundle", "prune", "--no-refresh", "--apply", "--worktrees"],
    );
    assert!(applied.contains("Cleaned: worktrees of 1 finished bundle(s)"));
    assert!(!container.exists());
    assert!(workspace
        .join(".knit/bundles/kept-checkout.bundle.json")
        .exists());
    assert!(knit(&workspace, ["bundle", "list", "--archived"]).contains("kept-checkout"));
    assert!(
        git(&backend, ["branch", "--list", "knit/kept-checkout"]).contains("knit/kept-checkout")
    );

    // A second scan has nothing left to report.
    let rescan = knit(&workspace, ["bundle", "prune", "--no-refresh"]);
    assert!(!rescan.contains("Finished bundles with worktrees still on disk"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clean_finishes_a_worktree_removal_git_could_not_complete() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_repo(&backend, "backend");

    knit(&workspace, ["bundle", "interrupted removal"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let container = workspace.join(".knit/worktrees/interrupted-removal");
    let feature = container.join("backend");
    assert!(feature.exists());
    knit(
        &workspace,
        [
            "bundle",
            "archive",
            "interrupted-removal",
            "--keep-worktrees",
        ],
    );

    // What `git worktree remove` leaves when a process keeps writing into
    // the checkout while it deletes it: git has dropped the `.git` link and
    // its own record, then failed with "Directory not empty", leaving tracked
    // files and the writer's output behind.
    fs::remove_file(feature.join(".git")).unwrap();
    git(&backend, ["worktree", "prune"]);
    fs::create_dir_all(feature.join(".vite/deps")).unwrap();
    fs::write(feature.join(".vite/deps/chunk.js"), "cache\n").unwrap();
    assert!(!git(&backend, ["worktree", "list", "--porcelain"]).contains("interrupted-removal"));
    let scan = knit(&workspace, ["bundle", "prune", "--no-refresh"]);
    assert!(scan.contains("Finished bundles with worktrees still on disk"));

    // A later run cannot tell those files from work nothing else records, so
    // it names the directory instead of failing on "not a working tree", and
    // removes it only when asked to.
    let cleaned = knit(&workspace, ["clean", "--archived", "--worktrees"]);
    assert!(cleaned.contains("leftover directory kept"), "{cleaned}");
    assert!(feature.join(".vite/deps/chunk.js").exists());
    let cleaned = knit(
        &workspace,
        ["clean", "--archived", "--worktrees", "--leftovers"],
    );
    assert!(cleaned.contains("removed leftover directory"), "{cleaned}");
    assert!(!feature.exists());
    assert!(!container.exists());
    let rescan = knit(&workspace, ["bundle", "prune", "--no-refresh"]);
    assert!(!rescan.contains("Finished bundles with worktrees still on disk"));
    assert!(
        git(&backend, ["branch", "--list", "knit/interrupted-removal"])
            .contains("knit/interrupted-removal")
    );

    fs::remove_dir_all(root).unwrap();
}
