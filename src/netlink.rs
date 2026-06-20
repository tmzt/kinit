//! Network-device hotplug monitor (Agent Alpha).
//!
//! A dedicated thread watches the kernel's `rtnetlink` link group
//! (`RTMGRP_LINK`) — the same event stream `ip monitor link` consumes — and
//! runs a per-interface hook on add/update/remove. No async runtime: a single
//! blocking `recv()` loop, exactly like the reaper and TTY threads.
//!
//! ## Event model
//!
//! * `RTM_NEWLINK` for an ifindex we have not seen  → **add**
//! * `RTM_NEWLINK` for an ifindex we already track  → **update**  (up/down,
//!   carrier, rename, …)
//! * `RTM_DELLINK`                                  → **remove**
//!
//! At startup we issue an `RTM_GETLINK` dump so interfaces already present
//! (coldplug) are delivered as **add** events — otherwise a NIC that probed
//! before we bound the socket would be missed. On `ENOBUFS` (multicast
//! overflow) we re-dump to resynchronize.
//!
//! ## Hook contract
//!
//! For interface `IFNAME`, kinit runs `/etc/kinit/_netdev/<IFNAME>` or
//! `/etc/kinit/_netdev/<IFNAME>.sh` (whichever is executable) with the
//! environment `EVENT` (add|update|remove), `IFNAME`, and `IFIDX` set. If no
//! such hook exists, the event is ignored.

use std::collections::HashSet;
use std::ffi::CString;
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::log::{self, KLevel, LogSink, Status};
use crate::proc::{self, ChildOps};
use crate::sys;

pub const NETDEV_DIR: &str = "/etc/kinit/_netdev";

/// The monitor's netlink socket fd, published so [`reload`] can issue a dump
/// from another thread (the listener loop). `-1` until the monitor binds.
static SOCK: AtomicI32 = AtomicI32::new(-1);

/// Interface indices already announced as "added", shared so the monitor
/// classifies events and [`reload`] can reset it.
fn seen() -> &'static Mutex<HashSet<i32>> {
    static S: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashSet::new()))
}

/// `struct rtattr` — not provided by the `libc` crate, so we declare it.
#[repr(C)]
struct RtAttr {
    rta_len: libc::c_ushort,
    rta_type: libc::c_ushort,
}

const fn align4(len: usize) -> usize {
    (len + 3) & !3
}

/// Page-sized, 4-byte-aligned receive buffer. The alignment matters: netlink
/// messages are read in place as `#[repr(C)]` structs with `u32` fields, so the
/// backing storage must be at least 4-byte aligned (a bare `[u8; N]` is not).
#[repr(align(4))]
struct RecvBuf([u8; 8192]);

/// Spawn the monitor thread. Runs for the life of PID 1.
pub fn spawn_monitor() {
    log::banner("netdev monitor");
    let _ = std::thread::Builder::new()
        .name("kinit-netlink".into())
        .spawn(monitor_loop);
}

fn monitor_loop() {
    let fd = match open_link_socket() {
        Ok(fd) => fd,
        Err(e) => {
            log::console(Status::Warn, &format!("netdev monitor disabled: {e}"));
            return;
        }
    };
    // Publish the fd so reload() can re-dump from the listener thread.
    SOCK.store(fd, Ordering::SeqCst);

    // Coldplug: enumerate existing interfaces as add events.
    if let Err(e) = request_dump(fd) {
        log::console(Status::Warn, &format!("netdev link dump failed: {e}"));
    }

    let mut buf = RecvBuf([0u8; 8192]);
    loop {
        let n = unsafe {
            libc::recv(fd, buf.0.as_mut_ptr() as *mut libc::c_void, buf.0.len(), 0)
        };
        if n < 0 {
            let e = sys::last_err();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ENOBUFS) => {
                    // Multicast overflow: we may have dropped messages, so the
                    // seen-set could be stale — re-dump to resynchronize.
                    log::kmsg(KLevel::Warning, "netlink link overflow; re-dumping");
                    seen().lock().unwrap_or_else(|e| e.into_inner()).clear();
                    let _ = request_dump(fd);
                    continue;
                }
                _ => {
                    log::console(Status::Warn, &format!("netlink recv: {e}"));
                    return;
                }
            }
        }
        if n == 0 {
            continue;
        }
        unsafe { parse_messages(&buf.0[..n as usize]) };
    }
}

/// Re-apply the `_netdev` hooks to the current set of links (a SIGHUP reload).
/// The seen-set is cleared and a fresh dump requested, so every present
/// interface is re-announced as an `add` against the (possibly updated) hook
/// directory. This only ever emits NEWLINK-derived events — it never
/// synthesizes a remove, so no interface is brought down.
pub fn reload() {
    let fd = SOCK.load(Ordering::SeqCst);
    if fd < 0 {
        return;
    }
    seen().lock().unwrap_or_else(|e| e.into_inner()).clear();
    match request_dump(fd) {
        Ok(()) => log::console(Status::Info, "netdev: reloaded (_netdev re-applied to current links)"),
        Err(e) => log::console(Status::Warn, &format!("netdev reload failed: {e}")),
    }
}

/// Open and bind an `NETLINK_ROUTE` socket subscribed to the link group.
fn open_link_socket() -> std::io::Result<RawFd> {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        return Err(sys::last_err());
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_groups = libc::RTMGRP_LINK as u32;
    let r = unsafe {
        libc::bind(
            fd,
            &addr as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if r < 0 {
        let e = sys::last_err();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    Ok(fd)
}

/// Send an `RTM_GETLINK` dump request to enumerate all current interfaces.
fn request_dump(fd: RawFd) -> std::io::Result<()> {
    #[repr(C)]
    struct LinkDumpReq {
        nlh: libc::nlmsghdr,
        ifi: libc::ifinfomsg,
    }
    let mut req: LinkDumpReq = unsafe { std::mem::zeroed() };
    req.nlh.nlmsg_len = std::mem::size_of::<LinkDumpReq>() as u32;
    req.nlh.nlmsg_type = libc::RTM_GETLINK;
    req.nlh.nlmsg_flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
    req.nlh.nlmsg_seq = 1;
    req.ifi.ifi_family = libc::AF_UNSPEC as libc::c_uchar;

    let r = unsafe {
        libc::send(
            fd,
            &req as *const _ as *const libc::c_void,
            std::mem::size_of::<LinkDumpReq>(),
            0,
        )
    };
    if r < 0 {
        Err(sys::last_err())
    } else {
        Ok(())
    }
}

/// Walk a received buffer of concatenated netlink messages.
unsafe fn parse_messages(buf: &[u8]) {
    let hdrlen = align4(std::mem::size_of::<libc::nlmsghdr>());
    let mut off = 0usize;
    while buf.len() - off >= hdrlen {
        let nlh = &*(buf.as_ptr().add(off) as *const libc::nlmsghdr);
        let len = nlh.nlmsg_len as usize;
        if len < hdrlen || off + len > buf.len() {
            break;
        }
        match nlh.nlmsg_type {
            libc::RTM_NEWLINK | libc::RTM_DELLINK => {
                handle_link(&buf[off..off + len], nlh.nlmsg_type)
            }
            _ => {} // NLMSG_DONE / NLMSG_ERROR / others: ignore
        }
        off += align4(len);
    }
}

/// Decode one RTM_NEWLINK/RTM_DELLINK message and dispatch the hook.
unsafe fn handle_link(msg: &[u8], mtype: u16) {
    let hdrlen = align4(std::mem::size_of::<libc::nlmsghdr>());
    let ifi = &*(msg.as_ptr().add(hdrlen) as *const libc::ifinfomsg);
    let ifidx = ifi.ifi_index;

    // Attributes follow the ifinfomsg; find IFLA_IFNAME.
    let attr_start = hdrlen + align4(std::mem::size_of::<libc::ifinfomsg>());
    let mut ifname: Option<String> = None;
    let mut p = attr_start;
    while p + std::mem::size_of::<RtAttr>() <= msg.len() {
        let rta = &*(msg.as_ptr().add(p) as *const RtAttr);
        let rlen = rta.rta_len as usize;
        if rlen < std::mem::size_of::<RtAttr>() || p + rlen > msg.len() {
            break;
        }
        if rta.rta_type == libc::IFLA_IFNAME as u16 {
            let data_off = p + align4(std::mem::size_of::<RtAttr>());
            let data_len = rlen - align4(std::mem::size_of::<RtAttr>());
            let raw = &msg[data_off..data_off + data_len];
            let s = raw.split(|&b| b == 0).next().unwrap_or(&[]);
            ifname = Some(String::from_utf8_lossy(s).into_owned());
        }
        p += align4(rlen);
    }

    let ifname = match ifname {
        Some(n) if !n.is_empty() => n,
        _ => format!("if{ifidx}"),
    };

    let action = {
        let mut s = seen().lock().unwrap_or_else(|e| e.into_inner());
        if mtype == libc::RTM_DELLINK {
            s.remove(&ifidx);
            "remove"
        } else if s.insert(ifidx) {
            "add"
        } else {
            "update"
        }
    };

    run_hook(action, &ifname, ifidx);
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

/// Run `/etc/kinit/_netdev/<ifname>[.sh]` if it exists, with EVENT/IFNAME/IFIDX
/// in the environment. If no hook exists for this interface, ignore the event.
fn run_hook(action: &str, ifname: &str, ifidx: i32) {
    // Kernel interface names never contain '/'; reject anything odd defensively
    // so a hostile name can't escape the hook directory.
    if ifname.is_empty() || ifname.contains('/') || ifname.contains("..") {
        return;
    }

    let dir = Path::new(NETDEV_DIR);
    let plain = dir.join(ifname);
    let with_sh = dir.join(format!("{ifname}.sh"));
    let hook = if is_executable(&plain) {
        plain
    } else if is_executable(&with_sh) {
        with_sh
    } else {
        return; // no hook for this device: ignore the event
    };

    let argv = match CString::new(hook.as_os_str().as_encoded_bytes()) {
        Ok(c) => vec![c],
        Err(_) => return,
    };
    let ifidx_s = ifidx.to_string();
    let (_env, envp) = proc::build_env(&[
        ("PATH", "/sbin:/usr/sbin:/bin:/usr/bin"),
        ("EVENT", action),
        ("IFNAME", ifname),
        ("IFIDX", &ifidx_s),
        ("KINIT", "1"),
    ]);

    // Hook output goes to /var/log/kinit/netdev.log. The child inherits its own
    // copy of the fd at fork, so we can drop the sink right after spawning.
    let sink = LogSink::group("netdev").ok();
    let log_fd = sink.as_ref().map(|s| s.raw_fd());
    let ops = ChildOps {
        stdin: None,
        stdout: log_fd,
        stderr: log_fd,
        setsid: true,
        ctty: None,
    };

    // Fire-and-forget: the central reaper collects the exit. Blocking here would
    // stall the monitor and risk an ENOBUFS overflow on a burst of events.
    match proc::spawn(&argv, &envp, ops) {
        Ok(_child) => log::console(
            Status::Info,
            &format!("netdev {action}: {ifname} (idx {ifidx}) -> {}", hook.display()),
        ),
        Err(e) => log::console(Status::Warn, &format!("netdev hook spawn failed: {e}")),
    }
}
