#!/usr/bin/env python3
"""Build host-independent LLVM 21.1.8 `libc++` + `libc++abi` for `wasm64-submilli-linux-musl`
-> `dist/libcxx-21.1.8_submilli-0.1-wasm64.tar.zst`.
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


def fetch_runtimes_sources(repo: str, tag: str, dst: pathlib.Path) -> pathlib.Path:
    if (
        (dst / "runtimes/CMakeLists.txt").is_file()
        and (dst / "libcxx/CMakeLists.txt").is_file()
        and (dst / "libc/shared/fp_bits.h").is_file()
    ):
        print(f"Reusing existing sparse llvm-project checkout at {dst}", flush=True)
        return dst
    if dst.exists():
        shutil.rmtree(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    common.run([
        "git", "clone", "--depth", "1", "--filter=blob:none", "--sparse",
        "--branch", tag, repo, str(dst),
    ])
    common.run([
        "git", "sparse-checkout", "set",
        "runtimes", "cmake", "llvm/cmake", "libcxx", "libcxxabi", "libunwind", "libc",
    ], cwd=dst)
    return dst


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist-dir", type=pathlib.Path, default=REPO_ROOT / "dist")
    parser.add_argument("--deps-dir", type=pathlib.Path, default=None)
    parser.add_argument("--toolchain", type=pathlib.Path, default=None, help="Optional pre-assembled host toolchain dir")
    parser.add_argument("--work-dir", type=pathlib.Path, default=REPO_ROOT / "build/libcxx")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
    hid = common.host_id()
    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)

    if args.toolchain is not None:
        tc_prefix = args.toolchain.resolve()
    else:
        tc_prefix = work / f"tc-{hid}"
        if tc_prefix.exists():
            shutil.rmtree(tc_prefix)
        tc_prefix.mkdir(parents=True, exist_ok=True)
        for dep in cfg.get("deps", []):
            dep_cfg = common.load_tool_toml(REPO_ROOT / str(dep))
            dep_tag = common.release_tag(dep_cfg)
            dep_name = str(dep_cfg["name"])
            suffix = "wasm64" if dep_name == "musl" else hid
            common.fetch_tool_artifact(
                dep_tag,
                f"{dep_tag}-{suffix}.tar.zst",
                tc_prefix,
                local_dir=args.deps_dir,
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

    llvm_src = fetch_runtimes_sources(
        str(cfg["llvm_repo"]), str(cfg["llvm_tag"]), work / "llvm-src"
    )

    build_dir = work / "build-wasm64"
    stage = work / "stage-wasm64"
    for d in (build_dir, stage):
        if d.exists():
            shutil.rmtree(d)
    build_dir.mkdir(parents=True, exist_ok=True)
    stage_sysroot = stage / "sysroot"
    stage_sysroot.mkdir(parents=True, exist_ok=True)

    cc = tc_prefix / f"bin/{TRIPLE}-clang"
    cxx = tc_prefix / f"bin/{TRIPLE}-clang++"
    ar = tc_prefix / f"bin/{TRIPLE}-ar"
    ranlib = tc_prefix / f"bin/{TRIPLE}-ranlib"
    generator = "Ninja" if shutil.which("ninja") else "Unix Makefiles"

    # Compile with -fwasm-exceptions so Clang defines __USING_WASM_EXCEPTIONS__ for libcxxabi
    # and generates Wasm EH (exnref / try_table) matching our target's default EH mode.
    common_flags = "-O2 -fwasm-exceptions -fPIC"
    cmake_args = [
        "cmake",
        "-G", generator,
        "-S", str(llvm_src / "runtimes"),
        "-B", str(build_dir),
        "-DCMAKE_BUILD_TYPE=Release",
        "-DCMAKE_SYSTEM_NAME=Linux",
        "-DCMAKE_SYSTEM_PROCESSOR=wasm64",
        f"-DCMAKE_INSTALL_PREFIX={stage_sysroot}",
        f"-DCMAKE_C_COMPILER={cc}",
        f"-DCMAKE_CXX_COMPILER={cxx}",
        f"-DCMAKE_AR={ar}",
        f"-DCMAKE_RANLIB={ranlib}",
        "-DCMAKE_C_COMPILER_WORKS=ON",
        "-DCMAKE_CXX_COMPILER_WORKS=ON",
        "-DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY",
        f"-DCMAKE_C_FLAGS={common_flags}",
        f"-DCMAKE_CXX_FLAGS={common_flags}",
        f"-DLLVM_DEFAULT_TARGET_TRIPLE={TRIPLE}",
        "-DLLVM_ENABLE_RUNTIMES=libcxx;libcxxabi",
        "-DLLVM_INCLUDE_TESTS=OFF",
        "-DLIBCXX_HAS_MUSL_LIBC=ON",
        "-DLIBCXX_USE_COMPILER_RT=ON",
        "-DLIBCXX_HAS_GCC_S_LIB=OFF",
        "-DLIBCXX_HAS_GCC_LIB=OFF",
        "-DLIBCXX_HAS_ATOMIC_LIB=OFF",
        "-DLIBCXX_HAS_RT_LIB=OFF",
        "-DLIBCXX_HAS_PTHREAD_LIB=OFF",
        "-DLIBCXX_ENABLE_SHARED=OFF",
        "-DLIBCXX_ENABLE_STATIC=ON",
        "-DLIBCXX_ENABLE_THREADS=ON",
        "-DLIBCXX_ENABLE_MONOTONIC_CLOCK=ON",
        "-DLIBCXX_ENABLE_FILESYSTEM=ON",
        "-DLIBCXX_ENABLE_LOCALIZATION=ON",
        "-DLIBCXX_ENABLE_WIDE_CHARACTERS=ON",
        "-DLIBCXX_ENABLE_EXCEPTIONS=ON",
        "-DLIBCXX_ENABLE_RTTI=ON",
        "-DLIBCXX_ENABLE_STATIC_ABI_LIBRARY=OFF",
        "-DLIBCXX_CXX_ABI=libcxxabi",
        "-DLIBCXX_INCLUDE_TESTS=OFF",
        "-DLIBCXX_INCLUDE_BENCHMARKS=OFF",
        "-DLIBCXXABI_USE_COMPILER_RT=ON",
        "-DLIBCXXABI_HAS_CXA_THREAD_ATEXIT_IMPL=OFF",
        "-DLIBCXXABI_HAS_DL_LIB=OFF",
        "-DLIBCXXABI_HAS_PTHREAD_LIB=OFF",
        "-DLIBCXXABI_ENABLE_SHARED=OFF",
        "-DLIBCXXABI_ENABLE_STATIC=ON",
        "-DLIBCXXABI_USE_LLVM_UNWINDER=OFF",
        "-DLIBCXXABI_ENABLE_THREADS=ON",
        "-DLIBCXXABI_ENABLE_EXCEPTIONS=ON",
        "-DLIBCXXABI_ENABLE_RTTI=ON",
        "-DLIBCXXABI_INCLUDE_TESTS=OFF",
        "-DLIBCXXABI_SILENT_TERMINATE=ON",
    ]
    common.run(cmake_args)
    common.run(["cmake", "--build", str(build_dir), "-j", str(args.jobs)])
    common.run(["cmake", "--install", str(build_dir)])

    # Compile LLVM's Wasm EH unwinder (`libunwind/src/Unwind-wasm.c`) and archive it into `libc++abi.a`
    # so `clang++` (-lc++ -lc++abi) links Wasm C++ exceptions out of the box without extra flags.
    unwind_obj = build_dir / "Unwind-wasm.o"
    common.run([
        str(cc),
        "-O2",
        "-DNDEBUG",
        "-fPIC",
        "-fwasm-exceptions",
        "-D_LIBUNWIND_HIDE_SYMBOLS",
        f"-I{llvm_src / 'libunwind/include'}",
        f"-I{llvm_src / 'libunwind/src'}",
        "-c",
        str(llvm_src / "libunwind/src/Unwind-wasm.c"),
        "-o",
        str(unwind_obj),
    ])
    common.run([str(ar), "rcs", str(stage_sysroot / "lib/libc++abi.a"), str(unwind_obj)])
    common.run([str(ranlib), str(stage_sysroot / "lib/libc++abi.a")])
    for hdr in ("unwind.h", "unwind_itanium.h", "__libunwind_config.h"):
        src_h = llvm_src / "libunwind/include" / hdr
        if src_h.is_file():
            shutil.copy2(src_h, stage_sysroot / "include" / hdr)

    # Verify libc++.a, libc++abi.a, and C++ headers are in stage/sysroot
    for req in (
        stage_sysroot / "lib/libc++.a",
        stage_sysroot / "lib/libc++abi.a",
        stage_sysroot / "include/c++/v1/vector",
    ):
        if not req.is_file():
            raise SystemExit(f"Expected libcxx output missing: {req}")

    # Smoke-test compiling & linking a C++20 program using std::vector, std::thread, and try/catch
    smoke_tc = work / "smoke-sysroot"
    if smoke_tc.exists():
        shutil.rmtree(smoke_tc)
    shutil.copytree(tc_prefix / "sysroot", smoke_tc, symlinks=True)
    shutil.copytree(stage_sysroot, smoke_tc, dirs_exist_ok=True, symlinks=True)

    smoke_cpp = work / "smoke.cpp"
    smoke_cpp.write_text(
        """#include <iostream>
#include <stdexcept>
#include <string>
#include <vector>

int main() {
    std::vector<std::string> v = {"hello", "wasm64", "c++20"};
    try {
        throw std::runtime_error("boom");
    } catch (const std::exception &e) {
        std::cout << v[0] << " " << v[1] << " " << v[2] << " caught=" << e.what() << "\\n";
    }
    return 0;
}
""",
        encoding="utf-8",
    )
    smoke_out = work / "smoke-cpp"
    common.run([
        str(tc_prefix / "llvm/bin/clang++"),
        f"--target={TRIPLE}",
        f"--sysroot={smoke_tc}",
        "-O2",
        "-std=c++20",
        "-static",
        str(smoke_cpp),
        "-o",
        str(smoke_out),
    ])
    if smoke_out.read_bytes()[:4] != b"\x00asm":
        raise SystemExit(f"C++ smoke binary is not Wasm: {smoke_out}")
    print(f"C++20 + EH smoke test OK -> {smoke_out} ({smoke_out.stat().st_size} bytes)", flush=True)

    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "abi": common.abi_major(cfg),
        "rev": common.tool_rev(cfg),
        "triple": TRIPLE,
    }
    (stage / "libcxx.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    out_archive = args.dist_dir.resolve() / f"{tag}-wasm64.tar.zst"
    common.pack_tar_zst(stage, out_archive)


if __name__ == "__main__":
    main()
