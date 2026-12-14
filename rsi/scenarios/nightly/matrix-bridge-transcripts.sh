#!/bin/sh
# Domain matrix: Bridge events, execution restart recovery, session state
# projection, tracked command delivery & `message.taken`, and transcript
# archive observability/alerts.
# Consolidates: 023, 025, 032, 044, 179, 193, 214, 241.
# Exit: 0 pass, 1 assertion fail, 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-bridge-transcripts
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] || controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-bridge-transcripts bb_mx_bridge psql jq od curl sed grep

# Case 1 (023, 025, 032, 044): Execution lifecycle events, session projection, index lookup.
case_execution_lifecycle_and_recovery() {
    bb_seed_reset_sql <<'SQL'
select pg_temp.rec_h(-2, '{"type":"mission.added","id":1,"text":"Bb Bridge: execs","origin":"human","sources":[]}');
select pg_temp.rec_h(-2, '{"type":"task.assigned","id":1,"mission_id":1,"kind":"ephemeral","created_by":"human","agent_id":"agent_br_1","session_id":"session_br_1","brief":"Run task 1"}');
select pg_temp.ev(pg_temp.ms(-1.9), 'agent_br_1', 'session_br_1', 'exec_br_1', 'bridge', 'execution.started', '{"engine":"claude","workspace":"/w/br1"}');
select pg_temp.ev(pg_temp.ms(-1.8), 'agent_br_1', 'session_br_1', 'exec_br_1', 'bridge', 'session.native_started', '{"native_session_id":"00000000-0000-4000-8000-000000000001"}');
select pg_temp.ev(pg_temp.ms(-1.5), 'agent_br_1', 'session_br_1', 'exec_br_1', 'bridge', 'execution.ended', '{"cause":"host_restart","exit_code":null}');
select pg_temp.rec_h(-1.5, '{"type":"execution.interrupted","execution_id":"exec_br_1","agent_id":"agent_br_1","session_id":"session_br_1","reason":"host_restart"}');
commit;
select spawn_control_refold();
SQL
    expect_eq "$(q "select count(*) from spawn_events where session_id='session_br_1' and event_name='execution.ended'")" \
        "1" "[032/044] execution.ended persisted on host_restart"
    expect_eq "$(bb_ctrl_type_count execution.interrupted)" "1" "[044] execution.interrupted control record persisted"
    expect_eq "$(q "select count(*) from spawn_events where session_id = 'session_br_1'")" \
        "3" "[023/025] session event query returns all 3 execution events"
    note "case 1 (023/025/032/044) passed"
}

# Case 2 (214, 241): Tracked spawn submit input commands & message.taken correlation.
case_tracked_messages_and_taken() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    bb_spawn_ok "[214] submit first message" submit --principal bb-person --agent agent_br_2 \
        --session session_br_2 --key msg-214-a --action '{"type":"input","text":"first message"}'
    cmd_a=$(q "select max(id) from spawn_commands where idempotency_key = 'msg-214-a'")
    bb_spawn_ok "[214] submit second message" submit --principal bb-person --agent agent_br_2 \
        --session session_br_2 --key msg-214-b --action '{"type":"input","text":"second message"}'
    cmd_b=$(q "select max(id) from spawn_commands where idempotency_key = 'msg-214-b'")
    bb_seed_stdin "$seed_now" <<SQL
update spawn_commands set state = 'finished', succeeded = true, finished_at_ms = $seed_now - 2000
 where id in ($cmd_a, $cmd_b);
select pg_temp.ev($seed_now - 1000, 'agent_br_2', 'session_br_2', 'exec_br_2', 'bridge',
    'message.taken', jsonb_build_object('command_id', $cmd_a));
commit;
SQL
    bb_serve_fetch "/api/fleet/session_br_2/commands?limit=100" "$WORK/cmds.json"
    expect_eq "$(jq -c --argjson a "$cmd_a" --argjson b "$cmd_b" '[.[]? | select(.command_id == $a or .command_id == $b) | {id: .command_id, taken: (if .message.taken == true then 1 else (.message.taken // 0) end)}] | sort_by(.id)' "$WORK/cmds.json")" \
        "[{\"id\":$cmd_a,\"taken\":1},{\"id\":$cmd_b,\"taken\":0}]" \
        "[214/241] /api/fleet/<session>/commands distinguishes taken vs untaken messages"
    note "case 2 (214/241) passed"
}

# Case 3 (179, 193): Transcript archive health & archive-failure alert parity.
case_transcript_archive_alerts() {
    bb_db_reset
    mkdir -p "$SPAWN_WORKSPACE_ROOT/.transcripts/agent_br_3"
    printf '{"type":"assistant","uuid":"u-1","message":{"role":"assistant","content":"ok"}}\n' \
        >"$SPAWN_WORKSPACE_ROOT/.transcripts/agent_br_3/00000000-0000-4000-8000-000000000003.jsonl"
    bb_alert_fired "transcript_archive:agent_br_3" transcript_archive agent_br_3 \
        '{"missing":1}' "transcript archive lagging"
    bb_spawn_ok "[179/193] spawn alerts --once --json" alerts --once --json
    cp "$WORK/out.txt" "$WORK/alerts_cli.json"
    bb_serve_fetch /api/alerts "$WORK/alerts_api.json"
    expect_eq "$(jq -c '[.[] | select(.kind == "transcript_archive") | {key, state}]' "$WORK/alerts_api.json")" \
        '[{"key":"transcript_archive:agent_br_3","state":"open"}]' "[179/193] transcript_archive alert exposed via /api/alerts"
    expect_eq "$(jq -cS . "$WORK/alerts_cli.json")" "$(jq -cS . "$WORK/alerts_api.json")" \
        "[179/193] CLI alerts JSON matches /api/alerts"
    note "case 3 (179/193) passed"
}

case_execution_lifecycle_and_recovery
case_tracked_messages_and_taken
case_transcript_archive_alerts
bb_expect_failures_empty
note "ok"
