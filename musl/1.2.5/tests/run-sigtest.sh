#!/bin/sh
# Run the signal tests (tests/sigtest) against a libc that build.py has just built.
#
#   usage: run-sigtest.sh [WORK_DIR]      (WORK_DIR defaults to build/musl, as in build.py)
#
# The tests compile small C programs with the toolchain build.py assembled in WORK_DIR/tc-host
# and the sysroot it staged in WORK_DIR/stage-wasm64, then run them under a host that plays the
# kernel's side of signal delivery. Needs cargo.
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
WORK="${1:-$REPO/build/musl}"
CC="$WORK/tc-host/bin/wasm64-submilli-linux-musl-clang"
SYSROOT="$WORK/stage-wasm64/sysroot"
[ -x "$CC" ] || { echo "no compiler at $CC; run musl/1.2.5/build.py first" >&2; exit 1; }

# The driver looks for the compiler runtime in its resource directory; build.py stages it in
# the sysroot.
RES="$("$CC" -print-resource-dir)"
RT="$RES/lib/wasm64-submilli-linux-musl/libclang_rt.builtins.a"
if [ ! -f "$RT" ]; then
  mkdir -p "$(dirname "$RT")"
  cp "$SYSROOT/lib/libclang_rt.builtins-wasm64.a" "$RT"
fi

SIGTEST_CC="$CC" SIGTEST_CFLAGS="--sysroot=$SYSROOT" \
  cargo test --locked --manifest-path "$HERE/sigtest/Cargo.toml"
