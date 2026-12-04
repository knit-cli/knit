mod common;

use common::*;
use std::fs;

#[test]
fn three_repo_feature_flow_creates_reviewable_bundle_nodes() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let scraper = root.join("scraper");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");
    init_repo(&scraper, "scraper");

    knit(&workspace, ["bundle", "venue capacity"]);
    let bundle_path = knit(&workspace, ["bundle", "path"]);
    assert!(bundle_path
        .trim_end()
        .ends_with("venue-capacity.bundle.json"));
    let printed_bundle = knit(&workspace, ["bundle", "print"]);
    assert!(printed_bundle.contains("\"kind\": \"ChangeGroup\""));
    assert!(printed_bundle.contains("\"id\": \"venue-capacity\""));
    let valid_bundle = knit(&workspace, ["bundle", "validate"]);
    assert!(valid_bundle.contains("Bundle valid"));
    knit(
        &workspace,
        [
            "bundle",
            "add",
            backend.to_str().unwrap(),
            frontend.to_str().unwrap(),
            scraper.to_str().unwrap(),
        ],
    );

    assert!(workspace
        .join(".knit/worktrees/venue-capacity/backend")
        .exists());
    assert!(workspace
        .join(".knit/worktrees/venue-capacity/frontend")
        .exists());
    assert!(workspace
        .join(".knit/worktrees/venue-capacity/scraper")
        .exists());

    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/backend/app.txt"),
        "capacity backend api",
    );
    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"),
        "capacity frontend ui",
    );
    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/scraper/app.txt"),
        "capacity scraper feed",
    );
    fs::write(
        workspace.join(".knit/worktrees/venue-capacity/frontend/untracked.txt"),
        "not in git yet\n",
    )
    .unwrap();

    let frontend_git_status = knit(
        &workspace,
        ["git", "status", "--short", frontend.to_str().unwrap()],
    );
    assert!(frontend_git_status.contains("M app.txt"));
    assert!(frontend_git_status.contains("?? untracked.txt"));

    let all_git_status = knit(&workspace, ["git", "status", "--short"]);
    assert!(all_git_status.contains("== backend"));
    assert!(all_git_status.contains("== frontend"));
    assert!(all_git_status.contains("== scraper"));

    let diff_stat = knit(&workspace, ["diff", "--stat"]);
    assert!(diff_stat.contains("Bundle: venue-capacity (workspace)"));
    assert!(diff_stat.contains("== backend"));
    assert!(diff_stat.contains("== frontend"));
    assert!(diff_stat.contains("== scraper"));
    assert!(diff_stat.contains("app.txt"));

    let frontend_diff = knit(&workspace, ["diff", "frontend"]);
    assert!(frontend_diff.contains("Bundle: venue-capacity (workspace)"));
    assert!(frontend_diff.contains("capacity frontend ui"));
    assert!(!frontend_diff.contains("untracked.txt"));
    assert!(!frontend_diff.contains("capacity backend api"));

    let stage_output = knit(&workspace, ["add"]);
    assert!(stage_output.contains("backend: staged"));
    assert!(stage_output.contains("frontend: staged"));
    assert!(stage_output.contains("scraper: staged"));

    knit(
        &workspace,
        ["commit", "-m", "Add venue capacity integration"],
    );
    let log_output = knit(&workspace, ["log"]);
    assert!(log_output.contains("Add venue capacity integration"));
    assert!(log_output.contains("backend"));
    assert!(log_output.contains("frontend"));
    assert!(log_output.contains("scraper"));
    let show_head = knit(&workspace, ["show", "HEAD"]);
    assert!(show_head.contains("commit.group"));
    assert!(show_head.contains("Add venue capacity integration"));
    assert!(show_head.contains("backend"));
    assert!(show_head.contains("app.txt"));

    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"),
        "manual frontend polish",
    );
    git(
        &workspace.join(".knit/worktrees/venue-capacity/frontend"),
        ["add", "app.txt"],
    );
    git(
        &workspace.join(".knit/worktrees/venue-capacity/frontend"),
        ["commit", "-m", "Manual frontend polish"],
    );
    let raw_frontend_sha = git(
        &workspace.join(".knit/worktrees/venue-capacity/frontend"),
        ["rev-parse", "HEAD"],
    );

    let status_output = knit(&workspace, ["status"]);
    assert!(status_output.contains("frontend"));
    assert!(status_output.contains("unrecorded commits: 1"));

    let sync_output = knit(&workspace, ["sync"]);
    assert!(sync_output.contains("frontend: observed 1 unrecorded commit(s)"));
    let observed_log = knit(&workspace, ["log"]);
    assert!(observed_log.contains("observed git changes"));
    assert!(observed_log.contains("frontend"));
    assert!(observed_log.contains(&raw_frontend_sha[..7]));
    let observed_show = knit(&workspace, ["show", &raw_frontend_sha[..7]]);
    assert!(observed_show.contains("git.observed"));
    assert!(observed_show.contains("Manual frontend polish"));
    assert!(observed_show.contains(&raw_frontend_sha[..7]));
    let previous_show = knit(&workspace, ["show", "HEAD~1"]);
    assert!(previous_show.contains("commit.group"));
    assert!(previous_show.contains("Add venue capacity integration"));
    let limited_log = knit(&workspace, ["log", "-n", "1"]);
    assert!(limited_log.contains("observed git changes"));
    assert!(!limited_log.contains("Add venue capacity integration"));
    let shorthand_log = knit(&workspace, ["log", "-1"]);
    assert!(shorthand_log.contains("observed git changes"));
    assert!(!shorthand_log.contains("Add venue capacity integration"));

    knit(
        &workspace,
        ["bundle", "remove", "--keep-worktree", "scraper"],
    );

    let bundle = read_bundle(&workspace);
    assert_eq!(bundle["kind"], "ChangeGroup");
    assert_eq!(bundle["repos"].as_array().unwrap().len(), 2);
    for repo in bundle["repos"].as_array().unwrap() {
        assert!(repo["baseSha"].as_str().is_some());
        assert!(repo["headSha"].as_str().is_some());
    }
    assert!(workspace
        .join(".knit/worktrees/venue-capacity/scraper")
        .exists());

    let node_types = bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        node_types,
        vec![
            "feature.created",
            "repo.added",
            "worktree.materialized",
            "commit.group",
            "git.observed",
            "repo.removed",
        ]
    );
    let observed = bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["type"] == "git.observed")
        .unwrap();
    assert_eq!(
        observed["repoChanges"][0]["repoId"].as_str(),
        Some("frontend")
    );
    assert_eq!(
        observed["repoChanges"][0]["movement"].as_str(),
        Some("advanced")
    );
    assert_eq!(
        observed["repoChanges"][0]["commits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    git(
        &workspace.join(".knit/worktrees/venue-capacity/frontend"),
        ["reset", "--hard", "HEAD~1"],
    );

    let rewind_status = knit(&workspace, ["status"]);
    assert!(rewind_status.contains("frontend"));
    assert!(rewind_status.contains("rewound commits: 1"));

    let rewind_sync = knit(&workspace, ["sync"]);
    assert!(rewind_sync.contains("frontend: observed rewind removing 1 commit(s)"));
    let rewind_log = knit(&workspace, ["log"]);
    assert!(rewind_log.contains("rewound"));
    assert!(rewind_log.contains(&raw_frontend_sha[..7]));
    let rewind_show = knit(&workspace, ["show", "HEAD"]);
    assert!(rewind_show.contains("git.observed"));
    assert!(rewind_show.contains("rewound"));
    assert!(rewind_show.contains(&raw_frontend_sha[..7]));

    let bundle = read_bundle(&workspace);
    let observed_nodes = bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["type"] == "git.observed")
        .collect::<Vec<_>>();
    assert_eq!(observed_nodes.len(), 2);
    let rewind_observed = observed_nodes[1];
    assert_eq!(
        rewind_observed["repoChanges"][0]["movement"].as_str(),
        Some("rewound")
    );
    assert_eq!(
        rewind_observed["repoChanges"][0]["droppedCommits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let rewind_observed_id = rewind_observed["id"].as_str().unwrap().to_string();

    assert_eq!(
        bundle["headNodeId"].as_str(),
        bundle["nodes"].as_array().unwrap().last().unwrap()["id"].as_str()
    );

    let raw_frontend_target = &raw_frontend_sha[..7];
    let rewind_revert_plan = knit(&workspace, ["revert", raw_frontend_target]);
    assert!(rewind_revert_plan.contains("cherryPick"));
    let rewind_revert_apply = knit(&workspace, ["revert", raw_frontend_target, "--apply"]);
    assert!(rewind_revert_apply.contains("Recorded revert group"));
    assert!(
        fs::read_to_string(workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"))
            .unwrap()
            .contains("manual frontend polish")
    );
    let bundle = read_bundle(&workspace);
    let latest = bundle["nodes"].as_array().unwrap().last().unwrap();
    assert_eq!(latest["type"].as_str(), Some("revert.group"));
    assert_eq!(
        latest["targetNodeId"].as_str(),
        Some(rewind_observed_id.as_str())
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn revert_plans_and_applies_commit_groups_and_observed_git() {
    let root = unique_temp_dir();
    let backend = root.join("backend");
    let frontend = root.join("frontend");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    init_repo(&backend, "backend");
    init_repo(&frontend, "frontend");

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
        "feature backend",
    );
    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"),
        "feature frontend",
    );
    knit(&workspace, ["commit", "--all", "-m", "Feature change"]);
    let bundle = read_bundle(&workspace);
    let feature_backend_sha = bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["type"] == "commit.group")
        .unwrap()["commits"][0]["sha"]
        .as_str()
        .unwrap()
        .to_string();
    let feature_backend_target = &feature_backend_sha[..7];

    let unplanned_apply = knit_fails(&workspace, ["revert", feature_backend_target, "--apply"]);
    assert!(unplanned_apply.contains("No revert plan found"));

    let plan = knit(&workspace, ["revert", feature_backend_target]);
    assert!(plan.contains("Revert plan"));
    assert!(plan.contains("backend"));
    assert!(plan.contains("frontend"));
    assert!(plan.contains(&format!("knit revert {feature_backend_target} --apply")));

    let apply = knit(&workspace, ["revert", feature_backend_target, "--apply"]);
    assert!(apply.contains("Recorded revert group"));
    let log = knit(&workspace, ["log", "-1"]);
    assert!(log.contains("revert"));
    let show_revert = knit(&workspace, ["show", "HEAD"]);
    assert!(show_revert.contains("revert.group"));
    assert!(show_revert.contains("Revert Feature change"));
    assert!(
        !fs::read_to_string(workspace.join(".knit/worktrees/venue-capacity/backend/app.txt"))
            .unwrap()
            .contains("feature backend")
    );
    assert!(
        !fs::read_to_string(workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"))
            .unwrap()
            .contains("feature frontend")
    );

    append_line(
        &workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"),
        "raw frontend",
    );
    git(
        &workspace.join(".knit/worktrees/venue-capacity/frontend"),
        ["add", "app.txt"],
    );
    git(
        &workspace.join(".knit/worktrees/venue-capacity/frontend"),
        ["commit", "-m", "Raw frontend"],
    );
    let raw_frontend_sha = git(
        &workspace.join(".knit/worktrees/venue-capacity/frontend"),
        ["rev-parse", "HEAD"],
    );
    let raw_frontend_target = &raw_frontend_sha[..7];
    knit(&workspace, ["sync"]);

    let observed_plan = knit(&workspace, ["revert", raw_frontend_target]);
    assert!(observed_plan.contains("observed git changes"));
    assert!(observed_plan.contains("frontend"));
    let observed_apply = knit(&workspace, ["revert", raw_frontend_target, "--apply"]);
    assert!(observed_apply.contains("Recorded revert group"));
    assert!(
        !fs::read_to_string(workspace.join(".knit/worktrees/venue-capacity/frontend/app.txt"))
            .unwrap()
            .contains("raw frontend")
    );

    let bundle = read_bundle(&workspace);
    let node_types = bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        node_types
            .iter()
            .filter(|node_type| **node_type == "revert.group")
            .count(),
        2
    );

    let latest = bundle["nodes"].as_array().unwrap().last().unwrap();
    assert_eq!(latest["type"].as_str(), Some("revert.group"));
    assert!(latest["targetNodeId"].as_str().is_some());

    fs::remove_dir_all(root).unwrap();
}

fn commit_group_repos(workspace: &std::path::Path) -> Vec<Vec<String>> {
    read_bundle(workspace)["commitGroups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            group["commits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|commit| commit["repoId"].as_str().unwrap().to_string())
                .collect()
        })
        .collect()
}

#[test]
fn commit_names_its_reach_and_limits_itself_to_selected_repos() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    for repo in ["backend", "frontend", "scraper"] {
        init_repo(&root.join(repo), repo);
    }
    knit(&workspace, ["bundle", "venue capacity"]);
    knit(
        &workspace,
        [
            "bundle",
            "add",
            root.join("backend").to_str().unwrap(),
            root.join("frontend").to_str().unwrap(),
            root.join("scraper").to_str().unwrap(),
        ],
    );
    let checkout = |repo: &str| workspace.join(".knit/worktrees/venue-capacity").join(repo);
    append_line(&checkout("backend").join("app.txt"), "backend change");
    append_line(&checkout("frontend").join("app.txt"), "frontend change");
    fs::write(checkout("frontend").join("new.txt"), "new file\n").unwrap();
    // Another agent's unfinished work in a checkout this agent never touched.
    append_line(&checkout("scraper").join("app.txt"), "someone else's work");

    // A dry run, which needs no message, lists every repo an unqualified
    // --all would commit, and stops.
    let dry_run = knit(&workspace, ["commit", "--all", "--dry-run"]);
    assert!(
        dry_run.contains("backend: will stage and commit 1 file"),
        "{dry_run}"
    );
    assert!(
        dry_run.contains("frontend: will stage and commit 2 files"),
        "{dry_run}"
    );
    assert!(
        dry_run.contains("scraper: will stage and commit 1 file"),
        "{dry_run}"
    );
    assert!(dry_run.contains("Dry run: nothing was staged or committed."));
    for repo in ["backend", "frontend", "scraper"] {
        assert_eq!(
            git(&checkout(repo), ["diff", "--cached", "--name-only"]),
            ""
        );
    }
    assert!(commit_group_repos(&workspace).is_empty());

    // A selector that matches no tracked repo fails before anything is staged.
    let unknown = knit_fails(&workspace, ["commit", "--all", "-m", "Typo", "backnd"]);
    assert!(
        unknown.contains("No tracked repo matched `backnd`"),
        "{unknown}"
    );
    assert!(unknown.contains("this bundle tracks backend, frontend, scraper"));
    for repo in ["backend", "frontend", "scraper"] {
        assert_eq!(
            git(&checkout(repo), ["diff", "--cached", "--name-only"]),
            ""
        );
    }
    assert!(commit_group_repos(&workspace).is_empty());

    // Positional selectors and -r/--repo both limit --all; the scraper
    // checkout is neither staged nor committed nor recorded.
    let committed = knit(
        &workspace,
        [
            "commit",
            "--all",
            "-m",
            "Backend and frontend",
            "backend",
            "-r",
            "frontend",
        ],
    );
    let plan_line = committed
        .find("backend: will stage and commit 1 file")
        .expect(&committed);
    let commit_line = committed.find("backend: committed").expect(&committed);
    assert!(
        plan_line < commit_line,
        "the plan is printed before committing"
    );
    assert!(committed.contains("frontend: will stage and commit 2 files"));
    assert!(!committed.contains("scraper"), "{committed}");
    assert_eq!(
        commit_group_repos(&workspace),
        vec![vec!["backend".to_string(), "frontend".to_string()]]
    );
    assert_eq!(
        git(&checkout("scraper"), ["status", "--short"]).trim_end(),
        " M app.txt"
    );

    // Without --all, a selector limits the commit to staged changes in the
    // named repos; staged work elsewhere stays staged.
    append_line(
        &checkout("backend").join("app.txt"),
        "second backend change",
    );
    knit(&workspace, ["add", "backend"]);
    knit(&workspace, ["add", "scraper"]);
    let staged = knit(
        &workspace,
        ["commit", "-m", "Backend follow-up", "--repo", "backend"],
    );
    assert!(
        staged.contains("backend: will commit 1 staged file"),
        "{staged}"
    );
    assert!(!staged.contains("scraper"), "{staged}");
    assert_eq!(
        git(&checkout("scraper"), ["status", "--short"]).trim_end(),
        "M  app.txt"
    );
    assert_eq!(commit_group_repos(&workspace).len(), 2);
    assert_eq!(
        commit_group_repos(&workspace)[1],
        vec!["backend".to_string()]
    );

    // A named repo with nothing to commit says so.
    let nothing = knit_fails(&workspace, ["commit", "-m", "Nothing", "frontend"]);
    assert!(nothing.contains("frontend: nothing to commit"), "{nothing}");
    assert!(nothing.contains("No staged changes found in the selected checkouts."));

    fs::remove_dir_all(root).unwrap();
}

/// After committing, `knit commit` says per repository what went into each
/// commit and what is still uncommitted, and why a repository got no commit,
/// so nobody has to run `git status` and `git log --stat` in each checkout.
/// The existing `committed` and `Recorded commit group` lines keep their text.
#[test]
fn commit_reports_what_each_repo_committed_and_what_is_left() {
    let root = unique_temp_dir();
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let repos = ["alpha", "beta", "gamma", "delta"].map(|name| root.join(name));
    for repo in &repos {
        init_repo(repo, repo.file_name().unwrap().to_str().unwrap());
    }
    knit(&workspace, ["bundle", "report"]);
    let mut add = vec!["bundle".to_string(), "add".to_string()];
    add.extend(repos.iter().map(|repo| repo.to_str().unwrap().to_string()));
    knit(&workspace, add);
    let checkout = |name: &str| workspace.join(".knit/worktrees/report").join(name);

    // alpha: one staged line, then an unstaged edit and an untracked file.
    append_line(&checkout("alpha").join("app.txt"), "staged");
    git(&checkout("alpha"), ["add", "app.txt"]);
    append_line(&checkout("alpha").join("app.txt"), "not staged");
    fs::write(checkout("alpha").join("notes.txt"), "scratch\n").unwrap();
    // beta: everything staged, two files.
    append_line(&checkout("beta").join("app.txt"), "beta change");
    fs::write(checkout("beta").join("new.txt"), "one\ntwo\n").unwrap();
    git(&checkout("beta"), ["add", "-A"]);
    // gamma: changes, none staged. Every untracked file counts, not the dir.
    append_line(&checkout("gamma").join("app.txt"), "gamma change");
    fs::create_dir_all(checkout("gamma").join("new")).unwrap();
    fs::write(checkout("gamma").join("new/a.txt"), "a\n").unwrap();
    fs::write(checkout("gamma").join("new/b.txt"), "b\n").unwrap();
    // delta: untouched.

    let output = knit(&workspace, ["commit", "-m", "Report what was committed"]);
    let lines: Vec<&str> = output.lines().collect();
    let alpha = lines
        .iter()
        .position(|line| line.starts_with("alpha: committed "))
        .unwrap_or_else(|| panic!("{output}"));
    assert_eq!(
        lines[alpha + 1],
        "  1 file changed, 1 insertion(+); still uncommitted: 1 tracked change, 1 untracked file",
        "{output}"
    );
    let beta = lines
        .iter()
        .position(|line| line.starts_with("beta: committed "))
        .unwrap_or_else(|| panic!("{output}"));
    assert_eq!(
        lines[beta + 1],
        "  2 files changed, 3 insertions(+); checkout clean",
        "{output}"
    );
    assert!(
        lines.contains(
            &"gamma: nothing committed, not staged: 1 tracked change, 2 untracked files (stage with `knit add`)"
        ),
        "{output}"
    );
    assert!(
        lines.contains(&"delta: nothing to commit, checkout clean"),
        "{output}"
    );
    assert!(
        lines.last().unwrap().starts_with("Recorded commit group "),
        "{output}"
    );

    // Nothing staged anywhere: the run fails as before, and says per repo why.
    let nothing = knit_fails(&workspace, ["commit", "-m", "Nothing staged"]);
    assert!(nothing.contains("No staged changes found in tracked checkouts."));
    assert!(
        nothing
            .contains("alpha: nothing committed, not staged: 1 tracked change, 1 untracked file"),
        "{nothing}"
    );
    assert!(
        nothing.contains("beta: nothing to commit, checkout clean"),
        "{nothing}"
    );

    // --all stages everything, so every committed checkout ends clean.
    let all = knit(&workspace, ["commit", "--all", "-m", "Commit the rest"]);
    assert!(
        all.contains("alpha: committed ") && all.contains("gamma: committed "),
        "{all}"
    );
    assert!(
        all.contains("  2 files changed, 2 insertions(+); checkout clean"),
        "{all}"
    );
    assert!(
        all.contains("  3 files changed, 3 insertions(+); checkout clean"),
        "{all}"
    );
    assert!(
        all.contains("beta: nothing to commit, checkout clean"),
        "{all}"
    );
    assert!(
        !all.contains("still uncommitted") && !all.contains("not staged"),
        "{all}"
    );

    fs::remove_dir_all(root).unwrap();
}
