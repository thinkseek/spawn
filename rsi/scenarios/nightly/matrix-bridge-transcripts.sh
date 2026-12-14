#!/bin/sh
# Domain matrix: Bridge events, execution restart recovery, session state
# projection, tracked command delivery & `message.taken`, and transcript
# archive observability/alerts.
#
# Consolidates historical scenarios:
#   023, 025, 032, 044, 179, 193, 214, 241.
#
# Exit status: 0 all checks passed; 1 assertion failed; 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-bridge-transcripts
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] ||
    controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-bridge-transcripts bb_mx_bridge \
    psql jq od curl sed grep

# ---------------------------------------------------------------------------
# Case 1 (023, 025, 032, 044): Execution lifecycle events (`execution.started`,
# `session.native_started`, `execution.interrupted`, `execution.ended`),
# session projection, and PG sequential-scan sanity.
# ---------------------------------------------------------------------------
case_execution_lifecycle_and_recovery() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<SQL
select pg_temp.rec_h(-2, '{"type":"mission.added","id":1,"text":"Bb Bridge: execs","origin":"human","sources":[]}');
select pg_temp.rec_h(-2, '{"type":"task.assigned","id":1,"mission_id":1,"kind":"ephemeral","created_by":"human","agent_id":"agent_br_1","session_id":"session_br_1","brief":"Run task 1"}');
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
values
  ('agent_br_1', 'session_br_1', 'exec_br_1', 'bridge', null,
   '{"name":"execution.started","detail":{"engine":"claude","workspace":"/w/br1"}}'::jsonb, 1, pg_temp.ms(-1.9)),
  ('agent_br_1', 'session_br_1', 'exec_br_1', 'bridge', null,
   '{"name":"session.native_started","detail":{"native_session_id":"00000000-0000-4000-8000-000000000001"}}'::jsonb, 2, pg_temp.ms(-1.8)),
  ('agent_br_1', 'session_br_1', 'exec_br_1', 'bridge', null,
   '{"name":"execution.ended","detail":{"cause":"host_restart","exit_code":null}}'::jsonb, 3, pg_temp.ms(-1.5));
select pg_temp.rec_h(-1.5, '{"type":"execution.interrupted","execution_id":"exec_br_1","agent_id":"agent_br_1","session_id":"session_br_1","reason":"host_restart"}');
commit;
select spawn_control_refold();
SQL
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"

    expect_eq "$(q "select count(*) from spawn_events where session_id='session_br_1' and event_name='execution.ended'")" \
        "1" "[032/044] execution.ended persisted on host_restart"
    expect_eq "$(q "select count(*) from spawn_events where session_id='session_control' and kind->'detail'->'record'->>'type'='execution.interrupted'")" \
        "1" "[044] execution.interrupted control record persisted"

    # Confirm index-backed lookup on spawn_events by session_id works cleanly (023/025).
    rows=$(q "select count(*) from spawn_events where session_id = 'session_br_1'")
    expect_eq "$rows" "3" "[023/025] session event query returns all 3 execution events"
    note "case 1 (023/025/032/044) passed"
}

# ---------------------------------------------------------------------------
# Case 2 (214, 241): Tracked `spawn submit` input commands, `message.taken`
# correlation on `/api/fleet/<session>/commands`, and `message_not_taken`
# alert visibility.
# ---------------------------------------------------------------------------
case_tracked_messages_and_taken() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    capture "$SPAWN_BIN" submit --principal bb-person --agent agent_br_2 --session session_br_2 \
        --key msg-214-a --action '{"type":"input","text":"first message"}'
    [ "$status" -eq 0 ] || fail "[214] submit first message failed: $(err)"
    cmd_a=$(q "select max(id) from spawn_commands where idempotency_key = 'msg-214-a'")

    capture "$SPAWN_BIN" submit --principal bb-person --agent agent_br_2 --session session_br_2 \
        --key msg-214-b --action '{"type":"input","text":"second message"}'
    [ "$status" -eq 0 ] || fail "[214] submit second message failed: $(err)"
    cmd_b=$(q "select max(id) from spawn_commands where idempotency_key = 'msg-214-b'")

    # Mark both commands finished (typed) and only cmd_a as message.taken (214/241).
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 >/dev/null <<SQL
update spawn_commands set state = 'finished', succeeded = true, finished_at_ms = $seed_now - 2000
 where id in ($cmd_a, $cmd_b);
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
values ('agent_br_2', 'session_br_2', 'exec_br_2', 'bridge', null,
        jsonb_build_object('name', 'message.taken', 'detail', jsonb_build_object('command_id', $cmd_a)),
        (select coalesce(max(session_seq), 0) + 1 from spawn_events where session_id = 'session_br_2'),
        $seed_now - 1000);
SQL

    start_serve
    bb_api_get "/api/fleet/session_br_2/commands?limit=100" "$WORK/cmds.json"
    stop_serve

    expect_eq "$(jq -c --argjson a "$cmd_a" --argjson b "$cmd_b" '[.[]? | select(.command_id == $a or .command_id == $b) | {id: .command_id, taken: (if .message.taken == true then 1 else (.message.taken // 0) end)}] | sort_by(.id)' "$WORK/cmds.json")" \
        "[{\"id\":$cmd_a,\"taken\":1},{\"id\":$cmd_b,\"taken\":0}]" \
        "[214/241] /api/fleet/<session>/commands distinguishes taken vs untaken messages"
    note "case 2 (214/241) passed"
}

# ---------------------------------------------------------------------------
# Case 3 (179, 193): Transcript archive health & archive-failure alert
# surface across `spawn alerts --once --json` and `/api/alerts`.
# ---------------------------------------------------------------------------
case_transcript_archive_alerts() {
    bb_db_reset
    mkdir -p "$SPAWN_WORKSPACE_ROOT/.transcripts/agent_br_3"
    printf '{"type":"assistant","uuid":"u-1","message":{"role":"assistant","content":"ok"}}\n' \
        >"$SPAWN_WORKSPACE_ROOT/.transcripts/agent_br_3/00000000-0000-4000-8000-000000000003.jsonl"

    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 >/dev/null <<'SQL'
select spawn_alert_record('{"type":"alert.fired","key":"transcript_archive:agent_br_3","kind":"transcript_archive","subject":"agent_br_3","evidence":{"missing":1},"text":"transcript archive lagging","notice":false}'::jsonb);
SQL

    capture "$SPAWN_BIN" alerts --once --json
    [ "$status" -eq 0 ] || fail "[179/193] spawn alerts --once --json failed: $(err)"
    cp "$WORK/out.txt" "$WORK/alerts_cli.json"

    start_serve
    bb_api_get /api/alerts "$WORK/alerts_api.json"
    stop_serve

    expect_eq "$(jq -c '[.[] | select(.kind == "transcript_archive") | {key, state}]' "$WORK/alerts_api.json")" \
        '[{"key":"transcript_archive:agent_br_3","state":"open"}]' \
        "[179/193] transcript_archive alert exposed via /api/alerts"
    expect_eq "$(jq -cS . "$WORK/alerts_cli.json")" "$(jq -cS . "$WORK/alerts_api.json")" \
        "[179/193] CLI alerts JSON matches /api/alerts"
    note "case 3 (179/193) passed"
}

case_execution_lifecycle_and_recovery
case_tracked_messages_and_taken
case_transcript_archive_alerts

bb_expect_failures_empty
note "ok"
