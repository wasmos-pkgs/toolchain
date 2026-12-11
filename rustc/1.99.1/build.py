#!/usr/bin/env python3
"""Build Rust 1.99.1 (`rustc` + precompiled `std`/`proc_macro`/`test`) with built-in
`wasm64-submilli-linux-musl` target for the current host, linked against our patched LLVM 21.1.8.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import urllib.request

TOOL_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402

TRIPLE = common.TRIPLE


def normalize_patch_lf(patch_file: pathlib.Path, work: pathlib.Path) -> pathlib.Path:
    """Return a pure-LF copy of `patch_file` so `git apply` works cleanly on Windows."""
    out_dir = work / "lf-patches"
    out_dir.mkdir(parents=True, exist_ok=True)
    out = out_dir / patch_file.name
    raw = patch_file.read_bytes().replace(b"\r\n", b"\n")
    out.write_bytes(raw)
    return out


def fetch_and_patch_libc(
    libc_ver: str, work: pathlib.Path, dst: pathlib.Path, patch_file: pathlib.Path
) -> None:
    if dst.is_dir():
        shutil.rmtree(dst)
    tmp_dir = work / "libc-patch-tmp"
    if tmp_dir.exists():
        shutil.rmtree(tmp_dir)
    tmp_dir.mkdir(parents=True, exist_ok=True)
    tmp_archive = tmp_dir / f"libc-{libc_ver}.crate"
    url = f"https://static.crates.io/crates/libc/libc-{libc_ver}.crate"
    print(f"Downloading {url}", flush=True)
    urllib.request.urlretrieve(url, tmp_archive)
    with tarfile.open(tmp_archive, "r:gz") as tf:
        tf.extractall(tmp_dir)
    tmp_archive.unlink(missing_ok=True)
    extracted = tmp_dir / f"libc-{libc_ver}"
    lf_patch = normalize_patch_lf(patch_file, work)
    # Run `git apply` outside the rust-src git tree so relative paths resolve cleanly. The work
    # dir may sit inside another repository (`build/` of this one): stop git from finding it, or
    # `git apply` takes paths as relative to that repository's root and skips all of them.
    env = os.environ.copy()
    env["GIT_CEILING_DIRECTORIES"] = str(tmp_dir.resolve())
    common.run(["git", "apply", "--whitespace=nowarn", str(lf_patch)], cwd=extracted, env=env)
    shutil.move(str(extracted), str(dst))
    shutil.rmtree(tmp_dir, ignore_errors=True)


def bundle_official_cargo(
    upstream_version: str,
    host_triple: str,
    work: pathlib.Path,
    pkg_stage: pathlib.Path,
) -> pathlib.Path:
    """Download, SHA-256 verify, and install matching official `cargo` into `pkg_stage`."""
    base_url = f"https://static.rust-lang.org/dist/cargo-{upstream_version}-{host_triple}.tar.xz"
    sha_url = f"{base_url}.sha256"
    cargo_dir = work / f"cargo-dist-{host_triple}"
    if cargo_dir.exists():
        shutil.rmtree(cargo_dir)
    cargo_dir.mkdir(parents=True, exist_ok=True)

    print(f"Downloading {sha_url}", flush=True)
    with urllib.request.urlopen(sha_url, timeout=60) as resp:
        expected_sha = resp.read().decode("utf-8").strip().split()[0].lower()

    archive = cargo_dir / f"cargo-{upstream_version}-{host_triple}.tar.xz"
    print(f"Downloading {base_url}", flush=True)
    urllib.request.urlretrieve(base_url, archive)
    actual_sha = common.sha256_file(archive)
    if actual_sha != expected_sha:
        raise SystemExit(
            f"SHA-256 mismatch for {archive.name}: expected {expected_sha}, got {actual_sha}"
        )

    with tarfile.open(archive, "r:xz") as tf:
        tf.extractall(cargo_dir)

    component_root = cargo_dir / f"cargo-{upstream_version}-{host_triple}" / "cargo"
    sfx = common.exe_suffix()
    src_cargo = component_root / "bin" / f"cargo{sfx}"
    if not src_cargo.is_file():
        raise SystemExit(f"Expected cargo binary not found at {src_cargo}")

    dst_bin = pkg_stage / "bin"
    dst_bin.mkdir(parents=True, exist_ok=True)
    dst_cargo = dst_bin / f"cargo{sfx}"
    shutil.copy2(src_cargo, dst_cargo)
    if not common.is_windows():
        dst_cargo.chmod(0o755)

    src_libexec = component_root / "libexec"
    if src_libexec.is_dir():
        shutil.copytree(src_libexec, pkg_stage / "libexec", dirs_exist_ok=True)

    shutil.rmtree(cargo_dir, ignore_errors=True)
    print(f"Bundled official cargo {upstream_version} -> {dst_cargo}", flush=True)
    return dst_cargo


def toml_path(p: pathlib.Path) -> str:
    return p.resolve().as_posix()


def fetch_crate(name: str, version: str, patches_dir: pathlib.Path) -> pathlib.Path:
    dst = patches_dir / f"{name}-{version}"
    if dst.is_dir():
        return dst
    patches_dir.mkdir(parents=True, exist_ok=True)
    archive = patches_dir / f"{name}-{version}.crate"
    url = f"https://static.crates.io/crates/{name}/{name}-{version}.crate"
    print(f"Downloading {url}", flush=True)
    urllib.request.urlretrieve(url, archive)
    with tarfile.open(archive, "r:gz") as tf:
        tf.extractall(patches_dir)
    archive.unlink(missing_ok=True)
    if not dst.is_dir():
        raise SystemExit(f"Expected crate directory {dst}")
    return dst


def write_llvm_config_shim(llvm_dev: pathlib.Path, llvm_ver: str, shim_path: pathlib.Path) -> None:
    shim_code = f'''#!/usr/bin/env python3
import pathlib, sys

LLVM_DEV = pathlib.Path({str(llvm_dev.resolve())!r})
LIB_DIR = LLVM_DEV / "lib"
INC_DIR = LLVM_DEV / "include"

all_libs = sorted(
    p.stem[3:] for p in LIB_DIR.glob("libLLVM*.a")
    if p.stem != "libLLVMLineEditor"
)

args = sys.argv[1:]
out = []
i = 0
while i < len(args):
    a = args[i]
    if a == "--version":
        out.append({llvm_ver!r})
    elif a == "--prefix":
        out.append(str(LLVM_DEV))
    elif a == "--bindir":
        out.append(str(LLVM_DEV / "bin"))
    elif a == "--includedir":
        out.append(str(INC_DIR))
    elif a == "--libdir":
        out.append(str(LIB_DIR))
    elif a == "--cmakedir":
        out.append(str(LIB_DIR / "cmake/llvm"))
    elif a == "--host-target":
        out.append({TRIPLE!r})
    elif a == "--build-mode":
        out.append("Release")
    elif a == "--assertion-mode":
        out.append("OFF")
    elif a == "--has-rtti":
        out.append("NO")
    elif a == "--shared-mode":
        out.append("static")
    elif a == "--targets-built":
        out.append("WebAssembly")
    elif a == "--components":
        out.append("webassembly ipo bitreader bitwriter linker asmparser lto coverage instrumentation all-targets")
    elif a == "--cxxflags":
        out.append(
            f"-I{{INC_DIR}} -std=c++17 -Os -fPIC -ffunction-sections -fdata-sections "
            "-fno-exceptions -funwind-tables -fno-rtti "
            "-D_GNU_SOURCE -D__STDC_CONSTANT_MACROS -D__STDC_FORMAT_MACROS -D__STDC_LIMIT_MACROS "
            "-DLLVM_BUILD_STATIC"
        )
    elif a == "--ldflags":
        out.append(f"-L{{LIB_DIR}}")
    elif a == "--libs":
        out.append(" ".join(f"-l{{name}}" for name in all_libs))
        break
    elif a in ("--system-libs", "--link-static", "--link-shared"):
        pass
    i += 1
print(" ".join(out))
'''
    shim_path.write_text(shim_code, encoding="utf-8")
    shim_path.chmod(shim_path.stat().st_mode | stat.S_IEXEC)


def build_linux_wasm64(
    cfg: dict[str, object],
    tag: str,
    work: pathlib.Path,
    dist_dir: pathlib.Path,
    deps_dir: pathlib.Path | None,
    toolchain_override: pathlib.Path | None,
    llvm_dev_override: pathlib.Path | None,
) -> None:
    hid = common.host_id()
    tc_prefix = work / f"tc-{hid}-for-wasm64"
    llvm_dev = work / "llvm-dev-linux-wasm64"

    if toolchain_override is not None:
        tc_prefix = toolchain_override.resolve()
    else:
        if tc_prefix.exists():
            shutil.rmtree(tc_prefix)
        tc_prefix.mkdir(parents=True, exist_ok=True)
        for kind in ("postlink", "llvm", "musl", "libcxx", "rustc"):
            dirs = sorted((REPO_ROOT / kind).glob("*/tool.toml"))
            if not dirs:
                raise SystemExit(f"Missing {kind}/*/tool.toml")
            # The host rustc must be this very version: it compiles these sources
            # and its target std .rlibs are bundled as they are.
            dep_dir = TOOL_DIR if kind == "rustc" else dirs[-1].parent
            dep_cfg = common.load_tool_toml(dep_dir)
            dep_tag = common.release_tag(dep_cfg)
            suffix = "wasm64" if kind in ("musl", "libcxx") else hid
            dest = tc_prefix / "rustc" if kind == "rustc" else tc_prefix
            common.fetch_tool_artifact(
                dep_tag,
                f"{dep_tag}-{suffix}.tar.zst",
                dest,
                local_dir=deps_dir,
            )
        postlink_src = tc_prefix / "bin/wasmos-postlink"
        postlink_dst = tc_prefix / "llvm/bin/wasmos-postlink"
        if postlink_src.is_file():
            shutil.copy2(postlink_src, postlink_dst)
            postlink_dst.chmod(0o755)
        builtins_a = tc_prefix / "sysroot/lib/libclang_rt.builtins-wasm64.a"
        res_dir = subprocess.check_output(
            [str(tc_prefix / "llvm/bin/clang"), f"--target={TRIPLE}", "-print-resource-dir"],
            text=True,
        ).strip()
        for dst in (
            pathlib.Path(res_dir) / "lib/linux/libclang_rt.builtins-wasm64.a",
            pathlib.Path(res_dir) / "lib/wasm64-unknown-linux-musl/libclang_rt.builtins.a",
        ):
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(builtins_a, dst)

    llvm_dirs = sorted((REPO_ROOT / "llvm").glob("*/tool.toml"))
    llvm_cfg = common.load_tool_toml(llvm_dirs[-1].parent)
    llvm_tag = common.release_tag(llvm_cfg)
    llvm_ver = str(llvm_cfg["upstream_version"])

    if llvm_dev_override is not None:
        llvm_dev = llvm_dev_override.resolve()
    else:
        if llvm_dev.exists():
            shutil.rmtree(llvm_dev)
        llvm_dev.mkdir(parents=True, exist_ok=True)
        dev_tag = common.dev_release_tag(llvm_cfg)
        common.fetch_tool_artifact(
            llvm_tag,
            f"{dev_tag}-linux-wasm64.tar.zst",
            llvm_dev,
            local_dir=deps_dir,
        )

    rust_src = work / "rust-src-wasm64"
    common.git_clone_tag(str(cfg["upstream_repo"]), str(cfg["upstream_tag"]), rust_src)
    common.run(["git", "submodule", "update", "--init", "--depth", "1", "library/backtrace"], cwd=rust_src)
    common.apply_patch_idempotent(
        rust_src, normalize_patch_lf(TOOL_DIR / f"rust-{cfg['upstream_version']}-submilli.patch", work)
    )
    common.apply_patch_idempotent(
        rust_src / "library/backtrace", normalize_patch_lf(TOOL_DIR / "backtrace-wasm64.patch", work)
    )
    fetch_and_patch_libc(
        str(cfg["libc_version"]),
        work,
        rust_src / "library/wasmos-libc",
        TOOL_DIR / f"libc-{cfg['libc_version']}-submilli.patch",
    )

    # Match locked `libc` version in rust-src/Cargo.lock so [patch.crates-io] applies cleanly
    lock_text = (rust_src / "Cargo.lock").read_text(encoding="utf-8")
    m_libc = re.search(r'name = "libc"\nversion = "([^"]+)"', lock_text)
    if m_libc:
        locked_libc = m_libc.group(1)
        libc_toml = rust_src / "library/wasmos-libc/Cargo.toml"
        libc_toml.write_text(
            re.sub(r'^version = "[^"]+"', f'version = "{locked_libc}"', libc_toml.read_text(encoding="utf-8"), count=1, flags=re.MULTILINE),
            encoding="utf-8",
        )

    m_lrs = re.search(r'name = "linux-raw-sys"\nversion = "([^"]+)"', lock_text)
    m_rx = re.search(r'name = "rustix"\nversion = "([^"]+)"', lock_text)
    m_st = re.search(r'name = "stacker"\nversion = "([^"]+)"', lock_text)
    patches_dir = work / "crate-patches-wasm64"
    lrs_dir = fetch_crate("linux-raw-sys", m_lrs.group(1) if m_lrs else "0.11.0", patches_dir)
    rx_dir = fetch_crate("rustix", m_rx.group(1) if m_rx else "1.1.2", patches_dir)
    st_dir = fetch_crate("stacker", m_st.group(1) if m_st else "0.1.21", patches_dir)

    lrs_lib = lrs_dir / "src/lib.rs"
    lrs_t = lrs_lib.read_text(encoding="utf-8")
    if 'target_arch = "wasm64"' not in lrs_t:
        lrs_lib.write_text(
            lrs_t.replace('target_arch = "aarch64"', 'any(target_arch = "aarch64", target_arch = "wasm64")'),
            encoding="utf-8",
        )
    rx_ioctl = rx_dir / "src/ioctl/linux.rs"
    rx_it = rx_ioctl.read_text(encoding="utf-8")
    if 'target_arch = "wasm64"' not in rx_it:
        rx_ioctl.write_text(
            rx_it.replace('target_arch = "csky"', 'target_arch = "csky",\n    target_arch = "wasm64"'),
            encoding="utf-8",
        )
    rx_c = rx_dir / "src/backend/libc/c.rs"
    rx_ct = rx_c.read_text(encoding="utf-8")
    if 'target_arch = "wasm64"' not in rx_ct:
        rx_c.write_text(
            rx_ct.replace(
                'all(target_arch = "loongarch64", target_env = "musl")',
                'all(target_arch = "loongarch64", target_env = "musl"),\n        all(target_arch = "wasm64", target_env = "musl")',
            ),
            encoding="utf-8",
        )
    st_mod = st_dir / "src/backends/mod.rs"
    st_t = st_mod.read_text(encoding="utf-8")
    if 'target_arch = "wasm64"' not in st_t:
        st_mod.write_text(
            st_t.replace('if #[cfg(miri)]', 'if #[cfg(any(miri, target_arch = "wasm64"))]'),
            encoding="utf-8",
        )

    # Link rustc_driver statically into rustc-main for static wasm64 host
    rd_toml = rust_src / "compiler/rustc_driver/Cargo.toml"
    rd_toml.write_text(
        rd_toml.read_text(encoding="utf-8").replace('crate-type = ["dylib"]', 'crate-type = ["rlib"]'),
        encoding="utf-8",
    )

    ws_toml = rust_src / "Cargo.toml"
    ws_text = ws_toml.read_text(encoding="utf-8")
    if "wasmos-libc" not in ws_text:
        ws_text += f"""
[patch.crates-io]
libc = {{ path = "{toml_path(rust_src / 'library/wasmos-libc')}" }}
linux-raw-sys = {{ path = "{toml_path(lrs_dir)}" }}
rustix = {{ path = "{toml_path(rx_dir)}" }}
stacker = {{ path = "{toml_path(st_dir)}" }}
"""
        ws_toml.write_text(ws_text, encoding="utf-8")

    llvm_shim = work / "llvm-config-wasm64"
    write_llvm_config_shim(llvm_dev, llvm_ver, llvm_shim)

    host_rustc = tc_prefix / "rustc/bin/rustc"
    host_cargo = tc_prefix / "rustc/bin/cargo"
    host_ver = subprocess.check_output([str(host_rustc), "--version"], text=True).strip()
    # Match host rustc's exact version string (e.g. `1.99.1-dev`) so target std .rlibs match byte-for-byte
    cfg_version = host_ver.removeprefix("rustc ").strip()

    target_dir = work / "target-linux-wasm64"
    env = os.environ.copy()
    env["PATH"] = f"{tc_prefix / 'bin'}:{tc_prefix / 'rustc/bin'}:{env.get('PATH', '')}"
    env["RUSTC"] = str(host_rustc)
    env["RUSTC_BOOTSTRAP"] = "1"
    env["RUSTC_INSTALL_BINDIR"] = "bin"
    env["CFG_RELEASE"] = f"{cfg['upstream_version']}-dev"
    env["CFG_RELEASE_CHANNEL"] = "dev"
    env["CFG_VERSION"] = cfg_version
    env["CFG_DEFAULT_CODEGEN_BACKEND"] = "llvm"
    env["CFG_LIBDIR_RELATIVE"] = "lib"
    env["CFG_OMIT_GIT_HASH"] = "1"
    env["CFG_COMPILER_HOST_TRIPLE"] = TRIPLE
    env["LLVM_CONFIG"] = str(llvm_shim)
    env["LLVM_USE_LIBCXX"] = "1"
    env["LLVM_LINKER_FLAGS"] = f"-L{tc_prefix / 'sysroot/lib'} -lc++abi"
    env["REAL_LIBRARY_PATH_VAR"] = "DYLD_LIBRARY_PATH" if hid.startswith("darwin-") else "LD_LIBRARY_PATH"
    env["CC_wasm64_submilli_linux_musl"] = str(tc_prefix / f"bin/{TRIPLE}-clang")
    env["CXX_wasm64_submilli_linux_musl"] = str(tc_prefix / f"bin/{TRIPLE}-clang++")
    env["AR_wasm64_submilli_linux_musl"] = str(tc_prefix / f"bin/{TRIPLE}-ar")
    env["CFLAGS_wasm64_submilli_linux_musl"] = "-fPIC"
    env["CXXFLAGS_wasm64_submilli_linux_musl"] = "-fPIC"
    env["CARGO_TARGET_WASM64_SUBMILLI_LINUX_MUSL_LINKER"] = str(tc_prefix / f"bin/{TRIPLE}-rust-linker")
    env["CARGO_PROFILE_RELEASE_OPT_LEVEL"] = "s"
    env["CARGO_PROFILE_RELEASE_CODEGEN_UNITS"] = "16"
    # Build rustc as a dynamically-linked PIE against libc.so so self-hosted rustc can dlopen() proc-macro .so crates.
    env["RUSTFLAGS"] = (
        "-C target-feature=-crt-static "
        "-C link-arg=-Wl,--gc-sections "
        "-C link-arg=-Wl,--no-export-dynamic"
    )

    common.run(
        [
            str(host_cargo),
            "build",
            "--release",
            "--target",
            TRIPLE,
            "--manifest-path",
            str(rust_src / "Cargo.toml"),
            "--target-dir",
            str(target_dir),
            "-p",
            "rustc-main",
            "--bin",
            "rustc-main",
            "--features",
            "llvm",
        ],
        env=env,
    )

    built_bin = target_dir / TRIPLE / "release/rustc-main"
    if not built_bin.is_file():
        raise SystemExit(f"Expected cross-compiled rustc not found: {built_bin}")

    # Collect rustc_private rlibs (`compiler/*` crates and `thin_vec`) built for `rustc-main` so
    # `clippy` and `rustfmt` resolve `extern crate rustc_*;` cleanly without conflicting
    # with crates.io crates (such as multiple `rustc_hash` versions).
    rustc_deps_dir = target_dir / TRIPLE / "release/deps"
    rustc_private_dir = work / "rustc-private-libs"
    if rustc_private_dir.exists():
        shutil.rmtree(rustc_private_dir)
    rustc_private_dir.mkdir(parents=True, exist_ok=True)
    compiler_crates = {
        p.name.replace("-", "_")
        for p in (rust_src / "compiler").iterdir()
        if p.is_dir() and (p / "Cargo.toml").is_file()
    }
    compiler_crates.add("thin_vec")
    for rlib in rustc_deps_dir.glob("*.rlib"):
        crate_name = rlib.name.removeprefix("lib").rsplit("-", 1)[0]
        if crate_name in compiler_crates:
            os.symlink(rlib, rustc_private_dir / rlib.name)

    rustc_host_deps_dir = target_dir / "release/deps"
    rustc_llvm_out_flags = " ".join(
        f"-L native={p}"
        for p in sorted((target_dir / TRIPLE / "release/build").glob("rustc_llvm-*/out"))
        if p.is_dir()
    )
    tools_target_dir = work / "target-tools-linux-wasm64"
    tools_env = env.copy()
    tools_env["RUSTFLAGS"] = (
        f"-C target-feature=-crt-static -C link-arg=-Wl,--gc-sections "
        f"-C link-arg=-Wl,--no-export-dynamic "
        f"-L crate={rustc_private_dir} -L dependency={rustc_deps_dir} "
        f"-L dependency={rustc_host_deps_dir} "
        f"{rustc_llvm_out_flags} "
        f"-L native={llvm_dev / 'lib'} -L native={tc_prefix / 'sysroot/lib'}"
    )
    common.run(
        [
            str(host_cargo),
            "build",
            "--release",
            "--target",
            TRIPLE,
            "--manifest-path",
            str(rust_src / "Cargo.toml"),
            "--target-dir",
            str(tools_target_dir),
            "-p",
            "clippy",
            "--bin",
            "clippy-driver",
            "--bin",
            "cargo-clippy",
            "-p",
            "rustfmt-nightly",
            "--bin",
            "rustfmt",
            "--bin",
            "cargo-fmt",
        ],
        env=tools_env,
    )

    pkg_stage = work / "stage-linux-wasm64"
    if pkg_stage.exists():
        shutil.rmtree(pkg_stage)
    (pkg_stage / "bin").mkdir(parents=True, exist_ok=True)

    staged_bins = [
        ("rustc", built_bin, True),
        ("clippy-driver", tools_target_dir / TRIPLE / "release/clippy-driver", True),
        ("cargo-clippy", tools_target_dir / TRIPLE / "release/cargo-clippy", False),
        ("rustfmt", tools_target_dir / TRIPLE / "release/rustfmt", False),
        ("cargo-fmt", tools_target_dir / TRIPLE / "release/cargo-fmt", False),
    ]
    for bin_name, src_bin, require_dylink in staged_bins:
        if not src_bin.is_file():
            raise SystemExit(f"Expected cross-compiled {bin_name} not found: {src_bin}")
        dst_bin = pkg_stage / "bin" / bin_name
        shutil.copy2(src_bin, dst_bin)
        common.run([
            str(tc_prefix / f"bin/{TRIPLE}-strip"),
            "--strip-debug",
            "--keep-section=submilli.target",
            "--keep-section=dylink.0",
            str(dst_bin),
        ])
        if dst_bin.read_bytes()[:4] != b"\x00asm":
            raise SystemExit(f"Cross-compiled {bin_name} is not Wasm: {dst_bin}")
        custom_secs = _parse_wasm_custom_sections(dst_bin)
        if "submilli.target" not in custom_secs:
            raise SystemExit(f"Cross-compiled {bin_name} missing submilli.target section: {custom_secs}")
        if require_dylink and "dylink.0" not in custom_secs:
            raise SystemExit(f"Cross-compiled {bin_name} must be dynamically-linked PIE (missing dylink.0): {custom_secs}")
        dst_bin.chmod(0o755)
        print(f"Staged wasm64 {bin_name} -> {dst_bin} ({dst_bin.stat().st_size} bytes, dylink={'dylink.0' in custom_secs})", flush=True)

    # Bundle precompiled wasm64-submilli-linux-musl target std/core/alloc/proc_macro/test .rlibs
    src_rustlib = tc_prefix / "rustc/lib/rustlib" / TRIPLE / "lib"
    dst_rustlib = pkg_stage / "lib/rustlib" / TRIPLE / "lib"
    shutil.copytree(src_rustlib, dst_rustlib, symlinks=True)

    # Restore original libc version in bundled share/wasmos/libc
    fetch_and_patch_libc(
        str(cfg["libc_version"]),
        work,
        pkg_stage / "share/wasmos/libc",
        TOOL_DIR / f"libc-{cfg['libc_version']}-submilli.patch",
    )

    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "abi": common.abi_major(cfg),
        "rev": common.tool_rev(cfg),
        "host": "linux-wasm64",
        "host_triple": TRIPLE,
        "target_triple": TRIPLE,
    }
    (pkg_stage / "rustc.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
    out_archive = dist_dir / f"{tag}-linux-wasm64.tar.zst"
    common.pack_tar_zst(pkg_stage, out_archive)


def _read_uleb128(data: bytes, pos: int) -> tuple[int, int]:
    val = 0
    shift = 0
    while True:
        b = data[pos]
        pos += 1
        val |= (b & 0x7F) << shift
        if (b & 0x80) == 0:
            return val, pos
        shift += 7


def _parse_wasm_custom_sections(wasm_path: pathlib.Path) -> set[str]:
    """Return the set of custom section names present in a Wasm module."""
    data = wasm_path.read_bytes()
    if data[:8] != b"\x00asm\x01\x00\x00\x00":
        raise SystemExit(f"Not a valid Wasm binary: {wasm_path}")
    names: set[str] = set()
    pos = 8
    while pos < len(data):
        sec_id = data[pos]
        pos += 1
        sec_len, pos = _read_uleb128(data, pos)
        sec_end = pos + sec_len
        if sec_id == 0:
            nlen, p = _read_uleb128(data, pos)
            names.add(data[p : p + nlen].decode("utf-8", errors="replace"))
        pos = sec_end
    return names


def _find_imported_global_idx(wasm_path: pathlib.Path, mod_name: str, field_name: str) -> int:
    """Return the global index of imported global `(mod_name, field_name)` in a Wasm object."""
    data = wasm_path.read_bytes()
    if data[:8] != b"\x00asm\x01\x00\x00\x00":
        raise SystemExit(f"Not a valid Wasm binary: {wasm_path}")
    pos = 8
    while pos < len(data):
        sec_id = data[pos]
        pos += 1
        sec_len, pos = _read_uleb128(data, pos)
        sec_end = pos + sec_len
        if sec_id == 2:  # Import section
            count, p = _read_uleb128(data, pos)
            global_idx = 0
            for _ in range(count):
                mlen, p = _read_uleb128(data, p)
                mname = data[p : p + mlen].decode("utf-8", errors="replace")
                p += mlen
                flen, p = _read_uleb128(data, p)
                fname = data[p : p + flen].decode("utf-8", errors="replace")
                p += flen
                kind = data[p]
                p += 1
                if kind == 0:  # func
                    _, p = _read_uleb128(data, p)
                elif kind == 1:  # table
                    p += 1  # elemtype
                    flags = data[p]
                    p += 1
                    _, p = _read_uleb128(data, p)
                    if flags & 1:
                        _, p = _read_uleb128(data, p)
                elif kind == 2:  # memory
                    flags = data[p]
                    p += 1
                    _, p = _read_uleb128(data, p)
                    if flags & 1:
                        _, p = _read_uleb128(data, p)
                elif kind == 3:  # global
                    p += 2  # valtype + mutability
                    if mname == mod_name and fname == field_name:
                        return global_idx
                    global_idx += 1
                elif kind == 4:  # tag
                    p += 1  # attribute
                    _, p = _read_uleb128(data, p)
                else:
                    raise SystemExit(f"Unsupported Wasm import kind {kind} in {wasm_path}")
        pos = sec_end
    raise SystemExit(f"Imported global {mod_name}.{field_name} not found in {wasm_path}")


def _parse_wasm_metadata(wasm_path: pathlib.Path) -> tuple[dict[str, tuple[int, int]], list[tuple[str, str]]]:
    """Return `(exports_by_name -> (kind, index), target_features -> [(prefix, name)])`."""
    data = wasm_path.read_bytes()
    if data[:8] != b"\x00asm\x01\x00\x00\x00":
        raise SystemExit(f"Not a valid Wasm binary: {wasm_path}")
    exports: dict[str, tuple[int, int]] = {}
    features: list[tuple[str, str]] = []
    pos = 8
    while pos < len(data):
        sec_id = data[pos]
        pos += 1
        sec_len, pos = _read_uleb128(data, pos)
        sec_end = pos + sec_len
        if sec_id == 7:  # Export section
            count, p = _read_uleb128(data, pos)
            for _ in range(count):
                nlen, p = _read_uleb128(data, p)
                name = data[p : p + nlen].decode("utf-8", errors="replace")
                p += nlen
                kind = data[p]
                p += 1
                idx, p = _read_uleb128(data, p)
                exports[name] = (kind, idx)
        elif sec_id == 0:  # Custom section
            nlen, p = _read_uleb128(data, pos)
            name = data[p : p + nlen].decode("utf-8", errors="replace")
            p += nlen
            if name == "target_features":
                count, p = _read_uleb128(data, p)
                for _ in range(count):
                    prefix = chr(data[p])
                    p += 1
                    flen, p = _read_uleb128(data, p)
                    fname = data[p : p + flen].decode("utf-8", errors="replace")
                    p += flen
                    features.append((prefix, fname))
        pos = sec_end
    return exports, features


def _verify_wasm_disasm(
    llvm_objdump: pathlib.Path,
    wasm_path: pathlib.Path,
    *,
    sp_global_idx: int,
    tls_global_idx: int | None,
    require_atomics: bool,
    allowed_sp_readonly_funcs: set[str],
    check_all_funcs_no_redzone: bool,
) -> None:
    """Verify M0-08 codegen invariants on a Wasm object or linked binary."""
    disasm = subprocess.check_output(
        [str(llvm_objdump), "-d", str(wasm_path)],
        text=True,
    )
    func_re = re.compile(r"^[0-9a-fA-F]+\s+<([^>]+)>:\s*$")
    gget_re = re.compile(r"\bglobal\.get\s+(\d+)\b")
    gset_re = re.compile(r"\bglobal\.set\s+(\d+)\b")
    atomic_re = re.compile(r"\b(?:i32|i64)\.atomic\.")

    funcs_sp_get_without_set: list[str] = []
    has_atomic_inst = False
    has_tls_get = False

    cur_func: str | None = None
    cur_sp_get = False
    cur_sp_set = False

    def finish_func() -> None:
        if cur_func is not None and cur_sp_get and not cur_sp_set:
            if cur_func not in allowed_sp_readonly_funcs:
                funcs_sp_get_without_set.append(cur_func)

    for line in disasm.splitlines():
        m = func_re.match(line)
        if m:
            finish_func()
            cur_func = m.group(1)
            cur_sp_get = False
            cur_sp_set = False
            continue
        if cur_func is None or cur_func == "CODE":
            continue
        mg = gget_re.search(line)
        if mg:
            idx = int(mg.group(1))
            if idx == sp_global_idx:
                cur_sp_get = True
            if tls_global_idx is not None and idx == tls_global_idx:
                has_tls_get = True
        ms = gset_re.search(line)
        if ms and int(ms.group(1)) == sp_global_idx:
            cur_sp_set = True
        if atomic_re.search(line):
            has_atomic_inst = True
    finish_func()

    if require_atomics and not has_atomic_inst:
        raise SystemExit(f"Verification failed for {wasm_path}: no Wasm atomic instructions emitted")
    if tls_global_idx is not None and not has_tls_get:
        raise SystemExit(
            f"Verification failed for {wasm_path}: no native TLS accesses (global.get {tls_global_idx})"
        )
    if check_all_funcs_no_redzone and funcs_sp_get_without_set:
        sample = ", ".join(funcs_sp_get_without_set[:10])
        raise SystemExit(
            f"Verification failed for {wasm_path}: {len(funcs_sp_get_without_set)} function(s) "
            f"read __stack_pointer (global {sp_global_idx}) without writing it back (red zone?): {sample}"
        )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist-dir", type=pathlib.Path, default=REPO_ROOT / "dist")
    parser.add_argument("--deps-dir", type=pathlib.Path, default=None)
    parser.add_argument("--toolchain", type=pathlib.Path, default=None)
    parser.add_argument("--llvm-dev", type=pathlib.Path, default=None)
    parser.add_argument("--target-host", default="", help="Target host id (defaults to current host; supports 'linux-wasm64')")
    parser.add_argument("--work-dir", type=pathlib.Path, default=REPO_ROOT / "build/rustc")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
    if args.target_host == "linux-wasm64":
        build_linux_wasm64(
            cfg,
            tag,
            args.work_dir.resolve(),
            args.dist_dir.resolve(),
            args.deps_dir,
            args.toolchain,
            args.llvm_dev,
        )
        return
    hid = common.host_id()
    host_triple = common.host_rust_triple(hid)
    sfx = common.exe_suffix()
    cmd_sfx = ".cmd" if common.is_windows() else ""

    work = args.work_dir.resolve()
    tc_prefix = work / f"tc-{hid}"
    llvm_dev = work / f"llvm-dev-{hid}"
    for d in (tc_prefix, llvm_dev):
        if d.exists():
            shutil.rmtree(d)
        d.mkdir(parents=True, exist_ok=True)

    # Pull pinned deps: postlink, llvm, llvm-dev, musl
    for dep in cfg.get("deps", []):
        dep_cfg = common.load_tool_toml(REPO_ROOT / str(dep))
        dep_tag = common.release_tag(dep_cfg)
        dep_name = str(dep_cfg["name"])
        if dep_name == "musl":
            common.fetch_tool_artifact(
                dep_tag,
                f"{dep_tag}-wasm64.tar.zst",
                tc_prefix,
                local_dir=args.deps_dir,
            )
        elif dep_name == "llvm":
            common.fetch_tool_artifact(
                dep_tag,
                f"{dep_tag}-{hid}.tar.zst",
                tc_prefix,
                local_dir=args.deps_dir,
            )
            dev_tag = common.dev_release_tag(dep_cfg)
            common.fetch_tool_artifact(
                dep_tag,
                f"{dev_tag}-{hid}.tar.zst",
                llvm_dev,
                local_dir=args.deps_dir,
            )
        else:
            common.fetch_tool_artifact(
                dep_tag,
                f"{dep_tag}-{hid}.tar.zst",
                tc_prefix,
                local_dir=args.deps_dir,
            )

    # Ensure wasmos-postlink sits beside clang so Clang finds it via GetProgramPath
    postlink_src = tc_prefix / "bin" / f"wasmos-postlink{sfx}"
    postlink_dst = tc_prefix / "llvm/bin" / f"wasmos-postlink{sfx}"
    if postlink_src.is_file():
        shutil.copy2(postlink_src, postlink_dst)
        if not common.is_windows():
            postlink_dst.chmod(0o755)

    # Ensure compiler-rt builtins are also in Clang's resource dir
    builtins_a = tc_prefix / "sysroot/lib/libclang_rt.builtins-wasm64.a"
    clang_exe = tc_prefix / "llvm/bin" / f"clang{sfx}"
    resource_dir = subprocess.check_output(
        [str(clang_exe), f"--target={TRIPLE}", "-print-resource-dir"],
        text=True,
    ).strip()
    for dst in (
        pathlib.Path(resource_dir) / "lib/linux/libclang_rt.builtins-wasm64.a",
        pathlib.Path(resource_dir) / "lib/wasm64-unknown-linux-musl/libclang_rt.builtins.a",
    ):
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(builtins_a, dst)

    # Fetch and patch rust-lang/rust 1.99.1 + library/backtrace + library/wasmos-libc
    rust_src = work / "rust-src"
    common.git_clone_tag(str(cfg["upstream_repo"]), str(cfg["upstream_tag"]), rust_src)
    common.run(["git", "submodule", "update", "--init", "--depth", "1", "library/backtrace"], cwd=rust_src)
    common.apply_patch_idempotent(
        rust_src, normalize_patch_lf(TOOL_DIR / f"rust-{cfg['upstream_version']}-submilli.patch", work)
    )
    common.apply_patch_idempotent(
        rust_src / "library/backtrace", normalize_patch_lf(TOOL_DIR / "backtrace-wasm64.patch", work)
    )
    fetch_and_patch_libc(
        str(cfg["libc_version"]),
        work,
        rust_src / "library/wasmos-libc",
        TOOL_DIR / f"libc-{cfg['libc_version']}-submilli.patch",
    )

    llvm_config = llvm_dev / "bin" / f"llvm-config{sfx}"
    if not llvm_config.is_file():
        raise SystemExit(f"Missing llvm-config at {llvm_config}")

    cc_bin = tc_prefix / "bin" / f"{TRIPLE}-clang{cmd_sfx}"
    cxx_bin = tc_prefix / "bin" / f"{TRIPLE}-clang++{cmd_sfx}"
    ar_bin = tc_prefix / "bin" / f"{TRIPLE}-ar{cmd_sfx}"
    ranlib_bin = tc_prefix / "bin" / f"{TRIPLE}-ranlib{cmd_sfx}"
    linker_bin = tc_prefix / "bin" / f"{TRIPLE}-rust-linker{cmd_sfx}"

    host_crt_static = "crt-static = false\n" if common.is_windows() else ""
    bootstrap_toml = f"""profile = "compiler"
change-id = "ignore"

[llvm]
download-ci-llvm = false

[build]
submodules = false
host = ["{host_triple}"]
target = ["{host_triple}", "{TRIPLE}"]
docs = false
compiler-docs = false
extended = false
cargo-native-static = false

[rust]
channel = "dev"
debug = false
optimize = true
codegen-units = 16
lld = false
llvm-tools = false
deny-warnings = false

[target.{host_triple}]
llvm-config = "{toml_path(llvm_config)}"
{host_crt_static}
[target.{TRIPLE}]
cc = "{toml_path(cc_bin)}"
cxx = "{toml_path(cxx_bin)}"
ar = "{toml_path(ar_bin)}"
ranlib = "{toml_path(ranlib_bin)}"
linker = "{toml_path(linker_bin)}"
crt-static = true
"""
    (rust_src / "bootstrap.toml").write_text(bootstrap_toml, encoding="utf-8")

    env = os.environ.copy()
    env["BOOTSTRAP_SKIP_TARGET_SANITY"] = "1"
    env["PATH"] = f"{tc_prefix / 'bin'}{os.pathsep}{env.get('PATH', '')}"

    common.run([sys.executable, "x.py", "build", "--stage", "1", "library", "-j", str(args.jobs)], cwd=rust_src, env=env)

    stage1 = rust_src / "build" / host_triple / "stage1"
    rustc_bin = stage1 / "bin" / f"rustc{sfx}"
    if not rustc_bin.is_file():
        raise SystemExit(f"Built rustc not found at {rustc_bin}")

    # Smoke-test compiling a real wasm64-submilli-linux-musl binary with plain rustc (zero -Z flags!)
    smoke_dir = work / "smoke"
    smoke_dir.mkdir(parents=True, exist_ok=True)
    smoke_rs = smoke_dir / "hello.rs"
    smoke_rs.write_text(
        'fn main() { println!("hello from builtin rustc: {:?}", std::env::args().collect::<Vec<_>>()); }\n',
        encoding="utf-8",
    )
    smoke_out = smoke_dir / "hello"
    common.run(
        [
            str(rustc_bin),
            "--target",
            TRIPLE,
            "-C",
            f"linker={linker_bin}",
            "-O",
            str(smoke_rs),
            "-o",
            str(smoke_out),
        ],
        env=env,
    )
    magic = smoke_out.read_bytes()[:4]
    if magic != b"\x00asm":
        raise SystemExit(f"Smoke test binary is not Wasm (magic={magic!r})")
    print(f"Smoke test OK -> {smoke_out} ({smoke_out.stat().st_size} bytes, valid wasm64)", flush=True)

    # Package stage1 sysroot cleanly (skip bootstrap's rustc-src/src junctions/symlinks & Windows .pdb files)
    pkg_stage = work / f"stage-{hid}"
    if pkg_stage.exists():
        shutil.rmtree(pkg_stage)
    shutil.copytree(
        stage1,
        pkg_stage,
        symlinks=True,
        ignore=shutil.ignore_patterns("rustc-src", "src", "*.pdb"),
    )

    # Also place rust-objcopy in lib/rustlib/<host>/bin (needed on macOS for host build scripts when llvm-tools=false)
    llvm_objcopy = tc_prefix / "llvm/bin" / f"llvm-objcopy{sfx}"
    if llvm_objcopy.is_file():
        rust_objcopy_dst = pkg_stage / "lib/rustlib" / host_triple / "bin" / f"rust-objcopy{sfx}"
        rust_objcopy_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(llvm_objcopy, rust_objcopy_dst)
        if not common.is_windows():
            rust_objcopy_dst.chmod(0o755)

    bundled_cargo = bundle_official_cargo(
        str(cfg["upstream_version"]),
        host_triple,
        work,
        pkg_stage,
    )

    # Bundle patched libc source under share/wasmos/libc before cargo smoke test
    # so the smoke test exercises our exact bundled libc signal layouts too.
    bundled_libc = pkg_stage / "share/wasmos/libc"
    shutil.copytree(rust_src / "library/wasmos-libc", bundled_libc, symlinks=True)

    # Bundle patched std library source under lib/rustlib/src/rust/library so `-Z build-std`
    # (e.g. PIC cdylib wheels in wasmos-pkgs/wheels) uses the exact matching rustc + target patches.
    rust_src_dst = pkg_stage / "lib/rustlib/src/rust/library"
    shutil.copytree(
        rust_src / "library",
        rust_src_dst,
        symlinks=True,
        ignore=shutil.ignore_patterns(".git", "target", "tests", "benches", "*.pyc", "__pycache__"),
    )
    if (rust_src / "Cargo.lock").is_file():
        shutil.copy2(rust_src / "Cargo.lock", pkg_stage / "lib/rustlib/src/rust/Cargo.lock")

    # Smoke-test `cargo build --release --target wasm64-submilli-linux-musl` with bundled cargo + rustc,
    # exercising std::thread, AtomicU64, native thread_local!, red-zone-free leaf functions, and
    # ABI v2 libc signal layouts (M0-08).
    cargo_smoke = work / "cargo-smoke"
    if cargo_smoke.exists():
        shutil.rmtree(cargo_smoke)
    (cargo_smoke / "src").mkdir(parents=True, exist_ok=True)
    (cargo_smoke / "Cargo.toml").write_text(
        f'[package]\nname = "cargo-smoke"\nversion = "0.1.0"\nedition = "2021"\n\n'
        f'[dependencies]\nlibc = {{ path = "{toml_path(bundled_libc)}" }}\n',
        encoding="utf-8",
    )
    (cargo_smoke / "src/main.rs").write_text(
        """use std::cell::Cell;
use std::hint::black_box;
use std::mem::{align_of, offset_of, size_of};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

const _: () = {
    assert!(size_of::<libc::mcontext_t>() == 64);
    assert!(align_of::<libc::mcontext_t>() == 8);
    assert!(offset_of!(libc::mcontext_t, sp) == 0);
    assert!(offset_of!(libc::mcontext_t, pc) == 8);
    assert!(offset_of!(libc::mcontext_t, fault_address) == 16);
    assert!(size_of::<libc::ucontext_t>() == 232);
    assert!(offset_of!(libc::ucontext_t, uc_flags) == 0);
    assert!(offset_of!(libc::ucontext_t, uc_link) == 8);
    assert!(offset_of!(libc::ucontext_t, uc_stack) == 16);
    assert!(offset_of!(libc::ucontext_t, uc_sigmask) == 40);
    assert!(offset_of!(libc::ucontext_t, uc_mcontext) == 168);
    assert!(libc::MINSIGSTKSZ == 2048);
    assert!(libc::SIGSTKSZ == 8192);
};

static DROPPED_THREADS: AtomicU64 = AtomicU64::new(0);

struct TlsDropGuard;
impl Drop for TlsDropGuard {
    fn drop(&mut self) {
        DROPPED_THREADS.fetch_add(1, Ordering::SeqCst);
    }
}

thread_local! {
    static TLS_COUNTER: Cell<u64> = const { Cell::new(7) };
    static TLS_GUARD: TlsDropGuard = const { TlsDropGuard };
}

#[inline(never)]
fn leaf_stack_user(seed: u64) -> u64 {
    let mut buf = [0u64; 4];
    let p = black_box(buf.as_mut_ptr());
    unsafe {
        p.write_volatile(seed);
        p.add(1).write_volatile(seed ^ 0x55aa);
        p.add(2).write_volatile(seed.wrapping_add(1));
        p.add(3).write_volatile(seed.wrapping_mul(3));
        p.read_volatile()
            .wrapping_add(p.add(1).read_volatile())
            .wrapping_add(p.add(2).read_volatile())
            .wrapping_add(p.add(3).read_volatile())
    }
}

fn main() {
    let shared = Arc::new(AtomicU64::new(10));
    TLS_COUNTER.with(|c| c.set(100));

    let mut handles = Vec::new();
    for i in 1..=4u64 {
        let s = Arc::clone(&shared);
        handles.push(thread::spawn(move || {
            TLS_GUARD.with(|_| {});
            let initial = TLS_COUNTER.with(|c| c.get());
            assert_eq!(initial, 7);
            TLS_COUNTER.with(|c| c.set(initial + i * 10));
            let after = TLS_COUNTER.with(|c| c.get());
            assert_eq!(after, 7 + i * 10);
            s.fetch_add(after, Ordering::SeqCst);
            leaf_stack_user(after)
        }));
    }

    let mut leaf_sum = 0u64;
    for h in handles {
        leaf_sum = leaf_sum.wrapping_add(h.join().expect("thread join"));
    }

    assert_eq!(TLS_COUNTER.with(|c| c.get()), 100);
    assert_eq!(DROPPED_THREADS.load(Ordering::SeqCst), 4);
    let expected_total = 10 + (17 + 27 + 37 + 47);
    let prev = shared
        .compare_exchange(expected_total, expected_total + 1, Ordering::SeqCst, Ordering::SeqCst)
        .expect("cas");
    assert_eq!(prev, expected_total);
    assert_eq!(shared.load(Ordering::SeqCst), expected_total + 1);
    println!(
        "cargo-smoke ok: total={} dropped={} leaf={}",
        shared.load(Ordering::SeqCst),
        DROPPED_THREADS.load(Ordering::SeqCst),
        leaf_sum
    );
}
""",
        encoding="utf-8",
    )
    cargo_env = env.copy()
    cargo_env["RUSTC"] = str(pkg_stage / "bin" / f"rustc{sfx}")
    cargo_env[f"CARGO_TARGET_{TRIPLE.upper().replace('-', '_')}_LINKER"] = str(linker_bin)
    common.run(
        [
            str(bundled_cargo),
            "build",
            "--release",
            "--target",
            TRIPLE,
            "--manifest-path",
            str(cargo_smoke / "Cargo.toml"),
        ],
        env=cargo_env,
    )
    cargo_smoke_bin = cargo_smoke / "target" / TRIPLE / "release/cargo-smoke"
    if cargo_smoke_bin.read_bytes()[:4] != b"\x00asm":
        raise SystemExit(f"Cargo smoke test binary is not Wasm: {cargo_smoke_bin}")

    # Verify M0-08 codegen invariants on both a standalone Rust object and the linked binary.
    llvm_objdump = tc_prefix / "llvm/bin" / f"llvm-objdump{sfx}"
    obj_smoke = smoke_dir / "m0_08_obj.o"
    common.run(
        [
            str(pkg_stage / "bin" / f"rustc{sfx}"),
            "--target",
            TRIPLE,
            "--crate-type=bin",
            "--emit=obj",
            "-O",
            str(cargo_smoke / "src/main.rs"),
            "--extern",
            f"libc={next((cargo_smoke / 'target' / TRIPLE / 'release/deps').glob('liblibc-*.rlib'))}",
            "-o",
            str(obj_smoke),
        ],
        env=env,
    )
    _, obj_features = _parse_wasm_metadata(obj_smoke)
    obj_feature_set = set(obj_features)
    for req_feat in ("atomics", "bulk-memory", "extended-const", "tail-call"):
        if ("+", req_feat) not in obj_feature_set:
            raise SystemExit(
                f"Rust object {obj_smoke} missing required target feature '+{req_feat}': {obj_features}"
            )
    obj_sp_idx = _find_imported_global_idx(obj_smoke, "env", "__stack_pointer")
    _verify_wasm_disasm(
        llvm_objdump,
        obj_smoke,
        sp_global_idx=obj_sp_idx,
        tls_global_idx=None,
        require_atomics=True,
        allowed_sp_readonly_funcs=set(),
        check_all_funcs_no_redzone=True,
    )

    bin_exports, bin_features = _parse_wasm_metadata(cargo_smoke_bin)
    bin_feature_set = set(bin_features)
    for req_feat in ("atomics", "bulk-memory"):
        if ("+", req_feat) not in bin_feature_set:
            raise SystemExit(
                f"Linked Rust binary {cargo_smoke_bin} missing '+{req_feat}': {bin_features}"
            )
    sp_exp = bin_exports.get("__stack_pointer")
    tls_exp = bin_exports.get("__tls_base")
    if sp_exp is None or sp_exp[0] != 3:
        raise SystemExit(f"Linked Rust binary missing __stack_pointer global export: {bin_exports}")
    if tls_exp is None or tls_exp[0] != 3:
        raise SystemExit(f"Linked Rust binary missing __tls_base global export: {bin_exports}")
    _verify_wasm_disasm(
        llvm_objdump,
        cargo_smoke_bin,
        sp_global_idx=sp_exp[1],
        tls_global_idx=tls_exp[1],
        require_atomics=True,
        allowed_sp_readonly_funcs={"_start"},
        check_all_funcs_no_redzone=True,
    )
    print(
        f"Cargo smoke test OK -> {cargo_smoke_bin} ({cargo_smoke_bin.stat().st_size} bytes; "
        f"atomics, native TLS, no red zone, libc v2 signal layouts verified)",
        flush=True,
    )

    # Smoke-test proc-macro .so, cdylib .so, and dynamically-linked PIE compilation for wasm64-submilli-linux-musl.
    pm_rs = smoke_dir / "smoke_macro.rs"
    pm_rs.write_text(
        "extern crate proc_macro;\n"
        "use proc_macro::TokenStream;\n"
        "#[proc_macro]\n"
        'pub fn answer(_input: TokenStream) -> TokenStream { "42".parse().unwrap() }\n',
        encoding="utf-8",
    )
    pm_so = smoke_dir / "libsmoke_macro.so"
    common.run(
        [
            str(pkg_stage / "bin" / f"rustc{sfx}"),
            "--target",
            TRIPLE,
            "--crate-type=proc-macro",
            "--crate-name=smoke_macro",
            "-C",
            f"linker={linker_bin}",
            str(pm_rs),
            "-o",
            str(pm_so),
        ],
        env=env,
    )
    pm_exports, _ = _parse_wasm_metadata(pm_so)
    pm_secs = _parse_wasm_custom_sections(pm_so)
    for req_sec in ("dylink.0", ".rustc", "submilli.target"):
        if req_sec not in pm_secs:
            raise SystemExit(f"Proc-macro {pm_so} missing custom section '{req_sec}': {pm_secs}")
    pm_decls = [k for k, v in pm_exports.items() if k.startswith("__rustc_proc_macro_decls_") and v[0] == 3]
    if not pm_decls:
        raise SystemExit(f"Proc-macro {pm_so} missing __rustc_proc_macro_decls_* global export: {pm_exports}")
    print(f"Proc-macro smoke test OK -> {pm_so} ({pm_so.stat().st_size} bytes; decl={pm_decls[0]})", flush=True)

    cdylib_rs = smoke_dir / "smoke_cdylib.rs"
    cdylib_rs.write_text(
        '#[unsafe(no_mangle)] pub extern "C" fn wasmos_cdylib_add(a: i64, b: i64) -> i64 { a + b }\n',
        encoding="utf-8",
    )
    cdylib_so = smoke_dir / "libsmoke_cdylib.so"
    common.run(
        [
            str(pkg_stage / "bin" / f"rustc{sfx}"),
            "--target",
            TRIPLE,
            "--crate-type=cdylib",
            "-C",
            "target-feature=-crt-static",
            "-C",
            f"linker={linker_bin}",
            str(cdylib_rs),
            "-o",
            str(cdylib_so),
        ],
        env=env,
    )
    cdylib_exports, _ = _parse_wasm_metadata(cdylib_so)
    cdylib_secs = _parse_wasm_custom_sections(cdylib_so)
    if "dylink.0" not in cdylib_secs or cdylib_exports.get("wasmos_cdylib_add", (None,))[0] != 0:
        raise SystemExit(f"cdylib smoke test failed: secs={cdylib_secs} exports={cdylib_exports}")
    print(f"cdylib smoke test OK -> {cdylib_so} ({cdylib_so.stat().st_size} bytes)", flush=True)

    pie_out = smoke_dir / "hello_pie"
    common.run(
        [
            str(pkg_stage / "bin" / f"rustc{sfx}"),
            "--target",
            TRIPLE,
            "-C",
            "target-feature=-crt-static",
            "-C",
            f"linker={linker_bin}",
            str(smoke_rs),
            "-o",
            str(pie_out),
        ],
        env=env,
    )
    pie_exports, _ = _parse_wasm_metadata(pie_out)
    pie_secs = _parse_wasm_custom_sections(pie_out)
    if "dylink.0" not in pie_secs or "submilli.target" not in pie_secs:
        raise SystemExit(f"PIE smoke test failed: secs={pie_secs}")
    if len(pie_exports) >= 64:
        raise SystemExit(
            f"PIE smoke test exported too many symbols ({len(pie_exports)}; --no-export-dynamic missing?)"
        )
    print(f"PIE smoke test OK -> {pie_out} ({pie_out.stat().st_size} bytes, {len(pie_exports)} exports)", flush=True)

    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "abi": common.abi_major(cfg),
        "rev": common.tool_rev(cfg),
        "host": hid,
        "host_triple": host_triple,
        "target_triple": TRIPLE,
    }
    (pkg_stage / "rustc.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    out_archive = args.dist_dir.resolve() / f"{tag}-{hid}.tar.zst"
    common.pack_tar_zst(pkg_stage, out_archive)


if __name__ == "__main__":
    main()
