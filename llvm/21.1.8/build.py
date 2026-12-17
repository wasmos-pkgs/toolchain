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
import subprocess
import sys

TOOL_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402

TRIPLE = common.TRIPLE


def assemble_stage1_toolchain(
    work: pathlib.Path,
    deps_dir: pathlib.Path | None,
) -> pathlib.Path:
    hid = common.host_id()
    tc_prefix = work / f"tc-{hid}"
    if tc_prefix.exists():
        shutil.rmtree(tc_prefix)
    tc_prefix.mkdir(parents=True, exist_ok=True)

    for kind in ("postlink", "llvm", "musl", "libcxx"):
        dirs = sorted((REPO_ROOT / kind).glob("*/tool.toml"))
        if not dirs:
            raise SystemExit(f"Missing {kind}/*/tool.toml")
        dep_cfg = common.load_tool_toml(dirs[-1].parent)
        dep_tag = common.release_tag(dep_cfg)
        suffix = "wasm64" if kind in ("musl", "libcxx") else hid
        common.fetch_tool_artifact(
            dep_tag,
            f"{dep_tag}-{suffix}.tar.zst",
            tc_prefix,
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
    return tc_prefix


def create_relocatable_wrappers(prefix: pathlib.Path, target_is_windows: bool) -> None:
    bin_dir = prefix / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)

    if target_is_windows:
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
            f'@echo off\nsetlocal\nset "MODE=-static"\nfor %%A in (%*) do (\n  if "%%~A"=="-shared" set "MODE="\n  if "%%~A"=="-pie" set "MODE="\n  if "%%~A"=="-no-pie" set "MODE="\n  if "%%~A"=="-static" set "MODE="\n  set "_ARG=%%~A"\n  call :check_rsp\n)\n"%~dp0..\\llvm\\bin\\clang.exe" %MODE% %* --target={TRIPLE} --sysroot="%~dp0..\\sysroot" "%~dp0..\\sysroot\\lib\\libclang_rt.builtins-wasm64.a"\nexit /b %ERRORLEVEL%\n:check_rsp\nif not "%_ARG:~0,1%"=="@" exit /b 0\nset "_RSP=%_ARG:~1%"\nif not exist "%_RSP%" exit /b 0\nfindstr /X /C:"-shared" /C:"-pie" /C:"-no-pie" /C:"-static" /C:"\\"-shared\\"" /C:"\\"-pie\\"" /C:"\\"-no-pie\\"" /C:"\\"-static\\"" "%_RSP%" >nul 2>&1\nif not errorlevel 1 set "MODE="\nexit /b 0\n',
        )
        for short, llvm_tool in {
            "ar": "llvm-ar.exe",
            "ranlib": "llvm-ranlib.exe",
            "nm": "llvm-nm.exe",
            "strip": "llvm-strip.exe",
            "objcopy": "llvm-objcopy.exe",
            "objdump": "llvm-objdump.exe",
            "addr2line": "llvm-addr2line.exe",
            "symbolizer": "llvm-symbolizer.exe",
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
mode="-static"
for arg in "$@"; do
  case "$arg" in
    -shared|-pie|-no-pie|-static|-Wl,-shared|-Wl,-pie)
      mode=""
      break
      ;;
    @*)
      rsp="${{arg#@}}"
      if [ -f "$rsp" ] && grep -qE '^"?-(shared|pie|no-pie|static)"?$' "$rsp"; then
        mode=""
        break
      fi
      ;;
  esac
done
exec "$DIR/llvm/bin/clang" $mode "$@" --target={TRIPLE} --sysroot="$DIR/sysroot" "$DIR/sysroot/lib/libclang_rt.builtins-wasm64.a"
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
        "addr2line": "llvm-addr2line",
        "symbolizer": "llvm-symbolizer",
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
    parser.add_argument("--deps-dir", type=pathlib.Path, default=None)
    parser.add_argument("--toolchain", type=pathlib.Path, default=None)
    parser.add_argument("--target-host", default="", help="Target host id (defaults to current host; supports 'linux-wasm64')")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
    build_hid = common.host_id()
    target_host = args.target_host or build_hid
    is_wasm64 = target_host == "linux-wasm64"
    target_is_windows = (not is_wasm64) and common.is_windows()
    sfx = ".exe" if target_is_windows else ""

    work = args.work_dir.resolve()
    llvm_src = work / "src"
    common.git_clone_tag(str(cfg["upstream_repo"]), str(cfg["upstream_tag"]), llvm_src)
    common.apply_patch_idempotent(llvm_src, TOOL_DIR / f"llvm-{cfg['upstream_version']}-submilli.patch")

    generator = "Ninja" if shutil.which("ninja") else "Unix Makefiles"

    llvm_build = work / f"build-{target_host}"
    dev_prefix = work / f"dev-{target_host}"
    runtime_prefix = work / f"runtime-{target_host}"
    for d in (dev_prefix, runtime_prefix):
        if d.exists():
            shutil.rmtree(d)
    llvm_build.mkdir(parents=True, exist_ok=True)

    tc_prefix: pathlib.Path | None = None
    if is_wasm64:
        tc_prefix = (
            args.toolchain.resolve()
            if args.toolchain is not None
            else assemble_stage1_toolchain(work, args.deps_dir)
        )
        # 1. Build native host TableGen binaries (llvm-tblgen, clang-tblgen)
        native_build = work / f"native-tblgen-{build_hid}"
        native_build.mkdir(parents=True, exist_ok=True)
        native_cmake = [
            "cmake",
            "-G", generator,
            "-S", str(llvm_src / "llvm"),
            "-B", str(native_build),
            "-DCMAKE_BUILD_TYPE=Release",
            "-DLLVM_ENABLE_PROJECTS=clang",
            "-DLLVM_TARGETS_TO_BUILD=WebAssembly",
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
        ]
        if shutil.which("ccache"):
            native_cmake.append("-DLLVM_CCACHE_BUILD=ON")
        if build_hid.startswith("linux-") and shutil.which("lld"):
            native_cmake.append("-DLLVM_USE_LINKER=lld")
        common.run(native_cmake)
        common.run([
            "cmake", "--build", str(native_build),
            "-j", str(args.jobs),
            "--target", "llvm-tblgen", "clang-tblgen",
        ])

        llvm_targets = "WebAssembly"
        cmake_args = [
            "cmake",
            "-G", generator,
            "-S", str(llvm_src / "llvm"),
            "-B", str(llvm_build),
            "-DCMAKE_BUILD_TYPE=Release",
            "-DCMAKE_SYSTEM_NAME=Linux",
            "-DCMAKE_SYSTEM_PROCESSOR=wasm64",
            f"-DCMAKE_INSTALL_PREFIX={dev_prefix}",
            f"-DCMAKE_C_COMPILER={tc_prefix / f'bin/{TRIPLE}-clang'}",
            f"-DCMAKE_CXX_COMPILER={tc_prefix / f'bin/{TRIPLE}-clang++'}",
            f"-DCMAKE_AR={tc_prefix / f'bin/{TRIPLE}-ar'}",
            f"-DCMAKE_RANLIB={tc_prefix / f'bin/{TRIPLE}-ranlib'}",
            f"-DCMAKE_NM={tc_prefix / f'bin/{TRIPLE}-nm'}",
            f"-DCMAKE_STRIP={tc_prefix / f'bin/{TRIPLE}-strip'}",
            "-DCMAKE_C_FLAGS=-Os -fPIC -ffunction-sections -fdata-sections",
            "-DCMAKE_CXX_FLAGS=-Os -fPIC -ffunction-sections -fdata-sections -DCLANG_BUILD_STATIC -DLLVM_BUILD_STATIC",
            "-DCMAKE_EXE_LINKER_FLAGS=-static -Wl,--gc-sections",
            "-DCMAKE_SKIP_RPATH=ON",
            "-DCMAKE_BUILD_WITH_INSTALL_RPATH=ON",
            f"-DLLVM_HOST_TRIPLE={TRIPLE}",
            f"-DLLVM_DEFAULT_TARGET_TRIPLE={TRIPLE}",
            "-DLLVM_ENABLE_PROJECTS=clang;lld",
            f"-DLLVM_TARGETS_TO_BUILD={llvm_targets}",
            f"-DLLVM_TABLEGEN={native_build / 'bin/llvm-tblgen'}",
            f"-DCLANG_TABLEGEN={native_build / 'bin/clang-tblgen'}",
            f"-DLLVM_NATIVE_TOOL_DIR={native_build / 'bin'}",
            "-DLLVM_ENABLE_PIC=ON",
            "-DLLVM_ENABLE_THREADS=ON",
            "-DLLVM_ENABLE_ASSERTIONS=OFF",
            "-DLLVM_INCLUDE_TESTS=OFF",
            "-DLLVM_INCLUDE_BENCHMARKS=OFF",
            "-DLLVM_INCLUDE_EXAMPLES=OFF",
            "-DLLVM_INCLUDE_DOCS=OFF",
            "-DCLANG_INCLUDE_TESTS=OFF",
            "-DCLANG_INCLUDE_DOCS=OFF",
            "-DCLANG_ENABLE_STATIC_ANALYZER=OFF",
            "-DCLANG_ENABLE_ARCMT=OFF",
            "-DLLVM_ENABLE_PLUGINS=OFF",
            "-DLLVM_ENABLE_TERMINFO=OFF",
            "-DLLVM_ENABLE_ZLIB=OFF",
            "-DLLVM_ENABLE_ZSTD=OFF",
            "-DLLVM_ENABLE_LIBXML2=OFF",
            "-DLLVM_ENABLE_LIBEDIT=OFF",
            "-DLLVM_ENABLE_BACKTRACES=OFF",
            "-DLLVM_ENABLE_CRASH_OVERRIDES=OFF",
            "-DLLVM_BUILD_UTILS=OFF",
        ]
        if shutil.which("ccache"):
            cmake_args.append("-DLLVM_CCACHE_BUILD=ON")
        build_targets = [
            "clang",
            "lld",
            "llvm-ar",
            "llvm-ranlib",
            "llvm-nm",
            "llvm-strip",
            "llvm-objcopy",
            "llvm-objdump",
            "llvm-symbolizer",
            "llvm-config",
            "clang-resource-headers",
            "llvm-libraries",
            "llvm-headers",
            "clang-libraries",
            "clang-headers",
            "lld-libraries",
            "lld-headers",
        ]
    else:
        # Include host native arch alongside WebAssembly so rustc can compile host proc-macros/build scripts.
        host_llvm_target = "AArch64" if target_host.endswith("arm64") else "X86"
        llvm_targets = f"WebAssembly;{host_llvm_target}"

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
        if target_is_windows:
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
            if target_host.startswith("linux-") and shutil.which("lld"):
                cmake_args.append("-DLLVM_USE_LINKER=lld")

        build_targets = [
            "clang",
            "lld",
            "llvm-ar",
            "llvm-ranlib",
            "llvm-nm",
            "llvm-strip",
            "llvm-objcopy",
            "llvm-objdump",
            "llvm-symbolizer",
            "llvm-config",
            "FileCheck",
            "clang-resource-headers",
            "llvm-libraries",
            "llvm-headers",
            "clang-libraries",
            "clang-headers",
            "lld-libraries",
            "lld-headers",
        ]

    common.run(cmake_args)
    common.run(["cmake", "--build", str(llvm_build), "-j", str(args.jobs), "--target", *build_targets])

    # 1. Assemble slim runtime tarball (`llvm-<tag>-<target_host>.tar.zst`)
    llvm_bin = runtime_prefix / "llvm/bin"
    llvm_bin.mkdir(parents=True, exist_ok=True)
    if target_is_windows:
        for tool in ["clang.exe", "lld.exe", "llvm-ar.exe", "llvm-nm.exe", "llvm-objcopy.exe", "llvm-objdump.exe", "llvm-symbolizer.exe"]:
            src_bin = llvm_build / "bin" / tool
            if src_bin.is_file():
                shutil.copy2(src_bin, llvm_bin / tool)
        for alias, target_name in [
            ("clang++.exe", "clang.exe"),
            ("wasm-ld.exe", "lld.exe"),
            ("llvm-ranlib.exe", "llvm-ar.exe"),
            ("llvm-strip.exe", "llvm-objcopy.exe"),
            ("llvm-addr2line.exe", "llvm-symbolizer.exe"),
        ]:
            shutil.copy2(llvm_bin / target_name, llvm_bin / alias)
    else:
        for tool in ["clang-21", "lld", "llvm-ar", "llvm-nm", "llvm-objcopy", "llvm-objdump", "llvm-symbolizer"]:
            src_bin = llvm_build / "bin" / tool
            if src_bin.is_file():
                dst_bin = llvm_bin / tool
                shutil.copy2(src_bin, dst_bin)
                if is_wasm64:
                    assert tc_prefix is not None
                    common.run([
                        str(tc_prefix / f"bin/{TRIPLE}-strip"),
                        "--strip-debug",
                        "--keep-section=submilli.target",
                        str(dst_bin),
                    ])
                    if dst_bin.read_bytes()[:4] != b"\x00asm":
                        raise SystemExit(f"Cross-compiled {tool} is not Wasm: {dst_bin}")
                dst_bin.chmod(0o755)
        for link_name, target_name in [
            ("clang", "clang-21"),
            ("clang++", "clang-21"),
            ("wasm-ld", "lld"),
            ("llvm-ranlib", "llvm-ar"),
            ("llvm-strip", "llvm-objcopy"),
            ("llvm-addr2line", "llvm-symbolizer"),
        ]:
            link = llvm_bin / link_name
            if link.is_symlink() or link.exists():
                link.unlink()
            os.symlink(target_name, link)

    clang_lib_src = llvm_build / "lib/clang"
    if clang_lib_src.is_dir():
        shutil.copytree(clang_lib_src, runtime_prefix / "llvm/lib/clang", dirs_exist_ok=True)

    create_relocatable_wrappers(runtime_prefix, target_is_windows)
    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "abi": common.abi_major(cfg),
        "rev": common.tool_rev(cfg),
        "llvm_targets": llvm_targets,
        "host": target_host,
    }
    (runtime_prefix / "llvm.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    # 2. Assemble LLVM/Clang/LLD dev tarball (`llvm-dev-<tag>-<target_host>.tar.zst`) for rustc and zig
    common.run([
        "cmake", "--build", str(llvm_build),
        "-j", str(args.jobs),
        "--target",
        "install-llvm-headers",
        "install-llvm-libraries",
        "install-cmake-exports",
        "install-clang-headers",
        "install-clang-libraries",
        "install-clang-cmake-exports",
        "install-lld-headers",
        "install-lld-libraries",
        "install-lld-cmake-exports",
    ])
    dev_bin = dev_prefix / "bin"
    dev_bin.mkdir(parents=True, exist_ok=True)
    for util in (f"llvm-config{sfx}", f"FileCheck{sfx}"):
        src_u = llvm_build / "bin" / util
        dst_u = dev_bin / util
        if src_u.is_file() and not dst_u.is_file():
            shutil.copy2(src_u, dst_u)
            if not target_is_windows:
                dst_u.chmod(0o755)

    llvm_config_bin = dev_bin / f"llvm-config{sfx}"
    if not llvm_config_bin.is_file():
        raise SystemExit(f"Missing llvm-config at {llvm_config_bin}")
    if is_wasm64:
        static_libs = sorted((dev_prefix / "lib").glob("libLLVM*.a"))
        if len(static_libs) < 20:
            raise SystemExit(f"llvm-dev (linux-wasm64) verification failed: only {len(static_libs)} libLLVM*.a files")
        print(f"Verified llvm-dev (linux-wasm64): {len(static_libs)} LLVM static libraries present", flush=True)
    else:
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
    for req_hdr in (
        dev_prefix / "include/clang/Frontend/ASTUnit.h",
        dev_prefix / "include/lld/Common/Driver.h",
    ):
        if not req_hdr.is_file():
            raise SystemExit(f"llvm-dev verification failed: missing header {req_hdr}")
    lib_ext = ".lib" if target_is_windows else ".a"
    lib_pfx = "" if target_is_windows else "lib"
    for req_lib in ("clangFrontendTool", "lldWasm", "lldCommon"):
        lib_path = dev_prefix / "lib" / f"{lib_pfx}{req_lib}{lib_ext}"
        if not lib_path.is_file():
            raise SystemExit(f"llvm-dev verification failed: missing library {lib_path}")
    (dev_prefix / "llvm-dev.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    dist = args.dist_dir.resolve()
    common.pack_tar_zst(runtime_prefix, dist / f"{tag}-{target_host}.tar.zst")
    dev_tag = common.dev_release_tag(cfg)
    common.pack_tar_zst(dev_prefix, dist / f"{dev_tag}-{target_host}.tar.zst")


if __name__ == "__main__":
    main()
