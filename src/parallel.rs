//! Bounded parallelism for Knit's per-repo fan-out commands.
//!
//! `knit push` and `knit publish create` used to spawn one thread per repo.
//! That is fine for a five-repo bundle and hostile for a hundred-repo one:
//! a hundred simultaneous `git push` processes and a hundred simultaneous
//! forge API writes are how a workspace turns into a rate-limited, swap-bound
//! stall. Work is handed to a small pool instead, and the pool size is a
//! deliberate, overridable number rather than "however many repos exist".
//!
//! Git pushes and forge writes get separate limits because they fail
//! differently: git pushes are bound by network and CPU, forge writes by the
//! host's rate limiter.

use anyhow::{anyhow, bail, Result};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

/// Concurrent `git push` processes, unless `KNIT_GIT_JOBS` says otherwise.
pub const DEFAULT_GIT_JOBS: usize = 8;
/// Concurrent forge writes (PR creation and friends), unless
/// `KNIT_FORGE_JOBS` says otherwise. Lower than the git limit because code
/// hosts rate-limit writes far more aggressively than a git remote does.
pub const DEFAULT_FORGE_JOBS: usize = 4;

pub fn git_jobs() -> Result<usize> {
    Ok(env_number("KNIT_GIT_JOBS", DEFAULT_GIT_JOBS as u64, false)? as usize)
}

pub fn forge_jobs() -> Result<usize> {
    Ok(env_number("KNIT_FORGE_JOBS", DEFAULT_FORGE_JOBS as u64, false)? as usize)
}

/// Concurrent local git work and hooks, unless `KNIT_LOCAL_JOBS` says
/// otherwise: the machine's available parallelism, at most 8.
pub fn local_jobs() -> Result<usize> {
    let default = std::thread::available_parallelism()
        .map(|cores| cores.get())
        .unwrap_or(1)
        .min(8);
    Ok(env_number("KNIT_LOCAL_JOBS", default as u64, false)? as usize)
}

/// Read a numeric tuning knob from the environment. An unset or empty value
/// takes the default; anything that is not a whole number — or a zero where
/// zero is meaningless — is an error rather than a silently ignored setting.
pub(crate) fn env_number(name: &str, default: u64, allow_zero: bool) -> Result<u64> {
    let Some(raw) = std::env::var_os(name) else {
        return Ok(default);
    };
    let raw = raw.to_string_lossy().trim().to_string();
    if raw.is_empty() {
        return Ok(default);
    }
    match raw.parse::<u64>() {
        Ok(0) if !allow_zero => {
            bail!("{name} must be a positive whole number, got `{raw}`.")
        }
        Ok(value) => Ok(value),
        Err(_) => bail!(
            "{name} must be a{} whole number, got `{raw}`.",
            if allow_zero { "" } else { " positive" }
        ),
    }
}

/// Run `run` over every job on at most `limit` threads, inside the caller's
/// [`std::thread::scope`]. Prefer [`fan_out`], which also collects results,
/// streams them and survives a panicking job.
pub fn spawn_bounded<'scope, 'env, T, F>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    jobs: &'env [T],
    limit: usize,
    run: F,
) where
    T: Sync + 'env,
    F: Fn(&'env T) + Send + Sync + 'env,
{
    if jobs.is_empty() {
        return;
    }
    let workers = limit.clamp(1, jobs.len());
    let next = Arc::new(AtomicUsize::new(0));
    let run = Arc::new(run);
    for _ in 0..workers {
        let next = Arc::clone(&next);
        let run = Arc::clone(&run);
        scope.spawn(move || loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(job) = jobs.get(index) else {
                return;
            };
            run(job);
        });
    }
}

enum Event {
    Note(usize, String),
    Done(usize),
}

/// Run `run` over every job on at most `limit` threads and return one result
/// per job, in input order.
///
/// `on_done` runs on the calling thread as each job finishes, in completion
/// order, so a command can print each repository's line as soon as it is
/// known. Workers print nothing: retry notes they raise through
/// [`crate::retry::note`] are printed by the calling thread too, prefixed
/// with `label(job)`. A job that
/// panics becomes an error naming `label(job)`; the other jobs still run.
/// A single job runs on the calling thread.
pub fn fan_out<J, R>(
    jobs: &[J],
    limit: usize,
    label: impl Fn(&J) -> String,
    run: impl Fn(&J) -> Result<R> + Sync,
    mut on_done: impl FnMut(&J, &Result<R>),
) -> Vec<Result<R>>
where
    J: Sync,
    R: Send,
{
    if jobs.is_empty() {
        return Vec::new();
    }
    if let [job] = jobs {
        let name = label(job);
        let _notes = crate::retry::stream_notes_to(move |line| {
            crate::human!("{}: {line}", crate::output::repo(&name));
        });
        let result = guarded(&run, job, &label);
        on_done(job, &result);
        return vec![result];
    }
    let slots: Mutex<Vec<Option<std::thread::Result<Result<R>>>>> =
        Mutex::new(jobs.iter().map(|_| None).collect());
    let mut done: Vec<Option<Result<R>>> = jobs.iter().map(|_| None).collect();
    let (sender, receiver) = mpsc::channel::<Event>();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..limit.clamp(1, jobs.len()) {
            let sender = sender.clone();
            let (next, run, slots) = (&next, &run, &slots);
            scope.spawn(move || {
                let current = Arc::new(AtomicUsize::new(0));
                let (notes, noting) = (sender.clone(), Arc::clone(&current));
                let _notes = crate::retry::stream_notes_to(move |line| {
                    let _ = notes.send(Event::Note(noting.load(Ordering::Relaxed), line));
                });
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else {
                        return;
                    };
                    current.store(index, Ordering::Relaxed);
                    let outcome = panic::catch_unwind(AssertUnwindSafe(|| run(job)));
                    slots.lock().unwrap_or_else(|error| error.into_inner())[index] = Some(outcome);
                    if sender.send(Event::Done(index)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(sender);
        for event in receiver {
            match event {
                Event::Note(index, line) => {
                    crate::human!("{}: {line}", crate::output::repo(label(&jobs[index])));
                }
                Event::Done(index) => {
                    let outcome =
                        slots.lock().unwrap_or_else(|error| error.into_inner())[index].take();
                    let result = settle(outcome, &jobs[index], &label);
                    on_done(&jobs[index], &result);
                    done[index] = Some(result);
                }
            }
        }
    });
    done.into_iter()
        .zip(jobs)
        .map(|(result, job)| {
            result.unwrap_or_else(|| {
                Err(anyhow!(
                    "{}: the worker stopped before this ran",
                    label(job)
                ))
            })
        })
        .collect()
}

fn guarded<J, R>(
    run: &impl Fn(&J) -> Result<R>,
    job: &J,
    label: &impl Fn(&J) -> String,
) -> Result<R> {
    settle(
        Some(panic::catch_unwind(AssertUnwindSafe(|| run(job)))),
        job,
        label,
    )
}

fn settle<J, R>(
    outcome: Option<std::thread::Result<Result<R>>>,
    job: &J,
    label: &impl Fn(&J) -> String,
) -> Result<R> {
    match outcome {
        Some(Ok(result)) => result,
        Some(Err(payload)) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|text| text.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            Err(anyhow!(
                "{}: internal error ({message}); the other repositories were not affected",
                label(job)
            ))
        }
        None => Err(anyhow!(
            "{}: the worker stopped before this ran",
            label(job)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI64};
    use std::sync::Barrier;

    #[test]
    fn env_number_reads_defaults_and_rejects_nonsense() {
        assert_eq!(env_number("KNIT_TEST_UNSET_LIMIT", 8, false).unwrap(), 8);
        // Values are validated, not silently ignored: a typo in a tuning knob
        // must not quietly run with the default.
        std::env::set_var("KNIT_TEST_LIMIT", "zero");
        assert!(env_number("KNIT_TEST_LIMIT", 8, false).is_err());
        std::env::set_var("KNIT_TEST_LIMIT", "0");
        assert!(env_number("KNIT_TEST_LIMIT", 8, false).is_err());
        assert_eq!(env_number("KNIT_TEST_LIMIT", 8, true).unwrap(), 0);
        std::env::set_var("KNIT_TEST_LIMIT", "3");
        assert_eq!(env_number("KNIT_TEST_LIMIT", 8, false).unwrap(), 3);
        std::env::remove_var("KNIT_TEST_LIMIT");
    }

    #[test]
    fn bounded_pool_runs_every_job_without_exceeding_the_limit() {
        let jobs: Vec<usize> = (0..50).collect();
        let done = AtomicUsize::new(0);
        let live = AtomicI64::new(0);
        let peak = AtomicI64::new(0);
        std::thread::scope(|scope| {
            spawn_bounded(scope, &jobs, 4, |_job| {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(2));
                done.fetch_add(1, Ordering::SeqCst);
                live.fetch_sub(1, Ordering::SeqCst);
            });
        });
        assert_eq!(done.load(Ordering::SeqCst), 50);
        assert!(peak.load(Ordering::SeqCst) <= 4, "{peak:?}");
    }

    #[test]
    fn fan_out_returns_input_order_and_streams_in_completion_order() {
        let jobs = vec![0usize, 1];
        let second_done = AtomicBool::new(false);
        let mut finished = Vec::new();
        let results = fan_out(
            &jobs,
            2,
            |job| format!("job {job}"),
            |&job| {
                if job == 0 {
                    while !second_done.load(Ordering::SeqCst) {
                        std::thread::yield_now();
                    }
                }
                Ok(job * 10)
            },
            |&job, _| {
                finished.push(job);
                if job == 1 {
                    second_done.store(true, Ordering::SeqCst);
                }
            },
        );
        assert_eq!(finished, vec![1, 0]);
        let values: Vec<usize> = results.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(values, vec![0, 10]);
    }

    #[test]
    fn fan_out_never_runs_more_than_the_limit_at_once() {
        let jobs: Vec<usize> = (0..9).collect();
        let barrier = Barrier::new(3);
        let live = AtomicI64::new(0);
        let peak = AtomicI64::new(0);
        let results = fan_out(
            &jobs,
            3,
            |job| job.to_string(),
            |_| {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                barrier.wait();
                live.fetch_sub(1, Ordering::SeqCst);
                barrier.wait();
                Ok(())
            },
            |_, _| {},
        );
        assert!(results.iter().all(Result::is_ok));
        assert_eq!(peak.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn fan_out_turns_a_panic_into_an_error_for_that_job_only() {
        let jobs = vec!["alpha", "beta", "gamma"];
        let results = fan_out(
            &jobs,
            3,
            |job| job.to_string(),
            |&job| {
                if job == "beta" {
                    panic!("boom");
                }
                Ok(job.len())
            },
            |_, _| {},
        );
        assert_eq!(results[0].as_ref().unwrap(), &5);
        let error = format!("{:#}", results[1].as_ref().unwrap_err());
        assert!(error.starts_with("beta: internal error (boom)"), "{error}");
        assert_eq!(results[2].as_ref().unwrap(), &5);
    }

    #[test]
    fn fan_out_reports_on_the_calling_thread() {
        let caller = std::thread::current().id();
        let jobs: Vec<usize> = (0..6).collect();
        let mut calls = 0;
        let workers = Mutex::new(Vec::new());
        fan_out(
            &jobs,
            4,
            |job| job.to_string(),
            |_| {
                workers.lock().unwrap().push(std::thread::current().id());
                Ok(())
            },
            |_, _| {
                assert_eq!(std::thread::current().id(), caller);
                calls += 1;
            },
        );
        assert_eq!(calls, 6);
        assert!(!workers.lock().unwrap().contains(&caller));
    }

    #[test]
    fn fan_out_runs_a_single_job_on_the_calling_thread() {
        let caller = std::thread::current().id();
        let results = fan_out(
            &[()],
            4,
            |_| "only".to_string(),
            |_| Ok(std::thread::current().id()),
            |_, _| {},
        );
        assert_eq!(results[0].as_ref().unwrap(), &caller);
    }

    #[test]
    fn bounded_pool_tolerates_no_jobs() {
        let jobs: Vec<usize> = Vec::new();
        std::thread::scope(|scope| {
            spawn_bounded(scope, &jobs, 4, |_job| unreachable!());
        });
    }
}
