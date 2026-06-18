//! Logging & telemetry subsystem (Agent Alpha).
//!
//! Four isolated channels:
//!   * console      — ANSI-colored milestones on the active terminal
//!   * messages     — append-only sink for the sequential queue
//!   * group logs   — one file per parallel folder group
//!   * kmsg         — critical telemetry into the kernel ring buffer
//!
//! Every channel degrades gracefully: if `/var/log` is not yet writable, the
//! console channel still works, and a failed `/dev/kmsg` open is non-fatal.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::sys;

pub const LOG_DIR: &str = "/var/log/kinit";
pub const MESSAGES: &str = "/var/log/kinit/messages";

/// Console status token. The discriminant drives both the glyph and the color.
#[derive(Copy, Clone)]
pub enum Status {
    Ok,
    Fail,
    Info,
    Warn,
}

impl Status {
    fn token(self) -> &'static str {
        // Fixed 6-cell field so the columns line up regardless of state.
        match self {
            Status::Ok => "\x1b[1;32m  OK  \x1b[0m",
            Status::Fail => "\x1b[1;31m FAIL \x1b[0m",
            Status::Info => "\x1b[1;36m INFO \x1b[0m",
            Status::Warn => "\x1b[1;33m WARN \x1b[0m",
        }
    }
}

/// Kernel-ring-buffer severity levels (the low 3 bits of the syslog priority).
#[derive(Copy, Clone)]
#[repr(u8)]
#[allow(dead_code)] // full severity ladder kept for completeness
pub enum KLevel {
    Emerg = 0,
    Alert = 1,
    Crit = 2,
    Err = 3,
    Warning = 4,
    Notice = 5,
}

/// Lazily-opened handle on the active console. We prefer `/dev/console`
/// (the kernel's notion of "the" console) and fall back to stderr.
static CONSOLE: Mutex<Option<File>> = Mutex::new(None);

fn with_console<F: FnOnce(&mut dyn Write)>(f: F) {
    let mut guard = CONSOLE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = OpenOptions::new().write(true).open("/dev/console").ok();
    }
    match guard.as_mut() {
        Some(file) => f(file),
        None => {
            // Console not yet available — emit to stderr so early output is
            // still visible on a serial getty or the build host.
            let mut err = std::io::stderr();
            f(&mut err);
        }
    }
}

/// Print a single colored status line to the console, e.g.
/// `[  OK  ] mounted /proc`.
pub fn console(status: Status, msg: &str) {
    with_console(|w| {
        let _ = write!(w, "[{}] {}\r\n", status.token(), msg);
        let _ = w.flush();
    });
}

/// Print a group/section banner so milestone boundaries are easy to scan.
pub fn banner(msg: &str) {
    with_console(|w| {
        let _ = write!(w, "\x1b[1;37m:: {}\x1b[0m\r\n", msg);
        let _ = w.flush();
    });
}

/// Ensure `/var/log/kinit` exists. Called once early; safe to call again.
pub fn ensure_log_dir() {
    let _ = sys::mkdir_p(Path::new(LOG_DIR), 0o755);
}

/// An append-only, file-backed log channel. The held `File` owns a writable
/// fd suitable for `dup2` into a child's stdout/stderr (see
/// [`LogSink::raw_fd`]), which is exactly how the execution engine redirects
/// script output without a userspace copy loop.
pub struct LogSink {
    #[allow(dead_code)] // retained for diagnostics / future log rotation
    path: PathBuf,
    file: File,
}

impl LogSink {
    /// Open (creating parents and the file) the messages sink.
    pub fn messages() -> std::io::Result<LogSink> {
        Self::open(Path::new(MESSAGES))
    }

    /// Open the per-group sink `/var/log/kinit/<group>.log`.
    pub fn group(group: &str) -> std::io::Result<LogSink> {
        let mut p = PathBuf::from(LOG_DIR);
        p.push(format!("{group}.log"));
        Self::open(&p)
    }

    fn open(path: &Path) -> std::io::Result<LogSink> {
        if let Some(parent) = path.parent() {
            sys::mkdir_p(parent, 0o755)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(LogSink {
            path: path.to_path_buf(),
            file,
        })
    }

    /// The raw fd of the underlying file, for `dup2` into a child process.
    pub fn raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// Append a structured lifecycle line (timestamps are intentionally
    /// omitted — the kernel log and `/proc/uptime` correlate boot order, and
    /// PID 1 has no wall clock during early boot).
    pub fn line(&mut self, msg: &str) {
        let _ = writeln!(self.file, "{msg}");
        let _ = self.file.flush();
    }

    #[allow(dead_code)] // diagnostics accessor
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Emit a critical telemetry record to the kernel ring buffer via `/dev/kmsg`.
/// The leading `<N>` is the syslog priority (facility LOG_DAEMON=3 << 3 | level).
pub fn kmsg(level: KLevel, msg: &str) {
    let prio = (3u8 << 3) | (level as u8); // LOG_DAEMON facility
    // The kmsg device treats every write() as one record, so the whole line
    // MUST go out in a single write_all — a `write!`/format that flushes in
    // chunks would fragment into several garbled records.
    if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/kmsg") {
        let record = format!("<{prio}>kinit: {msg}");
        let _ = f.write_all(record.as_bytes());
    }
}
