mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};

struct MergedBase {
    root: PathBuf,
    workspace: PathBuf,
    feature: PathBuf,
    fake_bin: PathBuf,
    fake_gh_dir: PathBuf,
}

/// A published one-repo bundle whose base then gained a commit adding `base.txt`.
fn published_bundle_behind_its_base() -> MergedBase {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&feature.join("app.txt"), "feature update");
    knit(&workspace, ["commit", "--all", "-m", "Feature update"]);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    fs::write(collaborator.join("base.txt"), "upstream change\n").unwrap();
    git(&collaborator, ["add", "base.txt"]);
    git(&collaborator, ["commit", "-m", "Upstream change"]);
    git(&collaborator, ["push", "origin", "main"]);
    MergedBase {
        root,
        workspace,
        feature,
        fake_bin,
        fake_gh_dir,
    }
}

fn revert_latest_entry_restores(workspace: &Path, feature: &Path, before_merge: &str) {
    let reverted = read_bundle(workspace)["headNodeId"]
        .as_str()
        .unwrap()
        .to_owned();
    knit(workspace, ["revert", "HEAD"]);
    knit(workspace, ["revert", "HEAD", "--apply"]);

    assert!(!feature.join("base.txt").exists());
    assert_eq!(git(feature, ["diff", before_merge, "HEAD"]), "");
    let bundle = read_bundle(workspace);
    let latest = bundle["nodes"].as_array().unwrap().last().unwrap();
    assert_eq!(latest["type"].as_str(), Some("revert.group"));
    assert_eq!(latest["targetNodeId"].as_str(), Some(&*reverted));
    let head = git(feature, ["rev-parse", "HEAD"]);
    assert_eq!(bundle["repos"][0]["headSha"].as_str(), Some(head.trim()));
}

#[test]
fn reverting_a_land_update_undoes_the_merge_it_recorded() {
    let f = published_bundle_behind_its_base();
    let before_merge = git(&f.feature, ["rev-parse", "HEAD"]).trim().to_owned();
    knit_with_fake_gh(
        &f.workspace,
        ["land", "update"],
        &f.fake_bin,
        &f.fake_gh_dir,
    );
    assert!(f.feature.join("base.txt").exists());

    revert_latest_entry_restores(&f.workspace, &f.feature, &before_merge);
    fs::remove_dir_all(f.root).unwrap();
}

#[test]
fn reverting_a_recorded_hand_merge_of_the_base_undoes_it() {
    let f = published_bundle_behind_its_base();
    let before_merge = git(&f.feature, ["rev-parse", "HEAD"]).trim().to_owned();
    git(&f.feature, ["fetch", "origin"]);
    git(&f.feature, ["merge", "--no-ff", "--no-edit", "origin/main"]);
    knit(&f.workspace, ["sync"]);
    assert!(f.feature.join("base.txt").exists());

    revert_latest_entry_restores(&f.workspace, &f.feature, &before_merge);
    fs::remove_dir_all(f.root).unwrap();
}
