mod common;

use common::*;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

const REPOS: [&str; 3] = ["alpha", "beta", "gamma"];

/// A project with three local repositories and an open bundle `feat` over all
/// of them. Returns the workspace and the source checkouts.
fn three_repo_bundle(root: &Path) -> (PathBuf, Vec<PathBuf>) {
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    let mut sources = Vec::new();
    for id in REPOS {
        let source = root.join(id);
        init_repo(&source, id);
        knit(&workspace, ["project", "add", id, source.to_str().unwrap()]);
        sources.push(source);
    }
    knit(&workspace, ["bundle", "feat"]);
    (workspace, sources)
}

fn worktree(workspace: &Path, id: &str) -> PathBuf {
    workspace.join(".knit/worktrees/feat").join(id)
}

fn run(command: std::process::Command) -> (bool, String) {
    let mut command = command;
    let output = command.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!text.contains("panicked at"), "{text}");
    (output.status.success(), text)
}

#[test]
fn commit_runs_pre_commit_hooks_at_most_local_jobs_at_a_time() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle(&root);
    let state = root.join("probe");
    for (id, source) in REPOS.iter().zip(&sources) {
        install_concurrency_probe_hook(source, &state);
        let hooks = source.join(".git/hooks");
        fs::rename(hooks.join("pre-push"), hooks.join("pre-commit")).unwrap();
        append_line(&worktree(&workspace, id).join("app.txt"), "change");
    }

    let output = knit_with_env(
        &workspace,
        ["commit", "--all", "-m", "Bounded hooks"],
        &[("KNIT_LOCAL_JOBS", "2")],
    );

    assert_eq!(read_counter(&state, "peak"), 2, "{output}");
    for id in REPOS {
        assert!(output.contains(&format!("{id}: committed")), "{output}");
    }
    fs::remove_dir_all(root).unwrap();
}

/// A `git` wrapper first on PATH that logs one line per process into the
/// returned log file. Returns the PATH to run Knit with and the log.
#[cfg(unix)]
fn logging_git(root: &Path) -> (std::ffi::OsString, PathBuf) {
    let real_git = run({
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "command -v git"]);
        command
    })
    .1;
    let bin = root.join("bin");
    let log = root.join("git.log");
    fs::create_dir_all(&bin).unwrap();
    let wrapper = bin.join("git");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho \"$*\" >> {}\nexec {} \"$@\"\n",
            shell_quote(&log.to_string_lossy()),
            shell_quote(real_git.trim())
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    (path, log)
}

#[cfg(unix)]
#[test]
fn status_reads_each_repository_with_at_most_two_git_processes() {
    let root = unique_temp_dir();
    let (workspace, _) = three_repo_bundle(&root);
    let (path, log) = logging_git(&root);

    let mut command = knit_command(&workspace, ["--bundle", "feat", "status"], &[]);
    command.env("PATH", path);
    let (ok, output) = run(command);
    assert!(ok, "{output}");

    let calls = fs::read_to_string(&log).unwrap_or_default().lines().count();
    assert!(
        calls <= 2 * REPOS.len() + 2,
        "knit status ran {calls} git processes for {} repositories:\n{output}",
        REPOS.len()
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn fetch_runs_at_most_five_git_processes_per_repository() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle(&root);
    for (id, source) in REPOS.iter().zip(&sources) {
        let bare = root.join(format!("{id}.git"));
        git(
            &root,
            [
                "clone",
                "--bare",
                "-q",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        git(source, ["remote", "add", "origin", bare.to_str().unwrap()]);
    }
    let (path, log) = logging_git(&root);

    let mut command = knit_command(
        &workspace,
        ["--bundle", "feat", "fetch", "--mode", "git"],
        &[],
    );
    command.env("PATH", path);
    let (ok, output) = run(command);
    assert!(ok, "{output}");

    let calls = fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("fetch"))
            .count(),
        REPOS.len(),
        "{calls}"
    );
    assert!(
        calls.lines().count() <= 5 * REPOS.len(),
        "knit fetch ran {} git processes for {} repositories:\n{calls}",
        calls.lines().count(),
        REPOS.len()
    );
    fs::remove_dir_all(root).unwrap();
}

/// Like [`three_repo_bundle`], with each repository's bare `origin` added
/// before the project records it, and one recorded commit in each checkout.
#[cfg(unix)]
fn three_repo_bundle_with_origins(root: &Path) -> (PathBuf, Vec<PathBuf>) {
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    let mut sources = Vec::new();
    for id in REPOS {
        let source = root.join(id);
        init_repo(&source, id);
        let bare = root.join(format!("{id}.git"));
        git(
            root,
            [
                "clone",
                "--bare",
                "-q",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        git(&source, ["remote", "add", "origin", bare.to_str().unwrap()]);
        knit(&workspace, ["project", "add", id, source.to_str().unwrap()]);
        sources.push(source);
    }
    knit(&workspace, ["bundle", "feat"]);
    for id in REPOS {
        append_line(&worktree(&workspace, id).join("app.txt"), "change");
    }
    knit(
        &workspace,
        ["--bundle", "feat", "commit", "--all", "-m", "Change"],
    );
    (workspace, sources)
}

/// Run `knit` with `args` under [`logging_git`]; returns its output and the
/// git processes it started.
#[cfg(unix)]
fn logged_knit(
    workspace: &Path,
    path: &std::ffi::OsStr,
    log: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> (String, String) {
    fs::write(log, "").unwrap();
    let mut command = knit_command(workspace, args, env);
    command.env("PATH", path);
    let (ok, output) = run(command);
    assert!(ok, "{output}");
    (output, fs::read_to_string(log).unwrap_or_default())
}

#[cfg(unix)]
fn count_lines(calls: &str, prefix: &str) -> usize {
    calls
        .lines()
        .filter(|line| line.starts_with(prefix))
        .count()
}

#[cfg(unix)]
#[test]
fn push_runs_at_most_fourteen_git_processes_per_repository_and_fewer_when_nothing_is_new() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle_with_origins(&root);
    let (path, log) = logging_git(&root);
    let push = || {
        let (output, calls) = logged_knit(
            &workspace,
            &path,
            &log,
            &["--bundle", "feat", "push", "--no-remote"],
            &[],
        );
        for id in REPOS {
            assert!(output.contains(&format!("{id}: pushed")), "{output}");
        }
        calls
    };

    let first = push();
    assert_eq!(count_lines(&first, "push"), REPOS.len(), "{first}");
    // Base and feature branch live at one URL: one listing asks for both.
    assert_eq!(
        first
            .lines()
            .filter(|line| line.contains("ls-remote")
                && line.contains("refs/heads/main")
                && line.contains("refs/heads/knit/feat"))
            .count(),
        REPOS.len(),
        "{first}"
    );
    assert_eq!(
        count_lines(&first, "rev-parse HEAD"),
        REPOS.len(),
        "{first}"
    );
    assert!(
        first.lines().count() <= 14 * REPOS.len(),
        "the first knit push ran {} git processes for {} repositories:\n{first}",
        first.lines().count(),
        REPOS.len()
    );
    let again = push();
    assert!(
        again.lines().count() <= 7 * REPOS.len(),
        "a knit push with nothing new ran {} git processes for {} repositories:\n{again}",
        again.lines().count(),
        REPOS.len()
    );
    for (id, source) in REPOS.iter().zip(&sources) {
        let bare = root.join(format!("{id}.git"));
        assert_eq!(
            git(&bare, ["rev-parse", "refs/heads/knit/feat"]),
            git(source, ["rev-parse", "refs/heads/knit/feat"])
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn push_with_a_sync_remote_checks_no_branch_it_just_pushed() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle_with_origins(&root);
    let hosted = root.join("hosted");
    let base = spawn_fake_remote_push_api(&hosted);
    knit(&workspace, ["remote", "add", "hosted", &base]);
    let (path, log) = logging_git(&root);
    let env = [("KNIT_REMOTE_TOKEN", "synthetic-token")];
    let args = ["--bundle", "feat", "push"];

    let (output, first) = logged_knit(&workspace, &path, &log, &args, &env);
    assert!(hosted.join("artifact-feat.states").exists(), "{output}");
    assert_eq!(count_lines(&first, "push"), REPOS.len(), "{first}");
    assert_eq!(
        first
            .lines()
            .filter(|line| line.contains("ls-remote"))
            .count(),
        REPOS.len(),
        "{first}"
    );
    assert!(
        first.lines().count() <= 15 * REPOS.len(),
        "the first knit push with a sync remote ran {} git processes for {} repositories:\n{first}",
        first.lines().count(),
        REPOS.len()
    );
    let (output, again) = logged_knit(&workspace, &path, &log, &args, &env);
    assert!(!output.contains("not synced"), "{output}");
    assert_eq!(count_lines(&again, "push"), 0, "{again}");
    assert!(
        again.lines().count() <= 8 * REPOS.len(),
        "a knit push with a sync remote and nothing new ran {} git processes for {} repositories:\n{again}",
        again.lines().count(),
        REPOS.len()
    );
    for (id, source) in REPOS.iter().zip(&sources) {
        let bare = root.join(format!("{id}.git"));
        assert_eq!(
            git(&bare, ["rev-parse", "refs/heads/knit/feat"]),
            git(source, ["rev-parse", "refs/heads/knit/feat"])
        );
    }
    fs::remove_dir_all(root).unwrap();
}

/// `knit sign` checks each branch on the remote once, for its lease: the sync
/// that follows does not ask again for the branches it just pushed.
#[cfg(unix)]
#[test]
fn sign_with_a_sync_remote_checks_each_pushed_branch_once() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle_with_origins(&root);
    let hosted = root.join("hosted");
    let base = spawn_fake_remote_push_api(&hosted);
    knit(&workspace, ["remote", "add", "hosted", &base]);
    let env = [("KNIT_REMOTE_TOKEN", "synthetic-token")];
    knit_with_env(&workspace, ["--bundle", "feat", "push"], &env);
    let key = root.join("signing");
    assert!(std::process::Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-C", "knit-test", "-q", "-f"])
        .arg(&key)
        .status()
        .unwrap()
        .success());
    for source in &sources {
        git(source, ["config", "gpg.format", "ssh"]);
        git(
            source,
            [
                "config",
                "user.signingkey",
                key.with_extension("pub").to_str().unwrap(),
            ],
        );
    }
    let (path, log) = logging_git(&root);

    let (output, calls) = logged_knit(&workspace, &path, &log, &["--bundle", "feat", "sign"], &env);
    assert!(output.contains("syncing"), "{output}");
    assert_eq!(count_lines(&calls, "push"), REPOS.len(), "{calls}");
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.contains("ls-remote") && line.contains("refs/heads/knit/feat"))
            .count(),
        REPOS.len(),
        "{calls}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn push_with_a_sync_remote_still_checks_the_branches_it_did_not_push() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle_with_origins(&root);
    let hosted = root.join("hosted");
    let base = spawn_fake_remote_push_api(&hosted);
    knit(&workspace, ["remote", "add", "hosted", &base]);
    let (path, log) = logging_git(&root);

    let (output, calls) = logged_knit(
        &workspace,
        &path,
        &log,
        &["--bundle", "feat", "push", "alpha"],
        &[("KNIT_REMOTE_TOKEN", "synthetic-token")],
    );

    // The sync step checked the two branches this push left alone, found
    // them missing on origin and pushed them. alpha's was listed once, before
    // its push, and not checked again.
    for id in ["beta", "gamma"] {
        assert!(
            output.contains(&format!("{id}: pushed origin/knit/feat")),
            "{output}"
        );
    }
    assert!(hosted.join("artifact-feat.states").exists(), "{output}");
    assert_eq!(
        count_lines(
            &calls,
            "-c core.askPass= ls-remote origin refs/heads/knit/feat"
        ),
        2,
        "{calls}"
    );
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.contains("ls-remote") && line.contains("alpha.git"))
            .count(),
        1,
        "{calls}"
    );
    for (id, source) in REPOS.iter().zip(&sources) {
        let bare = root.join(format!("{id}.git"));
        assert_eq!(
            git(&bare, ["rev-parse", "refs/heads/knit/feat"]),
            git(source, ["rev-parse", "refs/heads/knit/feat"])
        );
    }
    fs::remove_dir_all(root).unwrap();
}

/// The base branch is read from the fetch URL and the feature branch from the
/// push URL, each by its own name: one listing when both are one URL, two when
/// they differ, and a ref missing on the remote reads as missing.
#[cfg(unix)]
#[test]
fn push_lists_base_and_feature_branch_once_per_url() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle_with_origins(&root);
    // beta pushes somewhere other than where it fetches from.
    let beta_push = root.join("beta-push.git");
    git(
        &root,
        [
            "clone",
            "--bare",
            "-q",
            root.join("beta.git").to_str().unwrap(),
            beta_push.to_str().unwrap(),
        ],
    );
    git(
        &sources[1],
        [
            "remote",
            "set-url",
            "--push",
            "origin",
            beta_push.to_str().unwrap(),
        ],
    );
    // gamma's remote has no base branch, only the feature branch once pushed.
    git(
        &root.join("gamma.git"),
        ["symbolic-ref", "HEAD", "refs/heads/knit/feat"],
    );
    git(
        &root.join("gamma.git"),
        ["update-ref", "-d", "refs/heads/main"],
    );
    let (path, log) = logging_git(&root);
    let args = ["--bundle", "feat", "push", "--no-remote"];

    let (output, first) = logged_knit(&workspace, &path, &log, &args, &[]);
    for id in REPOS {
        assert!(output.contains(&format!("{id}: pushed")), "{output}");
    }
    let listings = |calls: &str, url: &Path| -> Vec<String> {
        let url = url.to_str().unwrap().to_string();
        calls
            .lines()
            .filter(|line| line.contains("ls-remote") && line.contains(&format!("{url} ")))
            .map(|line| line.split_once(&url).unwrap().1.trim().to_string())
            .collect()
    };
    let both = "refs/heads/main refs/heads/main^{} refs/heads/knit/feat refs/heads/knit/feat^{}";
    assert_eq!(listings(&first, &root.join("alpha.git")), [both], "{first}");
    assert_eq!(
        listings(&first, &root.join("beta.git")),
        ["refs/heads/main refs/heads/main^{}"],
        "{first}"
    );
    assert_eq!(
        listings(&first, &beta_push),
        ["refs/heads/knit/feat refs/heads/knit/feat^{}"],
        "{first}"
    );
    assert_eq!(listings(&first, &root.join("gamma.git")), [both], "{first}");
    assert!(!git_success(
        &root.join("beta.git"),
        ["rev-parse", "--verify", "refs/heads/knit/feat"]
    ));
    assert_eq!(
        git(&beta_push, ["rev-parse", "refs/heads/knit/feat"]),
        git(&sources[1], ["rev-parse", "refs/heads/knit/feat"])
    );

    // Nothing new: every feature tip was read right, so nothing is pushed,
    // including on gamma, whose listing has no base branch.
    let (_, again) = logged_knit(&workspace, &path, &log, &args, &[]);
    assert_eq!(count_lines(&again, "push"), 0, "{again}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pull_current_exits_non_zero_when_one_checkout_cannot_fast_forward() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, backend_collab) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, frontend_collab) = init_remote_repo(&root, "frontend");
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
    for collaborator in [&backend_collab, &frontend_collab] {
        append_line(&collaborator.join("app.txt"), "remote update");
        git(collaborator, ["commit", "-am", "Remote update"]);
        git(collaborator, ["push", "origin", "main"]);
    }
    fs::write(backend.join("other.txt"), "local work\n").unwrap();
    git(&backend, ["add", "other.txt"]);
    git(&backend, ["commit", "-m", "Local work"]);
    let frontend_remote = git(&frontend_collab, ["rev-parse", "HEAD"]);

    let output = knit_fails(&workspace, ["pull", "--current"]);

    assert!(output.contains("backend failed"), "{output}");
    assert!(output.contains("1 failed"), "{output}");
    assert!(
        output.contains("1 of 2 could not be updated (1 source checkouts)"),
        "{output}"
    );
    assert_eq!(git(&frontend, ["rev-parse", "HEAD"]), frontend_remote);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn status_counts_commits_behind_the_cached_base_with_one_git_process_per_behind_repository() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    let mut collaborators = Vec::new();
    let mut sources = Vec::new();
    for id in REPOS {
        let (_remote, source, collaborator) = init_remote_repo(&root, id);
        knit(&workspace, ["project", "add", id, source.to_str().unwrap()]);
        sources.push(source);
        collaborators.push(collaborator);
    }
    knit(&workspace, ["bundle", "feat"]);
    let (path, log) = logging_git(&root);
    let status = |args: &[&str]| {
        fs::write(&log, "").unwrap();
        let mut command = knit_command(&workspace, args, &[]);
        command.env("PATH", &path);
        let (ok, output) = run(command);
        assert!(ok, "{output}");
        let calls = fs::read_to_string(&log).unwrap_or_default();
        (output, calls.lines().count())
    };
    // Status reads cached base tips from loose and packed ref files alike.
    git(&sources[1], ["pack-refs", "--all"]);
    let (up_to_date, baseline) = status(&["--bundle", "feat", "status"]);
    assert!(!up_to_date.contains("behind"), "{up_to_date}");
    assert!(baseline <= 2 * REPOS.len(), "{baseline} git processes");

    for _ in 0..2 {
        append_line(&collaborators[0].join("app.txt"), "upstream change");
        git(&collaborators[0], ["commit", "-am", "Upstream change"]);
    }
    git(&collaborators[0], ["push", "-q", "origin", "main"]);
    git(&sources[0], ["pull", "-q", "--ff-only"]);
    git(&sources[0], ["pack-refs", "--all"]);

    let (behind, calls) = status(&["--bundle", "feat", "status"]);
    assert_eq!(calls, baseline + 1, "{behind}");
    assert!(behind.contains("2 commits behind origin/main"), "{behind}");
    assert_eq!(behind.matches("behind origin/main").count(), 1, "{behind}");
    assert!(behind.contains("`knit rebase alpha`"), "{behind}");

    let (json, _) = status(&["--bundle", "feat", "status", "--json"]);
    let document: Value = serde_json::from_str(&json[json.find('{').unwrap()..]).unwrap();
    let repos = document["repos"].as_array().unwrap();
    assert_eq!(repos[0]["commitsBehindBase"], 2, "{json}");
    assert!(repos[1].get("commitsBehindBase").is_none(), "{json}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn status_shows_every_repository_when_one_checkout_is_broken() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle(&root);
    let moved = root.join("beta-moved");
    fs::rename(&sources[1], &moved).unwrap();

    let output = knit_fails(&workspace, ["--bundle", "feat", "status"]);

    assert!(output.contains("alpha"), "{output}");
    assert!(output.contains("gamma"), "{output}");
    assert!(output.contains("broken"), "{output}");
    assert!(
        output.contains(&format!(
            "its source repository {} is missing; move it back there",
            sources[1].display()
        )),
        "{output}"
    );
    assert!(output.contains("1 checkout could not be read"), "{output}");

    let json = knit_command(&workspace, ["--bundle", "feat", "status", "--json"], &[])
        .output()
        .unwrap();
    assert!(!json.status.success());
    let document: Value = serde_json::from_slice(&json.stdout).unwrap();
    let beta = &document["repos"][1];
    assert_eq!(beta["status"], "broken");
    assert!(beta["problem"].as_str().unwrap().contains("move it back"));
    assert_eq!(document["repos"][2]["status"], "clean");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn status_names_the_command_that_recreates_a_missing_worktree() {
    let root = unique_temp_dir();
    let (workspace, _) = three_repo_bundle(&root);
    fs::remove_dir_all(worktree(&workspace, "beta")).unwrap();

    let output = knit(&workspace, ["--bundle", "feat", "status"]);

    assert!(
        output.contains("missing worktree (run `knit --bundle feat bundle worktree`)"),
        "{output}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn workspace_status_shows_every_repository_when_one_source_checkout_moved() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle(&root);
    fs::rename(&sources[1], root.join("beta-moved")).unwrap();

    let output = knit_fails(&workspace, ["workspace", "status"]);

    assert!(output.contains("alpha current=main"), "{output}");
    assert!(output.contains("gamma current=main"), "{output}");
    assert!(output.contains("beta broken"), "{output}");
    assert!(
        output.contains("knit project add beta <new-path>"),
        "{output}"
    );
    assert!(output.contains("Open bundles: 1"), "{output}");
    assert!(
        output.contains("1 source checkout could not be read"),
        "{output}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn diff_shows_every_repository_when_one_checkout_is_broken() {
    let root = unique_temp_dir();
    let (workspace, sources) = three_repo_bundle(&root);
    for id in ["alpha", "gamma"] {
        append_line(&worktree(&workspace, id).join("app.txt"), "diffed line");
    }
    fs::rename(&sources[1], root.join("beta-moved")).unwrap();

    let output = knit_fails(&workspace, ["--bundle", "feat", "diff"]);

    assert!(output.contains("== alpha"), "{output}");
    assert!(output.contains("== gamma"), "{output}");
    assert!(output.contains("beta: diff failed"), "{output}");
    assert!(output.contains("move it back there"), "{output}");
    assert!(
        output.contains("1 repository could not be diffed"),
        "{output}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cherrypick_conflict_lists_untouched_repositories_and_the_command_that_picks_the_rest() {
    let root = unique_temp_dir();
    let (workspace, _) = three_repo_bundle(&root);
    knit(&workspace, ["bundle", "source"]);
    for id in REPOS {
        let checkout = workspace.join(".knit/worktrees/source").join(id);
        append_line(&checkout.join("app.txt"), "source change");
    }
    knit(
        &workspace,
        [
            "--bundle",
            "source",
            "commit",
            "--all",
            "-m",
            "Source change",
        ],
    );
    let group = read_json(&workspace.join(".knit/bundles/source.bundle.json"))["commitGroups"][0]
        ["id"]
        .as_str()
        .unwrap()
        .to_string();
    let alpha = worktree(&workspace, "alpha");
    append_line(&alpha.join("app.txt"), "conflicting change");
    knit(
        &workspace,
        [
            "--bundle",
            "feat",
            "commit",
            "--all",
            "-m",
            "Conflicting change",
        ],
    );

    let output = knit_fails(
        &workspace,
        ["--bundle", "feat", "cherrypick", "--from", "source", &group],
    );

    assert!(
        output.contains("Not attempted yet: beta, gamma."),
        "{output}"
    );
    let left = output
        .lines()
        .find_map(|line| line.split("then run `").nth(1))
        .and_then(|rest| rest.split('`').next())
        .unwrap_or_else(|| panic!("no continue command: {output}"))
        .to_string();
    assert!(
        left.starts_with("knit cherrypick --from source "),
        "{output}"
    );
    assert!(
        output.contains("to pick the 2 commit(s) that are left"),
        "{output}"
    );

    // A resolution that differs from the source change: picking the same
    // group again would conflict again, so only what is left is picked.
    fs::write(alpha.join("app.txt"), "alpha\nresolved\n").unwrap();
    git(&alpha, ["add", "app.txt"]);
    git(
        &alpha,
        ["-c", "core.editor=true", "cherry-pick", "--continue"],
    );
    let mut continued = vec!["--bundle", "feat"];
    continued.extend(left.split(' ').skip(1));
    let output = knit(&workspace, continued);

    assert!(!output.contains("alpha: picking"), "{output}");
    for id in ["beta", "gamma"] {
        assert!(
            fs::read_to_string(worktree(&workspace, id).join("app.txt"))
                .unwrap()
                .contains("source change"),
            "{id}: {output}"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_records_commits_with_a_knit_group_trailer_as_that_group() {
    let root = unique_temp_dir();
    let (workspace, _) = three_repo_bundle(&root);
    for (id, bundle) in [("alpha", "feat"), ("beta", "feat"), ("gamma", "other")] {
        let checkout = worktree(&workspace, id);
        append_line(&checkout.join("app.txt"), "interrupted");
        git(&checkout, ["add", "app.txt"]);
        let group = if bundle == "feat" {
            "kg_interrupted"
        } else {
            "kg_elsewhere"
        };
        git(
            &checkout,
            [
                "commit",
                "-m",
                &format!("Interrupted change\n\nKnit-Group: {group}\nKnit-Bundle: {bundle}"),
            ],
        );
    }

    let output = knit(&workspace, ["--bundle", "feat", "sync"]);
    assert!(
        output.contains("Recorded commit group kg_interrupted"),
        "{output}"
    );

    let bundle = read_json(&workspace.join(".knit/bundles/feat.bundle.json"));
    let groups = bundle["commitGroups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{bundle}");
    assert_eq!(groups[0]["id"], "kg_interrupted");
    assert_eq!(groups[0]["message"], "Interrupted change");
    let repos: Vec<&str> = groups[0]["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["repoId"].as_str().unwrap())
        .collect();
    assert_eq!(repos, ["alpha", "beta"]);
    let nodes = bundle["nodes"].as_array().unwrap();
    assert!(nodes
        .iter()
        .any(|node| node["type"] == "commit.group" && node["commitGroupId"] == "kg_interrupted"));
    let observed: Vec<&str> = nodes
        .iter()
        .filter(|node| node["type"] == "git.observed")
        .flat_map(|node| node["repoChanges"].as_array().unwrap())
        .map(|change| change["repoId"].as_str().unwrap())
        .collect();
    assert_eq!(observed, ["gamma"]);
    fs::remove_dir_all(root).unwrap();
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}
