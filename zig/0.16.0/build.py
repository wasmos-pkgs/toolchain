#!/usr/bin/env python3
"""Build Zig 0.16.0 with `wasm64-submilli-linux-musl` target support.

Native host builds (`linux-amd64`, `linux-arm64`, `darwin-arm64`, `windows-amd64`):
  - Uses patched `llvm-dev` (LLVM + Clang + LLD 21.1.8) and an official SHA-256-pinned
    Zig 0.16.0 bootstrap binary to build `bin/zig` + `lib/zig/` with `wasm64-submilli-linux-musl`
    stdlib, musl, libc++, libunwind, and `wasmos-postlink` support.
  -> `dist/zig-0.16.0-abi2-r0-<host>.tar.zst`.

Self-hosted build (`--target-host linux-wasm64`):
  - Cross-compiles `libzigcpp.a` with `wasm64-submilli-linux-musl-clang++` against
    `llvm-dev-21.1.8-abi2-r*-linux-wasm64.tar.zst`, then invokes the patched host `zig`
    to cross-compile `zig` itself to `wasm64-submilli-linux-musl`.
  -> `dist/zig-0.16.0-abi2-r0-linux-wasm64.tar.zst`.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import os
import pathlib
import shutil
import subprocess
import sys
import tarfile
import urllib.request
import zipfile

TOOL_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402

TRIPLE = common.TRIPLE

BOOTSTRAP_ZIG: dict[str, tuple[str, str]] = {
    "linux-amd64": (
        "https://ziglang.org/download/0.16.0/zig-x86_64-linux-0.16.0.tar.xz",
        "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00",
    ),
    "linux-arm64": (
        "https://ziglang.org/download/0.16.0/zig-aarch64-linux-0.16.0.tar.xz",
        "ea4b09bfb22ec6f6c6ceac57ab63efb6b46e17ab08d21f69f3a48b38e1534f17",
    ),
    "darwin-arm64": (
        "https://ziglang.org/download/0.16.0/zig-aarch64-macos-0.16.0.tar.xz",
        "b23d70deaa879b5c2d486ed3316f7eaa53e84acf6fc9cc747de152450d401489",
    ),
    "windows-amd64": (
        "https://ziglang.org/download/0.16.0/zig-x86_64-windows-0.16.0.zip",
        "68659eb5f1e4eb1437a722f1dd889c5a322c9954607f5edcf337bc3684a75a7e",
    ),
}

ZIG_CPP_SOURCES = [
    "src/zig_llvm.cpp",
    "src/zig_llvm-ar.cpp",
    "src/zig_clang_driver.cpp",
    "src/zig_clang_cc1_main.cpp",
    "src/zig_clang_cc1as_main.cpp",
]

CLANG_LIBS = [
    "clangFrontendTool",
    "clangCodeGen",
    "clangFrontend",
    "clangDriver",
    "clangSerialization",
    "clangSema",
    "clangStaticAnalyzerFrontend",
    "clangStaticAnalyzerCheckers",
    "clangStaticAnalyzerCore",
    "clangAnalysis",
    "clangASTMatchers",
    "clangAST",
    "clangParse",
    "clangSema",
    "clangAPINotes",
    "clangBasic",
    "clangEdit",
    "clangLex",
    "clangRewriteFrontend",
    "clangRewrite",
    "clangCrossTU",
    "clangIndex",
    "clangToolingCore",
    "clangExtractAPI",
    "clangSupport",
    "clangInstallAPI",
    "clangAST",
]

LLD_LIBS = [
    "lldMinGW",
    "lldELF",
    "lldCOFF",
    "lldWasm",
    "lldMachO",
    "lldCommon",
]

LLVM_LIBS = [
    "LLVMWindowsManifest",
    "LLVMXRay",
    "LLVMLibDriver",
    "LLVMDlltoolDriver",
    "LLVMTelemetry",
    "LLVMTextAPIBinaryReader",
    "LLVMCoverage",
    "LLVMLineEditor",
    "LLVMXCoreDisassembler",
    "LLVMXCoreCodeGen",
    "LLVMXCoreDesc",
    "LLVMXCoreInfo",
    "LLVMX86TargetMCA",
    "LLVMX86Disassembler",
    "LLVMX86AsmParser",
    "LLVMX86CodeGen",
    "LLVMX86Desc",
    "LLVMX86Info",
    "LLVMWebAssemblyDisassembler",
    "LLVMWebAssemblyAsmParser",
    "LLVMWebAssemblyCodeGen",
    "LLVMWebAssemblyUtils",
    "LLVMWebAssemblyDesc",
    "LLVMWebAssemblyInfo",
    "LLVMVEDisassembler",
    "LLVMVEAsmParser",
    "LLVMVECodeGen",
    "LLVMVEDesc",
    "LLVMVEInfo",
    "LLVMSystemZDisassembler",
    "LLVMSystemZAsmParser",
    "LLVMSystemZCodeGen",
    "LLVMSystemZDesc",
    "LLVMSystemZInfo",
    "LLVMSPIRVCodeGen",
    "LLVMSPIRVDesc",
    "LLVMSPIRVInfo",
    "LLVMSPIRVAnalysis",
    "LLVMSparcDisassembler",
    "LLVMSparcAsmParser",
    "LLVMSparcCodeGen",
    "LLVMSparcDesc",
    "LLVMSparcInfo",
    "LLVMRISCVTargetMCA",
    "LLVMRISCVDisassembler",
    "LLVMRISCVAsmParser",
    "LLVMRISCVCodeGen",
    "LLVMRISCVDesc",
    "LLVMRISCVInfo",
    "LLVMPowerPCDisassembler",
    "LLVMPowerPCAsmParser",
    "LLVMPowerPCCodeGen",
    "LLVMPowerPCDesc",
    "LLVMPowerPCInfo",
    "LLVMNVPTXCodeGen",
    "LLVMNVPTXDesc",
    "LLVMNVPTXInfo",
    "LLVMMSP430Disassembler",
    "LLVMMSP430AsmParser",
    "LLVMMSP430CodeGen",
    "LLVMMSP430Desc",
    "LLVMMSP430Info",
    "LLVMMipsDisassembler",
    "LLVMMipsAsmParser",
    "LLVMMipsCodeGen",
    "LLVMMipsDesc",
    "LLVMMipsInfo",
    "LLVMLoongArchDisassembler",
    "LLVMLoongArchAsmParser",
    "LLVMLoongArchCodeGen",
    "LLVMLoongArchDesc",
    "LLVMLoongArchInfo",
    "LLVMLanaiDisassembler",
    "LLVMLanaiCodeGen",
    "LLVMLanaiAsmParser",
    "LLVMLanaiDesc",
    "LLVMLanaiInfo",
    "LLVMHexagonDisassembler",
    "LLVMHexagonCodeGen",
    "LLVMHexagonAsmParser",
    "LLVMHexagonDesc",
    "LLVMHexagonInfo",
    "LLVMBPFDisassembler",
    "LLVMBPFAsmParser",
    "LLVMBPFCodeGen",
    "LLVMBPFDesc",
    "LLVMBPFInfo",
    "LLVMAVRDisassembler",
    "LLVMAVRAsmParser",
    "LLVMAVRCodeGen",
    "LLVMAVRDesc",
    "LLVMAVRInfo",
    "LLVMARMDisassembler",
    "LLVMARMAsmParser",
    "LLVMARMCodeGen",
    "LLVMARMDesc",
    "LLVMARMUtils",
    "LLVMARMInfo",
    "LLVMAMDGPUTargetMCA",
    "LLVMAMDGPUDisassembler",
    "LLVMAMDGPUAsmParser",
    "LLVMAMDGPUCodeGen",
    "LLVMAMDGPUDesc",
    "LLVMAMDGPUUtils",
    "LLVMAMDGPUInfo",
    "LLVMAArch64Disassembler",
    "LLVMAArch64AsmParser",
    "LLVMAArch64CodeGen",
    "LLVMAArch64Desc",
    "LLVMAArch64Utils",
    "LLVMAArch64Info",
    "LLVMOrcDebugging",
    "LLVMOrcJIT",
    "LLVMWindowsDriver",
    "LLVMMCJIT",
    "LLVMJITLink",
    "LLVMInterpreter",
    "LLVMExecutionEngine",
    "LLVMRuntimeDyld",
    "LLVMOrcTargetProcess",
    "LLVMOrcShared",
    "LLVMDWP",
    "LLVMDWARFCFIChecker",
    "LLVMDebugInfoLogicalView",
    "LLVMOption",
    "LLVMObjCopy",
    "LLVMMCA",
    "LLVMMCDisassembler",
    "LLVMLTO",
    "LLVMFrontendOpenACC",
    "LLVMFrontendHLSL",
    "LLVMFrontendDriver",
    "LLVMExtensions",
    "LLVMPasses",
    "LLVMHipStdPar",
    "LLVMCoroutines",
    "LLVMCFGuard",
    "LLVMipo",
    "LLVMInstrumentation",
    "LLVMVectorize",
    "LLVMSandboxIR",
    "LLVMLinker",
    "LLVMFrontendOpenMP",
    "LLVMFrontendDirective",
    "LLVMFrontendAtomic",
    "LLVMFrontendOffloading",
    "LLVMObjectYAML",
    "LLVMDWARFLinkerParallel",
    "LLVMDWARFLinkerClassic",
    "LLVMDWARFLinker",
    "LLVMGlobalISel",
    "LLVMMIRParser",
    "LLVMAsmPrinter",
    "LLVMSelectionDAG",
    "LLVMCodeGen",
    "LLVMTarget",
    "LLVMObjCARCOpts",
    "LLVMCodeGenTypes",
    "LLVMCGData",
    "LLVMIRPrinter",
    "LLVMInterfaceStub",
    "LLVMFileCheck",
    "LLVMFuzzMutate",
    "LLVMScalarOpts",
    "LLVMInstCombine",
    "LLVMAggressiveInstCombine",
    "LLVMTransformUtils",
    "LLVMBitWriter",
    "LLVMAnalysis",
    "LLVMProfileData",
    "LLVMSymbolize",
    "LLVMDebugInfoBTF",
    "LLVMDebugInfoPDB",
    "LLVMDebugInfoMSF",
    "LLVMDebugInfoCodeView",
    "LLVMDebugInfoGSYM",
    "LLVMDebugInfoDWARF",
    "LLVMDebugInfoDWARFLowLevel",
    "LLVMObject",
    "LLVMTextAPI",
    "LLVMMCParser",
    "LLVMIRReader",
    "LLVMAsmParser",
    "LLVMMC",
    "LLVMBitReader",
    "LLVMFuzzerCLI",
    "LLVMCore",
    "LLVMRemarks",
    "LLVMBitstreamReader",
    "LLVMBinaryFormat",
    "LLVMTargetParser",
    "LLVMSupport",
    "LLVMDemangle",
]


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
    return h.hexdigest()


def download_verified(url: str, expected_sha256: str, dst: pathlib.Path) -> pathlib.Path:
    dst.parent.mkdir(parents=True, exist_ok=True)
    if dst.is_file() and sha256_file(dst) == expected_sha256:
        return dst
    tmp = dst.with_suffix(dst.suffix + ".part")
    print(f"Downloading {url} -> {dst}", flush=True)
    urllib.request.urlretrieve(url, tmp)
    actual = sha256_file(tmp)
    if actual != expected_sha256:
        tmp.unlink(missing_ok=True)
        raise RuntimeError(
            f"SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
        )
    tmp.replace(dst)
    return dst


def copy_tree(src: pathlib.Path, dst: pathlib.Path) -> None:
    dst.mkdir(parents=True, exist_ok=True)
    for item in sorted(src.rglob("*")):
        if item.is_dir():
            continue
        target = dst / item.relative_to(src)
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(item, target)


def patch_once(path: pathlib.Path, marker: str, old: str, new: str) -> None:
    text = path.read_text(encoding="utf-8")
    if marker in text:
        return
    if old not in text:
        raise RuntimeError(f"Expected snippet not found in {path}")
    path.write_text(text.replace(old, new, 1), encoding="utf-8")


def prepare_zig_source(
    cfg: dict[str, object],
    work: pathlib.Path,
    musl_sysroot: pathlib.Path,
) -> pathlib.Path:
    src_dir = work / "src"
    marker = src_dir / ".submilli-patched"
    if not (src_dir / "build.zig").is_file():
        tarball = download_verified(
            str(cfg["zig_src_url"]),
            str(cfg["zig_src_sha256"]),
            work / "downloads" / f"zig-{cfg['upstream_version']}.tar.xz",
        )
        extract_tmp = work / "src-extract"
        if extract_tmp.exists():
            shutil.rmtree(extract_tmp)
        extract_tmp.mkdir(parents=True, exist_ok=True)
        with tarfile.open(tarball, "r:xz") as tf:
            tf.extractall(extract_tmp)
        top_dirs = [p for p in extract_tmp.iterdir() if p.is_dir()]
        if len(top_dirs) != 1:
            raise RuntimeError(f"Expected 1 top-level dir in {tarball}, got {top_dirs}")
        if src_dir.exists():
            shutil.rmtree(src_dir)
        top_dirs[0].rename(src_dir)
        shutil.rmtree(extract_tmp, ignore_errors=True)

    patch_file = TOOL_DIR / "zig-0.16.0-submilli.patch"
    if not marker.is_file():
        if not (src_dir / "lib/std/os/linux/wasm64.zig").is_file():
            common.run(["patch", "-p1", "--batch", "-i", str(patch_file)], cwd=src_dir)
        marker.write_text("ok\n", encoding="utf-8")

    # Populate wasm64 musl sources and headers from musl/1.2.5/musl-arch + musl sysroot.
    musl_arch_dir = REPO_ROOT / "musl/1.2.5/musl-arch"
    zig_musl = src_dir / "lib/libc/musl"
    zig_inc_wasm64 = src_dir / "lib/libc/include/wasm64-linux-musl"

    copy_tree(musl_arch_dir / "wasm64", zig_musl / "arch/wasm64")
    copy_tree(musl_arch_dir / "overrides/crt/wasm64", zig_musl / "crt/wasm64")

    overrides_src = musl_arch_dir / "overrides/src"
    for item in sorted(overrides_src.rglob("*.c")):
        rel = item.relative_to(overrides_src)
        if rel == pathlib.Path("misc/execinfo.c"):
            dst = zig_musl / "src/misc/wasm64/execinfo.c"
        else:
            dst = zig_musl / "src" / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(item, dst)

    # Copy generated wasm64 headers (bits/* and execinfo.h) from the musl sysroot dep.
    copy_tree(musl_sysroot / "include/bits", zig_inc_wasm64 / "bits")
    for hdr in ("linux_syscalls.h", "syscall.h"):
        shutil.copy2(
            musl_sysroot / "include/bits" / hdr,
            zig_musl / "arch/wasm64/bits" / hdr,
        )
    execinfo_h = musl_sysroot / "include/execinfo.h"
    if execinfo_h.is_file():
        shutil.copy2(execinfo_h, zig_inc_wasm64 / "execinfo.h")
        shutil.copy2(execinfo_h, zig_musl / "include/execinfo.h")

    # Apply the 3 small musl header/internal patches (matching musl/1.2.5/build.py).
    for limits_h in (
        zig_musl / "include/limits.h",
        src_dir / "lib/libc/include/generic-musl/limits.h",
    ):
        patch_once(
            limits_h,
            "#define PTHREAD_KEYS_MAX 1024",
            "#define PTHREAD_KEYS_MAX 128",
            "#define PTHREAD_KEYS_MAX 1024",
        )

    setjmp_patch = (
        "#define setjmp setjmp\n"
        "#ifdef __wasm__\n"
        "#define _setjmp setjmp\n"
        "#define _longjmp longjmp\n"
        "#if defined(_POSIX_SOURCE) || defined(_POSIX_C_SOURCE) \\\n"
        " || defined(_XOPEN_SOURCE) || defined(_GNU_SOURCE) || defined(_BSD_SOURCE)\n"
        "int __sigsetjmp_save(sigjmp_buf, int);\n"
        "#define sigsetjmp(buf, save) (__sigsetjmp_save((buf), (save)), setjmp(buf))\n"
        "#endif\n"
        "#endif"
    )
    for setjmp_h in (
        zig_musl / "include/setjmp.h",
        src_dir / "lib/libc/include/generic-musl/setjmp.h",
    ):
        patch_once(setjmp_h, "__sigsetjmp_save", "#define setjmp setjmp", setjmp_patch)

    patch_once(
        zig_musl / "src/internal/syscall.h",
        "__wasm_syscall_cp0",
        "#define __syscall_cp0(n) (__syscall_cp)(n,0,0,0,0,0,0)\n"
        "#define __syscall_cp1(n,a) (__syscall_cp)(n,__scc(a),0,0,0,0,0)\n"
        "#define __syscall_cp2(n,a,b) (__syscall_cp)(n,__scc(a),__scc(b),0,0,0,0)\n"
        "#define __syscall_cp3(n,a,b,c) (__syscall_cp)(n,__scc(a),__scc(b),__scc(c),0,0,0)\n"
        "#define __syscall_cp4(n,a,b,c,d) (__syscall_cp)(n,__scc(a),__scc(b),__scc(c),__scc(d),0,0)\n"
        "#define __syscall_cp5(n,a,b,c,d,e) (__syscall_cp)(n,__scc(a),__scc(b),__scc(c),__scc(d),__scc(e),0)\n"
        "#define __syscall_cp6(n,a,b,c,d,e,f) (__syscall_cp)(n,__scc(a),__scc(b),__scc(c),__scc(d),__scc(e),__scc(f))",
        "#ifdef __wasm__\n"
        "#define __syscall_cp0(n) __wasm_syscall_cp0(n)\n"
        "#define __syscall_cp1(n,a) __wasm_syscall_cp1(n,__scc(a))\n"
        "#define __syscall_cp2(n,a,b) __wasm_syscall_cp2(n,__scc(a),__scc(b))\n"
        "#define __syscall_cp3(n,a,b,c) __wasm_syscall_cp3(n,__scc(a),__scc(b),__scc(c))\n"
        "#define __syscall_cp4(n,a,b,c,d) __wasm_syscall_cp4(n,__scc(a),__scc(b),__scc(c),__scc(d))\n"
        "#define __syscall_cp5(n,a,b,c,d,e) __wasm_syscall_cp5(n,__scc(a),__scc(b),__scc(c),__scc(d),__scc(e))\n"
        "#define __syscall_cp6(n,a,b,c,d,e,f) __wasm_syscall_cp6(n,__scc(a),__scc(b),__scc(c),__scc(d),__scc(e),__scc(f))\n"
        "#else\n"
        "#define __syscall_cp0(n) (__syscall_cp)(n,0,0,0,0,0,0)\n"
        "#define __syscall_cp1(n,a) (__syscall_cp)(n,__scc(a),0,0,0,0,0)\n"
        "#define __syscall_cp2(n,a,b) (__syscall_cp)(n,__scc(a),__scc(b),0,0,0,0)\n"
        "#define __syscall_cp3(n,a,b,c) (__syscall_cp)(n,__scc(a),__scc(b),__scc(c),0,0,0)\n"
        "#define __syscall_cp4(n,a,b,c,d) (__syscall_cp)(n,__scc(a),__scc(b),__scc(c),__scc(d),0,0)\n"
        "#define __syscall_cp5(n,a,b,c,d,e) (__syscall_cp)(n,__scc(a),__scc(b),__scc(c),__scc(d),__scc(e),0)\n"
        "#define __syscall_cp6(n,a,b,c,d,e,f) (__syscall_cp)(n,__scc(a),__scc(b),__scc(c),__scc(d),__scc(e),__scc(f))\n"
        "#endif",
    )

    return src_dir


def resolve_bootstrap_zig(work: pathlib.Path, host: str) -> pathlib.Path:
    existing = shutil.which("zig")
    if existing:
        try:
            ver = subprocess.check_output([existing, "version"], text=True).strip()
            if ver == "0.16.0":
                return pathlib.Path(existing)
        except Exception:
            pass

    url, expected_sha = BOOTSTRAP_ZIG[host]
    ext = ".zip" if url.endswith(".zip") else ".tar.xz"
    archive = download_verified(url, expected_sha, work / "downloads" / f"bootstrap-zig-{host}{ext}")
    bootstrap_dir = work / f"bootstrap-zig-{host}"
    exe = bootstrap_dir / ("zig.exe" if host.startswith("windows-") else "zig")
    if exe.is_file():
        return exe

    tmp = work / f"bootstrap-extract-{host}"
    if tmp.exists():
        shutil.rmtree(tmp)
    tmp.mkdir(parents=True, exist_ok=True)
    if ext == ".zip":
        with zipfile.ZipFile(archive) as zf:
            zf.extractall(tmp)
    else:
        with tarfile.open(archive, "r:xz") as tf:
            tf.extractall(tmp)
    top = [p for p in tmp.iterdir() if p.is_dir()]
    if len(top) != 1:
        raise RuntimeError(f"Unexpected bootstrap Zig archive layout: {top}")
    if bootstrap_dir.exists():
        shutil.rmtree(bootstrap_dir)
    top[0].rename(bootstrap_dir)
    shutil.rmtree(tmp, ignore_errors=True)
    return exe


def resolve_libs(lib_dir: pathlib.Path, names: list[str], prefix: str, suffix: str) -> list[str]:
    found: list[str] = []
    for name in names:
        p = lib_dir / f"{prefix}{name}{suffix}"
        if p.is_file():
            found.append(p.as_posix())
    return found


def build_zigcpp(
    zig_src: pathlib.Path,
    llvm_dev: pathlib.Path,
    out_dir: pathlib.Path,
    target_host: str,
    jobs: int,
    cxx: str,
    ar: str,
    extra_cxx_flags: list[str],
) -> pathlib.Path:
    zigcpp_dir = out_dir / "zigcpp"
    zigcpp_dir.mkdir(parents=True, exist_ok=True)
    is_win = target_host.startswith("windows-")
    lib_path = zigcpp_dir / ("zigcpp.lib" if is_win else "libzigcpp.a")

    inc_dir = llvm_dev / "include"

    def compile_one(rel: str) -> pathlib.Path:
        src = zig_src / rel
        obj = zigcpp_dir / (src.stem + (".obj" if is_win else ".o"))
        if is_win:
            cmd = [
                cxx,
                "/nologo",
                "/c",
                "/std:c++17",
                "/Zc:preprocessor",
                "/O2",
                "/MD",
                "/EHsc-",
                "/GR-",
                "/DNDEBUG",
                "/D__STDC_CONSTANT_MACROS",
                "/D__STDC_FORMAT_MACROS",
                "/D__STDC_LIMIT_MACROS",
                "/DLLVM_BUILD_STATIC",
                "/DCLANG_BUILD_STATIC",
                f"/I{inc_dir}",
                f"/I{zig_src / 'src'}",
                *extra_cxx_flags,
                str(src),
                f"/Fo{obj}",
            ]
        else:
            cmd = [
                cxx,
                "-c",
                "-std=c++17",
                "-O2",
                "-DNDEBUG",
                "-D__STDC_CONSTANT_MACROS",
                "-D__STDC_FORMAT_MACROS",
                "-D__STDC_LIMIT_MACROS",
                "-D_GNU_SOURCE",
                "-fno-exceptions",
                "-fno-rtti",
                "-fno-stack-protector",
                "-fvisibility-inlines-hidden",
                "-Wno-type-limits",
                "-Wno-missing-braces",
                "-Wno-comment",
                "-DLLVM_BUILD_STATIC",
                "-DCLANG_BUILD_STATIC",
                f"-I{inc_dir}",
                f"-I{zig_src / 'src'}",
                *extra_cxx_flags,
                str(src),
                "-o",
                str(obj),
            ]
        common.run(cmd)
        return obj

    with ThreadPoolExecutor(max_workers=min(jobs, len(ZIG_CPP_SOURCES))) as pool:
        objs = list(pool.map(compile_one, ZIG_CPP_SOURCES))

    if lib_path.exists():
        lib_path.unlink()
    if is_win:
        common.run([ar, "/nologo", f"/OUT:{lib_path}", *(str(o) for o in objs)])
    else:
        common.run([ar, "rcs", str(lib_path), *(str(o) for o in objs)])
    return lib_path


def write_config_h(
    out_dir: pathlib.Path,
    llvm_dev: pathlib.Path,
    target_host: str,
    cxx: str,
    system_libcxx: str,
    extra_llvm_libs: list[str],
) -> pathlib.Path:
    is_win = target_host.startswith("windows-")
    lib_prefix = "" if is_win else "lib"
    lib_suffix = ".lib" if is_win else ".a"
    lib_dir = llvm_dev / "lib"
    inc_dir = llvm_dev / "include"

    clang_libs = resolve_libs(lib_dir, CLANG_LIBS, lib_prefix, lib_suffix)
    lld_libs = resolve_libs(lib_dir, LLD_LIBS, lib_prefix, lib_suffix)
    llvm_libs = resolve_libs(lib_dir, LLVM_LIBS, lib_prefix, lib_suffix) + extra_llvm_libs

    if not clang_libs or not lld_libs or not llvm_libs:
        raise RuntimeError(
            f"Missing LLVM/Clang/LLD static libraries in {lib_dir}: "
            f"clang={len(clang_libs)}, lld={len(lld_libs)}, llvm={len(llvm_libs)}"
        )

    config_h = out_dir / "config.h"
    lines = [
        f'#define ZIG_CMAKE_BINARY_DIR "{out_dir.as_posix()}"',
        '#define ZIG_CMAKE_PREFIX_PATH ""',
        f'#define ZIG_CMAKE_STATIC_LIBRARY_PREFIX "{lib_prefix}"',
        f'#define ZIG_CMAKE_STATIC_LIBRARY_SUFFIX "{lib_suffix}"',
        f'#define ZIG_CXX_COMPILER "{pathlib.Path(cxx).as_posix()}"',
        '#define ZIG_CXX_COMPILER_ARG1 ""',
        f'#define ZIG_LLD_INCLUDE_PATH "{inc_dir.as_posix()}"',
        f'#define ZIG_LLD_LIBRARIES "{";".join(lld_libs)}"',
        f'#define ZIG_CLANG_LIBRARIES "{";".join(clang_libs)}"',
        f'#define ZIG_LLVM_LIBRARIES "{";".join(llvm_libs)}"',
        '#define ZIG_DIA_GUIDS_LIB ""',
        f'#define ZIG_LLVM_INCLUDE_PATH "{inc_dir.as_posix()}"',
        f'#define ZIG_LLVM_LIB_PATH "{lib_dir.as_posix()}"',
        f'#define ZIG_SYSTEM_LIBCXX "{system_libcxx}"',
        '#define ZIG_LLVM_LINK_MODE "static"',
    ]
    config_h.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return config_h


def write_clang_wrappers(tc_prefix: pathlib.Path) -> None:
    bin_dir = tc_prefix / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    for name, tool in (("clang", "clang"), ("clang++", "clang++")):
        p = bin_dir / f"{TRIPLE}-{name}"
        p.write_text(
            f'#!/bin/sh\n'
            f'DIR="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"\n'
            f'exec "$DIR/llvm/bin/{tool}" --target={TRIPLE} --sysroot="$DIR/sysroot" "$@"\n',
            encoding="utf-8",
        )
        p.chmod(0o755)
    for short, llvm_tool in (("ar", "llvm-ar"), ("ranlib", "llvm-ranlib")):
        link = bin_dir / f"{TRIPLE}-{short}"
        if link.is_symlink() or link.exists():
            link.unlink()
        os.symlink(f"../llvm/bin/{llvm_tool}", link)


def assemble_stage1_toolchain(work: pathlib.Path, deps_dir: pathlib.Path | None) -> pathlib.Path:
    build_hid = common.host_id()
    llvm_cfg = common.load_tool_toml(REPO_ROOT / "llvm/21.1.8")
    postlink_cfg = common.load_tool_toml(REPO_ROOT / "postlink/0.1.0")
    musl_cfg = common.load_tool_toml(REPO_ROOT / "musl/1.2.5")
    libcxx_cfg = common.load_tool_toml(REPO_ROOT / "libcxx/21.1.8")

    tc_prefix = work / "stage1-tc"
    if tc_prefix.exists():
        shutil.rmtree(tc_prefix)
    tc_prefix.mkdir(parents=True, exist_ok=True)

    llvm_tag = common.release_tag(llvm_cfg)
    postlink_tag = common.release_tag(postlink_cfg)
    musl_tag = common.release_tag(musl_cfg)
    libcxx_tag = common.release_tag(libcxx_cfg)

    common.fetch_tool_artifact(llvm_tag, f"{llvm_tag}-{build_hid}.tar.zst", tc_prefix, local_dir=deps_dir)
    common.fetch_tool_artifact(postlink_tag, f"{postlink_tag}-{build_hid}.tar.zst", tc_prefix, local_dir=deps_dir)
    common.fetch_tool_artifact(musl_tag, f"{musl_tag}-wasm64.tar.zst", tc_prefix, local_dir=deps_dir)
    common.fetch_tool_artifact(libcxx_tag, f"{libcxx_tag}-wasm64.tar.zst", tc_prefix, local_dir=deps_dir)

    postlink_name = "wasmos-postlink.exe" if build_hid.startswith("windows-") else "wasmos-postlink"
    postlink_src = tc_prefix / "bin" / postlink_name
    postlink_dst = tc_prefix / "llvm/bin" / postlink_name
    if postlink_src.is_file():
        shutil.copy2(postlink_src, postlink_dst)
        postlink_dst.chmod(0o755)

    builtins_a = tc_prefix / "sysroot/lib/libclang_rt.builtins-wasm64.a"
    clang_bin = tc_prefix / ("llvm/bin/clang.exe" if build_hid.startswith("windows-") else "llvm/bin/clang")
    res_dir = subprocess.check_output(
        [str(clang_bin), f"--target={TRIPLE}", "-print-resource-dir"],
        text=True,
    ).strip()
    for dst in (
        pathlib.Path(res_dir) / "lib/linux/libclang_rt.builtins-wasm64.a",
        pathlib.Path(res_dir) / "lib/wasm64-unknown-linux-musl/libclang_rt.builtins.a",
    ):
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(builtins_a, dst)

    write_clang_wrappers(tc_prefix)
    return tc_prefix


def verify_wasm_artifact(path: pathlib.Path) -> None:
    data = path.read_bytes()
    if data[:4] != b"\x00asm":
        raise RuntimeError(f"{path} is not a Wasm module (magic={data[:4]!r})")
    if b"submilli.target" not in data:
        raise RuntimeError(f"{path} is missing submilli.target custom section (postlink did not run?)")


def smoke_test_host_zig(zig_bin: pathlib.Path, postlink_dir: pathlib.Path, work: pathlib.Path) -> None:
    smoke_dir = work / "smoke"
    if smoke_dir.exists():
        shutil.rmtree(smoke_dir)
    smoke_dir.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env["PATH"] = str(postlink_dir) + os.pathsep + env.get("PATH", "")
    env["ZIG_GLOBAL_CACHE_DIR"] = str(smoke_dir / "global-cache")
    env["ZIG_LOCAL_CACHE_DIR"] = str(smoke_dir / "local-cache")

    # 1. Pure Zig (no libc)
    hello_zig = smoke_dir / "hello.zig"
    hello_zig.write_text(
        'const std = @import("std");\n'
        'pub fn main() void {\n'
        '    _ = std.os.linux.write(1, "hello zig\\n", 10);\n'
        '}\n',
        encoding="utf-8",
    )
    hello_bin = smoke_dir / "hello_zig"
    common.run(
        [str(zig_bin), "build-exe", "-target", TRIPLE, "-femit-bin=" + str(hello_bin), str(hello_zig)],
        cwd=smoke_dir,
        env=env,
    )
    verify_wasm_artifact(hello_bin)

    # 2. C via `zig cc`
    hello_c = smoke_dir / "hello.c"
    hello_c.write_text(
        '#include <stdio.h>\n'
        'int main(void) { puts("hello c"); return 0; }\n',
        encoding="utf-8",
    )
    hello_c_bin = smoke_dir / "hello_c"
    common.run(
        [str(zig_bin), "cc", "-target", TRIPLE, "-O2", "-o", str(hello_c_bin), str(hello_c)],
        cwd=smoke_dir,
        env=env,
    )
    verify_wasm_artifact(hello_c_bin)
    print("Host Zig smoke tests passed (pure Zig + zig cc -> wasm64-submilli-linux-musl)", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist-dir", type=pathlib.Path, default=REPO_ROOT / "dist")
    parser.add_argument("--work-dir", type=pathlib.Path, default=REPO_ROOT / "build/zig")
    parser.add_argument("--deps-dir", type=pathlib.Path, default=None)
    parser.add_argument("--host-zig", type=pathlib.Path, default=None)
    parser.add_argument(
        "--target-host",
        default=None,
        help="Target host id (defaults to current host; supports 'linux-wasm64')",
    )
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
    build_hid = common.host_id()
    target_host = args.target_host or build_hid
    is_wasm64 = target_host == "linux-wasm64"
    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)

    # Resolve musl sysroot (always needed for Zig's bundled wasm64-linux-musl headers).
    musl_cfg = common.load_tool_toml(REPO_ROOT / "musl/1.2.5")
    musl_tag = common.release_tag(musl_cfg)
    musl_dir = work / "musl-dep"
    if musl_dir.exists():
        shutil.rmtree(musl_dir)
    common.fetch_tool_artifact(musl_tag, f"{musl_tag}-wasm64.tar.zst", musl_dir, local_dir=args.deps_dir)
    musl_sysroot = musl_dir / "sysroot"

    zig_src = prepare_zig_source(cfg, work, musl_sysroot)

    # Resolve llvm-dev for target_host.
    llvm_cfg = common.load_tool_toml(REPO_ROOT / "llvm/21.1.8")
    llvm_tag = common.release_tag(llvm_cfg)
    llvm_dev_tag = common.dev_release_tag(llvm_cfg)
    llvm_dev_dir = work / f"llvm-dev-{target_host}"
    if llvm_dev_dir.exists():
        shutil.rmtree(llvm_dev_dir)
    common.fetch_tool_artifact(llvm_tag, f"{llvm_dev_tag}-{target_host}.tar.zst", llvm_dev_dir, local_dir=args.deps_dir)

    build_out = work / f"build-{target_host}"
    stage = work / f"stage-{target_host}"
    for d in (build_out, stage):
        if d.exists():
            shutil.rmtree(d)
    build_out.mkdir(parents=True, exist_ok=True)
    stage.mkdir(parents=True, exist_ok=True)

    cache_dir = work / f"zig-cache-{target_host}"
    global_cache_dir = work / f"zig-global-cache-{target_host}"
    env = os.environ.copy()
    env["ZIG_GLOBAL_CACHE_DIR"] = str(global_cache_dir)

    if is_wasm64:
        tc_prefix = assemble_stage1_toolchain(work, args.deps_dir)
        cxx = str(tc_prefix / f"bin/{TRIPLE}-clang++")
        ar = str(tc_prefix / f"bin/{TRIPLE}-ar")

        build_zigcpp(
            zig_src,
            llvm_dev_dir,
            build_out,
            target_host,
            args.jobs,
            cxx=cxx,
            ar=ar,
            extra_cxx_flags=["-Os", "-fPIC", "-ffunction-sections", "-fdata-sections"],
        )

        extra_llvm_libs = [
            (tc_prefix / "sysroot/lib/libc++.a").as_posix(),
            (tc_prefix / "sysroot/lib/libc++abi.a").as_posix(),
        ]
        config_h = write_config_h(
            build_out,
            llvm_dev_dir,
            target_host,
            cxx=cxx,
            system_libcxx="",
            extra_llvm_libs=extra_llvm_libs,
        )

        if args.host_zig is not None:
            host_zig = args.host_zig.resolve()
        else:
            host_zig_dir = work / f"host-zig-{build_hid}"
            if host_zig_dir.exists():
                shutil.rmtree(host_zig_dir)
            common.fetch_tool_artifact(tag, f"{tag}-{build_hid}.tar.zst", host_zig_dir, local_dir=args.deps_dir)
            host_zig = host_zig_dir / ("bin/zig.exe" if build_hid.startswith("windows-") else "bin/zig")

        env["PATH"] = str(tc_prefix / "bin") + os.pathsep + env.get("PATH", "")
        common.run(
            [
                str(host_zig),
                "build",
                f"-Dtarget={TRIPLE}",
                "-Denable-llvm",
                f"-Dconfig_h={config_h}",
                f"-Dversion-string={cfg['upstream_version']}",
                "-Doptimize=ReleaseFast",
                "-Dstrip=true",
                "-Dno-langref",
                "--zig-lib-dir", str(zig_src / "lib"),
                "--cache-dir", str(cache_dir),
                "--global-cache-dir", str(global_cache_dir),
                "--prefix", str(stage),
            ],
            cwd=zig_src,
            env=env,
        )
        zig_bin = stage / "bin/zig"
        verify_wasm_artifact(zig_bin)
    else:
        bootstrap_zig = resolve_bootstrap_zig(work, build_hid)
        is_win = target_host.startswith("windows-")
        if is_win:
            cxx = shutil.which("cl") or "cl"
            ar = shutil.which("lib") or "lib"
            sys_libcxx = ""
            extra_libs: list[str] = ["ntdll.lib", "ws2_32.lib", "advapi32.lib", "shell32.lib", "ole32.lib", "uuid.lib", "version.lib"]
        elif target_host.startswith("darwin-"):
            cxx = shutil.which("clang++") or "c++"
            ar = shutil.which("ar") or "ar"
            sys_libcxx = "c++"
            extra_libs = []
        else:
            cxx = shutil.which("clang++") or shutil.which("g++") or "c++"
            ar = shutil.which("ar") or "ar"
            sys_libcxx = "stdc++"
            extra_libs = ["-lpthread", "-ldl", "-lm"]

        build_zigcpp(
            zig_src,
            llvm_dev_dir,
            build_out,
            target_host,
            args.jobs,
            cxx=cxx,
            ar=ar,
            extra_cxx_flags=[],
        )
        config_h = write_config_h(
            build_out,
            llvm_dev_dir,
            target_host,
            cxx=cxx,
            system_libcxx=sys_libcxx,
            extra_llvm_libs=extra_libs,
        )

        common.run(
            [
                str(bootstrap_zig),
                "build",
                *(["-Dtarget=x86_64-windows-msvc"] if is_win else []),
                "-Denable-llvm",
                f"-Dconfig_h={config_h}",
                f"-Dversion-string={cfg['upstream_version']}",
                "-Doptimize=ReleaseFast",
                "-Dno-langref",
                "--maxrss", "8000000000",
                "--zig-lib-dir", str(zig_src / "lib"),
                "--cache-dir", str(cache_dir),
                "--global-cache-dir", str(global_cache_dir),
                "--prefix", str(stage),
            ],
            cwd=zig_src,
            env=env,
        )

        postlink_cfg = common.load_tool_toml(REPO_ROOT / "postlink/0.1.0")
        postlink_tag = common.release_tag(postlink_cfg)
        postlink_dir = work / f"postlink-{build_hid}"
        if postlink_dir.exists():
            shutil.rmtree(postlink_dir)
        common.fetch_tool_artifact(postlink_tag, f"{postlink_tag}-{build_hid}.tar.zst", postlink_dir, local_dir=args.deps_dir)

        zig_bin = stage / ("bin/zig.exe" if is_win else "bin/zig")
        smoke_test_host_zig(zig_bin, postlink_dir / "bin", work)

    out_archive = args.dist_dir.resolve() / f"{tag}-{target_host}.tar.zst"
    common.pack_tar_zst(stage, out_archive)


if __name__ == "__main__":
    main()
