#!/bin/sh
# Boot-test kinit as PID 1 on ARMv7 hard-float (armhf) under QEMU.
#
# Builds an initramfs from the Alpine armv7 minirootfs with the statically
# linked kinit binary as /init, plus a sample /etc/kinit.d tree and a self-test
# daemon that triggers a clean reboot. Boots it on QEMU's `virt` board and
# scans the serial log for the expected boot milestones.
#
# Requirements: qemu-system-arm, cargo-zigbuild + zig, curl, cpio, gzip.
# No KVM needed (ARM-on-x86 runs under TCG). No root required to build the
# image; QEMU runs unprivileged.
#
# Usage: test/qemu-armhf.sh [--interactive]
#   default      automated: boots, self-tests, reboots, prints PASS/FAIL
#   --interactive drops you on the guest serial console (Ctrl-A X to quit QEMU)

set -eu

# --- configuration ---------------------------------------------------------
ARCH=armv7
TRIPLE=armv7-unknown-linux-musleabihf
MIRROR=https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/$ARCH
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$ROOT/target/qemu-armhf
CACHE=$WORK/cache
KINIT=$ROOT/target/$TRIPLE/release/kinit
INTERACTIVE=${1:-}
# KINIT_NETDEV=1 adds a virtio NIC and exercises the netdev hotplug path: the
# self-test loads the virtio-net driver stack (hotplug 'add') then unbinds it
# ('remove'). Requires unsquashfs (to pull the modules from Alpine's modloop).
NETDEV=${KINIT_NETDEV:-}
KVER=6.18.35-0-lts
NET_MODS="virtio_ring virtio failover net_failover virtio_net virtio_mmio"

mkdir -p "$CACHE" "$WORK"

# --- 1. build the armv7 binary --------------------------------------------
# Always invoke cargo (it is incremental: a no-op in ~0.02s when nothing
# changed) rather than gating on file existence, which would silently boot a
# stale binary after a source edit. Set KINIT_SKIP_BUILD=1 to bypass.
if [ "${KINIT_SKIP_BUILD:-}" != "1" ]; then
    echo ">>> building $TRIPLE (cargo zigbuild; incremental)"
    ( cd "$ROOT" && cargo zigbuild --release --target "$TRIPLE" )
fi
echo ">>> kinit binary: $(file -b "$KINIT" | cut -d, -f1-3)"

# --- 2. fetch kernel + minirootfs (cached) ---------------------------------
KERNEL=$CACHE/vmlinuz-lts
if [ ! -f "$KERNEL" ]; then
    echo ">>> downloading kernel (vmlinuz-lts)"
    curl -fsSL "$MIRROR/netboot/vmlinuz-lts" -o "$KERNEL"
fi

ROOTFS_TGZ=$CACHE/minirootfs.tar.gz
if [ ! -f "$ROOTFS_TGZ" ]; then
    name=$(curl -fsSL "$MIRROR/" | grep -oE "alpine-minirootfs-[0-9.]+-$ARCH\.tar\.gz" | sort -u | tail -1)
    echo ">>> downloading $name"
    curl -fsSL "$MIRROR/$name" -o "$ROOTFS_TGZ"
fi

# --- 3. assemble the rootfs ------------------------------------------------
RFS=$WORK/root
rm -rf "$RFS"
mkdir -p "$RFS"
echo ">>> extracting minirootfs"
# Exclude device nodes (we can't mknod unprivileged; kinit mounts devtmpfs).
tar -C "$RFS" -xzf "$ROOTFS_TGZ" --exclude='dev/*' 2>/dev/null || \
    tar -C "$RFS" -xzf "$ROOTFS_TGZ" --exclude='dev/*'

install_kinit() {
    mkdir -p "$RFS/sbin"
    cp "$KINIT" "$RFS/sbin/kinit"
    chmod 0755 "$RFS/sbin/kinit"
    # Multi-call symlinks (relative so they resolve inside the initramfs).
    ln -sf kinit "$RFS/sbin/init"
    ln -sf kinit "$RFS/sbin/kinit-ctl"
    ln -sf kinit "$RFS/sbin/kinit-run"
    ln -sf kinit "$RFS/sbin/reboot"
    ln -sf kinit "$RFS/sbin/halt"
    ln -sf kinit "$RFS/sbin/poweroff"
    ln -sf sbin/kinit "$RFS/init"   # kernel runs /init
}
install_kinit

# Mountpoints kinit needs and the runtime tree.
mkdir -p "$RFS/proc" "$RFS/sys" "$RFS/dev" "$RFS/run" \
         "$RFS/var/log/kinit" "$RFS/var/run" "$RFS/root"

# Hostname applied via sethostname(2).
echo "kinit-armhf" > "$RFS/etc/hostname"

# Pin the TTY allocator to the QEMU virt PL011 console.
mkdir -p "$RFS/etc/kinit"
echo "ttyAMA0" > "$RFS/etc/kinit/consoles"

# Only a *login* shell sources /etc/profile, so this line appearing on the
# console proves the shell was exec'd with a dashed argv[0]. $0 shows it, and
# we echo the shell kinit picked out of /etc/passwd.
cat > "$RFS/etc/profile" <<'EOF'
echo "KINIT-LOGIN: argv0=$0 user=$(id -un 2>/dev/null) passwd-shell=$(grep '^root:' /etc/passwd | cut -d: -f7)"
EOF

# netdev hook for the loopback interface only: logs every EVENT to the console.
# Interfaces without a hook file are ignored by kinit. (eth0 deliberately gets
# NO hook at boot — the self-test installs one later to test reload's
# newly-hooked 'add' path.)
mkdir -p "$RFS/etc/kinit/_netdev"
cat > "$RFS/etc/kinit/_netdev/lo.sh" <<'EOF'
#!/bin/sh
echo "KINIT-NETDEV: event=$EVENT ifname=$IFNAME ifidx=$IFIDX" > /dev/console 2>&1
EOF
chmod +x "$RFS/etc/kinit/_netdev/lo.sh"

# In netdev mode, stage the virtio-net module stack (extracted once from the
# Alpine modloop) so the self-test can hotplug-add then unbind a real NIC.
if [ "$NETDEV" = "1" ]; then
    MODS=$CACHE/modules
    if [ ! -f "$MODS/virtio_net.ko" ]; then
        echo ">>> extracting virtio-net modules from modloop"
        [ -f "$CACHE/modloop-lts" ] || curl -fsSL "$MIRROR/netboot/modloop-lts" -o "$CACHE/modloop-lts"
        rm -rf "$CACHE/_ml"; mkdir -p "$MODS"
        paths=""
        for k in $NET_MODS; do
            # `unsquashfs -l` prefixes paths with "squashfs-root/"; strip it so
            # the extraction filter matches the in-image path.
            paths="$paths $(unsquashfs -l "$CACHE/modloop-lts" 2>/dev/null | grep -E "/$k\.ko$" | head -1 | sed 's|^squashfs-root/||')"
        done
        # shellcheck disable=SC2086
        unsquashfs -n -f -d "$CACHE/_ml" "$CACHE/modloop-lts" $paths >/dev/null 2>&1
        find "$CACHE/_ml" -name '*.ko' -exec cp {} "$MODS/" \;
    fi
    mkdir -p "$RFS/lib/modules"
    cp "$MODS"/*.ko "$RFS/lib/modules/"
    echo ">>> staged $(ls "$RFS/lib/modules" | wc -l) net modules"
fi

# --- sample sequential queue (numeric dirs) --------------------------------
mkdir -p "$RFS/etc/kinit.d/00-core" "$RFS/etc/kinit.d/10-system"
cat > "$RFS/etc/kinit.d/00-core/10-banner.sh" <<'EOF'
#!/bin/sh
echo "[seq] core: pid=$$ uid=$(id -u) hostname=$(cat /proc/sys/kernel/hostname)"
echo "[seq] mounted filesystems:"; grep -E ' (proc|sysfs|devtmpfs|cgroup2|tmpfs) ' /proc/mounts || true
EOF
cat > "$RFS/etc/kinit.d/00-core/20-cgroup.sh" <<'EOF'
#!/bin/sh
echo "[seq] cgroup root contents:"; ls -1 /sys/fs/cgroup/kinit 2>/dev/null || echo "  (no cgroup2?)"
EOF
cat > "$RFS/etc/kinit.d/10-system/30-uname.sh" <<'EOF'
#!/bin/sh
uname -a
echo "[seq] system stage complete"
EOF

# --- sample parallel queue (alphabetic dirs) -------------------------------
mkdir -p "$RFS/etc/kinit.d/network" "$RFS/etc/kinit.d/storage"
cat > "$RFS/etc/kinit.d/network/10-lo.sh" <<'EOF'
#!/bin/sh
echo "[net] bringing up loopback"; ifconfig lo up 2>/dev/null || ip link set lo up 2>/dev/null || true
sleep 1; echo "[net] done"
EOF
cat > "$RFS/etc/kinit.d/storage/10-scan.sh" <<'EOF'
#!/bin/sh
echo "[storage] scanning"; sleep 1; echo "[storage] done"
EOF

# --- a managed daemon + the self-test that reboots the box -----------------
mkdir -p "$RFS/etc/kinit/daemons"
cat > "$RFS/etc/kinit/daemons/heartbeat" <<'EOF'
#!/bin/sh
# A trivial foreground daemon to exercise supervision + cgroup placement.
while true; do echo "[heartbeat] $(date 2>/dev/null || echo tick)"; sleep 2; done
EOF

# The self-test reboots the box after a few seconds, so install it ONLY for the
# automated run. In --interactive we want a persistent login shell to use.
if [ "$INTERACTIVE" != "--interactive" ]; then
cat > "$RFS/etc/kinit/daemons/zz-selftest" <<'EOF'
#!/bin/sh
# Give the boot a few seconds to settle so the getty line logs in, dump the
# login accounting + job-control state, then drive a clean shutdown through the
# reboot applet -> IPC -> teardown.
sleep 5
# Netdev mode: load the virtio-net stack so eth0 appears. eth0 has NO hook at
# this point, so its hotplug 'add' is ignored. We then install eth0's hook so
# the upcoming SIGHUP reload applies it (newly-hooked 'add'). The unbind happens
# after the reload. Skipped when no modules are staged (the default fast run).
if [ -e /lib/modules/virtio_net.ko ]; then
{
  echo "KINIT-UNBIND: loading virtio-net stack"
  for k in virtio_ring virtio failover net_failover virtio_net virtio_mmio; do
    insmod /lib/modules/$k.ko 2>&1 && echo "  insmod $k ok" || echo "  insmod $k FAILED"
  done
  sleep 2
  echo "KINIT-UNBIND: ifaces: $(ls /sys/class/net | tr '\n' ' ')"
  echo "KINIT-UNBIND: installing eth0 hook (absent at boot)"
  cat > /etc/kinit/_netdev/eth0.sh <<'HOOK'
#!/bin/sh
echo "KINIT-NETDEV: event=$EVENT ifname=$IFNAME ifidx=$IFIDX" > /dev/console 2>&1
HOOK
  chmod +x /etc/kinit/_netdev/eth0.sh
} > /dev/console 2>&1
fi
# Toggle the loopback link to generate a deterministic netdev 'update' event
# for the monitor (which has long since bound by now).
ip link set dev lo down 2>/dev/null; ip link set dev lo up 2>/dev/null
ifconfig lo down 2>/dev/null; ifconfig lo up 2>/dev/null
sleep 1
# SIGHUP reload: applies eth0's newly-installed hook ('add' eth0) but does NOT
# re-fire lo (already hooked at boot).
echo "KINIT-RELOAD: kill -HUP 1" > /dev/console 2>&1
kill -HUP 1 2>/dev/null || kill -s HUP 1 2>/dev/null
sleep 2
# Now UNBIND the NIC driver -> eth0 removed -> 'remove' hook (now installed).
if [ -e /lib/modules/virtio_net.ko ]; then
{
  for d in /sys/bus/virtio/drivers/virtio_net/virtio*; do
    [ -e "$d" ] || continue
    echo "KINIT-UNBIND: unbind $(basename "$d")"
    echo "$(basename "$d")" > /sys/bus/virtio/drivers/virtio_net/unbind 2>&1
  done
  sleep 2
  echo "KINIT-UNBIND: ifaces after: $(ls /sys/class/net | tr '\n' ' ')"
} > /dev/console 2>&1
fi
{
  echo "KINIT-SELFTEST: daemon up, pid=$$"
  echo "KINIT-SELFTEST: utmp/wtmp:"
  ls -l /var/run/utmp /var/log/wtmp 2>&1
  # ut_line/ut_user are stored as ASCII; grep -a pulls them out of the binary.
  echo "KINIT-SELFTEST-UTMP: $(grep -a -o -e ttyAMA0 -e root /var/run/utmp 2>/dev/null | sort -u | tr '\n' ' ')"
  echo "KINIT-SELFTEST-WTMP: $(grep -a -o -e reboot -e root /var/log/wtmp 2>/dev/null | sort -u | tr '\n' ' ')"
  echo "KINIT-SELFTEST-WHO: $(who 2>/dev/null || echo '(no who applet)')"
  echo "KINIT-SELFTEST-STATUS:"
  /sbin/kinit-ctl status 2>&1
  echo "KINIT-SELFTEST: triggering reboot via IPC"
} > /dev/console 2>&1
exec /sbin/reboot
EOF
fi
chmod +x "$RFS"/etc/kinit.d/*/*.sh "$RFS"/etc/kinit/daemons/*

# --- 4. pack the initramfs -------------------------------------------------
IMG=$WORK/initramfs-kinit.gz
echo ">>> packing initramfs"
( cd "$RFS" && find . | cpio -o -H newc --quiet | gzip -9 ) > "$IMG"
echo ">>> initramfs: $(du -h "$IMG" | cut -f1)"

# --- 5. boot under QEMU ----------------------------------------------------
# NB: -append must be ONE argument; POSIX sh has no arrays, so we quote it
# explicitly rather than word-splitting a packed command string.
APPEND="console=ttyAMA0 rdinit=/init loglevel=6"

# Default: no NIC. In netdev mode, attach a virtio-net device (the self-test
# binds/unbinds its driver). Unquoted on purpose so the tokens word-split.
if [ "$NETDEV" = "1" ]; then
    NET_ARGS="-netdev user,id=net0 -device virtio-net-device,netdev=net0"
else
    NET_ARGS="-nic none"
fi

if [ "$INTERACTIVE" = "--interactive" ]; then
    echo ">>> interactive boot (Ctrl-A then X to quit QEMU)"
    # shellcheck disable=SC2086
    exec qemu-system-arm \
        -machine virt -cpu cortex-a7 -smp 2 -m 512 \
        -kernel "$KERNEL" -initrd "$IMG" \
        -append "$APPEND" $NET_ARGS -no-reboot -nographic
fi

LOG=$WORK/boot.log
echo ">>> booting (automated, 120s cap) -> $LOG"
# shellcheck disable=SC2086
timeout 120 qemu-system-arm \
    -machine virt -cpu cortex-a7 -smp 2 -m 512 \
    -kernel "$KERNEL" -initrd "$IMG" \
    -append "$APPEND" $NET_ARGS -no-reboot -nographic 2>&1 | tee "$LOG" || true

# --- 6. evaluate -----------------------------------------------------------
echo
echo "================ boot evaluation ================"
pass=0 fail=0
check() {
    if grep -qE "$2" "$LOG"; then echo "  PASS  $1"; pass=$((pass+1));
    else echo "  FAIL  $1"; fail=$((fail+1)); fi
}
check "kinit reached early init"        'kinit early init'
check "mounted /proc"                   'mounted proc on /proc|already mounted on /proc'
check "cgroup supervisor root created"  'supervisor cgroup'
check "early root check ran"            'root is .* skipping fsck|fsck /dev|remounted / read-write'
check "hostname applied"                "hostname set to 'kinit-armhf'"
check "sequential queue ran"            '00-core/10-banner.sh'
check "parallel groups ran"             "group '(network|storage)'"
check "daemon supervised"               'daemon .heartbeat. up'
check "reached supervisor listener"     'supervisor listener|system ready'
check "self-test fired"                 'KINIT-SELFTEST'
check "login shell from passwd"         'tty ttyAMA0: login shell /bin/.* as -'
check "login profile sourced (-argv0)"  'KINIT-LOGIN: argv0=-'
check "per-tty welcome banner"          'Linux .* - kinit-armhf on ttyAMA0'
check "netdev hook: coldplug add lo"    'KINIT-NETDEV: event=add ifname=lo'
check "netdev hook: update lo"          'KINIT-NETDEV: event=update ifname=lo'
check "SIGHUP reload ran"               'reload \(SIGHUP\)'
check "reload: console re-read"         'tty: console reload'
check "reload: _netdev applied"         'netdev: reload applied'
# A reload must NOT re-fire add for an already-hooked link: lo had a hook at
# boot, so it gets exactly one add and the reload leaves it alone.
if [ "$(grep -ac 'event=add ifname=lo' "$LOG")" -eq 1 ]; then
    echo "  PASS  reload left already-hooked lo alone (add ==1)"; pass=$((pass+1))
else
    echo "  FAIL  reload re-fired already-hooked lo (add !=1)"; fail=$((fail+1))
fi
if [ "$NETDEV" = "1" ]; then
# eth0 had no hook when it appeared (add ignored); the reload applies the
# newly-installed hook as 'add', then the unbind triggers 'remove'.
check "reload: newly-hooked add eth0"   'KINIT-NETDEV: event=add ifname=eth0'
check "reload applied a newly-hooked"   'netdev: reload applied [1-9]'
check "netdev hook: unbind remove eth0" 'KINIT-NETDEV: event=remove ifname=eth0'
fi
check "utmp login accounting"           'KINIT-SELFTEST-UTMP:.*(ttyAMA0|root)'
check "wtmp boot+login records"         'KINIT-SELFTEST-WTMP:.*(reboot|root)'
check "ctl status: header"              'PID 1 = '
check "ctl status: group tree"          '(network|storage) \(complete\)'
check "ctl status: daemon tree"         'restarts [0-9]'
check "teardown began"                  'teardown:|teardown initiated'
check "cgroup.kill executed"            'cgroup.kill'
check "root remount RO attempted"       'remounted / read-only|remount / (read-only|ro) failed'
check "reboot syscall issued"           'issuing reboot|reboot: Restarting system'
# Job control is enabled iff busybox ash did NOT print its "turned off" warning.
if grep -q 'job control turned off' "$LOG"; then
    echo "  FAIL  job control on tty line (ash reports it off)"; fail=$((fail+1))
else
    echo "  PASS  job control on tty line (no 'turned off' warning)"; pass=$((pass+1))
fi
echo "================================================="
echo "PASS=$pass FAIL=$fail"
[ "$fail" -eq 0 ] && echo "RESULT: OK" || echo "RESULT: DEGRADED (see $LOG)"
