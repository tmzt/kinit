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
use std::sync::{Mutex, OnceLock};

use crate::log::{self, KLevel, LogSink, Status};
use crate::proc::{self, ChildOps};
use crate::sys;

pub const NETDEV_DIR: &str = "/etc/kinit/_netdev";

/// Interface indices currently registered, used to classify live events as
/// add (first sighting) vs update (later sighting). Cleared on ENOBUFS resync.
fn seen() -> &'static Mutex<HashSet<i32>> {
    static S: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Interface indices whose `add` hook has actually run (a hook existed and
/// fired). This — not [`seen`] — is what a reload consults: it applies `add`
/// to a present link that now has a hook but is NOT here yet (a *newly-hooked*
/// link), and leaves already-hooked links alone. Cleared per-index on remove.
fn add_hooked() -> &'static Mutex<HashSet<i32>> {
    static H: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(HashSet::new()))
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

/// Re-apply the `_netdev` hooks (a SIGHUP reload). Fires `add` only for present
/// links that now have a hook but whose `add` hook has not run yet — i.e.
/// *newly-hooked* links — even if the interface itself appeared long ago.
/// Already-hooked links are left untouched, and nothing is ever brought down
/// (no remove is synthesized).
pub fn reload() {
    let entries = match std::fs::read_dir("/sys/class/net") {
        Ok(e) => e,
        Err(e) => {
            log::console(Status::Warn, &format!("netdev reload: cannot list interfaces: {e}"));
            return;
        }
    };

    let mut applied = 0;
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        let ifidx = match read_ifindex(&name) {
            Some(i) => i,
            None => continue,
        };
        if add_hooked().lock().unwrap_or_else(|e| e.into_inner()).contains(&ifidx) {
            continue; // add hook already ran for this link
        }
        // A hook present now (but not run yet) makes this a newly-hooked link.
        if run_hook("add", &name, ifidx) {
            add_hooked().lock().unwrap_or_else(|e| e.into_inner()).insert(ifidx);
            seen().lock().unwrap_or_else(|e| e.into_inner()).insert(ifidx);
            applied += 1;
        }
    }
    log::console(Status::Info, &format!("netdev: reload applied {applied} newly-hooked link(s)"));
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

    if mtype == libc::RTM_DELLINK {
        seen().lock().unwrap_or_else(|e| e.into_inner()).remove(&ifidx);
        add_hooked().lock().unwrap_or_else(|e| e.into_inner()).remove(&ifidx);
        run_hook("remove", &ifname, ifidx);
        return;
    }

    // RTM_NEWLINK: first sighting (in the classification set) is conceptually
    // an add, a later sighting an update.
    let first_sighting = seen().lock().unwrap_or_else(|e| e.into_inner()).insert(ifidx);
    if first_sighting {
        // After an ENOBUFS resync `seen` is empty but the add hook may already
        // have run — don't fire add twice for the same registration.
        if add_hooked().lock().unwrap_or_else(|e| e.into_inner()).contains(&ifidx) {
            return;
        }
        if run_hook("add", &ifname, ifidx) {
            add_hooked().lock().unwrap_or_else(|e| e.into_inner()).insert(ifidx);
        }
    } else {
        run_hook("update", &ifname, ifidx);
    }
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

/// Run `/etc/kinit/_netdev/<ifname>[.sh]` if it exists, with EVENT/IFNAME/IFIDX
/// in the environment. Returns true if a hook was found and spawned; false if
/// no hook exists (event ignored) or the spawn failed.
fn run_hook(action: &str, ifname: &str, ifidx: i32) -> bool {
    // Kernel interface names never contain '/'; reject anything odd defensively
    // so a hostile name can't escape the hook directory.
    if ifname.is_empty() || ifname.contains('/') || ifname.contains("..") {
        return false;
    }

    let dir = Path::new(NETDEV_DIR);
    let plain = dir.join(ifname);
    let with_sh = dir.join(format!("{ifname}.sh"));
    let hook = if is_executable(&plain) {
        plain
    } else if is_executable(&with_sh) {
        with_sh
    } else {
        return false; // no hook for this device: ignore the event
    };

    let argv = match CString::new(hook.as_os_str().as_encoded_bytes()) {
        Ok(c) => vec![c],
        Err(_) => return false,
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
        Ok(_child) => {
            log::console(
                Status::Info,
                &format!("netdev {action}: {ifname} (idx {ifidx}) -> {}", hook.display()),
            );
            true
        }
        Err(e) => {
            log::console(Status::Warn, &format!("netdev hook spawn failed: {e}"));
            false
        }
    }
}

/// Read an interface's index from sysfs.
fn read_ifindex(name: &str) -> Option<i32> {
    std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex"))
        .ok()?
        .trim()
        .parse()
        .ok()
}
