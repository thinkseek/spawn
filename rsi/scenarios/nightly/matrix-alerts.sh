#!/bin/sh
# Domain matrix: Alerts lifecycle, notice fold (API + CLI parity), alert
# judging & false-alarm outcomes, evidence-after-trigger clearing, message
# acks, and unverified-landings alert tracking.
#
# Consolidates historical scenarios:
#   045, 046, 050, 053, 057, 089, 092, 106, 135, 138, 151, 166, 192, 209, 219.
#
# Exit status: 0 all checks passed; 1 assertion failed; 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-alerts
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] ||
    controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-alerts bb_mx_alerts \
    psql jq od curl sed grep sha1sum cut

# ---------------------------------------------------------------------------
# Case 1 (053, 151, 166): Notice fold across /api/alerts and `spawn alerts
# --once` (JSON & text parity), keeping all rows intact in spawn_alerts.
# ---------------------------------------------------------------------------
case_notice_fold_api_and_cli() {
    bb_db_reset
    seed_notice() { # <kind> <id> <ev> <word>
        if [ "$1" = task_state ]; then subj="task #$2"; else subj="mission #$2"; fi
        psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -c \
            "select spawn_alert_record('{\"type\":\"alert.fired\",\"key\":\"$1:$2:$3\",\"kind\":\"$1\",\"subject\":\"$subj\",\"evidence\":{\"event_id\":$3},\"text\":\"$subj $4\",\"notice\":true}'::jsonb)" >/dev/null
    }
    seed_notice task_state 7 10 assigned
    seed_notice task_state 7 12 reported
    seed_notice task_state 7 11 delivered
    seed_notice task_state 8 15 assigned
    seed_notice mission_state 4 20 active
    seed_notice task_state 7 13 landed
    seed_notice mission_state 4 21 halted
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -c \
        "select spawn_alert_record('{\"type\":\"alert.fired\",\"key\":\"memory_low:1\",\"kind\":\"memory_low\",\"subject\":\"host\",\"evidence\":{\"measured_mb\":1000,\"threshold_mb\":4096},\"text\":\"MemAvailable low\",\"notice\":false}'::jsonb)" >/dev/null

    start_serve
    bb_api_get /api/alerts "$WORK/alerts.json"
    stop_serve

    capture "$SPAWN_BIN" alerts --once --json
    [ "$status" -eq 0 ] || fail "[166] spawn alerts --once --json exited $status: $(err)"
    cp "$WORK/out.txt" "$WORK/once.json"

    want=$(jq -c . <<'JSON'
[
  {"key":"memory_low:1","state":"open","superseded_by":null},
  {"key":"mission_state:4:20","state":"notice","superseded_by":"mission_state:4:21"},
  {"key":"mission_state:4:21","state":"notice","superseded_by":null},
  {"key":"task_state:7:10","state":"notice","superseded_by":"task_state:7:11"},
  {"key":"task_state:7:11","state":"notice","superseded_by":"task_state:7:12"},
  {"key":"task_state:7:12","state":"notice","superseded_by":"task_state:7:13"},
  {"key":"task_state:7:13","state":"notice","superseded_by":null},
  {"key":"task_state:8:15","state":"notice","superseded_by":null}
]
JSON
    )
    expect_eq "$(jq -c '[.[] | {key, state, superseded_by}] | sort_by(.key)' "$WORK/alerts.json")" \
        "$want" "[151] /api/alerts folds out-of-order notices by event id"
    expect_eq "$(jq -cS . "$WORK/once.json")" "$(jq -cS . "$WORK/alerts.json")" \
        "[166] spawn alerts --once --json matches GET /api/alerts"
    expect_eq "$(q "select count(*) || ' ' || count(*) filter (where state = 'notice') from spawn_alerts")" \
        "8 7" "[151/166] spawn_alerts retains all 8 rows (7 notices)"

    capture "$SPAWN_BIN" alerts --once
    [ "$status" -eq 0 ] || fail "[166] spawn alerts --once text exited $status: $(err)"
    assert_contains "$(out)" "task #7 landed" "[166] CLI text prints newest notice for task #7"
    assert_not_contains "$(out)" "task #7 assigned" "[166] CLI text hides superseded notice"
    note "case 1 (053/151/166) passed"
}

# ---------------------------------------------------------------------------
# Case 2 (050, 089, 092, 192, 209): Alert outcome judging (`real`, `false`,
# cleared evidence, and post-trigger clearing semantics).
# ---------------------------------------------------------------------------
case_alert_judging_and_outcomes() {
    bb_db_reset
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 >/dev/null <<'SQL'
select spawn_alert_record('{"type":"alert.fired","key":"guardrail:storage.free_bytes:1","kind":"guardrail","subject":"storage.free_bytes","evidence":{"line":"storage","key":"storage.free_bytes","value":100},"text":"free disk low","notice":false}'::jsonb);
select spawn_alert_record('{"type":"alert.fired","key":"guardrail:performance.gate_time:2","kind":"guardrail","subject":"performance.gate_time","evidence":{"line":"performance","key":"performance.gate_time","value":999999},"text":"gate slow","notice":false}'::jsonb);
SQL

    capture "$SPAWN_BIN" alert judge guardrail:storage.free_bytes:1 false
    [ "$status" -eq 0 ] || fail "[092/209] alert judge false exited $status: $(err)"
    capture "$SPAWN_BIN" alert judge guardrail:performance.gate_time:2 right
    [ "$status" -eq 0 ] || fail "[092] alert judge right exited $status: $(err)"

    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -c \
        "select spawn_alert_record('{\"type\":\"alert.cleared\",\"key\":\"guardrail:performance.gate_time:2\",\"kind\":\"guardrail\",\"subject\":\"performance.gate_time\",\"evidence\":{\"value\":120000}}'::jsonb)" >/dev/null

    start_serve
    bb_api_get /api/alerts "$WORK/alerts.json"
    stop_serve

    expect_eq "$(jq -c '[.[] | select(.key == "guardrail:storage.free_bytes:1") | {state, outcome}]' "$WORK/alerts.json")" \
        '[{"state":"cleared","outcome":"false"}]' "[092/192/209] judged-false guardrail clears with outcome=false"
    expect_eq "$(jq -c '[.[] | select(.key == "guardrail:performance.gate_time:2") | {state, outcome}]' "$WORK/alerts.json")" \
        '[{"state":"cleared","outcome":"right"}]' "[050/089/092] cleared guardrail preserves outcome=right"
    note "case 2 (050/089/092/192/209) passed"
}

# ---------------------------------------------------------------------------
# Case 3 (045, 046, 057, 106, 135, 138, 219): Objective verification records
# (`spawn verify`) & unverified landings update/clear alerts.
# ---------------------------------------------------------------------------
case_verifications_and_message_acks() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    B=$(printf 'bb-135-base' | sha1sum | cut -c1-40)
    C=$(printf 'bb-135-cand' | sha1sum | cut -c1-40)
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<SQL
select pg_temp.rec_h(-4, '{"type":"mission.added","id":1,"text":"Bb Verify: alerts","origin":"human","sources":[]}');
select pg_temp.rec_h(-4, '{"type":"mission.configured","id":1,"accept":"review"}');
select pg_temp.rec_h(-3, jsonb_build_object(
    'type', 'task.assigned', 'id', 1, 'mission_id', 1, 'objective', 7,
    'kind', 'ephemeral', 'created_by', 'resident',
    'agent_id', 'agent_w_1', 'session_id', 'session_w_1', 'brief', 'Obj 7'));
select pg_temp.rec_h(-2, jsonb_build_object('type', 'task.landed', 'id', 1, 'from', '$B', 'to', '$C', 'missions', '[1]'::jsonb));
select pg_temp.rec_h(-3, jsonb_build_object(
    'type', 'task.assigned', 'id', 2, 'mission_id', 1, 'objective', 8,
    'kind', 'ephemeral', 'created_by', 'resident',
    'agent_id', 'agent_w_2', 'session_id', 'session_w_2', 'brief', 'Obj 8'));
select pg_temp.rec_h(-2, jsonb_build_object('type', 'task.landed', 'id', 2, 'from', '$B', 'to', '$C', 'missions', '[1]'::jsonb));
commit;
select spawn_control_refold();
SQL
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"

    capture "$SPAWN_BIN" verify 1/007 --by lead --how "checked live" --result pass
    [ "$status" -eq 0 ] || fail "[135/219] spawn verify 1/007 pass exited $status: $(err)"
    capture "$SPAWN_BIN" verify 1/008 --by lead --how "found bug" --result fail
    [ "$status" -eq 0 ] || fail "[135/219] spawn verify 1/008 fail exited $status: $(err)"

    # Seed an execution & tracked message and verify `spawn ack <id> done` (045/046/138).
    mkdir -p "$WORK/ws/agent_w_1"
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -c "
        insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                                  kind, session_seq, recorded_at_ms)
        values ('agent_w_1', 'session_w_1', 'exec_w_1', 'bridge', null,
                jsonb_build_object('name','execution.started','detail',jsonb_build_object('engine','claude','workspace','$WORK/ws/agent_w_1')),
                1, $seed_now - 6000);" >/dev/null
    msg_id=$(scalar "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms, finished_at_ms)
        values ('human', 'ack-test-1', 'agent_w_1', 'session_w_1', '{\"type\":\"input\",\"text\":\"please check\"}', 'finished', true, $seed_now - 5000, $seed_now - 4000)
        returning id")
    capture env -u SPAWN_DATABASE_URL SPAWN_AGENT_ID=agent_w_1 SPAWN_SESSION_ID=session_w_1 \
        SPAWN_EXECUTION_ID=exec_w_1 SPAWN_WORKSPACE="$WORK/ws/agent_w_1" \
        "$SPAWN_BIN" ack "$msg_id" maybe
    [ "$status" -ne 0 ] || check_failed "[046] spawn ack should refuse invalid outcome 'maybe'"
    capture env -u SPAWN_DATABASE_URL SPAWN_AGENT_ID=agent_w_1 SPAWN_SESSION_ID=session_w_1 \
        SPAWN_EXECUTION_ID=exec_w_1 SPAWN_WORKSPACE="$WORK/ws/agent_w_1" \
        "$SPAWN_BIN" ack "$msg_id" declined
    [ "$status" -ne 0 ] || check_failed "[046] spawn ack declined without why should be refused"
    capture env -u SPAWN_DATABASE_URL SPAWN_AGENT_ID=agent_w_1 SPAWN_SESSION_ID=session_w_1 \
        SPAWN_EXECUTION_ID=exec_w_1 SPAWN_WORKSPACE="$WORK/ws/agent_w_1" \
        "$SPAWN_BIN" ack "$msg_id" done "checked"
    [ "$status" -eq 0 ] || fail "[045/046] spawn ack $msg_id done exited $status: $(err)"
    ack_files=$(find "$WORK/ws/agent_w_1" -type f | wc -l | tr -d ' ')
    [ "$ack_files" -ge 1 ] || check_failed "[045/046/057/106/138] spawn ack wrote no ack file in workspace"

    start_serve
    bb_api_get /api/verifications "$WORK/verif.json"
    stop_serve

    expect_eq "$(jq -c '[.unverified[] | {objective, result: .last.result}]' "$WORK/verif.json")" \
        '[{"objective":"1/008","result":"fail"}]' \
        "[135/219] /api/verifications lists failed 1/008 as unverified and excludes passed 1/007"
    note "case 3 (045/046/057/106/135/138/219) passed"
}

case_notice_fold_api_and_cli
case_alert_judging_and_outcomes
case_verifications_and_message_acks

bb_expect_failures_empty
note "ok"
