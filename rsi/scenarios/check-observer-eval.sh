#!/bin/sh
# Check (PR #411, Codex High R2 P1): the Observer/Jev offline golden eval
# suite must replay all curated cases at 100% with the strict thresholds.
#
# The script NEVER changes directory. It evaluates the tree under test whose
# checkout is the caller's current working directory (`$PWD`). Invoking this
# controller script by absolute path from a different candidate checkout
# therefore replays THAT candidate's `evals/observer/golden_cases.json` and
# its own target binaries; it never reads the controller checkout's fixtures.
#
# Everything is resolved relative to `$PWD`:
#   - dataset: `$PWD/evals/observer/golden_cases.json`;
#   - the `spawn-eval` binary, in order:
#       1. `$SPAWN_EVAL_BIN`, when it is an executable file;
#       2. `${CARGO_TARGET_DIR:-$PWD/target}/debug/spawn-eval`;
#       3. `$PWD/target/release/spawn-eval`;
#       4. `$PWD/target/debug/spawn-eval`;
#       5. last resort: `cargo build --frozen --quiet
#          --manifest-path "$PWD/Cargo.toml" -p spawn-eval --bin spawn-eval`
#          and run `${CARGO_TARGET_DIR:-$PWD/target}/debug/spawn-eval`.
#
# Exit status is the evaluator's: 0 all thresholds met, 1 a metric, structural
# or contract failure, 2 a usage/harness fault.
set -eu

golden="$PWD/evals/observer/golden_cases.json"
if [ ! -f "$golden" ]; then
    echo "check-observer-eval: missing dataset $golden (invoke from the candidate tree under test)" >&2
    exit 2
fi

bin=""

# 1. Explicit caller pin (the prescribed verification exports this).
if [ -n "${SPAWN_EVAL_BIN-}" ] && [ -x "$SPAWN_EVAL_BIN" ]; then
    bin=$SPAWN_EVAL_BIN
fi

# 2-4. Well-known target locations, all rooted at the tree under test.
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

# 5. Build the frozen debug binary in the candidate tree only when no
#    prebuilt one exists.
if [ -z "$bin" ]; then
    echo "check-observer-eval: no prebuilt spawn-eval found; running frozen cargo build from $PWD" >&2
    cargo build --frozen --quiet --manifest-path "$PWD/Cargo.toml" -p spawn-eval --bin spawn-eval
    bin="${CARGO_TARGET_DIR:-$PWD/target}/debug/spawn-eval"
    if [ ! -x "$bin" ]; then
        echo "check-observer-eval: fallback build did not produce executable $bin" >&2
        exit 2
    fi
fi

echo "check-observer-eval: pwd=$PWD dataset=$golden using $bin"
exec "$bin" --dataset "$golden" --min-accuracy 1.0
