//! `knit land apply --wait`: hold the landing until every review the plan
//! merges is ready, re-reading the same live readiness `knit land check` shows.
//!
//! Waiting changes when apply decides, never what it decides. Nothing is
//! written, locked or merged while waiting, and afterwards apply runs every
//! gate it always runs, against the exact plan document read before the wait.
//! The wait keeps going only while each review that is not ready is held by
//! the host alone (checks still running, mergeability still being computed);
//! anything that cannot clear by itself — a failed check, a closed review,
//! requested changes, a conflict, an approval nobody has given — stops it at
//! once, so nobody waits an hour to learn what was already known.

use super::check::{assess_landing_readiness, LandReadiness};
use super::validate::{assess_required_checks, RequiredCheckState};
use crate::model::{GateActor, GateState};
use crate::providers::{gates, publication_for_repo};
use crate::store::ActiveBundle;
use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::thread;
use std::time::{Duration, Instant};

/// How long `--wait` waits without `--timeout`. CI on a multi-platform
/// project routinely takes over half an hour (38 minutes for Windows on
/// Knit's own reviews), so the 30 minutes a merge step waits would cut it off.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Time between readings. One reading costs several forge API calls per
/// review (GitHub: the review, base rules, workflow runs, check runs,
/// statuses, merge permission), so a minute keeps a three-review bundle well
/// inside GitHub's hourly allowance; landing a minute after CI turns green
/// costs nothing next to CI's own duration. Tests shorten it with
/// `KNIT_LAND_WAIT_INTERVAL_MS`, as `KNIT_MERGEABILITY_SETTLE_MS` does for
/// the mergeability wait.
const DEFAULT_INTERVAL_MS: u64 = 60_000;

/// Parse `--timeout`: `90s`, `45m`, `2h`, `1h30m`, or plain seconds.
pub fn parse_wait_timeout(raw: &str) -> std::result::Result<Duration, String> {
    let text = raw.trim();
    let invalid =
        || format!("`{raw}` is not a duration; use seconds or a value like 90s, 45m, 2h or 1h30m");
    if text.is_empty() {
        return Err(invalid());
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        return text
            .parse::<u64>()
            .map(Duration::from_secs)
            .map_err(|_| invalid());
    }
    let mut seconds: u64 = 0;
    let mut digits = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return Err(invalid()),
        };
        let value: u64 = digits.parse().map_err(|_| invalid())?;
        digits.clear();
        seconds = value
            .checked_mul(unit)
            .and_then(|part| seconds.checked_add(part))
            .ok_or_else(invalid)?;
    }
    if !digits.is_empty() {
        return Err(invalid());
    }
    Ok(Duration::from_secs(seconds))
}

/// `1h`, `45m`, `1m30s`, `0s`.
pub(crate) fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    let (hours, minutes, seconds) = (total / 3600, total % 3600 / 60, total % 60);
    let mut text = String::new();
    if hours > 0 {
        text.push_str(&format!("{hours}h"));
    }
    if minutes > 0 {
        text.push_str(&format!("{minutes}m"));
    }
    if seconds > 0 || text.is_empty() {
        text.push_str(&format!("{seconds}s"));
    }
    text
}

/// The poll interval, which tests shorten below a second.
fn format_interval(interval: Duration) -> String {
    if interval < Duration::from_secs(1) {
        format!("{}ms", interval.as_millis())
    } else {
        format_duration(interval)
    }
}

/// Consecutive failed readings of one review that a wait tolerates; the
/// last of them ends the wait with its error.
pub(crate) const FAILED_READINGS_TOLERATED: u32 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Standing {
    /// Ready, already landed, or merged by its maintainers: apply handles it.
    Ready,
    /// Held only by the host: it can become ready without anyone acting.
    Waiting,
    /// Held by something waiting cannot clear.
    Blocked,
}

/// Classify one live reading. A review is waited on only while every open
/// gate belongs to the host and is still pending or being worked out.
fn standing(r: &LandReadiness) -> Standing {
    match r.state.as_str() {
        "MERGED" => return Standing::Ready,
        "OPEN" => {}
        // Closed, or the review could not be read at all.
        _ => return Standing::Blocked,
    }
    if r.upstream {
        // Its maintainers merge it; apply records that and pauses for them.
        return Standing::Ready;
    }
    let mut waiting = r.mergeable == "computing";
    for gate in gates::open(&r.gates) {
        if !host_held(gate) {
            return Standing::Blocked;
        }
        waiting = true;
    }
    if waiting {
        Standing::Waiting
    } else if r.blocked {
        // No gate explains it: the gates themselves could not be read.
        Standing::Blocked
    } else {
        Standing::Ready
    }
}

/// A review that could not be read (`?`) is still waited on until
/// `failed_in_a_row` readings of it have failed.
fn standing_while_waiting(r: &LandReadiness, failed_in_a_row: u32) -> Standing {
    if r.state == "?" && failed_in_a_row < FAILED_READINGS_TOLERATED {
        Standing::Waiting
    } else {
        standing(r)
    }
}

/// True when nothing but the host holds the review: what `--wait` waits for.
pub(super) fn only_the_host_holds(r: &LandReadiness) -> bool {
    standing(r) == Standing::Waiting
}

fn host_held(gate: &crate::model::Gate) -> bool {
    gate.actor == GateActor::Host && matches!(gate.state, GateState::Pending | GateState::Unknown)
}

/// What holds the review, in a few words: the open gates' own summaries.
/// For a blocked review only the gates waiting cannot clear are named.
fn detail(r: &LandReadiness) -> String {
    let blocked = standing(r) == Standing::Blocked;
    let summaries: Vec<&str> = gates::open(&r.gates)
        .filter(|gate| !blocked || !host_held(gate))
        .map(|gate| gate.summary.as_str())
        .collect();
    if !summaries.is_empty() {
        return summaries.join("; ");
    }
    if r.mergeable == "computing" {
        return "the host is still computing mergeability".to_string();
    }
    r.verdict.clone()
}

/// The progress line for one review; printed only when it changes.
fn describe(r: &LandReadiness, standing: Standing) -> String {
    match standing {
        Standing::Ready => r.verdict.clone(),
        Standing::Waiting => format!("waiting: {}", detail(r)),
        Standing::Blocked if r.state == "CLOSED" => "closed without being merged".to_string(),
        Standing::Blocked => format!("blocked: {}", detail(r)),
    }
}

fn label(r: &LandReadiness) -> String {
    format!("{} #{}", r.repo_id, r.number)
}

/// The reviews whose readiness the plan's merges depend on, in plan order:
/// every review merge and check wait, except merges its maintainers make.
fn watched_repos(plan: &Value) -> Vec<String> {
    let mut repos: Vec<String> = Vec::new();
    for step in plan["steps"].as_array().into_iter().flatten() {
        let watched = match step["type"].as_str() {
            Some("merge_pr") => step["mergedBy"] != "upstream",
            Some("wait_checks") => true,
            _ => false,
        };
        if let Some(repo) = step["repoId"].as_str().filter(|_| watched) {
            if !repos.iter().any(|seen| seen == repo) {
                repos.push(repo.to_string());
            }
        }
    }
    repos
}

/// Required checks Knit records (`requireChecks`) that no amount of waiting
/// turns green: a red verdict or none at all. Stale ones are left to apply,
/// which judges freshness against the heads it actually lands.
fn refuse_unrecoverable_required_checks(active: &ActiveBundle, plan: &Value) -> Result<()> {
    let names: Vec<String> = plan["requireChecks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    // An earlier run that still holds this plan is continued, not restarted;
    // what it needs is apply's call.
    if crate::commands::remote::landing::held_run_for_plan(&active.root, plan)?.is_some() {
        return Ok(());
    }
    let failing: Vec<String> = assess_required_checks(active, &names)
        .into_iter()
        .filter(|(_, state)| matches!(state, RequiredCheckState::Red | RequiredCheckState::Missing))
        .map(|(name, state)| format!("{name} ({})", state.label()))
        .collect();
    if !failing.is_empty() {
        bail!(
            "Not waiting: required checks are not green at the current heads: {}. Waiting cannot change a recorded verdict, and nothing was landed. Refresh them with `knit check run <name>` (or `knit check record <name> --pass`), or pass --skip-checks to land anyway.",
            failing.join(", ")
        );
    }
    Ok(())
}

fn interval() -> Result<Duration> {
    Ok(Duration::from_millis(crate::parallel::env_number(
        "KNIT_LAND_WAIT_INTERVAL_MS",
        DEFAULT_INTERVAL_MS,
        false,
    )?))
}

fn interrupted() -> Result<()> {
    if super::process::cancellation_requested() {
        bail!(
            "Stopped waiting: interrupted. Nothing was landed; run the same command again to keep waiting."
        );
    }
    Ok(())
}

/// Sleep in short slices so an interrupt is answered promptly.
fn pause(duration: Duration) -> Result<()> {
    let until = Instant::now() + duration;
    loop {
        interrupted()?;
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// Wait until every review the plan merges is ready, or fail with the reason
/// it never will be, or with the reviews still pending when `timeout` passes.
/// `active` is read without the bundle lock, so other Knit commands keep
/// working on the bundle while this waits.
pub(super) fn wait_until_ready(
    active: &ActiveBundle,
    plan: &Value,
    skip_checks: bool,
    timeout: Duration,
) -> Result<()> {
    if !skip_checks {
        refuse_unrecoverable_required_checks(active, plan)?;
    }
    let reviews: Vec<(&crate::model::RepoEntry, String)> = watched_repos(plan)
        .iter()
        .filter_map(|id| {
            let repo = active.bundle.repos.iter().find(|repo| &repo.id == id)?;
            let publication = publication_for_repo(&active.bundle, id)?;
            Some((repo, publication.url.clone()))
        })
        .collect();
    if reviews.is_empty() {
        crate::human!("Nothing to wait for: this plan merges no reviews.");
        return Ok(());
    }
    // From here an interrupt is answered with a message instead of killing
    // the process mid-read; the landing itself respects the same request.
    super::process::begin_execution()?;
    let interval = interval()?;
    crate::human!(
        "Waiting up to {} for {} to be ready, checking every {}:",
        format_duration(timeout),
        gates::plural(reviews.len(), "review", "reviews"),
        format_interval(interval)
    );
    let limit = crate::parallel::forge_jobs()?;
    let started = Instant::now();
    let mut shown: BTreeMap<String, String> = BTreeMap::new();
    let mut failed: BTreeMap<String, u32> = BTreeMap::new();
    loop {
        let mut waiting: Vec<String> = Vec::new();
        let mut blocked: Vec<String> = Vec::new();
        let readings = super::in_order(
            &reviews,
            limit,
            |(repo, _)| repo.id.clone(),
            |(repo, url)| assess_landing_readiness(active, repo, url),
        );
        // A read cut short by the interrupt is not a finding.
        interrupted()?;
        for ((repo, _), reading) in reviews.iter().zip(readings) {
            let failed_in_a_row = failed.entry(repo.id.clone()).or_insert(0);
            if reading.state == "?" {
                *failed_in_a_row += 1;
            } else {
                *failed_in_a_row = 0;
            }
            let failed_in_a_row = *failed_in_a_row;
            let standing = standing_while_waiting(&reading, failed_in_a_row);
            let line = if reading.state == "?" {
                format!(
                    "could not be read ({} of {FAILED_READINGS_TOLERATED} in a row): {}",
                    failed_in_a_row, reading.verdict
                )
            } else {
                describe(&reading, standing)
            };
            if shown.get(&repo.id) != Some(&line) {
                crate::human!("  {}: {line}", label(&reading));
                shown.insert(repo.id.clone(), line);
            }
            match standing {
                Standing::Ready => {}
                Standing::Waiting => {
                    waiting.push(format!("{} ({})", label(&reading), detail(&reading)))
                }
                Standing::Blocked if reading.state == "?" => blocked.push(format!(
                    "{} could not be read {failed_in_a_row} times in a row: {}",
                    label(&reading),
                    reading.verdict
                )),
                Standing::Blocked if reading.state == "CLOSED" => blocked.push(format!(
                    "{} is closed without being merged",
                    label(&reading)
                )),
                Standing::Blocked => blocked.push(format!(
                    "{} is blocked: {}",
                    label(&reading),
                    detail(&reading)
                )),
            }
        }
        if !blocked.is_empty() {
            bail!(
                "Not landing: {}. Waiting cannot clear that, and nothing was landed. Run `knit land check` for every gate, fix it, then run `knit land apply --wait` again.",
                blocked.join("; ")
            );
        }
        if waiting.is_empty() {
            crate::human!("Every review is ready; applying the inspected plan.");
            return Ok(());
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            bail!(
                "Timed out after {} waiting for {}. Nothing was landed; run the same command again to keep waiting, or `knit land check` to see every gate.",
                format_duration(timeout),
                waiting.join("; ")
            );
        }
        pause(interval.min(timeout - elapsed))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Gate;

    fn reading(state: &str, gates: Vec<Gate>) -> LandReadiness {
        let blocked = gates::headline(&gates).is_some();
        LandReadiness {
            repo_id: "api".into(),
            number: 7,
            state: state.into(),
            mergeable: "clean".into(),
            checks: "-".into(),
            review: "-".into(),
            verdict: gates::headline(&gates).unwrap_or_else(|| "ready".into()),
            blocked,
            upstream: false,
            gates,
        }
    }

    fn gate(kind: &str, state: GateState, actor: GateActor) -> Gate {
        gates::gate(kind, state, actor, format!("{kind} gate"))
    }

    #[test]
    fn durations_parse_in_seconds_or_units() {
        assert_eq!(parse_wait_timeout("600"), Ok(Duration::from_secs(600)));
        assert_eq!(parse_wait_timeout("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_wait_timeout("45m"), Ok(Duration::from_secs(2700)));
        assert_eq!(parse_wait_timeout("1h30m"), Ok(Duration::from_secs(5400)));
        assert_eq!(parse_wait_timeout("0"), Ok(Duration::ZERO));
        for bad in ["", "m", "10x", "1.5h", "10m5", "-1"] {
            assert!(parse_wait_timeout(bad).is_err(), "{bad}");
        }
        assert_eq!(format_duration(Duration::from_secs(3600)), "1h");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m30s");
        assert_eq!(format_duration(Duration::ZERO), "0s");
    }

    #[test]
    fn only_host_held_reviews_are_waited_on() {
        let running = reading(
            "OPEN",
            vec![gate("checks", GateState::Pending, GateActor::Host)],
        );
        assert!(standing(&running) == Standing::Waiting);
        let computing = reading(
            "OPEN",
            vec![gate("host", GateState::Unknown, GateActor::Host)],
        );
        assert!(standing(&computing) == Standing::Waiting);
        assert!(standing(&reading("OPEN", vec![])) == Standing::Ready);
        assert!(standing(&reading("MERGED", vec![])) == Standing::Ready);
    }

    #[test]
    fn anything_waiting_cannot_clear_stops_the_wait() {
        for (gates, why) in [
            (
                vec![gate("checks", GateState::Blocked, GateActor::You)],
                "failed check",
            ),
            (
                vec![gate("review", GateState::Pending, GateActor::Maintainers)],
                "approval",
            ),
            (
                vec![
                    gate("checks", GateState::Pending, GateActor::Host),
                    gate("conflict", GateState::Blocked, GateActor::You),
                ],
                "conflict alongside running checks",
            ),
            (
                vec![gate("host", GateState::Blocked, GateActor::Host)],
                "host rule",
            ),
        ] {
            assert!(
                standing(&reading("OPEN", gates)) == Standing::Blocked,
                "{why}"
            );
        }
        assert!(standing(&reading("CLOSED", vec![])) == Standing::Blocked);
        assert!(standing(&reading("?", vec![])) == Standing::Blocked);
    }

    #[test]
    fn a_failed_reading_is_waited_on_until_three_fail_in_a_row() {
        let unread = reading("?", vec![]);
        for failed_in_a_row in 1..FAILED_READINGS_TOLERATED {
            assert!(standing_while_waiting(&unread, failed_in_a_row) == Standing::Waiting);
        }
        assert!(standing_while_waiting(&unread, FAILED_READINGS_TOLERATED) == Standing::Blocked);
        let failing = reading(
            "OPEN",
            vec![gate("checks", GateState::Blocked, GateActor::You)],
        );
        assert!(standing_while_waiting(&failing, 0) == Standing::Blocked);
    }

    #[test]
    fn upstream_merges_are_not_waited_on() {
        let plan = serde_json::json!({"steps": [
            {"id": "a", "type": "merge_pr", "repoId": "api"},
            {"id": "b", "type": "merge_pr", "repoId": "lib", "mergedBy": "upstream"},
            {"id": "c", "type": "wait_checks", "repoId": "web"},
            {"id": "d", "type": "merge_pr", "repoId": "web"},
            {"id": "e", "type": "deploy", "repoId": "api"},
        ]});
        assert_eq!(watched_repos(&plan), ["api", "web"]);
    }
}
