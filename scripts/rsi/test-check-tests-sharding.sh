#!/usr/bin/env bash
# Hermetic verification for R4 check-tests.sh sharding:
#   A. Deterministic 100%-coverage zero-overlap round-robin partition (N=1,2,4,default) + bad args.
#   B. Shard failure aggregation (--aggregate-failures) vs failed-tests.awk.
#   C. End-to-end exit codes (green 2-shard, injected failure, DB error, SHARDS=1) with fake cargo/psql.
#   D. Exactly-once mutation proof (dropped-shard, duplicate-bleed) on byte copies.
set -u

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
CHECK="$REPO_ROOT/rsi/scenarios/check-tests.sh"
CARGO_BIN=${CARGO:-cargo}
[ -f "$CHECK" ] && command -v python3 >/dev/null 2>&1 && command -v "$CARGO_BIN" >/dev/null 2>&1 || exit 2

CHECKS=0; FAILS=0
ok() { CHECKS=$((CHECKS + 1)); echo "  ok - $*"; }
bad() { FAILS=$((FAILS + 1)); echo "  FAIL - $*" >&2; }
assert_contains() {
    if grep -Fq -- "$3" "$2" 2>/dev/null; then ok "$1"
    else bad "$1: missing '$3' in $2"; fi
}

TMP_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/test-check-tests-sharding.XXXXXX")
trap 'python3 -I -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$TMP_ROOT" 2>/dev/null || true' EXIT INT TERM
REAL_SHA_BEFORE=$(sha256sum "$CHECK" | cut -d' ' -f1)

cat >"$TMP_ROOT/validate_plan.py" <<'PY'
import json, subprocess, sys
plan_path, n, repo_root, cargo_bin = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
meta = json.loads(subprocess.run([cargo_bin, "metadata", "--no-deps", "--format-version", "1"],
                                 cwd=repo_root, capture_output=True, text=True, check=True).stdout)
ws = set(meta["workspace_members"])
oracle = set()
for pkg in meta["packages"]:
    if pkg["id"] not in ws: continue
    for t in pkg["targets"]:
        k = t["kind"]
        if "lib" in k: oracle.update({(pkg["name"], "lib", t["name"]), (pkg["name"], "doc", t["name"])})
        elif "bin" in k: oracle.add((pkg["name"], "bin", t["name"]))
        elif "test" in k: oracle.add((pkg["name"], "test", t["name"]))
rows = []
for ln, line in enumerate(open(plan_path, encoding="utf-8"), 1):
    line = line.rstrip("\n")
    if not line: continue
    p = line.split("\t")
    if len(p) != 4 or not (p[0].isdigit() and 1 <= int(p[0]) <= n):
        sys.exit(f"VALIDATE_FAIL line {ln}: {line!r}")
    rows.append((int(p[0]), p[1], p[2], p[3]))
keys = [(p, k, nm) for _, p, k, nm in rows]
errs = []
if oracle - set(keys): errs.append(f"missing: {sorted(oracle - set(keys))[:5]}")
if set(keys) - oracle: errs.append(f"extra: {sorted(set(keys) - oracle)[:5]}")
if len(keys) != len(set(keys)): errs.append("duplicate/overlap target")
if sorted({s for s, *_ in rows}) != list(range(1, n + 1)): errs.append("empty/dropped shard")
exp = {k: i % n + 1 for i, k in enumerate(sorted(set(keys)))}
if any(exp[(p, k, nm)] != s for s, p, k, nm in rows): errs.append("not round-robin")
if errs: sys.exit("VALIDATE_FAIL: " + "; ".join(errs))
print(f"VALIDATE_OK n={n} rows={len(rows)} oracle={len(oracle)}")
PY
validate_plan() { python3 -I "$TMP_ROOT/validate_plan.py" "$1" "$2" "$REPO_ROOT" "$CARGO_BIN"; }

# A. Partition contract
for n in 1 2 4; do
    (cd "$REPO_ROOT" && sh "$CHECK" --print-plan "$n") >"$TMP_ROOT/plan-$n.tsv" 2>"$TMP_ROOT/plan-$n.err" \
        && vout=$(validate_plan "$TMP_ROOT/plan-$n.tsv" "$n" 2>&1) && ok "n=$n: $vout" || bad "n=$n failed"
done
(cd "$REPO_ROOT" && env -u SPAWN_CHECK_TESTS_SHARDS sh "$CHECK" --print-plan) >"$TMP_ROOT/plan-def.tsv" 2>&1 \
    && vout=$(validate_plan "$TMP_ROOT/plan-def.tsv" 2 2>&1) && ok "default=2: $vout" || bad "default failed"
cmp -s <(cd "$REPO_ROOT" && sh "$CHECK" --print-plan 2) <(cd "$REPO_ROOT" && sh "$CHECK" --print-plan 2) \
    && ok "plan byte-deterministic" || bad "plan non-deterministic"

for bad_case in "print-plan 0|--print-plan 0|" "print-plan abc|--print-plan abc|" "env shards=0||SPAWN_CHECK_TESTS_SHARDS=0" "missing DB url||UNSET_DB"; do
    IFS='|' read -r lbl arg envopt <<<"$bad_case"
    rc=0
    case "$envopt" in
        SPAWN_CHECK_TESTS_SHARDS=0) (cd "$REPO_ROOT" && SPAWN_CHECK_TESTS_SHARDS=0 sh "$CHECK") >/dev/null 2>&1 || rc=$? ;;
        UNSET_DB) (cd "$REPO_ROOT" && env -u SPAWN_TEST_DATABASE_URL sh "$CHECK") >/dev/null 2>&1 || rc=$? ;;
        *)
            # shellcheck disable=SC2086
            (cd "$REPO_ROOT" && sh "$CHECK" $arg) >/dev/null 2>&1 || rc=$? ;;
    esac
    [ "$rc" -eq 2 ] && ok "$lbl exits 2" || bad "$lbl rc=$rc (want 2)"
done

# B. Failure aggregation
cat >"$TMP_ROOT/s1.log" <<'EOF'
     Running unittests src/lib.rs (target/debug/deps/foo-hash)
test foo::passing_one ... ok
---- foo::baz stdout ----
thread 'foo::baz' panicked at crates/foo/tests/x.rs:42:9:
assertion failed: left == right
test foo::baz ... FAILED
test result: FAILED. 1 passed; 1 failed
EOF
cat >"$TMP_ROOT/s2.log" <<'EOF'
error: test failed, to rerun pass `-p a --lib`
Caused by:
  process didn't exit successfully: `/x/target/debug/deps/a-d4b1 --quiet` (signal: 6, SIGABRT: process abort signal)
---- relay_self_test stdout ----
thread 'relay_self_test' panicked at crates/spawn-cli/tests/model_relay.rs:17:5:
======================================================================
FAIL: test_x (__main__.RelayTest.test_x)
----------------------------------------------------------------------
AssertionError: 0.71 not less than 0.7
test result: FAILED. 0 passed; 1 failed
EOF
sh "$CHECK" --aggregate-failures "$TMP_ROOT/s1.log" "$TMP_ROOT/s2.log" >"$TMP_ROOT/agg.out" 2>&1 || true
assert_contains "Rust panic FAILED line" "$TMP_ROOT/agg.out" 'FAILED foo::baz: crates/foo/tests/x.rs:42:9: assertion failed: left == right'
assert_contains "Python FAILED line" "$TMP_ROOT/agg.out" 'FAILED relay_self_test: crates/spawn-cli/tests/model_relay.rs:17:5: FAIL: test_x (__main__.RelayTest.test_x): AssertionError: 0.71 not less than 0.7'
assert_contains "CRASHED line" "$TMP_ROOT/agg.out" 'CRASHED -p a --lib: signal: 6, SIGABRT: process abort signal'
cat <(awk -f "$REPO_ROOT/scripts/rsi/failed-tests.awk" "$TMP_ROOT/s1.log") <(awk -f "$REPO_ROOT/scripts/rsi/failed-tests.awk" "$TMP_ROOT/s2.log") >"$TMP_ROOT/agg-dir.out"
cmp -s "$TMP_ROOT/agg.out" "$TMP_ROOT/agg-dir.out" && ok "--aggregate-failures equals direct awk union" || bad "awk mismatch"

# C. End-to-end exit codes with fake cargo & psql
mkdir -p "$TMP_ROOT/bin" "$TMP_ROOT/e2e-tmp"
cat >"$TMP_ROOT/bin/psql" <<'EOF'
#!/bin/sh
case "$*" in *"create database"*) [ "${FAKE_PSQL_CREATE_FAIL-}" = 1 ] && { echo "fake db fail" >&2; exit 1; } ;; esac
exit 0
EOF
cat >"$TMP_ROOT/bin/cargo" <<'EOF'
#!/bin/sh
case " $* " in *" --no-run "*) exit 0 ;; esac
if [ "${FAKE_CARGO_MODE-}" = fail ]; then
    case " $* " in *" -p spawn-kdf "*) case " $* " in *" --lib "*)
        mkdir -p "$TMPDIR/fake-retained" 2>/dev/null || true
        printf '%s\n' "---- fake_fail stdout ----" "thread 'fake_fail' panicked at crates/spawn-kdf/src/lib.rs:10:5:" "injected failure" "test fake_fail ... FAILED" "" "failures:" "    fake_fail" "" "test result: FAILED. 0 passed; 1 failed"
        exit 101 ;; esac ;; esac
fi
printf 'test fake_ok ... ok\ntest result: ok. 1 passed; 0 failed\n'
EOF
chmod 755 "$TMP_ROOT/bin/psql" "$TMP_ROOT/bin/cargo"

run_e2e() {
    local lbl=$1 want_rc=$2 env_kv=$3 out_want=$4 err_want=$5
    local rc=0
    (cd "$REPO_ROOT" && env PATH="$TMP_ROOT/bin:/usr/local/bin:/usr/bin:/bin" TMPDIR="$TMP_ROOT/e2e-tmp" \
        SPAWN_TEST_DATABASE_URL="postgres://u:p@127.0.0.1:59999/ct" ${env_kv:+"$env_kv"} \
        sh "$CHECK" >"$TMP_ROOT/e2e.out" 2>"$TMP_ROOT/e2e.err") || rc=$?
    [ "$rc" -eq "$want_rc" ] && ok "e2e $lbl rc=$rc" || bad "e2e $lbl rc=$rc (want $want_rc)"
    [ -n "$out_want" ] && assert_contains "e2e $lbl stdout" "$TMP_ROOT/e2e.out" "$out_want"
    [ -n "$err_want" ] && assert_contains "e2e $lbl stderr" "$TMP_ROOT/e2e.err" "$err_want"
}
run_e2e "green 2-shard" 0 "" 'VERIFIED_TESTS fake_ok' 'sharded run OK: 2 shards'
run_e2e "injected fail" 1 "FAKE_CARGO_MODE=fail" 'FAILED fake_fail: crates/spawn-kdf/src/lib.rs:10:5: injected failure' ""
! grep -q '^FAILED leftover-' "$TMP_ROOT/e2e.out" && ok "fail path omits leftover lines" || bad "unexpected leftover"
run_e2e "db create fail" 2 "FAKE_PSQL_CREATE_FAIL=1" "" "cannot create the run's database"
run_e2e "SHARDS=1 legacy" 0 "SPAWN_CHECK_TESTS_SHARDS=1" 'VERIFIED_TESTS fake_ok' 'unsharded run (SPAWN_CHECK_TESTS_SHARDS=1)'

# D. Mutation proof (drop & dup) on byte copies
for mode in drop dup; do
    mut="$TMP_ROOT/mut-$mode.sh"; cp "$CHECK" "$mut"; chmod +x "$mut"
    python3 -I - "$mut" "$mode" <<'PY'
import sys
p, mode = sys.argv[1], sys.argv[2]
out, hit = [], 0
for line in open(p, encoding="utf-8"):
    out.append(line)
    if mode == "drop" and "shard=$((i % n + 1))" in line:
        out[-1] = line.replace("shard=$((i % n + 1))", "shard=1"); hit += 1
    elif mode == "dup" and 'printf ' in line and '"$shard" "$TAB" "$pkg"' in line:
        indent = line[:len(line) - len(line.lstrip())]
        out.append(indent + "printf '%s%s%s%s%s%s%s\\n' \"2\" \"$TAB\" \"$pkg\" \"$TAB\" \"$kind\" \"$TAB\" \"$name\"\n"); hit += 1
assert hit == 1, f"expected 1 mutation, got {hit}"
open(p, "w", encoding="utf-8").writelines(out)
PY
    (cd "$REPO_ROOT" && sh "$mut" --print-plan 2) >"$TMP_ROOT/mut-$mode.tsv" 2>&1
    if validate_plan "$TMP_ROOT/mut-$mode.tsv" 2 >/dev/null 2>&1; then bad "mutation $mode not caught"
    else ok "mutation $mode caught RED by partition validator"; fi
done
[ "$REAL_SHA_BEFORE" = "$(sha256sum "$CHECK" | cut -d' ' -f1)" ] && ok "check-tests.sh untouched" || bad "sha changed"

echo "test-check-tests-sharding: $CHECKS checks, $FAILS failures"
[ "$FAILS" -eq 0 ] && echo "test-check-tests-sharding: ALL CHECKS PASSED"
[ "$FAILS" -eq 0 ]
