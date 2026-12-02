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
   resolved by the step-3 scan, and a sanitized child environment
   (Codex High R14 P1-6): every target-dir / rustflags / toolchain /
   loader-injection variable (exact names and the
   ``CARGO_TARGET_*`` / ``CARGO_UNSTABLE_*`` / ``CARGO_ENV_*`` /
   ``CC_*`` / ``CXX_*`` / ``AR_*`` prefix families) is removed; the four
   rustc-wrapper variables are forced to empty strings so a candidate or
   inherited ``.cargo/config.toml`` ``rustc-wrapper`` cannot intercept the
   build; ``PATH`` is rebuilt from the physical directory of the pinned
   cargo plus only absolute, existing, candidate-excluding entries; and
   ``CARGO`` / ``RUSTC`` / ``CARGO_BUILD_RUSTC`` are pinned to the trusted
   cargo and a trusted rustc resolved next to it (rustup proxies multiplex on
   ``argv[0]``, so the lexical symlink spelling is preserved). Inherited
   ``CARGO_HOME`` / ``RUSTUP_HOME`` must be absolute and canonicalize outside
   the candidate tree. The caller's environment and any candidate-repo cargo
   configuration can therefore never redirect or instrument the trusted build.
   The built binary is re-validated; there is no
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

#: Environment variables that must not redirect or instrument the trusted
#: fallback build. ``CARGO_TARGET_DIR`` is the documented knob;
#: ``CARGO_BUILD_TARGET_DIR`` and ``CARGO_BUILD_BUILD_DIR`` are the
#: config-key-derived spellings of the same target-directory setting
#: (Codex High R4 P1-1). Codex High R14 P1-6 extends the blocklist to every
#: flag/toolchain/loader knob a hostile caller or candidate ``.cargo`` setup
#: could use to redirect the pinned build.
_STRIPPED_BUILD_ENV = (
    # Target directory.
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
    # Rust flags / rustdoc.
    "RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTDOC",
    "RUSTDOCFLAGS",
    "CARGO_BUILD_RUSTDOC",
    "CARGO_BUILD_RUSTDOCFLAGS",
    # C/C++/ar/linker toolchain selection.
    "CC",
    "CXX",
    "AR",
    "LD",
    "LINKER",
    "HOST_CC",
    "TARGET_CC",
    # Dynamic loader injection / library search paths.
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    # Rustup toolchain selection. A caller-exported RUSTUP_TOOLCHAIN (e.g.
    # "stable") takes precedence over the controller repo's
    # rust-toolchain.toml pin when the cargo/rustc on PATH are rustup
    # proxies; strip it so the trusted controller root's pin (1.95.0) wins
    # (Codex High R15 F6). RUSTUP_HOME/CARGO_HOME are validated/preserved
    # separately by the trusted-home checks.
    "RUSTUP_TOOLCHAIN",
)

#: Prefix families stripped from the child environment. These cover
#: target-triple-specific cargo knobs (``CARGO_TARGET_<triple>_LINKER`` /
#: ``_RUNNER`` / ``_RUSTFLAGS``), unstable cargo toggles, ``[env]`` passthrough
#: names, and target-specific ``CC_<triple>`` / ``CXX_<triple>`` /
#: ``AR_<triple>`` selections (Codex High R14 P1-6).
_STRIPPED_BUILD_ENV_PREFIXES = (
    "CARGO_TARGET_",
    "CARGO_UNSTABLE_",
    "CARGO_ENV_",
    "CC_",
    "CXX_",
    "AR_",
)

#: Rustc wrapper knobs forced to an EMPTY value in the build child. Cargo 1.95
#: gives an explicitly-set (even empty) environment variable precedence over
#: the matching ``build.rustc-wrapper`` / ``build.rustc-workspace-wrapper``
#: key in ``.cargo/config.toml``, so emptying these neutralizes a wrapper
#: configured by any inherited cargo configuration while still letting the
#: pinned ``RUSTC`` binary drive the build (Codex High R14 P1-6).
_EMPTY_WRAPPER_ENV = (
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
)

#: Cargo/rustup homes that may point at candidate-controlled configuration or
#: toolchains; when set they must be absolute and canonicalize outside the
#: candidate repository (Codex High R14 P1-6).
_TRUSTED_HOME_ENV = ("CARGO_HOME", "RUSTUP_HOME")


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


def candidate_realpath(candidate_repo: str | os.PathLike[str] | None) -> str:
    """Canonical realpath of the audited candidate repository (or cwd)."""
    if candidate_repo is None:
        return os.path.realpath(os.getcwd())
    return os.path.realpath(os.fspath(candidate_repo))


def _env_key_blocked(key: str) -> bool:
    """True when ``key`` must be removed from the sanitized build environment.

    Covers the exact blocklist, the four wrapper knobs (re-added empty by
    :func:`sanitized_build_env`), and the prefix families (Codex High R14
    P1-6).
    """
    if key in _STRIPPED_BUILD_ENV or key in _EMPTY_WRAPPER_ENV:
        return True
    return any(key.startswith(prefix) for prefix in _STRIPPED_BUILD_ENV_PREFIXES)


def build_trusted_path(candidate_real: str, cargo_bin: str) -> str:
    """Build the sanitized ``PATH`` for the pinned fallback build.

    The physical directory of the resolved trusted cargo is prepended using
    its LEXICAL spelling: on the gate host the trusted ``cargo``/``rustc``
    are rustup proxy symlinks whose dispatch depends on the ``argv[0]``
    basename, so canonicalizing the symlink to the rustup binary would break
    toolchain multiplexing. Inherited entries are retained only when they
    are non-empty, absolute, existing directories whose canonical path is
    outside the candidate tree; duplicates by canonical path are collapsed
    with the first lexical spelling winning. Raises
    :class:`RunnerStartupError` when the pinned cargo directory itself
    canonicalizes inside the candidate.
    """
    cargo_dir = os.path.dirname(os.path.abspath(cargo_bin))
    cargo_dir_real = os.path.realpath(cargo_dir)
    if path_is_inside(cargo_dir_real, candidate_real):
        raise RunnerStartupError(
            f"trusted cargo {cargo_bin!r} directory {cargo_dir!r} resolves inside "
            f"the candidate repository {candidate_real!r}; refusing to build with it"
        )
    entries: list[str] = [cargo_dir]
    seen_real: set[str] = {cargo_dir_real}
    for entry in os.environ.get("PATH", "").split(os.pathsep):
        if not entry or not os.path.isabs(entry):
            # Empty (leading/trailing/double colon) or relative entries are
            # never resolved against the build cwd.
            continue
        try:
            if not os.path.isdir(entry):
                continue
            entry_real = os.path.realpath(entry)
        except OSError:
            continue
        if path_is_inside(entry_real, candidate_real):
            # Candidate-contained PATH directory (including a symlink into the
            # candidate): drop it so a planted rustc/linker cannot win.
            continue
        if entry_real in seen_real:
            continue
        seen_real.add(entry_real)
        entries.append(entry)
    return os.pathsep.join(entries)


def resolve_trusted_rustc(
    cargo_bin: str,
    trusted_path: str,
    candidate_real: str,
) -> str:
    """Resolve a trusted ``rustc`` for the pinned fallback build.

    Candidate directories are, in order: the lexical directory of the pinned
    cargo (so a rustup proxy ``<toolchain-bin>/rustc`` sibling is used with
    the same argv[0] multiplexing as cargo), then every directory on the
    sanitized ``PATH``. Each candidate must be an existing executable whose
    realpath is outside the candidate tree. The accepted LEXICAL path is
    returned; when no trusted rustc exists this fails closed with a
    :class:`RunnerStartupError` naming ``rustc`` (Codex High R14 P1-6).
    """
    candidate_dirs: list[str] = [os.path.dirname(os.path.abspath(cargo_bin))]
    candidate_dirs.extend(directory for directory in trusted_path.split(os.pathsep) if directory)
    seen_dirs: set[str] = set()
    for directory in candidate_dirs:
        if not directory or directory in seen_dirs:
            continue
        seen_dirs.add(directory)
        rustc_path = os.path.join(directory, "rustc")
        if not is_executable_file(rustc_path):
            continue
        try:
            rustc_real = os.path.realpath(rustc_path)
        except OSError:
            continue
        if path_is_inside(rustc_real, candidate_real):
            continue
        return rustc_path
    raise RunnerStartupError(
        "trusted rustc executable not found next to the pinned cargo "
        f"({os.path.dirname(os.path.abspath(cargo_bin))!r}) or on the sanitized "
        f"PATH; candidate repository {candidate_real!r}; the fallback build "
        "refuses to run without a pinned trusted rustc"
    )


def validate_trusted_tool_homes(candidate_real: str) -> None:
    """Validate inherited ``CARGO_HOME`` / ``RUSTUP_HOME``.

    When set, each must be an absolute path whose canonical location is
    outside the candidate tree: a candidate-controlled home could supply
    cargo configuration (including a rustc wrapper), toolchains, or
    credentials. Unset/empty values are accepted (cargo/rustup use their
    compiled-in defaults) (Codex High R14 P1-6).
    """
    for name in _TRUSTED_HOME_ENV:
        value = os.environ.get(name)
        if value is None or value == "":
            continue
        if not os.path.isabs(value):
            raise RunnerStartupError(
                f"{name}={value!r} must be an absolute path for the trusted fallback build"
            )
        home_real = os.path.realpath(value)
        if path_is_inside(home_real, candidate_real):
            raise RunnerStartupError(
                f"{name}={value!r} resolves inside the candidate repository "
                f"{candidate_real!r}; a candidate-controlled cargo/rustup home is "
                "never trusted for the pinned build"
            )


def sanitized_build_env(
    trusted_path: str,
    cargo_bin: str,
    rustc_bin: str,
) -> dict[str, str]:
    """Construct the sanitized child environment for the pinned cargo build.

    The caller environment is inherited except for the blocked exact names,
    the prefix families, and the wrapper keys; ``PATH`` is replaced by the
    trust-filtered value; ``CARGO`` / ``RUSTC`` /
    ``CARGO_BUILD_RUSTC`` are pinned to the resolved trusted tools; and all
    four rustc-wrapper variables are present-but-empty so environment
    precedence neutralizes any wrapper configured by inherited or
    controller ``.cargo/config.toml`` files (Codex High R14 P1-6).
    """
    child_env: dict[str, str] = {}
    for key, value in os.environ.items():
        if _env_key_blocked(key):
            continue
        child_env[key] = value
    child_env["PATH"] = trusted_path
    child_env["CARGO"] = cargo_bin
    child_env["RUSTC"] = rustc_bin
    child_env["CARGO_BUILD_RUSTC"] = rustc_bin
    for wrapper_name in _EMPTY_WRAPPER_ENV:
        child_env[wrapper_name] = ""
    return child_env


def build_analyzer(
    candidate_repo: str | os.PathLike[str] | None = None,
) -> list[str]:
    """Build ``spawn-check`` with a pinned frozen cargo invocation.

    The build runs with ``cwd`` set to this script's repository root and an
    explicit ``--target-dir`` inside it. The child environment is sanitized
    (Codex High R14 P1-6): target-dir/rustflags/toolchain/loader variables
    and the ``CARGO_TARGET_*`` / ``CARGO_UNSTABLE_*`` / ``CARGO_ENV_*`` /
    ``CC_*`` / ``CXX_*`` / ``AR_*`` prefix families are removed, the four
    rustc-wrapper variables are emptied, ``PATH`` is rebuilt around the
    pinned cargo directory with candidate-excluding entries only, and
    ``CARGO`` / ``RUSTC`` / ``CARGO_BUILD_RUSTC`` pin a trusted cargo and a
    trusted sibling rustc. Inherited ``CARGO_HOME`` / ``RUSTUP_HOME`` must be
    absolute and outside the candidate. This keeps a hostile ``-C`` candidate
    tree's ``.cargo/config.toml`` or the caller's environment from
    redirecting or instrumenting the trusted build (Codex High R2 P1-2 /
    R4 P1-1 / R14 P1-6).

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
    candidate_real = candidate_realpath(candidate_repo)
    validate_trusted_tool_homes(candidate_real)
    cargo = trusted_path_lookup(candidate_repo, name="cargo")
    if cargo is None:
        raise RunnerStartupError(
            "trusted cargo executable not found on absolute PATH entries outside "
            f"the candidate repository {candidate_real!r}"
        )
    # Codex High R14 P1-6: rebuild PATH from the pinned cargo's lexical
    # directory plus candidate-excluding entries, pin a trusted rustc beside
    # it, and sanitize every env knob that could redirect or instrument the
    # build. All resolution failures fail closed with exit 2.
    trusted_path = build_trusted_path(candidate_real, cargo)
    rustc = resolve_trusted_rustc(cargo, trusted_path, candidate_real)
    child_env = sanitized_build_env(trusted_path, cargo, rustc)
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
