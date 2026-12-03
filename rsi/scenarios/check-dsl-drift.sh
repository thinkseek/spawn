#!/bin/sh
# check-dsl-drift.sh — zero-drift gate for the spawn-dsl FoldSpec/GateSpec
# compiler (#387, R2 P1-6).
#
# The source root is the caller's current working directory (`$PWD`), NOT the
# directory containing this script. RSI invokes this harness as
# `sh /controller/.../check-dsl-drift.sh` with `$PWD` set to the candidate
# tree under test; the script may also be copied elsewhere and invoked by
# absolute path. It must never `cd` via `$0`, because a copied script would
# resolve the wrong repository root.
#
# Every spec under $PWD/specs/folds, $PWD/specs/gates, and
# $PWD/specs/pipelines is compiled into a fresh temporary directory with the
# locked spawn-dsl CLI. The generated artifacts must be byte-for-byte identical
# to the committed copies under specs/generated (and the FoldSpec TypeScript
# must additionally match web/src/generated/folds). Pipeline IR is additionally
# verified through the `pipeline check` zero-drift subcommand. Generated POSIX
# shell scripts and the specs/pipelines/plugins fixtures pass `sh -n` and
# `shellcheck -S error`. The self-contained JSON assertion/metric gate is
# executed; the SPAWN_BIN-backed version gate runs only when an executable
# SPAWN_BIN is provided.
set -eu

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

# The candidate workspace is the caller's PWD. Validate the layout before
# touching anything so a mis-invocation fails with an actionable message.
ROOT=$PWD
if [ ! -f "$ROOT/Cargo.toml" ] \
    || [ ! -d "$ROOT/specs/folds" ] \
    || [ ! -d "$ROOT/specs/gates" ] \
    || [ ! -d "$ROOT/specs/pipelines" ]; then
    die "PWD=$ROOT is not a spawn workspace root (need Cargo.toml, specs/folds, specs/gates, specs/pipelines); invoke check-dsl-drift.sh with the candidate tree as \$PWD"
fi

# Compile one spec with the locked, offline spawn-dsl binary. All arguments
# after `--` are passed verbatim to the CLI (fold|gate compile <spec> ...).
# Cargo discovers the workspace from the current directory, which stays ROOT.
dsl() {
    cargo run --offline --locked --quiet -p spawn-dsl -- "$@"
}

fold_count=0
for spec in "$ROOT"/specs/folds/*.fold; do
    [ -e "$spec" ] || die "no FoldSpec files found under $ROOT/specs/folds"
    stem=$(basename "$spec" .fold)
    dsl fold compile "$spec" --out-dir "$TMP_DIR/folds"
    for ext in sql rs ts; do
        generated="$TMP_DIR/folds/$stem.$ext"
        committed="$ROOT/specs/generated/folds/$stem.$ext"
        if ! cmp -s "$generated" "$committed"; then
            die "FoldSpec drift: $committed differs from compiling $spec; regenerate with: cargo run --offline --locked -p spawn-dsl -- fold compile $spec --out-dir $ROOT/specs/generated/folds"
        fi
    done
    if ! cmp -s "$TMP_DIR/folds/$stem.ts" "$ROOT/web/src/generated/folds/$stem.ts"; then
        die "web TS drift: $ROOT/web/src/generated/folds/$stem.ts differs from compiling $spec; copy the generated .ts byte-for-byte into web/src/generated/folds/"
    fi
    fold_count=$((fold_count + 1))
done

gate_count=0
for spec in "$ROOT"/specs/gates/*.gate; do
    [ -e "$spec" ] || die "no GateSpec files found under $ROOT/specs/gates"
    stem=$(basename "$spec" .gate)
    dsl gate compile "$spec" --out-dir "$TMP_DIR/gates"
    for ext in ir.json sh; do
        generated="$TMP_DIR/gates/$stem.$ext"
        committed="$ROOT/specs/generated/gates/$stem.$ext"
        if ! cmp -s "$generated" "$committed"; then
            die "GateSpec drift: $committed differs from compiling $spec; regenerate with: cargo run --offline --locked -p spawn-dsl -- gate compile $spec --out-dir $ROOT/specs/generated/gates"
        fi
    done
    gate_count=$((gate_count + 1))
done

pipeline_count=0
for spec in "$ROOT"/specs/pipelines/*.pipeline; do
    [ -e "$spec" ] || die "no PipelineSpec files found under $ROOT/specs/pipelines"
    stem=$(basename "$spec" .pipeline)
    dsl pipeline compile "$spec" --out-dir "$TMP_DIR/pipelines"
    generated="$TMP_DIR/pipelines/$stem.ir.json"
    committed="$ROOT/specs/generated/pipelines/$stem.ir.json"
    if ! cmp -s "$generated" "$committed"; then
        die "Pipeline IR drift: $committed differs from compiling $spec; regenerate with: cargo run --offline --locked -p spawn-dsl -- pipeline compile $spec --out-dir $ROOT/specs/generated/pipelines"
    fi
    # The check subcommand must independently agree with the committed golden.
    dsl pipeline check "$spec" --out-dir "$ROOT/specs/generated/pipelines" >/dev/null \
        || die "pipeline check reported drift for $spec"
    pipeline_count=$((pipeline_count + 1))
done

# Reverse orphan scan: every entry in the committed Pipeline IR directory
# must be a real `<stem>.ir.json` golden with a matching source spec. The
# scan covers BOTH the ordinary `"$PIPELINE_GEN_DIR"/*` glob and the dotfile
# `"$PIPELINE_GEN_DIR"/.*` glob so hidden orphans (e.g. `.orphan.ir.json`)
# cannot hide. With nullglob off, an unmatched glob stays literal and is
# skipped only when the path neither exists nor is a symlink; the `[ -L ]`
# test is deliberately preserved so a DANGLING symlink
# (`dead.ir.json -> /nonexistent`, for which `[ -e ]` is false but `[ -L ]`
# is true) is caught and fails closed instead of being skipped.
PIPELINE_GEN_DIR="$ROOT/specs/generated/pipelines"
PIPELINE_SRC_DIR="$ROOT/specs/pipelines"
orphan_count=0
for g in "$PIPELINE_GEN_DIR"/* "$PIPELINE_GEN_DIR"/.*; do
    base=$(basename "$g")
    # The `.*` glob always yields `.` and `..`; skip only those two entries.
    if [ "$base" = "." ] || [ "$base" = ".." ]; then
        continue
    fi
    # Skip an unmatched glob pattern (literal path with no directory entry).
    if [ ! -e "$g" ] && [ ! -L "$g" ]; then
        continue
    fi
    # A symlink whose target is missing is a dangling orphan -> fail closed.
    if [ -L "$g" ] && [ ! -e "$g" ]; then
        link_target=$(readlink "$g" 2>/dev/null || printf '?')
        die "dangling symlink in Pipeline IR directory: $g -> $link_target (remove the stale symlink or restore its target)"
    fi
    # Any hidden dotfile/dot-entry is not a committed golden.
    case "$base" in
        .*)
            die "hidden entry in Pipeline IR directory is not a committed golden: $g (remove it or rename it to <stem>.ir.json)"
            ;;
    esac
    # Only `<stem>.ir.json` entries are allowed; anything else (including
    # non-JSON regular files and symlinks) is an orphan.
    case "$base" in
        *.ir.json) ;;
        *)
            die "unexpected non-IR entry in Pipeline IR directory: $g (only <stem>.ir.json goldens are allowed)"
            ;;
    esac
    if [ ! -f "$g" ]; then
        die "Pipeline IR entry is not a regular file: $g"
    fi
    stem=${base%.ir.json}
    if [ ! -f "$PIPELINE_SRC_DIR/$stem.pipeline" ]; then
        die "orphaned Pipeline IR golden: $g has no matching $PIPELINE_SRC_DIR/$stem.pipeline (restore the source spec or remove the stale golden)"
    fi
    orphan_count=$((orphan_count + 1))
done

# Every generated script (committed and freshly compiled) must parse under
# POSIX sh.
for script in "$ROOT"/specs/generated/gates/*.sh "$TMP_DIR"/gates/*.sh; do
    sh -n "$script" || die "sh -n failed for $script"
done

# The pipeline plugin fixtures are POSIX shell entrypoints too.
for script in "$ROOT"/specs/pipelines/plugins/*.sh; do
    [ -e "$script" ] || continue
    sh -n "$script" || die "sh -n failed for pipeline plugin fixture $script"
done

# ShellCheck error-level sweep when the tool is available in the environment.
if command -v shellcheck >/dev/null 2>&1; then
    shellcheck -S error "$ROOT/rsi/scenarios/check-dsl-drift.sh" \
        "$ROOT"/specs/generated/gates/*.sh \
        "$ROOT"/specs/pipelines/plugins/*.sh \
        || die "shellcheck -S error reported findings in the drift harness, generated gates, or pipeline plugin fixtures"
fi

# Execute the self-contained JSON path/metric gate (python3 only).
sh "$ROOT/specs/generated/gates/check-json-metric.sh" >/dev/null \
    || die "generated check-json-metric.sh failed"

# The version ratchet needs the real spawn binary; run it only when the
# caller explicitly provides an executable SPAWN_BIN.
if [ -n "${SPAWN_BIN:-}" ] && [ -x "$SPAWN_BIN" ]; then
    SPAWN_BIN="$SPAWN_BIN" sh "$ROOT/specs/generated/gates/check-version.sh" \
        || die "generated check-version.sh failed against SPAWN_BIN=$SPAWN_BIN"
fi

echo "check-dsl-drift: OK — $fold_count FoldSpec(s), $gate_count GateSpec(s), and $pipeline_count PipelineSpec(s) zero-drift; $orphan_count Pipeline IR golden(s) matched a source spec; generated scripts and pipeline plugin fixtures syntax-checked; check-json-metric passed"
