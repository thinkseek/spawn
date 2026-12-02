#!/usr/bin/env python3
"""Trusted launcher for the `spawn-check move-check` pure-move verifier (#385).

Security contract (Codex High R1 P1-1 / P2-6): the analyzer binary is resolved
ONLY from trusted locations tied to this script's own repository root, an
explicit operator override, ``CARGO_TARGET_DIR``, or ``PATH``.  The ``-C
<candidate repo>`` argument is never used to locate an executable: a checked-out
candidate tree may contain a planted ``target/{release,debug}/spawn-check``.

Startup / launch failures (missing binary, frozen build failure, ``OSError``)
exit with code 2, which is distinct from the verifier's own verdict codes
(0 = pure move, 1 = impure refactor).  The child's exit code is propagated
unchanged once the trusted analyzer has been launched.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

#: Distinct exit code for launcher/startup faults (never conflated with verdict 1).
EXIT_STARTUP_ERROR = 2


class RunnerStartupError(RuntimeError):
    """The trusted ``spawn-check`` analyzer could not be located, built, or launched."""


def script_repo_root() -> Path:
    """Repository root containing this script (``scripts/`` is one level down)."""
    return Path(__file__).resolve().parent.parent


def is_executable_file(path: Path) -> bool:
    """True when ``path`` is an existing regular file with the execute bit."""
    try:
        return path.is_file() and os.access(path, os.X_OK)
    except OSError:
        return False


def trusted_candidate_paths() -> list[Path]:
    """Ordered trusted binary locations derived from this script's repository.

    The candidate ``-C`` repository is deliberately absent from this list.
    """
    root = script_repo_root()
    paths = [
        root / "target" / "release" / "spawn-check",
        root / "target" / "debug" / "spawn-check",
    ]
    cargo_target_dir = os.environ.get("CARGO_TARGET_DIR", "").strip()
    if cargo_target_dir:
        paths.append(Path(cargo_target_dir) / "debug" / "spawn-check")
    return paths


def build_analyzer() -> list[str]:
    """Build ``spawn-check`` with a frozen cargo invocation and return its argv prefix.

    A build failure (including cargo exit 101) raises :class:`RunnerStartupError`
    so the caller exits 2 rather than reporting a (misleading) impure verdict.
    """
    root = script_repo_root()
    manifest = root / "Cargo.toml"
    if not manifest.is_file():
        raise RunnerStartupError(
            f"cannot build spawn-check: Cargo manifest not found at {manifest}"
        )
    cargo = shutil.which("cargo") or "cargo"
    build_cmd = [
        cargo,
        "build",
        "--frozen",
        "--quiet",
        "--manifest-path",
        str(manifest),
        "-p",
        "spawn-check",
        "--bin",
        "spawn-check",
    ]
    try:
        completed = subprocess.run(build_cmd, check=False)
    except OSError as exc:
        raise RunnerStartupError(f"failed to launch `cargo build --frozen`: {exc}") from exc
    if completed.returncode != 0:
        raise RunnerStartupError(
            f"`cargo build --frozen` for spawn-check failed with exit {completed.returncode}"
        )

    cargo_target_dir = os.environ.get("CARGO_TARGET_DIR", "").strip()
    built = (
        Path(cargo_target_dir) / "debug" / "spawn-check"
        if cargo_target_dir
        else root / "target" / "debug" / "spawn-check"
    )
    if is_executable_file(built):
        return [str(built)]
    # Cargo configuration may redirect the target directory; accept the
    # script-root default or a PATH lookup as the post-build resolution.
    for fallback in (root / "target" / "debug" / "spawn-check",):
        if is_executable_file(fallback):
            return [str(fallback)]
    on_path = shutil.which("spawn-check")
    if on_path:
        return [on_path]
    raise RunnerStartupError(
        f"cargo build succeeded but the spawn-check binary was not found at {built}"
    )


def resolve_runner() -> list[str]:
    """Resolve the trusted analyzer argv prefix.

    Resolution order (Codex R1 P1-1):

    1. ``SPAWN_MOVE_CHECK_BIN`` explicit executable override;
    2. ``<script_repo_root>/target/{release,debug}/spawn-check``;
    3. ``$CARGO_TARGET_DIR/debug/spawn-check`` when set;
    4. ``shutil.which("spawn-check")`` on ``PATH``;
    5. ``cargo build --frozen`` for the script repository's ``spawn-check`` bin.

    Raises :class:`RunnerStartupError` when no trusted runner can be produced.
    """
    env_bin = os.environ.get("SPAWN_MOVE_CHECK_BIN", "").strip()
    if env_bin:
        override = Path(env_bin)
        if not is_executable_file(override):
            raise RunnerStartupError(
                f"SPAWN_MOVE_CHECK_BIN={env_bin!r} is not an executable file"
            )
        return [str(override)]

    for candidate in trusted_candidate_paths():
        if is_executable_file(candidate):
            return [str(candidate)]

    on_path = shutil.which("spawn-check")
    if on_path:
        return [on_path]

    return build_analyzer()


def build_child_argv(runner: list[str], ns: argparse.Namespace) -> list[str]:
    """Construct the full ``spawn-check move-check`` command from parsed args."""
    cmd = [*runner, "move-check", "-C", ns.repo]
    for path in ns.allow:
        cmd.extend(["--allow", path])
    cmd.extend([ns.base, ns.head, ns.source])
    return cmd


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Verify a pure-move refactor using the trusted `spawn-check move-check` engine."
    )
    parser.add_argument("-C", dest="repo", default=".", help="Repository path (default: .)")
    parser.add_argument(
        "--allow", action="append", default=[], help="Extra allowed modified file path"
    )
    parser.add_argument("--rust", action="store_true", help="Compatibility no-op (always uses Rust engine)")
    parser.add_argument("base", help="Base git revision")
    parser.add_argument("head", help="Head git revision")
    parser.add_argument("source", help="Source .rs file path")
    return parser


def main(argv: list[str]) -> int:
    ns = build_parser().parse_args(argv)
    try:
        runner = resolve_runner()
        cmd = build_child_argv(runner, ns)
    except RunnerStartupError as exc:
        print(f"move-check: startup error: {exc}", file=sys.stderr)
        return EXIT_STARTUP_ERROR

    try:
        return subprocess.run(cmd, check=False).returncode
    except OSError as exc:
        print(
            f"move-check: failed to launch analyzer {cmd[0]!r}: {exc}",
            file=sys.stderr,
        )
        return EXIT_STARTUP_ERROR


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
