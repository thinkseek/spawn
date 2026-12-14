#!/bin/sh
# Black box 099: mission pause & resume — stops resident with D6 checkpoint and
# transcript kept, blocks assignment, suppresses/clears mission_idle alert,
# excludes paused time from Scorecard idle, updates UI models, and resumes in
# the same native session.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

diag_099() {
    [ ! -s "$WORK/loop.log" ] || { echo "099: the loop's last lines:" >&2; tail -n 10 "$WORK/loop.log" >&2; }
    [ ! -s "$WORK/engines.log" ] || { echo "099: engines.log:" >&2; cat "$WORK/engines.log" >&2; }
}
bb_init_loop_world 099 bb_099_runs bb-099 diag_099 psql git jq od bash sed grep awk curl node
bb_require_web_tree
[ -f "$tree/web/src/home.ts" ] || harness "no web/src/home.ts under $tree"

bb_engine >"$WORK/claude" <<'ENGINE'
#!/usr/bin/env bash
[ -n "${BB_PATH-}" ] && PATH=$BB_PATH && export PATH
native=
start=new
while [ $# -gt 0 ]; do
  case "$1" in
  --resume) native=$2 start=resume ;;
  --session-id) native=$2 ;;
  esac
  shift
done
dir=$BB_PROJECTS/$(printf '%s' "$PWD" | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$dir"
transcript=$dir/$native.jsonl
name=${SPAWN_SESSION_ID#session_resident_}
count=0
line() {
  count=$((count + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" "$native" "$1" >>"$transcript"
}
tool() {
  id="toolu_${SPAWN_EXECUTION_ID}_$1"
  shift
  line "\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"$id\",\"name\":\"Bash\",\"input\":{}}],\"stop_reason\":\"tool_use\"}"
  "$@"
  line "\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$id\",\"content\":\"ok\"}]}"
}
turn_ends() {
  printf '\n%s\n❯ ' "$1"
  sleep 1
  line '"type":"system","subtype":"turn_duration","durationMs":1'
}
work=absent
[ -f work.txt ] && work=found
printf '%s|%s|%s|%s|%s|%s|%s\n' "$(date +%s%3N)" "$name" "$SPAWN_EXECUTION_ID" "$start" "$$" "$native" "$work" \
  >>"$BB_WORK/engines.log"
write_work() { printf "bbone's work, written by %s\n" "$SPAWN_EXECUTION_ID" >work.txt; }
printf 'Welcome to Claude Code\n\n❯ '
pending=0
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    if [ "$pending" = 0 ]; then line '"type":"user","message":{"role":"user","content":"prompt"}'; fi
    pending=1
  elif [ "$pending" = 1 ]; then
    if [ "$name" = bbone ] && [ ! -f work.txt ]; then tool work write_work; fi
    turn_ends idle
    pending=0
  fi
done
ENGINE
chmod 755 "$WORK/claude"

SPAWN_ALERT_MISSION_IDLE_SECS=8
SPAWN_RECOVER_BACKOFF_SECS=1
export SPAWN_ALERT_MISSION_IDLE_SECS SPAWN_RECOVER_BACKOFF_SECS
mkdir -p "$WORK/ctl/backlog"
: >"$WORK/engines.log"
bb_scenario_init_db

d6_project=$SPAWN_WORKSPACE_ROOT/.sources/scratch.git
d6_ref_snapshot() { q "select snapshot from spawn_refs where project = '$d6_project' and name = 'agent_resident_$1'"; }
d6_first_checkpoint_done() {
    [ "$(q "select count(*) from spawn_ref_log where project = '$d6_project' and name = 'agent_resident_$1' and reason = 'd6:checkpoint'")" -ge 1 ]
}
d6_checkpoint_rows() {
    q "select count(*) from spawn_ref_log where project = '$d6_project' and name = 'agent_resident_$1' and reason = 'd6:checkpoint' and new_snapshot = '$2'"
}
record() { bb_control_record "$1"; }
objective_assign() {
    psql -d "$SPAWN_DB_NAME" -tA -v ON_ERROR_STOP=1 \
        -c "select spawn_objective_assign($1, $2, '$WORK/ctl/scenarios/$2.sh', 'Objective $2 of 099 mission $1', null)" \
        2>"$WORK/assign.err" | head -n 1 || true
}
task_state() { q "select state from mission_tasks where id = $1"; }
delivered() { [ "$(task_state "$1")" = delivered ]; }
cancel() {
    capture "$SPAWN_BIN" task cancel --id "$1"
    [ "$status" -eq 0 ] || harness "spawn task cancel --id $1 failed: $(err)"
}
records_of() {
    sql "select (kind -> 'detail' -> 'record')::text from spawn_events
          where event_name = 'control.recorded'
            and kind -> 'detail' -> 'record' ->> 'type' = '$1'
            and kind -> 'detail' -> 'record' ->> 'id' = '$2' order by id"
}
event_of() {
    q "select max(id) from spawn_events where event_name = 'control.recorded'
         and kind -> 'detail' -> 'record' ->> 'type' = '$1'
         and kind -> 'detail' -> 'record' ->> 'id' = '$2'"
}
mission_json() {
    bb_api_get /api/missions "$WORK/missions.json"
    jq -c --argjson id "$1" '[.missions[] | select(.id == $id)][0]' "$WORK/missions.json"
}
idle_of() {
    bb_api_get /api/alerts "$WORK/alerts.json"
    jq -c --arg s "mission #$1" '[.[] | select(.kind == "mission_idle" and .subject == $s)]' "$WORK/alerts.json"
}
engine_lines() { awk -F'|' -v n="$1" '$2 == n' "$WORK/engines.log"; }
live_execution() {
    q "select execution_id from agent_executions where session_id = 'session_resident_$1'
        and ended_at_ms is null order by started_at_ms desc limit 1"
}
executions_of() { q "select count(*) from agent_executions where session_id = 'session_resident_$1'"; }
alive() { [ -n "$1" ] && kill -0 "$1" 2>/dev/null; }
bbone_stopped() { [ -z "$(live_execution bbone)" ] && ! alive "$engine_pid"; }
bbone_restarted() { [ "$(engine_lines bbone | wc -l | tr -d ' ')" -gt "$starts_before" ]; }

mission_no=0
for name in bbone bbtwo bbthree bbfour; do
    capture "$SPAWN_BIN" resident propose --name "$name" --charter "Owns the 099 $name work."
    [ "$status" -eq 0 ] || harness "resident propose $name failed: $(err)"
    capture "$SPAWN_BIN" resident approve --name "$name"
    [ "$status" -eq 0 ] || harness "resident approve $name failed: $(err)"
    mission_no=$((mission_no + 1))
    record "{\"type\":\"mission.added\",\"id\":$mission_no,\"text\":\"099 mission $mission_no\",\"origin\":\"human\",\"sources\":[]}" >/dev/null
    record "{\"type\":\"mission.configured\",\"id\":$mission_no,\"accept\":\"gate\",\"gate\":\"$WORK/ctl/scenarios\",""$(
    )""\"objectives\":{\"backlog\":\"$WORK/ctl/backlog\",\"resident\":\"$name\",\"workers\":1}}" >/dev/null
done
record '{"type":"mission.closed","id":4,"state":"done","summary":"099 closes it"}' >/dev/null
[ "$(q "select state from mission_missions where id = 4")" = done ] || harness "mission 4 did not close"

start_loop
start_serve

t1=$(objective_assign 1 1)
[ -n "$t1" ] || harness "spawn_objective_assign on mission 1 failed: $(head -c 300 "$WORK/assign.err")"
t2=$(objective_assign 2 1)
[ -n "$t2" ] || harness "spawn_objective_assign on mission 2 failed: $(head -c 300 "$WORK/assign.err")"
t3=$(objective_assign 3 1)
[ -n "$t3" ] || harness "spawn_objective_assign on mission 3 failed: $(head -c 300 "$WORK/assign.err")"
for task in "$t1" "$t2" "$t3"; do
    wait_until 60 delivered "$task" || harness "task #$task not delivered within 60 s ($(task_state "$task"))"
done
bbone_cp_snapshot=""
if wait_until 60 d6_first_checkpoint_done bbone; then
    bbone_cp_snapshot=$(d6_ref_snapshot bbone)
else
    check_failed "bbone's first-turn checkpoint did not move its D6 ref within 60 s"
fi
first=$(engine_lines bbone | head -n 1)
[ -n "$first" ] || harness "bbone's engine logged no start"
native=$(printf '%s' "$first" | cut -d'|' -f6)
engine_pid=$(printf '%s' "$first" | cut -d'|' -f5)
[ -n "$(live_execution bbone)" ] || harness "bbone has no running execution before pause"
cancel "$t2"
cancel "$t3"

capture "$SPAWN_BIN" mission pause --id 3 --reason "099: the owner holds mission 3"
p3_status=$status
p3_err=$(err)

# (1) the pause
capture "$SPAWN_BIN" mission pause --id 1 --reason "099: the owner holds mission 1"
[ "$status" -eq 0 ] || check_failed "(1) spawn mission pause --id 1 exited $status: $(err | head -c 300)"
[ "$p3_status" -eq 0 ] || check_failed "(1) spawn mission pause --id 3 exited $p3_status: $(printf '%s' "$p3_err" | head -c 300)"
expect_eq "$(records_of mission.paused 1 | jq -sc '[.[] | {id, reason}]')" \
    '[{"id":1,"reason":"099: the owner holds mission 1"}]' "(1) mission.paused records of mission 1"
p1=$(event_of mission.paused 1)
expect_eq "$(mission_json 1 | jq -c '{state, paused: (.paused | if . == null then null else {event_id, reason, at: (.at_ms | type)} end)}')" \
    "{\"state\":\"active\",\"paused\":{\"event_id\":${p1:-null},\"reason\":\"099: the owner holds mission 1\",\"at\":\"number\"}}" \
    "(1) /api/missions' mission 1"
capture "$SPAWN_BIN" mission pause --id 1 --reason "again"
[ "$status" -ne 0 ] || check_failed "(1) second pause of mission 1 exited 0"
expect_eq "$(records_of mission.paused 1 | wc -l | tr -d ' ')" 1 "(1) mission.paused count after second pause"
capture "$SPAWN_BIN" mission pause --id 4 --reason "closed"
[ "$status" -ne 0 ] || check_failed "(1) pause of closed mission 4 exited 0"
expect_eq "$(records_of mission.paused 4 | wc -l | tr -d ' ')" 0 "(1) mission.paused count for closed mission 4"
note "(1) checked: the pause"

# (2) resident stopped, branch and transcript kept
if wait_until 20 bbone_stopped; then
    bbone_ref_now=$(d6_ref_snapshot bbone)
    if [ -z "$bbone_ref_now" ]; then
        check_failed "(2) bbone's D6 ref agent_resident_bbone is missing after pause"
    elif [ "$(d6_checkpoint_rows bbone "$bbone_ref_now")" -lt 1 ]; then
        check_failed "(2) bbone's D6 ref holds no checkpoint after pause (was ${bbone_cp_snapshot:-unknown}, now $bbone_ref_now)"
    fi
    transcript=$(find "$BB_PROJECTS" -name "$native.jsonl" 2>/dev/null | head -n 1)
    [ -n "$transcript" ] && [ -s "$transcript" ] || check_failed "(2) bbone transcript $native.jsonl gone/empty"
    before=$(executions_of bbone)
    sleep 8
    expect_eq "$(executions_of bbone)" "$before" "(2) bbone executions 8 s after stop"
    expect_eq "$(task_state "$t1")" delivered "(2) mission 1's task #$t1 while paused"
else
    check_failed "(2) bbone still runs 20 s after mission 1 pause"
fi
note "(2) checked: the resident"

# (3) no assignment while paused
t3b=$(objective_assign 3 2)
if [ -n "$t3b" ]; then
    check_failed "(3) spawn_objective_assign on paused mission 3 made task #$t3b"
else
    grep -qi paused "$WORK/assign.err" || check_failed "(3) refusal did not name pause: $(head -c 300 "$WORK/assign.err")"
fi
note "(3) checked: no assignment"

# (4) no idle alert, Scorecard, page models
open_two() { [ "$(idle_of 2 | jq -c '[.[] | .state]')" = '["open"]' ]; }
if wait_until 40 open_two; then
    expect_eq "$(idle_of 3 | jq length)" 0 "(4) mission_idle alerts for paused mission 3"
    bb_api_get "/api/scorecard/fleet?window=24h" "$WORK/scorecard.json"
    expect_eq "$(jq -c '[.missions[] | select(.mission == 2) | .idle]' "$WORK/scorecard.json")" '[true]' "(4) mission 2 idle flag"
    got=$(jq -c '[.missions[] | select(.mission == 3)][0]' "$WORK/scorecard.json")
    expect_eq "$(printf '%s' "$got" | jq -c '{idle,
        paused: ((.paused_hours | type) == "number" and .paused_hours > 0),
        within: ((.idle_hours // 0) + (.paused_hours // 0) <= (.hours // 0) + 0.001)}')" \
        '{"idle":false,"paused":true,"within":true}' "(4) Scorecard row of paused mission 3: $got"
    cat >"$WORK/page.test.mjs" <<'EOF'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const env = process.env;
const { laneState } = await import(pathToFileURL(`${env.BB_TREE}/web/src/missionTimeline.ts`).href);
const { normalizeHome, MISSION_BADGE } = await import(pathToFileURL(`${env.BB_TREE}/web/src/homeModel.ts`).href);
const missions = JSON.parse(readFileSync(env.BB_MISSIONS, "utf8"));
const byId = (id) => missions.missions.find((m) => m.id === id);
const home = normalizeHome(JSON.parse(readFileSync(env.BB_HOME, "utf8")));

test("the Missions page's lanes", () => {
  assert.equal(laneState(byId(1)), "paused");
  assert.equal(laneState(byId(3)), "paused");
  assert.equal(laneState(byId(2)), "active");
});
test("Home's missions card", () => {
  const rows = home.missions.items;
  const row = (id) => rows.find((r) => r.id === id);
  const one = row(1);
  assert.ok(one);
  assert.deepEqual(one.status, { kind: "paused", reason: "099: the owner holds mission 1" });
  assert.ok(one.in_flight.length > 0);
  const three = row(3);
  assert.ok(three);
  assert.equal(three.status.kind, "paused");
  assert.deepEqual(three.in_flight, []);
  assert.equal(MISSION_BADGE[one.status.kind].en, "Paused");
  assert.equal(row(2)?.status.kind, "idle");
  assert.deepEqual(rows.filter((r) => r.status.kind === "paused").map((r) => r.id).sort(), [1, 3]);
  assert.equal(home.missions.paused, 2);
  const idle = rows.filter((r) => r.status.kind === "idle").map((r) => r.id);
  assert.ok(idle.includes(2) && !idle.includes(3));
  assert.equal(home.missions.idle, idle.length);
});
EOF
    bb_api_get /api/missions "$WORK/missions.json"
    bb_api_get /api/home "$WORK/home.json"
    bb_run_node_test "(4) web/src over /api/missions and /api/home" "$WORK/page.test.mjs" "$WORK/page.out" \
        BB_TREE="$tree" BB_MISSIONS="$WORK/missions.json" BB_HOME="$WORK/home.json"
    capture "$SPAWN_BIN" mission pause --id 2 --reason "099: the owner holds mission 2"
    [ "$status" -eq 0 ] || check_failed "(4) spawn mission pause --id 2 exited $status: $(err | head -c 300)"
    p2=$(event_of mission.paused 2)
    cleared_two() { [ "$(idle_of 2 | jq -c '[.[] | .state]')" = '["cleared"]' ]; }
    wait_until 10 cleared_two || true
    expect_eq "$(idle_of 2 | jq -c '[.[] | [.state, .cleared_evidence.event_id]]')" "[[\"cleared\",${p2:-null}]]" \
        "(4) mission 2's mission_idle alert 10 s after pause"
else
    check_failed "(4) mission 2 had no open mission_idle alert within 40 s"
fi
note "(4) checked: no idle alert, the Scorecard, the page"

# (5) the resume
starts_before=$(engine_lines bbone | wc -l | tr -d ' ')
capture "$SPAWN_BIN" mission resume --id 1
[ "$status" -eq 0 ] || check_failed "(5) spawn mission resume --id 1 exited $status: $(err | head -c 300)"
expect_eq "$(records_of mission.unpaused 1 | jq -sc '[.[] | {id, pause_event}]')" \
    "[{\"id\":1,\"pause_event\":${p1:-null}}]" "(5) mission.unpaused records of mission 1"
expect_eq "$(mission_json 1 | jq -c .paused)" null "(5) /api/missions' mission 1 pause after resume"
if wait_until 30 bbone_restarted; then
    again=$(engine_lines bbone | tail -n 1)
    expect_eq "$(printf '%s' "$again" | cut -d'|' -f4,6,7)" "resume|$native|found" "(5) bbone resume state"
else
    check_failed "(5) bbone's engine did not start again within 30 s of resume"
fi
capture "$SPAWN_BIN" mission resume --id 3
[ "$status" -eq 0 ] || check_failed "(5) spawn mission resume --id 3 exited $status: $(err | head -c 300)"
t3c=$(objective_assign 3 2)
[ -n "$t3c" ] || check_failed "(5) spawn_objective_assign on resumed mission 3 failed: $(head -c 300 "$WORK/assign.err")"
note "(5) checked: the resume"

bb_expect_failures_empty
echo "099: a paused mission gets no work, its resident stopped with its branch and transcript kept, no idle alert, no idle hours, and reads paused; its resume goes on in the same session"
exit 0
