#!/bin/sh
# Cross-compile kinit for every supported embedded target using zig as the
# C cross-compiler/linker (via cargo-zigbuild). zig ships musl for all archs,
# so no per-target GCC toolchain is required.
#
# One-time setup:
#   pip install --user ziglang          # provides zig (or install zig directly)
#   cargo install cargo-zigbuild
#   rustup target add \
#     x86_64-unknown-linux-musl \
#     aarch64-unknown-linux-musl \
#     armv7-unknown-linux-musleabihf
#
# If zig came from the ziglang wheel, expose it on PATH with a shim:
#   printf '#!/bin/sh\nexec python3 -m ziglang "$@"\n' > ~/.cargo/bin/zig
#   chmod +x ~/.cargo/bin/zig
#
# Usage: ./cross-build.sh [target ...]   (defaults to all targets below)

set -eu

DEFAULT_TARGETS="
x86_64-unknown-linux-musl
aarch64-unknown-linux-musl
armv7-unknown-linux-musleabihf
"

TARGETS="${*:-$DEFAULT_TARGETS}"

for t in $TARGETS; do
    printf '\n=== building %s ===\n' "$t"
    cargo zigbuild --release --target "$t"
    bin="target/$t/release/kinit"
    if command -v file >/dev/null 2>&1; then
        file "$bin" | sed 's/, BuildID[^,]*//'
    fi
    if command -v size >/dev/null 2>&1; then
        sz=$(ls -lh "$bin" | awk '{print $5}')
        printf '    %s\n' "$sz"
    fi
done

printf '\nall targets built.\n'
