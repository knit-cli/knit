use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn canonical_hash(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                Value::Object(map.iter().map(|(k, v)| (k.clone(), sorted(v))).collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            _ => value.clone(),
        }
    }
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&sorted(value)).expect("JSON value"))
    )
}

/// Whether a plan pins different bundle state than `bundle` records now —
/// typically a commit made after the plan was generated. Validation refuses
/// such a plan as "stale bundle fingerprint"; it needs a new revision.
pub(crate) fn bundle_fingerprint_is_stale(plan: &Value, bundle: &Value) -> bool {
    plan["bundleFingerprint"]
        != bundle_fingerprint(&super::branch_checkout::reviewed_identity(plan, bundle))
}

/// Portable source identity excludes machine bindings and receipt-only metadata.
pub(crate) fn bundle_fingerprint(value: &Value) -> String {
    fn fields(v: &Value, names: &[&str]) -> Value {
        Value::Object(
            names
                .iter()
                .filter_map(|k| {
                    v.get(*k)
                        .filter(|v| !v.is_null())
                        .map(|v| ((*k).into(), v.clone()))
                })
                .collect(),
        )
    }
    let mut repos: Vec<_> = value["repos"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            fields(
                v,
                &[
                    "id",
                    "remote",
                    "sourceRemote",
                    "targetRemote",
                    "baseBranch",
                    "baseSha",
                    "featureBranch",
                    "headSha",
                ],
            )
        })
        .collect();
    repos.sort_by_key(|v| v["id"].as_str().unwrap_or("").to_owned());
    let mut pubs: Vec<_> = value["publications"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            fields(
                v,
                &[
                    "repoId",
                    "provider",
                    "kind",
                    "number",
                    "url",
                    "baseBranch",
                    "headBranch",
                ],
            )
        })
        .collect();
    pubs.sort_by_key(|v| v["repoId"].as_str().unwrap_or("").to_owned());
    let changed = serde_json::from_value::<crate::model::ChangeGroup>(value.clone())
        .map(|b| crate::commands::publish::publish_scope_repo_ids(&b))
        .unwrap_or_default();
    canonical_hash(
        &json!({"id":value["id"],"projectId":value["projectId"],"repos":repos,"publications":pubs,"changedRepos":changed}),
    )
}
/// The fields of a project repository the project fingerprint covers.
pub(crate) const PROJECT_REPO_KEYS: [&str; 5] =
    ["id", "remote", "sourceRemote", "targetRemote", "baseBranch"];

fn project_repos(value: &Value) -> Vec<Value> {
    let mut repos: Vec<_> = value["repos"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let mut v = serde_json::Map::new();
            for key in PROJECT_REPO_KEYS {
                if let Some(x) = r.get(key).filter(|v| !v.is_null()) {
                    v.insert(key.into(), x.clone());
                }
            }
            Value::Object(v)
        })
        .collect();
    repos.sort_by_key(|v| v["id"].as_str().unwrap_or("").to_owned());
    repos
}

pub(crate) fn project_fingerprint(value: &Value) -> String {
    canonical_hash(&project_shape(value))
}

/// What the project fingerprint covers. Kept in the plan, so a stale
/// fingerprint can name what changed and the plan can be rebuilt from it.
pub(crate) fn project_shape(value: &Value) -> Value {
    // The recipe endpoint represents an absent landing section as {}.
    let landing = match &value["landing"] {
        Value::Object(fields) if fields.is_empty() => &Value::Null,
        landing => landing,
    };
    json!({"id":value["id"],"landing":landing,"repos":project_repos(value)})
}

/// Whether `project` differs from the project the plan was made from in
/// anything but repositories the plan never saw.
pub(crate) fn project_fingerprint_is_stale(plan: &Value, project: &Value) -> bool {
    let matches = |input: &Value| {
        let mut shape = project_shape(input);
        if plan["projectFingerprint"] == canonical_hash(&shape) {
            return true;
        }
        // Older plans hashed an explicitly empty recipe as an object.
        if shape["landing"].is_null() {
            shape["landing"] = json!({});
            return plan["projectFingerprint"] == canonical_hash(&shape);
        }
        false
    };
    !matches(project) && !matches(&project_as_planned(project, plan))
}

const STALE_PROJECT: &str = "stale project fingerprint";
const STALE_PROJECT_NEXT: &str = ". Next, either";

/// The validation error for a plan made from another version of `project`,
/// with the differences and the commands that resolve them. A sync remote
/// passes it through, so it names the commands for that case.
pub(crate) fn stale_project(plan: &Value, project: &Value) -> String {
    let differences = project_differences(plan, project);
    let take = if plan["projectShape"].is_object() {
        let mut take = Vec::new();
        if differences.iter().any(|d| d.membership) {
            take.push("`knit pull`".to_owned());
        }
        for d in &differences {
            if let Some((repo, base)) = &d.base {
                take.push(format!("`knit project set-base {repo} {base}`"));
            }
        }
        if differences.iter().any(|d| d.landing) {
            take.push("`knit sync pull --plans`".to_owned());
        }
        take
    } else {
        vec![
            "`knit pull`".to_owned(),
            "`knit sync pull --plans`".to_owned(),
        ]
    };
    let bundle = plan["bundleId"].as_str().unwrap_or_default();
    let mut regenerate = format!("knit --bundle {bundle} land plan --force");
    if let Some(lane) = plan["lane"].as_str() {
        regenerate.push_str(&format!(" --lane {lane}"));
    } else if let Some(target) = plan["targetBranch"].as_str() {
        regenerate.push_str(&format!(" --target {target}"));
    }
    let project_id = project["id"]
        .as_str()
        .or(plan["sourceProjectId"].as_str())
        .unwrap_or_default();
    let mut message = STALE_PROJECT.to_owned();
    if !differences.is_empty() {
        message.push_str(": ");
        message.push_str(
            &differences
                .iter()
                .map(|d| d.text.as_str())
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    let take = if take.is_empty() {
        String::new()
    } else {
        format!(" with {}", take.join(", then "))
    };
    message.push_str(&format!(
        "{STALE_PROJECT_NEXT} take the sync remote's project{take} and regenerate the plan with `{regenerate}`, make the sync remote's project match yours with `knit project push {project_id}`, or land without the sync remote with `knit --bundle {bundle} land apply --no-remote`."
    ));
    message
}

/// The differences named in a stale project fingerprint error, without the
/// commands for the sync remote case.
fn stale_project_differences(error: &str) -> Option<&str> {
    error
        .strip_prefix(STALE_PROJECT)?
        .strip_prefix(": ")?
        .split_once(STALE_PROJECT_NEXT)
        .map(|(differences, _)| differences)
}

struct ProjectDifference {
    text: String,
    membership: bool,
    base: Option<(String, String)>,
    landing: bool,
}

fn project_differences(plan: &Value, project: &Value) -> Vec<ProjectDifference> {
    let planned = &plan["projectShape"];
    if !planned.is_object() {
        return Vec::new();
    }
    let current = project_shape(&project_as_planned(project, plan));
    let difference = |text: String| ProjectDifference {
        text,
        membership: false,
        base: None,
        landing: false,
    };
    let mut differences = Vec::new();
    if planned["id"] != current["id"] {
        differences.push(difference(format!(
            "the project is {} and the plan's is {}",
            shown(&current["id"]),
            shown(&planned["id"])
        )));
    }
    let by_id = |shape: &Value| -> BTreeMap<String, Value> {
        shape["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| Some((r["id"].as_str()?.to_owned(), r.clone())))
            .collect()
    };
    let (ours, theirs) = (by_id(&current), by_id(planned));
    for id in ours.keys().chain(theirs.keys()).collect::<BTreeSet<_>>() {
        match (ours.get(id), theirs.get(id)) {
            (Some(_), None) => differences.push(ProjectDifference {
                membership: true,
                ..difference(format!(
                    "repository `{id}` is in the project but not in the plan"
                ))
            }),
            (None, Some(_)) => differences.push(ProjectDifference {
                membership: true,
                ..difference(format!(
                    "repository `{id}` is in the plan but not in the project"
                ))
            }),
            (Some(now), Some(then)) => {
                for (key, label) in [
                    ("baseBranch", "base branch"),
                    ("remote", "remote"),
                    ("sourceRemote", "source remote"),
                    ("targetRemote", "target remote"),
                ] {
                    if now[key] == then[key] {
                        continue;
                    }
                    // A remote URL may contain credentials. Identify the field only.
                    if key != "baseBranch" {
                        differences.push(difference(format!(
                            "repository `{id}` has a different {label} in the project and the plan"
                        )));
                        continue;
                    }
                    let text = format!(
                        "repository `{id}` has {label} {} in the project and {} in the plan",
                        shown(&now[key]),
                        shown(&then[key])
                    );
                    differences.push(ProjectDifference {
                        base: (key == "baseBranch")
                            .then(|| now[key].as_str().map(|b| (id.clone(), b.to_owned())))
                            .flatten(),
                        ..difference(text)
                    });
                }
            }
            (None, None) => {}
        }
    }
    let empty = serde_json::Map::new();
    let (ours, theirs) = (
        current["landing"].as_object().unwrap_or(&empty),
        planned["landing"].as_object().unwrap_or(&empty),
    );
    for key in ours.keys().chain(theirs.keys()).collect::<BTreeSet<_>>() {
        if ours.get(key) != theirs.get(key) {
            differences.push(ProjectDifference {
                landing: true,
                ..difference(format!(
                    "landing `{key}` differs between the project and the plan"
                ))
            });
        }
    }
    differences
}

fn shown(value: &Value) -> String {
    match value.as_str() {
        Some(text) => format!("`{text}`"),
        None => "none".to_owned(),
    }
}

/// A sync remote's project may list repositories the planning workspace never
/// set up; the plan was made without them, so they do not make it stale.
fn project_as_planned(project: &Value, plan: &Value) -> Value {
    let mut planned = project.clone();
    if let (Some(known), Some(repos)) = (
        plan["recipeRepos"].as_array(),
        planned["repos"].as_array_mut(),
    ) {
        repos.retain(|repo| known.contains(&repo["id"]));
    }
    planned
}

pub(crate) fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
pub(super) fn effect(step: &Value) -> &str {
    step["effect"]
        .as_str()
        .unwrap_or_else(|| match step["type"].as_str() {
            Some("merge_pr") if super::gates::upstream_merge(step) => "read_only",
            Some("merge_pr" | "merge_branch") => "source",
            Some("wait_checks" | "await_update") => "read_only",
            Some("manual") if step["acknowledge"] == "resume" => "read_only",
            Some("run")
                if matches!(step["role"].as_str(), Some("build" | "verify" | "capture")) =>
            {
                "read_only"
            }
            Some("deploy") => "deployment",
            _ => "external",
        })
}
pub(super) fn recovery(step: &Value) -> Value {
    if step["recovery"].is_object() {
        return step["recovery"].clone();
    }
    match effect(step) {
        "read_only" => json!({"mode":"none"}),
        "source" if step["type"] == "merge_pr" => json!({"mode":"revert_pr"}),
        _ => json!({"mode":"manual", "reason":"No executable compensation declared"}),
    }
}

pub(super) fn compile(plan: &Value) -> Result<(Vec<Value>, Vec<Vec<String>>)> {
    let mut steps = plan["steps"]
        .as_array()
        .context("steps must be an array")?
        .clone();
    if steps.is_empty() {
        bail!("plan must contain at least one step");
    }
    let mut ids = BTreeSet::new();
    for step in &steps {
        let id = step["id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("step id required")?;
        if !ids.insert(id.to_owned()) {
            bail!("duplicate step {id}");
        }
    }
    if let Some(workflow) = plan.get("workflow") {
        let mut edges = BTreeMap::new();
        fn walk(
            node: &Value,
            prior: &BTreeSet<String>,
            edges: &mut BTreeMap<String, BTreeSet<String>>,
        ) -> Result<BTreeSet<String>> {
            let obj = node
                .as_object()
                .context("workflow node must be an object")?;
            if obj.len() != 1 {
                bail!("workflow node must have exactly one of step, sequence, parallel");
            }
            if let Some(id) = node.get("step") {
                let id = id.as_str().context("workflow step must be a string")?;
                if edges.insert(id.into(), prior.clone()).is_some() {
                    bail!("workflow repeats {id}");
                }
                return Ok(BTreeSet::from([id.into()]));
            }
            let sequential = obj.contains_key("sequence");
            let children = node[if sequential { "sequence" } else { "parallel" }]
                .as_array()
                .context("unknown workflow node")?;
            if children.is_empty() {
                bail!("workflow groups must not be empty");
            }
            let mut frontier = prior.clone();
            let mut leaves = BTreeSet::new();
            for child in children {
                let ends = walk(child, if sequential { &frontier } else { prior }, edges)?;
                if sequential {
                    frontier = ends;
                } else {
                    leaves.extend(ends);
                }
            }
            Ok(if sequential { frontier } else { leaves })
        }
        walk(workflow, &BTreeSet::new(), &mut edges)?;
        if edges.keys().cloned().collect::<BTreeSet<_>>() != ids {
            bail!("workflow must reference every step exactly once and no unknown steps");
        }
        for step in &mut steps {
            step["needs"] = json!(edges[step["id"].as_str().unwrap()]);
        }
    }
    for step in &steps {
        if let Some(needs) = step.get("needs") {
            let a = needs.as_array().context("needs must be a string array")?;
            if a.iter().any(|n| !n.is_string()) {
                bail!("needs must be a string array");
            }
        }
        for need in strings(&step["needs"]) {
            if !ids.contains(&need) {
                bail!("{} needs unknown step {need}", step["id"]);
            }
        }
    }
    let mut done = BTreeSet::new();
    let mut waves = vec![];
    while done.len() < ids.len() {
        let wave: Vec<String> = steps
            .iter()
            .filter(|s| {
                !done.contains(s["id"].as_str().unwrap())
                    && strings(&s["needs"]).iter().all(|n| done.contains(n))
            })
            .map(|s| s["id"].as_str().unwrap().to_owned())
            .collect();
        if wave.is_empty() {
            bail!("dependency cycle in landing plan");
        }
        done.extend(wave.iter().cloned());
        waves.push(wave);
    }
    // Required inputs survive workflow edits: authoring order cannot remove data dependencies.
    let mut ancestors: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for id in waves.iter().flatten() {
        let step = steps.iter().find(|s| s["id"] == *id).unwrap();
        let mut all = BTreeSet::new();
        for n in strings(&step["needs"]) {
            all.extend(ancestors.get(&n).cloned().unwrap_or_default());
            all.insert(n);
        }
        for required in strings(&step["requires"]) {
            if !all.contains(&required) {
                bail!("{id} requires prior output from {required}");
            }
        }
        if step["role"] == "build" || step["type"] == "deploy" || step.get("sourceRepos").is_some()
        {
            for producer in &steps {
                if matches!(producer["type"].as_str(), Some("merge_pr" | "merge_branch"))
                    && (producer["repoId"] == step["repoId"]
                        || strings(&step["sourceRepos"])
                            .iter()
                            .any(|r| producer["repoId"] == *r))
                    && !all.contains(producer["id"].as_str().unwrap())
                {
                    bail!(
                        "{id}: builds and deployments must consume their prerequisite merge {}",
                        producer["id"]
                    );
                }
            }
        }
        ancestors.insert(id.clone(), all);
    }
    Ok((steps, waves))
}

fn check_spec(spec: &Value, context: &str) -> Result<()> {
    let argv = spec["command"]
        .as_array()
        .with_context(|| format!("{context}: command argv required"))?;
    if argv.is_empty() || argv.iter().any(|v| !v.is_string()) || argv[0].as_str() == Some("") {
        bail!("{context}: command must be nonempty string argv");
    }
    if spec.get("timeoutSeconds").is_some() && spec["timeoutSeconds"].as_u64().unwrap_or(0) == 0 {
        bail!("{context}: timeoutSeconds must be positive");
    }
    if let Some(cwd) = spec.get("cwd") {
        let cwd = cwd.as_str().context("cwd must be string")?;
        if std::path::Path::new(cwd).is_absolute()
            || std::path::Path::new(cwd)
                .components()
                .any(|p| matches!(p, std::path::Component::ParentDir))
        {
            bail!("{context}: cwd must be repo-relative without parent traversal");
        }
    }
    if let Some(env) = spec.get("env") {
        if !env
            .as_object()
            .is_some_and(|e| e.values().all(Value::is_string))
        {
            bail!("{context}: env must map strings to strings");
        }
    }
    Ok(())
}

pub(crate) fn validation(plan: &Value, bundle: Option<&Value>, project: Option<&Value>) -> Value {
    let mut errors = vec![];
    let mut waves = vec![];
    let mut manual = vec![];
    let check = (|| -> Result<()> {
        if plan["kind"] != "KnitLandPlan" {
            bail!("kind must be KnitLandPlan");
        }
        if !matches!(plan["schemaVersion"].as_str(), Some("0.1" | "0.2")) {
            bail!("unsupported plan schemaVersion");
        }
        // Legacy schema 0.1 deserialization discards unknown fields, so the
        // new semantics would be executed as if absent. Reject them loudly
        // instead of silently running a different plan than was authored.
        if plan["schemaVersion"] != "0.2" {
            if plan["steps"]
                .as_array()
                .is_some_and(|steps| steps.iter().any(|step| step.get("cache").is_some()))
            {
                bail!("cache requires a schema 0.2 plan");
            }
            if plan["steps"]
                .as_array()
                .is_some_and(|steps| steps.iter().any(|step| step.get("requirements").is_some()))
            {
                bail!("requirements requires a schema 0.2 plan");
            }
            for key in ["execution", "preflight", "integrationSources"] {
                if plan.get(key).is_some() {
                    bail!("{key} requires a schema 0.2 plan with requiredExecutorVersion 0.4; a schema 0.1 plan would silently discard it");
                }
            }
            if matches!(
                plan["requiredExecutorVersion"].as_str(),
                Some("0.4" | "0.5" | "0.6")
            ) {
                bail!("requiredExecutorVersion 0.4 or later requires a schema 0.2 plan");
            }
        }
        let (steps, compiled) = compile(plan)?;
        super::branch_checkout::validate(plan, &steps)?;
        waves = compiled;
        let v2 = plan["schemaVersion"] == "0.2";
        let merge_policy: crate::model::ProjectLandingMergePlan =
            serde_json::from_value(plan.get("merge").cloned().unwrap_or(json!({})))?;
        if v2 {
            super::super::ensure_provider(plan["provider"].as_str().context("provider required")?)?;
            if plan.get("terminal").is_some() && !plan["terminal"].is_boolean() {
                bail!("terminal must be boolean");
            }
            if plan["targetBranch"].is_string() && plan["lane"].is_string() {
                bail!("targetBranch and lane are mutually exclusive");
            }
            if let Some(version) = plan.get("requiredExecutorVersion") {
                if !matches!(
                    version.as_str(),
                    Some("0.2" | "0.3" | "0.4" | "0.5" | "0.6")
                ) {
                    bail!("unsupported requiredExecutorVersion");
                }
            }
            if steps
                .iter()
                .any(|step| step["interactive"] == true || step["type"] == "manual")
                && !matches!(
                    plan["requiredExecutorVersion"].as_str(),
                    Some("0.3" | "0.4" | "0.5" | "0.6")
                )
            {
                bail!("interactive and manual operations require requiredExecutorVersion 0.3");
            }
            // New execution semantics are feature-gated behind executor 0.4
            // and matching capabilities; older plans stay exactly as valid as
            // they were.
            let mut required_04: Vec<&str> = vec![];
            if plan.get("execution").is_some() {
                required_04.push(super::sequence::CAPABILITY);
            }
            if plan.get("preflight").is_some() {
                required_04.push(super::mergeability::CAPABILITY);
            }
            if plan.get("integrationSources").is_some() {
                required_04.push(super::mergeability::CAPABILITY_SOURCES);
            }
            if !required_04.is_empty()
                && !matches!(
                    plan["requiredExecutorVersion"].as_str(),
                    Some("0.4" | "0.5" | "0.6")
                )
            {
                bail!(
                    "execution/preflight/integrationSources semantics require requiredExecutorVersion 0.4 with capabilities {}",
                    required_04.join(", ")
                );
            }
            for capability in required_04 {
                if !plan["requiredCapabilities"]
                    .as_array()
                    .is_some_and(|caps| caps.iter().any(|cap| cap.as_str() == Some(capability)))
                {
                    bail!(
                        "requiredCapabilities must include {capability} for its declared feature"
                    );
                }
            }
            if let Some(project) = project {
                // The project a plan was made from is a record, not configuration being written.
                let check = if project_fingerprint_is_stale(plan, project) {
                    super::gates::ProjectCheck::Authoring
                } else {
                    super::gates::ProjectCheck::Record
                };
                super::gates::validate_project(project, check)?;
            }
            super::gates::validate_gates(plan, &steps)?;
            super::sequence::validate_plan_execution(plan)?;
            super::mergeability::validate_plan_preflight(plan)?;
            super::mergeability::validate_plan_integration_sources(plan, bundle)?;
            if let Some(enabled) = plan["merge"].get("enabled") {
                if !enabled.is_boolean() {
                    bail!("merge.enabled must be boolean");
                }
            }
            for repo_id in merge_policy.repositories.keys() {
                let project_repos = project.and_then(|p| p["repos"].as_array());
                let declared = project_repos.or_else(|| bundle.and_then(|b| b["repos"].as_array()));
                if let Some(repos) = declared {
                    let recipe_binding =
                        project_repos.is_none() && strings(&plan["recipeRepos"]).contains(repo_id);
                    if !repos.iter().any(|repo| repo["id"] == *repo_id) && !recipe_binding {
                        bail!("merge.repositories names unknown repository {repo_id}");
                    }
                }
            }
            for step in &steps {
                if let Some(cache) = step.get("cache") {
                    if cache != "unchanged"
                        || !matches!(step["type"].as_str(), Some("run" | "deploy"))
                        || !step["repoId"].is_string()
                        || step["deploymentMode"] == "push"
                    {
                        bail!(
                            "{}: cache=unchanged requires a command run or deployment",
                            step["id"]
                        );
                    }
                }
                if matches!(step["type"].as_str(), Some("merge_pr" | "merge_branch")) {
                    let repo_id = step["repoId"].as_str().context("merge repo required")?;
                    if !merge_policy.enabled_for(repo_id) {
                        bail!("merge.enabled false cannot contain source merge operations for {repo_id} without an enabled repository override");
                    }
                    if merge_policy.review_for(repo_id) && step["type"] != "merge_pr" {
                        bail!("merge mode review requires merge_pr for {repo_id}");
                    }
                }
            }
            for key in ["id", "bundleId", "bundleFingerprint", "projectFingerprint"] {
                if plan[key].as_str().is_none_or(|s| s.trim().is_empty()) {
                    bail!("{key} required");
                }
            }
            let bundle_id = plan["bundleId"].as_str().unwrap();
            if bundle_id.contains(['/', '\\']) || matches!(bundle_id, "." | "..") {
                bail!("bundleId must be a portable single path component");
            }
            for key in ["targetBranch", "lane"] {
                if let Some(value) = plan.get(key) {
                    if value.as_str().is_none_or(|s| s.trim().is_empty()) {
                        bail!("{key} must be a nonempty string");
                    }
                }
            }
            for key in ["bundleFingerprint", "projectFingerprint"] {
                let h = plan[key].as_str().unwrap();
                if h.len() != 64
                    || !h
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                {
                    bail!("{key} must be lowercase SHA-256");
                }
            }
            if plan.get("maxParallel").is_some() && plan["maxParallel"].as_u64().unwrap_or(0) == 0 {
                bail!("maxParallel must be positive");
            }
            if !matches!(plan["onFailure"].as_str(), None | Some("stop" | "recover")) {
                bail!("v0.2 onFailure must be stop or recover");
            }
        }
        for s in &steps {
            let id = s["id"].as_str().unwrap();
            match s["type"].as_str() {
                Some("manual") if v2 => {
                    if s["instructions"]
                        .as_str()
                        .is_none_or(|v| v.trim().is_empty())
                    {
                        bail!("{id}: manual instructions required");
                    }
                    if s.get("command").is_some() {
                        bail!("{id}: manual steps cannot have a command");
                    }
                }
                // Structure is checked by gates::validate_gates below.
                Some("await_update") if v2 => {}
                Some("run" | "deploy") if s["deploymentMode"] != "push" => {
                    if v2 {
                        check_spec(s, id)?;
                    }
                }
                Some("merge_pr" | "merge_branch" | "wait_checks" | "deploy") => {
                    if !s["repoId"].is_string() {
                        bail!("{id}: repoId required");
                    }
                }
                _ => bail!("{id}: unsupported operation type"),
            }
            if !v2 {
                continue;
            }
            super::requirements::validate(s)?;
            if let Some(interactive) = s.get("interactive") {
                if !interactive.is_boolean()
                    || !matches!(s["type"].as_str(), Some("run" | "deploy"))
                    || s["deploymentMode"] == "push"
                {
                    bail!("{id}: interactive requires a run or command deployment and a boolean");
                }
            }
            if (s["interactive"] == true || s["type"] == "manual" || s["type"] == "await_update")
                && s["runner"] == "hosted"
            {
                bail!("{id}: interactive/manual steps and landing gates require a local runner");
            }
            if (s["type"] != "manual" || recovery(s)["mode"] == "command")
                && s["repoId"].as_str().is_none_or(|r| r.trim().is_empty())
            {
                bail!("{id}: portable operations require repoId");
            }
            if let Some(sources) = s.get("sourceRepos") {
                let sources = sources
                    .as_array()
                    .context("sourceRepos must be an array of repository IDs")?;
                let mut seen = BTreeSet::new();
                for source in sources {
                    let repo = source
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .context("sourceRepos must contain nonempty strings")?;
                    if !seen.insert(repo) {
                        bail!("{id}: duplicate sourceRepos entry {repo}");
                    }
                    let merge = steps.iter().any(|p| {
                        matches!(p["type"].as_str(), Some("merge_pr" | "merge_branch"))
                            && p["repoId"] == repo
                    });
                    if !(merge
                        || plan["bundleHeads"][repo].is_string()
                        || strings(&plan["recipeRepos"]).iter().any(|r| r == repo)
                            && plan["recipeBases"][repo].is_string())
                    {
                        bail!("{id}: source repository {repo} lacks a pinned head, prerequisite merge, or declared project base");
                    }
                }
            }
            if let Some(runner) = s.get("runner") {
                if !matches!(runner.as_str(), Some("any" | "local" | "hosted")) {
                    bail!("{id}: unavailable runner requirement");
                }
            }
            if s.get("locks").is_some()
                && !s["locks"]
                    .as_array()
                    .is_some_and(|a| a.iter().all(Value::is_string))
            {
                bail!("{id}: locks must be strings");
            }

            if !matches!(
                effect(s),
                "source" | "deployment" | "external" | "read_only"
            ) {
                bail!("{id}: unknown effect");
            }
            if s["type"] == "merge_branch"
                && !s["targetBranch"]
                    .as_str()
                    .is_some_and(|b| !b.trim().is_empty() && !b.starts_with('-'))
            {
                bail!("{id}: merge_branch requires targetBranch");
            }
            if s["deploymentMode"] == "push" {
                if !strings(&s["command"]).is_empty() {
                    bail!("{id}: push deployment must not contain a command");
                }
                if !steps.iter().any(|p| {
                    matches!(p["type"].as_str(), Some("merge_pr" | "merge_branch"))
                        && p["repoId"] == s["repoId"]
                }) {
                    bail!("{id}: push deployment requires its source merge");
                }
            }
            let r = recovery(s);
            match r["mode"].as_str() {
                Some("command") => {
                    if s["deploymentMode"] == "push" {
                        bail!("{id}: an external push-triggered deployment cannot capture before-state after its source merge; declare manual recovery or use an explicit command adapter");
                    }
                    check_spec(&r, id)?;
                    check_spec(&r["capture"], id)?;
                    check_spec(&r["verify"], id)?;
                    if let Some(probe) = r.get("probe") {
                        check_spec(probe, id)?;
                    }
                    if r["idempotent"] != true {
                        bail!("{id}: command restoration must declare idempotent: true");
                    }
                }
                Some("none") if effect(s) == "read_only" => (),
                Some("revert_pr") if s["type"] == "merge_pr" => (),
                Some("manual") if r["reason"].as_str().is_some_and(|s| !s.trim().is_empty()) => {
                    manual.push(id.to_owned());
                }
                _ => bail!(
                    "{id}: invalid recovery declaration for effect {}",
                    effect(s)
                ),
            }
            if plan["onFailure"] == "recover"
                && matches!(effect(s), "deployment" | "external")
                && r["mode"] != "command"
            {
                bail!("{id}: automatic recovery requires capture, restore and verification");
            }
        }
        if let Some(bundle) = bundle {
            if plan["bundleId"] != bundle["id"] {
                bail!("plan belongs to a different bundle");
            }
            if v2
                && bundle["repos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|r| r["sourceRemote"].is_string() || r["targetRemote"].is_string())
                && !plan["repositoryIdentities"].is_object()
            {
                bail!("explicit remote identities require a newly generated plan with repositoryIdentities");
            }
            if let Some(identities) = plan.get("repositoryIdentities") {
                let expected = repository_identities(bundle, &Value::Null);
                for (id, identity) in expected.as_object().unwrap() {
                    if identities.get(id) != Some(identity) {
                        bail!("saved repository identities differ from bundle");
                    }
                }
            }
            if v2 && bundle_fingerprint_is_stale(plan, bundle) {
                bail!("stale bundle fingerprint");
            }
            let reviewed_identity = super::branch_checkout::reviewed_identity(plan, bundle);
            let typed: crate::model::ChangeGroup = serde_json::from_value(reviewed_identity)?;
            if v2 {
                let expected: BTreeMap<String, String> = typed
                    .repos
                    .iter()
                    .filter_map(|r| r.head_sha.as_ref().map(|h| (r.id.clone(), h.clone())))
                    .collect();
                let actual: BTreeMap<String, String> =
                    serde_json::from_value(plan.get("bundleHeads").cloned().unwrap_or(json!({})))?;
                if expected != actual {
                    bail!("bundleHeads differ from the reviewed bundle source revisions");
                }
            }
            let changed = crate::commands::publish::publish_scope_repo_ids(&typed);
            let merged: BTreeSet<_> = steps
                .iter()
                .filter(|s| matches!(s["type"].as_str(), Some("merge_pr" | "merge_branch")))
                .filter_map(|s| s["repoId"].as_str())
                .collect();
            if plan["terminal"] != false {
                let already_merged = super::generate::merged_review_repos(&typed);
                for id in &changed {
                    if !merge_policy.enabled_for(id) || already_merged.contains(id) {
                        continue;
                    }
                    if !merged.contains(id.as_str()) {
                        bail!("terminal plan omits changed repository {id}");
                    }
                    if !steps
                        .iter()
                        .any(|s| s["repoId"] == *id && s["type"] == "merge_pr")
                    {
                        bail!("terminal plan requires review merge for {id}");
                    }
                }
            }
            for s in &steps {
                if let Some(id) = s["repoId"].as_str() {
                    if !(typed.repos.iter().any(|r| r.id == id)
                        || matches!(s["type"].as_str(), Some("run" | "deploy" | "manual"))
                            && strings(&plan["recipeRepos"]).iter().any(|r| r == id))
                    {
                        bail!("unknown repository {id}");
                    }
                }
            }
            // A branch merge into the repository's own feature branch would
            // integrate the branch with itself; landing never merges into a
            // feature branch automatically.
            for s in &steps {
                if s["type"] == "merge_branch" {
                    if let (Some(id), Some(target)) =
                        (s["repoId"].as_str(), s["targetBranch"].as_str())
                    {
                        if let Some(repo) = typed.repos.iter().find(|r| r.id == id) {
                            if repo.feature_branch.as_deref() == Some(target) {
                                bail!(
                                    "{}: merge_branch destination {target} is {id}'s own feature branch; land into a destination branch instead",
                                    s["id"]
                                );
                            }
                        }
                    }
                }
            }
            for repo in plan["integrationSources"]
                .as_object()
                .into_iter()
                .flat_map(|sources| sources.keys())
            {
                if !typed.repos.iter().any(|r| r.id == *repo) {
                    bail!("integrationSources names unknown repository {repo}");
                }
            }
        }
        if let Some(project) = project {
            if let (Some(identities), Some(bundle)) = (plan.get("repositoryIdentities"), bundle) {
                if *identities != repository_identities(bundle, project) {
                    bail!("saved repository identities differ from project/bundle");
                }
            }
            if v2 && project_fingerprint_is_stale(plan, project) {
                bail!("{}", stale_project(plan, project));
            }
        }
        Ok(())
    })();
    if let Err(e) = check {
        errors.push(format!("{e:#}"));
    }
    json!({"valid":errors.is_empty(),"errors":errors,"waves":waves,"recovery":{"automatic":manual.is_empty(),"manualSteps":manual}})
}

/// The errors of a failed `validation` as sentences about `plan`, without
/// advice.
pub(crate) fn plan_errors(result: &Value, plan: &str) -> String {
    plan_error_lines(result, plan)
        .0
        .into_iter()
        .map(
            |line| match line.split_once(super::gates::PROJECT_REPO_ADVICE) {
                Some((fact, _)) => format!("{fact}."),
                None => line,
            },
        )
        .collect::<Vec<_>>()
        .join(" ")
}

/// The errors of a failed `validation` as sentences about the plan at `path`
/// (`None`: a plan just generated).
/// A plan that no longer matches its bundle or project gets a `Next:` line
/// with `regenerate`, the command that writes a current one.
pub(crate) fn invalid_plan(
    result: &Value,
    path: Option<&std::path::Path>,
    regenerate: Option<&str>,
) -> anyhow::Error {
    let plan = match path {
        Some(path) => format!("The landing plan {}", path.display()),
        None => "The generated landing plan".to_owned(),
    };
    let (mut lines, outdated) = plan_error_lines(result, &plan);
    if outdated {
        lines.push(match regenerate {
            Some(command) => format!(
                "Next: regenerate it with `{command}` and inspect it; edits made to the old plan must be made again."
            ),
            None => "Next: regenerate it from the current bundle and inspect it; edits made to the old plan must be made again.".into(),
        });
    }
    anyhow::anyhow!(lines.join("\n"))
}

/// The sentences, and whether the plan is outdated rather than wrong.
fn plan_error_lines(result: &Value, plan: &str) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    let mut outdated = false;
    for error in result["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let reason = match error {
            "stale bundle fingerprint" => "was made before the bundle's latest commits".to_owned(),
            "bundleHeads differ from the reviewed bundle source revisions" => {
                "pins other repository heads than the bundle records".to_owned()
            }
            "explicit remote identities require a newly generated plan with repositoryIdentities" => {
                "does not record the source and target remotes the bundle's repositories now use"
                    .to_owned()
            }
            "saved repository identities differ from bundle"
            | "saved repository identities differ from project/bundle" => {
                "records other repository remotes than the bundle uses".to_owned()
            }
            stale if stale.starts_with(STALE_PROJECT) => {
                let mut reason =
                    "was made before the project's landing configuration or repositories changed"
                        .to_owned();
                if let Some(differences) = stale_project_differences(stale) {
                    reason.push_str(": ");
                    reason.push_str(differences);
                }
                reason
            }
            other => {
                lines.push(format!("{plan} is invalid: {other}."));
                continue;
            }
        };
        outdated = true;
        lines.push(format!("{plan} {reason}."));
    }
    (lines, outdated)
}

/// Preserve both transport identities for standalone source resolution and recipe checkouts.
pub(super) fn repository_identities(bundle: &Value, project: &Value) -> Value {
    let mut result = serde_json::Map::new();
    for repo in project["repos"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(bundle["repos"].as_array().into_iter().flatten())
    {
        if let Some(id) = repo["id"].as_str() {
            result.insert(id.into(), json!({"remote":repo["remote"],"sourceRemote":repo["sourceRemote"],"targetRemote":repo["targetRemote"],"featureBranch":repo["featureBranch"]}));
        }
    }
    Value::Object(result)
}
