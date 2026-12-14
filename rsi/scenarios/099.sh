#!/bin/sh
# Black box 099: mission pause & resume — stops resident with D6 checkpoint and
# transcript kept, blocks assignment, suppresses/clears mission_idle alert,
# excludes paused time from Scorecard idle, updates UI models, and resumes in same session.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"

diag_099() {
    jn_dump_tail "099: loop.log" "$WORK/loop.log" 10
    jn_dump_tail "099: engines.log" "$WORK/engines.log" 20
}
bb_init_loop_world 099 bb_099_runs bb-099 diag_099 psql git jq od bash sed grep awk curl node
bb_require_web_tree
[ -f "$tree/web/src/home.ts" ] || harness "no web/src/home.ts under $tree"

jn_write_engine "$WORK/claude" <<'ENGINE'
name=${SPAWN_SESSION_ID#session_resident_}
work=absent
[ -f work.txt ] && work=found
printf '%s|%s|%s|%s|%s|%s|%s\n' "$(date +%s%3N)" "$name" "$SPAWN_EXECUTION_ID" "$mode" "$$" "$native" "$work" \
  >>"$BB_WORK/engines.log"
printf 'Welcome to Claude Code\n\n❯ '
pending=0
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
  elif [ "$pending" = 1 ]; then
    if [ "$name" = bbone ] && [ ! -f work.txt ]; then
      id="toolu_${SPAWN_EXECUTION_ID}_work"
      tool_use "$id"
      printf "bbone's work, written by %s\n" "$SPAWN_EXECUTION_ID" >work.txt
      tool_res "$id"
    fi
    turn_ends idle
    pending=0
  fi
done
ENGINE

SPAWN_ALERT_MISSION_IDLE_SECS=8
SPAWN_RECOVER_BACKOFF_SECS=1
export SPAWN_ALERT_MISSION_IDLE_SECS SPAWN_RECOVER_BACKOFF_SECS
mkdir -p "$WORK/ctl/backlog"
: >"$WORK/engines.log"
bb_scenario_init_db

d6_project=$SPAWN_WORKSPACE_ROOT/.sources/scratch.git
d6_ref_snapshot() { q "select snapshot from spawn_refs where project = '$d6_project' and name = 'agent_resident_$1'"; }
d6_cp_count() {
    q "select count(*) from spawn_ref_log where project = '$d6_project' and name = 'agent_resident_$1' and reason = 'd6:checkpoint' ${2-}"
}
d6_first_cp() { [ "$(d6_cp_count "$1")" -ge 1 ]; }
objective_assign() {
    psql -d "$SPAWN_DB_NAME" -tA -v ON_ERROR_STOP=1 \
        -c "select spawn_objective_assign($1, $2, '$WORK/ctl/scenarios/$2.sh', 'Objective $2 of 099 mission $1', null)" \
        2>"$WORK/assign.err" | head -n 1 || true
}
delivered() { [ "$(jn_task_state "$1")" = delivered ]; }
records_of() { jn_ctrl_records "$1" id "$2" | cut -d'|' -f2-; }
mission_json() {
    bb_api_get /api/missions "$WORK/missions.json"
    jq -c --argjson id "$1" '[.missions[] | select(.id == $id)][0]' "$WORK/missions.json"
}
idle_of() {
    bb_api_get /api/alerts "$WORK/alerts.json"
    jq -c --arg s "mission #$1" '[.[] | select(.kind == "mission_idle" and .subject == $s)]' "$WORK/alerts.json"
}
engine_lines() { awk -F'|' -v n="$1" '$2 == n' "$WORK/engines.log"; }
bbone_stopped() { [ -z "$(jn_rec_live_exec session_resident_bbone)" ] && ! kill -0 "$engine_pid" 2>/dev/null; }
bbone_restarted() { [ "$(engine_lines bbone | wc -l | tr -d ' ')" -gt "$starts_before" ]; }
run_mission_cmd() { # <label> <subcmd> <id> [extra...]
    rmc_l=$1 rmc_sub=$2 rmc_id=$3
    shift 3
    capture "$SPAWN_BIN" mission "$rmc_sub" --id "$rmc_id" "$@"
    [ "$status" -eq 0 ] || check_failed "$rmc_l mission $rmc_sub --id $rmc_id exited $status: $(err | head -c 300)"
}

mission_no=0
for name in bbone bbtwo bbthree bbfour; do
    jn_resident_add "$name" "Owns the 099 $name work."
    mission_no=$((mission_no + 1))
    bb_control_record "{\"type\":\"mission.added\",\"id\":$mission_no,\"text\":\"099 mission $mission_no\",\"origin\":\"human\",\"sources\":[]}" >/dev/null
    cfg_json="{\"type\":\"mission.configured\",\"id\":$mission_no,\"accept\":\"gate\",\"gate\":\"$WORK/ctl/scenarios\","
    cfg_json="$cfg_json\"objectives\":{\"backlog\":\"$WORK/ctl/backlog\",\"resident\":\"$name\",\"workers\":1}}"
    bb_control_record "$cfg_json" >/dev/null
done
bb_control_record '{"type":"mission.closed","id":4,"state":"done","summary":"099 closes it"}' >/dev/null
[ "$(jn_mcol 4 state)" = done ] || harness "mission 4 did not close"

start_loop
start_serve

for m in 1 2 3; do
    tid=$(objective_assign "$m" 1)
    [ -n "$tid" ] || harness "spawn_objective_assign mission $m failed: $(head -c 300 "$WORK/assign.err")"
    eval "t$m=\$tid"
    wait_until 60 delivered "$tid" || harness "task #$tid not delivered within 60 s ($(jn_task_state "$tid"))"
done
bbone_cp_snapshot=""
if wait_until 60 d6_first_cp bbone; then
    bbone_cp_snapshot=$(d6_ref_snapshot bbone)
else
    check_failed "bbone first-turn checkpoint did not move D6 ref within 60 s"
fi
first=$(engine_lines bbone | head -n 1)
[ -n "$first" ] || harness "bbone engine logged no start"
native=$(printf '%s' "$first" | cut -d'|' -f6)
engine_pid=$(printf '%s' "$first" | cut -d'|' -f5)
[ -n "$(jn_rec_live_exec session_resident_bbone)" ] || harness "bbone not running before pause"
bb_must_spawn task cancel --id "$t2"
bb_must_spawn task cancel --id "$t3"

# (1) the pause
run_mission_cmd "(1)" pause 3 --reason "099: the owner holds mission 3"
run_mission_cmd "(1)" pause 1 --reason "099: the owner holds mission 1"
expect_eq "$(records_of mission.paused 1 | jq -sc '[.[] | {id, reason}]')" \
    '[{"id":1,"reason":"099: the owner holds mission 1"}]' "(1) mission.paused 1"
p1=$(jn_ctrl_event_id max mission.paused 1)
expect_eq "$(mission_json 1 | jq -c '{state, paused: (.paused | if . == null then null else {event_id, reason, at: (.at_ms | type)} end)}')" \
    "{\"state\":\"active\",\"paused\":{\"event_id\":${p1:-null},\"reason\":\"099: the owner holds mission 1\",\"at\":\"number\"}}" \
    "(1) /api/missions 1"
for pair in "1:again:1" "4:closed:0"; do
    mid=${pair%%:*} rest=${pair#*:}
    capture "$SPAWN_BIN" mission pause --id "$mid" --reason "${rest%%:*}"
    [ "$status" -ne 0 ] || check_failed "(1) invalid pause mission $mid exited 0"
    expect_eq "$(records_of mission.paused "$mid" | wc -l | tr -d ' ')" "${rest#*:}" "(1) pause count $mid"
done

# (2) resident stopped, branch and transcript kept
if wait_until 20 bbone_stopped; then
    bbone_ref_now=$(d6_ref_snapshot bbone)
    if [ -z "$bbone_ref_now" ] || [ "$(d6_cp_count bbone "and new_snapshot = '$bbone_ref_now'")" -lt 1 ]; then
        check_failed "(2) bbone D6 ref missing/unchanged (${bbone_cp_snapshot:-unknown} -> ${bbone_ref_now:-none})"
    fi
    transcript=$(find "$BB_PROJECTS" -name "$native.jsonl" 2>/dev/null | head -n 1)
    [ -n "$transcript" ] && [ -s "$transcript" ] || check_failed "(2) bbone transcript gone/empty"
    before=$(q "select count(*) from agent_executions where session_id = 'session_resident_bbone'")
    sleep 8
    expect_eq "$(q "select count(*) from agent_executions where session_id = 'session_resident_bbone'")" "$before" "(2) bbone executions"
    expect_eq "$(jn_task_state "$t1")" delivered "(2) task #$t1 while paused"
else
    check_failed "(2) bbone still runs 20 s after pause"
fi

# (3) no assignment while paused
t3b=$(objective_assign 3 2)
if [ -n "$t3b" ]; then
    check_failed "(3) assigned task #$t3b on paused mission 3"
else
    grep -qi paused "$WORK/assign.err" || check_failed "(3) refusal missing paused: $(head -c 300 "$WORK/assign.err")"
fi

# (4) no idle alert, Scorecard, page models
open_two() { [ "$(idle_of 2 | jq -c '[.[] | .state]')" = '["open"]' ]; }
if wait_until 40 open_two; then
    expect_eq "$(idle_of 3 | jq length)" 0 "(4) idle alerts for paused 3"
    bb_api_get "/api/scorecard/fleet?window=24h" "$WORK/scorecard.json"
    expect_eq "$(jq -c '[.missions[] | select(.mission == 2) | .idle]' "$WORK/scorecard.json")" '[true]' "(4) mission 2 idle"
    got=$(jq -c '[.missions[] | select(.mission == 3)][0]' "$WORK/scorecard.json")
    expect_eq "$(printf '%s' "$got" | jq -c '{idle,
        paused: ((.paused_hours | type) == "number" and .paused_hours > 0),
        within: ((.idle_hours // 0) + (.paused_hours // 0) <= (.hours // 0) + 0.001)}')" \
        '{"idle":false,"paused":true,"within":true}' "(4) Scorecard mission 3: $got"
    cat >"$WORK/page.test.mjs" <<'EOF'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const env = process.env;
const { laneState } = await import(pathToFileURL(`${env.BB_TREE}/web/src/missionTimeline.ts`).href);
const { normalizeHome, MISSION_BADGE } = await import(pathToFileURL(`${env.BB_TREE}/web/src/homeModel.ts`).href);
const missions = JSON.parse(readFileSync(env.BB_MISSIONS, "utf8")).missions;
const home = normalizeHome(JSON.parse(readFileSync(env.BB_HOME, "utf8")));

test("Missions lanes & Home card", () => {
  assert.equal(laneState(missions.find((m) => m.id === 1)), "paused");
  assert.equal(laneState(missions.find((m) => m.id === 3)), "paused");
  assert.equal(laneState(missions.find((m) => m.id === 2)), "active");
  const rows = home.missions.items;
  const row = (id) => rows.find((r) => r.id === id);
  const one = row(1);
  assert.ok(one && one.in_flight.length > 0);
  assert.deepEqual(one.status, { kind: "paused", reason: "099: the owner holds mission 1" });
  assert.equal(row(3)?.status.kind, "paused");
  assert.deepEqual(row(3)?.in_flight, []);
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
    run_mission_cmd "(4)" pause 2 --reason "099: the owner holds mission 2"
    p2=$(jn_ctrl_event_id max mission.paused 2)
    cleared_two() { [ "$(idle_of 2 | jq -c '[.[] | .state]')" = '["cleared"]' ]; }
    wait_until 10 cleared_two || true
    expect_eq "$(idle_of 2 | jq -c '[.[] | [.state, .cleared_evidence.event_id]]')" "[[\"cleared\",${p2:-null}]]" \
        "(4) mission 2 idle alert cleared"
else
    check_failed "(4) mission 2 had no open mission_idle alert within 40 s"
fi

# (5) the resume
starts_before=$(engine_lines bbone | wc -l | tr -d ' ')
run_mission_cmd "(5)" resume 1
expect_eq "$(records_of mission.unpaused 1 | jq -sc '[.[] | {id, pause_event}]')" \
    "[{\"id\":1,\"pause_event\":${p1:-null}}]" "(5) mission.unpaused 1"
expect_eq "$(mission_json 1 | jq -c .paused)" null "(5) /api/missions 1 after resume"
if wait_until 30 bbone_restarted; then
    again=$(engine_lines bbone | tail -n 1)
    expect_eq "$(printf '%s' "$again" | cut -d'|' -f4,6,7)" "resume|$native|found" "(5) bbone resume state"
else
    check_failed "(5) bbone did not restart within 30 s of resume"
fi
run_mission_cmd "(5)" resume 3
t3c=$(objective_assign 3 2)
[ -n "$t3c" ] || check_failed "(5) assign on resumed mission 3 failed: $(head -c 300 "$WORK/assign.err")"

bb_expect_failures_empty
echo "099: mission pause & resume passed"
exit 0
