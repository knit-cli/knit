mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;

#[test]
fn pr_create_pushes_creates_records_and_syncs_cross_links() {
    let root = unique_temp_dir();
    let (backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let (frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");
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

    let backend_feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    let frontend_feature = workspace.join(".knit/worktrees/venue-capacity/frontend");
    append_line(&backend_feature.join("app.txt"), "backend PR change");
    append_line(&frontend_feature.join("app.txt"), "frontend PR change");
    knit(&workspace, ["commit", "--all", "-m", "PR change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);

    let create = knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--draft"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(create.contains("backend"));
    assert!(create.contains("frontend"));
    assert!(create.contains("created"));
    assert!(create.contains("synced"));
    // Multi-repo publishing streams: a header up front, one `pushed` line per
    // repo as its branch reaches origin, and a done/total tail per review.
    assert!(create.contains("publishing 2 repo(s)"), "{create}");
    assert_eq!(create.matches(": pushed ").count(), 2, "{create}");
    assert!(create.contains("(1/2)"), "{create}");
    assert!(create.contains("(2/2)"), "{create}");

    assert_eq!(
        git(
            &backend_remote,
            ["rev-parse", "refs/heads/knit/venue-capacity"],
        ),
        git(&backend_feature, ["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(
            &frontend_remote,
            ["rev-parse", "refs/heads/knit/venue-capacity"],
        ),
        git(&frontend_feature, ["rev-parse", "HEAD"])
    );

    let bundle = read_bundle(&workspace);
    let publications = bundle["publications"].as_array().unwrap();
    assert_eq!(publications.len(), 2);
    assert_eq!(publications[0]["provider"].as_str(), Some("github"));
    assert_eq!(publications[0]["kind"].as_str(), Some("pull_request"));
    assert!(publications
        .iter()
        .any(|publication| publication["url"] == "https://github.com/acme/backend/pull/101"));
    assert!(publications
        .iter()
        .any(|publication| publication["url"] == "https://github.com/acme/frontend/pull/202"));

    let backend_body = fs::read_to_string(fake_gh_dir.join("edit-backend.md")).unwrap();
    assert!(backend_body.contains("This PR is part of Knit bundle `venue-capacity`."));
    assert!(backend_body.contains("`backend`: https://github.com/acme/backend/pull/101 (this PR)"));
    assert!(backend_body.contains("`frontend`: https://github.com/acme/frontend/pull/202"));

    let frontend_body = fs::read_to_string(fake_gh_dir.join("edit-frontend.md")).unwrap();
    assert!(frontend_body.contains("`backend`: https://github.com/acme/backend/pull/101"));
    assert!(
        frontend_body.contains("`frontend`: https://github.com/acme/frontend/pull/202 (this PR)")
    );

    let status = knit(&workspace, ["publish", "status", "--github"]);
    assert!(status.contains("#101"));
    assert!(status.contains("#202"));
    assert!(status.contains("not landed"));
    assert!(status.contains("Next:"));
    assert!(status.contains("knit land"));

    let knit_status = knit(&workspace, ["status"]);
    assert!(knit_status.contains("Publications:"));
    assert!(knit_status.contains("not landed"));
    assert!(knit_status.contains("knit land"));

    let land_plan = knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);
    assert!(land_plan.contains("Lands into:"));
    assert!(land_plan.contains("backend -> main"));
    assert!(land_plan.contains("frontend -> main"));
    assert!(land_plan.contains("knit land apply"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_renew_replaces_a_merged_review_without_replacing_the_bundle() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "continued review"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/continued-review/backend");
    append_line(&feature.join("app.txt"), "first review");
    knit(&workspace, ["commit", "--all", "-m", "First review"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );

    fs::write(fake_gh_dir.join("merged-backend"), "").unwrap();
    fs::write(fake_gh_dir.join("next-backend.number"), "404").unwrap();
    append_line(&feature.join("app.txt"), "second review");
    knit(&workspace, ["commit", "--all", "-m", "Second review"]);

    let renewed = knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--renew", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(renewed.contains("created"));
    assert!(renewed.contains("#404"));

    let bundle: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/continued-review.bundle.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(bundle["id"].as_str(), Some("continued-review"));
    assert_eq!(
        bundle["publications"][0]["url"].as_str(),
        Some("https://github.com/acme/backend/pull/404")
    );
    let status = knit(&workspace, ["status"]);
    assert!(status.contains("State: open"));
    assert!(status.contains("not landed"));
    let publication_status = knit(&workspace, ["publish", "status"]);
    assert!(publication_status.contains("not landed"));
    assert!(renewed.contains("knit land plan --force"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_renew_refuses_to_replace_an_open_review() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "open review"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/open-review/backend");
    append_line(&feature.join("app.txt"), "review change");
    knit(&workspace, ["commit", "--all", "-m", "Review change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );

    let failure = knit_fails_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--renew", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(failure.contains("is still open"));
    assert!(!fake_gh_dir.join("next-backend.number").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_pr_create_uses_github_api_without_checkout_prompt() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "artifact publish"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let backend_feature = workspace.join(".knit/worktrees/artifact-publish/backend");
    append_line(&backend_feature.join("app.txt"), "artifact PR change");
    knit(&workspace, ["commit", "--all", "-m", "Artifact PR change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);

    let artifact = workspace.join(".knit/bundles/artifact-publish.bundle.json");
    let mut artifact_payload: Value =
        serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    artifact_payload["repos"][0]["remote"] = json!("https://github.com/acme/backend.git");
    fs::write(
        &artifact,
        serde_json::to_string_pretty(&artifact_payload).unwrap(),
    )
    .unwrap();

    let out = root.join("artifact-publish.out.bundle.json");
    let create = knit_with_fake_gh(
        &root,
        vec![
            "publish".to_string(),
            "create".to_string(),
            "--github".to_string(),
            "--from-artifact".to_string(),
            artifact.to_string_lossy().to_string(),
            "--out".to_string(),
            out.to_string_lossy().to_string(),
            "--no-push".to_string(),
            "--no-sync".to_string(),
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(create.contains("backend"));
    assert!(create.contains("created"));
    assert!(!fake_gh_dir.join("create-backend.args").exists());

    let find_endpoint = fs::read_to_string(fake_gh_dir.join("api-backend-find.endpoint")).unwrap();
    assert_eq!(
        find_endpoint.trim(),
        "repos/acme/backend/pulls?state=all&head=acme%3Aknit%2Fartifact-publish&base=main&per_page=1"
    );
    let endpoint = fs::read_to_string(fake_gh_dir.join("api-backend.endpoint")).unwrap();
    assert_eq!(endpoint.trim(), "repos/acme/backend/pulls");
    let prompt = fs::read_to_string(fake_gh_dir.join("api-backend.prompt")).unwrap();
    assert_eq!(prompt.trim(), "1");

    let payload: Value =
        serde_json::from_str(&fs::read_to_string(fake_gh_dir.join("api-backend.json")).unwrap())
            .unwrap();
    assert_eq!(payload["base"].as_str(), Some("main"));
    assert_eq!(payload["head"].as_str(), Some("knit/artifact-publish"));
    assert_eq!(
        payload["title"].as_str(),
        Some("artifact publish (backend)")
    );
    assert!(payload["body"]
        .as_str()
        .unwrap()
        .contains("This PR is part of Knit bundle `artifact-publish`."));

    let published: Value = serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(
        published["publications"][0]["url"].as_str(),
        Some("https://github.com/acme/backend/pull/101")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_pr_create_can_use_native_ipv4_transport() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "artifact publish"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let backend_feature = workspace.join(".knit/worktrees/artifact-publish/backend");
    append_line(&backend_feature.join("app.txt"), "artifact PR change");
    knit(&workspace, ["commit", "--all", "-m", "Artifact PR change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    let api_base = spawn_fake_github_api(&fake_gh_dir);

    let artifact = workspace.join(".knit/bundles/artifact-publish.bundle.json");
    let mut artifact_payload: Value =
        serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    artifact_payload["repos"][0]["remote"] = json!("https://github.com/acme/backend.git");
    fs::write(
        &artifact,
        serde_json::to_string_pretty(&artifact_payload).unwrap(),
    )
    .unwrap();

    let out = root.join("artifact-publish.out.bundle.json");
    let create = knit_with_fake_gh_env(
        &root,
        vec![
            "publish".to_string(),
            "create".to_string(),
            "--github".to_string(),
            "--from-artifact".to_string(),
            artifact.to_string_lossy().to_string(),
            "--out".to_string(),
            out.to_string_lossy().to_string(),
            "--no-push".to_string(),
            "--no-sync".to_string(),
        ],
        &fake_bin,
        &fake_gh_dir,
        &[
            ("GH_TOKEN", "gho_fake_token"),
            // The historical curl-era value still selects the (now native)
            // IPv4-first transport.
            ("KNIT_GITHUB_API_TRANSPORT", "curl-ipv4"),
            ("KNIT_GITHUB_API_BASE", api_base.as_str()),
        ],
    );
    assert!(create.contains("backend"));
    assert!(create.contains("created"));
    assert!(!fake_gh_dir.join("api-backend.endpoint").exists());
    assert_eq!(
        fs::read_to_string(fake_gh_dir.join("api.authorization"))
            .unwrap()
            .trim(),
        "Bearer gho_fake_token"
    );

    let payload: Value = serde_json::from_str(
        &fs::read_to_string(fake_gh_dir.join("api-backend-create.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(payload["base"].as_str(), Some("main"));
    assert_eq!(payload["head"].as_str(), Some("knit/artifact-publish"));

    let published: Value = serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(
        published["publications"][0]["url"].as_str(),
        Some("https://github.com/acme/backend/pull/101")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_pr_create_reuses_existing_pr_found_with_github_api() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "artifact publish"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let backend_feature = workspace.join(".knit/worktrees/artifact-publish/backend");
    append_line(&backend_feature.join("app.txt"), "artifact PR change");
    knit(&workspace, ["commit", "--all", "-m", "Artifact PR change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fs::write(fake_gh_dir.join("existing-backend"), "").unwrap();

    let artifact = workspace.join(".knit/bundles/artifact-publish.bundle.json");
    let mut artifact_payload: Value =
        serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    artifact_payload["repos"][0]["remote"] = json!("https://github.com/acme/backend.git");
    fs::write(
        &artifact,
        serde_json::to_string_pretty(&artifact_payload).unwrap(),
    )
    .unwrap();

    let out = root.join("artifact-publish.out.bundle.json");
    let create = knit_with_fake_gh(
        &root,
        vec![
            "publish".to_string(),
            "create".to_string(),
            "--github".to_string(),
            "--from-artifact".to_string(),
            artifact.to_string_lossy().to_string(),
            "--out".to_string(),
            out.to_string_lossy().to_string(),
            "--no-push".to_string(),
            "--no-sync".to_string(),
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(create.contains("backend"));
    assert!(create.contains("exists"));
    assert!(!fake_gh_dir.join("api-backend.json").exists());
    assert!(!fake_gh_dir.join("create-backend.args").exists());

    let find_endpoint = fs::read_to_string(fake_gh_dir.join("api-backend-find.endpoint")).unwrap();
    assert_eq!(
        find_endpoint.trim(),
        "repos/acme/backend/pulls?state=all&head=acme%3Aknit%2Fartifact-publish&base=main&per_page=1"
    );

    let published: Value = serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(
        published["publications"][0]["url"].as_str(),
        Some("https://github.com/acme/backend/pull/101")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_targets_a_branch_and_a_default_rerun_retargets_back() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    // Real review bases must exist for publication author/signing preflight.
    git(&root.join("backend.git"), ["branch", "release", "main"]);
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "release target"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let backend_feature = workspace.join(".knit/worktrees/release-target/backend");
    append_line(&backend_feature.join("app.txt"), "release PR change");
    knit(&workspace, ["commit", "--all", "-m", "Release PR change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);

    let create = knit_with_fake_gh(
        &workspace,
        [
            "publish",
            "create",
            "--github",
            "--no-sync",
            "--target",
            "release",
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(create.contains("backend"));
    assert!(create.contains("created"));
    assert_eq!(
        fs::read_to_string(fake_gh_dir.join("create-backend.base"))
            .unwrap()
            .trim(),
        "release"
    );

    let bundle: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/release-target.bundle.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        bundle["publications"][0]["baseBranch"].as_str(),
        Some("release")
    );
    // The bundle's own recorded base is untouched by the destination choice.
    assert_eq!(bundle["repos"][0]["baseBranch"].as_str(), Some("main"));

    let land_plan = knit_with_fake_gh(&workspace, ["land"], &fake_bin, &fake_gh_dir);
    assert!(land_plan.contains("backend -> release"), "{land_plan}");

    // A rerun with no destination flag asks for the bundle base again, so the
    // open review is retargeted back instead of left on `release`.
    let rerun = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
        &[("GH_FAKE_DRAFT", "1")],
    );
    assert!(rerun.contains("retargeted"), "{rerun}");
    assert!(rerun.contains("knit land plan --force"), "{rerun}");
    assert!(rerun.contains("release -> main"), "{rerun}");
    assert_eq!(
        fs::read_to_string(fake_gh_dir.join("retarget-order.txt")).unwrap(),
        "backend main\n"
    );
    assert_eq!(
        fs::read_to_string(fake_gh_dir.join("create-backend.base"))
            .unwrap()
            .trim(),
        "main"
    );

    let bundle: Value = serde_json::from_str(
        &fs::read_to_string(workspace.join(".knit/bundles/release-target.bundle.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        bundle["publications"][0]["baseBranch"].as_str(),
        Some("main")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_without_destination_flags_uses_the_bundle_base_branch() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    // An explicitly configured project base is what the bundle records, and
    // the default publish destination follows it — not the remote's `main`.
    git(&backend, ["branch", "release", "main"]);
    git(&backend, ["push", "origin", "release"]);
    knit(&workspace, ["init", "explicit-base"]);
    knit(
        &workspace,
        [
            "project",
            "add",
            "backend",
            backend.to_str().unwrap(),
            "--base",
            "release",
        ],
    );
    knit(&workspace, ["bundle", "explicit base"]);
    let backend_feature = workspace.join(".knit/worktrees/explicit-base/backend");
    append_line(&backend_feature.join("app.txt"), "default base change");
    knit(&workspace, ["commit", "--all", "-m", "Default base change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);

    let create = knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(create.contains("created"), "{create}");
    assert_eq!(
        fs::read_to_string(fake_gh_dir.join("create-backend.base"))
            .unwrap()
            .trim(),
        "release"
    );

    let bundle = read_workspace_bundle(&workspace, "explicit-base");
    assert_eq!(bundle["repos"][0]["baseBranch"].as_str(), Some("release"));
    assert_eq!(
        bundle["publications"][0]["baseBranch"].as_str(),
        Some("release")
    );

    fs::remove_dir_all(root).unwrap();
}

/// `publish.draft` on one project repo drafts only that repo's review in a
/// single `publish create`; the repo without the setting opens ready for
/// review, and `set-draft <repo> false` removes the setting again.
#[test]
fn pr_create_drafts_only_repos_whose_project_sets_publish_draft() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "drafts"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(
        &workspace,
        ["project", "add", "frontend", frontend.to_str().unwrap()],
    );
    let set = knit(&workspace, ["project", "set-draft", "frontend"]);
    assert!(set.contains("opens as a draft"), "{set}");

    let project_path = workspace.join(".knit/projects/drafts.project.json");
    let read_project =
        || -> Value { serde_json::from_str(&fs::read_to_string(&project_path).unwrap()).unwrap() };
    let project = read_project();
    let entry = |project: &Value, id: &str| -> Value {
        project["repos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|repo| repo["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(
        entry(&project, "frontend")["publish"],
        json!({"draft": true})
    );
    assert!(entry(&project, "backend").get("publish").is_none());

    // Re-adding a repo refreshes its location without dropping the setting.
    knit(
        &workspace,
        ["project", "add", "frontend", frontend.to_str().unwrap()],
    );
    assert_eq!(
        entry(&read_project(), "frontend")["publish"],
        json!({"draft": true})
    );

    let agents = knit(&workspace, ["project", "agents"]);
    assert!(!agents.is_empty());
    let guide = fs::read_to_string(workspace.join("AGENTS.md")).unwrap();
    assert!(
        guide.contains("opens these repos' reviews as drafts") && guide.contains("- `frontend`"),
        "{guide}"
    );

    knit(&workspace, ["bundle", "draft split"]);
    for repo_id in ["backend", "frontend"] {
        append_line(
            &workspace
                .join(".knit/worktrees/draft-split")
                .join(repo_id)
                .join("app.txt"),
            "draft split change",
        );
    }
    knit(&workspace, ["commit", "--all", "-m", "Draft split change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    let create = knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(create.contains("opens as a draft"), "{create}");
    let args =
        |repo: &str| fs::read_to_string(fake_gh_dir.join(format!("create-{repo}.args"))).unwrap();
    assert!(args("frontend").contains("--draft"), "{}", args("frontend"));
    assert!(!args("backend").contains("--draft"), "{}", args("backend"));

    let unset = knit(&workspace, ["project", "set-draft", "frontend", "false"]);
    assert!(unset.contains("opens ready for review"), "{unset}");
    assert!(entry(&read_project(), "frontend").get("publish").is_none());

    fs::remove_dir_all(root).unwrap();
}

/// `set-publish` writes and clears project-wide and per-repo title/body policy
/// without touching drafts; with no policy, `PR-<repo>.md` in the bundle root
/// supplies the review body and title, as `--dry-run` shows.
#[test]
fn set_publish_writes_and_clears_policy_and_dry_run_shows_default_body_file() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["init", "bodies"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    knit(
        &workspace,
        ["project", "add", "frontend", frontend.to_str().unwrap()],
    );
    let project_path = workspace.join(".knit/projects/bodies.project.json");
    let publish = || -> Value {
        let project: Value =
            serde_json::from_str(&fs::read_to_string(&project_path).unwrap()).unwrap();
        project["publish"].clone()
    };

    let set = knit(
        &workspace,
        [
            "project",
            "set-publish",
            "--title",
            "file",
            "--body-file",
            "PR-{repo}.md",
            "--body-fallback",
            "upstream-template",
        ],
    );
    assert!(set.contains("title file"), "{set}");
    assert_eq!(
        publish(),
        json!({"title": "file", "body": {"file": "PR-{repo}.md", "fallback": "upstream-template"}})
    );
    knit(
        &workspace,
        [
            "project",
            "set-publish",
            "frontend",
            "--title",
            "Frontend title",
            "--body-file",
            "frontend-review.md",
        ],
    );
    assert_eq!(
        publish()["repos"],
        json!({"frontend": {"title": "Frontend title", "bodyFile": "frontend-review.md"}})
    );

    let bad = knit_fails(
        &workspace,
        ["project", "set-publish", "--title", "Not a mode"],
    );
    assert!(bad.contains("commit-group, bundle-title, or file"), "{bad}");
    let bad = knit_fails(
        &workspace,
        [
            "project",
            "set-publish",
            "frontend",
            "--body-fallback",
            "knit",
        ],
    );
    assert!(bad.contains("project-wide"), "{bad}");
    knit_fails(&workspace, ["project", "set-publish"]);

    let cleared = knit(
        &workspace,
        ["project", "set-publish", "frontend", "--clear"],
    );
    assert!(
        cleared.contains("uses default titles and bodies"),
        "{cleared}"
    );
    assert!(publish().get("repos").is_none(), "{}", publish());
    knit(&workspace, ["project", "set-publish", "--clear"]);
    assert!(publish().is_null(), "{}", publish());

    knit(&workspace, ["bundle", "body files"]);
    let bundle_root = workspace.join(".knit/worktrees/body-files");
    append_line(&bundle_root.join("frontend/app.txt"), "body file change");
    knit(&workspace, ["commit", "--all", "-m", "Body file change"]);
    fs::write(
        bundle_root.join("PR-frontend.md"),
        "Title: Authored frontend title\nAuthored body\n",
    )
    .unwrap();

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    let preview = knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--dry-run"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(
        preview.contains("title: Authored frontend title")
            && preview.contains("body source: file:")
            && preview.contains("PR-frontend.md")
            && preview.contains("Authored body"),
        "{preview}"
    );

    fs::remove_dir_all(root).unwrap();
}

/// A project workspace with backend/frontend/docs repos in a bundle with
/// recorded work in all three, ready for lane publishing.
fn lane_bundle_ready(
    root: &std::path::Path,
    lanes: Value,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(root, "backend");
    let (_frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(root, "frontend");
    let (_docs_remote, docs, _docs_collaborator) = init_remote_repo(root, "docs");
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
    knit(
        &workspace,
        ["project", "add", "docs", docs.to_str().unwrap()],
    );

    let project_path = workspace.join(".knit/projects/demo.project.json");
    let mut project: Value =
        serde_json::from_str(&fs::read_to_string(&project_path).unwrap()).unwrap();
    project["landing"] = json!({ "provider": "github", "lanes": lanes });
    fs::write(
        &project_path,
        format!("{}\n", serde_json::to_string_pretty(&project).unwrap()),
    )
    .unwrap();

    knit(&workspace, ["bundle", "lane routing"]);
    for repo_id in ["backend", "frontend", "docs"] {
        append_line(
            &workspace
                .join(".knit/worktrees/lane-routing")
                .join(repo_id)
                .join("app.txt"),
            "lane change",
        );
    }
    knit(&workspace, ["commit", "--all", "-m", "Lane change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    (workspace, fake_bin, fake_gh_dir)
}

fn read_workspace_bundle(workspace: &std::path::Path, slug: &str) -> Value {
    serde_json::from_str(
        &fs::read_to_string(workspace.join(format!(".knit/bundles/{slug}.bundle.json"))).unwrap(),
    )
    .unwrap()
}

#[test]
fn pr_create_lane_routes_per_repo_default_and_null_entries() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = lane_bundle_ready(
        &root,
        json!({
            "staging": {
                "defaultBranch": "staging",
                "branches": { "backend": "staging-backend", "docs": null }
            }
        }),
    );

    git(
        &root.join("backend.git"),
        ["branch", "staging-backend", "main"],
    );
    git(&root.join("frontend.git"), ["branch", "staging", "main"]);

    // Every repo gets an open review first, so the lane run has to leave the
    // absent repo's existing review and body untouched.
    knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );
    for repo in ["backend", "frontend", "docs"] {
        assert!(fake_gh_dir.join(format!("create-{repo}.base")).exists());
    }

    let lane_run = knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--lane", "staging"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(
        lane_run.contains("not in lane `staging`: docs"),
        "{lane_run}"
    );
    let mut retargets: Vec<String> = fs::read_to_string(fake_gh_dir.join("retarget-order.txt"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    retargets.sort();
    assert_eq!(
        retargets,
        vec![
            "backend staging-backend".to_string(),
            "frontend staging".to_string(),
        ]
    );
    // Body sync covers exactly what the lane published: the absent repo's
    // body is not rewritten.
    assert!(fake_gh_dir.join("edit-backend.md").exists());
    assert!(fake_gh_dir.join("edit-frontend.md").exists());
    assert!(!fake_gh_dir.join("edit-docs.md").exists());
    assert_eq!(
        fs::read_to_string(fake_gh_dir.join("create-attempts-docs"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    let bundle = read_workspace_bundle(&workspace, "lane-routing");
    let bases: Vec<&str> = bundle["publications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|publication| {
            let base = publication["baseBranch"].as_str().unwrap();
            let repo = publication["repoId"].as_str().unwrap();
            assert!(base.contains("staging") || repo == "docs");
            base
        })
        .collect();
    assert_eq!(bases.len(), 3);
    let docs_base = bundle["publications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|publication| publication["repoId"] == "docs")
        .unwrap()["baseBranch"]
        .as_str()
        .unwrap();
    assert_eq!(docs_base, "main");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_lane_validation_fails_before_any_push_or_review_write() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = lane_bundle_ready(
        &root,
        json!({
            "staging": { "branches": { "backend": "staging" } },
            "conflicted": {
                "defaultBranch": "staging",
                "branches": { "*": null }
            }
        }),
    );

    // A selected repo the lane never maps is an error, and it must fire
    // before the worker pool starts: nothing is pushed, nothing created.
    let unmapped = knit_fails_with_fake_gh(
        &workspace,
        [
            "publish",
            "create",
            "--github",
            "--no-sync",
            "--lane",
            "staging",
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(
        unmapped.contains("has no branch for repository `frontend`"),
        "{unmapped}"
    );
    assert!(unmapped.contains("declare it absent"), "{unmapped}");
    assert!(!fake_gh_dir.join("create-attempted-backend").exists());
    assert!(!fake_gh_dir.join("create-attempted-frontend").exists());
    assert!(!git_success(
        &root.join("backend.git"),
        ["rev-parse", "refs/heads/knit/lane-routing"],
    ));

    let unknown = knit_fails_with_fake_gh(
        &workspace,
        [
            "publish",
            "create",
            "--github",
            "--no-sync",
            "--lane",
            "nope",
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(unknown.contains("Unknown landing lane `nope`"), "{unknown}");

    let conflicted = knit_fails_with_fake_gh(
        &workspace,
        [
            "publish",
            "create",
            "--github",
            "--no-sync",
            "--lane",
            "conflicted",
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(
        conflicted.contains(
            "declares defaultBranch `staging` and a null branches.*, which contradict each other"
        ),
        "{conflicted}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn publish_create_rejects_base_flag_and_conflicting_destination_flags() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "flag guard"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);

    let base = knit_fails(&workspace, ["publish", "create", "--base", "release"]);
    assert!(base.contains("unexpected argument"), "{base}");
    assert!(base.contains("--base"), "{base}");

    let both = knit_fails(
        &workspace,
        [
            "publish", "create", "--target", "release", "--lane", "staging",
        ],
    );
    assert!(both.contains("cannot be used with"), "{both}");

    let artifact_lane = knit_fails(
        &workspace,
        [
            "publish",
            "create",
            "--from-artifact",
            "bundle.json",
            "--lane",
            "staging",
        ],
    );
    assert!(
        artifact_lane.contains("cannot be used with"),
        "{artifact_lane}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn renew_with_a_changed_target_keeps_the_renewal_contract() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    // Real review bases must exist for publication author/signing preflight.
    git(&root.join("backend.git"), ["branch", "release", "main"]);
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "renew target"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/renew-target/backend");
    append_line(&feature.join("app.txt"), "first review");
    knit(&workspace, ["commit", "--all", "-m", "First review"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync"],
        &fake_bin,
        &fake_gh_dir,
    );

    // An open review is never replaced — and never quietly retargeted either.
    let open = knit_fails_with_fake_gh(
        &workspace,
        [
            "publish",
            "create",
            "--github",
            "--no-sync",
            "--renew",
            "--target",
            "release",
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(open.contains("is still open"), "{open}");
    assert!(!fake_gh_dir.join("retarget-order.txt").exists());
    assert!(!fake_gh_dir.join("next-backend.number").exists());

    fs::write(fake_gh_dir.join("merged-backend"), "").unwrap();
    fs::write(fake_gh_dir.join("next-backend.number"), "404").unwrap();
    append_line(&feature.join("app.txt"), "second review");
    knit(&workspace, ["commit", "--all", "-m", "Second review"]);

    let renewed = knit_with_fake_gh(
        &workspace,
        [
            "publish",
            "create",
            "--github",
            "--no-sync",
            "--renew",
            "--target",
            "release",
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(renewed.contains("created"), "{renewed}");
    assert!(renewed.contains("#404"), "{renewed}");
    assert_eq!(
        fs::read_to_string(fake_gh_dir.join("create-backend.base"))
            .unwrap()
            .trim(),
        "release"
    );
    assert!(!fake_gh_dir.join("retarget-order.txt").exists());

    let bundle = read_workspace_bundle(&workspace, "renew-target");
    assert_eq!(
        bundle["publications"][0]["url"].as_str(),
        Some("https://github.com/acme/backend/pull/404")
    );
    assert_eq!(
        bundle["publications"][0]["baseBranch"].as_str(),
        Some("release")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_pr_create_accepts_a_target_branch() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _backend_collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    knit(&workspace, ["bundle", "artifact target"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let backend_feature = workspace.join(".knit/worktrees/artifact-target/backend");
    append_line(&backend_feature.join("app.txt"), "artifact PR change");
    knit(&workspace, ["commit", "--all", "-m", "Artifact PR change"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);

    let artifact = workspace.join(".knit/bundles/artifact-target.bundle.json");
    let mut artifact_payload: Value =
        serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    artifact_payload["repos"][0]["remote"] = json!("https://github.com/acme/backend.git");
    fs::write(
        &artifact,
        serde_json::to_string_pretty(&artifact_payload).unwrap(),
    )
    .unwrap();

    let out = root.join("artifact-target.out.bundle.json");
    let create = knit_with_fake_gh(
        &root,
        vec![
            "publish".to_string(),
            "create".to_string(),
            "--github".to_string(),
            "--from-artifact".to_string(),
            artifact.to_string_lossy().to_string(),
            "--out".to_string(),
            out.to_string_lossy().to_string(),
            "--no-push".to_string(),
            "--no-sync".to_string(),
            "--target".to_string(),
            "release".to_string(),
        ],
        &fake_bin,
        &fake_gh_dir,
    );
    assert!(create.contains("created"), "{create}");

    let payload: Value =
        serde_json::from_str(&fs::read_to_string(fake_gh_dir.join("api-backend.json")).unwrap())
            .unwrap();
    assert_eq!(payload["base"].as_str(), Some("release"));

    let published: Value = serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(
        published["publications"][0]["baseBranch"].as_str(),
        Some("release")
    );

    fs::remove_dir_all(root).unwrap();
}

/// One bundle with one committed repo and a fake `gh` on PATH: the shared
/// setup for the publish-resilience tests below.
fn one_repo_ready_to_publish(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let (_remote, backend, _collaborator) = init_remote_repo(root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "venue capacity"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&feature.join("app.txt"), "publish resilience");
    knit(&workspace, ["commit", "--all", "-m", "Publish resilience"]);
    (workspace, feature)
}

#[test]
fn pr_create_retries_a_host_that_was_briefly_unavailable() {
    let root = unique_temp_dir();
    let (workspace, _feature) = one_repo_ready_to_publish(&root);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fake_gh_fail_create(&fake_gh_dir, "backend", "gh: Bad gateway (HTTP 502)", true);

    let create = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github"],
        &fake_bin,
        &fake_gh_dir,
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    assert!(
        create.contains("backend: retrying gh pr create (2/4) after HTTP 502"),
        "{create}"
    );
    assert!(create.contains("created"), "{create}");
    assert_eq!(fake_gh_create_attempts(&fake_gh_dir, "backend"), 2);

    let bundle = read_bundle(&workspace);
    assert_eq!(bundle["publications"].as_array().unwrap().len(), 1);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_does_not_retry_a_refused_credential() {
    let root = unique_temp_dir();
    let (workspace, _feature) = one_repo_ready_to_publish(&root);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fake_gh_fail_create(
        &fake_gh_dir,
        "backend",
        "gh: Bad credentials (HTTP 401)",
        false,
    );

    let create = knit_fails_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github"],
        &fake_bin,
        &fake_gh_dir,
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    // GitHub answered. Repeating the call would only repeat the answer.
    assert_eq!(
        fake_gh_create_attempts(&fake_gh_dir, "backend"),
        1,
        "{create}"
    );
    assert!(!create.contains("retrying"), "{create}");
    assert!(create.contains("PR create failed"), "{create}");
    assert!(create.contains("re-run `knit publish create`"), "{create}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_adopts_the_review_a_lost_create_already_made() {
    let root = unique_temp_dir();
    let (workspace, _feature) = one_repo_ready_to_publish(&root);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    // The shape of a create whose reply was lost: the PR exists on the host,
    // and the next create is told so.
    fake_gh_existing_after_create(&fake_gh_dir, "backend");
    fake_gh_fail_create(
        &fake_gh_dir,
        "backend",
        "gh: A pull request already exists for acme:knit/venue-capacity. (HTTP 422)",
        false,
    );

    let create = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github"],
        &fake_bin,
        &fake_gh_dir,
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    assert!(create.contains("exists"), "{create}");
    assert!(!create.contains("PR create failed"), "{create}");
    // A 422 is an answer, so the create itself is never repeated: the
    // existing review is looked up instead.
    assert_eq!(fake_gh_create_attempts(&fake_gh_dir, "backend"), 1);

    let bundle = read_bundle(&workspace);
    let publications = bundle["publications"].as_array().unwrap();
    assert_eq!(publications.len(), 1);
    assert_eq!(
        publications[0]["url"].as_str(),
        Some("https://github.com/acme/backend/pull/101")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_bounds_forge_writes_and_still_publishes_every_repo() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let names = ["one", "two", "three", "four", "five"];
    let mut paths = Vec::new();
    for name in names {
        let (_remote, repo, _collaborator) = init_remote_repo(&root, name);
        paths.push(repo);
    }
    knit(&workspace, ["bundle", "venue capacity"]);
    let mut add: Vec<String> = vec!["bundle".to_string(), "add".to_string()];
    add.extend(paths.iter().map(|path| path.to_str().unwrap().to_string()));
    knit(&workspace, &add);
    for name in names {
        let feature = workspace.join(format!(".knit/worktrees/venue-capacity/{name}"));
        append_line(&feature.join("app.txt"), "bounded publish");
    }
    knit(&workspace, ["commit", "--all", "-m", "Bounded publish"]);

    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);

    let create = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github"],
        &fake_bin,
        &fake_gh_dir,
        &[("KNIT_FORGE_JOBS", "2")],
    );
    assert!(
        create.contains("publishing 5 repo(s), 2 at a time"),
        "{create}"
    );
    assert_eq!(create.matches(": pushed ").count(), 5, "{create}");
    assert_eq!(create.matches(": created ").count(), 5, "{create}");
    assert!(create.contains("(5/5)"), "{create}");
    for name in names {
        assert_eq!(fake_gh_create_attempts(&fake_gh_dir, name), 1, "{name}");
    }

    let bundle = read_bundle(&workspace);
    assert_eq!(bundle["publications"].as_array().unwrap().len(), 5);

    fs::remove_dir_all(root).unwrap();
}

/// One project workspace with a backend repo, one committed bundle, a fake
/// forge, and a fake hosted sync remote sharing one directory (so their
/// request order is observable). The hosted server reports the canonical
/// web URL on bundle upsert.
fn hosted_publish_scaffold(root: &std::path::Path, web_url: Option<&str>) -> std::path::PathBuf {
    let (_backend_remote, backend, _collaborator) = init_remote_repo(root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["init", "demo"]);
    knit(
        &workspace,
        ["project", "add", "backend", backend.to_str().unwrap()],
    );
    let fake_dir = root.join("shared-fake");
    let base_url = spawn_fake_remote_push_api(&fake_dir);
    knit(&workspace, ["remote", "add", "hosted", &base_url]);
    if let Some(url) = web_url {
        fs::write(fake_dir.join("bundle-web-url"), format!("{url}\n")).unwrap();
    }

    knit(&workspace, ["bundle", "venue capacity"]);
    // The project's default repos (backend) join the bundle at creation.
    let feature = workspace.join(".knit/worktrees/venue-capacity/backend");
    append_line(&feature.join("app.txt"), "hosted link");
    knit(&workspace, ["commit", "--all", "-m", "Hosted link"]);
    write_fake_gh(&root.join("fake-bin"), &fake_dir);
    workspace
}

fn order_log(fake_dir: &std::path::Path) -> Vec<String> {
    fs::read_to_string(fake_dir.join("order-log.txt"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn artifact_bodies(fake_dir: &std::path::Path, slug: &str) -> Vec<Value> {
    fs::read_to_string(fake_dir.join(format!("artifact-{slug}.bodies")))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn hosted_url_is_learned_before_pr_create_and_final_artifact_records_publications() {
    let root = unique_temp_dir();
    let hosted_url = "https://app.example.test/bundles/rb-venue-capacity";
    let workspace = hosted_publish_scaffold(&root, Some(hosted_url));
    let fake_dir = root.join("shared-fake");

    let create = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github"],
        &root.join("fake-bin"),
        &fake_dir,
        &[("KNIT_REMOTE_TOKEN", "test-token")],
    );
    assert!(create.contains("created"), "{create}");
    assert!(create.contains("synced"), "{create}");

    // The hosted upsert (and its URL) landed before the review-object
    // create; the final sync's upsert follows the create.
    assert_eq!(
        order_log(&fake_dir),
        vec![
            "bundle-upsert".to_string(),
            "pr-create-backend".to_string(),
            "bundle-upsert".to_string(),
        ],
        "{create}"
    );

    // The initial PR body places the generic hosted link just below the heading.
    let body = fs::read_to_string(fake_dir.join("create-backend.md")).unwrap();
    let link = format!("[View bundle]({hosted_url})");
    assert!(
        body.contains(&format!("## Knit Bundle\n\n{link}\n\nThis PR")),
        "{body}"
    );

    // The local bundle records the learned URL alongside the publication.
    let bundle = read_bundle(&workspace);
    assert_eq!(
        bundle["syncTargets"][0]["webUrl"],
        json!(hosted_url),
        "{bundle}"
    );
    assert_eq!(bundle["publications"].as_array().unwrap().len(), 1);

    // The final artifact sync carried the publication.
    let bodies = artifact_bodies(&fake_dir, "venue-capacity");
    let last = bodies.last().unwrap();
    assert_eq!(
        last["payload"]["publications"].as_array().unwrap().len(),
        1,
        "{last}"
    );
    assert!(last["payload"].get("syncTargets").is_none(), "{last}");

    // The body-sync edit keeps the link on top of the user's prose.
    let edited = fs::read_to_string(fake_dir.join("edit-backend.md")).unwrap();
    assert!(
        edited.find(&link).unwrap() < edited.find("Existing body").unwrap(),
        "{edited}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn no_remote_flag_makes_no_hosted_calls_and_links_nothing() {
    let root = unique_temp_dir();
    let hosted_url = "https://app.example.test/bundles/rb-venue-capacity";
    let workspace = hosted_publish_scaffold(&root, Some(hosted_url));
    let fake_dir = root.join("shared-fake");

    let create = knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-remote"],
        &root.join("fake-bin"),
        &fake_dir,
    );
    assert!(create.contains("created"), "{create}");

    // No hosted request left the machine: no upsert order entry, no recorded
    // sync target, no link in the body.
    assert!(
        !order_log(&fake_dir)
            .iter()
            .any(|entry| entry == "bundle-upsert"),
        "{create}"
    );
    let body = fs::read_to_string(fake_dir.join("create-backend.md")).unwrap();
    assert!(!body.contains("[View bundle]"), "{body}");
    let bundle = read_bundle(&workspace);
    assert!(
        bundle
            .get("syncTargets")
            .and_then(|targets| targets.as_array())
            .is_none_or(|targets| targets.is_empty()),
        "{bundle}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unreachable_remote_warns_and_publishes_without_a_link() {
    let root = unique_temp_dir();
    let workspace = hosted_publish_scaffold(&root, None);
    let fake_dir = root.join("shared-fake");
    // Point the configured remote at a port that refuses connections.
    let config_path = workspace.join(".knit/config.json");
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["remotes"]["hosted"]["url"] = json!(unreachable_remote_url());
    fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let create = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github"],
        &root.join("fake-bin"),
        &fake_dir,
        &[("KNIT_REMOTE_TOKEN", "test-token")],
    );
    assert!(create.contains("created"), "{create}");
    assert!(create.contains("remote sync skipped"), "{create}");

    // Publishing proceeded; no URL was known, so no link is invented.
    let body = fs::read_to_string(fake_dir.join("create-backend.md")).unwrap();
    assert!(!body.contains("[View bundle]"), "{body}");
    let bundle = read_bundle(&workspace);
    assert!(
        bundle
            .get("syncTargets")
            .and_then(|targets| targets.as_array())
            .is_none_or(|targets| targets.is_empty()),
        "{bundle}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_cached_hosted_link_survives_a_later_remote_outage() {
    let root = unique_temp_dir();
    let hosted_url = "https://app.example.test/bundles/rb-venue-capacity";
    let workspace = hosted_publish_scaffold(&root, Some(hosted_url));
    let fake_dir = root.join("shared-fake");
    let (_frontend_remote, frontend, _frontend_collaborator) = init_remote_repo(&root, "frontend");

    let first = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github"],
        &root.join("fake-bin"),
        &fake_dir,
        &[("KNIT_REMOTE_TOKEN", "test-token")],
    );
    assert!(first.contains("created"), "{first}");

    // The hosted remote goes dark, and a second repo joins the bundle.
    let config_path = workspace.join(".knit/config.json");
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["remotes"]["hosted"]["url"] = json!(unreachable_remote_url());
    fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    knit(&workspace, ["bundle", "add", frontend.to_str().unwrap()]);
    let frontend_feature = workspace.join(".knit/worktrees/venue-capacity/frontend");
    append_line(&frontend_feature.join("app.txt"), "second repo");
    knit(&workspace, ["commit", "--all", "-m", "Second repo"]);

    let second = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github"],
        &root.join("fake-bin"),
        &fake_dir,
        &[("KNIT_REMOTE_TOKEN", "test-token")],
    );
    assert!(second.contains("created"), "{second}");
    assert!(second.contains("remote sync skipped"), "{second}");

    // Both bodies still carry the cached link the earlier sync learned.
    let link = format!("[View bundle]({hosted_url})");
    for repo in ["backend", "frontend"] {
        let edited = fs::read_to_string(fake_dir.join(format!("edit-{repo}.md"))).unwrap();
        assert!(edited.contains(&link), "{repo}: {edited}");
    }
    let bundle = read_bundle(&workspace);
    assert_eq!(bundle["syncTargets"][0]["webUrl"], json!(hosted_url));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_publish_uses_the_persisted_web_url_without_remote_calls() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _collaborator) = init_remote_repo(&root, "backend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "artifact hosted link"]);
    knit(&workspace, ["bundle", "add", backend.to_str().unwrap()]);
    let feature = workspace.join(".knit/worktrees/artifact-hosted-link/backend");
    append_line(&feature.join("app.txt"), "artifact link");
    knit(&workspace, ["commit", "--all", "-m", "Artifact link"]);

    let fake_dir = root.join("shared-fake");
    write_fake_gh(&root.join("fake-bin"), &fake_dir);

    // The artifact carries a sync target whose server already reported the
    // canonical URL: the persisted value is used as-is, with no remote.
    let hosted_url = "https://app.example.test/bundles/rb-artifact-hosted-link";
    let artifact = workspace.join(".knit/bundles/artifact-hosted-link.bundle.json");
    let mut payload: Value = serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    payload["repos"][0]["remote"] = json!("https://github.com/acme/backend.git");
    payload["syncTargets"] = json!([{
        "remote": "hosted",
        "bundleId": "rb-artifact-hosted-link",
        "apiUrl": "https://sync.example.test",
        "webUrl": hosted_url,
    }]);
    fs::write(&artifact, serde_json::to_string_pretty(&payload).unwrap()).unwrap();

    let out = root.join("artifact-hosted-link.out.bundle.json");
    let create = knit_with_fake_gh(
        &root,
        vec![
            "publish".to_string(),
            "create".to_string(),
            "--github".to_string(),
            "--from-artifact".to_string(),
            artifact.to_string_lossy().to_string(),
            "--out".to_string(),
            out.to_string_lossy().to_string(),
            "--no-push".to_string(),
        ],
        &root.join("fake-bin"),
        &fake_dir,
    );
    assert!(create.contains("created"), "{create}");

    // Artifact mode publishes through the GitHub REST API: the initial body
    // is the create payload's `body`.
    let payload: Value =
        serde_json::from_str(&fs::read_to_string(fake_dir.join("api-backend.json")).unwrap())
            .unwrap();
    let body = payload["body"].as_str().unwrap();
    let link = format!("[View bundle]({hosted_url})");
    assert!(
        body.contains(&format!("## Knit Bundle\n\n{link}\n\nThis PR")),
        "{body}"
    );

    // The output artifact preserves the sync target untouched.
    let published: Value = serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap();
    assert_eq!(published["syncTargets"][0]["webUrl"], json!(hosted_url));
    // No hosted request was made: artifact mode never syncs or pushes.
    assert!(
        !order_log(&fake_dir)
            .iter()
            .any(|entry| entry == "bundle-upsert"),
        "{create}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_hung_forge_cli_is_stopped_and_the_rerun_adopts_its_review() {
    let root = unique_temp_dir();
    let (workspace, _feature) = one_repo_ready_to_publish(&root);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fs::write(fake_gh_dir.join("create-hang-backend"), "").unwrap();

    let started = std::time::Instant::now();
    let output = knit_command_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
        &[("KNIT_FORGE_CLI_TIMEOUT", "2"), ("KNIT_RETRY_BASE_MS", "0")],
    )
    .output()
    .unwrap();
    let elapsed = started.elapsed();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    // The fake would have answered after 30 seconds.
    assert!(elapsed < std::time::Duration::from_secs(25), "{elapsed:?}");
    assert!(text.contains("`gh pr create` for"), "{text}");
    assert!(text.contains("timed out after 2s"), "{text}");
    assert!(text.contains("may still have applied it"), "{text}");
    // A write that timed out is not repeated.
    assert_eq!(fake_gh_create_attempts(&fake_gh_dir, "backend"), 1);
    for file in ["create-hang-backend.pid", "create-hang-backend.sleep"] {
        let pid = fs::read_to_string(fake_gh_dir.join(file)).unwrap();
        assert!(!process_alive(&pid), "{file} {pid} survived");
    }

    // The host stored the review before it stopped answering: the lock is
    // free and the rerun adopts the review instead of creating another.
    fs::remove_file(fake_gh_dir.join("create-hang-backend")).unwrap();
    fake_gh_existing_after_create(&fake_gh_dir, "backend");
    let rerun = knit_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github", "--no-sync", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
        &[("KNIT_FORGE_CLI_TIMEOUT", "2")],
    );
    assert_eq!(
        fake_gh_create_attempts(&fake_gh_dir, "backend"),
        1,
        "{rerun}"
    );
    let bundle = read_bundle(&workspace);
    assert_eq!(
        bundle["publications"][0]["url"].as_str(),
        Some("https://github.com/acme/backend/pull/101")
    );

    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn ctrl_c_takes_the_forge_cli_down_with_knit() {
    let root = unique_temp_dir();
    let (workspace, _feature) = one_repo_ready_to_publish(&root);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fs::write(fake_gh_dir.join("create-hang-backend"), "").unwrap();

    let mut child = knit_command_with_fake_gh(
        &workspace,
        ["publish", "create", "--github", "--no-sync", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
        &[],
    )
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .spawn()
    .unwrap();
    let sleep_file = fake_gh_dir.join("create-hang-backend.sleep");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while fs::read_to_string(&sleep_file).map_or(true, |pid| pid.trim().is_empty()) {
        assert!(
            std::time::Instant::now() < deadline,
            "gh pr create never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let sleeper = fs::read_to_string(&sleep_file).unwrap();
    assert!(std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap()
        .success());
    let status = child.wait().unwrap();
    assert!(!status.success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while process_alive(&sleeper) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!process_alive(&sleeper), "the forge CLI outlived knit");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_partial_publish_still_links_the_reviews_it_created() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _b) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _f) = init_remote_repo(&root, "frontend");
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
    for repo in ["backend", "frontend"] {
        append_line(
            &workspace.join(format!(".knit/worktrees/venue-capacity/{repo}/app.txt")),
            "partial publish",
        );
    }
    knit(&workspace, ["commit", "--all", "-m", "Partial publish"]);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fake_gh_fail_create(
        &fake_gh_dir,
        "frontend",
        "gh: Resource not accessible by integration (HTTP 403)",
        false,
    );

    let create = knit_fails_with_fake_gh_env(
        &workspace,
        ["publish", "create", "--github", "--no-remote"],
        &fake_bin,
        &fake_gh_dir,
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    assert!(create.contains("frontend: PR create failed"), "{create}");
    assert!(
        fake_gh_dir.join("edit-backend.md").exists(),
        "the created review's body was not synced:\n{create}"
    );
    assert!(!fake_gh_dir.join("edit-frontend.md").exists());
    assert!(
        create.contains("the cross-links to the retried repos are added"),
        "{create}"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn live_status_reads_every_repo_at_once() {
    let root = unique_temp_dir();
    let (workspace, fake_bin, fake_gh_dir) = publish_two_repo_bundle(&root);
    // Each `pr view` waits until both are in flight; a serial loop never meets.
    fs::write(fake_gh_dir.join("view-rendezvous"), "2").unwrap();
    let status = knit_with_fake_gh(
        &workspace,
        ["publish", "status", "--live"],
        &fake_bin,
        &fake_gh_dir,
    );
    for repo in ["backend", "frontend"] {
        assert!(
            fake_gh_dir.join(format!("view-met-{repo}")).exists(),
            "{repo} was read alone:\n{status}"
        );
    }
    let backend = status.find("backend").unwrap();
    let frontend = status.find("frontend").unwrap();
    assert!(backend < frontend, "{status}");

    for repo in ["backend", "frontend"] {
        fs::remove_file(fake_gh_dir.join(format!("view-arrived-{repo}"))).unwrap();
        fs::remove_file(fake_gh_dir.join(format!("view-met-{repo}"))).unwrap();
    }
    let check = knit_with_fake_gh(&workspace, ["land", "check"], &fake_bin, &fake_gh_dir);
    for repo in ["backend", "frontend"] {
        assert!(
            fake_gh_dir.join(format!("view-met-{repo}")).exists(),
            "{repo} was read alone:\n{check}"
        );
    }

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_publish_writes_the_reviews_it_opened_before_failing() {
    let root = unique_temp_dir();
    let (_backend_remote, backend, _) = init_remote_repo(&root, "backend");
    let (_frontend_remote, frontend, _) = init_remote_repo(&root, "frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    knit(&workspace, ["bundle", "artifact partial"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
        ],
    );
    for repo in ["backend", "frontend"] {
        append_line(
            &workspace.join(format!(".knit/worktrees/artifact-partial/{repo}/app.txt")),
            "artifact change",
        );
    }
    knit(&workspace, ["commit", "--all", "-m", "Artifact change"]);
    let artifact = workspace.join(".knit/bundles/artifact-partial.bundle.json");
    let mut payload: Value = serde_json::from_str(&fs::read_to_string(&artifact).unwrap()).unwrap();
    for repo in payload["repos"].as_array_mut().unwrap() {
        let id = repo["id"].as_str().unwrap().to_string();
        repo["remote"] = json!(format!("https://github.com/acme/{id}.git"));
    }
    fs::write(&artifact, serde_json::to_string_pretty(&payload).unwrap()).unwrap();
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    fake_gh_fail_create(
        &fake_gh_dir,
        "frontend",
        "gh: Bad credentials (HTTP 401)",
        false,
    );

    let out = root.join("artifact-partial.out.bundle.json");
    let create = knit_fails_with_fake_gh_env(
        &root,
        vec![
            "publish".to_string(),
            "create".to_string(),
            "--github".to_string(),
            "--from-artifact".to_string(),
            artifact.to_string_lossy().to_string(),
            "--out".to_string(),
            out.to_string_lossy().to_string(),
            "--no-push".to_string(),
            "--no-sync".to_string(),
        ],
        &fake_bin,
        &fake_gh_dir,
        &[("KNIT_RETRY_BASE_MS", "0")],
    );
    assert!(create.contains("PR create failed"), "{create}");
    assert!(
        create.contains(&format!(
            "re-run the same command with `--from-artifact {}`",
            out.display()
        )),
        "{create}"
    );

    let published: Value = serde_json::from_str(
        &fs::read_to_string(&out).unwrap_or_else(|_| panic!("no --out written:\n{create}")),
    )
    .unwrap();
    let publications = published["publications"].as_array().unwrap();
    assert_eq!(publications.len(), 1, "{published:#}");
    assert_eq!(publications[0]["repoId"], "backend");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn publish_records_the_review_head_commit_and_sync_follows_a_new_push() {
    let root = unique_temp_dir();
    let (workspace, feature) = one_repo_ready_to_publish(&root);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);

    let first = git(&feature, ["rev-parse", "HEAD"]).trim().to_string();
    fs::write(fake_gh_dir.join("head-backend"), &first).unwrap();
    knit_with_fake_gh(&workspace, ["publish", "create"], &fake_bin, &fake_gh_dir);
    let bundle = read_bundle(&workspace);
    assert_eq!(
        bundle["publications"][0]["headSha"].as_str(),
        Some(first.as_str())
    );

    append_line(&feature.join("app.txt"), "second change");
    knit(&workspace, ["commit", "--all", "-m", "Second change"]);
    knit_with_fake_gh(&workspace, ["push", "--no-remote"], &fake_bin, &fake_gh_dir);
    let second = git(&feature, ["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(first, second);
    fs::write(fake_gh_dir.join("head-backend"), &second).unwrap();
    knit_with_fake_gh(&workspace, ["publish", "sync"], &fake_bin, &fake_gh_dir);
    let bundle = read_bundle(&workspace);
    assert_eq!(
        bundle["publications"][0]["headSha"].as_str(),
        Some(second.as_str())
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pr_create_sets_the_upstream_so_plain_git_pull_works() {
    let root = unique_temp_dir();
    let (workspace, feature) = one_repo_ready_to_publish(&root);
    let fake_gh_dir = root.join("fake-gh");
    let fake_bin = root.join("fake-bin");
    write_fake_gh(&fake_bin, &fake_gh_dir);
    knit_with_fake_gh(
        &workspace,
        ["publish", "create", "--github"],
        &fake_bin,
        &fake_gh_dir,
    );
    assert_eq!(
        git(&feature, ["config", "branch.knit/venue-capacity.remote"]).trim(),
        "origin"
    );

    let collaborator = root.join("backend-collaborator");
    git(&collaborator, ["fetch", "origin"]);
    git(
        &collaborator,
        [
            "checkout",
            "-B",
            "knit/venue-capacity",
            "origin/knit/venue-capacity",
        ],
    );
    append_line(&collaborator.join("app.txt"), "from elsewhere");
    git(&collaborator, ["commit", "--all", "-m", "From elsewhere"]);
    git(&collaborator, ["push", "origin", "knit/venue-capacity"]);
    let pushed = git(&collaborator, ["rev-parse", "HEAD"]);

    git(&feature, ["pull", "--ff-only"]);
    assert_eq!(git(&feature, ["rev-parse", "HEAD"]), pushed);

    fs::remove_dir_all(root).unwrap();
}
