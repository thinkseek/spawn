#!/bin/sh
# Check: syn/AST static analysis via the trusted `spawn-check` analyzer.
#
# P2-1/P2-6 (Codex High R1): the analyzer binary is resolved ONLY from the
# controller checkout derived from this script's location, an explicit
# SPAWN_CHECK_BIN override, PATH, or a frozen build of the controller
# manifest. A candidate repository's `target/` or an arbitrary CARGO_TARGET_DIR
# is never trusted here (the gate may run this script against a candidate tree
# with CARGO_TARGET_DIR pointed at the candidate build).
#
# Audits:
#   - every Rust file under crates/spawn-check/src and .../tests (test quality)
#   - the crate roots with the lint-attr policy
#   - the spawn-check Cargo.toml manifest policy
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
controller_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)

resolve_bin() {
    if [ -n "${SPAWN_CHECK_BIN:-}" ] && [ -x "$SPAWN_CHECK_BIN" ]; then
        printf '%s\n' "$SPAWN_CHECK_BIN"
        return 0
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
    echo "check-static-ast: building trusted spawn-check via cargo --frozen" >&2
    cargo build --frozen --quiet \
        --manifest-path "$controller_root/Cargo.toml" \
        -p spawn-check --bin spawn-check
    printf '%s\n' "$controller_root/target/debug/spawn-check"
}

BIN=$(resolve_bin)
echo "check-static-ast: using analyzer $BIN"

# Full src + tests audit, sorted for deterministic output.
find "$controller_root/crates/spawn-check/src" \
     "$controller_root/crates/spawn-check/tests" \
     -type f -name '*.rs' -print0 \
    | sort -z \
    | xargs -0 -r "$BIN" audit-tests

"$BIN" audit-lints \
    "$controller_root/crates/spawn-check/src/lib.rs" \
    "$controller_root/crates/spawn-check/src/main.rs"

"$BIN" audit-manifests \
    "$controller_root/crates/spawn-check/Cargo.toml"
