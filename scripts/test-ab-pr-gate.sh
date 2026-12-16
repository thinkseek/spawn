#!/usr/bin/env bash
# Self-contained fixture suite for scripts/ab-pr-gate.py.
#
# Builds throwaway git repositories under TMPDIR and exercises the four-stage
# gradient gate: clean acceptance, the three simultaneous L1 violations,
# paired-benchmark classification, and continuous progress_delta.
# Reports are written OUTSIDE the fixture repos so they cannot pollute later
# runs' untracked-file registry coverage.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GATE="$SCRIPT_DIR/ab-pr-gate.py"
PY="${PYTHON:-python3}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/ab-pr-gate-test.XXXXXX")"
OUT="$WORK/out"
mkdir -p "$OUT"

pass_count=0
fail_count=0

cleanup() {
  python3 -I -c 'import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$WORK"
}
trap cleanup EXIT

ok() {
  printf '  ok - %s\n' "$1"
  pass_count=$((pass_count + 1))
}

fail() {
  printf '  FAIL - %s\n' "$1" >&2
  fail_count=$((fail_count + 1))
}

check_eq() {
  local expected="$1" actual="$2" label="$3"
  if [ "$actual" = "$expected" ]; then
    ok "$label"
  else
    fail "$label (expected '$expected', got '$actual')"
  fi
}

# run_gate <fixture-root> [gate args...] -> sets GATE_RC
GATE_RC=0
run_gate() {
  local root="$1"
  shift
  set +e
  "$PY" -I "$GATE" --root "$root" "$@" >"$WORK/last.out" 2>"$WORK/last.err"
  GATE_RC=$?
  set -e
}

jget() {
  "$PY" -I -c 'import json,sys
d=json.load(open(sys.argv[1]))
for part in sys.argv[2].split("."):
    d=d[part]
print(d)' "$1" "$2"
}

# policy_class <subjects(|sep)> <files(|sep)> -> policy name
policy_class() {
  "$PY" -I - "$GATE" "$1" "$2" <<'PY'
import importlib.util, sys
spec = importlib.util.spec_from_file_location("abpg", sys.argv[1]); m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
subs = [s for s in sys.argv[2].split("|") if s]; files = [f for f in sys.argv[3].split("|") if f]
print(m.classify_ab_policy(subs, files)[0])
PY
}

make_repo() {
  local dir="$1"
  mkdir -p "$dir"
  git init -q -b main "$dir"
  git -C "$dir" config user.name "Gate Test"
  git -C "$dir" config user.email "gate-test@example.com"
}

write_file() {
  local path="$1" content="$2"
  mkdir -p "$(dirname "$path")"
  printf '%s\n' "$content" >"$path"
}

commit_all() {
  local dir="$1" msg="$2"
  git -C "$dir" add -A
  git -C "$dir" commit -q -m "$msg"
}

REGISTRY_CLEAN='{
  "boundary": {"exclusions": [{"pattern": ".git/**"}, {"pattern": "target/**"}]},
  "features": [{"id": "fixture", "files": ["README.md", "scripts/clean_tool.py"]}]
}'

REGISTRY_BAD='{
  "boundary": {"exclusions": [{"pattern": ".git/**"}, {"pattern": "target/**"}]},
  "features": [{"id": "fixture", "files": ["README.md", "crates/demo/src/lib.rs"]}]
}'

# --------------------------------------------------------------------------- #
# Case 1: clean candidate passes L1 -> L1.5 -> Accepted (rank 100, exit 0).
# --------------------------------------------------------------------------- #
echo "case 1: clean candidate accepts"
D1="$WORK/clean"
make_repo "$D1"
write_file "$D1/README.md" "# Fixture"
write_file "$D1/docs/feature-map/registry.json" "$REGISTRY_CLEAN"
commit_all "$D1" "base"
git -C "$D1" checkout -q -b candidate
write_file "$D1/scripts/clean_tool.py" "print('clean')"
mkdir -p "$D1/target"
printf 'artifact\n' >"$D1/target/generated.txt"
commit_all "$D1" "feat: clean tool"

run_gate "$D1" --base main --skip-l2 \
  --json-out "$OUT/c1.json" --md-out "$OUT/c1.md"
if [ "$GATE_RC" -eq 0 ]; then ok "exit 0"; else fail "expected exit 0, got $GATE_RC: $(cat "$WORK/last.err")"; fi
check_eq "100" "$(jget "$OUT/c1.json" stage_progress.rank 2>/dev/null || echo NA)" "rank=100"
check_eq "0" "$(jget "$OUT/c1.json" stage_progress.failed_checks 2>/dev/null || echo NA)" "failed_checks=0"
if grep -q '<!-- spawn-ab-pr-gate -->' "$OUT/c1.md"; then ok "markdown marker present"; else fail "missing markdown marker"; fi
if "$PY" -I -c 'import json,sys; json.load(open(sys.argv[1]))' "$OUT/c1.json"; then ok "valid JSON"; else fail "invalid JSON"; fi
check_eq "direct_verify" "$(jget "$OUT/c1.json" ab_policy.policy 2>/dev/null || echo NA)" "report carries auto ab_policy"
if grep -q 'Verification Policy:' "$OUT/c1.md"; then ok "markdown shows Verification Policy"; else fail "markdown missing Verification Policy"; fi
if grep -q 'DirectVerify — L3 A/B not required' "$OUT/c1.md"; then ok "direct L3 note rendered"; else fail "missing direct L3 note"; fi

# --------------------------------------------------------------------------- #
# Case 2: trailer + unregistered wild file + ADR-013 env all at once (L1=10).
# --------------------------------------------------------------------------- #
echo "case 2: three simultaneous L1 violations"
D2="$WORK/bad"
make_repo "$D2"
write_file "$D2/README.md" "# Fixture"
write_file "$D2/docs/feature-map/registry.json" "$REGISTRY_BAD"
commit_all "$D2" "base"
git -C "$D2" checkout -q -b candidate
write_file "$D2/crates/demo/src/lib.rs" 'pub fn connect() -> String {
    std::env::var("SPAWN_TEST_DATABASE_URL").unwrap_or_default()
}'
write_file "$D2/scripts/wild_unregistered.py" "print('wild')"
git -C "$D2" add -A
git -C "$D2" commit -q -m "feat: bad trio" -m "Co-Authored-By: Bot <bot@example.com>"

run_gate "$D2" --base main \
  --json-out "$OUT/c2.json" --md-out "$OUT/c2.md"
if [ "$GATE_RC" -eq 1 ]; then ok "exit 1"; else fail "expected exit 1, got $GATE_RC"; fi
check_eq "10" "$(jget "$OUT/c2.json" stage_progress.rank 2>/dev/null || echo NA)" "rank=10"
check_eq "3" "$(jget "$OUT/c2.json" stage_progress.failed_checks 2>/dev/null || echo NA)" "exactly 3 violations"
if "$PY" -I - "$OUT/c2.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
rules = {v["rule"] for v in d["violations"]}
for expected in ("commit-trailer", "registry-uncovered", "adr013-prod-test-env"):
    assert expected in rules, f"missing {expected}; have {sorted(rules)}"
wild = [v for v in d["violations"] if v["rule"] == "registry-uncovered"]
assert any(v["path"] == "scripts/wild_unregistered.py" for v in wild), wild
adr = [v for v in d["violations"] if v["rule"] == "adr013-prod-test-env"]
assert adr and adr[0]["path"] == "crates/demo/src/lib.rs", adr
print("all three L1 violation kinds reported together")
PY
then ok "all 3 violation kinds"; else fail "violation kinds assertion failed"; fi

# --------------------------------------------------------------------------- #
# Case 3: paired bench classifies IMPROVED / NEUTRAL / REGRESSED.
# --------------------------------------------------------------------------- #
echo "case 3: paired benchmark verdicts"
D3="$WORK/bench"
make_repo "$D3"
write_file "$D3/README.md" "# Bench"
write_file "$D3/bench_delay.py" 'import sys, time
time.sleep(float(open(sys.argv[1]).read().strip()))
'
write_file "$D3/delay_imp.txt" "0.30"
write_file "$D3/delay_neu.txt" "0.30"
write_file "$D3/delay_reg.txt" "0.05"
REG_BENCH='{"boundary":{"exclusions":[{"pattern":".git/**"}]},"features":[{"id":"b","files":["README.md","bench_delay.py","delay_imp.txt","delay_neu.txt","delay_reg.txt"]}]}'
write_file "$D3/docs/feature-map/registry.json" "$REG_BENCH"
commit_all "$D3" "base"
git -C "$D3" checkout -q -b candidate
write_file "$D3/delay_imp.txt" "0.05"
write_file "$D3/delay_reg.txt" "0.30"
commit_all "$D3" "tune delays"

BENCH_ARGS=(
  --bench "improve=python3 -I bench_delay.py delay_imp.txt"
  --bench "neutral=python3 -I bench_delay.py delay_neu.txt"
  --bench "regress=python3 -I bench_delay.py delay_reg.txt"
  --bench-runs 3
)
run_gate "$D3" --base main --skip-l2 "${BENCH_ARGS[@]}" \
  --json-out "$OUT/c3.json" --md-out "$OUT/c3.md"
if [ "$GATE_RC" -eq 1 ]; then ok "strict mode exits 1 on regression"; else fail "expected strict exit 1, got $GATE_RC"; fi
if "$PY" -I - "$OUT/c3.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
bm = {b["metric"]: b for b in d["stages"]["paired_ab"]["info"]["benchmarks"]}
assert bm["improve"]["verdict"] == "IMPROVED", bm["improve"]
assert bm["improve"]["speedup"] >= 1.05, bm["improve"]
assert bm["neutral"]["verdict"] == "NEUTRAL_PLATEAU", bm["neutral"]
assert 0.95 <= bm["neutral"]["speedup"] < 1.05, bm["neutral"]
assert bm["regress"]["verdict"] == "REGRESSED", bm["regress"]
assert bm["regress"]["speedup"] < 0.95, bm["regress"]
print("IMPROVED/NEUTRAL_PLATEAU/REGRESSED classifications correct")
PY
then ok "benchmark classifications"; else fail "benchmark classification failed"; fi

run_gate "$D3" --base main --skip-l2 --no-strict-regression "${BENCH_ARGS[@]}" \
  --json-out "$OUT/c3soft.json" --md-out "$OUT/c3soft.md"
if [ "$GATE_RC" -eq 0 ]; then ok "--no-strict-regression accepts"; else fail "soft mode expected 0, got $GATE_RC"; fi

# --------------------------------------------------------------------------- #
# Case 4: progress_delta advanced / stalled / regressed.
# --------------------------------------------------------------------------- #
echo "case 4: progress_delta"
printf '%s\n' '{"stage_progress":{"reached":"static_audit","rank":20,"failed_checks":1}}' >"$WORK/prev-adv.json"
printf '%s\n' '{"stage_progress":{"reached":"accepted","rank":100,"failed_checks":0}}' >"$WORK/prev-ok.json"

run_gate "$D1" --base main --skip-l2 --prev-json "$WORK/prev-adv.json" \
  --json-out "$OUT/delta-adv.json" --md-out "$OUT/delta-adv.md"
check_eq "advanced" "$(jget "$OUT/delta-adv.json" progress_delta)" "advanced"

run_gate "$D1" --base main --skip-l2 --prev-json "$WORK/prev-ok.json" \
  --json-out "$OUT/delta-stall.json" --md-out "$OUT/delta-stall.md"
check_eq "stalled" "$(jget "$OUT/delta-stall.json" progress_delta)" "stalled"

run_gate "$D2" --base main --prev-json "$WORK/prev-ok.json" \
  --json-out "$OUT/delta-reg.json" --md-out "$OUT/delta-reg.md"
check_eq "regressed" "$(jget "$OUT/delta-reg.json" progress_delta)" "regressed"

# --------------------------------------------------------------------------- #
# Case 5: auto 3-class A/B policy classification (mirrors the Rust ADT).
# --------------------------------------------------------------------------- #
echo "case 5: auto ab_policy classification"
check_eq "direct_verify" "$(policy_class 'feat: add a widget' 'crates/spawn-cli/src/w.rs')" "auto direct_verify"
check_eq "paired_ab_required" "$(policy_class 'perf: speed up scan' 'crates/spawn-cli/src/scan.rs')" "auto paired (perf)"
check_eq "paired_ab_required" "$(policy_class 'rework routing' 'crates/spawn-cli/src/dispatch.rs')" "auto paired (hot path)"
check_eq "meta_ab_locked" "$(policy_class 'feat: gate tweak' 'scripts/ab-pr-gate.py')" "auto meta"
check_eq "meta_ab_locked" "$(policy_class 'fix(stage): tidy' 'crates/spawn-core/src/stage_progress.rs')" "meta beats fix()"
check_eq "direct_verify" "$(policy_class 'fix(dispatch): oob' 'crates/spawn-cli/src/dispatch.rs')" "fix() overrides hot-path"

# A paired policy without --bench renders the L3 recommendation note.
run_gate "$D3" --base main --skip-l2 \
  --json-out "$OUT/policy-paired.json" --md-out "$OUT/policy-paired.md"
check_eq "paired_ab_required" "$(jget "$OUT/policy-paired.json" ab_policy.policy 2>/dev/null || echo NA)" "D3 perf commit is paired"
if grep -q 'Paired A/B recommended for L3' "$OUT/policy-paired.md"; then ok "paired-without-bench note"; else fail "missing paired L3 recommendation note"; fi

# --------------------------------------------------------------------------- #
# Case 6: adr013-prod-test-env fires only on NEWLY ADDED production lines.
# A pre-existing scrub guard on base must not reject an unrelated edit.
# --------------------------------------------------------------------------- #
echo "case 6: adr013 scans only added production lines"
D6="$WORK/adr013"
make_repo "$D6"
write_file "$D6/README.md" "# Fixture"
write_file "$D6/crates/demo/src/scrub.rs" 'pub fn db_url() -> String {
    let _ = "SPAWN_TEST_DATABASE_URL";
    String::new()
}
pub fn other() -> u8 {
    1
}'
REG_ADR='{"boundary":{"exclusions":[{"pattern":".git/**"}]},"features":[{"id":"a","files":["README.md","crates/demo/src/scrub.rs"]}]}'
write_file "$D6/docs/feature-map/registry.json" "$REG_ADR"
commit_all "$D6" "base"
git -C "$D6" checkout -q -b candidate

# 6a: edit an unrelated line; the pre-existing SPAWN_TEST_ reference is untouched.
write_file "$D6/crates/demo/src/scrub.rs" 'pub fn db_url() -> String {
    let _ = "SPAWN_TEST_DATABASE_URL";
    String::new()
}
pub fn other() -> u8 {
    2
}'
commit_all "$D6" "feat: unrelated tweak"
run_gate "$D6" --base main --skip-l2 --json-out "$OUT/c6a.json" --md-out "$OUT/c6a.md"
if [ "$GATE_RC" -eq 0 ]; then ok "unrelated edit passes L1"; else fail "expected exit 0, got $GATE_RC: $(cat "$WORK/last.err")"; fi
check_eq "0" "$(jget "$OUT/c6a.json" stage_progress.failed_checks 2>/dev/null || echo NA)" "no adr013 violation for pre-existing line"

# 6b: introduce a new SPAWN_TEST_ reference in production code.
write_file "$D6/crates/demo/src/scrub.rs" 'pub fn db_url() -> String {
    let _ = "SPAWN_TEST_DATABASE_URL";
    String::new()
}
pub fn other() -> u8 {
    std::env::var("SPAWN_TEST_API_KEY").is_ok() as u8
}'
commit_all "$D6" "feat: leak test env"
run_gate "$D6" --base main --skip-l2 --json-out "$OUT/c6b.json" --md-out "$OUT/c6b.md"
if [ "$GATE_RC" -eq 1 ]; then ok "new SPAWN_TEST_ line fails L1"; else fail "expected exit 1, got $GATE_RC"; fi
if "$PY" -I - "$OUT/c6b.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
adr = [v for v in d["violations"] if v["rule"] == "adr013-prod-test-env"]
assert len(adr) == 1, adr
assert adr[0]["path"] == "crates/demo/src/scrub.rs", adr
assert adr[0]["line"] == 6, adr
print(adr[0]["detail"])
PY
then ok "adr013 violation points at the added line 6"; else fail "adr013 violation missing or mispointed"; fi

# --------------------------------------------------------------------------- #
echo
if [ "$fail_count" -ne 0 ]; then
  echo "ab-pr-gate tests: $fail_count failure(s), $pass_count passed" >&2
  exit 1
fi
echo "ab-pr-gate tests: all $pass_count assertions passed"
