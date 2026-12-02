#!/usr/bin/env python3
"""Thin wrapper delegating Rust pure-move verification to `spawn-check move-check` (#385)."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path


def resolve_runner(repo_dir: str) -> list[str]:
    env_bin = os.environ.get("SPAWN_MOVE_CHECK_BIN", "").strip()
    if env_bin and os.access(env_bin, os.X_OK):
        return [env_bin]
    script_root = Path(__file__).resolve().parent.parent
    for root in (Path(repo_dir).resolve(), script_root):
        for profile in ("release", "debug"):
            candidate = root / "target" / profile / "spawn-check"
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return [str(candidate)]
    return [
        "cargo", "run", "--offline", "--quiet",
        "--manifest-path", str(script_root / "Cargo.toml"),
        "-p", "spawn-check", "--",
    ]


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Verify a pure-move refactor using `spawn-check move-check`.")
    parser.add_argument("-C", dest="repo", default=".", help="Repository path (default: .)")
    parser.add_argument("--allow", action="append", default=[], help="Extra allowed modified file path")
    parser.add_argument("--rust", action="store_true", help="Compatibility no-op (always uses Rust engine)")
    parser.add_argument("base", help="Base git revision")
    parser.add_argument("head", help="Head git revision")
    parser.add_argument("source", help="Source .rs file path")
    ns = parser.parse_args(argv)
    cmd = [*resolve_runner(ns.repo), "move-check", "-C", ns.repo]
    for path in ns.allow:
        cmd.extend(["--allow", path])
    cmd.extend([ns.base, ns.head, ns.source])
    return subprocess.run(cmd, check=False).returncode


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
