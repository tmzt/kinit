//! kinit — an ultra-fast, single-binary, multi-call init system (musl).
//!
//! The binary dispatches on `argv[0]` (BusyBox-style):
//!
//!   * `kinit`            — PID 1: the init process
//!   * `kinit-run`        — start/restart/stop a managed daemon (via PID 1)
//!   * `kinit-ctl`        — IPC control client
//!   * `reboot`/`halt`/`poweroff` — signal PID 1 to tear down
//!
//! All four routes share one statically-linked image; the symlinks are how an
//! embedded rootfs exposes the applets without paying for separate binaries.

mod exec;
mod ipc;
mod log;
mod mount;
mod netlink;
mod passwd;
mod proc;
mod shutdown;
mod status;
mod supervise;
mod sys;
mod tty;
mod utmp;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use ipc::{Channel, Command};
use log::{KLevel, Status};

/// Set from the Ctrl-Alt-Del (SIGINT) handler; drained by the listener loop.
static PENDING_POWER: AtomicU32 = AtomicU32::new(0);

/// Set from the reload (SIGUSR1) handler; drained by the listener loop.
static PENDING_RELOAD: AtomicU32 = AtomicU32::new(0);

fn main() {
    // The applet is the basename of argv[0].
    let argv0 = std::env::args_os().next().unwrap_or_default();
    let applet = std::path::Path::new(&argv0)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let code = match applet.as_str() {
        "kinit" | "init" => run_init(),
        "kinit-ctl" => run_ctl(),
        "kinit-run" => run_run(),
        "reboot" => run_power(Command::Reboot),
        "halt" => run_power(Command::Halt),
        "poweroff" => run_power(Command::Poweroff),
        other => {
            eprintln!("kinit: unknown applet '{other}'");
            eprintln!("usage: invoke as kinit | kinit-ctl | kinit-run | reboot | halt | poweroff");
            2
        }
    };
    std::process::exit(code);
}

// ===========================================================================
// PID 1
// ===========================================================================

fn run_init() -> i32 {
    let pid = unsafe { libc::getpid() };
    let is_pid1 = pid == 1;
    let forced = std::env::var_os("KINIT_FORCE").is_some();

    if !is_pid1 && !forced {
        eprintln!(
            "kinit: refusing to run init as pid {pid} (not 1).\n\
             This performs destructive mounts/reboots. Re-run as PID 1, or set\n\
             KINIT_FORCE=1 to override on a disposable test system."
        );
        return 1;
    }

    // Ctrl-Alt-Del arrives as SIGINT on PID 1; turn it into a reboot request.
    install_signal_handlers();

    // The reaper must own all SIGCHLD before any child can be forked.
    if let Err(e) = proc::start_reaper() {
        log::console(Status::Fail, &format!("reaper init failed: {e}"));
        log::kmsg(KLevel::Emerg, &format!("reaper init failed: {e}"));
        // Without a reaper, supervision is impossible; abort to let the kernel
        // panic on PID 1 exit (the safe failure mode for an init).
        return 70;
    }

    // ---- Stage 1: early synchronous bring-up ----
    mount::early_init();

    // Record the boot in wtmp (and start a fresh utmp) now that /run exists.
    utmp::boot();

    // Split off the TTY allocator early — as soon as /dev and the reaper exist
    // — so a console login is available immediately rather than waiting for the
    // (possibly slow) sequential init scripts to drain.
    tty::spawn_allocator();

    // ---- Stage 1b: the IPC control channel (now that /run exists) ----
    let channel = match Channel::create_pid1() {
        Ok(c) => {
            log::console(Status::Ok, "IPC control channel mapped at /run/kinit/control");
            c
        }
        Err(e) => {
            // Non-fatal: the system still boots, just without ctl/reboot IPC.
            log::console(Status::Warn, &format!("IPC channel unavailable: {e}"));
            log::kmsg(KLevel::Err, &format!("IPC channel unavailable: {e}"));
            // Boot the rest, then idle; teardown can still be driven by SIGINT.
            boot_services_without_ipc();
            return idle_without_ipc();
        }
    };

    // ---- Stage 2: the flattened execution engine ----
    exec::run_sequential_queue();
    // Start the netdev hotplug monitor before the parallel queue so that link
    // state changes it makes (e.g. bringing interfaces up) are observed.
    netlink::spawn_monitor();
    let _parallel = exec::spawn_parallel_queue();

    // ---- Stage 3: daemons (the TTY allocator was already started early) ----
    supervise::start_all();

    log::banner("system ready — entering supervisor listener");
    log::kmsg(KLevel::Notice, "kinit reached multi-user supervisor loop");

    // ---- Stage 4: the IPC listener loop ----
    listener_loop(&channel)
}

/// Poll the control channel (and the SIGINT flag) for commands. Power commands
/// jump into teardown (which never returns); daemon commands are dispatched to
/// the supervisor.
fn listener_loop(channel: &Channel) -> i32 {
    let mut last_seq = 0u32;
    loop {
        // 1. Software power request via Ctrl-Alt-Del / signals.
        let pending = PENDING_POWER.swap(0, Ordering::SeqCst);
        if pending != 0 {
            shutdown::teardown(decode_power(pending));
        }

        // 1b. SIGHUP reload.
        if PENDING_RELOAD.swap(0, Ordering::SeqCst) != 0 {
            do_reload();
        }

        // 2. IPC commands.
        if let Some((cmd, arg, seq)) = channel.poll(last_seq) {
            last_seq = seq;
            match cmd {
                c if c.is_power() => shutdown::teardown(c),
                Command::DaemonStart | Command::DaemonRestart => {
                    let name = String::from_utf8_lossy(&arg).trim().to_string();
                    if !name.is_empty() {
                        supervise::restart(&name);
                    }
                }
                Command::DaemonStop => {
                    let name = String::from_utf8_lossy(&arg).trim().to_string();
                    if !name.is_empty() {
                        stop_daemon(&name);
                    }
                }
                Command::None => {}
                _ => {}
            }
        }

        // Init has nothing else to do between events; a coarse poll keeps the
        // CPU idle while bounding shutdown latency to ~200ms.
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Kill a single daemon's cgroup subtree. Its supervisor thread observes the
/// exit and applies its restart policy (so `stop` of an `Always` daemon acts
/// like a restart; use the daemon's own one-shot marker for true stop).
fn stop_daemon(name: &str) {
    let path = std::path::PathBuf::from(format!("{}/daemons/{name}", mount::CGROUP_ROOT));
    match proc::cgroup_kill(&path) {
        Ok(()) => log::console(Status::Info, &format!("daemon '{name}' killed via cgroup")),
        Err(e) => log::console(Status::Warn, &format!("stop '{name}': {e}")),
    }
}

/// Boot the rest of the system when the IPC channel could not be created.
fn boot_services_without_ipc() {
    // TTY allocator was already started early by run_init.
    exec::run_sequential_queue();
    netlink::spawn_monitor();
    let _ = exec::spawn_parallel_queue();
    supervise::start_all();
    log::banner("system ready — IPC degraded (signal-only control)");
}

/// Idle loop used only on the degraded (no-IPC) path; still honors SIGINT.
fn idle_without_ipc() -> i32 {
    loop {
        let pending = PENDING_POWER.swap(0, Ordering::SeqCst);
        if pending != 0 {
            shutdown::teardown(decode_power(pending));
        }
        if PENDING_RELOAD.swap(0, Ordering::SeqCst) != 0 {
            do_reload();
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn decode_power(code: u32) -> Command {
    match code {
        1 => Command::Reboot,
        2 => Command::Poweroff,
        3 => Command::Halt,
        _ => Command::Reboot,
    }
}

extern "C" fn on_ctrl_alt_del(_sig: libc::c_int) {
    // Async-signal-safe: a single relaxed atomic store.
    PENDING_POWER.store(1, Ordering::SeqCst); // reboot
}

extern "C" fn on_reload(_sig: libc::c_int) {
    // Async-signal-safe: a single atomic store; the work happens in the loop.
    PENDING_RELOAD.store(1, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        // Ctrl-Alt-Del → reboot.
        libc::signal(libc::SIGINT, on_ctrl_alt_del as *const () as libc::sighandler_t);
        // SIGHUP → reload the `_*` config directories and the consoles list.
        libc::signal(libc::SIGHUP, on_reload as *const () as libc::sighandler_t);
        // Ignore signals that would otherwise kill PID 1.
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGTSTP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// Handle a SIGHUP reload: pick up new consoles and re-apply the `_netdev`
/// hooks to the current links. Strictly additive — never tears down a running
/// getty or brings an interface down.
fn do_reload() {
    log::banner("reload (SIGHUP)");
    tty::reload();
    netlink::reload();
}

// ===========================================================================
// kinit-ctl
// ===========================================================================

fn run_ctl() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("status");

    match cmd {
        "reboot" => send_power(Command::Reboot),
        "poweroff" => send_power(Command::Poweroff),
        "halt" => send_power(Command::Halt),
        "restart" | "start" | "stop" => {
            let name = match args.get(1) {
                Some(n) => n,
                None => {
                    eprintln!("kinit-ctl {cmd}: missing daemon name");
                    return 2;
                }
            };
            let c = match cmd {
                "stop" => Command::DaemonStop,
                "start" => Command::DaemonStart,
                _ => Command::DaemonRestart,
            };
            send_named(c, name)
        }
        "status" => print_status(),
        other => {
            eprintln!("kinit-ctl: unknown command '{other}'");
            eprintln!("commands: reboot | poweroff | halt | start <d> | stop <d> | restart <d> | status");
            2
        }
    }
}

fn print_status() -> i32 {
    match Channel::open_client() {
        Ok(ch) => {
            let cb = ch.cb();
            let color = unsafe { libc::isatty(1) } == 1;
            let (b, r) = if color { ("\x1b[1m", "\x1b[0m") } else { ("", "") };
            println!(
                "{b}kinit{r} — PID 1 = {}, proto v{} (seq/ack {}/{})",
                cb.pid1.load(Ordering::Relaxed),
                cb.version.load(Ordering::Relaxed),
                cb.seq.load(Ordering::Relaxed),
                cb.ack.load(Ordering::Relaxed),
            );
            match status::render(color) {
                Some(tree) => print!("{tree}"),
                None => println!("(no unit status published yet)"),
            }
            0
        }
        Err(e) => {
            eprintln!("kinit-ctl: cannot reach PID 1: {e}");
            1
        }
    }
}

// ===========================================================================
// kinit-run
// ===========================================================================

fn run_run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [name] => send_named(Command::DaemonRestart, name),
        [action, name] if action == "stop" => send_named(Command::DaemonStop, name),
        [action, name] if action == "start" => send_named(Command::DaemonStart, name),
        [action, name] if action == "restart" => send_named(Command::DaemonRestart, name),
        _ => {
            eprintln!("usage: kinit-run [start|stop|restart] <daemon>");
            2
        }
    }
}

// ===========================================================================
// reboot / halt / poweroff applets
// ===========================================================================

fn run_power(cmd: Command) -> i32 {
    match send_power(cmd) {
        0 => 0,
        _ => {
            // PID 1 unreachable. As a last resort, if we are privileged, issue
            // the syscall directly — mirroring how busybox `reboot` behaves
            // when it cannot reach init.
            eprintln!("kinit: PID 1 unreachable; attempting direct {cmd:?}");
            sync_and_reboot_direct(cmd)
        }
    }
}

fn sync_and_reboot_direct(cmd: Command) -> i32 {
    sys::sync();
    let magic = match cmd {
        Command::Poweroff => libc::RB_POWER_OFF,
        Command::Halt => libc::RB_HALT_SYSTEM,
        _ => libc::RB_AUTOBOOT,
    };
    let r = unsafe { libc::reboot(magic) };
    if r != 0 {
        eprintln!("kinit: direct reboot failed: {}", sys::last_err());
        1
    } else {
        0
    }
}

// ===========================================================================
// shared client helpers
// ===========================================================================

fn send_power(cmd: Command) -> i32 {
    send_named(cmd, "")
}

fn send_named(cmd: Command, arg: &str) -> i32 {
    match Channel::open_client() {
        Ok(ch) => match ch.send(cmd, arg.as_bytes()) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("kinit: send failed: {e}");
                1
            }
        },
        Err(e) => {
            eprintln!("kinit: cannot reach PID 1: {e}");
            1
        }
    }
}
