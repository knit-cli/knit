#![allow(dead_code)]

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn setup_three_repo_project(workspace: &Path, root: &Path) {
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let docs = root.join("docs");
    fs::create_dir_all(workspace).unwrap();
    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");
    init_repo(&docs, "docs");
    knit(workspace, ["init", "demo"]);
    knit(
        workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(
        workspace,
        ["project", "add", "frontend", frontend.to_str().unwrap()],
    );
    knit(
        workspace,
        [
            "project",
            "add",
            "docs",
            docs.to_str().unwrap(),
            "--observe",
        ],
    );
}

pub fn bundle_repo_ids(workspace: &Path, bundle_id: &str) -> Vec<String> {
    let path = workspace
        .join(".knit/bundles")
        .join(format!("{bundle_id}.bundle.json"));
    let bundle: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    bundle["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|repo| repo["id"].as_str().unwrap().to_string())
        .collect()
}

pub fn publish_two_repo_bundle(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(root, "backend");
    let (_frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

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
    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/backend/app.txt"),
        "backend land",
    );
    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"),
        "frontend land",
    );
    knit(&workspace, ["commit", "--all", "-m", "Landing change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    (workspace, fake_bin, fake_gh_dir)
}

pub fn unique_temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir();
    // Windows temp dirs can come back as 8.3 short names (e.g. RUNNER~1);
    // canonicalize so recorded paths match the long-form paths git prints.
    let base = dunce_canonicalize_or(base);
    let path = base.join(format!(
        "knit-smoke-{}-{nanos}-{counter}",
        std::process::id()
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

fn dunce_canonicalize_or(path: PathBuf) -> PathBuf {
    // std::fs::canonicalize would add a \\?\ verbatim prefix on Windows;
    // plain component comparison is what the tests need, so fall back to the
    // original path when canonicalization fails.
    match path.canonicalize() {
        Ok(canonical) => {
            let display = canonical.to_string_lossy();
            match display.strip_prefix("\\\\?\\") {
                Some(stripped) => PathBuf::from(stripped),
                None => canonical,
            }
        }
        Err(_) => path,
    }
}

pub fn init_repo(path: &Path, label: &str) {
    let key = format!("repo:{label}");
    if let Some((template, _)) = fixture_template(&key) {
        copy_tree(&template.join("repo"), path);
        git(path, ["update-index", "-q", "--refresh"]);
        return;
    }
    fs::create_dir_all(path).unwrap();
    git(path, ["init", "-b", "main"]);
    let config = path.join(".git/config");
    let mut text = fs::read_to_string(&config).unwrap();
    // Tests write and assert LF content; Git for Windows defaults to
    // autocrlf=true, which would rewrite checkouts to CRLF.
    text.push_str(
        "[user]\n\temail = knit@example.test\n\tname = Knit Smoke\n[core]\n\tautocrlf = false\n",
    );
    fs::write(&config, text).unwrap();
    fs::write(path.join("app.txt"), format!("{label}\n")).unwrap();
    git(path, ["add", "app.txt"]);
    git(path, ["commit", "-m", &format!("Initial {label}")]);
    save_fixture_template(&key, &[("repo", path)], path);
}

pub fn init_remote_repo(root: &Path, label: &str) -> (PathBuf, PathBuf, PathBuf) {
    let seed = root.join(format!("{label}-seed"));
    let remote = root.join(format!("{label}.git"));
    let local = root.join(label);
    let collaborator = root.join(format!("{label}-collaborator"));
    let key = format!("remote:{label}");
    if let Some((template, built_in)) = fixture_template(&key) {
        for (name, repo) in [
            ("seed", &seed),
            ("bare", &remote),
            ("local", &local),
            ("collaborator", &collaborator),
        ] {
            copy_tree(&template.join(name), repo);
        }
        for config in [
            remote.join("config"),
            local.join(".git/config"),
            collaborator.join(".git/config"),
        ] {
            retarget_config_paths(&config, &built_in, root);
        }
        for checkout in [&seed, &local, &collaborator] {
            git(checkout, ["update-index", "-q", "--refresh"]);
        }
        return (remote, local, collaborator);
    }

    init_repo(&seed, label);
    git(
        root,
        [
            "clone",
            "--bare",
            seed.to_str().unwrap(),
            remote.to_str().unwrap(),
        ],
    );
    // autocrlf must be set at clone time: setting it after checkout leaves a
    // CRLF-smudged working tree that git then reports as modified.
    for checkout in [&local, &collaborator] {
        git(
            root,
            [
                "clone",
                "--config",
                "core.autocrlf=false",
                "--config",
                "user.email=knit@example.test",
                "--config",
                "user.name=Knit Smoke",
                remote.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
    }
    save_fixture_template(
        &key,
        &[
            ("seed", &seed),
            ("bare", &remote),
            ("local", &local),
            ("collaborator", &collaborator),
        ],
        root,
    );
    (remote, local, collaborator)
}

type FixtureTemplates = std::collections::BTreeMap<String, (PathBuf, PathBuf)>;

/// Fixture repositories already built by this test process, by kind and
/// label: a private copy plus the directory they were first built in. Copying
/// one costs a fraction of the git processes building it does.
static FIXTURE_TEMPLATES: std::sync::Mutex<FixtureTemplates> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn fixture_template(key: &str) -> Option<(PathBuf, PathBuf)> {
    FIXTURE_TEMPLATES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key)
        .cloned()
}

fn save_fixture_template(key: &str, repos: &[(&str, &Path)], built_in: &Path) {
    let template = unique_temp_dir();
    for (name, repo) in repos {
        copy_tree(repo, &template.join(name));
    }
    FIXTURE_TEMPLATES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(key.to_string())
        .or_insert((template, built_in.to_path_buf()));
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else if let Err(error) = fs::copy(entry.path(), &target) {
            // A lock file git removed between the listing and the copy.
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
        }
    }
}

/// Point paths a copied fixture's git config records under `old_root` (clone
/// origins) at the same names under `new_root`, in whichever spelling git used.
fn retarget_config_paths(config: &Path, old_root: &Path, new_root: &Path) {
    let text = fs::read_to_string(config).unwrap();
    let (old_root, new_root) = (old_root.to_str().unwrap(), new_root.to_str().unwrap());
    let spellings: [fn(&str) -> String; 3] = [
        |path| path.to_string(),
        |path| path.replace('\\', "\\\\"),
        |path| path.replace('\\', "/"),
    ];
    let Some(spell) = spellings
        .iter()
        .find(|spell| text.contains(&spell(old_root)))
    else {
        assert!(
            !text.contains("url ="),
            "{}: unrecognised remote path in\n{text}",
            config.display()
        );
        return;
    };
    fs::write(config, text.replace(&spell(old_root), &spell(new_root))).unwrap();
}

pub fn configure_git_user(path: &Path) {
    git(path, ["config", "user.email", "knit@example.test"]);
    git(path, ["config", "user.name", "Knit Smoke"]);
}

pub fn append_line(path: &Path, line: &str) {
    let mut text = fs::read_to_string(path).unwrap();
    text.push_str(line);
    text.push('\n');
    fs::write(path, text).unwrap();
}

pub fn install_parallel_push_hook(repo: &Path, gate: &Path, id: &str, peer: &str) {
    install_parallel_gate_hook(repo, "pre-push", gate, id, peer);
}

/// Install a git hook in this fixture repository only.
///
/// Resolve the repository's own hooks directory explicitly. Agent and IDE
/// sessions may inject a process-wide core.hooksPath; honoring it here would
/// install a temporary test hook outside the fixture repository and
/// contaminate unrelated tests or real Git operations.
///
/// The *common* git dir, not the per-worktree one: git runs hooks from the
/// shared directory, so a hook written into `.git/worktrees/<name>/hooks`
/// silently never runs — which is exactly the kind of quietly dead test
/// scaffolding these hooks exist to avoid.
pub fn write_hook(repo: &Path, hook: &str, script: &str) {
    let git_dir = PathBuf::from(git(repo, ["rev-parse", "--git-common-dir"]).trim());
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        repo.join(git_dir)
    };
    let hook_path = git_dir.join("hooks").join(hook);
    fs::create_dir_all(hook_path.parent().unwrap()).unwrap();
    fs::write(&hook_path, script).unwrap();
    make_executable(&hook_path);
}

/// A pre-push hook that fails its first `failures` invocations with `message`
/// and counts every attempt in `state/count`.
pub fn install_flaky_push_hook(repo: &Path, state: &Path, message: &str, failures: u32) {
    fs::create_dir_all(state).unwrap();
    write_hook(
        repo,
        "pre-push",
        &format!(
            r#"#!/bin/sh
set -eu
state={state}
count=$(cat "$state/count" 2>/dev/null || echo 0)
count=$((count + 1))
printf '%s\n' "$count" > "$state/count"
if [ "$count" -le {failures} ]; then
  printf '%s\n' {message} >&2
  exit 1
fi
"#,
            state = shell_quote(&state.to_string_lossy()),
            message = shell_quote(message),
            failures = failures
        ),
    );
}

/// A pre-push hook that hangs, so a small `KNIT_GIT_PUSH_TIMEOUT` can prove
/// the push is bounded rather than left to stall forever.
pub fn install_slow_push_hook(repo: &Path, seconds: u32) {
    write_hook(
        repo,
        "pre-push",
        &format!(
            r#"#!/bin/sh
set -eu
sleep {seconds}
"#
        ),
    );
}

/// A pre-push hook that records how many pushes were in flight at once, so a
/// test can assert the pool never exceeded its limit. Each push waits until a
/// second one is in flight (or every probed push has started), so a pool of two
/// is seen running two at once without relying on timing.
pub fn install_concurrency_probe_hook(repo: &Path, state: &Path) {
    fs::create_dir_all(state).unwrap();
    let total = read_counter(state, "total") + 1;
    fs::write(state.join("total"), format!("{total}\n")).unwrap();
    write_hook(
        repo,
        "pre-push",
        &format!(
            r#"#!/bin/sh
set -eu
state={state}
lock="$state/lock"
lock() {{
  # The shell's noclobber create is atomic. uutils `mkdir` (Ubuntu 26.04)
  # can report success to two processes creating the same directory.
  while ! (set -C; : > "$lock") 2>/dev/null; do sleep 0.01; done
}}
enter() {{
  lock
  live=$(cat "$state/live" 2>/dev/null || echo 0)
  live=$((live + $1))
  printf '%s\n' "$live" > "$state/live"
  peak=$(cat "$state/peak" 2>/dev/null || echo 0)
  if [ "$live" -gt "$peak" ]; then printf '%s\n' "$live" > "$state/peak"; fi
  if [ "$1" -gt 0 ]; then
    entered=$(cat "$state/entered" 2>/dev/null || echo 0)
    printf '%s\n' "$((entered + 1))" > "$state/entered"
  fi
  rm -f "$lock"
}}
waiting() {{
  lock
  live=$(cat "$state/live")
  entered=$(cat "$state/entered")
  rm -f "$lock"
  [ "$live" -lt 2 ] && [ "$entered" -lt "$(cat "$state/total")" ]
}}
enter 1
i=0
while waiting; do
  i=$((i + 1))
  if [ "$i" -ge 1000 ]; then
    echo "timed out waiting for a concurrent push" >&2
    exit 42
  fi
  sleep 0.01
done
enter -1
"#,
            state = shell_quote(&state.to_string_lossy())
        ),
    );
}

pub fn read_counter(state: &Path, name: &str) -> u32 {
    fs::read_to_string(state.join(name))
        .map(|value| value.trim().parse().unwrap_or(0))
        .unwrap_or(0)
}

/// Make the fake `gh` fail `pr create` for `repo` with `stderr`. When `once`
/// is set the failure is spent after one attempt, so the retry can succeed.
pub fn fake_gh_fail_create(fake_gh_dir: &Path, repo: &str, stderr: &str, once: bool) {
    fs::write(
        fake_gh_dir.join(format!("create-fail-{repo}")),
        format!("{stderr}\n"),
    )
    .unwrap();
    if once {
        fs::write(fake_gh_dir.join(format!("create-fail-once-{repo}")), "").unwrap();
    }
}

/// Make the fake `gh` report an existing PR once a create attempt has reached
/// it: the shape of a create whose reply was lost after the host stored it.
pub fn fake_gh_existing_after_create(fake_gh_dir: &Path, repo: &str) {
    fs::write(
        fake_gh_dir.join(format!("existing-after-create-{repo}")),
        "",
    )
    .unwrap();
}

pub fn fake_gh_create_attempts(fake_gh_dir: &Path, repo: &str) -> usize {
    fs::read_to_string(fake_gh_dir.join(format!("create-attempts-{repo}")))
        .map(|value| value.lines().count())
        .unwrap_or(0)
}

pub fn install_parallel_gate_hook(repo: &Path, hook: &str, gate: &Path, id: &str, peer: &str) {
    fs::create_dir_all(gate).unwrap();
    write_hook(
        repo,
        hook,
        &format!(
            r#"#!/bin/sh
set -eu
gate={gate}
id={id}
peer={peer}
touch "$gate/$id"
i=0
while [ ! -f "$gate/$peer" ]; do
  i=$((i + 1))
  if [ "$i" -ge 100 ]; then
    echo "timed out waiting for parallel push peer $peer" >&2
    exit 42
  fi
  sleep 0.05
done
"#,
            gate = shell_quote(&gate.to_string_lossy()),
            id = shell_quote(id),
            peer = shell_quote(peer)
        ),
    );
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn read_bundle(workspace: &Path) -> Value {
    let path = workspace.join(".knit/bundles/venue-capacity.bundle.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

pub fn write_bundle_publications(workspace: &Path, bundle_id: &str, state: &str) {
    write_bundle_publications_for_repos(workspace, bundle_id, state, &[]);
}

pub fn write_bundle_publications_for_repos(
    workspace: &Path,
    bundle_id: &str,
    state: &str,
    repo_ids: &[&str],
) {
    let path = workspace
        .join(".knit/bundles")
        .join(format!("{bundle_id}.bundle.json"));
    let mut bundle: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let publications = bundle["repos"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(_, repo)| repo_ids.is_empty() || repo_ids.contains(&repo["id"].as_str().unwrap()))
        .map(|(index, repo)| {
            let repo_id = repo["id"].as_str().unwrap();
            let head_branch = repo["featureBranch"].as_str().unwrap();
            let base_branch = repo["baseBranch"].as_str().unwrap();
            json!({
                "repoId": repo_id,
                "provider": "github",
                "kind": "pull_request",
                "number": (index + 1) as u64,
                "url": format!("https://github.com/acme/{repo_id}/pull/{}", index + 1),
                "baseBranch": base_branch,
                "headBranch": head_branch,
                "state": state,
                "updatedAt": "2026-05-22T00:00:00.000Z"
            })
        })
        .collect::<Vec<_>>();
    bundle["publications"] = json!(publications);
    fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(&bundle).unwrap()),
    )
    .unwrap();
}

/// An empty global-config home private to the calling test (libtest runs each
/// test on its own thread). Every `knit` invocation defaults `KNIT_HOME` here
/// so tests never read the running user's real `~/.config/knit/config.json`
/// (whose global remotes would otherwise merge into test workspaces and break
/// assertions). Landing ownership locks live in this home and are keyed by
/// project id, which most fixtures share (`demo`), so parallel tests must not
/// share it. Tests that need global config set their own `KNIT_HOME`, which
/// still overrides this default.
pub fn isolated_knit_home() -> String {
    thread_local! {
        static KNIT_HOME: PathBuf = {
            let dir = unique_temp_dir().join("global-knit-home");
            fs::create_dir_all(&dir).unwrap();
            dir
        };
    }
    KNIT_HOME.with(|dir| dir.to_string_lossy().to_string())
}

/// Isolated global Git config for the binary under test: `knit remote
/// sync-helpers` and clone-time helper installation write `git config
/// --global`, which must never touch the running user's real gitconfig.
pub fn isolated_git_config_global() -> String {
    let dir = std::path::PathBuf::from(isolated_knit_home());
    dir.join("gitconfig").to_string_lossy().to_string()
}

/// Ambient identity overrides (exported by editor/agent harnesses such as a
/// T3 Code session) would silently override the per-repo `git config` identity
/// every fixture sets and inject actor attribution, breaking actor/author
/// assertions. Test-provided env is applied after, so a test can still set any
/// of these deliberately.
fn scrub_ambient_git_identity(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if key.starts_with("GIT_AUTHOR_") || key.starts_with("GIT_COMMITTER_") {
            command.env_remove(key.as_ref());
        }
    }
    command
        .env_remove("T3_ACTOR_SESSION")
        .env_remove("T3_ACTOR_LABEL")
        .env_remove("T3_ACTOR_EMAIL");
}

/// A command for `program` (git, knit or a fixture) that sees none of the
/// developer's or agent session's environment: config injected through
/// `GIT_CONFIG_COUNT`/`GIT_CONFIG_PARAMETERS` (read before global config, so
/// an isolated `GIT_CONFIG_GLOBAL` alone does not shield against it), system
/// config, identity, editor, and the bundle/session a dogfooding run sits in.
/// Forge retries do not sleep unless a test sets `KNIT_RETRY_BASE_MS` itself.
pub fn hermetic(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .env("KNIT_HOME", isolated_knit_home())
        .env("GIT_CONFIG_GLOBAL", isolated_git_config_global())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // Replaces any injected config. Background maintenance would create
        // and remove files in a fixture while a test copies or inspects it.
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "gc.auto")
        .env("GIT_CONFIG_VALUE_1", "0")
        .env("KNIT_RETRY_BASE_MS", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_EDITOR")
        .env_remove("KNIT_BUNDLE")
        .env_remove("KNIT_SESSION")
        .env_remove("ELECTRON_RUN_AS_NODE");
    scrub_ambient_git_identity(&mut command);
    command
}

/// The knit binary under test in `cwd`, hermetic, with `env` applied last so a
/// test can still override any default (for example its own `KNIT_HOME`).
pub fn knit_command<I, S>(cwd: &Path, args: I, env: &[(&str, &str)]) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut command = hermetic(env!("CARGO_BIN_EXE_knit"));
    command.args(args).current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

/// `knit_command` with `fake_bin` first on PATH and `var` naming the fake's state directory.
fn knit_with_fake_bin_command<I, S>(
    cwd: &Path,
    args: I,
    fake_bin: &Path,
    var: &str,
    fake_dir: &Path,
    env: &[(&str, &str)],
) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(fake_bin.to_path_buf()).chain(std::env::split_paths(&old_path)),
    )
    .unwrap();
    let mut command = knit_command(cwd, args, &[]);
    command.env("PATH", path).env(var, fake_dir);
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

/// Run an expected failure: knit must exit with its user-facing error codes
/// (1 for errors, 2 for usage errors), never a panic or a signal.
pub fn expect_failure(mut command: Command) -> String {
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        matches!(output.status.code(), Some(1 | 2)) && !stderr.contains("panicked at"),
        "expected a clean failure (exit 1 or 2), got {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    format!("{stdout}{stderr}")
}

pub fn knit<I, S>(cwd: &Path, args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    run(knit_command(cwd, args, &[]))
}

pub fn knit_with_env<I, S>(cwd: &Path, args: I, env: &[(&str, &str)]) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    run(knit_command(cwd, args, env))
}

/// Like `expect_failure`, for a test whose own fixture kills knit: a death
/// by signal is accepted, a panic still is not.
pub fn expect_failure_or_kill(mut command: Command) -> String {
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        matches!(output.status.code(), Some(1 | 2) | None) && !stderr.contains("panicked at"),
        "expected a failure or a kill, got {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    format!("{stdout}{stderr}")
}

pub fn knit_fails<I, S>(cwd: &Path, args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    expect_failure(knit_command(cwd, args, &[]))
}

pub fn knit_fails_with_env<I, S>(cwd: &Path, args: I, env: &[(&str, &str)]) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    expect_failure(knit_command(cwd, args, env))
}

pub fn knit_with_fake_gh<I, S>(cwd: &Path, args: I, fake_bin: &Path, fake_gh_dir: &Path) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    knit_with_fake_gh_env(cwd, args, fake_bin, fake_gh_dir, &[])
}

pub fn knit_with_fake_gh_env<I, S>(
    cwd: &Path,
    args: I,
    fake_bin: &Path,
    fake_gh_dir: &Path,
    env: &[(&str, &str)],
) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    run(knit_with_fake_bin_command(
        cwd,
        args,
        fake_bin,
        "GH_FAKE_DIR",
        fake_gh_dir,
        env,
    ))
}

/// The command `knit_with_fake_gh_env` runs, for tests that drive the
/// process themselves (timing it, signalling it).
pub fn knit_command_with_fake_gh<I, S>(
    cwd: &Path,
    args: I,
    fake_bin: &Path,
    fake_gh_dir: &Path,
    env: &[(&str, &str)],
) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(fake_bin.to_path_buf()).chain(std::env::split_paths(&old_path)),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_knit"));
    command
        .args(args)
        .current_dir(cwd)
        .env("KNIT_HOME", isolated_knit_home())
        .env("GIT_CONFIG_GLOBAL", isolated_git_config_global())
        .env_remove("KNIT_BUNDLE")
        .env_remove("KNIT_SESSION")
        .env("PATH", path)
        .env("GH_FAKE_DIR", fake_gh_dir);
    scrub_ambient_git_identity(&mut command);
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

/// Whether a process with this pid still runs (a zombie counts as gone).
#[cfg(unix)]
pub fn process_alive(pid: &str) -> bool {
    Command::new("ps")
        .args(["-o", "stat=", "-p", pid.trim()])
        .output()
        .map(|output| {
            let stat = String::from_utf8_lossy(&output.stdout);
            output.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z')
        })
        .unwrap_or(false)
}

pub fn knit_fails_with_fake_gh<I, S>(
    cwd: &Path,
    args: I,
    fake_bin: &Path,
    fake_gh_dir: &Path,
) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    knit_fails_with_fake_gh_env(cwd, args, fake_bin, fake_gh_dir, &[])
}

pub fn knit_fails_with_fake_gh_env<I, S>(
    cwd: &Path,
    args: I,
    fake_bin: &Path,
    fake_gh_dir: &Path,
    env: &[(&str, &str)],
) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    expect_failure(knit_with_fake_bin_command(
        cwd,
        args,
        fake_bin,
        "GH_FAKE_DIR",
        fake_gh_dir,
        env,
    ))
}

pub fn knit_with_fake_forge<I, S>(
    cwd: &Path,
    args: I,
    fake_bin: &Path,
    fake_dir: &Path,
    env: &[(&str, &str)],
) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut command =
        knit_with_fake_bin_command(cwd, args, fake_bin, "FORGE_FAKE_DIR", fake_dir, &[]);
    scrub_ambient_forge_env(&mut command);
    for (key, value) in env {
        command.env(key, value);
    }
    run(command)
}

/// Strip forge token/base env vars so spawned knit processes never pick up a
/// developer's real credentials (or a sibling test's `set_var`) and silently
/// switch adapters into native REST mode.
pub fn scrub_ambient_forge_env(command: &mut Command) {
    for var in [
        "KNIT_GITLAB_API_BASE",
        "KNIT_GITLAB_TOKEN",
        "GITLAB_TOKEN",
        "KNIT_FORGEJO_API_BASE",
        "KNIT_FORGEJO_TOKEN",
        "CODEBERG_TOKEN",
        "GITEA_TOKEN",
        "KNIT_BITBUCKET_API_BASE",
        "KNIT_BITBUCKET_ACCESS_TOKEN",
        "KNIT_BITBUCKET_EMAIL",
        "KNIT_BITBUCKET_API_TOKEN",
    ] {
        command.env_remove(var);
    }
}

pub fn git<I, S>(cwd: &Path, args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut command = hermetic("git");
    command.args(args).current_dir(cwd);
    run(command)
}

pub fn git_success<I, S>(cwd: &Path, args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut command = hermetic("git");
    command.args(args).current_dir(cwd);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    command.status().unwrap().success()
}

/// Spawn a short-lived child process, wait for it to exit, and return its pid.
pub fn exited_process_pid() -> u32 {
    let mut child = if cfg!(windows) {
        Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("spawn cmd")
    } else {
        Command::new("true").spawn().expect("spawn true")
    };
    let pid = child.id();
    child.wait().unwrap();
    pid
}

pub fn run(mut command: Command) -> String {
    let output = command.output().unwrap();
    if !output.status.success() {
        panic!(
            "command failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8_lossy(&output.stdout).to_string()
}

pub fn write_fake_gh(fake_bin: &Path, fake_gh_dir: &Path) {
    fs::create_dir_all(fake_bin).unwrap();
    fs::create_dir_all(fake_gh_dir).unwrap();
    let script = fake_bin.join("gh");
    fs::write(
        &script,
        r#"#!/bin/sh
set -eu

api_pr_json() {
  pr_repo="$1"
  number="$2"
  base="main"
  if [ -f "$GH_FAKE_DIR/api-$pr_repo.base" ]; then
    base="$(cat "$GH_FAKE_DIR/api-$pr_repo.base")"
  fi
  head="knit/artifact-publish"
  if [ -f "$GH_FAKE_DIR/api-$pr_repo.head" ]; then
    head="$(cat "$GH_FAKE_DIR/api-$pr_repo.head")"
  fi
  state="open"
  merged="false"
  if [ -f "$GH_FAKE_DIR/merged-$pr_repo" ]; then
    state="closed"
    merged="true"
  fi
  title="$pr_repo PR"
  if [ -f "$GH_FAKE_DIR/revert-$pr_repo.number" ] && [ "$number" = "$(cat "$GH_FAKE_DIR/revert-$pr_repo.number")" ]; then
    state="open"
    merged="false"
    if [ -f "$GH_FAKE_DIR/merged-revert-$pr_repo" ]; then
      state="closed"
      merged="true"
    fi
    title="Revert $pr_repo PR"
    head="knit/revert-$pr_repo"
  fi
  mergeable="true"
  mergestate="clean"
  if [ -f "$GH_FAKE_DIR/conflict-$pr_repo" ]; then
    mergeable="false"
    mergestate="dirty"
  fi
  draft="false"
  if [ "${GH_FAKE_DRAFT:-0}" = "1" ]; then
    draft="true"
  fi
  head_oid="$pr_repo-head"
  # Like GitHub, an open review's head is its branch's tip on the remote;
  # a merged or closed one keeps the head it had.
  pushed=""
  if [ "$state" = "open" ]; then
    pushed="$(git ls-remote origin "refs/heads/$head" 2>/dev/null | cut -f1)"
  fi
  if [ -n "$pushed" ]; then
    head_oid="$pushed"
  fi
  if [ "$head" = "knit/revert-$pr_repo" ] && [ -f "$GH_FAKE_DIR/revert-head-$pr_repo" ]; then
    head_oid="$(cat "$GH_FAKE_DIR/revert-head-$pr_repo")"
  elif [ "$head" != "knit/revert-$pr_repo" ] && [ -f "$GH_FAKE_DIR/head-$pr_repo" ]; then
    head_oid="$(cat "$GH_FAKE_DIR/head-$pr_repo")"
  fi
  merge_sha="null"
  if [ "$merged" = "true" ]; then
    merged_marker="merged-$pr_repo"
    if [ "$head" = "knit/revert-$pr_repo" ]; then
      merged_marker="merged-revert-$pr_repo"
    fi
    if [ -f "$GH_FAKE_DIR/$merged_marker.sha" ]; then
      merge_sha="\"$(cat "$GH_FAKE_DIR/$merged_marker.sha")\""
    fi
  fi
  printf '{"number":%s,"html_url":"https://github.com/acme/%s/pull/%s","state":"%s","title":"%s","body":"Existing body","draft":%s,"head":{"ref":"%s","sha":"%s"},"base":{"ref":"%s"},"merged":%s,"merge_commit_sha":%s,"mergeable":%s,"mergeable_state":"%s"}\n' "$number" "$pr_repo" "$number" "$state" "$title" "$draft" "$head" "$head_oid" "$base" "$merged" "$merge_sha" "$mergeable" "$mergestate"
}

if [ "$1" = "api" ]; then
  shift
  method="GET"
  endpoint=""
  input=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --method)
        method="$2"
        shift 2
        ;;
      --input)
        input="$2"
        shift 2
        ;;
      --jq)
        shift 2
        ;;
      -*)
        shift
        ;;
      *)
        if [ -z "$endpoint" ]; then
          endpoint="$1"
        fi
        shift
        ;;
      esac
  done
  endpoint_path="${endpoint%%\?*}"
  # Scripted CI on a review's head commit: `ci-<repo>` holds one line per
  # check-runs read (`pending`, `pass` or `fail`), the last line repeating.
  # Without the file these endpoints stay unanswered, as they always were.
  case "$endpoint_path" in
    repos/acme/*/commits/*/check-runs|repos/acme/*/commits/*/status)
      ci_repo="${endpoint_path#repos/acme/}"
      ci_repo="${ci_repo%%/*}"
      ci_file="$GH_FAKE_DIR/ci-$ci_repo"
      if [ -f "$ci_file" ]; then
        case "$endpoint_path" in
          */status)
            printf '{"statuses":[]}\n'
            ;;
          *)
            ci="$(head -n 1 "$ci_file")"
            if [ "$(wc -l < "$ci_file")" -gt 1 ]; then
              tail -n +2 "$ci_file" > "$ci_file.next"
              mv "$ci_file.next" "$ci_file"
            fi
            printf '%s\n' "$ci" >> "$GH_FAKE_DIR/ci-reads-$ci_repo"
            # Something else changing while Knit waits, run once.
            if [ -f "$GH_FAKE_DIR/ci-hook-$ci_repo" ]; then
              mv "$GH_FAKE_DIR/ci-hook-$ci_repo" "$GH_FAKE_DIR/ci-hook-$ci_repo.ran"
              sh "$GH_FAKE_DIR/ci-hook-$ci_repo.ran"
            fi
            case "$ci" in
              pass) conclusion='"success"'; status=completed ;;
              fail) conclusion='"failure"'; status=completed ;;
              *) conclusion=null; status=in_progress ;;
            esac
            printf '{"check_runs":[{"name":"build","status":"%s","conclusion":%s}]}\n' "$status" "$conclusion"
            ;;
        esac
        exit 0
      fi
      ;;
  esac
  case "$endpoint_path" in
    repos/acme/*/pulls|repos/acme/*/pulls/*)
      pr_repo="${endpoint_path#repos/acme/}"
      pr_repo="${pr_repo%%/*}"
      ;;
    *) pr_repo=other ;;
  esac
  case "$pr_repo" in
    backend) number=101 ;;
    frontend) number=202 ;;
    *) number=303 ;;
  esac
  if [ -f "$GH_FAKE_DIR/next-$pr_repo.number" ]; then
    number="$(cat "$GH_FAKE_DIR/next-$pr_repo.number")"
  fi
  case "$endpoint_path" in
    repos/acme/*/pulls)
      if [ "$method" = "GET" ]; then
        printf '%s\n' "$method" > "$GH_FAKE_DIR/api-$pr_repo-find.method"
        printf '%s\n' "$endpoint" > "$GH_FAKE_DIR/api-$pr_repo-find.endpoint"
        printf '%s\n' "${GH_PROMPT_DISABLED:-}" > "$GH_FAKE_DIR/api-$pr_repo-find.prompt"
        if [ -f "$GH_FAKE_DIR/existing-$pr_repo" ]; then
          printf '['
          api_pr_json "$pr_repo" "$number"
          printf ']\n'
        else
          printf '[]\n'
        fi
      elif [ "$method" = "POST" ]; then
        if [ -f "$GH_FAKE_DIR/create-fail-$pr_repo" ]; then
          cat "$GH_FAKE_DIR/create-fail-$pr_repo" >&2
          if [ -f "$GH_FAKE_DIR/create-fail-once-$pr_repo" ]; then
            rm -f "$GH_FAKE_DIR/create-fail-once-$pr_repo" "$GH_FAKE_DIR/create-fail-$pr_repo"
          fi
          exit 1
        fi
        if [ "$input" = "-" ]; then
          cat > "$GH_FAKE_DIR/api-$pr_repo.json"
          sed -n 's/.*"head":"\([^"]*\)".*/\1/p' "$GH_FAKE_DIR/api-$pr_repo.json" > "$GH_FAKE_DIR/api-$pr_repo.head"
          sed -n 's/.*"base":"\([^"]*\)".*/\1/p' "$GH_FAKE_DIR/api-$pr_repo.json" > "$GH_FAKE_DIR/api-$pr_repo.base"
        else
          : > "$GH_FAKE_DIR/api-$pr_repo.json"
        fi
        printf '%s\n' "$method" > "$GH_FAKE_DIR/api-$pr_repo.method"
        printf '%s\n' "$endpoint" > "$GH_FAKE_DIR/api-$pr_repo.endpoint"
        printf '%s\n' "${GH_PROMPT_DISABLED:-}" > "$GH_FAKE_DIR/api-$pr_repo.prompt"
        printf 'https://github.com/acme/%s/pull/%s\n' "$pr_repo" "$number"
      else
        echo "unexpected gh api method for pull collection: $method" >&2
        exit 1
      fi
      ;;
    repos/acme/*/pulls/*)
      number="${endpoint_path##*/}"
      if [ "$method" = "GET" ]; then
        printf '%s\n' "$method" > "$GH_FAKE_DIR/api-$pr_repo-view.method"
        printf '%s\n' "$endpoint" > "$GH_FAKE_DIR/api-$pr_repo-view.endpoint"
        printf '%s\n' "${GH_PROMPT_DISABLED:-}" > "$GH_FAKE_DIR/api-$pr_repo-view.prompt"
        api_pr_json "$pr_repo" "$number"
      elif [ "$method" = "PATCH" ]; then
        if [ "$input" = "-" ]; then
          cat > "$GH_FAKE_DIR/api-$pr_repo-edit.json"
        else
          : > "$GH_FAKE_DIR/api-$pr_repo-edit.json"
        fi
        printf '%s\n' "$method" > "$GH_FAKE_DIR/api-$pr_repo-edit.method"
        printf '%s\n' "$endpoint" > "$GH_FAKE_DIR/api-$pr_repo-edit.endpoint"
        printf '%s\n' "${GH_PROMPT_DISABLED:-}" > "$GH_FAKE_DIR/api-$pr_repo-edit.prompt"
        api_pr_json "$pr_repo" "$number"
      else
        echo "unexpected gh api method for pull item: $method" >&2
        exit 1
      fi
      ;;
    *)
      echo "unexpected gh api endpoint: $endpoint" >&2
      exit 1
      ;;
  esac
  exit 0
fi

if [ "$1" != "pr" ]; then
  echo "unexpected gh command: $*" >&2
  exit 1
fi
shift
sub="$1"
shift
repo="$(basename "$PWD")"

case "$sub" in
  list)
    if [ -f "$GH_FAKE_DIR/existing-after-create-$repo" ] && [ -f "$GH_FAKE_DIR/create-attempted-$repo" ]; then
      case "$repo" in
        backend) number=101 ;;
        frontend) number=202 ;;
        *) number=303 ;;
      esac
      printf '[{"number":%s,"url":"https://github.com/acme/%s/pull/%s","state":"OPEN","title":"%s PR","baseRefName":"main","headRefName":"knit/venue-capacity","body":"Existing body","isDraft":false,"headRefOid":"%s-head","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":""}]\n' "$number" "$repo" "$number" "$repo" "$repo"
    else
      printf '[]\n'
    fi
    ;;
  create)
    base="main"
    args="$*"
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --base)
          base="$2"
          shift 2
          ;;
        --head)
          printf '%s\n' "$2" > "$GH_FAKE_DIR/create-$repo.head"
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    printf '%s\n' "$base" > "$GH_FAKE_DIR/create-$repo.base"
    printf '%s\n' "$args" > "$GH_FAKE_DIR/create-$repo.args"
    cat > "$GH_FAKE_DIR/create-$repo.md"
    printf 'x\n' >> "$GH_FAKE_DIR/create-attempts-$repo"
    printf 'pr-create-%s\n' "$repo" >> "$GH_FAKE_DIR/order-log.txt"
    touch "$GH_FAKE_DIR/create-attempted-$repo"
    # A host that never answers: record who is waiting so a test can check
    # that nothing outlives the timeout.
    if [ -f "$GH_FAKE_DIR/create-hang-$repo" ]; then
      printf '%s\n' "$$" > "$GH_FAKE_DIR/create-hang-$repo.pid"
      sleep 30 &
      printf '%s\n' "$!" > "$GH_FAKE_DIR/create-hang-$repo.sleep"
      wait "$!"
    fi
    if [ -f "$GH_FAKE_DIR/create-gate-$repo" ]; then
      sh "$GH_FAKE_DIR/create-gate-$repo"
    fi
    if [ -f "$GH_FAKE_DIR/create-fail-$repo" ]; then
      cat "$GH_FAKE_DIR/create-fail-$repo" >&2
      if [ -f "$GH_FAKE_DIR/create-fail-once-$repo" ]; then
        rm -f "$GH_FAKE_DIR/create-fail-once-$repo" "$GH_FAKE_DIR/create-fail-$repo"
      fi
      exit 1
    fi
    case "$repo" in
      backend) number=101 ;;
      frontend) number=202 ;;
      *) number=303 ;;
    esac
    if [ -f "$GH_FAKE_DIR/next-$repo.number" ]; then
      number="$(cat "$GH_FAKE_DIR/next-$repo.number")"
    fi
    printf 'https://github.com/acme/%s/pull/%s\n' "$repo" "$number"
    ;;
  view)
    url="$1"
    tail="${url#https://github.com/acme/}"
    pr_repo="${tail%%/*}"
    number="${url##*/}"
    # `view-rendezvous` holds a repo count: each view waits (bounded) for that
    # many views to be in flight at once and records whether they met.
    if [ -f "$GH_FAKE_DIR/view-rendezvous" ]; then
      : > "$GH_FAKE_DIR/view-arrived-$pr_repo"
      want="$(cat "$GH_FAKE_DIR/view-rendezvous")"
      tries=0
      while [ "$(ls "$GH_FAKE_DIR" | grep -c '^view-arrived-')" -lt "$want" ] && [ "$tries" -lt 200 ]; do
        sleep 0.05
        tries=$((tries + 1))
      done
      if [ "$(ls "$GH_FAKE_DIR" | grep -c '^view-arrived-')" -ge "$want" ]; then
        : > "$GH_FAKE_DIR/view-met-$pr_repo"
      fi
    fi
    base="main"
    if [ -f "$GH_FAKE_DIR/create-$pr_repo.base" ]; then
      base="$(cat "$GH_FAKE_DIR/create-$pr_repo.base")"
    fi
    state="OPEN"
    title="$pr_repo PR"
    head="knit/venue-capacity"
    if [ -f "$GH_FAKE_DIR/revert-$pr_repo.number" ] && [ "$number" = "$(cat "$GH_FAKE_DIR/revert-$pr_repo.number")" ]; then
      state="OPEN"
      if [ -f "$GH_FAKE_DIR/merged-revert-$pr_repo" ]; then
        state="MERGED"
      fi
      title="Revert $pr_repo PR"
      head="knit/revert-$pr_repo"
    elif [ -f "$GH_FAKE_DIR/merged-$pr_repo" ]; then
      state="MERGED"
    fi
    draft="false"
    if [ "${GH_FAKE_DRAFT:-0}" = "1" ]; then
      draft="true"
    fi
    mergeable="MERGEABLE"
    mergestate="CLEAN"
    if [ -f "$GH_FAKE_DIR/conflict-$pr_repo" ]; then
      mergeable="CONFLICTING"
      mergestate="DIRTY"
    fi
    if [ -f "$GH_FAKE_DIR/computing-$pr_repo" ] && [ "$state" = "OPEN" ]; then
      left="$(cat "$GH_FAKE_DIR/computing-$pr_repo")"
      if [ "$left" -gt 0 ]; then
        mergeable="UNKNOWN"
        mergestate="UNKNOWN"
        printf '%s\n' "$((left - 1))" > "$GH_FAKE_DIR/computing-$pr_repo"
      fi
    fi
    review="${GH_FAKE_REVIEW:-}"
    head_oid="$pr_repo-head"
    # Like GitHub, an open review's head is its branch's tip on the remote;
    # a merged or closed one keeps the head it had.
    pushed_branch="$head"
    if [ -f "$GH_FAKE_DIR/create-$pr_repo.head" ] && [ "$head" != "knit/revert-$pr_repo" ]; then
      pushed_branch="$(cat "$GH_FAKE_DIR/create-$pr_repo.head")"
    fi
    pushed=""
    if [ "$state" = "OPEN" ]; then
      pushed="$(git ls-remote origin "refs/heads/$pushed_branch" 2>/dev/null | cut -f1)"
    fi
    if [ -n "$pushed" ]; then
      head_oid="$pushed"
    fi
    if [ "$head" = "knit/revert-$pr_repo" ] && [ -f "$GH_FAKE_DIR/revert-head-$pr_repo" ]; then
      head_oid="$(cat "$GH_FAKE_DIR/revert-head-$pr_repo")"
    elif [ "$head" != "knit/revert-$pr_repo" ] && [ -f "$GH_FAKE_DIR/head-$pr_repo" ]; then
      head_oid="$(cat "$GH_FAKE_DIR/head-$pr_repo")"
    fi
    merge_commit="null"
    if [ "$state" = "MERGED" ]; then
      merged_marker="merged-$pr_repo"
      if [ "$head" = "knit/revert-$pr_repo" ]; then
        merged_marker="merged-revert-$pr_repo"
      fi
      merge_oid="0123456789abcdef0123456789abcdef01234567"
      if [ -f "$GH_FAKE_DIR/$merged_marker.sha" ]; then
        merge_oid="$(cat "$GH_FAKE_DIR/$merged_marker.sha")"
      fi
      merge_commit="{\"oid\":\"$merge_oid\"}"
    fi
    printf '{"number":%s,"url":"%s","state":"%s","title":"%s","baseRefName":"%s","headRefName":"%s","body":"Existing body","isDraft":%s,"headRefOid":"%s","mergeable":"%s","mergeStateStatus":"%s","reviewDecision":"%s","mergeCommit":%s}\n' "$number" "$url" "$state" "$title" "$base" "$head" "$draft" "$head_oid" "$mergeable" "$mergestate" "$review" "$merge_commit"
    ;;
  edit)
    url="$1"
    shift
    tail="${url#https://github.com/acme/}"
    pr_repo="${tail%%/*}"
    edited_base=""
    body_file=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --base)
          edited_base="$2"
          shift 2
          ;;
        --title)
          printf '%s\n' "$2" > "$GH_FAKE_DIR/edit-$pr_repo.title"
          shift 2
          ;;
        --body-file)
          body_file="$2"
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    if [ -n "$edited_base" ]; then
      printf '%s\n' "$edited_base" > "$GH_FAKE_DIR/create-$pr_repo.base"
      printf '%s\n' "$pr_repo $edited_base" >> "$GH_FAKE_DIR/retarget-order.txt"
    elif [ "$body_file" = "-" ]; then
      cat > "$GH_FAKE_DIR/edit-$pr_repo.md"
    fi
    printf '%s\n' "$url"
    ;;
  revert)
    url="$1"
    shift
    tail="${url#https://github.com/acme/}"
    pr_repo="${tail%%/*}"
    title="Revert $pr_repo PR"
    body_written=0
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --title)
          title="$2"
          shift 2
          ;;
        --body-file)
          if [ "$2" = "-" ]; then
            cat > "$GH_FAKE_DIR/revert-$pr_repo.md"
          else
            cp "$2" "$GH_FAKE_DIR/revert-$pr_repo.md"
          fi
          body_written=1
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    if [ "$body_written" -eq 0 ]; then
      : > "$GH_FAKE_DIR/revert-$pr_repo.md"
    fi
    case "$pr_repo" in
      backend) number=901 ;;
      frontend) number=902 ;;
      *) number=903 ;;
    esac
    printf '%s\n' "$number" > "$GH_FAKE_DIR/revert-$pr_repo.number"
    printf '%s\n' "$title" > "$GH_FAKE_DIR/revert-$pr_repo.title"
    printf '%s\n' "$pr_repo" >> "$GH_FAKE_DIR/revert-order.txt"
    printf 'https://github.com/acme/%s/pull/%s\n' "$pr_repo" "$number"
    ;;
  checks)
    if [ "${GH_FAKE_CHECKS_FORBIDDEN:-0}" = "1" ]; then
      echo "GraphQL: Resource not accessible by personal access token (repository.pullRequest.statusCheckRollup)" >&2
      exit 1
    fi
    if [ "${GH_FAKE_NO_REQUIRED_CHECKS_ERROR:-0}" = "1" ]; then
      echo "no required checks reported" >&2
      exit 1
    fi
    if [ "${GH_FAKE_CHECKS_FAIL:-0}" = "1" ]; then
      printf '[{"name":"test","state":"FAILURE","bucket":"fail"}]\n'
    else
      printf '[]\n'
    fi
    ;;
  merge)
    url="$1"
    tail="${url#https://github.com/acme/}"
    pr_repo="${tail%%/*}"
    printf '%s\n' "$pr_repo" >> "$GH_FAKE_DIR/merge-order.txt"
    method=""
    for arg in "$@"; do
      case "$arg" in
        --merge|--squash|--rebase) method="$arg" ;;
      esac
    done
    printf '%s %s\n' "$pr_repo" "$method" >> "$GH_FAKE_DIR/merge-methods.txt"
    printf '%s\n' "$*" >> "$GH_FAKE_DIR/merge-args-$pr_repo.txt"
    merge_head="knit/venue-capacity"
    merged_marker="merged-$pr_repo"
    if [ -f "$GH_FAKE_DIR/revert-$pr_repo.number" ] && [ "${url##*/}" = "$(cat "$GH_FAKE_DIR/revert-$pr_repo.number")" ]; then
      merge_head="knit/revert-$pr_repo"
      merged_marker="merged-revert-$pr_repo"
    fi
    # Opt-in real merge: tests that need an immutable merged revision name a
    # clone whose origin is the repo's remote.
    if [ -f "$GH_FAKE_DIR/clone-$pr_repo" ]; then
      clone="$(cat "$GH_FAKE_DIR/clone-$pr_repo")"
      git -C "$clone" fetch -q origin main
      git -C "$clone" checkout -q main
      git -C "$clone" reset -q --hard origin/main
      git -C "$clone" fetch -q origin "$merge_head"
      git -C "$clone" merge -q --no-ff --no-edit FETCH_HEAD
      git -C "$clone" push -q origin main
      git -C "$clone" rev-parse HEAD > "$GH_FAKE_DIR/$merged_marker.sha"
    fi
    touch "$GH_FAKE_DIR/$merged_marker"
    touch "$GH_FAKE_DIR/merged-$pr_repo"
    printf 'Merged pull request %s\n' "$url"
    ;;
  *)
    echo "unexpected gh pr command: $sub" >&2
    exit 1
    ;;
esac
"#,
    )
    .unwrap();
    make_executable(&script);
    write_windows_shim(&script);
}

/// Discover Python once, including Windows installations without `python3`.
pub fn python_executable() -> &'static str {
    static PYTHON: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PYTHON.get_or_init(|| {
        for name in ["python3", "python", "py"] {
            if let Ok(output) = Command::new(name)
                .args([
                    "-c",
                    "import sys; assert sys.version_info.major == 3; print(sys.executable)",
                ])
                .output()
            {
                if output.status.success() {
                    return String::from_utf8(output.stdout).unwrap().trim().to_owned();
                }
            }
        }
        panic!("Python fixtures require a working Python 3 interpreter");
    })
}

/// The Windows forge launcher runs extensionless fixtures through `sh`.
/// Keep that entry point a shell script, with Python in a separate file.
pub fn write_fake_python_cli(fake_bin: &Path, name: &str, source: &str) {
    fs::create_dir_all(fake_bin).unwrap();
    let script = fake_bin.join(name);
    let python_script = fake_bin.join(format!("{name}.py"));
    fs::write(&python_script, source).unwrap();
    let quote = |value: &str| format!("'{}'", value.replace('\\', "/").replace('\'', "'\\''"));
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nexec {} {} \"$@\"\n",
            quote(python_executable()),
            quote(&python_script.to_string_lossy()),
        ),
    )
    .unwrap();
    make_executable(&script);
    write_windows_shim(&script);
}

/// Mark a fake script executable on Unix. On Windows execute bits do not
/// exist; the `.cmd` shim from `write_windows_shim` makes it spawnable.
fn make_executable(script: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(script, permissions).unwrap();
    }
    #[cfg(not(unix))]
    let _ = script;
}

/// On Windows, `Command::new("gh")` cannot spawn a shebang script. Write a
/// sibling `gh.cmd` that runs the sh script through Git for Windows' `sh`,
/// which is present wherever git is.
fn write_windows_shim(script: &Path) {
    #[cfg(windows)]
    {
        let shim = script.with_extension("cmd");
        fs::write(
            shim,
            "@sh \"%~dp0{}\" %*\r\n".replace("{}", &script.file_name().unwrap().to_string_lossy()),
        )
        .unwrap();
    }
    #[cfg(not(windows))]
    let _ = script;
}

pub fn write_fake_glab(fake_bin: &Path, fake_dir: &Path) {
    fs::create_dir_all(fake_bin).unwrap();
    fs::create_dir_all(fake_dir).unwrap();
    let script = fake_bin.join("glab");
    fs::write(
        &script,
        r##"#!/bin/sh
set -eu
repo="$(basename "$PWD")"
if [ "$1" = "api" ]; then
  case "$*" in
    *"/approvals"*) printf '{"approved":true}\n' ;;
    *"/pipelines"*) printf '[]\n' ;;
    *) printf '{}\n' ;;
  esac
  exit 0
fi
[ "$1" = "mr" ] || { echo "unexpected glab command: $*" >&2; exit 1; }
sub="$2"
case "$sub" in
  list) printf '[]\n' ;;
  create)
    printf '%s\n' "$*" >"$FORGE_FAKE_DIR/glab-create.args"
    printf 'https://gitlab.com/acme/%s/-/merge_requests/12\n' "$repo"
    ;;
  view)
    state="opened"
    [ ! -f "$FORGE_FAKE_DIR/glab-merged" ] || state="merged"
    printf '{"iid":12,"web_url":"https://gitlab.com/acme/%s/-/merge_requests/12","state":"%s","title":"feature","target_branch":"main","source_branch":"knit/forge-workspace","description":"body","sha":"deadbeef","detailed_merge_status":"mergeable"}\n' "$repo" "$state"
    ;;
  update) printf '%s\n' "$*" >"$FORGE_FAKE_DIR/glab-update.args" ;;
  merge)
    printf '%s\n' "$*" >"$FORGE_FAKE_DIR/glab-merge.args"
    : >"$FORGE_FAKE_DIR/glab-merged"
    ;;
  *) echo "unexpected glab mr command: $*" >&2; exit 1 ;;
esac
"##,
    )
    .unwrap();
    make_executable(&script);
    write_windows_shim(&script);
}

pub fn write_fake_tea(fake_bin: &Path, fake_dir: &Path) {
    fs::create_dir_all(fake_bin).unwrap();
    fs::create_dir_all(fake_dir).unwrap();
    let script = fake_bin.join("tea");
    fs::write(
        &script,
        r##"#!/bin/sh
set -eu
repo="$(basename "$PWD")"
if [ "$1" = "api" ]; then
  endpoint="$4"
  # Git for Windows' sh expands the braces of an argument a native program passes it.
  case "$endpoint" in
    repos/owner/repo/*) endpoint="repos/{owner}/{repo}/${endpoint#repos/owner/repo/}" ;;
  esac
  case "$endpoint" in
    version) printf '{"version":"1.21.0"}\n' ;;
    "repos/{owner}/{repo}/pulls/main/"*)
      if [ -f "$FORGE_FAKE_DIR/tea-created" ]; then
        printf '{"number":4,"html_url":"https://codeberg.org/acme/%s/pulls/4","state":"open","title":"feature","head":{"ref":"%s","sha":"deadbeef"},"base":{"ref":"main"}}\n' "$repo" "${endpoint#repos/\{owner\}/\{repo\}/pulls/main/}"
      else
        echo "Error: 404 Not Found" >&2
        exit 1
      fi
      ;;
    "repos/{owner}/{repo}/pulls/"*)
      index="${endpoint#repos/\{owner\}/\{repo\}/pulls/}"
      if [ -f "$FORGE_FAKE_DIR/tea-created" ] && [ "$index" = 4 ] || [ -f "$FORGE_FAKE_DIR/tea-review-$index" ]; then
        merged=false
        [ ! -f "$FORGE_FAKE_DIR/tea-merged" ] || merged=true
        printf '{"number":%s,"html_url":"https://codeberg.org/acme/%s/pulls/%s","state":"open","merged":%s,"title":"feature","head":{"ref":"knit/forge-workspace","sha":"deadbeef"},"base":{"ref":"main"}}\n' "$index" "$repo" "$index" "$merged"
      else
        echo "Error: 404 Not Found" >&2
        exit 1
      fi
      ;;
    *) echo "unexpected tea api endpoint: $endpoint" >&2; exit 1 ;;
  esac
  exit 0
fi
[ "$1" = "pr" ] || { echo "unexpected tea command: $*" >&2; exit 1; }
sub="$2"
case "$sub" in
  create)
    printf '%s\n' "$*" >"$FORGE_FAKE_DIR/tea-create.args"
    : >"$FORGE_FAKE_DIR/tea-created"
    printf 'https://codeberg.org/acme/%s/pulls/4\n' "$repo"
    ;;
  edit) printf '%s\n' "$*" >"$FORGE_FAKE_DIR/tea-edit.args" ;;
  merge)
    printf '%s\n' "$*" >"$FORGE_FAKE_DIR/tea-merge.args"
    : >"$FORGE_FAKE_DIR/tea-merged"
    ;;
  *) echo "unexpected tea pr command: $*" >&2; exit 1 ;;
esac
"##,
    )
    .unwrap();
    make_executable(&script);
    write_windows_shim(&script);
}

/// Serve a fake GitHub REST API on a local port, mirroring the routes the
/// native `KNIT_GITHUB_API_TRANSPORT` transport hits. State is shared with the
/// fake `gh` script through marker files in `fake_gh_dir` (`merged-backend`),
/// and requests are captured as `api-backend-*.json` / `api.authorization`.
pub fn spawn_fake_github_api(fake_gh_dir: &Path) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    fs::create_dir_all(fake_gh_dir).unwrap();
    let dir = fake_gh_dir.to_path_buf();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                let _ = handle_fake_github_request(&mut stream, &dir);
            });
        }
    });
    base_url
}

/// Serve the Bitbucket Cloud routes exercised by the native adapter.
pub fn spawn_fake_bitbucket_api(dir: &Path) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    fs::create_dir_all(dir).unwrap();
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                let _ = handle_fake_bitbucket_request(&mut stream, &dir);
            });
        }
    });
    base_url
}

fn fake_bitbucket_pr_json(dir: &Path, number: &str) -> String {
    let merged = dir.join("merged-backend").exists();
    let state = if merged { "MERGED" } else { "OPEN" };
    let base =
        fs::read_to_string(dir.join("bitbucket-backend.base")).unwrap_or_else(|_| "main".into());
    format!(
        "{{\"id\":{number},\"links\":{{\"html\":{{\"href\":\"https://bitbucket.org/acme/backend/pull-requests/{number}\"}}}},\"title\":\"backend PR\",\"state\":\"{state}\",\"description\":\"Existing body\",\"draft\":false,\"source\":{{\"branch\":{{\"name\":\"knit/forge\"}},\"commit\":{{\"hash\":\"deadbeefcafe\"}}}},\"destination\":{{\"branch\":{{\"name\":\"{}\"}}}},\"participants\":[{{\"approved\":true}}]}}",
        base.trim()
    )
}

fn handle_fake_bitbucket_request(
    stream: &mut std::net::TcpStream,
    dir: &Path,
) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let mut content_length = 0usize;
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.trim().parse().unwrap_or(0),
                "authorization" => authorization = value.trim().to_string(),
                _ => {}
            }
        }
    }
    let mut body = vec![0; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body = String::from_utf8_lossy(&body).to_string();
    if !authorization.is_empty() {
        fs::write(dir.join("bitbucket.authorization"), authorization).unwrap();
    }
    let path = target
        .split('?')
        .next()
        .unwrap_or_default()
        .trim_start_matches('/');
    if target.contains("?q=") {
        fs::write(dir.join("bitbucket.query"), &target).unwrap();
    }
    let segments = path.split('/').collect::<Vec<_>>();
    let (status, response) = match (method.as_str(), segments.as_slice()) {
        ("GET", ["repositories", "acme", "backend", "pullrequests"]) => {
            let response = if dir.join("existing-backend").exists() {
                format!("{{\"values\":[{}]}}", fake_bitbucket_pr_json(dir, "101"))
            } else {
                "{\"values\":[]}".to_string()
            };
            (200, response)
        }
        ("POST", ["repositories", "acme", "backend", "pullrequests"]) => {
            fs::write(dir.join("bitbucket-create.json"), &body).unwrap();
            (201, fake_bitbucket_pr_json(dir, "101"))
        }
        ("GET", ["repositories", "acme", "backend", "pullrequests", number]) => {
            (200, fake_bitbucket_pr_json(dir, number))
        }
        ("PUT", ["repositories", "acme", "backend", "pullrequests", number]) => {
            fs::write(dir.join("bitbucket-edit.json"), &body).unwrap();
            if let Ok(payload) = serde_json::from_str::<Value>(&body) {
                if let Some(base) = payload
                    .pointer("/destination/branch/name")
                    .and_then(Value::as_str)
                {
                    fs::write(dir.join("bitbucket-backend.base"), base).unwrap();
                }
            }
            (200, fake_bitbucket_pr_json(dir, number))
        }
        ("POST", ["repositories", "acme", "backend", "pullrequests", _, "merge"]) => {
            fs::write(dir.join("bitbucket-merge.json"), &body).unwrap();
            fs::write(dir.join("merged-backend"), "").unwrap();
            (200, fake_bitbucket_pr_json(dir, "101"))
        }
        ("GET", ["repositories", "acme", "backend", "pullrequests", _, "statuses"]) => {
            let state = if dir.join("ci-fail-backend").exists() {
                "FAILED"
            } else {
                "SUCCESSFUL"
            };
            (
                200,
                format!("{{\"values\":[{{\"key\":\"ci\",\"state\":\"{state}\"}}]}}"),
            )
        }
        ("GET", ["repositories", "acme", "backend", "commit", _, "statuses", "build"]) => {
            (200, "{\"values\":[]}".to_string())
        }
        _ => (
            404,
            format!("{{\"error\":{{\"message\":\"unexpected {method} /{path}\"}}}}"),
        ),
    };
    write!(
        stream,
        "HTTP/1.1 {status} Fake\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
        response.len()
    )?;
    stream.flush()
}

fn fake_github_pr_json(dir: &Path, number: &str) -> String {
    let merged = dir.join("merged-backend").exists();
    let (state, merged_flag) = if merged {
        ("closed", "true")
    } else {
        ("open", "false")
    };
    let base =
        fs::read_to_string(dir.join("api-backend.base")).unwrap_or_else(|_| "main".to_string());
    let base = base.trim();
    let head = fs::read_to_string(dir.join("head-backend"))
        .map(|head| head.trim().to_owned())
        .unwrap_or_else(|_| "backend-head".to_owned());
    format!(
        "{{\"number\":{number},\"html_url\":\"https://github.com/acme/backend/pull/{number}\",\"state\":\"{state}\",\"title\":\"backend PR\",\"body\":\"Existing body\",\"draft\":false,\"head\":{{\"ref\":\"knit/artifact-publish\",\"sha\":\"{head}\"}},\"base\":{{\"ref\":\"{base}\"}},\"merged\":{merged_flag},\"mergeable\":true,\"mergeable_state\":\"clean\"}}"
    )
}

fn handle_fake_github_request(stream: &mut std::net::TcpStream, dir: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();

    let mut content_length = 0usize;
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.trim().parse().unwrap_or(0),
                "authorization" => authorization = value.trim().to_string(),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body = String::from_utf8_lossy(&body).to_string();
    if !authorization.is_empty() {
        let _ = fs::write(dir.join("api.authorization"), &authorization);
    }

    let path = target
        .split('?')
        .next()
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string();
    let segments: Vec<&str> = path.split('/').collect();
    let (status, response) = match (method.as_str(), segments.as_slice()) {
        ("GET", ["repos", "acme", "backend", "pulls"]) => (200, "[]".to_string()),
        ("POST", ["repos", "acme", "backend", "pulls"]) => {
            fs::write(dir.join("api-backend-create.json"), &body).unwrap();
            (201, fake_github_pr_json(dir, "101"))
        }
        ("PUT", ["repos", "acme", "backend", "pulls", _, "merge"]) => {
            fs::write(dir.join("api-backend-merge.json"), &body).unwrap();
            fs::write(dir.join("merged-backend"), "").unwrap();
            (
                200,
                "{\"merged\":true,\"message\":\"Pull Request successfully merged\",\"sha\":\"merge-sha\"}".to_string(),
            )
        }
        ("GET", ["repos", "acme", "backend", "pulls", number]) => {
            (200, fake_github_pr_json(dir, number))
        }
        ("PATCH", ["repos", "acme", "backend", "pulls", number]) => {
            fs::write(dir.join("api-backend-edit.json"), &body).unwrap();
            if let Ok(payload) = serde_json::from_str::<serde_json::Value>(&body) {
                if let Some(base) = payload.get("base").and_then(|value| value.as_str()) {
                    fs::write(dir.join("api-backend.base"), base).unwrap();
                }
            }
            (200, fake_github_pr_json(dir, number))
        }
        ("POST", ["repos", "acme", repo, "merges"]) => {
            // Branch merge, the endpoint an intermediate lane landing uses.
            // `conflict-<repo>` opts into 409; a repeated merge of the same
            // head answers 204, the host's way of saying nothing to do.
            fs::write(dir.join(format!("api-{repo}-merges.json")), &body).unwrap();
            let head = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|payload| {
                    payload
                        .get("head")
                        .and_then(|value| value.as_str())
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_default();
            let marker = dir.join(format!("merged-branch-{repo}-{}", head.replace('/', "-")));
            if dir.join(format!("conflict-{repo}")).exists() {
                (409, "{\"message\":\"Merge conflict\"}".to_string())
            } else if marker.exists() {
                (204, String::new())
            } else {
                fs::write(&marker, "").unwrap();
                (
                    201,
                    "{\"sha\":\"branch-merge-sha\",\"merged\":true}".to_string(),
                )
            }
        }
        ("GET", ["repos", "acme", repo, "commits", _, "check-runs"]) => {
            // Marker files opt a repo into non-empty commit CI: `ci-pass-<repo>`
            // serves one passing run, `ci-fail-<repo>` one failing run. Without
            // a marker the response stays empty, which land tests rely on.
            let body = if dir.join(format!("ci-fail-{repo}")).exists() {
                "{\"total_count\":1,\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"failure\"}]}".to_string()
            } else if dir.join(format!("ci-pass-{repo}")).exists() {
                "{\"total_count\":1,\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"success\"}]}".to_string()
            } else {
                "{\"total_count\":0,\"check_runs\":[]}".to_string()
            };
            (200, body)
        }
        ("GET", ["repos", "acme", _, "commits", _, "status"]) => {
            (200, "{\"state\":\"success\",\"statuses\":[]}".to_string())
        }
        // Required checks, read the way `gh pr checks --required` does; the
        // same CI markers as the check-runs route mark one required run.
        ("POST", ["graphql"]) => {
            let request: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let repo = request["variables"]["name"].as_str().unwrap_or_default();
            let conclusion = if dir.join(format!("ci-fail-{repo}")).exists() {
                Some("FAILURE")
            } else if dir.join(format!("ci-pass-{repo}")).exists() {
                Some("SUCCESS")
            } else {
                None
            };
            let nodes: Vec<serde_json::Value> = conclusion
                .map(|conclusion| {
                    serde_json::json!({"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": conclusion, "isRequired": true})
                })
                .into_iter()
                .collect();
            let reply = serde_json::json!({"data": {"repository": {"pullRequest": {"commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {
                "pageInfo": {"hasNextPage": false, "endCursor": null},
                "nodes": nodes,
            }}}}]}}}}});
            (200, reply.to_string())
        }
        _ => (
            404,
            format!("{{\"message\":\"unexpected endpoint {method} /{path}\"}}"),
        ),
    };
    write!(
        stream,
        "HTTP/1.1 {status} Fake\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
        response.len()
    )?;
    stream.flush()
}
/// Reserve a local port and immediately release it, yielding a base URL that
/// refuses connections — an unreachable sync remote for resilience tests.
pub fn unreachable_remote_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    base_url
}

/// Spawn a minimal fake remote API that answers every request with a project
/// export containing a single bundle record. Enough for creation-time slug
/// collision checks against the sync remote.
pub fn spawn_fake_remote_export(bundle_slug: &str, lifecycle_state: &str) -> String {
    spawn_fake_remote_with_body(format!(
        "{{\"data\":{{\"project\":{{\"slug\":\"demo\"}},\"knitProject\":null,\"repositories\":[],\"bundles\":[{{\"id\":\"rb-1\",\"slug\":\"{bundle_slug}\",\"lifecycleState\":\"{lifecycle_state}\",\"currentArtifact\":null}}],\"historyEvents\":[]}}}}"
    ))
}

/// Spawn a fake remote API with a fixed JSON body. Project exports also serve
/// their landing recipes and an empty landing-artifact collection on those routes.
pub fn spawn_fake_remote_with_body(body: String) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let _ = respond_with_json(&mut stream, &body);
            });
        }
    });
    base_url
}

/// Spawn a fake sync remote that serves the project export and per-bundle
/// artifacts from separate files, the way a server with the slim export does:
///
/// - `GET /api/v1/projects/:slug/export` -> `<dir>/export.json`
/// - `GET /api/v1/bundles/:id` -> `<dir>/bundle-<id>.json` (404 when absent)
///
/// Every per-bundle artifact request is appended to `<dir>/artifact-fetches.txt`,
/// one bundle id per line, so tests can assert exactly which payloads the
/// client downloaded — and which it never asked for.
pub fn spawn_fake_remote_bundle_api(dir: &Path) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    fs::create_dir_all(dir).unwrap();
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                let _ = handle_fake_remote_bundle_request(&mut stream, &dir);
            });
        }
    });
    base_url
}

/// The bundle ids whose artifact `spawn_fake_remote_bundle_api` served, in
/// request order. Empty when the client fetched none.
pub fn recorded_artifact_fetches(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("artifact-fetches.txt"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.to_string())
        .collect()
}

fn handle_fake_remote_bundle_request(
    stream: &mut std::net::TcpStream,
    dir: &Path,
) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length > 0 {
        let mut sink = vec![0u8; content_length];
        reader.read_exact(&mut sink)?;
    }

    let path = target
        .split('?')
        .next()
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string();
    let segments: Vec<&str> = path.split('/').collect();
    let (status, response) = match (method.as_str(), segments.as_slice()) {
        ("GET", ["api", "v1", "projects", project_id, "export"]) => {
            let mut record = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("project-export-fetches.txt"))?;
            writeln!(record, "{project_id}")?;
            match fs::read_to_string(dir.join("export.json")) {
                Ok(body) => (200, body),
                Err(_) => (
                    404,
                    "{\"errors\":{\"detail\":\"no export staged\"}}".to_string(),
                ),
            }
        }
        ("GET", ["api", "v1", "bundles", bundle_id]) => {
            append_line_locked(&dir.join("artifact-fetches.txt"), bundle_id).unwrap();
            match fs::read_to_string(dir.join(format!("bundle-{bundle_id}.json"))) {
                Ok(body) => (200, body),
                Err(_) => (
                    404,
                    format!("{{\"errors\":{{\"detail\":\"no bundle {bundle_id} staged\"}}}}"),
                ),
            }
        }
        _ => (
            404,
            format!("{{\"errors\":{{\"detail\":\"unexpected endpoint {method} /{path}\"}}}}"),
        ),
    };
    write!(
        stream,
        "HTTP/1.1 {status} Fake\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
        response.len()
    )?;
    stream.flush()
}

fn fake_recipe_record(landing: serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    let hash = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&landing).unwrap())
    );
    serde_json::json!({"data":{"landing":landing,"hash":hash}}).to_string()
}

fn fake_recipe_request(
    dir: &Path,
    method: &str,
    payload: &serde_json::Value,
) -> std::io::Result<(u16, String)> {
    let file = dir.join("landing-recipes.json");
    let mut landing = match fs::read(&file) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(error),
    };
    if method == "PUT" {
        let record: serde_json::Value = serde_json::from_str(&fake_recipe_record(landing.clone()))?;
        if payload["expectedHash"] != record["data"]["hash"] {
            return Ok((
                409,
                serde_json::json!({"error":{"message":"recipe conflict"}}).to_string(),
            ));
        }
        landing = payload
            .get("landing")
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "missing landing recipe")
            })?
            .clone();
        fs::write(file, landing.to_string())?;
    }
    Ok((200, fake_recipe_record(landing)))
}

fn respond_with_json(stream: &mut std::net::TcpStream, body: &str) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length > 0 {
        let mut sink = vec![0u8; content_length];
        reader.read_exact(&mut sink)?;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    let export: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let response = if method == "GET" && export["data"]["project"].is_object() {
        if path.starts_with("/api/v1/projects/") && path.ends_with("/landing-recipes") {
            let landing = export["data"]["knitProject"]["landing"]
                .as_object()
                .map(|value| serde_json::Value::Object(value.clone()))
                .unwrap_or_else(|| serde_json::json!({}));
            fake_recipe_record(landing)
        } else if path.starts_with("/api/v1/projects/") && path.ends_with("/landing-artifacts") {
            serde_json::json!({"data":{"plans":[],"runs":[]}}).to_string()
        } else {
            body.to_owned()
        }
    } else {
        body.to_owned()
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        response.len(),
        response
    )?;
    stream.flush()
}

/// Spawn a fake remote push API: enough routes for `knit sync push --bundles`
/// and the archive/restore lifecycle sync. Every pushed bundle artifact's
/// payload state is appended to `<dir>/artifact-<slug>.states`, one state per
/// line, so tests can assert which lifecycle states reached the remote. The
/// full POSTed body of each artifact push is appended as one JSON line to
/// `<dir>/artifact-<slug>.bodies`, so tests can assert the force/lease fields.
///
/// Behavior markers in `dir`:
/// - `current-artifact-hash`: `GET /bundles/:id/artifacts` reports one artifact
///   with this hash (absent: empty list, i.e. no current artifact)
/// - `post-current-artifact-hash`: the hash the POST compare-and-swap checks a
///   supplied `expectedArtifactHash` against (defaults to `current-artifact-hash`;
///   set both differently to simulate a concurrent push between GET and POST)
/// - `enforce-fast-forward`: POSTs without `force: true` are refused with a
///   plain 409, like a remote whose ledger is ahead
/// - `reject-node-type`: artifact POSTs containing this node type fail with 503
/// - `fail-artifact-<slug>`: that bundle's artifact POSTs answer with the HTTP
///   status the file holds
/// - `hold-artifact-<slug>`: that bundle's artifact POST writes
///   `held-artifact-<slug>` and answers only once `release-artifact-<slug>`
///   exists
/// - `ledger-artifacts`: the remote keeps each bundle's ledger in
///   `<dir>/ledger-<slug>.json`, refuses (plain 409) a non-forced artifact that
///   lacks any of its entries, and serves it from `GET /bundles/:id`
/// - `host-entries-<slug>.json` (with `ledger-artifacts`):
///   `{"after": "<node type>", "entries": [node, ...]}`; each artifact POST
///   whose payload has a node of that type first moves one entry into the
///   stored ledger, as a host recording its own entry at that moment. An entry
///   without `createdAt` gets the current time.
/// - `landing-authority`: landing plans and runs upload, and landing ownership
///   is granted and released, so `knit land apply` runs against this remote
///
/// Every request is appended to `<dir>/requests.log` as `METHOD /path`; read
/// them with [`recorded_requests`].
pub fn spawn_fake_remote_push_api(dir: &Path) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    fs::create_dir_all(dir).unwrap();
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                let _ = handle_fake_remote_push_request(&mut stream, &dir);
            });
        }
    });
    base_url
}

fn handle_fake_remote_push_request(
    stream: &mut std::net::TcpStream,
    dir: &Path,
) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);

    let path = target
        .split('?')
        .next()
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string();
    let segments: Vec<&str> = path.split('/').collect();
    record_request(dir, &method, &path)?;
    if method == "PATCH" && matches!(segments.as_slice(), ["api", "v1", "projects", _]) {
        let record = dir.join("project-shape-writes.jsonl");
        let mut existing = fs::read_to_string(&record).unwrap_or_default();
        existing.push_str(&body.to_string());
        existing.push('\n');
        fs::write(record, existing)?;
    }
    let (status, response) = match (method.as_str(), segments.as_slice()) {
        ("GET" | "PUT", ["api", "v1", "projects", _, "landing-recipes"]) => {
            fake_recipe_request(dir, &method, &body)?
        }
        ("GET", ["api", "v1", "projects", _, "landing-artifacts"])
            if dir.join("landing-plans.json").exists() =>
        {
            (200, fs::read_to_string(dir.join("landing-plans.json"))?)
        }
        ("GET" | "POST", ["api", "v1", "projects", _, "landing-artifacts"])
            if dir.join("landing-authority").exists() =>
        {
            (200, r#"{"data":{"plans":[],"runs":[]}}"#.to_string())
        }
        ("POST", ["api", "v1", "projects", _, "landing-ownership"])
            if dir.join("landing-authority").exists() =>
        {
            (
                200,
                r#"{"data":{"id":"lease-1","token":"lease-token"}}"#.to_string(),
            )
        }
        ("DELETE", ["api", "v1", "projects", _, "landing-ownership", _])
            if dir.join("landing-authority").exists() =>
        {
            (200, r#"{"data":{}}"#.to_string())
        }
        ("GET", ["api", "v1", "me", "access-token"]) => (
            200,
            r#"{"data":{"scopes":["bundle:push","bundle:read"]}}"#.to_string(),
        ),
        ("GET", ["api", "v1", "me", "forge-credentials"]) => (200, r#"{"data":[]}"#.to_string()),
        // Project export: served from `<dir>/export.json` when a test staged
        // one, so prune's remote-orphan scan sees a configurable bundle list.
        ("GET", ["api", "v1", "projects", _, "export"]) => {
            match fs::read_to_string(dir.join("export.json")) {
                Ok(body) => (200, body),
                Err(_) => (
                    404,
                    "{\"errors\":{\"detail\":\"no export staged\"}}".to_string(),
                ),
            }
        }
        // One bundle with its artifact payload, the incremental door the
        // client uses when the export is slim: served from
        // `<dir>/bundle-<id>.json` when a test staged one.
        ("GET", ["api", "v1", "bundles", bundle_id]) => {
            match fs::read_to_string(dir.join(format!("bundle-{bundle_id}.json")))
                .or_else(|_| stored_ledger_detail(dir, bundle_id))
            {
                Ok(body) => (200, body),
                Err(_) => (
                    404,
                    format!("{{\"errors\":{{\"detail\":\"no bundle {bundle_id} staged\"}}}}"),
                ),
            }
        }
        ("PATCH", ["api", "v1", "bundles", bundle_id, "archive"]) => {
            fs::write(dir.join(format!("archived-{bundle_id}")), "").unwrap();
            let slug = bundle_id.trim_start_matches("rb-");
            (
                200,
                format!("{{\"data\":{{\"id\":\"{bundle_id}\",\"slug\":\"{slug}\"}}}}"),
            )
        }
        ("DELETE", ["api", "v1", "bundles", bundle_id]) => {
            fs::write(dir.join(format!("deleted-{bundle_id}")), "").unwrap();
            let slug = bundle_id.trim_start_matches("rb-");
            (
                200,
                format!("{{\"data\":{{\"id\":\"{bundle_id}\",\"slug\":\"{slug}\"}}}}"),
            )
        }
        // Stage `project-shape-missing` to play a project that genuinely does
        // not exist yet: PATCH answers 404, so the client's upsert falls
        // through to POST-creating it — the genuine-new-project path.
        ("PATCH", ["api", "v1", "projects", _]) if dir.join("project-shape-missing").exists() => {
            (404, "{\"errors\":{\"detail\":\"Not Found\"}}".to_string())
        }
        // Stage `project-shape-forbidden` to play a project the caller can
        // read and push bundles into but not reshape (a collaborator, not
        // the owner) — PATCH refuses, GET still resolves the record.
        ("PATCH", ["api", "v1", "projects", _]) if dir.join("project-shape-forbidden").exists() => {
            (403, "{\"errors\":{\"detail\":\"Forbidden\"}}".to_string())
        }
        (_, ["api", "v1", "projects", slug]) => (
            200,
            format!("{{\"data\":{{\"id\":\"proj-1\",\"slug\":\"{slug}\"}}}}"),
        ),
        ("POST", ["api", "v1", "projects"]) => {
            fs::write(dir.join("project-created.txt"), "").unwrap();
            (
                201,
                "{\"data\":{\"id\":\"proj-1\",\"slug\":\"demo\"}}".to_string(),
            )
        }
        ("POST", ["api", "v1", "projects", _, "repositories"]) => {
            let record = dir.join("repositories-pushed.txt");
            let mut existing = fs::read_to_string(&record).unwrap_or_default();
            existing.push_str(&serde_json::to_string(&body).unwrap_or_default());
            existing.push('\n');
            fs::write(&record, existing).unwrap();
            (201, "{\"data\":{}}".to_string())
        }
        // Repository listing for `project push --prune`: served from a staged
        // `repositories.json` (the `data` array) so a test can present remote
        // orphans; empty when none staged.
        ("GET", ["api", "v1", "projects", _, "repositories"]) => {
            match fs::read_to_string(dir.join("repositories.json")) {
                Ok(body) => (200, body),
                Err(_) => (200, "{\"data\":[]}".to_string()),
            }
        }
        // Repository delete: record each pruned repository id, one per line.
        ("DELETE", ["api", "v1", "projects", _, "repositories", repo_id]) => {
            let record = dir.join("deleted-repositories.txt");
            let mut existing = fs::read_to_string(&record).unwrap_or_default();
            existing.push_str(repo_id);
            existing.push('\n');
            fs::write(&record, existing).unwrap();
            (200, format!("{{\"data\":{{\"id\":\"{repo_id}\"}}}}"))
        }
        ("PUT", ["api", "v1", "projects", _, "view"]) => (200, json!({"data": body}).to_string()),
        ("POST", ["api", "v1", "projects", _, "history-events"]) => {
            // Serialize append operations: the client sends four batches in
            // parallel, so read/modify/write can silently lose recordings.
            static HISTORY_RECORD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            {
                let _guard = HISTORY_RECORD_LOCK.lock().unwrap();
                let mut record = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("history-pushes.jsonl"))?;
                writeln!(record, "{body}")?;
            }
            let count = body["events"].as_array().map(Vec::len).unwrap_or(0);
            // Key knobs by first event, never nondeterministic arrival order.
            // {"e0500":{"failure":"rejected"|"http", "delayMs":10}}
            let knobs: Value = fs::read_to_string(dir.join("history-batches.json"))
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default();
            let first = body["events"][0]["eventId"].as_str().unwrap_or_default();
            let knob = &knobs[first];
            if let Some(delay) = knob["delayMs"].as_u64() {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            match knob["failure"].as_str() {
                Some("http") => (500, r#"{"errors":{"detail":"synthetic batch failure"}}"#.to_string()),
                Some("rejected") => (201, json!({"data": {
                    "insertedCount": count.saturating_sub(1), "skippedCount": 0, "failedCount": 1
                }}).to_string()),
                _ => (201, json!({"data": {"insertedCount": count, "skippedCount": 0}}).to_string()),
            }
        }
        ("POST", ["api", "v1", "projects", _, "bundles"]) => {
            let slug = body["slug"].as_str().unwrap_or("unknown").to_string();
            // The staged order log records when the bundle upsert landed, so
            // a test sharing this directory with the fake forge can prove the
            // hosted sync ran before (or after) a review-object create.
            let order = dir.join("order-log.txt");
            let mut existing = fs::read_to_string(&order).unwrap_or_default();
            existing.push_str("bundle-upsert\n");
            fs::write(&order, existing).unwrap();
            // Stage `bundle-web-url` to answer with the canonical browser URL
            // the hosted server derives; without it the response carries none,
            // the shape an older server still sends.
            let web_url = match fs::read_to_string(dir.join("bundle-web-url")) {
                Ok(url) => format!(",\"webUrl\":\"{}\"", url.trim()),
                Err(_) => String::new(),
            };
            (
                201,
                format!("{{\"data\":{{\"id\":\"rb-{slug}\",\"slug\":\"{slug}\"{web_url}}}}}"),
            )
        }
        ("GET", ["api", "v1", "bundles", bundle_id, "artifacts"])
            if dir.join("stateful-artifacts").exists() =>
        {
            let history = fs::read_to_string(dir.join(format!("{bundle_id}.artifact-history")))
                .unwrap_or_default();
            // Deliberately oldest-first: an artifact index is not a lease receipt.
            let artifacts: Vec<Value> = history
                .lines()
                .map(|hash| {
                    json!({
                        "id": hash, "artifactHash": hash
                    })
                })
                .collect();
            (200, json!({"data": artifacts}).to_string())
        }
        ("GET", ["api", "v1", "bundles", _, "artifacts"]) => {
            match fs::read_to_string(dir.join("current-artifact-hash")) {
                Ok(hash) => (
                    200,
                    format!(
                        "{{\"data\":[{{\"id\":\"art-0\",\"artifactHash\":\"{}\"}}]}}",
                        hash.trim()
                    ),
                ),
                Err(_) => (200, "{\"data\":[]}".to_string()),
            }
        }
        ("POST", ["api", "v1", "bundles", bundle_id, "artifacts"]) => {
            let slug = bundle_id.trim_start_matches("rb-");
            if dir.join(format!("hold-artifact-{slug}")).exists() {
                fs::write(dir.join(format!("held-artifact-{slug}")), "")?;
                wait_for_path(&dir.join(format!("release-artifact-{slug}")));
            }
            let state = body["payload"]["state"].as_str().unwrap_or("unset");
            let record = dir.join(format!("artifact-{slug}.states"));
            let mut existing = fs::read_to_string(&record).unwrap_or_default();
            existing.push_str(state);
            existing.push('\n');
            fs::write(&record, existing).unwrap();
            let bodies = dir.join(format!("artifact-{slug}.bodies"));
            let mut recorded = fs::read_to_string(&bodies).unwrap_or_default();
            recorded.push_str(&serde_json::to_string(&body).unwrap());
            recorded.push('\n');
            fs::write(&bodies, recorded).unwrap();

            let force = body["force"].as_bool().unwrap_or(false);
            let expected = body["expectedArtifactHash"].as_str();
            let stateful = dir.join("stateful-artifacts").exists();
            let state_path = dir.join(format!("{bundle_id}.artifact-current"));
            let server_hash = if stateful {
                fs::read_to_string(&state_path).ok()
            } else {
                fs::read_to_string(dir.join("post-current-artifact-hash"))
                    .or_else(|_| fs::read_to_string(dir.join("current-artifact-hash")))
                    .ok()
                    .map(|hash| hash.trim().to_string())
            };
            let next_hash = if stateful {
                use sha2::{Digest, Sha256};
                format!(
                    "{:x}",
                    Sha256::digest(serde_json::to_vec(&body["payload"]).unwrap())
                )
            } else {
                "fakehash".to_string()
            };
            let accepted = json!({"data": {"id": "art-1", "artifactHash": next_hash}}).to_string();
            let rejected_node = fs::read_to_string(dir.join("reject-node-type")).ok();
            let reject = rejected_node.as_deref().is_some_and(|kind| {
                body["payload"]["nodes"].as_array().is_some_and(|nodes| {
                    nodes
                        .iter()
                        .any(|node| node["type"].as_str() == Some(kind.trim()))
                })
            });
            let injected = fs::read_to_string(dir.join(format!("fail-artifact-{slug}")))
                .ok()
                .and_then(|status| status.trim().parse::<u16>().ok());
            let ledger = (dir.join("ledger-artifacts").exists() && injected.is_none())
                .then(|| ledger_artifact_post(dir, slug, &body, force))
                .transpose()?;
            let result = if let Some(result) = ledger {
                result
            } else if let Some(status) = injected {
                (
                    status,
                    format!(r#"{{"error":{{"message":"stub refused /{path}"}}}}"#),
                )
            } else if reject {
                (503, r#"{"error":{"kind":"unavailable","message":"injected artifact publication failure"}}"#.to_string())
            } else if let Some(expected) = expected {
                // Compare-and-swap: accept only when the lease matches the
                // hash this server currently holds.
                if force && server_hash.as_deref() == Some(expected) {
                    (201, accepted)
                } else {
                    let current = server_hash
                        .map(|hash| format!("\"{hash}\""))
                        .unwrap_or_else(|| "null".to_string());
                    (
                        409,
                        format!(
                            "{{\"error\":{{\"kind\":\"leaseMismatch\",\"message\":\"the bundle's current artifact is not the leased one\",\"currentArtifactHash\":{current}}}}}"
                        ),
                    )
                }
            } else if !force && dir.join("enforce-fast-forward").exists() {
                (
                    409,
                    "{\"error\":{\"kind\":\"conflict\",\"message\":\"artifact is not a fast-forward of the current ledger\"}}"
                        .to_string(),
                )
            } else {
                (201, accepted)
            };
            if stateful && result.0 == 201 {
                fs::write(&state_path, &next_hash)?;
                let history_path = dir.join(format!("{bundle_id}.artifact-history"));
                let mut history = fs::read_to_string(&history_path).unwrap_or_default();
                history.push_str(&next_hash);
                history.push('\n');
                fs::write(history_path, history)?;
                fs::write(
                    dir.join(format!("{bundle_id}.artifact-payload")),
                    serde_json::to_vec(&body["payload"]).unwrap(),
                )?;
            }
            result
        }
        _ => (
            404,
            format!("{{\"errors\":{{\"detail\":\"unexpected endpoint {method} /{path}\"}}}}"),
        ),
    };
    write!(
        stream,
        "HTTP/1.1 {status} Fake\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
        response.len()
    )?;
    stream.flush()
}

static LEDGER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `ledger-artifacts` mode of [`spawn_fake_remote_push_api`] for one artifact POST.
fn ledger_artifact_post(
    dir: &Path,
    slug: &str,
    body: &Value,
    force: bool,
) -> std::io::Result<(u16, String)> {
    use sha2::{Digest, Sha256};
    let _guard = LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let stored_path = dir.join(format!("ledger-{slug}.json"));
    let mut stored: Option<Value> = fs::read(&stored_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let payload = &body["payload"];
    let has_type = |kind: &str| {
        payload["nodes"]
            .as_array()
            .is_some_and(|nodes| nodes.iter().any(|node| node["type"] == kind))
    };
    let hook_path = dir.join(format!("host-entries-{slug}.json"));
    if let (Some(ledger), Ok(text)) = (stored.as_mut(), fs::read_to_string(&hook_path)) {
        let mut hook: Value = serde_json::from_str(&text).unwrap();
        let after = hook["after"].as_str().unwrap().to_string();
        let queued = hook["entries"].as_array_mut().unwrap();
        if has_type(&after) && !queued.is_empty() {
            let mut entry = queued.remove(0);
            if entry.get("createdAt").is_none() {
                entry["createdAt"] =
                    json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            }
            ledger["nodes"].as_array_mut().unwrap().push(entry);
            if hook["entries"].as_array().unwrap().is_empty() {
                fs::remove_file(&hook_path)?;
            } else {
                fs::write(&hook_path, hook.to_string())?;
            }
            fs::write(&stored_path, ledger.to_string())?;
        }
    }
    let offered: Vec<&Value> = payload["nodes"]
        .as_array()
        .map(|nodes| nodes.iter().map(|node| &node["id"]).collect())
        .unwrap_or_default();
    let lacks_stored = stored.as_ref().is_some_and(|ledger| {
        ledger["nodes"]
            .as_array()
            .is_some_and(|nodes| nodes.iter().any(|node| !offered.contains(&&node["id"])))
    });
    if lacks_stored && !force {
        return Ok((
            409,
            r#"{"error":{"kind":"conflict","message":"artifact is not a fast-forward of the current ledger"}}"#
                .to_string(),
        ));
    }
    fs::write(&stored_path, payload.to_string())?;
    let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(payload).unwrap()));
    Ok((
        201,
        json!({"data": {"id": "art-1", "artifactHash": hash}}).to_string(),
    ))
}

/// `GET /bundles/:id` from the ledger `ledger-artifacts` mode stored.
fn stored_ledger_detail(dir: &Path, bundle_id: &str) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let slug = bundle_id.trim_start_matches("rb-");
    let _guard = LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let bytes = fs::read(dir.join(format!("ledger-{slug}.json")))?;
    let payload: Value = serde_json::from_slice(&bytes)?;
    let hash = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&payload).unwrap())
    );
    Ok(json!({"data": {"id": bundle_id, "slug": slug,
        "currentArtifact": {"artifactHash": hash, "payload": payload}}})
    .to_string())
}

/// The ledger a `ledger-artifacts` fake remote holds for `slug`.
pub fn stored_ledger(dir: &Path, slug: &str) -> Value {
    serde_json::from_slice(&fs::read(dir.join(format!("ledger-{slug}.json"))).unwrap()).unwrap()
}

fn record_request(dir: &Path, method: &str, path: &str) -> std::io::Result<()> {
    append_line_locked(&dir.join("requests.log"), &format!("{method} /{path}"))
}

/// Append one line to a log several stub request threads write at once.
fn append_line_locked(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(log, "{line}")
}

/// The requests a fake sync remote received, as `METHOD /path` lines.
pub fn recorded_requests(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("requests.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Block until `path` exists. Panics after two minutes so a broken handshake
/// fails the test instead of hanging the suite.
pub fn wait_for_path(path: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Run knit capturing stdout and stderr separately: `--json` commands put the
/// machine-readable document alone on stdout with human lines on stderr, which
/// the combined-output helpers cannot assert. Ambient remote credentials and
/// git config are scrubbed so a developer's real setup never leaks in;
/// test-provided env is applied last and wins.
pub fn knit_split_output(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> (String, String, bool) {
    let mut command = knit_command(cwd, args, &[]);
    command
        .env_remove("KNIT_REMOTE_URL")
        .env_remove("KNIT_REMOTE_TOKEN")
        .env_remove("KNIT_REMOTE_HOSTED_TOKEN");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.success(),
    )
}

/// Basic-auth header accepted by the legacy dumb-HTTP fixture.
pub const FAKE_REMOTE_GIT_AUTH: &str = "Basic eC1hY2Nlc3MtdG9rZW46dmVuZGVkLXBhc3M=";

/// Spawn a fake sync-remote API covering project export/views, the generic
/// forge credential endpoint, and legacy dumb-HTTP fixture files.
pub fn spawn_fake_remote_api(dir: &Path, export_body: String) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("export.json"), export_body).unwrap();
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                let _ = handle_fake_remote_request(&mut stream, &dir);
            });
        }
    });
    base_url
}

fn handle_fake_remote_request(stream: &mut std::net::TcpStream, dir: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();

    let mut content_length = 0usize;
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.trim().parse().unwrap_or(0),
                "authorization" => authorization = value.trim().to_string(),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body = String::from_utf8_lossy(&body).to_string();

    let path = target.split('?').next().unwrap_or_default().to_string();

    // Dumb-HTTP git fixture. Secure forge helpers deliberately never service
    // this transport.
    if path.starts_with("/git/") {
        if authorization != FAKE_REMOTE_GIT_AUTH {
            let body = b"auth required";
            write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Basic realm=\"fake-remote\"\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            )?;
            stream.write_all(body)?;
            return stream.flush();
        }
        let file_path = dir.join(path.trim_start_matches('/'));
        return match fs::read(&file_path) {
            Ok(bytes) => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    bytes.len()
                )?;
                stream.write_all(&bytes)?;
                stream.flush()
            }
            Err(_) => {
                write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )?;
                stream.flush()
            }
        };
    }

    let (status, response) = match (method.as_str(), path.as_str()) {
        ("GET" | "PATCH", path) if dir.join("initial-project.json").exists()
            && !dir.join("landing-recipes.json").exists()
            && (path.ends_with("/landing-recipes") || path == "/api/v1/projects/demo") => {
            (404, "{\"error\":{\"message\":\"project not found\"}}".into())
        }

        ("GET" | "PUT", path) if path.ends_with("/landing-recipes") && dir.join("landing-artifacts.json").exists() => {
            let payload = if body.is_empty() { serde_json::Value::Null } else { serde_json::from_str(&body)? };
            fake_recipe_request(dir, &method, &payload)?
        }

        ("GET", path) if path == "/api/v1/projects/demo" && dir.join("hosted-project.json").exists() => {
            (200, fs::read_to_string(dir.join("hosted-project.json"))?)
        }
        ("GET", path) if path == "/api/v1/projects/demo" && dir.join("landing-artifacts.json").exists() => {
            (200, "{\"data\":{\"id\":\"p-1\",\"slug\":\"demo\"}}".to_string())
        }

        ("GET", path) if path.ends_with("/landing-artifacts") && dir.join("landing-artifacts.json").exists() => {
            writeln!(fs::OpenOptions::new().create(true).append(true).open(dir.join("landing-gets.txt"))?, "{target}")?;
            (200, fs::read_to_string(dir.join("landing-artifacts.json"))?)
        }
        ("POST", path) if path.ends_with("/landing-artifacts") && dir.join("landing-artifacts.json").exists() => {
            writeln!(fs::OpenOptions::new().create(true).append(true).open(dir.join("landing-posts.jsonl"))?, "{body}")?;
            (200, "{\"data\":{}}".to_string())
        }
        ("POST", path) if path.starts_with("/api/v1/bundles/") && path.ends_with("/artifacts") && dir.join("landing-artifacts.json").exists() => {
            (200, "{\"data\":{\"id\":\"artifact-synthetic\",\"artifactHash\":\"synthetic-hash\"}}".to_string())
        }

        ("GET", "/api/v1/me/forge-credentials") => (
            200,
            "{\"data\":[{\"forge\":\"test-forge\",\"hosts\":[\"code.example.test\"],\"connected\":true},{\"forge\":\"other\",\"hosts\":[\"off.example.test\"],\"connected\":false}]}"
                .to_string(),
        ),
        ("POST", "/api/v1/me/forge-credentials/git") => {
            let mut log = fs::read_to_string(dir.join("vend-requests.txt")).unwrap_or_default();
            log.push_str(&format!("{body}\n"));
            fs::write(dir.join("vend-requests.txt"), log).unwrap();
            if body.contains("\"protocol\":\"https\"")
                && body.contains("\"host\":\"code.example.test\"")
            {
                (
                    200,
                    "{\"data\":{\"username\":\"forge-user\",\"password\":\"forge-secret\",\"forge\":\"test-forge\",\"actsAs\":\"alice\"}}"
                        .to_string(),
                )
            } else {
                (
                    404,
                    "{\"error\":{\"kind\":\"unsupportedForgeHost\",\"message\":\"unsupported host\"}}"
                        .to_string(),
                )
            }
        }
        ("GET", path) if path.starts_with("/api/v1/projects/") && path.ends_with("/export") => {
            let export = fs::read_to_string(dir.join("export.json")).unwrap_or_default();
            (200, export)
        }
        ("GET", path) if path.starts_with("/api/v1/projects/") && path.ends_with("/view") => {
            // Record which project id the views document was requested for,
            // so tests can assert owner-qualified resolution.
            let mut log = fs::read_to_string(dir.join("view-gets.txt")).unwrap_or_default();
            log.push_str(path);
            log.push('\n');
            fs::write(dir.join("view-gets.txt"), log).unwrap();
            // Tests stage `<dir>/views.json` to serve a user's saved views.
            let views = fs::read_to_string(dir.join("views.json"))
                .unwrap_or_else(|_| "{\"data\":{\"views\":{}}}".to_string());
            (200, views)
        }
        ("PUT", path) if path.starts_with("/api/v1/projects/") && path.ends_with("/view") => {
            // Record every views upload so tests can assert what was pushed.
            let mut log = fs::read_to_string(dir.join("views-puts.jsonl")).unwrap_or_default();
            log.push_str(&body);
            log.push('\n');
            fs::write(dir.join("views-puts.jsonl"), log).unwrap();
            (200, "{\"data\":{}}".to_string())
        }
        ("POST", path) if path.starts_with("/api/v1/projects/") && path.ends_with("/bundles") => {
            let payload: serde_json::Value = serde_json::from_str(&body)?;
            let slug = payload["slug"].as_str().unwrap_or("unknown");
            (201, serde_json::json!({"data":{"id":format!("rb-{slug}"),"slug":slug}}).to_string())
        }
        ("PATCH", path) | ("POST", path)
            if matches!(path.trim_start_matches('/').split('/').collect::<Vec<_>>().as_slice(),
                ["api", "v1", "projects"] | ["api", "v1", "projects", _]) =>
        {
            if dir.join("initial-project.json").exists() {
                let payload: serde_json::Value = serde_json::from_str(&body)?;
                if let Some(landing) = payload["metadata"]["knitProject"].get("landing") {
                    fs::write(dir.join("landing-recipes.json"), landing.to_string())?;
                }
            }
            // Project upserts: record the payload (its `metadata.knitProject`
            // is the shared membership every collaborator reconciles against).
            let mut log =
                fs::read_to_string(dir.join("project-upserts.jsonl")).unwrap_or_default();
            log.push_str(&body);
            log.push('\n');
            fs::write(dir.join("project-upserts.jsonl"), log).unwrap();
            (
                200,
                "{\"data\":{\"id\":\"p-1\",\"slug\":\"demo\",\"name\":\"demo\"}}".to_string(),
            )
        }
        ("POST", path) if path.starts_with("/api/v1/projects/") && path.ends_with("/repositories") => {
            writeln!(fs::OpenOptions::new().create(true).append(true).open(dir.join("repository-posts.jsonl"))?, "{body}")?;
            (200, "{\"data\":{\"id\":\"r-1\"}}".to_string())
        }
        _ => (
            404,
            format!("{{\"error\":{{\"kind\":\"notFound\",\"message\":\"unexpected {method} {path}\"}}}}"),
        ),
    };
    write!(
        stream,
        "HTTP/1.1 {status} Fake\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
        response.len()
    )?;
    stream.flush()
}

/// The project upserts `spawn_fake_remote_api` received, one payload per line.
pub fn recorded_project_upserts(dir: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(dir.join("project-upserts.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The views uploads `spawn_fake_remote_api` received, one payload per line.
pub fn recorded_views_puts(dir: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(dir.join("views-puts.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The `/view` GET paths `spawn_fake_remote_api` served, one per line, so
/// tests can assert which project id the views document was requested for.
pub fn recorded_view_gets(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("view-gets.txt"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.to_string())
        .collect()
}

/// The history pushes the fake push remote received: one entry per request,
/// each the list of event ids that request carried.
pub fn recorded_history_pushes(dir: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(dir.join("history-pushes.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let body: serde_json::Value = serde_json::from_str(line).unwrap();
            body["events"]
                .as_array()
                .map(|events| {
                    events
                        .iter()
                        .filter_map(|event| event["eventId"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect()
}

pub mod project_auth;

/// Put a wrapper in front of the fake `gh` that scripts `pr revert` per repo.
/// `revert-fail-<repo>` in the fake dir fails the next call before anything
/// is created; `revert-lost-<repo>` lets the next call open the revert and
/// then fails it, as when the reply is lost; `merge-fail-<repo>` fails the
/// next merge. A lookup of GitHub's revert
/// branch (`revert-<number>-<head>`) answers with the revert the fake opened.
pub fn wrap_fake_gh_reverts(fake_bin: &Path) {
    let script = fake_bin.join("gh");
    fs::rename(&script, fake_bin.join("gh-inner")).unwrap();
    fs::write(
        &script,
        r#"#!/bin/sh
set -eu
inner="$(dirname "$0")/gh-inner"
revert_json() {
  number="$(cat "$GH_FAKE_DIR/revert-$1.number")"
  printf '['
  if [ "$2" = api ]; then
    sh "$inner" api "repos/acme/$1/pulls/$number" | tr -d '\n'
  else
    sh "$inner" pr view "https://github.com/acme/$1/pull/$number" | tr -d '\n'
  fi
  printf ']\n'
}
if [ "${1:-}" = "pr" ] && [ "${2:-}" = "revert" ]; then
  tail="${3#https://github.com/acme/}"
  pr_repo="${tail%%/*}"
  if [ -f "$GH_FAKE_DIR/revert-fail-$pr_repo" ]; then
    rm "$GH_FAKE_DIR/revert-fail-$pr_repo"
    echo "HTTP 422: revert of $pr_repo failed" >&2
    exit 1
  fi
  if [ -f "$GH_FAKE_DIR/revert-lost-$pr_repo" ]; then
    rm "$GH_FAKE_DIR/revert-lost-$pr_repo"
    sh "$inner" "$@" > /dev/null
    echo "HTTP 422: the reply for $pr_repo was lost" >&2
    exit 1
  fi
fi
if [ "${1:-}" = "pr" ] && [ "${2:-}" = "merge" ]; then
  tail="${3#https://github.com/acme/}"
  pr_repo="${tail%%/*}"
  if [ -f "$GH_FAKE_DIR/merge-fail-$pr_repo" ]; then
    rm "$GH_FAKE_DIR/merge-fail-$pr_repo"
    echo "HTTP 405: merge of $pr_repo failed" >&2
    exit 1
  fi
fi
if [ "${1:-}" = "pr" ] && [ "${2:-}" = "list" ]; then
  pr_repo="$(basename "$PWD")"
  head=""
  previous=""
  for arg in "$@"; do
    case "$previous" in
      --repo) pr_repo="${arg#acme/}" ;;
      --head) head="$arg" ;;
    esac
    previous="$arg"
  done
  case "$head" in
    revert-*)
      if [ -f "$GH_FAKE_DIR/revert-$pr_repo.number" ]; then
        revert_json "$pr_repo" cli
      else
        printf '[]\n'
      fi
      exit 0
      ;;
  esac
fi
if [ "${1:-}" = "api" ]; then
  for arg in "$@"; do
    case "$arg" in
      repos/acme/*/pulls\?*head=acme%3Arevert-*)
        pr_repo="${arg#repos/acme/}"
        pr_repo="${pr_repo%%/*}"
        if [ -f "$GH_FAKE_DIR/revert-$pr_repo.number" ]; then
          revert_json "$pr_repo" api
        else
          printf '[]\n'
        fi
        exit 0
        ;;
    esac
  done
fi
exec sh "$inner" "$@"
"#,
    )
    .unwrap();
    make_executable(&script);
    write_windows_shim(&script);
}

/// How many times the fake `gh` opened a revert review for `repo`.
pub fn fake_gh_revert_calls(fake_gh_dir: &Path, repo: &str) -> usize {
    fs::read_to_string(fake_gh_dir.join("revert-order.txt"))
        .map(|log| log.lines().filter(|line| *line == repo).count())
        .unwrap_or(0)
}

/// Hold `.knit/locks/<name>.lock` the way a running Knit command does, until the guard is dropped.
pub fn hold_knit_lock(path: &Path) -> HeldKnitLock {
    use std::io::Write;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    file.lock().unwrap();
    file.set_len(0).unwrap();
    write!(file, "{}", std::process::id()).unwrap();
    HeldKnitLock {
        _file: file,
        path: path.to_path_buf(),
    }
}

pub struct HeldKnitLock {
    _file: fs::File,
    path: PathBuf,
}

impl Drop for HeldKnitLock {
    fn drop(&mut self) {
        // Knit removes its lock file on release; Windows cannot remove an open file.
        if cfg!(unix) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
