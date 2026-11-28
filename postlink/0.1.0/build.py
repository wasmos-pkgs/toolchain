#!/usr/bin/env python3
"""Build `wasmos-postlink` for the current host and pack `postlink-<ver>-<host>.tar.zst`."""

from __future__ import annotations

import argparse
import json
import pathlib
import shutil
import sys

TOOL_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist-dir", type=pathlib.Path, default=REPO_ROOT / "dist")
    parser.add_argument("--work-dir", type=pathlib.Path, default=REPO_ROOT / "build/postlink")
    args = parser.parse_args()

    cfg = common.load_tool_toml(TOOL_DIR)
    tag = common.release_tag(cfg)
    hid = common.host_id()
    sfx = common.exe_suffix()

    src_dir = TOOL_DIR / "src"
    target_dir = args.work_dir.resolve() / "target"
    target_dir.mkdir(parents=True, exist_ok=True)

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

    stage = args.work_dir.resolve() / f"stage-{hid}"
    if stage.exists():
        shutil.rmtree(stage)
    out_bin = stage / "bin" / f"wasmos-postlink{sfx}"
    out_bin.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(built, out_bin)
    if not common.is_windows():
        out_bin.chmod(0o755)

    meta = {
        "name": cfg["name"],
        "tag": tag,
        "upstream_version": cfg["upstream_version"],
        "submilli_version": cfg["submilli_version"],
        "host": hid,
    }
    (stage / "postlink.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    out_archive = args.dist_dir.resolve() / f"{tag}-{hid}.tar.zst"
    common.pack_tar_zst(stage, out_archive)


if __name__ == "__main__":
    main()
