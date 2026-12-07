//! Versioned saved-plan entry points. The JSON document is the execution identity;
//! workflow compilation never mutates that document or its hash.
mod base_commits;
mod branch_checkout;
pub(crate) mod checkouts;
mod destinations;
mod freshness;
mod gates;
pub(crate) use freshness::{
    assess, edited_error, regenerate_command, stale_error, staleness, Freshness,
};
mod generate;
pub use destinations::destinations;
pub(crate) use generate::{
    default_plan, destination_path, merged_review_repos, regenerate_default,
};
mod graph;
mod mergeability;
pub(crate) use mergeability::KnownNoEffect;
mod preflight;
pub use preflight::preflight;
mod command;
mod journal;
mod ledger;
mod merge;
mod prepare;
mod recover;
mod runtime;
pub(crate) use ledger::repair_landed_nodes;
mod remove;
mod requirements;
pub(crate) use requirements::{refuse_artifact, refuse_local};
mod sequence;
pub use remove::remove;
mod source;
pub use source::source;
#[cfg(test)]
mod tests;
pub use super::ownership::unlock;
use crate::store::read_json;
use anyhow::{bail, Result};
pub(crate) use gates::{validate_project, ProjectCheck};
pub(super) use generate::display_plan;
pub use generate::generate;
#[cfg(test)]
pub(crate) use graph::bundle_fingerprint;
pub(crate) use graph::{
    bundle_fingerprint_is_stale, canonical_hash, plan_errors, strings, validation,
};
pub(crate) use journal::{next_line, run_is_quiescent};
pub(super) use recover::immutable_plan_path;
pub use recover::recover;
pub use runtime::{apply, ArtifactApply, RunFlags};
pub(super) use runtime::{local_apply, refuse_unrecorded_commits, LocalApply};
use serde_json::Value;
use std::path::Path;

pub fn validate(
    plan: Option<&Path>,
    bundle: Option<&Path>,
    project: Option<&Path>,
    _json: bool,
    target: Option<&str>,
    lane: Option<&str>,
) -> Result<()> {
    let (path, plan, regenerate) = match plan {
        Some(plan) => (plan.to_path_buf(), read_json::<Value>(plan)?, None),
        None => {
            let active = crate::store::load_active_bundle()?;
            let path = destination_path(&active, target, lane);
            if !path.exists() {
                bail!(
                    "No land plan found at {}. Run `knit --bundle {} land` to create it, or pass --plan <path>.",
                    path.display(),
                    active.bundle.id
                );
            }
            let plan: Value = read_json(&path)?;
            let regenerate = regenerate_command(&active, &plan, &path);
            (path, plan, Some(regenerate))
        }
    };
    let bundle = bundle.map(read_json::<Value>).transpose()?;
    let project = project.map(read_json::<Value>).transpose()?;
    let result = validation(&plan, bundle.as_ref(), project.as_ref());
    println!("{}", serde_json::to_string(&result)?);
    if result["valid"] != true {
        return Err(graph::invalid_plan(
            &result,
            Some(&path),
            regenerate.as_deref(),
        ));
    }
    Ok(())
}

/// Check the exact in-memory document which will be executed, not an earlier read.
pub(super) fn verify_expected_hash(plan: &Value, expected: Option<&str>) -> Result<()> {
    if let Some(expected) = expected {
        if expected.len() != 64
            || !expected
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            bail!("--expected-plan-hash must be a lowercase canonical SHA-256");
        }
        if canonical_hash(plan) != expected {
            bail!("Landing plan hash differs from --expected-plan-hash; the plan changed after review. Review the current document before applying.");
        }
    }
    Ok(())
}

pub fn show(path: &Path, target: Option<&str>, lane: Option<&str>) -> Result<()> {
    let active = crate::store::load_active_bundle()?;
    let plan: Value = read_json(path)?;
    if plan["kind"] != "KnitLandPlan" || plan["bundleId"] != active.bundle.id {
        bail!("Saved plan does not belong to this bundle");
    }
    if target.is_some() || lane.is_some() {
        let typed = serde_json::from_value(plan.clone())?;
        super::ensure_requested_selection_matches_plan(&active, target, lane, &typed)?;
    }
    display_plan(&active, &plan, path)
}
