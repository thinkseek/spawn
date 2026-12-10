#!/usr/bin/env bash
# Self-test for scripts/bloat-audit-seed.py: packet modes on a temp git fixture, then a
# local mock Seed (/v1/models, /v1/messages) for pass / bloat_found verdicts. The dummy
# token must never surface in stdout or stderr.
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
AUD="$ROOT/scripts/bloat-audit-seed.py"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/bloat-audit-seed-test.XXXXXX")
MOCK_PID=""
cleanup() {
  [ -n "$MOCK_PID" ] && kill "$MOCK_PID" 2>/dev/null || true
  python3 -c 'import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$WORK"
}
trap cleanup EXIT
pass=0
fail() { echo "FAIL: $*" >&2; exit 1; }
FX="$WORK/repo"; mkdir -p "$FX/crates/demo/src" "$FX/scripts"
printf '{"large_files":{}}\n' > "$FX/scripts/code-health-watch.json"
printf 'pub fn kept() {}\n' > "$FX/crates/demo/src/lib.rs"
git -C "$FX" init -q && git -C "$FX" add -A
git -C "$FX" -c user.name=t -c user.email=t@t commit -qm base
printf '#[allow(dead_code)]\nfn unused_helper() {}\n// #[allow(dead_code)]\n' >> "$FX/crates/demo/src/lib.rs"
git -C "$FX" -c user.name=t -c user.email=t@t commit -qam grow
# 1. diff packet: counts the added suppression (not the commented one) and carries the hunk
python3 -I "$AUD" --root "$FX" --mode diff --base HEAD~1 --head HEAD --packet-only --output "$WORK/diff.json" \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["added_rust_suppressions"]["dead_or_unused"]==1, d; assert "crates/demo/src/lib.rs" in d["hunks"]' \
  || fail "diff packet"
[ -s "$WORK/diff.json" ] || fail "diff packet --output"
pass=$((pass + 2))
# 2. repo packet: the suppression hotspot is listed with an excerpt
python3 -I "$AUD" --root "$FX" --mode repo --packet-only \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["suppression_hotspots"][0]["path"]=="crates/demo/src/lib.rs", d; assert "unused_helper" in d["excerpts"]["crates/demo/src/lib.rs"]' \
  || fail "repo packet"
pass=$((pass + 1))
# 3. live mode against a mock Seed
SECRET="dummy-seed-secret-$$-value"
printf '%s\n' "$SECRET" > "$WORK/token"
cat > "$WORK/mock.py" <<'EOF'
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
work, secret = sys.argv[1], open(sys.argv[1] + "/token").read().strip()
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, body):
        if self.headers.get("Authorization") != "Bearer " + secret: self.send_response(401); self.end_headers(); return
        data = json.dumps(body).encode(); self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
    def do_GET(self):
        self.reply({"data": [{"id": "model_api/seed-serving-dev-test-20260101"}, {"id": "model_api/seed-serving-dev-test-20261128"}, {"id": "other"}]})
    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        verdict = open(work + "/verdict").read().strip()
        finding = [{"file": "crates/demo/src/lib.rs", "line": 2, "symbol": "unused_helper", "category": "dead-seam", "reason": "kept by allow", "est_loc": 2, "confidence": "high"}]
        res = {"verdict": verdict, "summary": "mock", "findings": finding if verdict == "bloat_found" else []}
        self.reply({"content": [{"type": "text", "text": "```json\n" + json.dumps(res) + "\n```"}]})
srv = HTTPServer(("127.0.0.1", 0), H)
open(work + "/port.tmp", "w").write(str(srv.server_port)); __import__("os").rename(work + "/port.tmp", work + "/port")
srv.serve_forever()
EOF
python3 -I "$WORK/mock.py" "$WORK" & MOCK_PID=$!
for _ in $(seq 1 50); do [ -s "$WORK/port" ] && break; python3 -c 'import time; time.sleep(0.1)'; done
[ -s "$WORK/port" ] || fail "mock Seed did not start"
export SPAWN_SEED_BASE_URL="http://127.0.0.1:$(cat "$WORK/port")" SPAWN_SEED_TOKEN_FILE="$WORK/token"
unset SPAWN_SEED_MODEL
live() {
  local want=$1; shift
  python3 -I "$AUD" --root "$FX" --base HEAD~1 --head HEAD "$@" >"$WORK/out" 2>"$WORK/err" && RC=0 || RC=$?
  [ "$RC" = "$want" ] || fail "rc=$RC want=$want ($*): $(cat "$WORK/out" "$WORK/err")"
  if grep -qF "$SECRET" "$WORK/out" "$WORK/err"; then fail "dummy token leaked ($*)"; fi
  pass=$((pass + 1))
}
printf 'pass\n' > "$WORK/verdict"
live 0 --json --enforce
python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["verdict"]=="pass" and d["model"].endswith("20261128"), d' "$WORK/out" || fail "pass verdict json"
pass=$((pass + 1))
printf 'bloat_found\n' > "$WORK/verdict"
live 0 --mode repo
grep -q "unused_helper" "$WORK/out" || fail "repo summary missing finding"
pass=$((pass + 1))
live 1 --enforce --json
# 4. a wrong token is refused without echoing it
printf 'wrong-%s\n' "$SECRET" > "$WORK/token2"
SPAWN_SEED_TOKEN_FILE="$WORK/token2" live 2 --json
grep -q "HTTP 401" "$WORK/err" || fail "401 not reported"
pass=$((pass + 1))
# 5. the nightly patrol (bloat-audit-patrol.sh): atomic fact file and the owner alert lifecycle
#    through the fake store; no database is ever reached and the token never surfaces.
unset SPAWN_DATABASE_URL
PAT="$ROOT/scripts/bloat-audit-patrol.sh" FACT="$WORK/facts/demo.json"
patrol() {
  BA_REPO_ROOT="$FX" BA_FACTS_DIR="$WORK/facts" BA_SUBJECT=demo "$@" bash "$PAT" >"$WORK/pout" 2>&1 && RC=0 || RC=$?
  [ "$RC" = 0 ] || fail "patrol rc=$RC: $(cat "$WORK/pout")"
  if grep -qF "$SECRET" "$WORK/pout" "$FACT" "$WORK/alerts" 2>/dev/null; then fail "dummy token leaked by the patrol"; fi
  [ ! -e "$FACT.tmp" ] || fail "fact left half-written"
  pass=$((pass + 1))
}
fact_is() { python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); w=json.loads(sys.argv[2]); assert all(d.get(k)==v for k,v in w.items()), d' "$FACT" "$1" || fail "fact: want $1"; }
count() { grep -c "\"$1\"" "$WORK/alerts" || true; }
SHA=$(git -C "$FX" rev-parse --short HEAD)
printf 'bloat_found\n' > "$WORK/verdict"
patrol env BA_FAKE_ALERTS="$WORK/alerts"
fact_is "{\"v\":1,\"subject\":\"demo\",\"sha\":\"$SHA\",\"state\":\"red\",\"verdict\":\"bloat_found\",\"high_count\":1,\"finding_count\":1}"
[ "$(count alert.fired)" = 1 ] && grep -qF "\"kind\": \"code_bloat\", \"subject\": \"demo\", \"text\"" "$WORK/alerts" &&
  grep -qF "\"key\": \"code_bloat:demo:$SHA\"" "$WORK/alerts" && grep -qF unused_helper "$WORK/alerts" || fail "red fires one alert: $(cat "$WORK/alerts")"
patrol env BA_FAKE_ALERTS="$WORK/alerts"
[ "$(count alert.fired)" = 1 ] && grep -q "nothing raised" "$WORK/pout" || fail "open alert duplicated"
printf 'pass\n' > "$WORK/verdict"
patrol env BA_FAKE_ALERTS="$WORK/alerts"
fact_is '{"state":"green","verdict":"pass","high_count":0}'
[ "$(count alert.cleared)" = 1 ] && grep -qF "\"key\": \"code_bloat:demo:$SHA\"" <(grep alert.cleared "$WORK/alerts") || fail "green clears the alert"
patrol env BA_FAKE_ALERTS="$WORK/alerts"
[ "$(count alert.cleared)" = 1 ] || fail "green re-cleared a closed alert"
patrol env SPAWN_SEED_TOKEN_FILE="$WORK/no-token" BA_FAKE_ALERTS="$WORK/alerts"
fact_is '{"state":"skipped","reason":"seed_token_missing","subject":"demo"}'
[ "$(count alert.fired)" = 1 ] && [ "$(count alert.cleared)" = 1 ] || fail "skip touched the alerts"
printf 'bloat_found\n' > "$WORK/verdict"
patrol env -u BA_FAKE_ALERTS
fact_is '{"state":"red"}'
grep -q "no SPAWN_DATABASE_URL" "$WORK/pout" && [ "$(count alert.fired)" = 1 ] || fail "DB-blind host raised an alert"
echo "test-bloat-audit-seed: $pass assertions passed"
