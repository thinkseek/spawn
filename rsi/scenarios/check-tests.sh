#!/bin/sh
# Check: cargo test on the whole workspace, database tests included.
#
# On a failure it prints one line per failing test, `FAILED <test>: <first
# message line>`, before the usual excerpt, so that every failure is on
# record even when there are many (a database crash fails them all at once,
# and the integrator tells a host fault from a regression by reading them).
#
# A test that runs another suite names that suite's failures further down
# its output: the relay self-test runs Python unittest (`FAIL: test_x`,
# `ERROR: test_y`, `AssertionError: ...`). Up to 5 such lines per test are
# printed as `  in <test>: <line>`, all of them before the FAILED lines. The
# gate keeps only the last 60 lines of a scenario's output, so they are the
# first to go and never take a FAILED line's place. The integrator reads
# only the FAILED lines (integrate/host.rs check_tests_failures).
#
# The lines come from scripts/rsi/failed-tests.awk (objective 208 (d)): a
# FAILED line's message is the panic's own, and a Python-backed test's names
# its first failing Python test and its error. The run is --no-fail-fast, so
# each run names every failing test, not only those in the first test binary
# that failed: the gate compares the tests two runs failed (gate.sh, the
# shared failing test it needs before it goes to the base, objective 208
# (b)).
#
# Sharding (issue #554, R4 adjudication 2026-12-05): the test targets
# cargo runs (every library unit harness, library doctest harness, binary
# unit harness and integration-test harness of the resolved scope) are
# enumerated deterministically and assigned to exactly one shard by a
# stable round-robin over the canonical sorted target list. With
# SPAWN_CHECK_TESTS_SHARDS unset the script runs TWO shards concurrently;
# set it to 1 for the original single `cargo test` invocation (the
# unsharded fallback and the measured serial baseline), or to 2..8 for more
# shards (4 is the measured optional shape). Every target belongs to exactly
# one shard: there is no overlap and no omission, and
# scripts/rsi/test-check-tests-sharding.sh checks the partition against
# `cargo metadata` and proves the mutation loop. Each shard runs its targets
# sequentially (one warm `cargo test -p <pkg> --lib|--bin|--test <name>`
# per target, so cargo itself supplies the CARGO_PKG_* environment and the
# package working directory) while the shards run concurrently. The
# workspace test binaries are built once, before the shards start
# (`cargo test --no-run --locked`), outside the judged test runs.
#
# Each shard gets its own TMPDIR subdirectory (0700) under the run's fresh
# TMPDIR: a shared TMPDIR lets sibling harnesses contaminate each other's
# maxdepth-1 leftover scan. The shards share this run's one ephemeral test
# database on the server of SPAWN_TEST_DATABASE_URL: the Rust
# TestDatabase guards create their own isolated spawn_db_* databases and
# schemas on that server (R4 T7-topo branch ③, 32/32 paired green), so the
# schema/public before-and-after diff is taken once, globally, and the
# leftover-scratch scan is aggregated per shard. All shard logs are run
# through failed-tests.awk in shard order, so the FAILED/CRASHED lines are
# the union of every shard.
#
# A run whose tests all pass leaves nothing behind (objectives 54 and 55,
# whose scenarios this folds). The tests are built first, outside what is
# judged (below), so the toolchain's own writes are not counted:
# - nothing in any shard's TMPDIR, whatever the name: each shard has a fresh
#   TMPDIR of its own, and every entry left in it is named;
# - no schema in its test database but the server's own (public,
#   information_schema, pg_*), whatever the name, and no relation, function
#   or type in public that was not there before the run. The run has a
#   fresh database of its own on the server of SPAWN_TEST_DATABASE_URL, so
#   what the scenarios beside it leave on that server is not blamed on it.
# Each kind is one line, `FAILED leftover-scratch: ...` (one per shard that
# left entries), `FAILED leftover-schema: ...` or
# `FAILED leftover-public: ...`. None is a connection error, so the
# integrator reads it as the candidate's failure, not the host's. The
# TMPDIR and the database (with the logins init-db makes for it,
# scripts/blackbox/scenario-db.sh) are removed at exit, whatever the
# outcome. Not judged: a failing run's leftovers (a failing test may keep
# its scratch to say where it is), and the logins and databases a test
# makes, which belong to the whole server that other runs share.
#
# Before the run, the scenario sweeps the two database classes its own test
# guards make on the shared server: `check_tests_` (this run's predecessor
# databases) and `spawn_db_` (the per-test databases of
# spawn_postgres::testing::TestDatabase, each with four cluster-wide logins
# `spawn_<base>_spawn_db_*`). A gate timeout or SIGKILL skips the guards'
# Drop and this script's EXIT trap, so the startup sweep is what reaps the
# accumulation; the sweep's age and no-connection guards protect a live
# parallel run, and scripts/blackbox/drop-logins.sql never drops a login
# whose database still exists.
#
# Exit contract: 0 all shards pass and zero leftovers; 1 any test fails or
# any leftover is detected (the same codes the unsharded path used); 2 a
# harness/infrastructure error (missing URL or tool, bad shard count,
# unparseable URL, cannot create the run database, a shard that produced
# no result).
#
# Test seams used by scripts/rsi/test-check-tests-sharding.sh:
#   check-tests.sh --print-plan [N]
#       print the deterministic `<shard>\t<pkg>\t<kind>\t<name>` partition
#       for N shards (default $SPAWN_CHECK_TESTS_SHARDS or 2) and exit;
#       no database or build is needed.
#   check-tests.sh --aggregate-failures <log>...
#       run scripts/rsi/failed-tests.awk over the given shard logs in order
#       and print the aggregated FAILED/CRASHED lines.
#
# What it needs of the host, read by the gate before anything runs
# (scripts/rsi/gate.sh "Preflight"): doctest targets run under rustdoc, so
# missing rustdoc fails fast as cannot_judge instead of building all test
# binaries first.
# needs: tool:rustdoc
set -eu

TAB=$(printf '\t')
controller=$(cd "$(dirname "$0")/../.." && pwd)
awk_failed=$controller/scripts/rsi/failed-tests.awk

harness() {
    echo "check-tests: harness: $*" >&2
    exit 2
}

# A shard count the script accepts: a positive integer in 1..8 (1 is the
# unsharded legacy run; 2 the default; 4 the measured optional shape).
valid_shards() {
    case "$1" in
    '' | *[!0-9]*) return 1 ;;
    esac
    [ "$1" -ge 1 ] && [ "$1" -le 8 ]
}

# The [package] name of a Cargo.toml (the first name = after [package]).
cargo_pkg_name() {
    awk '
        /^\[package\][[:space:]]*$/ { in_pkg = 1; next }
        /^\[/ { in_pkg = 0 }
        in_pkg && /^[[:space:]]*name[[:space:]]*=/ {
            line = $0
            sub(/^[^"]*"/, "", line)
            sub(/".*$/, "", line)
            print line
            exit
        }
    ' "$1"
}

# Workspace member directories as the root manifest lists them (the
# members = [ ... ] array, one or many lines). Paths are relative to the
# current directory, which is the tree cargo tests (the gate runs the
# scenario with --chdir at the judged tree; a direct run starts at the repo
# root). An unparseable manifest falls back to crates/*.
workspace_member_dirs() {
    awk '
        /^[[:space:]]*members[[:space:]]*=/ { in_mem = 1 }
        in_mem {
            line = $0
            while (match(line, /"[^"]+"/)) {
                print substr(line, RSTART + 1, RLENGTH - 2)
                line = substr(line, RSTART + RLENGTH)
            }
            if (line ~ /\]/) in_mem = 0
        }
    ' Cargo.toml 2>/dev/null || true
}

# Explicit [[bin]]/[[test]] blocks of a Cargo.toml as `name|path` rows
# (one per block; an empty path means cargo's autodiscovered default).
explicit_targets() {
    awk -v hdr="$2" '
        /^\[/ {
            if (in_block) print name "|" path
            in_block = ($0 == hdr)
            name = ""
            path = ""
            next
        }
        in_block {
            line = $0
            if (match(line, /^[[:space:]]*name[[:space:]]*=/)) {
                sub(/^[^"]*"/, "", line)
                sub(/".*$/, "", line)
                name = line
            } else if (match(line, /^[[:space:]]*path[[:space:]]*=/)) {
                sub(/^[^"]*"/, "", line)
                sub(/".*$/, "", line)
                path = line
            }
        }
        END { if (in_block) print name "|" path }
    ' "$1"
}

# Every test target `cargo test` runs in the current tree, one row per
# target as `<package>\t<kind>\t<name>` with kind lib|doc|bin|test (doc is
# the library's rustdoc doctest harness). This is cargo's default test set:
# library unit/doctest harnesses, binary unit harnesses and integration
# tests in tests/; examples and benches are not part of plain `cargo test`.
# The focused harness checks this set against `cargo metadata` plus the
# derived doc rows (100% coverage, zero overlap after assignment).
enumerate_targets() {
    member_dirs=$(workspace_member_dirs)
    if [ -z "$member_dirs" ]; then
        for d in crates/*; do
            [ -f "$d/Cargo.toml" ] && printf '%s\n' "$d"
        done
    else
        printf '%s\n' "$member_dirs"
    fi | while IFS= read -r member; do
        [ -f "$member/Cargo.toml" ] || continue
        pkg=$(cargo_pkg_name "$member/Cargo.toml")
        [ -n "$pkg" ] || continue
        toml=$member/Cargo.toml
        lib_name=$(printf '%s' "$pkg" | tr '-' '_')
        # A library target: an explicit [lib] table or the autodiscovered
        # src/lib.rs. `cargo test -p <pkg> --lib` runs this target's unit
        # harness; its doctests are a separate rustdoc harness (see doc row
        # below), which --lib does not run.
        has_lib=0
        if grep -qE '^\[lib\][[:space:]]*$' "$toml"; then
            has_lib=1
            explicit_lib=$(explicit_targets "$toml" '[lib]' | head -n 1)
            case "$explicit_lib" in
            '' | '|') ;;
            *) lib_name=${explicit_lib%%|*} ;;
            esac
            printf '%s\tlib\t%s\n' "$pkg" "$lib_name"
        elif [ -f "$member/src/lib.rs" ]; then
            has_lib=1
            printf '%s\tlib\t%s\n' "$pkg" "$lib_name"
        fi
        # Doctests are their own test binary in the legacy `cargo test
        # --workspace` block set (`Doc-tests <pkg>`), so they get their own
        # disjoint partition row executed with `--doc`. Only library targets
        # have one: `cargo test -p <bin-only crate> --doc` errors "no
        # library targets found". Packages without doctests run 0 tests and
        # exit 0.
        if [ "$has_lib" -eq 1 ]; then
            printf '%s\tdoc\t%s\n' "$pkg" "$lib_name"
        fi
        # Explicit [[bin]] targets (the workspace's three: spawn, spawn-hc,
        # spawn-node-gateway, each pointing at src/main.rs).
        explicit_targets "$toml" '[[bin]]' | while IFS='|' read -r bin_name _bin_path; do
            [ -n "$bin_name" ] && printf '%s\tbin\t%s\n' "$pkg" "$bin_name"
        done
        # The autodiscovered src/main.rs binary when no explicit [[bin]]
        # table declares the package's binary (the explicit tables above
        # already cover the three main.rs crates in this workspace).
        if [ -f "$member/src/main.rs" ] && ! grep -qE '^\[\[bin\]\][[:space:]]*$' "$toml"; then
            printf '%s\tbin\t%s\n' "$pkg" "$pkg"
        fi
        # Explicit [[test]] targets.
        explicit_targets "$toml" '[[test]]' | while IFS='|' read -r test_name _test_path; do
            [ -n "$test_name" ] && printf '%s\ttest\t%s\n' "$pkg" "$test_name"
        done
        # Autodiscovered integration tests: tests/*.rs and tests/*/main.rs.
        # A tests/common/ directory with mod.rs is a helper module, not a
        # target (cargo metadata agrees).
        for test_file in "$member"/tests/*.rs; do
            [ -f "$test_file" ] || continue
            test_name=$(basename "$test_file" .rs)
            printf '%s\ttest\t%s\n' "$pkg" "$test_name"
        done
        for test_file in "$member"/tests/*/main.rs; do
            [ -f "$test_file" ] || continue
            test_name=$(basename "$(dirname "$test_file")")
            printf '%s\ttest\t%s\n' "$pkg" "$test_name"
        done
    done
}

# Deterministic round-robin assignment over the canonical sorted target
# list. stdin: `<pkg>\t<kind>\t<name>` rows; stdout:
# `<shard>\t<pkg>\t<kind>\t<name>`. Index i (0-based) goes to shard
# (i % n) + 1, so the assignment is a pure function of the sorted list and
# the shard count: identical runs produce identical plans, and every target
# is assigned exactly once.
assign_shards() {
    n=$1
    i=0
    while IFS=$TAB read -r pkg kind name; do
        [ -n "${pkg-}" ] || continue
        shard=$((i % n + 1))
        printf '%s%s%s%s%s%s%s\n' "$shard" "$TAB" "$pkg" "$TAB" "$kind" "$TAB" "$name"
        i=$((i + 1))
    done
}

# Resolve the cargo scope exactly as the unsharded script did: the whole
# workspace, or the validated SPAWN_GATE_IMPACTED_CRATES list (-p ...). An
# unset/invalid list falls back to the whole workspace. Sets SCOPE_MODE
# (workspace|pkgs), SCOPE_PKGS (space-padded names for row filtering) and
# SCOPE_ARGS (the unquoted cargo selector tokens).
resolve_scope() {
    SCOPE_MODE=workspace
    SCOPE_PKGS=""
    SCOPE_ARGS="--workspace"
    if [ -n "${SPAWN_GATE_IMPACTED_CRATES-}" ]; then
        known_crates=$(awk '
            /^\[package\][[:space:]]*$/ { in_pkg = 1; next }
            /^\[/ { in_pkg = 0 }
            in_pkg && /^[[:space:]]*name[[:space:]]*=[[:space:]]*"[a-zA-Z0-9_-]+"/ {
                sub(/^[^"]*"/, "")
                sub(/".*$/, "")
                print
            }
        ' Cargo.toml crates/*/Cargo.toml 2>/dev/null || true)
        valid=1
        pkgs=""
        args=""
        old_ifs=$IFS
        IFS=','
        for crate in $SPAWN_GATE_IMPACTED_CRATES; do
            case "$crate" in
            "" | *[!a-zA-Z0-9_-]*)
                valid=0
                break
                ;;
            esac
            if printf '%s\n' "$known_crates" | grep -qxF -- "$crate"; then
                pkgs="$pkgs $crate"
                args="$args -p $crate"
            else
                valid=0
                break
            fi
        done
        IFS=$old_ifs
        if [ "$valid" = 1 ] && [ -n "$args" ]; then
            SCOPE_MODE=pkgs
            SCOPE_PKGS="$pkgs "
            SCOPE_ARGS=$args
        fi
    fi
}

# Keep only rows whose package is in the resolved impacted-crate scope.
scope_filter_rows() {
    while IFS=$TAB read -r pkg kind name; do
        if [ "$SCOPE_MODE" = workspace ]; then
            printf '%s%s%s%s%s\n' "$pkg" "$TAB" "$kind" "$TAB" "$name"
        else
            case "$SCOPE_PKGS" in
            *" $pkg "*) printf '%s%s%s%s%s\n' "$pkg" "$TAB" "$kind" "$TAB" "$name" ;;
            esac
        fi
    done
}

# The full partition plan for N shards, in canonical order.
emit_plan() {
    n=$1
    enumerate_targets | scope_filter_rows | LC_ALL=C sort | assign_shards "$n"
}

# Run one plan target through cargo exactly as a `cargo test` block would
# run it (cargo sets CARGO_PKG_* and the package cwd itself).
run_target() {
    pkg=$1
    kind=$2
    name=$3
    case "$kind" in
    lib)
        cargo test --locked -p "$pkg" --lib --no-fail-fast
        ;;
    bin)
        cargo test --locked -p "$pkg" --bin "$name" --no-fail-fast
        ;;
    test)
        cargo test --locked -p "$pkg" --test "$name" --no-fail-fast
        ;;
    doc)
        cargo test --locked -p "$pkg" --doc --no-fail-fast
        ;;
    *)
        echo "check-tests: unknown plan target kind: $kind" >&2
        return 2
        ;;
    esac
}

# Sum the `test result:` counters across one or more cargo logs.
sum_result_totals() {
    awk '
        /^test result:/ {
            for (i = 1; i <= NF; i++) {
                if ($i ~ /^[0-9]+$/ && $(i + 1) == "passed;") passed += $i
                if ($i ~ /^[0-9]+$/ && $(i + 1) == "failed;") failed += $i
                if ($i ~ /^[0-9]+$/ && $(i + 1) == "ignored;") ignored += $i
            }
        }
        END { printf "passed=%d failed=%d ignored=%d", passed + 0, failed + 0, ignored + 0 }
    ' "$@"
}

# Aggregate failed-tests.awk output over shard logs in shard order.
aggregate_failures() {
    for log in "$@"; do
        awk -f "$awk_failed" "$log"
    done
}

# The VERIFIED_TESTS grouped listing the success path prints (same extraction
# as the unsharded script, over one or more logs).
verified_lines() {
    awk '/^test [A-Za-z0-9_:-]+ \.\.\. ok$/ { print $2 }' "$@" | LC_ALL=C sort -u |
        awk '
            {
                line = (n == 0) ? ("VERIFIED_TESTS " $0) : (line " " $0)
                n++
                if (n == 40) {
                    print line
                    n = 0
                }
            }
            END {
                if (n > 0) {
                    print line
                }
            }
        '
}

# One shard worker: run its plan rows sequentially with its own TMPDIR,
# write the aggregate cargo rc and its scratch listing, and report totals on
# stderr. Never exits nonzero itself: the coordinator reads the rc file.
shard_worker() {
    s=$1
    plan=$2
    log=$3
    rcfile=$4
    td=$5
    run_url=$6
    set +e
    if ! mkdir -m 700 "$td" 2>/dev/null; then
        echo "check-tests: shard $s: cannot create per-shard TMPDIR $td" >&2
        echo 2 >"$rcfile"
        return 0
    fi
    : >"$log"
    start_ms=$(date +%s%3N)
    shard_rc=0
    while IFS=$TAB read -r ps pkg kind name; do
        [ "$ps" = "$s" ] || continue
        [ -n "$pkg" ] || continue
        {
            echo "=== shard $s target $pkg/$kind/$name start $(date -u +%FT%TZ) ==="
            (
                export SPAWN_TEST_DATABASE_URL="$run_url"
                export TMPDIR="$td"
                run_target "$pkg" "$kind" "$name"
            )
            trc=$?
            echo "=== shard $s target $pkg/$kind/$name rc=$trc ==="
        } >>"$log" 2>&1
        if [ "$trc" -ne 0 ] && [ "$shard_rc" -eq 0 ]; then
            shard_rc=$trc
        fi
    done <"$plan"
    echo "$shard_rc" >"$rcfile"
    # The gate-identical maxdepth-1 scan of THIS shard's judged TMPDIR,
    # taken while the directory still exists (the EXIT trap removes the
    # whole run scratch afterwards).
    find "$td" -mindepth 1 -maxdepth 1 -printf '%f\n' 2>/dev/null | LC_ALL=C sort >"$log.scratch"
    end_ms=$(date +%s%3N)
    echo "check-tests: shard $s done wall_ms=$((end_ms - start_ms)) rc=$shard_rc totals: $(sum_result_totals "$log")" >&2
    return 0
}

# added <before file> <after list>: the lines of the list the file lacks,
# the first 12 on one line.
added() { printf '%s\n' "$2" | grep -vxF -f "$1" | grep . | head -n 12 | tr '\n' ' '; }

# Scan one judged TMPDIR (the single legacy scratch or one shard's
# subdirectory) and append the aggregated leftover-scratch line. Sets
# LEFTOVER=1 when anything is at maxdepth 1.
check_scratch_dir() {
    dir=$1
    label=$2
    left=$(find "$dir" -mindepth 1 -maxdepth 1 -printf '%f\n' 2>/dev/null | LC_ALL=C sort)
    if [ -n "$left" ]; then
        count=$(printf '%s\n' "$left" | grep -c .)
        size=$(du -sh "$dir" 2>/dev/null | cut -f1)
        echo "FAILED leftover-scratch: $label left $count entries ($size) in its TMPDIR, which every test removes whatever the name: $(printf '%s\n' "$left" | head -n 12 | tr '\n' ' ')"
        LEFTOVER=1
    fi
}

# The global schema/public diffs on the run's shared database (the before
# snapshots were taken once, before any shard ran).
check_schema_public() {
    now=$(schemas)
    if [ -n "$(added "$work/schemas" "$now")" ]; then
        echo "FAILED leftover-schema: a passing cargo test --workspace left schemas in its test database, which every case drops whatever the name: $(added "$work/schemas" "$now")"
        LEFTOVER=1
    fi
    now=$(in_public)
    if [ -n "$(added "$work/public" "$now")" ]; then
        echo "FAILED leftover-public: a passing cargo test --workspace left objects in public of its test database: $(added "$work/public" "$now")"
        LEFTOVER=1
    fi
}

run_legacy() {
    log=$work/log
    run_url="$server_url/$db${pg_url_query:+?$pg_url_query}"
    echo "check-tests: unsharded run (SPAWN_CHECK_TESTS_SHARDS=1): one cargo test invocation over the resolved scope" >&2
    # shellcheck disable=SC2086 # SCOPE_ARGS is --workspace or validated -p tokens
    if ! SPAWN_TEST_DATABASE_URL="$run_url" TMPDIR="$scratch" \
        cargo test $SCOPE_ARGS --no-fail-fast --locked >"$log" 2>&1; then
        aggregate_failures "$log"
        grep -E 'FAILED|panicked|^error' -A5 "$log" | head -n 40
        exit 1
    fi
    LEFTOVER=0
    check_scratch_dir "$scratch" "a passing cargo test --workspace"
    check_schema_public
    if [ "$LEFTOVER" -ne 0 ]; then
        exit 1
    fi
    verified_lines "$log"
    echo "check-tests: unsharded run OK, totals: $(sum_result_totals "$log")" >&2
}

run_sharded() {
    plan=$work/plan.tsv
    emit_plan "$shards" >"$plan"
    plan_n=$(wc -l <"$plan")
    [ "$plan_n" -ge 1 ] || harness "the shard partition is empty: no test targets in the resolved scope"
    active=$(cut -f1 "$plan" | LC_ALL=C sort -nu | wc -l)
    ids=$(cut -f1 "$plan" | LC_ALL=C sort -n | uniq | tr '\n' ' ')
    echo "check-tests: sharding $plan_n test targets into $active shard(s) (requested $shards); assignment: $(printf '%s' "$ids" | tr ' ' ',')" >&2
    run_url="$server_url/$db${pg_url_query:+?$pg_url_query}"
    SHARD_PIDS=""
    for s in $ids; do
        shard_worker "$s" "$plan" "$work/shard-$s.log" "$work/shard-$s.rc" "$scratch/shard-$s" "$run_url" &
        SHARD_PIDS="$SHARD_PIDS $!"
    done
    for p in $SHARD_PIDS; do
        wait "$p" || true
    done
    test_failed=0
    for s in $ids; do
        rcfile=$work/shard-$s.rc
        if [ ! -s "$rcfile" ] || ! grep -qE '^[0-9]+$' "$rcfile"; then
            harness "shard $s produced no result (worker infrastructure failure)"
        fi
        shard_rc=$(cat "$rcfile")
        [ "$shard_rc" -eq 0 ] || test_failed=1
    done
    # The union of every shard's FAILED/CRASHED extraction, in shard order.
    : >"$work/failures.agg"
    for s in $ids; do
        awk -f "$awk_failed" "$work/shard-$s.log" >>"$work/failures.agg"
    done
    cat "$work/failures.agg"
    if [ "$test_failed" -ne 0 ]; then
        # A failing run's leftovers are deliberately not judged: the original
        # single-cargo path prints the FAILED extraction + excerpt and exits
        # 1 BEFORE the leftover scan, because a panicked test may keep its
        # scratch to say where it is. Scanning here would add
        # `FAILED leftover-*` lines from that retained scratch and pollute the
        # gate's test-by-test failure comparison.
        # shellcheck disable=SC2086 # the shard logs are a fixed glob
        grep -E 'FAILED|panicked|^error' -A5 $work/shard-*.log | head -n 40 || true
        exit 1
    fi
    LEFTOVER=0
    for s in $ids; do
        check_scratch_dir "$scratch/shard-$s" "shard $s of $active"
    done
    check_schema_public
    if [ "$LEFTOVER" -ne 0 ]; then
        exit 1
    fi
    # shellcheck disable=SC2086 # the shard logs are a fixed glob
    verified_lines $work/shard-*.log
    # shellcheck disable=SC2086 # the shard logs are a fixed glob
    echo "check-tests: sharded run OK: $active shards, $plan_n targets, totals: $(sum_result_totals $work/shard-*.log)" >&2
}

main() {
    shards=${SPAWN_CHECK_TESTS_SHARDS:-2}
    valid_shards "$shards" || harness "SPAWN_CHECK_TESTS_SHARDS must be an integer from 1 to 8, got '$shards'"
    if [ -z "${SPAWN_TEST_DATABASE_URL-}" ]; then
        harness "the database tests need SPAWN_TEST_DATABASE_URL; they do not skip"
    fi
    for tool in cargo psql od find du awk; do
        command -v "$tool" >/dev/null 2>&1 || harness "$tool is not installed"
    done
    # shellcheck source=scripts/pg-url.sh
    . "$controller/scripts/pg-url.sh"
    pg_url_export "$SPAWN_TEST_DATABASE_URL" ||
        harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
    server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
    # The run's own TMPDIR is $scratch, one level under the given one (tests
    # make sockets under it, and a socket's path is short); the log and the
    # lists taken before the run are in $work.
    work=$(mktemp -d)
    pg_err=$work/pg.err
    scratch=$(mktemp -d)
    db=""
    SHARD_PIDS=""
    cleanup() {
        set +e
        # A test may leave a directory it made unwritable: make it removable first.
        chmod -R u+rwX "$scratch" 2>/dev/null || true
        rm -rf "$work" "$scratch"
        if [ -n "$db" ]; then
            sh "$controller/scripts/blackbox/scenario-db.sh" drop "$db" >/dev/null 2>&1 || true
        fi
    }
    trap cleanup EXIT
    on_signal() {
        set +e
        # shellcheck disable=SC2086 # SHARD_PIDS is a space-separated PID list
        [ -z "$SHARD_PIDS" ] || kill $SHARD_PIDS 2>/dev/null || true
        wait 2>/dev/null || true
        exit 130
    }
    trap on_signal INT TERM
    # Not $$ alone: the gate's PID namespace makes it the same small number.
    name="check_tests_$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
    sh "$controller/scripts/blackbox/scenario-db.sh" sweep "check_tests_" >/dev/null 2>&1 || true
    # The Rust TestDatabase guard (crates/spawn-postgres/src/testing.rs) makes
    # spawn_db_<pid>_<nanos>_<ordinal>_<case> databases plus the four
    # cluster-wide spawn_<base>_<db> logins per stress/unit test. Its Drop is
    # panic-safe but cannot run when the gate is killed (timeout/SIGKILL); sweep
    # that class too. The generic sweep reaps old, connection-free databases and
    # then the logins whose databases are gone (drop-logins.sql), so a live
    # parallel run's fresh spawn_db_* databases are protected by the age guard.
    sh "$controller/scripts/blackbox/scenario-db.sh" sweep "spawn_db_" >/dev/null 2>&1 || true
    psql -d postgres -qtAc "create database $name" >/dev/null 2>"$pg_err" ||
        harness "cannot create the run's database: $(head -c 300 "$pg_err")"
    db=$name
    # The schemas that are not the server's own; what public holds, as
    # "<kind> <name>".
    schemas() {
        psql -d "$db" -qtA -v ON_ERROR_STOP=1 -c "select nspname from pg_namespace
            where nspname not in ('public', 'information_schema') and nspname not like 'pg\\_%'
            order by nspname" 2>"$pg_err" || harness "listing the schemas failed: $(head -c 300 "$pg_err")"
    }
    in_public() {
        psql -d "$db" -qtA -v ON_ERROR_STOP=1 -c "select 'relation ' || relname from pg_class where relnamespace = 'public'::regnamespace
            union all select 'function ' || proname from pg_proc where pronamespace = 'public'::regnamespace
            union all select 'type ' || typname from pg_type where typnamespace = 'public'::regnamespace
            order by 1" 2>"$pg_err" || harness "listing public failed: $(head -c 300 "$pg_err")"
    }
    schemas >"$work/schemas"
    in_public >"$work/public"
    resolve_scope
    # The build first, with the given TMPDIR, not the judged one: the compiler
    # cache the host's cargo may run as its rustc wrapper (kache) writes a
    # warning marker into TMPDIR when it compiles
    # (kache-cow-warn-<hash>.hardlink-exdev), so a run that compiled would leave
    # it and a run that did not would leave nothing (054.sh's base disagreed with
    # itself on this, owner request 131083). Only the tests' own run is judged.
    # The single shared --no-run builds every shard's binaries once; shards never
    # compile (and --locked keeps the gate's offline contract).
    echo "check-tests: building all test binaries once (cargo test --no-run --locked)" >&2
    # shellcheck disable=SC2086 # SCOPE_ARGS is --workspace or validated -p tokens
    if ! cargo test --quiet $SCOPE_ARGS --no-run --locked >"$work/build.log" 2>&1; then
        grep -E '^error' -A5 "$work/build.log" | head -n 40
        exit 1
    fi
    if [ "$shards" -eq 1 ]; then
        run_legacy
    else
        run_sharded
    fi
}

# --- Test seams (see the header); the normal run is main. -----------------
if [ "${1-}" = "--print-plan" ]; then
    plan_n=${2:-${SPAWN_CHECK_TESTS_SHARDS:-2}}
    valid_shards "$plan_n" || {
        echo "check-tests: --print-plan needs a shard count from 1 to 8, got '$plan_n'" >&2
        exit 2
    }
    resolve_scope
    emit_plan "$plan_n"
    exit 0
fi
if [ "${1-}" = "--aggregate-failures" ]; then
    shift
    [ "$#" -ge 1 ] || {
        echo "usage: check-tests.sh --aggregate-failures <log>..." >&2
        exit 2
    }
    aggregate_failures "$@"
    exit 0
fi

main "$@"
