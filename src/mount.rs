//! Early synchronous init phase (Agent Alpha).
//!
//! These steps run before any script or thread is spawned. They establish the
//! pseudo-filesystems the rest of the system assumes exist, bring up the
//! supervisor cgroup root, seed the RNG, and apply the hostname. Failures are
//! logged but generally non-fatal — a board missing `debugfs` should still
//! reach a usable shell.

use std::ffi::CString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::log::{self, KLevel, Status};
use crate::proc::{self, ChildOps, Exit};
use crate::sys;

/// One entry in the early mount table.
struct MountSpec {
    source: &'static str,
    target: &'static str,
    fstype: &'static str,
    flags: libc::c_ulong,
    data: Option<&'static str>,
}

/// The fixed early mount sequence, in dependency order. `/dev` must come first
/// so device nodes (including `/dev/console` and `/dev/kmsg`) exist; `/proc`
/// and `/sys` follow; the debug/cgroup/config mounts hang off `/sys`.
const EARLY_MOUNTS: &[MountSpec] = &[
    MountSpec { source: "devtmpfs", target: "/dev",              fstype: "devtmpfs", flags: libc::MS_NOSUID,                      data: Some("mode=0755") },
    MountSpec { source: "proc",     target: "/proc",             fstype: "proc",     flags: libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV, data: None },
    MountSpec { source: "sysfs",    target: "/sys",              fstype: "sysfs",    flags: libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV, data: None },
    MountSpec { source: "debugfs",  target: "/sys/kernel/debug", fstype: "debugfs",  flags: libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV, data: None },
    MountSpec { source: "cgroup2",  target: "/sys/fs/cgroup",    fstype: "cgroup2",  flags: libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV, data: Some("nsdelegate") },
    MountSpec { source: "configfs", target: "/sys/kernel/config",fstype: "configfs", flags: libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV, data: None },
];

/// Path of the supervisor cgroup root that all managed processes live under.
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup/kinit";
/// Persisted RNG seed file on durable storage.
pub const SEED_FILE: &str = "/var/run/random";

/// Run every early-boot step. Returns nothing — individual failures are
/// surfaced on the console and (for serious ones) the kernel ring buffer.
pub fn early_init() {
    log::banner("kinit early init");
    mount_pseudo_filesystems();
    check_and_remount_root();
    create_cgroup_root();
    mount_run();
    seed_entropy();
    apply_hostname();
}

fn mount_pseudo_filesystems() {
    for m in EARLY_MOUNTS {
        let target = Path::new(m.target);
        // The mount point itself must exist. On a freshly-unpacked initramfs
        // these directories are usually present, but creating them is cheap
        // and idempotent.
        let _ = sys::mkdir_p(target, 0o755);
        match sys::mount(m.source, target, m.fstype, m.flags, m.data) {
            Ok(()) => log::console(Status::Ok, &format!("mounted {} on {}", m.fstype, m.target)),
            Err(e) => {
                // EBUSY means it is already mounted (e.g. initramfs handed us
                // /dev). That is fine and we report it as informational.
                if e.raw_os_error() == Some(libc::EBUSY) {
                    log::console(Status::Info, &format!("{} already mounted on {}", m.fstype, m.target));
                } else {
                    log::console(Status::Warn, &format!("mount {} on {} failed: {e}", m.fstype, m.target));
                    log::kmsg(KLevel::Warning, &format!("mount {} on {} failed: {e}", m.fstype, m.target));
                }
            }
        }
    }
}

/// Filesystem types that are in-memory or inherently read-only: there is
/// nothing to fsck and `/` cannot (or must not) be remounted read-write.
fn is_unfsckable(fstype: &str) -> bool {
    matches!(
        fstype,
        "rootfs"
            | "ramfs"
            | "tmpfs"
            | "overlay"
            | "squashfs"
            | "erofs"
            | "cramfs"
            | "iso9660"
            | "9p"
            | "nfs"
            | "nfs4"
            | "virtiofs"
    )
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

/// The `/proc/mounts` entry for `/`: `(source_device, fstype, options)`.
fn root_mount_entry() -> Option<(String, String, String)> {
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    parse_root_entry(&mounts)
}

/// Pure parser for [`root_mount_entry`]. Returns the *last* line whose mount
/// point is `/`, which is the filesystem currently topmost at `/` (e.g. the
/// real root mounted over an initramfs `rootfs`).
fn parse_root_entry(mounts: &str) -> Option<(String, String, String)> {
    let mut found = None;
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 4 && f[1] == "/" {
            found = Some((f[0].to_string(), f[2].to_string(), f[3].to_string()));
        }
    }
    found
}

/// True if the comma-separated mount option list marks the filesystem
/// read-only.
fn opts_read_only(options: &str) -> bool {
    options.split(',').any(|o| o == "ro")
}

/// Check the root filesystem (while it is still read-only) and remount it
/// read-write. The kernel hands PID 1 a read-only `/`; this is where it becomes
/// writable for the rest of boot.
fn check_and_remount_root() {
    let (source, fstype, options) = match root_mount_entry() {
        Some(e) => e,
        None => {
            log::console(Status::Warn, "could not locate / in /proc/mounts; skipping root check");
            return;
        }
    };

    // Initramfs / pseudo / read-only roots: nothing to do.
    if source == "none" || source.is_empty() || is_unfsckable(&fstype) {
        log::console(Status::Info, &format!("root is {fstype} (in-memory/ro); skipping fsck + rw remount"));
        return;
    }

    let mounted_ro = opts_read_only(&options);
    if !mounted_ro {
        log::console(Status::Info, &format!("root {source} ({fstype}) already rw; skipping fsck"));
        return;
    }

    // fsck is only safe on a read-only (or unmounted) filesystem, which is
    // exactly our state here.
    run_fsck(&source, &fstype);

    // Remount read-write: MS_REMOUNT without MS_RDONLY.
    match sys::mount(&source, Path::new("/"), &fstype, libc::MS_REMOUNT, None) {
        Ok(()) => log::console(Status::Ok, &format!("remounted / read-write ({source})")),
        Err(e) => {
            log::console(Status::Fail, &format!("remount / read-write failed: {e}"));
            log::kmsg(KLevel::Err, &format!("remount / rw failed: {e}"));
        }
    }
}

/// Invoke the appropriate `fsck` in preen mode (`-p`: auto-repair safe issues)
/// on `source`, preferring the filesystem-specific `fsck.<type>` and falling
/// back to the generic `fsck`. Interprets fsck's exit-code bitmask.
fn run_fsck(source: &str, fstype: &str) {
    let specific = format!("/sbin/fsck.{fstype}");
    let argv_strs: Vec<String> = if is_executable(Path::new(&specific)) {
        vec![specific, "-p".into(), source.to_string()]
    } else if is_executable(Path::new("/sbin/fsck")) {
        vec!["/sbin/fsck".into(), "-T".into(), "-p".into(), source.to_string()]
    } else {
        log::console(Status::Warn, &format!("no fsck.{fstype} (or /sbin/fsck); skipping root check"));
        return;
    };

    let argv: Vec<CString> = match argv_strs.iter().map(|s| CString::new(s.as_str())).collect() {
        Ok(v) => v,
        Err(_) => return,
    };
    let (_env, envp) = proc::build_env(&[("PATH", "/sbin:/usr/sbin:/bin:/usr/bin")]);

    log::console(Status::Info, &format!("fsck {source} ({fstype})"));
    // Default ChildOps: child inherits PID 1's console fds, so fsck progress
    // and any repair messages land on the boot console.
    match proc::spawn(&argv, &envp, ChildOps::default()) {
        Ok(child) => interpret_fsck(source, child.slot.wait()),
        Err(e) => log::console(Status::Warn, &format!("fsck spawn failed: {e}")),
    }
}

/// Map fsck's exit code (a bitmask) to a status line. Bit 0 = errors
/// corrected, bit 1 = reboot recommended, bit >= 2 (value >= 4) = serious.
fn interpret_fsck(source: &str, exit: Exit) {
    match exit {
        Exit::Code(0) => log::console(Status::Ok, &format!("fsck {source}: clean")),
        Exit::Code(c) if c < 4 => {
            log::console(Status::Ok, &format!("fsck {source}: errors corrected (code {c})"));
            if c & 2 != 0 {
                log::kmsg(KLevel::Crit, &format!("fsck {source} corrected errors; reboot recommended"));
            }
        }
        Exit::Code(c) => {
            log::console(Status::Fail, &format!("fsck {source}: uncorrected errors (code {c})"));
            log::kmsg(KLevel::Err, &format!("fsck {source} returned {c}; root may be unsafe"));
        }
        Exit::Signal(s) => {
            log::console(Status::Fail, &format!("fsck {source}: killed by signal {s}"));
            log::kmsg(KLevel::Err, &format!("fsck {source} killed by signal {s}"));
        }
    }
}

fn create_cgroup_root() {
    match sys::mkdir_p(Path::new(CGROUP_ROOT), 0o755) {
        Ok(()) => {
            // Delegate the controllers we care about into the subtree so that
            // per-daemon child cgroups can enable them.
            let _ = std::fs::write(
                format!("{CGROUP_ROOT}/../cgroup.subtree_control"),
                "+memory +pids +cpu",
            );
            // Create the daemons container up front.
            let _ = sys::mkdir_p(Path::new(&format!("{CGROUP_ROOT}/daemons")), 0o755);
            let _ = std::fs::write(format!("{CGROUP_ROOT}/cgroup.subtree_control"), "+memory +pids +cpu");
            log::console(Status::Ok, "created supervisor cgroup /sys/fs/cgroup/kinit");
        }
        Err(e) => {
            log::console(Status::Warn, &format!("cgroup root create failed: {e}"));
            log::kmsg(KLevel::Err, &format!("cgroup root create failed: {e}"));
        }
    }
}

fn mount_run() {
    let run = Path::new("/run");
    let _ = sys::mkdir_p(run, 0o755);
    match sys::mount("tmpfs", run, "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755,size=10%")) {
        Ok(()) => log::console(Status::Ok, "mounted tmpfs on /run"),
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
            log::console(Status::Info, "/run already mounted")
        }
        Err(e) => log::console(Status::Warn, &format!("mount /run failed: {e}")),
    }
    // PID file directory for managed services.
    let _ = sys::mkdir_p(Path::new("/run/kinit"), 0o755);
}

/// Seed the kernel CSPRNG from the on-disk seed, if one survived the last
/// shutdown. Writing the bytes to `/dev/urandom` mixes them into the pool
/// (it does not, by itself, credit entropy — that is acceptable for an early
/// best-effort reseed).
fn seed_entropy() {
    let seed = Path::new(SEED_FILE);
    match sys::read_file_opt(seed) {
        Some(bytes) if !bytes.is_empty() => {
            match std::fs::OpenOptions::new().write(true).open("/dev/urandom") {
                Ok(mut dev) => {
                    use std::io::Write;
                    match dev.write_all(&bytes) {
                        Ok(()) => log::console(Status::Ok, &format!("seeded RNG with {} bytes", bytes.len())),
                        Err(e) => log::console(Status::Warn, &format!("RNG seed write failed: {e}")),
                    }
                }
                Err(e) => log::console(Status::Warn, &format!("open /dev/urandom failed: {e}")),
            }
        }
        _ => log::console(Status::Info, "no RNG seed file present; skipping reseed"),
    }
}

/// Read `/etc/hostname`, trim surrounding whitespace, and apply it with the
/// `sethostname(2)` syscall.
fn apply_hostname() {
    let raw = match sys::read_file_opt(Path::new("/etc/hostname")) {
        Some(b) => b,
        None => {
            log::console(Status::Info, "no /etc/hostname; leaving kernel default");
            return;
        }
    };
    let text = String::from_utf8_lossy(&raw);
    let name = text.trim();
    if name.is_empty() {
        log::console(Status::Info, "empty /etc/hostname; leaving kernel default");
        return;
    }
    let r = unsafe { libc::sethostname(name.as_ptr() as *const libc::c_char, name.len()) };
    if r == 0 {
        log::console(Status::Ok, &format!("hostname set to '{name}'"));
    } else {
        let e = sys::last_err();
        log::console(Status::Warn, &format!("sethostname('{name}') failed: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_real_root_over_initramfs_rootfs() {
        // The kernel's initramfs `rootfs` line precedes the real root mounted
        // on top of it; we must select the latter.
        let m = "rootfs / rootfs rw 0 0\n\
                 /dev/vda2 / ext4 ro,relatime 0 0\n\
                 proc /proc proc rw,nosuid 0 0\n";
        let (src, fs, opts) = parse_root_entry(m).unwrap();
        assert_eq!(src, "/dev/vda2");
        assert_eq!(fs, "ext4");
        assert!(opts_read_only(&opts));
    }

    #[test]
    fn detects_rw_root() {
        let m = "/dev/sda1 / ext4 rw,relatime 0 0\n";
        let (_, _, opts) = parse_root_entry(m).unwrap();
        assert!(!opts_read_only(&opts));
    }

    #[test]
    fn no_root_line_yields_none() {
        assert!(parse_root_entry("proc /proc proc rw 0 0\nsysfs /sys sysfs rw 0 0\n").is_none());
    }

    #[test]
    fn unfsckable_classification() {
        for fs in ["rootfs", "ramfs", "tmpfs", "overlay", "squashfs", "erofs", "nfs4"] {
            assert!(is_unfsckable(fs), "{fs} should be skipped");
        }
        for fs in ["ext4", "ext2", "xfs", "btrfs", "f2fs"] {
            assert!(!is_unfsckable(fs), "{fs} should be fsck-able");
        }
    }

    #[test]
    fn ro_only_matches_whole_token() {
        // "errors" contains "ro" as a substring but must not be treated as ro.
        assert!(!opts_read_only("rw,errors=remount-ro,relatime"));
        assert!(opts_read_only("ro,nosuid"));
    }
}
