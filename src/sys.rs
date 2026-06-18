//! Shared low-level syscall helpers.
//!
//! Every other module leans on these thin wrappers so that the `unsafe` FFI
//! surface against `libc` stays auditable and centralized. Nothing here
//! allocates beyond what `std` strictly requires; the hot paths operate on
//! borrowed slices and stack buffers.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Convert a filesystem path into a NUL-terminated C string for FFI.
/// Returns `None` if the path contains an interior NUL byte.
pub fn cpath(p: &Path) -> Option<CString> {
    CString::new(p.as_os_str().as_bytes()).ok()
}

/// Convert a `&str` into a NUL-terminated C string for FFI.
pub fn cstr(s: &str) -> Option<CString> {
    CString::new(s.as_bytes()).ok()
}

/// The last OS error, captured immediately after a failing syscall.
pub fn last_err() -> io::Error {
    io::Error::last_os_error()
}

/// `mkdir(2)` that tolerates an already-existing directory, recursively
/// creating parents. We avoid `std::fs::create_dir_all` in the earliest boot
/// window because it pulls in a heavier path-canonicalization machinery; this
/// keeps the syscall sequence explicit and predictable on a bare rootfs.
pub fn mkdir_p(path: &Path, mode: libc::mode_t) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let mut acc = std::path::PathBuf::new();
    for comp in path.components() {
        acc.push(comp);
        let c = match cpath(&acc) {
            Some(c) => c,
            None => return Err(io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in path")),
        };
        let r = unsafe { libc::mkdir(c.as_ptr(), mode) };
        if r != 0 {
            let e = last_err();
            if e.raw_os_error() != Some(libc::EEXIST) {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Thin `mount(2)` wrapper. `data` is the raw mount option string (e.g.
/// "mode=0755"); pass `None` for filesystems that take no options.
pub fn mount(
    source: &str,
    target: &Path,
    fstype: &str,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let c_src = cstr(source).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad source"))?;
    let c_tgt = cpath(target).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad target"))?;
    let c_fs = cstr(fstype).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad fstype"))?;
    let c_data = match data {
        Some(d) => Some(cstr(d).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad data"))?),
        None => None,
    };
    let data_ptr = c_data
        .as_ref()
        .map(|c| c.as_ptr() as *const libc::c_void)
        .unwrap_or(std::ptr::null());

    let r = unsafe {
        libc::mount(
            c_src.as_ptr(),
            c_tgt.as_ptr(),
            c_fs.as_ptr(),
            flags,
            data_ptr,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(last_err())
    }
}

/// `umount2(2)` with the supplied flags (e.g. `MNT_DETACH` for lazy unmount).
pub fn umount2(target: &str, flags: libc::c_int) -> io::Result<()> {
    let c_tgt = cstr(target).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad target"))?;
    let r = unsafe { libc::umount2(c_tgt.as_ptr(), flags) };
    if r == 0 {
        Ok(())
    } else {
        Err(last_err())
    }
}

/// Force-flush all in-flight filesystem buffers to stable storage.
pub fn sync() {
    unsafe { libc::sync() };
}

/// Block (or unblock) a set of signals process-wide for the calling thread.
/// Spawned threads inherit the calling thread's mask, so configuring this on
/// the main thread before launching workers gives every thread the same mask.
pub fn block_signal(signum: libc::c_int) -> io::Result<()> {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, signum);
        let r = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r));
        }
    }
    Ok(())
}

/// Best-effort read of a whole small file into a `Vec<u8>`. Returns `None`
/// when the file is absent or unreadable — callers in the boot path treat a
/// missing file as "skip this step" rather than a hard error.
pub fn read_file_opt(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path).ok()
}

/// System identification from `uname(2)`. Returns `(sysname, nodename,
/// release, machine)` — i.e. the equivalent of `uname -s`, the hostname,
/// `uname -r`, and `uname -m`.
pub fn uname() -> (String, String, String, String) {
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) != 0 {
            return ("Linux".into(), String::new(), String::new(), String::new());
        }
        let field = |a: &[libc::c_char]| -> String {
            let bytes: Vec<u8> = a.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        (
            field(&u.sysname),
            field(&u.nodename),
            field(&u.release),
            field(&u.machine),
        )
    }
}
