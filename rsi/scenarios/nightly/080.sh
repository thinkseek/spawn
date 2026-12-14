#!/bin/sh
# Objective 080: /api/home keeps noisy `mission_idle` alerts out of Needs you
# counts/items (no frozen "15 min" wording 31h later), while actionable alert
# kinds preserve their own text via web/src/homeModel.ts `subjectWords`.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=080
controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
bb_init_serve_world 080 bb_080_banner --no-runtime-dir psql jq od curl sed grep sha1sum cut node
bb_require_web_tree

ctl=$WORK/ctl
mkdir -p "$ctl/rsi/backlog" "$ctl/rsi/scenarios"
printf '{"id": 1, "title": "Objective 1 of 080", "prompt": "Make objective 1 pass."}\n' >"$ctl/rsi/backlog/001.json"
{
    bb_sql_seed_preamble
    cat <<SQL
select pg_temp.rec_h(-40, '{"type":"mission.added","id":1,"text":"080 objectives","origin":"human","sources":[]}'),
       pg_temp.rec_h(-40, jsonb_build_object('type', 'mission.configured', 'id', 1, 'accept', 'gate',
           'gate', '$ctl/rsi/scenarios',
           'objectives', jsonb_build_object('backlog', '$ctl/rsi/backlog', 'resident', 'rsi', 'workers', 1))),
       pg_temp.rec_h(-35, jsonb_build_object('type', 'task.assigned', 'id', 1, 'mission_id', 1,
           'objective', 1, 'kind', 'ephemeral', 'created_by', 'spawn-integrate',
           'agent_id', 'agent_worker_objective_1', 'session_id', 'session_worker_objective_1',
           'scenario', '$ctl/rsi/scenarios/objective-1', 'brief', 'Objective 1 of 080')),
       pg_temp.rec_h(-31, '{"type":"task.cancelled","id":1,"by":"human","reason":"080: the last task ends"}');
commit;
select spawn_control_refold();
SQL
} >"$WORK/seed.sql"
bb_seed_sql "$WORK/seed.sql"

ended=$(scalar "select id || ' ' || recorded_at_ms from spawn_events where kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled'")
end_id=${ended% *} since_ms=${ended#* }
case "$end_id$since_ms" in '' | *[!0-9]*) harness "no task.cancelled seeded: [$ended]" ;; esac
[ "$(scalar "select state from mission_tasks where id = 1")" = cancelled ] || harness "task 1 not cancelled"

fired_h=$(awk -v s="$since_ms" -v now="$(bb_db_now_ms)" 'BEGIN { printf "%.6f", (s + 900000 - now) / 3600000 }')
{
    bb_sql_seed_preamble
    cat <<SQL
select setval('seed_seq', 200000, false);
select pg_temp.rec_h($fired_h, jsonb_build_object(
    'type', 'alert.fired', 'key', 'mission_idle:1:$end_id', 'kind', 'mission_idle',
    'subject', 'mission #1', 'notice', false,
    'text', 'mission #1 has had no task in work for 15 min since its last task ended: its objective backlog has nothing open to assign',
    'evidence', jsonb_build_object('mission', 1, 'since_ms', $since_ms, 'event_id', $end_id,
        'idle_ms', 900000, 'reading_ms', $since_ms + 900000)));
commit;
select spawn_control_refold();
SQL
} >"$WORK/alert.sql"
bb_seed_sql "$WORK/alert.sql"

start_serve
for path in alerts missions home; do
    bb_api_get "/api/$path" "$WORK/$path.json"
done
stop_serve
cp "$WORK/alerts.json" "$WORK/api.json"
[ "$(jq -c --argjson s "$since_ms" '[.[] | select(.kind == "mission_idle") | [.subject, .state, .evidence.since_ms == $s, (.text | test("for 15 min since"))]]' "$WORK/alerts.json")" = '[["mission #1","open",true,true]]' ] ||
    harness "/api/alerts missing seeded mission_idle alert"

cat >"$WORK/banner.test.mjs" <<'TEST'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
const env = process.env;
const { normalizeHome, subjectWords } = await import(pathToFileURL(`${env.BB_TREE}/web/src/homeModel.ts`).href);
const alerts = JSON.parse(readFileSync(`${env.BB_WORK}/alerts.json`, "utf8"));
const home = normalizeHome(JSON.parse(readFileSync(`${env.BB_WORK}/home.json`, "utf8")));
const idle = alerts.find((a) => a.kind === "mission_idle" && a.state === "open");
const fired = "mission #1 has had no task in work for 15 min since its last task ended: its objective backlog has nothing open to assign";
const idleItems = () => home.action_required.items.filter((i) => i.subject.kind === "alert" && i.subject.alert_kind === "mission_idle");

test("(1) /api/home excludes noisy mission_idle from Needs you counts", () => {
  assert.ok(idle);
  assert.equal(idle.text, fired);
  assert.ok(home.generated_at_ms >= idle.fired_at_ms);
  assert.deepEqual(home.freshness.incomplete.filter((r) => r.source === "alerts" || r.source === "missions"), []);
  assert.deepEqual(idleItems().map((i) => i.key), []);
  const active = (t) => home.action_required.items.filter((i) => i.tone === t && i.attention.kind === "active").length;
  assert.equal(home.action_required.act_count, active("act"));
  assert.equal(home.action_required.know_count, active("know"));
  assert.ok(!home.action_required.items.some((i) => i.key.includes(idle.key)));
});

test("(2) no frozen 15-min text in /api/home; actionable alerts keep their words", () => {
  assert.ok(!JSON.stringify(home).includes("for 15 min since"));
  const other = {
    key: "alert:deploy_failed:1", tone: "act", since_ms: idle.fired_at_ms + 60_000, session_id: null, agent_id: null,
    subject: { kind: "alert", alert_key: "deploy_failed:1", alert_kind: "deploy_failed", subject: "host", text: "the deploy of main failed" },
    capability: { kind: "info_only" },
  };
  assert.deepEqual(subjectWords(other, "en", idle.fired_at_ms + 31 * 3_600_000),
    { title: "A deploy failed · host", detail: "the deploy of main failed", full: null });
});
TEST
bb_run_node_test "(1)/(2) /api/alerts and /api/home under homeModel.ts" \
    "$WORK/banner.test.mjs" "$WORK/banner.out" BB_TREE="$tree" BB_WORK="$WORK" BB_SINCE_MS="$since_ms"
bb_expect_failures_empty
echo "080: Home open-alerts wording checks passed"
exit 0
