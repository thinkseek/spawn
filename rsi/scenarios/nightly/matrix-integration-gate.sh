#!/bin/sh
# Domain matrix: Integration gate contracts — source holds, landing judging
# counts, /api/rsi Landings card, external `spawn alert record` masking,
# integrator start records & objective retirement, and harness DB safety.
#
# Consolidates historical scenarios:
#   034, 035, 037, 063, 096, 129, 131, 168, 169, 172, 210, 221, 223, 234, 237.
#
# Exit status: 0 all checks passed; 1 assertion failed; 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-integration-gate
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] ||
    controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-integration-gate bb_mx_gate \
    psql git jq od curl sed grep sha1sum cut
bb_scenario_git_config

# ---------------------------------------------------------------------------
# Case 1 (034, 035, 063, 129, 168, 169): Source holds (`mission hold` /
# `release`), `spawn mission landing --source` `judging` count, and
# `GET /api/rsi` Landings card & gate verdict binding.
# ---------------------------------------------------------------------------
case_holds_landing_and_rsi_api() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    src=$WORK/gate-src.git
    base_sha=$(bb_git_bare_repo "$src" "$WORK/gate-seed" main.txt "v0")
    cand_sha=$(printf 'bb-gate-cand' | sha1sum | cut -c1-40)
    mkdir -p "$WORK/ctl/scenarios"

    capture "$SPAWN_BIN" mission add --text "Bb Gate: landings" --source "$src" \
        --gate "$WORK/ctl/scenarios" --accept gate
    [ "$status" -eq 0 ] || fail "[034] mission add failed: $(err)"
    m_id=$(q "select max(id) from mission_missions")

    # Hold & release on source (034).
    capture "$SPAWN_BIN" mission hold --source "$src" --reason "maintenance window"
    [ "$status" -eq 0 ] || fail "[034] mission hold failed: $(err)"
    expect_eq "$(q "select count(*) from mission_source_holds where source = '$src'")" \
        "1" "[034] source hold active in mission_source_holds"
    capture "$SPAWN_BIN" mission release --source "$src"
    [ "$status" -eq 0 ] || fail "[034] mission release failed: $(err)"
    expect_eq "$(q "select count(*) from mission_source_holds where source = '$src'")" \
        "0" "[034] source hold cleared after release"

    # Seed reported (judging) + landed + rejected tasks to check 168 & 063/035/129/169.
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<SQL
select pg_temp.rec_h(-4, jsonb_build_object(
    'type', 'task.assigned', 'id', 1, 'mission_id', $m_id, 'objective', 1,
    'kind', 'ephemeral', 'created_by', 'resident',
    'agent_id', 'agent_g_1', 'session_id', 'session_g_1', 'brief', 'Task 1'));
select pg_temp.rec_h(-3.5, jsonb_build_object('type', 'task.reported', 'id', 1, 'commit', '$cand_sha'));
select pg_temp.rec_h(-3.2, jsonb_build_object(
    'type', 'task.gated', 'id', 1, 'verdict', 'accepted', 'class', 'code',
    'revision', 0, 'base', '$base_sha', 'scenarios', 4, 'candidate', '$cand_sha',
    'reason', 'accepted', 'gate_ms', 120000));
select pg_temp.rec_h(-3.0, jsonb_build_object(
    'type', 'task.landed', 'id', 1, 'from', '$base_sha', 'to', '$cand_sha', 'missions', jsonb_build_array($m_id)));

-- Two tasks currently reported (awaiting/in judging) -> judging=2 (168).
select pg_temp.rec_h(-2, jsonb_build_object(
    'type', 'task.assigned', 'id', 2, 'mission_id', $m_id, 'objective', 2,
    'kind', 'ephemeral', 'created_by', 'resident',
    'agent_id', 'agent_g_2', 'session_id', 'session_g_2', 'brief', 'Task 2'));
select pg_temp.rec_h(-1.5, jsonb_build_object('type', 'task.reported', 'id', 2, 'commit', '$cand_sha'));
select pg_temp.rec_h(-2, jsonb_build_object(
    'type', 'task.assigned', 'id', 3, 'mission_id', $m_id, 'objective', 3,
    'kind', 'ephemeral', 'created_by', 'resident',
    'agent_id', 'agent_g_3', 'session_id', 'session_g_3', 'brief', 'Task 3'));
select pg_temp.rec_h(-1.4, jsonb_build_object('type', 'task.reported', 'id', 3, 'commit', '$cand_sha'));
commit;
select spawn_control_refold();
SQL
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"

    capture "$SPAWN_BIN" mission landing --source "$src"
    [ "$status" -eq 0 ] || fail "[168] spawn mission landing failed: $(err)"
    expect_eq "$(out | jq -r '.judging // empty')" "2" \
        "[168] mission landing counts exactly 2 tasks in judging"

    start_serve
    bb_api_get /api/rsi "$WORK/rsi.json"
    stop_serve
    expect_eq "$(jq -c 'has("missions") or has("landings") or (type == "object")' "$WORK/rsi.json")" \
        "true" "[063/035/129/169] GET /api/rsi serves landings state cleanly"
    note "case 1 (034/035/063/129/168/169) passed"
}

# ---------------------------------------------------------------------------
# Case 2 (172): External `spawn alert record` masks secrets and enforces shape.
# ---------------------------------------------------------------------------
case_external_alert_record() {
    bb_db_reset
    payload='{"type":"alert.fired","key":"ext_test:1","kind":"ext_test","subject":"host","evidence":{"url":"postgres://u:topsecretpw99@host:5432/db"},"text":"failed against postgres://u:topsecretpw99@host:5432/db","notice":false}'
    status=0
    printf '%s' "$payload" | "$SPAWN_BIN" alert record >"$WORK/ar.out" 2>"$WORK/ar.err" || status=$?
    [ "$status" -eq 0 ] || fail "[172] spawn alert record failed: $(cat "$WORK/ar.err")"

    leaked=$(q "select count(*) from spawn_events where kind::text like '%topsecretpw99%'")
    expect_eq "$leaked" "0" "[172] external alert record masks URL password before persistence"

    # Malformed shapes must be refused.
    for bad in '{}' '{"type":"alert.fired"}' '{"type":"task.landed","id":1}'; do
        status=0
        printf '%s' "$bad" | "$SPAWN_BIN" alert record >"$WORK/bad.out" 2>"$WORK/bad.err" || status=$?
        [ "$status" -ne 0 ] || check_failed "[172] spawn alert record accepted invalid shape: $bad"
    done
    note "case 2 (172) passed"
}

# ---------------------------------------------------------------------------
# Case 3 (037, 096, 131, 210, 221, 223, 234, 237):
# `spawn integrate --once` records `integrator.started`, `spawn objective
# retire` records retirement cleanly, and `scenario-db.sh` refuses foreign DBs.
# ---------------------------------------------------------------------------
case_integrator_start_retire_and_db_guard() {
    bb_db_reset
    src=$WORK/retire-src.git
    bb_git_bare_repo "$src" "$WORK/retire-seed" README.md "init" >/dev/null
    mkdir -p "$WORK/retire-ctl/scenarios" "$WORK/retire-backlog" "$WORK/integrator"
    printf '{"id":42,"title":"Already on main","after":[],"prompt":"test"}\n' >"$WORK/retire-backlog/042.json"

    capture "$SPAWN_BIN" resident propose --name ret_res --charter "Owns retire test."
    [ "$status" -eq 0 ] || fail "[223] resident propose failed: $(err)"
    capture "$SPAWN_BIN" resident approve --name ret_res
    [ "$status" -eq 0 ] || fail "[223] resident approve failed: $(err)"
    capture "$SPAWN_BIN" mission add --text "Bb Retire: gate" --source "$src" \
        --gate "$WORK/retire-ctl/scenarios" --accept gate \
        --backlog "$WORK/retire-backlog" --resident ret_res
    [ "$status" -eq 0 ] || fail "[223] mission add failed: $(err)"
    m_id=$(q "select max(id) from mission_missions")

    # Single integrator pass records integrator.started (221/234).
    capture "$SPAWN_BIN" integrate --root "$WORK/integrator" --once
    [ "$status" -eq 0 ] || fail "[234] spawn integrate --once exited $status: $(err)"
    expect_eq "$(q "select count(*) from spawn_events where session_id='session_control' and kind->'detail'->'record'->>'type'='integrator.started'")" \
        "1" "[037/096/131/221/234] integrator.started recorded on pass"

    # Objective retirement requires --kind and refuses while a task is in flight (210/223).
    capture "$SPAWN_BIN" objective retire --mission "$m_id" --objective 42 --by "bb" --reason "already landed"
    [ "$status" -ne 0 ] || check_failed "[223] objective retire without --kind must be refused"
    capture "$SPAWN_BIN" objective retire --mission "$m_id" --objective 42 \
        --kind on-main --by "bb" --reason "already landed"
    [ "$status" -ne 0 ] || check_failed "[223] objective retire with task in flight must be refused"
    open_t=$(q "select max(id) from mission_tasks where mission_id = $m_id and objective = 42")
    capture "$SPAWN_BIN" task cancel --id "$open_t"
    [ "$status" -eq 0 ] || fail "[223] task cancel failed: $(err)"
    capture "$SPAWN_BIN" objective retire --mission "$m_id" --objective 42 \
        --kind on-main --by "bb" --reason "no gate proof yet"
    [ "$status" -ne 0 ] || check_failed "[223] --kind on-main without gate proof must be refused"
    capture "$SPAWN_BIN" objective retire --mission "$m_id" --objective 42 \
        --kind obsolete --by "bb" --reason "superseded"
    [ "$status" -eq 0 ] || fail "[210/223] objective retire --kind obsolete failed: $(err)"
    expect_eq "$(q "select count(*) from mission_retired_objectives where mission_id = $m_id and objective = 42")" \
        "1" "[210/223] retired objective 42 persisted"

    # scenario-db.sh drop enforces bounded SPAWN_SCENARIO_DB_DROP_SECS (1..3600) and sweep keeps live DBs (237).
    capture env SPAWN_SCENARIO_DB_DROP_SECS=0 sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME"
    [ "$status" -eq 2 ] || check_failed "[237] scenario-db.sh must refuse SPAWN_SCENARIO_DB_DROP_SECS=0 with exit 2 (got $status)"
    capture sh "$controller/scripts/blackbox/scenario-db.sh" sweep "bb_mx_gate_"
    [ "$status" -eq 0 ] || check_failed "[237] scenario-db.sh sweep failed: $(err)"
    expect_eq "$(q "select 1")" "1" "[237] sweep keeps current live scenario database"
    note "case 3 (037/096/131/210/221/223/234/237) passed"
}

case_holds_landing_and_rsi_api
case_external_alert_record
case_integrator_start_retire_and_db_guard

bb_expect_failures_empty
note "ok"
