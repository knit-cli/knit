//! What a step needs from the machine that runs it.
//!
//! Knit cannot tell what an arbitrary command needs, so a `run` or `deploy`
//! step may declare it:
//!
//! ```json
//! "requirements": {
//!   "programs": ["docker", "ssh"],
//!   "files": ["~/.ssh/deploy_key", "$KNIT_ROOT/svartal/deploy/hetzner/deploy.sh"],
//!   "env": ["HCLOUD_TOKEN"]
//! }
//! ```
//!
//! The check only looks: it searches `PATH`, tests whether files exist and
//! reads environment variables. It never runs the step or anything else and
//! never contacts a network. The result is computed each time it is shown and
//! never written to the plan or the run: it describes this machine, and plans
//! are uploaded.

use crate::store::ActiveBundle;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

type Roots = BTreeMap<String, PathBuf>;

const KEYS: [&str; 3] = ["programs", "files", "env"];

/// Structural check of one step's declaration, run with plan validation.
pub(super) fn validate(step: &Value) -> Result<()> {
    let Some(requirements) = step.get("requirements") else {
        return Ok(());
    };
    let id = step["id"].as_str().unwrap_or("");
    if !matches!(step["type"].as_str(), Some("run" | "deploy")) {
        bail!("{id}: requirements apply only to run and deploy steps");
    }
    let object = requirements
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("{id}: requirements must be an object"))?;
    for (key, value) in object {
        if !KEYS.contains(&key.as_str()) {
            bail!("{id}: requirements.{key} is not supported; use programs, files or env");
        }
        let entries = value
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("{id}: requirements.{key} must be a list of strings"))?;
        for entry in entries {
            let entry = entry
                .as_str()
                .filter(|entry| !entry.trim().is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("{id}: requirements.{key} must contain nonempty strings")
                })?;
            match key.as_str() {
                "programs" => {
                    if entry.contains(['/', '\\']) || matches!(entry, "." | "..") {
                        bail!("{id}: requirements.programs names a program on PATH, not a path: {entry}; list paths under requirements.files");
                    }
                }
                "env" => {
                    if !variable_name(entry) {
                        bail!("{id}: requirements.env entry {entry} is not an environment variable name");
                    }
                }
                _ => {
                    if !(entry == "~"
                        || entry.starts_with("~/")
                        || entry.starts_with('$')
                        || absolute_on_any_platform(entry))
                    {
                        bail!("{id}: requirements.files entry {entry} must be absolute or start with ~/ or a $VARIABLE such as $KNIT_ROOT");
                    }
                }
            }
        }
    }
    Ok(())
}

fn variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// What one step declared and this machine lacks, in the declared spelling.
#[derive(Debug, Default)]
pub(crate) struct Unmet {
    pub(crate) id: String,
    programs: Vec<String>,
    /// Each missing file with the variable that could not be expanded, if any.
    files: Vec<(String, Option<String>)>,
    env: Vec<String>,
}

impl Unmet {
    fn is_empty(&self) -> bool {
        self.programs.is_empty() && self.files.is_empty() && self.env.is_empty()
    }

    /// One plain line naming everything that is missing.
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        for program in &self.programs {
            parts.push(format!("program {program} is not on PATH"));
        }
        for (file, unset) in &self.files {
            parts.push(match unset {
                Some(name) => format!("file {file} cannot be checked because ${name} is not set"),
                None => format!("file {file} does not exist"),
            });
        }
        for name in &self.env {
            parts.push(format!("environment variable {name} is not set"));
        }
        parts.join("; ")
    }

    /// The same shape as the declaration: only what is missing.
    pub(crate) fn to_json(&self) -> Value {
        let mut missing = json!({});
        if !self.programs.is_empty() {
            missing["programs"] = json!(self.programs);
        }
        if !self.files.is_empty() {
            missing["files"] = json!(self.files.iter().map(|(f, _)| f).collect::<Vec<_>>());
        }
        if !self.env.is_empty() {
            missing["env"] = json!(self.env);
        }
        json!({"step": self.id, "missing": missing})
    }
}

/// Every step whose declared requirements this machine does not meet, in plan
/// order. Steps without a declaration are never listed. `root` is the
/// workspace a run would export as `KNIT_ROOT` and `roots` the repository
/// checkouts it would export as `KNIT_CHECKOUT_<repo>`.
pub(crate) fn unmet(plan: &Value, root: &Path, roots: &Roots) -> Vec<Unmet> {
    plan["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| step.get("requirements").is_some_and(Value::is_object))
        .map(|step| check_step(plan, step, root, roots))
        .filter(|unmet| !unmet.is_empty())
        .collect()
}

fn check_step(plan: &Value, step: &Value, root: &Path, roots: &Roots) -> Unmet {
    let requirements = &step["requirements"];
    let list = |key: &str| -> Vec<String> {
        requirements[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let lookup = |name: &str| variable(plan, step, root, roots, name);
    let mut unmet = Unmet {
        id: step["id"].as_str().unwrap_or("").to_owned(),
        ..Unmet::default()
    };
    for program in list("programs") {
        // The same search the run makes, with the step's own PATH when it sets one.
        let spec = json!({"command": [program]});
        if super::runtime::command_path(step, &spec, root).is_err() {
            unmet.programs.push(program);
        }
    }
    for file in list("files") {
        match expand(&file, &lookup) {
            Ok(path) if path.exists() => {}
            Ok(_) => unmet.files.push((file, None)),
            Err(name) => unmet.files.push((file, Some(name))),
        }
    }
    for name in list("env") {
        if lookup(&name).is_none() {
            unmet.env.push(name);
        }
    }
    unmet
}

/// A variable as the step's command would see it: Knit's own run variables
/// win over the step's `env`, which wins over this process's environment.
/// Empty values count as unset.
fn variable(plan: &Value, step: &Value, root: &Path, roots: &Roots, name: &str) -> Option<String> {
    let knit = match name {
        "KNIT_ROOT" => Some(root.display().to_string()),
        "KNIT_BUNDLE" => plan["bundleId"].as_str().map(str::to_owned),
        "KNIT_REPO" => step["repoId"].as_str().map(str::to_owned),
        _ => name.strip_prefix("KNIT_CHECKOUT_").and_then(|repo| {
            roots
                .iter()
                .find(|(id, _)| id.as_str() == repo || checkout_suffix(id) == repo)
                .map(|(_, path)| path.display().to_string())
        }),
    };
    knit.or_else(|| step["env"][name].as_str().map(str::to_owned))
        .or_else(|| std::env::var(name).ok())
        .filter(|value| !value.is_empty())
}

fn checkout_suffix(repo: &str) -> String {
    repo.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether `entry` is an absolute path on some platform: `/etc/hosts`,
/// `C:\keys\deploy`, `C:/keys/deploy` or `\\server\share\key`. A plan is
/// read and validated on machines other than the one that runs its steps, so
/// its shape must not depend on the platform doing the reading; `Path` would
/// call `/etc/hosts` relative on Windows and `C:\keys` relative elsewhere.
fn absolute_on_any_platform(entry: &str) -> bool {
    let bytes = entry.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    entry.starts_with('/') || entry.starts_with("\\\\") || drive
}

/// Expand a leading `~` and `$NAME`/`${NAME}`. The error is the name of the
/// first variable that is not set.
fn expand(raw: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    let mut text = String::new();
    let mut rest = raw;
    if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .or_else(|| std::env::var("USERPROFILE").ok().filter(|h| !h.is_empty()))
            .ok_or_else(|| "HOME".to_owned())?;
        text.push_str(&home);
        rest = &raw[1..];
    }
    while let Some(start) = rest.find('$') {
        text.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let (name, consumed) = if let Some(braced) = after.strip_prefix('{') {
            match braced.find('}') {
                Some(end) => (&braced[..end], end + 2),
                None => ("", 0),
            }
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], end)
        };
        if !variable_name(name) {
            text.push('$');
            rest = after;
            continue;
        }
        text.push_str(&lookup(name).ok_or_else(|| name.to_owned())?);
        rest = &after[consumed..];
    }
    text.push_str(rest);
    Ok(PathBuf::from(text))
}

/// The checkouts a local run would bind: the bundle's own, then the project's
/// registered repositories.
pub(crate) fn local_roots(active: &ActiveBundle, project: &Value) -> Roots {
    let mut roots: Roots = active
        .bundle
        .repos
        .iter()
        .filter_map(|repo| {
            Some((
                repo.id.clone(),
                crate::checkout::checkout_dir(active, repo)?,
            ))
        })
        .collect();
    for repo in project["repos"].as_array().into_iter().flatten() {
        if let (Some(id), Some(path)) = (repo["id"].as_str(), repo["path"].as_str()) {
            let path = PathBuf::from(path);
            let path = if path.is_absolute() {
                path
            } else {
                active.root.join(path)
            };
            if path.is_dir() {
                roots.entry(id.to_owned()).or_insert(path);
            }
        }
    }
    roots
}

/// The workspace an artifact run exports as `KNIT_ROOT`, found as the
/// executor finds it.
pub(crate) fn runner_root(plan_path: &Path) -> PathBuf {
    let current = std::env::current_dir().unwrap_or_default();
    let plan_directory = if plan_path.is_absolute() {
        plan_path.parent().map(Path::to_path_buf)
    } else {
        current.join(plan_path).parent().map(Path::to_path_buf)
    };
    plan_directory
        .and_then(|dir| crate::store::find_knit_root(&dir))
        .or_else(|| crate::store::find_knit_root(&current))
        .unwrap_or(current)
}

fn command_prefix(plan: &Value) -> String {
    if let Some(lane) = plan["lane"].as_str() {
        format!("knit land --lane {lane}")
    } else if let Some(target) = plan["targetBranch"].as_str() {
        format!("knit land --target {target}")
    } else {
        "knit land".to_owned()
    }
}

fn ids(unmet: &[Unmet]) -> Vec<&str> {
    unmet.iter().map(|u| u.id.as_str()).collect()
}

/// Lines `knit land` and `knit land show` print after the steps.
pub(crate) fn print(plan: &Value, unmet: &[Unmet]) {
    if unmet.is_empty() {
        return;
    }
    let prefix = command_prefix(plan);
    let ids = ids(unmet);
    println!(
        "{} {}. Take them out with `{prefix} remove {}`, or run `{prefix} apply --skip-requirements` to start anyway.",
        crate::output::warn("Not runnable on this machine:"),
        ids.join(", "),
        ids.join(" ")
    );
}

/// `knit land apply` stops here, before anything is merged or run.
pub(crate) fn refuse(plan: &Value, unmet: &[Unmet]) -> Result<()> {
    if unmet.is_empty() {
        return Ok(());
    }
    let prefix = command_prefix(plan);
    let ids = ids(unmet);
    let details: Vec<String> = unmet
        .iter()
        .map(|u| format!("  {}: {}", u.id, u.describe()))
        .collect();
    bail!(
        "{} cannot run on this machine:\n{}\nNothing was merged or run. Take {} out with `{prefix} remove {}`, or run `{prefix} apply --skip-requirements` to start anyway.",
        if ids.len() == 1 { format!("Step {}", ids[0]) } else { format!("Steps {}", ids.join(", ")) },
        details.join("\n"),
        if ids.len() == 1 { "it" } else { "them" },
        ids.join(" ")
    )
}

/// `knit land apply` on a workspace plan: refuse before any merge.
pub(crate) fn refuse_local(active: &ActiveBundle, plan: &Value) -> Result<()> {
    let project = super::generate::local_project(active).unwrap_or(Value::Null);
    let roots = local_roots(active, &project);
    refuse(plan, &unmet(plan, &active.root, &roots))
}

/// `knit land apply --from-artifact --plan` on a runner: the runner is the
/// machine the steps run on, bound to the checkouts in `--repo-roots`.
pub(crate) fn refuse_artifact(plan_path: &Path, roots_file: Option<&Path>) -> Result<()> {
    let plan: Value = crate::store::read_json(plan_path)?;
    let roots: Roots = match roots_file {
        Some(path) => crate::store::read_json(path)?,
        None => Roots::new(),
    };
    refuse(&plan, &unmet(&plan, &runner_root(plan_path), &roots))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(requirements: Value) -> Value {
        json!({"bundleId":"demo","steps":[
            {"id":"merge-api","type":"merge_pr","repoId":"api"},
            {"id":"deploy","type":"deploy","repoId":"api","command":["true"],"env":{"STEP_ONLY":"set"},"requirements":requirements}
        ]})
    }

    #[test]
    fn met_and_missing_requirements_are_told_apart_without_running_anything() {
        let root = std::env::temp_dir().join(super::super::runtime::unique_id("requirements"));
        std::fs::create_dir_all(root.join("present")).unwrap();
        let plan = plan(json!({
            "programs": ["knit-missing-synthetic-program"],
            "files": ["$KNIT_ROOT/present", "${KNIT_ROOT}/absent", "$KNIT_UNSET_SYNTHETIC_DIR/key"],
            "env": ["STEP_ONLY", "KNIT_REPO", "KNIT_UNSET_SYNTHETIC_TOKEN"]
        }));
        let unmet = unmet(&plan, &root, &Roots::new());
        assert_eq!(unmet.len(), 1);
        assert_eq!(
            unmet[0].to_json(),
            json!({"step":"deploy","missing":{
                "programs":["knit-missing-synthetic-program"],
                "files":["${KNIT_ROOT}/absent","$KNIT_UNSET_SYNTHETIC_DIR/key"],
                "env":["KNIT_UNSET_SYNTHETIC_TOKEN"]
            }})
        );
        let text = unmet[0].describe();
        assert!(text.contains("program knit-missing-synthetic-program is not on PATH"));
        assert!(text.contains("$KNIT_UNSET_SYNTHETIC_DIR is not set"));
        // The declared spelling is shown, never this machine's expanded path.
        assert!(!text.contains(&root.display().to_string()), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_step_without_a_declaration_is_never_listed() {
        let mut plan = plan(json!({}));
        assert!(unmet(&plan, Path::new("/"), &Roots::new()).is_empty());
        plan["steps"][1]
            .as_object_mut()
            .unwrap()
            .remove("requirements");
        assert!(unmet(&plan, Path::new("/"), &Roots::new()).is_empty());
    }

    #[test]
    fn checkout_variables_and_home_expand_like_the_run() {
        let roots = Roots::from([("my-api".to_owned(), PathBuf::from("/checkouts/api"))]);
        let plan = plan(json!({}));
        let step = &plan["steps"][1];
        let lookup = |name: &str| variable(&plan, step, Path::new("/ws"), &roots, name);
        assert_eq!(
            expand("$KNIT_CHECKOUT_MY_API/deploy.sh", &lookup).unwrap(),
            PathBuf::from("/checkouts/api/deploy.sh")
        );
        assert_eq!(
            expand("${KNIT_ROOT}/$KNIT_BUNDLE.txt", &lookup).unwrap(),
            PathBuf::from("/ws/demo.txt")
        );
        assert_eq!(
            expand("/price/$5", &lookup).unwrap(),
            PathBuf::from("/price/$5")
        );
        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(
                expand("~/.ssh/key", &lookup).unwrap(),
                PathBuf::from(format!("{home}/.ssh/key"))
            );
        }
    }

    #[test]
    fn declarations_are_validated_by_shape() {
        let step = |requirements: Value| json!({"id":"deploy","type":"deploy","requirements":requirements});
        assert!(validate(&step(json!({"programs":["docker"],"files":["~/.ssh/key","$KNIT_ROOT/x","/etc/hosts"],"env":["TOKEN"]}))).is_ok());
        // The same on every platform: a plan written on one is read on another.
        assert!(validate(&step(json!({"files":["/etc/hosts","C:\\keys\\deploy","C:/keys/deploy","\\\\server\\share\\key"]}))).is_ok());
        for bad in [
            json!(["docker"]),
            json!({"program":["docker"]}),
            json!({"programs":["/usr/bin/docker"]}),
            json!({"programs":[""]}),
            json!({"files":["relative/key"]}),
            json!({"files":["C:relative"]}),
            json!({"files":["\\rooted-not-unc"]}),
            json!({"files":["~other/key"]}),
            json!({"env":["NOT-A-NAME"]}),
            json!({"env":"TOKEN"}),
        ] {
            assert!(validate(&step(bad.clone())).is_err(), "{bad}");
        }
        let merge = json!({"id":"merge-api","type":"merge_pr","requirements":{}});
        assert!(validate(&merge).is_err());
    }

    #[test]
    fn refusal_names_the_steps_and_both_ways_out() {
        let plan = json!({"lane":"production","steps":[]});
        let unmet = vec![
            Unmet {
                id: "deploy".into(),
                programs: vec!["docker".into()],
                ..Unmet::default()
            },
            Unmet {
                id: "deploy-verify".into(),
                env: vec!["TOKEN".into()],
                ..Unmet::default()
            },
        ];
        let error = refuse(&plan, &unmet).unwrap_err().to_string();
        assert!(error.starts_with("Steps deploy, deploy-verify cannot run on this machine"));
        assert!(error.contains("deploy: program docker is not on PATH"));
        assert!(error.contains("`knit land --lane production remove deploy deploy-verify`"));
        assert!(error.contains("`knit land --lane production apply --skip-requirements`"));
        assert!(refuse(&plan, &[]).is_ok());
    }
}
