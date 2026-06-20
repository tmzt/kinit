//! TTY allocator (Agent Alpha).
//!
//! Split off early in boot (right after the early mounts, before the sequential
//! queue) so a console login is available immediately rather than blocking on
//! the init scripts. For each configured console
//! it resolves the device (following a symlink with `read_link`), classifies
//! it, configures `termios` per class, and respawns a root shell forever:
//!
//!   * **Serial / USB** (`ttyS*`, `ttyUSB*`, `ttyACM*`, `console`): open
//!     `O_RDWR | O_NOCTTY`, read the *existing* attributes, preserve the baud
//!     rate, and set only `CREAD | CLOCAL`. The respawn loop re-opens the
//!     device each iteration so a cable yank just restarts the shell.
//!
//!   * **Virtual** (`tty[0-9]+`): open the device, reset `termios` to POSIX
//!     sane defaults, claim it as the controlling terminal with
//!     `TIOCSCTTY`, and exec the shell.

use std::collections::HashSet;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::log::{self, Status};
use crate::passwd;
use crate::proc::{self, ChildOps};
use crate::sys;
use crate::utmp;

/// Set once during teardown so the respawn loops drain and exit instead of
/// spawning a fresh shell after the cgroup kill.
static STOP: AtomicBool = AtomicBool::new(false);

/// Signal every allocator loop to stop respawning.
pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

#[derive(Copy, Clone, PartialEq)]
enum Kind {
    Serial,
    Virtual,
    Unknown,
}

/// Serial/USB-style console name prefixes. Beyond the PC-style names, this
/// includes the common ARM/embedded SoC UARTs — PL011 (`ttyAMA*`, used by the
/// QEMU `virt` board and many SoCs), i.MX (`ttymxc*`), OMAP (`ttyO*`), Samsung
/// (`ttySAC*`) — plus the USB **gadget** serial port (`ttyGS*`, exposed by a
/// board running as a USB device via `g_serial`/configfs), so kinit brings up
/// a shell on real boards and over USB-OTG console links, not just PCs.
const SERIAL_PREFIXES: &[&str] = &[
    "ttyS", "ttyUSB", "ttyACM", "ttyGS", "ttyAMA", "ttymxc", "ttyO", "ttySAC", "ttyMV",
];

/// Classify a resolved device by its basename.
fn classify(devname: &str) -> Kind {
    if devname == "console" || SERIAL_PREFIXES.iter().any(|p| devname.starts_with(p)) {
        return Kind::Serial;
    }
    if let Some(rest) = devname.strip_prefix("tty") {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return Kind::Virtual;
        }
    }
    Kind::Unknown
}

/// The configured console list. Read from `/etc/kinit/consoles` (one device
/// name per line, comments with `#`). Falls back to the kernel's own console
/// list in `/sys/class/tty/console/active`, then to `console`.
fn console_list() -> Vec<String> {
    if let Some(bytes) = sys::read_file_opt(Path::new("/etc/kinit/consoles")) {
        let text = String::from_utf8_lossy(&bytes);
        let v: Vec<String> = text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_string())
            .collect();
        if !v.is_empty() {
            return v;
        }
    }
    if let Some(bytes) = sys::read_file_opt(Path::new("/sys/class/tty/console/active")) {
        let text = String::from_utf8_lossy(&bytes);
        let v: Vec<String> = text.split_whitespace().map(|s| s.to_string()).collect();
        if !v.is_empty() {
            return v;
        }
    }
    vec!["console".to_string()]
}

/// Resolve `/dev/<name>`, following one level of symlink, and return
/// `(device_path, resolved_basename)`.
fn resolve(name: &str) -> (PathBuf, String) {
    let dev = PathBuf::from("/dev").join(name);
    match std::fs::read_link(&dev) {
        Ok(target) => {
            // A relative symlink resolves against /dev.
            let resolved = if target.is_absolute() {
                target
            } else {
                PathBuf::from("/dev").join(target)
            };
            let base = resolved
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| name.to_string());
            (resolved, base)
        }
        Err(_) => (dev, name.to_string()),
    }
}

/// Consoles that already have a running allocator thread, so a reload never
/// double-spawns a getty for one that is already being serviced.
fn running_consoles() -> &'static Mutex<HashSet<String>> {
    static R: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Launch one allocator thread per configured console. Returns immediately;
/// the threads run for the life of PID 1.
pub fn spawn_allocator() {
    log::banner("tty allocator");
    for name in console_list() {
        start_console(name);
    }
}

/// Start an allocator thread for `name` unless one is already running for it.
/// Returns true if a new thread was spawned.
fn start_console(name: String) -> bool {
    {
        let mut set = running_consoles().lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(name.clone()) {
            return false;
        }
    }
    let _ = std::thread::Builder::new()
        .name(format!("kinit-tty-{name}"))
        .spawn(move || allocator_loop(&name));
    true
}

/// Re-read the consoles list and start gettys for any newly-configured
/// consoles. Existing console gettys are left running untouched — a reload
/// never brings a console down.
pub fn reload() {
    let added = console_list().into_iter().filter(|n| start_console(n.clone())).count();
    log::console(Status::Info, &format!("tty: console reload ({added} new getty/ies)"));
}

fn allocator_loop(name: &str) {
    let (dev, base) = resolve(name);
    let kind = classify(&base);
    if kind == Kind::Unknown {
        log::console(Status::Warn, &format!("tty {name}: unrecognized class; skipping"));
        return;
    }

    // Resolve the login shell + environment from the passwd database (root for
    // the console getty), reused across every respawn. The shell is exec'd as a
    // login shell: argv[0] carries a leading '-' (e.g. "-bash").
    let login = passwd::login(0);
    let (_env, envp) = proc::build_env(&[
        ("PATH", "/sbin:/usr/sbin:/bin:/usr/bin"),
        ("TERM", if kind == Kind::Serial { "vt100" } else { "linux" }),
        ("HOME", &login.home),
        ("USER", &login.name),
        ("LOGNAME", &login.name),
        ("SHELL", &login.path),
    ]);
    let prog = login.prog;
    let argv = vec![login.arg0];
    let user = login.name;
    log::console(
        Status::Info,
        &format!(
            "tty {name}: login shell {} as {}",
            prog.to_string_lossy(),
            argv[0].to_string_lossy()
        ),
    );

    while !stopping() {
        let fd = match open_console(&dev, kind) {
            Some(fd) => fd,
            None => {
                // Device not present yet (USB still enumerating); brief wait.
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
        };

        let ops = ChildOps {
            stdin: Some(fd),
            stdout: Some(fd),
            stderr: Some(fd),
            // setsid + ctty give the shell a controlling terminal as session
            // leader — the prerequisite for job control. We do this for BOTH
            // serial and virtual lines: the device is opened O_NOCTTY so PID 1
            // never acquires it, then the child claims fd 0 via TIOCSCTTY.
            setsid: true,
            ctty: Some(0),
        };

        // One-line welcome/identification banner before the shell prompt,
        // in the conventional issue order: <sysname> <release> <machine> -
        // <hostname> on <tty>.
        emit_banner(fd, &base);

        match proc::spawn_prog(&prog, &argv, &envp, ops) {
            Ok(child) => {
                // Parent does not need the device fd while the shell owns it.
                unsafe { libc::close(fd) };
                // Login accounting: a session opened on this line.
                utmp::login(&base, &user, child.pid);
                let exit = child.slot.wait();
                utmp::logout(&base, child.pid);
                log::console(Status::Info, &format!("tty {name}: shell exited ({exit:?}), respawning"));
            }
            Err(e) => {
                unsafe { libc::close(fd) };
                log::console(Status::Fail, &format!("tty {name}: shell spawn failed: {e}"));
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
    log::console(Status::Info, &format!("tty {name}: allocator stopped"));
}

/// Open and configure the console device for its class, returning a ready fd.
fn open_console(dev: &Path, kind: Kind) -> Option<RawFd> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    // O_NONBLOCK avoids blocking on carrier for serial lines before CLOCAL is
    // set; we clear it once termios is configured.
    let flags = libc::O_NOCTTY | libc::O_NONBLOCK;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(flags)
        .open(dev)
        .ok()?;
    let fd = file.as_raw_fd();
    std::mem::forget(file); // fd lifetime is managed manually below

    match kind {
        Kind::Serial => configure_serial(fd),
        Kind::Virtual => configure_virtual(fd),
        Kind::Unknown => {}
    }

    // Clear O_NONBLOCK now that the line is configured.
    unsafe {
        let cur = libc::fcntl(fd, libc::F_GETFL);
        if cur >= 0 {
            libc::fcntl(fd, libc::F_SETFL, cur & !libc::O_NONBLOCK);
        }
    }
    Some(fd)
}

/// Serial/USB: preserve the inherited baud rate; force only the essentials so
/// the line stays usable regardless of modem-control wiring.
fn configure_serial(fd: RawFd) {
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tio) != 0 {
            return; // not a tty (or vanished); the shell still gets the fd
        }
        // CLOCAL: ignore modem control lines (don't hang on DCD).
        // CREAD : enable the receiver.
        tio.c_cflag |= libc::CLOCAL | libc::CREAD;
        // Deliberately do NOT touch the speed bits — keep the existing baud.
        let _ = libc::tcsetattr(fd, libc::TCSANOW, &tio);
    }
}

/// Virtual terminal: wipe termios to POSIX-sane interactive defaults. The
/// controlling-terminal claim is performed in the child after `setsid`
/// (see [`ChildOps::ctty`]), never here in PID 1.
fn configure_virtual(fd: RawFd) {
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        // Start from a fully-zeroed struct and set sane interactive flags.
        tio.c_iflag = libc::ICRNL | libc::IXON | libc::BRKINT | libc::IMAXBEL;
        tio.c_oflag = libc::OPOST | libc::ONLCR;
        tio.c_cflag = libc::CS8 | libc::CREAD | libc::HUPCL | libc::B38400;
        tio.c_lflag = libc::ISIG
            | libc::ICANON
            | libc::ECHO
            | libc::ECHOE
            | libc::ECHOK
            | libc::ECHOCTL
            | libc::ECHOKE
            | libc::IEXTEN;
        set_sane_cc(&mut tio);
        let _ = libc::cfsetispeed(&mut tio, libc::B38400);
        let _ = libc::cfsetospeed(&mut tio, libc::B38400);
        let _ = libc::tcsetattr(fd, libc::TCSANOW, &tio);
    }
}

/// Write a one-line system banner to the tty device before the login shell,
/// e.g. `Linux 6.18.35 armv7l - kinit-armhf on ttyAMA0`. Sourced from
/// `uname(2)` (which carries the hostname as `nodename`) plus the tty name.
fn emit_banner(fd: RawFd, tty: &str) {
    let (sysname, nodename, release, machine) = sys::uname();
    let host = if nodename.is_empty() { "localhost".to_string() } else { nodename };
    let line = format!("\r\n{sysname} {release} {machine} - {host} on {tty}\r\n\r\n");
    let bytes = line.as_bytes();
    unsafe {
        libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
    }
}

/// Populate the POSIX-default control characters (^C, ^D, ^U, ^H, ...).
fn set_sane_cc(tio: &mut libc::termios) {
    tio.c_cc[libc::VINTR] = 3; // ^C
    tio.c_cc[libc::VQUIT] = 28; // ^\
    tio.c_cc[libc::VERASE] = 127; // DEL
    tio.c_cc[libc::VKILL] = 21; // ^U
    tio.c_cc[libc::VEOF] = 4; // ^D
    tio.c_cc[libc::VSTART] = 17; // ^Q
    tio.c_cc[libc::VSTOP] = 19; // ^S
    tio.c_cc[libc::VSUSP] = 26; // ^Z
    tio.c_cc[libc::VMIN] = 1;
    tio.c_cc[libc::VTIME] = 0;
}
