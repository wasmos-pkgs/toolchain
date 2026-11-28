#!/usr/bin/env python3
"""Build `wasmos-postlink` for the current host (or cross-compile for `linux-wasm64`)
and pack `postlink-<ver>-<host>.tar.zst`.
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


def assemble_host_toolchain(
    work: pathlib.Path,
    deps_dir: pathlib.Path | None,
) -> pathlib.Path:
    hid = common.host_id()
    tc_prefix = work / f"tc-{hid}"
    if tc_prefix.exists():
        shutil.rmtree(tc_prefix)
    tc_prefix.mkdir(parents=True, exist_ok=True)

    for kind in ("postlink", "llvm", "musl", "rustc"):
        dirs = sorted((REPO_ROOT / kind).glob("*/tool.toml"))
        if not dirs:
            raise SystemExit(f"Missing {kind}/*/tool.toml")
        dep_cfg = common.load_tool_toml(dirs[-1].parent)
        dep_tag = common.release_tag(dep_cfg)
        suffix = "wasm64" if kind == "musl" else hid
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
    return tc_prefix


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist-dir", type=pathlib.Path, default=REPO_ROOT / "dist")
    parser.add_argument("--work-dir", type=pathlib.Path, default=REPO_ROOT / "build/postlink")
    parser.add_argument("--deps-dir", type=pathlib.Path, default=None)
    parser.add_argument("--toolchain", type=pathlib.Path, default=None)
    parser.add_argument("--target-host", default="", help="Target host id (defaults to current host; supports 'linux-wasm64')")
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
    target_host = args.target_host or common.host_id()
    is_wasm64 = target_host == "linux-wasm64"
    sfx = "" if is_wasm64 else common.exe_suffix()

    work = args.work_dir.resolve()
    src_dir = TOOL_DIR / "src"
    target_dir = work / f"target-{target_host}"
    target_dir.mkdir(parents=True, exist_ok=True)

    if is_wasm64:
        tc_prefix = (
            args.toolchain.resolve()
            if args.toolchain is not None
            else assemble_host_toolchain(work, args.deps_dir)
        )
        rustc_bin = tc_prefix / "rustc/bin/rustc"
        cargo_bin = tc_prefix / "rustc/bin/cargo"
        linker_bin = tc_prefix / f"bin/{TRIPLE}-rust-linker"
        env = os.environ.copy()
        env["PATH"] = f"{tc_prefix / 'bin'}:{tc_prefix / 'rustc/bin'}:{env.get('PATH', '')}"
        env["RUSTC"] = str(rustc_bin)
        env["CARGO_TARGET_WASM64_SUBMILLI_LINUX_MUSL_LINKER"] = str(linker_bin)
        env["CARGO_PROFILE_RELEASE_OPT_LEVEL"] = "s"
        env["CARGO_PROFILE_RELEASE_LTO"] = "thin"
        common.run(
            [
                str(cargo_bin),
                "build",
                "--release",
                "--target",
                TRIPLE,
                "-p",
                "wasmos-postlink",
                "--manifest-path",
                str(src_dir / "Cargo.toml"),
                "--target-dir",
                str(target_dir),
            ],
            env=env,
        )
        built = target_dir / TRIPLE / "release/wasmos-postlink"
    else:
        common.run(
            [
                "cargo",
                "test",
                "-p",
                "wasmos-postlink",
                "--manifest-path",
                str(src_dir / "Cargo.toml"),
                "--target-dir",
                str(target_dir),
            ]
        )
        common.run(
            [
                "cargo",
                "build",
                "--release",
                "-p",
                "wasmos-postlink",
                "--manifest-path",
                str(src_dir / "Cargo.toml"),
                "--target-dir",
                str(target_dir),
            ]
        )
        built = target_dir / "release" / f"wasmos-postlink{sfx}"

    if not built.is_file():
        raise SystemExit(f"Expected binary not found: {built}")

    stage = work / f"stage-{target_host}"
    if stage.exists():
        shutil.rmtree(stage)
    out_bin = stage / "bin" / f"wasmos-postlink{sfx}"
    out_bin.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(built, out_bin)
    if is_wasm64:
        common.run([
            str(tc_prefix / f"bin/{TRIPLE}-strip"),
            "--strip-debug",
            "--keep-section=submilli.target",
            str(out_bin),
        ])
        if out_bin.read_bytes()[:4] != b"\x00asm":
            raise SystemExit(f"Cross-compiled wasmos-postlink is not Wasm: {out_bin}")
    if is_wasm64 or not common.is_windows():
        out_bin.chmod(0o755)

    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "abi": common.abi_major(cfg),
        "rev": common.tool_rev(cfg),
        "host": target_host,
    }
    (stage / "postlink.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    out_archive = args.dist_dir.resolve() / f"{tag}-{target_host}.tar.zst"
    common.pack_tar_zst(stage, out_archive)


if __name__ == "__main__":
    main()
