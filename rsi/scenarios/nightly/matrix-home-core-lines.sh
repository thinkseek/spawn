#!/bin/sh
# Domain matrix: Home Core lines, fleet health, interventions, restore drills,
# sustainability, storage north star, and disk-fall/gain diagnostics.
#
# Consolidates historical scenarios:
#   082, 083, 086, 087, 090, 091, 093, 098, 100, 102, 103, 105, 112,
#   156, 158, 181, 185, 225, 230, 231, 233.
#
# Exit status: 0 all checks passed; 1 assertion failed; 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-home-core-lines
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] ||
    controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-home-core-lines bb_mx_corelines \
    psql jq od curl sed grep sha1sum cut node

# Helper: extract one figure from $WORK/api.json by key across all lines/sections.
cl_figure() { # <key> [json-file]
    jq -c --arg k "$1" '
        [ (.lines[]? | .north_star, (.guardrails[]?), (.readings[]?)),
          (.alert_figures[]?), (.diagnostics[]?) ]
        | map(select(. != null and .key == $k)) | first // null
    ' "${2:-$WORK/api.json}"
}

# Helper: start serve once per case, query path, and stop cleanly.
cl_fetch_fresh() { # <path> [out-file]
    start_serve
    bb_api_get "$1" "${2:-$WORK/api.json}"
    stop_serve
}

# ---------------------------------------------------------------------------
# Case 1 (082, 083, 087, 091, 098): Fleet health backups & storage growth,
# plus Sustainability / Recoverability guardrails & nightly_red alert figure.
# ---------------------------------------------------------------------------
case_backups_and_recoverability() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<'SQL'
select pg_temp.rec_h(-1.5, jsonb_build_object(
    'type', 'backup.dumped', 'keys', '["postgres/hourly/spawn-bb-1.dump.gpg"]'::jsonb,
    'bytes', 9000000, 'stored_bytes', 9000000, 'written_bytes', 9000000,
    'tiers', '["hourly"]'::jsonb, 'sha256', repeat('a', 64), 'events', 100,
    'max_event_id', 100, 'skipped', '[]'::jsonb, 'dump_ms', 1500,
    'upload_ms', 3000, 'duration_ms', 6000, 'held_bytes', 1000000,
    'alert_bytes', 8000000000, 'limit_bytes', 10000000000, 'over_alert', false));
select pg_temp.rec_h(-0.5, jsonb_build_object(
    'type', 'backup.dumped', 'keys', '["postgres/hourly/spawn-bb-2.dump.gpg"]'::jsonb,
    'bytes', 9400000, 'stored_bytes', 9400000, 'written_bytes', 9400000,
    'tiers', '["hourly"]'::jsonb, 'sha256', repeat('b', 64), 'events', 120,
    'max_event_id', 120, 'skipped', '[]'::jsonb, 'dump_ms', 1500,
    'upload_ms', 3000, 'duration_ms', 6000, 'held_bytes', 1200000,
    'alert_bytes', 8000000000, 'limit_bytes', 10000000000, 'over_alert', false));
select pg_temp.rec_h(-10, jsonb_build_object(
    'type', 'backup.bundled', 'kind', 'incremental',
    'keys', '["bundles/incr/spawn-bundle-bb-1.tar.zst.gpg"]'::jsonb,
    'bytes', 5000000, 'base_event_id', 50, 'repos', '[]'::jsonb,
    'missing', '[]'::jsonb, 'duration_ms', 10000, 'held_bytes', 1200000,
    'alert_bytes', 8000000000, 'limit_bytes', 10000000000, 'over_alert', false));
commit;
SQL
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"

    mkdir -p "$SPAWN_WORKSPACE_ROOT/nightly"
    printf '{"v":1,"main":"bbbb","at":%s,"state":"red","failed":["040.sh"],"last_green":null,"red_since":"bbbb","flaky":[],"skipped":[],"gates_beside":0,"skipped_runs":0,"judged_at":%s}\n' \
        "$((seed_now - 3600000))" "$((seed_now - 3600000))" \
        >"$SPAWN_WORKSPACE_ROOT/nightly/supply.json"
    cat >"$SPAWN_WORKSPACE_ROOT/core-lines.json" <<'JSON'
{"ranges": {
  "recoverability.cloud_bundle_age": {"max": 129600000},
  "recoverability.nightly_age": {"max": 129600000},
  "recoverability.nightly_red": {"max": 0}
}}
JSON

    start_serve
    bb_api_get /api/fleet "$WORK/fleet.json"
    bb_api_get /api/core-lines "$WORK/api.json"
    stop_serve

    dump_at=$((seed_now - 1800000))
    bundle_at=$((seed_now - 36000000))
    expect_eq "$(jq -c '.health.backups.dump | {at_ms, key, bytes}' "$WORK/fleet.json")" \
        "{\"at_ms\":$dump_at,\"key\":\"postgres/hourly/spawn-bb-2.dump.gpg\",\"bytes\":9400000}" \
        "[082] newest backup dump on /api/fleet"
    expect_eq "$(jq -c '.health.backups.bundle | {at_ms, key, bytes}' "$WORK/fleet.json")" \
        "{\"at_ms\":$bundle_at,\"key\":\"bundles/incr/spawn-bundle-bb-1.tar.zst.gpg\",\"bytes\":5000000}" \
        "[082] newest backup bundle on /api/fleet"
    expect_eq "$(jq -c '.health.storage | has("growth_bytes_per_day") and has("growth_from_ms")' "$WORK/fleet.json")" \
        "true" "[083/091/098] fleet storage exposes growth rate and window fields"

    expect_eq "$(cl_figure recoverability.cloud_bundle_age | jq -c '{unit, state}')" \
        '{"unit":"ms","state":"in"}' "[087] cloud_bundle_age healthy"
    expect_eq "$(cl_figure recoverability.nightly_red | jq -c '{unit, value, state}')" \
        '{"unit":"count","value":1,"state":"out"}' "[087] nightly_red alert figure out of range"
    rm -f "$SPAWN_WORKSPACE_ROOT/nightly/supply.json"
    note "case 1 (082/083/087/091/098) passed"
}

# ---------------------------------------------------------------------------
# Case 2 (086, 181): Performance line & Sustainability line figures from
# seeded landing/gate/deploy/cost history.
# ---------------------------------------------------------------------------
case_performance_and_sustainability() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    B=$(printf 'bb-mx-base' | sha1sum | cut -c1-40)
    C=$(printf 'bb-mx-cand' | sha1sum | cut -c1-40)
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<SQL
select pg_temp.rec_h(-192, jsonb_build_object(
    'type', 'deploy.finished', 'by', 'landing', 'head', '$C', 'ok', false, 'reason', 'build'));
select pg_temp.rec_h(-12, '{"type":"mission.added","id":1,"text":"mx perf","origin":"human","sources":[]}');
select pg_temp.rec_h(-12, '{"type":"mission.configured","id":1,"accept":"gate","gate":"$WORK/ctl/scenarios"}');
select pg_temp.rec_h(-11, jsonb_build_object(
    'type', 'task.assigned', 'id', k, 'mission_id', 1, 'kind', 'ephemeral',
    'created_by', 'human', 'agent_id', 'agent_worker_' || k,
    'session_id', 'session_worker_' || k, 'brief', 'Task ' || k))
  from generate_series(1, 3) k;
select pg_temp.rec_h(-10, jsonb_build_object('type', 'task.reported', 'id', 1, 'commit', '$C'));
select pg_temp.rec_h(-9.6, jsonb_build_object(
    'type', 'task.gated', 'id', 1, 'verdict', 'accepted', 'revision', 0,
    'base', '$B', 'scenarios', 4, 'candidate', '$C', 'reason', 'accepted', 'gate_ms', 600000));
select pg_temp.rec_h(-9.5, jsonb_build_object('type', 'task.landed', 'id', 1, 'from', '$B', 'to', '$C', 'missions', '[]'::jsonb));
select pg_temp.rec_h(-9.0, jsonb_build_object('type', 'deploy.finished', 'by', 'landing', 'head', '$C', 'ok', true, 'reason', ''));
select pg_temp.rec_h(-7.0, jsonb_build_object('type', 'task.reported', 'id', 3, 'commit', '$C'));
select pg_temp.rec_h(-6.6, jsonb_build_object(
    'type', 'task.gated', 'id', 3, 'verdict', 'accepted', 'revision', 0,
    'base', '$B', 'scenarios', 4, 'candidate', '$C', 'reason', 'accepted', 'gate_ms', 600000));
select pg_temp.rec_h(-6.5, jsonb_build_object('type', 'task.landed', 'id', 3, 'from', '$B', 'to', '$C', 'missions', '[]'::jsonb));
select pg_temp.rec_h(-6.0, jsonb_build_object('type', 'deploy.finished', 'by', 'landing', 'head', '$C', 'ok', true, 'reason', ''));
select pg_temp.rec_h(-5.0, jsonb_build_object('type', 'task.reported', 'id', 2, 'commit', '$C'));
select pg_temp.rec_h(-4.8, jsonb_build_object(
    'type', 'task.gated', 'id', 2, 'verdict', 'aborted', 'revision', 0,
    'base', '$B', 'scenarios', 4, 'candidate', '$C', 'reason', 'aborted', 'gate_ms', 300000));
select pg_temp.rec_h(-4.6, jsonb_build_object(
    'type', 'task.gated', 'id', 2, 'verdict', 'accepted', 'revision', 1,
    'base', '$B', 'scenarios', 4, 'candidate', '$C', 'reason', 'accepted', 'gate_ms', 600000));
select pg_temp.rec_h(-4.5, jsonb_build_object('type', 'task.landed', 'id', 2, 'from', '$B', 'to', '$C', 'missions', '[]'::jsonb));
select pg_temp.rec_h(-4.0, jsonb_build_object('type', 'deploy.finished', 'by', 'landing', 'head', '$C', 'ok', true, 'reason', ''));
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
values ('agent_worker_1', 'session_worker_1', 'exec_mx_1', 'bridge', null,
        jsonb_build_object('name', 'model.usage', 'detail', jsonb_build_object(
            'message_id', 'msg_mx_1', 'model', 'bb-model-x', 'at_ms', pg_temp.ms(-9.8),
            'input_tokens', 1000000, 'output_tokens', 0, 'cache_write_tokens', 0, 'cache_read_tokens', 0)),
        nextval('seed_seq'), pg_temp.ms(-9.8));
commit;
select spawn_control_refold();
select spawn_cost_record('{"bb-model-x": {"input": 3, "output": 15, "cache_write": 3.75, "cache_read": 0.3}}');
SQL
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"

    cat >"$SPAWN_WORKSPACE_ROOT/core-lines.json" <<'JSON'
{"ranges": {
  "performance.report_to_live": {"max": 7200000},
  "performance.gate_time": {"max": 900000},
  "performance.decided_nothing": {"max": 0.05},
  "performance.first_pass": {"min": 0.75},
  "performance.usd_per_landing": {"max": 10}
}}
JSON

    start_serve
    bb_api_get /api/scorecard "$WORK/scorecard.json"
    bb_api_get "/api/cost?window=7d" "$WORK/cost.json"
    bb_api_get /api/core-lines "$WORK/api.json"
    stop_serve

    expect_eq "$(jq -c '.lines[] | select(.line == "performance") | [.north_star.key] + [.guardrails[].key]' "$WORK/api.json")" \
        '["performance.report_to_live","performance.gate_time","performance.decided_nothing","performance.first_pass"]' \
        "[086] performance line figure order"
    expect_eq "$(cl_figure performance.report_to_live | jq -c '{unit, value, state}')" \
        '{"unit":"ms","value":3600000,"state":"in"}' "[086] report_to_live 1h"
    expect_eq "$(cl_figure performance.decided_nothing | jq -c '{unit, state}')" \
        '{"unit":"share","state":"out"}' "[086] decided_nothing out of 5% range"
    expect_eq "$(cl_figure performance.usd_per_landing | jq -c '{unit, value, state}')" \
        '{"unit":"usd","value":1.0,"state":"in"}' "[086/181] usd_per_landing reading on sustainability"
    note "case 2 (086/181) passed"
}

# ---------------------------------------------------------------------------
# Case 3 (100, 102, 103, 156, 158): Interventions per agent-hour across
# /api/interventions (24h & 7d), /api/core-lines, and /api/fleet.
# ---------------------------------------------------------------------------
case_interventions() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<'SQL'
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
values
  ('agent_worker_w_1', 'session_worker_w_1', 'exec_mx_100', 'bridge', null,
   '{"name":"execution.started","detail":{"engine":"claude","workspace":"/w/a"}}'::jsonb,
   nextval('seed_seq'), pg_temp.ms(-10)),
  ('agent_worker_w_1', 'session_worker_w_1', 'exec_mx_100', 'bridge', null,
   '{"name":"execution.ended","detail":{"cause":"exited","exit_code":0}}'::jsonb,
   nextval('seed_seq'), pg_temp.ms(-2));
select pg_temp.rec_h(-5, '{"type":"mission.resumed","id":1}');
select pg_temp.rec_h(-4, '{"type":"mission.paused","id":1,"reason":"check"}');
select pg_temp.rec_h(-3, '{"type":"task.assigned","id":7,"mission_id":1,"kind":"ephemeral","agent_id":"agent_worker_w_7","session_id":"session_worker_w_7","brief":"owner ask","created_by":"human","objective":null,"model":"default"}');
insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state,
                            succeeded, error, created_at_ms, finished_at_ms)
values ('human', 'board-1', 'agent_worker_w_1', 'session_worker_w_1',
        '{"type":"input","text":"a note"}', 'finished', true, null,
        pg_temp.ms(-30), pg_temp.ms(-30) + 1000);
commit;
SQL
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"

    cat >"$SPAWN_WORKSPACE_ROOT/core-lines.json" <<'JSON'
{"ranges": {"observability.interventions_per_agent_hour": {"max": 0.05}}}
JSON

    start_serve
    bb_api_get "/api/interventions?window=24h" "$WORK/int24.json"
    bb_api_get "/api/interventions?window=7d" "$WORK/int7d.json"
    bb_api_get /api/core-lines "$WORK/api.json"
    bb_api_get /api/fleet "$WORK/fleet.json"
    stop_serve

    expect_eq "$(jq -c '{total, per_agent_hour}' "$WORK/int24.json")" \
        '{"total":3,"per_agent_hour":0.375}' "[100/102/156] 24h interventions counts resume + pause + owner_task over 8h"
    expect_eq "$(jq -c '{total, per_agent_hour}' "$WORK/int7d.json")" \
        '{"total":4,"per_agent_hour":0.5}' "[100/156] 7d interventions includes 30h-ago command"
    expect_eq "$(jq -c '.lines[] | select(.line == "sustainability") | .north_star | {key, unit, value, state, window}' "$WORK/api.json")" \
        '{"key":"observability.interventions_per_agent_hour","unit":"ratio","value":0.375,"state":"out","window":"24h"}' \
        "[100/103/158] sustainability north star matches 24h interventions"
    note "case 3 (100/102/103/156/158) passed"
}

# ---------------------------------------------------------------------------
# Case 4 (093, 105, 112, 231): Restore drills (system + --user fallback +
# masked + cache) on /api/core-lines.
# ---------------------------------------------------------------------------
case_restore_drills() {
    bb_db_reset
    now_s=$(date +%s)
    a_s=$((now_s - 7200))
    a_ms=$((a_s * 1000))
    mkdir -p "$WORK/bin"
    : >"$WORK/systemctl.calls"
    cat >"$WORK/bin/systemctl" <<SH
#!/bin/sh
echo "\$*" >>"$WORK/systemctl.calls"
props=; next=; for a; do [ -n "\$next" ] && props=\$a; next=; [ "\$a" = -p ] && next=1; unit=\$a; done
out() { case ",\$props," in *,LoadState,*) printf "\$1" ;; *) printf "\$1" | grep -v '^LoadState=' ;; esac; }
if [ "\$1" = --user ]; then
  case "\$unit" in
    usr-c.service) out 'Result=success\nExecMainStatus=0\nExecMainExitTimestamp=@$a_s\nLoadState=loaded\n' ;;
    usr-f.service) out 'Result=exit-code\nExecMainStatus=1\nExecMainExitTimestamp=@$a_s\nLoadState=loaded\n' ;;
    *) out 'Result=success\nExecMainStatus=0\nExecMainExitTimestamp=\nLoadState=not-found\n' ;;
  esac
else
  case "\$unit" in
    sys-a.service) out 'Result=success\nExecMainStatus=0\nExecMainExitTimestamp=@$a_s\nLoadState=loaded\n' ;;
    masked-m.service) out 'Result=success\nExecMainStatus=0\nExecMainExitTimestamp=@$a_s\nLoadState=masked\n' ;;
    *) out 'Result=success\nExecMainStatus=0\nExecMainExitTimestamp=\nLoadState=not-found\n' ;;
  esac
fi
SH
    chmod 755 "$WORK/bin/systemctl"
    cat >"$SPAWN_WORKSPACE_ROOT/core-lines.json" <<'JSON'
{"ranges": {},
 "recoverability": {
   "drills": [
     {"name": "System drill", "unit": "sys-a.service"},
     {"name": "User drill", "unit": "usr-c.service"},
     {"name": "User failed", "unit": "usr-f.service"},
     {"name": "Masked", "unit": "masked-m.service"},
     {"name": "Nowhere", "unit": "none-x.service"}
   ]
 }}
JSON

    SPAWN_SYSTEMCTL=$WORK/bin/systemctl
    export SPAWN_SYSTEMCTL
    start_serve
    bb_api_get /api/core-lines "$WORK/api.json"
    calls_1=$(wc -l <"$WORK/systemctl.calls" | tr -d ' ')
    bb_api_get /api/core-lines "$WORK/api2.json"
    calls_2=$(wc -l <"$WORK/systemctl.calls" | tr -d ' ')
    stop_serve
    unset SPAWN_SYSTEMCTL

    drill_row() { jq -c --arg n "$1" '.drills[] | select(.name == $n) | {passed_at_ms, last}' "$WORK/api.json"; }
    expect_eq "$(drill_row 'System drill')" \
        "{\"passed_at_ms\":$a_ms,\"last\":{\"at_ms\":$a_ms,\"ok\":true,\"reason\":\"\"}}" \
        "[105/231] system drill unit passed"
    expect_eq "$(drill_row 'User drill')" \
        "{\"passed_at_ms\":$a_ms,\"last\":{\"at_ms\":$a_ms,\"ok\":true,\"reason\":\"\"}}" \
        "[231] user drill unit fallback passed"
    expect_eq "$(drill_row 'Nowhere')" '{"passed_at_ms":null,"last":null}' "[231] unknown unit is null"
    expect_eq "$calls_2" "$calls_1" "[231] second GET /api/core-lines hits 60s cache"
    grep -q '^--user .* masked-m.service$' "$WORK/systemctl.calls" &&
        check_failed "[231] masked-m should not fall back to --user"
    note "case 4 (093/105/112/231) passed"
}

# ---------------------------------------------------------------------------
# Case 5 (185, 090, 225, 230, 233): Storage north star bytes/landing,
# rebuildable bytes, 7-day trend, and disk gain/fall basis.
# ---------------------------------------------------------------------------
case_storage_star_and_disk_gain() {
    bb_db_reset
    now_ms=$(bb_db_now_ms)
    MIB=$((1024 * 1024))
    KIB=1024
    HOUR=3600000
    DAY=$((24 * HOUR))
    GB=1000000000

    seed_rec() {
        psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -c "
            insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                                      kind, session_seq, recorded_at_ms)
            values ('agent_control', 'session_control', null, 'control', null,
                    jsonb_build_object('name','control.recorded','detail',jsonb_build_object('record', '$1'::jsonb)),
                    (select coalesce(max(session_seq),0) + 1 from spawn_events where session_id='session_control'),
                    $2);"
    }
    reading_json() {
        printf '{"type":"host.storage_bytes","sources":{"scratch":%s,"build_cache":{"bytes":%s},"test_databases":{"bytes":0,"databases":0},"session_backups":{"not_measured":"no status file"},"transcripts":{"bytes":%s},"live_database":%s}}' \
            "$1" "$MIB" "$2" "$3"
    }

    printf '{"ranges": {}}\n' >"$SPAWN_WORKSPACE_ROOT/core-lines.json"
    seed_rec "$(reading_json "{\"bytes\":$((2 * MIB))}" $((512 * KIB)) '{"not_measured":"seeded"}')" $((now_ms - 2 * DAY))
    cl_fetch_fresh /api/core-lines
    expect_eq "$(cl_figure storage.bytes_per_landing | jq -c '[.value, .state]')" \
        '[null,"not_measured_yet"]' "[185] storage north star needs two readings a day apart"
    expect_eq "$(cl_figure storage.rebuildable_bytes | jq -c '.value')" \
        "$((3 * MIB))" "[185] S1 rebuildable bytes"

    seed_rec '{"type":"task.landed","id":901}' $((now_ms - 2 * DAY + 1000))
    seed_rec '{"type":"task.landed","id":902}' $((now_ms - DAY))
    seed_rec '{"type":"source.moved","source":"/s","from":"a","to":"b","request":77}' $((now_ms - DAY + 1000))
    seed_rec "$(reading_json "{\"bytes\":$((8 * MIB))}" $((512 * KIB)) '{"bytes":999}')" $((now_ms - HOUR))

    # Seed hourly host.core_lines free_bytes samples showing a 10 GB gain over last day (230/233/090).
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 \
        -v now="$now_ms" -v day="$DAY" -v hour="$HOUR" -v gb="$GB" <<'SQL'
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
select 'agent_control', 'session_control', null, 'control', null,
       jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record',
         jsonb_build_object('type', 'host.core_lines', 'values', jsonb_build_object(
           'storage.free_bytes',
           200::numeric * :gb::numeric - 10::numeric * :gb::numeric * least(g, :day::bigint) / :day::numeric)))),
       (select coalesce(max(session_seq), 0) from spawn_events where session_id = 'session_control')
         + row_number() over (order by g),
       :now::bigint - g
  from generate_series((4 * :day::bigint), 0, -:hour::bigint) g;
SQL

    cl_fetch_fresh /api/core-lines
    expect_eq "$(cl_figure storage.bytes_per_landing | jq -c '.value')" \
        "$((6 * MIB / 3))" "[185] storage north star 6 MiB over 3 landings"
    expect_eq "$(cl_figure storage.disk_fall | jq -r '(.value // 0) <= 0')" \
        "true" "[225/230/233] free disk gain yields non-positive disk_fall"
    expect_eq "$(cl_figure storage.free_bytes | jq -c '(.trend // []) | length >= 3')" \
        "true" "[090] 7-day trend points populated from host.core_lines"
    note "case 5 (090/185/225/230/233) passed"
}

case_backups_and_recoverability
case_performance_and_sustainability
case_interventions
case_restore_drills
case_storage_star_and_disk_gain

bb_expect_failures_empty
note "ok"
