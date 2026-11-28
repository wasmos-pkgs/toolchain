#!/usr/bin/env python3
"""Build patched LLVM 21.1.8 for the current host.

Produces two archives in `--dist-dir`:
  - `llvm-21.1.8_submilli-0.1-<host>.tar.zst`: slim cross-compiler (clang, lld/wasm-ld, binutils, wrappers)
  - `llvm-dev-21.1.8_submilli-0.1-<host>.tar.zst`: llvm-config + headers + static LLVM libs (used by rustc)
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import sys

TOOL_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402

TRIPLE = common.TRIPLE


def create_relocatable_wrappers(prefix: pathlib.Path) -> None:
    bin_dir = prefix / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)

    if common.is_windows():
        def write_cmd(path: pathlib.Path, content: str) -> None:
            path.write_text(content.replace("\n", "\r\n"), encoding="utf-8")

        write_cmd(
            bin_dir / f"{TRIPLE}-clang.cmd",
            f'@echo off\n"%~dp0..\\llvm\\bin\\clang.exe" --target={TRIPLE} --sysroot="%~dp0..\\sysroot" %*\n',
        )
        for alias in ("gcc", "cc"):
            write_cmd(
                bin_dir / f"{TRIPLE}-{alias}.cmd",
                f'@echo off\n"%~dp0..\\llvm\\bin\\clang.exe" --target={TRIPLE} --sysroot="%~dp0..\\sysroot" %*\n',
            )
        for alias in ("clang++", "g++", "c++"):
            write_cmd(
                bin_dir / f"{TRIPLE}-{alias}.cmd",
                f'@echo off\n"%~dp0..\\llvm\\bin\\clang++.exe" --target={TRIPLE} --sysroot="%~dp0..\\sysroot" %*\n',
            )
        write_cmd(
            bin_dir / f"{TRIPLE}-cpp.cmd",
            f'@echo off\n"%~dp0..\\llvm\\bin\\clang.exe" --target={TRIPLE} --sysroot="%~dp0..\\sysroot" -E %*\n',
        )
        write_cmd(
            bin_dir / f"{TRIPLE}-rust-linker.cmd",
            f'@echo off\n"%~dp0..\\llvm\\bin\\clang.exe" -static %* --target={TRIPLE} --sysroot="%~dp0..\\sysroot" "%~dp0..\\sysroot\\lib\\libclang_rt.builtins-wasm64.a"\n',
        )
        for short, llvm_tool in {
            "ar": "llvm-ar.exe",
            "ranlib": "llvm-ranlib.exe",
            "nm": "llvm-nm.exe",
            "strip": "llvm-strip.exe",
            "objcopy": "llvm-objcopy.exe",
            "objdump": "llvm-objdump.exe",
            "ld": "wasm-ld.exe",
        }.items():
            write_cmd(
                bin_dir / f"{TRIPLE}-{short}.cmd",
                f'@echo off\n"%~dp0..\\llvm\\bin\\{llvm_tool}" %*\n',
            )
        return

    def write_exec(path: pathlib.Path, content: str) -> None:
        path.write_text(content, encoding="utf-8")
        path.chmod(0o755)

    cc_script = f"""#!/bin/sh
DIR="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
exec "$DIR/llvm/bin/clang" --target={TRIPLE} --sysroot="$DIR/sysroot" "$@"
"""
    cxx_script = f"""#!/bin/sh
DIR="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
exec "$DIR/llvm/bin/clang++" --target={TRIPLE} --sysroot="$DIR/sysroot" "$@"
"""
    cpp_script = f"""#!/bin/sh
DIR="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
exec "$DIR/llvm/bin/clang" --target={TRIPLE} --sysroot="$DIR/sysroot" -E "$@"
"""
    rust_linker_script = f"""#!/bin/sh
DIR="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
exec "$DIR/llvm/bin/clang" -static "$@" --target={TRIPLE} --sysroot="$DIR/sysroot" "$DIR/sysroot/lib/libclang_rt.builtins-wasm64.a"
"""
    for name in ("clang", "gcc", "cc"):
        write_exec(bin_dir / f"{TRIPLE}-{name}", cc_script)
    for name in ("clang++", "g++", "c++"):
        write_exec(bin_dir / f"{TRIPLE}-{name}", cxx_script)
    write_exec(bin_dir / f"{TRIPLE}-cpp", cpp_script)
    write_exec(bin_dir / f"{TRIPLE}-rust-linker", rust_linker_script)

    for short, llvm_tool in {
        "ar": "llvm-ar",
        "ranlib": "llvm-ranlib",
        "nm": "llvm-nm",
        "strip": "llvm-strip",
        "objcopy": "llvm-objcopy",
        "objdump": "llvm-objdump",
        "ld": "wasm-ld",
    }.items():
        link = bin_dir / f"{TRIPLE}-{short}"
        if link.is_symlink() or link.exists():
            link.unlink()
        os.symlink(f"../llvm/bin/{llvm_tool}", link)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist-dir", type=pathlib.Path, default=REPO_ROOT / "dist")
    parser.add_argument("--work-dir", type=pathlib.Path, default=REPO_ROOT / "build/llvm")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
    hid = common.host_id()
    sfx = common.exe_suffix()

    work = args.work_dir.resolve()
    llvm_src = work / "src"
    common.git_clone_tag(str(cfg["upstream_repo"]), str(cfg["upstream_tag"]), llvm_src)
    common.apply_patch_idempotent(llvm_src, TOOL_DIR / f"llvm-{cfg['upstream_version']}-submilli.patch")

    # Include host native arch alongside WebAssembly so rustc can compile host proc-macros/build scripts.
    host_llvm_target = "AArch64" if hid.endswith("arm64") else "X86"
    llvm_targets = f"WebAssembly;{host_llvm_target}"

    llvm_build = work / f"build-{hid}"
    dev_prefix = work / f"dev-{hid}"
    runtime_prefix = work / f"runtime-{hid}"
    for d in (dev_prefix, runtime_prefix):
        if d.exists():
            shutil.rmtree(d)
    llvm_build.mkdir(parents=True, exist_ok=True)

    generator = "Ninja" if shutil.which("ninja") else "Unix Makefiles"
    cmake_args = [
        "cmake",
        "-G", generator,
        "-S", str(llvm_src / "llvm"),
        "-B", str(llvm_build),
        "-DCMAKE_BUILD_TYPE=Release",
        f"-DCMAKE_INSTALL_PREFIX={dev_prefix}",
        "-DLLVM_ENABLE_PROJECTS=clang;lld",
        f"-DLLVM_TARGETS_TO_BUILD={llvm_targets}",
        "-DLLVM_ENABLE_ASSERTIONS=OFF",
        "-DLLVM_INCLUDE_TESTS=OFF",
        "-DLLVM_INCLUDE_BENCHMARKS=OFF",
        "-DLLVM_INCLUDE_EXAMPLES=OFF",
        "-DLLVM_INCLUDE_DOCS=OFF",
        "-DCLANG_INCLUDE_TESTS=OFF",
        "-DCLANG_INCLUDE_DOCS=OFF",
        "-DLLVM_ENABLE_TERMINFO=OFF",
        "-DLLVM_ENABLE_ZLIB=OFF",
        "-DLLVM_ENABLE_ZSTD=OFF",
        "-DLLVM_ENABLE_LIBXML2=OFF",
        "-DLLVM_BUILD_UTILS=ON",
        "-DLLVM_INSTALL_UTILS=ON",
    ]
    if common.is_windows():
        if shutil.which("sccache"):
            cmake_args.extend([
                "-DCMAKE_C_COMPILER_LAUNCHER=sccache",
                "-DCMAKE_CXX_COMPILER_LAUNCHER=sccache",
            ])
        elif shutil.which("ccache"):
            cmake_args.append("-DLLVM_CCACHE_BUILD=ON")
    else:
        if shutil.which("ccache"):
            cmake_args.append("-DLLVM_CCACHE_BUILD=ON")
        if hid.startswith("linux-") and shutil.which("lld"):
            cmake_args.append("-DLLVM_USE_LINKER=lld")

    common.run(cmake_args)

    # Build runtime tools + llvm-config + LLVM/clang libraries needed for rustc linking
    build_targets = [
        "clang",
        "lld",
        "llvm-ar",
        "llvm-ranlib",
        "llvm-nm",
        "llvm-strip",
        "llvm-objcopy",
        "llvm-objdump",
        "llvm-config",
        "FileCheck",
        "clang-resource-headers",
        "llvm-libraries",
        "llvm-headers",
    ]
    common.run(["cmake", "--build", str(llvm_build), "-j", str(args.jobs), "--target", *build_targets])

    # 1. Assemble slim runtime tarball (`llvm-<tag>-<host>.tar.zst`)
    llvm_bin = runtime_prefix / "llvm/bin"
    llvm_bin.mkdir(parents=True, exist_ok=True)
    if common.is_windows():
        for tool in ["clang.exe", "lld.exe", "llvm-ar.exe", "llvm-nm.exe", "llvm-objcopy.exe", "llvm-objdump.exe"]:
            src_bin = llvm_build / "bin" / tool
            if src_bin.is_file():
                shutil.copy2(src_bin, llvm_bin / tool)
        for alias, target_name in [
            ("clang++.exe", "clang.exe"),
            ("wasm-ld.exe", "lld.exe"),
            ("llvm-ranlib.exe", "llvm-ar.exe"),
            ("llvm-strip.exe", "llvm-objcopy.exe"),
        ]:
            shutil.copy2(llvm_bin / target_name, llvm_bin / alias)
    else:
        for tool in ["clang-21", "lld", "llvm-ar", "llvm-nm", "llvm-objcopy", "llvm-objdump"]:
            src_bin = llvm_build / "bin" / tool
            if src_bin.is_file():
                shutil.copy2(src_bin, llvm_bin / tool)
        for link_name, target_name in [
            ("clang", "clang-21"),
            ("clang++", "clang-21"),
            ("wasm-ld", "lld"),
            ("llvm-ranlib", "llvm-ar"),
            ("llvm-strip", "llvm-objcopy"),
        ]:
            link = llvm_bin / link_name
            if link.is_symlink() or link.exists():
                link.unlink()
            os.symlink(target_name, link)

    clang_lib_src = llvm_build / "lib/clang"
    if clang_lib_src.is_dir():
        shutil.copytree(clang_lib_src, runtime_prefix / "llvm/lib/clang", dirs_exist_ok=True)

    create_relocatable_wrappers(runtime_prefix)
    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "submilli_version": cfg["submilli_version"],
        "llvm_targets": llvm_targets,
        "host": hid,
    }
    (runtime_prefix / "llvm.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    # 2. Assemble LLVM dev tarball (`llvm-dev-<tag>-<host>.tar.zst`) for rustc
    # Note: `llvm-libraries` is a build/install meta-target (each lib has its own CMake component),
    # so use `cmake --build --target install-*` which installs to CMAKE_INSTALL_PREFIX (`dev_prefix`).
    common.run([
        "cmake", "--build", str(llvm_build),
        "-j", str(args.jobs),
        "--target",
        "install-llvm-config",
        "install-llvm-headers",
        "install-llvm-libraries",
        "install-cmake-exports",
    ])
    # Ensure llvm-config and FileCheck binaries are in dev_prefix/bin
    dev_bin = dev_prefix / "bin"
    dev_bin.mkdir(parents=True, exist_ok=True)
    for util in (f"llvm-config{sfx}", f"FileCheck{sfx}"):
        src_u = llvm_build / "bin" / util
        dst_u = dev_bin / util
        if src_u.is_file() and not dst_u.is_file():
            shutil.copy2(src_u, dst_u)

    # Verify llvm-dev actually contains the static LLVM libraries rustc links against
    llvm_config_bin = dev_bin / f"llvm-config{sfx}"
    if not llvm_config_bin.is_file():
        raise SystemExit(f"Missing llvm-config at {llvm_config_bin}")
    import subprocess
    libfiles = subprocess.check_output(
        [str(llvm_config_bin), "--libfiles"], text=True
    ).split()
    missing_libs = [lf for lf in libfiles if not pathlib.Path(lf).is_file()]
    if len(libfiles) < 20 or missing_libs:
        raise SystemExit(
            f"llvm-dev verification failed: {len(libfiles)} libfiles reported, "
            f"{len(missing_libs)} missing (first 5: {missing_libs[:5]})"
        )
    print(f"Verified llvm-dev: {len(libfiles)} LLVM static libraries present", flush=True)
    (dev_prefix / "llvm-dev.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    dist = args.dist_dir.resolve()
    common.pack_tar_zst(runtime_prefix, dist / f"{tag}-{hid}.tar.zst")
    dev_tag = f"llvm-dev-{cfg['upstream_version']}_submilli-{cfg['submilli_version']}"
    common.pack_tar_zst(dev_prefix, dist / f"{dev_tag}-{hid}.tar.zst")


if __name__ == "__main__":
    main()
