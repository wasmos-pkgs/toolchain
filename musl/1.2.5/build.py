#!/usr/bin/env python3
"""Build the host-independent `wasm64-submilli-linux-musl` sysroot:
  - Sanitized Linux 6.12 UAPI headers (`sysroot/include`)
  - musl 1.2.5 `arch/wasm64` (`libc.a`, `libc.so`, `crt1.o`, `Scrt1.o`, `rcrt1.o`)
  - LLVM 21.1.8 `compiler-rt` builtins (`libclang_rt.builtins-wasm64.a`), including the
    16-byte atomic support routines from `atomic.c`
->`dist/musl-1.2.5_submilli-0.1-wasm64.tar.zst`.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys

TOOL_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402

TRIPLE = common.TRIPLE

COMPILER_RT_SOURCES = [
    "absvdi2.c", "absvsi2.c", "absvti2.c",
    "adddf3.c", "addsf3.c", "addvdi3.c", "addvsi3.c", "addvti3.c",
    "ashldi3.c", "ashlti3.c", "ashrdi3.c", "ashrti3.c",
    "bswapdi2.c", "bswapsi2.c",
    "clzdi2.c", "clzsi2.c", "clzti2.c",
    "cmpdi2.c", "cmpti2.c", "comparedf2.c", "comparesf2.c",
    "ctzdi2.c", "ctzsi2.c", "ctzti2.c",
    "divdc3.c", "divdf3.c", "divdi3.c", "divmoddi4.c", "divmodsi4.c", "divmodti4.c",
    "divsc3.c", "divsf3.c", "divsi3.c", "divti3.c",
    "extendsfdf2.c", "extendhfsf2.c", "extendhfdf2.c",
    "ffsdi2.c", "ffssi2.c", "ffsti2.c",
    "fixdfdi.c", "fixdfsi.c", "fixdfti.c", "fixsfdi.c", "fixsfsi.c", "fixsfti.c",
    "fixunsdfdi.c", "fixunsdfsi.c", "fixunsdfti.c", "fixunssfdi.c", "fixunssfsi.c", "fixunssfti.c",
    "floatdidf.c", "floatdisf.c", "floatsidf.c", "floatsisf.c", "floattidf.c", "floattisf.c",
    "floatundidf.c", "floatundisf.c", "floatunsidf.c", "floatunsisf.c", "floatuntidf.c", "floatuntisf.c",
    "fp_mode.c", "int_util.c",
    "lshrdi3.c", "lshrti3.c",
    "moddi3.c", "modsi3.c", "modti3.c",
    "muldc3.c", "muldf3.c", "muldi3.c", "mulodi4.c", "mulosi4.c", "muloti4.c",
    "mulsc3.c", "mulsf3.c", "multi3.c", "mulvdi3.c", "mulvsi3.c", "mulvti3.c",
    "negdf2.c", "negdi2.c", "negsf2.c", "negti2.c", "negvdi2.c", "negvsi2.c", "negvti2.c",
    "paritydi2.c", "paritysi2.c", "parityti2.c",
    "popcountdi2.c", "popcountsi2.c", "popcountti2.c",
    "powidf2.c", "powisf2.c",
    "subdf3.c", "subsf3.c", "subvdi3.c", "subvsi3.c", "subvti3.c",
    "truncdfhf2.c", "truncdfsf2.c", "truncsfhf2.c",
    "ucmpdi2.c", "ucmpti2.c",
    "udivdi3.c", "udivmoddi4.c", "udivmodsi4.c", "udivmodti4.c", "udivsi3.c", "udivti3.c",
    "umoddi3.c", "umodsi3.c", "umodti3.c",
    "addtf3.c", "comparetf2.c", "divtc3.c", "divtf3.c",
    "extenddftf2.c", "extendhftf2.c", "extendsftf2.c",
    "fixtfdi.c", "fixtfsi.c", "fixtfti.c",
    "fixunstfdi.c", "fixunstfsi.c", "fixunstfti.c",
    "floatditf.c", "floatsitf.c", "floattitf.c",
    "floatunditf.c", "floatunsitf.c", "floatuntitf.c",
    "multc3.c", "multf3.c", "powitf2.c", "subtf3.c",
    "trunctfdf2.c", "trunctfhf2.c", "trunctfsf2.c",
    # __atomic_*_16 and the generic-size __atomic_* calls. Wasm atomics stop at 8 bytes, so the
    # compiler calls these for a 16-byte _Atomic (__int128, long double); they serialize
    # through a table of spinlocks hashed by address. The table is hidden, one per linked
    # module, as in upstream compiler-rt.
    "atomic.c",
]

RE_USER = re.compile(r"([\s(])(?:__user|__force|__iomem)(?=\s)")
RE_ATTR_CONST = re.compile(r"__attribute_const__(?=\s|$)")
RE_COMPILER_INC = re.compile(r"^#include <linux/compiler(?:|_types)\.h>.*$", re.MULTILINE)
RE_PACKED = re.compile(r"(^|[^a-zA-Z0-9])__packed([^a-zA-Z0-9_]|$)", re.MULTILINE)
RE_KW = re.compile(r"(^|[\s(])(inline|asm|volatile)(?=[\s(]|$)", re.MULTILINE)
RE_UAPI_GUARD = re.compile(r"^#(ifndef|define|endif\s*/\*)\s*_UAPI", re.MULTILINE)


def strip_kernel_blocks(text: str) -> str:
    out: list[str] = []
    stack: list[tuple[bool, bool]] = []
    if_re = re.compile(r"^\s*#\s*(ifdef|ifndef|if|elif|else|endif)\b(.*)$")
    for line in text.splitlines(keepends=True):
        m = if_re.match(line)
        if m:
            directive, rest = m.group(1), m.group(2).strip()
            rest_clean = re.sub(r"//.*$", "", re.sub(r"/\*.*?\*/", "", rest)).strip()
            parent_keep = all(k for _, k in stack)
            if directive == "ifdef":
                if rest_clean == "__KERNEL__":
                    stack.append((True, False))
                    continue
                if rest_clean == "__EXPORTED_HEADERS__":
                    stack.append((True, parent_keep))
                    continue
                stack.append((False, parent_keep))
            elif directive == "ifndef":
                if rest_clean == "__KERNEL__":
                    stack.append((True, parent_keep))
                    continue
                if rest_clean == "__EXPORTED_HEADERS__":
                    stack.append((True, False))
                    continue
                stack.append((False, parent_keep))
            elif directive == "if":
                if rest_clean in (
                    "defined(__KERNEL__)",
                    "defined (__KERNEL__)",
                    "!defined(__EXPORTED_HEADERS__)",
                    "!defined (__EXPORTED_HEADERS__)",
                ):
                    stack.append((True, False))
                    continue
                if rest_clean in (
                    "!defined(__KERNEL__)",
                    "!defined (__KERNEL__)",
                    "defined(__EXPORTED_HEADERS__)",
                    "defined (__EXPORTED_HEADERS__)",
                ):
                    stack.append((True, parent_keep))
                    continue
                stack.append((False, parent_keep))
            elif directive == "else":
                if stack and stack[-1][0]:
                    _, prev_keep = stack[-1]
                    parent_outer = all(k for _, k in stack[:-1])
                    stack[-1] = (True, parent_outer and not prev_keep)
                    continue
            elif directive == "elif":
                if stack and stack[-1][0]:
                    stack[-1] = (False, parent_keep)
                    if parent_keep:
                        out.append(f"#if {rest}\n")
                    continue
            elif directive == "endif":
                if stack:
                    was_kernel, _ = stack.pop()
                    if was_kernel:
                        continue
        if all(k for _, k in stack):
            out.append(line)
    return "".join(out)


def sanitize_header(src: pathlib.Path) -> str:
    text = src.read_text(encoding="utf-8", errors="replace")
    text = RE_COMPILER_INC.sub("", text)
    text = RE_USER.sub(r"\1", text)
    text = RE_ATTR_CONST.sub("", text)
    text = RE_PACKED.sub(r"\1__attribute__((packed))\2", text)
    text = RE_KW.sub(r"\1__\2__", text)
    text = RE_UAPI_GUARD.sub(r"#\1 ", text)
    return strip_kernel_blocks(text)


def install_uapi_headers(linux_src: pathlib.Path, dest_inc: pathlib.Path) -> None:
    dest_inc.mkdir(parents=True, exist_ok=True)
    count = 0
    for src_root, dst_root in [
        (linux_src / "include/uapi", dest_inc),
        (linux_src / "arch/arm64/include/uapi/asm", dest_inc / "asm"),
    ]:
        for src in sorted(src_root.rglob("*.h")):
            dst = dst_root / src.relative_to(src_root)
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_text(sanitize_header(src), encoding="utf-8")
            count += 1

    asm_dir = dest_inc / "asm"
    asm_dir.mkdir(parents=True, exist_ok=True)
    for generic_hdr in sorted((dest_inc / "asm-generic").glob("*.h")):
        target = asm_dir / generic_hdr.name
        if not target.exists():
            target.write_text(f"#include <asm-generic/{generic_hdr.name}>\n", encoding="utf-8")
            count += 1

    version_h = dest_inc / "linux/version.h"
    version_h.parent.mkdir(parents=True, exist_ok=True)
    version_h.write_text(
        "#define LINUX_VERSION_CODE 396288\n"
        "#define KERNEL_VERSION(a,b,c) (((a) << 16) + ((b) << 8) + ((c) > 255 ? 255 : (c)))\n"
        "#define LINUX_VERSION_MAJOR 6\n"
        "#define LINUX_VERSION_PATCHLEVEL 12\n"
        "#define LINUX_VERSION_SUBLEVEL 0\n",
        encoding="utf-8",
    )
    compiler_h = dest_inc / "linux/compiler.h"
    compiler_h.write_text(
        "#ifndef _LINUX_COMPILER_H\n"
        "#define _LINUX_COMPILER_H\n"
        "#define __user\n"
        "#define __force\n"
        "#define __iomem\n"
        "#define __rcu\n"
        "#endif\n",
        encoding="utf-8",
    )
    print(f"Installed {count + 2} sanitized Linux 6.12 UAPI headers -> {dest_inc}", flush=True)


def install_asm_unistd(dest_inc: pathlib.Path) -> None:
    """Write <asm/unistd_64.h>, which arm64's <asm/unistd.h> includes.

    Linux generates that header from a syscall table when the kernel is built,
    so the UAPI sources do not have it. The numbers are wasmos's: the `__NR_`
    lines of musl's <bits/syscall.h>, without its `SYS_` names, as in Linux."""
    bits = (dest_inc / "bits/syscall.h").read_text(encoding="utf-8")
    lines = [line for line in bits.splitlines() if line.startswith("#define __NR_")]
    if not lines:
        raise RuntimeError(f"no __NR_ numbers in {dest_inc / 'bits/syscall.h'}")
    out = dest_inc / "asm/unistd_64.h"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(
        "/* wasmos syscall numbers (wasm64-submilli-linux-musl), as in <bits/syscall.h>. */\n"
        "#ifndef _ASM_UNISTD_64_H\n"
        "#define _ASM_UNISTD_64_H\n"
        + "\n".join(lines)
        + "\n#endif\n",
        encoding="utf-8",
    )
    print(f"Installed {len(lines)} syscall numbers -> {out}", flush=True)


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


def fetch_abi_sources(repo: str, ref: str, dst: pathlib.Path, *, is_tag: bool = False) -> pathlib.Path:
    gen = dst / "crates/abi/syscalls/generate.py"
    marker = dst / ".abi-ref"
    expected_marker = f"{'tag' if is_tag else 'rev'}:{ref}"
    if gen.is_file() and marker.is_file() and marker.read_text(encoding="utf-8").strip() == expected_marker:
        print(f"Reusing existing ABI checkout at {dst} ({expected_marker})", flush=True)
        return dst
    if dst.exists():
        shutil.rmtree(dst)
    dst.mkdir(parents=True, exist_ok=True)
    common.run(["git", "init"], cwd=dst)
    common.run(["git", "remote", "add", "origin", repo], cwd=dst)
    common.run(["git", "sparse-checkout", "init", "--cone"], cwd=dst)
    common.run(["git", "sparse-checkout", "set", "crates/abi"], cwd=dst)
    fetch_ref = f"refs/tags/{ref}" if is_tag else ref
    common.run(["git", "fetch", "--depth", "1", "origin", fetch_ref], cwd=dst)
    common.run(["git", "checkout", "--detach", "FETCH_HEAD"], cwd=dst)
    if not gen.is_file():
        raise RuntimeError(f"Expected ABI generator not found at {gen}")
    marker.write_text(expected_marker + "\n", encoding="utf-8")
    return dst


def apply_musl_port(musl_src: pathlib.Path, abi_root: pathlib.Path) -> None:
    dst_arch = musl_src / "arch/wasm64"
    dst_bits = dst_arch / "bits"
    dst_bits.mkdir(parents=True, exist_ok=True)
    for bit_file in sorted((musl_src / "arch/aarch64/bits").glob("*")):
        if bit_file.is_file():
            shutil.copy2(bit_file, dst_bits / bit_file.name)

    abi_syscall_in = abi_root / "crates/abi/syscalls/syscall.h.in"
    abi_generate = abi_root / "crates/abi/syscalls/generate.py"
    shutil.copy2(abi_syscall_in, dst_bits / "syscall.h.in")
    common.run([
        sys.executable,
        str(abi_generate),
        "--only-c",
        "--input",
        str(abi_syscall_in),
        "--c-out",
        str(dst_bits / "linux_syscalls.h"),
    ])

    copy_tree(TOOL_DIR / "musl-arch/wasm64", dst_arch)
    copy_tree(TOOL_DIR / "musl-arch/overrides", musl_src)

    patch_once(
        musl_src / "configure",
        "wasm64*) ARCH=wasm64 ;;",
        "s390x*) ARCH=s390x ;;",
        "s390x*) ARCH=s390x ;;\nwasm64*) ARCH=wasm64 ;;",
    )
    patch_once(
        musl_src / "include/limits.h",
        "#define PTHREAD_KEYS_MAX 1024",
        "#define PTHREAD_KEYS_MAX 128",
        "#define PTHREAD_KEYS_MAX 1024",
    )
    patch_once(
        musl_src / "include/setjmp.h",
        "__sigsetjmp_save",
        "#define setjmp setjmp",
        "#define setjmp setjmp\n"
        "#ifdef __wasm__\n"
        "#define _setjmp setjmp\n"
        "#define _longjmp longjmp\n"
        "#if defined(_POSIX_SOURCE) || defined(_POSIX_C_SOURCE) \\\n"
        " || defined(_XOPEN_SOURCE) || defined(_GNU_SOURCE) || defined(_BSD_SOURCE)\n"
        "int __sigsetjmp_save(sigjmp_buf, int);\n"
        "#define sigsetjmp(buf, save) (__sigsetjmp_save((buf), (save)), setjmp(buf))\n"
        "#endif\n"
        "#endif",
    )
    # syscall() is variadic, and a variadic `int` takes 4 bytes in the Wasm C
    # ABI's argument buffer, while syscall() reads every argument as a `long`.
    # A call such as syscall(SYS_futex, addr, FUTEX_WAIT, val, ts) would pass
    # the kernel shifted, partly garbage arguments. Make every call convert its
    # arguments to `long` first: a macro in C, an overload in C++ (so members
    # named `syscall` keep working). musl's own internal macro replaces it.
    patch_once(
        musl_src / "include/unistd.h",
        "__wasm_syscall_arg",
        "long syscall(long, ...);\n",
        "long syscall(long, ...);\n"
        "#ifdef __wasm__\n"
        "#ifdef __cplusplus\n"
        "extern \"C++\" {\n"
        "template <typename... __wasm_syscall_args>\n"
        "inline long syscall(long __n, __wasm_syscall_args... __a)\n"
        "{\n"
        "\tstatic_assert(sizeof...(__a) <= 6, \"syscall() takes at most six arguments\");\n"
        "\tlong (*__f)(long, ...) = ::syscall;\n"
        "\treturn __f(__n, (long)(__a)...);\n"
        "}\n"
        "}\n"
        "#elif !defined(syscall)\n"
        "#define __wasm_syscall_arg(x) ((long)(x))\n"
        "#define __wasm_syscall_pick(a,b,c,d,e,f,g,n,...) n\n"
        "#define __wasm_syscall_cat2(a,b) a##b\n"
        "#define __wasm_syscall_cat(a,b) __wasm_syscall_cat2(a,b)\n"
        "#define __wasm_syscall1(n) (syscall)(__wasm_syscall_arg(n))\n"
        "#define __wasm_syscall2(n,a) (syscall)(__wasm_syscall_arg(n),__wasm_syscall_arg(a))\n"
        "#define __wasm_syscall3(n,a,b) (syscall)(__wasm_syscall_arg(n),__wasm_syscall_arg(a),"
        "__wasm_syscall_arg(b))\n"
        "#define __wasm_syscall4(n,a,b,c) (syscall)(__wasm_syscall_arg(n),__wasm_syscall_arg(a),"
        "__wasm_syscall_arg(b),__wasm_syscall_arg(c))\n"
        "#define __wasm_syscall5(n,a,b,c,d) (syscall)(__wasm_syscall_arg(n),__wasm_syscall_arg(a),"
        "__wasm_syscall_arg(b),__wasm_syscall_arg(c),__wasm_syscall_arg(d))\n"
        "#define __wasm_syscall6(n,a,b,c,d,e) (syscall)(__wasm_syscall_arg(n),__wasm_syscall_arg(a),"
        "__wasm_syscall_arg(b),__wasm_syscall_arg(c),__wasm_syscall_arg(d),__wasm_syscall_arg(e))\n"
        "#define __wasm_syscall7(n,a,b,c,d,e,f) (syscall)(__wasm_syscall_arg(n),__wasm_syscall_arg(a),"
        "__wasm_syscall_arg(b),__wasm_syscall_arg(c),__wasm_syscall_arg(d),__wasm_syscall_arg(e),"
        "__wasm_syscall_arg(f))\n"
        "#define syscall(...) __wasm_syscall_cat(__wasm_syscall, "
        "__wasm_syscall_pick(__VA_ARGS__,7,6,5,4,3,2,1,))(__VA_ARGS__)\n"
        "#endif\n"
        "#endif\n",
    )
    patch_once(
        musl_src / "src/internal/syscall.h",
        "#undef syscall\n#define syscall(...)",
        "#define syscall(...) __syscall_ret(__syscall(__VA_ARGS__))",
        "#undef syscall\n#define syscall(...) __syscall_ret(__syscall(__VA_ARGS__))",
    )
    patch_once(
        musl_src / "src/internal/syscall.h",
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


def fetch_compiler_rt_sources(repo: str, tag: str, dst: pathlib.Path) -> pathlib.Path:
    builtins = dst / "compiler-rt/lib/builtins"
    if builtins.is_dir():
        return builtins
    dst.parent.mkdir(parents=True, exist_ok=True)
    common.run([
        "git", "clone", "--depth", "1", "--filter=blob:none", "--sparse",
        "--branch", tag, repo, str(dst),
    ])
    common.run(["git", "sparse-checkout", "set", "compiler-rt/lib/builtins"], cwd=dst)
    return builtins


def patch_compiler_rt(builtins_dir: pathlib.Path) -> None:
    """Make compiler-rt's signatures match the calls the compiler emits on wasm64.

    wasm-ld checks signatures and replaces every call whose signature differs from the
    definition's with a stub that traps. compiler-rt has two such differences on wasm64,
    where `long` is 64 bits; on wasm32 `long` and `int` are the same size, so upstream never
    sees them."""
    # The comparisons (__eqtf2, __lttf2, __unordtf2, ...) return `long`, but the WebAssembly
    # backend declares them as returning i32. Every long double comparison trapped.
    patch_once(
        builtins_dir / "fp_compare_impl.inc",
        "defined(__arm64ec__) || defined(__wasm__)",
        "#if defined(__aarch64__) || defined(__arm64ec__)\n",
        "#if defined(__aarch64__) || defined(__arm64ec__) || defined(__wasm__)\n",
    )

    # atomic.c declares the size of the generic __atomic_* calls `int`; the compiler passes a
    # size_t.
    atomic_c = builtins_dir / "atomic.c"
    text = atomic_c.read_text(encoding="utf-8")
    for fn in (
        "__atomic_load_c",
        "__atomic_store_c",
        "__atomic_compare_exchange_c",
        "__atomic_exchange_c",
    ):
        text = text.replace(f"{fn}(int size,", f"{fn}(size_t size,")
    if "(int size," in text:
        raise RuntimeError(f"{atomic_c}: a generic __atomic_* function still takes an int size")
    atomic_c.write_text(text, encoding="utf-8")


def build_compiler_rt(
    builtins_dir: pathlib.Path,
    tc_prefix: pathlib.Path,
    sysroot: pathlib.Path,
    build_dir: pathlib.Path,
    jobs: int,
) -> pathlib.Path:
    clang = tc_prefix / "llvm/bin/clang"
    llvm_ar = tc_prefix / "llvm/bin/llvm-ar"
    llvm_ranlib = tc_prefix / "llvm/bin/llvm-ranlib"

    if build_dir.exists():
        shutil.rmtree(build_dir)
    build_dir.mkdir(parents=True, exist_ok=True)

    def compile_one(src_name: str) -> pathlib.Path:
        src = builtins_dir / src_name
        obj = build_dir / f"{src.stem}.o"
        subprocess.run(
            [
                str(clang),
                f"--target={TRIPLE}",
                f"--sysroot={sysroot}",
                "-O2",
                "-fPIC",
                "-std=c11",
                "-fno-builtin",
                "-fvisibility=hidden",
                "-fomit-frame-pointer",
                "-mno-exception-handling",
                "-DVISIBILITY_HIDDEN",
                f"-I{builtins_dir}",
                "-c",
                str(src),
                "-o",
                str(obj),
            ],
            check=True,
        )
        return obj

    with ThreadPoolExecutor(max_workers=jobs) as pool:
        objs = list(pool.map(compile_one, COMPILER_RT_SOURCES))

    archive = build_dir / "libclang_rt.builtins-wasm64.a"
    common.run([str(llvm_ar), "rcs", str(archive), *(str(o) for o in objs)])
    common.run([str(llvm_ranlib), str(archive)])

    for dst in (
        sysroot / "lib/libclang_rt.builtins.a",
        sysroot / "lib/libclang_rt.builtins-wasm64.a",
    ):
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(archive, dst)
    print(f"Built compiler-rt ({len(objs)} objects)", flush=True)
    return sysroot / "lib/libclang_rt.builtins-wasm64.a"


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist-dir", type=pathlib.Path, default=REPO_ROOT / "dist")
    parser.add_argument("--deps-dir", type=pathlib.Path, default=None)
    parser.add_argument("--work-dir", type=pathlib.Path, default=REPO_ROOT / "build/musl")
    parser.add_argument("--abi-dir", type=pathlib.Path, default=None, help="Local wasmos repo checkout containing crates/abi (defaults to fetching abi_repo@abi_rev)")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
    hid = common.host_id()
    work = args.work_dir.resolve()
    sources = work / "sources"
    tc_prefix = work / "tc-host"
    if tc_prefix.exists():
        shutil.rmtree(tc_prefix)
    tc_prefix.mkdir(parents=True, exist_ok=True)

    # Pull pinned llvm + postlink for the current host
    for dep in cfg.get("deps", []):
        dep_cfg = common.load_tool_toml(REPO_ROOT / str(dep))
        dep_tag = common.release_tag(dep_cfg)
        common.fetch_tool_artifact(
            dep_tag,
            f"{dep_tag}-{hid}.tar.zst",
            tc_prefix,
            local_dir=args.deps_dir,
        )
    # Place wasmos-postlink beside clang so Clang finds it via GetProgramPath
    postlink_src = tc_prefix / "bin/wasmos-postlink"
    postlink_dst = tc_prefix / "llvm/bin/wasmos-postlink"
    if postlink_src.is_file():
        shutil.copy2(postlink_src, postlink_dst)
        postlink_dst.chmod(0o755)

    stage = work / "stage-wasm64"
    if stage.exists():
        shutil.rmtree(stage)
    sysroot = tc_prefix / "sysroot"
    if sysroot.exists():
        shutil.rmtree(sysroot)
    sysroot.mkdir(parents=True, exist_ok=True)

    # 1. Linux 6.12 UAPI headers
    linux_src = sources / "linux"
    common.git_clone_tag(str(cfg["linux_repo"]), str(cfg["linux_tag"]), linux_src)
    install_uapi_headers(linux_src, sysroot / "include")

    # 2. Fetch canonical ABI source (prefer `abi_tag`, fall back to `abi_rev`) and build musl 1.2.5
    abi_tag = str(cfg.get("abi_tag", "")).strip()
    abi_rev = str(cfg.get("abi_rev", "")).strip()
    if args.abi_dir is not None:
        abi_root = args.abi_dir.resolve()
    elif abi_tag:
        abi_root = fetch_abi_sources(str(cfg["abi_repo"]), abi_tag, sources / "wasmos-abi", is_tag=True)
    elif abi_rev:
        abi_root = fetch_abi_sources(str(cfg["abi_repo"]), abi_rev, sources / "wasmos-abi", is_tag=False)
    else:
        raise SystemExit("musl/1.2.5/tool.toml must set `abi_tag` or `abi_rev`")
    musl_src = sources / "musl"
    common.git_clone_tag(str(cfg["musl_repo"]), str(cfg["musl_tag"]), musl_src)
    apply_musl_port(musl_src, abi_root)

    musl_build = work / "build-musl"
    if musl_build.exists():
        shutil.rmtree(musl_build)
    musl_build.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env["PATH"] = f"{tc_prefix / 'bin'}:{env.get('PATH', '')}"
    env["CC"] = str(tc_prefix / f"bin/{TRIPLE}-clang")
    env["AR"] = str(tc_prefix / f"bin/{TRIPLE}-ar")
    env["RANLIB"] = str(tc_prefix / f"bin/{TRIPLE}-ranlib")
    common.run(
        [
            "sh",
            str(musl_src / "configure"),
            f"--target={TRIPLE}",
            f"--prefix={sysroot}",
            f"--syslibdir={sysroot / 'lib'}",
            "--enable-shared",
            "--disable-wrapper",
        ],
        cwd=musl_build,
        env=env,
    )
    common.run(["make", "install-headers"], cwd=musl_build, env=env)
    install_asm_unistd(sysroot / "include")

    # 3. compiler-rt builtins
    builtins_dir = fetch_compiler_rt_sources(
        str(cfg["llvm_repo"]), str(cfg["llvm_tag"]), sources / "llvm-compiler-rt"
    )
    patch_compiler_rt(builtins_dir)
    builtins_a = build_compiler_rt(
        builtins_dir, tc_prefix, sysroot, work / "build-compiler-rt", args.jobs
    )

    common.run(["make", f"-j{args.jobs}", f"LIBCC={builtins_a}"], cwd=musl_build, env=env)
    common.run(["make", "install", f"LIBCC={builtins_a}"], cwd=musl_build, env=env)

    # Replace musl's absolute host-path symlink with a portable relative symlink
    ld_musl = sysroot / "lib/ld-musl-wasm64.so.1"
    if ld_musl.is_symlink() or ld_musl.exists():
        ld_musl.unlink()
    os.symlink("libc.so", ld_musl)

    # Stage sysroot/ + CMake toolchain file + metadata
    shutil.copytree(sysroot, stage / "sysroot", symlinks=True)
    cmake_src = REPO_ROOT / "share/cmake/wasm64-submilli-linux-musl.cmake"
    if cmake_src.is_file():
        cmake_dst = stage / "share/cmake/wasm64-submilli-linux-musl.cmake"
        cmake_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(cmake_src, cmake_dst)
    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "abi": common.abi_major(cfg),
        "rev": common.tool_rev(cfg),
        "linux_tag": cfg["linux_tag"],
        "abi_tag": abi_tag,
        "abi_rev": abi_rev,
        "triple": TRIPLE,
    }
    (stage / "musl.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    out_archive = args.dist_dir.resolve() / f"{tag}-wasm64.tar.zst"
    common.pack_tar_zst(stage, out_archive)


if __name__ == "__main__":
    main()
