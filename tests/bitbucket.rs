mod common;
#[path = "common/provider_fixture.rs"]
mod provider_fixture;

use common::{
    append_line, git, init_remote_repo, knit, knit_with_env, knit_with_fake_gh_env,
    unique_temp_dir, write_fake_gh,
};
use knit::providers::{bitbucket::Bitbucket, Forge, PrTarget};
use serde_json::Value;
use std::fs;
use std::path::Path;

#[test]
fn bitbucket_native_adapter_covers_publish_status_retarget_and_land_surfaces() {
    if provider_fixture::reexec_in_isolated_knit_home() {
        return;
    }

    let root = unique_temp_dir();
    let state = root.join("fake-bitbucket");
    let base = spawn_fake_bitbucket_api(&state);
    std::env::set_var("KNIT_BITBUCKET_API_BASE", &base);
    std::env::remove_var("KNIT_BITBUCKET_ACCESS_TOKEN");
    std::env::remove_var("KNIT_BITBUCKET_EMAIL");
    std::env::remove_var("KNIT_BITBUCKET_API_TOKEN");

    let forge = Bitbucket;
    let target = PrTarget::explicit(&root, "acme/backend");
    let auth_error = forge
        .create(&target, "main", "knit/forge", "Forge parity", "body", false)
        .unwrap_err()
        .to_string();
    assert!(auth_error.contains("KNIT_BITBUCKET_ACCESS_TOKEN"));
    assert!(auth_error.contains("KNIT_BITBUCKET_EMAIL"));
    assert!(auth_error.contains("KNIT_BITBUCKET_API_TOKEN"));

    std::env::set_var("KNIT_BITBUCKET_ACCESS_TOKEN", "test-token");
    assert!(forge
        .find_existing(&target, "knit/forge", "main")
        .unwrap()
        .is_none());
    let url = forge
        .create(&target, "main", "knit/forge", "Forge parity", "body", false)
        .unwrap();
    assert_eq!(url, "https://bitbucket.org/acme/backend/pull-requests/101");
    let payload: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-create.json")).unwrap())
            .unwrap();
    assert_eq!(payload["source"]["branch"]["name"], "knit/forge");

    forge.edit_base(&target, "101", "staging").unwrap();
    let pr = forge.view(&target, "101").unwrap();
    assert_eq!(pr.base_ref_name.as_deref(), Some("staging"));
    assert_eq!(pr.head_ref_oid.as_deref(), Some("deadbeefcafe"));
    assert_eq!(pr.review_decision.as_deref(), Some("APPROVED"));

    let checks = forge.check_runs(&target, "101", true).unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].bucket.as_deref(), Some("pass"));

    let mismatch = forge
        .merge(&target, "101", "merge", true, Some("baadf00dcafe"))
        .unwrap_err()
        .to_string();
    assert!(mismatch.contains("does not match expected"));
    forge
        .merge(&target, "101", "squash", true, Some("deadbeefcafebabe"))
        .unwrap();
    let merge: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-merge.json")).unwrap())
            .unwrap();
    assert_eq!(merge["merge_strategy"], "squash");
    assert_eq!(merge["close_source_branch"], true);
    assert_eq!(
        fs::read_to_string(state.join("bitbucket.authorization"))
            .unwrap()
            .trim(),
        "Bearer test-token"
    );
    let query = fs::read_to_string(state.join("bitbucket.query")).unwrap();
    assert!(query.contains("source.branch.name%20%3D%20%22knit%2Fforge%22"));

    std::env::remove_var("KNIT_BITBUCKET_API_BASE");
    std::env::remove_var("KNIT_BITBUCKET_ACCESS_TOKEN");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_publish_records_bitbucket_review_and_syncs_body() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "artifact bitbucket"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/artifact-bitbucket/backend");
    append_line(&feature.join("app.txt"), "bitbucket publish");
    knit(&workspace, ["commit", "--all", "-m", "Bitbucket publish"]);

    let artifact = workspace.join(".knit/bundles/artifact-bitbucket.bundle.json");
    let mut bundle: Value = serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    bundle["repos"][0]["remote"] =
        Value::String("https://bitbucket.org/acme/backend.git".to_string());
    fs::write(&artifact, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();

    let state = root.join("fake-bitbucket-artifact");
    let base = spawn_fake_bitbucket_api(&state);
    let full_head = "0123456789abcdef0123456789abcdef01234567";
    fs::write(state.join("head-sha"), &full_head[..12]).unwrap();
    fs::write(state.join("commit-0123456789ab"), full_head).unwrap();
    let out = root.join("published.bundle.json");
    let output = knit_with_env(
        &root,
        vec![
            "publish".to_string(),
            "create".to_string(),
            "--provider".to_string(),
            "bitbucket".to_string(),
            "--from-artifact".to_string(),
            artifact.to_string_lossy().to_string(),
            "--out".to_string(),
            out.to_string_lossy().to_string(),
            "--no-push".to_string(),
        ],
        &[
            ("KNIT_BITBUCKET_API_BASE", &base),
            ("KNIT_BITBUCKET_ACCESS_TOKEN", "test-token"),
        ],
    );
    assert!(output.contains("created"), "{output}");
    assert!(output.contains("synced"), "{output}");
    let published: Value = serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(published["publications"][0]["provider"], "bitbucket");
    assert_eq!(published["publications"][0]["kind"], "pull_request");
    assert_eq!(
        published["publications"][0]["url"],
        "https://bitbucket.org/acme/backend/pull-requests/101"
    );
    assert_eq!(published["publications"][0]["headSha"], full_head);
    // Both the initial create and the artifact-mode body sync fence the
    // managed block with reference definitions, never HTML comments.
    let create: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-create.json")).unwrap())
            .unwrap();
    let created_description = create["description"].as_str().unwrap();
    assert!(created_description.contains("Knit bundle `artifact-bitbucket`"));
    assert!(created_description.contains("[knit-bundle-begin]: #"));
    assert!(!created_description.contains("<!-- BEGIN KNIT BUNDLE -->"));
    let edit: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-edit.json")).unwrap())
            .unwrap();
    let edited_description = edit["description"].as_str().unwrap();
    assert!(edited_description.contains("Existing body"));
    assert!(edited_description.contains("[knit-bundle-begin]: #"));
    assert!(!edited_description.contains("<!-- BEGIN KNIT BUNDLE -->"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn workspace_publish_status_and_land_apply_archive_through_bitbucket() {
    let root = unique_temp_dir();
    let (remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "bitbucket workspace"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/bitbucket-workspace/backend");
    append_line(&feature.join("app.txt"), "bitbucket workspace");
    knit(
        &workspace,
        ["commit", "--all", "-m", "Bitbucket workspace change"],
    );

    git(
        &feature,
        [
            "remote",
            "set-url",
            "origin",
            "https://bitbucket.org/acme/backend.git",
        ],
    );
    git(
        &feature,
        [
            "remote",
            "set-url",
            "--push",
            "origin",
            remote.to_str().unwrap(),
        ],
    );
    // Preflight reads the review base through the fetch URL, not the push URL.
    // Preserve the forge identity while routing that read to the real fixture.
    git(
        &feature,
        [
            "config",
            &format!("url.{}.insteadOf", remote.display()),
            "https://bitbucket.org/acme/backend.git",
        ],
    );
    let bundle_path = workspace.join(".knit/bundles/bitbucket-workspace.bundle.json");
    let mut bundle: Value =
        serde_json::from_str(&fs::read_to_string(&bundle_path).unwrap()).unwrap();
    bundle["repos"][0]["remote"] =
        Value::String("https://bitbucket.org/acme/backend.git".to_string());
    fs::write(&bundle_path, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();

    // Reuse the native provider shim before publication as well as landing:
    // provider identity stays synthetic; Git transport uses the local mapping.
    let publish_bin = root.join("publish bin");
    provider_fixture::install(&publish_bin, None);
    let publish_path = std::env::join_paths(std::iter::once(publish_bin).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let state = root.join("fake-bitbucket-workspace");
    let base = spawn_fake_bitbucket_api(&state);
    let feature_head = git(&feature, ["rev-parse", "HEAD"]).trim().to_string();
    fs::write(state.join("head-sha"), &feature_head[..12]).unwrap();
    let env = [
        ("KNIT_BITBUCKET_API_BASE", base.as_str()),
        ("KNIT_BITBUCKET_ACCESS_TOKEN", "workspace-token"),
        ("PATH", publish_path.to_str().unwrap()),
    ];
    let publish = knit_with_env(
        &workspace,
        [
            "publish",
            "create",
            "--provider",
            "bitbucket",
            "--no-remote",
        ],
        &env,
    );
    assert!(publish.contains("created"), "{publish}");
    assert!(publish.contains("synced"), "{publish}");
    assert_eq!(
        publish
            .matches("with a Bitbucket token from the environment")
            .count(),
        1,
        "{publish}"
    );
    assert!(
        publish.contains("`knit auth add bitbucket --provider bitbucket --host bitbucket.org --token-type access_token`"),
        "{publish}"
    );
    let published: Value =
        serde_json::from_str(&fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(published["publications"][0]["provider"], "bitbucket");
    assert_eq!(published["publications"][0]["kind"], "pull_request");
    assert_eq!(published["publications"][0]["headSha"], feature_head);

    // Bitbucket shows HTML comments as text, so both the initial body and the
    // synced body fence the managed block with reference definitions.
    let create: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-create.json")).unwrap())
            .unwrap();
    let created_description = create["description"].as_str().unwrap();
    assert!(created_description.contains("[knit-bundle-begin]: #"));
    assert!(created_description.contains("[knit-bundle-end]: #"));
    assert!(!created_description.contains("<!-- BEGIN KNIT BUNDLE -->"));

    let edit: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-edit.json")).unwrap())
            .unwrap();
    let edited_description = edit["description"].as_str().unwrap();
    assert!(edited_description.contains("[knit-bundle-begin]: #"));
    assert!(edited_description.contains("[knit-bundle-end]: #"));
    assert!(edited_description.contains("Knit bundle `bitbucket-workspace`"));
    assert!(!edited_description.contains("<!-- BEGIN KNIT BUNDLE -->"));

    let status = knit_with_env(
        &workspace,
        ["publish", "status", "--provider", "bitbucket", "--live"],
        &env,
    );
    assert!(status.contains("#101"), "{status}");
    let merged = configure_landing_fixture(&state, &feature, &remote);
    let bin = root.join("landing bin");
    fs::create_dir_all(&bin).unwrap();
    provider_fixture::install(&bin, None);
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let path = path.to_str().unwrap();
    let env = [
        ("KNIT_BITBUCKET_API_BASE", base.as_str()),
        ("KNIT_BITBUCKET_ACCESS_TOKEN", "workspace-token"),
        ("PATH", path),
    ];
    let land_plan = knit_with_env(&workspace, ["land"], &env);
    assert!(land_plan.contains("Provider: bitbucket"), "{land_plan}");
    let _landed = knit_with_env(&workspace, ["land", "apply", "--no-remote"], &env);

    let merge: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-merge.json")).unwrap())
            .unwrap();
    assert_eq!(merge["merge_strategy"], "merge_commit");
    assert_eq!(merge["close_source_branch"], false);
    let archived: Value = serde_json::from_str(&fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(archived["state"], "archived");
    assert_eq!(
        archived["publications"][0]["state"],
        Value::String("MERGED".to_string())
    );
    assert!(!feature.exists());
    assert_eq!(git(&remote, ["rev-parse", "main"]).trim(), merged);
    let run_path = fs::read_dir(workspace.join(".knit/land-runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with(".run.json"))
        .unwrap();
    let run: Value = serde_json::from_str(&fs::read_to_string(run_path).unwrap()).unwrap();
    assert_eq!(run["status"], "succeeded");
    let merge_step = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["type"] == "merge_pr")
        .unwrap();
    assert_eq!(merge_step["output"]["revision"], merged);
    assert_eq!(merge_step["attribution"], "performed");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bitbucket_provider_filter_skips_github_and_uses_basic_auth() {
    let root = unique_temp_dir();
    let (backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "mixed forge filter"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
        ],
    );
    let backend_feature = workspace.join(".knit/worktrees/mixed-forge-filter/backend");
    let frontend_feature = workspace.join(".knit/worktrees/mixed-forge-filter/frontend");
    append_line(&backend_feature.join("app.txt"), "bitbucket only");
    append_line(&frontend_feature.join("app.txt"), "github untouched");
    knit(&workspace, ["commit", "--all", "-m", "Mixed forge change"]);

    git(
        &backend_feature,
        [
            "remote",
            "set-url",
            "origin",
            "https://bitbucket.org/acme/backend.git",
        ],
    );
    git(
        &backend_feature,
        [
            "remote",
            "set-url",
            "--push",
            "origin",
            backend_remote.to_str().unwrap(),
        ],
    );
    git(
        &backend_feature,
        [
            "config",
            &format!("url.{}.insteadOf", backend_remote.display()),
            "https://bitbucket.org/acme/backend.git",
        ],
    );
    let bundle_path = workspace.join(".knit/bundles/mixed-forge-filter.bundle.json");
    let mut bundle: Value =
        serde_json::from_str(&fs::read_to_string(&bundle_path).unwrap()).unwrap();
    bundle["repos"][0]["remote"] =
        Value::String("https://bitbucket.org/acme/backend.git".to_string());
    bundle["repos"][1]["remote"] =
        Value::String("https://github.com/acme/frontend.git".to_string());
    fs::write(&bundle_path, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();

    let bitbucket_state = root.join("fake-bitbucket-filter");
    let bitbucket_base = spawn_fake_bitbucket_api(&bitbucket_state);
    let fake_bin = root.join("fake-bin");
    let fake_gh = root.join("fake-gh");
    write_fake_gh(&fake_bin, &fake_gh);
    provider_fixture::install(&fake_bin, None);
    let output = knit_with_fake_gh_env(
        &workspace,
        [
            "publish",
            "create",
            "--provider",
            "bitbucket",
            "--no-sync",
            "--no-remote",
        ],
        &fake_bin,
        &fake_gh,
        &[
            ("KNIT_BITBUCKET_API_BASE", bitbucket_base.as_str()),
            ("KNIT_BITBUCKET_ACCESS_TOKEN", ""),
            ("KNIT_BITBUCKET_EMAIL", "user@example.test"),
            ("KNIT_BITBUCKET_API_TOKEN", "api-token"),
        ],
    );
    assert!(output.contains("backend"), "{output}");
    assert!(!output.contains("frontend"), "{output}");
    assert!(
        output.contains("--username user@example.test --token-type atlassian_api_token`"),
        "{output}"
    );
    assert!(bitbucket_state.join("bitbucket-create.json").exists());
    assert!(!fake_gh.join("create-frontend.args").exists());
    assert!(!fake_gh.join("api-frontend.json").exists());

    let recorded: Value = serde_json::from_str(&fs::read_to_string(&bundle_path).unwrap()).unwrap();
    assert_eq!(recorded["publications"].as_array().unwrap().len(), 1);
    assert_eq!(recorded["publications"][0]["repoId"], "backend");
    assert_eq!(recorded["publications"][0]["provider"], "bitbucket");
    assert_eq!(
        fs::read_to_string(bitbucket_state.join("bitbucket.authorization"))
            .unwrap()
            .trim(),
        "Basic dXNlckBleGFtcGxlLnRlc3Q6YXBpLXRva2Vu"
    );
    assert!(git(
        &frontend,
        ["ls-remote", "origin", "refs/heads/knit/mixed-forge-filter"],
    )
    .trim()
    .is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_publish_leads_bitbucket_descriptions_with_the_hosted_link() {
    let root = unique_temp_dir();
    let (_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "artifact hosted bitbucket"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/artifact-hosted-bitbucket/backend");
    append_line(&feature.join("app.txt"), "bitbucket hosted link");
    knit(
        &workspace,
        ["commit", "--all", "-m", "Bitbucket hosted link"],
    );

    // The artifact carries the hosted web URL a server reported earlier;
    // artifact mode uses the persisted value with no remote calls.
    let hosted_url = "https://app.example.test/bundles/rb-artifact-hosted-bitbucket";
    let artifact = workspace.join(".knit/bundles/artifact-hosted-bitbucket.bundle.json");
    let mut bundle: Value = serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    bundle["repos"][0]["remote"] =
        Value::String("https://bitbucket.org/acme/backend.git".to_string());
    bundle["syncTargets"] = serde_json::json!([{
        "remote": "hosted",
        "bundleId": "rb-artifact-hosted-bitbucket",
        "apiUrl": "https://sync.example.test",
        "webUrl": hosted_url,
    }]);
    fs::write(&artifact, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();

    let state = root.join("fake-bitbucket-hosted");
    let base = spawn_fake_bitbucket_api(&state);
    let out = root.join("published.bundle.json");
    let output = knit_with_env(
        &root,
        vec![
            "publish".to_string(),
            "create".to_string(),
            "--provider".to_string(),
            "bitbucket".to_string(),
            "--from-artifact".to_string(),
            artifact.to_string_lossy().to_string(),
            "--out".to_string(),
            out.to_string_lossy().to_string(),
            "--no-push".to_string(),
        ],
        &[
            ("KNIT_BITBUCKET_API_BASE", &base),
            ("KNIT_BITBUCKET_ACCESS_TOKEN", "test-token"),
        ],
    );
    assert!(output.contains("created"), "{output}");
    assert!(output.contains("synced"), "{output}");

    let link = format!("[View bundle]({hosted_url})");
    let create: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-create.json")).unwrap())
            .unwrap();
    let created_description = create["description"].as_str().unwrap();
    // The invisible markers stay; the heading appears before the hosted link.
    assert!(
        created_description.starts_with(&format!(
            "[knit-bundle-begin]: #\n\n## Knit Bundle\n\n{link}"
        )),
        "{created_description}"
    );
    assert!(created_description.contains("[knit-bundle-end]: #"));
    assert!(!created_description.contains("<!--"));
    assert_eq!(created_description.matches(&link).count(), 1);

    // The synced body moves the linked block above the user's prose, keeping
    // the reference-definition fencing Bitbucket needs.
    let edit: Value =
        serde_json::from_str(&fs::read_to_string(state.join("bitbucket-edit.json")).unwrap())
            .unwrap();
    let edited_description = edit["description"].as_str().unwrap();
    assert!(
        edited_description.starts_with(&format!(
            "[knit-bundle-begin]: #\n\n## Knit Bundle\n\n{link}"
        )),
        "{edited_description}"
    );
    assert!(edited_description.contains("Existing body"));
    assert!(
        edited_description.find(&link).unwrap() < edited_description.find("Existing body").unwrap(),
        "{edited_description}"
    );
    assert!(!edited_description.contains("<!--"));
    assert_eq!(edited_description.matches(&link).count(), 1);

    let published: Value = serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap();
    assert!(
        published["publications"][0].get("headSha").is_none(),
        "an abbreviated head nobody can expand is not recorded: {published}"
    );
    assert_eq!(
        published["syncTargets"][0]["webUrl"],
        Value::String(hosted_url.to_string())
    );
    fs::remove_dir_all(root).unwrap();
}

fn spawn_fake_bitbucket_api(dir: &Path) -> String {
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
    let head = fs::read_to_string(dir.join("head-sha")).unwrap_or_else(|_| "deadbeefcafe".into());
    let mut pr = serde_json::json!({
        "id":number.parse::<u64>().unwrap(),
        "links":{"html":{"href":format!("https://bitbucket.org/acme/backend/pull-requests/{number}")}},
        "title":"backend PR", "state":state, "description":"Existing body", "draft":false,
        "source":{"branch":{"name":"knit/forge"},"commit":{"hash":head.trim()}},
        "destination":{"branch":{"name":base.trim()}}, "participants":[{"approved":true}]
    });
    if merged {
        if let Ok(sha) = fs::read_to_string(dir.join("merge-sha")) {
            pr["merge_commit"] = serde_json::json!({"hash":sha.trim()});
        }
    }
    pr.to_string()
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
            if let Ok(remote) = fs::read_to_string(dir.join("remote-path")) {
                let sha = fs::read_to_string(dir.join("merge-sha")).unwrap();
                git(
                    std::path::Path::new(remote.trim()),
                    ["update-ref", "refs/heads/main", sha.trim()],
                );
            }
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
        ("GET", ["repositories", "acme", "backend", "commit", sha]) => {
            match fs::read_to_string(dir.join(format!("commit-{sha}"))) {
                Ok(full) => (200, serde_json::json!({ "hash": full.trim() }).to_string()),
                Err(_) => (
                    404,
                    format!("{{\"error\":{{\"message\":\"No commit {sha}\"}}}}"),
                ),
            }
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

// Model a real merge commit, distinct from the review head, using only disposable repositories.
fn configure_landing_fixture(
    state: &std::path::Path,
    feature: &std::path::Path,
    remote: &std::path::Path,
) -> String {
    let head = git(feature, ["rev-parse", "HEAD"]);
    let base = git(feature, ["rev-parse", "HEAD^"]);
    let tree = git(feature, ["rev-parse", "HEAD^{tree}"]);
    let merged = git(
        feature,
        [
            "commit-tree",
            tree.trim(),
            "-p",
            base.trim(),
            "-p",
            head.trim(),
            "-m",
            "Synthetic review merge",
        ],
    );
    git(
        feature,
        [
            "push",
            remote.to_str().unwrap(),
            &format!("{}:refs/fixture/merge", merged.trim()),
        ],
    );
    fs::write(state.join("head-sha"), head.trim()).unwrap();
    fs::write(state.join("merge-sha"), merged.trim()).unwrap();
    fs::write(state.join("remote-path"), remote.to_str().unwrap()).unwrap();
    // Keep provider detection realistic while ensuring Git never contacts the forge.
    git(
        feature,
        [
            "config",
            &format!("url.{}.insteadOf", remote.display()),
            "https://bitbucket.org/acme/backend.git",
        ],
    );
    assert_ne!(head.trim(), merged.trim());
    let parents = git(feature, ["rev-list", "--parents", "-n", "1", merged.trim()]);
    assert_eq!(
        parents.split_whitespace().collect::<Vec<_>>(),
        [merged.trim(), base.trim(), head.trim()]
    );
    merged.trim().to_owned()
}

#[test]
fn environment_token_child() {
    let Ok(expected) = std::env::var("ENVIRONMENT_TOKEN_CHILD") else {
        return;
    };
    let target = PrTarget::checkout(std::env::current_dir().unwrap());
    let options = knit::providers::bitbucket::environment_token_options(&target).unwrap();
    assert_eq!(
        options.as_deref(),
        (!expected.is_empty()).then_some(expected.as_str())
    );
}

#[test]
fn only_an_unsaved_environment_token_is_reported() {
    let root = unique_temp_dir();
    let repo = root.join("backend");
    common::init_repo(&repo, "backend");
    git(
        &repo,
        [
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/backend.git",
        ],
    );
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let child = |expected: &str| {
        let mut command = common::hermetic(std::env::current_exe().unwrap());
        command
            .args(["--exact", "environment_token_child", "--nocapture"])
            .current_dir(&repo)
            .env("KNIT_HOME", &home);
        common::scrub_ambient_forge_env(&mut command);
        command
            .env("KNIT_BITBUCKET_ACCESS_TOKEN", "environment-token")
            .env("ENVIRONMENT_TOKEN_CHILD", expected);
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };

    child("--token-type access_token");

    let mut add = common::hermetic(env!("CARGO_BIN_EXE_knit"));
    add.args([
        "auth",
        "add",
        "bitbucket",
        "--provider",
        "bitbucket",
        "--token-type",
        "access_token",
        "--token-stdin",
    ])
    .current_dir(&root)
    .env("KNIT_HOME", &home)
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    let mut process = add.spawn().unwrap();
    {
        use std::io::Write as _;
        process
            .stdin
            .take()
            .unwrap()
            .write_all(b"saved-token")
            .unwrap();
    }
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    child("");
    fs::remove_dir_all(root).unwrap();
}
