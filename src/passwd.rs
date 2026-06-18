//! Passwd-database resolution for the console getty (Agent Alpha).
//!
//! The TTY allocator drops into a *root* shell, but which shell (and the login
//! environment) must come from the passwd database, not a hardcoded path — a
//! board may use `/bin/ash`, `/bin/bash`, etc. We resolve it with
//! `getpwuid_r`, the reentrant lookup that `getent passwd` wraps (unlike musl's
//! stubbed utmp functions, the passwd lookup is real and reads `/etc/passwd`).
//! On any failure we parse `/etc/passwd` directly, then fall back to `/bin/sh`.
//!
//! The shell is exec'd as a **login shell**: `argv[0]` is the basename with a
//! leading `-` (e.g. `-bash`), the convention every Bourne-family shell uses to
//! decide it is a login shell and source the login profile.

use std::ffi::{CStr, CString};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const DEFAULT_SHELL: &str = "/bin/sh";

/// A resolved login: the program to exec, the login `argv[0]`, and the
/// environment values that belong with it.
pub struct Login {
    pub prog: CString, // e.g. "/bin/bash"
    pub arg0: CString, // e.g. "-bash"
    pub path: String,  // shell path, for $SHELL
    pub home: String,  // $HOME (pw_dir)
    pub name: String,  // $USER / $LOGNAME (pw_name)
}

struct Pw {
    name: String,
    home: String,
    shell: String,
}

/// Resolve the login for `uid` (0 for the console getty).
pub fn login(uid: libc::uid_t) -> Login {
    let pw = pw_via_getpwuid(uid).or_else(|| pw_via_file(uid));

    let name = pick(pw.as_ref().map(|p| p.name.as_str()), || default_name(uid));
    let home = pick(pw.as_ref().map(|p| p.home.as_str()), || default_home(uid));
    let shell_pref = pick(pw.as_ref().map(|p| p.shell.as_str()), || DEFAULT_SHELL.to_string());

    // Never hand out a shell we cannot actually exec — fall back to /bin/sh so
    // a stale passwd entry doesn't produce a tight exec-fail respawn loop.
    let shell = if is_executable(Path::new(&shell_pref)) {
        shell_pref
    } else {
        DEFAULT_SHELL.to_string()
    };

    let base = Path::new(&shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sh");

    Login {
        prog: cstr_or(&shell, DEFAULT_SHELL),
        arg0: cstr_or(&format!("-{base}"), "-sh"),
        path: shell,
        home,
        name,
    }
}

fn pick(found: Option<&str>, default: impl FnOnce() -> String) -> String {
    match found {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => default(),
    }
}

fn default_name(uid: libc::uid_t) -> String {
    if uid == 0 {
        "root".to_string()
    } else {
        format!("uid{uid}")
    }
}

fn default_home(uid: libc::uid_t) -> String {
    if uid == 0 {
        "/root".to_string()
    } else {
        "/".to_string()
    }
}

fn cstr_or(s: &str, fallback: &str) -> CString {
    CString::new(s).unwrap_or_else(|_| CString::new(fallback).expect("static fallback is NUL-free"))
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

/// Look the user up via `getpwuid_r`. The reentrant form is thread-safe, which
/// matters because each console runs its allocator in its own thread.
fn pw_via_getpwuid(uid: libc::uid_t) -> Option<Pw> {
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = [0 as libc::c_char; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() {
            return None;
        }
        // The string pointers reference `buf`, which is still alive here.
        let read = |p: *const libc::c_char| -> String {
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        Some(Pw {
            name: read(pwd.pw_name),
            home: read(pwd.pw_dir),
            shell: read(pwd.pw_shell),
        })
    }
}

/// Fallback: parse `/etc/passwd` (`name:passwd:uid:gid:gecos:home:shell`).
fn pw_via_file(uid: libc::uid_t) -> Option<Pw> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    for line in text.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() < 7 {
            continue;
        }
        if f[2].parse::<libc::uid_t>().ok() == Some(uid) {
            return Some(Pw {
                name: f[0].to_string(),
                home: f[5].to_string(),
                shell: f[6].trim().to_string(),
            });
        }
    }
    None
}
