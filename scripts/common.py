#!/usr/bin/env python3
"""Shared cross-platform helpers for wasmos-pkgs/toolchain build scripts."""

from __future__ import annotations

import hashlib
import os
import pathlib
import platform
import shutil
import subprocess
import sys
import tarfile
import urllib.request

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import toml_loader as tomllib  # noqa: E402

TRIPLE = "wasm64-submilli-linux-musl"
DEFAULT_REPO = os.environ.get("WASMOS_TOOLCHAIN_REPO", "wasmos-pkgs/toolchain")


def host_id() -> str:
    sys_name = platform.system().lower()
    mach = platform.machine().lower()
    os_part = {
        "linux": "linux",
        "darwin": "darwin",
        "windows": "windows",
    }.get(sys_name, sys_name)
    arch_part = {
        "x86_64": "amd64",
        "amd64": "amd64",
        "aarch64": "arm64",
        "arm64": "arm64",
    }.get(mach, mach)
    return f"{os_part}-{arch_part}"


def host_rust_triple(hid: str | None = None) -> str:
    hid = hid or host_id()
    mapping = {
        "linux-amd64": "x86_64-unknown-linux-gnu",
        "linux-arm64": "aarch64-unknown-linux-gnu",
        "darwin-arm64": "aarch64-apple-darwin",
        "windows-amd64": "x86_64-pc-windows-msvc",
    }
    if hid not in mapping:
        raise SystemExit(f"Unsupported host id: {hid}")
    return mapping[hid]


def is_windows() -> bool:
    return platform.system().lower() == "windows"


def exe_suffix() -> str:
    return ".exe" if is_windows() else ""


def abi_major(tool_cfg: dict[str, object]) -> int:
    val = int(tool_cfg["abi"])
    if val < 1:
        raise SystemExit(f"Invalid abi={val} in tool.toml (must be >= 1)")
    return val


def tool_rev(tool_cfg: dict[str, object]) -> int:
    val = int(tool_cfg.get("rev", 0))
    if val < 0:
        raise SystemExit(f"Invalid rev={val} in tool.toml (must be >= 0)")
    return val


def release_tag(tool_cfg: dict[str, object]) -> str:
    name = str(tool_cfg["name"])
    up = str(tool_cfg["upstream_version"])
    abi = abi_major(tool_cfg)
    rev = tool_rev(tool_cfg)
    return f"{name}-{up}-abi{abi}-r{rev}"


def dev_release_tag(tool_cfg: dict[str, object]) -> str:
    name = str(tool_cfg["name"])
    return release_tag(tool_cfg).replace(f"{name}-", f"{name}-dev-", 1)


def load_tool_toml(tool_dir: pathlib.Path) -> dict[str, object]:
    data = tomllib.loads((tool_dir / "tool.toml").read_text(encoding="utf-8"))
    return data["tool"]


def run(
    cmd: list[str],
    cwd: pathlib.Path | None = None,
    env: dict[str, str] | None = None,
) -> None:
    print(f"+ {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, cwd=cwd, env=env, check=True)


def git_clone_tag(repo: str, tag: str, dst: pathlib.Path) -> None:
    if dst.exists():
        print(f"Reusing existing checkout at {dst}", flush=True)
        return
    dst.parent.mkdir(parents=True, exist_ok=True)
    run(["git", "clone", "--depth", "1", "--branch", tag, repo, str(dst)])


def apply_patch_idempotent(repo_dir: pathlib.Path, patch_file: pathlib.Path) -> None:
    check = subprocess.run(
        ["git", "apply", "--reverse", "--check", str(patch_file)],
        cwd=repo_dir,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if check.returncode == 0:
        print(f"Patch already applied: {patch_file.name}", flush=True)
        return
    run(["git", "apply", "--whitespace=nowarn", str(patch_file)], cwd=repo_dir)


def pack_tar_zst(src_dir: pathlib.Path, out_file: pathlib.Path) -> None:
    out_file.parent.mkdir(parents=True, exist_ok=True)
    zstd = shutil.which("zstd")
    if not zstd:
        raise SystemExit("Missing `zstd` binary on PATH")
    tmp_tar = out_file.with_suffix("")  # .tar
    if tmp_tar.exists():
        tmp_tar.unlink()
    with tarfile.open(tmp_tar, mode="w") as tf:
        for item in sorted(src_dir.rglob("*")):
            arcname = item.relative_to(src_dir).as_posix()
            tf.add(item, arcname=arcname, recursive=False)
    try:
        run([zstd, "-T0", "-19", "-f", str(tmp_tar), "-o", str(out_file)])
    finally:
        tmp_tar.unlink(missing_ok=True)
    print(f"Packed {out_file} ({out_file.stat().st_size} bytes)", flush=True)


def extract_tar_zst(archive: pathlib.Path, dest_dir: pathlib.Path) -> None:
    dest_dir.mkdir(parents=True, exist_ok=True)
    zstd = shutil.which("zstd")
    if not zstd:
        raise SystemExit("Missing `zstd` binary on PATH")
    proc = subprocess.Popen([zstd, "-dc", str(archive)], stdout=subprocess.PIPE)
    assert proc.stdout is not None
    try:
        with tarfile.open(fileobj=proc.stdout, mode="r|") as tf:
            tf.extractall(dest_dir)
        # Drain trailing tar EOF padding so zstd finishes cleanly instead of
        # hitting EPIPE (exit 70) on Windows when the pipe closes early.
        while proc.stdout.read(65536):
            pass
    finally:
        proc.stdout.close()
        rc = proc.wait()
    if rc != 0:
        raise RuntimeError(f"zstd -dc failed on {archive} (exit {rc})")


def fetch_tool_artifact(
    tag: str,
    asset_name: str,
    dest_dir: pathlib.Path,
    *,
    local_dir: pathlib.Path | None = None,
    repo: str = DEFAULT_REPO,
) -> None:
    if local_dir is not None:
        candidate = local_dir / asset_name
        if candidate.is_file():
            print(f"Extracting local artifact {candidate} -> {dest_dir}", flush=True)
            extract_tar_zst(candidate, dest_dir)
            return

    cache_dir = REPO_ROOT / "build/_downloads"
    cache_dir.mkdir(parents=True, exist_ok=True)
    cached = cache_dir / asset_name
    if not cached.is_file():
        release_tag = os.environ.get("WASMOS_RELEASE_TAG", "").strip()
        candidate_urls: list[str] = []
        if release_tag:
            candidate_urls.append(f"https://github.com/{repo}/releases/download/{release_tag}/{asset_name}")
        candidate_urls.append(f"https://github.com/{repo}/releases/latest/download/{asset_name}")
        candidate_urls.append(f"https://github.com/{repo}/releases/download/{tag}/{asset_name}")
        tok = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN") or ""
        last_err: Exception | None = None
        for url in candidate_urls:
            print(f"Downloading {url}", flush=True)
            req = urllib.request.Request(url)
            if tok:
                req.add_header("Authorization", f"Bearer {tok}")
            try:
                with urllib.request.urlopen(req, timeout=300) as resp, cached.open("wb") as f:
                    shutil.copyfileobj(resp, f)
                last_err = None
                break
            except Exception as exc:
                last_err = exc
                cached.unlink(missing_ok=True)
        if last_err is not None:
            raise last_err
    print(f"Extracting {cached} -> {dest_dir}", flush=True)
    extract_tar_zst(cached, dest_dir)


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
    return h.hexdigest()
