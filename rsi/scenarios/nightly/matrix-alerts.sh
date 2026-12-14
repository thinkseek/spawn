#!/bin/sh
# Domain matrix: Alerts lifecycle, notice fold (API + CLI parity), alert
# judging & false-alarm outcomes, evidence-after-trigger clearing, message
# acks, and unverified-landings alert tracking.
# Consolidates: 045, 046, 050, 053, 057, 089, 092, 106, 135, 138, 151, 166,
#   192, 209, 219.
# Exit: 0 pass, 1 assertion fail, 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-alerts
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] || controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-alerts bb_mx_alerts psql jq od curl sed grep sha1sum cut

# Case 1 (053, 151, 166): Notice fold across /api/alerts and spawn alerts --once (JSON & text parity).
case_notice_fold_api_and_cli() {
    bb_db_reset
    seed_notice() {
        if [ "$1" = task_state ]; then subj="task #$2"; else subj="mission #$2"; fi
        bb_alert_fired "$1:$2:$3" "$1" "$subj" "{\"event_id\":$3}" "$subj $4" true
    }
    seed_notice task_state 7 10 assigned
    seed_notice task_state 7 12 reported
    seed_notice task_state 7 11 delivered
    seed_notice task_state 8 15 assigned
    seed_notice mission_state 4 20 active
    seed_notice task_state 7 13 landed
    seed_notice mission_state 4 21 halted
    bb_alert_fired "memory_low:1" memory_low host '{"measured_mb":1000,"threshold_mb":4096}' "MemAvailable low"

    bb_serve_fetch /api/alerts "$WORK/alerts.json"
    bb_spawn_ok "[166] spawn alerts --once --json" alerts --once --json
    cp "$WORK/out.txt" "$WORK/once.json"
    want='[{"key":"memory_low:1","state":"open","superseded_by":null},'
    want="$want"'{"key":"mission_state:4:20","state":"notice","superseded_by":"mission_state:4:21"},'
    want="$want"'{"key":"mission_state:4:21","state":"notice","superseded_by":null},'
    want="$want"'{"key":"task_state:7:10","state":"notice","superseded_by":"task_state:7:11"},'
    want="$want"'{"key":"task_state:7:11","state":"notice","superseded_by":"task_state:7:12"},'
    want="$want"'{"key":"task_state:7:12","state":"notice","superseded_by":"task_state:7:13"},'
    want="$want"'{"key":"task_state:7:13","state":"notice","superseded_by":null},'
    want="$want"'{"key":"task_state:8:15","state":"notice","superseded_by":null}]'
    expect_eq "$(jq -c '[.[] | {key, state, superseded_by}] | sort_by(.key)' "$WORK/alerts.json")" \
        "$want" "[151] /api/alerts folds out-of-order notices by event id"
    expect_eq "$(jq -cS . "$WORK/once.json")" "$(jq -cS . "$WORK/alerts.json")" "[166] spawn alerts --once --json matches GET /api/alerts"
    expect_eq "$(q "select count(*) || ' ' || count(*) filter (where state = 'notice') from spawn_alerts")" \
        "8 7" "[151/166] spawn_alerts retains all 8 rows (7 notices)"
    bb_spawn_ok "[166] spawn alerts --once text" alerts --once
    assert_contains "$(out)" "task #7 landed" "[166] CLI text prints newest notice for task #7"
    assert_not_contains "$(out)" "task #7 assigned" "[166] CLI text hides superseded notice"
    note "case 1 (053/151/166) passed"
}

# Case 2 (050, 089, 092, 192, 209): Alert outcome judging (right, false) & post-trigger clearing.
case_alert_judging_and_outcomes() {
    bb_db_reset
    bb_alert_fired "guardrail:storage.free_bytes:1" guardrail storage.free_bytes \
        '{"line":"storage","key":"storage.free_bytes","value":100}' "free disk low"
    bb_alert_fired "guardrail:performance.gate_time:2" guardrail performance.gate_time \
        '{"line":"performance","key":"performance.gate_time","value":999999}' "gate slow"
    bb_spawn_ok "[092/209] alert judge false" alert judge guardrail:storage.free_bytes:1 false
    bb_spawn_ok "[092] alert judge right" alert judge guardrail:performance.gate_time:2 right
    bb_alert_record '{"type":"alert.cleared","key":"guardrail:performance.gate_time:2","kind":"guardrail","subject":"performance.gate_time","evidence":{"value":120000}}'
    bb_serve_fetch /api/alerts "$WORK/alerts.json"
    expect_eq "$(jq -c '[.[] | select(.key == "guardrail:storage.free_bytes:1") | {state, outcome}]' "$WORK/alerts.json")" \
        '[{"state":"cleared","outcome":"false"}]' "[092/192/209] judged-false guardrail clears with outcome=false"
    expect_eq "$(jq -c '[.[] | select(.key == "guardrail:performance.gate_time:2") | {state, outcome}]' "$WORK/alerts.json")" \
        '[{"state":"cleared","outcome":"right"}]' "[050/089/092] cleared guardrail preserves outcome=right"
    note "case 2 (050/089/092/192/209) passed"
}

# Case 3 (045, 046, 057, 106, 135, 138, 219): Objective verifications & message acks.
case_verifications_and_message_acks() {
    B=$(printf 'bb-135-base' | sha1sum | cut -c1-40)
    C=$(printf 'bb-135-cand' | sha1sum | cut -c1-40)
    mkdir -p "$WORK/ws/agent_w_1"
    bb_seed_reset_sql <<SQL
select pg_temp.rec_h(-4, '{"type":"mission.added","id":1,"text":"Bb Verify: alerts","origin":"human","sources":[]}');
select pg_temp.rec_h(-4, '{"type":"mission.configured","id":1,"accept":"review"}');
select pg_temp.rec_h(-3, jsonb_build_object('type','task.assigned','id',k,'mission_id',1,'objective',6+k,
    'kind','ephemeral','created_by','resident','agent_id','agent_w_'||k,'session_id','session_w_'||k,'brief','Obj '||(6+k)))
  from generate_series(1, 2) k;
select pg_temp.rec_h(-2, jsonb_build_object('type','task.landed','id',k,'from','$B','to','$C','missions','[1]'::jsonb))
  from generate_series(1, 2) k;
select pg_temp.ev(pg_temp.ms(0) - 6000, 'agent_w_1', 'session_w_1', 'exec_w_1', 'bridge', 'execution.started',
    jsonb_build_object('engine','claude','workspace','$WORK/ws/agent_w_1'));
commit;
select spawn_control_refold();
SQL
    bb_spawn_ok "[135/219] spawn verify 1/007 pass" verify 1/007 --by lead --how "checked live" --result pass
    bb_spawn_ok "[135/219] spawn verify 1/008 fail" verify 1/008 --by lead --how "found bug" --result fail
    msg_id=$(scalar "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms, finished_at_ms)
        values ('human', 'ack-test-1', 'agent_w_1', 'session_w_1', '{\"type\":\"input\",\"text\":\"please check\"}', 'finished', true, $seed_now - 5000, $seed_now - 4000) returning id")
    ack_cmd() {
        capture env -u SPAWN_DATABASE_URL SPAWN_AGENT_ID=agent_w_1 SPAWN_SESSION_ID=session_w_1 \
            SPAWN_EXECUTION_ID=exec_w_1 SPAWN_WORKSPACE="$WORK/ws/agent_w_1" "$SPAWN_BIN" ack "$@"
    }
    ack_cmd "$msg_id" maybe
    [ "$status" -ne 0 ] || check_failed "[046] spawn ack should refuse invalid outcome 'maybe'"
    ack_cmd "$msg_id" declined
    [ "$status" -ne 0 ] || check_failed "[046] spawn ack declined without why should be refused"
    ack_cmd "$msg_id" done "checked"
    [ "$status" -eq 0 ] || fail "[045/046] spawn ack $msg_id done exited $status: $(err)"
    [ "$(find "$WORK/ws/agent_w_1" -type f | wc -l | tr -d ' ')" -ge 1 ] ||
        check_failed "[045/046/057/106/138] spawn ack wrote no ack file in workspace"

    bb_serve_fetch /api/verifications "$WORK/verif.json"
    expect_eq "$(jq -c '[.unverified[] | {objective, result: .last.result}]' "$WORK/verif.json")" \
        '[{"objective":"1/008","result":"fail"}]' "[135/219] /api/verifications lists failed 1/008 as unverified and excludes passed 1/007"
    note "case 3 (045/046/057/106/135/138/219) passed"
}

case_notice_fold_api_and_cli
case_alert_judging_and_outcomes
case_verifications_and_message_acks
bb_expect_failures_empty
note "ok"
