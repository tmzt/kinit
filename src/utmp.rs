//! Login accounting: utmp / wtmp records (Agent Alpha).
//!
//! musl deliberately ships *stub* `pututxline`/`getutxent`/`updwtmpx`
//! implementations (they do nothing), so on a musl target we cannot use the
//! libc accounting API. Instead we write the on-disk record format directly,
//! using libc's per-target `utmpx` struct layout — which is exactly the layout
//! that `who`, `w`, and `last` (busybox or util-linux, both built against the
//! same musl) read back.
//!
//! Records written:
//!   * **BOOT_TIME** to wtmp at startup (so `last reboot` works),
//!   * **USER_PROCESS** to utmp+wtmp when a getty line opens its root shell,
//!   * **DEAD_PROCESS** to utmp+wtmp when that shell exits,
//!   * a **RUN_LVL** shutdown record to wtmp during teardown.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::sys;

pub const UTMP: &str = "/var/run/utmp";
pub const WTMP: &str = "/var/log/wtmp";

const RECSZ: usize = std::mem::size_of::<libc::utmpx>();

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Copy `s` into a fixed C char field, NUL-terminating when there is room.
/// `c_char` is `i8` on x86 and `u8` on ARM, so we coerce through `as`.
fn set_field(dst: &mut [libc::c_char], s: &str) {
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len());
    for i in 0..n {
        dst[i] = bytes[i] as libc::c_char;
    }
    if n < dst.len() {
        dst[n] = 0;
    }
}

/// A short line identifier: the trailing (up to) 4 characters of the device
/// name, matching the `ut_id` convention used by getty/login.
fn line_id(line: &str) -> String {
    let n = line.len();
    line[n.saturating_sub(4)..].to_string()
}

/// Construct a zeroed record with the common fields populated.
fn record(ut_type: libc::c_short, pid: libc::pid_t, id: &str, line: &str, user: &str) -> libc::utmpx {
    let mut r: libc::utmpx = unsafe { std::mem::zeroed() };
    r.ut_type = ut_type;
    r.ut_pid = pid;
    set_field(&mut r.ut_id, id);
    set_field(&mut r.ut_line, line);
    set_field(&mut r.ut_user, user);
    // ut_host left empty (local console). Timestamp via the native timeval;
    // `as _` adapts to the field's width across 32/64-bit targets.
    r.ut_tv.tv_sec = now_secs() as _;
    r.ut_tv.tv_usec = 0 as _;
    r
}

/// View a record as raw bytes for I/O.
fn as_bytes(r: &libc::utmpx) -> &[u8] {
    unsafe { std::slice::from_raw_parts(r as *const libc::utmpx as *const u8, RECSZ) }
}

fn ensure_parent(path: &str) {
    if let Some(parent) = Path::new(path).parent() {
        let _ = sys::mkdir_p(parent, 0o755);
    }
}

/// Append a record to wtmp (the historical log; always grows).
fn append_wtmp(r: &libc::utmpx) {
    ensure_parent(WTMP);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(WTMP) {
        let _ = f.write_all(as_bytes(r));
    }
}

/// Insert or replace a record in utmp, keyed by `ut_line` (the live-sessions
/// table). Reuses a matching line's slot, or the first EMPTY/DEAD slot, or
/// appends — the same placement policy as `pututxline`.
fn put_utmp(r: &libc::utmpx) {
    ensure_parent(UTMP);
    let mut f = match OpenOptions::new().read(true).write(true).create(true).open(UTMP) {
        Ok(f) => f,
        Err(_) => return,
    };

    let mut buf = [0u8; RECSZ];
    let mut idx: u64 = 0;
    let mut reuse: Option<u64> = None; // first EMPTY/DEAD slot we could recycle
    let mut target: Option<u64> = None; // exact ut_line match

    loop {
        match read_record(&mut f, &mut buf) {
            Some(cur) => {
                if cur.ut_line == r.ut_line {
                    target = Some(idx);
                    break;
                }
                if reuse.is_none()
                    && (cur.ut_type == libc::EMPTY || cur.ut_type == libc::DEAD_PROCESS)
                {
                    reuse = Some(idx);
                }
                idx += 1;
            }
            None => break,
        }
    }

    let pos = target.or(reuse).unwrap_or(idx);
    if f.seek(SeekFrom::Start(pos * RECSZ as u64)).is_ok() {
        let _ = f.write_all(as_bytes(r));
    }
}

/// Read exactly one record; `None` at clean EOF or on a short/again read.
fn read_record(f: &mut std::fs::File, buf: &mut [u8; RECSZ]) -> Option<libc::utmpx> {
    let mut filled = 0;
    while filled < RECSZ {
        match f.read(&mut buf[filled..]) {
            Ok(0) => return None, // EOF (possibly mid-record on a truncated file)
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    // `read_unaligned` because the byte buffer has alignment 1.
    Some(unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const libc::utmpx) })
}

// ---------------------------------------------------------------------------
// public API
// ---------------------------------------------------------------------------

/// Record the boot. Truncates utmp (a fresh session table) and appends a
/// BOOT_TIME record to wtmp, the conventional `~`/`reboot` pseudo-line.
pub fn boot() {
    ensure_parent(UTMP);
    // Fresh utmp for this boot.
    let _ = OpenOptions::new().write(true).create(true).truncate(true).open(UTMP);
    let r = record(libc::BOOT_TIME, 0, "~~", "~", "reboot");
    append_wtmp(&r);
}

/// A getty line opened a session: the root shell on `line` has pid `pid`.
pub fn login(line: &str, user: &str, pid: libc::pid_t) {
    let id = line_id(line);
    let r = record(libc::USER_PROCESS, pid, &id, line, user);
    put_utmp(&r);
    append_wtmp(&r);
}

/// The shell on `line` (pid `pid`) exited: mark the slot dead and log it.
pub fn logout(line: &str, pid: libc::pid_t) {
    let id = line_id(line);
    // ut_user cleared for a DEAD_PROCESS record, ut_line retained.
    let r = record(libc::DEAD_PROCESS, pid, &id, line, "");
    put_utmp(&r);
    append_wtmp(&r);
}

/// Record system shutdown/reboot in wtmp (a RUN_LVL `shutdown` pseudo-line).
pub fn shutdown() {
    let r = record(libc::RUN_LVL, unsafe { libc::getpid() }, "~~", "~", "shutdown");
    append_wtmp(&r);
}
