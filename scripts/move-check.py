"""Trusted launcher for the standalone ``spawn-check move-check`` verifier.

Resolves ``spawn-check`` only from trusted sources outside the audited candidate
repo (SPAWN_CHECK_BIN via gate-fetch.sh, SPAWN_MOVE_CHECK_BIN, controller target/,
candidate-excluding absolute PATH, or pinned gate-fetch.sh). Startup faults exit 2.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile
from pathlib import Path

EXIT_STARTUP_ERROR = 2


class RunnerStartupError(RuntimeError):
    """Trusted ``spawn-check`` analyzer could not be located, fetched, or launched."""


def script_repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def is_executable_file(path: str | Path) -> bool:
    try:
        candidate = Path(path)
        return candidate.is_file() and os.access(candidate, os.X_OK)
    except OSError:
        return False


def path_is_inside(child_real: str, parent_real: str) -> bool:
    return child_real == parent_real or child_real.startswith(parent_real + os.sep)


def candidate_realpath(candidate_repo: str | os.PathLike[str] | None) -> str:
    if candidate_repo is None:
        return os.path.realpath(os.getcwd())
    return os.path.realpath(os.fspath(candidate_repo))


def trusted_candidate_paths() -> list[Path]:
    root = script_repo_root()
    return [root / "target" / "release" / "spawn-check", root / "target" / "debug" / "spawn-check"]


def trusted_path_lookup(candidate_repo: str | os.PathLike[str] | None, name: str = "spawn-check") -> str | None:
    candidate_real = candidate_realpath(candidate_repo)
    for entry in os.environ.get("PATH", "").split(os.pathsep):
        if not entry or not os.path.isabs(entry):
            continue
        candidate_bin = os.path.join(entry, name)
        if not (os.path.isfile(candidate_bin) and os.access(candidate_bin, os.X_OK)):
            continue
        try:
            bin_real = os.path.realpath(candidate_bin)
        except OSError:
            continue
        if not path_is_inside(bin_real, candidate_real):
            return candidate_bin
    return None


def resolve_env_override(env_value: str, candidate_repo: str | os.PathLike[str] | None = None) -> list[str] | None:
    if env_value == "":
        return None
    candidate_real = candidate_realpath(candidate_repo)
    if "/" in env_value or os.sep in env_value:
        absolute = os.path.abspath(env_value)
        if not is_executable_file(absolute):
            raise RunnerStartupError(
                f"SPAWN_MOVE_CHECK_BIN={env_value!r} is not an executable file (resolved as {absolute!r})"
            )
        if path_is_inside(os.path.realpath(absolute), candidate_real):
            raise RunnerStartupError(
                f"SPAWN_MOVE_CHECK_BIN={env_value!r} resolves inside the candidate "
                f"repository {candidate_real!r}; a candidate-planted analyzer is never trusted"
            )
        return [absolute]
    found = trusted_path_lookup(candidate_repo, name=env_value)
    if found is None or not is_executable_file(found):
        raise RunnerStartupError(
            f"SPAWN_MOVE_CHECK_BIN={env_value!r} does not resolve to a trusted executable "
            "on absolute PATH entries outside the candidate repository"
        )
    return [found]


def reject_controller_target_symlinks(root: Path) -> None:
    for rel in ("target", os.path.join("target", "release"), os.path.join("target", "debug")):
        target_path = root / rel
        if target_path.is_symlink():
            raise RunnerStartupError(
                f"controller target path {target_path!r} is a symlink; "
                "refusing to scan controller binaries or fetch through it"
            )


def validated_controller_binary(
    bin_path: Path, root: Path, candidate_repo: str | os.PathLike[str] | None
) -> str | None:
    if not os.path.lexists(bin_path):
        return None
    target_dir = root / "target"
    if target_dir.is_symlink():
        raise RunnerStartupError(
            f"controller target directory {target_dir!r} is a symlink; "
            "refusing to trust binaries resolved through it"
        )
    if not is_executable_file(bin_path):
        raise RunnerStartupError(
            f"controller binary {bin_path!r} exists but is not an executable "
            "regular file; refusing to skip it and fall back to PATH/fetch"
        )
    bin_real = os.path.realpath(bin_path)
    ctrl_target_real = os.path.realpath(target_dir)
    if not path_is_inside(bin_real, ctrl_target_real):
        raise RunnerStartupError(
            f"controller binary {bin_path!r} resolves outside the controller "
            f"target directory ({bin_real!r} not inside {ctrl_target_real!r}); "
            "a symlinked target binary escaping the controller is never trusted"
        )
    root_real = os.path.realpath(root)
    candidate_real = candidate_realpath(candidate_repo)
    if candidate_real != root_real and path_is_inside(bin_real, candidate_real):
        raise RunnerStartupError(
            f"controller binary {bin_path!r} resolves inside the candidate "
            f"repository {candidate_real!r} ({bin_real!r}); a target binary "
            "pointing into the audited candidate is never trusted"
        )
    return str(bin_path)


def candidate_excluding_helper_path(candidate_repo: str | os.PathLike[str] | None) -> str:
    candidate_real = candidate_realpath(candidate_repo)
    trusted = [
        entry for entry in os.environ.get("PATH", "").split(os.pathsep)
        if entry and os.path.isabs(entry) and os.path.isdir(entry)
        and not path_is_inside(os.path.realpath(entry), candidate_real)
    ]
    return os.pathsep.join(trusted)


def fetch_analyzer(
    candidate_repo: str | os.PathLike[str] | None = None,
    private_dir: str | os.PathLike[str] | None = None,
) -> list[str]:
    root = script_repo_root()
    fetcher = root / "scripts" / "rsi" / "gate-fetch.sh"
    if fetcher.is_symlink() or not is_executable_file(fetcher):
        raise RunnerStartupError(f"pinned fetcher {fetcher} must be a regular non-symlink executable")

    child_env = os.environ.copy()
    child_env.pop("SPAWN_MOVE_CHECK_BIN", None)
    if child_env.get("SPAWN_CHECK_BIN", "") == "":
        child_env.pop("SPAWN_CHECK_BIN", None)
    child_env["PATH"] = candidate_excluding_helper_path(candidate_repo)
    fetch_command = (
        [str(fetcher), "--install-to", "spawn-check", os.path.join(os.fspath(private_dir), "spawn-check")]
        if private_dir is not None else [str(fetcher), "spawn-check"]
    )
    try:
        completed = subprocess.run(fetch_command, check=False, cwd=str(root), env=child_env, stdout=subprocess.PIPE)
    except OSError as exc:
        raise RunnerStartupError(f"failed to launch pinned gate fetcher: {exc}") from exc
    if completed.returncode != 0:
        raise RunnerStartupError(f"pinned spawn-check fetch failed with exit {completed.returncode}")

    raw = completed.stdout[:-1] if completed.stdout.endswith(b"\n") else completed.stdout
    if not raw or b"\n" in raw or b"\x00" in raw:
        raise RunnerStartupError(f"pinned fetcher returned a malformed spawn-check path: {raw!r}")
    resolved = os.fsdecode(raw)
    if not os.path.isabs(resolved):
        raise RunnerStartupError(f"pinned fetcher returned a relative spawn-check path: {resolved!r}")
    resolved_path = Path(resolved)
    if resolved_path.is_symlink() or not is_executable_file(resolved_path):
        raise RunnerStartupError(f"fetched spawn-check {resolved!r} is not a regular non-symlink executable")
    candidate_real = candidate_realpath(candidate_repo)
    if path_is_inside(os.path.realpath(resolved_path), candidate_real):
        raise RunnerStartupError(
            f"fetched spawn-check {resolved!r} resolves inside the candidate "
            f"repository {candidate_real!r}; a candidate-planted analyzer is never trusted"
        )
    return [resolved]


def resolve_runner(
    candidate_repo: str | os.PathLike[str] | None = None,
    private_dir: str | os.PathLike[str] | None = None,
) -> list[str]:
    if os.environ.get("SPAWN_CHECK_BIN", ""):
        return fetch_analyzer(candidate_repo)
    override = resolve_env_override(os.environ.get("SPAWN_MOVE_CHECK_BIN", ""), candidate_repo)
    if override is not None:
        return override
    root = script_repo_root()
    reject_controller_target_symlinks(root)
    for candidate in trusted_candidate_paths():
        validated = validated_controller_binary(candidate, root, candidate_repo)
        if validated is not None:
            return [validated]
    on_path = trusted_path_lookup(candidate_repo)
    if on_path is not None:
        return [on_path]
    return fetch_analyzer(candidate_repo, private_dir=private_dir)


def build_child_argv(runner: list[str], ns: argparse.Namespace) -> list[str]:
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
    parser.add_argument("--allow", action="append", default=[], help="Extra allowed modified file path")
    parser.add_argument("--rust", action="store_true", help="Compatibility no-op (always uses Rust engine)")
    parser.add_argument("base", help="Base git revision")
    parser.add_argument("head", help="Head git revision")
    parser.add_argument("source", help="Source .rs file path")
    return parser


def main(argv: list[str]) -> int:
    ns = build_parser().parse_args(argv)
    with tempfile.TemporaryDirectory(prefix="spawn-move-check-bin.") as private_dir:
        os.chmod(private_dir, 0o700)
        try:
            cmd = build_child_argv(resolve_runner(ns.repo, private_dir=private_dir), ns)
        except RunnerStartupError as exc:
            print(f"move-check: startup error: {exc}", file=sys.stderr)
            return EXIT_STARTUP_ERROR
        try:
            return subprocess.run(cmd, check=False).returncode
        except OSError as exc:
            print(f"move-check: failed to launch analyzer {cmd[0]!r}: {exc}", file=sys.stderr)
            return EXIT_STARTUP_ERROR


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
