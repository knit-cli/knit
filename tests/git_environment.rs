mod common;

use common::*;
use std::fs;
use std::path::Path;

fn two_repo_bundle(root: &Path) -> std::path::PathBuf {
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let (_one_remote, one, _) = init_remote_repo(root, "one");
    let (_two_remote, two, _) = init_remote_repo(root, "two");
    knit(&workspace, ["bundle", "env leak"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            one.to_str().unwrap(),
            two.to_str().unwrap(),
        ],
    );
    workspace
}

#[test]
fn commit_and_status_ignore_the_callers_repository_location_variables() {
    let root = unique_temp_dir();
    let workspace = two_repo_bundle(&root);
    let other = root.join("other");
    init_repo(&other, "other");
    fs::write(other.join("app.txt"), "uncommitted\n").unwrap();
    let other_head = git(&other, ["rev-parse", "HEAD"]);
    let other_index = fs::read(other.join(".git/index")).unwrap();

    let mut heads = Vec::new();
    for repo in ["one", "two"] {
        let feature = workspace.join(format!(".knit/worktrees/env-leak/{repo}"));
        append_line(&feature.join("app.txt"), "from the bundle");
        heads.push((feature.clone(), git(&feature, ["rev-parse", "HEAD"])));
    }

    let git_dir = other.join(".git");
    let index = git_dir.join("index");
    let env = [
        ("GIT_DIR", git_dir.to_str().unwrap()),
        ("GIT_INDEX_FILE", index.to_str().unwrap()),
    ];
    knit_with_env(
        &workspace,
        ["--bundle", "env-leak", "commit", "--all", "-m", "x"],
        &env,
    );
    let status = knit_with_env(&workspace, ["--bundle", "env-leak", "status"], &env);

    assert_eq!(git(&other, ["rev-parse", "HEAD"]), other_head);
    assert_eq!(fs::read(other.join(".git/index")).unwrap(), other_index);
    for (feature, before) in heads {
        assert_eq!(git(&feature, ["log", "-1", "--format=%s"]).trim(), "x");
        assert_eq!(git(&feature, ["rev-parse", "HEAD^"]), before);
        assert_eq!(git(&feature, ["status", "--porcelain"]).trim(), "");
    }
    assert!(!status.contains("not in this checkout"), "{status}");
    assert!(!status.contains("modified"), "{status}");
    assert!(status.contains("one") && status.contains("two"), "{status}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn a_stalled_fetch_times_out_without_holding_up_the_other_repositories() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let root = unique_temp_dir();
    let workspace = two_repo_bundle(&root);

    // The `one` remote gets a commit the fetch should bring back.
    let collaborator = root.join("one-collaborator");
    append_line(&collaborator.join("app.txt"), "upstream");
    git(&collaborator, ["commit", "-am", "Upstream"]);
    git(&collaborator, ["push", "origin", "main"]);
    let upstream = git(&collaborator, ["rev-parse", "HEAD"]);

    // `two` talks to an SSH remote whose transport opens a FIFO nobody ever
    // writes, so it blocks until it is killed.
    let fifo = root.join("never-answers");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let pid_file = root.join("transport.pid");
    let transport = root.join("stalled-ssh");
    fs::write(
        &transport,
        format!(
            "#!/bin/sh\necho $$ > {}\nexec cat {}\n",
            shell_quote(&pid_file.to_string_lossy()),
            shell_quote(&fifo.to_string_lossy())
        ),
    )
    .unwrap();
    fs::set_permissions(&transport, fs::Permissions::from_mode(0o755)).unwrap();
    let two = root.join("two");
    git(
        &two,
        [
            "remote",
            "set-url",
            "origin",
            "ssh://stalled.invalid/team/two.git",
        ],
    );
    git(
        &two,
        ["config", "core.sshCommand", transport.to_str().unwrap()],
    );

    let started = Instant::now();
    let output = knit_fails_with_env(
        &workspace,
        ["--bundle", "env-leak", "fetch", "--mode", "git"],
        &[("KNIT_GIT_NETWORK_TIMEOUT", "1")],
    );
    assert!(started.elapsed() < Duration::from_secs(20), "{output}");
    assert!(output.contains("timed out after 1s"), "{output}");
    assert!(output.contains("waiting for origin"), "{output}");
    assert!(output.contains("KNIT_GIT_NETWORK_TIMEOUT"), "{output}");
    assert!(output.contains(two.to_str().unwrap()), "{output}");
    assert_eq!(
        git(&root.join("one"), ["rev-parse", "origin/main"]),
        upstream
    );

    let pid = fs::read_to_string(&pid_file).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
    {
        assert!(
            Instant::now() < deadline,
            "stalled transport {} survived the timeout",
            pid.trim()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    fs::remove_dir_all(root).unwrap();
}
