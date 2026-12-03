"""Trusted launcher for the standalone ``spawn-check move-check`` verifier.

The analyzer is never located through the ``-C <candidate repo>`` argument: a
candidate may contain planted executables, toolchain configuration, or cache
paths. Every accepted executable must therefore come from this script's trusted
controller root, an explicit operator override, or a candidate-excluding PATH.

Resolution order:

1. ``SPAWN_CHECK_BIN`` explicit override, validated by ``gate-fetch.sh`` as an
   absolute, regular, non-symlink executable. Its realpath must remain outside
   the audited candidate repository.
2. Legacy ``SPAWN_MOVE_CHECK_BIN`` override. Path-bearing values retain their
   existing abspath behavior; bare names use only the candidate-excluding
   absolute-PATH scan, never unrestricted ``shutil.which``.
3. ``<script_repo_root>/target/{release,debug}/spawn-check``, each checked for
   controller-target containment, non-symlink structure, and candidate escape.
4. A manual candidate-excluding scan of absolute PATH entries.
5. ``scripts/rsi/gate-fetch.sh spawn-check`` from this script's own repository.
   The fetcher validates the protected release manifest, exact byte size, and
   SHA-256 before returning an executable. No Cargo build or candidate-provided
   toolchain configuration is involved.

Startup and launch failures exit 2, distinct from verifier verdicts (0 = pure
move, 1 = impure refactor). Once launched, the child's status is propagated.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile
from pathlib import Path

#: Distinct exit code for launcher/startup faults (never conflated with verdict 1).
EXIT_STARTUP_ERROR = 2

class RunnerStartupError(RuntimeError):
    """The trusted ``spawn-check`` analyzer could not be located, fetched, or launched."""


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


def resolve_env_override(
    env_value: str,
    candidate_repo: str | os.PathLike[str] | None = None,
) -> list[str] | None:
    """Resolve the explicit ``SPAWN_MOVE_CHECK_BIN`` override.

    Returns ``None`` only when the variable is unset/empty. Whitespace is part
    of an operator-supplied path and is never stripped. The candidate repository
    realpath is always computed (default: the invoking cwd) so an override that
    points at an executable INSIDE the audited candidate tree is rejected
    fail-closed (Codex High R4 P1-1): the candidate may plant a fake
    ``spawn-check`` and an operator/CI environment must not be tricked into
    launching it.

    A path-bearing value is made absolute with :func:`os.path.abspath` so a
    relative override such as ``./spawn-check`` is launched exactly where the
    operator named it (relative to the invoking cwd, not stringified into a
    bare ``PATH`` name). A bare name is resolved ONLY through the
    trust-boundary-safe :func:`trusted_path_lookup` (absolute ``PATH`` entries
    outside the candidate), never through the unrestricted :func:`shutil.which`.
    """
    value = env_value
    if value == "":
        return None
    candidate_real = os.path.realpath(os.fspath(candidate_repo)) if candidate_repo is not None else os.path.realpath(os.getcwd())
    if "/" in value or os.sep in value:
        absolute = os.path.abspath(value)
        if not is_executable_file(absolute):
            raise RunnerStartupError(
                f"SPAWN_MOVE_CHECK_BIN={value!r} is not an executable file "
                f"(resolved as {absolute!r})"
            )
        if path_is_inside(os.path.realpath(absolute), candidate_real):
            raise RunnerStartupError(
                f"SPAWN_MOVE_CHECK_BIN={value!r} resolves inside the candidate "
                f"repository {candidate_real!r}; a candidate-planted analyzer is never trusted"
            )
        return [absolute]
    found = trusted_path_lookup(candidate_repo, name=value)
    if found is None or not is_executable_file(found):
        raise RunnerStartupError(
            f"SPAWN_MOVE_CHECK_BIN={value!r} does not resolve to a trusted executable "
            "on absolute PATH entries outside the candidate repository"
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


def path_is_inside(child_real: str, parent_real: str) -> bool:
    """True when canonical ``child_real`` equals ``parent_real`` or is below it.

    Both arguments must already be canonical (e.g. from
    :func:`os.path.realpath`).
    """
    return child_real == parent_real or child_real.startswith(parent_real + os.sep)


def trusted_path_lookup(
    candidate_repo: str | os.PathLike[str] | None,
    name: str = "spawn-check",
) -> str | None:
    """Manually scan ``PATH`` for a trustworthy executable named ``name``.

    This replaces the bare :func:`shutil.which` fallback (Codex High R3
    P1-2/P2-1/P2-2, generalized to ANY tool name by Codex High R4 P1-1),
    which evaluates empty and relative ``PATH`` entries (``.``,
    ``target/release``) relative to the invoking cwd and can select a binary
    planted inside the candidate checkout:

    * empty entries and non-absolute entries are skipped;
    * an entry must contain an existing regular executable ``<name>``
      (``os.path.isfile`` + ``os.access(X_OK)``, following symlinks for the
      permission check but canonicalizing via ``realpath`` for containment);
    * any binary whose realpath is equal to or inside the realpath of
      ``candidate_repo`` (default: the current working directory) is rejected
      as a candidate-planted decoy; the scan continues with later entries so a
      trusted entry after the decoy can still win.

    Returns the accepted executable path (as spelled in the ``PATH`` entry)
    or ``None`` when no trusted entry exists.
    """
    if candidate_repo is None:
        candidate_real = os.path.realpath(os.getcwd())
    else:
        candidate_real = os.path.realpath(os.fspath(candidate_repo))

    for entry in os.environ.get("PATH", "").split(os.pathsep):
        if not entry or not os.path.isabs(entry):
            # Empty (leading/trailing/double colon) or relative (`.`,
            # `target/release`) entries are never resolved against cwd.
            continue
        candidate_bin = os.path.join(entry, name)
        if not (os.path.isfile(candidate_bin) and os.access(candidate_bin, os.X_OK)):
            continue
        try:
            bin_real = os.path.realpath(candidate_bin)
        except OSError:
            continue
        if path_is_inside(bin_real, candidate_real):
            # Candidate-inside decoy (including a symlink pointing into the
            # candidate tree): reject and keep scanning.
            continue
        return candidate_bin
    return None


def reject_controller_target_symlinks(root: Path) -> None:
    """Fail closed when a controller ``target`` layout path is a symlink.

    Codex High R5 P1-2: a symlinked ``<controller>/target`` (or
    ``target/release`` / ``target/debug``) would let the controller binary scan escape through an attacker-controlled
    location. This runs BEFORE any controller binary is scanned or the pinned
    fetcher is invoked. A missing path is fine (that layout does not exist).
    """
    for rel in (
        "target",
        os.path.join("target", "release"),
        os.path.join("target", "debug"),
    ):
        target_path = root / rel
        if target_path.is_symlink():
            raise RunnerStartupError(
                f"controller target path {target_path!r} is a symlink; "
                "refusing to scan controller binaries or fetch through it"
            )


def validated_controller_binary(
    bin_path: Path,
    root: Path,
    candidate_repo: str | os.PathLike[str] | None,
) -> str | None:
    """Validate a controller-derived ``target/`` binary before trusting it.

    Returns the path as a string when ``bin_path`` is an existing executable
    whose canonical location is contained in the controller's ``target/``
    directory and (when the candidate is a different tree) outside the
    candidate repository. Returns ``None`` when the path does not exist at
    all (the caller may try the next resolution source).

    Raises :class:`RunnerStartupError` (fail closed, exit 2) when an existing
    entry is structurally untrustworthy: the controller ``target/`` directory
    itself is a symlink, the binary is not an executable regular file, its
    realpath escapes the controller ``target/`` (e.g.
    ``target/release/spawn-check -> /outside/evil``), or its realpath lands
    inside the candidate repository (e.g. a symlink into the checked-out
    candidate tree). Silently trusting such a link would execute attacker
    code.
    """
    if not os.path.lexists(bin_path):
        return None

    target_dir = root / "target"
    if target_dir.is_symlink():
        raise RunnerStartupError(
            f"controller target directory {target_dir!r} is a symlink; "
            "refusing to trust binaries resolved through it"
        )

    if not is_executable_file(bin_path):
        # Codex High R5 P1-2: an existing controller-derived entry that is
        # not an executable regular file is a structural failure (partial
        # build, planted non-executable, broken mode). Fail closed with exit 2
        # instead of silently skipping to the next resolution source.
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
    candidate_real = (
        os.path.realpath(os.fspath(candidate_repo))
        if candidate_repo is not None
        else os.path.realpath(os.getcwd())
    )
    if candidate_real != root_real and path_is_inside(bin_real, candidate_real):
        raise RunnerStartupError(
            f"controller binary {bin_path!r} resolves inside the candidate "
            f"repository {candidate_real!r} ({bin_real!r}); a target binary "
            "pointing into the audited candidate is never trusted"
        )
    return str(bin_path)


def candidate_realpath(candidate_repo: str | os.PathLike[str] | None) -> str:
    """Canonical realpath of the audited candidate repository (or cwd)."""
    if candidate_repo is None:
        return os.path.realpath(os.getcwd())
    return os.path.realpath(os.fspath(candidate_repo))


def candidate_excluding_helper_path(
    candidate_repo: str | os.PathLike[str] | None,
) -> str:
    """Return only existing absolute PATH directories outside the candidate.

    The pinned fetcher also selects its own fixed system PATH. Keeping the same
    candidate-excluding boundary at this subprocess edge protects its shebang
    and test doubles, and makes the launcher safe if the fetcher is relocated.
    """
    candidate_real = candidate_realpath(candidate_repo)
    trusted_entries: list[str] = []
    for entry in os.environ.get("PATH", "").split(os.pathsep):
        if not entry or not os.path.isabs(entry) or not os.path.isdir(entry):
            continue
        if path_is_inside(os.path.realpath(entry), candidate_real):
            continue
        trusted_entries.append(entry)
    return os.pathsep.join(trusted_entries)


def fetch_analyzer(
    candidate_repo: str | os.PathLike[str] | None = None,
    private_dir: str | os.PathLike[str] | None = None,
) -> list[str]:
    """Resolve ``spawn-check`` through the protected standalone-release fetcher.

    The fetcher is selected only from this script's own repository. It performs
    strict override validation or exact release size/SHA-256 verification. When
    ``private_dir`` is supplied, ``--install-to`` creates and verifies a private
    copy there instead of returning a shared-cache pathname. The result is
    checked again here for absolute non-symlink executable structure and
    candidate containment. Direct unit callers may omit ``private_dir``; the CLI
    supplies a managed 0700 temporary directory for every release fetch.
    """
    root = script_repo_root()
    fetcher = root / "scripts" / "rsi" / "gate-fetch.sh"
    if fetcher.is_symlink() or not is_executable_file(fetcher):
        raise RunnerStartupError(
            f"pinned fetcher {fetcher} must be a regular non-symlink executable"
        )

    child_env = os.environ.copy()
    child_env.pop("SPAWN_MOVE_CHECK_BIN", None)
    if child_env.get("SPAWN_CHECK_BIN", "") == "":
        child_env.pop("SPAWN_CHECK_BIN", None)
    child_env["PATH"] = candidate_excluding_helper_path(candidate_repo)
    fetch_command = [str(fetcher), "spawn-check"]
    if private_dir is not None:
        fetch_command = [
            str(fetcher),
            "--install-to",
            "spawn-check",
            os.path.join(os.fspath(private_dir), "spawn-check"),
        ]
    try:
        completed = subprocess.run(
            fetch_command,
            check=False,
            cwd=str(root),
            env=child_env,
            stdout=subprocess.PIPE,
        )
    except OSError as exc:
        raise RunnerStartupError(f"failed to launch pinned gate fetcher: {exc}") from exc
    if completed.returncode != 0:
        raise RunnerStartupError(
            f"pinned spawn-check fetch failed with exit {completed.returncode}"
        )

    raw = completed.stdout
    if raw.endswith(b"\n"):
        raw = raw[:-1]
    if not raw or b"\n" in raw or b"\x00" in raw:
        raise RunnerStartupError(
            f"pinned fetcher returned a malformed spawn-check path: {raw!r}"
        )
    resolved = os.fsdecode(raw)
    if not os.path.isabs(resolved):
        raise RunnerStartupError(
            f"pinned fetcher returned a relative spawn-check path: {resolved!r}"
        )
    resolved_path = Path(resolved)
    if resolved_path.is_symlink() or not is_executable_file(resolved_path):
        raise RunnerStartupError(
            f"fetched spawn-check {resolved!r} is not a regular non-symlink executable"
        )
    candidate_real = candidate_realpath(candidate_repo)
    binary_real = os.path.realpath(resolved_path)
    if path_is_inside(binary_real, candidate_real):
        raise RunnerStartupError(
            f"fetched spawn-check {resolved!r} resolves inside the candidate "
            f"repository {candidate_real!r}; a candidate-planted analyzer is never trusted"
        )
    return [resolved]


def resolve_runner(
    candidate_repo: str | os.PathLike[str] | None = None,
    private_dir: str | os.PathLike[str] | None = None,
) -> list[str]:
    """Resolve the trusted analyzer argv prefix without consulting the candidate.

    ``SPAWN_CHECK_BIN`` and the pinned fetch both go through the same strict
    release resolver. The legacy ``SPAWN_MOVE_CHECK_BIN`` override, controller
    target binaries, and candidate-excluding PATH entries retain their existing
    precedence. ``CARGO_TARGET_DIR`` is never consulted for resolution.
    """
    if os.environ.get("SPAWN_CHECK_BIN", ""):
        return fetch_analyzer(candidate_repo)

    override = resolve_env_override(os.environ.get("SPAWN_MOVE_CHECK_BIN", ""), candidate_repo)
    if override is not None:
        return override

    root = script_repo_root()
    # Codex High R5 P1-2: reject a symlinked controller target layout before
    # scanning any controller binary (and before the pinned fetch).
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
    # The release resolver returns verified bytes, not a durable trust boundary.
    # Keep a private 0700 copy alive for the child and remove it on every exit.
    with tempfile.TemporaryDirectory(prefix="spawn-move-check-bin.") as private_dir:
        os.chmod(private_dir, 0o700)
        try:
            runner = resolve_runner(ns.repo, private_dir=private_dir)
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
