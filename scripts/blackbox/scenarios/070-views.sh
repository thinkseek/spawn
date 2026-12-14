#!/bin/sh
# SQL read views after one real tick (start + rejected duplicate start + idle tick + stop).
agent=agent_views session=session_views absent=session_absent
qeq() { assert_eq "$(scalar "$1")" "$2" "$3"; }
qmatch() { assert_eq "$(scalar "$1")" "$(scalar "$2")" "$3"; }
observed() {
    scalar "select kind -> 'detail' -> 'observation' ->> '$1' from spawn_events
            where session_id='$session' and source='observer' order by session_seq desc limit 1"
}

capture "$SPAWN_BIN" init-db
assert_eq "$status" 0 "init-db exit"
assert_contains "$(out)" "schema installed" "init-db output"

for v in agent_commands agent_tasks agent_executions agent_timeline agent_state agent_status agent_freshness; do
    qeq "select count(*) from $v" 0 "$v is empty"
done
qeq "select count(*) from agent_status where session_id='$absent'" 0 "agent_status no phantom row"
qeq "select count(*) from agent_freshness where session_id='$absent'" 0 "agent_freshness no phantom row"

capture "$SPAWN_BIN" submit --agent "$agent" --session "$session" --key start-1 \
    --action '{"type":"start","engine":"claude","prompt":"say hello"}'
assert_eq "$status" 0 "first submit exit"
assert_contains "$(out)" "command=" "first submit prints command id"
command_id=$(scalar "select id from spawn_commands where principal='spawn' and idempotency_key='start-1'")
[ -n "$command_id" ] || fail "first command id is empty"
assert_contains "$(out)" "command=$command_id" "first submit id matches stored row"

capture "$SPAWN_BIN" submit --agent "$agent" --session "$session" --key start-2 \
    --action '{"type":"start","engine":"claude","prompt":"never"}'
assert_eq "$status" 0 "second submit exit"
rejected_id=$(scalar "select id from spawn_commands where principal='spawn' and idempotency_key='start-2'")
[ -n "$rejected_id" ] || fail "second command id is empty"

qeq "select count(*) from agent_commands" 2 "agent_commands shows both"
qeq "select count(*) from agent_commands where id=$command_id and agent_id='$agent' and session_id='$session' and idempotency_key='start-1' and action->>'type'='start'" 1 "agent_commands first fields"
qeq "select count(*) from agent_commands where id=$rejected_id and idempotency_key='start-2' and action->>'type'='start'" 1 "agent_commands second fields"
qeq "select count(*) from (select id, agent_id, session_id, idempotency_key, action, created_at_ms from agent_commands) c" 2 "agent_commands columns"
qeq "select state from agent_tasks where command_id=$command_id" pending "queued command pending"
qeq "select prompt from agent_tasks where command_id=$command_id" "say hello" "agent_tasks start prompt"
qeq "select count(*) from agent_executions" 0 "no execution before tick"
qeq "select count(*) from agent_state" 0 "no judgement before tick"
qeq "select count(*) from agent_timeline where session_id='$session' and event_name='command.accepted' and source='gateway'" 2 "timeline shows accepted"
qeq "select count(*) from agent_freshness where session_id='$session'" 1 "freshness one row"
qeq "select count(*) from agent_state where session_id='$session'" 0 "agent_state hides unjudged"

capture "$SPAWN_BIN" tick
assert_eq "$status" 0 "tick exit"
assert_contains "$(out)" "commands=2" "tick handled both"
assert_contains "$(out)" "observations=1" "Observer wrote judgement"
assert_contains "$(out)" "sessions=1" "Bridge tracked one session"
assert_not_contains "$(err)" "spawn tick warning" "tick no warning"

qeq "select state from agent_tasks where command_id=$rejected_id" failed "rejected failed"
qeq "select succeeded from agent_tasks where command_id=$rejected_id" f "rejected not succeeded"
assert_contains "$(sql "select error from agent_tasks where command_id=$rejected_id")" "already runs an execution" "rejected records why"
qeq "select state from agent_tasks where command_id=$command_id" finished "accepted finished"
qeq "select succeeded from agent_tasks where command_id=$command_id" t "accepted succeeded"
qeq "select count(*) from agent_tasks where command_id=$command_id and error is null" 1 "accepted no error"
qeq "select count(*) from agent_executions where session_id='$session'" 1 "rejected added no execution"
qeq "select count(*) from agent_commands where id in ($command_id,$rejected_id) and session_id='$session'" 2 "agent_commands keeps both"

qeq "select execution_id from agent_executions where session_id='$session'" "exec_$command_id" "execution id"
qeq "select terminal from agent_executions where session_id='$session'" "spawn-exec_$command_id" "terminal name"
qeq "select engine from agent_executions where session_id='$session'" claude "engine claude"
qeq "select command_id from agent_executions where session_id='$session'" "$command_id" "execution command id"
qeq "select split_part(workspace, ':', 1) from agent_executions where session_id='$session'" "$agent" "workspace branch"
qeq "select started_at_ms > 0 from agent_executions where session_id='$session'" t "started_at_ms set"
qeq "select (ended_at_ms is null and cause is null and exit_code is null and duration_ms is null) from agent_executions where session_id='$session'" t "late columns empty"
qeq "select exit_reported from agent_executions where session_id='$session'" f "no exit reported"

total=$(scalar "select count(*) from spawn_events where session_id='$session'")
observer_rows=$(scalar "select count(*) from spawn_events where session_id='$session' and source='observer'")
timeline_rows=$(scalar "select count(*) from agent_timeline where session_id='$session'")
[ "$total" -gt 0 ] || fail "the session has no events"
[ "$observer_rows" -gt 0 ] || fail "the Observer wrote no observation event"
assert_eq "$timeline_rows" "$((total - observer_rows))" "agent_timeline non-observer events"
qeq "select count(*) from agent_timeline where session_id='$session' and source='observer'" 0 "timeline drops observer"
qeq "select count(*) from agent_timeline where event_name='observation.recorded'" 0 "judgement not in timeline"
qeq "select count(*) from agent_timeline where session_id='$session' and event_name='execution.started' and source='bridge' and execution_id='exec_$command_id'" 1 "timeline execution.started"
qeq "select count(*) from agent_timeline where session_id='$session' and event_name='screen.observed' and source='bridge'" 1 "timeline screen.observed"
qeq "select count(*) from agent_judgements where session_id='$session'" 1 "agent_judgements row"

judged=$(observed state)
judged_reason=$(scalar "select coalesce(kind -> 'detail' -> 'observation' ->> 'reason', '') from spawn_events where session_id='$session' and source='observer' order by session_seq desc limit 1")
[ -n "$judged" ] || fail "the observation has no state"
qeq "select state from agent_judgements where session_id='$session'" "$judged" "agent_judgements state"

qeq "select count(*) from agent_freshness where session_id='$session'" 1 "freshness one row"
qeq "select event_count from agent_freshness where session_id='$session'" "$total" "freshness event_count"
qmatch "select last_session_seq from agent_freshness where session_id='$session'" "select max(session_seq) from spawn_events where session_id='$session'" "freshness last_session_seq"
qmatch "select last_event_id from agent_freshness where session_id='$session'" "select max(id) from spawn_events where session_id='$session'" "freshness last_event_id"
qmatch "select last_event_at_ms from agent_freshness where session_id='$session'" "select max(recorded_at_ms) from spawn_events where session_id='$session'" "freshness last_event_at_ms"

conf_sql="select (kind -> 'detail' -> 'observation' ->> 'confidence')::float8::text from spawn_events where session_id='$session' and source='observer' order by session_seq desc limit 1"
qeq "select count(*) from agent_state where session_id='$session'" 1 "agent_state one row"
qeq "select state from agent_state where session_id='$session'" "$judged" "agent_state state"
qeq "select reason from agent_state where session_id='$session'" "$judged_reason" "agent_state reason"
qeq "select judge from agent_state where session_id='$session'" "$(observed judge)" "agent_state judge"
qmatch "select confidence::text from agent_state where session_id='$session'" "$conf_sql" "agent_state confidence"
qmatch "select based_on_seq from agent_state where session_id='$session'" "select max(session_seq) from spawn_events where session_id='$session' and source<>'observer'" "based_on_seq"
qmatch "select session_seq from agent_state where session_id='$session'" "select last_session_seq from agent_freshness where session_id='$session'" "agent_state session_seq"
qmatch "select event_id from agent_state where session_id='$session'" "select last_event_id from agent_freshness where session_id='$session'" "agent_state event_id"
qeq "select count(*) from agent_state where session_id='$session' and observation->>'state'='$judged'" 1 "agent_state raw observation"

qeq "select count(*) from agent_status where session_id='$session'" 1 "agent_status one row"
qeq "select state from agent_status where session_id='$session'" "$judged" "agent_status state"
qeq "select reason from agent_status where session_id='$session'" "$judged_reason" "agent_status reason"
qmatch "select observation_seq from agent_status where session_id='$session'" "select session_seq from agent_state where session_id='$session'" "agent_status observation_seq"
qmatch "select last_session_seq from agent_status where session_id='$session'" "select last_session_seq from agent_freshness where session_id='$session'" "agent_status last_session_seq"
qeq "select execution_id from agent_status where session_id='$session'" "exec_$command_id" "agent_status execution_id"
qeq "select engine from agent_status where session_id='$session'" claude "agent_status engine"
qmatch "select started_at_ms from agent_status where session_id='$session'" "select started_at_ms from agent_executions where session_id='$session'" "agent_status started_at_ms"
qeq "select ended_at_ms is null from agent_status where session_id='$session'" t "agent_status no end time"
qeq "select exit_reported from agent_status where session_id='$session'" f "agent_status exit_reported"
qeq "select live from agent_status where session_id='$session'" t "agent_status live"

capture "$SPAWN_BIN" tick
assert_eq "$status" 0 "second tick exit"
assert_contains "$(out)" "commands=0 observations=0 sessions=1" "idle tick no observation"
qeq "select count(*) from spawn_events where session_id='$session'" "$total" "idle tick no event"
qeq "select event_count from agent_freshness where session_id='$session'" "$total" "idle tick freshness"

capture "$SPAWN_BIN" submit --agent "$agent" --session "$session" --key stop-1 --action '{"type":"stop"}'
assert_eq "$status" 0 "stop submit exit"
stop_id=$(scalar "select id from spawn_commands where principal='spawn' and idempotency_key='stop-1'")
[ -n "$stop_id" ] || fail "stop command id is empty"

capture "$SPAWN_BIN" tick
assert_eq "$status" 0 "stop tick exit"
assert_contains "$(out)" "commands=1" "stop tick handled stop"
assert_contains "$(out)" "observations=1" "stop tick wrote judgement"
assert_not_contains "$(err)" "spawn tick warning" "stop tick no warning"

qeq "select state from agent_tasks where command_id=$stop_id" finished "stop finished"
qeq "select succeeded from agent_tasks where command_id=$stop_id" t "stop succeeded"
qeq "select count(*) from agent_commands" 3 "agent_commands three rows"
qeq "select count(*) from agent_executions where session_id='$session'" 1 "execution still one row"
qeq "select cause from agent_executions where session_id='$session'" stopped "execution stop cause"
qeq "select count(*) from agent_executions where session_id='$session' and ended_at_ms is not null and exit_code is null and exit_reported = false" 1 "late columns"
qeq "select count(*) from agent_executions where session_id='$session' and duration_ms = ended_at_ms - started_at_ms" 1 "duration_ms"

qeq "select count(*) from agent_state where session_id='$session'" 1 "agent_state one row after end"
qeq "select state from agent_state where session_id='$session'" COMPLETED "agent_state COMPLETED"
qeq "select count(*) from agent_state where session_id='$session' and reason is null" 1 "COMPLETED no reason"
qmatch "select confidence::text from agent_state where session_id='$session'" "$conf_sql" "agent_state completed confidence"
qeq "select state from agent_status where session_id='$session'" COMPLETED "agent_status COMPLETED"
qeq "select count(*) from agent_status where session_id='$session' and reason is null" 1 "agent_status no reason"
qeq "select live from agent_status where session_id='$session'" f "agent_status not live"
qmatch "select ended_at_ms from agent_status where session_id='$session'" "select ended_at_ms from agent_executions where session_id='$session'" "agent_status ended_at_ms"

total=$(scalar "select count(*) from spawn_events where session_id='$session'")
observer_rows=$(scalar "select count(*) from spawn_events where session_id='$session' and source='observer'")
qeq "select event_count from agent_freshness where session_id='$session'" "$total" "freshness final count"
qmatch "select last_session_seq from agent_freshness where session_id='$session'" "select max(session_seq) from spawn_events where session_id='$session'" "freshness final seq"
qmatch "select last_event_id from agent_freshness where session_id='$session'" "select max(id) from spawn_events where session_id='$session'" "freshness final id"
qeq "select count(*) from agent_timeline where session_id='$session'" "$((total - observer_rows))" "timeline final non-observer"
qeq "select count(*) from agent_timeline where session_id='$session' and event_name='execution.ended' and source='bridge'" 1 "timeline bridge end"
qeq "select count(*) from agent_timeline where session_id='$session' and event_name='execution.ended' and source<>'bridge'" 0 "timeline no engine end"
