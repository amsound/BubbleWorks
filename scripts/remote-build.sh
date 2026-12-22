#!/bin/bash
# Cross-builds BubbleWorks for Windows on a Linux build machine (cargo-xwin), from this
# checkout as it is now (committed or not), so the Windows build folders and the xwin
# SDK cache live there and not on this Mac.
#   BUBBLE_BUILD_HOST=user@host scripts/remote-build.sh <what> [target]
#     build   release BubbleWorks.exe (default)
#     tests   the workspace test executables, built but not run (--no-run)
#     check   clippy, as CI runs it
#     fetch <dest>  copy the last build to <dest> (e.g. user@pc:/BubbleTest/BubbleNext.exe)
#                   through this Mac, without keeping a copy here
#   target: x86_64-pc-windows-msvc (default) or aarch64-pc-windows-msvc
# The machine needs Rust, cargo-xwin and LLVM; its environment comes from
# /etc/profile.d/bubble.sh, and it builds in /work (source in /work/src, cache in
# /work/target). Only files git tracks or would track are copied, so local-only folders
# never leave this Mac.
set -euo pipefail
cd "$(dirname "$0")/.."
HOST="${BUBBLE_BUILD_HOST:?set BUBBLE_BUILD_HOST=user@host}"
WHAT="${1:-build}"
SSH=(ssh -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new -o BatchMode=yes "$HOST")

if [[ $WHAT == fetch ]]; then
    DEST="${2:?fetch needs a destination}"
    TARGET="${3:-x86_64-pc-windows-msvc}"
    scp -3 -q -o BatchMode=yes "$HOST:/work/target/$TARGET/release/BubbleWorks.exe" "$DEST"
    echo "copied to $DEST"
    exit 0
fi
TARGET="${2:-x86_64-pc-windows-msvc}"

# A fresh copy of the source each time, so files deleted here do not linger there.
git ls-files -co --exclude-standard -z | COPYFILE_DISABLE=1 tar -cf - --no-mac-metadata --no-xattrs --no-fflags --null -T - |
    "${SSH[@]}" 'rm -rf /work/src.new && mkdir -p /work/src.new && tar -xf - -C /work/src.new --no-same-owner && rm -rf /work/src && mv /work/src.new /work/src'

case $WHAT in
    build) cmd="cargo xwin build --release --locked -p bubble-ui --target $TARGET" ;;
    tests) cmd="cargo xwin test --no-run --locked --workspace --target $TARGET" ;;
    check) cmd="cargo xwin clippy --workspace --all-targets --locked --target $TARGET -- -D warnings" ;;
    *) echo "unknown: $WHAT" >&2; exit 2 ;;
esac
"${SSH[@]}" ". /etc/profile.d/bubble.sh && cd /work/src && CARGO_TARGET_DIR=/work/target $cmd"
