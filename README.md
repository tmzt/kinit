# kinit

An ultra-fast, single-binary, multi-call **init system** (PID 1) for small
embedded hardware. Pure Rust, no async runtime — only `std::thread`,
`std::sync`, and direct syscalls via `libc`. Statically linked against `musl`,
size-optimized, and stripped.

```
$ size -A target/x86_64-unknown-linux-musl/release/kinit | head
$ file target/x86_64-unknown-linux-musl/release/kinit
ELF 64-bit LSB pie executable, x86-64, static-pie linked, stripped   (~0.5 MiB)
```

## Multi-call dispatch (`argv[0]`)

One image, BusyBox-style applets selected by the basename of `argv[0]`:

| invoked as                    | role                                              |
| ----------------------------- | ------------------------------------------------- |
| `kinit` / `init`              | PID 1 — the init process                          |
| `kinit-run [start\|stop\|restart] <d>` | start/restart/stop a managed daemon (via PID 1) |
| `kinit-ctl <cmd>`             | IPC control client (`reboot`/`poweroff`/`halt`/`status`/daemon ops) |
| `reboot` / `halt` / `poweroff`| signal PID 1 to tear down (symlinks to the image) |

Wire it up on the rootfs with symlinks:

```sh
ln -s kinit /sbin/init
ln -s kinit /sbin/kinit-ctl
ln -s kinit /sbin/kinit-run
ln -s kinit /sbin/reboot
ln -s kinit /sbin/halt
ln -s kinit /sbin/poweroff
```

## Boot pipeline (PID 1)

1. **Early synchronous init** (`mount.rs`) — mount `devtmpfs`, `proc`, `sysfs`,
   `debugfs`, `cgroup2`, `configfs`; create the `/sys/fs/cgroup/kinit`
   supervisor root; mount `tmpfs` on `/run` and create `/run/kinit`; reseed the
   RNG from `/var/run/random`; apply `/etc/hostname` via `sethostname(2)`.
2. **Central reaper** (`proc.rs`) — SIGCHLD is blocked process-wide and drained
   through a `signalfd`; a single reaper thread `waitpid(-1)`s and routes each
   exit to whichever subsystem registered interest. A `pending` map closes the
   fork/exit registration race. This is the one place that calls `waitpid(-1)`.
3. **Flattened execution engine** (`exec.rs`) — `/etc/kinit.d/`:
   * `[0-9]*` dirs → **sequential queue**: every executable inside is flattened
     into one vector keyed by `dir/script`, sorted lexicographically, run one at
     a time. Output appends to `/var/log/kinit/messages`. Non-zero exits do not
     stop the queue (boot is forced forward).
   * `[A-Za-z]*` dirs → **parallel queue**: one OS thread per folder; scripts
     run lexicographically within a thread, folders run concurrently. Each
     thread isolates output to `/var/log/kinit/<group>.log`.
4. **Daemon supervision** (`supervise.rs`) — executables in
   `/etc/kinit/daemons/` run in the **foreground** under a per-daemon supervisor
   thread, placed in `/sys/fs/cgroup/kinit/daemons/<name>`, PID recorded at
   `/run/kinit/<name>.pid`, restarted per policy with a 60s/5-restart flood
   guard.
5. **TTY allocator** (`tty.rs`) — concurrent with the parallel queue. Resolves
   each configured console (following symlinks). Serial/USB (`ttyS*`, `ttyUSB*`,
   `ttyACM*`, `console`) keep their inherited baud and get only `CREAD|CLOCAL`;
   virtual terminals (`tty[0-9]+`) reset to POSIX-sane termios and claim the
   controlling tty via `TIOCSCTTY` in the child. Both respawn forever.
6. **IPC listener** (`ipc.rs`) — a `#[repr(C)]` control block mapped
   `MAP_SHARED` from `/run/kinit/control` (a tmpfs file — reachable by the
   separately-invoked client processes, unlike a process-local `memfd`).
   Atomic lock + seq/ack handshake.

## Shutdown (`shutdown.rs`)

On a power command (IPC or Ctrl-Alt-Del → SIGINT):

1. halt the TTY allocator / stop spawning,
2. write `1` to `/sys/fs/cgroup/kinit/cgroup.kill` (atomic subtree kill;
   SIGTERM→SIGKILL fallback for kernels < 5.14),
3. read fresh entropy from `/dev/urandom` → save to `/var/run/random`,
4. `sync()`,
5. unmount `/proc/mounts` in reverse order, remount `/` read-only
   (`MS_REMOUNT|MS_RDONLY`),
6. `reboot(2)` with `RB_AUTOBOOT` / `RB_POWER_OFF` / `RB_HALT_SYSTEM`.

## On-disk contract

```
/etc/hostname                  trimmed, applied via sethostname(2)
/etc/kinit.d/00-*/*            sequential units  (numeric dirs)
/etc/kinit.d/network/*  ...    parallel groups   (alphabetic dirs)
/etc/kinit/daemons/<name>      supervised foreground services (executable)
/etc/kinit/consoles            optional: one console device per line
/var/run/random                persisted RNG seed
/var/log/kinit/messages        sequential-queue log
/var/log/kinit/<group>.log     per parallel group / per daemon
/run/kinit/control             IPC shared-memory control block
/run/kinit/<name>.pid          daemon PID files
```

## Build (cross-compile with zig)

Cross-compilation uses **zig as the C cross-compiler/linker** via
[`cargo-zigbuild`]. zig bundles musl for every architecture, so there is no need
for a per-target GCC toolchain (plain `cargo build --target aarch64-…-musl`
fails on an x86 host because the system `ld` can't link foreign objects — zig
fixes exactly that).

One-time setup:

```sh
pip install --user ziglang          # provides zig; or install zig directly
cargo install cargo-zigbuild
rustup target add \
  x86_64-unknown-linux-musl \
  aarch64-unknown-linux-musl \
  armv7-unknown-linux-musleabihf    # ARMv7 hard-float (VFP) / armhf

# If zig came from the ziglang wheel, put it on PATH:
printf '#!/bin/sh\nexec python3 -m ziglang "$@"\n' > ~/.cargo/bin/zig
chmod +x ~/.cargo/bin/zig
```

Build everything:

```sh
./cross-build.sh                                   # all targets below
# or individually:
cargo zigbuild --release --target aarch64-unknown-linux-musl
cargo zigbuild --release --target armv7-unknown-linux-musleabihf
```

| target triple                       | board class                    | artifact |
| ----------------------------------- | ------------------------------ | -------- |
| `x86_64-unknown-linux-musl`         | x86-64 / amd64                 | ~438 KiB static |
| `aarch64-unknown-linux-musl`        | ARM64 (RPi 3/4/5, most SBCs)   | ~405 KiB static |
| `armv7-unknown-linux-musleabihf`    | ARMv7 hard-float VFP / armhf   | ~412 KiB static |

All artifacts are statically linked and stripped (`file` reports
`statically linked, stripped`; armv7 reports `hard-float ABI`, `VFPv3-D16`).

`Cargo.toml` pins a size-first release profile (`opt-level="z"`, fat LTO,
`panic="abort"`, `strip`, one codegen unit). For an even smaller image, build
`std` with `-Zbuild-std=std,panic_abort -Zbuild-std-features=panic_immediate_abort`
on nightly (combine with `cargo zigbuild`).

[`cargo-zigbuild`]: https://github.com/rust-cross/cargo-zigbuild

## Testing

The non-destructive routes run anywhere:

```sh
kinit-ctl status        # talks to a running PID 1, else reports it's unreachable
kinit                   # refuses unless pid==1 (or KINIT_FORCE=1)
```

The destructive paths (mounts, `cgroup.kill`, `reboot`) only make sense as real
PID 1. Test in a throwaway VM / initramfs:

```sh
# minimal initramfs with kinit as /init, then:
qemu-system-x86_64 -kernel bzImage -initrd initramfs.cpio.gz \
  -append "console=ttyS0 rdinit=/init" -nographic
```
