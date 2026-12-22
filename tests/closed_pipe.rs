mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

const ROUNDS: usize = 3;

/// A project with two repos in one bundle holding a recorded commit and a
/// `knit/v1` tag. Returns (root, workspace, backend checkout, frontend checkout).
fn setup_bundle() -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    setup_three_repo_project(&workspace, &root);
    knit(&workspace, ["bundle", "pipe reader"]);
    let worktrees = workspace.join(".knit/worktrees/pipe-reader");
    let (backend, frontend) = (worktrees.join("backend"), worktrees.join("frontend"));
    append_line(&backend.join("app.txt"), "backend change");
    append_line(&frontend.join("app.txt"), "frontend change");
    knit(&workspace, ["commit", "--all", "-m", "First change"]);
    knit(&workspace, ["tag", "v1", "--no-push"]);
    (root, workspace, backend, frontend)
}

#[derive(Clone, Copy, PartialEq)]
enum Closed {
    Stdout,
    Both,
}

struct Run {
    status: ExitStatus,
    stderr: String,
}

/// Run knit with stdout (or both streams) connected to a pipe whose reader
/// closed before knit started, so every write to it fails with a broken pipe.
fn knit_into_closed_pipe(cwd: &Path, args: &[&str], closed: Closed) -> Run {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut command = knit_command(cwd, args, &[]);
    command.stdin(Stdio::null());
    if closed == Closed::Both {
        command.stderr(writer.try_clone().unwrap());
    } else {
        command.stderr(Stdio::piped());
    }
    command.stdout(writer);
    let output = command.output().unwrap();
    Run {
        status: output.status,
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    }
}

fn knit_with_reader(cwd: &Path, args: &[&str]) -> Run {
    let output = knit_command(cwd, args, &[]).output().unwrap();
    Run {
        status: output.status,
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    }
}

#[test]
fn commands_finish_with_their_own_status_when_the_reader_is_gone() {
    let (root, workspace, _, _) = setup_bundle();

    for args in [
        &["log"][..],
        &["log", "--json"],
        &["status"],
        &["status", "--json"],
        &["bundle", "list"],
        &["project", "show", "demo"],
        &["tag", "show", "v1"],
        &["--help"],
        &["tag", "show", "missing"],
    ] {
        let live = knit_with_reader(&workspace, args);
        for _ in 0..ROUNDS {
            let run = knit_into_closed_pipe(&workspace, args, Closed::Stdout);
            assert_eq!(
                run.status, live.status,
                "knit {args:?} into a closed stdout; stderr:\n{}",
                run.stderr
            );
            assert_eq!(
                run.stderr, live.stderr,
                "knit {args:?} into a closed stdout"
            );

            let run = knit_into_closed_pipe(&workspace, args, Closed::Both);
            assert_eq!(
                run.status, live.status,
                "knit {args:?} into closed stdout and stderr"
            );
        }
    }

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn commit_across_repos_still_records_its_work_when_the_reader_is_gone() {
    let (root, workspace, backend, frontend) = setup_bundle();

    for round in 0..ROUNDS {
        for closed in [Closed::Stdout, Closed::Both] {
            let message = format!("Reader gone {round} {}", closed == Closed::Both);
            append_line(&backend.join("app.txt"), &message);
            append_line(&frontend.join("app.txt"), &message);

            let run =
                knit_into_closed_pipe(&workspace, &["commit", "--all", "-m", &message], closed);
            assert!(run.status.success(), "knit commit exited {}", run.status);
            if closed == Closed::Stdout {
                assert!(run.stderr.is_empty(), "{}", run.stderr);
            }

            for checkout in [&backend, &frontend] {
                assert_eq!(git(checkout, ["log", "-1", "--format=%s"]).trim(), message);
            }
            let log = knit(&workspace, ["log"]);
            assert!(log.contains(&message), "{log}");
            let status = knit(&workspace, ["status"]);
            assert!(!status.contains("unrecorded"), "{status}");
        }
    }

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn land_display_survives_a_closed_reader_and_keeps_the_full_plan() {
    let (root, workspace, _, _) = setup_bundle();
    write_bundle_publications(&workspace, "pipe-reader", "open");
    let project = workspace.join(".knit/projects/demo.project.json");
    let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&project).unwrap()).unwrap();
    doc["landing"] = serde_json::json!({"steps": (0..32).map(|i| serde_json::json!({
        "id":format!("check-{i}"), "repoId":"backend", "type":"run", "effect":"read_only",
        "command":["echo", "x".repeat(4096)]
    })).collect::<Vec<_>>()});
    fs::write(project, doc.to_string()).unwrap();
    knit(&workspace, ["land", "plan"]);
    let args = ["--bundle", "pipe-reader", "land"];
    let full = knit(&workspace, args);
    assert!(full.len() > 65536 && full.contains("check-31 run backend"));
    let closed = knit_into_closed_pipe(&workspace, &args, Closed::Stdout);
    assert!(closed.status.success(), "{}", closed.stderr);
    assert!(!closed.stderr.contains("panicked"), "{}", closed.stderr);
    assert_eq!(knit(&workspace, args), full);
    fs::remove_dir_all(root).unwrap();
}
