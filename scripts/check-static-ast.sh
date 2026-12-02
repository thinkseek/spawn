#!/bin/sh
# Check: syn/AST static analysis via the trusted `spawn-check` analyzer.
#
# Location note (Codex High R3 P1-1): this launcher moved from
# rsi/scenarios/check-static-ast.sh to scripts/check-static-ast.sh via
# `git mv`. It runs as a standalone / CI launcher from a candidate checkout
# until controller `spawn-check` binary packaging is wired after #408
# (which owns deploy/controller.sh and crates/spawn-cli/src/integrate/
# remote.rs; this script does not touch either).
#
# Trust boundary (Codex High R1 P1-1/P2-6, R2 P1-1/P2-2, R3 P1-2/P2-1/P2-2):
#   * The analyzer binary is resolved ONLY from the CONTROLLER checkout derived
#     physically from this script's own location, an explicit SPAWN_CHECK_BIN
#     override (strictly validated), controller target/ binaries, a manual
#     absolute-entry PATH scan with candidate-containment rejection, or a
#     frozen cargo build inside the controller root. The audited CANDIDATE
#     tree is never used to locate the executable: a candidate's planted
#     target/ or PATH decoy cannot hijack the gate.
#   * The files audited are taken from the caller's physical working directory
#     (`pwd -P`), i.e. the candidate checkout under test -- never from the
#     controller checkout. Running this script from a candidate root audits
#     `$PWD/crates/spawn-check`.
#
# Audit modes (R2 P2-2, R3 P1-2):
#   * Every production Cargo target root discovered via `cargo metadata`
#     (src/lib.rs, src/main.rs, custom [[lib]]/[[bin]] paths, src/bin/*.rs)
#     is audited with `audit-lints --mode root`, which requires an
#     unconditional top-level `#![forbid(unsafe_code)]` and rejects
#     disallowed relaxations. A forbid nested in an inline mod or wrapped in
#     #[cfg_attr] does not satisfy the root marker.
#   * Every other src/**/*.rs file is a submodule: `audit-lints --mode
#     submodule` (relaxation policy only, no root-forbid requirement).
#   * All src/**/*.rs and tests/**/*.rs files (symlinks included, with
#     fail-closed containment checks) are checked with `audit-tests` (test
#     quality). The tests/ tree is deliberately NOT lint-audited in root
#     mode because test harness files may carry `#![allow(missing_docs)]`.
#   * crates/spawn-check/Cargo.toml is checked with `audit-manifests`.
#
# The file walk and all analyzer invocations live in the embedded Python
# program below: explicit argv lists (no find/sort -z/xargs/word splitting),
# symlink-safe os.walk, and cargo-metadata target discovery. Any launcher /
# traversal / analyzer-startup failure exits 2; a policy finding propagates
# the analyzer's exit 1.
set -eu

script_dir=$(CDPATH= cd -P -- "$(dirname -- "$0")" && pwd -P)
# This launcher lives at <controller-root>/scripts/check-static-ast.sh after
# the R3 P1-1 git-mv from rsi/scenarios/ (which was two levels below the
# checkout root and therefore needed `../..`). The controller checkout is the
# parent of scripts/, matching scripts/move-check.py whose
# `script_repo_root()` is `Path(__file__).resolve().parent.parent`.
controller_root=$(CDPATH= cd -P -- "$script_dir/.." && pwd -P)
candidate_root=$(pwd -P)
cand_crate="$candidate_root/crates/spawn-check"
manifest="$cand_crate/Cargo.toml"

if [ ! -f "$manifest" ]; then
    echo "check-static-ast: candidate manifest not found: $manifest (run from the candidate repository root)" >&2
    exit 2
fi

# Print the physical canonical path of an existing filesystem entry.
canonical_path() {
    if command -v readlink >/dev/null 2>&1; then
        readlink -f -- "$1" 2>/dev/null && return 0
    fi
    printf '%s\n' "$1"
}

# path_is_inside CHILD PARENT: true when canonical CHILD is PARENT itself or
# lives below PARENT (both arguments must be canonical absolute paths).
path_is_inside() {
    _inside_child=$1
    _inside_parent=$2
    [ "$_inside_child" = "$_inside_parent" ] && return 0
    case "$_inside_child" in
        "$_inside_parent"/*) return 0 ;;
        *) return 1 ;;
    esac
}

# Resolve the trusted analyzer controller-side. A set-but-invalid
# SPAWN_CHECK_BIN is an operator misconfiguration and fails closed (exit 2)
# rather than silently falling through to another binary. A PATH entry whose
# spawn-check resolves inside the candidate tree is an attack signal and also
# fails closed.
resolve_bin() {
    # 1) Explicit operator override. `${SPAWN_CHECK_BIN+set}` is `set` even
    #    when the variable is empty, so an empty override is rejected.
    if [ "${SPAWN_CHECK_BIN+set}" = "set" ]; then
        if [ -z "$SPAWN_CHECK_BIN" ]; then
            echo "check-static-ast: SPAWN_CHECK_BIN is set but empty" >&2
            exit 2
        fi
        if [ ! -f "$SPAWN_CHECK_BIN" ] || [ ! -x "$SPAWN_CHECK_BIN" ]; then
            echo "check-static-ast: SPAWN_CHECK_BIN=$SPAWN_CHECK_BIN is not an existing executable file" >&2
            exit 2
        fi
        _override_real=$(canonical_path "$SPAWN_CHECK_BIN")
        _cand_real=$(canonical_path "$candidate_root")
        if path_is_inside "$_override_real" "$_cand_real"; then
            echo "check-static-ast: refusing SPAWN_CHECK_BIN=$SPAWN_CHECK_BIN (resolves inside candidate $candidate_root)" >&2
            exit 2
        fi
        printf '%s\n' "$SPAWN_CHECK_BIN"
        return 0
    fi

    # 2) Controller-built binaries derived from this script's own location.
    for _ctrl_bin in \
        "$controller_root/target/release/spawn-check" \
        "$controller_root/target/debug/spawn-check"; do
        if [ -f "$_ctrl_bin" ] && [ -x "$_ctrl_bin" ]; then
            printf '%s\n' "$_ctrl_bin"
            return 0
        fi
    done

    # 3) Manual trusted PATH scan. Unlike `command -v` / `shutil.which`,
    #    empty and relative entries (`.` / `target/release`) are never
    #    evaluated relative to the candidate cwd; only absolute entries are
    #    considered, and a regular executable whose realpath lies inside the
    #    candidate tree is rejected.
    _cand_real=$(canonical_path "$candidate_root")
    _saved_ifs=$IFS
    IFS=:
    for _path_entry in $PATH; do
        # Unquoted expansion is intentional: IFS=: splits PATH into entries.
        if [ -z "$_path_entry" ]; then
            continue
        fi
        case "$_path_entry" in
            /*) ;;
            *)
                echo "check-static-ast: ignoring relative PATH entry '$_path_entry'" >&2
                continue
                ;;
        esac
        if ! _entry_real=$(CDPATH= cd -P -- "$_path_entry" 2>/dev/null && pwd -P); then
            continue
        fi
        _path_bin="$_path_entry/spawn-check"
        if [ ! -f "$_path_bin" ] || [ ! -x "$_path_bin" ]; then
            continue
        fi
        _bin_real=$(canonical_path "$_path_bin")
        if path_is_inside "$_bin_real" "$_cand_real"; then
            IFS=$_saved_ifs
            echo "check-static-ast: rejecting PATH entry '$_path_entry': spawn-check resolves inside candidate $candidate_root" >&2
            exit 2
        fi
        IFS=$_saved_ifs
        printf '%s\n' "$_path_bin"
        return 0
    done
    IFS=$_saved_ifs

    # 4) Last resort: a frozen build inside the trusted controller root.
    echo "check-static-ast: building trusted spawn-check via cargo --frozen in $controller_root" >&2
    (
        cd "$controller_root" || exit 2
        unset CARGO_TARGET_DIR
        exec cargo build --frozen --quiet \
            --manifest-path "$controller_root/Cargo.toml" \
            --target-dir "$controller_root/target" \
            -p spawn-check --bin spawn-check
    )
    _built="$controller_root/target/debug/spawn-check"
    if [ -f "$_built" ] && [ -x "$_built" ]; then
        printf '%s\n' "$_built"
        return 0
    fi
    echo "check-static-ast: trusted build did not produce executable $_built" >&2
    exit 2
}

BIN=$(resolve_bin) || exit 2
echo "check-static-ast: candidate root $candidate_root"
echo "check-static-ast: using analyzer $BIN (controller $controller_root)"

exec python3 -I - "$BIN" "$controller_root" "$candidate_root" <<'PY'
"""Symlink-safe, metadata-driven AST audit launcher (Codex High R3 P1-2).

argv: bin_path controller_root candidate_root. All paths are passed as explicit
argv elements; every analyzer invocation uses an explicit argument list so
whitespace or unusual characters in file names are immune to shell splitting.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys

bin_path = sys.argv[1]
controller_root = os.path.realpath(sys.argv[2])
candidate_root = os.path.realpath(sys.argv[3])
cand_crate = os.path.join(candidate_root, "crates", "spawn-check")
manifest = os.path.join(cand_crate, "Cargo.toml")
cand_crate_real = os.path.realpath(cand_crate)

PRODUCTION_KINDS = {
    "lib",
    "rlib",
    "dylib",
    "cdylib",
    "staticlib",
    "proc-macro",
    "bin",
}


def fail(message: str, code: int = 2) -> "None":
    print(f"check-static-ast: {message}", file=sys.stderr)
    sys.exit(code)


def inside_crate(real_path: str) -> bool:
    return real_path == cand_crate_real or real_path.startswith(
        cand_crate_real + os.sep
    )


# 1) Cargo metadata: discover EVERY production target root for the candidate
#    crate (covers src/lib.rs, src/main.rs, custom [[lib]]/[[bin]] paths and
#    src/bin/*.rs). Offline first; retry online only if the offline resolution
#    fails (e.g. a warm cache missing an index entry).
if not os.path.isfile(manifest):
    fail(f"candidate manifest not found: {manifest}")

metadata_proc: subprocess.CompletedProcess[str] | None = None
for offline in (True, False):
    cmd = [
        "cargo",
        "metadata",
        "--no-deps",
        "--format-version",
        "1",
        "--manifest-path",
        manifest,
    ]
    if offline:
        cmd.append("--offline")
    try:
        metadata_proc = subprocess.run(
            cmd, capture_output=True, text=True, check=False
        )
    except OSError as exc:
        fail(f"failed to launch cargo metadata: {exc}")
    if metadata_proc.returncode == 0:
        break

assert metadata_proc is not None
if metadata_proc.returncode != 0:
    detail = (metadata_proc.stderr or metadata_proc.stdout or "").strip()
    fail(f"cargo metadata failed for {manifest}: {detail}")

try:
    metadata = json.loads(metadata_proc.stdout)
except json.JSONDecodeError as exc:
    fail(f"cargo metadata returned invalid JSON: {exc}")

manifest_real = os.path.realpath(manifest)
package = None
for pkg in metadata.get("packages", []):
    if os.path.realpath(pkg.get("manifest_path", "")) == manifest_real:
        package = pkg
        break
if package is None:
    packages = metadata.get("packages", [])
    if len(packages) == 1:
        package = packages[0]
    else:
        fail(
            "cargo metadata did not return the package for "
            f"{manifest} ({len(packages)} packages)"
        )

root_files: list[str] = []
root_real_seen: set[str] = set()
for target in package.get("targets", []):
    kinds = set(target.get("kind", []))
    if not (kinds & PRODUCTION_KINDS):
        continue
    src_path = target.get("src_path", "")
    if not src_path.endswith(".rs") or not os.path.isfile(src_path):
        fail(
            f"production target {target.get('name', '?')!r} has invalid "
            f"src_path {src_path!r}"
        )
    src_real = os.path.realpath(src_path)
    if src_real not in root_real_seen:
        root_real_seen.add(src_real)
        root_files.append(src_path)

if not root_files:
    fail(
        "cargo metadata reports zero production targets for package "
        f"{package.get('name', '?')!r}"
    )
root_files.sort()

# 2) Explicit symlink-safe walk of src/ and tests/. os.walk(followlinks=False)
#    never descends symlinked directories; symlinked .rs FILES still appear in
#    the file list and are validated individually (dangling / escaping links
#    fail closed). Any traversal error exits 2 via the onerror callback.
src_rs: list[str] = []
test_rs: list[str] = []


def walk_error(exc: OSError) -> "None":
    fail(f"directory traversal error under {cand_crate}: {exc}")


for walk_root, bucket in (
    (os.path.join(cand_crate, "src"), src_rs),
    (os.path.join(cand_crate, "tests"), test_rs),
):
    if not os.path.isdir(walk_root):
        continue
    for dirpath, _dirnames, filenames in os.walk(
        walk_root, followlinks=False, onerror=walk_error
    ):
        for name in filenames:
            if not name.endswith(".rs"):
                continue
            path = os.path.join(dirpath, name)
            if os.path.islink(path):
                link_real = os.path.realpath(path)
                if not os.path.exists(link_real) or not os.path.isfile(link_real):
                    fail(
                        f"symlinked Rust file {path} -> {link_real} is dangling "
                        "or not a regular file"
                    )
                if not inside_crate(link_real):
                    fail(
                        f"symlinked Rust file {path} escapes the candidate crate "
                        f"({link_real})"
                    )
            elif not os.path.isfile(path):
                fail(f"Rust entry {path} is not a regular file")
            bucket.append(path)

test_audit_files = sorted(set(src_rs) | set(test_rs))
submodule_files = sorted(
    path for path in set(src_rs) if os.path.realpath(path) not in root_real_seen
)

print(
    "check-static-ast: "
    f"{len(test_audit_files)} test-audit files, {len(root_files)} root "
    f"target roots, {len(submodule_files)} submodule files"
)

# 3) Run each analyzer phase with explicit argv lists. Policy failure (child
#    exit 1) propagates as 1; any other non-zero child status (crash / usage
#    error) is a launcher/analyzer fault and maps to 2.
def run_phase(args: list[str], label: str) -> "None":
    try:
        proc = subprocess.run([bin_path, *args], check=False)
    except OSError as exc:
        fail(f"failed to launch analyzer {bin_path!r} for {label}: {exc}")
    if proc.returncode == 0:
        return
    if proc.returncode == 1:
        sys.exit(1)
    print(
        f"check-static-ast: {label} analyzer exited with status {proc.returncode}",
        file=sys.stderr,
    )
    sys.exit(2)


if test_audit_files:
    run_phase(["audit-tests", *test_audit_files], "audit-tests")
else:
    fail("no Rust files found under src/ or tests/")

run_phase(["audit-lints", "--mode", "root", *root_files], "root lint audit")

if submodule_files:
    run_phase(
        ["audit-lints", "--mode", "submodule", *submodule_files],
        "submodule lint audit",
    )

run_phase(["audit-manifests", manifest], "manifest audit")

print("check-static-ast: OK")
PY
