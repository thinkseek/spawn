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
   turn a relative path into a ``PATH`` lookup); its realpath must stay
   OUTSIDE the ``-C`` candidate repository. A bare name is resolved via the
   same candidate-excluding absolute-``PATH`` scan as every other tool
   (Codex High R4 P1-1), never :func:`shutil.which`.
2. ``<script_repo_root>/target/release/spawn-check`` and
   ``<script_repo_root>/target/debug/spawn-check``, each passed through
   :func:`validated_controller_binary`: the controller ``target/`` must not be
   a symlink and the binary's realpath must stay inside the controller
   ``target/`` and outside the candidate tree; a symlink escape fails closed
   with exit 2.
3. A manual, trust-boundary-safe scan of ``PATH`` (Codex High R3 P1-2/P2-1,
   generalized to any tool name by R4 P1-1): empty and non-absolute entries
   (``.`` / ``target/release``) are skipped instead of being resolved against
   the candidate cwd; only absolute entries whose regular executable
   ``<name>`` has a realpath OUTSIDE the ``-C`` candidate repository are
   accepted. A candidate-inside decoy is rejected and the scan continues to a
   later trusted entry.
4. A frozen ``cargo build`` for this script's repository, pinned with
   ``cwd=<script_repo_root>``, an explicit ``--target-dir
   <script_repo_root>/target``, a trusted candidate-excluding ``cargo``
   resolved by the step-3 scan, and a child environment from which
   ``CARGO_TARGET_DIR`` / ``CARGO_BUILD_TARGET_DIR`` /
   ``CARGO_BUILD_BUILD_DIR`` are removed. The caller's ``CARGO_TARGET_DIR``
   and any candidate-repo cargo configuration can therefore never redirect
   the trusted build. The built binary is re-validated; there is no
   ``shutil.which("spawn-check")`` fallback.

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
#: ``CARGO_TARGET_DIR`` is the documented knob; ``CARGO_BUILD_TARGET_DIR`` and
#: ``CARGO_BUILD_BUILD_DIR`` are the config-key-derived spellings of the same
#: target-directory setting (Codex High R4 P1-1).
_STRIPPED_BUILD_ENV = (
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
)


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


def resolve_env_override(
    env_value: str,
    candidate_repo: str | os.PathLike[str] | None = None,
) -> list[str] | None:
    """Resolve the explicit ``SPAWN_MOVE_CHECK_BIN`` override.

    Returns ``None`` when the variable is unset/blank. The candidate repository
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
    value = env_value.strip()
    if not value:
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
    ``target/release`` / ``target/debug``) would let the controller binary
    scan and a pinned ``cargo build --target-dir`` write through an
    attacker-controlled location. This runs BEFORE any controller binary is
    scanned and BEFORE cargo is resolved or invoked. A missing path is fine
    (that layout simply does not exist yet).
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
                "refusing to scan controller binaries or build through it"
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
            "regular file; refusing to skip it and fall back to PATH/build"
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


def build_analyzer(
    candidate_repo: str | os.PathLike[str] | None = None,
) -> list[str]:
    """Build ``spawn-check`` with a pinned frozen cargo invocation.

    The build runs with ``cwd`` set to this script's repository root and an
    explicit ``--target-dir`` inside it; the child environment has
    ``CARGO_TARGET_DIR`` and its config-derived spellings removed. This keeps
    a hostile ``-C`` candidate tree's ``.cargo/config.toml`` or the caller's
    target-dir environment from redirecting the trusted build (Codex High R2
    P1-2 / R4 P1-1).

    ``cargo`` itself is resolved ONLY through the candidate-excluding
    :func:`trusted_path_lookup` so a candidate-planted ``cargo`` on ``PATH``
    cannot drive the build; a later trusted ``cargo`` entry still wins.

    A build failure (including cargo exit 101) raises :class:`RunnerStartupError`
    so the caller exits 2 rather than reporting a (misleading) impure verdict.
    After the build the output binary is validated with
    :func:`validated_controller_binary`; there is NO unrestricted
    ``shutil.which("spawn-check")`` fallback (Codex High R4 P1-1).
    """
    root = script_repo_root()
    manifest = root / "Cargo.toml"
    if not manifest.is_file():
        raise RunnerStartupError(
            f"cannot build spawn-check: Cargo manifest not found at {manifest}"
        )
    target_dir = root / "target"
    reject_controller_target_symlinks(root)
    cargo = trusted_path_lookup(candidate_repo, name="cargo")
    if cargo is None:
        raise RunnerStartupError(
            "trusted cargo executable not found on absolute PATH entries outside "
            f"the candidate repository {os.path.realpath(os.fspath(candidate_repo)) if candidate_repo is not None else os.path.realpath(os.getcwd())!r}"
        )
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
        raise RunnerStartupError(f"failed to launch trusted `cargo build --frozen`: {exc}") from exc
    if completed.returncode != 0:
        raise RunnerStartupError(
            f"`cargo build --frozen` for spawn-check failed with exit {completed.returncode}"
        )

    built = target_dir / "debug" / "spawn-check"
    validated = validated_controller_binary(built, root, candidate_repo)
    if validated is not None:
        return [validated]
    raise RunnerStartupError(
        f"cargo build succeeded but the built spawn-check at {built} is missing or "
        "not a valid controller-contained executable"
    )


def resolve_runner(
    candidate_repo: str | os.PathLike[str] | None = None,
) -> list[str]:
    """Resolve the trusted analyzer argv prefix.

    Resolution order (Codex R1 P1-1, R2 P1-2, R3 P1-2/P2-1, R4 P1-1,
    R5 P1-2):

    0. ``SPAWN_MOVE_CHECK_BIN`` explicit executable override (path or PATH name;
       candidate-contained overrides are rejected);
    1. the controller ``target`` / ``target/release`` / ``target/debug``
       layout is checked for symlinks and rejected with exit 2;
    2. ``<script_repo_root>/target/{release,debug}/spawn-check``, each validated
       by :func:`validated_controller_binary` (symlink-escape / candidate-entry
       / existing-but-non-executable fails closed with exit 2);
    3. the manual trust-boundary ``PATH`` scan (:func:`trusted_path_lookup`)
       with relative-entry skipping and candidate-containment rejection,
       anchored at ``candidate_repo`` (the ``-C`` repository);
    4. pinned ``cargo build --frozen`` for the script repository's bin, with a
       trusted candidate-excluding ``cargo`` and a validated build output.

    ``CARGO_TARGET_DIR`` is never consulted for resolution. Raises
    :class:`RunnerStartupError` when no trusted runner can be produced.
    """
    override = resolve_env_override(os.environ.get("SPAWN_MOVE_CHECK_BIN", ""), candidate_repo)
    if override is not None:
        return override

    root = script_repo_root()
    # Codex High R5 P1-2: reject a symlinked controller target layout before
    # scanning any controller binary (and before the build fallback).
    reject_controller_target_symlinks(root)
    for candidate in trusted_candidate_paths():
        validated = validated_controller_binary(candidate, root, candidate_repo)
        if validated is not None:
            return [validated]

    on_path = trusted_path_lookup(candidate_repo)
    if on_path is not None:
        return [on_path]

    return build_analyzer(candidate_repo)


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
        runner = resolve_runner(ns.repo)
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
