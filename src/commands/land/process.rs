//! Runs landing commands with live output, bounded capture, and a hard timeout.
//!
//! Children have managed process groups; interactive commands acquire the
//! foreground terminal. On timeout we terminate the full descendant tree.

use anyhow::{Context, Result};
#[cfg(unix)]
use std::collections::BTreeMap;
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_COMMAND_TIMEOUT_SECONDS: u64 = 30 * 60;
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;
/// How much of a command's output a run file keeps; the rest is in its log.
pub(super) const RECORDED_OUTPUT_BYTES: usize = 64 * 1024;
const WAIT_INTERVAL: Duration = Duration::from_millis(50);
const TERMINATION_GRACE: Duration = Duration::from_secs(2);
const TRUNCATION_NOTICE: &[u8] = b"[... earlier output truncated by Knit ...]\n";
static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static EXECUTING: AtomicBool = AtomicBool::new(false);
static ACTIVE_CHILDREN: OnceLock<Mutex<BTreeSet<u32>>> = OnceLock::new();
static CANCELLATION_HANDLER: OnceLock<std::result::Result<(), String>> = OnceLock::new();

pub(super) struct StreamedCommandOutput {
    pub(super) status: ExitStatus,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) timed_out: bool,
    pub(super) cancelled: bool,
}

pub(super) fn begin_execution() -> Result<()> {
    ensure_cancellation_handler()?;
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    EXECUTING.store(true, Ordering::SeqCst);
    Ok(())
}

pub(super) fn cancellation_requested() -> bool {
    CANCEL_REQUESTED.load(Ordering::SeqCst)
}

pub(crate) fn ensure_cancellation_handler() -> Result<()> {
    let installed = CANCELLATION_HANDLER.get_or_init(|| {
        ctrlc::set_handler(|| {
            // Outside a landing run nothing waits for the cancellation flag,
            // so stop the registered children and exit as Ctrl-C would.
            if !EXECUTING.load(Ordering::SeqCst) {
                terminate_active_children(true);
                std::process::exit(130);
            }
            let force = CANCEL_REQUESTED.swap(true, Ordering::SeqCst);
            terminate_active_children(force);
        })
        .map_err(|error| error.to_string())
    });
    match installed {
        Ok(()) => Ok(()),
        Err(error) => anyhow::bail!("failed to install landing cancellation handler: {error}"),
    }
}

pub(super) fn run_streamed(
    command: &mut Command,
    timeout_seconds: Option<u64>,
) -> Result<StreamedCommandOutput> {
    run_with_output(command, timeout_seconds, false, false, &[], true, None)
}

/// [`run_streamed`] that also writes the complete stdout and stderr to `logs`.
pub(super) fn run_streamed_logged(
    command: &mut Command,
    timeout_seconds: Option<u64>,
    logs: [&Path; 2],
) -> Result<StreamedCommandOutput> {
    run_with_output(
        command,
        timeout_seconds,
        false,
        false,
        &[],
        true,
        Some(logs),
    )
}

/// The last `limit` bytes of `text`, marked as truncated when shortened.
pub(super) fn tail(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "{}{}",
        String::from_utf8_lossy(TRUNCATION_NOTICE),
        &text[start..]
    )
}

pub(super) fn run_streamed_redacted(
    command: &mut Command,
    timeout_seconds: Option<u64>,
    secrets: &[String],
    cleanup: bool,
) -> Result<StreamedCommandOutput> {
    run_with_output(
        command,
        timeout_seconds,
        false,
        false,
        secrets,
        !cleanup,
        None,
    )
}

pub(super) fn run_captured(
    command: &mut Command,
    timeout_seconds: Option<u64>,
) -> Result<StreamedCommandOutput> {
    run_with_output(command, timeout_seconds, true, false, &[], true, None)
}

pub(super) fn run_attached(
    command: &mut Command,
    timeout_seconds: Option<u64>,
) -> Result<StreamedCommandOutput> {
    run_with_output(command, timeout_seconds, false, true, &[], true, None)
}

fn run_with_output(
    command: &mut Command,
    timeout_seconds: Option<u64>,
    quiet: bool,
    attached: bool,
    secrets: &[String],
    respect_cancellation: bool,
    logs: Option<[&Path; 2]>,
) -> Result<StreamedCommandOutput> {
    ensure_cancellation_handler()?;
    let [stdout_log, stderr_log] = match logs {
        Some([stdout, stderr]) => [Some(private_file(stdout)?), Some(private_file(stderr)?)],
        None => [None, None],
    };
    if respect_cancellation && cancellation_requested() {
        anyhow::bail!("landing cancelled before spawning command");
    }
    let timeout_seconds = timeout_seconds.unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECONDS);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let stdout_to_stderr = crate::output::human_lines_to_stderr();
    super::ownership::spawning()?;
    let spawned = command
        .stdin(if attached {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .stdout(if attached && stdout_to_stderr {
            Stdio::from(io::stderr())
        } else if attached {
            Stdio::inherit()
        } else {
            Stdio::piped()
        })
        .stderr(if attached {
            Stdio::inherit()
        } else {
            Stdio::piped()
        })
        .spawn()
        .context("failed to spawn command");
    // A failed write leaves the record mid-spawn, which only keeps a crash's
    // locks held.
    let _ = super::ownership::spawned(spawned.as_ref().ok().map(Child::id));
    let mut child = spawned?;
    #[cfg(unix)]
    let _foreground = if attached {
        match ForegroundTerminal::attach(child.id()) {
            Ok(guard) => Some(guard),
            Err(error) => {
                force_terminate_process_tree(&mut child);
                return Err(error);
            }
        }
    } else {
        None
    };
    let active_child = ActiveChild::register(child.id());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_secrets = secrets.to_vec();
    let stderr_secrets = secrets.to_vec();
    let stdout_reader = stdout.map(|stdout| {
        thread::spawn(move || {
            if quiet {
                tee_redacted(stdout, io::sink(), stdout_log, &stdout_secrets)
            } else if stdout_to_stderr {
                tee_redacted(stdout, io::stderr(), stdout_log, &stdout_secrets)
            } else {
                tee_redacted(stdout, io::stdout(), stdout_log, &stdout_secrets)
            }
        })
    });
    let stderr_reader = stderr.map(|stderr| {
        thread::spawn(move || {
            // Capture adapters return private JSON on stdout; their diagnostic
            // stderr is still live so a long capture operation is observable.
            tee_redacted(stderr, io::stderr(), stderr_log, &stderr_secrets)
        })
    });

    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(error) => {
                force_terminate_process_tree(&mut child);
                break Err(error).context("failed to poll command");
            }
        }
        if started.elapsed() >= Duration::from_secs(timeout_seconds) {
            timed_out = true;
            if let Err(error) = terminate_process_tree(&mut child) {
                force_terminate_process_tree(&mut child);
                break Err(error);
            }
            break child.wait().context("failed to reap timed-out command");
        }
        thread::sleep(WAIT_INTERVAL);
    };

    // Descendants must quiesce even when a shell exits after launching
    // background children. The private group is never reused.
    #[cfg(unix)]
    {
        let group = -(child.id() as i32);
        unsafe {
            libc::kill(group, libc::SIGTERM);
        }
        let until = Instant::now() + TERMINATION_GRACE;
        while unsafe { libc::kill(group, 0) } == 0 && Instant::now() < until {
            thread::sleep(WAIT_INTERVAL);
        }
        unsafe {
            libc::kill(group, libc::SIGKILL);
        }
        let _ = super::ownership::quiesced(child.id());
    }

    // Always drain and join both readers, including after a wait failure, so a
    // subprocess can never be left blocked on a full pipe.
    let cancelled = respect_cancellation && cancellation_requested();
    drop(active_child);
    let stdout = stdout_reader.map(|r| join_reader(r, "stdout")).transpose();
    let stderr = stderr_reader.map(|r| join_reader(r, "stderr")).transpose();
    Ok(StreamedCommandOutput {
        status: status?,
        stdout: stdout?.unwrap_or_default(),
        stderr: stderr?.unwrap_or_default(),
        timed_out,
        cancelled,
    })
}

// Give attached commands their own foreground group. This preserves real job
// control while allowing descendant cleanup without signalling Knit itself.
#[cfg(unix)]
struct ForegroundTerminal {
    previous: libc::pid_t,
}
#[cfg(unix)]
impl ForegroundTerminal {
    fn set(group: libc::pid_t) -> Result<()> {
        // SAFETY: terminal operations use stdin's descriptor and an OS group ID.
        // SIGTTOU must be suppressed while the parent restores the foreground.
        unsafe {
            let prior = libc::signal(libc::SIGTTOU, libc::SIG_IGN);
            let result = libc::tcsetpgrp(libc::STDIN_FILENO, group);
            let error = std::io::Error::last_os_error();
            libc::signal(libc::SIGTTOU, prior);
            if result < 0 {
                return Err(error).context("cannot attach command to foreground terminal");
            }
        }
        Ok(())
    }
    fn attach(pid: u32) -> Result<Self> {
        let previous = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
        if previous < 0 {
            return Err(std::io::Error::last_os_error()).context("no controlling terminal");
        }
        Self::set(pid as libc::pid_t)?;
        // A fast reader may have received SIGTTIN before the foreground handoff.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGCONT);
        }
        Ok(Self { previous })
    }
}
#[cfg(unix)]
impl Drop for ForegroundTerminal {
    fn drop(&mut self) {
        let _ = Self::set(self.previous);
    }
}

pub(crate) struct ActiveChild {
    pid: u32,
}

impl ActiveChild {
    pub(crate) fn register(pid: u32) -> Self {
        active_children()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(pid);
        Self { pid }
    }
}

impl Drop for ActiveChild {
    fn drop(&mut self) {
        active_children()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.pid);
    }
}

fn active_children() -> &'static Mutex<BTreeSet<u32>> {
    ACTIVE_CHILDREN.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn terminate_active_children(force: bool) {
    let roots = active_children()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .copied()
        .collect::<Vec<_>>();
    for root in roots {
        #[cfg(unix)]
        signal_unix_tree(root, &unix_descendants(root), force);
        #[cfg(windows)]
        terminate_windows_tree(root, force);
    }
}

fn join_reader(
    reader: thread::JoinHandle<io::Result<String>>,
    stream_name: &str,
) -> Result<String> {
    reader
        .join()
        .map_err(|_| anyhow::anyhow!("{stream_name} reader thread panicked"))?
        .with_context(|| format!("failed to read command {stream_name}"))
}

fn private_file(path: &Path) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .with_context(|| format!("failed to create command log {}", path.display()))
}

fn tee_and_capture<R: Read, W: Write>(
    mut reader: R,
    mut live: W,
    mut log: Option<std::fs::File>,
) -> io::Result<String> {
    let mut capture = BoundedCapture::new(MAX_CAPTURE_BYTES);
    let mut buffer = [0_u8; 8192];
    let mut live_open = true;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        capture.push(chunk);
        // A full disk loses the rest of the log, never the command's output.
        if log
            .as_mut()
            .is_some_and(|file| file.write_all(chunk).is_err())
        {
            log = None;
        }
        if live_open && live.write_all(chunk).and_then(|_| live.flush()).is_err() {
            // A closed UI/terminal stream must not stop us draining the child
            // pipe; doing so could deadlock a verbose deployment.
            live_open = false;
        }
    }
    Ok(capture.into_string())
}

// Hold only suffixes that could be the start of a secret. This handles tokens
// split across pipe reads without delaying ordinary output until a newline.
fn tee_redacted<R: Read, W: Write>(
    reader: R,
    live: W,
    log: Option<std::fs::File>,
    secrets: &[String],
) -> io::Result<String> {
    if secrets.is_empty() {
        return tee_and_capture(reader, live, log);
    }
    let reader = RedactedReader {
        reader,
        secrets,
        pending: Vec::new(),
        ready: VecDeque::new(),
        eof: false,
    };
    tee_and_capture(reader, live, log)
}

struct RedactedReader<'a, R> {
    reader: R,
    secrets: &'a [String],
    pending: Vec<u8>,
    ready: VecDeque<u8>,
    eof: bool,
}

impl<R: Read> Read for RedactedReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.ready.is_empty() {
            if !self.eof {
                let mut chunk = [0; 8192];
                let n = self.reader.read(&mut chunk)?;
                self.eof = n == 0;
                self.pending.extend_from_slice(&chunk[..n]);
            }
            let mut consumed = 0;
            while consumed < self.pending.len() {
                let rest = &self.pending[consumed..];
                if let Some(secret) = self
                    .secrets
                    .iter()
                    .find(|s| !s.is_empty() && rest.starts_with(s.as_bytes()))
                {
                    self.ready.extend(b"[REDACTED]");
                    consumed += secret.len();
                } else if !self.eof && self.secrets.iter().any(|s| s.as_bytes().starts_with(rest)) {
                    break;
                } else {
                    self.ready.push_back(rest[0]);
                    consumed += 1;
                }
            }
            self.pending.drain(..consumed);
            if self.eof && self.ready.is_empty() {
                return Ok(0);
            }
        }
        let n = out.len().min(self.ready.len());
        for byte in &mut out[..n] {
            *byte = self.ready.pop_front().unwrap();
        }
        Ok(n)
    }
}

struct BoundedCapture {
    bytes: VecDeque<u8>,
    limit: usize,
    truncated: bool,
}

impl BoundedCapture {
    fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= self.limit {
            self.bytes.clear();
            self.bytes.extend(
                chunk[chunk.len().saturating_sub(self.limit)..]
                    .iter()
                    .copied(),
            );
            self.truncated = true;
            return;
        }
        let excess = self
            .bytes
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(self.limit);
        if excess > 0 {
            self.bytes.drain(..excess);
            self.truncated = true;
        }
        self.bytes.extend(chunk.iter().copied());
    }

    fn into_string(self) -> String {
        let mut bytes = Vec::with_capacity(
            self.bytes.len()
                + if self.truncated {
                    TRUNCATION_NOTICE.len()
                } else {
                    0
                },
        );
        if self.truncated {
            bytes.extend_from_slice(TRUNCATION_NOTICE);
        }
        bytes.extend(self.bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

pub(crate) fn terminate_process_tree(child: &mut Child) -> Result<()> {
    #[cfg(unix)]
    let descendants = unix_descendants(child.id());
    #[cfg(unix)]
    signal_unix_tree(child.id(), &descendants, false);
    #[cfg(windows)]
    terminate_windows_tree(child.id(), false);

    let deadline = Instant::now() + TERMINATION_GRACE;
    while Instant::now() < deadline {
        let child_exited = child
            .try_wait()
            .context("failed to poll command during termination")?
            .is_some();
        #[cfg(unix)]
        let descendants_exited = descendants.iter().all(|pid| !unix_process_is_running(*pid));
        #[cfg(windows)]
        let descendants_exited = child_exited;
        if child_exited && descendants_exited {
            return Ok(());
        }
        thread::sleep(WAIT_INTERVAL);
    }

    #[cfg(unix)]
    {
        let mut remaining = descendants;
        remaining.extend(unix_descendants(child.id()));
        remaining.sort_unstable();
        remaining.dedup();
        signal_unix_tree(child.id(), &remaining, true);
    }
    #[cfg(windows)]
    terminate_windows_tree(child.id(), true);
    Ok(())
}

fn force_terminate_process_tree(child: &mut Child) {
    #[cfg(unix)]
    signal_unix_tree(child.id(), &unix_descendants(child.id()), true);
    #[cfg(windows)]
    terminate_windows_tree(child.id(), true);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn signal_unix_tree(root: u32, descendants: &[u32], force: bool) {
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    for &pid in descendants.iter().rev().chain(std::iter::once(&root)) {
        // SAFETY: kill does not dereference memory; every pid came from the OS
        // process table (or the Child handle), and failures are harmless races
        // with processes that already exited.
        unsafe {
            libc::kill(pid as i32, signal);
        }
    }
}

#[cfg(unix)]
fn unix_process_is_running(pid: u32) -> bool {
    // SAFETY: signal 0 only asks the kernel to check whether this pid exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(unix)]
fn unix_descendants(root: u32) -> Vec<u32> {
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,ppid="])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let mut children = BTreeMap::<u32, Vec<u32>>::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(parent)) = (fields.next(), fields.next()) else {
            continue;
        };
        let (Ok(pid), Ok(parent)) = (pid.parse::<u32>(), parent.parse::<u32>()) else {
            continue;
        };
        children.entry(parent).or_default().push(pid);
    }
    let mut descendants = Vec::new();
    let mut pending = vec![root];
    while let Some(parent) = pending.pop() {
        if let Some(direct) = children.get(&parent) {
            for &pid in direct {
                descendants.push(pid);
                pending.push(pid);
            }
        }
    }
    descendants
}

#[cfg(windows)]
fn terminate_windows_tree(root: u32, force: bool) {
    let mut command = Command::new("taskkill");
    command.args(["/PID", &root.to_string(), "/T"]);
    if force {
        command.arg("/F");
    }
    let _ = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    #[test]
    fn streaming_redaction_handles_tokens_split_between_reads() {
        struct Chunks(std::collections::VecDeque<Vec<u8>>);
        impl std::io::Read for Chunks {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let Some(chunk) = self.0.pop_front() else {
                    return Ok(0);
                };
                out[..chunk.len()].copy_from_slice(&chunk);
                Ok(chunk.len())
            }
        }
        let mut live = Vec::new();
        let input = Chunks([b"before tok".to_vec(), b"en-value after\n".to_vec()].into());
        let captured =
            super::tee_redacted(input, &mut live, None, &["token-value".into()]).unwrap();
        assert_eq!(captured, "before [REDACTED] after\n");
        assert_eq!(live, captured.as_bytes());
    }
    use super::*;

    #[test]
    fn bounded_capture_keeps_only_the_tail() {
        let mut capture = BoundedCapture::new(5);
        capture.push(b"abc");
        capture.push(b"defgh");
        let output = capture.into_string();
        assert!(output.starts_with(String::from_utf8_lossy(TRUNCATION_NOTICE).as_ref()));
        assert!(output.ends_with("defgh"));
        assert!(!output.ends_with("abcdefgh"));
    }

    #[cfg(unix)]
    #[test]
    fn streamed_command_times_out_and_is_reaped() {
        let pid_file = std::env::temp_dir().join(format!(
            "knit-timeout-child-{}-{:?}.pid",
            std::process::id(),
            thread::current().id()
        ));
        let started = Instant::now();
        let mut command = Command::new("sh");
        // Waiting for this child preserves its termination status. A bare
        // `wait` may return zero once all children have exited on Linux shells.
        command
            .args([
                "-c",
                "printf ready; sleep 20 & child_pid=$!; echo \"$child_pid\" > \"$KNIT_TEST_PID_FILE\"; wait \"$child_pid\"",
            ])
            .env("KNIT_TEST_PID_FILE", &pid_file);
        let output = run_streamed(&mut command, Some(1)).unwrap();
        assert!(output.timed_out);
        assert!(!output.status.success());
        assert_eq!(output.stdout, "ready");
        assert!(started.elapsed() < Duration::from_secs(5));
        let descendant_pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let descendants_deadline = Instant::now() + Duration::from_secs(2);
        while unix_process_is_running(descendant_pid) && Instant::now() < descendants_deadline {
            thread::sleep(WAIT_INTERVAL);
        }
        assert!(!unix_process_is_running(descendant_pid));
        let _ = std::fs::remove_file(pid_file);
    }

    #[cfg(unix)]
    #[test]
    fn a_background_child_holding_stdout_does_not_outlive_the_command() {
        let started = Instant::now();
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & echo x"]);
        let output = run_streamed(&mut command, Some(1)).unwrap();
        assert_eq!(output.stdout, "x\n");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn tee_keeps_capturing_after_the_live_writer_closes() {
        struct ClosedWriter;
        impl Write for ClosedWriter {
            fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = tee_and_capture(&b"complete output"[..], ClosedWriter, None).unwrap();
        assert_eq!(output, "complete output");
    }
}
