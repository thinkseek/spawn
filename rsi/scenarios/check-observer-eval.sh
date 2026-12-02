#!/bin/sh
# Check (PR #411, Codex High R4 P2): the Observer/Jev offline golden eval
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
#   - When the dataset is absent the tree must first look like a Spawn
#     checkout (`is_spawn_checkout`): a bare directory such as `/tmp` or `/`
#     is a usage/harness fault (exit 2), never a baseline skip. A verified
#     pre-feature baseline (`SPAWN_BASELINE_TREE` is the tree under test and
#     `crates/spawn-eval` does not exist yet) skips with exit 0; any other
#     verified Spawn tree missing the dataset is a candidate failure (exit 1).
#
# Binary resolution, in order:
#   1. `$SPAWN_EVAL_BIN` when the variable is SET (including an explicit empty
#      value, which is rejected with exit 2). A non-empty relative value is
#      normalized against `$pwd_real` (it is never resolved through `$PATH`);
#      it must name an executable regular file or the script exits 2. There is
#      no silent fallback to another binary. An explicit pin is trusted as the
#      gate's own export and is NOT subject to the in-tree containment check.
#   2. When no explicit pin is given, the target directory is resolved
#      physically and must be contained in `$pwd_real`. The default
#      `$pwd_real/target` is resolved with `resolve_physical_dir`, which fails
#      closed on symlinked tail components and unresolved `..` segments and
#      reports the true physical path (so a `target` symlink into a shared build
#      directory is detected). An inherited `CARGO_TARGET_DIR` is adopted only
#      when its physical path is inside `$pwd_real`; an out-of-tree or
#      unresolvable value is diagnosed and the contained default is used when
#      available, otherwise the script exits 2.
#   3. Prebuilt candidates, each accepted only through `is_in_tree_exec_file`
#      (an executable regular file that is itself not a symlink and whose
#      physical parent directory is inside `$pwd_real`):
#        a. `$target_dir/debug/spawn-eval`
#        b. `$target_dir/release/spawn-eval`
#        c. `$default_target/release/spawn-eval` (only when the default is contained)
#        d. `$default_target/debug/spawn-eval` (only when the default is contained)
#   4. Last resort:
#      `CARGO_TARGET_DIR="$target_dir" cargo build --frozen --quiet
#       --manifest-path "$pwd_real/Cargo.toml" -p spawn-eval --bin spawn-eval`
#      and then require `$target_dir/debug/spawn-eval` to pass
#      `is_in_tree_exec_file` before `exec`.
#
# Exit status of this controller (and the `spawn-eval` process it `exec`s,
# whose status is propagated):
#   0 - the golden suite ran and every threshold was met, OR the invocation is
#       a verified pre-feature baseline tree that predates the golden dataset
#       and is skipped.
#   1 - a Spawn candidate/checkout tree is under test but its golden dataset is
#       missing (a candidate verdict), OR the `spawn-eval` evaluator reports a
#       malformed candidate fixture (invalid JSON or an invalid dataset shape
#       such as a Tier-2 case missing `jev_reply`) or the thresholds were not
#       met: a candidate failure the gate records as a verdict.
#   2 - a harness/usage fault: the working directory is not a Spawn checkout and
#       no dataset exists, `SPAWN_EVAL_BIN` is set empty or names a non-
#       executable, the resolved target directory escapes `$pwd_real`, a
#       fallback build failed or produced no contained executable, or the
#       evaluator hit an I/O error (for example a nonexistent dataset path).
set -eu

pwd_real=$(pwd -P)

# True only when `$1` is a regular file with the execute bit set. A plain
# `[ -x "$1" ]` also accepts searchable directories, and a bare command name
# is resolved through `$PATH`; this helper pins every candidate to a concrete
# file path.
is_exec_file() {
    [ -f "$1" ] && [ -x "$1" ]
}

# True only when the physical path `$1` is the tree under test or lives beneath
# it. The pattern is anchored on the exact `$pwd_real` prefix plus `/`, so a
# sibling directory such as `/tmp/cand-evil` never matches `/tmp/cand`.
is_within_tree() {
    case "$1" in
        "$pwd_real" | "$pwd_real"/*) return 0 ;;
        *) return 1 ;;
    esac
}

# True only when `$1` is an executable regular file that is not itself a
# symlink AND whose physical parent directory is contained in the tree under
# test. This never auto-executes a symlink whose target could live outside
# `$pwd_real` (for example `target/debug/spawn-eval -> /tmp/outside/evil`).
is_in_tree_exec_file() {
    _itf_path=$1
    is_exec_file "$_itf_path" || return 1
    [ ! -L "$_itf_path" ] || return 1
    _itf_dir=$(dirname "$_itf_path")
    _itf_dir_real=$(cd -P -- "$_itf_dir" 2>/dev/null && pwd -P) || return 1
    is_within_tree "$_itf_dir_real"
}

# True only when `$1` looks like a Spawn workspace checkout: a root
# `Cargo.toml` that declares the `crates/spawn-core` workspace member and the
# member's own manifest. This marker is specific to the Spawn tree and is what
# separates a real candidate/baseline checkout from an arbitrary cwd such as
# `/tmp` or `/`.
is_spawn_checkout() {
    [ -f "$1/Cargo.toml" ] \
        && [ -f "$1/crates/spawn-core/Cargo.toml" ] \
        && grep -q 'crates/spawn-core' "$1/Cargo.toml"
}

# Resolve `$1` to a physical absolute path even when trailing components do
# not exist yet. Relative input is anchored against `$pwd_real`. The deepest
# existing ancestor is resolved with `cd -P` + `pwd -P` (physical, so
# symlinks are followed to their real location); the peeled non-directory
# tail is then re-appended. The function FAILS CLOSED (returns 1) when a
# peeled component is itself a symlink that does not resolve to a directory
# (a dangling or non-directory symlink) or when an unresolved literal `..`
# segment is encountered, rather than silently joining a traversal that could
# escape the tree.
resolve_physical_dir() {
    _rp_path=$1
    case "$_rp_path" in
        /*) ;;
        *) _rp_path=$pwd_real/$_rp_path ;;
    esac

    # Strip every trailing slash while preserving the root `/`.
    while [ "$_rp_path" != "/" ] && [ "${_rp_path%/}" != "$_rp_path" ]; do
        _rp_path=${_rp_path%/}
    done

    _rp_tail=""
    _rp_cur=$_rp_path
    while [ ! -d "$_rp_cur" ]; do
        # A symlink here does not resolve to a directory (dangling symlink or
        # a symlink to a non-directory): refuse rather than follow it.
        if [ -L "$_rp_cur" ]; then
            return 1
        fi
        _rp_base=${_rp_cur##*/}
        # An unresolved `..` segment in the peeled tail is a traversal the
        # lexical peel cannot make physical safely; reject it.
        if [ "$_rp_base" = ".." ]; then
            return 1
        fi
        if [ "$_rp_base" != "." ] && [ -n "$_rp_base" ]; then
            if [ -n "$_rp_tail" ]; then
                _rp_tail=$_rp_base/$_rp_tail
            else
                _rp_tail=$_rp_base
            fi
        fi
        _rp_cur=${_rp_cur%/*}
        if [ -z "$_rp_cur" ]; then
            _rp_cur=/
        fi
    done

    [ -d "$_rp_cur" ] || return 1
    _rp_real=$(cd -P -- "$_rp_cur" 2>/dev/null && pwd -P) || return 1
    if [ -n "$_rp_tail" ]; then
        if [ "$_rp_real" = "/" ]; then
            printf '/%s\n' "$_rp_tail"
        else
            printf '%s/%s\n' "$_rp_real" "$_rp_tail"
        fi
    else
        printf '%s\n' "$_rp_real"
    fi
}

golden="$pwd_real/evals/observer/golden_cases.json"
if [ ! -f "$golden" ]; then
    # R4 P2-2: a directory that is not a Spawn checkout is a usage/harness
    # fault regardless of `SPAWN_BASELINE_TREE` (running from `/tmp` with
    # `SPAWN_BASELINE_TREE=/tmp` or `/` must exit 2, not 0/1).
    if ! is_spawn_checkout "$pwd_real"; then
        echo "check-observer-eval: usage: run from a Spawn checkout containing $golden (cwd=$pwd_real is not a Spawn checkout)" >&2
        exit 2
    fi

    # A gate baseline job runs against the pinned pre-feature baseline tree:
    # gate.sh exports SPAWN_BASELINE_TREE="$work/baseline" for every job_run,
    # including the baseline run whose tree is that same directory. The pinned
    # baseline predates evals/observer/golden_cases.json AND the `crates/spawn-eval`
    # crate, so the scenario is not applicable there; skip with success
    # instead of exiting 2, which the gate classifies as a base/harness error
    # and would withhold a verdict. The skip is allowed only when the baseline
    # is exactly the tree under test and still lacks the eval crate.
    if [ -n "${SPAWN_BASELINE_TREE-}" ] && [ -d "$SPAWN_BASELINE_TREE" ]; then
        base_real=$(cd -P -- "$SPAWN_BASELINE_TREE" && pwd -P)
        if [ "$base_real" = "$pwd_real" ] && [ ! -d "$pwd_real/crates/spawn-eval" ]; then
            echo "check-observer-eval: pre-feature baseline has no $golden; skipping"
            exit 0
        fi
    fi

    # A verified Spawn candidate/checkout without its dataset is a candidate
    # failure (exit 1), not a harness fault: the tree under test is expected
    # to carry the golden fixture this feature adds (and a post-feature tree
    # that already has `crates/spawn-eval` but no dataset is the same case).
    echo "check-observer-eval: missing candidate dataset $golden (invoke from the candidate tree under test)" >&2
    exit 1
fi

bin=""

# 1. Explicit caller pin (the prescribed verification exports this). The
#    variable presence is tested with `${SPAWN_EVAL_BIN+set}` so an explicitly
#    EMPTY value is rejected instead of silently falling back to discovery. A
#    relative pin is anchored to the physical tree under test and must be a
#    concrete executable regular file; never fall back to `$PATH` or to
#    another candidate when the pin is unusable.
if [ "${SPAWN_EVAL_BIN+set}" = set ]; then
    if [ -z "$SPAWN_EVAL_BIN" ]; then
        echo "check-observer-eval: SPAWN_EVAL_BIN is set but empty" >&2
        exit 2
    fi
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

# 2-4. Only resolve and probe the tree's own build directories when no
#      explicit pin was supplied. An explicit `SPAWN_EVAL_BIN` skips all
#      target-dir validation (the gate pins a built binary by absolute path,
#      which may live in a shared `CARGO_TARGET_DIR` outside the checkout).
target_dir=""
default_target=""
default_target_ok=0

if [ -z "$bin" ]; then
    # Resolve the tree's default `target/` physically and require containment.
    default_target=$(resolve_physical_dir "$pwd_real/target" || true)
    if [ -n "$default_target" ] && is_within_tree "$default_target"; then
        default_target_ok=1
    fi

    if [ -n "${CARGO_TARGET_DIR-}" ]; then
        case "$CARGO_TARGET_DIR" in
            /*) cand_input=$CARGO_TARGET_DIR ;;
            *) cand_input=$pwd_real/$CARGO_TARGET_DIR ;;
        esac
        cand_real=$(resolve_physical_dir "$cand_input" || true)
        if [ -n "$cand_real" ] && is_within_tree "$cand_real"; then
            target_dir=$cand_real
        else
            echo "check-observer-eval: ignoring out-of-tree or unresolvable CARGO_TARGET_DIR=$CARGO_TARGET_DIR (resolved=${cand_real:-<none>})" >&2
            if [ "$default_target_ok" = 1 ]; then
                target_dir=$default_target
            else
                echo "check-observer-eval: default target $pwd_real/target is not contained in the tree; refusing to use an out-of-tree build directory" >&2
                exit 2
            fi
        fi
    else
        if [ "$default_target_ok" = 1 ]; then
            target_dir=$default_target
        else
            echo "check-observer-eval: default target directory $pwd_real/target resolves outside $pwd_real (resolved=${default_target:-<unresolvable>}); refusing to run an out-of-tree build" >&2
            exit 2
        fi
    fi

    # Well-known target locations, each accepted only as a contained,
    # non-symlink executable regular file.
    if is_in_tree_exec_file "$target_dir/debug/spawn-eval"; then
        bin=$target_dir/debug/spawn-eval
    elif is_in_tree_exec_file "$target_dir/release/spawn-eval"; then
        bin=$target_dir/release/spawn-eval
    elif [ "$default_target_ok" = 1 ] \
        && is_in_tree_exec_file "$default_target/release/spawn-eval"; then
        bin=$default_target/release/spawn-eval
    elif [ "$default_target_ok" = 1 ] \
        && is_in_tree_exec_file "$default_target/debug/spawn-eval"; then
        bin=$default_target/debug/spawn-eval
    fi

    # Last resort: build the frozen debug binary in the resolved target
    # directory so an inherited out-of-tree `CARGO_TARGET_DIR` cannot redirect
    # the build. A build failure or a missing/uncontained produced binary is a
    # harness fault (exit 2), never an execution of an untrusted candidate.
    if [ -z "$bin" ]; then
        echo "check-observer-eval: no in-tree prebuilt spawn-eval found; running frozen cargo build from $pwd_real with CARGO_TARGET_DIR=$target_dir" >&2
        if ! CARGO_TARGET_DIR="$target_dir" cargo build --frozen --quiet \
            --manifest-path "$pwd_real/Cargo.toml" -p spawn-eval --bin spawn-eval; then
            echo "check-observer-eval: fallback cargo build failed for $pwd_real" >&2
            exit 2
        fi
        if ! is_in_tree_exec_file "$target_dir/debug/spawn-eval"; then
            echo "check-observer-eval: fallback build did not produce an in-tree executable $target_dir/debug/spawn-eval" >&2
            exit 2
        fi
        bin=$target_dir/debug/spawn-eval
    fi
fi

echo "check-observer-eval: pwd=$pwd_real dataset=$golden using $bin"
exec "$bin" --dataset "$golden" --min-accuracy 1.0
