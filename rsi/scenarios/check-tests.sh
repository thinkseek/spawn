#!/bin/sh
# Check: workspace cargo test (sharded round-robin by default; SPAWN_CHECK_TESTS_SHARDS=1..8;
# optional LPT weighted sharding via --weights <file> or SPAWN_CHECK_TESTS_WEIGHTS=<file>;
# a green sharded run writes its per-target wall_ms to SPAWN_CHECK_TESTS_WEIGHTS_OUT=<file>).
# Emits FAILED/CRASHED lines via scripts/rsi/failed-tests.awk, checks leftover TMPDIR/DB state,
# and prints VERIFIED_TESTS lines on success.
# Test seams: --print-plan [N] [--weights <file>], --aggregate-failures <log>...
# needs: tool:rustdoc
set -eu

TAB=$(printf '\t')
controller=$(cd "$(dirname "$0")/../.." && pwd)
awk_failed=$controller/scripts/rsi/failed-tests.awk

harness() {
    echo "check-tests: harness: $*" >&2
    exit 2
}

valid_shards() {
    case "$1" in '' | *[!0-9]*) return 1 ;; esac
    [ "$1" -ge 1 ] && [ "$1" -le 8 ]
}

cargo_pkg_name() {
    awk '
        /^\[package\][[:space:]]*$/ { in_pkg = 1; next }
        /^\[/ { in_pkg = 0 }
        in_pkg && /^[[:space:]]*name[[:space:]]*=/ {
            line = $0; sub(/^[^"]*"/, "", line); sub(/".*$/, "", line); print line; exit
        }
    ' "$1"
}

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

explicit_targets() {
    awk -v hdr="$2" '
        /^\[/ {
            if (in_block) print name "|" path
            in_block = ($0 == hdr); name = ""; path = ""; next
        }
        in_block {
            line = $0
            if (match(line, /^[[:space:]]*name[[:space:]]*=/)) {
                sub(/^[^"]*"/, "", line); sub(/".*$/, "", line); name = line
            } else if (match(line, /^[[:space:]]*path[[:space:]]*=/)) {
                sub(/^[^"]*"/, "", line); sub(/".*$/, "", line); path = line
            }
        }
        END { if (in_block) print name "|" path }
    ' "$1"
}

enumerate_targets() {
    member_dirs=$(workspace_member_dirs)
    if [ -z "$member_dirs" ]; then
        for d in crates/*; do [ -f "$d/Cargo.toml" ] && printf '%s\n' "$d"; done
    else
        printf '%s\n' "$member_dirs"
    fi | while IFS= read -r member; do
        [ -f "$member/Cargo.toml" ] || continue
        toml=$member/Cargo.toml
        pkg=$(cargo_pkg_name "$toml")
        [ -n "$pkg" ] || continue
        lib_name=$(printf '%s' "$pkg" | tr '-' '_')
        has_lib=0
        if grep -qE '^\[lib\][[:space:]]*$' "$toml"; then
            has_lib=1
            explicit_lib=$(explicit_targets "$toml" '[lib]' | head -n 1)
            case "$explicit_lib" in '' | '|') ;; *) lib_name=${explicit_lib%%|*} ;; esac
            printf '%s\tlib\t%s\n' "$pkg" "$lib_name"
        elif [ -f "$member/src/lib.rs" ]; then
            has_lib=1
            printf '%s\tlib\t%s\n' "$pkg" "$lib_name"
        fi
        [ "$has_lib" -ne 1 ] || printf '%s\tdoc\t%s\n' "$pkg" "$lib_name"
        explicit_targets "$toml" '[[bin]]' | while IFS='|' read -r bin_name _bin_path; do
            [ -n "$bin_name" ] && printf '%s\tbin\t%s\n' "$pkg" "$bin_name"
        done
        if [ -f "$member/src/main.rs" ] && ! grep -qE '^\[\[bin\]\][[:space:]]*$' "$toml"; then
            printf '%s\tbin\t%s\n' "$pkg" "$pkg"
        fi
        explicit_targets "$toml" '[[test]]' | while IFS='|' read -r test_name _test_path; do
            [ -n "$test_name" ] && printf '%s\ttest\t%s\n' "$pkg" "$test_name"
        done
        for test_file in "$member"/tests/*.rs; do
            [ -f "$test_file" ] || continue
            printf '%s\ttest\t%s\n' "$pkg" "$(basename "$test_file" .rs)"
        done
        for test_file in "$member"/tests/*/main.rs; do
            [ -f "$test_file" ] || continue
            printf '%s\ttest\t%s\n' "$pkg" "$(basename "$(dirname "$test_file")")"
        done
    done
}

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

assign_shards_weighted() {
    n=$1 weights=$2
    awk -F "$TAB" -v wf="$weights" '
        BEGIN {
            while ((getline line < wf) > 0) {
                if (line == "" || line ~ /^[[:space:]]*#/) continue
                nf = split(line, f, "\t")
                if (nf == 4 && f[4] ~ /^[1-9][0-9]*$/) w[f[1] SUBSEP f[2] SUBSEP f[3]] = f[4]
            }
            close(wf)
        }
        {
            if ($1 == "") next
            k = $1 SUBSEP $2 SUBSEP $3
            wv = (k in w) ? w[k] : 1
            printf "%s\t%s\t%s\t%s\n", wv, $1, $2, $3
        }
    ' | LC_ALL=C sort -t "$TAB" -k1,1nr -k2,2r -k3,3r -k4,4r |
        awk -F "$TAB" -v n="$n" '
            BEGIN { for (s = 1; s <= n; s++) load[s] = 0 }
            {
                best = 1
                for (s = 2; s <= n; s++) if (load[s] < load[best]) best = s
                load[best] += $1
                printf "%d\t%s\t%s\t%s\n", best, $2, $3, $4
            }
        ' | LC_ALL=C sort
}

resolve_scope() {
    SCOPE_MODE=workspace
    SCOPE_PKGS=""
    SCOPE_ARGS="--workspace"
    [ -n "${SPAWN_GATE_IMPACTED_CRATES-}" ] || return 0
    known_crates=$(awk '
        /^\[package\][[:space:]]*$/ { in_pkg = 1; next }
        /^\[/ { in_pkg = 0 }
        in_pkg && /^[[:space:]]*name[[:space:]]*=[[:space:]]*"[a-zA-Z0-9_-]+"/ {
            sub(/^[^"]*"/, ""); sub(/".*$/, ""); print
        }
    ' Cargo.toml crates/*/Cargo.toml 2>/dev/null || true)
    valid=1 pkgs="" args="" old_ifs=$IFS
    IFS=','
    for crate in $SPAWN_GATE_IMPACTED_CRATES; do
        case "$crate" in "" | *[!a-zA-Z0-9_-]*) valid=0; break ;; esac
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
}

scope_filter_rows() {
    while IFS=$TAB read -r pkg kind name; do
        if [ "$SCOPE_MODE" = workspace ]; then
            printf '%s%s%s%s%s\n' "$pkg" "$TAB" "$kind" "$TAB" "$name"
        else
            case "$SCOPE_PKGS" in *" $pkg "*) printf '%s%s%s%s%s\n' "$pkg" "$TAB" "$kind" "$TAB" "$name" ;; esac
        fi
    done
}

emit_plan() {
    if [ -n "${weights_file-}" ] && [ -f "$weights_file" ] && [ -r "$weights_file" ]; then
        enumerate_targets | scope_filter_rows | LC_ALL=C sort |
            assign_shards_weighted "$1" "$weights_file"
        return 0
    fi
    if [ -n "${weights_file-}" ]; then
        echo "check-tests: weights file '$weights_file' is unreadable; using round-robin sharding" >&2
    fi
    enumerate_targets | scope_filter_rows | LC_ALL=C sort | assign_shards "$1"
}

run_target() {
    pkg=$1 kind=$2 name=$3
    if [ -n "$exe" ]; then
        [ -z "${toolchain_bin-}" ] || PATH="$toolchain_bin:$PATH"
        cd "$crate" || return 2
        "$exe"
        status=$?
        if [ "$status" -ne 0 ] && [ "$status" -ne 101 ]; then
            printf "error: test failed, to rerun pass \`-p %s --%s %s\`\n" "$pkg" "$kind" "$name"
            printf "process didn't exit successfully: %s (exit status: %s)\n" "$exe" "$status"
        fi
        return "$status"
    fi
    case "$kind" in
    lib) cargo test --locked -p "$pkg" --lib --no-fail-fast ;;
    bin) cargo test --locked -p "$pkg" --bin "$name" --no-fail-fast ;;
    test) cargo test --locked -p "$pkg" --test "$name" --no-fail-fast ;;
    doc) cargo test --locked -p "$pkg" --doc --no-fail-fast ;;
    docs)
        # One Cargo invocation preserves workspace features. Time each rustdoc
        # from its Cargo heading so the next plan still has per-crate weights.
        # shellcheck disable=SC2086
        python3 -I - "$s" "$work/targets" $SCOPE_ARGS <<'PYDOC'
import subprocess, sys, time
docs = {name: pkg for _, pkg, kind, name in (line.split() for line in open(sys.argv[2])) if kind == "doc"}
cmd = ["cargo", "test", "--locked", "--doc", "--no-fail-fast", *sys.argv[3:]]
with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as cargo:
    name = None
    for line in cargo.stdout:
        fields = line.split()
        if len(fields) == 2 and fields[0] == "Doc-tests" and fields[1] in docs:
            name, start = fields[1], time.monotonic()
        print(line, end="")
        if name and line.startswith("test result: ok."):
            ms = round((time.monotonic() - start) * 1000)
            print(f"=== shard {sys.argv[1]} target {docs.pop(name)}/doc/{name} rc=0 wall_ms={ms} ===")
            name = None
    sys.exit(cargo.wait())
PYDOC
        ;;
    *) echo "check-tests: unknown plan target kind: $kind" >&2; return 2 ;;
    esac
}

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

aggregate_failures() {
    for log in "$@"; do awk -f "$awk_failed" "$log"; done
}

verified_lines() {
    awk '/^test [A-Za-z0-9_:-]+ \.\.\. ok$/ { print $2 }' "$@" | LC_ALL=C sort -u |
        awk '{ line = (n == 0) ? ("VERIFIED_TESTS " $0) : (line " " $0); n++; if (n == 40) { print line; n = 0 } }
             END { if (n > 0) print line }'
    awk '
        /^=== shard [0-9]+ target [^ ]+ start / { cur = $5; cur_ok = 0; doc_ok = 0; next }
        /^[[:space:]]*Doc-tests / { doc_ok = 0; next }
        /^test .+ \.\.\. ok$/ { cur_ok++; doc_ok++; next }
        /^=== shard [0-9]+ target [^/]+\/(lib|bin|test|doc)\/[^ ]+ rc=0 / {
            if ($5 ~ /\/doc\//) {
                if (doc_ok > 0) {
                    t = $5; gsub(/\//, "::", t)
                    print "cargo-target::" t
                }
                doc_ok = 0
            } else if ($5 == cur && cur_ok > 0) {
                t = $5; gsub(/\//, "::", t)
                print "cargo-target::" t
                cur = ""; cur_ok = 0
            }
        }
    ' "$@" | LC_ALL=C sort -u |
        awk '{ line = (n == 0) ? ("VERIFIED_TESTS " $0) : (line " " $0); n++; if (n == 40) { print line; n = 0 } }
             END { if (n > 0) print line }'
}

now_ms() {
    _t=$(date +%s%3N 2>/dev/null || :)
    case "$_t" in '' | *[!0-9]*) printf '%s000\n' "$(date +%s)" ;; *) printf '%s\n' "$_t" ;; esac
}

shard_worker() {
    s=$1 plan=$2 log=$3 rcfile=$4 td=$5 run_url=$6
    set +e
    if ! mkdir -m 700 "$td" 2>/dev/null; then
        echo "check-tests: shard $s: cannot create per-shard TMPDIR $td" >&2
        echo 2 >"$rcfile"
        return 0
    fi
    if [ -z "${RUST_TEST_THREADS+x}" ]; then
        RUST_TEST_THREADS=$(( $(nproc 2>/dev/null || echo 2) / shards ))
        [ "$RUST_TEST_THREADS" -ge 2 ] || RUST_TEST_THREADS=2
        [ "$RUST_TEST_THREADS" -le 8 ] || RUST_TEST_THREADS=8
        export RUST_TEST_THREADS
    fi
    : >"$log"
    start_ms=$(date +%s%3N)
    shard_rc=0
    while IFS=$TAB read -r ps pkg kind name crate exe; do
        [ "$ps" = "$s" ] || continue
        [ -n "$pkg" ] || continue
        target_start_ms=$(now_ms)
        {
            echo "=== shard $s target $pkg/$kind/$name start $(date -u +%FT%TZ) ==="
            (
                export SPAWN_TEST_DATABASE_URL="$run_url" TMPDIR="$td"
                run_target "$pkg" "$kind" "$name"
            )
            trc=$?
            target_end_ms=$(now_ms)
            echo "=== shard $s target $pkg/$kind/$name rc=$trc wall_ms=$((target_end_ms - target_start_ms)) ==="
        } >>"$log" 2>&1
        [ "$trc" -eq 0 ] || [ "$shard_rc" -ne 0 ] || shard_rc=$trc
    done <"$plan"
    echo "$shard_rc" >"$rcfile"
    find "$td" -mindepth 1 -maxdepth 1 -printf '%f\n' 2>/dev/null | LC_ALL=C sort >"$log.scratch"
    end_ms=$(date +%s%3N)
    echo "check-tests: shard $s done wall_ms=$((end_ms - start_ms)) rc=$shard_rc totals: $(sum_result_totals "$log")" >&2
    return 0
}

added() { printf '%s\n' "$2" | grep -vxF -f "$1" | grep . | head -n 12 | tr '\n' ' '; }

check_scratch_dir() {
    dir=$1 label=$2
    left=$(find "$dir" -mindepth 1 -maxdepth 1 -printf '%f\n' 2>/dev/null | LC_ALL=C sort)
    if [ -n "$left" ]; then
        count=$(printf '%s\n' "$left" | grep -c .)
        size=$(du -sh "$dir" 2>/dev/null | cut -f1)
        printf 'FAILED leftover-scratch: %s left %s entries (%s) in its TMPDIR, which every test removes whatever the name: %s\n' \
            "$label" "$count" "$size" "$(printf '%s\n' "$left" | head -n 12 | tr '\n' ' ')"
        LEFTOVER=1
    fi
}

check_schema_public() {
    now=$(schemas)
    if [ -n "$(added "$work/schemas" "$now")" ]; then
        printf 'FAILED leftover-schema: a passing cargo test --workspace left schemas in its test database, which every case drops whatever the name: %s\n' \
            "$(added "$work/schemas" "$now")"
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
    toolchain_bin=$(rustc --print sysroot 2>/dev/null || true)
    if [ -n "$toolchain_bin" ] && [ -d "$toolchain_bin/bin" ]; then
        toolchain_bin=$toolchain_bin/bin
    else
        toolchain_bin=""
    fi
    run_url="$server_url/$db${pg_url_query:+?$pg_url_query}"
    echo "check-tests: unsharded run (SPAWN_CHECK_TESTS_SHARDS=1): one cargo test invocation over the resolved scope" >&2
    # shellcheck disable=SC2086
    if ! SPAWN_TEST_DATABASE_URL="$run_url" TMPDIR="$scratch" \
        cargo test $SCOPE_ARGS --no-fail-fast --locked >"$log" 2>&1; then
        aggregate_failures "$log"
        grep -E 'FAILED|panicked|^error' -A5 "$log" | head -n 40
        exit 1
    fi
    LEFTOVER=0
    check_scratch_dir "$scratch" "a passing cargo test --workspace"
    check_schema_public
    [ "$LEFTOVER" -eq 0 ] || exit 1
    verified_lines "$log"
    echo "check-tests: unsharded run OK, totals: $(sum_result_totals "$log")" >&2
}

run_sharded() {
    plan=$work/plan.tsv
    emit_plan "$shards" >"$work/targets"
    # Use the exact workspace test binaries Cargo built. Re-resolving each -p
    # changes feature unification and serializes shards on Cargo's target lock.
    # Doctests and targets without a test executable still go through Cargo.
    python3 -I - "$work/artifacts" "$work/targets" >"$plan" <<'PY'
import json, os, sys
binaries = {}
for line in open(sys.argv[1]):
    a = json.loads(line)
    if a.get("executable") and a["profile"]["test"]:
        root = os.path.dirname(a["manifest_path"])
        pkg = a["package_id"].rsplit("#", 1)[-1].rpartition("@")[0] or os.path.basename(root)
        target = a["target"]
        binaries[pkg, target["kind"][0], target["name"]] = (root, a["executable"])
grouped = False
for line in open(sys.argv[2]):
    row = line.rstrip("\n").split("\t")
    if binaries and row[2] == "doc":
        if not grouped:
            print(row[0], "scope", "docs", "all", sep="\t")
            grouped = True
        continue
    print(*row, *binaries.get(tuple(row[1:]), ()), sep="\t")
PY
    plan_n=$(wc -l <"$work/targets")
    [ "$plan_n" -ge 1 ] || harness "the shard partition is empty: no test targets in the resolved scope"
    active=$(cut -f1 "$plan" | LC_ALL=C sort -nu | wc -l)
    ids=$(cut -f1 "$plan" | LC_ALL=C sort -n | uniq | tr '\n' ' ')
    echo "check-tests: sharding $plan_n test targets into $active shard(s) (requested $shards); assignment: $(printf '%s' "$ids" | tr ' ' ',')" >&2
    toolchain_bin=$(rustc --print sysroot 2>/dev/null || true)
    if [ -n "$toolchain_bin" ] && [ -d "$toolchain_bin/bin" ]; then
        toolchain_bin=$toolchain_bin/bin
    else
        toolchain_bin=""
    fi
    run_url="$server_url/$db${pg_url_query:+?$pg_url_query}"
    SHARD_PIDS=""
    for s in $ids; do
        shard_worker "$s" "$plan" "$work/shard-$s.log" "$work/shard-$s.rc" "$scratch/shard-$s" "$run_url" &
        SHARD_PIDS="$SHARD_PIDS $!"
    done
    for p in $SHARD_PIDS; do wait "$p" || true; done
    test_failed=0
    for s in $ids; do
        rcfile=$work/shard-$s.rc
        if [ ! -s "$rcfile" ] || ! grep -qE '^[0-9]+$' "$rcfile"; then
            harness "shard $s produced no result (worker infrastructure failure)"
        fi
        [ "$(cat "$rcfile")" -eq 0 ] || test_failed=1
    done
    : >"$work/failures.agg"
    for s in $ids; do awk -f "$awk_failed" "$work/shard-$s.log" >>"$work/failures.agg"; done
    cat "$work/failures.agg"
    if [ "$test_failed" -ne 0 ]; then
        # shellcheck disable=SC2086
        grep -E 'FAILED|panicked|^error' -A5 $work/shard-*.log | head -n 40 || true
        exit 1
    fi
    LEFTOVER=0
    for s in $ids; do check_scratch_dir "$scratch/shard-$s" "shard $s of $active"; done
    check_schema_public
    [ "$LEFTOVER" -eq 0 ] || exit 1
    # shellcheck disable=SC2086
    verified_lines $work/shard-*.log
    # shellcheck disable=SC2086
    echo "check-tests: sharded run OK: $active shards, $plan_n targets, totals: $(sum_result_totals $work/shard-*.log)" >&2
    [ -z "${SPAWN_CHECK_TESTS_WEIGHTS_OUT-}" ] || export_weights
}

export_weights() { # the passing targets' wall_ms (>= 1), for the next run's weighted plan
    # shellcheck disable=SC2086
    awk -v OFS="$TAB" '/^=== shard [0-9]+ target [^/]+\/(lib|bin|test|doc)\/[^ ]+ rc=0 wall_ms=[0-9]+ ===$/ {
        split($5, t, "/"); ms = substr($7, 9) + 0
        print t[1], t[2], t[3], (ms < 1 ? 1 : ms)
    }' $work/shard-*.log >"$work/weights.new" || return 0
    # Written in place: the path may be a single bind-mounted file, which mv cannot replace.
    cat "$work/weights.new" >"$SPAWN_CHECK_TESTS_WEIGHTS_OUT" 2>/dev/null ||
        echo "check-tests: could not write the target weights to $SPAWN_CHECK_TESTS_WEIGHTS_OUT" >&2
}

main() {
    shards=${SPAWN_CHECK_TESTS_SHARDS:-2}
    weights_file=${SPAWN_CHECK_TESTS_WEIGHTS-}
    valid_shards "$shards" || harness "SPAWN_CHECK_TESTS_SHARDS must be an integer from 1 to 8, got '$shards'"
    [ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "the database tests need SPAWN_TEST_DATABASE_URL; they do not skip"
    for tool in cargo psql od find du awk; do
        command -v "$tool" >/dev/null 2>&1 || harness "$tool is not installed"
    done
    # shellcheck source=scripts/pg-url.sh
    . "$controller/scripts/pg-url.sh"
    pg_url_export "$SPAWN_TEST_DATABASE_URL" || harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
    server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
    work=$(mktemp -d)
    pg_err=$work/pg.err
    scratch=$(mktemp -d)
    db="" SHARD_PIDS=""
    cleanup() {
        set +e
        chmod -R u+rwX "$scratch" 2>/dev/null || true
        python3 -I -c 'import shutil, sys
for p in sys.argv[1:]: shutil.rmtree(p, ignore_errors=True)' "$work" "$scratch"
        [ -z "$db" ] || sh "$controller/scripts/blackbox/scenario-db.sh" drop "$db" >/dev/null 2>&1 || true
    }
    trap cleanup EXIT
    on_signal() {
        set +e
        # shellcheck disable=SC2086
        [ -z "$SHARD_PIDS" ] || kill $SHARD_PIDS 2>/dev/null || true
        wait 2>/dev/null || true
        exit 130
    }
    trap on_signal INT TERM
    name="check_tests_$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
    sh "$controller/scripts/blackbox/scenario-db.sh" sweep "check_tests_" >/dev/null 2>&1 || true
    sh "$controller/scripts/blackbox/scenario-db.sh" sweep "spawn_db_" >/dev/null 2>&1 || true
    psql -d postgres -qtAc "create database $name" >/dev/null 2>"$pg_err" ||
        harness "cannot create the run's database: $(head -c 300 "$pg_err")"
    db=$name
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
    echo "check-tests: building all test binaries once (cargo test --no-run --locked)" >&2
    # shellcheck disable=SC2086
    if ! cargo test --quiet $SCOPE_ARGS --no-run --locked --message-format=json-render-diagnostics \
        >"$work/artifacts" 2>"$work/build.log"; then
        grep -hE '^error' -A5 "$work/build.log" "$work/artifacts" | head -n 40
        exit 1
    fi
    case " $SCOPE_ARGS " in
    *" --workspace "* | *" spawn-cli "*)
        if [ -s "$work/artifacts" ] && [ -f crates/spawn-hc/Cargo.toml ]; then
            if ! cargo build --quiet --locked -p spawn-hc --bin spawn-hc >"$work/hc.log" 2>&1; then
                grep -E '^error' -A5 "$work/hc.log" | head -n 40
                exit 1
            fi
        fi
        ;;
    esac
    if [ "$shards" -eq 1 ]; then run_legacy; else run_sharded; fi
}

if [ "${1-}" = "--print-plan" ]; then
    shift
    plan_n=""
    weights_file=${SPAWN_CHECK_TESTS_WEIGHTS-}
    while [ "$#" -gt 0 ]; do
        case "$1" in
        --weights)
            [ "$#" -ge 2 ] || { echo "check-tests: --weights needs a file" >&2; exit 2; }
            weights_file=$2
            shift 2
            ;;
        --weights=*)
            weights_file=${1#--weights=}
            shift
            ;;
        *)
            [ -z "$plan_n" ] || { echo "check-tests: --print-plan takes one shard count" >&2; exit 2; }
            plan_n=$1
            shift
            ;;
        esac
    done
    [ -n "$plan_n" ] || plan_n=${SPAWN_CHECK_TESTS_SHARDS:-2}
    valid_shards "$plan_n" || { echo "check-tests: --print-plan needs a shard count from 1 to 8, got '$plan_n'" >&2; exit 2; }
    resolve_scope
    emit_plan "$plan_n"
    exit 0
fi
if [ "${1-}" = "--aggregate-failures" ]; then
    shift
    [ "$#" -ge 1 ] || { echo "usage: check-tests.sh --aggregate-failures <log>..." >&2; exit 2; }
    aggregate_failures "$@"
    exit 0
fi

main "$@"
