#!/usr/bin/env python3
"""Trusted launcher for the `spawn-check move-check` pure-move verifier (#385).

Security contract (Codex High R1 P1-1 / R2 P1-2): the analyzer binary is
resolved ONLY from trusted locations tied to this script's own repository
root, an explicit operator override, or ``PATH``.  The ``-C <candidate repo>``
argument is never used to locate an executable: a checked-out candidate tree
may contain a planted ``target/{release,debug}/spawn-check`` or a malicious
``.cargo/config.toml``.

Resolution order:

1. ``SPAWN_MOVE_CHECK_BIN`` explicit override. A value containing a path
   separator is normalized with :func:`os.path.abspath` (``pathlib.Path``
   stringifies ``"./spawn-check"`` to ``"spawn-check"``, which would wrongly
   turn a relative path into a ``PATH`` lookup); a bare name is resolved via
   :func:`shutil.which`.
2. ``<script_repo_root>/target/release/spawn-check``.
3. ``<script_repo_root>/target/debug/spawn-check``.
4. ``shutil.which("spawn-check")`` on ``PATH``.
5. A frozen ``cargo build`` for this script's repository, pinned with
   ``cwd=<script_repo_root>``, an explicit ``--target-dir
   <script_repo_root>/target``, and a child environment from which
   ``CARGO_TARGET_DIR`` is removed. The caller's ``CARGO_TARGET_DIR`` and any
   candidate-repo cargo configuration can therefore never redirect the
   trusted build.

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

#: Environment variables that must not redirect the trusted fallback build.
#: ``CARGO_TARGET_DIR`` is the documented knob; ``CARGO_BUILD_TARGET_DIR`` is
#: the config-key-derived spelling of the same setting.
_STRIPPED_BUILD_ENV = ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")


class RunnerStartupError(RuntimeError):
    """The trusted ``spawn-check`` analyzer could not be located, built, or launched."""


def script_repo_root() -> Path:
    """Repository root containing this script (``scripts/`` is one level down)."""
    return Path(__file__).resolve().parent.parent


def is_executable_file(path: str | Path) -> bool:
    """True when ``path`` is an existing regular file with the execute bit."""
    try:
        candidate = Path(path)
        return candidate.is_file() and os.access(candidate, os.X_OK)
    except OSError:
        return False


def resolve_env_override(env_value: str) -> list[str] | None:
    """Resolve the explicit ``SPAWN_MOVE_CHECK_BIN`` override.

    Returns ``None`` when the variable is unset/blank. A path-bearing value is
    made absolute with :func:`os.path.abspath` so a relative override such as
    ``./spawn-check`` is launched exactly where the operator named it (relative
    to the invoking cwd, not stringified into a bare ``PATH`` name). A bare
    name is resolved through :func:`shutil.which`.
    """
    value = env_value.strip()
    if not value:
        return None
    if "/" in value or os.sep in value:
        absolute = os.path.abspath(value)
        if not is_executable_file(absolute):
            raise RunnerStartupError(
                f"SPAWN_MOVE_CHECK_BIN={value!r} is not an executable file "
                f"(resolved as {absolute!r})"
            )
        return [absolute]
    found = shutil.which(value)
    if not found or not is_executable_file(found):
        raise RunnerStartupError(
            f"SPAWN_MOVE_CHECK_BIN={value!r} does not resolve to an executable on PATH"
        )
    return [found]


def trusted_candidate_paths() -> list[Path]:
    """Ordered trusted binary locations derived from this script's repository.

    The candidate ``-C`` repository and ``CARGO_TARGET_DIR`` are deliberately
    absent from this list (Codex High R2 P1-2).
    """
    root = script_repo_root()
    return [
        root / "target" / "release" / "spawn-check",
        root / "target" / "debug" / "spawn-check",
    ]


def build_analyzer() -> list[str]:
    """Build ``spawn-check`` with a pinned frozen cargo invocation.

    The build runs with ``cwd`` set to this script's repository root and an
    explicit ``--target-dir`` inside it; the child environment has
    ``CARGO_TARGET_DIR`` (and its config-derived spelling) removed. This keeps
    a hostile ``-C`` candidate tree's ``.cargo/config.toml`` or the caller's
    target-dir environment from redirecting the trusted build (Codex High R2
    P1-2).

    A build failure (including cargo exit 101) raises :class:`RunnerStartupError`
    so the caller exits 2 rather than reporting a (misleading) impure verdict.
    """
    root = script_repo_root()
    manifest = root / "Cargo.toml"
    if not manifest.is_file():
        raise RunnerStartupError(
            f"cannot build spawn-check: Cargo manifest not found at {manifest}"
        )
    target_dir = root / "target"
    cargo = shutil.which("cargo") or "cargo"
    build_cmd = [
        cargo,
        "build",
        "--frozen",
        "--quiet",
        "--manifest-path",
        str(manifest),
        "--target-dir",
        str(target_dir),
        "-p",
        "spawn-check",
        "--bin",
        "spawn-check",
    ]
    child_env = {
        key: value for key, value in os.environ.items() if key not in _STRIPPED_BUILD_ENV
    }
    try:
        completed = subprocess.run(
            build_cmd,
            check=False,
            cwd=str(root),
            env=child_env,
        )
    except OSError as exc:
        raise RunnerStartupError(f"failed to launch `cargo build --frozen`: {exc}") from exc
    if completed.returncode != 0:
        raise RunnerStartupError(
            f"`cargo build --frozen` for spawn-check failed with exit {completed.returncode}"
        )

    built = target_dir / "debug" / "spawn-check"
    if is_executable_file(built):
        return [str(built)]
    on_path = shutil.which("spawn-check")
    if on_path:
        return [on_path]
    raise RunnerStartupError(
        f"cargo build succeeded but the spawn-check binary was not found at {built}"
    )


def resolve_runner() -> list[str]:
    """Resolve the trusted analyzer argv prefix.

    Resolution order (Codex R1 P1-1, R2 P1-2):

    1. ``SPAWN_MOVE_CHECK_BIN`` explicit executable override (path or PATH name);
    2. ``<script_repo_root>/target/{release,debug}/spawn-check``;
    3. ``shutil.which("spawn-check")`` on ``PATH``;
    4. pinned ``cargo build --frozen`` for the script repository's bin.

    ``CARGO_TARGET_DIR`` is never consulted for resolution. Raises
    :class:`RunnerStartupError` when no trusted runner can be produced.
    """
    override = resolve_env_override(os.environ.get("SPAWN_MOVE_CHECK_BIN", ""))
    if override is not None:
        return override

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
