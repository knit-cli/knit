fn python_executable() -> &'static str {
    static PYTHON: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PYTHON.get_or_init(|| {
        for name in ["python3", "python", "py"] {
            if let Ok(output) = std::process::Command::new(name)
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
        panic!("landing execution tests require a working Python 3 interpreter");
    })
}

mod common;
use common::*;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
fn write(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}
fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
struct Fixture {
    root: PathBuf,
    service: PathBuf,
    project: PathBuf,
    bundle: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = unique_temp_dir();
        let project_id = root.file_name().unwrap().to_str().unwrap().to_owned();
        Self::with_project(root, &project_id)
    }
    fn with_project(root: PathBuf, project_id: &str) -> Self {
        let service = root.join("service");
        init_repo(&service, "service");
        fs::write(service.join("release.py"),r#"import os,json,pathlib,sys
state=pathlib.Path(os.environ['STATE'])
if sys.argv[1]=='capture': print(json.dumps({'version':state.read_text()}))
elif sys.argv[1]=='deploy':
 state.write_text('partial')
 sys.exit(9)
elif sys.argv[1]=='restore': state.write_text(json.loads(os.environ['KNIT_LAND_CAPTURE'])['version'])
elif sys.argv[1]=='verify': assert state.read_text()==json.loads(os.environ['KNIT_LAND_CAPTURE'])['version']
"#).unwrap();
        git(&service, ["add", "release.py"]);
        git(
            &service,
            ["commit", "-m", "Add synthetic deployment adapter"],
        );
        let head = git(&service, ["rev-parse", "HEAD"]).trim().to_string();
        fs::write(root.join("state"), "previous").unwrap();
        let project_id = project_id.to_owned();
        let config = json!({"schemaVersion":"0.1","kind":"KnitConfig","activeBundle":"demo","activeProject":project_id});
        write(&root.join(".knit/config.json"), &config);
        let mut b = serde_json::to_value(knit::model::ChangeGroup::new(
            "demo".into(),
            "Synthetic deployment".into(),
            "2026-01-01T00:00:00Z".into(),
        ))
        .unwrap();
        b["projectId"] = json!(project_id);
        b["repos"] = json!([{"id":"service","path":service,"worktreePath":service,"baseBranch":"main","baseSha":head,"headSha":head}]);
        let bundle = root.join(".knit/bundles/demo.bundle.json");
        write(&bundle, &b);
        let mut p = serde_json::to_value(knit::model::KnitProject::new(
            project_id.clone(),
            "2026-01-01T00:00:00Z".into(),
        ))
        .unwrap();
        p["repos"] = json!([{"id":"service","path":service,"baseBranch":"main"}]);
        p["landing"] = json!({"onFailure":"recover","steps":[{"id":"deploy","type":"run","repoId":"service","effect":"deployment","env":{"STATE":root.join("state")},"command":[python_executable(),"release.py","deploy"],"recovery":{"mode":"command","idempotent":true,"capture":{"command":[python_executable(),"release.py","capture"]},"command":[python_executable(),"release.py","restore"],"verify":{"command":[python_executable(),"release.py","verify"]}}}]});
        let project = root.join(format!(".knit/projects/{project_id}.project.json"));
        write(&project, &p);
        write(&root.join("roots.json"), &json!({"service":service}));
        Self {
            root,
            service,
            project,
            bundle,
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = knit_command(&self.root, args, &[]);
        command.env("KNIT_HOME", self.root.join("home"));
        command
    }
    fn cmd(&self, args: &[&str]) -> std::process::Output {
        self.command(args).output().unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn ordinary_commands_stream_before_exit_and_keep_receipts_in_both_output_modes() {
    use std::io::Read;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    for json_mode in [false, true] {
        let f = Fixture::new();
        let gate = f.root.join("continue-command");
        let mut project = read(&f.project);
        project["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[{
            "id":"observe", "type":"run", "repoId":"service", "effect":"read_only", "timeoutSeconds":8,
            "env":{"GATE":gate}, "command":[python_executable(),"-u","-c",
                "import os,pathlib,sys,time; print('LIVE-STDOUT',flush=True); print('LIVE-STDERR',file=sys.stderr,flush=True)\nwhile not pathlib.Path(os.environ['GATE']).exists(): time.sleep(.02)"]
        }]});
        write(&f.project, &project);
        let generated = f.cmd(&["land", "plan", "--out", "stream.json"]);
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_knit"));
        command
            .current_dir(&f.root)
            .env_remove("KNIT_BUNDLE")
            .env_remove("KNIT_SESSION")
            .env("KNIT_HOME", f.root.join("home"))
            .args([
                "land",
                "apply",
                "--plan",
                "stream.json",
                "--from-artifact",
                f.bundle.to_str().unwrap(),
                "--project-file",
                f.project.to_str().unwrap(),
                "--repo-roots",
                "roots.json",
                "--run-out",
                "stream.run.json",
                "--out",
                "stream.bundle.json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if json_mode {
            command.arg("--json");
        }
        let mut child = command.spawn().unwrap();
        let (send, receive) = mpsc::channel();
        let mut readers = Vec::new();
        let pipes: Vec<(bool, Box<dyn Read + Send>)> = vec![
            (false, Box::new(child.stdout.take().unwrap())),
            (true, Box::new(child.stderr.take().unwrap())),
        ];
        for (stderr, mut pipe) in pipes {
            let send = send.clone();
            readers.push(std::thread::spawn(move || {
                let mut bytes = [0; 4096];
                loop {
                    let n = pipe.read(&mut bytes).unwrap();
                    if n == 0 {
                        break;
                    }
                    if send.send((stderr, bytes[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }));
        }
        drop(send);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        // Windows runners start `sh`/Python slowly enough that five seconds
        // was flaky; the step's own timeout still bounds the command.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !(String::from_utf8_lossy(if json_mode { &stderr } else { &stdout })
            .contains("LIVE-STDOUT")
            && String::from_utf8_lossy(&stderr).contains("LIVE-STDERR"))
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Ok((err, bytes)) = receive.recv_timeout(remaining) else {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "no live output before command completion; stdout={} stderr={}",
                    String::from_utf8_lossy(&stdout),
                    String::from_utf8_lossy(&stderr)
                );
            };
            if err {
                stderr.extend(bytes);
            } else {
                stdout.extend(bytes);
            }
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "command finished before gate opened"
        );
        fs::write(gate, "continue").unwrap();
        let status = child.wait().unwrap();
        for (err, bytes) in receive {
            if err {
                stderr.extend(bytes);
            } else {
                stdout.extend(bytes);
            }
        }
        for reader in readers {
            reader.join().unwrap();
        }
        assert!(status.success(), "{}", String::from_utf8_lossy(&stderr));
        assert!(String::from_utf8_lossy(&stderr).contains("[observe/forward] $"));
        if json_mode {
            serde_json::from_slice::<Value>(&stdout).unwrap();
        }
        let run = read(&f.root.join("stream.run.json"));
        assert!(run["steps"][0]["stdout"]
            .as_str()
            .unwrap()
            .contains("LIVE-STDOUT"));
        assert!(run["steps"][0]["stderr"]
            .as_str()
            .unwrap()
            .contains("LIVE-STDERR"));
        assert_eq!(run["steps"][0]["attempts"][0]["status"], "succeeded");
    }
}
#[test]
fn default_generation_matches_artifact_and_json_failure_restores_real_state() {
    let f = Fixture::new();
    let local = f.cmd(&["land", "plan", "--out", "local.json", "--json"]);
    assert!(
        local.status.success(),
        "{}",
        String::from_utf8_lossy(&local.stderr)
    );
    let hosted = f.cmd(&[
        "land",
        "plan",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--out",
        "hosted.json",
        "--json",
    ]);
    assert!(
        hosted.status.success(),
        "{}",
        String::from_utf8_lossy(&hosted.stderr)
    );
    let mut a: Value = serde_json::from_slice(&local.stdout).unwrap();
    let mut b: Value = serde_json::from_slice(&hosted.stdout).unwrap();
    a.as_object_mut().unwrap().remove("createdAt");
    b.as_object_mut().unwrap().remove("createdAt");
    assert_eq!(a, b);
    assert_eq!(a["schemaVersion"], "0.2");
    let plan_schema: Value =
        serde_json::from_str(include_str!("../schemas/land-plan.schema.json")).unwrap();
    let validator = jsonschema::validator_for(&plan_schema).unwrap();
    assert!(
        validator.is_valid(&a),
        "{:?}",
        validator
            .iter_errors(&a)
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
    );
    let validated = f.cmd(&[
        "land",
        "validate",
        "--plan",
        "hosted.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        validated.status.success(),
        "{}",
        String::from_utf8_lossy(&validated.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&validated.stdout).unwrap()["valid"],
        true
    );
    let result = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "hosted.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "run.json",
        "--out",
        "out.json",
        "--json",
    ]);
    assert!(!result.status.success());
    let r: Value = serde_json::from_slice(&result.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: stdout={} stderr={}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        )
    });
    assert_eq!(r["serviceStatus"], "restored");
    let run_schema: Value =
        serde_json::from_str(include_str!("../schemas/land-run.schema.json")).unwrap();
    let validator = jsonschema::validator_for(&run_schema).unwrap();
    assert!(
        validator.is_valid(&r),
        "{:?}",
        validator
            .iter_errors(&r)
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        fs::read_to_string(f.root.join("state")).unwrap(),
        "previous"
    );
    assert!(f.root.join("out.json").exists());
    assert_eq!(git(&f.service, ["branch", "--show-current"]).trim(), "main");
    // Recovery preview is structured and does not mutate the original receipt.
    let before = fs::read(f.root.join("run.json")).unwrap();
    let preview = f.cmd(&["land", "recover", "--run", "run.json", "--json"]);
    assert!(preview.status.success());
    serde_json::from_slice::<Value>(&preview.stdout).unwrap();
    assert_eq!(before, fs::read(f.root.join("run.json")).unwrap());
}
#[test]
fn ownership_records_live_in_knit_home_and_records_left_in_temp_still_block() {
    use sha2::{Digest, Sha256};
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[
        {"id":"observe","type":"run","repoId":"service","effect":"read_only","command":[python_executable(),"-c","pass"]}
    ]});
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let temp = f.root.join("os-temp");
    fs::create_dir_all(&temp).unwrap();
    let apply = || {
        f.command(&["land", "apply", "--keep-worktrees", "--no-remote"])
            .env("TMPDIR", &temp)
            .env("TMP", &temp)
            .env("TEMP", &temp)
            .output()
            .unwrap()
    };
    let hashed =
        |value: Value| format!("{:x}", Sha256::digest(serde_json::to_vec(&value).unwrap()));
    let project_id = f.root.file_name().unwrap().to_str().unwrap();
    let lock_name = format!("{}.lock", hashed(json!(format!("project:{project_id}"))));
    let generation_name = format!("{}.generation.json", hashed(json!(project_id)));
    let legacy = temp.join("knit-landing-ownership");
    fs::create_dir_all(&legacy).unwrap();

    fs::write(legacy.join(&lock_name), "4242\n").unwrap();
    let owned = apply();
    assert!(!owned.status.success());
    let stderr = String::from_utf8_lossy(&owned.stderr);
    assert!(
        stderr.contains("landing resource is owned") && stderr.contains(&lock_name),
        "{stderr}"
    );
    fs::remove_file(legacy.join(&lock_name)).unwrap();

    write(
        &legacy.join(&generation_name),
        &json!({"runId":"earlier-run","planHash":"earlier-plan","quiescent":false}),
    );
    let refused = apply();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("unresolved effects"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    fs::remove_file(legacy.join(&generation_name)).unwrap();

    let landed = apply();
    assert!(
        landed.status.success(),
        "{}",
        String::from_utf8_lossy(&landed.stderr)
    );
    // The record of this landing is keyed by its workspace and project and
    // names the run it belongs to.
    let ownership = f.root.join("home/landing-ownership");
    let records: Vec<_> = fs::read_dir(&ownership)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].ends_with(".generation.json"));
    assert_ne!(records[0], generation_name);
    let record = read(&ownership.join(&records[0]));
    assert_eq!(record["quiescent"], true);
    assert!(Path::new(record["runPath"].as_str().unwrap()).exists());
    assert_eq!(fs::read_dir(&legacy).unwrap().count(), 0);
}
#[test]
fn local_executor_uses_same_saved_plan_and_preserves_forward_failure() {
    let f = Fixture::new();
    let generated = f.cmd(&["land", "plan"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let result = f.cmd(&["land", "apply", "--no-remote"]);
    assert!(!result.status.success());
    assert_eq!(
        fs::read_to_string(f.root.join("state")).unwrap(),
        "previous"
    );
    let runs: Vec<_> = fs::read_dir(f.root.join(".knit/land-runs"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|e| e == "json"))
        .collect();
    assert_eq!(runs.len(), 1);
    let run = read(&runs[0].path());
    assert_eq!(run["status"], "failed");
    assert_eq!(run["serviceStatus"], "restored");
    assert!(run["planHash"].is_string());
    let resume = f.cmd(&[
        "land",
        "resume",
        "--run",
        runs[0].path().to_str().unwrap(),
        "--no-remote",
    ]);
    assert!(!resume.status.success());
    assert!(String::from_utf8_lossy(&resume.stderr).contains("recovery has started"));
}
#[cfg(unix)]
#[test]
fn cancellation_quiesces_forward_commands_and_requires_explicit_recovery() {
    let f = Fixture::new();
    let generated = f.cmd(&["land", "plan", "--out", "plan.json"]);
    assert!(generated.status.success());
    let mut plan = read(&f.root.join("plan.json"));
    plan["steps"][0]["command"]=json!([python_executable(),"-c","import pathlib,os,signal,time; pathlib.Path(os.environ['STATE']).write_text('partial'); os.kill(os.getppid(),signal.SIGTERM); time.sleep(20)"]);
    write(&f.root.join("plan.json"), &plan);
    let failed = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "plan.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "run.json",
        "--out",
        "out.json",
        "--json",
    ]);
    assert!(!failed.status.success());
    let run: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert!(run.get("recoveryStartedAt").is_none());
    assert_eq!(fs::read_to_string(f.root.join("state")).unwrap(), "partial");
    assert_eq!(run["steps"][0]["quiesced"], true);
    let recovered = f.cmd(&[
        "land",
        "recover",
        "--plan",
        "plan.json",
        "--run",
        "run.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--out",
        "out.json",
        "--apply",
        "--json",
    ]);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert_eq!(
        fs::read_to_string(f.root.join("state")).unwrap(),
        "previous"
    );
}
#[test]
fn intermediate_source_merge_is_pinned_and_partial_receipt_survives_command_failure() {
    let root = unique_temp_dir();
    let (_remote, service, _other) = init_remote_repo(&root, "service");
    let base = git(&service, ["rev-parse", "HEAD"]).trim().to_owned();
    git(&service, ["branch", "staging"]);
    git(&service, ["push", "origin", "staging"]);
    git(&service, ["checkout", "-b", "feature"]);
    append_line(&service.join("app.txt"), "changed");
    git(&service, ["commit", "-am", "Synthetic feature"]);
    let head = git(&service, ["rev-parse", "HEAD"]).trim().to_owned();
    let mut bundle = serde_json::to_value(knit::model::ChangeGroup::new(
        "demo".into(),
        "Synthetic branch deployment".into(),
        "2026-01-01T00:00:00Z".into(),
    ))
    .unwrap();
    bundle["projectId"] = json!(root.file_name().unwrap().to_str().unwrap());
    bundle["repos"] = json!([{"id":"service","path":service,"remote":null,"baseBranch":"main","baseSha":base,"headSha":head,"featureBranch":"feature"}]);
    bundle["commitGroups"] = json!([{"id":"change","message":"Synthetic","createdAt":"2026-01-01T00:00:00Z","commits":[{"repoId":"service","sha":head}]}]);
    write(&root.join("bundle.json"), &bundle);
    let mut project = serde_json::to_value(knit::model::KnitProject::new(
        root.file_name().unwrap().to_str().unwrap().into(),
        "2026-01-01T00:00:00Z".into(),
    ))
    .unwrap();
    project["repos"] = json!([{"id":"service","path":service,"baseBranch":"main"}]);
    project["landing"] = json!({"steps":[{"id":"verify-merged","type":"run","role":"verify","repoId":"service","needs":["merge-service"],"effect":"read_only","command":[python_executable(),"-c","import os,json,subprocess; inputs=json.loads(os.environ['KNIT_LAND_INPUTS']); assert subprocess.check_output(['git','rev-parse','HEAD']).decode().strip()==inputs['merge-service']['revision']; raise SystemExit(3)"]}]});
    let verification = project["landing"]["steps"].take();
    project["landing"]["targets"] = json!({"staging":{"steps":verification}});
    write(&root.join("project.json"), &project);
    write(&root.join("roots.json"), &json!({"service":service}));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knit"));
    cmd.current_dir(&root)
        .env_remove("KNIT_BUNDLE")
        .env_remove("KNIT_SESSION")
        .env("KNIT_HOME", root.join("home"))
        .args([
            "land",
            "--target",
            "staging",
            "plan",
            "--from-artifact",
            "bundle.json",
            "--project-file",
            "project.json",
            "--out",
            "plan.json",
        ]);
    let generated = cmd.output().unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let result = Command::new(env!("CARGO_BIN_EXE_knit"))
        .current_dir(&root)
        .env_remove("KNIT_BUNDLE")
        .env_remove("KNIT_SESSION")
        .env("KNIT_HOME", root.join("home"))
        .args([
            "land",
            "apply",
            "--plan",
            "plan.json",
            "--from-artifact",
            "bundle.json",
            "--project-file",
            "project.json",
            "--repo-roots",
            "roots.json",
            "--run-out",
            "run.json",
            "--out",
            "out.json",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let run: Value = serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&result.stderr)));
    assert_eq!(run["steps"][0]["status"], "succeeded");
    assert_eq!(run["steps"][1]["exitCode"], 3);
    let out = read(&root.join("out.json"));
    assert!(out["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["type"] == "branch.landed"));
    assert_eq!(
        git(&service, ["branch", "--show-current"]).trim(),
        "feature"
    );
    assert_eq!(git(&service, ["rev-parse", "HEAD"]).trim(), head);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn build_outputs_are_available_to_deployment_in_the_shared_pinned_checkout() {
    let f = Fixture::new();
    let generated = f.cmd(&["land", "plan", "--out", "plan.json"]);
    assert!(generated.status.success());
    let mut plan = read(&f.root.join("plan.json"));
    let build = json!({"id":"build","type":"run","role":"build","repoId":"service","effect":"read_only","command":[python_executable(),"-c","import pathlib; pathlib.Path('build.bin').write_text('artifact')"]});
    let mut deploy = plan["steps"][0].clone();
    deploy["needs"] = json!(["build"]);
    deploy["command"]=json!([python_executable(),"-c","import pathlib,os; assert pathlib.Path('build.bin').read_text()=='artifact'; assert pathlib.Path(os.environ['KNIT_CHECKOUT_SERVICE']).samefile(pathlib.Path.cwd()); pathlib.Path(os.environ['STATE']).write_text('released')"]);
    plan["steps"] = json!([build, deploy]);
    write(&f.root.join("plan.json"), &plan);
    let result = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "plan.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "run.json",
        "--out",
        "out.json",
        "--json",
    ]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::read_to_string(f.root.join("state")).unwrap(),
        "released"
    );
    assert!(!f.service.join("build.bin").exists());
}
#[test]
fn imported_run_with_unavailable_host_path_recovers_from_embedded_plan() {
    let f = Fixture::new();
    let generated = f.cmd(&["land", "plan", "--out", "plan.json"]);
    assert!(generated.status.success());
    let failed = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "plan.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "run.json",
        "--out",
        "out.json",
        "--json",
    ]);
    assert!(!failed.status.success());
    let mut run = read(&f.root.join("run.json"));
    run["planPath"] = json!("/unavailable-synthetic-host/plan.json");
    write(&f.root.join("run.json"), &run);
    let recovered = f.cmd(&["land", "recover", "--run", "run.json", "--apply", "--json"]);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&recovered.stdout).unwrap()["serviceStatus"],
        "restored"
    );
    assert!(f.root.join(".knit/land-plans/revisions/demo").exists());
}

#[test]
fn unbundled_consumer_retains_build_revision_when_remote_base_moves() {
    let f = Fixture::new();
    let consumer = f.root.join("consumer");
    init_repo(&consumer, "consumer");
    let origin = f.root.join("consumer.git");
    git(
        &f.root,
        [
            "clone",
            "--bare",
            consumer.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
    );
    git(
        &consumer,
        ["remote", "add", "origin", origin.to_str().unwrap()],
    );
    let before = git(&consumer, ["rev-parse", "HEAD"]).trim().to_owned();
    let mut project = read(&f.project);
    project["repos"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"consumer","path":consumer,"baseBranch":"main"}));
    project["landing"] = json!({"steps":[
        {"id":"build","type":"run","repoId":"service","sourceRepos":["consumer"],"effect":"read_only","env":{"CONSUMER_SOURCE":consumer},"command":[python_executable(),"-c","import pathlib,os,subprocess; (pathlib.Path(os.environ['KNIT_CHECKOUT_CONSUMER'])/'build.bin').write_text('artifact'); src=os.environ['CONSUMER_SOURCE']; subprocess.run(['git','-C',src,'commit','--allow-empty','-m','Advance synthetic base'],check=True); subprocess.run(['git','-C',src,'push','origin','main'],check=True)"]},
        {"id":"consume","type":"run","repoId":"service","sourceRepos":["consumer"],"effect":"read_only","needs":["build"],"command":[python_executable(),"-c","import pathlib,os; assert (pathlib.Path(os.environ['KNIT_CHECKOUT_CONSUMER'])/'build.bin').read_text()=='artifact'"]}
    ]});
    write(&f.project, &project);
    write(
        &f.root.join("roots.json"),
        &json!({"service":f.service,"consumer":consumer}),
    );
    let result = f.cmd(&["land", "plan", "--out", "plan.json"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "plan.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "run.json",
        "--out",
        "out.json",
        "--json",
    ]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let run = read(&f.root.join("run.json"));
    assert_eq!(run["steps"][0]["sourceRevisions"]["consumer"], before);
    assert_eq!(run["steps"][1]["sourceRevisions"]["consumer"], before);
    assert_ne!(git(&consumer, ["rev-parse", "HEAD"]).trim(), before);
    assert!(!consumer.join("build.bin").exists());
}

#[test]
fn unchanged_source_dependency_uses_recorded_head_despite_dirty_advanced_checkout() {
    let f = Fixture::new();
    let dependency = f.root.join("dependency");
    init_repo(&dependency, "dependency");
    fs::write(dependency.join("version"), "recorded").unwrap();
    git(&dependency, ["add", "version"]);
    git(&dependency, ["commit", "-m", "Record synthetic source"]);
    let head = git(&dependency, ["rev-parse", "HEAD"]).trim().to_owned();
    let mut bundle = read(&f.bundle);
    bundle["repos"].as_array_mut().unwrap().push(json!({"id":"dependency","path":dependency,"baseBranch":"main","baseSha":head,"headSha":head}));
    write(&f.bundle, &bundle);
    let mut project = read(&f.project);
    project["repos"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"dependency","path":dependency,"baseBranch":"main"}));
    project["landing"] = json!({"deployments":[{"id":"release","repoId":"service","sourceRepos":["dependency"],"command":[python_executable(),"-c","import pathlib,os; assert (pathlib.Path(os.environ['KNIT_CHECKOUT_DEPENDENCY'])/'version').read_text()=='recorded'"],"build":{"command":[python_executable(),"-c","import pathlib,os; assert (pathlib.Path(os.environ['KNIT_CHECKOUT_DEPENDENCY'])/'version').read_text()=='recorded'"]},"verify":{"command":[python_executable(),"-c","pass"]}}]});
    write(&f.project, &project);
    let result = f.cmd(&["land", "plan", "--out", "plan.json"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let plan = read(&f.root.join("plan.json"));
    assert_eq!(plan["steps"].as_array().unwrap().len(), 3);
    for step in plan["steps"].as_array().unwrap() {
        assert_eq!(step["sourceRepos"], json!(["dependency"]));
    }
    let typed: knit::model::KnitProject = serde_json::from_value(project.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(typed).unwrap()["landing"]["deployments"][0]["sourceRepos"],
        json!(["dependency"])
    );
    fs::write(dependency.join("version"), "advanced").unwrap();
    git(
        &dependency,
        ["commit", "-am", "Advance synthetic dependency"],
    );
    fs::write(dependency.join("version"), "dirty").unwrap();
    let args = [
        "land",
        "apply",
        "--plan",
        "plan.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "run.json",
        "--out",
        "out.json",
        "--json",
    ];
    let missing = f.cmd(&args);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("repo-root binding"));
    assert!(!f.root.join("run.json").exists());
    write(
        &f.root.join("roots.json"),
        &json!({"service":f.service,"dependency":dependency}),
    );
    let result = f.cmd(&args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for step in read(&f.root.join("run.json"))["steps"].as_array().unwrap() {
        assert_eq!(step["sourceRevisions"]["dependency"], head);
    }
    assert_eq!(
        fs::read_to_string(dependency.join("version")).unwrap(),
        "dirty"
    );
}

#[test]
fn discovery_is_read_only_and_includes_saved_ad_hoc_destinations() {
    let f = Fixture::new();
    let mut p = read(&f.project);
    p["landing"]["lanes"] = json!({"preview":{"terminal":false,"branches":{"service":"test"},"merge":{"enabled":false}}});
    p["landing"]["targets"] = json!({"release":{"terminal":true}});
    write(&f.project, &p);
    let adhoc = json!({"schemaVersion":"0.2","kind":"KnitLandPlan","id":"saved","bundleId":"demo","targetBranch":"custom","terminal":false,"steps":[]});
    write(&f.root.join(".knit/land-plans/authored.land.json"), &adhoc);
    let output = f.cmd(&["land", "destinations", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let all = result["destinations"].as_array().unwrap();
    assert_eq!(all.len(), 4);
    let lane = all.iter().find(|d| d["key"] == "lane:preview").unwrap();
    assert_eq!(lane["terminal"], false);
    assert_eq!(lane["branches"]["service"], "test");
    assert_eq!(lane["mergeEnabled"], false);
    assert_eq!(lane["hasPlan"], false);
    let saved = all.iter().find(|d| d["key"] == "target:custom").unwrap();
    assert_eq!(saved["hasPlan"], true);
    assert_eq!(saved["planHash"].as_str().unwrap().len(), 64);
    assert!(Path::new(saved["planPath"].as_str().unwrap()).is_absolute());
    assert_eq!(
        fs::read_dir(f.root.join(".knit/land-plans"))
            .unwrap()
            .count(),
        1
    );
    assert!(!f.root.join(".knit/land-runs").exists());
}

#[test]
fn local_terminal_preflight_rejects_before_effects_or_receipts() {
    for interactive in [false, true] {
        let f = Fixture::new();
        let mut p = read(&f.project);
        let step = if interactive {
            json!({"id":"prompt","type":"run","repoId":"service","interactive":true,"command":[python_executable(),"-c","raise Exception('must not execute')"],"effect":"read_only"})
        } else {
            json!({"id":"manual","type":"manual","repoId":"service","instructions":"Confirm synthetic status","effect":"read_only"})
        };
        p["landing"] = json!({"onFailure":"stop","merge":{"enabled":false},"steps":[step]});
        write(&f.project, &p);
        let generated = f.cmd(&["land", "plan", "--out", "plan.json", "--json"]);
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let bundle_before = fs::read(&f.bundle).unwrap();
        let rejected = f.cmd(&[
            "land",
            "apply",
            "--plan",
            "plan.json",
            "--no-remote",
            "--keep-worktrees",
        ]);
        assert!(!rejected.status.success());
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains("TTY"),
            "{}",
            String::from_utf8_lossy(&rejected.stderr)
        );
        assert_eq!(fs::read(&f.bundle).unwrap(), bundle_before);
        assert!(!f.root.join(".knit/land-runs").exists());
        assert!(!f.root.join(".knit/landing-ownership").exists());
    }
}

#[cfg(unix)]
#[test]
fn attached_terminal_accepts_real_answers_and_manual_ack_without_retaining_transcript() {
    let f = Fixture::new();
    let mut p = read(&f.project);
    p["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[
        {"id":"prompt","type":"run","repoId":"service","interactive":true,"command":[python_executable(),"-c","import os; assert os.isatty(0) and os.isatty(1); assert input('Answer: ') == 'real-user-answer'; print('synthetic-terminal-secret')"],"effect":"read_only"},
        {"id":"confirm","type":"manual","repoId":"service","needs":["prompt"],"instructions":"Inspect synthetic result","effect":"read_only"}
    ]});
    write(&f.project, &p);
    let generated = f.cmd(&["land", "plan", "--out", "plan.json", "--json"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let output = Command::new(python_executable()).current_dir(&f.root)
        .env_remove("KNIT_BUNDLE").env_remove("KNIT_SESSION").env("KNIT_HOME",f.root.join("home"))
        .args(["-c", r#"
import os,pty,select,sys,time,signal
pid,fd=pty.fork()
if pid==0:
 os.execv(sys.argv[1],[sys.argv[1],'land','apply','--plan','plan.json','--keep-worktrees','--no-remote'])
transcript=b''; answered=False; acknowledged=False; deadline=time.monotonic()+30
try:
 while time.monotonic()<deadline:
  if select.select([fd],[],[],.1)[0]:
   try: chunk=os.read(fd,4096)
   except OSError: break
   if not chunk: break
   transcript=(transcript+chunk)[-65536:]
   if b'Answer: ' in transcript and not answered:
    os.write(fd,b'real-user-answer\n'); answered=True
   if b'Type acknowledge' in transcript and not acknowledged:
    os.write(fd,b'acknowledge verified synthetic result\n'); acknowledged=True
 else: raise AssertionError('terminal timed out')
 _,status=os.waitpid(pid,0)
 assert os.waitstatus_to_exitcode(status)==0,transcript.decode(errors='replace')
 assert answered and acknowledged,transcript
finally:
 try: os.kill(pid,signal.SIGKILL)
 except ProcessLookupError: pass
 os.close(fd)
"#, env!("CARGO_BIN_EXE_knit")]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let paths: Vec<_> = fs::read_dir(f.root.join(".knit/land-runs"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".run.json"))
        .collect();
    assert_eq!(paths.len(), 1);
    let receipt = read(&paths[0]);
    assert_eq!(receipt["steps"][0]["status"], "succeeded");
    assert_eq!(receipt["steps"][1]["output"]["acknowledged"], true);
    assert_eq!(
        receipt["steps"][1]["output"]["notes"],
        "verified synthetic result"
    );
    let text = receipt.to_string();
    // The argv is intentionally part of the plan; only assert receipt streams are empty.
    assert_eq!(receipt["steps"][0]["stdout"], "");
    assert!(!text.contains("real-user-answer\\r\\n"));
}

#[cfg(unix)]
#[test]
fn terminal_rejection_and_command_failure_preserve_uncertain_effects() {
    for manual in [true, false] {
        let f = Fixture::new();
        let mut p = read(&f.project);
        let step = if manual {
            json!({"id":"effect","type":"manual","instructions":"Inspect synthetic state","recovery":{"mode":"manual","reason":"Reconcile synthetic state"}})
        } else {
            json!({"id":"effect","type":"run","repoId":"service","interactive":true,"command":[python_executable(),"-c","assert input('Answer: ')== 'real-answer'; raise SystemExit(7)"],"recovery":{"mode":"manual","reason":"Reconcile synthetic state"}})
        };
        p["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[step]});
        write(&f.project, &p);
        let generated = f.cmd(&["land", "plan", "--out", "plan.json", "--json"]);
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let output=Command::new(python_executable()).current_dir(&f.root)
            .env_remove("KNIT_BUNDLE").env_remove("KNIT_SESSION").env("KNIT_HOME",f.root.join("home"))
            .args(["-c",r#"
import os,pty,select,sys,time,signal
pid,fd=pty.fork()
if pid==0: os.execv(sys.argv[1],[sys.argv[1],'land','apply','--plan','plan.json','--keep-worktrees','--no-remote'])
transcript=b''; answered=False; deadline=time.monotonic()+30
try:
 while time.monotonic()<deadline:
  if select.select([fd],[],[],.1)[0]:
   try: chunk=os.read(fd,4096)
   except OSError: break
   if not chunk: break
   transcript=(transcript+chunk)[-65536:]
   if not answered and (b'Type acknowledge' in transcript or b'Answer: ' in transcript):
    os.write(fd,b'no\n' if b'Type acknowledge' in transcript else b'real-answer\n'); answered=True
 else: raise AssertionError('terminal timed out')
 _,status=os.waitpid(pid,0)
 assert answered and os.waitstatus_to_exitcode(status)!=0,transcript.decode(errors='replace')
finally:
 try: os.kill(pid,signal.SIGKILL)
 except ProcessLookupError: pass
 os.close(fd)
"#,env!("CARGO_BIN_EXE_knit")]).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let path = fs::read_dir(f.root.join(".knit/land-runs"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.to_string_lossy().ends_with(".run.json"))
            .unwrap();
        let run = read(&path);
        assert_eq!(run["steps"][0]["status"], "failed");
        assert_eq!(run["steps"][0]["attribution"], "uncertain");
        assert_ne!(read(&f.bundle)["state"], "archived");
        if !manual {
            assert_eq!(run["steps"][0]["exitCode"], 7);
        }
        let resume = f.cmd(&["land", "resume", "--run", path.to_str().unwrap()]);
        assert!(!resume.status.success());
    }
}

#[test]
fn exact_show_and_hash_guard_keep_reviewed_identity_before_any_effects() {
    let f = Fixture::new();
    let marker = f.root.join("must-not-exist");
    let mut p = read(&f.project);
    p["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[{"id":"effect","type":"run","repoId":"service","command":[python_executable(),"-c","import pathlib,sys; pathlib.Path(sys.argv[1]).write_text('ran')",marker],"recovery":{"mode":"manual","reason":"Remove synthetic marker"}}]});
    write(&f.project, &p);
    let path = f.root.join(".knit/land-plans/custom-authored.land.json");
    let generated = f.cmd(&["land", "plan", "--out", path.to_str().unwrap(), "--json"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let inventory = f.cmd(&["land", "destinations", "--json"]);
    let catalog: Value = serde_json::from_slice(&inventory.stdout).unwrap();
    let expected = catalog["destinations"][0]["planHash"].as_str().unwrap();
    let before = fs::read(&path).unwrap();
    let show = f.cmd(&["land", "show", "--plan", path.to_str().unwrap()]);
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    assert!(String::from_utf8_lossy(&show.stdout).contains(&format!("Hash: {expected}")));
    assert_eq!(fs::read(&path).unwrap(), before);
    let missing = f.cmd(&["land", "show", "--plan", "missing.land.json"]);
    assert!(!missing.status.success());
    assert!(!f.root.join("missing.land.json").exists());
    assert!(!f.root.join(".knit/land-plans/demo.land.json").exists());
    let mut edited = read(&path);
    edited["steps"][0]["label"] = json!("Edited after review");
    write(&path, &edited);
    let bundle = fs::read(&f.bundle).unwrap();
    for artifact in [false, true] {
        let mut args = vec![
            "land",
            "apply",
            "--plan",
            path.to_str().unwrap(),
            "--expected-plan-hash",
            expected,
        ];
        if artifact {
            args.extend([
                "--from-artifact",
                f.bundle.to_str().unwrap(),
                "--project-file",
                f.project.to_str().unwrap(),
                "--run-out",
                "rejected.run.json",
                "--out",
                "rejected.bundle.json",
            ]);
        } else {
            args.extend(["--no-remote", "--keep-worktrees"]);
        }
        let refused = f.cmd(&args);
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("changed after review"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert!(!marker.exists());
        assert_eq!(fs::read(&f.bundle).unwrap(), bundle);
        assert!(!f.root.join(".knit/land-runs").exists());
        assert!(!f.root.join(".knit/landing-ownership").exists());
        assert!(!f.root.join("rejected.run.json").exists());
    }
    let inventory = f.cmd(&["land", "destinations", "--json"]);
    let catalog: Value = serde_json::from_slice(&inventory.stdout).unwrap();
    let current = catalog["destinations"][0]["planHash"].as_str().unwrap();
    let applied = f.cmd(&[
        "land",
        "apply",
        "--plan",
        path.to_str().unwrap(),
        "--expected-plan-hash",
        current,
        "--no-remote",
        "--keep-worktrees",
    ]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(marker.exists());
}

#[test]
fn saved_external_lane_discovery_uses_frozen_branches_and_terminal() {
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"] = json!({"lanes":{"preview":{"terminal":false,"branches":{"service":"reviewed-branch"},"merge":{"enabled":false},"steps":[{"id":"inspect","type":"manual","instructions":"Inspect synthetic status","effect":"read_only"}]}}});
    write(&f.project, &project);
    let out = f.cmd(&["land", "--lane", "preview", "plan", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["targetBranches"]["service"], "reviewed-branch");
    project["landing"]["lanes"]["preview"]["branches"]["service"] = json!("changed-recipe-branch");
    project["landing"]["lanes"]["preview"]["terminal"] = json!(true);
    write(&f.project, &project);
    fs::write(
        f.root.join(".knit/land-plans/unrelated.land.json"),
        b"invalid json",
    )
    .unwrap();
    let inventory = f.cmd(&["land", "destinations", "--json"]);
    assert!(
        inventory.status.success(),
        "{}",
        String::from_utf8_lossy(&inventory.stderr)
    );
    let catalog: Value = serde_json::from_slice(&inventory.stdout).unwrap();
    let lane = catalog["destinations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["key"] == "lane:preview")
        .unwrap();
    assert_eq!(lane["branches"]["service"], "reviewed-branch");
    assert_eq!(lane["terminal"], false);
}

#[test]
fn review_corrections_executor_protocol_and_no_merge_display() {
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"] = json!({"merge":{"enabled":false},"steps":[{"id":"inspect","type":"manual","instructions":"Inspect synthetic status","effect":"read_only"}]});
    write(&f.project, &project);
    let out = f.cmd(&["land", "plan", "--out", "reviewed.json", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["schemaVersion"], "0.2");
    assert_eq!(plan["requiredExecutorVersion"], "0.3");
    let shown = f.cmd(&["land", "show", "--plan", "reviewed.json"]);
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(
        text.lines()
            .any(|line| line.contains("Merges:") && line.contains("none")),
        "{text}"
    );
    assert!(!text.contains("the recorded review objects"));
    for step in [
        json!({"id":"inspect","type":"manual","instructions":"Inspect synthetic status","effect":"read_only"}),
        json!({"id":"inspect","type":"run","repoId":"service","interactive":true,"command":["false"],"effect":"read_only"}),
    ] {
        plan["steps"] = json!([step]);
        for version in ["0.2", "0.3", "0.4"] {
            plan["requiredExecutorVersion"] = json!(version);
            write(&f.root.join("reviewed.json"), &plan);
            let validated = f.cmd(&["land", "validate", "--plan", "reviewed.json", "--json"]);
            // Interactive and manual operations need executor 0.3 features;
            // 0.4 is a later executor that still has them, 0.2 does not.
            assert_eq!(
                validated.status.success(),
                version != "0.2",
                "{} {}",
                String::from_utf8_lossy(&validated.stdout),
                String::from_utf8_lossy(&validated.stderr)
            );
        }
    }
    plan["steps"][0]["interactive"] = json!(false);
    plan["requiredExecutorVersion"] = json!("0.2");
    write(&f.root.join("reviewed.json"), &plan);
    let compatible = f.cmd(&["land", "validate", "--plan", "reviewed.json", "--json"]);
    assert!(
        compatible.status.success(),
        "{}",
        String::from_utf8_lossy(&compatible.stdout)
    );
    assert!(!f.root.join(".knit/land-runs").exists());
}

#[test]
fn resumable_manual_gate_pauses_without_terminal_and_releases_local_ownership() {
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"] = json!({"merge":{"enabled":false},"onFailure":"recover","steps":[
        {"id":"release","type":"manual","acknowledge":"resume","instructions":"Publish a synthetic release."},
        {"id":"verify","type":"run","repoId":"service","effect":"read_only","needs":["release"],"command":[python_executable(),"-c","print('verified')"]}
    ]});
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan", "--out", "gate.json"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let plan = read(&f.root.join("gate.json"));
    assert_eq!(plan["requiredExecutorVersion"], "0.6");
    let applied = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "gate.json",
        "--no-remote",
        "--json",
    ]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let run: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(run["status"], "paused");
    assert!(run.get("recoveryStartedAt").is_none());
    assert_eq!(read(&f.bundle)["state"], "open");
    let resumed = f.cmd(&["land", "resume", "--no-remote", "--json"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let again: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(again["id"], run["id"]);
    assert_eq!(again["status"], "paused");
    let completed = f.cmd(&[
        "land",
        "resume",
        "--acknowledge",
        "release",
        "--note",
        "Published",
        "--no-remote",
        "--keep-worktrees",
        "--json",
    ]);
    assert!(
        completed.status.success(),
        "{}",
        String::from_utf8_lossy(&completed.stderr)
    );
    let done: Value = serde_json::from_slice(&completed.stdout).unwrap();
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["planHash"], run["planHash"]);
}

#[test]
fn artifact_runner_refuses_noninteractive_gates_before_effects() {
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"] = json!({"merge":{"enabled":false},"steps":[{"id":"release","type":"manual","acknowledge":"resume","instructions":"Publish."}]});
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan", "--out", "gate.json"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let output = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "gate.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "run.json",
        "--out",
        "out.json",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("locally"));
    assert!(!f.root.join("run.json").exists());
}

#[test]
fn parallel_command_failure_outranks_a_paused_gate() {
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[{"id":"release","type":"manual","acknowledge":"resume","instructions":"Publish."},{"id":"failure","type":"run","repoId":"service","effect":"read_only","command":[python_executable(),"-c","raise SystemExit(7)"]}]});
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan", "--out", "gate.json"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let output = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "gate.json",
        "--no-remote",
        "--json",
    ]);
    assert!(!output.status.success());
    let run: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(run["status"], "failed");
    assert!(run.get("pause").is_none());
    assert!(run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["status"] != "running"));
}

#[test]
fn paused_run_cannot_resume_after_a_newer_local_generation() {
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"] = json!({"merge":{"enabled":false},"steps":[{"id":"release","type":"manual","acknowledge":"resume","instructions":"Confirm release."}]});
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan", "--out", "gate.json"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let first = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "gate.json",
        "--no-remote",
        "--json",
    ]);
    assert!(first.status.success());
    let run: Value = serde_json::from_slice(&first.stdout).unwrap();
    let path = fs::read_dir(f.root.join(".knit/land-runs"))
        .unwrap()
        .map(|p| p.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "json") && read(p)["id"] == run["id"])
        .unwrap();
    let second = f.cmd(&["land", "apply", "--plan", "gate.json", "--no-remote"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let refused = f.cmd(&[
        "land",
        "resume",
        "--run",
        path.to_str().unwrap(),
        "--acknowledge",
        "release",
        "--no-remote",
    ]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("superseded"));
    assert_eq!(read(&path), run);
}

#[test]
fn landing_record_native_merge_disabled_plan_finalizes_valid_bundle() {
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"] = json!({"merge":{"enabled":false},"steps":[{
        "id":"inspect","type":"run","repoId":"service","effect":"read_only",
        "command":[python_executable(),"-c","print('synthetic completion')"]
    }]});
    write(&f.project, &project);
    let mut bundle = read(&f.bundle);
    bundle["custom"] = json!({"bundle":"keep"});
    bundle["repos"][0]["custom"] = json!({"repo":"keep"});
    bundle["nodes"][0]["custom"] = json!({"node":"keep"});
    write(&f.bundle, &bundle);
    let output = f.cmd(&["land", "plan", "--out", "no-merge.json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = f.cmd(&[
        "land",
        "apply",
        "--plan",
        "no-merge.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "no-merge.run.json",
        "--out",
        f.bundle.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = read(&f.bundle);
    assert_eq!(result["custom"], bundle["custom"]);
    assert_eq!(result["repos"][0]["custom"], bundle["repos"][0]["custom"]);
    assert_eq!(result["nodes"][0]["custom"], bundle["nodes"][0]["custom"]);
    let node = result["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["type"] == "feature.landed")
        .unwrap();
    assert_eq!(node["landing"]["mergeMode"], "none");
    assert_eq!(node["repoIds"], json!([]));
    assert!(node["publicationUrls"].is_null());
    let output = f.cmd(&["bundle", "validate"]);
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/bundle.schema.json")).unwrap();
    assert!(jsonschema::validator_for(&schema)
        .unwrap()
        .is_valid(&result));

    // Model a historical completed run whose summary omitted its merge mode.
    let mut historical = result.clone();
    let node = historical["nodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|n| n["type"] == "feature.landed")
        .unwrap();
    node["custom"] = json!({"audit":"keep"});
    node["landing"]["custom"] = json!({"destination":"keep"});
    node["landing"].as_object_mut().unwrap().remove("mergeMode");
    // Saved and current extension values deliberately conflict. Current opaque
    // values must win as a whole, without resurrecting stale nested keys.
    let original_extension = json!({"revision":"original","old":true});
    let current_extension = json!({"revision":"current","new":true});
    let summary_index = historical["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .position(|n| n["type"] == "feature.landed")
        .unwrap();
    historical["custom"] = original_extension.clone();
    historical["repos"][0]["custom"] = original_extension.clone();
    historical["nodes"][0]["custom"] = original_extension.clone();
    historical["nodes"][summary_index]["custom"] = original_extension.clone();
    historical["nodes"][summary_index]["landing"]["custom"] = original_extension;
    historical["savedOnly"] = json!({"keep":true});
    let run_path = f.root.join("no-merge.run.json");
    let mut run = read(&run_path);
    run["resultBundle"] = historical.clone();
    write(&run_path, &run);
    historical.as_object_mut().unwrap().remove("savedOnly");
    historical["custom"] = current_extension.clone();
    historical["repos"][0]["custom"] = current_extension.clone();
    historical["nodes"][0]["custom"] = current_extension.clone();
    historical["nodes"][summary_index]["custom"] = current_extension.clone();
    historical["nodes"][summary_index]["landing"]["custom"] = current_extension.clone();
    write(&f.bundle, &historical);
    let output = f.cmd(&[
        "land",
        "apply",
        "--resume",
        "--plan",
        "no-merge.json",
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "no-merge.run.json",
        "--out",
        f.bundle.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let resumed = read(&f.bundle);
    let node = resumed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["type"] == "feature.landed")
        .unwrap();
    assert_eq!(node["landing"]["mergeMode"], "none");
    assert_eq!(node["custom"], current_extension);
    assert_eq!(node["landing"]["custom"], current_extension);
    assert_eq!(resumed["custom"], current_extension);
    assert_eq!(resumed["repos"][0]["custom"], current_extension);
    assert_eq!(resumed["nodes"][0]["custom"], current_extension);
    assert_eq!(resumed["savedOnly"], json!({"keep":true}));
    assert_eq!(
        resumed["nodes"].as_array().unwrap().len(),
        result["nodes"].as_array().unwrap().len()
    );
    let resumed_run = read(&run_path);
    assert_eq!(resumed_run["planHash"], run["planHash"]);
    assert_eq!(resumed_run["plan"], run["plan"]);
    assert!(jsonschema::validator_for(&schema)
        .unwrap()
        .is_valid(&resumed));
}

#[cfg(unix)]
fn read_only_crash_fixture() -> Fixture {
    let f = Fixture::new();
    let mut project = read(&f.project);
    // The first run kills Knit mid-step, the way a closed terminal or a
    // SIGKILL does; the resumed run finds the marker and passes.
    let marker = f.root.join("crashed-once");
    project["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[
        {"id":"observe","type":"run","repoId":"service","effect":"read_only","env":{"MARKER":marker},"command":[python_executable(),"-c",
            "import os,pathlib,signal\nm=pathlib.Path(os.environ['MARKER'])\nif not m.exists():\n m.write_text('x')\n os.kill(os.getppid(),signal.SIGKILL)"]}
    ]});
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    f
}

#[cfg(unix)]
fn lock_files(f: &Fixture) -> Vec<PathBuf> {
    fs::read_dir(f.root.join("home/landing-ownership"))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "lock"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
#[cfg(unix)]
fn a_killed_landing_leaves_locks_that_resume_takes_over_once_its_steps_are_gone() {
    let f = read_only_crash_fixture();
    let killed = f.cmd(&["land", "apply", "--keep-worktrees", "--no-remote"]);
    assert!(!killed.status.success());
    assert!(!lock_files(&f).is_empty(), "the killed run left no locks");

    let resumed = f.cmd(&["land", "resume", "--keep-worktrees", "--no-remote"]);
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(resumed.status.success(), "{output}");
    assert!(output.contains("Took over the landing lock"), "{output}");

    // Nothing of the dead owner is left behind: no locks, no owner records.
    let names: Vec<String> = fs::read_dir(f.root.join("home/landing-ownership"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        names.iter().all(|name| name.ends_with(".generation.json")),
        "{names:?}"
    );
}

#[test]
#[cfg(unix)]
fn unlock_releases_unverifiable_locks_only_when_confirmed_and_never_a_running_one() {
    let f = Fixture::new();
    let dir = f.root.join("home/landing-ownership");
    fs::create_dir_all(&dir).unwrap();
    let mut exited = Command::new("true").spawn().unwrap();
    let dead = exited.id();
    exited.wait().unwrap();
    // A lock as earlier releases wrote it: a bare PID, nothing about steps.
    fs::write(dir.join("earlier.lock"), format!("{dead}\n")).unwrap();
    // A running owner holds the OS lock on its `.alive` file.
    fs::write(dir.join("owner-x.json"), "{}").unwrap();
    let alive = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("owner-x.alive"))
        .unwrap();
    alive.try_lock().unwrap();
    fs::write(
        dir.join("running.lock"),
        json!({"pid": 1, "key": "project:running", "owner": "owner-x.json", "liveness": "owner-file-lock"})
            .to_string(),
    )
    .unwrap();

    let listed = f.cmd(&["land", "unlock"]);
    let stdout = String::from_utf8_lossy(&listed.stdout).to_string();
    assert!(listed.status.success(), "{stdout}");
    assert!(dir.join("earlier.lock").exists());
    assert!(stdout.contains("--confirm-quiescent"), "{stdout}");
    assert!(stdout.contains("project:running"), "{stdout}");

    let confirmed = f.cmd(&["land", "unlock", "--confirm-quiescent"]);
    assert!(confirmed.status.success());
    assert!(!dir.join("earlier.lock").exists());
    assert!(dir.join("running.lock").exists());
    drop(alive);
}

/// Linked worktrees git still records for `repo`, besides the main checkout.
fn linked_worktrees(repo: &Path) -> Vec<String> {
    git(repo, ["worktree", "list", "--porcelain"])
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .skip(1)
        .map(str::to_owned)
        .collect()
}

fn checkout_entries(run: &Path) -> Vec<PathBuf> {
    match fs::read_dir(run.with_extension("checkouts")) {
        Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

fn single_run(f: &Fixture) -> PathBuf {
    let runs: Vec<_> = fs::read_dir(f.root.join(".knit/land-runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".run.json"))
        .collect();
    assert_eq!(runs.len(), 1, "{runs:?}");
    runs[0].clone()
}

/// A landing whose one command runs in a pinned checkout, records where it
/// ran, and fails until `allow` exists.
fn gated_checkout_fixture() -> (Fixture, PathBuf, PathBuf) {
    let f = Fixture::new();
    let allow = f.root.join("allow");
    let cwd = f.root.join("cwd.txt");
    let mut project = read(&f.project);
    project["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[{
        "id":"build","type":"run","repoId":"service","effect":"read_only",
        "command":[python_executable(),"-c",
            "import os,pathlib,sys; pathlib.Path(sys.argv[2]).write_text(os.getcwd()); sys.exit(0 if pathlib.Path(sys.argv[1]).exists() else 7)",
            allow, cwd]
    }]});
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan", "--out", "plan.json"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    (f, allow, cwd)
}

#[test]
fn a_successful_run_removes_its_pinned_checkouts_from_disk_and_git() {
    let (f, allow, cwd) = gated_checkout_fixture();
    fs::write(&allow, "").unwrap();
    let applied = f.cmd(&["land", "apply", "--plan", "plan.json", "--no-remote"]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let run = single_run(&f);
    assert_eq!(read(&run)["status"], "succeeded");
    // The command really ran in a pinned checkout next to the receipt.
    assert!(fs::read_to_string(&cwd).unwrap().contains(".run.checkouts"));
    assert!(!run.with_extension("checkouts").exists());
    assert_eq!(linked_worktrees(&f.service), Vec::<String>::new());
    let doctor = f.cmd(&["doctor"]);
    assert!(!String::from_utf8_lossy(&doctor.stdout).contains("pinned checkout"));
}

#[test]
fn a_failed_run_keeps_its_checkouts_and_resumes_after_clean_removes_stale_ones() {
    let (f, allow, cwd) = gated_checkout_fixture();
    let failed = f.cmd(&["land", "apply", "--plan", "plan.json", "--no-remote"]);
    assert!(!failed.status.success());
    let run = single_run(&f);
    assert_eq!(read(&run)["status"], "failed");
    let kept = checkout_entries(&run);
    assert_eq!(kept.len(), 1);
    assert_eq!(linked_worktrees(&f.service).len(), 1);

    // Synthetic leftovers next to it: a succeeded run's checkout, a paused
    // run's checkout, and a checkouts directory whose receipt is gone.
    let runs = f.root.join(".knit/land-runs");
    let head = git(&f.service, ["rev-parse", "HEAD"]).trim().to_owned();
    let planted = |name: &str, status: Option<&str>| {
        let receipt = runs.join(format!("{name}.run.json"));
        if let Some(status) = status {
            write(
                &receipt,
                &json!({"schemaVersion":"0.2","kind":"KnitLandRun","id":name,"bundleId":"other",
                    "status":status,"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z",
                    "plan":{"sourceProjectId":"other"},"steps":[]}),
            );
        }
        let checkout = receipt.with_extension("checkouts").join("pinned");
        git(
            &f.service,
            [
                "worktree",
                "add",
                "--detach",
                checkout.to_str().unwrap(),
                &head,
            ],
        );
        checkout
    };
    let succeeded = planted("synthetic-succeeded", Some("succeeded"));
    let paused = planted("synthetic-paused", Some("paused"));
    let orphan = planted("synthetic-orphan", None);
    assert_eq!(linked_worktrees(&f.service).len(), 4);

    let doctor = String::from_utf8_lossy(&f.cmd(&["doctor"]).stdout).into_owned();
    assert!(doctor.contains("synthetic-succeeded.run.json"), "{doctor}");
    assert!(doctor.contains("synthetic-orphan.run.json"), "{doctor}");
    assert!(!doctor.contains("synthetic-paused.run.json"), "{doctor}");
    assert!(
        !doctor.contains(run.file_name().unwrap().to_str().unwrap()),
        "{doctor}"
    );

    // Clean removes only the finished runs' checkouts; the fresh failure and
    // the paused run can still resume and keep theirs.
    let cleaned = f.cmd(&["clean", "--land-runs"]);
    assert!(
        cleaned.status.success(),
        "{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(!succeeded.exists());
    assert!(!succeeded.parent().unwrap().exists());
    assert!(!orphan.parent().unwrap().exists());
    assert!(paused.exists());
    assert_eq!(checkout_entries(&run), kept);
    let remaining = linked_worktrees(&f.service);
    assert_eq!(remaining.len(), 2, "{remaining:?}");

    // Once the failure is older than the retention window it is a leftover
    // too, and clean (part of --all) removes it.
    let mut receipt = read(&run);
    receipt["updatedAt"] = json!("2026-01-01T00:00:00.000Z");
    write(&run, &receipt);
    let doctor = String::from_utf8_lossy(&f.cmd(&["doctor"]).stdout).into_owned();
    assert!(doctor.contains("failed more than 3 days ago"), "{doctor}");
    let cleaned = f.cmd(&["clean", "--land-runs"]);
    assert!(cleaned.status.success());
    assert!(!run.with_extension("checkouts").exists());
    assert_eq!(linked_worktrees(&f.service).len(), 1);

    // Resume recreates the pinned checkout from the receipt, succeeds, and
    // then removes it again.
    fs::write(&allow, "").unwrap();
    let resumed = f.cmd(&[
        "land",
        "resume",
        "--run",
        run.to_str().unwrap(),
        "--no-remote",
    ]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(read(&run)["status"], "succeeded");
    assert!(fs::read_to_string(&cwd).unwrap().contains(".run.checkouts"));
    assert!(!run.with_extension("checkouts").exists());
    assert_eq!(linked_worktrees(&f.service).len(), 1);
}

#[test]
fn a_new_run_of_the_bundle_removes_the_checkouts_of_the_failed_run_it_replaces() {
    let (f, _, _) = gated_checkout_fixture();
    let failed = f.cmd(&["land", "apply", "--plan", "plan.json", "--no-remote"]);
    assert!(!failed.status.success());
    let first = single_run(&f);
    assert_eq!(checkout_entries(&first).len(), 1);
    // A separate failing run of the same bundle supersedes the first.
    let again = f.cmd(&["land", "apply", "--plan", "plan.json", "--no-remote"]);
    assert!(!again.status.success());
    assert!(!first.with_extension("checkouts").exists());
    // The newer failure keeps its own checkout for debugging and resume.
    let second = fs::read_dir(f.root.join(".knit/land-runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with(".run.json") && *p != first)
        .unwrap();
    assert_eq!(read(&second)["status"], "failed");
    assert_eq!(checkout_entries(&second).len(), 1);
    assert_eq!(linked_worktrees(&f.service).len(), 1);
}

/// A project whose deployment declares what this machine lacks, next to a
/// step whose declaration is met. `marker` is written only if the
/// deployment actually runs, `notified` only if the other step does.
fn requirements_fixture() -> (Fixture, PathBuf, PathBuf) {
    let f = Fixture::new();
    let marker = f.root.join("deployed");
    let notified = f.root.join("notified");
    let script = "import pathlib,sys; pathlib.Path(sys.argv[1]).write_text('ran')";
    let mut p = read(&f.project);
    p["landing"] = json!({
        "merge": {"enabled": false},
        "onFailure": "stop",
        "deployments": [{
            "id": "release",
            "repoId": "service",
            "whenChanged": ["*"],
            "command": [python_executable(), "-c", script, marker],
            "requirements": {
                "programs": ["knit-missing-synthetic-program"],
                "files": ["$KNIT_ROOT/missing-deploy-key"],
                "env": ["KNIT_SYNTHETIC_UNSET_TOKEN"]
            },
            "verify": {"command": [python_executable(), "-c", "pass"]},
            "recovery": {"mode": "manual", "reason": "Synthetic deployment"}
        }],
        "steps": [{
            "id": "notify",
            "type": "run",
            "repoId": "service",
            "effect": "read_only",
            "recovery": {"mode": "none"},
            "command": [python_executable(), "-c", script, notified],
            "requirements": {"programs": ["git"], "files": ["$KNIT_ROOT/state"]}
        }]
    });
    write(&f.project, &p);
    (f, marker, notified)
}

fn text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn steps_this_machine_cannot_run_are_marked_and_apply_refuses_before_any_effect() {
    let (f, marker, notified) = requirements_fixture();
    let missing = "program knit-missing-synthetic-program is not on PATH; file $KNIT_ROOT/missing-deploy-key does not exist; environment variable KNIT_SYNTHETIC_UNSET_TOKEN is not set";

    let generated = f.cmd(&["land", "plan"]);
    assert!(generated.status.success(), "{}", text(&generated));
    let shown = String::from_utf8_lossy(&generated.stdout).to_string();
    for id in ["release", "release-verify"] {
        assert!(
            shown.contains(&format!("{id}: cannot run on this machine: {missing}")),
            "{shown}"
        );
    }
    assert!(!shown.contains("notify: cannot run"), "{shown}");
    assert!(shown.contains("Not runnable on this machine: release, release-verify. Take them out with `knit land remove release release-verify`, or run `knit land apply --skip-requirements` to start anyway."), "{shown}");

    // The declaration travels into the plan; this machine's check result and
    // paths do not.
    let path = f.root.join(".knit/land-plans/demo.land.json");
    let saved = fs::read_to_string(&path).unwrap();
    let plan: Value = serde_json::from_str(&saved).unwrap();
    let step = |id: &str| {
        plan["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(
        step("release")["requirements"]["files"],
        json!(["$KNIT_ROOT/missing-deploy-key"])
    );
    assert_eq!(
        step("release-verify")["requirements"],
        step("release")["requirements"]
    );
    assert!(!saved.contains(&f.root.join("missing-deploy-key").display().to_string()));
    assert!(!saved.contains("cannot run"), "{saved}");

    let show = f.cmd(&["land", "show", "--plan", path.to_str().unwrap()]);
    assert!(show.status.success(), "{}", text(&show));
    assert!(String::from_utf8_lossy(&show.stdout)
        .contains(&format!("release: cannot run on this machine: {missing}")));

    let preflight = f.cmd(&[
        "land",
        "preflight",
        "--plan",
        path.to_str().unwrap(),
        "--json",
    ]);
    assert!(!preflight.status.success(), "{}", text(&preflight));
    let report: Value = serde_json::from_slice(&preflight.stdout).unwrap();
    assert_eq!(report["structural"]["valid"], true, "{report}");
    assert_eq!(report["machine"]["valid"], false, "{report}");
    let expected_missing = json!({
        "programs": ["knit-missing-synthetic-program"],
        "files": ["$KNIT_ROOT/missing-deploy-key"],
        "env": ["KNIT_SYNTHETIC_UNSET_TOKEN"]
    });
    assert_eq!(
        report["machine"]["unrunnable"],
        json!([
            {"step": "release", "missing": expected_missing},
            {"step": "release-verify", "missing": expected_missing}
        ])
    );

    let before = fs::read(&f.bundle).unwrap();
    let refused = f.cmd(&["land", "apply", "--no-remote", "--keep-worktrees"]);
    assert!(!refused.status.success());
    let message = text(&refused);
    assert!(
        message.contains("Steps release, release-verify cannot run on this machine"),
        "{message}"
    );
    assert!(
        message.contains(&format!("release: {missing}")),
        "{message}"
    );
    assert!(
        message.contains("`knit land remove release release-verify`"),
        "{message}"
    );
    assert!(
        message.contains("`knit land apply --skip-requirements`"),
        "{message}"
    );
    assert!(!marker.exists() && !notified.exists());
    assert_eq!(fs::read(&f.bundle).unwrap(), before);
    assert!(!f.root.join(".knit/land-runs").exists());

    // A runner applying the exact plan refuses the same way.
    let artifact = f.cmd(&[
        "land",
        "apply",
        "--plan",
        path.to_str().unwrap(),
        "--from-artifact",
        f.bundle.to_str().unwrap(),
        "--project-file",
        f.project.to_str().unwrap(),
        "--repo-roots",
        "roots.json",
        "--run-out",
        "run.json",
        "--out",
        "out.json",
    ]);
    assert!(!artifact.status.success());
    assert!(
        text(&artifact).contains("cannot run on this machine"),
        "{}",
        text(&artifact)
    );
    assert!(!f.root.join("run.json").exists() && !marker.exists());

    // Taking the steps out is one way through; the met step still runs.
    let removed = f.cmd(&["land", "remove", "release", "release-verify"]);
    assert!(removed.status.success(), "{}", text(&removed));
    let shown = f.cmd(&["land"]);
    assert!(
        !text(&shown).contains("cannot run on this machine"),
        "{}",
        text(&shown)
    );
    let applied = f.cmd(&["land", "apply", "--no-remote", "--keep-worktrees"]);
    assert!(applied.status.success(), "{}", text(&applied));
    assert!(notified.exists());
    assert!(!marker.exists());
}

#[test]
fn skip_requirements_starts_a_plan_with_unmet_requirements() {
    let (f, marker, notified) = requirements_fixture();
    let generated = f.cmd(&["land", "plan"]);
    assert!(generated.status.success(), "{}", text(&generated));
    let applied = f.cmd(&[
        "land",
        "apply",
        "--skip-requirements",
        "--no-remote",
        "--keep-worktrees",
    ]);
    assert!(applied.status.success(), "{}", text(&applied));
    // The declaration is only checked: the command itself did not need it.
    assert!(marker.exists() && notified.exists());
}

/// Put a wrapper in front of the fake `gh` that records every merge call and
/// can fail one merge, or merge and then kill Knit before it records it, and
/// can hold or fail the required checks of a review.
#[cfg(unix)]
fn wrap_fake_gh_merges(fake_bin: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::rename(fake_bin.join("gh"), fake_bin.join("gh-real")).unwrap();
    let wrapper = fake_bin.join("gh");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
real="$(dirname "$0")/gh-real"
printf '%s %s\n' "$1" "$2" >> "$GH_FAKE_DIR/gh-calls.txt"
if [ "$1" = "pr" ] && [ "$2" = "merge" ]; then
  repo="${3#https://github.com/acme/}"
  repo="${repo%%/*}"
  printf '%s\n' "$repo" >> "$GH_FAKE_DIR/merge-calls.txt"
  if [ -f "$GH_FAKE_DIR/fail-merge-once-$repo" ]; then
    rm "$GH_FAKE_DIR/fail-merge-once-$repo"
    echo "GraphQL: Base branch was modified. Review and try the merge again." >&2
    exit 1
  fi
  if [ -f "$GH_FAKE_DIR/crash-after-merge-$repo" ]; then
    rm "$GH_FAKE_DIR/crash-after-merge-$repo"
    "$real" "$@" > /dev/null
    kill -9 "$PPID"
    exit 0
  fi
fi
# `<call>-fails-<repo>` holds how many more of those calls answer HTTP 502.
fail_counted() {
  count_file="$GH_FAKE_DIR/$1"
  [ -f "$count_file" ] || return 1
  left="$(cat "$count_file")"
  [ "$left" -gt 0 ] || return 1
  echo $((left - 1)) > "$count_file"
  echo "HTTP 502: Bad Gateway" >&2
  exit 1
}
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  repo="${3#https://github.com/acme/}"
  repo="${repo%%/*}"
  # With `view-barrier`, a repo's first view waits up to 10 s for another
  # repo's view to be reading too, and records in `first-views.txt` whether
  # one was.
  if [ -f "$GH_FAKE_DIR/view-barrier" ] && [ ! -f "$GH_FAKE_DIR/viewing-$repo" ]; then
    : > "$GH_FAKE_DIR/viewing-$repo"
    waited=0
    while [ "$(ls "$GH_FAKE_DIR" | grep -c '^viewing-')" -lt 2 ] && [ "$waited" -lt 200 ]; do
      sleep 0.05
      waited=$((waited + 1))
    done
    if [ "$waited" -lt 200 ]; then
      printf '%s overlapped\n' "$repo" >> "$GH_FAKE_DIR/first-views.txt"
    else
      printf '%s alone\n' "$repo" >> "$GH_FAKE_DIR/first-views.txt"
    fi
  fi
  fail_counted "view-fails-$repo"
fi
if [ "$1" = "pr" ] && [ "$2" = "checks" ]; then
  repo="${3#https://github.com/acme/}"
  repo="${repo%%/*}"
  if [ -f "$GH_FAKE_DIR/checks-pending-$repo" ]; then
    printf '[{"name":"build","state":"PENDING","bucket":"pending"}]\n'
    exit 0
  fi
fi
exec "$real" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A published two-repo bundle whose fake forge reports the real feature
/// heads and merges for real on the remotes.
#[cfg(unix)]
fn ready_two_repo_bundle(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let (workspace, fake_bin, fake_gh_dir) = publish_two_repo_bundle(root);
    for repo in read_bundle(&workspace)["repos"].as_array().unwrap() {
        let id = repo["id"].as_str().unwrap();
        fs::write(
            fake_gh_dir.join(format!("head-{id}")),
            repo["headSha"].as_str().unwrap(),
        )
        .unwrap();
        fs::write(
            fake_gh_dir.join(format!("clone-{id}")),
            root.join(format!("{id}-collaborator")).to_str().unwrap(),
        )
        .unwrap();
    }
    wrap_fake_gh_merges(&fake_bin);
    knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);
    (workspace, fake_bin, fake_gh_dir)
}

#[cfg(unix)]
fn merge_calls(fake_gh_dir: &Path, repo: &str) -> usize {
    fs::read_to_string(fake_gh_dir.join("merge-order.txt"))
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == repo)
        .count()
}

#[cfg(unix)]
fn run_files(workspace: &Path) -> Vec<PathBuf> {
    fs::read_dir(workspace.join(".knit/land-runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".run.json"))
        .collect()
}

#[test]
#[cfg(unix)]
fn a_review_merge_the_host_rejects_once_lands_on_resume() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    fs::write(fake_gh_dir.join("fail-merge-once-frontend"), "").unwrap();

    let failed = knit_fails_with_fake_gh(
        &workspace,
        ["land", "apply", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(failed.contains("Base branch was modified"), "{failed}");
    let run_path = run_files(&workspace).pop().unwrap();
    assert!(
        failed.contains(&format!(
            "Next: `knit --bundle venue-capacity land resume --run {}`",
            run_path.display()
        )),
        "{failed}"
    );
    let run = read(&run_path);
    let step = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "merge-frontend")
        .unwrap();
    assert_eq!(step["status"], "failed");
    assert_eq!(step["quiesced"], true);

    let resumed = knit_with_fake_gh(
        &workspace,
        ["land", "resume", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(resumed.contains("removed"), "{resumed}");
    assert_eq!(read_bundle(&workspace)["state"], "archived");
    assert_eq!(merge_calls(&fake_gh_dir, "frontend"), 1);
    assert_eq!(merge_calls(&fake_gh_dir, "backend"), 1);
    assert_eq!(read_bundle(&workspace)["state"], "archived");
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn a_landing_killed_after_the_host_merged_resumes_without_merging_twice() {
    use std::os::unix::process::ExitStatusExt;

    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    // Finish the backend's post-merge fetch before the frontend kills Knit.
    // A crash mid-spawn would correctly block takeover of the landing locks.
    let plan_path = workspace.join(".knit/land-plans/venue-capacity.land.json");
    let mut plan = read(&plan_path);
    plan["workflow"] = json!({"sequence": [{"step": "merge-backend"}, {"step": "merge-frontend"}]});
    write(&plan_path, &plan);
    fs::write(fake_gh_dir.join("crash-after-merge-frontend"), "").unwrap();

    let killed = knit_command_with_fake_gh(
        &workspace,
        ["land", "apply", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
        &[],
    )
    .output()
    .unwrap();
    assert_eq!(
        killed.status.signal(),
        Some(libc::SIGKILL),
        "{}",
        text(&killed)
    );
    let run_path = run_files(&workspace).pop().unwrap();
    let run = read(&run_path);
    let steps = run["steps"].as_array().unwrap();
    let backend = steps.iter().find(|s| s["id"] == "merge-backend").unwrap();
    assert_eq!(backend["status"], "succeeded", "{backend}");
    let step = steps.iter().find(|s| s["id"] == "merge-frontend").unwrap();
    assert_eq!(step["attribution"], "uncertain", "{step}");
    assert_eq!(step["quiesced"], false, "{step}");
    assert!(fake_gh_dir.join("merged-frontend").exists());
    let calls = fake_gh_dir.join("merge-calls.txt");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "backend\nfrontend\n");

    let resumed = knit_with_fake_gh(
        &workspace,
        ["land", "resume", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(resumed.contains("removed"), "{resumed}");
    assert_eq!(read_bundle(&workspace)["state"], "archived");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "backend\nfrontend\n");
    let step = read(&run_path)["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "merge-frontend")
        .cloned()
        .unwrap();
    assert_eq!(step["status"], "succeeded");
    assert_eq!(step["attribution"], "performed");
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn a_check_wait_that_timed_out_resumes_once_checks_pass() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    let plan_path = workspace.join(".knit/land-plans/venue-capacity.land.json");
    let mut plan = read(&plan_path);
    for step in plan["steps"].as_array_mut().unwrap() {
        if step["id"] == "merge-frontend" {
            step["timeoutSeconds"] = json!(1);
            step["intervalSeconds"] = json!(1);
        }
    }
    write(&plan_path, &plan);
    fs::write(fake_gh_dir.join("checks-pending-frontend"), "").unwrap();

    let failed = knit_fails_with_fake_gh(
        &workspace,
        ["land", "apply", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(failed.contains("timed out waiting for checks"), "{failed}");
    assert_eq!(merge_calls(&fake_gh_dir, "frontend"), 0);

    fs::remove_file(fake_gh_dir.join("checks-pending-frontend")).unwrap();
    let resumed = knit_with_fake_gh(
        &workspace,
        ["land", "resume", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(resumed.contains("removed"), "{resumed}");
    assert_eq!(read_bundle(&workspace)["state"], "archived");
    assert_eq!(merge_calls(&fake_gh_dir, "frontend"), 1);
    fs::remove_dir_all(root).unwrap();
}

/// Each forge call retries a 502 four times on its own, so `n` failed
/// readings take `4 * n` failing calls.
const FAILED_READING: usize = 4;
const QUICK_RETRIES: &[(&str, &str)] = &[
    ("KNIT_RETRY_BASE_MS", "0"),
    ("KNIT_LAND_WAIT_INTERVAL_MS", "20"),
    ("KNIT_MERGEABILITY_SETTLE_MS", "0"),
];

#[test]
#[cfg(unix)]
fn land_apply_wait_keeps_waiting_through_failed_readings() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    for repo in ["backend", "frontend"] {
        fs::write(fake_gh_dir.join(format!("ci-{repo}")), "pass\n").unwrap();
    }
    fs::write(
        fake_gh_dir.join("view-fails-backend"),
        (2 * FAILED_READING).to_string(),
    )
    .unwrap();

    let landed = knit_with_fake_gh_env(
        &workspace,
        ["land", "apply", "--no-remote", "--wait", "--timeout", "60s"],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        landed.contains("backend #101: could not be read (1 of 3 in a row)"),
        "{landed}"
    );
    assert!(landed.contains("Every review is ready"), "{landed}");
    assert_eq!(merge_calls(&fake_gh_dir, "backend"), 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn land_apply_wait_stops_after_three_failed_readings_in_a_row() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    for repo in ["backend", "frontend"] {
        fs::write(fake_gh_dir.join(format!("ci-{repo}")), "pass\n").unwrap();
    }
    fs::write(
        fake_gh_dir.join("view-fails-backend"),
        (3 * FAILED_READING).to_string(),
    )
    .unwrap();

    let failed = knit_fails_with_fake_gh_env(
        &workspace,
        ["land", "apply", "--no-remote", "--wait", "--timeout", "60s"],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        failed.contains("backend #101 could not be read 3 times in a row"),
        "{failed}"
    );
    assert!(failed.contains("HTTP 502"), "{failed}");
    assert_eq!(merge_calls(&fake_gh_dir, "backend"), 0);
    assert!(!workspace.join(".knit/land-runs").exists() || run_files(&workspace).is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn a_verbose_step_keeps_the_run_file_small_and_logs_all_its_output() {
    let f = Fixture::new();
    let mut project = read(&f.project);
    project["landing"]["merge"] = json!({"enabled": false});
    project["landing"]["steps"][0]["command"] = json!([
        python_executable(),
        "-c",
        "import sys\nsys.stdout.write('x' * 2000000 + 'END')"
    ]);
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan"]);
    assert!(generated.status.success());
    let applied = f.cmd(&["land", "apply", "--keep-worktrees", "--no-remote"]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let run = single_run(&f);
    let size = fs::metadata(&run).unwrap().len();
    assert!(size < 100_000, "run file is {size} bytes");
    let step = &read(&run)["steps"][0];
    assert!(step["stdout"].as_str().unwrap().ends_with("xxxEND"));
    let attempt = step["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["phase"] == "forward")
        .unwrap()
        .clone();
    assert!(attempt.get("stdout").is_none(), "{attempt}");
    let log = run
        .parent()
        .unwrap()
        .join(attempt["logs"]["stdout"].as_str().unwrap());
    assert_eq!(fs::metadata(&log).unwrap().len(), 2_000_003);
}

#[test]
#[cfg(unix)]
fn the_preflight_reads_reviews_in_parallel() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    fs::write(fake_gh_dir.join("view-barrier"), "").unwrap();
    let landed = knit_with_fake_gh(
        &workspace,
        ["land", "apply", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(landed.contains("removed"), "{landed}");
    let first_views = fs::read_to_string(fake_gh_dir.join("first-views.txt")).unwrap();
    let mut first_views: Vec<&str> = first_views.lines().collect();
    first_views.sort();
    assert_eq!(
        first_views,
        ["backend overlapped", "frontend overlapped"],
        "{landed}"
    );
    fs::remove_dir_all(root).unwrap();
}

/// A deployment that kills Knit while it runs: the run is left exactly as
/// the crashed process wrote it, with the step uncertain and unquiesced.
#[cfg(unix)]
fn crashed_deploy_fixture(project_id: Option<&str>) -> (Fixture, PathBuf) {
    let f = match project_id {
        Some(id) => Fixture::with_project(unique_temp_dir(), id),
        None => Fixture::new(),
    };
    let marker = f.root.join("crashed-once");
    let counter = f.root.join("deploy-count");
    let mut project = read(&f.project);
    project["landing"]["onFailure"] = json!("stop");
    project["landing"]["merge"] = json!({"enabled": false});
    project["landing"]["steps"][0]["env"]["MARKER"] = json!(marker);
    project["landing"]["steps"][0]["env"]["COUNTER"] = json!(counter);
    project["landing"]["steps"][0]["command"] = json!([python_executable(), "-c",
        "import os,pathlib,signal\nc=pathlib.Path(os.environ['COUNTER'])\nc.write_text(c.read_text()+'x' if c.exists() else 'x')\npathlib.Path(os.environ['STATE']).write_text('new')\nm=pathlib.Path(os.environ['MARKER'])\nif not m.exists():\n m.write_text('x')\n os.kill(os.getppid(),signal.SIGKILL)"]);
    write(&f.project, &project);
    let generated = f.cmd(&["land", "plan"]);
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let killed = f.cmd(&["land", "apply", "--keep-worktrees", "--no-remote"]);
    assert!(!killed.status.success());
    let run = single_run(&f);
    let step = &read(&run)["steps"][0];
    assert_eq!(step["attribution"], "uncertain", "{step}");
    assert_eq!(step["quiesced"], false, "{step}");
    (f, run)
}

#[test]
#[cfg(unix)]
fn recover_changes_nothing_while_a_step_cannot_be_decided() {
    let (f, run) = crashed_deploy_fixture(None);
    let run_arg = run.to_str().unwrap();
    let preview = f.cmd(&["land", "recover", "--run", run_arg]);
    assert!(preview.status.success());
    let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(preview["recovery"]["automatic"], false, "{preview}");
    assert!(preview["recovery"]["manualSteps"]
        .as_array()
        .unwrap()
        .contains(&json!("deploy")));
    assert!(preview["recovery"]["needsDecision"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("--mark deploy=applied"));

    let before = fs::read(&run).unwrap();
    let refused = f.cmd(&["land", "recover", "--run", run_arg, "--apply"]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success());
    assert!(stderr.contains("Recovery did not start"), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "knit --bundle demo land resume --run {run_arg} --mark deploy=absent"
        )),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(f.root.join("state")).unwrap(), "new");
    let after = read(&run);
    assert!(after.get("recoveryStartedAt").is_none());
    assert_eq!(
        after["steps"],
        serde_json::from_slice::<Value>(&before).unwrap()["steps"]
    );
}

#[test]
#[cfg(unix)]
fn mark_absent_reruns_the_step_and_mark_applied_does_not() {
    for (answer, runs) in [("absent", "xx"), ("applied", "x")] {
        let (f, run) = crashed_deploy_fixture(None);
        let run_arg = run.to_str().unwrap();
        let refused = f.cmd(&["land", "resume", "--run", run_arg, "--no-remote"]);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success());
        assert!(stderr.contains("--mark deploy=applied"), "{stderr}");
        let marked = f.cmd(&[
            "land",
            "resume",
            "--run",
            run_arg,
            "--mark",
            &format!("deploy={answer}"),
            "--keep-worktrees",
            "--no-remote",
        ]);
        assert!(
            marked.status.success(),
            "{answer}: {}",
            String::from_utf8_lossy(&marked.stderr)
        );
        assert_eq!(
            fs::read_to_string(f.root.join("deploy-count")).unwrap(),
            runs,
            "{answer}"
        );
        let step = &read(&run)["steps"][0];
        assert_eq!(step["status"], "succeeded");
        assert_eq!(step["operatorMark"]["state"], answer);
        assert!(step["operatorMark"]["at"].is_string());
    }
}

#[test]
#[cfg(unix)]
fn a_deployment_that_exits_non_zero_runs_again_on_resume() {
    let f = Fixture::new();
    let marker = f.root.join("failed-once");
    let mut project = read(&f.project);
    project["landing"]["onFailure"] = json!("stop");
    project["landing"]["merge"] = json!({"enabled": false});
    project["landing"]["steps"][0]["env"]["MARKER"] = json!(marker);
    project["landing"]["steps"][0]["command"] = json!([python_executable(), "-c",
        "import os,pathlib,sys\npathlib.Path(os.environ['STATE']).write_text('new')\nm=pathlib.Path(os.environ['MARKER'])\nif not m.exists():\n m.write_text('x')\n sys.exit(3)"]);
    write(&f.project, &project);
    assert!(f.cmd(&["land", "plan"]).status.success());
    let failed = f.cmd(&["land", "apply", "--keep-worktrees", "--no-remote"]);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success());
    let run = single_run(&f);
    assert!(
        stderr.trim_end().ends_with(&format!(
            "Next: `knit --bundle demo land resume --run {}` continues this landing.",
            run.display()
        )),
        "{stderr}"
    );
    let resumed = f.cmd(&["land", "resume", "--keep-worktrees", "--no-remote"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let step = &read(&run)["steps"][0];
    assert_eq!(step["status"], "succeeded");
    let forward = step["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["phase"] == "forward")
        .count();
    assert_eq!(forward, 2);
}

#[test]
#[cfg(unix)]
fn an_unresolved_run_in_one_workspace_does_not_block_another() {
    let (a, run) = crashed_deploy_fixture(Some("shared-project"));
    let b = Fixture::with_project(unique_temp_dir(), "shared-project");
    let mut project = read(&b.project);
    project["landing"]["onFailure"] = json!("stop");
    project["landing"]["merge"] = json!({"enabled": false});
    project["landing"]["steps"][0]["command"] = json!([python_executable(), "-c", "pass"]);
    write(&b.project, &project);
    let home = a.root.join("home");
    let in_b = |args: &[&str]| b.command(args).env("KNIT_HOME", &home).output().unwrap();
    assert!(in_b(&["land", "plan"]).status.success());
    let landed = in_b(&["land", "apply", "--keep-worktrees", "--no-remote"]);
    assert!(
        landed.status.success(),
        "{}",
        String::from_utf8_lossy(&landed.stderr)
    );

    // A second landing of the same project in workspace A is still refused,
    // and the refusal names the run and how to decide it.
    let again = a.cmd(&["land", "apply", "--keep-worktrees", "--no-remote"]);
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(!again.status.success());
    assert!(stderr.contains(run.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("--mark deploy=applied"), "{stderr}");
}

/// One more commit on the bundle after `knit land`, pushed and published.
#[cfg(unix)]
fn commit_after_planning(workspace: &Path, fake_gh_dir: &Path) {
    let checkout = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&checkout.join("app.txt"), "fix after planning");
    knit(workspace, ["commit", "--all", "-m", "Fix after planning"]);
    git(&checkout, ["push", "origin", "HEAD"]);
    for repo in read_bundle(workspace)["repos"].as_array().unwrap() {
        let id = repo["id"].as_str().unwrap();
        fs::write(
            fake_gh_dir.join(format!("head-{id}")),
            repo["headSha"].as_str().unwrap(),
        )
        .unwrap();
        fs::write(fake_gh_dir.join(format!("ci-{id}")), "pass\n").unwrap();
    }
}

#[test]
#[cfg(unix)]
fn a_commit_after_planning_regenerates_the_untouched_default_plan_on_apply() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    commit_after_planning(&workspace, &fake_gh_dir);

    let landed = knit_with_fake_gh_env(
        &workspace,
        ["land", "apply", "--no-remote", "--wait", "--timeout", "60s"],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        landed.contains("The bundle changed after the landing plan was made"),
        "{landed}"
    );
    assert!(landed.contains("Every review is ready"), "{landed}");
    assert_eq!(merge_calls(&fake_gh_dir, "backend"), 1);
    assert_eq!(merge_calls(&fake_gh_dir, "frontend"), 1);
    assert_eq!(read_bundle(&workspace)["state"], "archived");
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn an_edited_plan_made_before_the_latest_commit_is_refused_before_waiting() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    let plan_path = workspace.join(".knit/land-plans/venue-capacity.land.json");
    let mut plan = read(&plan_path);
    plan["maxParallel"] = json!(1);
    write(&plan_path, &plan);
    commit_after_planning(&workspace, &fake_gh_dir);
    let _ = fs::remove_file(fake_gh_dir.join("gh-calls.txt"));

    let failed = knit_fails_with_fake_gh_env(
        &workspace,
        ["land", "apply", "--no-remote", "--wait", "--timeout", "60s"],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        failed.contains(&format!(
            "The landing plan {} was made before the bundle's latest commits and has edits Knit will not overwrite",
            plan_path.display()
        )),
        "{failed}"
    );
    assert!(
        failed.contains(
            "Next: regenerate it with `knit --bundle venue-capacity land plan --force`, inspect it, and make the edits again."
        ),
        "{failed}"
    );
    assert!(!failed.contains("Waiting"), "{failed}");
    assert!(!failed.contains("same command again"), "{failed}");
    assert!(
        !fake_gh_dir.join("gh-calls.txt").exists(),
        "the forge was asked: {}",
        fs::read_to_string(fake_gh_dir.join("gh-calls.txt")).unwrap_or_default()
    );
    assert_eq!(read(&plan_path), plan);
    assert_eq!(merge_calls(&fake_gh_dir, "backend"), 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn knit_land_regenerates_an_untouched_stale_plan_and_warns_about_an_edited_one() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    let plan_path = workspace.join(".knit/land-plans/venue-capacity.land.json");
    commit_after_planning(&workspace, &fake_gh_dir);

    let shown = knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);
    assert!(
        shown
            .contains("The bundle changed after the landing plan was made, so Knit regenerated it"),
        "{shown}"
    );
    knit_with_fake_gh(&workspace, ["land", "validate"], &fake_bin, &fake_gh_dir);

    let mut plan = read(&plan_path);
    plan["maxParallel"] = json!(1);
    write(&plan_path, &plan);
    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"),
        "another fix",
    );
    knit(&workspace, ["commit", "--all", "-m", "Another fix"]);

    let shown = knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);
    assert!(
        shown.contains("this plan was made before the bundle's latest commits and has edits Knit will not overwrite, so it cannot be applied. Regenerate it with `knit --bundle venue-capacity land plan --force` and make the edits again."),
        "{shown}"
    );
    assert_eq!(read(&plan_path), plan);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn an_explicit_stale_plan_is_never_regenerated_and_names_the_command_that_fixes_it() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    let default_path = workspace.join(".knit/land-plans/venue-capacity.land.json");
    let copy = workspace.join("reviewed.land.json");
    fs::copy(&default_path, &copy).unwrap();
    commit_after_planning(&workspace, &fake_gh_dir);
    let _ = fs::remove_file(fake_gh_dir.join("gh-calls.txt"));

    let failed = knit_fails_with_fake_gh_env(
        &workspace,
        [
            "land",
            "apply",
            "--no-remote",
            "--wait",
            "--plan",
            copy.to_str().unwrap(),
        ],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        failed.contains(&format!(
            "The landing plan {} was made before the bundle's latest commits.",
            copy.display()
        )),
        "{failed}"
    );
    assert!(
        failed.contains(&format!(
            "Next: regenerate it with `knit --bundle venue-capacity land plan --force --out {}` and inspect it; edits made to the old plan must be made again.",
            copy.display()
        )),
        "{failed}"
    );
    assert!(!failed.contains("Waiting"), "{failed}");
    assert!(!fake_gh_dir.join("gh-calls.txt").exists());

    // An artifact run refuses it with the same advice, as sentences rather
    // than a JSON array, and without the advice to repeat the command.
    let artifact = workspace.join(".knit/bundles/venue-capacity.bundle.json");
    let run_out = workspace.join("artifact.run.json");
    let out = workspace.join("artifact.bundle.json");
    let failed = knit_fails_with_fake_gh_env(
        &workspace,
        [
            "land",
            "apply",
            "--from-artifact",
            artifact.to_str().unwrap(),
            "--plan",
            copy.to_str().unwrap(),
            "--run-out",
            run_out.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        failed.contains(&format!(
            "Next: regenerate it with `knit land plan --from-artifact {} --out {} --force` and inspect it",
            artifact.display(),
            copy.display()
        )),
        "{failed}"
    );
    assert!(!failed.contains("[\""), "{failed}");
    assert!(!failed.contains("same command again"), "{failed}");
    assert_eq!(merge_calls(&fake_gh_dir, "backend"), 0);
    fs::remove_dir_all(root).unwrap();
}

/// A one-repository bundle of a workspace project, published and planned,
/// with every review ready to merge.
#[cfg(unix)]
fn ready_project_bundle(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let project_path = workspace.join(".knit/projects/demo.project.json");
    let mut project = read(&project_path);
    project["landing"] = json!({ "provider": "github" });
    write(&project_path, &project);
    knit(&workspace, ["bundle", "venue capacity"]);
    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/backend/app.txt"),
        "backend land",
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
    for repo in read_bundle(&workspace)["repos"].as_array().unwrap() {
        let id = repo["id"].as_str().unwrap();
        fs::write(
            fake_gh_dir.join(format!("head-{id}")),
            repo["headSha"].as_str().unwrap(),
        )
        .unwrap();
        fs::write(fake_gh_dir.join(format!("ci-{id}")), "pass\n").unwrap();
        fs::write(
            fake_gh_dir.join(format!("clone-{id}")),
            root.join(format!("{id}-collaborator")).to_str().unwrap(),
        )
        .unwrap();
    }
    wrap_fake_gh_merges(&fake_bin);
    knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);
    (workspace, fake_bin, fake_gh_dir)
}

/// The project's landing configuration changes after `knit land`.
#[cfg(unix)]
fn change_project_after_planning(workspace: &Path) {
    let project_path = workspace.join(".knit/projects/demo.project.json");
    let mut project = read(&project_path);
    project["landing"]["maxParallel"] = json!(3);
    write(&project_path, &project);
}

#[test]
#[cfg(unix)]
fn a_project_change_after_planning_regenerates_the_untouched_default_plan_on_apply() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_project_bundle(&root);
    change_project_after_planning(&workspace);

    let landed = knit_with_fake_gh_env(
        &workspace,
        ["land", "apply", "--no-remote", "--wait", "--timeout", "60s"],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        landed.contains("The project's landing configuration or repositories changed after the landing plan was made, so Knit regenerated it"),
        "{landed}"
    );
    assert_eq!(merge_calls(&fake_gh_dir, "backend"), 1);
    assert_eq!(read_bundle(&workspace)["state"], "archived");
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn an_edited_plan_made_before_a_project_change_is_refused_before_waiting() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_project_bundle(&root);
    let plan_path = workspace.join(".knit/land-plans/venue-capacity.land.json");
    let mut plan = read(&plan_path);
    plan["maxParallel"] = json!(1);
    write(&plan_path, &plan);
    change_project_after_planning(&workspace);
    let _ = fs::remove_file(fake_gh_dir.join("gh-calls.txt"));

    let failed = knit_fails_with_fake_gh_env(
        &workspace,
        ["land", "apply", "--no-remote", "--wait", "--timeout", "60s"],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        failed.contains(&format!(
            "The landing plan {} was made before the project's landing configuration or repositories changed and has edits Knit will not overwrite, so nothing was landed.",
            plan_path.display()
        )),
        "{failed}"
    );
    assert!(
        failed.contains(
            "Next: regenerate it with `knit --bundle venue-capacity land plan --force`, inspect it, and make the edits again."
        ),
        "{failed}"
    );
    assert!(!failed.contains("Waiting"), "{failed}");
    assert!(!fake_gh_dir.join("gh-calls.txt").exists());
    assert_eq!(read(&plan_path), plan);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn a_plain_git_commit_is_refused_before_waiting_with_the_commands_in_order() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = ready_two_repo_bundle(&root);
    let checkout = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&checkout.join("app.txt"), "committed without knit");
    git(
        &checkout,
        ["commit", "-q", "--all", "-m", "Committed without knit"],
    );
    let _ = fs::remove_file(fake_gh_dir.join("gh-calls.txt"));

    let failed = knit_fails_with_fake_gh_env(
        &workspace,
        ["land", "apply", "--no-remote", "--wait", "--timeout", "60s"],
        &fake_bin,
        &fake_gh_dir,
        QUICK_RETRIES,
    );
    assert!(
        failed.contains("backend has commits Knit has not recorded, so the landing plan does not describe them and nothing was landed."),
        "{failed}"
    );
    assert!(
        failed.contains("Next: run, in this order, `knit --bundle venue-capacity sync` to record them, `knit --bundle venue-capacity push` to put them on the reviews, and `knit --bundle venue-capacity land plan --force` to make a plan that includes them; then apply again."),
        "{failed}"
    );
    assert!(!failed.contains("Waiting"), "{failed}");
    assert!(!fake_gh_dir.join("gh-calls.txt").exists());
    assert_eq!(merge_calls(&fake_gh_dir, "backend"), 0);
    fs::remove_dir_all(root).unwrap();
}
