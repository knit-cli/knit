mod common;

use common::*;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn knit_command(cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_knit"));
    command
        .args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("KNIT_HOME", isolated_knit_home())
        .env("GIT_CONFIG_GLOBAL", isolated_git_config_global())
        .env_remove("KNIT_BUNDLE")
        .env_remove("KNIT_SESSION")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL");
    command
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn project_workspace(root: &Path) -> PathBuf {
    let workspace = root.join("workspace");
    setup_three_repo_project(&workspace, root);
    workspace
}

fn ledger_path(workspace: &Path) -> PathBuf {
    workspace.join(".knit/history/demo.history.jsonl")
}

fn ledger_events(workspace: &Path) -> Vec<Value> {
    fs::read_to_string(ledger_path(workspace))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn group_messages(workspace: &Path, bundle: &str) -> Vec<String> {
    let path = workspace.join(format!(".knit/bundles/{bundle}.bundle.json"));
    let artifact: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    artifact["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["type"] == "commit.group")
        .filter_map(|node| node["message"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn parallel_commits_in_one_bundle_over_a_dead_lock_are_all_recorded() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    knit(
        &workspace,
        [
            "bundle", "race", "--repo", "backend", "--repo", "frontend", "--repo", "docs",
        ],
    );
    let repos = ["backend", "frontend", "docs"];
    for repo in repos {
        append_line(
            &workspace.join(format!(".knit/worktrees/race/{repo}/app.txt")),
            "parallel",
        );
    }
    // A crashed Knit left its pid in the lock file.
    let lock = workspace.join(".knit/locks/race.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    fs::write(&lock, exited_process_pid().to_string()).unwrap();

    let children = repos
        .iter()
        .map(|repo| {
            let message = format!("parallel {repo}");
            knit_command(
                &workspace,
                &["--bundle", "race", "commit", "--all", "-m", &message, repo],
            )
            .spawn()
            .unwrap()
        })
        .collect::<Vec<_>>();
    for (repo, child) in repos.iter().zip(children) {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{repo}: {}", text(&output));
    }
    let recorded = group_messages(&workspace, "race");
    for repo in repos {
        assert!(
            recorded.contains(&format!("parallel {repo}")),
            "{repo} missing from {recorded:?}"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn parallel_commits_in_separate_bundles_all_succeed() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    let bundles = ["one", "two", "three", "four"];
    for bundle in bundles {
        knit(&workspace, ["bundle", bundle, "--repo", "backend"]);
        append_line(
            &workspace.join(format!(".knit/worktrees/{bundle}/backend/app.txt")),
            bundle,
        );
    }
    let children = bundles
        .iter()
        .map(|bundle| {
            let message = format!("work in {bundle}");
            knit_command(
                &workspace,
                &["--bundle", bundle, "commit", "--all", "-m", &message],
            )
            .spawn()
            .unwrap()
        })
        .collect::<Vec<_>>();
    for (bundle, child) in bundles.iter().zip(children) {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{bundle}: {}", text(&output));
        assert!(group_messages(&workspace, bundle).contains(&format!("work in {bundle}")));
    }
    let events = ledger_events(&workspace);
    for bundle in bundles {
        assert!(events
            .iter()
            .any(|event| event["bundleId"] == bundle && event["kind"] == "commit.recorded"));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_commit_over_a_torn_ledger_tail_succeeds_and_repairs_it() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    knit(&workspace, ["bundle", "torn", "--repo", "backend"]);
    let checkout = workspace.join(".knit/worktrees/torn/backend");
    let mut ledger = fs::read_to_string(ledger_path(&workspace)).unwrap();
    ledger.push_str("{\"eventId\":\"interrupted\",\"kind\":\"commi");
    fs::write(ledger_path(&workspace), &ledger).unwrap();

    let log = knit(&workspace, ["--bundle", "torn", "log"]);
    assert!(!log.contains("invalid history event"), "{log}");

    append_line(&checkout.join("app.txt"), "after torn");
    let output = knit_command(
        &workspace,
        &["--bundle", "torn", "commit", "--all", "-m", "after torn"],
    )
    .output()
    .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let events = ledger_events(&workspace);
    assert!(events.iter().any(|event| event["message"] == "after torn"));
    assert!(!fs::read_to_string(ledger_path(&workspace))
        .unwrap()
        .contains("interrupted"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_save_while_history_is_locked_warns_and_refresh_records_it_later() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    knit(&workspace, ["bundle", "busy", "--repo", "backend"]);
    append_line(
        &workspace.join(".knit/worktrees/busy/backend/app.txt"),
        "while locked",
    );

    let held = hold_knit_lock(&workspace.join(".knit/locks/history-demo.lock"));
    let output = knit_command(
        &workspace,
        &["--bundle", "busy", "commit", "--all", "-m", "while locked"],
    )
    .env("KNIT_LOCK_WAIT_SECONDS", "1")
    .output()
    .unwrap();
    drop(held);
    let printed = text(&output);
    assert!(output.status.success(), "{printed}");
    assert!(printed.contains("was saved"), "{printed}");
    assert!(printed.contains("knit history refresh"), "{printed}");
    assert!(group_messages(&workspace, "busy").contains(&"while locked".to_string()));
    assert!(!ledger_events(&workspace)
        .iter()
        .any(|event| event["message"] == "while locked"));

    let refreshed = knit(&workspace, ["history", "refresh"]);
    assert!(!refreshed.contains(" 0 new event"), "{refreshed}");
    assert!(ledger_events(&workspace)
        .iter()
        .any(|event| event["message"] == "while locked" && event["kind"] == "commit.recorded"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn knit_bundle_naming_another_bundle_than_the_worktree_is_refused() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    knit(&workspace, ["bundle", "alpha", "--repo", "backend"]);
    knit(&workspace, ["bundle", "beta", "--repo", "backend"]);
    let beta = workspace.join(".knit/worktrees/beta/backend");
    append_line(&beta.join("app.txt"), "beta change");

    let refused = knit_fails_with_env(
        &beta,
        ["commit", "--all", "-m", "meant for beta"],
        &[("KNIT_BUNDLE", "alpha")],
    );
    assert!(
        refused.contains("`alpha`") && refused.contains("`beta`"),
        "{refused}"
    );
    assert!(refused.contains("--bundle"), "{refused}");
    assert!(!group_messages(&workspace, "alpha").contains(&"meant for beta".to_string()));

    knit_with_env(
        &beta,
        ["commit", "--all", "-m", "meant for beta"],
        &[("KNIT_BUNDLE", "beta")],
    );
    assert!(group_messages(&workspace, "beta").contains(&"meant for beta".to_string()));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn doctor_reports_a_worktree_whose_git_directory_is_gone() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    knit(&workspace, ["bundle", "lost", "--repo", "backend"]);
    assert!(knit(&workspace, ["doctor"]).contains("Knit doctor: ok"));
    let admin = root.join("backend/.git/worktrees");
    for entry in fs::read_dir(&admin).unwrap() {
        fs::remove_dir_all(entry.unwrap().path()).unwrap();
    }
    let doctor = knit_fails(&workspace, ["doctor"]);
    assert!(doctor.contains("lost its git directory"), "{doctor}");
    assert!(
        doctor.contains("knit --bundle lost bundle worktree"),
        "{doctor}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn doctor_reports_worktree_directories_no_open_bundle_owns() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    knit(&workspace, ["bundle", "done", "--repo", "backend"]);
    knit(
        &workspace,
        ["bundle", "archive", "done", "--keep-worktrees"],
    );
    assert!(knit(&workspace, ["doctor"]).contains("Knit doctor: ok"));
    // The artifact no longer records the checkout it left behind.
    let artifact = workspace.join(".knit/bundles/done.bundle.json");
    let mut bundle: Value = serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    bundle["repos"][0]["worktreePath"] = Value::Null;
    fs::write(&artifact, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();
    fs::create_dir_all(workspace.join(".knit/worktrees/ghost/backend")).unwrap();

    let doctor = knit_fails(&workspace, ["doctor"]);
    assert!(
        doctor.contains("finished bundle `done`")
            && doctor.contains("knit clean --archived --worktrees"),
        "{doctor}"
    );
    assert!(
        doctor.contains("ghost") && doctor.contains("belongs to no bundle artifact"),
        "{doctor}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn doctor_reports_old_temp_files_but_not_fresh_ones() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    let fresh = workspace.join(".knit/bundles/.fresh.bundle.json.1.0.tmp");
    fs::write(&fresh, "").unwrap();
    assert!(knit(&workspace, ["doctor"]).contains("Knit doctor: ok"));

    let old = workspace.join(".knit/bundles/.old.bundle.json.1.0.tmp");
    fs::write(&old, "").unwrap();
    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(two_hours_ago)
        .unwrap();
    let doctor = knit_fails(&workspace, ["doctor"]);
    assert!(
        doctor.contains(".old.bundle.json.1.0.tmp") && doctor.contains("safe to delete"),
        "{doctor}"
    );
    assert!(!doctor.contains(".fresh.bundle.json"), "{doctor}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn doctor_reports_an_unreadable_history_ledger_with_the_repair() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    knit(&workspace, ["bundle", "ledger", "--repo", "backend"]);
    let mut ledger = String::from("{not json\n");
    ledger.push_str(&fs::read_to_string(ledger_path(&workspace)).unwrap());
    fs::write(ledger_path(&workspace), ledger).unwrap();

    let doctor = knit_fails(&workspace, ["doctor"]);
    assert!(doctor.contains("project `demo` history"), "{doctor}");
    assert!(
        doctor.contains("knit history refresh --rebuild"),
        "{doctor}"
    );

    knit(&workspace, ["history", "refresh", "--rebuild"]);
    assert!(knit(&workspace, ["doctor"]).contains("Knit doctor: ok"));
    fs::remove_dir_all(root).unwrap();
}

/// A Knit older than file locks holds a lock by writing its pid into the
/// lock file, and treats a lock file without a readable pid as held forever.
#[test]
#[cfg(unix)]
fn locks_work_next_to_a_knit_that_holds_them_by_pid_alone() {
    let root = unique_temp_dir();
    let workspace = project_workspace(&root);
    knit(&workspace, ["bundle", "mixed", "--repo", "backend"]);
    let locks = workspace.join(".knit/locks");
    let leftover = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    assert_eq!(leftover(&locks), Vec::<PathBuf>::new());

    // The older Knit is running: its pid is alive and it holds no file lock.
    fs::create_dir_all(&locks).unwrap();
    let lock = locks.join("mixed.lock");
    fs::write(&lock, std::process::id().to_string()).unwrap();
    let output = knit_command(&workspace, &["--bundle", "mixed", "sync"])
        .env("KNIT_LOCK_WAIT_SECONDS", "1")
        .output()
        .unwrap();
    let printed = text(&output);
    assert!(!output.status.success(), "{printed}");
    assert!(printed.contains("Gave up after 1s"), "{printed}");
    assert!(
        printed.contains(&format!("(pid {})", std::process::id())),
        "{printed}"
    );
    assert_eq!(
        fs::read_to_string(&lock).unwrap(),
        std::process::id().to_string()
    );

    // It finished and removed its file; this Knit then leaves none behind.
    fs::remove_file(&lock).unwrap();
    append_line(
        &workspace.join(".knit/worktrees/mixed/backend/app.txt"),
        "after",
    );
    knit(
        &workspace,
        ["--bundle", "mixed", "commit", "--all", "-m", "after"],
    );
    assert_eq!(leftover(&locks), Vec::<PathBuf>::new());
    fs::remove_dir_all(root).unwrap();
}
