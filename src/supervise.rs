//! Foreground daemon supervision (Agent Beta).
//!
//! Managed services are executables in `/etc/kinit/daemons/`. Each runs in the
//! **foreground** under a dedicated supervisor thread, is placed in its own
//! cgroup `/sys/fs/cgroup/kinit/daemons/<name>`, and has its PID recorded at
//! `/run/kinit/<name>.pid`. Exits are observed through the central reaper
//! (see [`crate::proc`]) and fed to a restart policy with a flood guard so a
//! crash-looping daemon backs off instead of pegging a core.

use std::collections::HashSet;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::log::{self, KLevel, LogSink, Status};
use crate::mount::CGROUP_ROOT;
use crate::proc::{self, ChildOps, Exit};
use crate::status::{self, DaemonState};

pub const DAEMON_DIR: &str = "/etc/kinit/daemons";
pub const PID_DIR: &str = "/run/kinit";

/// How a supervisor reacts to a daemon exit.
#[derive(Copy, Clone, PartialEq, Eq)]
#[allow(dead_code)] // `Never` selectable via daemon config conventions
pub enum RestartPolicy {
    /// Restart on any exit (the runit/s6 default for long-lived services).
    Always,
    /// Restart only on non-zero / signal exit; a clean exit is "done".
    OnFailure,
    /// Never restart; one-shot.
    Never,
}

/// A managed service definition.
#[derive(Clone)]
pub struct Daemon {
    pub name: String,
    pub exec: PathBuf,
    pub policy: RestartPolicy,
}

/// The set of daemons that currently have a live supervisor thread, so a
/// `kinit-run` request never double-supervises one.
fn running() -> &'static Mutex<HashSet<String>> {
    static R: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Discover every executable in `/etc/kinit/daemons/`. Policy defaults to
/// `Always`; a sibling `<name>.once` marker downgrades it to `OnFailure`.
pub fn discover() -> Vec<Daemon> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(DAEMON_DIR) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for ent in entries.flatten() {
        let path = ent.path();
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        use std::os::unix::fs::PermissionsExt;
        if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.ends_with(".once") {
            continue;
        }
        let policy = if Path::new(DAEMON_DIR).join(format!("{name}.once")).exists() {
            RestartPolicy::OnFailure
        } else {
            RestartPolicy::Always
        };
        out.push(Daemon { name, exec: path, policy });
    }
    out
}

/// Start (or no-op if already running) a supervisor thread for `daemon`.
pub fn start(daemon: Daemon) {
    {
        let mut set = running().lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(daemon.name.clone()) {
            log::console(Status::Info, &format!("daemon '{}' already supervised", daemon.name));
            return;
        }
    }
    let name = daemon.name.clone();
    let _ = std::thread::Builder::new()
        .name(format!("kinit-sup-{name}"))
        .spawn(move || {
            supervise(&daemon);
            running()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&daemon.name);
        });
}

/// Start every discovered daemon. Invoked after the parallel queue is underway.
pub fn start_all() {
    let daemons = discover();
    if daemons.is_empty() {
        return;
    }
    log::banner(&format!("supervising {} daemon(s)", daemons.len()));
    for d in daemons {
        start(d);
    }
}

/// The supervision loop for one daemon. Returns when the policy says "done".
fn supervise(daemon: &Daemon) {
    let cgroup = PathBuf::from(format!("{CGROUP_ROOT}/daemons/{}", daemon.name));
    let pidfile = PathBuf::from(format!("{PID_DIR}/{}.pid", daemon.name));
    let _ = proc::cgroup_create(&cgroup);

    // Flood guard: count restarts inside a sliding window.
    let mut window_start = None::<Instant>;
    let mut restarts_in_window = 0u32;
    let mut total_restarts = 0u32;
    const WINDOW: Duration = Duration::from_secs(60);
    const MAX_RESTARTS: u32 = 5;

    status::daemon_set(&daemon.name, DaemonState::Starting, -1, 0);

    let (_env, envp) = proc::build_env(&[
        ("PATH", "/sbin:/usr/sbin:/bin:/usr/bin"),
        ("TERM", "linux"),
        ("KINIT_DAEMON", &daemon.name),
    ]);

    loop {
        // Per-instance log sink, reused across restarts via append.
        let mut sink = LogSink::group(&daemon.name).ok();
        let log_fd = sink.as_ref().map(|s| s.raw_fd());

        let argv = match CString::new(daemon.exec.as_os_str().as_encoded_bytes()) {
            Ok(c) => vec![c],
            Err(_) => {
                log::console(Status::Fail, &format!("daemon '{}': bad exec path", daemon.name));
                status::daemon_set(&daemon.name, DaemonState::Down, -1, total_restarts);
                return;
            }
        };
        let ops = ChildOps {
            stdin: None,
            stdout: log_fd,
            stderr: log_fd,
            setsid: true,
            ctty: None,
        };

        let child = match proc::spawn(&argv, &envp, ops) {
            Ok(c) => c,
            Err(e) => {
                log::console(Status::Fail, &format!("daemon '{}' spawn failed: {e}", daemon.name));
                log::kmsg(KLevel::Err, &format!("daemon {} spawn failed: {e}", daemon.name));
                status::daemon_set(&daemon.name, DaemonState::Down, -1, total_restarts);
                return;
            }
        };

        // Place the PID under its cgroup and record the PID file.
        let _ = proc::cgroup_attach(&cgroup, child.pid);
        let _ = std::fs::write(&pidfile, child.pid.to_string());
        if let Some(s) = sink.as_mut() {
            s.line(&format!("[supervisor] started pid={} policy={}", child.pid, policy_name(daemon.policy)));
        }
        status::daemon_set(&daemon.name, DaemonState::Up, child.pid, total_restarts);
        log::console(Status::Ok, &format!("daemon '{}' up (pid {})", daemon.name, child.pid));

        // Foreground: block until it exits.
        let exit = child.slot.wait();
        let _ = std::fs::remove_file(&pidfile);

        let restart = match (daemon.policy, exit) {
            (RestartPolicy::Never, _) => false,
            (RestartPolicy::OnFailure, Exit::Code(0)) => false,
            (RestartPolicy::OnFailure, _) => true,
            (RestartPolicy::Always, _) => true,
        }
        // Never resurrect a daemon once teardown has begun.
        && !crate::shutdown::stopping();

        if let Some(s) = sink.as_mut() {
            s.line(&format!("[supervisor] exited {exit:?} restart={restart}"));
        }
        if !restart {
            status::daemon_set(&daemon.name, DaemonState::Stopped, -1, total_restarts);
            log::console(Status::Info, &format!("daemon '{}' stopped ({exit:?})", daemon.name));
            return;
        }
        total_restarts += 1;

        // Flood guard accounting.
        let now = Instant::now();
        match window_start {
            Some(start) if now.duration_since(start) < WINDOW => {
                restarts_in_window += 1;
            }
            _ => {
                window_start = Some(now);
                restarts_in_window = 1;
            }
        }
        if restarts_in_window > MAX_RESTARTS {
            status::daemon_set(&daemon.name, DaemonState::CrashLoop, -1, total_restarts);
            log::console(Status::Fail, &format!("daemon '{}' crash-looping; backing off 30s", daemon.name));
            log::kmsg(KLevel::Crit, &format!("daemon {} crash-looping; throttled", daemon.name));
            std::thread::sleep(Duration::from_secs(30));
            window_start = None;
            restarts_in_window = 0;
        } else {
            // Small fixed backoff between restarts to avoid a tight loop.
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn policy_name(p: RestartPolicy) -> &'static str {
    match p {
        RestartPolicy::Always => "always",
        RestartPolicy::OnFailure => "on-failure",
        RestartPolicy::Never => "never",
    }
}

/// Restart a named daemon on demand (the `kinit-run` path inside PID 1).
/// Kills the current instance via its cgroup; the running supervisor's policy
/// then respawns it. If no supervisor exists yet, one is started.
pub fn restart(name: &str) {
    let is_running = running()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(name);

    if is_running {
        let cgroup = PathBuf::from(format!("{CGROUP_ROOT}/daemons/{name}"));
        match proc::cgroup_kill(&cgroup) {
            Ok(()) => log::console(Status::Info, &format!("restarting daemon '{name}' via cgroup.kill")),
            Err(e) => log::console(Status::Warn, &format!("cgroup.kill for '{name}' failed: {e}")),
        }
        return;
    }

    // Not yet supervised — discover and start it.
    let exec = PathBuf::from(format!("{DAEMON_DIR}/{name}"));
    use std::os::unix::fs::PermissionsExt;
    let ok = std::fs::metadata(&exec)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false);
    if ok {
        start(Daemon { name: name.to_string(), exec, policy: RestartPolicy::Always });
    } else {
        log::console(Status::Fail, &format!("no such daemon '{name}' in {DAEMON_DIR}"));
    }
}
