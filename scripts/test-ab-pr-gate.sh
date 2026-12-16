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
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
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
# Case 7: hard prod-LOC bloat cap (prod lines block; test-only lines do not).
# --------------------------------------------------------------------------- #
echo "case 7: prod-bloat-exceeded guard"
BLOAT_REG='{"boundary":{"exclusions":[{"pattern":".git/**"},{"pattern":"target/**"}]},"features":[{"id":"b","files":["README.md","scripts/big_prod.py","scripts/big-test.py"]}]}'

D6="$WORK/bloat"
make_repo "$D6"
write_file "$D6/README.md" "# Bloat"
write_file "$D6/docs/feature-map/registry.json" "$BLOAT_REG"
commit_all "$D6" "base"
git -C "$D6" checkout -q -b candidate
mkdir -p "$D6/scripts"
: >"$D6/scripts/big_prod.py"
for i in $(seq 1 40); do printf 'value_%02d = %d\n' "$i" "$i" >>"$D6/scripts/big_prod.py"; done
commit_all "$D6" "feat: large production file"
run_gate "$D6" --base main --skip-l2 --max-prod-net 5 \
  --json-out "$OUT/c6.json" --md-out "$OUT/c6.md"
if [ "$GATE_RC" -eq 1 ]; then ok "bloat gate exits 1"; else fail "expected bloat exit 1, got $GATE_RC"; fi
check_eq "20" "$(jget "$OUT/c6.json" stage_progress.rank 2>/dev/null || echo NA)" "bloat stops at L1.5 rank 20"
if "$PY" -I - "$OUT/c6.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert any(v["rule"] == "prod-bloat-exceeded" for v in d["violations"]), d["violations"]
print("prod-bloat-exceeded reported")
PY
then ok "prod-bloat-exceeded rule"; else fail "missing prod-bloat-exceeded"; fi

# The same cap must NOT fire when the excess lines are all test-only.
D6T="$WORK/bloat-test"
make_repo "$D6T"
write_file "$D6T/README.md" "# BloatTest"
write_file "$D6T/docs/feature-map/registry.json" "$BLOAT_REG"
commit_all "$D6T" "base"
git -C "$D6T" checkout -q -b candidate
mkdir -p "$D6T/scripts"
: >"$D6T/scripts/big-test.py"
for i in $(seq 1 40); do printf 'def test_%02d():\n    assert %d == %d\n' "$i" "$i" "$i" >>"$D6T/scripts/big-test.py"; done
commit_all "$D6T" "test: large test-only file"
run_gate "$D6T" --base main --skip-l2 --max-prod-net 5 \
  --json-out "$OUT/c6t.json" --md-out "$OUT/c6t.md"
if [ "$GATE_RC" -eq 0 ]; then ok "test-only LOC does not trip cap"; else fail "expected accept, got $GATE_RC: $(cat "$WORK/last.err")"; fi
check_eq "100" "$(jget "$OUT/c6t.json" stage_progress.rank 2>/dev/null || echo NA)" "test-only rank=100"

# --------------------------------------------------------------------------- #
# Case 8: frozen Meta-Eval dual conservation + tampered-copy RECALL_BREACH.
# --------------------------------------------------------------------------- #
echo "case 8: frozen meta-eval conservation"
set +e
"$PY" -I "$GATE" --meta-eval --root "$REPO_ROOT" --base origin/main --allow-protected \
  --json-out "$OUT/meta.json" --md-out "$OUT/meta.md" >"$WORK/meta.out" 2>"$WORK/meta.err"
META_RC=$?
set -e
if [ "$META_RC" -eq 0 ]; then ok "clean meta-eval exits 0"; else fail "meta rc=$META_RC: $(tail -3 "$WORK/meta.err")"; fi
if "$PY" -I - "$OUT/meta.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["recall"] == 1.0 and d["precision"] == 1.0, (d["recall"], d["precision"])
assert d["caught_bad"] == 4 and d["accepted_good"] == 4, d
assert d["math_passed"] == 3, d.get("math_vectors")
print("recall/precision 1.0, 3 math vectors")
PY
then ok "meta recall/precision 1.0"; else fail "meta conservation assertion failed"; fi

TAMP="$WORK/tampered-gate.py"
"$PY" -I - "$GATE" "$TAMP" <<'PY'
import sys
src = open(sys.argv[1], encoding="utf-8").read()
needle = 'TRAILER_RE.search(body or "")'
assert src.count(needle) == 1, src.count(needle)
open(sys.argv[2], "w", encoding="utf-8").write(src.replace(needle, "False"))
PY
set +e
"$PY" -I "$TAMP" --meta-eval --root "$REPO_ROOT" --base origin/main --allow-protected \
  --json-out "$OUT/meta-tamper.json" >"$WORK/meta-t.out" 2>"$WORK/meta-t.err"
TAMP_RC=$?
set -e
if [ "$TAMP_RC" -ne 0 ]; then ok "tampered meta exits nonzero"; else fail "tampered copy must breach"; fi
if "$PY" -I - "$OUT/meta-tamper.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d.get("error") == "RECALL_BREACH", d.get("error")
assert d["recall"] < 1.0, d["recall"]
print("RECALL_BREACH on trailer-skip tamper")
PY
then ok "tampered -> RECALL_BREACH"; else fail "expected RECALL_BREACH"; fi

# --------------------------------------------------------------------------- #
# Case 9: ledger-report computes exact Amdahl conversion.
# --------------------------------------------------------------------------- #
echo "case 9: ledger Amdahl conversion"
"$PY" -I "$GATE" --ledger-report --root "$REPO_ROOT" \
  --json-out "$OUT/ledger.json" --md-out "$OUT/ledger.md" >"$WORK/ledger.out" 2>&1
if "$PY" -I - "$OUT/ledger.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
e = next(x for x in d["entries"] if x["scope_stage"] == "L1_5_code_health")
exp_speed = 2788 / 956
exp_amd = 1 / ((1 - 0.88) + 0.88 / exp_speed)
assert abs(e["local_speedup"] - round(exp_speed, 4)) < 1e-9, e["local_speedup"]
assert abs(e["amdahl_e2e_speedup"] - round(exp_amd, 4)) < 1e-9, e["amdahl_e2e_speedup"]
assert abs(d["chained_theory_speedup"] - round(exp_amd, 4)) < 1e-9
assert e["local_speedup"] > 2.9
print("exact Amdahl e2e =", e["amdahl_e2e_speedup"])
PY
then ok "ledger exact Amdahl conversion"; else fail "ledger Amdahl assertion failed"; fi

# --------------------------------------------------------------------------- #
# Case 10: event-driven check-trigger thresholds.
# --------------------------------------------------------------------------- #
echo "case 10: check-trigger thresholds"
printf '%s' '{"send_backs_per_landed":1.0,"gate_p50_ms":1000,"baseline_gate_p50_ms":1000,"repeated_l1_misses":1}' >"$WORK/trig-ok.json"
printf '%s' '{"send_backs_per_landed":3.0,"gate_p50_ms":1300,"baseline_gate_p50_ms":1000,"repeated_l1_misses":2}' >"$WORK/trig-bad.json"
"$PY" -I "$GATE" --check-trigger "$WORK/trig-ok.json" >"$WORK/trig-ok.out"
"$PY" -I "$GATE" --check-trigger "$WORK/trig-bad.json" >"$WORK/trig-bad.out"
if "$PY" -I - "$WORK/trig-ok.out" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["should_optimize"] is False and d["triggers"] == [] and d["landing_mode"] == "semi_auto_pr", d
PY
then ok "healthy scorecard -> false"; else fail "healthy trigger must be false"; fi
if "$PY" -I - "$WORK/trig-bad.out" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["should_optimize"] is True and d["landing_mode"] == "semi_auto_pr" and d["triggers"], d
print("degraded triggers:", "; ".join(d["triggers"]))
PY
then ok "degraded scorecard -> true semi_auto_pr"; else fail "degraded trigger must be true"; fi

# --------------------------------------------------------------------------- #
# Case 11: L1 frozen-corpus protection is bootstrap-aware (CI passes no flag).
# --------------------------------------------------------------------------- #
echo "case 11: frozen corpus tamper blocks; initial freeze is allowed"
FROZEN_REG='{"boundary":{"exclusions":[{"pattern":".git/**"},{"pattern":"target/**"}]},"features":[{"id":"f","files":["README.md","evals/ab-gate-calibration/corpus.json"]}]}'

D10="$WORK/frozen-tamper"
make_repo "$D10"
write_file "$D10/README.md" "# Frozen"
write_file "$D10/docs/feature-map/registry.json" "$FROZEN_REG"
write_file "$D10/evals/ab-gate-calibration/corpus.json" '{"version":1}'
commit_all "$D10" "base"
git -C "$D10" checkout -q -b candidate
write_file "$D10/evals/ab-gate-calibration/corpus.json" '{"version":2,"tampered":true}'
commit_all "$D10" "tamper frozen corpus"
run_gate "$D10" --base main --skip-l2 --json-out "$OUT/c10.json"
if [ "$GATE_RC" -eq 1 ]; then ok "existing-corpus tamper rejected"; else fail "expected tamper reject, got $GATE_RC"; fi
check_eq "10" "$(jget "$OUT/c10.json" stage_progress.rank 2>/dev/null || echo NA)" "tamper stops at L1 rank 10"
if "$PY" -I - "$OUT/c10.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert any(v["rule"] == "frozen-corpus-tampered" for v in d["violations"]), d["violations"]
print("frozen-corpus-tampered reported")
PY
then ok "frozen-corpus-tampered rule"; else fail "missing frozen-corpus-tampered"; fi

# The very first introduction of the corpus (bootstrap freeze) must pass without the flag.
D10B="$WORK/frozen-bootstrap"
make_repo "$D10B"
write_file "$D10B/README.md" "# Bootstrap"
write_file "$D10B/docs/feature-map/registry.json" "$FROZEN_REG"
commit_all "$D10B" "base"
git -C "$D10B" checkout -q -b candidate
write_file "$D10B/evals/ab-gate-calibration/corpus.json" '{"version":1}'
commit_all "$D10B" "freeze corpus"
run_gate "$D10B" --base main --skip-l2 --json-out "$OUT/c10b.json"
if [ "$GATE_RC" -eq 0 ]; then ok "bootstrap corpus add passes without flag"; else fail "bootstrap should pass, got $GATE_RC: $(cat "$WORK/last.err")"; fi
check_eq "100" "$(jget "$OUT/c10b.json" stage_progress.rank 2>/dev/null || echo NA)" "bootstrap rank=100"

# --------------------------------------------------------------------------- #
# Case 12: ledger.jsonl is strict append-only; history edits are L1 violations.
# --------------------------------------------------------------------------- #
echo "case 12: ledger.jsonl append-only"
LEDGER_REG='{"boundary":{"exclusions":[{"pattern":".git/**"},{"pattern":"target/**"}]},"features":[{"id":"l","files":["README.md","evals/ab-gate-calibration/ledger.jsonl"]}]}'
LEDGER_BASE='{"pr":847,"scope_stage":"L1","local_before_ms":100,"local_after_ms":80}
{"pr":848,"scope_stage":"L1_5","local_before_ms":200,"local_after_ms":90}'

# 12a: appending one valid JSON-object row passes L1 with no --allow-protected.
D12="$WORK/ledger-append"
make_repo "$D12"
write_file "$D12/README.md" "# Ledger"
write_file "$D12/docs/feature-map/registry.json" "$LEDGER_REG"
write_file "$D12/evals/ab-gate-calibration/ledger.jsonl" "$LEDGER_BASE"
commit_all "$D12" "base"
git -C "$D12" checkout -q -b candidate
printf '%s\n' '{"pr":851,"scope_stage":"L3","local_before_ms":300,"local_after_ms":120}' >>"$D12/evals/ab-gate-calibration/ledger.jsonl"
commit_all "$D12" "feat: append gain ledger row"
run_gate "$D12" --base main --skip-l2 --json-out "$OUT/c12a.json"
if [ "$GATE_RC" -eq 0 ]; then ok "pure valid-JSONL ledger append passes L1 (exit 0)"; else fail "ledger append should pass, got $GATE_RC: $(cat "$WORK/last.err")"; fi

# 12b: modifying a historical line fails L1 with ledger-history-tampered (exit 1).
D12B="$WORK/ledger-tamper"
make_repo "$D12B"
write_file "$D12B/README.md" "# Ledger"
write_file "$D12B/docs/feature-map/registry.json" "$LEDGER_REG"
write_file "$D12B/evals/ab-gate-calibration/ledger.jsonl" "$LEDGER_BASE"
commit_all "$D12B" "base"
git -C "$D12B" checkout -q -b candidate
write_file "$D12B/evals/ab-gate-calibration/ledger.jsonl" '{"pr":847,"scope_stage":"L1","local_before_ms":999,"local_after_ms":80}
{"pr":848,"scope_stage":"L1_5","local_before_ms":200,"local_after_ms":90}'
commit_all "$D12B" "tamper ledger history"
run_gate "$D12B" --base main --skip-l2 --json-out "$OUT/c12b.json"
if [ "$GATE_RC" -eq 1 ]; then ok "ledger history modification fails L1 (exit 1)"; else fail "ledger tamper should exit 1, got $GATE_RC"; fi
if "$PY" -I - "$OUT/c12b.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
hit = [v for v in d["violations"] if v["rule"] == "ledger-history-tampered" and v["path"] == "evals/ab-gate-calibration/ledger.jsonl"]
assert hit and hit[0]["stage"] == "contract_hygiene", d["violations"]
print("ledger-history-tampered at L1")
PY
then ok "ledger-history-tampered rule reported"; else fail "missing ledger-history-tampered rule"; fi

# --------------------------------------------------------------------------- #
echo
if [ "$fail_count" -ne 0 ]; then
  echo "ab-pr-gate tests: $fail_count failure(s), $pass_count passed" >&2
  exit 1
fi
echo "ab-pr-gate tests: all $pass_count assertions passed"
