#!/usr/bin/env bash
# bloat-audit-patrol: the nightly Seed semantic bloat audit of one repository
# (spawn-bloat-audit.timer, 03:30), its fact file and its owner alert.
#
# Runs scripts/bloat-audit-seed.py --mode repo over BA_REPO_ROOT and writes the verdict
# atomically to $BA_FACTS_DIR/<subject>.json (red: high-confidence bloat; green; skipped
# with no Seed token). Red raises ONE owner alert (kind code_bloat, key
# code_bloat:<subject>:<sha>) while none of the subject is open; green clears every open
# one, through the store's spawn_alert_record as nightly.sh does: SPAWN_DATABASE_URL
# reaches psql as PG* variables only. The Seed token is read by the auditor alone.
# Env: BA_REPO_ROOT (this tree), BA_FACTS_DIR ($SPAWN_WORKSPACE_ROOT/bloat-audit),
# BA_SUBJECT (spawn), BA_FAKE_ALERTS (test store: OPEN <key> in, RECORD <json> appended,
# as CH_FAKE_ALERTS), SPAWN_SEED_TOKEN_FILE / _BASE_URL / _MODEL (the auditor's).
# Exit 0 on a verdict, a skip or a patrol already running; 1 when the audit failed.
set -euo pipefail
controller=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
repo=${BA_REPO_ROOT:-$controller}
facts=${BA_FACTS_DIR:-${SPAWN_WORKSPACE_ROOT:-${HOME:-/tmp}/.local/share/spawn-rsi}/bloat-audit}
subject=${BA_SUBJECT:-spawn}
export SPAWN_SEED_TOKEN_FILE=${SPAWN_SEED_TOKEN_FILE:-/home/tiger/.local/state/spawn/secrets/ccr-super-relay.token}
kind=code_bloat
fact=$facts/$subject.json
say() { printf 'bloat-audit-patrol: %s\n' "$*"; }
mkdir -p "$facts"
exec 9>"$facts/.$subject.lock"
flock -n 9 || { say "a patrol of $subject is running already"; exit 0; }
tmp=$(mktemp -d "${TMPDIR:-/tmp}/bloat-audit-patrol.XXXXXX")
trap 'python3 -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$tmp"' EXIT
sha=$(git -C "$repo" rev-parse --short HEAD 2>/dev/null || echo unknown)

# fact <state> [<reason>]: a fact without a verdict (skipped, error), atomically.
fact() {
  python3 -I -c 'import json,os,sys,time
f, subject, sha, state, reason = sys.argv[1:]
open(f + ".tmp", "w").write(json.dumps({"v": 1, "subject": subject, "sha": sha, "state": state,
    "reason": reason, "at": int(time.time() * 1000)}) + "\n"); os.replace(f + ".tmp", f)' "$fact" "$subject" "$sha" "$1" "${2-}"
}
if [ ! -f "$SPAWN_SEED_TOKEN_FILE" ] || [ ! -r "$SPAWN_SEED_TOKEN_FILE" ]; then
  fact skipped seed_token_missing
  say "no readable Seed token (SPAWN_SEED_TOKEN_FILE): skipped; $fact"
  exit 0
fi
if ! python3 -I "$controller/scripts/bloat-audit-seed.py" --mode repo --root "$repo" --json >"$tmp/out" 2>"$tmp/err"; then
  fact error "$(tail -n 1 "$tmp/err")"
  say "the audit failed: $(tail -n 1 "$tmp/err"); $fact"
  exit 1
fi
# The verdict's fact, and the alert it would fire, from the auditor's JSON.
high=$(python3 -I - "$tmp/out" "$fact" "$subject" "$sha" "$tmp/fired" <<'PY'
import json, os, sys, time
out, fact, subject, sha, fired = sys.argv[1:]
r = json.load(open(out))
fs = r.get("findings") or []
high = [f for f in fs if f.get("confidence") == "high"] if r.get("verdict") == "bloat_found" else []
d = {"v": 1, "subject": subject, "sha": sha, "at": int(time.time() * 1000), "state": "red" if high else "green",
     "verdict": r.get("verdict"), "model": r.get("model"), "high_count": len(high), "finding_count": len(fs),
     "summary": r.get("summary", ""), "findings": fs}
open(fact + ".tmp", "w").write(json.dumps(d, indent=1) + "\n"); os.replace(fact + ".tmp", fact)
preview = [f"{f.get('file')}:{f.get('line')} {f.get('symbol')} ({f.get('category')})"[:200] for f in high[:5]]
text = f"Seed semantic audit of {subject} at {sha}: {len(high)} high-confidence bloat finding(s); {str(d['summary'])[:240]}"
open(fired, "w").write(json.dumps({"type": "alert.fired", "key": f"code_bloat:{subject}:{sha}", "kind": "code_bloat",
    "subject": subject, "text": text, "notice": False, "evidence": {"sha": sha, "model": d["model"],
    "high_count": len(high), "findings_preview": preview}}))
print(len(high))
PY
)
say "$subject at $sha: $([ "$high" -gt 0 ] && echo red || echo green) ($high high-confidence finding(s)); $fact"

# --- the owner alert: the store (psql) or the test seam ---
db_open() {
  [ -n "${BA_FAKE_ALERTS-}" ] && return 0
  if [ -z "${SPAWN_DATABASE_URL-}" ] || [ ! -f "$controller/scripts/pg-url.sh" ]; then
    say "no SPAWN_DATABASE_URL: no alert raised or cleared"; return 1
  fi
  # shellcheck source=scripts/pg-url.sh
  . "$controller/scripts/pg-url.sh"
  pg_url_export "$SPAWN_DATABASE_URL" || { say "SPAWN_DATABASE_URL is not one postgres URL: no alert raised or cleared"; return 1; }
  PGDATABASE=$pg_url_database
  export PGDATABASE
  unset SPAWN_DATABASE_URL
}
alert_record() {
  if [ -n "${BA_FAKE_ALERTS-}" ]; then printf 'RECORD %s\n' "$1" >>"$BA_FAKE_ALERTS"; return 0; fi
  psql -X -At -q -v ON_ERROR_STOP=1 -v r="$1" <<'SQL'
select spawn_alert_record(:'r'::jsonb);
SQL
}
open_alerts() {
  if [ -n "${BA_FAKE_ALERTS-}" ]; then
    python3 -I -c 'import json,sys
keys = []
for line in open(sys.argv[1]) if __import__("os").path.exists(sys.argv[1]) else []:
    tag, _, rest = line.rstrip("\n").partition(" ")
    r = json.loads(rest) if tag == "RECORD" else {"type": "alert.fired", "key": rest}
    if r["type"] == "alert.fired" and r["key"] not in keys: keys.append(r["key"])
    elif r["type"] == "alert.cleared" and r["key"] in keys: keys.remove(r["key"])
print("\n".join(k for k in keys if k.startswith(sys.argv[2])))' "$BA_FAKE_ALERTS" "$kind:$subject:"
    return 0
  fi
  psql -X -At -q -v ON_ERROR_STOP=1 -v s="$subject" -v k="$kind" <<'SQL'
select key from spawn_alerts where kind = :'k' and subject = :'s' and state = 'open' order by key;
SQL
}
db_open || exit 0
open=$(open_alerts) || { say "the alerts of $subject could not be read: none raised or cleared"; exit 0; }
if [ "$high" -gt 0 ]; then
  if [ -n "$open" ]; then say "alert open already ($(head -n 1 <<<"$open")): nothing raised"; exit 0; fi
  alert_record "$(cat "$tmp/fired")" >/dev/null && say "alert fired: $kind:$subject:$sha" || say "alert could not be recorded"
  exit 0
fi
while IFS= read -r key; do
  [ -n "$key" ] || continue
  rec=$(python3 -I -c 'import json,sys; print(json.dumps({"type": "alert.cleared", "key": sys.argv[1], "kind": "code_bloat",
    "subject": sys.argv[2], "evidence": {"sha": sys.argv[3], "state": "green"}}))' "$key" "$subject" "$sha")
  alert_record "$rec" >/dev/null && say "alert cleared: $key" || say "alert $key could not be cleared"
done <<<"$open"
exit 0
