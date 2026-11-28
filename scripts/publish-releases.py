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


def resolve_quintet() -> dict[str, str]:
    """Resolve the latest compatible tool set (anchored on the highest rustc version + libcxx)."""
    latest: dict[str, str] = {}
    for kind in ("postlink", "llvm", "musl", "libcxx", "rustc"):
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


def stamp_installers(tags: dict[str, str], out_dir: pathlib.Path) -> list[pathlib.Path]:
    sh_text = (REPO_ROOT / "install.sh").read_text(encoding="utf-8")
    ps_text = (REPO_ROOT / "install.ps1").read_text(encoding="utf-8")

    for key, kind in (
        ("POSTLINK_TAG", "postlink"),
        ("LLVM_TAG", "llvm"),
        ("MUSL_TAG", "musl"),
        ("LIBCXX_TAG", "libcxx"),
        ("RUSTC_TAG", "rustc"),
    ):
        tag_val = tags[kind]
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
        ("LibcxxTag", "WASMOS_LIBCXX_TAG", "libcxx"),
        ("RustcTag", "WASMOS_RUSTC_TAG", "rustc"),
    ):
        tag_val = tags[kind]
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


def load_existing_checksums(tag: str, tmp_dir: pathlib.Path) -> dict[str, str]:
    """Fetch existing `<tag>-SHA256SUMS.txt` from GitHub Release so partial-host uploads preserve other hosts."""
    sums_name = f"{tag}-SHA256SUMS.txt"
    dst = tmp_dir / f"existing-{sums_name}"
    if dst.exists():
        dst.unlink()
    res = subprocess.run(
        ["gh", "release", "download", tag, "--pattern", sums_name, "--output", str(dst)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if res.returncode != 0 or not dst.is_file():
        return {}
    mapping: dict[str, str] = {}
    for line in dst.read_text(encoding="utf-8").splitlines():
        parts = line.strip().split()
        if len(parts) >= 2:
            mapping[parts[1]] = parts[0].lower()
    return mapping


def main() -> None:
    releases = json.loads(os.environ["RELEASES_JSON"])
    job_results = {
        "postlink": os.environ.get("RES_POSTLINK", ""),
        "postlink-wasm64": os.environ.get("RES_POSTLINK_WASM64", ""),
        "llvm": os.environ.get("RES_LLVM", ""),
        "llvm-wasm64": os.environ.get("RES_LLVM_WASM64", ""),
        "musl": os.environ.get("RES_MUSL", ""),
        "libcxx": os.environ.get("RES_LIBCXX", ""),
        "rustc": os.environ.get("RES_RUSTC", ""),
        "rustc-wasm64": os.environ.get("RES_RUSTC_WASM64", ""),
    }
    allow_overwrite = os.environ.get("ALLOW_OVERWRITE", "false").lower() == "true"
    dist = pathlib.Path("all-dist")
    org = os.environ["WASMOS_OCI_ORG"]

    tags = resolve_quintet()
    installer_assets = stamp_installers(tags, dist)

    for rel in releases:
        name = rel["name"]
        tag = rel["tag"]
        desc = rel["description"]

        native_ok = job_results.get(name) == "success"
        wasm64_ok = job_results.get(f"{name}-wasm64") == "success"
        if not native_ok and not wasm64_ok:
            print(
                f"Skipping {tag} (native={job_results.get(name)!r}, wasm64={job_results.get(f'{name}-wasm64')!r})",
                flush=True,
            )
            continue

        candidates = sorted(dist.glob(f"{tag}-*.tar.zst"))
        if name == "llvm":
            dev_prefix = tag.replace("llvm-", "llvm-dev-", 1)
            candidates.extend(sorted(dist.glob(f"{dev_prefix}-*.tar.zst")))

        files: list[pathlib.Path] = []
        for f in candidates:
            is_w64 = f.name.endswith("-linux-wasm64.tar.zst")
            if is_w64 and wasm64_ok:
                files.append(f)
            elif (not is_w64) and native_ok:
                files.append(f)

        if not files:
            print(f"No artifacts found for {tag}, skipping", flush=True)
            continue

        exists = subprocess.run(
            ["gh", "release", "view", tag],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        checksums = load_existing_checksums(tag, dist) if exists.returncode == 0 else {}
        collisions = [f.name for f in files if f.name in checksums]
        if collisions and not allow_overwrite:
            raise SystemExit(
                f"Immutable release policy: release '{tag}' already contains assets {collisions}. "
                f"Bump rev (or abi) in {rel['tool']}/tool.toml to publish a new immutable release."
            )
        for f in files:
            checksums[f.name] = hashlib.sha256(f.read_bytes()).hexdigest()

        sums_file = dist / f"{tag}-SHA256SUMS.txt"
        sums_file.write_text(
            "\n".join(f"{checksums[fname]}  {fname}" for fname in sorted(checksums)) + "\n",
            encoding="utf-8",
        )

        release_assets = [*files, sums_file, *installer_assets]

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
            oci_ann = {
                "org.opencontainers.image.version": tag,
                "org.opencontainers.image.description": desc,
            }
            if "abi" in rel:
                oci_ann["org.wasmos.abi"] = str(rel["abi"])
            if "rev" in rel:
                oci_ann["org.wasmos.tool.rev"] = str(rel["rev"])
            if rel.get("abi_tag"):
                oci_ann["org.wasmos.abi.tag"] = str(rel["abi_tag"])
            oci.push_oci_archive(
                repo_name,
                [oci_tag],
                f,
                arch=arch,
                os_name=os_name,
                annotations=oci_ann,
            )


if __name__ == "__main__":
    main()
