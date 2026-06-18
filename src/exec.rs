//! The flattened execution engine (Agent Beta).
//!
//! `/etc/kinit.d/` is split into two queues by the first character of each
//! immediate sub-directory's name:
//!
//!   * `[0-9]*`  → the **sequential queue**: every executable script inside
//!     these directories is collected into one flat vector keyed by its
//!     `dir/script` relative path, sorted lexicographically, and run one at a
//!     time. Output is appended to `/var/log/kinit/messages`. A non-zero exit
//!     does not stop the queue — boot is forced forward.
//!
//!   * `[A-Za-z]*` → the **parallel queue**: one OS thread per directory.
//!     Within a thread, scripts run lexicographically; across threads, the
//!     directories run concurrently. Each thread appends to an isolated
//!     `/var/log/kinit/<group>.log`.

use std::ffi::CString;
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use crate::log::{self, KLevel, LogSink, Status};
use crate::proc::{self, ChildOps, Exit};
use crate::status::{self, UnitState};

pub const KINIT_D: &str = "/etc/kinit.d";

/// A single unit of work: the absolute path to the script and the `dir/script`
/// key used for ordering and log lines.
struct Unit {
    key: String,
    path: PathBuf,
}

/// A regular, executable file has at least one of the `x` permission bits.
fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => m.is_file() && (m.permissions().mode() & 0o111) != 0,
        Err(_) => false,
    }
}

/// Collect the executable scripts directly inside `dir`, each keyed by
/// `<prefix>/<filename>`. The result is unsorted; callers sort the merged set.
fn collect_scripts(dir: &Path, prefix: &str, out: &mut Vec<Unit>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for ent in entries.flatten() {
        let path = ent.path();
        if is_executable(&path) {
            let fname = ent.file_name().to_string_lossy().into_owned();
            out.push(Unit {
                key: format!("{prefix}/{fname}"),
                path,
            });
        }
    }
}

/// The immediate sub-directories of `/etc/kinit.d`, partitioned into
/// `(numeric, alphabetic)` by the first byte of the directory name. Anything
/// that is neither (e.g. a stray dotfile or `_disabled`) is ignored.
fn partition_dirs() -> (Vec<(String, PathBuf)>, Vec<(String, PathBuf)>) {
    let mut numeric = Vec::new();
    let mut alpha = Vec::new();
    let entries = match std::fs::read_dir(KINIT_D) {
        Ok(e) => e,
        Err(e) => {
            log::console(Status::Warn, &format!("cannot read {KINIT_D}: {e}"));
            return (numeric, alpha);
        }
    };
    for ent in entries.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        match name.as_bytes().first() {
            Some(b) if b.is_ascii_digit() => numeric.push((name, path)),
            Some(b) if b.is_ascii_alphabetic() => alpha.push((name, path)),
            _ => {}
        }
    }
    (numeric, alpha)
}

/// Build the standard environment handed to every spawned script. Kept tiny
/// and deterministic; daemons that need more set it themselves.
fn script_env() -> (Vec<CString>, Vec<*const libc::c_char>) {
    proc::build_env(&[
        ("PATH", "/sbin:/usr/sbin:/bin:/usr/bin"),
        ("TERM", "linux"),
        ("KINIT", "1"),
        ("SHELL", "/bin/sh"),
    ])
}

/// Run one script to completion with stdout+stderr redirected onto `log_fd`,
/// returning its decoded exit. `null_fd` is dup'd onto stdin so scripts never
/// block on a closed/absent console.
fn run_one(unit: &Unit, log_fd: RawFd, null_fd: RawFd, envp: &[*const libc::c_char]) -> Exit {
    let argv = match CString::new(unit.path.as_os_str().as_encoded_bytes()) {
        Ok(c) => vec![c],
        Err(_) => return Exit::Code(-1),
    };
    let ops = ChildOps {
        stdin: Some(null_fd),
        stdout: Some(log_fd),
        stderr: Some(log_fd),
        setsid: true,
        ctty: None,
    };
    match proc::spawn(&argv, envp, ops) {
        Ok(child) => child.slot.wait(),
        Err(e) => {
            log::console(Status::Fail, &format!("spawn {} failed: {e}", unit.key));
            Exit::Code(-1)
        }
    }
}

/// Open `/dev/null` for child stdin. Falls back to fd 0 if unavailable.
fn dev_null() -> RawFd {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .map(|f| {
            let fd = f.as_raw_fd();
            std::mem::forget(f); // intentionally leak; lives for process life
            fd
        })
        .unwrap_or(0)
}

/// Drive the entire sequential queue to completion. Blocks the caller.
pub fn run_sequential_queue() {
    log::banner("sequential queue");
    let (numeric, _) = partition_dirs();

    let mut units: Vec<Unit> = Vec::new();
    let mut dirs = numeric;
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in &dirs {
        collect_scripts(path, name, &mut units);
    }
    // The defining flatten: one global lexicographic order across all numeric
    // directories, e.g. 00-core/10-mdev.sh < 00-core/20-... < 10-net/05-...
    units.sort_by(|a, b| a.key.cmp(&b.key));

    if units.is_empty() {
        log::console(Status::Info, "no sequential units");
        return;
    }

    status::seq_register(&units.iter().map(|u| u.key.clone()).collect::<Vec<_>>());
    log::ensure_log_dir();
    let mut sink = match LogSink::messages() {
        Ok(s) => s,
        Err(e) => {
            log::console(Status::Warn, &format!("cannot open messages log: {e}; continuing"));
            // We still run, just without the file sink.
            run_seq_no_sink(&units);
            return;
        }
    };
    let log_fd = sink.raw_fd();
    let null_fd = dev_null();
    let (_env_strings, envp) = script_env();

    for unit in &units {
        sink.line(&format!(">>> START {}", unit.key));
        status::seq_set(&unit.key, UnitState::Running);
        let exit = run_one(unit, log_fd, null_fd, &envp);
        status::seq_set(&unit.key, UnitState::from_exit(exit));
        match exit {
            Exit::Code(0) => {
                log::console(Status::Ok, &unit.key);
                sink.line(&format!("<<< OK    {}", unit.key));
            }
            Exit::Code(c) => {
                log::console(Status::Fail, &format!("{} (exit {c})", unit.key));
                sink.line(&format!("<<< FAIL  {} exit={c} (forcing forward)", unit.key));
                log::kmsg(KLevel::Err, &format!("sequential unit {} failed exit={c}", unit.key));
            }
            Exit::Signal(s) => {
                log::console(Status::Fail, &format!("{} (signal {s})", unit.key));
                sink.line(&format!("<<< FAIL  {} signal={s} (forcing forward)", unit.key));
                log::kmsg(KLevel::Err, &format!("sequential unit {} killed signal={s}", unit.key));
            }
        }
    }
}

/// Degraded path used only when the messages sink cannot be opened.
fn run_seq_no_sink(units: &[Unit]) {
    let null_fd = dev_null();
    let (_env, envp) = script_env();
    for unit in units {
        let exit = run_one(unit, 2, null_fd, &envp); // stderr as a last resort
        match exit {
            Exit::Code(0) => log::console(Status::Ok, &unit.key),
            other => log::console(Status::Fail, &format!("{} ({other:?})", unit.key)),
        }
    }
}

/// Launch the parallel queue: one detached worker thread per alphabetic
/// directory. Returns their join handles so the caller may optionally await
/// quiescence (the TTY allocator runs concurrently and does not wait).
pub fn spawn_parallel_queue() -> Vec<JoinHandle<()>> {
    log::banner("parallel queue");
    let (_, alpha) = partition_dirs();
    let mut handles = Vec::with_capacity(alpha.len());

    for (group, dir) in alpha {
        let handle = std::thread::Builder::new()
            .name(format!("kinit-grp-{group}"))
            .spawn(move || run_group(&group, &dir))
            .expect("spawn group thread");
        handles.push(handle);
    }
    handles
}

/// A single parallel group: collect, sort, and run this folder's scripts
/// sequentially, isolating all output to `/var/log/kinit/<group>.log`.
fn run_group(group: &str, dir: &Path) {
    let mut units = Vec::new();
    collect_scripts(dir, group, &mut units);
    units.sort_by(|a, b| a.key.cmp(&b.key));
    if units.is_empty() {
        return;
    }

    status::group_register(group, &units.iter().map(|u| u.key.clone()).collect::<Vec<_>>());

    let mut sink = match LogSink::group(group) {
        Ok(s) => s,
        Err(e) => {
            log::console(Status::Warn, &format!("group {group}: cannot open log: {e}"));
            return;
        }
    };
    let log_fd = sink.raw_fd();
    let null_fd = dev_null();
    let (_env, envp) = script_env();

    sink.line(&format!("=== group '{group}' starting {} unit(s) ===", units.len()));
    for unit in &units {
        sink.line(&format!(">>> START {}", unit.key));
        status::group_unit(group, &unit.key, UnitState::Running);
        let exit = run_one(unit, log_fd, null_fd, &envp);
        status::group_unit(group, &unit.key, UnitState::from_exit(exit));
        match exit {
            Exit::Code(0) => sink.line(&format!("<<< OK    {}", unit.key)),
            Exit::Code(c) => {
                sink.line(&format!("<<< FAIL  {} exit={c}", unit.key));
                log::kmsg(KLevel::Warning, &format!("group {group} unit {} exit={c}", unit.key));
            }
            Exit::Signal(s) => {
                sink.line(&format!("<<< FAIL  {} signal={s}", unit.key));
                log::kmsg(KLevel::Warning, &format!("group {group} unit {} signal={s}", unit.key));
            }
        }
    }
    status::group_complete(group);
    log::console(Status::Ok, &format!("group '{group}' complete"));
}
