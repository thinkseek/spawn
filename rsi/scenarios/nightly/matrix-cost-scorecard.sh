#!/bin/sh
# Domain matrix: Scorecard CLI & HTTP parity, Cost page totals/folding/shares,
# gate time (task + owner + undecided), idle hours, report-to-live, and
# priced/unpriced usd_per_landing contracts.
# Consolidates: 017, 041, 047, 048, 049, 060, 061, 062, 067, 068, 075, 076,
#   077, 079, 081, 095, 132, 159, 207.
# Exit: 0 pass, 1 assertion fail, 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-cost-scorecard
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] || controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-cost-scorecard bb_mx_cost psql jq od curl sed grep sha1sum cut

# Case 1 (017, 061, 067, 076, 081, 095, 132, 159): Scorecard CLI vs HTTP parity, gate_time, report_to_live.
case_scorecard_and_gate_time() {
    B=$(printf 'bb-cost-base' | sha1sum | cut -c1-40)
    C=$(printf 'bb-cost-cand' | sha1sum | cut -c1-40)
    bb_seed_reset_sql <<SQL
select pg_temp.rec_h(-192, jsonb_build_object('type','deploy.finished','by','landing','head','$C','ok',false,'reason','build'));
select pg_temp.rec_h(-20, '{"type":"mission.added","id":1,"text":"mission alpha","origin":"human","sources":["/src/alpha.git"]}');
select pg_temp.rec_h(-20, '{"type":"mission.configured","id":1,"accept":"gate","gate":"$WORK/g1"}');
select pg_temp.rec_h(-20, '{"type":"mission.added","id":2,"text":"mission beta","origin":"human","sources":["/src/beta.git"]}');
select pg_temp.rec_h(-20, '{"type":"mission.configured","id":2,"accept":"gate","gate":"$WORK/g2"}');
select pg_temp.rec_h(-12, jsonb_build_object('type','task.assigned','id',k,'mission_id',1,'kind','ephemeral',
    'created_by','resident','agent_id','agent_w_'||k,'session_id','session_w_'||k,'brief','Task '||k))
  from generate_series(1, 3) k;
create function pg_temp.land_m1(tid int, hr numeric, rev int) returns void language sql as \$\$
    select pg_temp.rec_h(hr, jsonb_build_object('type','task.reported','id',tid,'commit','$C'));
    select pg_temp.rec_h(hr + 0.5, jsonb_build_object('type','task.gated','id',tid,'verdict','accepted','revision',rev,
        'base','$B','scenarios',4,'candidate','$C','reason','ok','gate_ms',600000));
    select pg_temp.rec_h(hr + 0.6, jsonb_build_object('type','task.landed','id',tid,'from','$B','to','$C','missions','[1]'::jsonb));
    select pg_temp.rec_h(hr + 1.0, jsonb_build_object('type','deploy.finished','by','landing','head','$C','ok',true,'reason','')) \$\$;
select pg_temp.land_m1(1, -10.0, 0);
select pg_temp.rec_h(-7.8, jsonb_build_object('type','task.gated','id',2,'verdict','aborted','revision',0,
    'base','$B','scenarios',4,'candidate','$C','reason','aborted','gate_ms',300000));
select pg_temp.land_m1(2, -8.0, 1);
select pg_temp.land_m1(3, -5.0, 0);
select pg_temp.rec_h(-3.1, jsonb_build_object('type','source.push_requested','source','/src/alpha.git','commit','$C',
    'ref','refs/spawn-owner/$C','by','human','gated',true));
select pg_temp.rec_h(-3.0, jsonb_build_object('type','source.moved','source','/src/alpha.git','from','$B','to','$C',
    'request',1,'by','human','verdict','accepted','mission',1,'gate_ms',300000));
select pg_temp.rec_h(-3.8, jsonb_build_object('type','task.assigned','id',4,'mission_id',2,'kind','ephemeral',
    'created_by','resident','agent_id','agent_w_4','session_id','session_w_4','brief','Task 4'));
select pg_temp.rec_h(-3.6, jsonb_build_object('type','task.reported','id',4,'commit','$C'));
select pg_temp.rec_h(-3.5, jsonb_build_object('type','task.gated','id',4,'verdict','accepted','revision',0,
    'base','$B','scenarios',4,'candidate','$C','reason','ok','gate_ms',300000));
select pg_temp.rec_h(-3.4, jsonb_build_object('type','task.landed','id',4,'from','$B','to','$C','missions','[2]'::jsonb));
commit;
select spawn_control_refold();
SQL
    since=$(date -u -d '-24 hours' +%Y-%m-%dT%H:%M:%SZ)
    until_ts=$(date -u -d '+1 minute' +%Y-%m-%dT%H:%M:%SZ)
    bb_spawn_ok "[017] spawn scorecard --json" scorecard --since "$since" --until "$until_ts" --json
    cp "$WORK/out.txt" "$WORK/cli_card.json"
    bb_spawn_ok "[017] spawn scorecard --mission 2" scorecard --mission 2 --since "$since" --until "$until_ts"
    assert_contains "$(out)" "not enough data" "[017] mission 2 below minimum n"
    bb_serve_fetch "/api/scorecard?since=$since&until=$until_ts" "$WORK/api_card.json"
    jq -S . "$WORK/cli_card.json" >"$WORK/cli.sorted"
    jq -S . "$WORK/api_card.json" >"$WORK/api.sorted"
    diff -q "$WORK/cli.sorted" "$WORK/api.sorted" >/dev/null 2>&1 ||
        check_failed "[017] GET /api/scorecard differs from spawn scorecard --json"
    expect_eq "$(jq -c '[.scopes[] | select(.scope == "fleet") | .dimensions.gate_time | {runs, task_runs, owner_runs, undecided_ms}]' "$WORK/api_card.json")" \
        '[{"runs":6,"task_runs":5,"owner_runs":1,"undecided_ms":300000}]' "[061/067/076] fleet gate_time counts task + owner + undecided runs"
    expect_eq "$(jq -c '[.scopes[] | select(.scope == "fleet") | .dimensions.report_to_live | {value, n}]' "$WORK/api_card.json")" \
        '[{"value":2160000,"n":4}]' "[081/095/132/159] report_to_live covers 3 deployed landings + 1 non-deploy mission landing"
    note "case 1 (017/061/067/076/081/095/132/159) passed"
}

# Case 2 (062, 077): Fleet idle-hours flags active-configured idle missions and ignores added-only missions.
case_fleet_idle_missions() {
    mkdir -p "$WORK/ctl/backlog" "$WORK/ctl/scenarios"
    bb_seed_reset_sql <<SQL
select pg_temp.rec_h(-48, '{"type":"mission.added","id":1,"text":"idle m","origin":"human","sources":[]}');
select pg_temp.rec_h(-48, '{"type":"mission.configured","id":1,"accept":"gate","gate":"$WORK/ctl/scenarios","objectives":{"backlog":"$WORK/ctl/backlog","resident":"bbres","workers":1}}');
select pg_temp.rec_h(-48, '{"type":"mission.added","id":2,"text":"busy m","origin":"human","sources":[]}');
select pg_temp.rec_h(-48, '{"type":"mission.configured","id":2,"accept":"gate","gate":"$WORK/ctl/scenarios","objectives":{"backlog":"$WORK/ctl/backlog","resident":"bbres2","workers":1}}');
select pg_temp.rec_h(-24, '{"type":"task.assigned","id":10,"mission_id":2,"kind":"ephemeral","created_by":"resident","agent_id":"agent_w_10","session_id":"session_w_10","brief":"work"}');
select pg_temp.rec_h(-48, '{"type":"mission.added","id":3,"text":"unconfigured m","origin":"human","sources":[]}');
commit;
select spawn_control_refold();
SQL
    bb_serve_fetch "/api/scorecard/fleet?window=24h" "$WORK/fleet_sc.json"
    expect_eq "$(jq -c '[.missions[] | select(.mission == 1) | {idle, owner_work}]' "$WORK/fleet_sc.json")" \
        '[{"idle":true,"owner_work":false}]' "[062] backlog mission with no work is flagged idle"
    expect_eq "$(jq -c '[.missions[] | select(.mission == 2) | {idle, owner_work}]' "$WORK/fleet_sc.json")" \
        '[{"idle":false,"owner_work":false}]' "[062] backlog mission with active task is not idle"
    expect_eq "$(jq -c '[.missions[] | select(.mission == 3) | {idle, owner_work}]' "$WORK/fleet_sc.json")" \
        '[{"idle":false,"owner_work":true}]' "[077] unconfigured mission is owner_work and never idle"
    note "case 2 (062/077) passed"
}

# Case 3 (041, 047, 048, 049, 060, 068, 075, 079, 207): Cost pricing, 13-task ranking, unpriced share & usd_per_landing.
case_cost_pricing_and_unpriced() {
    B=$(printf 'bb-c3-base' | sha1sum | cut -c1-40)
    C=$(printf 'bb-c3-cand' | sha1sum | cut -c1-40)
    bb_seed_reset_sql <<SQL
select pg_temp.rec_h(-3, '{"type":"mission.added","id":1,"text":"Bb Cost: cost mission","origin":"human","sources":[]}');
select pg_temp.rec_h(-3, '{"type":"mission.configured","id":1,"accept":"review"}');
select pg_temp.rec_h(-2, jsonb_build_object('type','task.assigned','id',k,'mission_id',1,'kind','ephemeral',
    'created_by','human','agent_id','agent_worker_'||k,'session_id','session_worker_'||k,'brief','Task '||k))
  from generate_series(1, 13) k;
select pg_temp.rec_h(-1.5, jsonb_build_object('type','task.landed','id',1,'from','$B','to','$C','missions','[1]'::jsonb));
select pg_temp.rec_h(-1.4, jsonb_build_object('type','task.landed','id',2,'from','$B','to','$C','missions','[1]'::jsonb));
select pg_temp.ev(pg_temp.ms(-1), 'agent_worker_'||k, 'session_worker_'||k, 'exec_cost_'||k, 'bridge', 'model.usage',
    jsonb_build_object('message_id','msg_cost_'||k,'model','bb-model-x','at_ms',pg_temp.ms(-1),
        'input_tokens',k*100000,'output_tokens',0,'cache_write_tokens',0,'cache_read_tokens',0))
  from generate_series(1, 13) k;
select pg_temp.ev(pg_temp.ms(-1), 'agent_worker_1', 'session_worker_1', 'exec_cost_u', 'bridge', 'model.usage',
    jsonb_build_object('message_id','msg_cost_unpriced','model','bb-model-unknown','at_ms',pg_temp.ms(-1),
        'input_tokens',1000,'output_tokens',0,'cache_write_tokens',0,'cache_read_tokens',0));
commit;
select spawn_control_refold();
select spawn_cost_record('{"bb-model-x":{"input":3,"output":15,"cache_write":3.75,"cache_read":0.3}}');
SQL
    printf '{"ranges":{"performance.usd_per_landing":{"max":20}}}\n' >"$SPAWN_WORKSPACE_ROOT/core-lines.json"
    bb_serve_get "/api/cost?window=24h=$WORK/cost24.json" "/api/cost?window=7d=$WORK/cost7d.json" "/api/core-lines=$WORK/lines.json"
    expect_eq "$(jq -c '[.total.usd, (.tasks | length), (.agents | length)]' "$WORK/cost24.json")" \
        '[27.3,13,13]' "[041/048/068/079] 13 tasks priced at \$27.30 total"
    expect_eq "$(jq -c '.tasks[0].task' "$WORK/cost24.json")" '13' "[068] costliest task ranked first"
    expect_eq "$(jq -c '.usd_per_landing' "$WORK/cost7d.json")" '13.65' "[060/207] usd_per_landing = 27.30 / 2 landings"
    expect_eq "$(jq -c '[.missions[] | select(.mission == 1) | .name]' "$WORK/cost24.json")" \
        '["Bb Cost"]' "[075] cost page names each mission from mission title"
    expect_eq "$(jq -c '[.lines[] | .readings[]? | select(.key == "performance.usd_per_landing") | {value, state}]' "$WORK/lines.json")" \
        '[{"value":13.65,"state":"in"}]' "[207] usd_per_landing takes range when unpriced share < 10%"
    note "case 3 (041/047/048/049/060/068/075/079/207) passed"
}

case_scorecard_and_gate_time
case_fleet_idle_missions
case_cost_pricing_and_unpriced
bb_expect_failures_empty
note "ok"
