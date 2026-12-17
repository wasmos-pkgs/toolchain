#!/usr/bin/env python3
"""Plan selective per-tool, multi-host DAG build matrices for wasmos-pkgs/toolchain CI."""

from __future__ import annotations

import argparse
from collections import defaultdict, deque
import json
import os
import pathlib
import re
import subprocess
import sys

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import common  # noqa: E402

TOOL_KINDS = ("postlink", "llvm", "musl", "libcxx", "rustc", "zig")

NATIVE_HOST_RUNNERS = {
    "linux-amd64": "ubuntu-latest",
    "linux-arm64": "ubuntu-24.04-arm",
    "darwin-arm64": "macos-latest",
    "windows-amd64": "windows-latest",
}

ALL_HOSTS = set(NATIVE_HOST_RUNNERS.keys()) | {"linux-wasm64"}


def discover_tools() -> dict[str, dict[str, object]]:
    tools: dict[str, dict[str, object]] = {}
    for kind in TOOL_KINDS:
        kind_dir = REPO_ROOT / kind
        if not kind_dir.is_dir():
            continue
        for toml_path in sorted(kind_dir.glob("*/tool.toml")):
            tool_id = f"{kind}/{toml_path.parent.name}"
            cfg = common.load_tool_toml(toml_path.parent)
            cfg["_id"] = tool_id
            cfg["_tag"] = common.release_tag(cfg)
            tools[tool_id] = cfg
    return tools


def changed_files(base: str, head: str) -> list[str]:
    if not base or set(base) == {"0"}:
        return ["ALL"]
    out = subprocess.check_output(
        ["git", "diff", "--name-only", f"{base}...{head}"],
        cwd=REPO_ROOT,
        text=True,
    )
    return [line.strip() for line in out.splitlines() if line.strip()]


def commit_message(head: str) -> str:
    return subprocess.check_output(
        ["git", "log", "-1", "--pretty=%B", head],
        cwd=REPO_ROOT,
        text=True,
    )


def expand_dependents(all_tools: dict[str, dict[str, object]], seeds: set[str]) -> set[str]:
    dependents: dict[str, set[str]] = defaultdict(set)
    for tid, cfg in all_tools.items():
        for dep in cfg.get("deps", []):
            dependents[str(dep)].add(tid)

    selected: set[str] = set()
    q = deque(sorted(seeds))
    while q:
        cur = q.popleft()
        if cur in selected:
            continue
        selected.add(cur)
        for nxt in sorted(dependents.get(cur, ())):
            if nxt not in selected:
                q.append(nxt)
    return selected


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default="")
    parser.add_argument("--head", default="HEAD")
    parser.add_argument("--tag", default="", help="Git release tag (e.g. 'release-abi2-r0' or 'llvm-21.1.8-abi2-r0')")
    parser.add_argument("--tools", default="", help="Comma-separated tool IDs (e.g. 'rustc/1.94.1'), 'all', or ''")
    parser.add_argument("--hosts", default="all", help="Comma-separated hosts (incl. 'linux-wasm64') or 'all'")
    parser.add_argument("--expand-deps", action="store_true", default=True)
    parser.add_argument("--no-expand-deps", dest="expand_deps", action="store_false")
    args = parser.parse_args()

    all_tools = discover_tools()
    seeds: set[str] = set()

    if args.tag:
        tag_str = args.tag.strip()
        if tag_str.startswith("release-") or re.match(r"^v?\d+\.\d+", tag_str):
            seeds = set(all_tools.keys())
        else:
            matched = [tid for tid, cfg in all_tools.items() if str(cfg["_tag"]) == tag_str]
            if not matched:
                raise SystemExit(
                    f"Release tag '{tag_str}' does not match any tool.toml tag "
                    f"(available: {sorted(str(c['_tag']) for c in all_tools.values())})"
                )
            seeds.update(matched)
    elif args.tools:
        if args.tools.strip().lower() == "all":
            seeds = set(all_tools.keys())
        else:
            for item in args.tools.split(","):
                t = item.strip()
                if not t:
                    continue
                if t not in all_tools:
                    matches = [k for k in all_tools if k.startswith(f"{t}/")]
                    if len(matches) == 1:
                        t = matches[0]
                    else:
                        raise SystemExit(f"Unknown tool '{t}'. Available: {sorted(all_tools)}")
                seeds.add(t)
    else:
        files = changed_files(args.base, args.head)
        msg = commit_message(args.head).lower()
        if "ALL" in files or "[rebuild all]" in msg or "[rebuild-all]" in msg:
            seeds = set(all_tools.keys())
        else:
            for f in files:
                if f.endswith(".md"):
                    continue
                if f.startswith("scripts/common.py"):
                    seeds = set(all_tools.keys())
                    break
                parts = pathlib.PurePosixPath(f).parts
                if len(parts) >= 2:
                    tid = f"{parts[0]}/{parts[1]}"
                    if tid in all_tools:
                        seeds.add(tid)

    selected = expand_dependents(all_tools, seeds) if args.expand_deps else seeds

    if args.hosts.strip().lower() == "all":
        allowed_hosts = set(ALL_HOSTS)
    else:
        allowed_hosts = {h.strip() for h in args.hosts.split(",") if h.strip()}
        unknown = allowed_hosts - ALL_HOSTS
        if unknown:
            raise SystemExit(f"Unknown hosts: {sorted(unknown)}")

    # Stage-2/3 `linux-wasm64` cross-compiles depend on the Stage-1 sysroot/tools:
    # - `llvm (linux-wasm64)` also rebuilds if `libcxx` or `musl` changed (without rebuilding native `llvm`)
    # - `postlink (linux-wasm64)` also rebuilds if `rustc` or `musl` changed (without rebuilding native `postlink`)
    # - `rustc (linux-wasm64)` also rebuilds if `libcxx`, `musl`, `llvm`, or `rustc` changed
    stage2_selected: set[str] = set(selected)
    if args.expand_deps:
        if any(all_tools[t]["name"] in ("musl", "libcxx", "llvm") for t in selected):
            for tid, cfg in all_tools.items():
                if cfg["name"] == "llvm" and "linux-wasm64" in cfg.get("hosts", []):
                    stage2_selected.add(tid)
        if any(all_tools[t]["name"] in ("musl", "rustc", "postlink") for t in selected):
            for tid, cfg in all_tools.items():
                if cfg["name"] == "postlink" and "linux-wasm64" in cfg.get("hosts", []):
                    stage2_selected.add(tid)
        if any(all_tools[t]["name"] in ("musl", "libcxx", "llvm", "rustc") for t in selected):
            for tid, cfg in all_tools.items():
                if cfg["name"] == "rustc" and "linux-wasm64" in cfg.get("hosts", []):
                    stage2_selected.add(tid)
        if any(all_tools[t]["name"] in ("musl", "libcxx", "llvm", "zig") for t in selected):
            for tid, cfg in all_tools.items():
                if cfg["name"] == "zig" and "linux-wasm64" in cfg.get("hosts", []):
                    stage2_selected.add(tid)

    def build_native_matrix(kind: str) -> list[dict[str, str]]:
        rows: list[dict[str, str]] = []
        for tid in sorted(selected):
            cfg = all_tools[tid]
            if cfg["name"] != kind:
                continue
            for h in cfg.get("hosts", []):
                hs = str(h)
                if hs in NATIVE_HOST_RUNNERS and hs in allowed_hosts:
                    rows.append({
                        "tool": tid,
                        "tag": str(cfg["_tag"]),
                        "version": str(cfg["upstream_version"]),
                        "host": hs,
                        "runner": NATIVE_HOST_RUNNERS[hs],
                    })
        return rows

    def build_wasm64_host_matrix(kind: str) -> list[dict[str, str]]:
        if "linux-wasm64" not in allowed_hosts:
            return []
        rows: list[dict[str, str]] = []
        for tid in sorted(stage2_selected):
            cfg = all_tools[tid]
            if cfg["name"] != kind:
                continue
            if "linux-wasm64" in cfg.get("hosts", []):
                rows.append({
                    "tool": tid,
                    "tag": str(cfg["_tag"]),
                    "version": str(cfg["upstream_version"]),
                    "host": "linux-wasm64",
                    "runner": "ubuntu-latest",
                })
        return rows

    def build_target_only_matrix(kind: str) -> list[dict[str, str]]:
        return [
            {
                "tool": tid,
                "tag": str(all_tools[tid]["_tag"]),
                "version": str(all_tools[tid]["upstream_version"]),
            }
            for tid in sorted(selected)
            if all_tools[tid]["name"] == kind
        ]

    postlink_matrix = build_native_matrix("postlink")
    llvm_matrix = build_native_matrix("llvm")
    rustc_matrix = build_native_matrix("rustc")
    zig_matrix = build_native_matrix("zig")
    musl_matrix = build_target_only_matrix("musl")
    libcxx_matrix = build_target_only_matrix("libcxx")
    postlink_wasm64_matrix = build_wasm64_host_matrix("postlink")
    llvm_wasm64_matrix = build_wasm64_host_matrix("llvm")
    rustc_wasm64_matrix = build_wasm64_host_matrix("rustc")
    zig_wasm64_matrix = build_wasm64_host_matrix("zig")

    release_tids = sorted(selected | stage2_selected)
    releases = [
        {
            "tool": tid,
            "name": str(all_tools[tid]["name"]),
            "tag": str(all_tools[tid]["_tag"]),
            "abi": common.abi_major(all_tools[tid]),
            "rev": common.tool_rev(all_tools[tid]),
            "abi_tag": str(all_tools[tid].get("abi_tag", "")),
            "description": str(all_tools[tid].get("description", "")),
        }
        for tid in release_tids
    ]

    has_any = any((
        postlink_matrix, llvm_matrix, musl_matrix, libcxx_matrix,
        rustc_matrix, zig_matrix,
        postlink_wasm64_matrix, llvm_wasm64_matrix, rustc_wasm64_matrix, zig_wasm64_matrix,
    ))

    outputs = {
        "has_changes": "true" if has_any else "false",
        "postlink_matrix": json.dumps(postlink_matrix),
        "llvm_matrix": json.dumps(llvm_matrix),
        "musl_matrix": json.dumps(musl_matrix),
        "libcxx_matrix": json.dumps(libcxx_matrix),
        "rustc_matrix": json.dumps(rustc_matrix),
        "zig_matrix": json.dumps(zig_matrix),
        "postlink_wasm64_matrix": json.dumps(postlink_wasm64_matrix),
        "llvm_wasm64_matrix": json.dumps(llvm_wasm64_matrix),
        "rustc_wasm64_matrix": json.dumps(rustc_wasm64_matrix),
        "zig_wasm64_matrix": json.dumps(zig_wasm64_matrix),
        "releases": json.dumps(releases),
    }

    print(json.dumps({
        "selected": sorted(selected),
        "postlink": len(postlink_matrix),
        "llvm": len(llvm_matrix),
        "musl": len(musl_matrix),
        "libcxx": len(libcxx_matrix),
        "rustc": len(rustc_matrix),
        "zig": len(zig_matrix),
        "postlink_wasm64": len(postlink_wasm64_matrix),
        "llvm_wasm64": len(llvm_wasm64_matrix),
        "rustc_wasm64": len(rustc_wasm64_matrix),
        "zig_wasm64": len(zig_wasm64_matrix),
    }, indent=2))

    gh_out = os.environ.get("GITHUB_OUTPUT")
    if gh_out:
        with open(gh_out, "a", encoding="utf-8") as f:
            for k, v in outputs.items():
                f.write(f"{k}={v}\n")


if __name__ == "__main__":
    main()
