//! Shared-memory IPC channel (Agent Gamma).
//!
//! `kinit-ctl`, `kinit-run`, and the `reboot`/`halt`/`poweroff` symlinks are
//! *separate process invocations* — they do not share PID 1's address space.
//! A `memfd_create` fd is process-local and would be unreachable to them, so
//! the channel is a named mapping on the `/run` tmpfs at
//! `/run/kinit/control`, `mmap`ped `MAP_SHARED` by both sides.
//!
//! The control block is a fixed `#[repr(C)]` struct. Atomic fields are valid in
//! cross-process shared memory because they compile to plain CPU atomic
//! instructions over that memory. Coordination is a tiny protocol:
//!
//!   1. a client takes the CAS `lock`,
//!   2. writes `command` + `arg`,
//!   3. publishes with a `Release` store to `seq` (== ack + 1),
//!   4. releases the lock.
//!
//! PID 1 polls `seq != last_seen`, reads the command/arg under an `Acquire`
//! load (which synchronizes-with the client's release), acts, and stores `ack`.

use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use crate::sys;

pub const CONTROL_PATH: &str = "/run/kinit/control";
const MAGIC: u32 = 0x4B_49_4E_54; // "KINT"
const VERSION: u32 = 1;
pub const ARG_MAX: usize = 64;

/// IPC command codes. Kept as a plain `u32` in the struct for ABI stability.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Command {
    None,
    Reboot,
    Poweroff,
    Halt,
    DaemonStart,
    DaemonRestart,
    DaemonStop,
}

impl Command {
    fn to_code(self) -> u32 {
        match self {
            Command::None => 0,
            Command::Reboot => 1,
            Command::Poweroff => 2,
            Command::Halt => 3,
            Command::DaemonStart => 4,
            Command::DaemonRestart => 5,
            Command::DaemonStop => 6,
        }
    }
    fn from_code(c: u32) -> Command {
        match c {
            1 => Command::Reboot,
            2 => Command::Poweroff,
            3 => Command::Halt,
            4 => Command::DaemonStart,
            5 => Command::DaemonRestart,
            6 => Command::DaemonStop,
            _ => Command::None,
        }
    }
    /// True for the three power transitions that drive teardown.
    pub fn is_power(self) -> bool {
        matches!(self, Command::Reboot | Command::Poweroff | Command::Halt)
    }
}

/// The wire format. `#[repr(C)]` with the atomics first guarantees natural
/// 4-byte alignment and a stable layout across the (identical) producer and
/// consumer binary. Total size is padded to a multiple of 4.
#[repr(C)]
pub struct ControlBlock {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub pid1: AtomicI32,
    /// Producer mutual-exclusion (0 = free, 1 = held). CAS-acquired.
    pub lock: AtomicU32,
    /// Bumped by a client once a command has been fully written.
    pub seq: AtomicU32,
    /// Bumped by PID 1 once a command has been consumed.
    pub ack: AtomicU32,
    /// The command code (see [`Command`]).
    pub command: AtomicU32,
    /// Valid length of `arg`.
    pub arg_len: AtomicU32,
    /// Command argument (e.g. a daemon name). Plain bytes; publication is
    /// ordered by the `Release`/`Acquire` pair on `seq`.
    pub arg: [u8; ARG_MAX],
}

/// A mapped channel. Holds a raw pointer into the shared mapping; all typed
/// access goes through [`Channel::cb`].
pub struct Channel {
    map: *mut libc::c_void,
    len: usize,
}

// The mapping is only ever touched by PID 1's main thread (listener/teardown)
// or by a single-threaded client process, so manual Send is sound here.
unsafe impl Send for Channel {}

impl Channel {
    fn size() -> usize {
        std::mem::size_of::<ControlBlock>()
    }

    fn mmap(fd: libc::c_int, len: usize) -> io::Result<*mut libc::c_void> {
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            Err(sys::last_err())
        } else {
            Ok(p)
        }
    }

    /// Typed view of the control block at the head of the mapping.
    #[inline]
    pub fn cb(&self) -> &ControlBlock {
        unsafe { &*(self.map as *const ControlBlock) }
    }

    /// Create and initialize the channel as PID 1. Truncates the backing file
    /// to the struct size and stamps magic/version/pid.
    pub fn create_pid1() -> io::Result<Channel> {
        let _ = sys::mkdir_p(Path::new("/run/kinit"), 0o755);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(CONTROL_PATH)?;
        let len = Self::size();
        file.set_len(len as u64)?;
        let map = Self::mmap(file.as_raw_fd(), len)?;
        // fd may be closed; the mapping keeps the object alive.
        drop(file);

        let ch = Channel { map, len };
        let cb = ch.cb();
        cb.command.store(0, Ordering::Relaxed);
        cb.arg_len.store(0, Ordering::Relaxed);
        cb.seq.store(0, Ordering::Relaxed);
        cb.ack.store(0, Ordering::Relaxed);
        cb.lock.store(0, Ordering::Relaxed);
        cb.pid1.store(unsafe { libc::getpid() }, Ordering::Relaxed);
        cb.version.store(VERSION, Ordering::Relaxed);
        // Magic last, with Release, so a client that observes it also observes
        // the fully-initialized header.
        cb.magic.store(MAGIC, Ordering::Release);
        Ok(ch)
    }

    /// Open an existing channel as a client. Validates magic/version.
    pub fn open_client() -> io::Result<Channel> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(CONTROL_PATH)?;
        let len = Self::size();
        let map = Self::mmap(file.as_raw_fd(), len)?;
        drop(file);
        let ch = Channel { map, len };
        let cb = ch.cb();
        if cb.magic.load(Ordering::Acquire) != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "control block: bad magic (is kinit PID 1 running?)"));
        }
        if cb.version.load(Ordering::Relaxed) != VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "control block: version mismatch"));
        }
        Ok(ch)
    }

    /// Client side: atomically publish a command with an optional argument.
    /// Blocks briefly (spin) for the producer lock, then returns once the
    /// command is visible to PID 1.
    pub fn send(&self, cmd: Command, arg: &[u8]) -> io::Result<()> {
        let cb = self.cb();
        // Acquire the producer lock.
        let mut spins = 0u32;
        while cb
            .lock
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spins += 1;
            if spins > 1_000_000 {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "control lock contended"));
            }
            std::hint::spin_loop();
        }

        // Write the payload while holding the lock.
        let n = arg.len().min(ARG_MAX);
        unsafe {
            let dst = (*(self.map as *mut ControlBlock)).arg.as_mut_ptr();
            std::ptr::copy_nonoverlapping(arg.as_ptr(), dst, n);
        }
        cb.arg_len.store(n as u32, Ordering::Relaxed);
        cb.command.store(cmd.to_code(), Ordering::Relaxed);

        // Publish: seq = ack + 1, Release so PID 1's Acquire sees the payload.
        let next = cb.ack.load(Ordering::Relaxed).wrapping_add(1);
        cb.seq.store(next, Ordering::Release);

        // Release the producer lock.
        cb.lock.store(0, Ordering::Release);
        Ok(())
    }

    /// PID 1 side: if a new command has been published since `last_seen`,
    /// consume it, acknowledge it, and return `(command, arg_bytes, new_seq)`.
    pub fn poll(&self, last_seen: u32) -> Option<(Command, Vec<u8>, u32)> {
        let cb = self.cb();
        let seq = cb.seq.load(Ordering::Acquire);
        if seq == last_seen {
            return None;
        }
        let code = cb.command.load(Ordering::Relaxed);
        let len = (cb.arg_len.load(Ordering::Relaxed) as usize).min(ARG_MAX);
        let mut arg = vec![0u8; len];
        unsafe {
            let src = (*(self.map as *const ControlBlock)).arg.as_ptr();
            std::ptr::copy_nonoverlapping(src, arg.as_mut_ptr(), len);
        }
        // Acknowledge.
        cb.ack.store(seq, Ordering::Release);
        Some((Command::from_code(code), arg, seq))
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.map, self.len);
        }
    }
}
