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
echo "test-bloat-audit-seed: $pass assertions passed"
