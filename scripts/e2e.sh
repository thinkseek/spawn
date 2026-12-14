#!/usr/bin/env bash
# End-to-end decision-ladder & mission-layer test on real PostgreSQL, git, and embedded herdr-core.
# Usage: SPAWN_DATABASE_URL=postgres://... scripts/e2e.sh
# With SPAWN_TIMING=adversarial runs under perturbed timing (scripts/timing/timing.sh).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/stage.sh
. "$root/scripts/stage.sh"
# shellcheck source=scripts/blackbox/lib-herdr.sh
. "$root/scripts/blackbox/lib-herdr.sh"
# shellcheck source=scripts/pg-url.sh
. "$root/scripts/pg-url.sh"
stage_start

bin=${SPAWN_BIN:-}
if [ -z "$bin" ]; then
  (cd "$root" && cargo build --quiet -p spawn-cli -p spawn-hc)
  bin=${CARGO_TARGET_DIR:-$root/target}/debug/spawn
fi
export SPAWN_BIN=$bin
base_url=${SPAWN_DATABASE_URL:?SPAWN_DATABASE_URL is required}
work=$(mktemp -d)
schema="e2e_$$_${RANDOM}${RANDOM}"
loop_pid="" jev_pid="" timing_out=""
herdr_setup "$work" "e2e"
if [ "${SPAWN_TIMING:-}" = adversarial ]; then
  # shellcheck source=scripts/timing/timing.sh
  . "$root/scripts/timing/timing.sh"
  timing_out=${SPAWN_TIMING_OUT:-$work}/timing-e2e
  timing_enable "$timing_out" "$bin" || { echo "e2e: timing: cannot enable" >&2; exit 2; }
  bin=$TIMING_SPAWN
fi

case "$base_url" in
*\?*) url="$base_url&options=-csearch_path%3D$schema" ;;
*) url="$base_url?options=-csearch_path%3D$schema" ;;
esac

if ! pg_url_parse "$base_url"; then
  echo "e2e: SPAWN_DATABASE_URL is not a single-host postgres:// URL" >&2
  exit 1
fi
owner_password=$pg_url_password

e2e_psql() {
  (
    export PGHOST=$pg_url_host PGPORT=$pg_url_port PGUSER=$pg_url_user
    export PGPASSWORD=$pg_url_password PGDATABASE=$pg_url_database
    if [ -n "${E2E_PSQL_SCHEMA-$schema}" ]; then export PGOPTIONS="-csearch_path=$schema"; fi
    psql -X "$@"
  )
}

supervisor_url() {
  local login role salt password
  login=$(e2e_psql -q -At -c "select r.rolname || ' ' || substring(
            shobj_description(r.oid, 'pg_authid') from '^spawn login salt ([0-9a-f]{64})$')
            from pg_roles r where r.rolname = spawn_login_role('spawn_supervisor')")
  role=${login% *}
  salt=${login#* }
  password=$(SPAWN_E2E_OWNER_PASSWORD=$owner_password python3 -I -c '
import hashlib, os, sys
salt, role = sys.argv[1:]
owner = os.environ["SPAWN_E2E_OWNER_PASSWORD"]
salt = b"spawn-login-v2\0" + salt.encode() + b"\0" + role.encode()
print(hashlib.pbkdf2_hmac("sha256", owner.encode(), salt, 600000).hex())' "$salt" "$role")
  printf '%s' "$url" | sed -E "s#://[^@]*@#://$role:$password@#"
}

cleanup() {
  [ -n "$timing_out" ] && timing_report "$timing_out"
  [ -n "$loop_pid" ] && kill -CONT "$loop_pid" 2>/dev/null || true
  [ -n "$loop_pid" ] && kill "$loop_pid" 2>/dev/null || true
  [ -n "$jev_pid" ] && kill "$jev_pid" 2>/dev/null || true
  if [ -n "${work:-}" ] && [ -x "$work/claude" ]; then
    pkill -TERM -f "$work/claude" 2>/dev/null || true
    sleep 0.2
    pkill -KILL -f "$work/claude" 2>/dev/null || true
  fi
  herdr_cleanup
  if [ "${KEEP:-0}" != 1 ] && command -v psql >/dev/null; then
    local drop_error
    if ! drop_error=$(E2E_PSQL_SCHEMA='' e2e_psql -q -c "drop schema if exists $schema cascade" 2>&1 >/dev/null); then
      local red_err
      red_err=$(printf '%s' "$drop_error" | sed -E 's#(://)[^@[:space:]]*@#\1***@#g' | head -n 3 | tr '\n' ' ')
      echo "e2e: warning: the test schema $schema was not dropped, and stays in the test database: $red_err" >&2
    fi
  fi
  if [ "${KEEP:-0}" != 1 ]; then
    python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$work"
  else
    echo "e2e: kept $work" >&2
  fi
}
trap cleanup EXIT

keep_evidence() {
  [ -n "$timing_out" ] || return 0
  cp "$work/loop.log" "$work/integrate.log" "$work/argv.log" "$timing_out/" 2>/dev/null || true
  command -v psql >/dev/null || return 0
  e2e_psql -q -At -F ' | ' -c "select id, to_char(to_timestamp(recorded_at_ms / 1000.0), 'HH24:MI:SS.MS'),
      session_id, session_seq, source, event_name, left(kind::text, 400)
      from spawn_events order by id" >"$timing_out/events.txt" 2>&1 || true
  e2e_psql -q -At -F ' | ' -c "select id, idempotency_key, session_id, state, succeeded, left(coalesce(error, ''), 200)
      from spawn_commands order by id" >"$timing_out/commands.txt" 2>&1 || true
}

fail() {
  keep_evidence
  stage_mark e2e fail "$*" >&2
  echo "e2e: FAIL: $*" >&2
  echo "--- loop log (tail)" >&2
  tail -n 40 "$work/loop.log" >&2 || true
  exit 1
}
pass() { stage_mark e2e ok "$*"; }

# wait_for <seconds> <description> <command...>
wait_for() {
  local limit=$(( $1 * ${E2E_WAIT_SCALE:-3} )) what=$2
  shift 2
  local deadline=$((SECONDS + limit))
  until "$@" >/dev/null 2>&1; do
    [ "$SECONDS" -lt "$deadline" ] || fail "timed out waiting for $what"
    sleep 0.5
  done
}

git_commit_file() {
  local dir=$1 rel=$2 content=$3 msg=$4
  printf '%s\n' "$content" >"$dir/$rel"
  git -C "$dir" add -A
  git -C "$dir" -c user.name=e2e -c user.email=e2e@localhost commit -qm "$msg"
}

# --- repository and workspaces (symlinked root tests issue #15) ---
repo=$work/repo.git
git init -q --bare --initial-branch=main "$repo"
seed=$work/seed
git init -q --initial-branch=main "$seed"
git_commit_file "$seed" README.md base base
git -C "$seed" push -q "$repo" main:main
mkdir -p "$work/ws-real"
ln -s ws-real "$work/ws"

# --- scripted engine (wrapped by bb_engine for bb_read_line) ---
( . "$root/scripts/blackbox/assertions.sh" && bb_engine ) >"$work/claude" <<'ENGINE'
#!/usr/bin/env bash
case "${1:-}" in
  --version|-v|--version=*|-V) printf '2.1.0 (e2e-stub)\n'; exit 0 ;;
esac
printf '%s %s\n' "$SPAWN_SESSION_ID" "$*" >>"$E2E_WORK/argv.log"
native=
while [ $# -gt 0 ]; do
  case "$1" in --resume | --session-id) native=$2 ;; esac
  shift
done
dir=$E2E_WORK/claude-projects/$(pwd -P | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$dir"
transcript=$dir/$native.jsonl
c=0 n=0
line() {
  c=$((c + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$c" "$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)" "$native" "$1" >>"$transcript"
}
prompt() { line '"type":"user","message":{"role":"user","content":"prompt"}'; }
tool_call() {
  local hold=${1:-0} delay=${2:-0.3}
  n=$((n + 1)); id=t$n-$SPAWN_EXECUTION_ID
  line "\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"$id\",\"name\":\"Bash\",\"input\":{}}]}"
  if [ "$hold" = 1 ] && [ -e "$E2E_WORK/tool.hold" ]; then
    : >"$E2E_WORK/tool.held.$SPAWN_SESSION_ID"
    guard=$((SECONDS + ${E2E_TOOL_HOLD_GUARD:-900}))
    while [ -e "$E2E_WORK/tool.hold" ] && [ "$SECONDS" -lt "$guard" ]; do sleep 0.2; done
  else
    sleep "$delay"
  fi
  line "\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$id\",\"content\":\"ok\"}]}"
}
stop() { line '"type":"system","subtype":"turn_duration","durationMs":1'; printf '\n❯ '; }
printf 'Welcome to Claude Code\n\n❯ '
pending=0
while :; do
  if bb_read_line line; then
    printf 'you: %s\n' "$line"
    case "$line" in
    *E2E:WORK*)
      prompt; printf '\nworking...\n'; tool_call 1; printf 'DONE: work finished\n'; stop; pending=0 ;;
    *E2E:STALL*)
      prompt; tool_call 0; printf 'STALLED: halfway through, stopping here\n'; stop; pending=0 ;;
    continue | "continue [spawn message #"*)
      prompt; tool_call 0; printf 'DONE: finished after continue\n'; stop; pending=0 ;;
    *E2E:REPORT*)
      prompt; tool_call 0; mkdir -p .spawn
      case "$line" in *E2E:WRITE=*) written=${line#*E2E:WRITE=}; printf 'written\n' >"${written%% *}" ;; esac
      printf '## Outcome\ndone: %s\n## What changed\nfiles: %s\n## Open issues\nnone\n' "$line" "$(ls | tr '\n' ' ')" >.spawn/report.md
      printf 'DONE: reported\n'; stop; pending=0 ;;
    *E2E:ASK*)
      prompt
      line '"type":"assistant","message":{"content":[{"type":"text","text":"HUMAN: which region should I deploy to?"}]}'
      printf 'HUMAN: which region should I deploy to?\n'; stop; pending=0 ;;
    *)
      [ "$pending" = 0 ] && prompt
      pending=1 ;;
    esac
  else
    bb_rc=$?
    if [ "$bb_rc" -le 128 ]; then break; fi
    if [ "$pending" = 1 ]; then printf 'idle\n'; stop; pending=0; fi
  fi
done
ENGINE
chmod 755 "$work/claude"

# --- stub Jev ---
cat >"$work/jev.py" <<'JEV'
import json, os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

def answer(state, conf, needs_human, stuck):
    probs = {s: (conf if s == state else round((1 - conf) / 4, 4))
             for s in ("WORKING", "WAITING", "BLOCKED", "COMPLETED", "UNKNOWN")}
    return {"model": "stub", "answers": {
        "semantic_state": {"type": "choice", "choice": state, "confidence": conf, "probabilities": probs},
        "needs_human": {"type": "noul", "noul": needs_human},
        "stuck": {"type": "noul", "noul": stuck}}}

class Stub(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0))).decode()
        if "DONE:" in body.split("STALLED:")[-1] or "finished after continue" in body:
            reply = answer("COMPLETED", 0.85, 0.05, 0.05)
        elif "STALLED:" in body:
            reply = answer("WAITING", 0.9, 0.05, 0.1)
        elif "HUMAN:" in body:
            reply = answer("WAITING", 0.95, 0.05, 0.05)
        else:
            reply = answer("WAITING", 0.8, 0.1, 0.05)
        data = json.dumps(reply).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def log_message(self, *_):
        pass

server = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Stub)
with open(sys.argv[2] + ".tmp", "w") as f:
    f.write(str(server.server_address[1]))
os.replace(sys.argv[2] + ".tmp", sys.argv[2])
server.serve_forever()
JEV

start_jev() {
  python3 -I "$work/jev.py" "${port:-0}" "$work/jev.port" &
  jev_pid=$!
  wait_for 10 "the stub Jev's port" test -s "$work/jev.port"
  port=$(cat "$work/jev.port")
  wait_for 10 "the stub Jev" bash -c "exec 3<>/dev/tcp/127.0.0.1/$port"
}

# --- environment ---
export E2E_WORK=$work E2E_SPAWN=$bin SPAWN_CLAUDE_PROJECTS=$work/claude-projects
export SPAWN_DATABASE_URL=$url SPAWN_GIT_REPO=$repo SPAWN_WORKSPACE_ROOT=$work/ws
export SPAWN_CLAUDE_PROGRAM=$work/claude SPAWN_PROGRAM=$bin SPAWN_WORKER=worker-e2e
export SPAWN_LOOP_INTERVAL_MS=300 SPAWN_JUDGE_MODEL=stub SPAWN_SUPERVISOR=1
export SPAWN_MISSION_FILE=$work/mission.md
: >"$work/mission.md"

"$bin" init-db >/dev/null
sup_url=$(supervisor_url)
start_jev
export SPAWN_JUDGE_URL=http://127.0.0.1:$port

start_loop() {
  "$bin" loop --repo "$repo" --root "$work/ws" >>"$work/loop.log" 2>&1 &
  loop_pid=$!
}
start_loop
pass "setup: build, schema, repositories, stub Jev, loop started"

sup() { SPAWN_DATABASE_URL=$sup_url "$bin" "$@"; }
fleet() { sup fleet; }
tail_of() { sup tail --session "$1"; }
observation() { tail_of "$1" | jq -c '.judgement // {}'; }
herdr_cmd() {
  local hs_sock
  hs_sock=$(herdr_real_socket)
  herdr_real_session
  [ -n "$hs_sock" ] && [ -S "$hs_sock" ] || return 1
  HC_SOCKET=$hs_sock HC_SESSION=$hs_real_sess "$SPAWN_HERDR_REAL_CORE_PROGRAM" "$@" 2>/dev/null
}
terminal_addr() { herdr_cmd ls --label "spawn_terminal=$1" --json | jq -r '(.terminals // [])[0].address // empty' || true; }
pane() {
  local terminal addr
  terminal=$(fleet | jq -r --arg s "$1" '.[] | select(.session_id == $s) | "spawn-\(.execution_id // "")"' 2>/dev/null)
  [ -n "$terminal" ] || return 0
  addr=$(terminal_addr "$terminal")
  [ -n "$addr" ] || return 0
  herdr_pane_text "$addr" 200 2>/dev/null || true
}
runner_pid() {
  local addr
  addr=$(terminal_addr "spawn-$1")
  [ -n "$addr" ] || return 0
  herdr_cmd get "$addr" --json | jq -r '.pid // empty' || true
}
live() { fleet | jq -e --arg s "$1" 'any(.[]; .session_id == $s and .live)' >/dev/null; }
execution_of() { fleet | jq -r --arg s "$1" '.[] | select(.session_id == $s) | .execution_id // ""'; }
digest_has() { pane session_supervisor | grep -qF -- "- $1 — "; }
submit() {
  local principal=$1 session=$2 action=$3
  "$bin" submit --principal "$principal" --agent "${session/session_/agent_}" --session "$session" \
    --key "e2e-$(date +%s%N)" --action "$action" >/dev/null
}
start_worker() { submit spawn_supervisor "$1" "{\"type\":\"start\",\"engine\":\"claude\",\"prompt\":\"$2\"}"; }
hold_tools() { : >"$work/tool.hold"; }
release_tools() { rm -f "$work/tool.hold"; }

# --- 0. supervisor comes up ---
wait_for 60 "the supervisor to start" live session_supervisor
wait_for 30 "the supervisor's native session" grep -q '^session_supervisor' "$work/argv.log"
pass "supervisor started by the liveness rule"

# --- 1+2. rules decide WORKING; Jev decides idle prompt; digest ---
hold_tools
start_worker session_worker_a "E2E:WORK build the thing"
wait_for 60 "worker a's tool call to begin" test -e "$work/tool.held.session_worker_a"
kill -STOP "$loop_pid"; sleep "${E2E_STARVE_SECS:-5}"; kill -CONT "$loop_pid"
judged_working_by_rules() { tail_of session_worker_a | jq -e 'any(.judgements[]?; .state == "WORKING" and .judge == "rules")' >/dev/null; }
wait_for 40 "a rules WORKING judgement for worker a" judged_working_by_rules
release_tools
pass "rule decided WORKING while the tool ran (the loop starved ${E2E_STARVE_SECS:-5} s meanwhile)"
completed_by_jev() { observation session_worker_a | jq -e '.state == "COMPLETED" and .judge == "jev"'; }
wait_for 60 "Jev to judge worker a COMPLETED" completed_by_jev
wait_for 60 "a digest about worker a in the supervisor's pane" digest_has session_worker_a
pass "Jev decided the idle prompt; the supervisor got the digest"

# --- 3. guarded nudge, once ---
start_worker session_worker_b "E2E:STALL do half"
nudges() { tail_of session_worker_b | jq -r '[.commands[]? | select(.principal == "spawn-dispatch")] | length'; }
nudged() { [ "$(nudges)" -ge 1 ] 2>/dev/null; }
wait_for 60 "a nudge into worker b" nudged
finished_after_nudge() { pane session_worker_b | grep -q 'finished after continue'; }
wait_for 30 "worker b to finish after the nudge" finished_after_nudge
sleep 3
[ "$(nudges)" -eq 1 ] 2>/dev/null || fail "worker b was nudged $(nudges) times, not once"
pass "the guarded nudge restarted a stalled worker, once"

# --- 4. HUMAN: question pages despite confident Jev; human resolves ---
start_worker session_worker_c "E2E:ASK deploy it"
asks() { observation session_worker_c | jq -e '.attention == true and .attention_reason == "human_question"'; }
wait_for 60 "attention on worker c's question" asks
observation session_worker_c | jq -e '.state == "WAITING" and .judge == "jev"' >/dev/null ||
  fail "the stub should have called worker c a harmless WAITING"
wait_for 60 "a digest about worker c" digest_has session_worker_c
hold_tools
submit human session_worker_c '{"type":"input","text":"E2E:WORK eu-west"}'
resolved() {
  tail_of session_worker_c | jq -e '
    .judgements | (map(.attention_reason == "human_question") | index(true)) as $asked
    | $asked != null and (.[$asked + 1:] | any(.attention == false))'
}
wait_for 60 "worker c's attention to clear after the human answer" resolved
release_tools
pass "a HUMAN: question reached attention and a human command resolved it"

# --- 5. Jev down: rules and escalation only ---
kill "$jev_pid"; wait "$jev_pid" 2>/dev/null || true; jev_pid=""
start_worker session_worker_d "E2E:STALL do half"
unavailable() { observation session_worker_d | jq -e '.attention_reason == "judge_unavailable"'; }
wait_for 60 "worker d judged with Jev unreachable" unavailable
wait_for 60 "a digest about worker d" digest_has session_worker_d
tail_of session_worker_d | jq -e '[.commands[]? | select(.principal == "spawn-dispatch")] | length == 0' >/dev/null ||
  fail "worker d was nudged without Jev"
pass "with Jev down the stalled worker was escalated, not nudged"
start_jev

# --- 7. missions, residents, tasks, reports ---
board() { sup mission list; }
task_state() { board | jq -r --argjson id "$1" '.missions[].tasks[] | select(.id == $id) | .state'; }
state_is() { [ "$(task_state "$1")" = "$2" ]; }
state_in() {
  local state want
  state=$(task_state "$1")
  shift
  for want in "$@"; do [ "$state" = "$want" ] && return 0; done
  return 1
}
task_check() { board | jq -e --argjson id "$1" ".missions[].tasks[] | select(.id == \$id) | $2" >/dev/null || fail "$3"; }
task_field() { board | jq -r --argjson id "$1" ".missions[].tasks[] | select(.id == \$id) | $2"; }

mission=$("$bin" mission add --text "E2E mission: prove the mission layer" | jq -r .mission)
wait_for 60 "the new mission in the supervisor's digest" digest_has missions

sup resident propose --name core --charter "Owns the e2e core concern." >/dev/null
if sup task assign --mission "$mission" --kind resident --worker core --brief "E2E:REPORT one" >/dev/null 2>&1; then
  fail "an unapproved resident got a task"
fi
if sup resident approve --name core >/dev/null 2>&1; then
  fail "the supervisor approved its own resident"
fi
"$bin" resident approve --name core >/dev/null
wait_for 60 "the approval in the supervisor's digest" digest_has session_resident_core
pass "a resident runs only after a human approves the supervisor's proposal"

t1=$(sup task assign --mission "$mission" --kind resident --worker core --brief "E2E:REPORT first" | jq -r .task)
t2=$(sup task assign --mission "$mission" --kind resident --worker core --brief "E2E:REPORT second" | jq -r .task)
wait_for 60 "task $t1 to be delivered" state_in "$t1" delivered reported
[ "$(task_state "$t2")" = assigned ] || fail "the resident got two tasks at once"
wait_for 60 "task $t1's report" state_is "$t1" reported
wait_for 60 "the report in the supervisor's digest" digest_has session_resident_core
task_check "$t1" '.report | test("done: .*E2E:REPORT first")' "task $t1's report was not stored"
sup task reject --id "$t1" --note "E2E:REPORT redo with more care" >/dev/null
wait_for 60 "task $t1 to come back after the note" state_is "$t1" reported
task_check "$t1" '.revisions == 1 and (.report | test("redo"))' "the revision did not carry the note"
sup task accept --id "$t1" >/dev/null
wait_for 60 "task $t2 to be delivered after $t1" state_in "$t2" delivered reported
wait_for 60 "task $t2's report" state_is "$t2" reported
sup task accept --id "$t2" >/dev/null
pass "resident tasks: one at a time, reported, sent back once, accepted"

task_check "$t2" '.report | test("README") | not' "a mission without sources saw the default repository"
pass "a mission without sources works in a scratch workspace"

other=$work/other
git init -q --initial-branch=main "$other"
git_commit_file "$other" OTHER_MARKER.txt x other
git -C "$other" checkout -q -b trunk
git_commit_file "$other" TRUNK_ONLY_MARKER.txt z trunk-only
sourced=$("$bin" mission add --text "E2E sourced mission" --source "$other" | jq -r .mission)
t3=$(sup task assign --mission "$sourced" --kind ephemeral --worker probe --brief "E2E:REPORT probe" | jq -r .task)
probe=$(task_field "$t3" .session_id)
wait_for 60 "the ephemeral report" state_is "$t3" reported
task_check "$t3" '.report | test("OTHER_MARKER")' "the sourced mission's worker did not get its repository"
task_check "$t3" '.report | test("TRUNK_ONLY_MARKER") | not' "the sourced mission followed the source's HEAD, not its main"
sup task accept --id "$t3" >/dev/null
gone() { ! live "$probe"; }
wait_for 60 "the ephemeral worker to be stopped" gone
pass "an ephemeral worker got its mission's repository, reported, and was stopped once accepted"

git -C "$other" checkout -q main
git_commit_file "$other" NEWER_MARKER.txt y newer
t4=$(sup task assign --mission "$sourced" --kind ephemeral --worker probe2 --brief "E2E:REPORT probe2" | jq -r .task)
wait_for 60 "the second ephemeral report" state_is "$t4" reported
task_check "$t4" '.report | test("NEWER_MARKER")' "a new worker started from a stale copy of its mission's source"
sup task accept --id "$t4" >/dev/null
pass "a new worker starts from the source as it is now, not as it was first mirrored"

# --- landing: one gate, one landing path ---
gated=$work/gated.git
git init -q --bare --initial-branch=main "$gated"
git -C "$seed" push -q "$gated" main:main
gate=$work/gate
mkdir -p "$gate"
printf '#!/bin/sh\n# Check: no file named BAD.\n[ ! -e BAD ]\n' >"$gate/check-no-bad.sh"
printf '# nothing protected\n' >"$gate/protected"
gm=$("$bin" mission add --text "E2E gated mission" --source "$gated" --gate "$gate" | jq -r .mission)
if sup mission configure --id "$gm" --gate "$gate" --accept gate >/dev/null 2>&1; then
  fail "the supervisor set a mission's gate"
fi
integrate() { SPAWN_GATE=$root/scripts/rsi/gate.sh "$bin" integrate --once --root "$work/ws" >>"$work/integrate.log" 2>&1; }
on_main() { git --git-dir="$gated" cat-file -e "main:$1" 2>/dev/null; }
t5=$(sup task assign --mission "$gm" --kind ephemeral --worker lander --brief "E2E:REPORT E2E:WRITE=FIRST_MARKER.txt" | jq -r .task)
t6=$(sup task assign --mission "$gm" --kind ephemeral --worker second --brief "E2E:REPORT E2E:WRITE=SECOND_MARKER.txt" | jq -r .task)
wait_for 60 "the first gated report" state_is "$t5" reported
wait_for 60 "the second gated report" state_is "$t6" reported
sup task accept --id "$t5" >/dev/null
sup task accept --id "$t6" >/dev/null
[ "$(task_state "$t5")" = accepted ] || fail "accepted gated work closed before landing"
integrate
state_is "$t5" landed || fail "accepted work did not land: $(task_state "$t5"); $(tail -n 5 "$work/integrate.log")"
on_main FIRST_MARKER.txt || fail "the landing is not on the source's main"
integrate
state_is "$t6" landed || fail "the second task did not land: $(task_state "$t6"); $(tail -n 5 "$work/integrate.log")"
on_main SECOND_MARKER.txt && on_main FIRST_MARKER.txt || fail "the merge lost a landing"
[ "$(git --git-dir="$gated" rev-list --parents -n 1 main | wc -w)" -eq 3 ] || fail "the second landing is not a merge"
lander=$(task_field "$t5" .session_id)
gone_lander() { ! live "$lander"; }
wait_for 60 "the landed worker to be stopped" gone_lander
pass "accepted work passed the gate and landed on its source, the second as a merge"

t7=$(sup task assign --mission "$gm" --kind ephemeral --worker breaker --brief "E2E:REPORT E2E:WRITE=BAD" | jq -r .task)
wait_for 60 "the breaking report" state_is "$t7" reported
sup task accept --id "$t7" >/dev/null
integrate
case "$(task_state "$t7")" in
  revise | delivered | reported) ;;
  *) fail "rejected work was not sent back: $(task_state "$t7")" ;;
esac
task_check "$t7" '.review_note | test("check-no-bad")' "the note does not carry the gate's output"
! on_main BAD || fail "rejected work landed"
"$bin" task cancel --id "$t7" >/dev/null
pass "work the gate rejects goes back to its worker with the gate's output"

outside=$work/outside
git clone -q "$gated" "$outside"
git_commit_file "$outside" OUTSIDE.txt x outside
git -C "$outside" push -q origin HEAD:main
integrate
board | jq -e --argjson id "$gm" '.missions[] | select(.id == $id) | .halted | test("last landing")' >/dev/null ||
  fail "an outside push did not halt the mission"
if sup mission resume --id "$gm" >/dev/null 2>&1; then fail "the supervisor resumed a halted mission"; fi
"$bin" mission resume --id "$gm" >/dev/null
board | jq -e --argjson id "$gm" '.missions[] | select(.id == $id) | .halted == null' >/dev/null || fail "resume did not clear the halt"
pass "a push outside the gate halts the mission until a human resumes it"

# --- RSI as a mission ---
improved=$work/improved.git
git init -q --bare --initial-branch=main "$improved"
git -C "$seed" push -q "$improved" main:main
rsi_gate=$work/rsi-gate rsi_backlog=$work/rsi-backlog
mkdir -p "$rsi_gate" "$rsi_backlog"
printf '#!/bin/sh\n# Objective 1: the file exists.\n[ -e OBJECTIVE_DONE ]\n' >"$rsi_gate/001.sh"
printf '#!/bin/sh\n# Check: no file named BAD.\n[ ! -e BAD ]\n' >"$rsi_gate/check-no-bad.sh"
printf '# nothing protected\n' >"$rsi_gate/protected"
printf '{"id": 1, "title": "Mark it done", "prompt": "E2E:REPORT E2E:WRITE=OBJECTIVE_DONE"}\n' >"$rsi_backlog/001.json"
sup resident propose --name improver --charter "Pursues the backlog's objectives" >/dev/null
"$bin" resident approve --name improver >/dev/null
om=$("$bin" mission add --text "E2E objectives" --source "$improved" --gate "$rsi_gate" --accept gate \
  --backlog "$rsi_backlog" --resident improver | jq -r .mission)
if sup mission configure --id "$om" --gate "$rsi_gate" --accept gate --backlog "$rsi_backlog" --resident improver >/dev/null 2>&1; then
  fail "the supervisor configured objectives"
fi
integrate
t8=$(board | jq -r --argjson id "$om" '[.missions[] | select(.id == $id) | .tasks[] | select(.objective == 1)] | first | .id // empty')
[ -n "$t8" ] || fail "the integrator assigned no objective task: $(tail -n 5 "$work/integrate.log")"
task_check "$t8" '.created_by == "spawn-integrate" and (.brief | test("Objective 1"))' "the objective task does not come from the integrator"
wait_for 60 "the objective's report" state_is "$t8" reported
integrate
state_is "$t8" landed || fail "the gate did not land the objective: $(task_state "$t8"); $(tail -n 5 "$work/integrate.log")"
git --git-dir="$improved" cat-file -e main:OBJECTIVE_DONE || fail "the objective's work is not on main"
integrate
[ "$(board | jq --argjson id "$om" '[.missions[] | select(.id == $id) | .tasks[]] | length')" -eq 1 ] ||
  fail "a solved objective was assigned again"
pass "an objective becomes a resident's task, the gate alone lands it, and a solved one is not reassigned"

submit human session_resident_core '{"type":"input","text":"hello from a human"}'
human_noted() { pane session_supervisor | grep -qF -- '- session_resident_core — human message: '; }
wait_for 60 "the human message in the supervisor's digest" human_noted
pass "a human message to a worker reached the supervisor"

before=$(execution_of session_resident_core)
runner=$(runner_pid "$before")
[ -n "$runner" ] || fail "no runner pid found for spawn-$before"
kill -KILL "$(pgrep -P "$runner" | head -1)"
resident_back() { live session_resident_core && [ "$(execution_of session_resident_core)" != "$before" ]; }
wait_for 60 "the resident back after its engine was killed" resident_back
grep -q -- "^session_resident_core .*--resume" "$work/argv.log" || fail "the resident was not resumed natively"
SPAWN_DATABASE_URL=$sup_url SPAWN_GATEWAY=1 "$bin" submit --agent agent_resident_core --session session_resident_core \
  --key "sup-stop-$(date +%s%N)" --action '{"type":"stop"}' >/dev/null
down() { ! live session_resident_core; }
wait_for 30 "the resident to stop" down
stopped_at=$(execution_of session_resident_core)
sleep 6
[ "$(execution_of session_resident_core)" = "$stopped_at" ] && ! live session_resident_core ||
  fail "a resident stopped by the supervisor was revived"
pass "a killed resident is resumed; one the supervisor stopped stays down"

# --- 6. supervisor never ends ---
resumed_count() { grep -c -- "^session_supervisor .*--resume" "$work/argv.log" || true; }
new_live() { live session_supervisor && [ "$(execution_of session_supervisor)" != "$before" ]; }

before=$(execution_of session_supervisor)
runner=$(runner_pid "$before")
[ -n "$runner" ] || fail "no runner pid found for spawn-$before"
resumes=$(resumed_count)
kill -KILL "$(pgrep -P "$runner" | head -1)"
wait_for 60 "the supervisor back after its engine was killed" new_live
[ "$(resumed_count)" -gt "$resumes" ] || fail "the supervisor was not resumed natively"
pass "engine killed -> supervisor resumed"

before=$(execution_of session_supervisor)
resumes=$(resumed_count)
herdr_kill_server
wait_for 90 "the supervisor back after its herdr-core daemon was killed" new_live
[ "$(resumed_count)" -gt "$resumes" ] || fail "the supervisor was not resumed after the herdr-core kill"
pass "herdr-core daemon killed -> supervisor resumed"

before=$(execution_of session_supervisor)
exec_cmd_finished() {
  local cmd_id=${1#exec_}
  case "$cmd_id" in '' | *[!0-9]*) return 1 ;; esac
  [ "$(e2e_psql -q -At -c "select 1 from spawn_commands where id = $cmd_id and state = 'finished' and succeeded = true")" = "1" ]
}
wait_for 30 "the supervisor's resume command ($before) to finish" exec_cmd_finished "$before"
kill -KILL "$loop_pid"; wait "$loop_pid" 2>/dev/null || true
start_loop
sleep 5
live session_supervisor || fail "the supervisor died with the loop"
[ "$(execution_of session_supervisor)" = "$before" ] || fail "the loop restart replaced the supervisor's execution"
pass "loop killed -> the same supervisor execution kept running"

echo "e2e: PASS"
