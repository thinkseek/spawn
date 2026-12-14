#!/bin/sh
# Journey j12, hold-told: alerts (030 (1)-(9)) and encrypted off-host backups
# plus restore drills (031 (1)-(6)) run side by side in isolated subshells.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

harness() {
    echo "j12: harness: $*" >&2
    exit 2
}

[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is required"
controller=$(cd "$(dirname "$0")/../.." && pwd)

# === Section 030: alerts (loop, fake judge, serve, spawn alerts --follow) ===
section_030() {
asserted=""
harness() {
    echo "j12: 030: harness: $*" >&2
    exit 2
}
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
bb_scenario_bootstrap "j12: 030" bb_j12_030_alerts --no-runtime-dir \
    psql git jq od bash sed curl python3 dd awk sha256sum
bb_herdr_setup bb-j12 "$WORK"

loop_pid=""
serve_pid=""
follow_pid=""
judge_pid=""
ram_outside=""
cleanup() {
    bb_stop_pid "$follow_pid"
    bb_stop_pid "$serve_pid"
    bb_stop_pid "$loop_pid"
    bb_stop_pid "$judge_pid"
    bb_stop_herdr
    bb_scenario_database_drop
    [ -z "$ram_outside" ] || bb_rm_tree "$ram_outside"
    bb_rm_tree "$WORK"
}
diag_030() {
    if [ -s "$WORK/loop.log" ]; then
        echo "j12: 030: the loop's last lines:" >&2
        tail -n 12 "$WORK/loop.log" >&2
    fi
    if [ -s "$WORK/follow.err" ]; then
        echo "j12: 030: spawn alerts --follow said:" >&2
        tail -n 4 "$WORK/follow.err" >&2
    fi
    if [ "$(jq length "$WORK/alerts.json" 2>/dev/null || echo 0)" -gt 0 ]; then
        echo "j12: 030: the last alerts read:" >&2
        jq -c '.[] | [.key, .state]' "$WORK/alerts.json" 2>/dev/null | tail -n 20 >&2 || true
    fi
}
finish() { bb_scenario_finish_hook diag_030; }
trap finish EXIT
trap 'exit 130' INT TERM

bb_scenario_database_create
# shellcheck source=scripts/blackbox/assertions.sh
. "$controller/scripts/blackbox/assertions.sh"
fail() {
    bb_scenario_assert_database "$@"
    asserted=1
    echo "blackbox: [030] $*" >&2
    exit 1
}

bb_scenario_git_config
repo=$WORK/repo.git
source=$WORK/source.git
bb_git_bare_repo "$repo" "$WORK/seed" README.md base >/dev/null
git init -q --bare --initial-branch=main "$source"
git -C "$WORK/seed" push -q "$source" main:main

gate=$WORK/gate
mkdir -p "$gate"
printf '#!/bin/sh\nexit 0\n' >"$gate/check-ok.sh"
printf '# nothing protected\n' >"$gate/protected"
cat >"$WORK/fake-gate.sh" <<EOF
#!/bin/sh
if [ -e '$WORK/gate-abort' ]; then
    echo "| bb: the gate's host failed before any verdict"
    exit 3
fi
printf '{"verdict":"accepted"}\n' >"\$SPAWN_GATE_VERDICT"
echo '{"verdict":"accepted"}'
EOF
chmod 755 "$WORK/fake-gate.sh"

bb_engine >"$WORK/claude" <<'ENGINE'
#!/usr/bin/env bash
[ -n "${BB_PATH-}" ] && PATH=$BB_PATH && export PATH
native=
while [ $# -gt 0 ]; do
  case "$1" in --resume | --session-id) native=$2 ;; esac
  shift
done
dir=$BB_PROJECTS/$(printf '%s' "$PWD" | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$dir"
transcript=$dir/$native.jsonl
name=${SPAWN_SESSION_ID#session_resident_}
agent=agent_resident_$name
count=0
line() {
  count=$((count + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" "$native" "$1" >>"$transcript"
}
turn_ends() {
  printf '\n%s\n❯ ' "$1"
  sleep 1
  line '"type":"system","subtype":"turn_duration","durationMs":1'
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0
job=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    if [ "$pending" = 0 ]; then
      line '"type":"user","message":{"role":"user","content":"prompt"}'
    fi
    pending=1
    case "$typed" in *"BB:WRITE"*) job=write ;; esac
  elif [ "$pending" = 1 ]; then
    if [ -n "$job" ]; then
      file=$name.txt
      printf '%s was here\n' "$name" >"$file"
      turn_ends "wrote $file"
      start=$(date +%s)
      until [ "$(git --git-dir="$BB_WORK/source.git" show "refs/heads/spawn/$agent:$file" 2>/dev/null)" = "$(cat "$file")" ]; do
        [ $(($(date +%s) - start)) -ge 30 ] && break
        sleep 0.2
      done
      line '"type":"user","message":{"role":"user","content":"report"}'
      sleep 2
      mkdir -p .spawn
      printf '## Outcome\ndone\n## What changed\n%s\n## Open issues\nnone\n' "$file" >.spawn/report.md
      job=
    fi
    turn_ends idle
    pending=0
  fi
done
ENGINE
chmod 755 "$WORK/claude"

mkdir -p "$WORK/judge"
cat >"$WORK/judge/judge.py" <<'PY'
import json, os, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer

work = sys.argv[1]


class Judge(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *_args): pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        try:
            session = json.loads(body).get("state", {}).get("session_id", "")
        except ValueError:
            session = ""
        try:
            stuck_sessions = open(os.path.join(work, "stuck-sessions")).read().split()
        except OSError:
            stuck_sessions = []
        stuck = 0.9 if session in stuck_sessions else 0.05
        answer = json.dumps({"answers": {
            "semantic_state": {"choice": "WAITING", "confidence": 0.9},
            "needs_human": {"noul": 0.3}, "stuck": {"noul": stuck},
        }}).encode()
        with open(os.path.join(work, "judge.log"), "a") as log:
            log.write("%d %s %s\n" % (int(time.time() * 1000), session, stuck))
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(answer)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(answer)


server = HTTPServer(("127.0.0.1", 0), Judge)
with open(os.path.join(work, "judge.port.partial"), "w") as f:
    f.write(str(server.server_address[1]))
os.rename(os.path.join(work, "judge.port.partial"), os.path.join(work, "judge.port"))
server.serve_forever()
PY
: >"$WORK/stuck-sessions"
: >"$WORK/judge.log"
python3 -I "$WORK/judge/judge.py" "$WORK" >"$WORK/judge.out" 2>&1 &
judge_pid=$!
i=0
while [ ! -s "$WORK/judge.port" ]; do
    i=$((i + 1))
    [ "$i" -lt 100 ] || harness "the fake judge did not start: $(head -c 300 "$WORK/judge.out")"
    sleep 0.1
done
judge_port=$(cat "$WORK/judge.port")

testlog=$WORK/test-pg.log
livelog=$WORK/live-pg.log
stamp() { date -u '+%Y-%m-%d %H:%M:%S.%3N UTC'; }
printf '%s [1] LOG:  database system is ready to accept connections\n' "$(stamp)" >"$testlog"
printf '%s [1] LOG:  database system is ready to accept connections\n' "$(stamp)" >"$livelog"

fstype() { stat -f -c %T "$1" 2>/dev/null || echo unknown; }
ram=""
if [ "$(fstype "$WORK")" = tmpfs ]; then
    ram=$WORK/ram
    mkdir -p "$ram"
    echo "j12: [030 (6)] tmpfs_high reads WORK/ram (WORK is a tmpfs)"
elif [ "$(fstype /dev/shm)" = tmpfs ] && [ -w /dev/shm ]; then
    ram_outside=$(mktemp -d /dev/shm/bb-j12-XXXXXX) || ram_outside=""
    ram=$ram_outside
    [ -z "$ram" ] || echo "j12: [030 (6)] tmpfs_high reads $ram (WORK is $(fstype "$WORK"), /dev/shm is a tmpfs)"
fi
host_kinds="memory_low tmpfs_high"
[ -n "$ram" ] || harness "[030 (6)] no writable tmpfs for tmpfs_high (WORK is $(fstype "$WORK"), /dev/shm is $(fstype /dev/shm)$([ -w /dev/shm ] || echo ', not writable'))"

bb_clear_spawn_env
for name in SPAWN_LOOP_INTERVAL_MS SPAWN_SERVE_LOCAL_OPEN SPAWN_STALL_DELIVERY_SECS \
    SPAWN_STALL_ACTIVITY_SECS SPAWN_STALL_REVIEW_SECS SPAWN_STALL_GATE_SECS \
    SPAWN_STALL_LANDING_SECS SPAWN_STALL_STOP_SECS SPAWN_STALL_HALTED_SECS \
    SPAWN_TEST_DATABASE_LOG SPAWN_DATABASE_LOG SPAWN_ALERT_CHECK_SECS \
    SPAWN_ALERT_UNDELIVERED_SECS SPAWN_ALERT_ADMISSION_SECS \
    SPAWN_ALERT_BACKUP_DUMP_MAX_AGE_SECS SPAWN_ALERT_BACKUP_BUNDLE_MAX_AGE_SECS \
    SPAWN_ALERT_MEMORY_LOW_MB SPAWN_ALERT_MEMORY_OK_MB SPAWN_ALERT_TMPFS_PATH \
    SPAWN_ALERT_TMPFS_HIGH_MB SPAWN_ALERT_TMPFS_OK_MB SPAWN_ALERT_WINDOW_SECS \
    SPAWN_ALERT_PG_QUIET_SECS SPAWN_ALERT_STUCK_IDLE_DWELL_SECS \
    SPAWN_ALERT_STUCK_QUIET_DWELL_SECS; do
    unset "$name" 2>/dev/null || true
done
bb_export_loop_env
unset SPAWN_STALL_ACTIVITY_SECS SPAWN_STALL_DELIVERY_SECS SPAWN_STALL_REVIEW_SECS \
    SPAWN_STALL_GATE_SECS SPAWN_STALL_LANDING_SECS SPAWN_STALL_STOP_SECS SPAWN_STALL_HALTED_SECS
SPAWN_SUPERVISOR=1
SPAWN_JUDGE_URL=http://127.0.0.1:$judge_port
SPAWN_ALERT_UNDELIVERED_SECS=3
SPAWN_ALERT_ADMISSION_SECS=3
SPAWN_ALERT_BACKUP_DUMP_MAX_AGE_SECS=4
SPAWN_ALERT_BACKUP_BUNDLE_MAX_AGE_SECS=4
SPAWN_ALERT_STUCK_IDLE_DWELL_SECS=0
SPAWN_ALERT_STUCK_QUIET_DWELL_SECS=0
SPAWN_TEST_DATABASE_LOG=$testlog
SPAWN_DATABASE_LOG=$livelog
SPAWN_ALERT_TMPFS_PATH=$ram
export SPAWN_SUPERVISOR SPAWN_JUDGE_URL SPAWN_ALERT_UNDELIVERED_SECS SPAWN_ALERT_ADMISSION_SECS \
    SPAWN_ALERT_BACKUP_DUMP_MAX_AGE_SECS SPAWN_ALERT_BACKUP_BUNDLE_MAX_AGE_SECS \
    SPAWN_ALERT_STUCK_IDLE_DWELL_SECS SPAWN_ALERT_STUCK_QUIET_DWELL_SECS \
    SPAWN_TEST_DATABASE_LOG SPAWN_DATABASE_LOG SPAWN_ALERT_TMPFS_PATH
USUAL="SPAWN_ALERT_MEMORY_LOW_MB=1 SPAWN_ALERT_MEMORY_OK_MB=1 SPAWN_ALERT_TMPFS_HIGH_MB=100000000"
USUAL="$USUAL SPAWN_ALERT_TMPFS_OK_MB=100000000 SPAWN_DISK_FLOOR_GB=0 SPAWN_DISPATCH=1"
CROSSED="SPAWN_ALERT_MEMORY_LOW_MB=100000000 SPAWN_ALERT_MEMORY_OK_MB=100000000 SPAWN_ALERT_TMPFS_HIGH_MB=1"
CROSSED="$CROSSED SPAWN_ALERT_TMPFS_OK_MB=1 SPAWN_DISK_FLOOR_GB=1000000 SPAWN_DISPATCH=0"
mkdir -p "$SPAWN_WORKSPACE_ROOT" "$WORK/integrator"
: >"$SPAWN_MISSION_FILE"
: >"$WORK/integrate.log"
: >"$WORK/provoked.txt"
echo '[]' >"$WORK/alerts.json"

bb_scenario_init_db

now_ms() { echo $(($(date +%s%N) / 1000000)); }
event_at() { q "select recorded_at_ms from spawn_events where id = $1"; }
record_id_agg() {
    q "select $1(e.id) from spawn_events e where e.session_id = 'session_control'
         and e.kind -> 'detail' -> 'record' ->> 'type' = '$2'
         and e.kind -> 'detail' -> 'record' ->> 'id' = '$3'"
}
record_id() { record_id_agg min "$1" "$2"; }
max_record_id() { record_id_agg max "$1" "$2"; }
task_state() { q "select state from mission_tasks where id = $1"; }
halted() { q "select coalesce(halted, '') from mission_missions where id = $mission"; }
append_record() {
    q "select out_id from spawn_append_trusted('agent_control', 'session_control', null,
         'control', null, jsonb_build_object('name', 'control.recorded',
         'detail', jsonb_build_object('record', \$j\$$1\$j\$::jsonb)))"
}
must_spawn() { capture "$SPAWN_BIN" "$@"; [ "$status" -eq 0 ] || harness "spawn $*: $(err)"; }
start_loop_env() {
    env "$@" "$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1 &
    loop_pid=$!
}
stop_loop_030() { bb_stop_pid "$loop_pid"; loop_pid=""; }
integrate_once() {
    capture env -u SPAWN_TEST_DATABASE_URL SPAWN_GATE="$WORK/fake-gate.sh" \
        SPAWN_GATE_MIN_FREE_GB=0 SPAWN_GATE_MIN_FREE_MEMORY_MB=1 SPAWN_GATE_ABORT_BACKOFF_SECS=0 \
        "$SPAWN_BIN" integrate --once --root "$WORK/integrator"
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/integrate.log"
    [ "$status" -eq 0 ] || harness "integrate exited $status: $(err | tail -n 3)"
}
pings=0 next_ping=0
ping_supervisor() {
    [ "$(now)" -ge "$next_ping" ] || return 0
    next_ping=$(($(now) + 8)) pings=$((pings + 1))
    must_spawn submit --principal bb-harness --agent agent_supervisor --session session_supervisor \
        --key "bb-ping-$pings" --action '{"type":"input","text":"ping"}'
}
pause() {
    until_s=$(($(now) + $1))
    while [ "$(now)" -lt "$until_s" ]; do ping_supervisor; sleep 0.5; done
}
refresh() {
    capture "$SPAWN_BIN" alerts --once --json
    if [ "$status" -ne 0 ] || ! jq -e 'type == "array"' "$WORK/out.txt" >/dev/null 2>&1; then
        fail "\`spawn alerts --once --json\` exited $status: $(err | head -n 2 | tr '\n' ' ')$(head -c 200 "$WORK/out.txt")"
    fi
    cp "$WORK/out.txt" "$WORK/alerts.json"
}
matching() { jq -c --arg k "$1" --arg s "$2" '[.[] | select(.kind == $k and .subject == $s)]' "$WORK/alerts.json"; }
wait_for_alert() {
    limit=$(($(now) + $1))
    while :; do
        refresh
        got=$(matching "$2" "$3" | jq --arg w "$4" '[.[] | select($w == "any" or .state == $w)] | length')
        [ "$got" -ge "${5:-1}" ] && return 0
        [ "$(now)" -lt "$limit" ] || return 1
        ping_supervisor
        sleep 0.5
    done
}
alert="" key=""
one() {
    alert="" key=""
    list=$(matching "$1" "$2")
    count=$(printf '%s' "$list" | jq length)
    [ "$count" -eq 1 ] || fail "$3: $count alerts of kind $1 for $2, wanted exactly one: $(printf '%s' "$list" | jq -c '[.[] | {key, state, fired_at_ms}]' | head -c 400)"
    alert=$(printf '%s' "$list" | jq -c '.[0]')
    key=$(printf '%s' "$alert" | jq -r '.key')
}
field() { printf '%s' "$alert" | jq -r "$1"; }
fired() { wait_for_alert "$1" "$2" "$3" any || fail "$4: $5, and no $2 alert for $3 within $1 s"; one "$2" "$3" "$4"; }
provoked() { printf '%s %s\n' "$key" "$1" >>"$WORK/provoked.txt"; }
within() {
    fired_ms=$(field '.fired_at_ms // empty')
    [ -n "$fired_ms" ] || fail "$1: the alert has no fired_at_ms: $alert"
    delay=$((fired_ms - $2))
    echo "j12: 030: $1: fired $delay ms after its condition"
    [ "$delay" -le "$3" ] && [ "$delay" -ge "${4:-0}" ] || fail "$1: fired $delay ms after its condition; wanted ${4:-0}-$3 ms"
}
cleared() {
    wait_for_alert "$1" "$2" "$3" cleared || fail "$4: the $2 alert for $3 was not cleared within $1 s"
    one "$2" "$3" "$4"
    [ "$(field '.cleared_evidence | type')" = object ] && [ "$(field '.cleared_evidence | length')" -gt 0 ] ||
        fail "$4: the clearing of $key names no evidence: $alert"
}

must_spawn resident propose --name r1 --charter "Owns the 030 file."
must_spawn resident approve --name r1
must_spawn mission add --text "030 alerts" --source "$source"
mission=$(jq -r .mission "$WORK/out.txt")
[ -n "$mission" ] && [ "$mission" != null ] || harness "mission add printed no id: $(out)"

# shellcheck disable=SC2086
start_loop_env $USUAL
must_spawn mission configure --id "$mission" --gate "$gate" --accept gate

bb_make_stub_web "$WORK/web"
start_serve
api() {
    code=""
    i=0
    while [ "$i" -lt 50 ]; do
        i=$((i + 1))
        code=$(curl -s -o "$WORK/api.json" -w '%{http_code}' "$base/api/alerts" 2>/dev/null) || code=""
        [ -n "$code" ] && [ "$code" != 000 ] && break
        sleep 0.1
    done
    printf '%s' "$code"
}
"$SPAWN_BIN" alerts --follow --json >"$WORK/follow.jsonl" 2>"$WORK/follow.err" &
follow_pid=$!

echo "j12: [030 (1)] spawn alerts --once --json, GET /api/alerts and spawn alerts --follow --json answer"
capture "$SPAWN_BIN" alerts --once --json
if [ "$status" -ne 0 ] || ! jq -e 'type == "array"' "$WORK/out.txt" >/dev/null 2>&1; then
    fail "(1) \`spawn alerts --once --json\` exited $status ($(err | head -n 1)$(head -c 120 "$WORK/out.txt"))"
fi
code=$(api)
if [ "$code" != 200 ] || ! jq -e 'type == "array"' "$WORK/api.json" >/dev/null 2>&1; then
    fail "(1) GET /api/alerts answered $code, not a JSON array: $(head -c 120 "$WORK/api.json" | tr '\n' ' ')"
fi
sleep 1
kill -0 "$follow_pid" 2>/dev/null && [ "$(ps -o stat= -p "$follow_pid" 2>/dev/null | cut -c1)" != Z ] ||
    fail "(1) \`spawn alerts --follow --json\` ended at once: $(head -n 1 "$WORK/follow.err")"

echo "j12: [030 (2)] task #T1's task_state notices, one per record, each within 5 s"
must_spawn task assign --mission "$mission" --kind resident --worker r1 --brief "Write your file. BB:WRITE"
t1=$(jq -r .task "$WORK/out.txt")
[ -n "$t1" ] && [ "$t1" != null ] || harness "task assign printed no id"
deadline=$(($(now) + 120))
until [ "$(task_state "$t1")" = reported ]; do
    [ "$(now)" -lt "$deadline" ] || harness "task #$t1 was not reported within 120 s (state $(task_state "$t1"))"
    ping_supervisor; sleep 0.5
done
git --git-dir="$source" cat-file -e "refs/heads/spawn/agent_resident_r1:r1.txt" 2>/dev/null ||
    harness "r1's pushed branch does not hold r1.txt"
t1_assigned=$(record_id task.assigned "$t1") t1_delivered=$(record_id task.delivered "$t1") t1_reported=$(record_id task.reported "$t1")
wait_for_alert 5 task_state "task #$t1" notice 3 || true
notices=$(matching task_state "task #$t1")
if [ "$(printf '%s' "$notices" | jq length)" -ne 3 ] ||
    [ "$(printf '%s' "$notices" | jq -r 'sort_by(.fired_event_id) | map(.evidence.to) | join(" ")')" != "assigned delivered reported" ]; then
    fail "(2) task #$t1 went assigned -> delivered -> reported; its task_state notices are $(printf '%s' "$notices" | jq -c 'map({key, to: .evidence.to})'), wanted one per record, in that order"
fi
for pair in "assigned $t1_assigned" "delivered $t1_delivered" "reported $t1_reported"; do
    set -- $pair
    alert=$(printf '%s' "$notices" | jq -c --arg to "$1" 'map(select(.evidence.to == $to)) | .[0]')
    key=$(field .key)
    [ "$key" = "task_state:$t1:$2" ] && [ "$(field .evidence.event_id)" = "$2" ] && [ "$(field .state)" = notice ] ||
        fail "(2) task #$t1's notice of its task.$1 record (event $2) is $alert; wanted key task_state:$t1:$2, state notice, evidence.event_id $2"
    within "(2) task #$t1 $1" "$(event_at "$2")" 5000
    provoked notice
done

echo "j12: [030 (3)] a failed command: one command_failed notice within 5 s"
must_spawn submit --principal bb-harness --agent agent_resident_nobody --session session_resident_nobody \
    --key "bb-030-fail-$run" --action '{"type":"input","text":"anyone there?"}'
cmd=$(q "select id from spawn_commands where idempotency_key = 'bb-030-fail-$run'")
deadline=$(($(now) + 20))
until [ "$(q "select coalesce(succeeded::text, '') from spawn_commands where id = $cmd")" = false ]; do
    [ "$(now)" -lt "$deadline" ] || harness "the input to a session with no execution did not fail within 20 s (command $cmd)"
    sleep 0.3
done
cmd_error=$(q "select left(coalesce(error, ''), 60) from spawn_commands where id = $cmd")
cmd_done=$(q "select finished_at_ms from spawn_commands where id = $cmd")
fired 5 command_failed "command #$cmd" "(3) the failed command" "command #$cmd failed ($cmd_error)"
[ "$key" = "command_failed:$cmd" ] && field '.evidence | tostring' | grep -qF -- "$cmd_error" ||
    fail "(3) the failed command's notice is $alert; wanted key command_failed:$cmd and its error ($cmd_error)"
within "(3) command #$cmd failed" "$cmd_done" 5000
provoked notice

echo "j12: [030 (4)] one mission_state notice per aborted gating, the halt's alert, cleared by the resume"
touch "$WORK/gate-abort"
passes=0
until [ -n "$(halted)" ]; do
    passes=$((passes + 1))
    [ "$passes" -le 20 ] || harness "the mission did not halt after 20 passes of an aborting gate"
    integrate_once; sleep 0.3
done
halt_event=$(max_record_id mission.halted "$mission") halt_at=$(event_at "$halt_event") reason=$(halted)
echo "j12: 030: the mission halted after $passes integrator passes: $reason"
fired 5 mission_halted "mission #$mission" "(4) the halt" "mission #$mission halted ($reason)"
[ "$key" = "mission_halted:$mission:$halt_event" ] && [ "$(field .evidence.reason)" = "$reason" ] && [ "$(field .state)" = open ] ||
    fail "(4) the halt's alert is $alert; wanted key mission_halted:$mission:$halt_event, state open, evidence.reason [$reason]"
within "(4) mission #$mission halted" "$halt_at" 5000
capture "$SPAWN_BIN" alerts --once
[ "$status" -eq 0 ] && out | grep -F "mission_halted" | grep -qF "mission #$mission" ||
    fail "(4) \`spawn alerts --once\` (text) does not show the open mission_halted alert of mission #$mission: $(head -c 300 "$WORK/out.txt")"
for n in 1 2 3; do
    c=$(matching mission_state "mission #$mission" | jq --argjson n "$n" 'map(select(.evidence.record == "task.gated" and .evidence.after.gate_aborts == $n)) | length')
    [ "$c" -eq 1 ] || fail "(4) $c mission_state notices of a task.gated record for mission #$mission with after.gate_aborts $n; wanted one per abort"
done
must_spawn mission resume --id "$mission"
resumed_event=$(max_record_id mission.resumed "$mission")
cleared 5 mission_halted "mission #$mission" "(4) the resumed halt"
[ "$(field .cleared_evidence.event_id)" = "$resumed_event" ] ||
    fail "(4) the halt's clearing names $(field '.cleared_evidence | tostring'), not the mission.resumed record (event $resumed_event)"
provoked cleared

echo "j12: [030 (5)] crash lines in the test and live logs: one postgres_crash each, cleared by the ready line"
crash_at=$(now_ms)
s=$(stamp)
{
    printf '%s [1] LOG:  server process (PID 4242) was terminated by signal 11: Segmentation fault\n' "$s"
    printf '%s [1] LOG:  terminating any other active server processes\n' "$s"
    printf '%s [1] LOG:  all server processes terminated; reinitializing\n' "$s"
} >>"$testlog"
printf '%s [77] ERROR:  could not resize shared memory segment "/PostgreSQL.2051" to 8388608 bytes: No space left on device\n' \
    "$s" >>"$livelog"
for pair in "test terminated by signal 11" "live could not resize shared memory"; do
    which=${pair%% *}
    text=${pair#* }
    fired 10 postgres_crash "$which" "(5) the $which database's crash line" "a crash line ($text) in the $which database's log"
    field '.evidence | tostring' | grep -qF -- "$text" ||
        fail "(5) the $which database's postgres_crash alert does not quote the line ($text): $alert"
    within "(5) the $which database's crash line" "$crash_at" 10000
done
pause 5
refresh
for which in test live; do one postgres_crash "$which" "(5) the $which database's log read again"; done
s=$(stamp)
printf '%s [1] LOG:  database system is ready to accept connections\n' "$s" >>"$testlog"
printf '%s [1] LOG:  database system is ready to accept connections\n' "$s" >>"$livelog"
for which in test live; do
    cleared 10 postgres_crash "$which" "(5) the $which database back"
    field '.cleared_evidence | tostring' | grep -qF "ready to accept connections" ||
        fail "(5) the $which database's clearing does not quote the ready line: $(field '.cleared_evidence | tostring')"
    provoked cleared
done

echo "j12: [030 (6)] memory_low, tmpfs_high and task_undelivered across restarts, then cleared"
dd if=/dev/zero of="$ram/fill" bs=1048576 count=4 2>/dev/null || harness "cannot write $ram/fill"
stop_loop_030
restart_at=$(now_ms)
# shellcheck disable=SC2086
start_loop_env $CROSSED
for kind in $host_kinds; do
    fired 20 "$kind" host "(6) $kind" "the loop restarted with a $kind threshold the host crosses"
    within "(6) $kind after the restart" "$restart_at" 20000
done
one memory_low host "(6) memory_low"
[ "$(field '.evidence.measured_mb < .evidence.threshold_mb')" = true ] &&
    [ "$(field .evidence.threshold_mb)" = 100000000 ] ||
    fail "(6) the memory_low alert's evidence lacks the measured MiB under the threshold (100000000): $alert"
one tmpfs_high host "(6) tmpfs_high"
[ "$(field '.evidence.measured_mb > .evidence.threshold_mb')" = true ] &&
    [ "$(field .evidence.threshold_mb)" = 1 ] && [ "$(field .evidence.path)" = "$ram" ] ||
    fail "(6) the tmpfs_high alert's evidence lacks the used MiB over the threshold (1) and the path ($ram): $alert"
capture "$SPAWN_BIN" task assign --mission "$mission" --kind ephemeral --worker hold --brief "Nothing to do. BB:NOOP"
[ "$status" -eq 0 ] || harness "task assign to a new worker failed: $(err)"
t2=$(jq -r .task "$WORK/out.txt")
t2_assigned=$(record_id task.assigned "$t2")
t2_at=$(event_at "$t2_assigned")
fired 11 task_undelivered "task #$t2" "(6) task #$t2 undelivered" "task #$t2 stayed assigned"
[ "$key" = "task_undelivered:$t2:$t2_assigned" ] ||
    fail "(6) task #$t2's undelivered alert has key $key, not task_undelivered:$t2:$t2_assigned"
within "(6) task #$t2 undelivered" "$t2_at" 8000 3000
[ "$(task_state "$t2")" = assigned ] ||
    harness "task #$t2 left assigned ($(task_state "$t2")) while the disk floor held new executions"
pause 5
refresh
for kind in $host_kinds; do one "$kind" host "(6) $kind read again"; done
stop_loop_030
# shellcheck disable=SC2086
start_loop_env $USUAL
for kind in $host_kinds; do
    cleared 20 "$kind" host "(6) $kind under the usual thresholds"
    provoked cleared
done
deadline=$(($(now) + 60))
until [ "$(task_state "$t2")" != assigned ]; do
    [ "$(now)" -lt "$deadline" ] || harness "task #$t2 was not delivered within 60 s of the usual restart"
    sleep 0.5
done
t2_delivered=$(record_id task.delivered "$t2")
cleared 10 task_undelivered "task #$t2" "(6) task #$t2 delivered"
[ "$(field .cleared_evidence.event_id)" = "$t2_delivered" ] ||
    fail "(6) task #$t2's undelivered alert was cleared naming $(field '.cleared_evidence | tostring'), not event $t2_delivered"
provoked cleared

echo "j12: [030 (7)] agent_stuck fires once after a stuck judgement and clears after a not-stuck one"
poke() {
    capture "$SPAWN_BIN" submit --principal bb-harness --agent agent_resident_r1 \
        --session session_resident_r1 --key "bb-030-poke-$run-$1" \
        --action "{\"type\":\"input\",\"text\":\"BB:NOOP $1\"}"
    [ "$status" -eq 0 ] || harness "submit of a line to r1 failed: $(err)"
}
wait_stuck_clear() { # <key> <want_open> <seconds>
    deadline=$(($(now) + $3))
    while :; do
        refresh
        st=$(matching agent_stuck session_resident_r1 | jq -r --arg k "$1" 'map(select(.key == $k)) | .[0].state // empty')
        oc=$(matching agent_stuck session_resident_r1 | jq '[.[] | select(.state == "open")] | length')
        [ "$st" = cleared ] && [ "$oc" -eq "$2" ] && break
        [ "$(now)" -lt "$deadline" ] || break
        ping_supervisor
        sleep 0.5
    done
    alert=$(matching agent_stuck session_resident_r1 | jq -c --arg k "$1" 'map(select(.key == $k)) | .[0] // {}')
    key=$1
}
echo session_resident_r1 >"$WORK/stuck-sessions"
poke stuck-1
fired 30 agent_stuck session_resident_r1 "(7) r1 stuck" "r1 was judged stuck (0.9) after a turn"
obs=$(field '.evidence.event_id // empty')
stuck1_key=$key
[ -n "$obs" ] && [ "$(field '.evidence.stuck >= 0.5')" = true ] ||
    fail "(7) r1's agent_stuck alert names no judgement (evidence.event_id) with stuck >= 0.5: $alert"
within "(7) r1 judged stuck" "$(event_at "$obs")" 5000
[ "$(grep -c 'session_resident_r1 0.9' "$WORK/judge.log" || true)" -ge 1 ] ||
    harness "the fake judge was never asked about r1 after its turn"
pause 3
refresh
one agent_stuck session_resident_r1 "(7) r1 stays one alert within the same stuck stretch"
poke stuck-2
wait_stuck_clear "$stuck1_key" 1 20
[ "$(field '.state // empty')" = cleared ] &&
    [ "$(field '(.cleared_evidence.judge == "rules") or (.cleared_evidence.progress_event != null)')" = true ] ||
    fail "(7) r1's first agent_stuck ($stuck1_key) was not cleared by working/progress after stuck-2: $alert"
provoked cleared
open_list=$(matching agent_stuck session_resident_r1 | jq -c '[.[] | select(.state == "open")]')
[ "$(printf '%s' "$open_list" | jq length)" -eq 1 ] ||
    fail "(7) expected 1 open agent_stuck for r1 after stuck-2, got $(matching agent_stuck session_resident_r1)"
stuck2_key=$(printf '%s' "$open_list" | jq -r '.[0].key')
: >"$WORK/stuck-sessions"
poke unstuck
wait_stuck_clear "$stuck2_key" 0 30
[ "$(field '.state // empty')" = cleared ] ||
    fail "(7) r1 no longer stuck: $stuck2_key was not cleared within 30 s: $alert"
[ "$(field '((.cleared_evidence.stuck // 1) < 0.5) or (.cleared_evidence.judge == "rules") or (.cleared_evidence.progress_event != null)')" = true ] ||
    fail "(7) r1's agent_stuck clearing names no not-stuck or working evidence: $(field '.cleared_evidence | tostring')"
provoked cleared

echo "j12: [030 (8)] the records of 028, 029, 031 and 033 fire their alerts and the later ones clear them"
max_id=$(q "select max(id) from spawn_events")
sha=$(printf 'bb-030-%s' "$run" | sha256sum | cut -d' ' -f1)
wait_rec=$(append_record '{"type": "admission.waiting", "kind": "execution", "agent_id": "agent_worker_bb_wait",
    "session_id": "session_worker_bb_wait", "envelope_bytes": 6442450944, "measure": "host",
    "measured_bytes": 2147483648, "threshold_bytes": 6442450944}')
dump1=$(append_record "{\"type\": \"backup.dumped\", \"keys\": [\"postgres/hourly/spawn-bb-1.dump.gpg\"],
    \"sha256\": \"$sha\", \"bytes\": 2400000, \"events\": 8106, \"max_event_id\": $max_id}")
bundle1=$(append_record "{\"type\": \"backup.bundled\", \"kind\": \"full\",
    \"keys\": [\"bundles/full/spawn-bb-1.tar.gpg\"], \"sha256\": \"$sha\", \"bytes\": 31000000}")
drill_bad=$(append_record "{\"type\": \"backup.verified\", \"key\": \"postgres/hourly/spawn-bb-1.dump.gpg\",
    \"ok\": false, \"reason\": \"the restored database holds 8105 events; the dump's record says 8106\",
    \"events\": 8105, \"max_event_id\": $max_id, \"expected\": {\"events\": 8106, \"max_event_id\": $max_id}}")
auth=$(append_record '{"type": "execution.interrupted", "agent_id": "agent_worker_bb_auth",
    "session_id": "session_worker_bb_auth", "execution_id": "exec_bb_auth", "cause": "model_auth",
    "evidence": {"error": "authentication_failed", "status": 401, "text": "Please run /login · API Error: 401"},
    "path": "wait", "attempt": 1, "due_ms": null}')
gbd=$(append_record "{\"type\": \"task.gated\", \"id\": $t1, \"verdict\": \"host_fault\",
    \"evidence\": \"base_disagrees\", \"scenario\": \"011.sh\", \"exits\": [1, 0], \"setup_s\": 244,
    \"base_disagrees\": 3, \"host_faults\": 3, \"escalate\": false, \"alert\": true, \"backoff_ms\": 16000,
    \"due_ms\": $(($(now_ms) + 16000)),
    \"reason\": \"host fault: the base disagrees with itself: 011.sh exited 1, then 0 on the base (setup 244 s)\"}")
for id in "$wait_rec" "$dump1" "$bundle1" "$drill_bad" "$auth" "$gbd"; do
    [ -n "$id" ] || harness "a record could not be appended to the log"
done
check_fire() { # <what> <kind> <subject> <record id> <wait s> <at least ms> <at most ms> <key>
    fired "$5" "$2" "$3" "$1" "its record is event $4"
    [ "$key" = "$8" ] && [ "$(field .evidence.event_id)" = "$4" ] ||
        fail "$1: the alert is $alert; wanted key $8 and evidence.event_id $4"
    within "$1" "$(event_at "$4")" "$7" "$6"
}
check_fire "(8) the admission wait" admission_wait agent_worker_bb_wait "$wait_rec" 10 3000 8000 "admission_wait:$wait_rec"
check_fire "(8) the hourly dump's age" backup_stale dump "$dump1" 10 4000 9000 "backup_stale:dump:$dump1"
check_fire "(8) the daily bundle's age" backup_stale bundle "$bundle1" 10 4000 9000 "backup_stale:bundle:$bundle1"
check_fire "(8) the failed drill" drill_failed drill "$drill_bad" 5 0 5000 "drill_failed:$drill_bad"
check_fire "(8) the model login" model_auth session_worker_bb_auth "$auth" 5 0 5000 "model_auth:$auth"
fired 5 gate_base_disagrees "mission #$mission" "(8) 033's base-disagreement alert" "its record is event $gbd"
[ "$key" = "gate_base_disagrees:$gbd" ] && [ "$(field .evidence.event_id)" = "$gbd" ] &&
    [ "$(field .state)" = notice ] && [ "$(field .evidence.scenario)" = 011.sh ] ||
    fail "(8) 033's base-disagreement alert is $alert; wanted key gate_base_disagrees:$gbd, state notice, scenario 011.sh"
within "(8) 033's base-disagreement alert" "$(event_at "$gbd")" 5000
provoked notice

waited=$(($(now_ms) - $(event_at "$wait_rec")))
admitted=$(append_record "{\"type\": \"admission.admitted\", \"kind\": \"execution\",
    \"agent_id\": \"agent_worker_bb_wait\", \"session_id\": \"session_worker_bb_wait\",
    \"envelope_bytes\": 6442450944, \"waited_ms\": $waited}")
dump2=$(append_record "{\"type\": \"backup.dumped\", \"keys\": [\"postgres/hourly/spawn-bb-2.dump.gpg\"],
    \"sha256\": \"$sha\", \"bytes\": 2400100, \"events\": 8107, \"max_event_id\": $max_id,
    \"over_alert\": true, \"held_bytes\": 8100000000, \"written_bytes\": 2400100,
    \"alert_bytes\": 8000000000, \"limit_bytes\": 10000000000, \"skipped\": []}")
bundle2=$(append_record "{\"type\": \"backup.bundled\", \"kind\": \"incremental\",
    \"keys\": [\"bundles/incr/spawn-bb-2.tar.gpg\"], \"sha256\": \"$sha\", \"bytes\": 31000100}")
drill_ok=$(append_record "{\"type\": \"backup.verified\", \"key\": \"postgres/hourly/spawn-bb-2.dump.gpg\",
    \"ok\": true, \"reason\": \"\", \"events\": 8107, \"max_event_id\": $max_id,
    \"expected\": {\"events\": 8107, \"max_event_id\": $max_id}}")
auth_ok=$(append_record "{\"type\": \"execution.cleared\", \"execution_id\": \"exec_bb_auth\",
    \"session_id\": \"session_worker_bb_auth\", \"cause\": \"model_auth\",
    \"evidence\": {\"credentials\": \"changed\"}, \"waited_ms\": $waited}")
for check in "admission_wait agent_worker_bb_wait $admitted" "backup_stale dump $dump2" \
    "backup_stale bundle $bundle2" "drill_failed drill $drill_ok" \
    "model_auth session_worker_bb_auth $auth_ok"; do
    set -- $check
    wait_for_alert 8 "$1" "$2" cleared || fail "(8) $1 for $2 was not cleared within 8 s of event $3"
    alert=$(matching "$1" "$2" | jq -c 'sort_by(.fired_event_id) | .[0]')
    key=$(field .key)
    [ "$(field .state)" = cleared ] && [ "$(field .cleared_evidence.event_id)" = "$3" ] ||
        fail "(8) $1 for $2 was cleared naming $(field '.cleared_evidence | tostring'), not event $3"
    provoked cleared
done
fired 5 backup_budget r2 "(8) R2 over its alert threshold (031)" "its record is event $dump2 (over_alert true)"
[ "$key" = "backup_budget:$dump2" ] && [ "$(field .evidence.event_id)" = "$dump2" ] &&
    [ "$(field .evidence.held_bytes)" = 8100000000 ] && [ "$(field .evidence.alert_bytes)" = 8000000000 ] ||
    fail "(8) R2's alert is $alert; wanted key backup_budget:$dump2, held_bytes 8100000000, alert_bytes 8000000000"
within "(8) R2 over its alert threshold (031)" "$(event_at "$dump2")" 5000
dump3=$(append_record "{\"type\": \"backup.dumped\", \"keys\": [\"postgres/hourly/spawn-bb-3.dump.gpg\"],
    \"sha256\": \"$sha\", \"bytes\": 2400200, \"events\": 8108, \"max_event_id\": $max_id,
    \"over_alert\": false, \"held_bytes\": 7900000000, \"written_bytes\": 2400200,
    \"alert_bytes\": 8000000000, \"limit_bytes\": 10000000000, \"skipped\": []}")
cleared 8 backup_budget r2 "(8) R2 back under its alert threshold (031)"
[ "$(field .cleared_evidence.event_id)" = "$dump3" ] ||
    fail "(8) R2's alert was cleared naming $(field '.cleared_evidence | tostring'), not event $dump3"
provoked cleared

echo "j12: [030 (9)] every alert once, the same in spawn alerts --once, GET /api/alerts and --follow"
refresh
cp "$WORK/alerts.json" "$WORK/once.json"
code=$(api)
[ "$code" = 200 ] || fail "(9) GET /api/alerts answered $code"
sleep 1
while read -r k want; do
    o=$(jq -c --arg k "$k" '[.[] | select(.key == $k)]' "$WORK/once.json")
    a=$(jq -c --arg k "$k" '[.[] | select(.key == $k)] | map({state, fired_event_id, cleared_event_id})' \
        "$WORK/api.json" 2>/dev/null || echo '[]')
    [ "$(printf '%s' "$o" | jq length)" -eq 1 ] && [ "$(printf '%s' "$o" | jq -r '.[0].state')" = "$want" ] ||
        fail "(9) \`spawn alerts --once\` shows $k as $(printf '%s' "$o" | jq -c 'map(.state)'), wanted one, $want"
    [ "$(printf '%s' "$o" | jq -c 'map({state, fired_event_id, cleared_event_id})')" = "$a" ] ||
        fail "(9) GET /api/alerts shows $k as $a; spawn alerts --once as $(printf '%s' "$o" | jq -c 'map({state, fired_event_id, cleared_event_id})')"
    f=$(jq -c --arg k "$k" 'select(.key == $k and .transition == "fired")' "$WORK/follow.jsonl" 2>/dev/null | wc -l)
    c=$(jq -c --arg k "$k" 'select(.key == $k and .transition == "cleared")' "$WORK/follow.jsonl" 2>/dev/null | wc -l)
    ff=$(jq -r --arg k "$k" 'select(.key == $k and .transition == "fired") | input_line_number' "$WORK/follow.jsonl" 2>/dev/null | head -n 1)
    fc=$(jq -r --arg k "$k" 'select(.key == $k and .transition == "cleared") | input_line_number' "$WORK/follow.jsonl" 2>/dev/null | head -n 1)
    if [ "$want" = cleared ]; then wc=1; else wc=0; fi
    [ "$f" -eq 1 ] && [ "$c" -eq "$wc" ] && { [ "$wc" -eq 0 ] || [ "$ff" -lt "$fc" ]; } ||
        fail "(9) --follow holds $f fired and $c cleared for $k (fired ${ff:-none}, cleared ${fc:-none}); wanted 1 fired and $wc cleared after"
done <"$WORK/provoked.txt"
twice=$(q "select coalesce(string_agg(t || ' ' || k || ' x' || n, '; '), '') from (
             select e.kind -> 'detail' -> 'record' ->> 'type' as t,
                    e.kind -> 'detail' -> 'record' ->> 'key' as k, count(*) as n
               from spawn_events e where e.session_id = 'session_control'
                and e.kind -> 'detail' -> 'record' ->> 'type' in ('alert.fired', 'alert.cleared')
              group by 1, 2 having count(*) > 1) d")
[ -z "$twice" ] || fail "(9) the log records an alert transition more than once: $twice"
echo "j12: 030: $(wc -l <"$WORK/provoked.txt") alerts checked in spawn alerts --once, /api/alerts and --follow"
exit 0
}

# === Section 031: backups, bundles, restore drill, alert & limit ===
section_031() {
asserted=""
harness() {
    echo "j12: 031: harness: $*" >&2
    exit 2
}
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
# shellcheck source=rsi/scenarios/lib/backup-common.sh
. "$controller/rsi/scenarios/lib/backup-common.sh"
bb_init_backup_world "j12: 031" bb_j12_031_backup 031 work
fail() {
    bb_scenario_assert_database "$@"
    asserted=1
    echo "blackbox: [031] $*" >&2
    exit 1
}
DRILL_URL="$server_url/postgres"
add_missions() { bb_backup_add_missions 031 "$1" "$2"; }
add_missions 1 80
psql -d "$SPAWN_DB_NAME" -tA -c "select setval(pg_get_serial_sequence('spawn_events', 'id'),
    (select last_value from spawn_events_id_seq) + 1000)" >/dev/null 2>&1 ||
    psql -d "$SPAWN_DB_NAME" -tA -c "select setval(pg_get_serial_sequence('spawn_events', 'id'),
        coalesce((select max(id) from spawn_events), 0) + 1000)" >/dev/null ||
    harness "cannot move the events' id sequence"
add_missions 81 120
for pair in "$src_empty|031 mission 146: a mission whose source holds nothing yet" \
    "$src_tag|031 mission 147: a mission whose source changes without new history"; do
    capture "$SPAWN_BIN" mission add --source "${pair%%|*}" --text "${pair#*|}"
    [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
done

echo "j12: [031 (1)] an hourly encrypted dump, with the day's daily copy"
before=$(events_now)
n0=${before% *}
max0=${before#* }
lines=$(log_lines)
held0=$(held)
backup dump
[ "$status" -eq 0 ] || fail "(1) \`spawn backup dump\` exited $status ($(err | tail -n 1))"
dump1_ms=$took
rec1=$(newest backup.dumped)
[ -n "$rec1" ] || fail "(1) \`spawn backup dump\` exited 0 and recorded no backup.dumped"
key1=$(field "$rec1" '.keys[0] // empty')
printf '%s' "$key1" | grep -Eq '^postgres/hourly/spawn-[0-9]{8}-[0-9]{6}\.dump\.gpg$' ||
    fail "(1) the dump's first key is [$key1], not postgres/hourly/spawn-<YYYYMMDD-HHMMSS>.dump.gpg"
for key in $(field "$rec1" '.keys[]?'); do
    has_object "$key" || fail "(1) the record names $key, which R2 does not hold"
done
field "$rec1" '.keys[]?' | grep -Eq '^postgres/daily/spawn-[0-9]{8}-[0-9]{6}\.dump\.gpg$' ||
    fail "(1) the day's first dump has no copy under postgres/daily/: $(field "$rec1" '.keys' | tr -d ' \n')"
has_object "$key1" || fail "(1) R2 does not hold the dump's key [$key1]"
stored=$(object "$key1")
[ "$(head -c 5 "$stored")" != PGDMP ] || fail "(1) the object $key1 is unencrypted PGDMP"
decrypt "$stored" "$WORK/dump1" || fail "(1) $key1 does not decrypt: $(head -c 300 "$WORK/gpg.err")"
[ "$(head -c 5 "$WORK/dump1")" = PGDMP ] || fail "(1) $key1 decrypts to no pg_dump custom archive"
sha1=$(sha "$WORK/dump1")
[ "$sha1" = "$(field "$rec1" '.sha256')" ] && [ "$sha1" = "$(meta "$key1" x-amz-meta-sha256)" ] ||
    fail "(1) sha256 $sha1 != record [$(field "$rec1" '.sha256')] / meta [$(meta "$key1" x-amz-meta-sha256)]"
[ "$(size "$WORK/dump1")" = "$(field "$rec1" '.bytes')" ] &&
    [ "$(size "$stored")" = "$(field "$rec1" '.stored_bytes')" ] ||
    fail "(1) bytes/stored_bytes mismatch: dump $(size "$WORK/dump1") stored $(size "$stored")"
in_dump=$(dump_events "$WORK/dump1")
echo "j12: 031: dump 1: $(size "$WORK/dump1") bytes ($(size "$stored") stored), $in_dump, in $dump1_ms ms; db $n0/$max0"
[ "$in_dump" = "$(field "$rec1" '.events') $(field "$rec1" '.max_event_id')" ] ||
    fail "(1) archive holds $in_dump, record says $(field "$rec1" '.events') $(field "$rec1" '.max_event_id')"
[ "${in_dump% *}" -ge "$n0" ] && [ "${in_dump#* }" -ge "$max0" ] ||
    fail "(1) archive holds $in_dump, less than $n0 events / max id $max0"
[ "$(meta "$key1" x-amz-meta-spawn-events)" = "$(field "$rec1" '.events')" ] ||
    fail "(1) x-amz-meta-spawn-events mismatch"
[ "$(field "$rec1" '.held_bytes')" = "$held0" ] ||
    fail "(1) held_bytes [$(field "$rec1" '.held_bytes')] != $held0"
bad=$(requests_since "$lines" | awk '$3 == 403 || $1 == "DELETE"' | head -n 3)
[ -z "$bad" ] || fail "(1) requests R2 refused or a delete: $bad"
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(1) a secret shows in $leak"

echo "j12: [031 (2)] a second dump the same UTC day stores one hourly object"
add_missions 121 135
before=$(events_now)
n1=${before% *}
day1=$(date -u +%Y%m%d)
lines=$(log_lines)
held1=$(held)
backup dump
[ "$status" -eq 0 ] || fail "(2) second dump exited $status: $(err | tail -n 2 | tr '\n' ' ')"
dump2_ms=$took
rec2=$(newest backup.dumped)
[ "$(event_of "$rec2")" != "$(event_of "$rec1")" ] || fail "(2) the second dump recorded nothing"
key2=$(field "$rec2" '.keys[0] // empty')
keys2=$(field "$rec2" '.keys | length')
puts2=$(requests_since "$lines" | awk '$1 == "PUT" && $3 == 200' | wc -l | tr -d ' ')
printf '%s' "$key2" | grep -Eq '^postgres/hourly/' && [ "$key2" != "$key1" ] && has_object "$key2" ||
    fail "(2) second dump key [$key2] is no new hourly object (first: $key1)"
if [ "$(date -u +%Y%m%d)" = "$day1" ] &&
    [ "$day1" = "$(printf '%s' "$key1" | sed -E 's#.*spawn-([0-9]{8})-.*#\1#')" ]; then
    [ "$keys2" = 1 ] && [ "$puts2" = 1 ] ||
        fail "(2) second dump of UTC day stored $puts2 objects, keys $(field "$rec2" '.keys' | tr -d ' \n')"
fi
[ "$(field "$rec2" '.events')" -ge "$n1" ] && [ "$(field "$rec2" '.events')" -gt "$(field "$rec1" '.events')" ] ||
    fail "(2) second dump holds [$(field "$rec2" '.events')] events; db $n1, first $(field "$rec1" '.events')"
[ "$(field "$rec2" '.held_bytes')" = "$held1" ] || fail "(2) second held_bytes != $held1"
echo "j12: 031: dump 2: $(field "$rec2" '.events') events, $(field "$rec2" '.stored_bytes') bytes stored, in $dump2_ms ms"

echo "j12: [031 (3)] the full bundle, the drill after it, then an increment"
unpack_bundle() {
    stored=$(object "$1")
    rm -f "$WORK/bundle.raw" "$WORK/bundle.tar"
    decrypt "$stored" "$WORK/bundle.raw" || return 1
    magic=$(head -c 4 "$WORK/bundle.raw" | od -An -tx1 | tr -d ' \n')
    case "$magic" in
    1f8b*) gzip -dc <"$WORK/bundle.raw" >"$WORK/bundle.tar" ;;
    28b52ffd)
        command -v zstd >/dev/null 2>&1 || harness "the bundle is zstd-compressed and zstd is not installed"
        zstd -q -dc <"$WORK/bundle.raw" >"$WORK/bundle.tar"
        ;;
    *) cp "$WORK/bundle.raw" "$WORK/bundle.tar" ;;
    esac
    mkdir -p "$2"
    tar -xf "$WORK/bundle.tar" -C "$2" 2>"$WORK/tar.err" ||
        fail "(3) the bundle $1 decrypts to no tar archive (magic $magic): $(head -c 200 "$WORK/tar.err")"
}
heads_of() { git --git-dir="$1" for-each-ref --format='%(objectname) %(refname)' refs/heads refs/tags | sort; }
bundle_heads() { git bundle list-heads "$1" 2>/dev/null | awk '$2 != "HEAD"' | sort; }
window_files() { (cd "$archive" && find . -type f -mtime -14 | sed 's#^\./##' | sort); }

lines=$(log_lines)
backup bundle
[ "$status" -eq 0 ] || fail "(3) \`spawn backup bundle\` exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bundle_ms=$took
bun=$(newest backup.bundled)
[ -n "$bun" ] || fail "(3) \`spawn backup bundle\` exited 0 and recorded no backup.bundled"
bkey=$(field "$bun" '.keys[0] // empty')
week1=$(date -u +%G%V)
printf '%s' "$bkey" | grep -Eq '^bundles/full/' && has_object "$bkey" ||
    fail "(3) first bundle key [$bkey] is no object under bundles/full/"
[ "$(field "$bun" '.kind // empty')" = full ] || fail "(3) first bundle kind != full"
unpack_bundle "$bkey" "$WORK/unpacked" || fail "(3) $bkey does not decrypt: $(head -c 300 "$WORK/gpg.err")"
[ "$(sha "$WORK/bundle.raw")" = "$(field "$bun" '.sha256')" ] || fail "(3) bundle sha256 mismatch"
[ "$(jq -r '.kind // empty' "$WORK/unpacked/manifest.json" 2>/dev/null)" = full ] ||
    fail "(3) full bundle manifest kind != full"
git init -q --bare "$WORK/check.git"
for src in "$src_spawn" "$src_other" "$src_tag"; do
    want=$(heads_of "$src")
    found=""
    for b in "$WORK"/unpacked/repos/*.bundle; do
        [ -f "$b" ] || continue
        if [ "$(bundle_heads "$b")" = "$want" ]; then found=$b; break; fi
    done
    [ -n "$found" ] || fail "(3) no repos/*.bundle matches branches of $(basename "$src")"
    git --git-dir="$WORK/check.git" bundle verify -q "$found" >/dev/null 2>"$WORK/verify.err" ||
        fail "(3) bundle of $(basename "$src") does not verify: $(head -c 200 "$WORK/verify.err")"
    if [ "$src" = "$src_spawn" ]; then
        git clone -q -b spawn/agent_worker_objective_7 "$found" "$WORK/clone" 2>"$WORK/clone.err" &&
            [ "$(cat "$WORK/clone/work.txt" 2>/dev/null)" = "the agent work, checkpointed" ] ||
            fail "(3) agent branch spawn/agent_worker_objective_7 did not restore work.txt"
        full_spawn=$found
    fi
done
files=0
bytes=0
for path in $(window_files); do
    files=$((files + 1))
    bytes=$((bytes + $(size "$archive/$path")))
    cmp -s "$archive/$path" "$WORK/unpacked/transcripts/$path" ||
        fail "(3) full bundle missing or mismatched transcripts/$path"
done
[ ! -e "$WORK/unpacked/transcripts/$old_transcript" ] ||
    fail "(3) full bundle holds $old_transcript (outside 14-day window)"
[ "$(field "$bun" '.transcripts.files')" = "$files" ] && [ "$(field "$bun" '.transcripts.bytes')" = "$bytes" ] ||
    fail "(3) record transcripts != $files files, $bytes bytes"
named=$(field "$bun" '[.repos[]?.source] | sort | join(" ")')
want_srcs=$(printf '%s\n%s\n%s\n%s\n' "$src_empty" "$src_other" "$src_spawn" "$src_tag" | sort | tr '\n' ' ' | sed 's/ $//')
[ "$named" = "$want_srcs" ] || fail "(3) record sources [$named] != [$want_srcs]"
empty_entry=$(field "$bun" '.repos[] | select(.source == "'"$src_empty"'")' 2>/dev/null)
[ -n "$empty_entry" ] && [ "$(printf '%s' "$empty_entry" | jq -r '.empty // false')" = true ] &&
    [ "$(printf '%s' "$empty_entry" | jq -r '.refs')" = 0 ] &&
    [ "$(printf '%s' "$empty_entry" | jq -r '.bytes')" = 0 ] &&
    [ "$(printf '%s' "$empty_entry" | jq -c '.heads')" = '{}' ] ||
    fail "(3) record does not mark empty source $src_empty as empty: $(printf '%s' "$empty_entry" | head -c 300)"
[ "$(jq -r --arg s "$src_empty" '[.repos[]? | select(.source == $s) | (.empty == true and .file == null)][0] // false' "$WORK/unpacked/manifest.json" 2>/dev/null)" = true ] ||
    fail "(3) manifest does not mark empty source $src_empty as empty with no file"
echo "j12: 031: full bundle: $(field "$bun" '.stored_bytes') bytes stored for $bytes bytes of transcripts, in $bundle_ms ms"

[ -n "$(git --git-dir="$src_other" for-each-ref --format='%(refname)' "$remote_ref")" ] ||
    harness "the fixture lost $src_other's $remote_ref"
field "$bun" '.repos[].heads | keys[]' | grep -qxF -- "$remote_ref" &&
    fail "(3) record names remote-tracking ref $remote_ref"
for b in "$WORK"/unpacked/repos/*.bundle; do
    [ -f "$b" ] || continue
    git bundle list-heads "$b" 2>/dev/null | awk '{ print $2 }' | grep -qxF -- "$remote_ref" &&
        fail "(3) bundle $(basename "$b") holds remote-tracking ref $remote_ref"
done

backup verify SPAWN_BACKUP_DRILL_DATABASE_URL="$DRILL_URL"
[ "$status" -eq 0 ] || fail "(3) \`spawn backup verify\` after full bundle exited $status: $(err | tail -n 1)"
ver_full=$(newest backup.verified)
[ "$(field "$ver_full" '.ok')" = true ] && [ "$(field "$ver_full" '.bundle.checked')" = true ] &&
    [ "$(field "$ver_full" '.bundle.kind')" = full ] && [ "$(field "$ver_full" '.bundle.key')" = "$bkey" ] ||
    fail "(3) drill after full bundle recorded $(field "$ver_full" '.bundle // empty' | head -c 300)"

sup=agent_supervisor/0b7e3c52-5d1e-4c1a-9a36-1f0c6f2d0001.jsonl
wrk=agent_worker_objective_7/5f2a9e10-7c44-4b8e-8f00-2a4e9d3c0002.jsonl
new=agent_worker_objective_7/9c1d4e77-2b6a-4f0e-8d11-7e5a3c9b0003.jsonl
sup_before=$(size "$archive/$sup")
bb_backup_transcript_lines 1501 1700 assistant s \
    '[{"type":"text","text":"step %d: the next day, still nothing needs a person"}]' >>"$archive/$sup"
bb_backup_transcript_lines 1 120 user n '"a new session, line %d"' >"$archive/$new"
printf 'more agent work\n' >>"$WORK/seed/work.txt"
git -C "$WORK/seed" add -A
git -C "$WORK/seed" commit -qm "spawn checkpoint exec_8"
git -C "$WORK/seed" push -q "$src_spawn" work:refs/heads/spawn/agent_worker_objective_7
main_tag=$(git --git-dir="$src_tag" rev-parse refs/heads/main)
git --git-dir="$src_tag" update-ref refs/tags/v1 "$main_tag"
git --git-dir="$src_tag" update-ref -d refs/heads/scratch
lines=$(log_lines)
backup bundle
[ "$status" -eq 0 ] || fail "(3) second bundle exited $status: $(err | tail -n 2 | tr '\n' ' ')"
incr_ms=$took
inc=$(newest backup.bundled)
[ "$(event_of "$inc")" != "$(event_of "$bun")" ] || fail "(3) second bundle recorded nothing"
ikey=$(field "$inc" '.keys[0] // empty')
puts=$(requests_since "$lines" | awk '$1 == "PUT" && $3 == 200 && $2 ~ /^bundles\//' | wc -l | tr -d ' ')
if [ "$(date -u +%G%V)" != "$week1" ]; then
    echo "j12: 031: ISO week turned between bundles; increment not judged in this run"
else
    printf '%s' "$ikey" | grep -Eq '^bundles/incr/' && has_object "$ikey" && [ "$puts" = 1 ] ||
        fail "(3) second bundle stored $puts objects, keys $(field "$inc" '.keys' | tr -d ' \n'); wanted one under bundles/incr/"
    [ "$(field "$inc" '.kind // empty')" = incremental ] && [ "$(field "$inc" '.base_event_id // empty')" = "$(event_of "$bun")" ] ||
        fail "(3) second bundle kind/base_event_id mismatch"
    unpack_bundle "$ikey" "$WORK/unpacked2" || fail "(3) increment $ikey does not decrypt: $(head -c 300 "$WORK/gpg.err")"
    manifest=$WORK/unpacked2/manifest.json
    [ "$(jq -r '.kind // empty' "$manifest" 2>/dev/null)" = incremental ] ||
        fail "(3) increment manifest kind != incremental"
    tail -c "+$((sup_before + 1))" "$archive/$sup" >"$WORK/appended"
    [ "$(jq -r --arg p "$sup" '.transcripts[]? | select(.path == $p) | .offset' "$manifest" 2>/dev/null)" = "$sup_before" ] &&
        cmp -s "$WORK/appended" "$WORK/unpacked2/transcripts/$sup" ||
        fail "(3) increment does not hold appended bytes of $sup at offset $sup_before"
    [ "$(jq -r --arg p "$new" '.transcripts[]? | select(.path == $p) | .offset' "$manifest" 2>/dev/null)" = 0 ] &&
        cmp -s "$archive/$new" "$WORK/unpacked2/transcripts/$new" ||
        fail "(3) increment does not hold new transcript $new whole at offset 0"
    [ ! -e "$WORK/unpacked2/transcripts/$wrk" ] || fail "(3) increment holds unchanged $wrk"
    for path in $(window_files); do
        if [ -f "$WORK/unpacked2/transcripts/$path" ]; then
            off=$(jq -r --arg p "$path" '[.transcripts[]? | select(.path == $p) | .offset][0] // 0' "$manifest")
            {
                if [ "$off" -gt 0 ]; then head -c "$off" "$WORK/unpacked/transcripts/$path"; fi
                cat "$WORK/unpacked2/transcripts/$path"
            } >"$WORK/restored"
        else
            cp "$WORK/unpacked/transcripts/$path" "$WORK/restored" 2>/dev/null || : >"$WORK/restored"
        fi
        cmp -s "$WORK/restored" "$archive/$path" || fail "(3) full + increment do not restore $path byte for byte"
    done
    want=$(heads_of "$src_spawn")
    f=$(jq -r --arg s "$src_spawn" '[.repos[]? | select(.source == $s) | .file][0] // empty' "$manifest" 2>/dev/null)
    [ -n "$f" ] && [ -f "$WORK/unpacked2/$f" ] || fail "(3) increment manifest names no bundle of spawn.git"
    found=$WORK/unpacked2/$f
    prerequisites=$(awk 'NR == 1 { next } /^$/ { exit } /^-/ { n++ } END { print n + 0 }' "$found" 2>/dev/null || echo 0)
    [ "$prerequisites" -ge 1 ] || fail "(3) spawn.git increment bundle names no prerequisites"
    git init -q --bare "$WORK/restore.git"
    git --git-dir="$WORK/restore.git" fetch -q "$full_spawn" 'refs/*:refs/*' 2>"$WORK/fetch.err" &&
        git --git-dir="$WORK/restore.git" fetch -q "$found" 'refs/*:refs/*' 2>>"$WORK/fetch.err" &&
        [ "$(heads_of "$WORK/restore.git")" = "$want" ] ||
        fail "(3) full + increment fetch of spawn.git did not match source: $(head -c 200 "$WORK/fetch.err")"
    [ "$(jq -r --arg s "$src_other" '[.repos[]? | select(.source == $s) | .unchanged][0] // empty' "$manifest" 2>/dev/null)" = true ] &&
        [ "$(printf '%s' "$inc" | cut -d'|' -f2- | jq -r --arg s "$src_other" '[.repos[]? | select(.source == $s) | .unchanged][0] // empty' 2>/dev/null)" = true ] ||
        fail "(3) increment and record do not mark other.git unchanged"
    bundled=$(printf '%s' "$inc" | cut -d'|' -f2- | jq -c --arg s "$src_spawn" '[.repos[]? | select(.source == $s)][0].bundled // empty')
    moved_commit=$(git --git-dir="$src_spawn" rev-parse refs/heads/spawn/agent_worker_objective_7)
    [ "$(printf '%s' "$bundled" | jq -c 'length')" = 1 ] &&
        [ "$(printf '%s' "$bundled" | jq -r --arg c "$moved_commit" \
            '.[0] | select(.ref == "refs/heads/spawn/agent_worker_objective_7" and .commit == $c) | .ref')" \
            = refs/heads/spawn/agent_worker_objective_7 ] ||
        fail "(3) increment record bundled != refs/heads/spawn/agent_worker_objective_7@$moved_commit: $bundled"
    tag_record=$(printf '%s' "$inc" | cut -d'|' -f2- | jq -c --arg s "$src_tag" '[.repos[]? | select(.source == $s)][0] // empty')
    tag_jq='.file == null and .delta.added == ["refs/tags/v1"] and .delta.removed == ["refs/heads/scratch"] and .bundled == []'
    printf '%s' "$tag_record" | jq -e ".bytes == 0 and $tag_jq" >/dev/null 2>&1 ||
        fail "(3) increment record does not name tag.git delta with no file: $tag_record"
    jq -e --arg s "$src_tag" "[.repos[]? | select(.source == \$s)][0] | $tag_jq" "$manifest" >/dev/null 2>&1 ||
        fail "(3) increment manifest does not name tag.git delta with no file"
    [ ! -e "$WORK/unpacked2/repos/tag.git.bundle" ] || fail "(3) increment holds a bundle of tag.git"
    echo "j12: 031: increment: $(field "$inc" '.stored_bytes') bytes stored for $(field "$inc" '.transcripts.bytes') bytes of transcripts, in $incr_ms ms"
fi

echo "j12: [031 (4)] the restore drill restores the newest dump to its record's counts"
add_missions 136 145
latest=$(newest backup.dumped)
others_before=$(others)
now_events=$(events_now)
verified_before=$(count_records backup.verified)
backup verify SPAWN_BACKUP_DRILL_DATABASE_URL="$DRILL_URL"
[ "$status" -eq 0 ] || fail "(4) \`spawn backup verify\` exited $status ($(err | tail -n 1))"
drill_ms=$took
ver=$(newest backup.verified)
[ "$(count_records backup.verified)" -gt "$verified_before" ] || fail "(4) drill recorded no backup.verified"
[ "$(field "$ver" '.ok')" = true ] || fail "(4) drill recorded ok [$(field "$ver" '.ok')]: $(field "$ver" '.reason // empty')"
[ "$(field "$ver" '.dumped_event_id')" = "$(event_of "$latest")" ] &&
    field "$latest" '.keys[]' | grep -qxF -- "$(field "$ver" '.key')" ||
    fail "(4) drill key/dumped_event_id mismatch"
[ "$(field "$ver" '.events') $(field "$ver" '.max_event_id')" = "$(field "$latest" '.events') $(field "$latest" '.max_event_id')" ] &&
    [ "$(field "$ver" '.expected.events') $(field "$ver" '.expected.max_event_id')" = "$(field "$latest" '.events') $(field "$latest" '.max_event_id')" ] ||
    fail "(4) drill restored counts mismatch dump record"
want_kind=incremental
if [ "$(date -u +%G%V)" != "$week1" ]; then want_kind=full; fi
[ "$(field "$ver" '.bundle.checked')" = true ] && [ "$(field "$ver" '.bundle.kind')" = "$want_kind" ] ||
    fail "(4) drill bundle != newest ($want_kind)"
scratch=$(field "$ver" '.database // empty')
case "$scratch" in
"" | "$SPAWN_DB_NAME" | postgres | template* | *[!A-Za-z0-9_]*)
    fail "(4) drill restored into invalid database [$scratch]" ;;
*)
    ! db_exists "$scratch" || fail "(4) drill scratch database $scratch still exists" ;;
esac
[ "$(others)" = "$others_before" ] || fail "(4) source records changed during drill: $others_before -> $(others)"
if [ -n "$db_password" ] && records backup.verified | grep -qF -- "$db_password"; then
    fail "(4) the drill's record holds the test database's password"
fi
echo "j12: 031: drill: restored $(field "$ver" '.events') events (max id $(field "$ver" '.max_event_id')) into $scratch in $drill_ms ms; db $now_events"

echo "j12: [031 (5)] the drill refuses without a drill server and fails a corrupted dump"
others_before=$(others)
verified_before=$(count_records backup.verified)
backup verify
[ "$status" -eq 2 ] || fail "(5) drill without SPAWN_BACKUP_DRILL_DATABASE_URL exited $status, not 2"
[ "$(count_records backup.verified)" -gt "$verified_before" ] &&
    [ "$(field "$(newest backup.verified)" '.ok')" = false ] &&
    field "$(newest backup.verified)" '.reason // ""' | grep -q SPAWN_BACKUP_DRILL_DATABASE_URL ||
    fail "(5) without drill server no backup.verified ok=false names SPAWN_BACKUP_DRILL_DATABASE_URL"
[ "$(others)" = "$others_before" ] || fail "(5) drill without server changed source records"

latest=$(newest backup.dumped)
for key in $(field "$latest" '.keys[]'); do
    file=$(object "$key")
    python3 -I -c 'import sys; p=sys.argv[1]; d=bytearray(open(p,"rb").read()); d[len(d)//2]^=0xFF; open(p,"wb").write(d)' "$file" ||
        harness "cannot corrupt $key"
done
verified_before=$(count_records backup.verified)
backup verify SPAWN_BACKUP_DRILL_DATABASE_URL="$DRILL_URL"
corrupt_ms=$took
bad=$(newest backup.verified)
[ "$status" -eq 1 ] || fail "(5) corrupted dump drill exited $status, not 1"
[ "$(count_records backup.verified)" -gt "$verified_before" ] && [ "$(field "$bad" '.ok')" = false ] &&
    [ -n "$(field "$bad" '.reason // empty')" ] ||
    fail "(5) corrupted dump drill recorded no ok=false with reason"
left=$(field "$bad" '.database // empty')
if [ -n "$left" ] && [ "$left" != "$SPAWN_DB_NAME" ] && db_exists "$left"; then
    fail "(5) failed drill left scratch database $left behind"
fi
echo "j12: 031: corrupted dump: drill failed in $corrupt_ms ms: $(field "$bad" '.reason // empty' | head -c 200)"

echo "j12: [031 (6)] the alert and the limit"
junk=junk/kept-elsewhere.bin
head -c 1500000 /dev/urandom >"$(object "$junk")"
jq -n --arg key "$junk" --argjson size 1500000 \
    '{key: $key, etag: "0", size: $size, meta: {}, modified: "2026-01-01T00:00:00.000Z"}' >"$(object "$junk").json"
held6=$(held)
lines=$(log_lines)
backup dump SPAWN_BACKUP_R2_ALERT_MB=1
[ "$status" -eq 0 ] || fail "(6) dump over alert exited $status: $(err | tail -n 2 | tr '\n' ' ')"
rec6=$(newest backup.dumped)
key6=$(field "$rec6" '.keys[0] // empty')
printf '%s' "$key6" | grep -Eq '^postgres/hourly/' && has_object "$key6" && [ "$key6" != "$key2" ] &&
    [ "$(field "$rec6" '.over_alert')" = true ] && [ "$(field "$rec6" '.alert_bytes')" = 1000000 ] &&
    [ "$(field "$rec6" '.limit_bytes')" = 10000000000 ] && [ "$(field "$rec6" '.held_bytes')" = "$held6" ] ||
    fail "(6) dump over 1 MB alert did not record expected alert fields (key [$key6], held $held6)"
held7=$(held)
lines=$(log_lines)
backup bundle SPAWN_BACKUP_R2_ALERT_MB=1 SPAWN_BACKUP_R2_LIMIT_MB=1
bun2=$(newest backup.bundled)
puts=$(requests_since "$lines" | awk '$1 == "PUT" && $2 ~ /^bundles\//' | head -n 3)
[ -z "$puts" ] || fail "(6) bundle over 1 MB limit still stored: $puts"
[ "$(event_of "$bun2")" != "$(event_of "$inc")" ] && [ "$(field "$bun2" '.keys | length')" = 0 ] &&
    [ "$(field "$bun2" '.skipped | length')" -ge 1 ] && [ "$(field "$bun2" '.limit_bytes')" = 1000000 ] &&
    [ "$(field "$bun2" '.held_bytes')" = "$held7" ] &&
    field "$bun2" '[.skipped[]?.reason] | join(" ")' | grep -qi limit ||
    fail "(6) bundle over limit did not record skipped tier with limit"
dumped_before=$(count_records backup.dumped)
lines=$(log_lines)
backup dump SPAWN_BACKUP_R2_ALERT_MB=1 SPAWN_BACKUP_R2_LIMIT_MB=1
[ "$status" -eq 4 ] || fail "(6) dump over limit exited $status, not 4"
rec7=$(newest backup.dumped)
puts=$(requests_since "$lines" | awk '$1 == "PUT"' | head -n 3)
[ -z "$puts" ] || fail "(6) dump over limit still wrote to R2: $puts"
[ "$(count_records backup.dumped)" -gt "$dumped_before" ] && [ "$(field "$rec7" '.keys | length')" = 0 ] &&
    [ "$(field "$rec7" '[.skipped[]? | select(.tier == "hourly")] | length')" -ge 1 ] &&
    [ "$(field "$rec7" '.limit_bytes')" = 1000000 ] &&
    field "$rec7" '[.skipped[]?.reason] | join(" ")' | grep -qi limit ||
    fail "(6) dump over limit did not record hourly tier skipped for limit"

echo "j12: 031: backups, bundles, drill, alert and limit passed"
exit 0
}

# === Run: 031 beside 030 ===
started=$(date +%s)
pid_031=""
pid_cur=""
stop_sections() {
    for pid in $pid_cur $pid_031; do kill "$pid" 2>/dev/null || true; done
    for pid in $pid_cur $pid_031; do wait "$pid" 2>/dev/null || true; done
}
trap 'trap - EXIT; set +e; stop_sections' EXIT
trap 'exit 130' INT TERM

echo "j12: [031] the backups, beside 030 (no loop)"
(section_031) &
pid_031=$!

echo "j12: [030] the alerts, its own database and loop"
rc_030=0
(section_030) &
pid_cur=$!
wait "$pid_cur" || rc_030=$?
pid_cur=""
echo "j12: 030 ended with exit $rc_030 after $(($(date +%s) - started)) s"

rc_031=0
wait "$pid_031" || rc_031=$?
pid_031=""
echo "j12: 031 ended with exit $rc_031 after $(($(date +%s) - started)) s"
trap - EXIT

if [ "$rc_030" -eq 1 ] || [ "$rc_031" -eq 1 ]; then
    echo "j12: an assertion failed (030 exit $rc_030, 031 exit $rc_031)" >&2
    exit 1
fi
if [ "$rc_030" -ne 0 ] || [ "$rc_031" -ne 0 ]; then
    echo "j12: harness: 030 exit $rc_030, 031 exit $rc_031" >&2
    exit 2
fi
echo "j12: the hold-told journey passed in $(($(date +%s) - started)) s"
exit 0
