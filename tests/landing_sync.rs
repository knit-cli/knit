mod common;
use common::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
fn hash(v: &Value) -> String {
    format!("{:x}", Sha256::digest(serde_json::to_vec(v).unwrap()))
}
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

static EXECUTION_LOCK: Mutex<()> = Mutex::new(());

struct Server {
    url: String,
    state: Arc<Mutex<Value>>,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}
impl Server {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(json!({"plans":[],"runs":[],"landing":{}})));
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, done) = (state.clone(), stop.clone());
        let handle = thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let request = line.clone();
                counter.fetch_add(1, Ordering::Relaxed);
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            length = v.trim().parse::<usize>().unwrap();
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let mut state = shared.lock().unwrap();
                let mut code = 200;
                let mut message = "conflicting revision".to_owned();
                let mut response = None;
                let recipes = request.contains("/api/v1/projects/demo/landing-recipes ");
                let executing = state["execution"] == true;
                if request.contains("/api/v1/projects/demo/export") {
                    response =
                        Some(json!({"project":{"slug":"demo"},"repositories":[],"bundles":[]}));
                } else if state["hostDir"].is_string() && request.contains("/api/v1/projects/demo ")
                {
                    if request.starts_with("PATCH ") {
                        let update: Value = serde_json::from_slice(&body).unwrap();
                        state["project"] = update["metadata"]["knitProject"].clone();
                    }
                    response = Some(
                        json!({"id":"demo","slug":"demo","metadata":{"knitProject":state["project"]}}),
                    );
                } else if state["hostDir"].is_string() && request.contains("/repositories ") {
                    response = Some(json!({}));
                } else if state["hostDir"].is_string() && request.contains("/landing-ownership ") {
                    state["claimed"] = json!(true);
                    code = 409;
                    message = "fixture stopped before merge".into();
                } else if executing && request.contains("/landing-ownership ") {
                    let payload: Value = serde_json::from_slice(&body).unwrap();
                    state["ownership"] = json!({"id":"lease", "token":"test-token"});
                    state["boundRun"] = payload["runIdentity"].clone();
                    response = Some(state["ownership"].clone());
                } else if executing && request.starts_with("DELETE ") {
                    assert!(
                        state["boundRun"].is_string(),
                        "release requires a bound receipt"
                    );
                    state["ownership"] = Value::Null;
                    state["releases"] = json!(state["releases"].as_u64().unwrap_or(0) + 1);
                    response = Some(json!({}));
                } else if executing
                    && (request.contains("/api/v1/projects/demo ")
                        || request.contains("/projects/demo/bundles "))
                {
                    response = Some(json!({"id":"demo", "slug":"demo"}));
                } else if executing && request.contains("/bundles/demo/artifacts ") {
                    if state["hostDir"].is_string() {
                        let artifact: Value = serde_json::from_slice(&body).unwrap();
                        state["bundle"] = artifact["payload"].clone();
                    }
                    response = Some(json!({"id":"artifact", "artifactHash":"synthetic"}));
                } else if executing && request.contains("/projects/demo/history-events ") {
                    response = Some(json!({"insertedCount":0, "skippedCount":0}));
                } else if recipes {
                    if request.starts_with("PUT ") {
                        let payload: Value = serde_json::from_slice(&body).unwrap();
                        if payload["expectedHash"] != hash(&state["landing"]) {
                            code = 409;
                        } else {
                            state["landing"] = payload["landing"].clone();
                        }
                    }
                } else if !request.contains("/api/v1/projects/demo/landing-artifacts ") {
                    code = 404;
                } else if request.starts_with("POST ") {
                    let payload: Value = serde_json::from_slice(&body).unwrap();
                    let mut imported = state.clone();
                    if state["failCompletedSyncOnce"] == true
                        && payload["plans"]
                            .as_array()
                            .is_some_and(|plans| !plans.is_empty())
                    {
                        state["failCompletedSyncOnce"] = json!(false);
                        code = 503;
                    }
                    for p in payload["plans"].as_array().unwrap() {
                        if code != 200 {
                            break;
                        }
                        if let Some(dir) = state["hostDir"].as_str() {
                            // A fresh revision must validate against the current host inputs.
                            assert!(
                                p["projectSnapshot"].is_null() && p["bundleSnapshot"].is_null()
                            );
                            let dir = Path::new(dir);
                            write(&dir.join("project.json"), &state["project"]);
                            write(&dir.join("bundle.json"), &state["bundle"]);
                            write(&dir.join("plan.json"), &p["plan"]);
                            let output = knit_command(
                                dir,
                                [
                                    "land",
                                    "validate",
                                    "--plan",
                                    "plan.json",
                                    "--from-artifact",
                                    "bundle.json",
                                    "--project-file",
                                    "project.json",
                                    "--json",
                                ],
                                &[],
                            )
                            .output()
                            .unwrap();
                            let result: Value = serde_json::from_slice(&output.stdout).unwrap();
                            if result["valid"] != true {
                                code = 422;
                                message = result["errors"].to_string();
                                break;
                            }
                        }
                        if state["rejectUnsnapshottedPlan"] == true
                            && (p["bundleSnapshot"].is_null() || p["projectSnapshot"].is_null())
                        {
                            code = 422;
                            break;
                        }
                        // A host running an older Knit validates a recorded
                        // merge order as configuration being written.
                        let snapshot = &p["projectSnapshot"];
                        let absent = snapshot["landing"]["merge"]["repoOrder"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find(|id| {
                                !snapshot["repos"]
                                    .as_array()
                                    .is_some_and(|repos| repos.iter().any(|r| r["id"] == **id))
                            });
                        if let (true, Some(id)) = (state["rejectRecordedOrder"] == true, absent) {
                            code = 422;
                            message = format!(
                                "repoOrder names unknown project repository `{}`",
                                id.as_str().unwrap()
                            );
                            break;
                        }
                        if let Some(known) = imported["plans"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|c| c["hash"] == p["hash"])
                        {
                            if known["revision"] != p["revision"]
                                || known["parentHash"] != p["parentHash"]
                            {
                                code = 409;
                                break;
                            }
                            continue;
                        }
                        let current =
                            imported["plans"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .rev()
                                .find(|c| {
                                    c["bundleSlug"] == p["bundleSlug"]
                                        && c["plan"]["lane"] == p["plan"]["lane"]
                                        && c["plan"]["targetBranch"] == p["plan"]["targetBranch"]
                                });
                        if current.map(|c| &c["hash"]).unwrap_or(&Value::Null) != &p["parentHash"]
                            || p["revision"]
                                != current.map_or(1, |c| c["revision"].as_u64().unwrap() + 1)
                            || p["hash"] != hash(&p["plan"])
                            || p["bundleSlug"] != p["plan"]["bundleId"]
                        {
                            code = 409;
                            break;
                        }
                        imported["plans"].as_array_mut().unwrap().push(p.clone());
                    }
                    if code == 200 {
                        for r in payload["runs"].as_array().unwrap() {
                            if executing {
                                let owned = !payload["ownership"].is_null()
                                    && payload["ownership"] == imported["ownership"];
                                let old = imported["runs"]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .find(|old| old["run"]["id"] == r["run"]["id"]);
                                // Match the host: a fresh claim cannot adopt an
                                // already-imported unowned execution identity.
                                if (owned && imported["boundRun"].is_null() && old.is_some())
                                    || (!owned && old.is_some_and(|old| old != r))
                                {
                                    code = 409;
                                    break;
                                }
                                if owned && imported["failReceiptOnce"] == true {
                                    state["failReceiptOnce"] = json!(false);
                                    code = 503;
                                    break;
                                }
                                if owned {
                                    imported["boundRun"] = r["run"]["id"].clone();
                                }
                                imported["uploads"].as_array_mut().unwrap().push(json!({
                                    "owned":owned,"run":r["run"]
                                }));
                                imported["runs"]
                                    .as_array_mut()
                                    .unwrap()
                                    .retain(|old| old["run"]["id"] != r["run"]["id"]);
                            }
                            if !imported["plans"].as_array().unwrap().iter().any(|p| {
                                p["hash"] == r["run"]["planHash"]
                                    && p["bundleSlug"] == r["bundleSlug"]
                            }) {
                                code = 409;
                                break;
                            }
                            if !imported["runs"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|old| old["run"]["id"] == r["run"]["id"])
                            {
                                imported["runs"].as_array_mut().unwrap().push(r.clone());
                            }
                        }
                    }
                    if code == 200 {
                        *state = imported;
                    }
                }
                let output = if code == 200 {
                    if let Some(response) = response {
                        json!({"data":response})
                    } else if recipes {
                        json!({"data":{"landing":state["landing"],"hash":hash(&state["landing"])}})
                    } else {
                        json!({"data":*state})
                    }
                } else {
                    json!({"error":{"message":message}})
                }
                .to_string();
                write!(stream,"HTTP/1.1 {code} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{output}",output.len()).unwrap();
            }
        });
        Self {
            url,
            state,
            requests,
            stop,
            handle: Some(handle),
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.handle.take().unwrap().join();
    }
}
fn write(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}
fn setup(root: &Path, url: &str) {
    fs::create_dir_all(root).unwrap();
    knit(root, ["init", "demo"]);
    knit(root, ["remote", "add", "hosted", url]);
    knit(root, ["remote", "token", "hosted", "synthetic-token"]);
    write(
        &root.join(".knit/bundles/demo.bundle.json"),
        &json!({"id":"demo","projectId":"demo"}),
    );
}
#[test]
fn plans_roundtrip_and_cas_preserve_concurrent_local_edits_without_pushing_branches() {
    let server = Server::new();
    let dir = unique_temp_dir();
    let a = dir.join("a");
    let b = dir.join("b");
    setup(&a, &server.url);
    setup(&b, &server.url);
    let rel = ".knit/land-plans/demo.land.json";
    let mut plan = json!({"schemaVersion":"0.2","kind":"KnitLandPlan","id":"plan-demo","bundleId":"demo","steps":[{"id":"deploy","command":["original"]}]});
    write(&a.join(rel), &plan);
    knit(&a, ["sync", "push", "--plans", "--remote", "hosted"]);
    knit(&b, ["sync", "pull", "--plans", "--remote", "hosted"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(b.join(rel)).unwrap()).unwrap(),
        plan
    );
    plan["steps"][0]["command"] = json!(["first-editor"]);
    write(&a.join(rel), &plan);
    knit(&a, ["sync", "push", "--plans", "--remote", "hosted"]);
    let mut other = plan.clone();
    other["steps"][0]["command"] = json!(["second-editor"]);
    write(&b.join(rel), &other);
    assert!(knit_fails(&b, ["sync", "push", "--plans", "--remote", "hosted"]).contains("409"));
    assert!(
        knit_fails(&b, ["sync", "pull", "--plans", "--remote", "hosted"])
            .contains("Local file preserved")
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(b.join(rel)).unwrap()).unwrap(),
        other
    );
    assert_eq!(
        server.state.lock().unwrap()["plans"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        fs::read_dir(b.join(".knit/land-plans/conflicts"))
            .unwrap()
            .count(),
        1
    );
    // No git repos exist in these workspaces: any accidental branch push would fail.
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn synchronized_execution_refuses_an_unavailable_ownership_authority_before_commands() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let dir = unique_temp_dir();
    let workspace = dir.join("workspace");
    setup(&workspace, &server.url);
    let service = workspace.join("service");
    init_repo(&service, "service");
    let head = git(&service, ["rev-parse", "HEAD"]);
    let mut bundle = serde_json::to_value(knit::model::ChangeGroup::new(
        "demo".into(),
        "Synthetic landing".into(),
        "2026-01-01T00:00:00Z".into(),
    ))
    .unwrap();
    bundle["projectId"] = json!("demo");
    bundle["repos"] = json!([{"id":"service","path":service,"baseBranch":"main","baseSha":head.trim(),"headSha":head.trim()}]);
    write(&workspace.join(".knit/bundles/demo.bundle.json"), &bundle);
    let project_path = workspace.join(".knit/projects/demo.project.json");
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["repos"] = json!([{"id":"service","path":service,"baseBranch":"main"}]);
    project["landing"] = json!({"steps":[{"id":"verify","type":"run","repoId":"service","effect":"read_only","command":["git","rev-parse","HEAD"]}]});
    write(&project_path, &project);
    server.state.lock().unwrap()["landing"] = project["landing"].clone();
    let plan_path = workspace.join(".knit/land-plans/demo.land.json");
    knit(
        &workspace,
        [
            "land",
            "plan",
            "--from-artifact",
            ".knit/bundles/demo.bundle.json",
            "--project-file",
            ".knit/projects/demo.project.json",
            "--out",
            plan_path.to_str().unwrap(),
        ],
    );
    knit(
        &workspace,
        ["sync", "push", "--plans", "--remote", "hosted"],
    );
    write(&workspace.join("roots.json"), &json!({"service":service}));
    let result = knit_fails(
        &workspace,
        [
            "land",
            "apply",
            "--plan",
            plan_path.to_str().unwrap(),
            "--from-artifact",
            ".knit/bundles/demo.bundle.json",
            "--project-file",
            ".knit/projects/demo.project.json",
            "--repo-roots",
            "roots.json",
            "--run-out",
            "run.json",
            "--out",
            "out.json",
        ],
    );
    assert!(result.contains("404"), "{result}");
    assert!(
        !workspace.join("run.json").exists(),
        "Execution must not start without ownership"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recipe_sync_preserves_other_project_fields_and_conflicting_edits() {
    let server = Server::new();
    let dir = unique_temp_dir();
    let a = dir.join("a");
    let b = dir.join("b");
    setup(&a, &server.url);
    setup(&b, &server.url);
    for root in [&a, &b] {
        knit(root, ["sync", "pull", "--plans", "--remote", "hosted"]);
    }
    let rel = ".knit/projects/demo.project.json";
    let mut first: Value = serde_json::from_slice(&fs::read(a.join(rel)).unwrap()).unwrap();
    first["landing"] = json!({"maxParallel":2});
    write(&a.join(rel), &first);
    knit(&a, ["sync", "push", "--plans", "--remote", "hosted"]);
    let mut second: Value = serde_json::from_slice(&fs::read(b.join(rel)).unwrap()).unwrap();
    second["commands"] = json!({"check":{"command":["true"]}});
    write(&b.join(rel), &second);
    knit(&b, ["sync", "pull", "--plans", "--remote", "hosted"]);
    second = serde_json::from_slice(&fs::read(b.join(rel)).unwrap()).unwrap();
    assert_eq!(second["landing"], first["landing"]);
    assert_eq!(second["commands"]["check"]["command"], json!(["true"]));
    first["landing"]["maxParallel"] = json!(3);
    write(&a.join(rel), &first);
    knit(&a, ["sync", "push", "--plans", "--remote", "hosted"]);
    second["landing"]["maxParallel"] = json!(4);
    write(&b.join(rel), &second);
    assert!(knit_fails(&b, ["sync", "push", "--plans", "--remote", "hosted"]).contains("409"));
    assert!(
        knit_fails(&b, ["sync", "pull", "--plans", "--remote", "hosted"])
            .contains("Project preserved")
    );
    let retained: Value = serde_json::from_slice(&fs::read(b.join(rel)).unwrap()).unwrap();
    assert_eq!(retained, second);
    assert_eq!(
        fs::read_dir(b.join(".knit/landing-sync/conflicts"))
            .unwrap()
            .count(),
        1
    );
    fs::remove_dir_all(dir).unwrap();
}

fn offline_history(root: &Path, server: &Server) -> (Value, Value, Value, Value) {
    offline_history_recipes(root, server, false)
}
fn offline_history_recipes(
    root: &Path,
    server: &Server,
    change_recipe: bool,
) -> (Value, Value, Value, Value) {
    setup(root, &server.url);
    fs::create_dir_all(root.join("service")).unwrap();
    let mut bundle = serde_json::to_value(knit::model::ChangeGroup::new(
        "demo".into(),
        "Synthetic offline landing".into(),
        "2026-01-01T00:00:00Z".into(),
    ))
    .unwrap();
    bundle["projectId"] = json!("demo");
    bundle["repos"] = json!([{"id":"service","path":root.join("service"),"baseBranch":"main"}]);
    write(&root.join(".knit/bundles/demo.bundle.json"), &bundle);
    let project_file = root.join(".knit/projects/demo.project.json");
    let mut project: Value = serde_json::from_slice(&fs::read(&project_file).unwrap()).unwrap();
    project["repos"] = json!([{"id":"service","path":root.join("service"),"baseBranch":"main"}]);
    project["landing"] = json!({"steps":[{"id":"inspect","type":"run","repoId":"service","effect":"read_only","command":["git","--version"]}]});
    write(&project_file, &project);
    server.state.lock().unwrap()["landing"] = project["landing"].clone();
    let plan_file = ".knit/land-plans/demo.land.json";
    knit(
        root,
        [
            "land",
            "plan",
            "--from-artifact",
            ".knit/bundles/demo.bundle.json",
            "--project-file",
            ".knit/projects/demo.project.json",
            "--out",
            plan_file,
        ],
    );
    let mut a: Value = serde_json::from_slice(&fs::read(root.join(plan_file)).unwrap()).unwrap();
    a["createdAt"] = json!("2026-01-01T00:00:00Z");
    let project_a = project.clone();
    let mut b = a.clone();
    if change_recipe {
        project["landing"]["maxParallel"] = json!(2);
        write(&project_file, &project);
        knit(
            root,
            [
                "land",
                "plan",
                "--force",
                "--from-artifact",
                ".knit/bundles/demo.bundle.json",
                "--project-file",
                ".knit/projects/demo.project.json",
                "--out",
                plan_file,
            ],
        );
        b = serde_json::from_slice(&fs::read(root.join(plan_file)).unwrap()).unwrap();
        server.state.lock().unwrap()["landing"] = project["landing"].clone();
    }
    b["createdAt"] = json!("2026-01-02T00:00:00Z");
    b["maxParallel"] = json!(2);
    write(
        &root.join("roots.json"),
        &json!({"service":root.join("service")}),
    );
    for (plan, name, date) in [
        (&a, "z-first", "2026-01-01T01:00:00Z"),
        (&b, "a-second", "2026-01-02T01:00:00Z"),
    ] {
        write(
            &project_file,
            if name == "z-first" {
                &project_a
            } else {
                &project
            },
        );
        write(&root.join(plan_file), plan);
        let run_file = format!(".knit/land-runs/{name}.run.json");
        knit(
            root,
            [
                "land",
                "apply",
                "--plan",
                plan_file,
                "--from-artifact",
                ".knit/bundles/demo.bundle.json",
                "--project-file",
                ".knit/projects/demo.project.json",
                "--repo-roots",
                "roots.json",
                "--run-out",
                &run_file,
                "--out",
                "output.bundle.json",
            ],
        );
        let mut run: Value =
            serde_json::from_slice(&fs::read(root.join(&run_file)).unwrap()).unwrap();
        run["createdAt"] = json!(date);
        write(&root.join(run_file), &run);
    }
    (a, b, bundle, project)
}

#[test]
fn first_sync_includes_executed_revisions_snapshots_and_idempotent_history() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    let (a, b, bundle, project) = offline_history(&root, &server);
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    let imported = server.state.lock().unwrap().clone();
    assert_eq!(imported["plans"].as_array().unwrap().len(), 2);
    for (index, plan) in [&a, &b].into_iter().enumerate() {
        let record = &imported["plans"][index];
        assert_eq!(record["plan"], *plan);
        assert_eq!(record["hash"], hash(plan));
        assert_eq!(record["revision"], index + 1);
        assert_eq!(record["bundleSlug"], "demo");
        assert_eq!(record["bundleSnapshot"], bundle);
        assert_eq!(record["projectSnapshot"], project);
    }
    assert!(imported["plans"][0]["parentHash"].is_null());
    assert_eq!(imported["plans"][1]["parentHash"], hash(&a));
    assert_eq!(imported["runs"].as_array().unwrap().len(), 2);
    let read_plan = || {
        serde_json::from_slice::<Value>(
            &fs::read(root.join(".knit/land-plans/demo.land.json")).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(read_plan(), b);
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert_eq!(*server.state.lock().unwrap(), imported);
    // Lost local index after a successful remote commit must replay exact ancestry.
    for entry in fs::read_dir(root.join(".knit/landing-sync")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|x| x == "json") {
            fs::remove_file(path).unwrap();
        }
    }
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert_eq!(*server.state.lock().unwrap(), imported);
    assert_eq!(read_plan(), b);
    // Re-authoring a known older hash does not create a fictitious revision 3.
    write(&root.join(".knit/land-plans/demo.land.json"), &a);
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert_eq!(*server.state.lock().unwrap(), imported);
    assert_eq!(read_plan(), a);
    write(&root.join(".knit/land-plans/demo.land.json"), &b);
    // Pull keeps snapshot envelopes, not just plan JSON, and does not rewind B.
    knit(&root, ["sync", "pull", "--plans", "--remote", "hosted"]);
    let sidecar = root.join(format!(
        ".knit/land-plans/revisions/demo/{}.record.json",
        hash(&a)
    ));
    let retained: Value = serde_json::from_slice(&fs::read(sidecar).unwrap()).unwrap();
    assert_eq!(retained["bundleSnapshot"], bundle);
    assert_eq!(retained["projectSnapshot"], project);
    assert_eq!(read_plan(), b);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn tampered_embedded_plan_keeps_its_bundle_history_local() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path_of = |root: &Path| root.join(".knit/land-runs/z-first.run.json");
    type Tampering = (&'static str, fn(&mut Value));
    let tamperings: [Tampering; 3] = [
        ("invalid embedded plan hash", |run| {
            run["plan"]["maxParallel"] = json!(999);
        }),
        ("source scope", |run| {
            run["plan"]["sourceProjectId"] = json!("different-project");
            run["planHash"] = json!(hash(&run["plan"]));
        }),
        ("Invalid historical landing source", |run| {
            run["sourceBundle"]["repos"][0]["headSha"] = json!("not-reviewed");
        }),
    ];
    for (reason, tamper) in tamperings {
        let server = Server::new();
        let root = unique_temp_dir();
        offline_history(&root, &server);
        let mut run: Value = serde_json::from_slice(&fs::read(path_of(&root)).unwrap()).unwrap();
        tamper(&mut run);
        write(&path_of(&root), &run);
        let output = knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
        assert!(
            output.contains("Landing history not synced: 1 run of demo:"),
            "{output}"
        );
        assert!(output.contains(reason), "{reason}: {output}");
        if reason == "Invalid historical landing source" {
            assert!(
                output.contains("Invalid historical landing source: The landing run's plan "),
                "{output}"
            );
            assert!(!output.contains("[\""), "{output}");
        }
        let state = server.state.lock().unwrap().clone();
        assert!(
            state["runs"].as_array().unwrap().is_empty(),
            "{reason}: {state}"
        );
        assert!(
            state["plans"].as_array().unwrap().is_empty(),
            "{reason}: {state}"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn a_stale_plan_kept_local_says_whether_its_edits_must_be_made_again() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    let (a, b, _, _) = offline_history(&root, &server);
    let bundle_file = root.join(".knit/bundles/demo.bundle.json");
    let mut bundle: Value = serde_json::from_slice(&fs::read(&bundle_file).unwrap()).unwrap();
    bundle["repos"][0]["headSha"] = json!("c".repeat(40));
    write(&bundle_file, &bundle);
    let plan_file = root.join(".knit/land-plans/demo.land.json");

    write(&plan_file, &b);
    let output = knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert!(
        output.contains("Landing plan not synced: demo: the bundle changed after the plan was generated. Regenerate it with `knit --bundle demo land plan --force`, then make the plan's edits again."),
        "{output}"
    );

    write(&plan_file, &a);
    let output = knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert!(
        output.contains("Landing plan not synced: demo: the bundle changed after the plan was generated. Regenerate it with `knit --bundle demo land plan --force`."),
        "{output}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unknown_history_cannot_be_inserted_before_an_existing_cursor() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    let (_, b, _, _) = offline_history(&root, &server);
    let old = root.join(".knit/land-runs/z-first.run.json");
    let hidden = root.join("old-receipt.saved");
    fs::rename(&old, &hidden).unwrap();
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    let before = server.state.lock().unwrap().clone();
    assert_eq!(before["plans"].as_array().unwrap().len(), 1);
    assert_eq!(before["plans"][0]["hash"], hash(&b));
    fs::rename(hidden, &old).unwrap();
    assert!(
        knit_fails(&root, ["sync", "push", "--plans", "--remote", "hosted"])
            .contains("cannot fabricate immutable ancestry")
    );
    assert_eq!(*server.state.lock().unwrap(), before);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unexecuted_authored_revision_follows_offline_run_history() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    let (_, b, _, _) = offline_history(&root, &server);
    let mut current = b.clone();
    current["maxParallel"] = json!(3);
    write(&root.join(".knit/land-plans/demo.land.json"), &current);
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    let imported = server.state.lock().unwrap().clone();
    assert_eq!(imported["plans"].as_array().unwrap().len(), 3);
    assert_eq!(imported["plans"][2]["revision"], 3);
    assert_eq!(imported["plans"][2]["parentHash"], hash(&b));
    assert_eq!(imported["plans"][2]["plan"], current);
    assert_eq!(imported["runs"].as_array().unwrap().len(), 2);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn completed_history_sync_failure_is_reported_and_retryable() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    let (a, _, bundle, project) = offline_history(&root, &server);
    let original = fs::read(root.join(".knit/land-runs/z-first.run.json")).unwrap();
    server.state.lock().unwrap()["failCompletedSyncOnce"] = json!(true);
    let error = knit_fails(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert!(error.contains("503"), "{error}");
    assert!(server.state.lock().unwrap()["plans"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        fs::read(root.join(".knit/land-runs/z-first.run.json")).unwrap(),
        original
    );
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    let state = server.state.lock().unwrap();
    assert_eq!(state["plans"][0]["hash"], hash(&a));
    assert_eq!(state["plans"][0]["bundleSnapshot"], bundle);
    assert_eq!(state["plans"][0]["projectSnapshot"], project);
    assert_eq!(state["runs"].as_array().unwrap().len(), 2);
    drop(state);
    assert_eq!(
        fs::read(root.join(".knit/land-runs/z-first.run.json")).unwrap(),
        original
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn offline_recipe_revisions_keep_exact_projects_and_resume_preserves_provenance() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    let (a, b, bundle, project_b) = offline_history_recipes(&root, &server, true);
    let read_run = |name: &str| {
        serde_json::from_slice::<Value>(
            &fs::read(root.join(format!(".knit/land-runs/{name}.run.json"))).unwrap(),
        )
        .unwrap()
    };
    let run_a = read_run("z-first");
    let run_b = read_run("a-second");
    assert_ne!(run_a["sourceProject"], run_b["sourceProject"]);
    assert_eq!(run_b["sourceProject"], project_b);
    // Finalization-only resume can receive newer metadata but must not rewrite provenance.
    let mut changed = project_b.clone();
    changed["landing"]["maxParallel"] = json!(7);
    write(&root.join(".knit/projects/demo.project.json"), &changed);
    knit(
        &root,
        [
            "land",
            "apply",
            "--resume",
            "--plan",
            ".knit/land-plans/demo.land.json",
            "--from-artifact",
            ".knit/bundles/demo.bundle.json",
            "--project-file",
            ".knit/projects/demo.project.json",
            "--repo-roots",
            "roots.json",
            "--run-out",
            ".knit/land-runs/a-second.run.json",
            "--out",
            "output.bundle.json",
        ],
    );
    assert_eq!(read_run("a-second")["sourceProject"], project_b);
    write(&root.join(".knit/projects/demo.project.json"), &project_b);
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    let imported = server.state.lock().unwrap().clone();
    assert_eq!(imported["plans"][0]["hash"], hash(&a));
    assert_eq!(imported["plans"][1]["hash"], hash(&b));
    assert_eq!(
        imported["plans"][0]["projectSnapshot"],
        run_a["sourceProject"]
    );
    assert_eq!(imported["plans"][1]["projectSnapshot"], project_b);
    assert_eq!(imported["plans"][0]["bundleSnapshot"], bundle);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_historical_project_refuses_before_any_request_and_an_invalid_one_stays_local() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    let (a, _, bundle, project_b) = offline_history_recipes(&root, &server, true);
    let path = root.join(".knit/land-runs/z-first.run.json");
    let original: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for snapshot in [
        None,
        Some(Value::Null),
        Some(project_b),
        Some(json!({"id":"different"})),
    ] {
        let mut run = original.clone();
        if let Some(snapshot) = snapshot {
            run["sourceProject"] = snapshot;
        } else {
            run.as_object_mut().unwrap().remove("sourceProject");
        }
        write(&path, &run);
        let missing = run.get("sourceProject").is_none();
        if missing {
            let before = server.requests.load(Ordering::Relaxed);
            let error = knit_fails(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
            assert!(error.contains("project snapshot"), "{error}");
            assert_eq!(server.requests.load(Ordering::Relaxed), before);
        } else {
            // A snapshot today's validation refuses keeps that bundle's
            // landing history local and names it, instead of failing the sync.
            let output = knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
            assert!(
                output.contains("Landing history not synced: 1 run of demo:"),
                "{output}"
            );
            assert!(output.contains("project snapshot"), "{output}");
            assert!(!output.contains("[\""), "{output}");
            assert!(server.state.lock().unwrap()["runs"]
                .as_array()
                .unwrap()
                .is_empty());
        }
    }
    // A legacy run can use a retained exact project snapshot despite a newer current recipe.
    let mut legacy = original.clone();
    legacy.as_object_mut().unwrap().remove("sourceProject");
    write(&path, &legacy);
    write(
        &root.join(format!(
            ".knit/land-plans/revisions/demo/{}.record.json",
            hash(&a)
        )),
        &json!({"bundleSlug":"demo","revision":1,"hash":hash(&a),"parentHash":null,"plan":a,"bundleSnapshot":bundle,"projectSnapshot":original["sourceProject"]}),
    );
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert_eq!(
        server.state.lock().unwrap()["plans"][0]["projectSnapshot"],
        original["sourceProject"]
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_run_without_project_snapshot_uses_compatible_current_project() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    let (_, _, _, project) = offline_history(&root, &server);
    for name in ["z-first", "a-second"] {
        let path = root.join(format!(".knit/land-runs/{name}.run.json"));
        let mut run: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        run.as_object_mut().unwrap().remove("sourceProject");
        write(&path, &run);
    }
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    for record in server.state.lock().unwrap()["plans"].as_array().unwrap() {
        assert_eq!(record["projectSnapshot"], project);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn local_finalization_publishes_only_complete_receipts_and_retries_without_execution() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Cover an already-synchronized plan and a plan first pushed by apply.
    for synchronized in [true, false] {
        let server = Server::new();
        // Git for Windows includes the checkout name in its admin path.
        // Keep this fixture root short enough for the generated run checkouts.
        let allocated = unique_temp_dir();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = allocated.with_file_name(format!("ks-{nonce:x}"));
        fs::rename(&allocated, &dir).unwrap();
        let workspace = dir.clone();
        setup(&workspace, &server.url);
        let service = workspace.join("service");
        init_repo(&service, "service");
        let origin = dir.join("origin.git");
        git(&workspace, ["init", "--bare", origin.to_str().unwrap()]);
        git(
            &service,
            ["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&service, ["checkout", "-b", "knit/demo"]);
        git(&service, ["push", "-u", "origin", "knit/demo"]);
        let head = git(&service, ["rev-parse", "HEAD"]).trim().to_string();
        let mut bundle = serde_json::to_value(knit::model::ChangeGroup::new(
            "demo".into(),
            "Synthetic landing".into(),
            "2026-01-01T00:00:00Z".into(),
        ))
        .unwrap();
        bundle["projectId"] = json!("demo");
        bundle["repos"] = json!([{"id":"service","path":service,"worktreePath":service,
            "featureBranch":"knit/demo","baseBranch":"main","baseSha":head,"headSha":head}]);
        write(&workspace.join(".knit/bundles/demo.bundle.json"), &bundle);
        let config_path = workspace.join(".knit/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["activeBundle"] = json!("demo");
        config["pushSync"] = json!(true);
        config["syncRemotes"] = json!(["hosted"]);
        write(&config_path, &config);
        let project_path = workspace.join(".knit/projects/demo.project.json");
        let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
        project["repos"] = json!([{"id":"service","path":service,"baseBranch":"main"}]);
        project["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[{
            "id":"verify","type":"run","repoId":"service","effect":"read_only",
            "command":["git","rev-parse","HEAD"]
        }]});
        write(&project_path, &project);
        {
            let mut state = server.state.lock().unwrap();
            state["execution"] = json!(true);
            state["uploads"] = json!([]);
            state["landing"] = project["landing"].clone();
        }
        let plan_path = workspace.join(".knit/land-plans/demo.land.json");
        knit(
            &workspace,
            ["land", "plan", "--out", plan_path.to_str().unwrap()],
        );
        let mut plan: Value = serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
        plan["terminal"] = json!(false);
        write(&plan_path, &plan);
        if synchronized {
            knit(
                &workspace,
                ["sync", "push", "--plans", "--remote", "hosted"],
            );
        }
        let plan_bytes = fs::read(&plan_path).unwrap();
        let apply = [
            "land",
            "apply",
            "--plan",
            plan_path.to_str().unwrap(),
            "--no-tag",
        ];
        if !synchronized {
            // A plan the authority refuses stops the landing before any step.
            server.state.lock().unwrap()["rejectUnsnapshottedPlan"] = json!(true);
            let refused = knit_fails(&workspace, apply);
            assert!(refused.contains("--no-remote"), "{refused}");
            assert!(
                !workspace.join(".knit/land-runs").exists()
                    || fs::read_dir(workspace.join(".knit/land-runs"))
                        .unwrap()
                        .next()
                        .is_none()
            );
            server.state.lock().unwrap()["rejectUnsnapshottedPlan"] = json!(false);
        }
        knit(&workspace, apply);
        let runs = workspace.join(".knit/land-runs");
        let run_path = fs::read_dir(&runs)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.to_string_lossy().ends_with(".run.json"))
            .unwrap();
        let first: Value = serde_json::from_slice(&fs::read(&run_path).unwrap()).unwrap();
        assert_eq!(first["status"], "succeeded");
        assert_eq!(first["finalized"], true);
        assert!(first["finalization"]["error"].is_null());
        {
            let state = server.state.lock().unwrap();
            assert_eq!(state["plans"].as_array().unwrap().len(), 1);
            assert_eq!(state["uploads"].as_array().unwrap().len(), 1);
            assert_eq!(state["uploads"][0]["owned"], true);
            assert_eq!(state["uploads"][0]["run"], first);
            assert_eq!(state["runs"][0]["run"], first);
        }
        knit(
            &workspace,
            ["sync", "push", "--plans", "--remote", "hosted"],
        );
        knit(
            &workspace,
            ["sync", "pull", "--plans", "--remote", "hosted"],
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&plan_path).unwrap()).unwrap(),
            serde_json::from_slice::<Value>(&plan_bytes).unwrap()
        );
        // A fresh apply of the same plan gets a new receipt. A failed upload
        // leaves ownership available for resume, without repeating its command.
        server.state.lock().unwrap()["failReceiptOnce"] = json!(true);
        let output = knit_fails(&workspace, apply);
        assert!(output.contains("503"), "{output}");
        let second_path = fs::read_dir(&runs)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p != &run_path && p.to_string_lossy().ends_with(".run.json"))
            .unwrap();
        let failed: Value = serde_json::from_slice(&fs::read(&second_path).unwrap()).unwrap();
        assert_eq!(failed["status"], "succeeded");
        assert_eq!(failed["finalization"]["synchronization"], "failed");
        // Ordinary sync cannot publish a changed receipt outside its lease.
        knit(
            &workspace,
            ["sync", "push", "--plans", "--remote", "hosted"],
        );
        assert_eq!(
            server.state.lock().unwrap()["runs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        knit(
            &workspace,
            ["land", "resume", "--run", second_path.to_str().unwrap()],
        );
        let resumed: Value = serde_json::from_slice(&fs::read(&second_path).unwrap()).unwrap();
        assert_eq!(resumed["steps"], failed["steps"]);
        assert_eq!(resumed["finalized"], true);
        assert_eq!(resumed["finalization"]["synchronization"], "succeeded");
        knit(
            &workspace,
            ["sync", "push", "--plans", "--remote", "hosted"],
        );
        knit(
            &workspace,
            ["sync", "pull", "--plans", "--remote", "hosted"],
        );
        let state = server.state.lock().unwrap();
        assert!(state["ownership"].is_null());
        assert_eq!(state["runs"].as_array().unwrap().len(), 2);
        assert_eq!(state["runs"][1]["run"], resumed);
        drop(state);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn paused_gate_uploads_quiescent_receipt_releases_and_reclaims_hosted_ownership() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    setup(&root, &server.url);
    let mut bundle = serde_json::to_value(knit::model::ChangeGroup::new(
        "demo".into(),
        "Synthetic gate".into(),
        "2026-01-01T00:00:00Z".into(),
    ))
    .unwrap();
    bundle["projectId"] = json!("demo");
    write(&root.join(".knit/bundles/demo.bundle.json"), &bundle);
    let config_path = root.join(".knit/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["activeBundle"] = json!("demo");
    write(&config_path, &config);
    let project_path = root.join(".knit/projects/demo.project.json");
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["landing"] = json!({"merge":{"enabled":false},"steps":[{"id":"release","type":"manual","acknowledge":"resume","instructions":"Publish the release."}]});
    write(&project_path, &project);
    {
        let mut state = server.state.lock().unwrap();
        state["execution"] = json!(true);
        state["uploads"] = json!([]);
        state["landing"] = project["landing"].clone();
    }
    knit(&root, ["land", "plan"]);
    knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    knit(&root, ["land", "apply", "--no-remote"]);
    let initial = {
        let state = server.state.lock().unwrap();
        assert!(state["ownership"].is_null());
        assert_eq!(state["releases"], 1);
        let run = state["runs"][0]["run"].clone();
        assert_eq!(run["status"], "paused");
        assert!(run.get("finalized").is_none());
        run
    };
    knit(
        &root,
        [
            "land",
            "resume",
            "--acknowledge",
            "release",
            "--no-remote",
            "--keep-worktrees",
        ],
    );
    {
        let state = server.state.lock().unwrap();
        assert!(state["ownership"].is_null());
        assert_eq!(state["releases"], 2);
        let run = &state["runs"][0]["run"];
        assert_eq!(run["status"], "succeeded");
        assert_eq!(run["id"], initial["id"]);
        assert_eq!(run["planHash"], initial["planHash"]);
    }
    fs::remove_dir_all(root).unwrap();
}

/// A first landing of an unsynced plan that failed under hosted ownership
/// in its one deploy step, `command`.
struct FailedLanding {
    server: Server,
    dir: PathBuf,
    workspace: PathBuf,
    service: PathBuf,
    plan_path: PathBuf,
    run_path: PathBuf,
    failed: Value,
}

fn failed_unsynced_landing(command: Value) -> FailedLanding {
    let server = Server::new();
    let allocated = unique_temp_dir();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = allocated.with_file_name(format!("kr-{nonce:x}"));
    fs::rename(&allocated, &dir).unwrap();
    let workspace = dir.clone();
    setup(&workspace, &server.url);
    let service = workspace.join("service");
    init_repo(&service, "service");
    let origin = dir.join("origin.git");
    git(&workspace, ["init", "--bare", origin.to_str().unwrap()]);
    git(
        &service,
        ["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&service, ["checkout", "-b", "knit/demo"]);
    git(&service, ["push", "-u", "origin", "knit/demo"]);
    let head = git(&service, ["rev-parse", "HEAD"]).trim().to_string();
    let mut bundle = serde_json::to_value(knit::model::ChangeGroup::new(
        "demo".into(),
        "Synthetic landing".into(),
        "2026-01-01T00:00:00Z".into(),
    ))
    .unwrap();
    bundle["projectId"] = json!("demo");
    bundle["repos"] = json!([{"id":"service","path":service,"worktreePath":service,
        "featureBranch":"knit/demo","baseBranch":"main","baseSha":head,"headSha":head}]);
    write(&workspace.join(".knit/bundles/demo.bundle.json"), &bundle);
    let config_path = workspace.join(".knit/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["activeBundle"] = json!("demo");
    config["pushSync"] = json!(true);
    config["syncRemotes"] = json!(["hosted"]);
    write(&config_path, &config);
    let project_path = workspace.join(".knit/projects/demo.project.json");
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["repos"] = json!([{"id":"service","path":service,"baseBranch":"main"}]);
    project["landing"] = json!({"merge":{"enabled":false},"onFailure":"stop","steps":[{
        "id":"deploy","type":"run","repoId":"service","effect":"read_only",
        "command":command
    }]});
    write(&project_path, &project);
    {
        let mut state = server.state.lock().unwrap();
        state["execution"] = json!(true);
        state["uploads"] = json!([]);
        state["landing"] = project["landing"].clone();
    }
    let plan_path = workspace.join(".knit/land-plans/demo.land.json");
    knit(
        &workspace,
        ["land", "plan", "--out", plan_path.to_str().unwrap()],
    );
    let mut plan: Value = serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
    plan["terminal"] = json!(false);
    write(&plan_path, &plan);
    assert!(server.state.lock().unwrap()["plans"]
        .as_array()
        .unwrap()
        .is_empty());

    expect_failure_or_kill(knit_command(
        &workspace,
        [
            "land",
            "apply",
            "--plan",
            plan_path.to_str().unwrap(),
            "--no-tag",
        ],
        &[],
    ));
    let run_path = fs::read_dir(workspace.join(".knit/land-runs"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with(".run.json"))
        .unwrap();
    let failed: Value = serde_json::from_slice(&fs::read(&run_path).unwrap()).unwrap();
    FailedLanding {
        server,
        dir,
        workspace,
        service,
        plan_path,
        run_path,
        failed,
    }
}

#[test]
fn first_run_of_an_unsynced_plan_claims_ownership_so_a_failure_resumes() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let FailedLanding {
        server,
        dir,
        workspace,
        service,
        run_path,
        failed,
        ..
    } = failed_unsynced_landing(json!(["git", "rev-parse", "--verify", "refs/tags/ready"]));
    assert_eq!(failed["status"], "failed");
    {
        let state = server.state.lock().unwrap();
        assert_eq!(state["boundRun"], failed["id"]);
        assert_eq!(state["uploads"][0]["owned"], true);
        assert_eq!(state["uploads"][0]["run"]["id"], failed["id"]);
    }

    git(&service, ["tag", "ready"]);
    knit(
        &workspace,
        [
            "land",
            "resume",
            "--run",
            run_path.to_str().unwrap(),
            "--keep-worktrees",
        ],
    );
    let resumed: Value = serde_json::from_slice(&fs::read(&run_path).unwrap()).unwrap();
    assert_eq!(resumed["id"], failed["id"]);
    assert_eq!(resumed["status"], "succeeded");
    let state = server.state.lock().unwrap();
    assert!(state["ownership"].is_null());
    assert_eq!(state["releases"], 2);
    assert!(state["uploads"]
        .as_array()
        .unwrap()
        .iter()
        .all(|upload| upload["owned"] == true));
    drop(state);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[cfg(unix)]
fn a_regenerated_plan_continues_the_run_that_holds_its_landing_lock() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let FailedLanding {
        server,
        dir,
        workspace,
        plan_path,
        run_path,
        failed,
        ..
    } = failed_unsynced_landing(json!([
        "sh",
        "-c",
        // Knit records the step's process group only after spawning it; a
        // crash before that leaves a lock no landing may take over.
        r#"test -f "$KNIT_ROOT/crashed" && exit 0
touch "$KNIT_ROOT/crashed"
owner="$KNIT_HOME/landing-ownership/owner-$(printf %x "$PPID")-"
tries=0
until grep -qs '"groups":\[[0-9]' "$owner"*.json; do
  tries=$((tries + 1))
  [ "$tries" -lt 3000 ] || exit 1
  sleep 0.01
done
kill -9 "$PPID""#
    ]));
    assert_eq!(
        fs::read_dir(workspace.join(".knit/landing-ownership"))
            .unwrap()
            .count(),
        1,
        "the killed landing keeps its hosted ownership"
    );
    let mut plan: Value = serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
    plan["steps"][0]["timeoutSeconds"] = json!(60);
    write(&plan_path, &plan);

    let applied = knit(
        &workspace,
        [
            "land",
            "apply",
            "--plan",
            plan_path.to_str().unwrap(),
            "--keep-worktrees",
            "--no-tag",
        ],
    );
    let resumed: Value = serde_json::from_slice(&fs::read(&run_path).unwrap()).unwrap();
    assert_eq!(resumed["id"], failed["id"], "{applied}");
    assert_eq!(resumed["planHash"], failed["planHash"]);
    assert_eq!(resumed["status"], "succeeded");
    let runs = fs::read_dir(workspace.join(".knit/land-runs"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().to_string_lossy().ends_with(".run.json"))
        .count();
    assert_eq!(runs, 1);
    assert!(server.state.lock().unwrap()["ownership"].is_null());
    fs::remove_dir_all(dir).unwrap();
}

/// Rewrite the offline runs as if they were made from a project whose merge
/// order named `docs` before `docs` was a repository of the project.
fn record_order_naming_absent_repo(root: &Path) {
    for name in ["z-first", "a-second"] {
        let path = root.join(format!(".knit/land-runs/{name}.run.json"));
        let mut run: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let plan = &mut run["plan"];
        assert_eq!(
            plan["projectFingerprint"],
            json!(hash(&plan["projectShape"]))
        );
        plan["projectShape"]["landing"]["merge"] = json!({"repoOrder":["service","docs"]});
        plan["projectFingerprint"] = json!(hash(&plan["projectShape"]));
        run["planHash"] = json!(hash(&run["plan"]));
        run["sourceProject"]["landing"]["merge"] = json!({"repoOrder":["service","docs"]});
        if name == "a-second" {
            write(&root.join(".knit/land-plans/demo.land.json"), &run["plan"]);
        }
        write(&path, &run);
    }
}

#[test]
fn a_recorded_merge_order_naming_a_repository_the_project_lacked_syncs_and_validates_on_the_host() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    offline_history(&root, &server);
    record_order_naming_absent_repo(&root);
    let output = knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert!(!output.contains("not synced"), "{output}");
    let imported = server.state.lock().unwrap().clone();
    assert_eq!(imported["runs"].as_array().unwrap().len(), 2, "{output}");
    let plans = imported["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 2, "{output}");
    // The host validates each uploaded revision with these exact documents.
    for (index, record) in plans.iter().enumerate() {
        assert_eq!(
            record["projectSnapshot"]["landing"]["merge"]["repoOrder"],
            json!(["service", "docs"])
        );
        let dir = root.join(format!("host-{index}"));
        write(&dir.join("plan.json"), &record["plan"]);
        write(&dir.join("bundle.json"), &record["bundleSnapshot"]);
        write(&dir.join("project.json"), &record["projectSnapshot"]);
        let result = knit(
            &dir,
            [
                "land",
                "validate",
                "--plan",
                "plan.json",
                "--from-artifact",
                "bundle.json",
                "--project-file",
                "project.json",
                "--json",
            ],
        );
        assert!(result.contains(r#""valid":true"#), "{result}");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn authoring_still_refuses_a_merge_order_naming_a_repository_outside_the_project() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    offline_history(&root, &server);
    let project_file = root.join(".knit/projects/demo.project.json");
    let mut project: Value = serde_json::from_slice(&fs::read(&project_file).unwrap()).unwrap();
    project["landing"]["merge"] = json!({"repoOrder":["service","docs"]});
    write(&project_file, &project);
    let today = "repoOrder names unknown project repository `docs`, which is not a repository of project `demo`. If bundles track `docs` directly, add it to the project as an observed repository (observed repositories are not added to new bundles): `knit project add docs <path> --observe`.";
    let generated = knit_fails(
        &root,
        [
            "land",
            "plan",
            "--force",
            "--from-artifact",
            ".knit/bundles/demo.bundle.json",
            "--project-file",
            ".knit/projects/demo.project.json",
            "--out",
            "new.land.json",
        ],
    );
    assert!(generated.contains(today), "{generated}");
    let validated = knit_fails(
        &root,
        [
            "land",
            "validate",
            "--plan",
            ".knit/land-plans/demo.land.json",
            "--from-artifact",
            ".knit/bundles/demo.bundle.json",
            "--project-file",
            ".knit/projects/demo.project.json",
        ],
    );
    assert!(validated.contains(today), "{validated}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_recorded_snapshot_whose_steps_name_a_repository_it_lacks_stays_local_without_authoring_advice()
{
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path_of = |root: &Path| root.join(".knit/land-runs/z-first.run.json");
    type Tampering = (&'static str, fn(&mut Value));
    let tamperings: [Tampering; 2] = [
        ("unknown repository ghost", |run| {
            let mut step = run["plan"]["steps"][0].clone();
            step["id"] = json!("ghost-inspect");
            step["repoId"] = json!("ghost");
            run["plan"]["steps"].as_array_mut().unwrap().push(step);
        }),
        ("steps names unknown project repository `ghost`", |run| {
            run["sourceProject"]["landing"]["steps"][0]["repoId"] = json!("ghost");
            run["plan"]["projectShape"]["landing"] = run["sourceProject"]["landing"].clone();
            run["plan"]["projectFingerprint"] = json!(hash(&run["plan"]["projectShape"]));
        }),
    ];
    for (reason, tamper) in tamperings {
        let server = Server::new();
        let root = unique_temp_dir();
        offline_history(&root, &server);
        let mut run: Value = serde_json::from_slice(&fs::read(path_of(&root)).unwrap()).unwrap();
        tamper(&mut run);
        run["planHash"] = json!(hash(&run["plan"]));
        write(&path_of(&root), &run);
        let output = knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
        assert!(
            output.contains("Landing history not synced: 1 run of demo:"),
            "{output}"
        );
        assert!(output.contains(reason), "{reason}: {output}");
        assert!(!output.contains("--observe"), "{output}");
        let state = server.state.lock().unwrap().clone();
        assert!(state["runs"].as_array().unwrap().is_empty(), "{state}");
        assert!(state["plans"].as_array().unwrap().is_empty(), "{state}");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn runs_kept_local_for_one_reason_share_one_line_with_their_count() {
    let server = Server::new();
    let root = unique_temp_dir();
    setup(&root, &server.url);
    for index in 1..=5 {
        let bundle = format!("bundle-{index}");
        write(
            &root.join(format!(".knit/bundles/{bundle}.bundle.json")),
            &json!({"id":bundle,"projectId":"demo"}),
        );
        write(
            &root.join(format!(".knit/land-runs/{bundle}.run.json")),
            &json!({"schemaVersion":"0.2","kind":"KnitLandRun","id":format!("run-{index}"),"bundleId":bundle,"status":"succeeded","planHash":"0".repeat(64),"plan":{"kind":"KnitLandPlan","schemaVersion":"0.2","bundleId":bundle}}),
        );
    }
    let output = knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert_eq!(output.matches("not synced").count(), 1, "{output}");
    assert!(
        output.contains("Landing history not synced: 5 runs of bundle-1, bundle-2, bundle-3 and 2 more: a landing run has an invalid embedded plan hash or source scope. Their landing plans and runs stay local."),
        "{output}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_older_host_refusing_a_recorded_merge_order_keeps_only_those_runs_local() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let root = unique_temp_dir();
    offline_history(&root, &server);
    record_order_naming_absent_repo(&root);
    let mut other: Value =
        serde_json::from_slice(&fs::read(root.join(".knit/bundles/demo.bundle.json")).unwrap())
            .unwrap();
    other["id"] = json!("other");
    write(&root.join(".knit/bundles/other.bundle.json"), &other);
    knit(
        &root,
        [
            "land",
            "plan",
            "--from-artifact",
            ".knit/bundles/other.bundle.json",
            "--project-file",
            ".knit/projects/demo.project.json",
            "--out",
            ".knit/land-plans/other.land.json",
        ],
    );
    server.state.lock().unwrap()["rejectRecordedOrder"] = json!(true);
    let output = knit(&root, ["sync", "push", "--plans", "--remote", "hosted"]);
    assert_eq!(output.matches("not synced").count(), 1, "{output}");
    assert!(
        output.contains("Landing history not synced: 2 runs of demo: the sync remote runs an older Knit that refuses their recorded merge order"),
        "{output}"
    );
    let state = server.state.lock().unwrap().clone();
    let plans = state["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1, "{state}");
    assert_eq!(plans[0]["bundleSlug"], "other");
    assert!(state["runs"].as_array().unwrap().is_empty(), "{state}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_plan_push_sends_only_the_selected_bundle() {
    let server = Server::new();
    let root = unique_temp_dir();
    knit(&root, ["init", "demo"]);
    for slug in ["selected", "other"] {
        knit(&root, ["bundle", slug]);
        write(
            &root.join(format!(".knit/land-plans/{slug}.land.json")),
            &json!({"schemaVersion":"0.2","kind":"KnitLandPlan","id":slug,"bundleId":slug,"steps":[]}),
        );
    }
    knit(&root, ["remote", "add", "hosted", &server.url]);
    knit(&root, ["remote", "token", "hosted", "test-token"]);
    knit(&root, ["--bundle", "selected", "sync", "push", "--plans"]);
    let state = server.state.lock().unwrap();
    assert_eq!(state["plans"].as_array().unwrap().len(), 1);
    assert_eq!(state["plans"][0]["bundleSlug"], "selected");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn regenerated_plan_upload_checks_current_hosted_project_before_merge() {
    let _execution = EXECUTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let server = Server::new();
    let dir = unique_temp_dir();
    let root = dir.join("workspace");
    fs::create_dir_all(&root).unwrap();
    let (_, service, _) = init_remote_repo(&dir, "service");
    knit(&root, ["init", "demo"]);
    knit(
        &root,
        ["project", "add", "service", service.to_str().unwrap()],
    );
    knit(&root, ["bundle", "demo"]);
    let project_path = root.join(".knit/projects/demo.project.json");
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["repos"][0]["sourceRemote"] = json!("https://example.test/fork/service.git");
    project["repos"][0]["targetRemote"] = json!("https://example.test/upstream/service.git");
    write(&project_path, &project);
    let bin = dir.join("bin");
    let gh = dir.join("gh");
    write_fake_gh(&bin, &gh);
    let file = root.join(".knit/worktrees/demo/service/app.txt");
    append_line(&file, "first");
    knit(&root, ["commit", "--all", "-m", "first"]);
    knit_with_fake_gh(
        &root,
        ["publish", "create", "--github", "--no-sync"],
        &bin,
        &gh,
    );
    knit(&root, ["land", "plan"]);
    append_line(&file, "second");
    knit(&root, ["commit", "--all", "-m", "second"]);
    {
        let mut state = server.state.lock().unwrap();
        state["hostDir"] = json!(dir.join("host"));
        state["execution"] = json!(true);
        state["project"] =
            json!({"id":"demo","repos":[{"id":"docs","path":"","baseBranch":"main"}]});
    }
    knit(&root, ["remote", "add", "hosted", &server.url]);
    knit(&root, ["remote", "token", "hosted", "test-token"]);
    knit(&root, ["push", "--remote", "hosted"]);
    assert_eq!(server.state.lock().unwrap()["plans"], json!([]));
    knit(&root, ["land", "plan", "--force"]);
    let apply = ["land", "apply", "--remote", "hosted", "--no-tag"];
    // The host may have changed since the push. Neither upload nor execution
    // may replace that base or acquire ownership on a stale plan.
    server.state.lock().unwrap()["project"]["repos"][1]["baseBranch"] = json!("stable");
    let refused = knit_fails_with_fake_gh(&root, apply, &bin, &gh);
    assert!(
        refused.contains("422")
            && refused.contains("base branch")
            && refused.contains("set-base service stable"),
        "{refused}"
    );
    {
        let mut state = server.state.lock().unwrap();
        assert_eq!(state["plans"], json!([]));
        assert!(state["claimed"].is_null());
        state["project"]["repos"][1]["baseBranch"] = json!("main");
    }
    let result = knit_fails_with_fake_gh(&root, apply, &bin, &gh);
    assert!(!gh.join("merge-order.txt").exists());
    let state = server.state.lock().unwrap();
    assert_eq!(state["plans"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(state["claimed"], true, "{result}");
    drop(state);
    fs::remove_dir_all(dir).unwrap();
}
