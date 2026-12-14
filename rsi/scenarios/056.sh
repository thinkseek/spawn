#!/bin/sh
# Black box 056: validator_defect alerts fire once per source+scenario for open missions only,
# stay out of Home's Needs you, and clear on passed, reused, gone, or all missions closed.
set -eu

asserted=""
tree=$(pwd)
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

diag_056() {
    [ ! -s "$WORK/loop.log" ] || { echo "056: the loop's last lines:" >&2; tail -n 10 "$WORK/loop.log" >&2; }
    if [ -n "$database_made" ]; then
        echo "056: the task records (event id, recorded ms, type, task):" >&2
        psql -d "$SPAWN_DB_NAME" -tA -c "select id, recorded_at_ms, kind -> 'detail' -> 'record' ->> 'type',
                   kind -> 'detail' -> 'record' ->> 'id'
              from spawn_events where session_id = 'session_control' and event_name = 'control.recorded'
               and kind -> 'detail' -> 'record' ->> 'type' like 'task.%' order by id" >&2 2>/dev/null || true
        echo "056: the task notices (key, fired event id, fired ms):" >&2
        psql -d "$SPAWN_DB_NAME" -tA -c "select key, fired_event_id, fired_at_ms from spawn_alerts
             where kind = 'task_state' order by fired_event_id" >&2 2>/dev/null || true
        echo "056: now $(date +%s%3N) ms" >&2
        echo "056: the validator alerts (key, subject, state, evidence, cleared evidence):" >&2
        psql -d "$SPAWN_DB_NAME" -tA -c "select key, subject, state, evidence::text, coalesce(cleared_evidence::text, '')
            from spawn_alerts where kind = 'validator_defect' order by fired_event_id" >&2 2>/dev/null || true
    fi
}
bb_init_loop_world 056 bb_056_runs bb-056 diag_056 psql git jq od bash sed grep awk curl node
bb_require_web_tree
[ -f "$tree/web/src/home.ts" ] || harness "no web/src/home.ts under $tree (run from the candidate's tree)"
bb_make_quiet_engine
bb_scenario_init_db

record() { bb_control_record "$1"; }

ext=sh
V1="vone.$ext" V0="vzero.$ext" V2="vtwo.$ext" V3="vthree.$ext" V4="vfour.$ext" V5="vfive.$ext" OTHER="other.$ext"
B=$(printf 'bb-056-base' | sha1sum | cut -c1-40)
C=$(printf 'bb-056-candidate' | sha1sum | cut -c1-40)
SOURCE=$WORK/source-bb

landing=0
moved() {
    landing=$((landing + 1))
    record "{\"type\":\"source.moved\",\"source\":\"$SOURCE\",\"request\":$((900 + landing)),\"from\":\"$B\",""$(
    )""\"to\":\"$C\",\"missions\":$1,\"verdict\":\"accepted\",\"validator_defects\":$2,\"by\":\"human\"}"
}
gated() {
    record "{\"type\":\"task.reported\",\"id\":$1,\"commit\":\"$C\"}" >/dev/null
    record "{\"type\":\"task.gated\",\"id\":$1,\"verdict\":\"rejected\",\"revision\":$2,\"base\":\"$B\",\"scenarios\":4,\"reason\":\"regression: a scenario fails on the candidate\",$3}"
}
close_mission() {
    capture "$SPAWN_BIN" mission close --id "$1" --state done --summary "056 closes it"
    [ "$status" -eq 0 ] || harness "spawn mission close --id $1 failed: $(err)"
    q "select max(id) from spawn_events where event_name = 'control.recorded'
         and kind -> 'detail' -> 'record' ->> 'type' = 'mission.closed'
         and kind -> 'detail' -> 'record' ->> 'id' = '$1'"
}
marker=100
write_marker() {
    marker=$((marker + 1))
    record "{\"type\":\"task.assigned\",\"id\":$marker,\"mission_id\":4,\"objective\":$marker,\"kind\":\"ephemeral\",""$(
    )""\"created_by\":\"spawn-integrate\",\"agent_id\":\"agent_worker_objective_$marker\",""$(
    )""\"session_id\":\"session_worker_objective_$marker\",\"scenario\":\"$WORK/ctl/scenarios/objective-$marker\",\"brief\":\"marker\"}"
}
marker_seen() {
    [ "$(q "select count(*) from spawn_alerts where kind = 'task_state' and subject = 'task #$marker'
              and (evidence ->> 'event_id')::bigint >= $1")" -gt 0 ]
}
read_past() {
    m=$(write_marker)
    wait_until 30 marker_seen "$m" || harness "$1: 30 s after record $m the loop's alert step fired no task notice"
}
until_reading() {
    reading_by=$(($(now) + 60))
    while :; do
        m=$(write_marker)
        wait_until 5 marker_seen "$m" && return 0
        [ "$(now)" -lt "$reading_by" ] || harness "the start: 60 s of markers ($m) and no task notice fired"
    done
}

alerts_json() { bb_api_get "/api/alerts" "$WORK/alerts.json"; }
open_of() {
    alerts_json
    jq -c --arg s "$1" '[.[] | select(.kind == "validator_defect" and .state == "open" and .evidence.scenario == $s)]' "$WORK/alerts.json"
}
all_of() {
    alerts_json
    jq -c --arg s "$1" '[.[] | select(.kind == "validator_defect" and .evidence.scenario == $s)]' "$WORK/alerts.json"
}
cleared_by() {
    alerts_json
    jq -c --arg s "$1" '[.[] | select(.kind == "validator_defect" and .evidence.scenario == $s)
        | if .state == "open" then "open" else {cause: .cleared_evidence.cause, event_id: .cleared_evidence.event_id} end]
        | if length == 0 then "none" else . end' "$WORK/alerts.json"
}
needs() {
    alerts_json
    bb_api_get "/api/home" "$WORK/home.json"
    cat >"$WORK/$1.test.mjs" <<EOF
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const env = process.env;
const { normalizeHome } = await import(pathToFileURL(\`\${env.BB_TREE}/web/src/homeModel.ts\`).href);
const { alertTitle } = await import(pathToFileURL(\`\${env.BB_TREE}/web/src/home.ts\`).href);
const alerts = JSON.parse(readFileSync(env.BB_ALERTS, "utf8"));
const home = normalizeHome(JSON.parse(readFileSync(env.BB_HOME, "utf8")));
const validator = alerts.filter((alert) => alert.kind === "validator_defect" && alert.state === "open");
const homeValidator = home.action_required.items.filter((item) =>
  item.subject.kind === "alert" && item.subject.alert_kind === "validator_defect");
const homeAfter = (ms) => {
  assert.ok(home.generated_at_ms >= ms, \`/api/home was worked out at \${home.generated_at_ms}, before \${ms}\`);
  assert.deepEqual(home.freshness.incomplete.filter((read) => read.source === "alerts"), [], "/api/home read the alerts");
};
const words = (alert) => \`\${alertTitle(alert)} \${alert.text ?? ""}\`;
$2
EOF
    bb_run_node_test "$3" "$WORK/$1.test.mjs" "$WORK/$1.out" \
        BB_TREE="$tree" BB_ALERTS="$WORK/alerts.json" BB_HOME="$WORK/home.json" BB_V1="$V1"
}

for id in 1 2 3; do
    record "{\"type\":\"mission.added\",\"id\":$id,\"text\":\"056 mission $id\",\"origin\":\"human\",\"sources\":[]}" >/dev/null
    record "{\"type\":\"mission.configured\",\"id\":$id,\"accept\":\"gate\",\"gate\":\"$WORK/ctl/scenarios\"}" >/dev/null
done
record '{"type":"mission.added","id":4,"text":"056 markers","origin":"human","sources":[]}' >/dev/null
for id in 1 2; do
    record "{\"type\":\"task.assigned\",\"id\":$id,\"mission_id\":$id,\"objective\":$id,\"kind\":\"ephemeral\",""$(
    )""\"created_by\":\"spawn-integrate\",\"agent_id\":\"agent_worker_objective_$id\",""$(
    )""\"session_id\":\"session_worker_objective_$id\",\"scenario\":\"$WORK/ctl/scenarios/objective-$id\",\"brief\":\"Objective $id of 056\"}" >/dev/null
done

start_loop
start_serve
until_reading
close_mission 3 >/dev/null
read_past "mission 3 closed"

# (1) one landing, one alert, its open missions
moved '[1,2,3]' "[\"$V1\"]" >/dev/null
read_past "(1) the landing"
got=$(open_of "$V1")
expect_eq "$(printf '%s' "$got" | jq 'length')" 1 "(1) open validator_defect alerts for $V1: $(printf '%s' "$got" | jq -c '[.[] | {key, subject}]')"
expect_eq "$(printf '%s' "$got" | jq -c '[.[] | .evidence.missions]')" '[[1,2]]' "(1) alert's evidence.missions"
expect_eq "$(printf '%s' "$got" | jq -c '[.[] | .evidence.source]')" "[\"$SOURCE\"]" "(1) alert's evidence.source"
note "(1) checked: one alert for one landing's defect, its open missions"

# (2) said once, missions #1 and #2; not in Home's Needs you
needs one 'test("one validator alert naming the open missions, none in Needs you", () => {
  const mine = validator.filter((alert) => words(alert).includes(env.BB_V1));
  assert.equal(mine.length, 1, `open alerts for ${env.BB_V1}: ${JSON.stringify(mine.map((a) => words(a)))}`);
  const text = words(mine[0]);
  assert.match(text, /#1\b/); assert.match(text, /#2\b/); assert.doesNotMatch(text, /#3\b/);
  homeAfter(mine[0].fired_at_ms);
  assert.deepEqual(homeValidator.map((item) => item.key), [], "Needs you keeps validator defects to the alerts log");
});' "(2) /api/alerts and /api/home's Needs you under web/src/homeModel.ts"
note "(2) checked: the defect is said once, and not in Home's Needs you"

# (3) landing moving only closed missions
moved '[3]' "[\"$V0\"]" >/dev/null
read_past "(3) the closed mission's landing"
expect_eq "$(all_of "$V0" | jq 'length')" 0 "(3) validator_defect alerts for $V0 (closed mission 3 only)"
note "(3) checked: no alert about a closed mission"

# (4) passed, reused, gone
moved '[1,2]' "[\"$V2\",\"$V3\",\"$V4\"]" >/dev/null
read_past "(4) the second landing"
g1=$(gated 1 0 "\"scenario_names\":[\"$OTHER\",\"$V2\",\"$V3\",\"$V4\"],\"passed\":[\"$OTHER\",\"$V2\"],\"reused\":[\"$V3\"]")
read_past "(4) mission 1's gating"
expect_eq "$(cleared_by "$V2")" "[{\"cause\":\"passed\",\"event_id\":$g1}]" "(4) $V2 cleared by passed"
expect_eq "$(cleared_by "$V3")" "[{\"cause\":\"passed\",\"event_id\":$g1}]" "(4) $V3 cleared by reused"
expect_eq "$(cleared_by "$V4")" '["open"]' "(4) $V4 stays open when neither passed nor reused"
g2=$(gated 2 0 "\"scenario_names\":[\"$OTHER\",\"$V2\",\"$V3\"]")
read_past "(4) mission 2's gating"
expect_eq "$(cleared_by "$V4")" "[{\"cause\":\"gone\",\"event_id\":$g2}]" "(4) $V4 cleared as gone"
note "(4) checked: passed, reused, and gone clear it"

# (5) every mission it names closed
moved '[1,2]' "[\"$V5\"]" >/dev/null
read_past "(5) the third landing"
expect_eq "$(open_of "$V5" | jq 'length')" 1 "(5) open alerts for $V5 after its landing"
close_mission 1 >/dev/null
read_past "(5) mission 1 closed"
expect_eq "$(cleared_by "$V5")" '["open"]' "(5) $V5 stays open after one of two missions closed"
c2=$(close_mission 2)
read_past "(5) mission 2 closed"
expect_eq "$(cleared_by "$V5")" "[{\"cause\":\"closed\",\"event_id\":$c2}]" "(5) $V5 cleared once both missions closed"
note "(5) checked: closing every mission clears it"

# (6) none left open
needs none 'test("no validator item is left", () => {
  assert.deepEqual(validator.map((alert) => words(alert)), []);
  homeAfter(Math.max(...alerts.filter((a) => a.kind === "validator_defect").map((a) => a.cleared_at_ms ?? 0)));
  assert.deepEqual(homeValidator.map((item) => item.key), []);
});' "(6) /api/alerts and /api/home's Needs you after every defect cleared"
note "(6) checked: no validator alert open, none in Home's Needs you"

bb_expect_failures_empty
echo "056: validator defects fire once per source+scenario for open missions only and clear on passed, reused, gone, or closed"
exit 0
