#!/bin/sh
# Run tests/safepoint: a shared library rewritten by postlink, interrupted at an engine
# safepoint of the kernel's patched Wasmtime (docs/abi.md section 10.2).
#
# The patched engine is not published. This script builds it the way the wasmos repository
# does (scripts/apply-wasmtime-patch.py there): it downloads wasmtime, wasmtime-environ and
# wasmtime-internal-cranelift 49.0.6 from crates.io into tests/safepoint/vendor/ and applies
# the wasmos patches, taken at the revision postlink already pins for wasmos-abi. The three
# are patched together: a hook added to one is declared in another.
#
# usage: run-safepoint.sh          (needs cargo, curl, tar and git)
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
CRATE="$HERE/safepoint"
VENDOR="$CRATE/vendor"
MANIFEST="$HERE/../src/crates/postlink/Cargo.toml"
REV="$(sed -nE 's/^wasmos-abi = .*(tag|rev) = "([^"]+)".*/\2/p' "$MANIFEST")"
[ -n "$REV" ] || { echo "no wasmos-abi tag or rev in $MANIFEST" >&2; exit 1; }
VERSION=49.0.6

mkdir -p "$VENDOR"
STAMP="$VENDOR/.wasmos-rev"
if [ "$(cat "$STAMP" 2>/dev/null || true)" != "$REV" ]; then
  echo "vendoring the patched Wasmtime $VERSION from wasmos $REV" >&2
  for crate in wasmtime wasmtime-environ wasmtime-internal-cranelift; do
    dir="$VENDOR/$crate-$VERSION"
    rm -rf "$dir"
    curl -fsSL "https://static.crates.io/crates/$crate/$crate-$VERSION.crate" | tar -xz -C "$VENDOR"
    curl -fsSL "https://raw.githubusercontent.com/submilli/wasmos/$REV/patches/$crate-$VERSION-submilli.patch" \
      -o "$VENDOR/$crate.patch"
    # Inside a git repository, `git apply` reads the patch's paths relative to the
    # repository's top and skips them silently. Stop it from finding one.
    (cd "$dir" && GIT_CEILING_DIRECTORIES="$VENDOR" git apply "$VENDOR/$crate.patch")
    rm "$VENDOR/$crate.patch"
  done
  grep -q "pub fn request_signal_poll" "$VENDOR/wasmtime-$VERSION/src/runtime/store.rs" \
    || { echo "the wasmos patch did not apply" >&2; exit 1; }
  echo "$REV" > "$STAMP"
fi

cargo test --locked --manifest-path "$CRATE/Cargo.toml"
