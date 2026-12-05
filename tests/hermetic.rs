mod common;
use common::*;
use std::fs;

// The only test in this binary that changes the process environment; the
// fixture test below spawns through `hermetic`, which overrides these anyway.
#[test]
fn injected_git_config_reaches_neither_fixture_git_nor_knit() {
    let root = unique_temp_dir();
    let hooks = root.join("injected-hooks");
    fs::create_dir_all(&hooks).unwrap();
    std::env::set_var("GIT_CONFIG_COUNT", "1");
    std::env::set_var("GIT_CONFIG_KEY_0", "core.hooksPath");
    std::env::set_var("GIT_CONFIG_VALUE_0", &hooks);
    std::env::set_var("GIT_CONFIG_PARAMETERS", "'user.name'='Injected'");
    std::env::set_var("GIT_EDITOR", "false");
    std::env::set_var("GIT_AUTHOR_NAME", "Injected Author");

    let repo = root.join("backend");
    init_repo(&repo, "backend");
    assert!(!git_success(&repo, ["config", "--get", "core.hooksPath"]));
    assert_eq!(
        git(&repo, ["log", "-1", "--format=%an"]).trim(),
        "Knit Smoke"
    );

    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "hermetic check"]);
    knit(&workspace, ["bundle", "add", repo.to_str().unwrap()]);
    let output = knit_command(
        &workspace,
        [
            "run",
            "--repo",
            "backend",
            "--",
            "git",
            "config",
            "--get-regexp",
            "^(core\\.hookspath|user\\.name)$",
        ],
        &[],
    )
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("hookspath"), "{stdout}");
    assert!(!stdout.contains("Injected"), "{stdout}");
}

#[test]
fn copied_remote_fixtures_track_their_own_bare_repository() {
    let first_root = unique_temp_dir();
    let second_root = unique_temp_dir();
    let (_, first_local, _) = init_remote_repo(&first_root, "copied");
    let (remote, local, collaborator) = init_remote_repo(&second_root, "copied");

    for checkout in [&local, &collaborator] {
        assert_eq!(
            git(checkout, ["remote", "get-url", "origin"]).trim(),
            remote.to_str().unwrap()
        );
        assert_eq!(
            git(checkout, ["rev-parse", "origin/main"]),
            git(&remote, ["rev-parse", "main"])
        );
        assert_eq!(git(checkout, ["status", "--porcelain"]), "");
        assert!(git_success(checkout, ["diff-index", "--quiet", "HEAD"]));
    }
    assert_eq!(
        fs::read_to_string(local.join("app.txt")).unwrap(),
        "copied\n"
    );
    assert_eq!(
        git(&local, ["log", "-1", "--format=%s"]).trim(),
        "Initial copied"
    );

    append_line(&local.join("app.txt"), "pushed");
    git(&local, ["commit", "-am", "Second"]);
    git(&local, ["push", "origin", "main"]);
    assert_eq!(
        git(&remote, ["rev-parse", "main"]),
        git(&local, ["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(&first_root.join("copied.git"), ["rev-parse", "main"]),
        git(&first_local, ["rev-parse", "HEAD"])
    );
}
