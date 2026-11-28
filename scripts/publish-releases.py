#!/usr/bin/env python3
"""Publish built toolchain archives to GitHub Releases (with stamped installers) and GHCR OCI."""

from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402
import oci  # noqa: E402


def resolve_quartet() -> dict[str, str]:
    """Resolve the latest compatible quartet (anchored on the highest rustc version's deps)."""
    latest: dict[str, str] = {}
    for kind in ("postlink", "llvm", "musl", "rustc"):
        dirs = sorted((REPO_ROOT / kind).glob("*/tool.toml"))
        if dirs:
            cfg = common.load_tool_toml(dirs[-1].parent)
            latest[kind] = common.release_tag(cfg)
    rustc_dirs = sorted((REPO_ROOT / "rustc").glob("*/tool.toml"))
    if rustc_dirs:
        rcfg = common.load_tool_toml(rustc_dirs[-1].parent)
        latest["rustc"] = common.release_tag(rcfg)
        for dep in rcfg.get("deps", []):
            dcfg = common.load_tool_toml(REPO_ROOT / str(dep))
            latest[str(dcfg["name"])] = common.release_tag(dcfg)
    return latest


def stamp_installers(quartet: dict[str, str], out_dir: pathlib.Path) -> list[pathlib.Path]:
    sh_text = (REPO_ROOT / "install.sh").read_text(encoding="utf-8")
    ps_text = (REPO_ROOT / "install.ps1").read_text(encoding="utf-8")

    for key, kind in (
        ("POSTLINK_TAG", "postlink"),
        ("LLVM_TAG", "llvm"),
        ("MUSL_TAG", "musl"),
        ("RUSTC_TAG", "rustc"),
    ):
        tag_val = quartet[kind]
        sh_text, n = re.subn(
            rf'^{key}="\$\{{WASMOS_{key}:-[^}}]+\}}"',
            f'{key}="${{WASMOS_{key}:-{tag_val}}}"',
            sh_text,
            flags=re.MULTILINE,
        )
        if n != 1:
            raise SystemExit(f"Failed to stamp {key} in install.sh (matched {n})")

    for var, env_key, kind in (
        ("PostlinkTag", "WASMOS_POSTLINK_TAG", "postlink"),
        ("LlvmTag", "WASMOS_LLVM_TAG", "llvm"),
        ("MuslTag", "WASMOS_MUSL_TAG", "musl"),
        ("RustcTag", "WASMOS_RUSTC_TAG", "rustc"),
    ):
        tag_val = quartet[kind]
        ps_text, n = re.subn(
            rf'(\${var}\s*=\s*if\s*\(\$env:{env_key}\)\s*\{{\s*\$env:{env_key}\s*\}}\s*else\s*\{{\s*")[^"]+("\s*\}})',
            rf'\g<1>{tag_val}\g<2>',
            ps_text,
        )
        if n != 1:
            raise SystemExit(f"Failed to stamp {var} in install.ps1 (matched {n})")

    out_sh = out_dir / "install.sh"
    out_ps = out_dir / "install.ps1"
    out_sh.write_text(sh_text, encoding="utf-8")
    out_sh.chmod(0o755)
    out_ps.write_text(ps_text, encoding="utf-8")
    return [out_sh, out_ps]


def main() -> None:
    releases = json.loads(os.environ["RELEASES_JSON"])
    job_results = {
        "postlink": os.environ.get("RES_POSTLINK", ""),
        "llvm": os.environ.get("RES_LLVM", ""),
        "musl": os.environ.get("RES_MUSL", ""),
        "rustc": os.environ.get("RES_RUSTC", ""),
    }
    dist = pathlib.Path("all-dist")
    org = os.environ["WASMOS_OCI_ORG"]

    quartet = resolve_quartet()
    installer_assets = stamp_installers(quartet, dist)

    for rel in releases:
        name = rel["name"]
        tag = rel["tag"]
        desc = rel["description"]
        if job_results.get(name) != "success":
            print(f"Skipping {tag} because job '{name}' result was '{job_results.get(name)}'", flush=True)
            continue

        files = sorted(dist.glob(f"{tag}-*.tar.zst"))
        if name == "llvm":
            dev_prefix = tag.replace("llvm-", "llvm-dev-", 1)
            files.extend(sorted(dist.glob(f"{dev_prefix}-*.tar.zst")))
        if not files:
            print(f"No artifacts found for {tag}, skipping", flush=True)
            continue

        sums_file = dist / f"{tag}-SHA256SUMS.txt"
        lines = []
        for f in files:
            h = hashlib.sha256(f.read_bytes()).hexdigest()
            lines.append(f"{h}  {f.name}")
        sums_file.write_text("\n".join(lines) + "\n", encoding="utf-8")

        release_assets = [*files, sums_file, *installer_assets]

        exists = subprocess.run(
            ["gh", "release", "view", tag],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if exists.returncode != 0:
            subprocess.run(
                [
                    "gh", "release", "create", tag,
                    "--title", tag,
                    "--notes", desc,
                    *(str(f) for f in release_assets),
                ],
                check=True,
            )
        else:
            subprocess.run(
                ["gh", "release", "upload", tag, "--clobber", *(str(f) for f in release_assets)],
                check=True,
            )

        for f in files:
            stem = f.name[: -len(".tar.zst")]
            suffix = stem.split(f"{tag}-", 1)[-1] if stem.startswith(f"{tag}-") else stem
            repo_name = f"{org}/toolchain-{name}"
            if stem.startswith("llvm-dev-"):
                repo_name = f"{org}/toolchain-llvm-dev"
                suffix = stem.split(f"{tag.replace('llvm-', 'llvm-dev-', 1)}-", 1)[-1]
            os_name, arch = ("linux", "wasm64") if suffix == "wasm64" else suffix.split("-", 1)
            oci_tag = f"{tag}-{suffix}"
            oci.push_oci_archive(
                repo_name,
                [oci_tag, f"latest-{suffix}"],
                f,
                arch=arch,
                os_name=os_name,
                annotations={
                    "org.opencontainers.image.version": tag,
                    "org.opencontainers.image.description": desc,
                },
            )


if __name__ == "__main__":
    main()
