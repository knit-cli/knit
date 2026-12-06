//! How a checkout's position is compared with the bundle ledger: a checkout
//! that is behind the recorded head is not a rewind, and commits a merge
//! brings in from the base branch are not the bundle's own work.
mod common;
use common::*;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

const BRANCH: &str = "knit/shared";
const ENV: [(&str, &str); 1] = [("KNIT_REMOTE_TOKEN", "test-token")];

fn head(checkout: &Path) -> String {
    git(checkout, ["rev-parse", "HEAD"]).trim().to_string()
}

fn bundle(workspace: &Path) -> Value {
    serde_json::from_slice(&fs::read(workspace.join(".knit/bundles/shared.bundle.json")).unwrap())
        .unwrap()
}

fn last_node(bundle: &Value) -> &Value {
    bundle["nodes"].as_array().unwrap().last().unwrap()
}

/// Every movement any `git.observed` node records, in ledger order.
fn observed_movements(bundle: &Value) -> Vec<String> {
    bundle["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["type"] == "git.observed")
        .flat_map(|node| node["repoChanges"].as_array().unwrap())
        .map(|change| change["movement"].as_str().unwrap().to_string())
        .collect()
}

/// One bundle used from two machines. Each machine has its own clone of the
/// same origin and its own workspace; both talk to one sync remote.
struct Machines {
    origin: PathBuf,
    server: PathBuf,
    a: PathBuf,
    a_checkout: PathBuf,
    b: PathBuf,
    b_checkout: PathBuf,
}

impl Machines {
    /// Machine A creates the bundle, commits once and pushes the branch and
    /// the ledger. Machine B pulls the bundle, so both sit on that commit.
    fn new() -> Self {
        let root = unique_temp_dir();
        let (origin, clone_a, clone_b) = init_remote_repo(&root, "backend");
        let server = root.join("sync-server");
        let url = spawn_fake_remote_push_api(&server);
        fs::write(server.join("stateful-artifacts"), "").unwrap();
        let a = root.join("machine-a");
        let b = root.join("machine-b");
        for (workspace, clone) in [(&a, &clone_a), (&b, &clone_b)] {
            fs::create_dir_all(workspace).unwrap();
            knit_with_env(workspace, ["init", "demo"], &ENV);
            knit_with_env(
                workspace,
                ["project", "add", "backend", clone.to_str().unwrap()],
                &ENV,
            );
            knit_with_env(workspace, ["remote", "add", "hosted", &url], &ENV);
        }
        knit_with_env(&a, ["bundle", "shared"], &ENV);
        let machines = Self {
            origin,
            server,
            a_checkout: a.join(".knit/worktrees/shared/backend"),
            b_checkout: b.join(".knit/worktrees/shared/backend"),
            a,
            b,
        };
        machines.a_commits_and_pushes(&["First change"]);
        knit_with_env(&machines.b, ["bundle", "pull", "shared"], &ENV);
        assert_eq!(head(&machines.b_checkout), head(&machines.a_checkout));
        machines
    }

    /// Machine A records one commit per subject, then pushes the branch to
    /// origin and the ledger to the sync remote.
    fn a_commits_and_pushes(&self, subjects: &[&str]) -> Vec<String> {
        let mut shas = Vec::new();
        for subject in subjects {
            append_line(&self.a_checkout.join("app.txt"), subject);
            knit_with_env(&self.a, ["commit", "--all", "-m", subject], &ENV);
            shas.push(head(&self.a_checkout));
        }
        knit_with_env(&self.a, ["push"], &ENV);
        self.serve_pushed_artifact();
        shas
    }

    /// The sync remote answers reads with the artifact it last accepted.
    fn serve_pushed_artifact(&self) {
        let payload: Value = serde_json::from_slice(
            &fs::read(self.server.join("rb-shared.artifact-payload")).unwrap(),
        )
        .unwrap();
        let hash = fs::read_to_string(self.server.join("rb-shared.artifact-current")).unwrap();
        let export = json!({"data": {
            "project": {"id": "proj-1", "slug": "demo"},
            "knitProject": null,
            "repositories": [],
            "bundles": [{
                "id": "rb-shared", "slug": "shared", "lifecycleState": "open",
                "currentArtifact": {"artifactHash": hash.trim(), "payload": payload},
            }],
            "historyEvents": [],
        }});
        fs::write(self.server.join("export.json"), export.to_string()).unwrap();
    }

    /// Run on machine B from inside its bundle checkout.
    fn b(&self, args: &[&str]) -> String {
        knit_with_env(&self.b_checkout, args, &ENV)
    }

    /// What the sync remote holds for the bundle.
    fn remote_ledger(&self) -> Value {
        serde_json::from_slice(&fs::read(self.server.join("rb-shared.artifact-payload")).unwrap())
            .unwrap()
    }

    fn origin_branch(&self) -> String {
        git(&self.origin, ["rev-parse", BRANCH]).trim().to_string()
    }
}

/// Machine B's checkout is still on the commit both machines started from
/// when the ledger arrives with two commits machine A made. Nothing on B was
/// rewound: B never had those commits.
#[test]
fn a_checkout_behind_the_ledger_reads_as_behind_and_records_no_rewind() {
    let m = Machines::new();
    let start = head(&m.b_checkout);
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    let recorded = bundle(&m.a);

    // Artifact only: the ledger moves, the checkout does not.
    m.b(&["sync", "pull", "--bundles"]);
    assert_eq!(head(&m.b_checkout), start);
    assert_eq!(bundle(&m.b)["nodes"], recorded["nodes"]);

    // The ledger got here before the commits did.
    let status = m.b(&["status"]);
    assert!(
        status.contains(&format!(
            "clean (recorded head {} is not in this checkout; run `knit pull`)",
            &ahead[1][..7]
        )),
        "{status}"
    );
    let sync = m.b(&["sync"]);
    assert!(sync.contains("is not in this checkout"), "{sync}");
    assert_eq!(bundle(&m.b)["nodes"], recorded["nodes"]);

    // With the commits fetched, the checkout is an ancestor of the recorded
    // head: the same shape a reset leaves behind.
    git(&m.b_checkout, ["fetch", "origin"]);
    let status = m.b(&["status"]);
    assert!(
        status.contains("clean (behind recorded head by 2; run `knit pull`)"),
        "{status}"
    );
    assert!(!status.contains("rewound"), "{status}");
    let document: Value = serde_json::from_str(&m.b(&["status", "--json"])).unwrap();
    assert_eq!(
        document["repos"][0]["behind"],
        "behind recorded head by 2; run `knit pull`"
    );
    assert!(
        document["repos"][0].get("unrecorded").is_none(),
        "{document}"
    );

    // Nothing records a rewind: not a sync, and not a push, plain or forced.
    let sync = m.b(&["sync"]);
    assert!(
        sync.contains("backend: behind recorded head by 2; run `knit pull`"),
        "{sync}"
    );
    assert!(!sync.contains("rewind"), "{sync}");
    for args in [vec!["push"], vec!["push", "--force-with-lease"]] {
        let push = knit_fails_with_env(&m.b_checkout, &args, &ENV);
        assert!(
            push.contains("backend: behind recorded head by 2; run `knit pull`"),
            "{push}"
        );
    }
    let local = bundle(&m.b);
    assert_eq!(local["nodes"], recorded["nodes"]);
    assert_eq!(local["commitGroups"], recorded["commitGroups"]);
    assert!(observed_movements(&local).is_empty(), "{local}");
    // Machine A's commits are still what origin and the sync remote hold.
    assert_eq!(m.origin_branch(), ahead[1]);
    let remote = m.remote_ledger();
    assert_eq!(remote["nodes"], recorded["nodes"]);
    assert_eq!(remote["commitGroups"], recorded["commitGroups"]);

    // The command the note names brings the checkout forward.
    m.b(&["pull"]);
    assert_eq!(head(&m.b_checkout), ahead[1]);
    let status = m.b(&["status"]);
    assert!(!status.contains("behind"), "{status}");
    assert!(!status.contains("is not in this checkout"), "{status}");
    assert_eq!(bundle(&m.b)["nodes"], recorded["nodes"]);
}

/// Committing on a checkout that is behind is allowed, as it is in git. It
/// records the new commit and nothing else: machine A's commits stay recorded.
#[test]
fn committing_on_a_checkout_that_is_behind_warns_and_records_no_rewind() {
    let m = Machines::new();
    m.a_commits_and_pushes(&["Second change", "Third change"]);
    let recorded = bundle(&m.a);
    m.b(&["sync", "pull", "--bundles"]);
    git(&m.b_checkout, ["fetch", "origin"]);

    fs::write(m.b_checkout.join("local.txt"), "local work\n").unwrap();
    git(&m.b_checkout, ["add", "local.txt"]);
    let commit = m.b(&["commit", "-m", "Local change"]);
    assert!(
        commit.contains(&format!(
            "backend: behind recorded head by 2; {ON_THE_OLDER_HEAD}"
        )),
        "{commit}"
    );
    let local = bundle(&m.b);
    assert!(observed_movements(&local).is_empty(), "{local}");
    let groups = local["commitGroups"].as_array().unwrap();
    assert_eq!(
        groups[..groups.len() - 1],
        recorded["commitGroups"].as_array().unwrap()[..]
    );
    assert_eq!(groups.last().unwrap()["message"], "Local change");
}

const ON_THE_OLDER_HEAD: &str = "this commit goes on the older head. Before pushing, run `knit pull --feature --rebase backend` to replay it on the recorded commits";

const MISSING_TWO: &str = "2 recorded commit(s) made on a newer head are not in this checkout; run `knit pull --feature --rebase backend`";

/// After `knit commit` on a checkout that is behind, the recorded head is the
/// new commit, which lacks machine A's two commits. The checkout still reads
/// as missing them, and a forced push cannot replace them on origin.
#[test]
fn a_commit_on_a_checkout_that_is_behind_keeps_its_missing_commits_from_being_forced_away() {
    let m = Machines::new();
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    m.b(&["sync", "pull", "--bundles"]);
    fs::write(m.b_checkout.join("local.txt"), "local work\n").unwrap();
    git(&m.b_checkout, ["add", "local.txt"]);
    m.b(&["commit", "-m", "Local change"]);
    let local = head(&m.b_checkout);
    assert_eq!(bundle(&m.b)["repos"][0]["headSha"], local);

    // Not fetched: the commits cannot be counted, only named as missing.
    let status = m.b(&["status"]);
    assert!(
        status.contains("clean (recorded commits made on a newer head are not in this checkout; run `knit pull --feature --rebase backend`)"),
        "{status}"
    );

    git(&m.b_checkout, ["fetch", "origin"]);
    let status = m.b(&["status"]);
    assert!(
        status.contains(&format!("clean ({MISSING_TWO})")),
        "{status}"
    );
    let document: Value = serde_json::from_str(&m.b(&["status", "--json"])).unwrap();
    assert_eq!(document["repos"][0]["behind"], MISSING_TWO);

    let remote = m.remote_ledger();
    for args in [vec!["push"], vec!["push", "--force-with-lease"]] {
        let push = knit_fails_with_env(&m.b_checkout, &args, &ENV);
        assert!(push.contains(&format!("backend: {MISSING_TWO}")), "{push}");
    }
    assert_eq!(m.origin_branch(), ahead[1]);
    assert_eq!(m.remote_ledger(), remote);

    // The command the note names replays the commit on machine A's commits.
    m.b(&["pull", "--feature", "--rebase", "backend"]);
    assert_eq!(git(&m.b_checkout, ["rev-parse", "HEAD~1"]).trim(), ahead[1]);
    assert!(m.b(&["status"]).contains("clean\n"));
    m.b(&["push"]);
    assert_eq!(m.origin_branch(), head(&m.b_checkout));
}

/// The lease does not depend on the ledger showing where a commit was made:
/// a recorded commit on origin that this checkout never held is refused even
/// when the ledger reads as if the local commit followed it.
#[test]
fn a_forced_push_refuses_recorded_commits_this_checkout_never_had() {
    let m = Machines::new();
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    m.b(&["sync", "pull", "--bundles"]);
    git(&m.b_checkout, ["fetch", "origin"]);
    fs::write(m.b_checkout.join("local.txt"), "local work\n").unwrap();
    git(&m.b_checkout, ["add", "local.txt"]);
    m.b(&["commit", "-m", "Local change"]);

    // A ledger that hides the fork: the local commit claims to follow A's.
    let path = m.b.join(".knit/bundles/shared.bundle.json");
    let mut ledger = bundle(&m.b);
    let node = ledger["nodes"].as_array_mut().unwrap().last_mut().unwrap();
    node["repoChanges"][0]["beforeSha"] = json!(ahead[1]);
    fs::write(&path, serde_json::to_vec_pretty(&ledger).unwrap()).unwrap();
    assert!(m.b(&["status"]).contains("clean\n"));

    let push = knit_fails_with_env(&m.b_checkout, ["push", "--force-with-lease"], &ENV);
    assert!(
        push.contains(&format!(
            "has 2 recorded commit(s) this checkout never had (up to {}); a forced push would drop them. Bring them in with `knit pull --feature --rebase backend`, then push again.",
            &ahead[1][..7]
        )),
        "{push}"
    );
    assert_eq!(m.origin_branch(), ahead[1]);

    m.b(&["pull", "--feature", "--rebase", "backend"]);
    m.b(&["push", "--force-with-lease"]);
    assert_eq!(
        git(&m.origin, ["rev-parse", &format!("{BRANCH}~1")]).trim(),
        ahead[1]
    );
}

/// Rewrites of commits this checkout held still force-push: an amend made
/// with git, a squash and a rebase made with Knit, also once the branch's
/// reflog no longer remembers the replaced head.
#[test]
fn local_rewrites_of_held_commits_can_be_force_pushed() {
    let m = Machines::new();
    m.a_commits_and_pushes(&["Second change"]);
    let a = |args: &[&str]| knit_with_env(&m.a, args, &ENV);
    let expire = || {
        git(
            &m.a_checkout,
            [
                "reflog",
                "expire",
                "--expire=all",
                &format!("refs/heads/{BRANCH}"),
            ],
        );
    };

    git(
        &m.a_checkout,
        ["commit", "--amend", "-m", "Second change, amended"],
    );
    expire();
    a(&["push", "--force-with-lease"]);
    assert_eq!(m.origin_branch(), head(&m.a_checkout));

    a(&["squash", "-m", "Both changes"]);
    expire();
    a(&["push", "--force-with-lease"]);
    assert_eq!(m.origin_branch(), head(&m.a_checkout));

    let writer = m.a.join("base-writer");
    git(
        &m.a,
        [
            "clone",
            m.origin.to_str().unwrap(),
            writer.to_str().unwrap(),
        ],
    );
    configure_git_user(&writer);
    fs::write(writer.join("base.txt"), "base moved\n").unwrap();
    git(&writer, ["add", "."]);
    git(&writer, ["commit", "-m", "Move the base"]);
    git(&writer, ["push", "origin", "main"]);
    a(&["rebase"]);
    expire();
    a(&["push", "--force-with-lease"]);
    assert_eq!(m.origin_branch(), head(&m.a_checkout));
    assert!(m.a_checkout.join("base.txt").exists());
}

/// Looking at the recorded head is not holding it. A detached checkout of the
/// fetched head and back leaves the branch where it was: still behind.
#[test]
fn visiting_the_recorded_head_detached_does_not_turn_behind_into_a_rewind() {
    let m = Machines::new();
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    let recorded = bundle(&m.a);
    m.b(&["sync", "pull", "--bundles"]);
    git(&m.b_checkout, ["fetch", "origin"]);

    git(&m.b_checkout, ["checkout", "--detach", &ahead[1]]);
    git(&m.b_checkout, ["checkout", BRANCH]);

    let status = m.b(&["status"]);
    assert!(
        status.contains("clean (behind recorded head by 2; run `knit pull`)"),
        "{status}"
    );
    let sync = m.b(&["sync"]);
    assert!(!sync.contains("rewind"), "{sync}");
    let local = bundle(&m.b);
    assert_eq!(local["nodes"], recorded["nodes"]);
    assert_eq!(local["commitGroups"], recorded["commitGroups"]);
}

/// A checkout that has done nothing since `knit bundle pull` created it holds
/// the recorded head: creating the branch is enough for a reset to be a rewind.
#[test]
fn a_reset_right_after_the_bundle_was_pulled_is_a_rewind() {
    let m = Machines::new();
    let recorded = head(&m.b_checkout);

    git(&m.b_checkout, ["reset", "--hard", "HEAD~1"]);
    let status = m.b(&["status"]);
    assert!(status.contains("clean (rewound commits: 1)"), "{status}");
    let sync = m.b(&["sync"]);
    assert!(
        sync.contains("backend: observed rewind removing 1 commit(s)"),
        "{sync}"
    );
    let local = bundle(&m.b);
    let change = &last_node(&local)["repoChanges"][0];
    assert_eq!(change["movement"], "rewound");
    assert_eq!(change["droppedCommits"], json!([recorded]));
}

/// The other way to have HEAD on an ancestor of the recorded head: this
/// checkout held the recorded commits and was reset. That is still a rewind.
#[test]
fn a_reset_of_commits_the_checkout_held_still_records_a_rewind() {
    let m = Machines::new();
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    m.b(&["sync", "pull", "--bundles"]);
    git(&m.b_checkout, ["fetch", "origin"]);
    assert!(m.b(&["status"]).contains("behind recorded head by 2"));

    // Brought forward by hand, the checkout has been on the recorded head.
    git(
        &m.b_checkout,
        ["merge", "--ff-only", &format!("origin/{BRANCH}")],
    );
    assert_eq!(head(&m.b_checkout), ahead[1]);
    let status = m.b(&["status"]);
    assert!(status.contains("clean"), "{status}");
    assert!(!status.contains("behind"), "{status}");

    git(&m.b_checkout, ["reset", "--hard", "HEAD~1"]);
    let status = m.b(&["status"]);
    assert!(status.contains("clean (rewound commits: 1)"), "{status}");
    let sync = m.b(&["sync"]);
    assert!(
        sync.contains("backend: observed rewind removing 1 commit(s)"),
        "{sync}"
    );
    let local = bundle(&m.b);
    let change = &last_node(&local)["repoChanges"][0];
    assert_eq!(change["movement"], "rewound");
    assert_eq!(change["beforeSha"], ahead[1].as_str());
    assert_eq!(change["afterSha"], ahead[0].as_str());
    assert_eq!(change["droppedCommits"], json!([ahead[1]]));
    // The rewind is the user's to publish, and a forced push still does.
    m.b(&["push", "--force-with-lease"]);
    assert_eq!(m.origin_branch(), ahead[0]);
    assert_eq!(observed_movements(&m.remote_ledger()), ["rewound"]);
}

impl Machines {
    /// A commit machine B makes with plain git, in a file machine A never
    /// touches, so it replays onto A's commits without a conflict.
    fn b_git_commit(&self, subject: &str) -> String {
        fs::write(self.b_checkout.join("local.txt"), format!("{subject}\n")).unwrap();
        git(&self.b_checkout, ["add", "local.txt"]);
        git(&self.b_checkout, ["commit", "-m", subject]);
        head(&self.b_checkout)
    }
}

const BEHIND_WITH_ONE_LOCAL: &str =
    "behind recorded head by 2, with 1 commit(s) not on it; run `knit pull --feature --rebase`";

/// Machine B commits on the head both machines started from while the ledger
/// already records two commits machine A made. B replaced nothing: it is
/// behind, with a commit of its own to replay on the recorded head.
#[test]
fn local_commits_on_a_checkout_that_is_behind_are_not_a_divergence() {
    let m = Machines::new();
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    let recorded = bundle(&m.a);
    m.b(&["sync", "pull", "--bundles"]);
    let local = m.b_git_commit("Local change");

    // Before the commits are fetched there is nothing to measure against.
    let status = m.b(&["status"]);
    assert!(status.contains("is not in this checkout"), "{status}");
    m.b(&["sync"]);
    assert_eq!(bundle(&m.b)["nodes"], recorded["nodes"]);

    // Fetched, neither head contains the other: the shape a rewrite leaves.
    git(&m.b_checkout, ["fetch", "origin"]);
    let status = m.b(&["status"]);
    assert!(
        status.contains(&format!("clean ({BEHIND_WITH_ONE_LOCAL})")),
        "{status}"
    );
    assert!(!status.contains("diverged"), "{status}");
    let document: Value = serde_json::from_str(&m.b(&["status", "--json"])).unwrap();
    assert_eq!(document["repos"][0]["behind"], BEHIND_WITH_ONE_LOCAL);
    assert!(
        document["repos"][0].get("unrecorded").is_none(),
        "{document}"
    );

    // Nothing records a divergence: not a sync, and not a push.
    let sync = m.b(&["sync"]);
    assert!(
        sync.contains(&format!("backend: {BEHIND_WITH_ONE_LOCAL}")),
        "{sync}"
    );
    assert!(!sync.contains("divergence"), "{sync}");
    for args in [vec!["push"], vec!["push", "--force-with-lease"]] {
        let push = knit_fails_with_env(&m.b_checkout, &args, &ENV);
        assert!(
            push.contains(&format!("backend: {BEHIND_WITH_ONE_LOCAL}")),
            "{push}"
        );
    }
    let ledger = bundle(&m.b);
    assert_eq!(ledger["nodes"], recorded["nodes"]);
    assert_eq!(ledger["commitGroups"], recorded["commitGroups"]);
    assert_eq!(m.origin_branch(), ahead[1]);
    let remote = m.remote_ledger();
    assert_eq!(remote["nodes"], recorded["nodes"]);
    assert_eq!(remote["commitGroups"], recorded["commitGroups"]);

    // The command the note names replays the local commit on the recorded
    // head, where it is an ordinary unrecorded commit.
    let pull = m.b(&["pull", "--feature", "--rebase"]);
    assert!(
        pull.contains("backend: observed 1 unrecorded commit(s)"),
        "{pull}"
    );
    let replayed = head(&m.b_checkout);
    assert_ne!(replayed, local);
    assert_eq!(git(&m.b_checkout, ["rev-parse", "HEAD~1"]).trim(), ahead[1]);
    let ledger = bundle(&m.b);
    assert_eq!(ledger["commitGroups"], recorded["commitGroups"]);
    assert_eq!(observed_movements(&ledger), ["advanced"]);
    assert_eq!(
        last_node(&ledger)["repoChanges"][0]["commits"],
        json!([replayed])
    );
    assert!(m.b(&["status"]).contains("clean\n"));
    m.b(&["push"]);
    assert_eq!(m.origin_branch(), replayed);
}

/// `knit commit` on that checkout records its own commit group and nothing
/// else: no divergence, and machine A's commit groups stay.
#[test]
fn committing_on_a_checkout_that_is_behind_with_local_commits_records_no_divergence() {
    let m = Machines::new();
    m.a_commits_and_pushes(&["Second change", "Third change"]);
    let recorded = bundle(&m.a);
    m.b(&["sync", "pull", "--bundles"]);
    git(&m.b_checkout, ["fetch", "origin"]);
    m.b_git_commit("Local change");

    fs::write(m.b_checkout.join("more.txt"), "more local work\n").unwrap();
    git(&m.b_checkout, ["add", "more.txt"]);
    let commit = m.b(&["commit", "-m", "Recorded local change"]);
    assert!(
        commit.contains(&format!(
            "backend: behind recorded head by 2, with 1 commit(s) not on it; {ON_THE_OLDER_HEAD}"
        )),
        "{commit}"
    );
    let ledger = bundle(&m.b);
    assert!(observed_movements(&ledger).is_empty(), "{ledger}");
    let groups = ledger["commitGroups"].as_array().unwrap();
    assert_eq!(
        groups[..groups.len() - 1],
        recorded["commitGroups"].as_array().unwrap()[..]
    );
    assert_eq!(groups.last().unwrap()["message"], "Recorded local change");
}

/// A rewrite of commits the checkout held is still a divergence, and still
/// recorded: here an amend of the recorded head after `knit pull` put the
/// checkout on it.
#[test]
fn amending_commits_the_checkout_held_still_records_a_divergence() {
    let m = Machines::new();
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    m.b(&["pull"]);
    assert_eq!(head(&m.b_checkout), ahead[1]);

    append_line(&m.b_checkout.join("app.txt"), "amended");
    git(&m.b_checkout, ["commit", "--all", "--amend", "--no-edit"]);
    let amended = head(&m.b_checkout);
    let status = m.b(&["status"]);
    assert!(status.contains("clean (diverged (+1 -1))"), "{status}");
    let sync = m.b(&["sync"]);
    assert!(
        sync.contains("backend: observed divergence (+1 -1 commit(s))"),
        "{sync}"
    );
    let ledger = bundle(&m.b);
    let change = &last_node(&ledger)["repoChanges"][0];
    assert_eq!(change["movement"], "diverged");
    assert_eq!(change["commits"], json!([amended]));
    assert_eq!(change["droppedCommits"], json!([ahead[1]]));
}

/// A branch left alone for months has no reflog entry for reaching its head:
/// git expires them. The entry for leaving that head still names it, so a
/// reset or an amend of a dormant branch is still read as one.
#[test]
fn a_rewrite_of_a_head_whose_reflog_entry_expired_is_still_recorded() {
    let m = Machines::new();
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    m.b(&["pull"]);
    assert_eq!(head(&m.b_checkout), ahead[1]);
    git(&m.b_checkout, ["reflog", "expire", "--expire=now", "--all"]);
    assert_eq!(
        git(&m.b_checkout, ["reflog", "show", BRANCH]).trim(),
        "",
        "the branch's reflog is empty"
    );

    git(&m.b_checkout, ["reset", "--hard", "HEAD~1"]);
    let status = m.b(&["status"]);
    assert!(status.contains("clean (rewound commits: 1)"), "{status}");

    git(&m.b_checkout, ["reset", "--hard", &ahead[1]]);
    git(&m.b_checkout, ["reflog", "expire", "--expire=now", "--all"]);
    append_line(&m.b_checkout.join("app.txt"), "amended");
    git(&m.b_checkout, ["commit", "--all", "--amend", "--no-edit"]);
    let status = m.b(&["status"]);
    assert!(status.contains("clean (diverged (+1 -1))"), "{status}");

    // With the log emptied after the rewrite nothing says how the branch got
    // here. That is no proof it was never on the recorded head, so it stays a
    // divergence.
    git(&m.b_checkout, ["reflog", "expire", "--expire=now", "--all"]);
    let status = m.b(&["status"]);
    assert!(status.contains("clean (diverged (+1 -1))"), "{status}");
}

/// Machine A rewrites its last commit and publishes the rewrite, ledger and
/// branch. Machine B still sits on the commit A replaced. To B's git that is a
/// divergence too, and recording it would undo A's rewrite in the ledger.
#[test]
fn a_rewrite_recorded_on_another_machine_is_caught_up_with_not_undone() {
    let m = Machines::new();
    let replaced = m.a_commits_and_pushes(&["Second change"]);
    m.b(&["pull"]);
    assert_eq!(head(&m.b_checkout), replaced[0]);

    append_line(&m.a_checkout.join("app.txt"), "amended");
    git(&m.a_checkout, ["commit", "--all", "--amend", "--no-edit"]);
    let rewritten = head(&m.a_checkout);
    knit_with_env(&m.a, ["sync"], &ENV);
    knit_with_env(&m.a, ["push", "--force-with-lease"], &ENV);
    m.serve_pushed_artifact();
    let recorded = bundle(&m.a);
    assert_eq!(observed_movements(&recorded), ["diverged"]);

    m.b(&["sync", "pull", "--bundles"]);
    git(&m.b_checkout, ["fetch", "origin"]);
    let note =
        "behind recorded head by 1, with 1 commit(s) not on it; run `knit pull --feature --rebase`";
    let status = m.b(&["status"]);
    assert!(status.contains(&format!("clean ({note})")), "{status}");
    let sync = m.b(&["sync"]);
    assert!(sync.contains(&format!("backend: {note}")), "{sync}");
    assert_eq!(bundle(&m.b)["nodes"], recorded["nodes"]);

    // git knows the commit B sits on was published before, and drops it.
    m.b(&["pull", "--feature", "--rebase"]);
    assert_eq!(head(&m.b_checkout), rewritten);
    assert!(m.b(&["status"]).contains("clean\n"));
    let ledger = bundle(&m.b);
    assert_eq!(ledger["nodes"], recorded["nodes"]);
    assert_eq!(ledger["commitGroups"], recorded["commitGroups"]);
}

/// The published branch is rewound with plain git, so no ledger hears of it.
/// A checkout that was never on the recorded head first catches up with the
/// published branch. Once it has, the recorded commit it still lacks is one
/// the branch lost, and that is recorded: there is nothing more to pull.
#[test]
fn a_branch_rewound_where_it_is_published_is_caught_up_with_then_recorded() {
    let m = Machines::new();
    let ahead = m.a_commits_and_pushes(&["Second change", "Third change"]);
    m.b(&["sync", "pull", "--bundles"]);
    git(&m.b_checkout, ["fetch", "origin"]);
    git(
        &m.a_checkout,
        [
            "push",
            "--force",
            "origin",
            &format!("{}:{BRANCH}", ahead[0]),
        ],
    );
    git(&m.b_checkout, ["fetch", "origin"]);

    let status = m.b(&["status"]);
    assert!(
        status.contains("clean (behind recorded head by 2; run `knit pull`)"),
        "{status}"
    );
    // Caught up with plain git, which is what `knit pull` does to the
    // checkout, so that the reading is the one under test.
    git(
        &m.b_checkout,
        ["merge", "--ff-only", &format!("origin/{BRANCH}")],
    );
    assert_eq!(head(&m.b_checkout), ahead[0]);

    let status = m.b(&["status"]);
    assert!(status.contains("clean (rewound commits: 1)"), "{status}");
    let sync = m.b(&["sync"]);
    assert!(
        sync.contains("backend: observed rewind removing 1 commit(s)"),
        "{sync}"
    );
    let ledger = bundle(&m.b);
    let change = &last_node(&ledger)["repoChanges"][0];
    assert_eq!(change["movement"], "rewound");
    assert_eq!(change["droppedCommits"], json!([ahead[1]]));
    assert!(m.b(&["status"]).contains("clean\n"));
}

/// The same for a rewrite: the published branch is amended with plain git, and
/// a checkout that was never on the recorded head ends up on the amended
/// commit. It has everything that is published, so the ledger is what is out
/// of date, and the divergence is recorded.
#[test]
fn a_branch_rewritten_where_it_is_published_is_recorded_once_caught_up_with() {
    let m = Machines::new();
    let replaced = m.a_commits_and_pushes(&["Second change"]);
    m.b(&["sync", "pull", "--bundles"]);
    git(&m.b_checkout, ["fetch", "origin"]);
    append_line(&m.a_checkout.join("app.txt"), "amended");
    git(&m.a_checkout, ["commit", "--all", "--amend", "--no-edit"]);
    let rewritten = head(&m.a_checkout);
    git(
        &m.a_checkout,
        ["push", "--force", "origin", &format!("HEAD:{BRANCH}")],
    );
    git(&m.b_checkout, ["fetch", "origin"]);

    let status = m.b(&["status"]);
    assert!(
        status.contains("clean (behind recorded head by 1; run `knit pull`)"),
        "{status}"
    );
    git(
        &m.b_checkout,
        ["merge", "--ff-only", &format!("origin/{BRANCH}")],
    );
    assert_eq!(head(&m.b_checkout), rewritten);

    let status = m.b(&["status"]);
    assert!(status.contains("clean (diverged (+1 -1))"), "{status}");
    let sync = m.b(&["sync"]);
    assert!(
        sync.contains("backend: observed divergence (+1 -1 commit(s))"),
        "{sync}"
    );
    let ledger = bundle(&m.b);
    let change = &last_node(&ledger)["repoChanges"][0];
    assert_eq!(change["movement"], "diverged");
    assert_eq!(change["commits"], json!([rewritten]));
    assert_eq!(change["droppedCommits"], json!([replaced[0]]));
}

/// A bundle on one machine, with a second clone standing in for whoever
/// merges the base branch into the feature branch.
struct Feature {
    workspace: PathBuf,
    checkout: PathBuf,
    other: PathBuf,
}

impl Feature {
    fn new() -> Self {
        let root = unique_temp_dir();
        let (_origin, local, other) = init_remote_repo(&root, "backend");
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        knit(&workspace, ["bundle", "shared"]);
        knit(&workspace, ["bundle", "add", local.to_str().unwrap()]);
        let feature = Self {
            checkout: workspace.join(".knit/worktrees/shared/backend"),
            workspace,
            other,
        };
        feature.write("feature.txt", "first change");
        knit(
            &feature.workspace,
            ["commit", "--all", "-m", "First change"],
        );
        knit(&feature.workspace, ["push", "--no-remote"]);
        feature
    }

    fn write(&self, file: &str, line: &str) {
        let path = self.checkout.join(file);
        if !path.exists() {
            fs::write(&path, "").unwrap();
            git(&self.checkout, ["add", file]);
        }
        append_line(&path, line);
    }

    /// A commit made with plain git, which the ledger learns of by observing.
    fn git_commit(&self, subject: &str) -> String {
        self.write("feature.txt", subject);
        git(&self.checkout, ["commit", "--all", "-m", subject]);
        head(&self.checkout)
    }

    /// The base branch moves on by `count` commits on origin.
    fn base_advances(&self, count: usize) {
        git(&self.other, ["checkout", "main"]);
        for _ in 0..count {
            let name = format!("base-{}.txt", unique_suffix());
            fs::write(self.other.join(&name), "base work\n").unwrap();
            git(&self.other, ["add", &name]);
            git(&self.other, ["commit", "-m", &format!("Base adds {name}")]);
        }
        git(&self.other, ["push", "origin", "main"]);
    }

    fn range_len(&self, before: &str, after: &str) -> usize {
        git(
            &self.checkout,
            ["rev-list", "--count", &format!("{before}..{after}")],
        )
        .trim()
        .parse()
        .unwrap()
    }
}

fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed).to_string()
}

/// Someone else merges the base branch into the published feature branch (a
/// maintainer updating a pull request, say), and the checkout fast-forwards
/// over that one merge commit. The commits the merge brought in belong to the
/// base branch, not to the bundle.
#[test]
fn merging_the_base_into_the_feature_branch_adds_only_the_merge_commit() {
    let f = Feature::new();
    let recorded = head(&f.checkout);

    f.base_advances(7);
    git(&f.other, ["fetch", "origin"]);
    git(&f.other, ["checkout", BRANCH]);
    git(&f.other, ["merge", "--no-edit", "main"]);
    git(&f.other, ["push", "origin", BRANCH]);
    let merge = head(&f.other);

    git(&f.checkout, ["fetch", "origin"]);
    git(
        &f.checkout,
        ["merge", "--ff-only", &format!("origin/{BRANCH}")],
    );
    assert_eq!(head(&f.checkout), merge);
    assert_eq!(f.range_len(&recorded, &merge), 8);

    let status = knit(&f.workspace, ["status"]);
    assert!(status.contains("clean (unrecorded commits: 1)"), "{status}");
    let sync = knit(&f.workspace, ["sync"]);
    assert!(
        sync.contains("backend: observed 1 unrecorded commit(s)"),
        "{sync}"
    );
    let ledger = bundle(&f.workspace);
    let node = last_node(&ledger);
    assert_eq!(node["type"], "git.observed", "{node}");
    let change = &node["repoChanges"][0];
    assert_eq!(change["movement"], "advanced");
    assert_eq!(change["beforeSha"], recorded.as_str());
    assert_eq!(change["afterSha"], merge.as_str());
    assert_eq!(change["commits"], json!([merge]));
    let details = change["commitDetails"].as_object().unwrap();
    assert_eq!(details.keys().collect::<Vec<_>>(), [&merge]);
    assert!(knit(&f.workspace, ["status"]).contains("clean\n"));
}

/// The bundle's own commits are kept on both sides of a merge, and a reset
/// back over the merge drops what was counted, no more.
#[test]
fn own_commits_around_a_base_merge_are_all_counted() {
    let f = Feature::new();
    let recorded = head(&f.checkout);

    let before_merge = f.git_commit("Second change");
    f.base_advances(3);
    git(&f.checkout, ["fetch", "origin"]);
    git(&f.checkout, ["merge", "--no-edit", "origin/main"]);
    let merge = head(&f.checkout);
    let after_merge = f.git_commit("Third change");
    assert_eq!(f.range_len(&recorded, &after_merge), 6);

    let status = knit(&f.workspace, ["status"]);
    assert!(status.contains("clean (unrecorded commits: 3)"), "{status}");
    knit(&f.workspace, ["sync"]);
    let ledger = bundle(&f.workspace);
    let own = json!([before_merge, merge, after_merge]);
    assert_eq!(last_node(&ledger)["repoChanges"][0]["commits"], own);

    git(&f.checkout, ["reset", "--hard", &recorded]);
    let status = knit(&f.workspace, ["status"]);
    assert!(status.contains("clean (rewound commits: 3)"), "{status}");
    let sync = knit(&f.workspace, ["sync"]);
    assert!(
        sync.contains("backend: observed rewind removing 3 commit(s)"),
        "{sync}"
    );
    let ledger = bundle(&f.workspace);
    let change = &last_node(&ledger)["repoChanges"][0];
    assert_eq!(change["movement"], "rewound");
    assert_eq!(change["droppedCommits"], own);
}
