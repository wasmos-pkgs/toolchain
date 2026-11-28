#!/usr/bin/env python3
"""Build Rust 1.94.1 (`rustc` + precompiled `std`/`proc_macro`/`test`) with built-in
`wasm64-submilli-linux-musl` target for the current host, linked against our patched LLVM 21.1.8.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tarfile
import urllib.request

TOOL_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402

TRIPLE = common.TRIPLE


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
    # Run `git apply` outside the rust-src git tree so relative paths resolve cleanly.
    common.run(["git", "apply", "--whitespace=nowarn", str(patch_file)], cwd=extracted)
    shutil.move(str(extracted), str(dst))
    shutil.rmtree(tmp_dir, ignore_errors=True)


def toml_path(p: pathlib.Path) -> str:
    return p.resolve().as_posix()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist-dir", type=pathlib.Path, default=REPO_ROOT / "dist")
    parser.add_argument("--deps-dir", type=pathlib.Path, default=None)
    parser.add_argument("--work-dir", type=pathlib.Path, default=REPO_ROOT / "build/rustc")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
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
    common.apply_patch_idempotent(rust_src, TOOL_DIR / f"rust-{cfg['upstream_version']}-submilli.patch")
    common.apply_patch_idempotent(rust_src / "library/backtrace", TOOL_DIR / "backtrace-wasm64.patch")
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
deny-warnings = false

[target.{host_triple}]
llvm-config = "{toml_path(llvm_config)}"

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

    # Package stage1 sysroot cleanly (plus wasm64-libc patch dir for downstream crates)
    pkg_stage = work / f"stage-{hid}"
    if pkg_stage.exists():
        shutil.rmtree(pkg_stage)
    shutil.copytree(stage1, pkg_stage, symlinks=True)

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
