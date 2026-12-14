#!/bin/sh
# Black box 043: SQL experience views, GET /api/scorecard/fleet (24h/7d/30d),
# parity with `spawn scorecard --json`, and web/src/fleetDecisions.ts adapter.
set -eu

asserted=""
tree=$(pwd)
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world 043 bb_043_health psql jq od curl sed grep node

U_ISO=2026-10-31T00:00:00Z
cat >"$WORK/seed.sql" <<'SQL'
\set ON_ERROR_STOP 1
begin;
create function pg_temp.ms(h numeric) returns bigint language sql as $$
    select (extract(epoch from timestamptz '2026-10-31 00:00:00+00') * 1000)::bigint + round(h * 3600000)::bigint $$;
create temp sequence seed_seq;
create function pg_temp.event(h numeric, agent text, session text, execution text, source text, name text, detail jsonb)
returns void language sql as $$
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms)
    values (agent, session, execution, source, null, jsonb_build_object('name', name, 'detail', detail), nextval('seed_seq'), pg_temp.ms(h)) $$;
create function pg_temp.rec(h numeric, r jsonb) returns void language sql as $$
    select pg_temp.event(h, 'agent_control', 'session_control', null, 'control', 'control.recorded', jsonb_build_object('record', r)) $$;
create function pg_temp.cmd(p text, k text, a text, s text, act jsonb, h numeric) returns void language sql as $$
    insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, error, created_at_ms, finished_at_ms)
    values (p, k, a, s, act, 'finished', true, null, pg_temp.ms(h), pg_temp.ms(h) + 1000) $$;
create function pg_temp.assign(h numeric, id int, m int, by_ text, brief text) returns void language sql as $$
    select pg_temp.rec(h, jsonb_build_object('type', 'task.assigned', 'id', id, 'mission_id', m, 'kind', 'ephemeral',
        'agent_id', 'agent_worker_w_' || id, 'session_id', 'session_worker_w_' || id, 'brief', brief, 'created_by', by_, 'model', 'default')) $$;
create function pg_temp.judged(h numeric, judge text, state text, extra jsonb) returns void language sql as $$
    select pg_temp.event(h, 'agent_worker_w_4', 'session_worker_w_4', null, 'judge', 'observation.recorded',
        jsonb_build_object('observation', jsonb_build_object('state', state, 'judge', judge) || extra)) $$;

select pg_temp.rec(-720, '{"type":"mission.added","id":1,"text":"043 busy","origin":"human","sources":[]}');
select pg_temp.rec(-400, '{"type":"mission.added","id":3,"text":"043 closed","origin":"human","sources":[]}');
select pg_temp.rec(-48, '{"type":"mission.added","id":2,"text":"043 idle","origin":"human","sources":[]}');
select pg_temp.rec(h, jsonb_build_object('type', 'mission.configured', 'id', id, 'accept', 'review',
    'objectives', jsonb_build_object('backlog', '/nonexistent/043-backlog', 'resident', 'bb043', 'workers', 1)))
  from (values (-720, 1), (-400, 3), (-48, 2)) as m(h, id);

select pg_temp.assign(-700, 1, 1, 'spawn_supervisor', 'Task one');
select pg_temp.rec(-700, '{"type":"task.delivered","id":1,"command_id":1}');
select pg_temp.rec(-695, '{"type":"task.reported","id":1,"report":"done","commit":null}');
select pg_temp.rec(-690, '{"type":"task.landed","id":1,"from":"m0","to":"m1"}');
select pg_temp.assign(-360, 6, 3, 'spawn_supervisor', 'Task six');
select pg_temp.rec(-350, '{"type":"task.cancelled","id":6,"by":"human"}');
select pg_temp.assign(-349, 8, 3, 'spawn_supervisor', 'Task six');
select pg_temp.rec(-349, '{"type":"task.delivered","id":8,"command_id":2}');
select pg_temp.rec(-330, '{"type":"task.reported","id":8,"report":"done","commit":null}');
select pg_temp.rec(-320, '{"type":"task.reviewed","id":8,"accepted":true,"note":null}');
select pg_temp.rec(-300, '{"type":"mission.closed","id":3,"state":"done","summary":"043"}');
select pg_temp.assign(-100, 2, 1, 'spawn_supervisor', 'Task two');
select pg_temp.rec(-100, '{"type":"task.delivered","id":2,"command_id":3}');
select pg_temp.rec(-95, '{"type":"task.reported","id":2,"report":"done","commit":null}');
select pg_temp.rec(-90, '{"type":"task.landed","id":2,"from":"m1","to":"m2"}');
select pg_temp.rec(-70, '{"type":"mission.resumed","id":1}');
select pg_temp.assign(-60, 7, 1, 'spawn_supervisor', 'Task seven');
select pg_temp.rec(-60, '{"type":"task.delivered","id":7,"command_id":4}');
select pg_temp.rec(-50, '{"type":"task.aborted","id":7,"reason":"043"}');
select pg_temp.assign(-40, 5, 2, 'human', 'Task five');
select pg_temp.rec(-40, '{"type":"task.delivered","id":5,"command_id":5}');
select pg_temp.rec(-30, '{"type":"task.reported","id":5,"report":"done","commit":null}');
select pg_temp.rec(-24, '{"type":"task.reviewed","id":5,"accepted":true,"note":null}');
select pg_temp.assign(-20, 3, 1, 'spawn_supervisor', 'Task three');
select pg_temp.rec(-20, '{"type":"task.delivered","id":3,"command_id":6}');
select pg_temp.rec(-15, '{"type":"task.reported","id":3,"report":"done","commit":null}');
select pg_temp.rec(-10, '{"type":"task.landed","id":3,"from":"m2","to":"m3"}');
select pg_temp.assign(-5, 4, 1, 'spawn_supervisor', 'Task four');
select pg_temp.rec(-5, '{"type":"task.delivered","id":4,"command_id":7}');
select spawn_control_refold();

select pg_temp.judged(-600, 'rules', 'WORKING', '{}');
select pg_temp.judged(-150, 'jev', 'WORKING', '{"latency_ms":500}');
select pg_temp.judged(-2, 'rules', 'WORKING', '{"reason":"JUDGE_UNAVAILABLE"}');
select pg_temp.judged(-1, 'jev', 'WORKING', '{"latency_ms":300,"rules_state":"WAITING"}');
select pg_temp.judged(-0.5, 'jev', 'WORKING', '{"latency_ms":500,"rules_state":"WORKING"}');

select pg_temp.event(-30, 'agent_worker_w_3', 'session_worker_w_3', 'exec_a', 'bridge', 'execution.started', '{"engine":"claude","workspace":"/w/a"}');
select pg_temp.event(-6, 'agent_worker_w_3', 'session_worker_w_3', 'exec_a', 'bridge', 'execution.ended', '{"cause":"exited","exit_code":0}');
select pg_temp.event(-2, 'agent_worker_w_4', 'session_worker_w_4', 'exec_b', 'bridge', 'execution.started', '{"engine":"claude","workspace":"/w/b"}');

select pg_temp.cmd('spawn-dispatch', 'deliver-1-0', 'agent_worker_w_1', 'session_worker_w_1', '{"type":"start","prompt":"Task one"}', -650);
select pg_temp.cmd('spawn-dispatch', 'deliver-3-0', 'agent_worker_w_3', 'session_worker_w_3', '{"type":"start","prompt":"Task three"}', -30);
select pg_temp.cmd('spawn-dispatch', 'dispatch-nudge-1', 'agent_worker_w_4', 'session_worker_w_4', '{"type":"input","text":"continue"}', -3);
select pg_temp.cmd('spawn-dispatch', 'dispatch-digest-1', 'agent_supervisor', 'session_supervisor',
    '{"type":"input","text":"two items","tags":["session_worker_w_2 report-2-0","session_worker_w_7 stall-7-activity-1"]}', -160);
select pg_temp.cmd('spawn-dispatch', 'dispatch-digest-2', 'agent_supervisor', 'session_supervisor',
    '{"type":"input","text":"two items","tags":["session_worker_w_2 report-2-0","session_worker_w_4 stall-4-activity-1"]}', -2);
select pg_temp.cmd('spawn_supervisor', 'sup-1', 'agent_worker_w_1', 'session_worker_w_1', '{"type":"input","text":"go on"}', -200);
select pg_temp.cmd('spawn_supervisor', 'sup-2', 'agent_worker_w_4', 'session_worker_w_4', '{"type":"input","text":"go on"}', -4);
select pg_temp.cmd('human', 'board-1', 'agent_worker_w_1', 'session_worker_w_1', '{"type":"input","text":"a note"}', -500);
select pg_temp.cmd('spawn', 'cli-1', 'agent_worker_w_3', 'session_worker_w_3', '{"type":"input","text":"a note"}', -12);
select pg_temp.cmd('spawn-liveness', 'live-1', 'agent_supervisor', 'session_supervisor', '{"type":"resume"}', -6);
select pg_temp.cmd('spawn-integrate', 'integrate-1', 'agent_worker_w_3', 'session_worker_w_3', '{"type":"input","text":"merged main"}', -8);
commit;
SQL
bb_seed_sql "$WORK/seed.sql"
[ "$(scalar "select string_agg(id || ':' || state, ' ' order by id) from mission_tasks")" = \
    "1:landed 2:landed 3:landed 4:delivered 5:accepted 6:cancelled 7:cancelled 8:accepted" ] ||
    harness "the seeded history folds to unexpected tasks: $(scalar "select string_agg(id || ':' || state, ' ' order by id) from mission_tasks")"

U_MS=$(scalar "select (extract(epoch from timestamptz '2026-10-31 00:00:00+00') * 1000)::bigint")
window_ms() {
    case "$1" in
    24h) echo "$((U_MS - 86400000)) $U_MS" ;;
    7d) echo "$((U_MS - 7 * 86400000)) $U_MS" ;;
    30d) echo "$((U_MS - 30 * 86400000)) $U_MS" ;;
    esac
}

# (1) views
for view in spawn_decisions spawn_interventions spawn_outcomes spawn_escalations; do
    [ -n "$(scalar "select to_regclass('$view')")" ] || fail "(1) there is no view $view"
done
view_counts() {
    set -- "$1" "$2" $(window_ms "$3")
    scalar "select coalesce(string_agg(v || ':' || n, ' ' order by v), '') from (
              select $2::text as v, count(*) as n from $1 where at_ms >= $3 and at_ms < $4 group by 1) t"
}
expect_views() {
    assert_eq "$(view_counts spawn_decisions tier "$1")" "$2" "(1) spawn_decisions by tier over $1"
    assert_eq "$(view_counts spawn_interventions kind "$1")" "$3" "(1) spawn_interventions by kind over $1"
    assert_eq "$(view_counts spawn_outcomes outcome "$1")" "$4" "(1) spawn_outcomes by outcome over $1"
    assert_eq "$(view_counts spawn_escalations "'all'" "$1")" "$5" "(1) spawn_escalations over $1"
}
expect_views 24h "dispatcher:2 human:1 liveness:1 model:2 rules:1 spawn-integrate:1 supervisor:1" \
    "command:1" "accepted:1 landed:1" "all:1"
expect_views 7d "dispatcher:4 human:1 liveness:1 model:3 rules:1 spawn-integrate:1 supervisor:1" \
    "command:1 owner_task:1 resume:1" "aborted:1 accepted:1 landed:2" "all:3"
expect_views 30d "dispatcher:5 human:2 liveness:1 model:3 rules:2 spawn-integrate:1 supervisor:2" \
    "cancel_reassign:1 command:2 owner_task:1 resume:1" "aborted:1 accepted:2 cancelled:1 landed:3" "all:3"

# (2) API per window
start_serve
fleet_api() { bb_http "$2" --noproxy '*' "$base/api/scorecard/fleet?window=$1&until=$U_ISO"; }
FIGURES='def n: if type == "number" then ((. * 1000 | round) / 1000 | tostring) else tostring end;
         def o: to_entries | sort_by(.key) | map("\(.key)=\(.value | n)") | join(",");
         [.window, (.ladder.rules | n), (.ladder.model | n), (.ladder.dispatcher | n),
          (.ladder.supervisor | n), (.ladder.human | n), (.ladder.liveness | n),
          (.ladder_extra | map("\(.[0])=\(.[1] | n)") | join(",")), (.agent_hours | n),
          (.human_per_agent_hour | n), (.escalations | n), (.interventions.total | n),
          (.interventions.by_kind | o), (.outcomes | o), (.landed_per_day | n),
          (.judgements.total | n), (.judgements.by_judge | o), (.judgements.judge_unavailable | n),
          (.judgements.disagreements | n), (.judgements.model_latency_p50_ms | n),
          (.missions | map("\(.mission):\(.idle_hours | n)/\(.hours | n):\(.idle)") | join(","))] | join(" ")'
expect_api() {
    w=$1
    want="$2 $3"
    code=$(fleet_api "$w" "$WORK/api.json")
    [ "$code" = 200 ] || fail "(2) GET /api/scorecard/fleet?window=$w answered $code: $(head -c 300 "$WORK/api.json" 2>/dev/null)"
    set -- $(window_ms "$w")
    assert_eq "$(jq -r '"\(.since_ms) \(.until_ms)"' "$WORK/api.json")" "$1 $2" "(2) the $w answer's since_ms and until_ms"
    assert_eq "$(jq -r "$FIGURES" "$WORK/api.json")" "$want" "(2) the $w answer's figures"
    cp "$WORK/api.json" "$WORK/api-$w.json"
}
expect_api 24h '24h 1 2 2 1 1 1 spawn-integrate=1 20 0.05 1 1 cancel_reassign=0,command=1,owner_task=0,resume=0' \
    'aborted=0,accepted=1,cancelled=0,landed=1,over_budget=0 2 3 jev=2,rules=1 1 1 400 1:9/24:false,2:24/24:true'
expect_api 7d '7d 1 3 4 1 1 1 spawn-integrate=1 26 0.038 3 3 cancel_reassign=0,command=1,owner_task=1,resume=1' \
    'aborted=1,accepted=1,cancelled=0,landed=2,over_budget=0 0.429 4 jev=3,rules=1 1 1 500 1:133/168:true,2:32/48:true'
expect_api 30d '30d 2 3 5 2 2 1 spawn-integrate=1 26 0.077 3 5 cancel_reassign=1,command=2,owner_task=1,resume=1' \
    'aborted=1,accepted=2,cancelled=1,landed=3,over_budget=0 0.167 5 jev=3,rules=2 1 1 500 1:675/720:true,2:32/48:true,3:61/100:true'
code=$(fleet_api 2d "$WORK/bad.json")
assert_eq "$code" 400 "(2) GET /api/scorecard/fleet?window=2d (not a window it knows): $(head -c 200 "$WORK/bad.json")"

# (3) parity with spawn scorecard
for window in 7d 30d; do
    capture "$SPAWN_BIN" scorecard --since "$window" --until "$U_ISO" --json
    [ "$status" -eq 0 ] || harness "spawn scorecard --since $window failed: $(err)"
    assert_eq "$(jq -r '.scopes[] | select(.scope == "fleet") | .dimensions.autonomy.interventions' "$WORK/out.txt")" \
        "$(jq -r '.interventions.total' "$WORK/api-$window.json")" \
        "(3) the scorecard's autonomy interventions and the API's over $window"
    assert_eq "$(jq -r '.scopes[] | select(.scope == "fleet") | .dimensions.throughput.landed' "$WORK/out.txt")" \
        "$(jq -r '.outcomes.landed + .outcomes.accepted' "$WORK/api-$window.json")" \
        "(3) the scorecard's landings and the API's landed plus accepted over $window"
done

# (4) page adapter under node alone
cat >"$WORK/adapter.test.mjs" <<'NODE'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const answer = JSON.parse(readFileSync(process.env.BB_ANSWER, "utf8"));
const mod = await import(pathToFileURL(`${process.env.BB_TREE}/web/src/fleetDecisions.ts`).href);
test("decisionsFromApi turns the 7d answer into the page's DecisionWindow", () => {
  assert.equal(typeof mod.decisionsFromApi, "function", "fleetDecisions.ts exports decisionsFromApi");
  const w = mod.decisionsFromApi(answer);
  assert.equal(w.ladder.window, "7 d");
  assert.equal(w.judgements.window, "7 d");
  assert.deepEqual(w.ladder.counts, { rules: 1, model: 3, dispatcher: 4, supervisor: 1, human: 1, liveness: 1 });
  assert.deepEqual(w.ladder.extra, [["spawn-integrate", 1]]);
  assert.equal(w.ladder.total, 11);
  assert.equal(w.ladder.humanPerAgentHour, 0.038);
  assert.equal(w.ladder.agentHours, 26);
  assert.equal(w.judgements.total, 4);
  assert.equal(w.judgements.jev, 3);
  assert.equal(w.judgements.rules, 1);
  assert.equal(w.judgements.jevP50Ms, 500);
  assert.equal(w.landedPerDay, 0.429);
  assert.equal(w.escalations, 3);
  assert.deepEqual(w.idleHoursByMission.map((m) => [m.mission, m.idleHours, m.hours, m.idle]), [[1, 133, 168, true], [2, 32, 48, true]]);
});
NODE
if ! BB_TREE=$tree BB_ANSWER=$WORK/api-7d.json node --test "$WORK/adapter.test.mjs" >"$WORK/adapter.out" 2>&1; then
    if grep -q 'ERR_MODULE_NOT_FOUND\|ERR_UNKNOWN_FILE_EXTENSION\|SyntaxError' "$WORK/adapter.out"; then
        fail "(4) web/src/fleetDecisions.ts does not load with node alone: $(grep -m 3 'Error' "$WORK/adapter.out" | tr '\n' ' ')"
    fi
    fail "(4) decisionsFromApi does not give the page's figures: $(grep -m 6 -E 'AssertionError|expected|actual|\+ |- ' "$WORK/adapter.out" | tr '\n' ' ' | head -c 600)"
fi

echo "043: the experience views, the fleet API over 24 h, 7 d and 30 d, the scorecard and the page's adapter agree"
exit 0
