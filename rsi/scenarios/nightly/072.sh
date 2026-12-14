#!/bin/sh
# Objective 072: web/src/show.ts `missionLastLanding(mission, seen, at)` returns
# the latest mission landing at or before `at` across /api/rsi history and live scene.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=072
controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
bb_init_serve_world 072 bb_072_lastland psql jq od curl sed grep sha1sum cut node
bb_require_web_tree

ctl=$WORK/ctl
mkdir -p "$ctl/rsi/backlog" "$ctl/rsi/scenarios"
for n in 1 2 3; do
    printf '{"id": %d, "title": "Objective %d of 072", "prompt": "Make objective %d pass."}\n' "$n" "$n" "$n" \
        >"$ctl/rsi/backlog/00$n.json"
done
B=$(printf 'bb-072-base' | sha1sum | cut -c1-40)
C1=$(printf 'bb-072-candidate-1' | sha1sum | cut -c1-40)
C2=$(printf 'bb-072-candidate-2' | sha1sum | cut -c1-40)
{
    bb_sql_seed_preamble
    cat <<SQL
create function pg_temp.assigned(h numeric, task int, objective int) returns void language sql as \$\$
    select pg_temp.rec_h(h, jsonb_build_object('type', 'task.assigned', 'id', task, 'mission_id', 1,
        'objective', objective, 'kind', 'ephemeral', 'created_by', 'spawn-integrate',
        'agent_id', 'agent_worker_objective_' || task, 'session_id', 'session_worker_objective_' || task,
        'scenario', '$ctl/rsi/scenarios/objective-' || objective,
        'brief', 'Objective ' || objective || ' of 072')) \$\$;
create function pg_temp.lands(h numeric, task int, objective int, c text) returns void language sql as \$\$
    select pg_temp.assigned(h - 1, task, objective),
           pg_temp.rec_h(h - 0.6, jsonb_build_object('type', 'task.reported', 'id', task, 'commit', c)),
           pg_temp.rec_h(h - 0.3, jsonb_build_object('type', 'task.gated', 'id', task, 'verdict', 'accepted',
               'revision', 0, 'base', '$B', 'scenarios', 4, 'candidate', c)),
           pg_temp.rec_h(h, jsonb_build_object('type', 'task.landed', 'id', task, 'from', '$B', 'to', c, 'missions', '[]'::jsonb)) \$\$;
select pg_temp.rec_h(-40, '{"type":"mission.added","id":1,"text":"072 objectives","origin":"human","sources":[]}'),
       pg_temp.rec_h(-40, jsonb_build_object('type', 'mission.configured', 'id', 1, 'accept', 'gate',
           'gate', '$ctl/rsi/scenarios', 'budget', jsonb_build_object('minutes', 240, 'tool_calls', 600),
           'objectives', jsonb_build_object('backlog', '$ctl/rsi/backlog', 'resident', 'rsi', 'workers', 1))),
       pg_temp.lands(-30, 1, 1, '$C1'),
       pg_temp.lands(-5, 2, 2, '$C2'),
       pg_temp.assigned(-1, 3, 3);
commit;
select spawn_control_refold();
SQL
} >"$WORK/seed.sql"
bb_seed_sql "$WORK/seed.sql"

tasks=$(scalar "select string_agg(id || ':' || state, ' ' order by id) from mission_tasks")
[ "$tasks" = "1:landed 2:landed 3:assigned" ] || harness "seed tasks [$tasks]"
landed_ms=$(scalar "select json_object_agg(kind -> 'detail' -> 'record' ->> 'id', recorded_at_ms) from spawn_events
    where kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'")
[ "$(printf '%s' "$landed_ms" | jq -c 'keys')" = '["1","2"]' ] || harness "seed landings [$landed_ms]"

bb_serve_fetch /api/rsi "$WORK/api.json"
got_land=$(jq -c --argjson l "$landed_ms" \
    '[.missions[] | select(.id == 1) | .objectives[] | [.id, ([.landings[].at_ms] == ([$l[(.landings[].task | tostring)]]))]]' \
    "$WORK/api.json")
[ "$got_land" = '[[1,true],[2,true],[3,true]]' ] || harness "/api/rsi landings mismatch"
[ "$(jq -c '[.missions[] | select(.id == 1) | .tasks[].id] | sort' "$WORK/api.json")" = '[1,2,3]' ] ||
    harness "/api/rsi missing tasks 1..3"

cat >"$WORK/last.test.mjs" <<'TEST'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
const env = process.env;
const { missionLastLanding } = await import(pathToFileURL(`${env.BB_TREE}/web/src/show.ts`).href);
const answer = JSON.parse(readFileSync(`${env.BB_WORK}/api.json`, "utf8"));
const mission = answer.missions.find((e) => e.id === 1);
const landed = (t) => JSON.parse(env.BB_LANDED_MS)[String(t)];
const now = Date.now(), HOUR = 3_600_000;

test("(1) missionLastLanding across history, live scene, replay, and empty", () => {
  assert.equal(missionLastLanding(mission, new Map(), now), landed(2));
  assert.equal(missionLastLanding(mission, new Map([[3, now - 60_000]]), now), now - 60_000);
  assert.equal(missionLastLanding(mission, new Map([[99, now - 60_000]]), now), landed(2));
  assert.equal(missionLastLanding(mission, new Map(), landed(2) - HOUR), landed(1));
  assert.equal(missionLastLanding(mission, new Map(), landed(2)), landed(2));
  assert.equal(missionLastLanding(mission, new Map(), landed(1) - HOUR), null);
  const fresh = { ...mission, objectives: mission.objectives.map((e) => ({ ...e, landings: [] })) };
  assert.equal(missionLastLanding(fresh, new Map(), now), null);
});
TEST
bb_run_node_test "(1) web/src/show.ts missionLastLanding" \
    "$WORK/last.test.mjs" "$WORK/last.out" BB_TREE="$tree" BB_WORK="$WORK" BB_LANDED_MS="$landed_ms"
bb_expect_failures_empty
echo "072: Show footer missionLastLanding checks passed"
exit 0
