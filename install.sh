#!/usr/bin/env sh
# Install the wasm64-submilli-linux-musl C/C++ and Rust toolchain from wasmos-pkgs/toolchain releases.
# Usage:
#   curl -fsSL https://github.com/wasmos-pkgs/toolchain/releases/latest/download/install.sh | sh
#   curl -fsSL https://github.com/wasmos-pkgs/toolchain/releases/latest/download/install.sh | sh -s -- --prefix "$HOME/.wasmos/toolchain"

set -eu

REPO="${WASMOS_TOOLCHAIN_REPO:-wasmos-pkgs/toolchain}"
RELEASE_TAG="${WASMOS_RELEASE_TAG:-0.2.0}"
PREFIX="${WASMOS_TOOLCHAIN_DIR:-$HOME/.wasmos/toolchain}"
RUSTUP_NAME="${WASMOS_RUSTUP_NAME:-wasmos}"
LINK_RUSTUP=1

POSTLINK_TAG="${WASMOS_POSTLINK_TAG:-postlink-0.1.0-abi2-r0}"
LLVM_TAG="${WASMOS_LLVM_TAG:-llvm-21.1.8-abi2-r0}"
MUSL_TAG="${WASMOS_MUSL_TAG:-musl-1.2.5-abi2-r0}"
LIBCXX_TAG="${WASMOS_LIBCXX_TAG:-libcxx-21.1.8-abi2-r0}"
RUSTC_TAG="${WASMOS_RUSTC_TAG:-rustc-1.94.1-abi2-r0}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --prefix)
            PREFIX="$2"
            shift 2
            ;;
        --name)
            RUSTUP_NAME="$2"
            shift 2
            ;;
        --repo)
            REPO="$2"
            shift 2
            ;;
        --release)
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
  --release TAG   GitHub Release tag (default: ${RELEASE_TAG})
  --no-rustup     Do not run \`rustup toolchain link\`
EOF
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

detect_host() {
    os="$(uname -s | tr '[:upper:]' '[:lower:]')"
    arch="$(uname -m)"
    case "$os" in
        linux) os="linux" ;;
        darwin) os="darwin" ;;
        *)
            echo "Unsupported OS: $os (use install.ps1 on Windows)" >&2
            exit 1
            ;;
    esac
    case "$arch" in
        x86_64|amd64) arch="amd64" ;;
        aarch64|arm64) arch="arm64" ;;
        *)
            echo "Unsupported architecture: $arch" >&2
            exit 1
            ;;
    esac
    host="${os}-${arch}"
    case "$host" in
        linux-amd64|linux-arm64|darwin-arm64) echo "$host" ;;
        *)
            echo "No prebuilt toolchain available for host: $host" >&2
            exit 1
            ;;
    esac
}

require_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "Error: required tool '$1' not found on PATH." >&2
        if [ "$1" = "zstd" ]; then
            echo "Install it via 'brew install zstd' (macOS) or 'sudo apt-get install zstd' (Debian/Ubuntu)." >&2
        fi
        exit 1
    fi
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "Error: neither sha256sum nor shasum found on PATH." >&2
        exit 1
    fi
}

download_and_verify() {
    asset="$1"
    out_dir="$2"

    base="https://github.com/${REPO}/releases/download/${RELEASE_TAG}"
    sums="${TMPDIR_WORK}/SHA256SUMS.txt"
    archive="${TMPDIR_WORK}/${asset}"

    if [ ! -f "$sums" ]; then
        echo "==> Downloading SHA256SUMS.txt (${RELEASE_TAG})"
        curl -fsSL "${base}/SHA256SUMS.txt" -o "$sums"
    fi

    echo "==> Downloading ${asset} (${RELEASE_TAG})"
    curl -fSL --progress-bar "${base}/${asset}" -o "$archive"

    expected="$(awk -v name="$asset" '$2 == name { print $1 }' "$sums")"
    if [ -z "$expected" ]; then
        echo "Error: ${asset} not listed in SHA256SUMS.txt (${RELEASE_TAG})" >&2
        exit 1
    fi
    actual="$(sha256_file "$archive")"
    if [ "$actual" != "$expected" ]; then
        echo "Error: SHA-256 mismatch for ${asset} (expected ${expected}, got ${actual})" >&2
        exit 1
    fi

    mkdir -p "$out_dir"
    zstd -dc "$archive" | tar -xf - -C "$out_dir"
    rm -f "$archive"
}

require_cmd curl
require_cmd tar
require_cmd zstd

HOST="$(detect_host)"
TMPDIR_WORK="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_WORK"' EXIT INT TERM

echo "Installing WasmOS toolchain ${RELEASE_TAG} for ${HOST} into ${PREFIX}"

STAGE="${TMPDIR_WORK}/stage"
mkdir -p "$STAGE/rustc"

download_and_verify "${POSTLINK_TAG}-${HOST}.tar.zst" "$STAGE"
download_and_verify "${LLVM_TAG}-${HOST}.tar.zst"     "$STAGE"
download_and_verify "${MUSL_TAG}-wasm64.tar.zst"      "$STAGE"
download_and_verify "${LIBCXX_TAG}-wasm64.tar.zst"    "$STAGE"
download_and_verify "${RUSTC_TAG}-${HOST}.tar.zst"    "$STAGE/rustc"

# Place wasmos-postlink beside clang so Clang locates it via GetProgramPath
cp "$STAGE/bin/wasmos-postlink" "$STAGE/llvm/bin/wasmos-postlink"
chmod +x "$STAGE/llvm/bin/wasmos-postlink"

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
    chmod +x "$STAGE/rustc/lib/rustlib/$HOST_TRIPLE/bin/rust-objcopy"
fi

# Place compiler-rt builtins in Clang's resource directory
RES_DIR="$("$STAGE/llvm/bin/clang" --target=wasm64-submilli-linux-musl -print-resource-dir)"
BUILTINS="$STAGE/sysroot/lib/libclang_rt.builtins-wasm64.a"
mkdir -p "$RES_DIR/lib/linux" "$RES_DIR/lib/wasm64-unknown-linux-musl"
cp "$BUILTINS" "$RES_DIR/lib/linux/libclang_rt.builtins-wasm64.a"
cp "$BUILTINS" "$RES_DIR/lib/wasm64-unknown-linux-musl/libclang_rt.builtins.a"

# Install into $PREFIX cleanly
mkdir -p "$(dirname "$PREFIX")"
if [ -d "$PREFIX" ]; then
    rm -rf "$PREFIX"
fi
mv "$STAGE" "$PREFIX"

if [ "$LINK_RUSTUP" -eq 1 ] && command -v rustup >/dev/null 2>&1; then
    echo "==> Linking rustup toolchain '${RUSTUP_NAME}' -> ${PREFIX}/rustc"
    rustup toolchain link "$RUSTUP_NAME" "$PREFIX/rustc"
fi

cat <<EOF

WasmOS toolchain installed to: ${PREFIX}

1. Add the cross-compiler & linker wrappers to your PATH:
     export PATH="${PREFIX}/bin:\$PATH"

2. Compile C/C++ for WasmOS:
     wasm64-submilli-linux-musl-clang -O2 hello.c -o hello

3. Compile Rust for WasmOS (leaves your default rustup toolchain untouched):
     cargo +${RUSTUP_NAME} build --release --target wasm64-submilli-linux-musl
EOF
