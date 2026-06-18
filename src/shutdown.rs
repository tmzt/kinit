//! Teardown state machine (Agent Gamma).
//!
//! Triggered when the IPC listener observes a power command. Runs the exact
//! ordered sequence required to leave the hardware in a clean state:
//!
//!   1. halt the TTY allocator and stop spawning,
//!   2. `cgroup.kill` the entire supervisor hierarchy,
//!   3. save fresh entropy back to the on-disk seed,
//!   4. `sync()`,
//!   5. unmount everything in reverse `/proc/mounts` order, remounting `/` RO,
//!   6. `reboot(2)` with the magic matching the requested target.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::ipc::Command;
use crate::log::{self, KLevel, Status};
use crate::mount::{CGROUP_ROOT, SEED_FILE};
use crate::sys;
use crate::tty;
use crate::utmp;

/// Latched at the very start of teardown. Daemon supervisors consult
/// [`stopping`] before respawning, so a killed daemon is not resurrected in
/// the window between `cgroup.kill` and `reboot(2)`.
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// True once teardown has begun.
pub fn stopping() -> bool {
    SHUTTING_DOWN.load(Ordering::SeqCst)
}

/// Execute the full teardown for `cmd` (one of Reboot/Poweroff/Halt). This
/// function does not return on success — it ends in the `reboot` syscall.
pub fn teardown(cmd: Command) -> ! {
    log::banner(&format!("teardown: {cmd:?}"));
    log::kmsg(KLevel::Notice, &format!("teardown initiated: {cmd:?}"));

    // 0. Latch the shutdown flag (stops daemon respawns) and record the
    //    shutdown in wtmp while the filesystems are still writable.
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    utmp::shutdown();

    // 1. Stop the allocator and any further process spawning.
    tty::request_stop();
    log::console(Status::Ok, "tty allocator halted");

    // 2. Atomically kill every tracked process via the cgroup hierarchy.
    kill_all();

    // 3. Persist entropy for the next boot.
    save_entropy();

    // 4. Flush filesystem buffers.
    sys::sync();
    log::console(Status::Ok, "filesystem buffers synced");

    // 5. Unmount in reverse order; remount root read-only.
    unmount_all();

    // Final sync after the RO remount.
    sys::sync();

    // 6. Issue the reboot syscall with the correct magic.
    let magic = match cmd {
        Command::Poweroff => libc::RB_POWER_OFF,
        Command::Halt => libc::RB_HALT_SYSTEM,
        // Reboot and anything else default to a warm restart.
        _ => libc::RB_AUTOBOOT,
    };
    log::kmsg(KLevel::Crit, "issuing reboot(2)");
    if unsafe { libc::getpid() } == 1 {
        unsafe {
            libc::reboot(magic);
        }
    } else {
        // Safety net: never reboot the host from a KINIT_FORCE test run.
        log::console(Status::Warn, "not PID 1; skipping real reboot(2) syscall");
        std::process::exit(0);
    }

    // reboot only returns on failure (e.g. lacking CAP_SYS_BOOT). Park here.
    log::console(Status::Fail, "reboot syscall returned; halting spin");
    loop {
        unsafe { libc::pause() };
    }
}

/// Write `1` to the supervisor root's `cgroup.kill`, terminating every tracked
/// process (daemons, shells, stragglers) at once. Give the kernel a brief
/// moment to deliver SIGKILL before proceeding.
fn kill_all() {
    let killfile = format!("{CGROUP_ROOT}/cgroup.kill");
    match std::fs::write(&killfile, "1") {
        Ok(()) => log::console(Status::Ok, "cgroup.kill: all tracked processes terminated"),
        Err(e) => {
            log::console(Status::Warn, &format!("cgroup.kill failed: {e}; falling back to SIGKILL sweep"));
            // Fallback for kernels < 5.14: broad SIGTERM then SIGKILL.
            unsafe {
                libc::kill(-1, libc::SIGTERM);
            }
            std::thread::sleep(Duration::from_millis(500));
            unsafe {
                libc::kill(-1, libc::SIGKILL);
            }
        }
    }
    // Let the reaper drain the resulting exits.
    std::thread::sleep(Duration::from_millis(200));
}

/// Read fresh bytes from `/dev/urandom` and write them to the on-disk seed
/// file so the next boot starts with a well-mixed pool.
fn save_entropy() {
    const SEED_BYTES: usize = 512;
    let mut buf = [0u8; SEED_BYTES];
    match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf).map(|_| ())) {
        Ok(()) => {
            if let Some(parent) = Path::new(SEED_FILE).parent() {
                let _ = sys::mkdir_p(parent, 0o755);
            }
            match std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(SEED_FILE) {
                Ok(mut f) => {
                    let _ = f.write_all(&buf);
                    log::console(Status::Ok, &format!("saved {SEED_BYTES}-byte RNG seed"));
                }
                Err(e) => log::console(Status::Warn, &format!("seed write failed: {e}")),
            }
        }
        Err(e) => log::console(Status::Warn, &format!("reading /dev/urandom failed: {e}")),
    }
}

/// Parse `/proc/mounts`, then unmount every mount point in reverse order
/// (children before parents). The root filesystem is never unmounted; it is
/// remounted read-only so the block device is consistent at power-off.
fn unmount_all() {
    let mounts = match std::fs::read_to_string("/proc/mounts") {
        Ok(s) => s,
        Err(e) => {
            log::console(Status::Warn, &format!("cannot read /proc/mounts: {e}"));
            remount_root_ro();
            return;
        }
    };

    // Collect mount points in file order (== mount order).
    let mut points: Vec<String> = Vec::new();
    for line in mounts.lines() {
        let mut it = line.split_whitespace();
        let _src = it.next();
        if let Some(mp) = it.next() {
            points.push(unescape_mount(mp));
        }
    }

    // Reverse order: unmount the most-recently-mounted (deepest) first.
    for mp in points.iter().rev() {
        if mp == "/" {
            continue; // handled by the RO remount below
        }
        // Skip the pseudo-filesystems we still need to issue the reboot
        // syscall and read kmsg; a lazy detach handles the rest.
        if mp == "/proc" || mp == "/dev" || mp == "/sys" {
            continue;
        }
        match sys::umount2(mp, libc::MNT_DETACH) {
            Ok(()) => log::console(Status::Ok, &format!("unmounted {mp}")),
            Err(e) => log::console(Status::Info, &format!("unmount {mp}: {e}")),
        }
    }

    remount_root_ro();

    // Now detach the remaining pseudo filesystems lazily.
    for mp in ["/sys", "/dev", "/proc"] {
        let _ = sys::umount2(mp, libc::MNT_DETACH);
    }
}

/// `mount(... MS_REMOUNT | MS_RDONLY ...)` on `/` so the root block device is
/// flushed and consistent before the machine resets.
fn remount_root_ro() {
    let flags = libc::MS_REMOUNT | libc::MS_RDONLY;
    match sys::mount("none", Path::new("/"), "", flags, None) {
        Ok(()) => log::console(Status::Ok, "remounted / read-only"),
        Err(e) => {
            log::console(Status::Warn, &format!("remount / read-only failed: {e}"));
            log::kmsg(KLevel::Err, &format!("remount / ro failed: {e}"));
        }
    }
}

/// Decode the octal escapes the kernel uses in `/proc/mounts` for whitespace
/// and special characters (e.g. `\040` → space).
fn unescape_mount(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &s[i + 1..i + 4];
            if let Ok(v) = u8::from_str_radix(oct, 8) {
                out.push(v as char);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}
