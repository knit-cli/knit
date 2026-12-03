//! A local landing run records the base commits its merges created, so the
//! project's base ledger (and `knit log --all`) has them without a refresh.

use crate::history::LandedBase;
use crate::store::ActiveBundle;
use serde_json::Value;

/// Record the base commits behind every merge step of `run` that succeeded,
/// whether or not the rest of the run did: a merge that went through is on
/// its branch either way. Each step's `output.revision` is the commit the
/// merge left there (the provider's merged revision for a review, the pushed
/// merge for a branch merge); the run already fetched it into the repository
/// while pinning the step, so recording needs no network. A repository with
/// a contribution destination lands outside its own `origin`, which is what
/// its base ledger observes, so only its cached base is read.
pub(super) fn record(active: &ActiveBundle, run: &Value) {
    let landed = run["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| {
            matches!(step["type"].as_str(), Some("merge_pr" | "merge_branch"))
                && step["status"] == "succeeded"
        })
        .filter_map(|step| {
            let repo_id = step["repoId"].as_str()?;
            let branch = step["output"]["targetBranch"].as_str()?;
            let elsewhere = active
                .bundle
                .repos
                .iter()
                .find(|repo| repo.id == repo_id)
                .is_some_and(crate::contribution::configured);
            Some(LandedBase {
                repo_id: repo_id.to_owned(),
                branch: branch.to_owned(),
                revision: step["output"]["revision"]
                    .as_str()
                    .filter(|_| !elsewhere)
                    .map(str::to_owned),
            })
        })
        .collect::<Vec<_>>();
    crate::history::record_landed_base_commits_or_warn(&active.root, Some(&active.bundle), &landed);
}
