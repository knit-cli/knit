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

use super::runtime::{ArtifactApply, RunFlags};
use super::{command, generate, graph::*, journal, merge, recover, runtime};
use serde_json::{json, Value};
use std::{fs, path::PathBuf};
struct Fixture {
    dir: PathBuf,
    bundle: Value,
    plan: Value,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(journal::unique_id("landing-fixture"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(dir.join(".knit")).unwrap();
        journal::durable(
            &dir.join(".knit/config.json"),
            &json!({"schemaVersion":"0.1","kind":"KnitConfig","activeBundle":"synthetic"}),
        )
        .unwrap();
        let mut bundle = serde_json::to_value(crate::model::ChangeGroup::new(
            "synthetic".into(),
            "Synthetic deployment".into(),
            crate::time::now_iso(),
        ))
        .unwrap();
        bundle["repos"] = json!([{"id":"service","path":"portable","baseBranch":"main","remote":null,"featureBranch":null,"worktreePath":null}]);
        let plan = json!({"schemaVersion":"0.2","kind":"KnitLandPlan","id":"synthetic-plan","bundleId":"synthetic","provider":"github","sourceProjectId":dir.file_name().unwrap().to_str().unwrap(),"bundleFingerprint":bundle_fingerprint(&bundle),"projectFingerprint":project_fingerprint(&Value::Null),"terminal":false,"onFailure":"recover","maxParallel":2,"steps":[]});
        Self { dir, bundle, plan }
    }
    fn files(&self) {
        for (name, v) in [
            ("bundle.json", &self.bundle),
            ("plan.json", &self.plan),
            ("roots.json", &json!({"service":self.dir})),
        ] {
            journal::durable(&self.dir.join(name), v).unwrap();
        }
    }
    fn apply(&self, resume: bool) -> anyhow::Result<()> {
        self.files();
        runtime::apply(ArtifactApply {
            plan: &self.dir.join("plan.json"),
            artifact: &self.dir.join("bundle.json"),
            project_file: None,
            roots_file: Some(&self.dir.join("roots.json")),
            run_out: &self.dir.join("run.json"),
            out: &self.dir.join("out.json"),
            resume,
            expected_plan_hash: None,
            flags: RunFlags::default(),
        })
    }
    fn run(&self) -> Value {
        crate::store::read_json(&self.dir.join("run.json")).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn python(code: &str) -> Value {
    json!({"command":[python_executable(),"-c",code],"timeoutSeconds":10})
}
fn deploy(id: &str, code: &str) -> Value {
    let mut s = python(code);
    s["id"] = json!(id);
    s["type"] = json!("deploy");
    s["repoId"] = json!("service");
    s["effect"] = json!("deployment");
    let mut recovery=python("import os,json,pathlib; c=json.loads(os.environ['KNIT_LAND_CAPTURE']); pathlib.Path('state').write_text(c['version'])");
    recovery["mode"] = json!("command");
    recovery["idempotent"] = json!(true);
    recovery["capture"] = python(
        "import json,pathlib; print(json.dumps({'version':pathlib.Path('state').read_text()}))",
    );
    recovery["verify"]=python("import os,json,pathlib; assert pathlib.Path('state').read_text()==json.loads(os.environ['KNIT_LAND_CAPTURE'])['version']");
    s["recovery"] = recovery;
    s
}
#[test]
fn partially_applied_failed_command_restores_real_state_and_blocks_resume() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "previous").unwrap();
    f.plan["steps"] = json!([deploy(
        "deploy",
        "import pathlib; pathlib.Path('state').write_text('broken'); raise SystemExit(7)"
    )]);
    assert!(f.apply(false).is_err());
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "previous");
    let run = f.run();
    assert_eq!(run["status"], "failed");
    assert_eq!(run["serviceStatus"], "restored");
    assert_eq!(run["steps"][0]["attribution"], "uncertain");
    assert_eq!(run["steps"][0]["capture"]["version"], "previous");
    assert!(f.dir.join("out.json").exists());
    assert!(f
        .apply(true)
        .unwrap_err()
        .to_string()
        .contains("recovery has started"));
}
#[test]
fn recovery_retry_preserves_capture_and_skips_finished_restorations() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    fs::write(f.dir.join("block"), "yes").unwrap();
    let mut a = deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('bad'); raise SystemExit(2)",
    );
    a["recovery"]["command"]=json!([python_executable(),"-c","import pathlib,os,json; assert not pathlib.Path('block').exists(); pathlib.Path('state').write_text(json.loads(os.environ['KNIT_LAND_CAPTURE'])['version'])"]);
    f.plan["steps"] = json!([a]);
    assert!(f.apply(false).is_err());
    assert_eq!(f.run()["recoveryStatus"], "failed");
    fs::remove_file(f.dir.join("block")).unwrap();
    recover::recover(
        Some(&f.dir.join("plan.json")),
        &f.dir.join("run.json"),
        Some(&f.dir.join("bundle.json")),
        Some(&f.dir.join("roots.json")),
        None,
        Some(&f.dir.join("out.json")),
        true,
        false,
    )
    .unwrap();
    let count = f.run()["steps"][0]["attempts"].as_array().unwrap().len();
    recover::recover(
        Some(&f.dir.join("plan.json")),
        &f.dir.join("run.json"),
        Some(&f.dir.join("bundle.json")),
        Some(&f.dir.join("roots.json")),
        None,
        Some(&f.dir.join("out.json")),
        true,
        false,
    )
    .unwrap();
    assert_eq!(
        f.run()["steps"][0]["attempts"].as_array().unwrap().len(),
        count
    );
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "old");
}
#[test]
fn workflow_is_authoritative_and_retains_required_outputs() {
    let mut f = Fixture::new();
    let a =
        json!({"id":"a","type":"run","repoId":"service","effect":"read_only","command":["true"]});
    let mut b = a.clone();
    b["id"] = json!("b");
    b["requires"] = json!(["a"]);
    f.plan["steps"] = json!([a, b]);
    f.plan["workflow"] = json!({"sequence":[{"step":"a"},{"step":"b"}]});
    assert_eq!(compile(&f.plan).unwrap().1, vec![vec!["a"], vec!["b"]]);
    f.plan["workflow"] = json!({"sequence":[{"step":"b"},{"step":"a"}]});
    assert!(compile(&f.plan).is_err());
    f.plan["workflow"] = json!({"parallel":[{"step":"a"},{"step":"a"}]});
    assert!(compile(&f.plan).is_err());
}
#[test]
fn portable_fingerprints_ignore_localization_but_detect_recipe_and_head_changes() {
    let f = Fixture::new();
    let mut localized = f.bundle.clone();
    localized["repos"][0]["path"] = json!("/different/runner");
    localized["repos"][0]["worktreePath"] = json!("elsewhere");
    localized["updatedAt"] = json!("later");
    assert_eq!(
        bundle_fingerprint(&f.bundle),
        bundle_fingerprint(&localized)
    );
    localized["repos"][0]["headSha"] = json!("changed");
    assert_ne!(
        bundle_fingerprint(&f.bundle),
        bundle_fingerprint(&localized)
    );
    let p = json!({"id":"synthetic","landing":{"deployments":[]},"repos":[]});
    let mut changed = p.clone();
    changed["landing"]["steps"] = json!([]);
    assert_ne!(project_fingerprint(&p), project_fingerprint(&changed));
}
#[test]
fn a_project_with_repositories_the_plan_never_saw_does_not_make_the_plan_stale() {
    let mut f = Fixture::new();
    let project = json!({"id":"synthetic","landing":{"deployments":[]},"repos":[{"id":"service","baseBranch":"main"},{"id":"docs","baseBranch":"main"}]});
    f.plan["onFailure"] = json!("stop");
    f.plan["steps"] = json!([{"id":"build","type":"run","repoId":"service","command":["true"],"effect":"read_only","recovery":{"mode":"none"}}]);
    f.plan["recipeRepos"] = json!(["service", "docs"]);
    f.plan["projectFingerprint"] = json!(project_fingerprint(&project));
    f.plan["projectShape"] = project_shape(&project);

    let mut wider = project.clone();
    wider["repos"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"elsewhere","baseBranch":"main"}));
    let result = validation(&f.plan, Some(&f.bundle), Some(&wider));
    assert_eq!(result["valid"], true, "{result}");

    wider["repos"].as_array_mut().unwrap().remove(1);
    let result = validation(&f.plan, Some(&f.bundle), Some(&wider));
    assert_eq!(result["valid"], false, "{result}");
    let errors = result["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{result}");
    let error = errors[0].as_str().unwrap();
    assert!(
        error.starts_with("stale project fingerprint: repository `docs` is in the plan but not in the project. Next, either take the sync remote's project with `knit pull` and regenerate the plan with `knit --bundle synthetic land plan --force`, make the sync remote's project match yours with `knit project push synthetic`, or land without the sync remote with `knit --bundle synthetic land apply --no-remote`."),
        "{error}"
    );
    assert!(!error.contains("elsewhere"), "{error}");
    let local = invalid_plan(&result, None, Some("knit land plan --force")).to_string();
    assert_eq!(
        local,
        "The generated landing plan was made before the project's landing configuration or repositories changed: repository `docs` is in the plan but not in the project.\nNext: regenerate it with `knit land plan --force` and inspect it; edits made to the old plan must be made again."
    );
}
#[test]
fn a_stale_project_fingerprint_names_a_changed_base_branch_and_landing_key() {
    let mut f = Fixture::new();
    let project = json!({"id":"synthetic","landing":{"deployments":[],"maxParallel":2},"repos":[{"id":"service","baseBranch":"main"}]});
    f.plan["onFailure"] = json!("stop");
    f.plan["steps"] = json!([{"id":"build","type":"run","repoId":"service","command":["true"],"effect":"read_only","recovery":{"mode":"none"}}]);
    f.plan["recipeRepos"] = json!(["service"]);
    f.plan["projectFingerprint"] = json!(project_fingerprint(&project));
    f.plan["projectShape"] = project_shape(&project);

    let mut changed = project.clone();
    changed["repos"][0]["baseBranch"] = json!("stable");
    changed["landing"]["maxParallel"] = json!(1);
    let result = validation(&f.plan, Some(&f.bundle), Some(&changed));
    assert_eq!(result["valid"], false, "{result}");
    let error = result["errors"][0].as_str().unwrap();
    assert!(
        error.starts_with("stale project fingerprint: repository `service` has base branch `stable` in the project and `main` in the plan; landing `maxParallel` differs between the project and the plan. Next, either take the sync remote's project with `knit project set-base service stable`, then `knit sync pull --plans` and regenerate the plan"),
        "{error}"
    );
    assert!(error.contains("`knit project push synthetic`"), "{error}");
    assert!(error.contains("--no-remote"), "{error}");
    assert!(!error.contains('\n'), "{error}");
}
#[test]
fn immutable_resume_checks_commands_even_with_same_step_ids() {
    let mut f = Fixture::new();
    let mut s = python("pass");
    s["id"] = json!("build");
    s["repoId"] = json!("service");
    s["type"] = json!("run");
    s["effect"] = json!("read_only");
    f.plan["steps"] = json!([s]);
    f.apply(false).unwrap();
    f.plan["steps"][0]["command"] = json!(["false"]);
    assert!(f
        .apply(true)
        .unwrap_err()
        .to_string()
        .contains("immutable plan"));
}
#[test]
fn missing_restore_tool_refuses_before_deployment() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    let mut s = deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('new')",
    );
    s["recovery"]["command"] = json!(["knit-missing-synthetic-tool"]);
    f.plan["steps"] = json!([s]);
    assert!(f.apply(false).is_err());
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "old");
}
#[test]
fn project_recipe_roundtrip_preserves_extensions() {
    let raw = json!({"deployments":[{"id":"release","repoId":"service","command":["true"],"cache":"unchanged","build":{"command":["true"]},"verify":{"command":["true"]},"recovery":{"mode":"manual","reason":"External approval"},"customMetadata":{"key":"value"}}],"steps":[{"id":"extra","command":["true"],"cache":"unchanged"}],"maxParallel":2,"onFailure":"recover"});
    let typed: crate::model::ProjectLandingPlan = serde_json::from_value(raw.clone()).unwrap();
    let after = serde_json::to_value(typed).unwrap();
    for key in ["steps", "maxParallel", "onFailure"] {
        assert_eq!(raw[key], after[key]);
    }
    for key in ["build", "verify", "recovery", "customMetadata", "cache"] {
        assert_eq!(raw["deployments"][0][key], after["deployments"][0][key]);
    }
}

#[test]
fn unchanged_command_reuses_latest_successful_receipt() {
    let mut f = Fixture::new();
    sim_repo(&f.dir);
    let revision = sim_git(&f.dir, &["rev-parse", "HEAD"]);
    f.bundle["repos"][0]["headSha"] = json!(revision.clone());
    f.plan["bundleHeads"] = json!({"service":revision});
    f.plan["bundleFingerprint"] = json!(bundle_fingerprint(&f.bundle));
    f.plan["lane"] = json!("staging");
    let mut step = python("import pathlib,os; p=pathlib.Path(os.environ['COUNTER']); p.write_text(str(int(p.read_text())+1 if p.exists() else 1))");
    step["id"] = json!("prepare");
    step["type"] = json!("run");
    step["repoId"] = json!("service");
    step["effect"] = json!("read_only");
    step["cache"] = json!("unchanged");
    step["env"] = json!({"COUNTER":f.dir.join("count")});
    f.plan["steps"] = json!([step]);
    f.files();
    let runs = f.dir.join(".knit/land-runs");
    fs::create_dir_all(&runs).unwrap();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("first.run.json"),
        out: &f.dir.join("first-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    let first: Value = crate::store::read_json(&runs.join("first.run.json")).unwrap();
    // A finished run keeps only its receipt; reuse must not need its checkouts.
    assert!(!runs.join("first.run.checkouts").exists());
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("second.run.json"),
        out: &f.dir.join("second-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    let second: Value = crate::store::read_json(&runs.join("second.run.json")).unwrap();
    let run_schema: Value =
        serde_json::from_str(include_str!("../../../../schemas/land-run.schema.json")).unwrap();
    assert!(jsonschema::validator_for(&run_schema)
        .unwrap()
        .is_valid(&second));
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "1");
    assert_eq!(second["steps"][0]["attribution"], "already_satisfied");
    assert_eq!(second["steps"][0]["output"]["reused"]["runId"], first["id"]);
    assert_eq!(second["steps"][0]["output"]["reused"]["stepId"], "prepare");
    assert_eq!(
        second["steps"][0]["output"]["reused"]["finishedAt"],
        first["steps"][0]["finishedAt"]
    );
    assert_eq!(
        second["steps"][0]["output"]["reused"]["fingerprint"],
        first["steps"][0]["fingerprint"]
    );
    assert_eq!(
        second["steps"][0]["output"]["reused"]
            .as_object()
            .unwrap()
            .len(),
        4
    );
    assert!(second["steps"][0]["startedAt"].is_string());
    assert!(second["steps"][0]["finishedAt"].is_string());
    assert_eq!(
        second["steps"][0]["sourceRevisions"],
        first["steps"][0]["sourceRevisions"]
    );
    assert_eq!(second["steps"][0]["quiesced"], true);
    assert_eq!(
        second["steps"][0]["fingerprint"],
        first["steps"][0]["fingerprint"]
    );
    assert_eq!(
        second["steps"][0]["environmentKey"],
        first["steps"][0]["environmentKey"]
    );
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("third.run.json"),
        out: &f.dir.join("third-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    let third: Value = crate::store::read_json(&runs.join("third.run.json")).unwrap();
    assert_eq!(third["steps"][0]["output"]["reused"]["runId"], second["id"]);
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "1");
    let mut failed = third.clone();
    failed["id"] = json!("synthetic-later-run");
    failed["status"] = json!("failed");
    failed["steps"][0]["status"] = json!("failed");
    failed["steps"][0]["startedAt"] = json!("9999-01-01T00:00:00Z");
    journal::durable(&runs.join("later.run.json"), &failed).unwrap();
    fs::write(
        runs.join("malformed.run.json"),
        "{\"steps\":[{\"id\":\"prepare\"},",
    )
    .unwrap();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("after-failure.run.json"),
        out: &f.dir.join("after-failure-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "2");
    fs::remove_file(runs.join("later.run.json")).unwrap();
    let mut restored = third.clone();
    restored["id"] = json!("synthetic-restored-run");
    restored["recoveryStartedAt"] = json!("9999-01-01T00:00:00Z");
    restored["steps"][0]["recovery"] = json!({"status":"succeeded"});
    restored["steps"][0]["startedAt"] = json!("9999-01-01T00:00:00Z");
    journal::durable(&runs.join("restored.run.json"), &restored).unwrap();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("after-recovery.run.json"),
        out: &f.dir.join("after-recovery-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "3");
    fs::remove_file(runs.join("restored.run.json")).unwrap();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("uncached.run.json"),
        out: &f.dir.join("uncached-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags {
            no_cache: true,
            ..RunFlags::default()
        },
    })
    .unwrap();
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "4");
    let uncached: Value = crate::store::read_json(&runs.join("uncached.run.json")).unwrap();
    assert!(uncached["steps"][0]["fingerprint"].is_string());
    f.plan["steps"][0]["env"]["RECIPE_VERSION"] = json!("changed");
    f.files();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("changed.run.json"),
        out: &f.dir.join("changed-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "5");
    let changed: Value = crate::store::read_json(&runs.join("changed.run.json")).unwrap();
    sim_git(
        &f.dir,
        &[
            "commit",
            "--allow-empty",
            "--quiet",
            "-m",
            "Synthetic empty revision",
        ],
    );
    let next_revision = sim_git(&f.dir, &["rev-parse", "HEAD"]);
    f.bundle["repos"][0]["headSha"] = json!(next_revision.clone());
    f.plan["bundleHeads"] = json!({"service":next_revision});
    f.plan["bundleFingerprint"] = json!(bundle_fingerprint(&f.bundle));
    f.files();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("new-revision.run.json"),
        out: &f.dir.join("new-revision-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    let next: Value = crate::store::read_json(&runs.join("new-revision.run.json")).unwrap();
    assert_ne!(
        next["steps"][0]["fingerprint"],
        changed["steps"][0]["fingerprint"]
    );
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "6");
    f.plan["lane"] = json!("preview");
    f.files();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("lane.run.json"),
        out: &f.dir.join("lane-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    let lane: Value = crate::store::read_json(&runs.join("lane.run.json")).unwrap();
    assert_ne!(
        lane["steps"][0]["environmentKey"],
        next["steps"][0]["environmentKey"]
    );
    assert_eq!(
        lane["steps"][0]["fingerprint"],
        next["steps"][0]["fingerprint"]
    );
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "7");
    f.plan["steps"][0].as_object_mut().unwrap().remove("cache");
    f.files();
    for (name, expected) in [("plain-first", "8"), ("plain-second", "9")] {
        let path = runs.join(format!("{name}.run.json"));
        runtime::apply(ArtifactApply {
            plan: &f.dir.join("plan.json"),
            artifact: &f.dir.join("bundle.json"),
            project_file: None,
            roots_file: Some(&f.dir.join("roots.json")),
            run_out: &path,
            out: &f.dir.join(format!("{name}-out.json")),
            resume: false,
            expected_plan_hash: None,
            flags: RunFlags::default(),
        })
        .unwrap();
        let receipt: Value = crate::store::read_json(&path).unwrap();
        assert!(receipt["steps"][0]["fingerprint"].is_string());
        assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), expected);
    }
}

#[test]
fn recovery_skips_a_reused_deployment() {
    let mut f = Fixture::new();
    f.plan["lane"] = json!("staging");
    fs::write(f.dir.join("state"), "old").unwrap();
    let mut deployment = deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('new')",
    );
    deployment["cache"] = json!("unchanged");
    f.plan["steps"] = json!([deployment]);
    f.files();
    let runs = f.dir.join(".knit/land-runs");
    fs::create_dir_all(&runs).unwrap();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("first.run.json"),
        out: &f.dir.join("first-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "new");

    let mut failing = python("raise SystemExit(7)");
    failing["id"] = json!("fail");
    failing["type"] = json!("run");
    failing["repoId"] = json!("service");
    failing["effect"] = json!("read_only");
    failing["needs"] = json!(["release"]);
    f.plan["steps"].as_array_mut().unwrap().push(failing);
    f.files();
    assert!(runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &runs.join("second.run.json"),
        out: &f.dir.join("second-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .is_err());
    let second: Value = crate::store::read_json(&runs.join("second.run.json")).unwrap();
    assert_eq!(second["steps"][0]["attribution"], "already_satisfied");
    assert_eq!(second["steps"][0]["recovery"]["status"], Value::Null);
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "new");
}

/// A fork's `origin` is not where its environment branch lives. The reuse
/// probe and the checkout that follows a miss must both read the routed
/// target remote, as the uncached command does.
#[test]
fn cached_branch_checkout_follows_the_routed_remote() {
    let mut f = Fixture::new();
    let service = f.dir.join("service");
    let upstream = f.dir.join("upstream.git");
    let fork = f.dir.join("fork.git");
    fs::create_dir_all(&service).unwrap();
    sim_repo(&service);
    for bare in [&upstream, &fork] {
        sim_git(
            &f.dir,
            &["init", "--quiet", "--bare", bare.to_str().unwrap()],
        );
    }
    let stale = sim_git(&service, &["rev-parse", "HEAD"]);
    sim_git(
        &service,
        &["remote", "add", "origin", fork.to_str().unwrap()],
    );
    sim_git(
        &service,
        &["push", "--quiet", "origin", "main:main", "main:staging"],
    );
    let commit_on = |parent: &str, message: &str| {
        sim_git(
            &service,
            &["commit-tree", "HEAD^{tree}", "-p", parent, "-m", message],
        )
    };
    let push_upstream = |revision: &str, branch: &str| {
        sim_git(
            &service,
            &[
                "push",
                "--quiet",
                upstream.to_str().unwrap(),
                &format!("{revision}:refs/heads/{branch}"),
            ],
        );
    };
    let tip = commit_on(&stale, "Target environment");
    push_upstream(&stale, "main");
    push_upstream(&tip, "staging");

    f.bundle["repos"] = json!([{"id":"service","path":service,"baseBranch":"main","remote":fork,"sourceRemote":fork,"targetRemote":upstream,"featureBranch":null,"worktreePath":null}]);
    let mut step = python("import os,pathlib,subprocess; p=pathlib.Path(os.environ['COUNTER']); p.write_text(str(int(p.read_text())+1 if p.exists() else 1)); pathlib.Path(os.environ['SEEN']).write_text(subprocess.check_output(['git','rev-parse','HEAD'],text=True).strip())");
    step["id"] = json!("release");
    step["type"] = json!("run");
    step["repoId"] = json!("service");
    step["effect"] = json!("read_only");
    step["cache"] = json!("unchanged");
    step["checkout"] = json!({"mode":"branch","branch":"staging","update":"pull"});
    step["env"] = json!({"COUNTER":f.dir.join("count"),"SEEN":f.dir.join("seen")});
    f.plan["steps"] = json!([step]);
    f.plan["lane"] = json!("staging");
    f.plan["requiredExecutorVersion"] = json!("0.5");
    f.plan["requiredCapabilities"] = json!(["branch-checkout"]);
    f.plan["repositoryIdentities"] = repository_identities(&f.bundle, &Value::Null);
    f.plan["bundleFingerprint"] = json!(bundle_fingerprint(&f.bundle));
    f.files();
    journal::durable(&f.dir.join("roots.json"), &json!({"service":service})).unwrap();
    let runs = f.dir.join(".knit/land-runs");
    let apply = |name: &str| -> Value {
        let path = runs.join(format!("{name}.run.json"));
        runtime::apply(ArtifactApply {
            plan: &f.dir.join("plan.json"),
            artifact: &f.dir.join("bundle.json"),
            project_file: None,
            roots_file: Some(&f.dir.join("roots.json")),
            run_out: &path,
            out: &f.dir.join(format!("{name}-out.json")),
            resume: false,
            expected_plan_hash: None,
            flags: RunFlags::default(),
        })
        .unwrap();
        crate::store::read_json(&path).unwrap()
    };
    let count = || fs::read_to_string(f.dir.join("count")).unwrap();
    let seen = || fs::read_to_string(f.dir.join("seen")).unwrap();

    let first = apply("first");
    assert_eq!(first["steps"][0]["sourceRevisions"]["service"], tip);
    assert_eq!(seen(), tip);
    assert_eq!(count(), "1");

    let second = apply("second");
    assert_eq!(second["steps"][0]["output"]["reused"]["runId"], first["id"]);
    assert_eq!(second["steps"][0]["sourceRevisions"]["service"], tip);
    assert_eq!(count(), "1");

    // Only the target remote moves; the fork still holds the stale branch.
    let next = commit_on(&tip, "Target environment moved");
    push_upstream(&next, "staging");
    let third = apply("third");
    assert!(third["steps"][0]["output"]["reused"].is_null());
    assert_eq!(third["steps"][0]["sourceRevisions"]["service"], next);
    assert_eq!(seen(), next);
    assert_eq!(count(), "2");
    assert_eq!(sim_git(&service, &["rev-parse", "staging"]), next);
}

#[test]
fn cache_requires_a_safe_command_step() {
    let f = Fixture::new();
    let mut plan = f.plan.clone();
    plan["steps"] = json!([{"id":"prepare","type":"run","repoId":"service","command":["true"],"cache":"invalid"}]);
    assert_eq!(validation(&plan, None, None)["valid"], false);
    plan["steps"][0]["cache"] = json!("unchanged");
    plan["steps"][0]["type"] = json!("manual");
    assert_eq!(validation(&plan, None, None)["valid"], false);
    plan["steps"][0]["type"] = json!("run");
    plan["schemaVersion"] = json!("0.1");
    let result = validation(&plan, None, None);
    assert_eq!(result["valid"], false);
    assert!(result
        .to_string()
        .contains("cache requires a schema 0.2 plan"));
}

#[test]
fn cache_fields_follow_published_schemas() {
    let plan_schema: Value =
        serde_json::from_str(include_str!("../../../../schemas/land-plan.schema.json")).unwrap();
    let run_schema: Value =
        serde_json::from_str(include_str!("../../../../schemas/land-run.schema.json")).unwrap();
    let project_schema: Value =
        serde_json::from_str(include_str!("../../../../schemas/project.schema.json")).unwrap();
    let plan_validator = jsonschema::validator_for(&plan_schema).unwrap();
    let run_validator = jsonschema::validator_for(&run_schema).unwrap();
    let project_validator = jsonschema::validator_for(&project_schema).unwrap();
    let f = Fixture::new();
    let mut plan = f.plan.clone();
    plan["steps"] = json!([{"id":"prepare","type":"run","repoId":"service","command":["true"],"cache":"unchanged"}]);
    assert!(plan_validator.is_valid(&plan));
    plan["steps"][0]["cache"] = json!("other");
    assert!(!plan_validator.is_valid(&plan));
    let mut project = serde_json::to_value(crate::model::KnitProject::new(
        "synthetic".into(),
        crate::time::now_iso(),
    ))
    .unwrap();
    project["landing"] = json!({"deployments":[{"id":"release","repoId":"service","command":["true"],"cache":"unchanged"}],"steps":[{"id":"extra","command":["true"],"cache":"unchanged"}]});
    assert!(project_validator.is_valid(&project));
    project["landing"]["deployments"][0]["cache"] = json!(true);
    assert!(!project_validator.is_valid(&project));
    let mut run = json!({"schemaVersion":"0.2","kind":"KnitLandRun","id":"run","planId":"plan","bundleId":"bundle","status":"succeeded","steps":[{"id":"prepare","type":"run","status":"succeeded","fingerprint":"a".repeat(64),"environmentKey":"synthetic/target:main","output":{"reused":{"runId":"prior","stepId":"prepare","finishedAt":"2026-01-01T00:00:00Z","fingerprint":"a".repeat(64)}}}]});
    assert!(run_validator.is_valid(&run));
    run["steps"][0]["fingerprint"] = json!("invalid");
    assert!(!run_validator.is_valid(&run));
}

#[test]
fn command_fingerprint_tracks_recipe_and_pinned_revision_only() {
    let step = json!({"id":"release","repoId":"service","type":"deploy","command":["tool","run"],"env":{"MODE":"a"},"sourceRepos":[]});
    let record = json!({"sourceRevisions":{"service":"aaaaaaaa"},"output":{"unrelated":1}});
    let original = command::command_fingerprint(&step, &record);
    let mut unrelated = step.clone();
    unrelated["label"] = json!("different label");
    assert_eq!(original, command::command_fingerprint(&unrelated, &record));
    let mut revision = record.clone();
    revision["sourceRevisions"]["service"] = json!("bbbbbbbb");
    assert_ne!(original, command::command_fingerprint(&step, &revision));
    let mut command = step.clone();
    command["command"] = json!(["tool", "other"]);
    assert_ne!(original, command::command_fingerprint(&command, &record));
    let mut env = step.clone();
    env["env"]["MODE"] = json!("b");
    assert_ne!(original, command::command_fingerprint(&env, &record));
}

#[test]
fn environment_key_resolves_lane_and_repository_destination() {
    let step = json!({"repoId":"service","type":"run"});
    let bundle = json!({"repos":[{"id":"service","baseBranch":"main"}]});
    let mut plan =
        json!({"sourceProjectId":"synthetic","steps":[],"recipeBases":{"service":"recipe"}});
    assert_eq!(
        command::environment_key(&plan, &step, &bundle).unwrap(),
        "synthetic/target:recipe"
    );
    plan["targetBranches"] = json!({"service":"preview"});
    assert_eq!(
        command::environment_key(&plan, &step, &bundle).unwrap(),
        "synthetic/target:preview"
    );
    plan["lane"] = json!("staging");
    assert_eq!(
        command::environment_key(&plan, &step, &bundle).unwrap(),
        "synthetic/lane:staging"
    );
    plan.as_object_mut().unwrap().remove("lane");
    plan.as_object_mut().unwrap().remove("recipeBases");
    plan.as_object_mut().unwrap().remove("targetBranches");
    assert_eq!(
        command::environment_key(&plan, &step, &bundle).unwrap(),
        "synthetic/target:main"
    );
    plan.as_object_mut().unwrap().remove("sourceProjectId");
    plan["id"] = json!("local-plan");
    assert_eq!(
        command::environment_key(&plan, &step, &bundle).unwrap(),
        "local-plan/target:main"
    );
}
#[test]
fn independent_steps_overlap_but_downstream_waits_for_the_wave() {
    let mut f = Fixture::new();
    fs::create_dir_all(f.dir.join("other")).unwrap();
    let mut other = f.bundle["repos"][0].clone();
    other["id"] = json!("other");
    f.bundle["repos"].as_array_mut().unwrap().push(other);
    f.plan["bundleFingerprint"] = json!(bundle_fingerprint(&f.bundle));
    let mut a=python("import pathlib,time; pathlib.Path('started').write_text('yes'); deadline=time.monotonic()+8;
while not pathlib.Path('other/started').exists() and time.monotonic()<deadline: time.sleep(.01)
assert pathlib.Path('other/started').exists(); pathlib.Path('done').write_text('yes')");
    a["id"] = json!("a");
    a["type"] = json!("run");
    a["repoId"] = json!("service");
    a["effect"] = json!("read_only");
    let mut b=python("import pathlib,time; pathlib.Path('started').write_text('yes'); deadline=time.monotonic()+8;
while not pathlib.Path('../started').exists() and time.monotonic()<deadline: time.sleep(.01)
assert pathlib.Path('../started').exists(); pathlib.Path('done').write_text('yes')");
    b["id"] = json!("b");
    b["type"] = json!("run");
    b["repoId"] = json!("other");
    b["effect"] = json!("read_only");
    let mut c=python("import pathlib; assert pathlib.Path('done').exists() and pathlib.Path('other/done').exists()");
    c["id"] = json!("c");
    c["type"] = json!("run");
    c["repoId"] = json!("service");
    c["effect"] = json!("read_only");
    c["needs"] = json!(["a", "b"]);
    f.plan["steps"] = json!([a, b, c]);
    f.files();
    journal::durable(
        &f.dir.join("roots.json"),
        &json!({"service":f.dir,"other":f.dir.join("other")}),
    )
    .unwrap();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &f.dir.join("run.json"),
        out: &f.dir.join("out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
}
#[test]
fn generator_includes_build_verify_and_custom_steps() {
    let f = Fixture::new();
    let mut project = serde_json::to_value(crate::model::KnitProject::new(
        "synthetic-project".into(),
        crate::time::now_iso(),
    ))
    .unwrap();
    project["repos"] =
        json!([{"id":"service","path":"portable","remote":null,"baseBranch":"main"}]);
    project["landing"] = json!({"deployments":[{"id":"release","repoId":"service","whenChanged":["*"],"command":["true"],"cache":"unchanged","build":{"command":["true"]},"verify":{"command":["true"]}}],"steps":[{"id":"extra","repoId":"service","command":["true"],"effect":"read_only","cache":"unchanged"}]});
    project["landing"]["deployments"][0]["recovery"] =
        json!({"mode":"manual","reason":"main recovery"});
    project["landing"]["targets"] = json!({"staging":{"deployments":[{"id":"release","repoId":"service","command":["false"],"build":{"command":["false"]},"verify":{"command":["false"]},"recovery":{"mode":"manual","reason":"staging recovery"}}]}});
    let active = crate::store::ActiveBundle::unlocked(
        f.dir.clone(),
        f.dir.join("bundle.json"),
        serde_json::from_value(f.bundle.clone()).unwrap(),
    );
    let plan = generate::build(&active, &f.bundle, &project, None, None, None).unwrap();
    assert_eq!(plan["steps"][0]["command"], json!(["true"]));
    assert_eq!(plan["steps"][1]["recovery"]["reason"], "main recovery");
    assert_eq!(plan["steps"][2]["command"], json!(["true"]));
    for step in plan["steps"].as_array().unwrap() {
        assert_eq!(step["cache"], "unchanged");
    }
    let ids: Vec<_> = plan["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["release-build", "release", "release-verify", "extra"]
    );
}
#[test]
fn a_review_the_host_already_merged_gets_no_merge_step() {
    let mut f = Fixture::new();
    f.bundle["repos"] = json!([
        {"id":"api","path":"api","baseBranch":"main","remote":"https://github.com/acme/api.git","featureBranch":"knit/synthetic","worktreePath":null,"headSha":"1111111111111111111111111111111111111111","baseSha":"0000000000000000000000000000000000000000"},
        {"id":"web","path":"web","baseBranch":"main","remote":"https://github.com/acme/web.git","featureBranch":"knit/synthetic","worktreePath":null,"headSha":"2222222222222222222222222222222222222222","baseSha":"0000000000000000000000000000000000000000"}
    ]);
    f.bundle["publications"] = json!([
        {"repoId":"api","provider":"github","kind":"pull_request","number":1,"url":"https://github.com/acme/api/pull/1","baseBranch":"main","headBranch":"knit/synthetic","state":"MERGED","updatedAt":"2026-01-01T00:00:00Z"},
        {"repoId":"web","provider":"github","kind":"pull_request","number":2,"url":"https://github.com/acme/web/pull/2","baseBranch":"main","headBranch":"knit/synthetic","state":"OPEN","updatedAt":"2026-01-01T00:00:00Z"}
    ]);
    let mut project = serde_json::to_value(crate::model::KnitProject::new(
        "synthetic-project".into(),
        crate::time::now_iso(),
    ))
    .unwrap();
    project["repos"] = json!([
        {"id":"api","path":"api","remote":"https://github.com/acme/api.git","baseBranch":"main"},
        {"id":"web","path":"web","remote":"https://github.com/acme/web.git","baseBranch":"main"}
    ]);
    project["landing"] = json!({"deployments":[{"id":"release","repoId":"api","whenChanged":["*"],"command":["true"]}]});
    let active = crate::store::ActiveBundle::unlocked(
        f.dir.clone(),
        f.dir.join("bundle.json"),
        serde_json::from_value(f.bundle.clone()).unwrap(),
    );
    let plan = generate::build(&active, &f.bundle, &project, None, None, None).unwrap();
    let steps = plan["steps"].as_array().unwrap();
    let ids: Vec<_> = steps.iter().map(|s| s["id"].as_str().unwrap()).collect();
    assert!(!ids.contains(&"merge-api"), "{ids:?}");
    assert!(ids.contains(&"merge-web"), "{ids:?}");
    let release = steps.iter().find(|s| s["id"] == "release").unwrap();
    assert_eq!(release["needs"], json!(["merge-web"]));
    assert_eq!(plan["alreadyMerged"], json!(["api"]));
    f.plan = plan;
    f.files();
    let result = super::graph::validation(&f.plan, Some(&f.bundle), Some(&project));
    assert_eq!(result["valid"], true, "{result}");
}
#[test]
fn reverse_recovery_restores_original_not_intermediate_state() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "original").unwrap();
    let a = deploy(
        "first",
        "import pathlib; pathlib.Path('state').write_text('intermediate')",
    );
    let mut b = deploy(
        "second",
        "import pathlib; pathlib.Path('state').write_text('partial'); raise SystemExit(4)",
    );
    b["needs"] = json!(["first"]);
    f.plan["steps"] = json!([a, b]);
    assert!(f.apply(false).is_err());
    let run = f.run();
    assert_eq!(run["steps"][0]["capture"]["version"], "original");
    assert_eq!(run["steps"][1]["capture"]["version"], "intermediate");
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "original");
    assert_eq!(run["serviceStatus"], "restored");
}
#[test]
fn crashed_effect_requires_probe_and_reconciles_without_redeploy() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    let mut s=deploy("release","import pathlib; p=pathlib.Path('count'); p.write_text(str(int(p.read_text())+1) if p.exists() else '1'); pathlib.Path('state').write_text('new')");
    s["recovery"]["probe"] =
        python("import json; print(json.dumps({'status':'applied','quiesced':True}))");
    f.plan["onFailure"] = json!("stop");
    f.plan["steps"] = json!([s]);
    f.apply(false).unwrap();
    let mut run = f.run();
    run["status"] = json!("running");
    run["steps"][0]["status"] = json!("running");
    run["steps"][0]["attribution"] = json!("uncertain");
    run["steps"][0]["quiesced"] = json!(false);
    journal::durable(&f.dir.join("run.json"), &run).unwrap();
    f.apply(true).unwrap();
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "1");
    assert_eq!(f.run()["steps"][0]["attribution"], "performed");
}
#[test]
fn completed_steps_resume_finalization_without_deploying_twice() {
    let mut f = Fixture::new();
    let mut s=python("import pathlib; p=pathlib.Path('count'); p.write_text(str(int(p.read_text())+1) if p.exists() else '1')");
    s["id"] = json!("build");
    s["type"] = json!("run");
    s["repoId"] = json!("service");
    s["effect"] = json!("read_only");
    f.plan["steps"] = json!([s]);
    f.apply(false).unwrap();
    let mut run = f.run();
    run["status"] = json!("running");
    run["finalization"] = json!({"ledger":"pending"});
    journal::durable(&f.dir.join("run.json"), &run).unwrap();
    f.apply(true).unwrap();
    assert_eq!(fs::read_to_string(f.dir.join("count")).unwrap(), "1");
    assert_eq!(f.run()["finalization"]["ledger"], "succeeded");
}
#[test]
fn required_named_checks_refuse_before_any_effect() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    f.plan["requireChecks"] = json!(["release-gate"]);
    f.plan["steps"] = json!([deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('new')"
    )]);
    let error = f.apply(false).unwrap_err();
    assert!(error.to_string().contains("Required checks"));
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "old");
    assert!(!f.dir.join("run.json").exists());
}
#[test]
fn failed_dependent_restore_blocks_prerequisite_inverse() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    let a = deploy(
        "database",
        "import pathlib; pathlib.Path('state').write_text('new-schema')",
    );
    let mut b = deploy("app", "raise SystemExit(9)");
    b["needs"] = json!(["database"]);
    b["recovery"]["command"] = json!([python_executable(), "-c", "raise SystemExit(8)"]);
    f.plan["steps"] = json!([a, b]);
    assert!(f.apply(false).is_err());
    assert_eq!(f.run()["steps"][0]["recovery"]["status"], "blocked");
    assert_eq!(
        fs::read_to_string(f.dir.join("state")).unwrap(),
        "new-schema"
    );
}
#[test]
fn superseded_recovery_refuses_before_restoring_old_state() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    f.plan["onFailure"] = json!("stop");
    f.plan["steps"] = json!([deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('first')"
    )]);
    f.apply(false).unwrap();
    let mut next = f.plan.clone();
    next["steps"][0]["command"] = json!([
        python_executable(),
        "-c",
        "import pathlib; pathlib.Path('state').write_text('second')"
    ]);
    journal::durable(&f.dir.join("next-plan.json"), &next).unwrap();
    runtime::apply(ArtifactApply {
        plan: &f.dir.join("next-plan.json"),
        artifact: &f.dir.join("bundle.json"),
        project_file: None,
        roots_file: Some(&f.dir.join("roots.json")),
        run_out: &f.dir.join("second-run.json"),
        out: &f.dir.join("second-out.json"),
        resume: false,
        expected_plan_hash: None,
        flags: RunFlags::default(),
    })
    .unwrap();
    let error = recover::recover(
        Some(&f.dir.join("plan.json")),
        &f.dir.join("run.json"),
        Some(&f.dir.join("bundle.json")),
        Some(&f.dir.join("roots.json")),
        None,
        Some(&f.dir.join("out.json")),
        true,
        false,
    )
    .unwrap_err();
    assert!(error.to_string().contains("superseded"));
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "second");
}
#[test]
fn saved_plan_and_run_match_published_json_schemas() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    f.plan["steps"] = json!([deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('new')"
    )]);
    f.apply(false).unwrap();
    for (text, value) in [
        (
            include_str!("../../../../schemas/land-plan.schema.json"),
            f.plan.clone(),
        ),
        (
            include_str!("../../../../schemas/land-run.schema.json"),
            f.run(),
        ),
    ] {
        let schema: Value = serde_json::from_str(text).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<_> = validator
            .iter_errors(&value)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }
}
#[test]
fn destination_aliases_share_project_ownership_even_with_distinct_checkouts() {
    let mut first = Fixture::new();
    let mut second = Fixture::new();
    // Both plans belong to the same workspace, which shares ownership.
    fs::remove_dir_all(&second.dir).unwrap();
    second.dir = first.dir.join("second");
    fs::create_dir_all(&second.dir).unwrap();
    let mut step =
        python("import pathlib,time; pathlib.Path('started').write_text('yes'); time.sleep(1)");
    step["id"] = json!("verify");
    step["repoId"] = json!("service");
    step["type"] = json!("run");
    step["effect"] = json!("read_only");
    first.plan["steps"] = json!([step.clone()]);
    second.plan["steps"] = json!([step]);
    second.plan["sourceProjectId"] = first.plan["sourceProjectId"].clone();
    second.plan["targetBranch"] = json!("main");
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| first.apply(false));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !first.dir.join("started").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let error = second.apply(false).unwrap_err();
        assert!(error.to_string().contains("resource is owned"));
        assert!(!second.dir.join("started").exists());
        handle.join().unwrap().unwrap();
    });
}
#[test]
fn uncertain_source_revert_never_becomes_a_retryable_failed_proposal() {
    let mut f = Fixture::new();
    f.plan["onFailure"] = json!("stop");
    f.plan["steps"] = json!([{"id":"merge-service","type":"merge_pr","repoId":"service","effect":"source","recovery":{"mode":"revert_pr"}}]);
    f.files();
    let run = json!({"schemaVersion":"0.2","kind":"KnitLandRun","id":journal::unique_id("uncertain-revert"),"planId":f.plan["id"],"bundleId":f.bundle["id"],"provider":"github","planHash":canonical_hash(&f.plan),"plan":f.plan,"sourceBundle":f.bundle,"status":"failed","finalization":{},"steps":[{"id":"merge-service","type":"merge_pr","repoId":"service","status":"succeeded","attribution":"performed","quiesced":true,"recovery":{"status":"uncertain"}}]});
    journal::durable(&f.dir.join("run.json"), &run).unwrap();
    for _ in 0..2 {
        assert!(recover::recover(
            Some(&f.dir.join("plan.json")),
            &f.dir.join("run.json"),
            Some(&f.dir.join("bundle.json")),
            Some(&f.dir.join("roots.json")),
            None,
            Some(&f.dir.join("out.json")),
            true,
            false
        )
        .is_err());
        assert_eq!(f.run()["steps"][0]["recovery"]["status"], "uncertain");
        assert_eq!(f.run()["serviceStatus"], "unchanged");
    }
}

#[test]
fn resume_requires_quiescence_for_applied_and_absent_probe_results() {
    for status in ["applied", "absent"] {
        let mut f = Fixture::new();
        fs::write(f.dir.join("state"), "old").unwrap();
        let mut s = deploy(
            "release",
            "import pathlib; pathlib.Path('state').write_text('new')",
        );
        s["recovery"]["probe"] = python(&format!(
            "import json; print(json.dumps({{'status':'{status}','quiesced':False}}))"
        ));
        f.plan["onFailure"] = json!("stop");
        f.plan["steps"] = json!([s]);
        f.apply(false).unwrap();
        let mut run = f.run();
        run["steps"][0]["status"] = json!("running");
        run["steps"][0]["attribution"] = json!("uncertain");
        run["steps"][0]["quiesced"] = json!(false);
        journal::durable(&f.dir.join("run.json"), &run).unwrap();
        assert!(f
            .apply(true)
            .unwrap_err()
            .to_string()
            .contains("quiescence"));
        assert_eq!(f.run()["steps"][0]["attribution"], "uncertain");
    }
}

#[test]
fn edited_original_plan_path_recovers_from_immutable_snapshot() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    f.plan["steps"] = json!([deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('new')"
    )]);
    f.apply(false).unwrap();
    let run = f.run();
    let mut edited = f.plan.clone();
    edited["maxParallel"] = json!(7);
    journal::durable(&f.dir.join("plan.json"), &edited).unwrap();
    let path = recover::immutable_plan_path(&f.dir, &run).unwrap();
    assert_ne!(path, f.dir.join("plan.json"));
    assert_eq!(crate::store::read_json::<Value>(&path).unwrap(), f.plan);
}

#[test]
fn edited_bundle_heads_cannot_bypass_reviewed_source_fingerprint() {
    let mut f = Fixture::new();
    f.bundle["repos"][0]["headSha"] = json!("reviewed");
    f.plan["bundleFingerprint"] = json!(bundle_fingerprint(&f.bundle));
    f.plan["bundleHeads"] = json!({"service":"other"});
    let mut s = python("print('test')");
    s["id"] = json!("read");
    s["type"] = json!("run");
    s["repoId"] = json!("service");
    s["effect"] = json!("read_only");
    f.plan["steps"] = json!([s]);
    let v = validation(&f.plan, Some(&f.bundle), None);
    assert_eq!(v["valid"], false);
    assert!(v["errors"].to_string().contains("bundleHeads"));
}

#[test]
fn interrupted_restore_requires_reverse_attempt_quiescence() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    let mut s = deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('new')",
    );
    s["recovery"]["probe"]=python("import json,os,pathlib; print(json.dumps({'phase':'restore','attemptId':os.environ.get('KNIT_LAND_RECONCILE_ATTEMPT_ID'),'quiesced':pathlib.Path('quiescent').exists()}))");
    f.plan["steps"] = json!([s]);
    f.apply(false).unwrap();
    let mut run = f.run();
    run["recoveryStartedAt"] = json!(crate::time::now_iso());
    run["steps"][0]["recovery"] = json!({"status":"running"});
    run["steps"][0]["attempts"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"restore-in-flight","phase":"restore","status":"running"}));
    journal::durable(&f.dir.join("run.json"), &run).unwrap();
    let recover = || {
        recover::recover(
            Some(&f.dir.join("plan.json")),
            &f.dir.join("run.json"),
            Some(&f.dir.join("bundle.json")),
            Some(&f.dir.join("roots.json")),
            None,
            Some(&f.dir.join("out.json")),
            true,
            false,
        )
    };
    assert!(recover().is_err());
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "new");
    assert_eq!(f.run()["steps"][0]["recovery"]["status"], "uncertain");
    fs::write(f.dir.join("quiescent"), "yes").unwrap();
    recover().unwrap();
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "old");
}

#[test]
fn recovery_probe_records_forward_quiescence_before_restoration() {
    let mut f = Fixture::new();
    fs::write(f.dir.join("state"), "old").unwrap();
    let mut s = deploy(
        "release",
        "import pathlib; pathlib.Path('state').write_text('new')",
    );
    s["recovery"]["probe"] =
        python("import json; print(json.dumps({'status':'applied','quiesced':True}))");
    f.plan["steps"] = json!([s]);
    f.apply(false).unwrap();
    let mut run = f.run();
    run["steps"][0]["status"] = json!("running");
    run["steps"][0]["attribution"] = json!("uncertain");
    run["steps"][0]["quiesced"] = json!(false);
    journal::durable(&f.dir.join("run.json"), &run).unwrap();
    recover::recover(
        Some(&f.dir.join("plan.json")),
        &f.dir.join("run.json"),
        Some(&f.dir.join("bundle.json")),
        Some(&f.dir.join("roots.json")),
        None,
        Some(&f.dir.join("out.json")),
        true,
        false,
    )
    .unwrap();
    assert_eq!(f.run()["steps"][0]["quiesced"], true);
    assert_eq!(fs::read_to_string(f.dir.join("state")).unwrap(), "old");
}

#[test]
fn declared_sources_require_merge_ancestors_and_known_pins() {
    let mut f = Fixture::new();
    f.plan["steps"] = json!([
        {"id":"source","type":"merge_pr","repoId":"service"},
        {"id":"build","type":"run","repoId":"consumer","effect":"read_only","command":["true"],"sourceRepos":["service"]}
    ]);
    assert!(compile(&f.plan)
        .unwrap_err()
        .to_string()
        .contains("prerequisite merge"));
    f.plan["steps"][1]["needs"] = json!(["source"]);
    assert!(compile(&f.plan).is_ok());
    f.plan["steps"][1]["sourceRepos"] = json!(["missing"]);
    assert_eq!(validation(&f.plan, None, None)["valid"], false);
    f.plan["steps"][1]["sourceRepos"] = json!([7]);
    assert_eq!(validation(&f.plan, None, None)["valid"], false);
}

#[test]
fn executable_preflight_matches_native_path_search_and_explicit_paths() {
    let f = Fixture::new();
    let bin = f.dir.join("tools with spaces");
    fs::create_dir(&bin).unwrap();
    let name = format!("synthetic-tool{}", std::env::consts::EXE_SUFFIX);
    let program = bin.join(&name);
    fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let step = json!({"command":["synthetic-tool"],"env":{"PATH":bin}});
    let resolved = command::command_path(&step, &step, &f.dir).unwrap();
    assert_eq!(resolved, program);
    // Exercise the real native Command resolver with the same child PATH.
    let native = std::process::Command::new("synthetic-tool")
        .arg("--list")
        .env("PATH", &bin)
        .current_dir(&f.dir)
        .output()
        .unwrap();
    assert!(native.status.success());
    for path in [
        format!("tools with spaces/{name}"),
        "tools with spaces/synthetic-tool".into(),
    ] {
        let spec = json!({"command":[path]});
        let resolved = command::command_path(&spec, &spec, &f.dir).unwrap();
        assert!(std::process::Command::new(resolved)
            .arg("--list")
            .output()
            .unwrap()
            .status
            .success());
    }
    let missing = json!({"command":["synthetic-no-such-tool"],"env":{"PATH":bin}});
    assert!(command::command_path(&missing, &missing, &f.dir).is_err());
    let overridden = json!({"command":["synthetic-tool"],"env":{"PATH":f.dir.join("absent")}});
    assert!(command::command_path(&step, &overridden, &f.dir).is_err());
}

#[cfg(windows)]
#[test]
fn windows_preflight_accepts_exe_and_explicit_cmd_without_pathext_inference() {
    let f = Fixture::new();
    let script = f.dir.join("synthetic-script.cmd");
    fs::write(&script, "@echo off\r\necho synthetic-ok\r\n").unwrap();
    let step =
        json!({"command":["synthetic-script.cmd"],"env":{"PATH":f.dir,"PATHEXT":".CMD;.EXE"}});
    let path = command::command_path(&step, &step, &f.dir).unwrap();
    let output = std::process::Command::new(path).output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("synthetic-ok"));
    let bare = json!({"command":["synthetic-script"],"env":step["env"]});
    assert!(command::command_path(&bare, &bare, &f.dir).is_err());
    assert!(std::process::Command::new("synthetic-script")
        .env("PATH", &f.dir)
        .env("PATHEXT", ".CMD;.EXE")
        .output()
        .is_err());
    let relative = json!({"command":[".\\synthetic-script.cmd"]});
    assert!(command::command_path(&relative, &relative, &f.dir).is_ok());
}

#[test]
fn durable_receipts_replace_existing_files_and_preserve_destination_on_failure() {
    let f = Fixture::new();
    let path = f.dir.join("receipt.json");
    for revision in 0..16 {
        let value = json!({"revision":revision,"payload":"synthetic"});
        journal::durable(&path, &value).unwrap();
        assert_eq!(crate::store::read_json::<Value>(&path).unwrap(), value);
    }
    let destination = f.dir.join("directory.json");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("keep"), "retained").unwrap();
    assert!(journal::durable(&destination, &json!({"replacement":true})).is_err());
    assert_eq!(
        fs::read_to_string(destination.join("keep")).unwrap(),
        "retained"
    );
    assert!(!fs::read_dir(&f.dir).unwrap().any(|entry| entry
        .unwrap()
        .path()
        .extension()
        .is_some_and(|s| s == "tmp")));
}

#[test]
fn manual_and_interactive_validate_but_artifact_execution_refuses_before_journal() {
    for mut step in [
        json!({"id":"ack","type":"manual","repoId":"service","instructions":"Inspect synthetic service","effect":"external","recovery":{"mode":"manual","reason":"Inspect and restore manually"}}),
        json!({"id":"ask","type":"run","repoId":"service","interactive":true,"command":["true"],"effect":"read_only","recovery":{"mode":"none"}}),
    ] {
        let mut f = Fixture::new();
        if step["interactive"] == true {
            step["cache"] = json!("unchanged");
        }
        f.plan["onFailure"] = json!("stop");
        f.plan["steps"] = json!([step]);
        f.plan["requiredExecutorVersion"] = json!("0.3");
        assert_eq!(validation(&f.plan, Some(&f.bundle), None)["valid"], true);
        let error = f.apply(false).unwrap_err().to_string();
        assert!(error.contains("local execution"), "{error}");
        assert!(!f.dir.join("run.json").exists());
        assert!(!f.dir.join("out.json").exists());
        step["runner"] = json!("hosted");
        f.plan["steps"] = json!([step]);
        f.plan["requiredExecutorVersion"] = json!("0.3");
        assert_eq!(validation(&f.plan, None, None)["valid"], false);
    }
}

#[test]
fn scoped_recipes_replace_defaults_and_external_integration_needs_no_publications() {
    let f = Fixture::new();
    let active = crate::store::ActiveBundle::unlocked(
        f.dir.clone(),
        f.dir.join("bundle.json"),
        serde_json::from_value(f.bundle.clone()).unwrap(),
    );
    let mut project = serde_json::to_value(crate::model::KnitProject::new(
        "synthetic".into(),
        crate::time::now_iso(),
    ))
    .unwrap();
    project["repos"] = json!([{"id":"service","path":"portable","baseBranch":"main"}]);
    let default = json!({"id":"default-release","repoId":"service","command":["default-release"],"effect":"read_only"});
    let stage =
        json!({"id":"stage","repoId":"service","command":["stage-only"],"effect":"read_only"});
    project["landing"] = json!({"steps":[default],"deployments":[{"id":"default-deploy","repoId":"service","command":["default-deploy"],"whenChanged":["*"]}],"lanes":{"preview":{"terminal":false,"branches":{"service":"preview"},"merge":{"enabled":false},"steps":[stage]}},"targets":{"release":{"terminal":true,"merge":{"enabled":false},"steps":[stage]}}});
    for (target, lane) in [(None, Some("preview")), (Some("release"), None)] {
        let plan = generate::build(&active, &f.bundle, &project, None, target, lane).unwrap();
        assert_eq!(plan["merge"]["enabled"], false);
        assert_eq!(plan["steps"].as_array().unwrap().len(), 1);
        assert_eq!(plan["steps"][0]["command"], json!(["stage-only"]));
        assert_eq!(plan["terminal"], json!(target.is_some()));
    }
    project["landing"]["lanes"]["preview"]["steps"] = json!([]);
    assert!(generate::build(&active, &f.bundle, &project, None, None, Some("preview")).is_err());
}

#[test]
fn recorded_non_base_review_uses_target_commands_without_default_inheritance() {
    let mut f = Fixture::new();
    f.bundle["publications"] = json!([{"repoId":"service","provider":"github","kind":"pull_request","number":1,"url":"https://example.test/service/pull/1","baseBranch":"preview","headBranch":"feature","state":"OPEN","updatedAt":crate::time::now_iso()}]);
    f.bundle["commitGroups"] = json!([{"id":"change","message":"Synthetic change","createdAt":crate::time::now_iso(),"commits":[{"repoId":"service","sha":"synthetic"}]}]);
    let active = crate::store::ActiveBundle::unlocked(
        f.dir.clone(),
        f.dir.join("bundle.json"),
        serde_json::from_value(f.bundle.clone()).unwrap(),
    );
    let mut project = serde_json::to_value(crate::model::KnitProject::new(
        "synthetic".into(),
        crate::time::now_iso(),
    ))
    .unwrap();
    project["repos"] = json!([{"id":"service","path":"portable","baseBranch":"main"}]);
    project["landing"] = json!({"steps":[{"id":"default-release","repoId":"service","command":["default-release"],"effect":"read_only"}],"targets":{"preview":{"steps":[{"id":"preview-check","repoId":"service","command":["preview-check"],"effect":"read_only"}]}}});
    let plan = generate::build(&active, &f.bundle, &project, None, None, None).unwrap();
    assert_eq!(plan["steps"].as_array().unwrap().len(), 2);
    assert_eq!(plan["steps"][1]["id"], "preview-check");
    project["landing"]["targets"]["preview"]["merge"] = json!({"enabled":false});
    assert!(
        generate::build(&active, &f.bundle, &project, None, None, None)
            .unwrap_err()
            .to_string()
            .contains("select it explicitly")
    );
    project["landing"]["targets"] = json!({});
    let plan = generate::build(&active, &f.bundle, &project, None, None, None).unwrap();
    assert_eq!(plan["steps"].as_array().unwrap().len(), 1);
    assert_eq!(plan["steps"][0]["type"], "merge_pr");
}

fn repository_merge_fixture(app_changed: bool) -> (Fixture, Value) {
    let mut f = Fixture::new();
    f.bundle["repos"] = json!([
        {"id":"tools","path":"tools","baseBranch":"main","remote":null,"featureBranch":"feature","worktreePath":null},
        {"id":"app","path":"app","baseBranch":"main","remote":null,"featureBranch":"feature","worktreePath":null}
    ]);
    let mut commits = vec![json!({"repoId":"tools","sha":"synthetic-tools"})];
    if app_changed {
        commits.push(json!({"repoId":"app","sha":"synthetic-app"}));
    }
    f.bundle["commitGroups"] = json!([{"id":"change","message":"Synthetic source change","createdAt":crate::time::now_iso(),"commits":commits}]);
    f.bundle["publications"] = json!([{"repoId":"tools","provider":"github","kind":"pull_request","number":1,"url":"https://example.test/tools/pull/1","baseBranch":"main","headBranch":"feature","state":"OPEN","updatedAt":crate::time::now_iso()}]);
    let mut project = serde_json::to_value(crate::model::KnitProject::new(
        "synthetic".into(),
        crate::time::now_iso(),
    ))
    .unwrap();
    project["repos"] = json!([
        {"id":"tools","path":"tools","baseBranch":"main"},
        {"id":"app","path":"app","baseBranch":"main"}
    ]);
    project["landing"] = json!({
        "merge":{"enabled":false,"repositories":{"tools":{"enabled":true,"mode":"review"}}},
        "lanes":{
            "staging":{"terminal":false,"branches":{"tools":"main","app":"staging"}},
            "production":{"terminal":true,"branches":{"tools":"main","app":"main"}}
        }
    });
    (f, project)
}

fn repository_merge_plan(f: &Fixture, project: &Value, lane: &str) -> anyhow::Result<Value> {
    let active = crate::store::ActiveBundle::unlocked(
        f.dir.clone(),
        f.dir.join("bundle.json"),
        serde_json::from_value(f.bundle.clone())?,
    );
    generate::build(&active, &f.bundle, project, None, None, Some(lane))
}

#[test]
fn repository_merge_review_exception_leaves_unchanged_context_without_operations() {
    let (f, project) = repository_merge_fixture(false);
    for lane in ["staging", "production"] {
        let plan = repository_merge_plan(&f, &project, lane).unwrap();
        let steps = plan["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0]["type"], "merge_pr");
        assert_eq!(steps[0]["repoId"], "tools");
        assert_eq!(plan["targetBranches"]["tools"], "main");
        assert_eq!(plan["changedRepos"], json!(["tools"]));
        assert_eq!(plan["terminal"], lane == "production");
        assert_eq!(plan["merge"], project["landing"]["merge"]);
        assert_eq!(
            validation(&plan, Some(&f.bundle), Some(&project))["valid"],
            true
        );
        // Portable project round trips and both public schemas retain the policy.
        let typed: crate::model::KnitProject = serde_json::from_value(project.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(typed).unwrap()["landing"]["merge"],
            project["landing"]["merge"]
        );
        for (schema, value) in [
            (
                include_str!("../../../../schemas/project.schema.json"),
                &project,
            ),
            (
                include_str!("../../../../schemas/land-plan.schema.json"),
                &plan,
            ),
        ] {
            let schema: Value = serde_json::from_str(schema).unwrap();
            let validator = jsonschema::validator_for(&schema).unwrap();
            let errors: Vec<_> = validator
                .iter_errors(value)
                .map(|e| e.to_string())
                .collect();
            assert!(errors.is_empty(), "{}", errors.join("\n"));
        }
    }
    // Enabling the context repo does not turn it into changed work.
    let mut project = project;
    project["landing"]["merge"]["repositories"]["app"] = json!({"enabled":true});
    assert_eq!(
        repository_merge_plan(&f, &project, "staging").unwrap()["steps"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // The same holds when app context is available only through the project.
    let mut f = f;
    f.bundle["repos"]
        .as_array_mut()
        .unwrap()
        .retain(|repo| repo["id"] != "app");
    let plan = repository_merge_plan(&f, &project, "staging").unwrap();
    assert_eq!(plan["steps"].as_array().unwrap().len(), 1);
    assert_eq!(plan["changedRepos"], json!(["tools"]));
    assert_eq!(f.bundle["repos"].as_array().unwrap().len(), 1);
}

#[test]
fn repository_merge_mixes_staging_branches_and_reviews_but_delegates_production_apps() {
    let (f, mut project) = repository_merge_fixture(true);
    project["landing"]["lanes"]["staging"]["merge"] = json!({"enabled":true});
    let staging = repository_merge_plan(&f, &project, "staging").unwrap();
    let steps = staging["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert!(steps
        .iter()
        .any(|s| s["repoId"] == "tools" && s["type"] == "merge_pr"));
    assert!(steps.iter().any(|s| s["repoId"] == "app"
        && s["type"] == "merge_branch"
        && s["targetBranch"] == "staging"));
    assert_eq!(staging["terminal"], false);
    let production = repository_merge_plan(&f, &project, "production").unwrap();
    assert_eq!(production["steps"].as_array().unwrap().len(), 1);
    assert_eq!(production["steps"][0]["repoId"], "tools");
    assert_eq!(production["steps"][0]["type"], "merge_pr");
    assert_eq!(production["terminal"], true);
    assert_eq!(production["changedRepos"], json!(["app", "tools"]));
    let mut f = f;
    f.bundle["publications"][0]["state"] = json!("MERGED");
    let merged = repository_merge_plan(&f, &project, "production").unwrap();
    assert_eq!(merged["steps"], json!([]));
    assert_eq!(merged["alreadyMerged"], json!(["tools"]));
}

#[test]
fn repository_merge_scope_overrides_inherit_fields_and_can_restore_destination_mode() {
    let (f, mut project) = repository_merge_fixture(true);
    project["landing"]["merge"]["repositories"]["tools"]["enabled"] = json!(false);
    project["landing"]["lanes"]["staging"]["merge"] =
        json!({"repositories":{"tools":{"enabled":true}}});
    let plan = repository_merge_plan(&f, &project, "staging").unwrap();
    assert_eq!(
        plan["merge"]["repositories"]["tools"],
        json!({"enabled":true,"mode":"review"})
    );
    project["landing"]["lanes"]["staging"]["branches"]["tools"] = json!("staging");
    project["landing"]["lanes"]["staging"]["merge"]["repositories"]["tools"]["mode"] =
        json!("destination");
    let plan = repository_merge_plan(&f, &project, "staging").unwrap();
    assert_eq!(plan["steps"][0]["type"], "merge_branch");
    // Per-repo disable wins over the scope default, without losing other entries.
    project["landing"]["lanes"]["staging"]["merge"] = json!({"enabled":true,"repositories":{"tools":{"enabled":false},"app":{"mode":"destination"}}});
    let plan = repository_merge_plan(&f, &project, "staging").unwrap();
    assert_eq!(plan["steps"].as_array().unwrap().len(), 1);
    assert_eq!(plan["steps"][0]["repoId"], "app");
    assert_eq!(plan["merge"]["repositories"]["tools"]["mode"], "review");
    // Branch-keyed targets use the same field inheritance as named lanes.
    project["landing"]["targets"] =
        json!({"main":{"terminal":true,"merge":{"repositories":{"tools":{"enabled":true}}}}});
    let active = crate::store::ActiveBundle::unlocked(
        f.dir.clone(),
        f.dir.join("bundle.json"),
        serde_json::from_value(f.bundle.clone()).unwrap(),
    );
    let plan = generate::build(&active, &f.bundle, &project, None, Some("main"), None).unwrap();
    assert_eq!(plan["steps"].as_array().unwrap().len(), 1);
    assert_eq!(
        plan["merge"]["repositories"]["tools"],
        json!({"enabled":true,"mode":"review"})
    );
}

#[test]
fn repository_merge_rejects_unknown_ids_modes_and_policy_fields() {
    let inherited: crate::model::ProjectLandingRepositoryMerge =
        serde_json::from_value(json!({})).unwrap();
    assert!(inherited.enabled.is_none());
    assert!(inherited.mode.is_none());
    let (f, project) = repository_merge_fixture(false);
    for (repositories, expected) in [
        (
            json!({"typo":{"enabled":true}}),
            "unknown project repository",
        ),
        (json!({"tools":{"mode":"typo"}}), "unknown variant"),
        (json!({"tools":{"enable":true}}), "unknown field"),
        (json!({"tools":{"enabled":null}}), "invalid type: null"),
        (json!({"tools":{"mode":null}}), "invalid type: null"),
        (json!({"tools":{"enabled":"true"}}), "invalid type"),
    ] {
        for scoped in [false, true] {
            let mut project = project.clone();
            if scoped {
                project["landing"]["lanes"]["staging"]["merge"] =
                    json!({"repositories":repositories});
            } else {
                project["landing"]["merge"]["repositories"] = repositories.clone();
            }
            let error = repository_merge_plan(&f, &project, "staging")
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }
    let plan = repository_merge_plan(&f, &project, "staging").unwrap();
    for (policy, expected) in [
        (json!({"typo":{"enabled":true}}), "unknown repository"),
        (json!({"tools":{"mode":"typo"}}), "unknown variant"),
        (json!({"tools":{"enable":true}}), "unknown field"),
        (json!({"tools":{"enabled":null}}), "invalid type: null"),
        (json!({"tools":{"mode":null}}), "invalid type: null"),
    ] {
        let mut edited = plan.clone();
        edited["merge"]["repositories"] = policy;
        let result = validation(&edited, Some(&f.bundle), Some(&project));
        assert_eq!(result["valid"], false);
        assert!(result["errors"].to_string().contains(expected), "{result}");
    }
}

#[test]
fn repository_merge_review_exceptions_preserve_refusals_and_terminal_coverage() {
    let (mut f, mut project) = repository_merge_fixture(true);
    let production = repository_merge_plan(&f, &project, "production").unwrap();
    let mut omitted = production.clone();
    omitted["steps"] = json!([{"id":"inspect","repoId":"app","type":"run","command":["true"],"effect":"read_only"}]);
    let result = validation(&omitted, Some(&f.bundle), Some(&project));
    assert_eq!(result["valid"], false);
    assert!(result["errors"]
        .to_string()
        .contains("terminal plan omits changed repository tools"));
    let mut disabled = production.clone();
    disabled["merge"]["repositories"]["tools"]["enabled"] = json!(false);
    assert!(
        validation(&disabled, Some(&f.bundle), Some(&project))["errors"]
            .to_string()
            .contains("merge.enabled false")
    );
    let mut wrong_mode = production;
    wrong_mode["steps"][0]["type"] = json!("merge_branch");
    assert!(
        validation(&wrong_mode, Some(&f.bundle), Some(&project))["errors"]
            .to_string()
            .contains("requires merge_pr")
    );
    project["landing"]["merge"]["includeUnlisted"] = json!(false);
    assert!(repository_merge_plan(&f, &project, "production")
        .unwrap_err()
        .to_string()
        .contains("excluded"));
    project["landing"]["merge"]
        .as_object_mut()
        .unwrap()
        .remove("includeUnlisted");
    f.bundle["publications"] = json!([]);
    for lane in ["staging", "production"] {
        assert!(repository_merge_plan(&f, &project, lane)
            .unwrap_err()
            .to_string()
            .contains("requires a recorded review"));
    }
    let (f, mut project) = repository_merge_fixture(false);
    project["landing"]["lanes"]["staging"]["branches"]["tools"] = Value::Null;
    assert!(repository_merge_plan(&f, &project, "staging")
        .unwrap_err()
        .to_string()
        .contains("carries none"));
    project["landing"]["lanes"]["production"]["branches"]["tools"] = Value::Null;
    assert!(repository_merge_plan(&f, &project, "production")
        .unwrap_err()
        .to_string()
        .contains("declared terminal but skips"));
    let mut disabled = project.clone();
    disabled["landing"]["lanes"]["staging"]["branches"]["tools"] = json!("main");
    disabled["landing"]["merge"]["repositories"]["tools"]["enabled"] = json!(false);
    assert!(repository_merge_plan(&f, &disabled, "staging")
        .unwrap_err()
        .to_string()
        .contains("No PR publications or project landing deployments"));
    // The accidental review-base collision remains refused without review mode.
    project["landing"]["lanes"]["staging"]["branches"]["tools"] = json!("main");
    project["landing"]["merge"]["repositories"]["tools"]["mode"] = json!("destination");
    assert!(repository_merge_plan(&f, &project, "staging")
        .unwrap_err()
        .to_string()
        .contains("base of its recorded review"));
}

fn sim_git(dir: &std::path::Path, args: &[&str]) -> String {
    let output = crate::git::git_command(dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn sim_repo(dir: &std::path::Path) {
    sim_git(dir, &["init", "--quiet", "--initial-branch=main"]);
    sim_git(dir, &["config", "user.name", "Synthetic"]);
    sim_git(dir, &["config", "user.email", "synthetic@example.invalid"]);
    std::fs::write(dir.join("f.txt"), "base\n").unwrap();
    sim_git(dir, &["add", "."]);
    sim_git(dir, &["commit", "--quiet", "-m", "base"]);
}

fn sim_commit(dir: &std::path::Path, content: &str) -> String {
    std::fs::write(dir.join("f.txt"), content).unwrap();
    sim_git(dir, &["commit", "--quiet", "-am", "change"]);
    sim_git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn simulation_reports_verified_conflicts_only() {
    let temp = std::env::temp_dir().join(journal::unique_id("sim-regression"));
    std::fs::create_dir_all(&temp).unwrap();
    let dir = temp.as_path();
    sim_repo(dir);
    let base = sim_git(dir, &["rev-parse", "HEAD"]);
    sim_git(dir, &["checkout", "--quiet", "-b", "side"]);
    let side = sim_commit(dir, "side\n");
    sim_git(dir, &["checkout", "--quiet", "-b", "target", &base]);
    let tip = sim_commit(dir, "target\n");
    let result =
        super::mergeability::simulate_merge(dir, "repo", None, &side, "target", &tip).unwrap();
    assert_eq!(result.conflicts, vec!["f.txt".to_owned()]);
    sim_git(dir, &["checkout", "--quiet", "-b", "clean", &base]);
    std::fs::write(dir.join("distinct.txt"), "clean\n").unwrap();
    sim_git(dir, &["add", "."]);
    sim_git(dir, &["commit", "--quiet", "-m", "clean"]);
    let clean = sim_git(dir, &["rev-parse", "HEAD"]);
    sim_git(dir, &["checkout", "--quiet", "target"]);
    let result =
        super::mergeability::simulate_merge(dir, "repo", None, &clean, "target", &tip).unwrap();
    assert!(result.conflicts.is_empty());
    assert!(!result.contained);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn simulation_preserves_mixed_case_driver_and_common_info_attributes() {
    let temp = std::env::temp_dir().join(journal::unique_id("sim-regression"));
    std::fs::create_dir_all(&temp).unwrap();
    let dir = temp.as_path();
    sim_repo(dir);
    let base = sim_git(dir, &["rev-parse", "HEAD"]);
    sim_git(dir, &["checkout", "--quiet", "-b", "side"]);
    let side = sim_commit(dir, "side\n");
    sim_git(dir, &["checkout", "--quiet", "-b", "target", &base]);
    let tip = sim_commit(dir, "target\n");
    let worktree = dir.join("linked");
    sim_git(
        dir,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            worktree.to_str().unwrap(),
            &tip,
        ],
    );
    // First prove the fixture conflicts without the untracked attributes.
    let conflict =
        super::mergeability::simulate_merge(&worktree, "repo", None, &side, "target", &tip)
            .unwrap();
    assert_eq!(conflict.conflicts, vec!["f.txt"]);
    sim_git(dir, &["config", "merge.KeepTarget.driver", "true"]);
    let attributes = sim_git(&worktree, &["rev-parse", "--git-path", "info/attributes"]);
    let attributes = worktree.join(attributes);
    std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
    std::fs::write(attributes, "f.txt merge=KeepTarget\n").unwrap();
    let result =
        super::mergeability::simulate_merge(&worktree, "repo", None, &side, "target", &tip)
            .unwrap();
    assert!(result.conflicts.is_empty());
    assert!(!result.contained);
    assert_eq!(sim_git(&worktree, &["rev-parse", "HEAD"]), tip);
    assert!(sim_git(&worktree, &["status", "--porcelain"]).is_empty());
    // The actual linked-worktree merge must agree with the isolated probe.
    sim_git(&worktree, &["merge", "--no-ff", "--no-commit", &side]);
    assert!(sim_git(&worktree, &["diff", "--name-only", "--diff-filter=U"]).is_empty());
    assert_eq!(
        std::fs::read_to_string(worktree.join("f.txt"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["target"]
    );
    sim_git(&worktree, &["merge", "--abort"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn simulation_fails_closed_on_unrelated_histories() {
    let temp = std::env::temp_dir().join(journal::unique_id("sim-regression"));
    std::fs::create_dir_all(&temp).unwrap();
    let dir = temp.as_path();
    sim_repo(dir);
    let source = sim_git(dir, &["rev-parse", "HEAD"]);
    sim_git(dir, &["checkout", "--quiet", "--orphan", "orphan"]);
    sim_git(dir, &["rm", "--cached", "-r", "."]);
    std::fs::write(dir.join("orphan.txt"), "orphan\n").unwrap();
    sim_git(dir, &["add", "."]);
    sim_git(dir, &["commit", "--quiet", "-m", "orphan"]);
    let orphan = sim_git(dir, &["rev-parse", "HEAD"]);
    let error = super::mergeability::simulate_merge(dir, "repo", None, &source, "orphan", &orphan)
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("refusing to merge unrelated histories")
            || message.contains("without reportable conflicts"),
        "{message}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn simulation_fails_closed_on_missing_source() {
    let dir = std::env::temp_dir().join(journal::unique_id("sim-missing"));
    std::fs::create_dir_all(&dir).unwrap();
    sim_repo(&dir);
    let tip = sim_commit(&dir, "tip\n");
    // A repository with no origin cannot produce the requested object: the
    // fetch fails and the simulation must not call the merge clean.
    let error = super::mergeability::simulate_merge(
        &dir,
        "repo",
        None,
        "0000000000000000000000000000000000000001",
        "master",
        &tip,
    )
    .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("fetch") || message.contains("source"),
        "{message}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn effective_required_checks_bundle_pins_integration_heads() {
    let bundle = json!({"repos": [
        {"id": "a", "headSha": "1111111111111111111111111111111111111111", "worktreePath": "/tmp/a", "checkoutMode": "worktree"},
        {"id": "b", "headSha": "2222222222222222222222222222222222222222", "worktreePath": null, "checkoutMode": "inPlace"}
    ]});
    let plan = json!({"integrationSources": {"a": {"branch": "compat", "sha": "3333333333333333333333333333333333333333"}}});
    let effective = super::mergeability::effective_required_checks_bundle(&plan, &bundle);
    assert_eq!(
        effective["repos"][0]["headSha"],
        "3333333333333333333333333333333333333333"
    );
    assert!(effective["repos"][0]["worktreePath"].is_null());
    assert_eq!(effective["repos"][0]["checkoutMode"], "worktree");
    // Untouched repositories keep their recorded state.
    assert_eq!(
        effective["repos"][1]["headSha"],
        "2222222222222222222222222222222222222222"
    );
    assert_eq!(effective["repos"][1]["checkoutMode"], "inPlace");
}

#[test]
fn execution_validation_rejects_undeclared_repositories() {
    let mut f = Fixture::new();
    f.plan["requiredExecutorVersion"] = json!("0.4");
    f.plan["requiredCapabilities"] = json!(["repository-sequence"]);
    f.plan["execution"] = json!({"mode": "repository_sequence", "repoOrder": ["other"]});
    f.plan["workflow"] = json!({"sequence": [{"step": "deploy"}]});
    f.plan["steps"] = json!([deploy("deploy", "pass")]);
    let result = super::graph::validation(&f.plan, None, None);
    assert!(result["valid"] != true);
    assert!(result["errors"]
        .to_string()
        .contains("does not declare repository service"));
}

/// Answers each `check_runs` from a script: `Err` for a failed reading,
/// otherwise the bucket of a single check named `build`.
struct ScriptedChecks(std::cell::RefCell<Vec<Option<&'static str>>>);

impl crate::providers::Forge for ScriptedChecks {
    fn id(&self) -> &'static str {
        "scripted"
    }
    fn review_kind(&self) -> &'static str {
        "pull_request"
    }
    fn cli(&self) -> &'static str {
        "scripted"
    }
    fn repo_full_name(&self, _: &str) -> Option<String> {
        None
    }
    fn find_existing(
        &self,
        _: &crate::providers::PrTarget,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Option<crate::providers::PullRequest>> {
        unimplemented!()
    }
    fn create(
        &self,
        _: &crate::providers::PrTarget,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: bool,
    ) -> anyhow::Result<String> {
        unimplemented!()
    }
    fn view(
        &self,
        _: &crate::providers::PrTarget,
        _: &str,
    ) -> anyhow::Result<crate::providers::PullRequest> {
        unimplemented!()
    }
    fn merged_revision(
        &self,
        _: &crate::providers::PrTarget,
        _: &str,
    ) -> anyhow::Result<Option<String>> {
        unimplemented!()
    }
    fn edit_body(&self, _: &crate::providers::PrTarget, _: &str, _: &str) -> anyhow::Result<()> {
        unimplemented!()
    }
    fn edit_title(&self, _: &crate::providers::PrTarget, _: &str, _: &str) -> anyhow::Result<()> {
        unimplemented!()
    }
    fn merge(
        &self,
        _: &crate::providers::PrTarget,
        _: &str,
        _: &str,
        _: bool,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        unimplemented!()
    }
    fn check_runs(
        &self,
        _: &crate::providers::PrTarget,
        _: &str,
        _: bool,
    ) -> anyhow::Result<Vec<crate::providers::CheckRun>> {
        let mut script = self.0.borrow_mut();
        let answer = if script.len() > 1 {
            script.remove(0)
        } else {
            script[0]
        };
        match answer {
            None => anyhow::bail!("HTTP 502: Bad Gateway"),
            Some(bucket) => Ok(vec![crate::providers::CheckRun {
                name: "build".into(),
                state: None,
                bucket: Some(bucket.into()),
                url: None,
            }]),
        }
    }
}

fn wait_scripted(script: Vec<Option<&'static str>>, timeout: u64) -> anyhow::Result<()> {
    merge::wait_for_checks(
        &ScriptedChecks(std::cell::RefCell::new(script)),
        &crate::providers::PrTarget::checkout("."),
        "https://forge.example/acme/app/pulls/1",
        true,
        timeout,
        1,
    )
}

#[test]
fn a_check_wait_reads_again_after_failed_readings() {
    wait_scripted(vec![None, None, Some("pass")], 60).unwrap();
    wait_scripted(vec![None, Some("pending"), None, None, Some("pass")], 60).unwrap();
}

#[test]
fn a_check_wait_gives_up_after_three_failed_readings_in_a_row() {
    let error = format!(
        "{:#}",
        wait_scripted(vec![None, None, None, Some("pass")], 60).unwrap_err()
    );
    assert!(error.contains("failed 3 times in a row"), "{error}");
    assert!(error.contains("HTTP 502"), "{error}");
}

#[test]
fn a_check_wait_that_times_out_on_a_failed_reading_names_its_error() {
    let error = format!("{:#}", wait_scripted(vec![None], 0).unwrap_err());
    assert!(error.contains("timed out waiting for checks"), "{error}");
    assert!(error.contains("HTTP 502"), "{error}");
    let failing = format!(
        "{:#}",
        wait_scripted(vec![None, Some("fail")], 60).unwrap_err()
    );
    assert!(failing.contains("check `build` failed"), "{failing}");
}

#[test]
fn the_landing_contract_names_every_field_a_generated_plan_has() {
    let contract = include_str!("../../../../docs/landing-implementation-contract.md");
    let f = Fixture::new();
    let mut project = serde_json::to_value(crate::model::KnitProject::new(
        "synthetic-project".into(),
        crate::time::now_iso(),
    ))
    .unwrap();
    project["repos"] = json!([{"id":"service","path":"portable","baseBranch":"main"}]);
    project["landing"] = json!({"deployments":[{"id":"release","repoId":"service","whenChanged":["*"],"command":["true"]}]});
    let active = crate::store::ActiveBundle::unlocked(
        f.dir.clone(),
        f.dir.join("bundle.json"),
        serde_json::from_value(f.bundle.clone()).unwrap(),
    );
    let plan = generate::build(&active, &f.bundle, &project, None, None, None).unwrap();
    let existing: Vec<&str> = contract
        .split_once("The existing plan fields remain: ")
        .and_then(|(_, rest)| rest.split_once('.'))
        .map(|(list, _)| list.split([',', '/']).map(str::trim).collect())
        .unwrap_or_default();
    let missing: Vec<&String> = plan
        .as_object()
        .unwrap()
        .keys()
        .filter(|key| {
            !existing.contains(&key.as_str())
                && !contract.contains(&format!("`{key}`"))
                && !contract.contains(&format!("`{key}: "))
        })
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
}

#[test]
fn absent_recipes_match_the_empty_host_recipe_but_not_real_changes() {
    let local = json!({"id":"demo","repos":[{"id":"app","baseBranch":"main"}]});
    let mut host = json!({"id":"demo","repos":[{"id":"app","baseBranch":"main","remote":null,"sourceRemote":null,"targetRemote":null}],"landing":{}});
    assert_eq!(project_fingerprint(&local), project_fingerprint(&host));
    let plan = json!({"projectFingerprint":project_fingerprint(&local),"projectShape":project_shape(&local)});
    let mut previous_shape = project_shape(&host);
    previous_shape["landing"] = json!({});
    let previous = json!({"projectFingerprint":canonical_hash(&previous_shape)});
    assert!(!project_fingerprint_is_stale(&previous, &local));
    host["landing"] = json!({"maxParallel":2});
    assert!(project_fingerprint_is_stale(&previous, &host));
    host["landing"] = json!({});
    host["repos"][0]["targetRemote"] = json!("https://private-value@example.test/repo");
    assert!(project_fingerprint_is_stale(&plan, &host));
    let error = stale_project(&plan, &host);
    assert!(
        error.contains("target remote") && !error.contains("private-value"),
        "{error}"
    );
}
