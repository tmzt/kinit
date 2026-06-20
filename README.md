# kinit

A small init system (PID 1) for Linux. One static binary, written in Rust and
built against musl. Made for embedded boards and minimal systems.

It mounts the early filesystems, runs your init scripts, supervises daemons,
gives you a login shell on the console, watches for network devices, and handles
reboot and shutdown.

## Build

Native:

```sh
cargo build --release
```

Cross-compile (uses zig, see `cross-build.sh`):

```sh
cargo zigbuild --release --target armv7-unknown-linux-musleabihf
```

Targets used in testing: `x86_64-unknown-linux-musl`,
`aarch64-unknown-linux-musl`, `armv7-unknown-linux-musleabihf`.

## Install

The binary is multi-call: it picks its job from `argv[0]`, so install it once and
make symlinks.

```sh
ln -s kinit /sbin/init
ln -s kinit /sbin/kinit-ctl
ln -s kinit /sbin/kinit-run
ln -s kinit /sbin/reboot
ln -s kinit /sbin/halt
ln -s kinit /sbin/poweroff
```

| name | what it does |
|------|--------------|
| `kinit` / `init` | run as PID 1 |
| `kinit-ctl` | talk to PID 1: `status`, `reboot`, `poweroff`, `halt`, `start`/`stop`/`restart <daemon>` |
| `kinit-run` | start/stop/restart a daemon, e.g. `kinit-run restart sshd` |
| `reboot` / `halt` / `poweroff` | tell PID 1 to shut down |

## Boot order

1. Mount `/dev`, `/proc`, `/sys`, cgroup2, and `/run`.
2. fsck and remount `/` read-write (only if it is a real disk mounted read-only).
3. Set the hostname and start the console login.
4. Run the sequential scripts, then the parallel groups.
5. Start the daemons and the network-device monitor.
6. Wait for a shutdown request.

## Config files

### /etc/hostname

One line. Applied with `sethostname`.

```
myboard
```

### /etc/kinit.d/

Your init scripts, grouped into directories.

- Directories starting with a **digit** run **one at a time**, in name order. A
  script that fails does not stop boot.
- Directories starting with a **letter** run **in parallel** with each other.
  Scripts inside one directory still run in order.

Scripts are any executable file.

```
/etc/kinit.d/
  00-core/10-mount.sh      # sequential, runs early
  10-system/20-sysctl.sh   # sequential, runs after 00-core
  network/10-up.sh         # parallel group "network"
  storage/10-mount.sh      # parallel group "storage", runs alongside network
```

```sh
# /etc/kinit.d/00-core/10-mount.sh
#!/bin/sh
mount -a
```

### /etc/kinit/daemons/

One executable per daemon. It runs in the foreground and is restarted if it
exits.

```sh
# /etc/kinit/daemons/syslog
#!/bin/sh
exec /sbin/syslogd -n
```

Add an empty `<name>.once` file next to it to restart only on failure (a clean
exit is left stopped):

```
/etc/kinit/daemons/syslog
/etc/kinit/daemons/syslog.once
```

PID files are written to `/run/kinit/<name>.pid`. You can also start or restart
one by hand with `kinit-run restart syslog`.

### /etc/kinit/consoles

Console devices to put a login shell on, one per line. `#` comments are skipped.
Defaults to `console`.

```
ttyS0
tty1
```

Serial lines (`ttyS*`, `ttyUSB*`, `ttyACM*`, `ttyAMA*`, `ttyGS*`, and similar)
keep their existing baud rate. The login shell is taken from root's entry in
`/etc/passwd`.

### /etc/kinit/_netdev/

Hooks that run when a network interface changes. The file name is the interface
name, with or without `.sh`. If there is no file for an interface, the event is
ignored.

The hook runs with three environment variables:

- `EVENT` — `add`, `update`, or `remove`
- `IFNAME` — interface name, e.g. `eth0`
- `IFIDX` — interface index

```sh
# /etc/kinit/_netdev/eth0.sh
#!/bin/sh
case "$EVENT" in
  add)    udhcpc -i "$IFNAME" -b ;;
  remove) echo "$IFNAME unplugged" ;;
esac
```

## Reload

Send `SIGHUP` to PID 1 to re-read `/etc/kinit/consoles` and the
`/etc/kinit/_netdev/` hooks:

```sh
kill -HUP 1
```

Reload only adds: a newly listed console gets a login shell, and a new `_netdev`
hook runs for interfaces that did not have one yet. Existing consoles and
interfaces are left alone.

Ctrl-Alt-Del (`SIGINT` to PID 1) reboots.

## Logs

- `/var/log/kinit/messages` — sequential scripts
- `/var/log/kinit/<group>.log` — parallel groups, daemons, and netdev hooks
- console — colored `[  OK  ]` / `[ FAIL ]` status
- `/dev/kmsg` — errors

## Testing

`test/qemu-armhf.sh` boots kinit as PID 1 under QEMU (armv7) and checks it.
`test/qemu-armhf.sh --interactive` drops you on a shell.

## License

MIT. See [LICENSE](LICENSE).
