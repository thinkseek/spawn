#!/bin/sh
# Check (PR #411, Codex High R3 P2): the Observer/Jev offline golden eval
# suite must replay all curated cases at 100% with the strict thresholds.
#
# The script NEVER changes directory. It evaluates the tree under test whose
# checkout is the caller's current working directory; every path is resolved
# from the physical working directory `pwd_real=$(pwd -P)`, so invoking this
# controller script by absolute path from a different candidate checkout
# replays THAT candidate's `evals/observer/golden_cases.json` and its own
# binaries and never reads the controller checkout's fixtures.
#
# Dataset resolution:
#   - `$pwd_real/evals/observer/golden_cases.json`.
#
# Binary resolution, in order:
#   1. `$SPAWN_EVAL_BIN` when set. A relative value is normalized against
#      `$pwd_real` (it is never resolved through `$PATH`); it must name an
#      executable regular file or the script exits 2. There is no silent
#      fallback to another binary.
#   2. Prebuilt candidates, each accepted only through `is_exec_file` (a
#      regular file with the execute bit; searchable directories are
#      rejected):
#        a. `$target_dir/debug/spawn-eval`
#        b. `$target_dir/release/spawn-eval`
#        c. `$pwd_real/target/release/spawn-eval`
#        d. `$pwd_real/target/debug/spawn-eval`
#      `target_dir` defaults to `$pwd_real/target`. An inherited
#      `CARGO_TARGET_DIR` is adopted only when its physical path is inside
#      `$pwd_real` (or equals it); an out-of-tree value (for example the
#      controller checkout's target dir) is ignored so the tree under test
#      is looked up and built in its own `target/`.
#   3. Last resort:
#      `CARGO_TARGET_DIR="$target_dir" cargo build --frozen --quiet
#       --manifest-path "$pwd_real/Cargo.toml" -p spawn-eval --bin spawn-eval`
#      and then require `$target_dir/debug/spawn-eval` to be an executable
#      regular file before `exec`.
#
# Exit status:
#   0 - the golden suite ran and every threshold was met (the evaluator's
#       own exit status is propagated by `exec`), OR the invocation is a
#       pre-feature baseline tree (`SPAWN_BASELINE_TREE` equals the tree
#       under test) that predates the golden dataset and is skipped.
#   1 - a Spawn candidate/checkout tree is under test but its golden dataset
#       is missing: a candidate failure the gate records as a verdict.
#   2 - a harness/usage fault: no dataset and no Spawn checkout, an invalid
#       `SPAWN_EVAL_BIN`, a fallback build that produced no executable, or
#       another launch failure.
set -eu

pwd_real=$(pwd -P)

# True only when `$1` is a regular file with the execute bit set. A plain
# `[ -x "$1" ]` also accepts searchable directories, and a bare command name
# is resolved through `$PATH`; this helper pins every candidate to a concrete
# file path in the tree under test.
is_exec_file() {
    [ -f "$1" ] && [ -x "$1" ]
}

# Resolve `$1` to a physical absolute path even when its final components do
# not exist yet: resolve the deepest existing ancestor with `cd` + `pwd -P`
# and append the remaining (possibly missing) tail components.
resolve_physical() {
    _rp_path=$1
    case "$_rp_path" in
        /*) ;;
        *) _rp_path=$pwd_real/$_rp_path ;;
    esac
    if [ -d "$_rp_path" ]; then
        (cd "$_rp_path" && pwd -P)
        return 0
    fi
    _rp_tail=""
    _rp_cur=$_rp_path
    while [ -n "$_rp_cur" ] && [ ! -d "$_rp_cur" ]; do
        _rp_base=${_rp_cur##*/}
        if [ -n "$_rp_tail" ]; then
            _rp_tail=$_rp_base/$_rp_tail
        else
            _rp_tail=$_rp_base
        fi
        _rp_cur=${_rp_cur%/*}
        if [ -z "$_rp_cur" ]; then
            _rp_cur=/
        fi
    done
    _rp_real=$(cd "$_rp_cur" && pwd -P)
    if [ -n "$_rp_tail" ]; then
        printf '%s/%s\n' "$_rp_real" "$_rp_tail"
    else
        printf '%s\n' "$_rp_real"
    fi
}

golden="$pwd_real/evals/observer/golden_cases.json"
if [ ! -f "$golden" ]; then
    # A gate baseline job runs against the pinned pre-feature baseline tree:
    # gate.sh exports SPAWN_BASELINE_TREE="$work/baseline" for every job_run,
    # including the baseline run whose tree is that same directory. The pinned
    # baseline predates evals/observer/golden_cases.json, so the scenario is
    # not applicable there; skip with success instead of exiting 2, which the
    # gate classifies as a base/harness error and would withhold a verdict.
    if [ -n "${SPAWN_BASELINE_TREE-}" ] && [ -d "$SPAWN_BASELINE_TREE" ]; then
        base_real=$(cd "$SPAWN_BASELINE_TREE" && pwd -P)
        if [ "$base_real" = "$pwd_real" ]; then
            echo "check-observer-eval: pre-feature baseline has no $golden; skipping"
            exit 0
        fi
    fi
    # A real candidate/checkout without its dataset is a candidate failure
    # (exit 1), not a harness fault: the tree under test is expected to carry
    # the golden fixture this feature adds.
    if [ -f "$pwd_real/Cargo.toml" ] || [ -n "${SPAWN_BASELINE_TREE-}" ]; then
        echo "check-observer-eval: missing candidate dataset $golden (invoke from the candidate tree under test)" >&2
        exit 1
    fi
    echo "check-observer-eval: usage: run from a Spawn candidate checkout containing $golden" >&2
    exit 2
fi

bin=""

# 1. Explicit caller pin (the prescribed verification exports this). A
#    relative pin is anchored to the physical tree under test and must be a
#    concrete executable regular file; never fall back to `$PATH` or to
#    another candidate when the pin is unusable.
if [ -n "${SPAWN_EVAL_BIN-}" ]; then
    case "$SPAWN_EVAL_BIN" in
        /*) explicit_bin=$SPAWN_EVAL_BIN ;;
        *) explicit_bin=$pwd_real/$SPAWN_EVAL_BIN ;;
    esac
    if ! is_exec_file "$explicit_bin"; then
        echo "check-observer-eval: SPAWN_EVAL_BIN=$SPAWN_EVAL_BIN is not an executable regular file ($explicit_bin)" >&2
        exit 2
    fi
    bin=$explicit_bin
fi

# 2. Resolve the target directory. Default to the tree's own `target/`; adopt
#    an inherited `CARGO_TARGET_DIR` only when its physical path lies inside
#    the tree under test. An out-of-tree value (the controller checkout's
#    target dir, a shared scratch dir) would otherwise redirect both the
#    prebuilt lookup and the fallback build away from the tree under test.
target_dir="$pwd_real/target"
if [ -n "${CARGO_TARGET_DIR-}" ]; then
    case "$CARGO_TARGET_DIR" in
        /*) cand_target=$CARGO_TARGET_DIR ;;
        *) cand_target=$pwd_real/$CARGO_TARGET_DIR ;;
    esac
    cand_real=$(resolve_physical "$cand_target")
    case "$cand_real" in
        "$pwd_real" | "$pwd_real"/*)
            target_dir=$cand_real
            ;;
        *)
            echo "check-observer-eval: ignoring out-of-tree CARGO_TARGET_DIR=$CARGO_TARGET_DIR ($cand_real); using $target_dir" >&2
            ;;
    esac
fi

# 2a-2d. Well-known target locations, each a concrete executable file.
if [ -z "$bin" ]; then
    for candidate in \
        "$target_dir/debug/spawn-eval" \
        "$target_dir/release/spawn-eval" \
        "$pwd_real/target/release/spawn-eval" \
        "$pwd_real/target/debug/spawn-eval"; do
        if is_exec_file "$candidate"; then
            bin=$candidate
            break
        fi
    done
fi

# 3. Build the frozen debug binary in the candidate tree only when no
#    prebuilt one exists, forcing the resolved target directory so an
#    inherited out-of-tree `CARGO_TARGET_DIR` cannot redirect the build.
if [ -z "$bin" ]; then
    echo "check-observer-eval: no prebuilt spawn-eval found; running frozen cargo build from $pwd_real with CARGO_TARGET_DIR=$target_dir" >&2
    CARGO_TARGET_DIR="$target_dir" cargo build --frozen --quiet \
        --manifest-path "$pwd_real/Cargo.toml" -p spawn-eval --bin spawn-eval
    if ! is_exec_file "$target_dir/debug/spawn-eval"; then
        echo "check-observer-eval: fallback build did not produce executable $target_dir/debug/spawn-eval" >&2
        exit 2
    fi
    bin=$target_dir/debug/spawn-eval
fi

echo "check-observer-eval: pwd=$pwd_real dataset=$golden using $bin"
exec "$bin" --dataset "$golden" --min-accuracy 1.0
