#!/usr/bin/env python3
"""Build Rust 1.94.1 (`rustc` + precompiled `std`/`proc_macro`/`test`) with built-in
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
    # Run `git apply` outside the rust-src git tree so relative paths resolve cleanly.
    common.run(["git", "apply", "--whitespace=nowarn", str(lf_patch)], cwd=extracted)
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
            f"-I{{INC_DIR}} -std=c++17 -Os -ffunction-sections -fdata-sections "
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
            dep_cfg = common.load_tool_toml(dirs[-1].parent)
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
        dev_tag = f"llvm-dev-{llvm_cfg['upstream_version']}_submilli-{llvm_cfg['submilli_version']}"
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
    # Match host rustc's exact version string (e.g. `1.94.1-dev`) so target std .rlibs match byte-for-byte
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
    env["CARGO_TARGET_WASM64_SUBMILLI_LINUX_MUSL_LINKER"] = str(tc_prefix / f"bin/{TRIPLE}-rust-linker")
    env["CARGO_PROFILE_RELEASE_OPT_LEVEL"] = "s"
    env["CARGO_PROFILE_RELEASE_CODEGEN_UNITS"] = "16"
    env["RUSTFLAGS"] = "-C link-arg=-Wl,--gc-sections"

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

    pkg_stage = work / "stage-linux-wasm64"
    if pkg_stage.exists():
        shutil.rmtree(pkg_stage)
    dst_rustc = pkg_stage / "bin/rustc"
    dst_rustc.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(built_bin, dst_rustc)
    common.run([
        str(tc_prefix / f"bin/{TRIPLE}-strip"),
        "--strip-debug",
        "--keep-section=submilli.target",
        str(dst_rustc),
    ])
    if dst_rustc.read_bytes()[:4] != b"\x00asm":
        raise SystemExit(f"Cross-compiled rustc is not Wasm: {dst_rustc}")
    dst_rustc.chmod(0o755)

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
        "submilli_version": cfg["submilli_version"],
        "host": "linux-wasm64",
        "host_triple": TRIPLE,
        "target_triple": TRIPLE,
    }
    (pkg_stage / "rustc.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
    out_archive = dist_dir / f"{tag}-linux-wasm64.tar.zst"
    common.pack_tar_zst(pkg_stage, out_archive)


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
            dev_tag = f"llvm-dev-{dep_cfg['upstream_version']}_submilli-{dep_cfg['submilli_version']}"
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

    # Fetch and patch rust-lang/rust 1.94.1 + library/backtrace + library/wasmos-libc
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

    # Smoke-test `cargo build --release --target wasm64-submilli-linux-musl` with bundled cargo + rustc
    cargo_smoke = work / "cargo-smoke"
    if cargo_smoke.exists():
        shutil.rmtree(cargo_smoke)
    (cargo_smoke / "src").mkdir(parents=True, exist_ok=True)
    (cargo_smoke / "Cargo.toml").write_text(
        '[package]\nname = "cargo-smoke"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (cargo_smoke / "src/main.rs").write_text(
        'fn main() { println!("hello from cargo +wasmos"); }\n',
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
    print(f"Cargo smoke test OK -> {cargo_smoke_bin} ({cargo_smoke_bin.stat().st_size} bytes)", flush=True)

    # Also bundle patched libc-0.2.178 source under share/wasmos/libc for crates needing patch.crates-io.libc
    shutil.copytree(rust_src / "library/wasmos-libc", pkg_stage / "share/wasmos/libc", symlinks=True)

    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "submilli_version": cfg["submilli_version"],
        "host": hid,
        "host_triple": host_triple,
        "target_triple": TRIPLE,
    }
    (pkg_stage / "rustc.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    out_archive = args.dist_dir.resolve() / f"{tag}-{hid}.tar.zst"
    common.pack_tar_zst(pkg_stage, out_archive)


if __name__ == "__main__":
    main()
