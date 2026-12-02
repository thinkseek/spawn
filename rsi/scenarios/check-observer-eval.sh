#!/bin/sh
# Check (PR #411, Codex High R1 P1-2): the Observer/Jev offline golden eval
# suite must replay all 35 curated cases at 100% with the strict thresholds.
#
# The check resolves a prebuilt `spawn-eval` binary in this order and never
# runs cargo when a usable binary is found:
#   1. $SPAWN_EVAL_BIN, when it is an executable file;
#   2. $CARGO_TARGET_DIR/debug/spawn-eval, then the tree-local
#      target/release and target/debug binaries (the gate `build` hook builds
#      `--bin spawn-eval` into $PWD/target when crates/spawn-eval exists);
#   3. `spawn-eval` on PATH;
#   4. last resort: `cargo build --frozen -p spawn-eval --bin spawn-eval`
#      and run ${CARGO_TARGET_DIR:-target}/debug/spawn-eval.
#
# The script locates the tree root from its own path (rsi/scenarios/), so it
# works whether the gate or a developer invokes it from the tree root or
# elsewhere. Exit status is the evaluator's: 0 all thresholds met, 1 a metric
# or contract failure, 2 a usage/harness fault.
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
tree_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
cd "$tree_root"

dataset=evals/observer/golden_cases.json
if [ ! -f "$dataset" ]; then
    echo "check-observer-eval: missing dataset $dataset" >&2
    exit 2
fi

bin=""

# 1. Explicit caller pin (the prescribed verification exports this).
if [ -n "${SPAWN_EVAL_BIN-}" ] && [ -x "$SPAWN_EVAL_BIN" ]; then
    bin=$SPAWN_EVAL_BIN
fi

# 2. Well-known target locations.
if [ -z "$bin" ]; then
    for candidate in \
        "${CARGO_TARGET_DIR:-$PWD/target}/debug/spawn-eval" \
        "$PWD/target/release/spawn-eval" \
        "$PWD/target/debug/spawn-eval"; do
        if [ -x "$candidate" ]; then
            bin=$candidate
            break
        fi
    done
fi

# 3. A spawn-eval installed on PATH.
if [ -z "$bin" ] && command -v spawn-eval >/dev/null 2>&1; then
    bin=$(command -v spawn-eval)
fi

# 4. Build the frozen debug binary only when no prebuilt one exists.
if [ -z "$bin" ]; then
    echo "check-observer-eval: no prebuilt spawn-eval found; running frozen cargo build" >&2
    cargo build --frozen --quiet -p spawn-eval --bin spawn-eval
    bin="${CARGO_TARGET_DIR:-target}/debug/spawn-eval"
    if [ ! -x "$bin" ]; then
        echo "check-observer-eval: fallback build did not produce executable $bin" >&2
        exit 2
    fi
fi

echo "check-observer-eval: using $bin"
exec "$bin" --dataset "$dataset" --min-accuracy 1.0
