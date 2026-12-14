#!/bin/sh
# Domain matrix: Mission dispatch, closure cancellation, duplicate-brief
# suppression, delivered in-work view, objective verification list, and
# work stealing across resident pools.
# Consolidates: 007, 013, 039, 042, 066, 133, 212, 239.
# reads: binary
# Exit: 0 pass, 1 assertion fail, 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-dispatch-missions
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] || controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-dispatch-missions bb_mx_dispatch psql jq od curl sed grep sha1sum cut

# Case 1 (007): Closing a mission cancels its open tasks and task stages reports cancelled.
case_mission_closure_cancels_tasks() {
    bb_db_reset
    bb_spawn_ok "[007] mission add" mission add --text "Bb Closure: cancel open tasks"
    m_id=$(q "select max(id) from mission_missions")
    bb_spawn_ok "[007] task assign" task assign --mission "$m_id" --kind ephemeral --worker w1 --brief "Do work A"
    t_id=$(q "select max(id) from mission_tasks")
    bb_spawn_ok "[007] mission close" mission close --id "$m_id" --state done
    expect_eq "$(q "select state from mission_tasks where id = $t_id")" "cancelled" "[007] task state is cancelled after mission close"
    expect_eq "$(bb_ctrl_type_count task.cancelled "and (kind->'detail'->'record'->>'id')::int = $t_id")" \
        "1" "[007] task.cancelled control record written"
    bb_spawn_ok "[007] task stages" task stages --id "$t_id"
    assert_contains "$(out)" "cancelled" "[007] task stages output includes cancelled"
    note "case 1 (007) passed"
}

# Case 2 (212): Duplicate supervisor brief in flight refused on same mission, allowed elsewhere or after cancel.
case_duplicate_brief_suppression() {
    bb_db_reset
    bb_spawn_ok "[212] mission 1 add" mission add --text "Bb Dedup 1: alpha"
    m1=$(q "select max(id) from mission_missions")
    bb_spawn_ok "[212] mission 2 add" mission add --text "Bb Dedup 2: beta"
    m2=$(q "select max(id) from mission_missions")
    sup_role=$(scalar "select spawn_login_role('spawn_supervisor')")
    [ -n "$sup_role" ] || harness "no spawn_supervisor role"
    sup_pw="bb212$(od -An -N10 -tx1 /dev/urandom | tr -d ' \n')"
    printf 'alter role "%s" password '"'"'%s'"'"'\n' "$sup_role" "$sup_pw" |
        psql -d "$SPAWN_DB_NAME" -qtA -v ON_ERROR_STOP=1 -f - >/dev/null
    umask 077
    printf '%s:%s:%s:%s:%s\n' "$pg_url_host" "$pg_url_port" "$SPAWN_DB_NAME" "$sup_role" "$sup_pw" >"$WORK/sup.pass"
    umask 022
    sup_url="$pg_url_scheme://$sup_role@$(pg_url_encode_host "$pg_url_host"):$pg_url_port/$SPAWN_DB_NAME"
    brief="Audit duplicate supervisor brief handling."
    sup_assign() {
        capture env -u PGPASSWORD SPAWN_DATABASE_URL="$sup_url" PGPASSFILE="$WORK/sup.pass" \
            "$SPAWN_BIN" task assign --mission "$1" --kind ephemeral --worker judge --brief "$brief"
    }
    sup_assign "$m1"
    [ "$status" -eq 0 ] || fail "[212] first supervisor assign failed: $(err)"
    t1=$(q "select max(id) from mission_tasks")
    count_before=$(q "select count(*) from mission_tasks where mission_id = $m1")
    sup_assign "$m1"
    expect_eq "$(q "select count(*) from mission_tasks where mission_id = $m1")" "$count_before" \
        "[212] duplicate supervisor brief in flight creates no second task"
    sup_assign "$m2"
    [ "$status" -eq 0 ] || check_failed "[212] same brief on different mission should succeed: $(err)"
    bb_spawn_ok "[212] task cancel" task cancel --id "$t1"
    sup_assign "$m1"
    [ "$status" -eq 0 ] || check_failed "[212] brief after cancellation should succeed: $(err)"
    note "case 2 (212) passed"
}

# Case 3 (066, 133): /api/missions delivered state and spawn verify / verify list.
case_in_work_and_verify_list() {
    A=$(printf 'bb-133-a' | sha1sum | cut -c1-40)
    B=$(printf 'bb-133-b' | sha1sum | cut -c1-40)
    bb_seed_reset_sql <<SQL
select pg_temp.rec_h(-4, '{"type":"mission.added","id":1,"text":"Bb Dispatch: verify","origin":"human","sources":[]}');
select pg_temp.rec_h(-4, '{"type":"mission.configured","id":1,"accept":"review"}');
select pg_temp.rec_h(-3, '{"type":"task.assigned","id":1,"mission_id":1,"objective":11,"kind":"ephemeral","created_by":"resident","agent_id":"agent_w_1","session_id":"session_w_1","brief":"Obj 11\\nVerified by: live check"}');
select pg_temp.rec_h(-2.5, '{"type":"task.delivered","id":1,"command_id":10}');
select pg_temp.rec_h(-2, '{"type":"task.assigned","id":2,"mission_id":1,"objective":12,"kind":"ephemeral","created_by":"resident","agent_id":"agent_w_2","session_id":"session_w_2","brief":"Obj 12\\nVerified by: smoke"}');
select pg_temp.rec_h(-1.5, '{"type":"task.landed","id":2,"from":"$A","to":"$B"}');
commit;
select spawn_control_refold();
SQL
    bb_serve_get "/api/missions=$WORK/missions.json" "/api/verifications=$WORK/verif1.json"
    expect_eq "$(jq -c '[.missions[] | select(.id == 1) | .tasks[] | select(.id == 1) | .state]' "$WORK/missions.json")" \
        '["delivered"]' "[066] /api/missions shows delivered task state"
    expect_eq "$(jq -c '[.unverified[] | {objective, verified_by}]' "$WORK/verif1.json")" \
        '[{"objective":"1/012","verified_by":"Verified by: smoke"}]' "[133] /api/verifications extracts objective and Verified by line"
    bb_spawn_ok "[133] spawn verify pass" verify 1/012 --by lead --how "smoke pass" --result pass
    bb_spawn_ok "[133] spawn verify list" verify list
    assert_not_contains "$(out)" "1/012" "[133] passed objective removed from verify list"
    note "case 3 (066/133) passed"
}

# Case 4 (013, 039, 042, 239): Work stealing across pool residents and pool-mismatch refusal.
case_work_stealing() {
    bb_db_reset
    bb_spawn_ok "[239] mission add" mission add --text "Bb Steal: pool work"
    m_id=$(q "select max(id) from mission_missions")
    for spec in "ann:logs" "ben:logs" "cat:other"; do
        r_name=${spec%:*} r_pool=${spec#*:}
        bb_spawn_ok "[239] resident propose $r_name" resident propose --name "$r_name" --charter "Handles $r_pool" --pool "$r_pool"
        bb_spawn_ok "[239] resident approve $r_name" resident approve --name "$r_name"
    done
    bb_spawn_ok "[239] task 1 assign" task assign --mission "$m_id" --kind resident --worker ben --brief "Analyze log batch 1"
    t1=$(q "select max(id) from mission_tasks")
    bb_control_record "{\"type\":\"task.delivered\",\"id\":$t1,\"command_id\":1}" >/dev/null
    bb_spawn_ok "[239] task 2 assign" task assign --mission "$m_id" --kind resident --worker ben --brief "Analyze log batch 2"
    t_id=$(q "select max(id) from mission_tasks")
    bb_spawn_refuse "[239] cross-pool steal (logs -> other) must be refused" task steal --id "$t_id" --to cat
    bb_spawn_ok "[239] same-pool steal to ann" task steal --id "$t_id" --to ann
    expect_eq "$(q "select agent_id from mission_tasks where id = $t_id")" "agent_resident_ann" \
        "[239] stolen task now belongs to agent_resident_ann"
    expect_eq "$(bb_ctrl_type_count task.stolen)" "1" "[013/039/042/239] task.stolen record persisted"
    bb_spawn_ok "[239] task stages" task stages --id "$t_id"
    assert_contains "$(out)" "stolen" "[239] task stages shows stolen handoff"
    note "case 4 (013/039/042/239) passed"
}

case_mission_closure_cancels_tasks
case_duplicate_brief_suppression
case_in_work_and_verify_list
case_work_stealing
bb_expect_failures_empty
note "ok"
