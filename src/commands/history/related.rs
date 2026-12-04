//! The `knit related` join: git commits that touched a path, matched to
//! Knit history events to recover bundle scope and the companion commits in
//! other repos, plus the rendering of the result.

use super::target::RelatedTarget;
use crate::git::git_output;
use crate::ids::short_sha;
use crate::model::{HistoryEvent, KnitProject};
use crate::output as out;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(super) struct GitCommit {
    pub(super) sha: String,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct RelationKey {
    bundle_id: Option<String>,
    scope: RelationScope,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
enum RelationScope {
    CommitGroup(String),
    /// A squash of several commit groups of one bundle.
    CommitGroups(Vec<String>),
    Node(String),
    Bundle(String),
    Event(String),
}

#[derive(Debug, Clone)]
pub(super) struct RelatedInstance {
    pub(super) key: RelationKey,
    pub(super) bundle_id: Option<String>,
    pub(super) bundle_title: Option<String>,
    pub(super) matched: Vec<HistoryEvent>,
    pub(super) related: Vec<HistoryEvent>,
    pub(super) other_bundle: Vec<HistoryEvent>,
    /// How base commits Knit did not record were tied to this bundle; empty
    /// when every matched commit is one the bundle recorded.
    pub(super) links: BTreeSet<Link>,
}

/// How `knit related` tied a base commit the bundle never recorded (a squash
/// or rebase made by the forge) to that bundle.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Link {
    /// A landing run in this workspace recorded the commit as the merged
    /// revision of the bundle's review.
    MergedRevision,
    /// The commit message carries the bundle's `Knit-Bundle:` trailer.
    Trailer,
    /// The trailer names a bundle this project's history does not have.
    UnknownBundle,
}

/// A commit on the path's history that no bundle recorded, tied to a bundle
/// by evidence other than its SHA.
#[derive(Debug, Clone)]
pub(super) struct LandedCommit {
    bundle_id: String,
    /// Commit groups named by `Knit-Group:` trailers that the bundle recorded
    /// in this repository.
    groups: Vec<String>,
    link: Link,
    /// The commit's base ledger event, or one made up for display when the
    /// base ledger did not record the commit.
    event: HistoryEvent,
}

impl RelatedInstance {
    pub(super) fn scope_label(&self) -> String {
        match &self.key.scope {
            RelationScope::CommitGroup(id) => format!("commit group {id}"),
            RelationScope::CommitGroups(ids) => format!("commit groups {}", ids.join(", ")),
            RelationScope::Node(id) => format!("node {id}"),
            RelationScope::Bundle(id) => format!("bundle {id}"),
            RelationScope::Event(id) => format!("event {id}"),
        }
    }
}

pub(super) fn git_commits_for_paths(
    repo: &Path,
    paths: &[String],
    commit_limit: usize,
) -> Result<Vec<GitCommit>> {
    let mut args = vec![
        OsString::from("log"),
        OsString::from(format!("-n{commit_limit}")),
        OsString::from("--format=%H"),
        OsString::from("--"),
    ];
    args.extend(paths.iter().map(OsString::from));
    let output = git_output(repo, args)?;
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|sha| GitCommit {
            sha: sha.to_string(),
        })
        .collect())
}

pub(super) fn related_instances(
    events: &[HistoryEvent],
    repo_id: &str,
    commits: &BTreeSet<String>,
    landed: &[LandedCommit],
) -> Vec<RelatedInstance> {
    let landed_shas = landed
        .iter()
        .filter_map(|commit| commit.event.commit.as_deref())
        .collect::<BTreeSet<_>>();
    let mut matches_by_key = BTreeMap::<RelationKey, Vec<HistoryEvent>>::new();
    for event in events {
        if event.repo_id.as_deref() == Some(repo_id)
            && event
                .commit
                .as_deref()
                .is_some_and(|commit| commits.contains(commit))
        {
            // A base commit tied to a bundle is shown under that bundle, not
            // on its own.
            if event.bundle_id.is_none()
                && event
                    .commit
                    .as_deref()
                    .is_some_and(|commit| landed_shas.contains(commit))
            {
                continue;
            }
            matches_by_key
                .entry(relation_key(event))
                .or_default()
                .push(event.clone());
        }
    }
    let mut links = BTreeMap::<RelationKey, BTreeSet<Link>>::new();
    for commit in landed {
        let scope = match commit.groups.as_slice() {
            [] => RelationScope::Bundle(commit.bundle_id.clone()),
            [group] => RelationScope::CommitGroup(group.clone()),
            groups => RelationScope::CommitGroups(groups.to_vec()),
        };
        let key = RelationKey {
            bundle_id: Some(commit.bundle_id.clone()),
            scope,
        };
        let matched = matches_by_key.entry(key.clone()).or_default();
        if !matched
            .iter()
            .any(|event| event.event_id == commit.event.event_id)
        {
            matched.push(commit.event.clone());
        }
        links.entry(key).or_default().insert(commit.link);
    }

    matches_by_key
        .into_iter()
        .map(|(key, matched)| {
            let matched_ids = matched
                .iter()
                .map(|event| event.event_id.clone())
                .collect::<BTreeSet<_>>();
            let scoped_events = events
                .iter()
                .filter(|event| relation_matches(&key, event))
                .cloned()
                .collect::<Vec<_>>();
            let scoped_ids = scoped_events
                .iter()
                .map(|event| event.event_id.clone())
                .collect::<BTreeSet<_>>();
            let related = scoped_events
                .into_iter()
                .filter(|event| !matched_ids.contains(&event.event_id))
                .collect::<Vec<_>>();
            let other_bundle = match &key.bundle_id {
                Some(bundle_id) => events
                    .iter()
                    .filter(|event| event.bundle_id.as_deref() == Some(bundle_id))
                    .filter(|event| !matched_ids.contains(&event.event_id))
                    .filter(|event| !scoped_ids.contains(&event.event_id))
                    .cloned()
                    .collect::<Vec<_>>(),
                None => Vec::new(),
            };
            let bundle_title = matched
                .iter()
                .find(|event| event.bundle_id == key.bundle_id)
                .and_then(|event| event.bundle_title.clone())
                .or_else(|| {
                    let bundle_id = key.bundle_id.as_ref()?;
                    events
                        .iter()
                        .filter(|event| event.bundle_id.as_ref() == Some(bundle_id))
                        .find_map(|event| event.bundle_title.clone())
                });

            RelatedInstance {
                bundle_id: key.bundle_id.clone(),
                bundle_title,
                links: links.remove(&key).unwrap_or_default(),
                key,
                matched,
                related,
                other_bundle,
            }
        })
        .collect()
}

/// Tie the path's commits that no bundle recorded to the bundle that landed
/// them. A forge that squashes or rebases on merge writes new commits on the
/// base, so the SHAs a bundle recorded never reach it. Evidence, strongest
/// first: a landing run in this workspace that recorded the commit as the
/// merged revision of the bundle's review; then the `Knit-Bundle:` and
/// `Knit-Group:` trailers Knit wrote, which a squash carries over. Either
/// counts only for a bundle in this project's history that has work in this
/// repository. A trailer naming a bundle the history does not have is
/// reported as such and never borrows another bundle's companions.
pub(super) fn landed_commits(
    root: &Path,
    project_id: &str,
    repo_id: &str,
    checkout: &Path,
    commits: &[GitCommit],
    events: &[HistoryEvent],
) -> Vec<LandedCommit> {
    let in_repo = |event: &&HistoryEvent| event.repo_id.as_deref() == Some(repo_id);
    let recorded = events
        .iter()
        .filter(in_repo)
        .filter(|event| event.bundle_id.is_some())
        .filter_map(|event| event.commit.as_deref())
        .collect::<BTreeSet<_>>();
    let unrecorded = commits
        .iter()
        .map(|commit| commit.sha.as_str())
        .filter(|sha| !recorded.contains(sha) && is_object_id(sha))
        .collect::<Vec<_>>();
    if unrecorded.is_empty() {
        return Vec::new();
    }

    let known = events
        .iter()
        .filter_map(|event| event.bundle_id.as_deref())
        .collect::<BTreeSet<_>>();
    let working_here = events
        .iter()
        .filter(in_repo)
        .filter_map(|event| event.bundle_id.as_deref())
        .collect::<BTreeSet<_>>();
    let recorded_groups = |bundle_id: &str, named: &[String]| {
        named
            .iter()
            .filter(|group| {
                events.iter().filter(in_repo).any(|event| {
                    event.bundle_id.as_deref() == Some(bundle_id)
                        && event.commit_group_id.as_ref() == Some(*group)
                })
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let merged = merged_revisions(root, project_id, repo_id);
    let messages = commit_messages(checkout, &unrecorded);

    let mut landed = Vec::new();
    for sha in unrecorded {
        let Some((committed_at, message)) = messages.get(sha) else {
            continue;
        };
        let (bundles, groups) = knit_trailers(message);
        let event = events
            .iter()
            .filter(in_repo)
            .find(|event| event.bundle_id.is_none() && event.commit.as_deref() == Some(sha))
            .cloned()
            .unwrap_or_else(|| {
                unrecorded_commit_event(project_id, repo_id, sha, committed_at, message)
            });
        let mut push = |bundle_id: &str, link: Link| {
            let groups = match link {
                Link::UnknownBundle => Vec::new(),
                _ => recorded_groups(bundle_id, &groups),
            };
            landed.push(LandedCommit {
                bundle_id: bundle_id.to_string(),
                groups,
                link,
                event: event.clone(),
            });
        };
        if let Some(bundle_id) = merged
            .get(&sha.to_ascii_lowercase())
            .filter(|bundle_id| working_here.contains(bundle_id.as_str()))
        {
            push(bundle_id, Link::MergedRevision);
            continue;
        }
        for bundle_id in &bundles {
            if working_here.contains(bundle_id.as_str()) {
                push(bundle_id, Link::Trailer);
            } else if !known.contains(bundle_id.as_str()) {
                push(bundle_id, Link::UnknownBundle);
            }
        }
    }
    landed
}

/// Merged revisions recorded by landing runs in this workspace for this
/// project and repository, by bundle. A branch merge's revision counts only
/// when the run performed it: an already satisfied branch merge records the
/// destination's head, which may be anybody's commit.
fn merged_revisions(root: &Path, project_id: &str, repo_id: &str) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(root.join(".knit/land-runs")) else {
        return merged;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") || !path.is_file() {
            continue;
        }
        let Ok(run) = crate::store::read_json::<serde_json::Value>(&path) else {
            continue;
        };
        if run["kind"] != "KnitLandRun" {
            continue;
        }
        let run_project = run["plan"]["sourceProjectId"]
            .as_str()
            .or_else(|| run["sourceProject"]["id"].as_str());
        if run_project.is_some_and(|run_project| run_project != project_id) {
            continue;
        }
        let Some(bundle_id) = run["bundleId"].as_str() else {
            continue;
        };
        for step in run["steps"].as_array().into_iter().flatten() {
            let trusted = match step["type"].as_str() {
                Some("merge_pr") => true,
                Some("merge_branch") => step["attribution"] == "performed",
                _ => false,
            };
            if !trusted || step["repoId"] != repo_id || step["status"] != "succeeded" {
                continue;
            }
            if let Some(revision) = step["output"]["revision"]
                .as_str()
                .filter(|r| is_object_id(r))
            {
                merged.insert(revision.to_ascii_lowercase(), bundle_id.to_string());
            }
        }
    }
    merged
}

/// Commit date and full message for each commit, in one Git call.
fn commit_messages(checkout: &Path, shas: &[&str]) -> BTreeMap<String, (String, String)> {
    let mut args = vec![
        "log".to_string(),
        "--no-walk=unsorted".to_string(),
        "--no-show-signature".to_string(),
        "--format=%H%x1f%cI%x1f%B%x1e".to_string(),
    ];
    args.extend(shas.iter().map(ToString::to_string));
    args.push("--".to_string());
    let Ok(output) = git_output(checkout, args) else {
        return BTreeMap::new();
    };
    output
        .split('\x1e')
        .filter_map(|record| {
            let mut fields = record.trim_start_matches('\n').splitn(3, '\x1f');
            let sha = fields.next()?.trim();
            let committed_at = fields.next()?.trim();
            let message = fields.next()?;
            Some((
                sha.to_string(),
                (committed_at.to_string(), message.to_string()),
            ))
        })
        .collect()
}

/// The bundle and commit group ids named by `Knit-Bundle:` and `Knit-Group:`
/// lines anywhere in a message, in order and without repeats. A squash puts
/// every squashed commit's trailers into one message, not only the last
/// paragraph Git itself parses as trailers.
fn knit_trailers(message: &str) -> (Vec<String>, Vec<String>) {
    let mut bundles = Vec::new();
    let mut groups = Vec::new();
    for line in message.lines() {
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let value = value.trim();
        let list = if key.eq_ignore_ascii_case("Knit-Bundle") {
            &mut bundles
        } else if key.eq_ignore_ascii_case("Knit-Group") {
            &mut groups
        } else {
            continue;
        };
        let plausible = !value.is_empty()
            && value.len() <= 200
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if plausible && !list.iter().any(|known| known == value) {
            list.push(value.to_string());
        }
    }
    (bundles, groups)
}

fn is_object_id(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A display-only event for a commit the base ledger did not record (it is
/// deeper than the ledger reaches, or base observation is off). Never written.
fn unrecorded_commit_event(
    project_id: &str,
    repo_id: &str,
    sha: &str,
    committed_at: &str,
    message: &str,
) -> HistoryEvent {
    HistoryEvent {
        schema_version: crate::model::HISTORY_EVENT_SCHEMA_VERSION.to_string(),
        event_id: format!("git:{repo_id}:{sha}"),
        project_id: project_id.to_string(),
        kind: "git.commit".to_string(),
        bundle_id: None,
        bundle_title: None,
        repo_id: Some(repo_id.to_string()),
        repo_remote: None,
        base_branch: None,
        branch: None,
        commit: Some(sha.to_string()),
        before_sha: None,
        after_sha: None,
        movement: None,
        node_id: None,
        node_type: None,
        commit_group_id: None,
        message: message.lines().next().map(ToString::to_string),
        occurred_at: Some(committed_at.to_string()),
        recorded_at: committed_at.to_string(),
        recorded_by: "git".to_string(),
        metadata: None,
    }
}

fn relation_key(event: &HistoryEvent) -> RelationKey {
    let scope = if let Some(group) = &event.commit_group_id {
        RelationScope::CommitGroup(group.clone())
    } else if let Some(node) = &event.node_id {
        RelationScope::Node(node.clone())
    } else if let Some(bundle) = &event.bundle_id {
        RelationScope::Bundle(bundle.clone())
    } else {
        RelationScope::Event(event.event_id.clone())
    };

    RelationKey {
        bundle_id: event.bundle_id.clone(),
        scope,
    }
}

fn relation_matches(key: &RelationKey, event: &HistoryEvent) -> bool {
    if event.bundle_id != key.bundle_id {
        return false;
    }

    match &key.scope {
        RelationScope::CommitGroup(id) => event.commit_group_id.as_deref() == Some(id),
        RelationScope::CommitGroups(ids) => event
            .commit_group_id
            .as_ref()
            .is_some_and(|id| ids.contains(id)),
        RelationScope::Node(id) => event.node_id.as_deref() == Some(id),
        RelationScope::Bundle(id) => event.bundle_id.as_deref() == Some(id),
        RelationScope::Event(id) => event.event_id == *id,
    }
}

pub(super) fn related_instance_time(instance: &RelatedInstance) -> String {
    instance
        .matched
        .iter()
        .chain(instance.related.iter())
        .chain(instance.other_bundle.iter())
        .map(event_time)
        .max()
        .unwrap_or_default()
}

fn event_time(event: &HistoryEvent) -> String {
    event
        .occurred_at
        .as_deref()
        .unwrap_or(&event.recorded_at)
        .to_string()
}

pub(super) fn related_repo_paths(
    project: &KnitProject,
    target: &RelatedTarget,
) -> BTreeMap<String, PathBuf> {
    let mut paths = project
        .repos
        .iter()
        .map(|repo| (repo.id.clone(), PathBuf::from(&repo.path)))
        .collect::<BTreeMap<_, _>>();
    paths.insert(target.repo_id.clone(), target.checkout.clone());
    paths
}

/// Cached Git subjects keyed by `(repo_id, sha)` so rendering never runs one
/// `git show` per row. Absent entries mean the subject is unknown, so
/// rendering falls back to the recorded event message.
pub(super) type CommitSubjects = BTreeMap<(String, String), String>;

/// Load Git subjects once for every distinct commit rendered across the
/// displayed instances, batched per repo via
/// [`crate::git::commit_details`]. Blank subjects are not cached so the
/// recorded-message fallback in [`event_message`] keeps the old precedence.
pub(super) fn prefetch_commit_subjects(
    instances: &[RelatedInstance],
    repo_paths: &BTreeMap<String, PathBuf>,
) -> CommitSubjects {
    let mut shas_by_repo = BTreeMap::<&str, BTreeSet<&str>>::new();
    for instance in instances {
        for event in instance
            .matched
            .iter()
            .chain(instance.related.iter())
            .chain(instance.other_bundle.iter())
        {
            if let (Some(repo_id), Some(commit)) = (&event.repo_id, &event.commit) {
                shas_by_repo.entry(repo_id).or_default().insert(commit);
            }
        }
    }

    let mut subjects = CommitSubjects::new();
    for (repo_id, shas) in shas_by_repo {
        let Some(repo_path) = repo_paths.get(repo_id) else {
            continue;
        };
        let wanted = shas
            .into_iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        for (sha, detail) in crate::git::commit_details(repo_path, &wanted) {
            if detail.subject.trim().is_empty() {
                continue;
            }
            subjects.insert((repo_id.to_string(), sha), detail.subject);
        }
    }
    subjects
}

pub(super) fn print_related_instance(
    instance: &RelatedInstance,
    repo_paths: &BTreeMap<String, PathBuf>,
    subjects: &CommitSubjects,
) {
    println!();
    let bundle = instance.bundle_id.as_deref().unwrap_or("-");
    let unknown = instance.links.contains(&Link::UnknownBundle);
    let title = instance.bundle_title.as_deref().unwrap_or(if unknown {
        "(not available here)"
    } else {
        "untitled bundle"
    });
    println!(
        "{} {} {}",
        out::heading("Bundle:"),
        out::repo(bundle),
        title
    );
    println!("{} {}", out::heading("Scope:"), instance.scope_label());
    for link in &instance.links {
        let text = match link {
            Link::MergedRevision => {
                "a landing in this workspace recorded the commit as its review's merged revision"
                    .to_string()
            }
            Link::Trailer => "the Knit-Bundle trailer in the commit message".to_string(),
            Link::UnknownBundle => format!(
                "the Knit-Bundle trailer in the commit message; this project's history has no bundle `{bundle}` (rerun with --pull to fetch shared history)"
            ),
        };
        println!("{} {}", out::heading("Linked by:"), out::muted(text));
    }
    println!(
        "{} {}",
        out::heading("When:"),
        related_instance_time(instance)
    );

    println!("{}", out::heading("Touched path:"));
    print_event_list(&instance.matched, subjects);

    if !instance.related.is_empty() {
        println!("{}", out::heading("Related in same scope:"));
        print_event_list(&instance.related, subjects);
    }

    if !instance.other_bundle.is_empty() {
        println!("{}", out::heading("Other commits in bundle:"));
        print_event_list(&instance.other_bundle, subjects);
    }

    print_inspect_commands(instance, repo_paths);
}

pub(super) fn print_event_list(events: &[HistoryEvent], subjects: &CommitSubjects) {
    let mut events = events.to_vec();
    events.sort_by(|left, right| {
        event_time(left)
            .cmp(&event_time(right))
            .then(left.repo_id.cmp(&right.repo_id))
            .then(left.commit.cmp(&right.commit))
    });

    for event in events {
        let repo = event.repo_id.as_deref().unwrap_or("-");
        let sha = event
            .commit
            .as_deref()
            .map(short_sha)
            .unwrap_or_else(|| "-".to_string());
        let message = event_message(&event, subjects);
        println!(
            "  {} {} {}",
            out::repo_field(repo, 18),
            out::sha(format!("{sha:<8}")),
            message
        );
    }
}

fn event_message(event: &HistoryEvent, subjects: &CommitSubjects) -> String {
    if let (Some(repo_id), Some(commit)) = (&event.repo_id, &event.commit) {
        if let Some(subject) = subjects.get(&(repo_id.clone(), commit.clone())) {
            if !subject.trim().is_empty() {
                return subject.clone();
            }
        }
    }

    event
        .message
        .as_deref()
        .filter(|message| !message.trim().is_empty())
        .unwrap_or(&event.kind)
        .to_string()
}

fn print_inspect_commands(instance: &RelatedInstance, repo_paths: &BTreeMap<String, PathBuf>) {
    let mut commands = BTreeSet::new();
    for event in instance
        .matched
        .iter()
        .chain(instance.related.iter())
        .chain(instance.other_bundle.iter())
    {
        let (Some(repo_id), Some(commit)) = (&event.repo_id, &event.commit) else {
            continue;
        };
        let Some(repo_path) = repo_paths.get(repo_id) else {
            continue;
        };
        commands.insert(format!(
            "git -C {} show --stat {}",
            shell_quote(&repo_path.to_string_lossy()),
            commit
        ));
    }

    if commands.is_empty() {
        return;
    }

    println!("{}", out::heading("Inspect:"));
    for command in commands {
        println!("  {command}");
    }
}

fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':'))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn related_instances_expand_same_scope_and_bundle_context() {
        let events = vec![
            event("touch", "knithub-frontend", "aaa111", Some("kg1"), "n1"),
            event("api", "knithub", "bbb222", Some("kg1"), "n1"),
            event("docs", "knit", "ccc333", Some("kg2"), "n2"),
        ];
        let commits = BTreeSet::from(["aaa111".to_string()]);

        let instances = related_instances(&events, "knithub-frontend", &commits, &[]);

        assert_eq!(instances.len(), 1);
        assert_eq!(
            instances[0]
                .matched
                .iter()
                .map(|event| event.repo_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            vec!["knithub-frontend"]
        );
        assert_eq!(
            instances[0]
                .related
                .iter()
                .map(|event| event.repo_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            vec!["knithub"]
        );
        assert_eq!(
            instances[0]
                .other_bundle
                .iter()
                .map(|event| event.repo_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            vec!["knit"]
        );
    }

    #[test]
    fn knit_trailers_read_every_squashed_commit_and_skip_junk() {
        let message = "Add capacity (#12)\n\n* Add form\n\nKnit-Group: kg_1\nKnit-Bundle: venue\n\n\
                       * Add field\n\n  knit-group: kg_2\nKnit-Bundle: venue\nKnit-Bundle: $(rm -rf)\n\n\
                       Co-authored-by: Someone <someone@example.invalid>\n";
        let (bundles, groups) = knit_trailers(message);
        assert_eq!(bundles, vec!["venue"]);
        assert_eq!(groups, vec!["kg_1", "kg_2"]);
    }

    #[test]
    fn landed_commits_join_the_bundle_scope_instead_of_standing_alone() {
        let mut base = event("base", "knithub-frontend", "fff999", None, "base:x");
        base.bundle_id = None;
        base.bundle_title = None;
        let events = vec![
            event("touch", "knithub-frontend", "aaa111", Some("kg1"), "n1"),
            event("api", "knithub", "bbb222", Some("kg1"), "n1"),
            base.clone(),
        ];
        let landed = vec![LandedCommit {
            bundle_id: "bundle-a".to_string(),
            groups: vec!["kg1".to_string()],
            link: Link::Trailer,
            event: base,
        }];
        let commits = BTreeSet::from(["fff999".to_string()]);

        let instances = related_instances(&events, "knithub-frontend", &commits, &landed);

        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].bundle_id.as_deref(), Some("bundle-a"));
        assert_eq!(instances[0].bundle_title.as_deref(), Some("Bundle A"));
        assert_eq!(instances[0].scope_label(), "commit group kg1");
        assert!(instances[0].links.contains(&Link::Trailer));
        assert_eq!(instances[0].related.len(), 2);
    }

    #[test]
    fn event_message_prefers_cached_git_subject() {
        let event = event("e1", "backend", "aaa111", Some("kg1"), "n1");
        let mut subjects = CommitSubjects::new();
        subjects.insert(
            ("backend".to_string(), "aaa111".to_string()),
            "Git subject line".to_string(),
        );

        assert_eq!(event_message(&event, &subjects), "Git subject line");
    }

    #[test]
    fn event_message_falls_back_to_recorded_message() {
        let event = event("e1", "backend", "aaa111", Some("kg1"), "n1");

        assert_eq!(
            event_message(&event, &CommitSubjects::new()),
            "backend change"
        );
    }

    #[test]
    fn event_message_falls_back_to_kind_when_message_blank() {
        let mut event = event("e1", "backend", "aaa111", Some("kg1"), "n1");
        event.message = Some("   ".to_string());

        assert_eq!(
            event_message(&event, &CommitSubjects::new()),
            "commit.recorded"
        );
    }

    #[test]
    fn event_message_falls_back_when_cached_subject_blank() {
        let event = event("e1", "backend", "aaa111", Some("kg1"), "n1");
        let mut subjects = CommitSubjects::new();
        subjects.insert(
            ("backend".to_string(), "aaa111".to_string()),
            "  ".to_string(),
        );

        assert_eq!(event_message(&event, &subjects), "backend change");
    }

    fn event(
        event_id: &str,
        repo_id: &str,
        commit: &str,
        commit_group_id: Option<&str>,
        node_id: &str,
    ) -> HistoryEvent {
        HistoryEvent {
            schema_version: "knit.history.event.v1".to_string(),
            event_id: event_id.to_string(),
            project_id: "knit-tools".to_string(),
            kind: "commit.recorded".to_string(),
            bundle_id: Some("bundle-a".to_string()),
            bundle_title: Some("Bundle A".to_string()),
            repo_id: Some(repo_id.to_string()),
            repo_remote: None,
            base_branch: Some("main".to_string()),
            branch: Some("knit/bundle-a".to_string()),
            commit: Some(commit.to_string()),
            before_sha: None,
            after_sha: Some(commit.to_string()),
            movement: Some(crate::model::Movement::Advanced),
            node_id: Some(node_id.to_string()),
            node_type: Some("commit.group".to_string()),
            commit_group_id: commit_group_id.map(ToString::to_string),
            message: Some(format!("{repo_id} change")),
            occurred_at: Some("2026-06-05T10:00:00Z".to_string()),
            recorded_at: "2026-06-05T10:00:01Z".to_string(),
            recorded_by: "knit".to_string(),
            metadata: None,
        }
    }
}
