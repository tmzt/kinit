//! Process plumbing: the central reaper, child registry, the fork/exec
//! primitive, and cgroup tracking (Agent Beta).
//!
//! ## Why a central reaper
//!
//! PID 1 is the universal parent: every orphaned process in the system is
//! reparented to it and must be reaped, or zombies accumulate forever. You
//! cannot safely mix `waitpid(-1)` with per-child `waitpid(pid)` across
//! threads — they race for the same exit status. So *every* exit funnels
//! through one reaper thread, which delivers the status to whichever subsystem
//! registered interest.
//!
//! SIGCHLD is blocked process-wide (on the main thread, before any worker is
//! spawned, so all threads inherit the mask) and consumed via a `signalfd`.
//! The reaper drains `waitpid(-1, WNOHANG)` on every wake.
//!
//! ## The registration race, and how it's closed
//!
//! A forked child can exit *before* its parent thread registers interest. The
//! registry therefore keeps a `pending` map: if the reaper sees an exit for an
//! unknown pid, it parks the status there; a late `register()` checks `pending`
//! first and gets the status immediately. No exit is ever lost.

use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::sys;

/// Per-child rendezvous slot. The registrant blocks on `cv` until the reaper
/// fills `status` (a raw `waitpid` status word).
pub struct Slot {
    status: Mutex<Option<libc::c_int>>,
    cv: Condvar,
}

impl Slot {
    fn new() -> Arc<Slot> {
        Arc::new(Slot {
            status: Mutex::new(None),
            cv: Condvar::new(),
        })
    }

    fn with_status(s: libc::c_int) -> Arc<Slot> {
        Arc::new(Slot {
            status: Mutex::new(Some(s)),
            cv: Condvar::new(),
        })
    }

    /// Block until the child exits; returns the decoded exit outcome.
    pub fn wait(&self) -> Exit {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        Exit::from_raw(guard.unwrap())
    }
}

/// Decoded child outcome.
#[derive(Copy, Clone, Debug)]
pub enum Exit {
    /// Normal termination with this exit code.
    Code(i32),
    /// Killed by this signal.
    Signal(i32),
}

impl Exit {
    fn from_raw(status: libc::c_int) -> Exit {
        if libc::WIFEXITED(status) {
            Exit::Code(libc::WEXITSTATUS(status))
        } else if libc::WIFSIGNALED(status) {
            Exit::Signal(libc::WTERMSIG(status))
        } else {
            Exit::Code(-1)
        }
    }

    #[allow(dead_code)] // part of the public Exit API; used by external callers
    pub fn is_success(self) -> bool {
        matches!(self, Exit::Code(0))
    }
}

struct Registry {
    live: HashMap<libc::pid_t, Arc<Slot>>,
    pending: HashMap<libc::pid_t, libc::c_int>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            live: HashMap::new(),
            pending: HashMap::new(),
        })
    })
}

/// Register interest in a freshly-forked `pid`. Must be called by the parent
/// thread immediately after a successful `fork`. If the child already exited
/// (its status is parked in `pending`), the returned slot is pre-filled.
fn register(pid: libc::pid_t) -> Arc<Slot> {
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(status) = reg.pending.remove(&pid) {
        return Slot::with_status(status);
    }
    let slot = Slot::new();
    reg.live.insert(pid, slot.clone());
    slot
}

/// Reaper-side delivery: route a reaped `(pid, status)` to its slot, or park
/// it in `pending` for a registration that hasn't happened yet.
fn deliver(pid: libc::pid_t, status: libc::c_int) {
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = reg.live.remove(&pid) {
        let mut g = slot.status.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(status);
        slot.cv.notify_all();
    } else {
        reg.pending.insert(pid, status);
    }
}

/// Block SIGCHLD on the calling (main) thread and launch the reaper thread.
/// Call exactly once, before spawning any other worker, so every subsequent
/// thread inherits the blocked mask.
pub fn start_reaper() -> io::Result<()> {
    sys::block_signal(libc::SIGCHLD)?;

    let sfd = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::signalfd(-1, &set, libc::SFD_CLOEXEC)
    };
    if sfd < 0 {
        return Err(sys::last_err());
    }

    std::thread::Builder::new()
        .name("kinit-reaper".into())
        .spawn(move || reaper_loop(sfd))?;
    Ok(())
}

fn reaper_loop(sfd: RawFd) -> ! {
    let mut buf = [0u8; std::mem::size_of::<libc::signalfd_siginfo>()];
    loop {
        // Block until at least one SIGCHLD is delivered.
        let n = unsafe { libc::read(sfd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n < 0 {
            let e = sys::last_err();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            // signalfd is broken; fall back to a tight WNOHANG poll so we at
            // least keep reaping. This branch is effectively unreachable.
        }
        // SIGCHLD coalesces — one wake can mean several exited children.
        loop {
            let mut status: libc::c_int = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid > 0 {
                deliver(pid, status);
                continue;
            }
            // 0  => children remain but none have changed state
            // -1 => ECHILD (no children) — nothing more to reap right now
            break;
        }
    }
}

/// Redirections and session setup applied in the child between fork and exec.
/// Every field maps to an async-signal-safe operation, and no heap allocation
/// happens on the child path.
#[derive(Default, Clone, Copy)]
pub struct ChildOps {
    pub stdin: Option<RawFd>,
    pub stdout: Option<RawFd>,
    pub stderr: Option<RawFd>,
    /// Start a new session (detach from any controlling tty).
    pub setsid: bool,
    /// Acquire `fd` as the controlling terminal after redirection.
    pub ctty: Option<RawFd>,
}

/// A spawned child plus its reaper rendezvous slot.
pub struct Child {
    pub pid: libc::pid_t,
    pub slot: Arc<Slot>,
}

/// Fork and `execve` `argv[0]` with `argv`, applying `ops` in the child.
/// `envp` is shared (built once by the caller). The child path performs only
/// raw, pre-allocated syscalls; all `CString`/pointer construction happens in
/// the parent before the fork.
pub fn spawn(argv: &[CString], envp: &[*const libc::c_char], ops: ChildOps) -> io::Result<Child> {
    if argv.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
    }
    spawn_prog(argv[0].as_c_str(), argv, envp, ops)
}

/// Like [`spawn`] but with an explicit program path distinct from `argv[0]`.
/// This is what lets the TTY allocator exec a conventional **login shell** —
/// program `/bin/sh` but `argv[0] = "-sh"` — so the shell sources the login
/// profile and behaves as a session leader's interactive shell.
pub fn spawn_prog(
    prog: &std::ffi::CStr,
    argv: &[CString],
    envp: &[*const libc::c_char],
    ops: ChildOps,
) -> io::Result<Child> {
    if argv.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
    }
    // Build the NULL-terminated argv pointer array in the parent.
    let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let prog = prog.as_ptr();
    let argv_ptr = argv_ptrs.as_ptr();
    let envp_ptr = envp.as_ptr();

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(sys::last_err());
    }
    if pid == 0 {
        // ---- child: async-signal-safe only, no allocation, no return ----
        unsafe {
            // Unblock SIGCHLD so the execed program starts from a sane mask.
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut set);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());

            if ops.setsid {
                libc::setsid();
            }
            if let Some(fd) = ops.stdin {
                libc::dup2(fd, 0);
            }
            if let Some(fd) = ops.stdout {
                libc::dup2(fd, 1);
            }
            if let Some(fd) = ops.stderr {
                libc::dup2(fd, 2);
            }
            if let Some(fd) = ops.ctty {
                // 0 == not forcibly steal from another session.
                libc::ioctl(fd, libc::TIOCSCTTY, 0);
            }
            libc::execve(prog, argv_ptr, envp_ptr);
            // execve only returns on failure.
            libc::_exit(127);
        }
    }
    // ---- parent ----
    let slot = register(pid);
    Ok(Child { pid, slot })
}

/// Build a process environment vector (NULL-terminated) from `pairs`. The
/// returned `CString`s must outlive any `spawn` that uses the pointer slice.
pub fn build_env(pairs: &[(&str, &str)]) -> (Vec<CString>, Vec<*const libc::c_char>) {
    let strings: Vec<CString> = pairs
        .iter()
        .filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok())
        .collect();
    let mut ptrs: Vec<*const libc::c_char> = strings.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    (strings, ptrs)
}

// ---------------------------------------------------------------------------
// cgroup v2 helpers
// ---------------------------------------------------------------------------

/// Create a child cgroup `name` under `parent` (an absolute cgroupfs path).
pub fn cgroup_create(path: &Path) -> io::Result<()> {
    sys::mkdir_p(path, 0o755)
}

/// Move `pid` into the cgroup at `path` by writing to its `cgroup.procs`.
pub fn cgroup_attach(path: &Path, pid: libc::pid_t) -> io::Result<()> {
    let procs = path.join("cgroup.procs");
    std::fs::write(procs, pid.to_string())
}

/// Atomically kill every process in the cgroup subtree rooted at `path` by
/// writing `1` to its `cgroup.kill`. Requires kernel >= 5.14.
pub fn cgroup_kill(path: &Path) -> io::Result<()> {
    std::fs::write(path.join("cgroup.kill"), "1")
}

/// `pidfd_open(2)` — exposed for callers that prefer fd-based child monitoring
/// (e.g. targeted signaling during teardown). Returns the pidfd or an error.
#[allow(dead_code)] // alternative monitoring primitive per spec §5
pub fn pidfd_open(pid: libc::pid_t) -> io::Result<RawFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        Err(sys::last_err())
    } else {
        Ok(fd as RawFd)
    }
}
