#!/usr/bin/env bash
# Focused verification for the R4 check-tests sharding landed in
# rsi/scenarios/check-tests.sh (issue #554, FINAL-R4-ADJUDICATION 2026-12-05).
#
# It is hermetic: it does not need PostgreSQL, a built workspace or the
# gate. Four groups of checks:
#
#   A. Partition contract. `check-tests.sh --print-plan N` must emit a
#      deterministic `<shard>\t<pkg>\t<kind>\t<name>` plan whose target set
#      is exactly the cargo test set (`cargo metadata` lib/bin/test targets
#      plus one doctest `doc` row per library), with every target assigned
#      to EXACTLY one shard (zero overlap, zero omission), every requested
#      shard non-empty and the stable round-robin rule
#      (sorted index i -> shard i%N+1). Checked for N=1,2,4 and the
#      unset default (2); plans are byte-deterministic; bad counts exit 2.
#
#   B. Aggregation. The `--aggregate-failures` seam runs
#      scripts/rsi/failed-tests.awk over several shard logs in order and
#      must extract Rust panics, Python-backed unittest failures and
#      CRASHED binary lines exactly as the gate's reader expects.
#
#   C. Exit codes end to end. The real check-tests.sh runs against fake
#      cargo/psql on PATH in a throwaway workspace layout: an all-green
#      sharded run exits 0 and prints VERIFIED_TESTS; one injected target
#      failure is aggregated across shards and exits 1 with the exact
#      `FAILED <test>: <message>` line; a database-creation failure is a
#      harness error and exits 2.
#
#   D. Exactly-once mutation proof. Byte copies of check-tests.sh in the
#      temp dir receive (1) a dropped-shard mutation (every row collapses to
#      shard 1) and (2) a duplicate/cross-bleed mutation (every row is also
#      printed into shard 2). Each mutant's plan MUST make the partition
#      validator fail (RED, exit != 0); the pristine script's plan stays
#      GREEN and the real leased file is never modified (sha256 unchanged).
#      The same three-state proof is meant to be run against the real file
#      by the author before commit (see the PR notes); this loop carries it
#      for every future run on safe copies.
#
# Usage: bash scripts/rsi/test-check-tests-sharding.sh
#
# Needs bash, coreutils, awk, python3 (stdlib only, run with -I), and cargo
# for the Group A oracle (CARGO=/path/to/cargo overrides). Run with a
# private TMPDIR on a data disk when building nothing else is involved;
# this harness itself builds nothing.
set -u

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/../.." && pwd)
CHECK="$REPO_ROOT/rsi/scenarios/check-tests.sh"
CARGO_BIN=${CARGO:-cargo}

CHECKS=0
FAILS=0
SECTION=""

section() {
    SECTION=$1
    echo
    echo "== $SECTION =="
}

ok() {
    CHECKS=$((CHECKS + 1))
    echo "  ok - $*"
}

bad() {
    FAILS=$((FAILS + 1))
    echo "  FAIL - [$SECTION] $*" >&2
}

# assert_contains <desc> <file> <needle>: fixed-string grep must find needle.
assert_contains() {
    desc=$1
    file=$2
    needle=$3
    if grep -Fq -- "$needle" "$file" 2>/dev/null; then
        ok "$desc"
    else
        bad "$desc: expected to find $(printf '%q' "$needle") in $file"
        echo "    --- file contents ---" >&2
        sed 's/^/    | /' "$file" >&2 2>/dev/null || true
    fi
}

TMP_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/test-check-tests-sharding.XXXXXX")
chmod 700 "$TMP_ROOT" 2>/dev/null || true
cleanup() {
    python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' \
        "$TMP_ROOT" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

if [ ! -f "$CHECK" ]; then
    echo "test-check-tests-sharding: cannot find $CHECK" >&2
    exit 2
fi
if ! command -v python3 >/dev/null 2>&1; then
    echo "test-check-tests-sharding: python3 is required for the oracle and mutation loop" >&2
    exit 2
fi
if ! command -v "$CARGO_BIN" >/dev/null 2>&1; then
    echo "test-check-tests-sharding: cargo not found (set CARGO=/path/to/cargo); the partition oracle needs it" >&2
    exit 2
fi

REAL_SHA_BEFORE=$(sha256sum "$CHECK" | cut -d' ' -f1)

# ---------------------------------------------------------------------------
# The partition validator (python3 -I, stdlib only). Recomputes the cargo
# target oracle independently of the shell scanner and checks a plan file.
# ---------------------------------------------------------------------------
cat >"$TMP_ROOT/validate_plan.py" <<'PYEOF'
#!/usr/bin/env python3
"""Validate a check-tests.sh --print-plan TSV against the cargo target set."""
import json
import subprocess
import sys

plan_path, n_str, repo_root, cargo_bin = sys.argv[1:5]
n = int(n_str)

meta = json.loads(
    subprocess.run(
        [cargo_bin, "metadata", "--no-deps", "--format-version", "1"],
        cwd=repo_root, capture_output=True, text=True, check=True,
    ).stdout
)
workspace = set(meta["workspace_members"])
oracle = set()
for pkg in meta["packages"]:
    if pkg["id"] not in workspace:
        continue
    for target in pkg["targets"]:
        kinds = target["kind"]
        key = (pkg["name"], None, target["name"])  # kind filled below
        if "lib" in kinds:
            oracle.add((pkg["name"], "lib", target["name"]))
            # Doctests are a separate rustdoc harness, one --doc row per lib.
            oracle.add((pkg["name"], "doc", target["name"]))
        elif "bin" in kinds:
            oracle.add((pkg["name"], "bin", target["name"]))
        elif "test" in kinds:
            oracle.add((pkg["name"], "test", target["name"]))

rows = []
with open(plan_path, encoding="utf-8") as fh:
    for lineno, line in enumerate(fh, 1):
        line = line.rstrip("\n")
        if not line:
            continue
        parts = line.split("\t")
        if len(parts) != 4:
            print(f"VALIDATE_FAIL {plan_path}:{lineno}: expected 4 tab fields, got {len(parts)}: {line!r}")
            sys.exit(1)
        shard_s, pkg, kind, name = parts
        if not (shard_s.isdigit() and 1 <= int(shard_s) <= n):
            print(f"VALIDATE_FAIL {plan_path}:{lineno}: shard {shard_s!r} outside 1..{n}")
            sys.exit(1)
        rows.append((int(shard_s), pkg, kind, name))

plan_keys = [(pkg, kind, name) for _s, pkg, kind, name in rows]
plan_set = set(plan_keys)

errors = []
missing = sorted(oracle - plan_set)
extra = sorted(plan_set - oracle)
if missing:
    errors.append(f"missing targets (omission): {missing}")
if extra:
    errors.append(f"extra targets (not cargo default test set): {extra}")

seen = {}
overlap = []
for key in plan_keys:
    seen[key] = seen.get(key, 0) + 1
for key, count in seen.items():
    if count != 1:
        overlap.append((key, count))
if overlap:
    shown = ", ".join(f"{key} x{count}" for key, count in overlap[:5])
    more = f" (+{len(overlap) - 5} more)" if len(overlap) > 5 else ""
    errors.append(f"targets assigned more than once (overlap/cross-bleed, {len(overlap)} key(s)): {shown}{more}")

shards_present = sorted({s for s, *_ in rows})
if shards_present != list(range(1, n + 1)):
    errors.append(f"shard ids present {shards_present} != 1..{n} (a shard is empty/dropped)")

# The assignment must be the stable round-robin over the LC_ALL=C-sorted
# target list: sorted index i (0-based) -> shard i % n + 1.
ordered = sorted((pkg, kind, name) for _s, pkg, kind, name in rows)
expected_shard = {key: i % n + 1 for i, key in enumerate(ordered)}
for shard, pkg, kind, name in rows:
    if expected_shard[(pkg, kind, name)] != shard:
        errors.append(
            f"assignment not round-robin: {(pkg, kind, name)} in shard {shard}, "
            f"expected {expected_shard[(pkg, kind, name)]}"
        )
        break

if errors:
    for err in errors:
        print(f"VALIDATE_FAIL n={n} rows={len(rows)}: {err}")
    sys.exit(1)

print(f"VALIDATE_OK n={n} rows={len(rows)} shards={shards_present} "
      f"oracle={len(oracle)} zero-overlap exact-coverage round-robin")
PYEOF

validate_plan() {
    plan_file=$1
    n=$2
    python3 -I "$TMP_ROOT/validate_plan.py" "$plan_file" "$n" "$REPO_ROOT" "$CARGO_BIN"
}

# ---------------------------------------------------------------------------
# Group A: partition contract on the real script.
# ---------------------------------------------------------------------------
section "A. deterministic 100%-coverage zero-overlap partition"

for n in 1 2 4; do
    (cd "$REPO_ROOT" && sh "$CHECK" --print-plan "$n") >"$TMP_ROOT/plan-$n.tsv" 2>"$TMP_ROOT/plan-$n.err" || {
        bad "print-plan $n exited nonzero: $(cat "$TMP_ROOT/plan-$n.err")"
        continue
    }
    if vout=$(validate_plan "$TMP_ROOT/plan-$n.tsv" "$n" 2>&1); then
        ok "n=$n: $vout"
    else
        bad "n=$n partition validation: $vout"
    fi
done

(cd "$REPO_ROOT" && env -u SPAWN_CHECK_TESTS_SHARDS sh "$CHECK" --print-plan) \
    >"$TMP_ROOT/plan-default.tsv" 2>"$TMP_ROOT/plan-default.err" || bad "default print-plan failed"
if vout=$(validate_plan "$TMP_ROOT/plan-default.tsv" 2 2>&1); then
    ok "unset SPAWN_CHECK_TESTS_SHARDS defaults to 2 shards: $vout"
else
    bad "default partition validation: $vout"
fi

(cd "$REPO_ROOT" && sh "$CHECK" --print-plan 2) | sha256sum >"$TMP_ROOT/hash-1"
(cd "$REPO_ROOT" && sh "$CHECK" --print-plan 2) | sha256sum >"$TMP_ROOT/hash-2"
if cmp -s "$TMP_ROOT/hash-1" "$TMP_ROOT/hash-2"; then
    ok "plan is byte-deterministic across runs ($(cut -d' ' -f1 "$TMP_ROOT/hash-1")"
else
    bad "plan differs between identical runs"
fi

rc=0
(cd "$REPO_ROOT" && sh "$CHECK" --print-plan 0) >"$TMP_ROOT/bad0.out" 2>&1 || rc=$?
[ "$rc" -eq 2 ] && ok "--print-plan 0 exits 2 (harness error)" || bad "--print-plan 0 rc=$rc (want 2)"

rc=0
(cd "$REPO_ROOT" && sh "$CHECK" --print-plan abc) >"$TMP_ROOT/badabc.out" 2>&1 || rc=$?
[ "$rc" -eq 2 ] && ok "--print-plan abc exits 2" || bad "--print-plan abc rc=$rc (want 2)"

rc=0
(cd "$REPO_ROOT" && SPAWN_CHECK_TESTS_SHARDS=0 sh "$CHECK") >"$TMP_ROOT/badenv.out" 2>&1 || rc=$?
[ "$rc" -eq 2 ] && ok "main run with SPAWN_CHECK_TESTS_SHARDS=0 exits 2 before any DB need" \
    || bad "main with bad shards rc=$rc (want 2)"

rc=0
(cd "$REPO_ROOT" && env -u SPAWN_TEST_DATABASE_URL sh "$CHECK") >"$TMP_ROOT/nourl.out" 2>&1 || rc=$?
[ "$rc" -eq 2 ] && ok "missing SPAWN_TEST_DATABASE_URL exits 2" || bad "missing URL rc=$rc (want 2)"

# ---------------------------------------------------------------------------
# Group B: aggregation of shard logs and FAILED extraction.
# ---------------------------------------------------------------------------
section "B. shard output aggregation and FAILED extraction"

cat >"$TMP_ROOT/shard-1.log" <<'EOF'
     Running unittests src/lib.rs (target/debug/deps/foo-hash)
test foo::passing_one ... ok

---- foo::baz stdout ----
thread 'foo::baz' panicked at crates/foo/tests/x.rs:42:9:
assertion failed: left == right
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

test foo::baz ... FAILED

failures:
    foo::baz

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
error: test failed, to rerun pass `-p foo --test x`
EOF

cat >"$TMP_ROOT/shard-2.log" <<'EOF'
running 2 tests
error: test failed, to rerun pass `-p a --lib`

Caused by:
  process didn't exit successfully: `/x/target/debug/deps/a-d4b1 --quiet` (signal: 6, SIGABRT: process abort signal)

---- relay_self_test stdout ----
thread 'relay_self_test' panicked at crates/spawn-cli/tests/model_relay.rs:17:5:

..F.
======================================================================
FAIL: test_x (__main__.RelayTest.test_x)
----------------------------------------------------------------------
Traceback (most recent call last):
  File "model-relay-test.py", line 3, in test_x
AssertionError: 0.71 not less than 0.7

failures:
test result: FAILED. 0 passed; 1 failed
error: test failed, to rerun pass `-p spawn-cli --test model_relay`
EOF

sh "$CHECK" --aggregate-failures "$TMP_ROOT/shard-1.log" "$TMP_ROOT/shard-2.log" \
    >"$TMP_ROOT/agg.out" 2>"$TMP_ROOT/agg.err" || true

assert_contains "Rust panic FAILED line carries location and first message" \
    "$TMP_ROOT/agg.out" \
    'FAILED foo::baz: crates/foo/tests/x.rs:42:9: assertion failed: left == right'
assert_contains "Python-backed failure names the Python test and assertion" \
    "$TMP_ROOT/agg.out" \
    'FAILED relay_self_test: crates/spawn-cli/tests/model_relay.rs:17:5: FAIL: test_x (__main__.RelayTest.test_x): AssertionError: 0.71 not less than 0.7'
assert_contains "Python helper line is emitted before the FAILED line" \
    "$TMP_ROOT/agg.out" \
    '  in relay_self_test: AssertionError: 0.71 not less than 0.7'
assert_contains "aborted binary yields CRASHED with cargo target and status" \
    "$TMP_ROOT/agg.out" \
    'CRASHED -p a --lib: signal: 6, SIGABRT: process abort signal'

# Ordering: shard 1's FAILED line must precede shard 2's lines.
if grep -n 'FAILED foo::baz' "$TMP_ROOT/agg.out" | head -1 | cut -d: -f1 \
        | awk -v py="$(grep -n 'FAILED relay_self_test' "$TMP_ROOT/agg.out" | head -1 | cut -d: -f1)" '$1 < py { exit 0 } { exit 1 }'; then
    ok "aggregation preserves shard order (shard 1 before shard 2)"
else
    bad "aggregation order wrong: $(cat "$TMP_ROOT/agg.out")"
fi

# The seam must equal running failed-tests.awk per log and concatenating.
: >"$TMP_ROOT/agg-direct.out"
for log in "$TMP_ROOT/shard-1.log" "$TMP_ROOT/shard-2.log"; do
    awk -f "$REPO_ROOT/scripts/rsi/failed-tests.awk" "$log" >>"$TMP_ROOT/agg-direct.out"
done
if cmp -s "$TMP_ROOT/agg.out" "$TMP_ROOT/agg-direct.out"; then
    ok "--aggregate-failures is exactly the per-shard failed-tests.awk union"
else
    bad "--aggregate-failures differs from the direct awk union"
    diff -u "$TMP_ROOT/agg-direct.out" "$TMP_ROOT/agg.out" >&2 || true
fi

# ---------------------------------------------------------------------------
# Group C: end-to-end exit codes with fake cargo/psql (no PG, no build).
# ---------------------------------------------------------------------------
section "C. end-to-end exit codes with fake cargo and psql"

mkdir -p "$TMP_ROOT/bin" "$TMP_ROOT/e2e-tmp"
cat >"$TMP_ROOT/bin/psql" <<'EOF'
#!/bin/sh
# Stand-in for psql: every query succeeds with no rows. The create-database
# call can be made to fail via FAKE_PSQL_CREATE_FAIL.
case "$*" in
*"create database"*)
    if [ "${FAKE_PSQL_CREATE_FAIL-}" = 1 ]; then
        echo "psql: fake create database failure" >&2
        exit 1
    fi
    ;;
esac
exit 0
EOF
cat >"$TMP_ROOT/bin/cargo" <<'EOF'
#!/bin/sh
# Stand-in for cargo: the shared --no-run build always succeeds; test-target
# invocations print one passing libtest line. In FAKE_CARGO_MODE=fail the
# single spawn-kdf --lib target emits a deterministic panic and exits 101,
# so exactly one shard names the injected failure.
case " $* " in
*" --no-run "*) exit 0 ;;
esac
if [ "${FAKE_CARGO_MODE-}" = fail ]; then
    case " $* " in
    *" -p spawn-kdf "*)
        case " $* " in
        *" --lib "*)
            # A panicked test may retain scratch (the real failing
            # database_tests leave spawn-db-* dirs). The failure path must
            # report the test FAILED line and exit 1 WITHOUT scanning or
            # printing leftover-* lines, exactly like the legacy path.
            mkdir -p "$TMPDIR/fake-retained-scratch" 2>/dev/null || true
            printf 'retained\n' >"$TMPDIR/fake-retained-entry" 2>/dev/null || true
            cat <<'CARGOEOF'
---- fake_injected_failure stdout ----
thread 'fake_injected_failure' panicked at crates/spawn-kdf/src/lib.rs:10:5:
injected deterministic shard failure
test fake_injected_failure ... FAILED

failures:
    fake_injected_failure

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
CARGOEOF
            exit 101
            ;;
        esac
        ;;
    esac
fi
echo 'test fake_ok ... ok'
echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
exit 0
EOF
chmod 755 "$TMP_ROOT/bin/psql" "$TMP_ROOT/bin/cargo"

# C1: all green, 2 shards -> exit 0 and the VERIFIED_TESTS listing.
rc=0
(
    cd "$REPO_ROOT" &&
    env PATH="$TMP_ROOT/bin:/usr/local/bin:/usr/bin:/bin" \
        TMPDIR="$TMP_ROOT/e2e-tmp" \
        SPAWN_TEST_DATABASE_URL="postgres://u:p@127.0.0.1:59999/ct" \
        sh "$CHECK" >"$TMP_ROOT/e2e-green.out" 2>"$TMP_ROOT/e2e-green.err"
) || rc=$?
[ "$rc" -eq 0 ] && ok "green 2-shard run exits 0" || { bad "green run rc=$rc"; sed 's/^/    | /' "$TMP_ROOT/e2e-green.err" >&2 || true; }
assert_contains "green run prints the aggregated VERIFIED_TESTS line" \
    "$TMP_ROOT/e2e-green.out" 'VERIFIED_TESTS fake_ok'
assert_contains "green run reports the 2-shard summary on stderr" \
    "$TMP_ROOT/e2e-green.err" 'sharded run OK: 2 shards, 170 targets'

# C2: one injected target failure -> exit 1 with the exact FAILED line.
rc=0
(
    cd "$REPO_ROOT" &&
    env PATH="$TMP_ROOT/bin:/usr/local/bin:/usr/bin:/bin" \
        TMPDIR="$TMP_ROOT/e2e-tmp" \
        SPAWN_TEST_DATABASE_URL="postgres://u:p@127.0.0.1:59999/ct" \
        FAKE_CARGO_MODE=fail \
        sh "$CHECK" >"$TMP_ROOT/e2e-fail.out" 2>"$TMP_ROOT/e2e-fail.err"
) || rc=$?
[ "$rc" -eq 1 ] && ok "one shard target failure makes the run exit 1" || bad "fail run rc=$rc (want 1)"
assert_contains "cross-shard aggregation names the injected failure exactly" \
    "$TMP_ROOT/e2e-fail.out" \
    'FAILED fake_injected_failure: crates/spawn-kdf/src/lib.rs:10:5: injected deterministic shard failure'
if grep -q '^FAILED leftover-' "$TMP_ROOT/e2e-fail.out"; then
    bad "a failing test run must not emit leftover lines from the failure path"
else
    ok "failure path emits test FAILED lines only (leftover scan semantics preserved)"
fi

# C3: database creation failure -> harness error exit 2.
rc=0
(
    cd "$REPO_ROOT" &&
    env PATH="$TMP_ROOT/bin:/usr/local/bin:/usr/bin:/bin" \
        TMPDIR="$TMP_ROOT/e2e-tmp" \
        SPAWN_TEST_DATABASE_URL="postgres://u:p@127.0.0.1:59999/ct" \
        FAKE_PSQL_CREATE_FAIL=1 \
        sh "$CHECK" >"$TMP_ROOT/e2e-db.out" 2>"$TMP_ROOT/e2e-db.err"
) || rc=$?
[ "$rc" -eq 2 ] && ok "cannot create the run database exits 2" || bad "db-create failure rc=$rc (want 2)"
assert_contains "exit-2 path names the harness failure" \
    "$TMP_ROOT/e2e-db.err" 'cannot create the run'"'"'s database'

# C4: SHARDS=1 uses the legacy single-cargo path with the same fake tools.
rc=0
(
    cd "$REPO_ROOT" &&
    env PATH="$TMP_ROOT/bin:/usr/local/bin:/usr/bin:/bin" \
        TMPDIR="$TMP_ROOT/e2e-tmp" \
        SPAWN_TEST_DATABASE_URL="postgres://u:p@127.0.0.1:59999/ct" \
        SPAWN_CHECK_TESTS_SHARDS=1 \
        sh "$CHECK" >"$TMP_ROOT/e2e-one.out" 2>"$TMP_ROOT/e2e-one.err"
) || rc=$?
[ "$rc" -eq 0 ] && ok "SHARDS=1 legacy path exits 0" || bad "SHARDS=1 run rc=$rc"
assert_contains "legacy path prints VERIFIED_TESTS" "$TMP_ROOT/e2e-one.out" 'VERIFIED_TESTS fake_ok'
assert_contains "legacy path announces the unsharded invocation" \
    "$TMP_ROOT/e2e-one.err" 'unsharded run (SPAWN_CHECK_TESTS_SHARDS=1)'

# ---------------------------------------------------------------------------
# Group D: exactly-once mutation proof on byte copies.
# ---------------------------------------------------------------------------
section "D. exactly-once mutation proof (dropped-shard, duplicate-bleed)"

cat >"$TMP_ROOT/mutate.py" <<'PYEOF'
#!/usr/bin/env python3
"""Apply exactly one partition mutation to a byte copy of check-tests.sh."""
import sys

path, mode = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as fh:
    lines = fh.readlines()

out = []
applied = 0
for line in lines:
    out.append(line)
    if mode == "drop" and "shard=$((i % n + 1))" in line:
        out[-1] = line.replace("shard=$((i % n + 1))",
                                "shard=1  # MUTATION dropped-shard")
        applied += 1
    elif mode == "dup" and 'printf ' in line and '"$shard" "$TAB" "$pkg"' in line:
        indent = line[: len(line) - len(line.lstrip())]
        out.append(
            indent
            + "printf '%s%s%s%s%s%s%s\\n' \"2\" \"$TAB\" \"$pkg\" \"$TAB\" \"$kind\" \"$TAB\" \"$name\""
            + "  # MUTATION duplicate-bleed\n"
        )
        applied += 1

if applied != 1:
    print(f"mutate {mode}: applied {applied} times (expected exactly 1)", file=sys.stderr)
    sys.exit(2)
with open(path, "w", encoding="utf-8") as fh:
    fh.writelines(out)
print(f"mutate {mode}: exactly one point mutation applied")
PYEOF

mutation_proof() {
    mode=$1
    mutant="$TMP_ROOT/mut-$mode.sh"
    cp "$CHECK" "$mutant"
    chmod +x "$mutant"
    # Baseline: the pristine plan validates GREEN right before the mutation.
    (cd "$REPO_ROOT" && sh "$CHECK" --print-plan 2) >"$TMP_ROOT/base-plan.tsv"
    if validate_plan "$TMP_ROOT/base-plan.tsv" 2 >/dev/null 2>&1; then
        base_rc=0
    else
        base_rc=1
    fi
    [ "$base_rc" -eq 0 ] && ok "mutation $mode: baseline partition GREEN (rc=0)" \
        || bad "mutation $mode: baseline was not green"

    if ! python3 -I "$TMP_ROOT/mutate.py" "$mutant" "$mode" >"$TMP_ROOT/mut-$mode.patch" 2>&1; then
        bad "mutation $mode: mutator failed: $(cat "$TMP_ROOT/mut-$mode.patch")"
        return
    fi
    ok "mutation $mode: $(cat "$TMP_ROOT/mut-$mode.patch")"
    if ! dash -n "$mutant" 2>/dev/null; then
        bad "mutation $mode: mutant fails dash -n"
        return
    fi

    mrc=0
    (cd "$REPO_ROOT" && sh "$mutant" --print-plan 2) >"$TMP_ROOT/mut-$mode.tsv" 2>"$TMP_ROOT/mut-$mode.planerr" || mrc=$?
    [ "$mrc" -eq 0 ] && ok "mutation $mode: mutant still emits a plan (rc=0)" \
        || bad "mutation $mode: mutant plan emission rc=$mrc: $(cat "$TMP_ROOT/mut-$mode.planerr")"

    if vout=$(validate_plan "$TMP_ROOT/mut-$mode.tsv" 2 2>&1); then
        bad "mutation $mode: validator stayed GREEN on the mutant (mutation not caught)"
    else
        red_rc=$?
        ok "mutation $mode: partition check fails RED (validator rc=$red_rc): $(printf '%s' "$vout" | head -1)"
    fi

    # Revert = discard the byte copy; the pristine script's plan is GREEN again.
    (cd "$REPO_ROOT" && sh "$CHECK" --print-plan 2) >"$TMP_ROOT/revert-plan.tsv"
    if validate_plan "$TMP_ROOT/revert-plan.tsv" 2 >/dev/null 2>&1; then
        ok "mutation $mode: pristine script re-validates GREEN after revert (rc=0)"
    else
        bad "mutation $mode: pristine plan did not return to green"
    fi
}

mutation_proof drop
mutation_proof dup

REAL_SHA_AFTER=$(sha256sum "$CHECK" | cut -d' ' -f1)
if [ "$REAL_SHA_BEFORE" = "$REAL_SHA_AFTER" ]; then
    ok "the leased check-tests.sh was never modified by the copy-based mutation loop (sha256 unchanged)"
else
    bad "check-tests.sh sha changed during the harness run: $REAL_SHA_BEFORE -> $REAL_SHA_AFTER"
fi

# ---------------------------------------------------------------------------
# Summary.
# ---------------------------------------------------------------------------
echo
echo "test-check-tests-sharding: $CHECKS checks, $FAILS failures"
if [ "$FAILS" -ne 0 ]; then
    echo "test-check-tests-sharding: FAIL" >&2
    exit 1
fi
echo "test-check-tests-sharding: ALL CHECKS PASSED"
exit 0
