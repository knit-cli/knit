use std::env;
use std::fmt::{self, Display};
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

// `lib.rs` declares this module first with `#[macro_use]`, so these replace the
// standard print macros crate-wide; those panic once a pipe's reader is gone.
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::output::write_stream($crate::output::Stream::Out, format_args!($($arg)*), false)
    };
}

macro_rules! println {
    () => {
        $crate::output::write_stream($crate::output::Stream::Out, format_args!(""), true)
    };
    ($($arg:tt)*) => {
        $crate::output::write_stream($crate::output::Stream::Out, format_args!($($arg)*), true)
    };
}

macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::output::write_stream($crate::output::Stream::Err, format_args!($($arg)*), false)
    };
}

macro_rules! eprintln {
    () => {
        $crate::output::write_stream($crate::output::Stream::Err, format_args!(""), true)
    };
    ($($arg:tt)*) => {
        $crate::output::write_stream($crate::output::Stream::Err, format_args!($($arg)*), true)
    };
}

/// Print a human progress/status line: stdout normally, stderr when a `--json`
/// command has claimed stdout for its machine-readable document.
#[macro_export]
macro_rules! human {
    ($($arg:tt)*) => {
        $crate::output::write_stream($crate::output::human_stream(), format_args!($($arg)*), true)
    };
}

#[derive(Clone, Copy)]
pub enum Stream {
    Out,
    Err,
}

static HUMAN_LINES_TO_STDERR: AtomicBool = AtomicBool::new(false);
static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);
static STDERR_CLOSED: AtomicBool = AtomicBool::new(false);

pub fn route_human_lines_to_stderr() {
    HUMAN_LINES_TO_STDERR.store(true, Ordering::Relaxed);
}

pub fn human_lines_to_stderr() -> bool {
    HUMAN_LINES_TO_STDERR.load(Ordering::Relaxed)
}

pub fn human_stream() -> Stream {
    if human_lines_to_stderr() {
        Stream::Err
    } else {
        Stream::Out
    }
}

/// Write one message; once the stream's reader is gone, output to it is dropped.
// SIGPIPE stays ignored: dying at a progress line could stop a multi-repo
// commit, land or merge before its ledger write, rollback or lock release.
#[cfg(not(test))]
pub fn write_stream(stream: Stream, args: fmt::Arguments<'_>, newline: bool) {
    if closed(stream).load(Ordering::Relaxed) {
        return;
    }
    let result = match stream {
        Stream::Out => write_message(io::stdout().lock(), args, newline),
        Stream::Err => write_message(io::stderr().lock(), args, newline),
    };
    settle(stream, result);
}

// The test harness only captures output written by the standard macros.
#[cfg(test)]
pub fn write_stream(stream: Stream, args: fmt::Arguments<'_>, newline: bool) {
    match (stream, newline) {
        (Stream::Out, false) => std::print!("{args}"),
        (Stream::Out, true) => std::println!("{args}"),
        (Stream::Err, false) => std::eprint!("{args}"),
        (Stream::Err, true) => std::eprintln!("{args}"),
    }
}

/// Flush a prompt written with `print!` or `eprint!` before reading the answer.
pub fn flush(stream: Stream) {
    if closed(stream).load(Ordering::Relaxed) {
        return;
    }
    let result = match stream {
        Stream::Out => io::stdout().flush(),
        Stream::Err => io::stderr().flush(),
    };
    settle(stream, result);
}

#[cfg(not(test))]
fn write_message(mut out: impl Write, args: fmt::Arguments<'_>, newline: bool) -> io::Result<()> {
    out.write_fmt(args)?;
    if newline {
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn closed(stream: Stream) -> &'static AtomicBool {
    match stream {
        Stream::Out => &STDOUT_CLOSED,
        Stream::Err => &STDERR_CLOSED,
    }
}

// Windows reports a closed pipe as ERROR_NO_DATA, which std also maps to BrokenPipe.
fn settle(stream: Stream, result: io::Result<()>) {
    match result {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            closed(stream).store(true, Ordering::Relaxed);
        }
        Err(error) => {
            let name = match stream {
                Stream::Out => "stdout",
                Stream::Err => "stderr",
            };
            panic!("failed printing to {name}: {error}")
        }
    }
}

#[derive(Clone, Copy)]
enum Style {
    Bold,
    Dim,
    Green,
    Yellow,
    RedBold,
    CyanBold,
    BlueBold,
    Magenta,
}

pub fn heading(text: impl Display) -> String {
    paint(text, Style::Bold)
}

pub fn muted(text: impl Display) -> String {
    paint(text, Style::Dim)
}

/// Progress tail for streamed multi-repo output: ` (done/total)` in muted
/// style, or nothing when a single repo is reported and a count adds no
/// information.
pub fn progress(done: usize, total: usize) -> String {
    if total <= 1 {
        String::new()
    } else {
        muted(format!(" ({done}/{total})"))
    }
}

pub fn path(text: impl Display) -> String {
    paint(text, Style::Dim)
}

pub fn repo(text: impl Display) -> String {
    paint(text, Style::CyanBold)
}

pub fn repo_field(text: &str, width: usize) -> String {
    repo(format!("{text:<width$}"))
}

pub fn header_field(text: &str, width: usize) -> String {
    heading(format!("{text:<width$}"))
}

pub fn path_field(text: &str, width: usize) -> String {
    path(format!("{text:<width$}"))
}

pub fn branch(text: impl Display) -> String {
    paint(text, Style::BlueBold)
}

pub fn branch_field(text: &str, width: usize) -> String {
    branch(format!("{text:<width$}"))
}

pub fn node(text: impl Display) -> String {
    paint(text, Style::Magenta)
}

pub fn sha(text: impl Display) -> String {
    paint(text, Style::Yellow)
}

pub fn ok(text: impl Display) -> String {
    paint(text, Style::Green)
}

pub fn warn(text: impl Display) -> String {
    paint(text, Style::Yellow)
}

pub fn danger(text: impl Display) -> String {
    paint(text, Style::RedBold)
}

pub fn status(text: &str) -> String {
    if text.contains("rewound") || text.contains("diverged") {
        danger(text)
    } else if text.starts_with("clean") {
        ok(text)
    } else {
        warn(text)
    }
}

pub fn movement(text: &str) -> String {
    match text {
        "advanced" | "added" | "committed" | "created" | "fetched" | "pushed" | "resolved"
        | "staged" => ok(text),
        "rewound" | "diverged" | "dropped" | "removed" => danger(text),
        _ => warn(text),
    }
}

fn paint(text: impl Display, style: Style) -> String {
    let text = text.to_string();
    if !should_color() {
        return text;
    }

    format!("{}{}{}", code(style), text, "\x1b[0m")
}

pub fn should_color() -> bool {
    if env::var_os("NO_COLOR").is_some() {
        return false;
    }

    match env::var("KNIT_COLOR").as_deref() {
        Ok("always") => return true,
        Ok("never") => return false,
        _ => {}
    }

    if env::var("CLICOLOR_FORCE")
        .map(|value| value != "0")
        .unwrap_or(false)
    {
        return true;
    }

    std::io::stdout().is_terminal() && env::var("TERM").map(|term| term != "dumb").unwrap_or(true)
}

fn code(style: Style) -> &'static str {
    match style {
        Style::Bold => "\x1b[1m",
        Style::Dim => "\x1b[2m",
        Style::Green => "\x1b[32m",
        Style::Yellow => "\x1b[33m",
        Style::RedBold => "\x1b[1;31m",
        Style::CyanBold => "\x1b[1;36m",
        Style::BlueBold => "\x1b[1;34m",
        Style::Magenta => "\x1b[35m",
    }
}

#[cfg(test)]
mod tests {
    use super::progress;

    #[test]
    #[should_panic(expected = "failed printing to stdout: write refused")]
    fn a_real_stdout_failure_remains_visible() {
        super::settle(
            super::Stream::Out,
            Err(std::io::Error::other("write refused")),
        );
    }

    #[test]
    fn progress_tail_is_empty_for_a_single_repo_and_counts_otherwise() {
        std::env::set_var("NO_COLOR", "1");
        assert_eq!(progress(1, 1), "");
        assert_eq!(progress(1, 0), "");
        assert_eq!(progress(1, 3), " (1/3)");
        assert_eq!(progress(3, 3), " (3/3)");
    }
}
