//! Whether a saved plan still describes its bundle, and whether Knit may
//! replace it: only a plan nobody changed since `knit land` generated it.

use super::generate::{build, destination_path, local_project};
use super::graph::{bundle_fingerprint_is_stale, invalid_plan};
use crate::model::BundleState;
use crate::store::ActiveBundle;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Freshness {
    Current,
    StaleUnedited,
    StaleEdited,
}

/// The fields `knit land` derives from the bundle's commits; a newer commit
/// changes them without anyone editing the plan.
const COMMIT_PINS: [&str; 4] = [
    "bundleFingerprint",
    "bundleHeads",
    "changedRepos",
    "createdAt",
];

/// How the saved plan for a destination stands against the bundle. A stale
/// plan counts as unedited only when it equals the plan `knit land` would
/// generate now in everything but its commit pins.
pub(crate) fn assess(
    active: &ActiveBundle,
    plan: &Value,
    target: Option<&str>,
    lane: Option<&str>,
) -> Result<Freshness> {
    if !is_stale(active, plan)? {
        return Ok(Freshness::Current);
    }
    let fresh = build(
        active,
        &serde_json::to_value(&active.bundle)?,
        &local_project(active)?,
        None,
        target,
        lane,
    )?;
    Ok(if without_pins(plan) == without_pins(&fresh) {
        Freshness::StaleUnedited
    } else {
        Freshness::StaleEdited
    })
}

/// Whether an open bundle has commits the saved plan was not made from.
pub(crate) fn is_stale(active: &ActiveBundle, plan: &Value) -> Result<bool> {
    Ok(plan["schemaVersion"] == "0.2"
        && plan["bundleId"] == active.bundle.id.as_str()
        && plan["bundleFingerprint"].is_string()
        && active
            .bundle
            .state
            .as_ref()
            .is_none_or(|state| *state == BundleState::Open)
        && bundle_fingerprint_is_stale(plan, &serde_json::to_value(&active.bundle)?))
}

/// The refusal for a stale plan Knit was not asked to replace.
pub(crate) fn stale_error(active: &ActiveBundle, plan: &Value, path: &Path) -> anyhow::Error {
    invalid_plan(
        &json!({"errors": ["stale bundle fingerprint"]}),
        Some(path),
        Some(&regenerate_command(active, plan, path)),
    )
}

fn without_pins(plan: &Value) -> Value {
    let mut plan = plan.clone();
    if let Some(fields) = plan.as_object_mut() {
        for key in COMMIT_PINS {
            fields.remove(key);
        }
    }
    plan
}

/// The command that writes a current plan in place of the one at `path`.
pub(crate) fn regenerate_command(active: &ActiveBundle, plan: &Value, path: &Path) -> String {
    let target = plan["targetBranch"].as_str();
    let lane = plan["lane"].as_str();
    let mut command = format!("knit --bundle {} land plan --force", active.bundle.id);
    if let Some(lane) = lane {
        command.push_str(&format!(" --lane {lane}"));
    } else if let Some(target) = target {
        command.push_str(&format!(" --target {target}"));
    }
    let destination = destination_path(active, target, lane);
    let same = |a: &Path, b: &Path| {
        dunce::canonicalize(a).unwrap_or_else(|_| a.to_path_buf())
            == dunce::canonicalize(b).unwrap_or_else(|_| b.to_path_buf())
    };
    if !same(path, &destination) {
        command.push_str(&format!(" --out {}", path.display()));
    }
    command
}

/// The refusal for a stale plan that has edits Knit will not overwrite.
pub(crate) fn edited_error(active: &ActiveBundle, plan: &Value, path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "The landing plan {} was made before the bundle's latest commits and has edits Knit will not overwrite, so nothing was landed.\nNext: regenerate it with `{}`, inspect it, and make the edits again.",
        path.display(),
        regenerate_command(active, plan, path)
    )
}
