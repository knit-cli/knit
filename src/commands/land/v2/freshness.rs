//! Whether a saved plan still describes its bundle and project, and whether
//! Knit may replace it: only a plan nobody changed since `knit land` made it.

use super::generate::{build, destination_path, local_project};
use super::graph::{
    bundle_fingerprint_is_stale, invalid_plan, project_fingerprint_is_stale, stale_project,
    PROJECT_REPO_KEYS,
};
use crate::model::BundleState;
use crate::store::ActiveBundle;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

/// What moved since the plan was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    Bundle,
    Project,
}

impl Cause {
    pub(crate) fn changed(self) -> &'static str {
        match self {
            Cause::Bundle => "The bundle changed",
            Cause::Project => "The project's landing configuration or repositories changed",
        }
    }

    pub(crate) fn made_before(self) -> &'static str {
        match self {
            Cause::Bundle => "was made before the bundle's latest commits",
            Cause::Project => {
                "was made before the project's landing configuration or repositories changed"
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Freshness {
    Current,
    StaleUnedited(Cause),
    StaleEdited(Cause),
}

/// The fields `knit land` derives from the bundle's commits; a newer commit
/// changes them without anyone editing the plan.
const COMMIT_PINS: [&str; 4] = [
    "bundleFingerprint",
    "bundleHeads",
    "changedRepos",
    "createdAt",
];

/// How the saved plan for a destination stands against the bundle and the
/// project. A stale plan counts as unedited only when it equals the plan
/// `knit land` makes now from the project it was made from, in everything
/// but its commit pins.
pub(crate) fn assess(
    active: &ActiveBundle,
    plan: &Value,
    target: Option<&str>,
    lane: Option<&str>,
) -> Result<Freshness> {
    let Some(cause) = staleness(active, plan)? else {
        return Ok(Freshness::Current);
    };
    let project = planned_project(&local_project(active)?, plan);
    let fresh = build(
        active,
        &serde_json::to_value(&active.bundle)?,
        &project,
        None,
        target,
        lane,
    );
    Ok(match fresh {
        Ok(fresh) if without_pins(plan) == without_pins(&fresh) => Freshness::StaleUnedited(cause),
        _ => Freshness::StaleEdited(cause),
    })
}

/// What an open bundle's saved plan was not made from: newer commits, or
/// another version of the workspace project.
pub(crate) fn staleness(active: &ActiveBundle, plan: &Value) -> Result<Option<Cause>> {
    if plan["schemaVersion"] != "0.2"
        || plan["bundleId"] != active.bundle.id.as_str()
        || active
            .bundle
            .state
            .as_ref()
            .is_some_and(|state| *state != BundleState::Open)
    {
        return Ok(None);
    }
    if plan["bundleFingerprint"].is_string()
        && bundle_fingerprint_is_stale(plan, &serde_json::to_value(&active.bundle)?)
    {
        return Ok(Some(Cause::Bundle));
    }
    if plan["projectFingerprint"].is_string()
        && project_fingerprint_is_stale(plan, &local_project(active)?)
    {
        return Ok(Some(Cause::Project));
    }
    Ok(None)
}

/// The project as it was when the plan was made, from what the plan recorded
/// of it; the current project for a plan that recorded nothing.
fn planned_project(project: &Value, plan: &Value) -> Value {
    let shape = &plan["projectShape"];
    if !shape.is_object() || !project_fingerprint_is_stale(plan, project) {
        return project.clone();
    }
    let mut planned = project.clone();
    planned["id"] = shape["id"].clone();
    planned["landing"] = shape["landing"].clone();
    let current = project["repos"].as_array().cloned().unwrap_or_default();
    let mut repos: Vec<Value> = shape["repos"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let mut repo = current
                .iter()
                .find(|repo| repo["id"] == entry["id"])
                .cloned()
                .unwrap_or_else(|| json!({}));
            for key in PROJECT_REPO_KEYS {
                match entry.get(key) {
                    Some(value) => repo[key] = value.clone(),
                    None => {
                        if let Some(fields) = repo.as_object_mut() {
                            fields.remove(key);
                        }
                    }
                }
            }
            repo
        })
        .collect();
    let order = plan["recipeRepos"].as_array().cloned().unwrap_or_default();
    repos.sort_by_key(|repo| {
        order
            .iter()
            .position(|id| *id == repo["id"])
            .unwrap_or(usize::MAX)
    });
    planned["repos"] = json!(repos);
    planned
}

/// The refusal for a stale plan Knit was not asked to replace.
pub(crate) fn stale_error(
    active: &ActiveBundle,
    plan: &Value,
    path: &Path,
    cause: Cause,
) -> anyhow::Error {
    let error = match cause {
        Cause::Bundle => "stale bundle fingerprint".to_owned(),
        Cause::Project => match local_project(active) {
            Ok(project) => stale_project(plan, &project),
            Err(error) => return error,
        },
    };
    invalid_plan(
        &json!({ "errors": [error] }),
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
pub(crate) fn edited_error(
    active: &ActiveBundle,
    plan: &Value,
    path: &Path,
    cause: Cause,
) -> anyhow::Error {
    anyhow::anyhow!(
        "The landing plan {} {} and has edits Knit will not overwrite, so nothing was landed.\nNext: regenerate it with `{}`, inspect it, and make the edits again.",
        path.display(),
        cause.made_before(),
        regenerate_command(active, plan, path)
    )
}
