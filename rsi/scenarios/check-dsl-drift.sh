#!/bin/sh
# check-dsl-drift.sh — zero-drift gate for the spawn-dsl FoldSpec/GateSpec
# compiler (#387).
#
# Every spec under specs/folds and specs/gates is compiled into a fresh
# temporary directory with the locked spawn-dsl CLI. The generated artifacts
# must be byte-for-byte identical to the committed copies under
# specs/generated (and the FoldSpec TypeScript must additionally match
# web/src/generated/folds). Generated POSIX shell scripts pass `sh -n` and,
# when shellcheck is installed, `shellcheck -S error`. The self-contained
# JSON assertion/metric gate is executed; the SPAWN_BIN-backed version gate
# runs only when an executable SPAWN_BIN is provided.
set -eu

SCRIPT_DIR=$(dirname "$0")
REPO_ROOT=$(cd "$SCRIPT_DIR/../.." && pwd)
cd "$REPO_ROOT"

TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/n252-dsl-drift.XXXXXX")
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

die() {
    echo "check-dsl-drift: $*" >&2
    exit 1
}

# Compile one spec with the locked, offline spawn-dsl binary. All arguments
# after `--` are passed verbatim to the CLI (fold|gate compile <spec> ...).
dsl() {
    cargo run --offline --locked --quiet -p spawn-dsl -- "$@"
}

fold_count=0
for spec in specs/folds/*.fold; do
    [ -e "$spec" ] || die "no FoldSpec files found under specs/folds"
    stem=$(basename "$spec" .fold)
    dsl fold compile "$spec" --out-dir "$TMP_DIR/folds"
    for ext in sql rs ts; do
        generated="$TMP_DIR/folds/$stem.$ext"
        committed="specs/generated/folds/$stem.$ext"
        if ! cmp -s "$generated" "$committed"; then
            die "FoldSpec drift: $committed differs from compiling $spec; regenerate with: cargo run --offline --locked -p spawn-dsl -- fold compile $spec --out-dir specs/generated/folds"
        fi
    done
    if ! cmp -s "$TMP_DIR/folds/$stem.ts" "web/src/generated/folds/$stem.ts"; then
        die "web TS drift: web/src/generated/folds/$stem.ts differs from compiling $spec; copy the generated .ts byte-for-byte into web/src/generated/folds/"
    fi
    fold_count=$((fold_count + 1))
done

gate_count=0
for spec in specs/gates/*.gate; do
    [ -e "$spec" ] || die "no GateSpec files found under specs/gates"
    stem=$(basename "$spec" .gate)
    dsl gate compile "$spec" --out-dir "$TMP_DIR/gates"
    for ext in ir.json sh; do
        generated="$TMP_DIR/gates/$stem.$ext"
        committed="specs/generated/gates/$stem.$ext"
        if ! cmp -s "$generated" "$committed"; then
            die "GateSpec drift: $committed differs from compiling $spec; regenerate with: cargo run --offline --locked -p spawn-dsl -- gate compile $spec --out-dir specs/generated/gates"
        fi
    done
    gate_count=$((gate_count + 1))
done

# Every generated script (committed and freshly compiled) must parse under
# POSIX sh.
for script in specs/generated/gates/*.sh "$TMP_DIR"/gates/*.sh; do
    sh -n "$script" || die "sh -n failed for $script"
done

# ShellCheck error-level sweep when the tool is available in the environment.
if command -v shellcheck >/dev/null 2>&1; then
    shellcheck -S error rsi/scenarios/check-dsl-drift.sh specs/generated/gates/*.sh \
        || die "shellcheck -S error reported findings in the drift harness or generated gates"
fi

# Execute the self-contained JSON path/metric gate (python3 only).
sh specs/generated/gates/check-json-metric.sh >/dev/null \
    || die "generated check-json-metric.sh failed"

# The version ratchet needs the real spawn binary; run it only when the
# caller explicitly provides an executable SPAWN_BIN.
if [ -n "${SPAWN_BIN:-}" ] && [ -x "$SPAWN_BIN" ]; then
    SPAWN_BIN="$SPAWN_BIN" sh specs/generated/gates/check-version.sh \
        || die "generated check-version.sh failed against SPAWN_BIN=$SPAWN_BIN"
fi

echo "check-dsl-drift: OK — $fold_count FoldSpec(s) and $gate_count GateSpec(s) zero-drift; generated scripts syntax-checked; check-json-metric passed"
