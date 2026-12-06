mod common;

use common::*;
use std::fs;

#[test]
fn cherrypicking_a_recorded_merge_of_the_base_brings_in_what_it_merged() {
    let root = unique_temp_dir();
    let (_remote, backend, collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "source"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    knit(&workspace, ["bundle", "picked"]);
    knit(
        &workspace,
        [
            "--bundle",
            "picked",
            "bundle",
            "add",
            backend.to_str().unwrap(),
        ],
    );

    fs::write(collaborator.join("base.txt"), "upstream change\n").unwrap();
    git(&collaborator, ["add", "base.txt"]);
    git(&collaborator, ["commit", "-m", "Upstream change"]);
    git(&collaborator, ["push", "origin", "main"]);

    let source = workspace.join(".knit/worktrees/source/backend");
    append_line(&source.join("app.txt"), "source change");
    git(&source, ["commit", "-am", "Source change"]);
    git(&source, ["fetch", "origin"]);
    git(&source, ["merge", "--no-ff", "--no-edit", "origin/main"]);
    knit(&workspace, ["--bundle", "source", "sync"]);
    let merge = git(&source, ["rev-parse", "HEAD"]).trim().to_owned();

    let output = knit(
        &workspace,
        [
            "--bundle",
            "picked",
            "cherrypick",
            "--from",
            "source",
            &merge,
        ],
    );

    let picked = workspace.join(".knit/worktrees/picked/backend");
    assert!(picked.join("base.txt").exists(), "{output}");
    assert!(!fs::read_to_string(picked.join("app.txt"))
        .unwrap()
        .contains("source change"));
    assert_eq!(
        git(&picked, ["rev-list", "--count", "--merges", "HEAD"]),
        "0\n"
    );
    fs::remove_dir_all(root).unwrap();
}
