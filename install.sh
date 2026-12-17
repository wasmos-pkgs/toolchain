#!/usr/bin/env sh
# Install the wasm64-submilli-linux-musl C/C++ and Rust toolchain from wasmos-pkgs/toolchain releases.
# Usage:
#   curl -fsSL https://github.com/wasmos-pkgs/toolchain/releases/latest/download/install.sh | sh
#   curl -fsSL https://github.com/wasmos-pkgs/toolchain/releases/latest/download/install.sh | sh -s -- --prefix "$HOME/.wasmos/toolchain"

set -eu

REPO="${WASMOS_TOOLCHAIN_REPO:-wasmos-pkgs/toolchain}"
RELEASE_TAG="${WASMOS_RELEASE_TAG:-0.2.0}"
PREFIX="${WASMOS_TOOLCHAIN_DIR:-${HOME:?HOME must be set}/.wasmos/toolchain}"
RUSTUP_NAME="${WASMOS_RUSTUP_NAME:-wasmos}"
LINK_RUSTUP=1

POSTLINK_TAG="${WASMOS_POSTLINK_TAG:-postlink-0.1.0-abi2-r0}"
LLVM_TAG="${WASMOS_LLVM_TAG:-llvm-21.1.8-abi2-r0}"
MUSL_TAG="${WASMOS_MUSL_TAG:-musl-1.2.5-abi2-r0}"
LIBCXX_TAG="${WASMOS_LIBCXX_TAG:-libcxx-21.1.8-abi2-r0}"
RUSTC_TAG="${WASMOS_RUSTC_TAG:-rustc-1.99.1-abi2-r0}"
ZIG_TAG="${WASMOS_ZIG_TAG:-zig-0.16.0-abi2-r0}"

fail() {
    printf 'Error: %s\n' "$*" >&2
    exit 1
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --prefix|--install-dir)
            [ "$#" -ge 2 ] || fail "$1 requires a value"
            PREFIX="$2"
            shift 2
            ;;
        --name)
            [ "$#" -ge 2 ] || fail "$1 requires a value"
            RUSTUP_NAME="$2"
            shift 2
            ;;
        --repo)
            [ "$#" -ge 2 ] || fail "$1 requires a value"
            REPO="$2"
            shift 2
            ;;
        --release|--version)
            [ "$#" -ge 2 ] || fail "$1 requires a value"
            RELEASE_TAG="$2"
            shift 2
            ;;
        --no-rustup)
            LINK_RUSTUP=0
            shift
            ;;
        -h|--help)
            cat <<EOF
Usage: install.sh [OPTIONS]

Options:
  --prefix DIR    Install prefix (default: \$HOME/.wasmos/toolchain)
  --name NAME     rustup linked toolchain name (default: wasmos)
  --repo OWNER/R  GitHub repository (default: wasmos-pkgs/toolchain)
  --release TAG   GitHub Release tag or 'latest' (default: ${RELEASE_TAG})
  --no-rustup     Do not run \`rustup toolchain link\`
EOF
            exit 0
            ;;
        *)
            fail "Unknown option: $1"
            ;;
    esac
done

[ -n "$PREFIX" ] || fail "Install prefix must not be empty"

detect_host() {
    case "$(uname -s):$(uname -m)" in
        Linux:x86_64|Linux:amd64) echo "linux-amd64" ;;
        Linux:aarch64|Linux:arm64) echo "linux-arm64" ;;
        Darwin:arm64|Darwin:aarch64) echo "darwin-arm64" ;;
        *)
            fail "Supported hosts: Linux (amd64, arm64) and macOS (Apple Silicon). Use install.ps1 on Windows."
            ;;
    esac
}

require_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        if [ "$1" = "zstd" ]; then
            fail "required tool 'zstd' not found on PATH. Install it via 'brew install zstd' (macOS) or 'sudo apt-get install zstd' (Debian/Ubuntu)."
        fi
        fail "required tool '$1' not found on PATH."
    fi
}

require_cmd curl
require_cmd tar
require_cmd zstd

if command -v sha256sum >/dev/null 2>&1; then
    HASH_TOOL=sha256sum
elif command -v shasum >/dev/null 2>&1; then
    HASH_TOOL=shasum
else
    fail "neither sha256sum nor shasum found on PATH."
fi

HOST="$(detect_host)"
RELEASE_URL="https://github.com/${REPO}/releases"

# Resolve `latest` once so SHA256SUMS.txt and every archive come from the same release.
if [ "$RELEASE_TAG" = "latest" ]; then
    resolved="$(curl -fsSL --proto '=https' --proto-redir '=https' -o /dev/null -w '%{url_effective}' "${RELEASE_URL}/latest")"
    case "$resolved" in
        "${RELEASE_URL}/tag/"*) RELEASE_TAG="${resolved##*/}" ;;
        *) fail "Could not resolve the latest release tag" ;;
    esac
fi

case "$RELEASE_TAG" in
    ''|*[!a-zA-Z0-9._-]*|-*) fail "Invalid release tag: ${RELEASE_TAG}" ;;
esac

PARENT_DIR="$(dirname "$PREFIX")"
mkdir -p "$PARENT_DIR"

TMPDIR_WORK="$(mktemp -d)"
STAGE="${PARENT_DIR}/.wasmos-toolchain-stage.$$"
BACKUP=""
cleanup() {
    rm -rf "$TMPDIR_WORK" "$STAGE"
    if [ -n "$BACKUP" ] && [ -d "$BACKUP" ] && [ ! -e "$PREFIX" ]; then
        mv "$BACKUP" "$PREFIX" 2>/dev/null || true
    fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

sha256_file() {
    if [ "$HASH_TOOL" = "sha256sum" ]; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

download_and_verify() {
    asset="$1"
    out_dir="$2"

    base="${RELEASE_URL}/download/${RELEASE_TAG}"
    sums="${TMPDIR_WORK}/SHA256SUMS.txt"
    archive="${TMPDIR_WORK}/${asset}"

    if [ ! -f "$sums" ]; then
        echo "==> Downloading SHA256SUMS.txt (${RELEASE_TAG})"
        curl -fsSL --proto '=https' --proto-redir '=https' "${base}/SHA256SUMS.txt" -o "$sums"
    fi

    echo "==> Downloading ${asset} (${RELEASE_TAG})"
    curl -fSL --proto '=https' --proto-redir '=https' --progress-bar "${base}/${asset}" -o "$archive"

    expected="$(awk -v name="$asset" '$2 == name { print $1 }' "$sums")"
    [ "${#expected}" -eq 64 ] || fail "Missing or ambiguous checksum for ${asset} in SHA256SUMS.txt (${RELEASE_TAG})"
    case "$expected" in
        *[!0-9a-fA-F]*) fail "Invalid checksum for ${asset}" ;;
    esac

    actual="$(sha256_file "$archive")"
    if [ "$actual" != "$(printf '%s' "$expected" | tr A-F a-f)" ]; then
        fail "SHA-256 mismatch for ${asset} (expected ${expected}, got ${actual}); existing installation was not changed"
    fi

    mkdir -p "$out_dir"
    zstd -dc "$archive" | tar -xf - -C "$out_dir"
    rm -f "$archive"
}

echo "Installing WasmOS toolchain ${RELEASE_TAG} for ${HOST} into ${PREFIX}"

rm -rf "$STAGE"
mkdir -p "$STAGE/rustc"

download_and_verify "${POSTLINK_TAG}-${HOST}.tar.zst" "$STAGE"
download_and_verify "${LLVM_TAG}-${HOST}.tar.zst"     "$STAGE"
download_and_verify "${MUSL_TAG}-wasm64.tar.zst"      "$STAGE"
download_and_verify "${LIBCXX_TAG}-wasm64.tar.zst"    "$STAGE"
download_and_verify "${RUSTC_TAG}-${HOST}.tar.zst"    "$STAGE/rustc"
download_and_verify "${ZIG_TAG}-${HOST}.tar.zst"      "$STAGE"

# Place wasmos-postlink beside clang so Clang locates it via GetProgramPath
cp "$STAGE/bin/wasmos-postlink" "$STAGE/llvm/bin/wasmos-postlink"
chmod 755 "$STAGE/llvm/bin/wasmos-postlink"

# Ensure rust-objcopy exists in rustc host bin dir (required on macOS for host build scripts)
case "$HOST" in
    darwin-arm64) HOST_TRIPLE="aarch64-apple-darwin" ;;
    linux-amd64)  HOST_TRIPLE="x86_64-unknown-linux-gnu" ;;
    linux-arm64)  HOST_TRIPLE="aarch64-unknown-linux-gnu" ;;
    *)            HOST_TRIPLE="" ;;
esac
if [ -n "$HOST_TRIPLE" ] && [ ! -f "$STAGE/rustc/lib/rustlib/$HOST_TRIPLE/bin/rust-objcopy" ]; then
    mkdir -p "$STAGE/rustc/lib/rustlib/$HOST_TRIPLE/bin"
    cp "$STAGE/llvm/bin/llvm-objcopy" "$STAGE/rustc/lib/rustlib/$HOST_TRIPLE/bin/rust-objcopy"
    chmod 755 "$STAGE/rustc/lib/rustlib/$HOST_TRIPLE/bin/rust-objcopy"
fi

# Place compiler-rt builtins in Clang's resource directory
RES_DIR="$("$STAGE/llvm/bin/clang" --target=wasm64-submilli-linux-musl -print-resource-dir)"
BUILTINS="$STAGE/sysroot/lib/libclang_rt.builtins-wasm64.a"
mkdir -p "$RES_DIR/lib/linux" "$RES_DIR/lib/wasm64-unknown-linux-musl"
cp "$BUILTINS" "$RES_DIR/lib/linux/libclang_rt.builtins-wasm64.a"
cp "$BUILTINS" "$RES_DIR/lib/wasm64-unknown-linux-musl/libclang_rt.builtins.a"

# Verify staged executables before replacing any existing installation
"$STAGE/bin/wasmos-postlink" --help >/dev/null
"$STAGE/llvm/bin/clang" --version >/dev/null
"$STAGE/rustc/bin/rustc" --version >/dev/null
"$STAGE/bin/zig" version >/dev/null

# Swap into $PREFIX on the same filesystem so failure never leaves a broken installation
if [ -e "$PREFIX" ]; then
    BACKUP="${PARENT_DIR}/.wasmos-toolchain-old.$$"
    rm -rf "$BACKUP"
    mv "$PREFIX" "$BACKUP"
fi
mv "$STAGE" "$PREFIX"
if [ -n "$BACKUP" ]; then
    rm -rf "$BACKUP"
    BACKUP=""
fi

if [ "$LINK_RUSTUP" -eq 1 ] && command -v rustup >/dev/null 2>&1; then
    echo "==> Linking rustup toolchain '${RUSTUP_NAME}' -> ${PREFIX}/rustc"
    rustup toolchain link "$RUSTUP_NAME" "$PREFIX/rustc"
fi

cat <<EOF

WasmOS toolchain ${RELEASE_TAG} installed to: ${PREFIX}

1. Add the cross-compiler & linker wrappers to your PATH:
     export PATH="${PREFIX}/bin:\$PATH"

2. Compile C/C++ for WasmOS:
     wasm64-submilli-linux-musl-clang -O2 hello.c -o hello

3. Compile Rust for WasmOS (leaves your default rustup toolchain untouched):
     cargo +${RUSTUP_NAME} build --release --target wasm64-submilli-linux-musl

4. Compile Zig (or C/C++ via zig cc/c++) for WasmOS:
     zig build-exe -target wasm64-submilli-linux-musl hello.zig
EOF
