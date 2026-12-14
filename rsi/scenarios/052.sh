#!/bin/sh
# Black box 052: `objective.solved` reads as solved in /api/rsi, /api/overview, and
# `spawn mission objectives`, and `next_objective` matches the integrator's choice.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_require_web_tree
bb_init_serve_world 052 bb_052_solved psql jq od curl sed grep sha1sum cut
expect_eq() { [ "$1" = "$2" ] || fail "$3: expected [$2], got [$1]"; }

ctl=$WORK/ctl
mkdir -p "$ctl/rsi/backlog" "$ctl/rsi/scenarios"
for n in 1 2 3 4 5; do
    printf '{"id": %d, "title": "Objective %d of 052", "prompt": "Make scenario 00%d pass."}\n' "$n" "$n" "$n" \
        >"$ctl/rsi/backlog/00$n.json"
done
SC2="$ctl/rsi/scenarios/00${two:=2}.sh"
SC3="/elsewhere/00${three:=3}.sh"
B=$(printf 'bb-052-base' | sha1sum | cut -c1-40)
C1=$(printf 'bb-052-candidate-1' | sha1sum | cut -c1-40)
{
    bb_sql_seed_preamble "$(bb_db_now_ms)"
    cat <<SQL
create function pg_temp.assigned(h numeric, task int, objective int) returns void language sql as \$\$
    select pg_temp.rec_h(h, jsonb_build_object('type', 'task.assigned', 'id', task, 'mission_id', 1,
        'objective', objective, 'kind', 'ephemeral', 'created_by', 'spawn-integrate',
        'agent_id', 'agent_worker_objective_' || task, 'session_id', 'session_worker_objective_' || task,
        'scenario', '$ctl/rsi/scenarios/00' || objective || '.sh', 'brief', 'Objective ' || objective || ' of 052')) \$\$;

select pg_temp.rec_h(-10, '{"type":"mission.added","id":1,"text":"052 objectives","origin":"human","sources":[]}');
select pg_temp.rec_h(-10, jsonb_build_object('type', 'mission.configured', 'id', 1, 'accept', 'gate',
    'gate', '$ctl/rsi/scenarios', 'budget', jsonb_build_object('minutes', 240, 'tool_calls', 600),
    'objectives', jsonb_build_object('backlog', '$ctl/rsi/backlog', 'resident', 'rsi', 'workers', 2)));
select pg_temp.assigned(-9, 1, 1);
select pg_temp.rec_h(-8, '{"type":"task.reported","id":1,"commit":"$C1"}');
select pg_temp.rec_h(-7.5, '{"type":"task.gated","id":1,"verdict":"accepted","revision":0,"base":"$B","scenarios":4,"candidate":"$C1"}');
select pg_temp.rec_h(-7, '{"type":"task.landed","id":1,"from":"$B","to":"$C1","missions":[]}');
select pg_temp.assigned(-6, 2, 2);
select pg_temp.rec_h(-5, '{"type":"task.reported","id":2,"commit":"$C1"}');
select pg_temp.rec_h(-4.5, '{"type":"objective.solved","id":1,"objective":2,"task":2,"scenario":"$SC2","base":"$B","log":"| the scenario passes on the base"}');
select pg_temp.rec_h(-4.5, jsonb_build_object('type', 'task.cancelled', 'id', 2, 'by', 'spawn-integrate',
    'solved', (select max(id) from spawn_events where kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved' and kind -> 'detail' -> 'record' ->> 'id' = '1'),
    'reason', 'objective 2 is solved on the base: $SC2 passes at $B, so task #2 ends without a rejection'));
select pg_temp.rec_h(-4, '{"type":"objective.solved","id":2,"objective":3,"task":99,"scenario":"$SC3","base":"$B","log":""}');
select pg_temp.assigned(-3, 3, 3);
select pg_temp.rec_h(-2, '{"type":"task.reported","id":3,"commit":"$C1"}');
select pg_temp.assigned(-4, 4, 4);
select pg_temp.rec_h(-3.9, '{"type":"task.reported","id":4,"commit":"$C1"}');
select pg_temp.rec_h(-3.8, '{"type":"task.gated","id":4,"verdict":"rejected","revision":0,"base":"$B","scenarios":4,"reason":"the scenario fails on the candidate"}');
select pg_temp.rec_h(-3.7, '{"type":"task.reported","id":4,"commit":"$C1"}');
select pg_temp.rec_h(-3.6, '{"type":"task.gated","id":4,"verdict":"rejected","revision":1,"base":"$B","scenarios":4,"reason":"the scenario fails on the candidate"}');
select pg_temp.rec_h(-3.5, '{"type":"task.reported","id":4,"commit":"$C1"}');
select pg_temp.rec_h(-3.4, '{"type":"task.gated","id":4,"verdict":"rejected","revision":2,"base":"$B","scenarios":4,"reason":"the scenario fails on the candidate"}');
select pg_temp.rec_h(-3.3, '{"type":"task.cancelled","id":4,"yielded":true,"objective":4,"failures":3,'
    || '"limit":3,"rejections":3,"reason":"objective 4 yields its slot after 3 failed attempts","by":"spawn-integrate"}');
commit;
select spawn_control_refold();
SQL
} >"$WORK/seed.sql"
bb_seed_sql "$WORK/seed.sql"
solved=$(scalar "select max(id) from spawn_events where kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved' and kind -> 'detail' -> 'record' ->> 'id' = '1'")
[ -n "$solved" ] || harness "no objective.solved record was seeded"
tasks=$(scalar "select string_agg(id || ':' || state || ':' || coalesce(objective::text, '-'), ' ' order by id) from mission_tasks")
[ "$tasks" = "1:landed:1 2:cancelled:2 3:reported:3 4:cancelled:4" ] || harness "the seed folded to tasks [$tasks]"
[ "$(scalar "select objectives ->> 'backlog' from mission_missions where id = 1")" = "$ctl/rsi/backlog" ] ||
    harness "mission 1 did not fold as an objective mission"

start_serve

# (1) /api/rsi
bb_api_get /api/rsi "$WORK/api.json"
row() { jq -c --argjson id "$1" "[.missions[] | select(.id == 1) | .objectives[] | select(.id == \$id)][0] | $2" "$WORK/api.json"; }
expect_eq "$(jq -c '[.missions[] | select(.id == 1) | .objectives[] | .status]' "$WORK/api.json")" \
    '["solved","solved","open","open","open"]' "(1) /api/rsi: statuses of objectives 1 to 5 (2 solved on base, event $solved)"
expect_eq "$(row 2 '.solved_on_base | if type == "object" then {base, event, task} else (. // "none") end')" \
    "{\"base\":\"$B\",\"event\":$solved,\"task\":2}" "(1) /api/rsi: objective 2's solved_on_base"
for n in 1 3 4 5; do
    expect_eq "$(row "$n" 'if has("solved_on_base") then .solved_on_base else "absent" end')" null \
        "(1) /api/rsi: objective $n's solved_on_base (no such record)"
done
note "(1) /api/rsi: objective 2 solved on the base by event $solved"

# (2) next_objective
expect_eq "$(jq -c '[.missions[] | select(.id == 1) | .next_objective][0]' "$WORK/api.json")" 5 \
    "(2) /api/rsi: next_objective (1 landed, 2 solved on base, 3 in flight, 4 yielded, 5 open)"
note "(2) /api/rsi: next_objective 5"

# (3) /api/overview
bb_api_get /api/overview "$WORK/api.json"
expect_eq "$(jq -c '.rsi | [.objectives.open, .objectives.solved, .next_objective]' "$WORK/api.json")" '[3,2,5]' \
    "(3) /api/overview's rsi summary: [open, solved, next_objective]"
note "(3) /api/overview: open 3, solved 2, next 5"

# (4) spawn mission objectives
capture "$SPAWN_BIN" mission objectives --mission 1
[ "$status" -eq 0 ] || harness "spawn mission objectives exited $status: $(err)"
cp "$WORK/out.txt" "$WORK/api.json"
expect_eq "$(jq -c '.[0] | [[.open[].id], .solved, .next_objective]' "$WORK/out.txt" 2>/dev/null || echo unreadable)" \
    '[[3,4,5],2,5]' "(4) spawn mission objectives --mission 1: [open ids, solved, next_objective]"
note "(4) spawn mission objectives: open [3, 4, 5], solved 2, next 5"

echo "052: an objective solved on the base reads as solved in every view of the backlog, and next_objective matches the integrator's choice"
exit 0
