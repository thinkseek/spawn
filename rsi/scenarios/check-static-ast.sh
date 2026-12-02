#!/bin/sh
# Check: syn/AST static analysis via the trusted `spawn-check` analyzer.
#
# Trust boundary (Codex High R1 P1-1/P2-6, R2 P1-1/P2-2):
#   * The analyzer binary is resolved ONLY from the CONTROLLER checkout derived
#     from this script's own location (plus an explicit SPAWN_CHECK_BIN
#     override and PATH). The audited CANDIDATE tree is never used to locate
#     the executable, so a candidate's planted target/ or .cargo/config.toml
#     cannot hijack the gate.
#   * The files audited are taken from the caller's current working directory
#     (`$PWD`), i.e. the candidate checkout under test -- never from the
#     controller checkout. Running this script from a candidate root audits
#     `$PWD/crates/spawn-check`.
#
# Audit modes (R2 P2-2):
#   * src/lib.rs and src/main.rs are crate roots: `audit-lints --mode root`,
#     which requires an unconditional top-level `#![forbid(unsafe_code)]` and
#     rejects disallowed relaxations. A forbid nested in an inline mod or wrapped
#     in #[cfg_attr] does not satisfy the root marker.
#   * every other src/**/*.rs file is a submodule: `audit-lints --mode
#     submodule` (relaxation policy only, no root-forbid requirement).
#   * src and tests/*.rs are checked with `audit-tests` (test quality). The
#     tests/ tree is deliberately NOT lint-audited in root mode because test
#     harness files may carry `#![allow(missing_docs)]`.
#   * crates/spawn-check/Cargo.toml is checked with `audit-manifests`.
#
# Any analyzer/startup failure exits 2; a policy finding exits non-zero (the
# analyzer's 1 propagated through xargs).
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
controller_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)

candidate_root=${PWD:-$(pwd)}
cand_crate="$candidate_root/crates/spawn-check"
src_dir="$cand_crate/src"
test_dir="$cand_crate/tests"
manifest="$cand_crate/Cargo.toml"

if [ ! -d "$src_dir" ]; then
    echo "check-static-ast: candidate crate src not found: $src_dir (run from the candidate repository root)" >&2
    exit 2
fi
if [ ! -f "$manifest" ]; then
    echo "check-static-ast: candidate manifest not found: $manifest" >&2
    exit 2
fi

# Resolve the trusted analyzer controller-side. A set-but-non-executable
# SPAWN_CHECK_BIN is an operator misconfiguration and fails closed (exit 2)
# rather than silently falling through to another binary.
resolve_bin() {
    if [ -n "${SPAWN_CHECK_BIN:-}" ]; then
        if [ -x "$SPAWN_CHECK_BIN" ]; then
            printf '%s\n' "$SPAWN_CHECK_BIN"
            return 0
        fi
        echo "check-static-ast: SPAWN_CHECK_BIN=$SPAWN_CHECK_BIN is not an executable file" >&2
        exit 2
    fi
    for candidate in \
        "$controller_root/target/release/spawn-check" \
        "$controller_root/target/debug/spawn-check"; do
        if [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    if command -v spawn-check >/dev/null 2>&1; then
        command -v spawn-check
        return 0
    fi
    echo "check-static-ast: building trusted spawn-check via cargo --frozen in $controller_root" >&2
    (
        cd "$controller_root" || exit 2
        unset CARGO_TARGET_DIR
        exec cargo build --frozen --quiet \
            --manifest-path "$controller_root/Cargo.toml" \
            --target-dir "$controller_root/target" \
            -p spawn-check --bin spawn-check
    )
    built="$controller_root/target/debug/spawn-check"
    if [ -x "$built" ]; then
        printf '%s\n' "$built"
        return 0
    fi
    echo "check-static-ast: trusted build did not produce executable $built" >&2
    exit 2
}

BIN=$(resolve_bin) || exit 2
echo "check-static-ast: candidate root $candidate_root"
echo "check-static-ast: using analyzer $BIN (controller $controller_root)"

# 1) Test-quality audit over every Rust file in src/ and tests/ (sorted for
#    deterministic output; NUL-delimited so unusual paths stay intact).
if [ -d "$test_dir" ]; then
    find "$src_dir" "$test_dir" -type f -name '*.rs' -print0 \
        | sort -z \
        | xargs -0 -r "$BIN" audit-tests
else
    find "$src_dir" -type f -name '*.rs' -print0 \
        | sort -z \
        | xargs -0 -r "$BIN" audit-tests
fi

# 2) Crate roots get Root mode (unconditional forbid(unsafe_code) required).
root_files=""
for root_file in "$src_dir/lib.rs" "$src_dir/main.rs"; do
    if [ -f "$root_file" ]; then
        root_files=$root_files" $root_file"
    fi
done
if [ -n "$root_files" ]; then
    # Word splitting is intentional: the path list is built from controlled
    # repository-relative locations without whitespace.
    # shellcheck disable=SC2086
    "$BIN" audit-lints --mode root $root_files
fi

# 3) Every remaining src file is a ordinary submodule: relaxation policy only.
find "$src_dir" -type f -name '*.rs' \
    ! -path "$src_dir/lib.rs" \
    ! -path "$src_dir/main.rs" \
    -print0 \
    | sort -z \
    | xargs -0 -r "$BIN" audit-lints --mode submodule

# 4) Manifest policy (workspace lints inheritance, no build hooks/proc-macro).
"$BIN" audit-manifests "$manifest"

echo "check-static-ast: OK"
