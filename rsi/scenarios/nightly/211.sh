#!/bin/sh
# Objective 211: GET /api/missions reports per-task `activity` for delivered tasks
# (latest engine output since delivery + tool_calls count), ignoring pre-delivery
# calls, input markers, busy panes, and observer judgements; null for non-delivered tasks.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=211
controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
bb_init_serve_world 211 bb_211_activity psql jq od curl sed grep cut awk

expect_eq() {
    case "$1" in *jq-failed*) harness "$3: a jq filter failed" ;; esac
    [ "$1" = "$2" ] || check_failed "$3: expected [$2], got [$1]"
}

{
    bb_sql_seed_preamble
    cat <<'SQL'
create function pg_temp.ev(w text, seq bigint, h numeric, src text, name text, detail jsonb)
returns void language sql as $$
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms)
    values ('agent_worker_' || w, 'session_worker_' || w, 'exec_bb_211_' || w, src, null,
            jsonb_build_object('name', name, 'detail', detail), seq, pg_temp.ms(h)) $$;
select pg_temp.rec_h(-3, '{"type":"mission.added","id":1,"text":"211 mission","origin":"human","sources":[]}'),
       pg_temp.rec_h(-3, '{"type":"mission.configured","id":1,"accept":"review"}'),
       pg_temp.rec_h(-2, '{"type":"task.assigned","id":1,"mission_id":1,"kind":"ephemeral","created_by":"human","agent_id":"agent_worker_a","session_id":"session_worker_a","brief":"Task 1"}'),
       pg_temp.rec_h(-2, '{"type":"task.assigned","id":2,"mission_id":1,"kind":"ephemeral","created_by":"human","agent_id":"agent_worker_b","session_id":"session_worker_b","brief":"Task 2"}'),
       pg_temp.rec_h(-2, '{"type":"task.assigned","id":3,"mission_id":1,"kind":"ephemeral","created_by":"human","agent_id":"agent_worker_c","session_id":"session_worker_c","brief":"Task 3"}'),
       pg_temp.rec_h(-2, '{"type":"task.assigned","id":4,"mission_id":1,"kind":"ephemeral","created_by":"human","agent_id":"agent_worker_d","session_id":"session_worker_d","brief":"Task 4"}'),
       pg_temp.ev('a', 1, -1.5, 'claude', 'tool.started', '{"tool_name":"Bash","tool_use_id":"toolu_old"}'),
       pg_temp.ev('a', 2, -1.5, 'claude', 'tool.completed', '{"tool_use_id":"toolu_old","duration_ms":5}'),
       pg_temp.rec_h(-1, '{"type":"task.delivered","id":1,"command_id":1}'),
       pg_temp.rec_h(-1, '{"type":"task.delivered","id":3,"command_id":3}'),
       pg_temp.rec_h(-0.5, '{"type":"task.delivered","id":2,"command_id":2}'),
       pg_temp.rec_h(-0.25, '{"type":"task.reported","id":3,"report":"done"}'),
       pg_temp.ev('a', 3, -1, 'claude', 'message.received', null),
       pg_temp.ev('a', 4, -1, 'claude', 'message.taken', '{"command_id":1}'),
       pg_temp.ev('a', 5, -0.75, 'claude', 'tool.started', '{"tool_name":"Bash","tool_use_id":"toolu_1"}'),
       pg_temp.ev('a', 6, -0.70, 'claude', 'tool.completed', '{"tool_use_id":"toolu_1","duration_ms":5}'),
       pg_temp.ev('a', 7, -0.40, 'claude', 'tool.started', '{"tool_name":"Bash","tool_use_id":"toolu_2"}'),
       pg_temp.ev('a', 8, -0.20, 'claude', 'tool.completed', '{"tool_use_id":"toolu_2","duration_ms":5}'),
       pg_temp.ev('a', 9, -0.05, 'bridge', 'screen.observed', '{"state":"busy","evidence":"Thinking"}'),
       pg_temp.ev('a', 10, -0.02, 'observer', 'observation.recorded', '{"state":"working"}'),
       pg_temp.ev('b', 1, -0.5, 'claude', 'message.received', null),
       pg_temp.ev('b', 2, -0.5, 'claude', 'message.taken', '{"command_id":2}'),
       pg_temp.ev('b', 3, -0.1, 'bridge', 'screen.observed', '{"state":"busy","evidence":"Thinking"}');
commit;
select spawn_control_refold();
SQL
} >"$WORK/seed.sql"
bb_seed_sql "$WORK/seed.sql"
states=$(scalar "select string_agg(id || '=' || state, ',' order by id) from mission_tasks")
[ "$states" = "1=delivered,2=delivered,3=reported,4=assigned" ] || harness "seed task states [$states]"

delivered_at() {
    scalar "select recorded_at_ms from spawn_events where session_id = 'session_control'
        and kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
        and kind -> 'detail' -> 'record' ->> 'id' = '$1'"
}
event_at() { scalar "select recorded_at_ms from spawn_events where session_id = 'session_worker_$1' and session_seq = $2"; }
since1=$(delivered_at 1) since2=$(delivered_at 2) ended1=$(event_at a 8)
[ -n "$since1" ] && [ -n "$since2" ] && [ -n "$ended1" ] || harness "missing seeded timestamps"

read_board() {
    bb_serve_fetch /api/missions "$WORK/board.json"
    [ "$(jq '[.missions[].tasks[]] | length' "$WORK/board.json" 2>/dev/null)" = 4 ] ||
        harness "($1) board missing 4 seeded tasks"
}
activity() {
    jq -c --argjson id "$1" '[.missions[].tasks[] | select(.id == $id)] | .[0]
        | if has("activity") | not then "absent"
          elif .activity == null then null
          else .activity | {since_ms, at_ms, event, tool_calls} end' "$WORK/board.json" || echo jq-failed
}

read_board 1
expect_eq "$(activity 1)" "{\"since_ms\":$since1,\"at_ms\":$ended1,\"event\":\"tool.completed\",\"tool_calls\":2}" "(1) task 1 activity"
expect_eq "$(activity 2)" "{\"since_ms\":$since2,\"at_ms\":null,\"event\":null,\"tool_calls\":0}" "(2) task 2 activity"
expect_eq "$(activity 3)" null "(3) task 3 (reported) activity"
expect_eq "$(activity 4)" null "(3) task 4 (assigned) activity"

cat >"$WORK/more.sql" <<'SQL'
\set ON_ERROR_STOP 1
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
values ('agent_worker_b', 'session_worker_b', 'exec_bb_211_b', 'claude', null,
        '{"name": "turn.stopped", "detail": {"input_tokens": 1200, "output_tokens": 80}}',
        4, (floor(extract(epoch from clock_timestamp()) * 1000))::bigint);
SQL
bb_seed_sql "$WORK/more.sql"
said=$(event_at b 4)
[ -n "$said" ] || harness "worker b turn.stopped missing"
read_board 4
expect_eq "$(activity 2)" "{\"since_ms\":$since2,\"at_ms\":$said,\"event\":\"turn.stopped\",\"tool_calls\":0}" "(4) task 2 turn.stopped"
expect_eq "$(activity 1)" "{\"since_ms\":$since1,\"at_ms\":$ended1,\"event\":\"tool.completed\",\"tool_calls\":2}" "(4) task 1 unchanged"

bb_expect_failures_empty
echo "211: delivered task activity checks passed"
exit 0
