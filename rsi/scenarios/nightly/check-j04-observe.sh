#!/bin/sh
# Journey j04, observe: folds 011 (1)-(4) and premise (latest judgement covers
# latest fact, dispatcher acts unaided, no idle or busy churn). Runs serial.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.

PHASE=j04
PHASE_DB=observe
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/blackbox/phase.sh
. "$controller/scripts/blackbox/phase.sh"
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"

bb_scenario_git_config
repo=$WORK/repo.git
jn_seed_bares "$WORK/seed" "$repo"

jn_write_engine "$WORK/claude" <<'ENGINE'
printf 'Welcome to Claude Code\n\n❯ '
pending=0 work=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in *"BB:WORK "*) [ -n "$work" ] || work=${typed#*BB:WORK } ;; esac
  elif [ "$pending" = 1 ]; then
    held=
    if [ -n "$work" ]; then
      set -- $work
      file=$1
      printf 'busy %s %s\n' "$(date +%s)" "$file" >>"$BB_WORK/engine.log"
      for n in $(seq 1 20); do
        id="toolu_${file%%.*}_$n"
        tool_use "$id"; printf 'tool %s\n' "$n"; sleep 0.2; tool_res "$id"; sleep 0.2
      done
      printf 'done\n' >"$file"
      write_report "$file"
      printf 'wrote %s %s\n' "$(date +%s)" "$file" >>"$BB_WORK/engine.log"
      held=$file work=
    fi
    line '"type":"system","subtype":"turn_duration","durationMs":1'
    if [ -n "$held" ]; then
      deadline=$((SECONDS + 120))
      until [ -e "$BB_WORK/settle.$held" ] || [ "$SECONDS" -ge "$deadline" ]; do sleep 0.1; done
    fi
    printf '\nidle\n❯ '
    if [ -n "$held" ]; then
      if [ -e "$BB_WORK/settle.$held" ]; then settled=settled; else settled=unsettled; fi
      printf '%s %s %s\n' "$settled" "$(date +%s)" "$held" >>"$BB_WORK/engine.log"
    fi
    pending=0
  fi
done
ENGINE

jn_clear_env
jn_export_loop_env "$repo" "$WORK/claude" 0
: >"$WORK/engine.log"
bb_scenario_init_db

session=session_resident_core agent=agent_resident_core
wait_for() { lim=$1; shift; jn_wait_for "$lim" 0.25 "$@"; }
latest_fact() { q "select coalesce(max(session_seq), 0) from spawn_events where session_id = '$session' and source <> 'observer'"; }
latest_observation() {
    q "select session_seq || ' ' || coalesce(kind -> 'detail' -> 'observation' ->> 'based_on_seq', '-1')
              || ' ' || coalesce(kind -> 'detail' -> 'observation' ->> 'state', '-')
         from spawn_events where session_id = '$session' and source = 'observer'
          and event_name = 'observation.recorded' order by session_seq desc limit 1"
}
observations() { q "select count(*) from spawn_events where session_id = '$session' and source = 'observer' and event_name = 'observation.recorded'"; }
covered() {
    # shellcheck disable=SC2046
    set -- "$1" $(latest_observation)
    [ "$#" -eq 4 ] && [ "$3" -ge "$(latest_fact)" ] && [ "$4" = "$1" ]
}
is_state() { [ "$(jn_task_state "$1")" = "$2" ]; }
engine_wrote() { grep -q "^wrote [0-9]* $1\$" "$WORK/engine.log"; }
turn_ended_after_busy() {
    [ "$(q "select count(*) from spawn_events where session_id = '$session' and event_name = 'turn.stopped'
               and session_seq > (select coalesce(max(session_seq), 0) from spawn_events
                                   where session_id = '$session' and event_name = 'tool.completed')")" -ge 1 ]
}
explain() {
    printf 'latest fact %s (%s); latest observation (seq based_on state) %s' "$(latest_fact)" \
        "$(q "select event_name from spawn_events where session_id = '$session' and source <> 'observer' order by session_seq desc limit 1")" \
        "$(latest_observation)"
}

mission=$(jn_mission_add "011 covered judgements")
jn_resident_add core "Owns the 011 concern."
task1=$(jn_task_assign "$mission" resident core "BB:WORK one.txt")
jn_submit_ok bb-harness "$agent" "$session" bb-start-core '{"type":"start","engine":"claude","prompt":""}'
start_loop

wait_for 90 engine_wrote one.txt || harness "task $task1 never reached the engine (state $(jn_task_state "$task1"); $(explain))"
wait_for 30 turn_ended_after_busy || harness "the busy turn of task $task1 never ended"

echo "j04: [011 (4)] at most 5 observations during one busy turn of about 40 tool facts"
first_tool=$(q "select min(session_seq) from spawn_events where session_id = '$session' and event_name = 'tool.started'")
last_tool=$(q "select max(session_seq) from spawn_events where session_id = '$session' and event_name = 'tool.completed'")
tools=$(q "select count(*) from spawn_events where session_id = '$session' and event_name in ('tool.started', 'tool.completed')")
[ "$tools" -ge 30 ] || harness "the busy turn recorded $tools tool facts, not about 40"
busy_observations=$(q "select count(*) from spawn_events
    where session_id = '$session' and source = 'observer' and event_name = 'observation.recorded'
      and (kind -> 'detail' -> 'observation' ->> 'based_on_seq')::bigint between $first_tool and $last_tool")
[ "$busy_observations" -le 5 ] || fail "(4) $busy_observations observations during one busy turn of $tools tool facts (at most 5)"

waiting_after_stop() {
    [ "$(q "select count(*) from spawn_events where session_id = '$session' and source = 'observer'
               and event_name = 'observation.recorded' and session_seq > $stopped
               and kind -> 'detail' -> 'observation' ->> 'state' = 'WAITING'")" -ge 1 ]
}
screen_after() {
    [ "$(q "select count(*) from spawn_events where session_id = '$session' and event_name = 'screen.observed' and session_seq > $first_waiting")" -ge 1 ]
}
engine_settled() { grep -q "^settled [0-9]* $1\$" "$WORK/engine.log"; }

settle_after_waiting() {
    stopped=$(q "select max(session_seq) from spawn_events where session_id = '$session' and event_name = 'turn.stopped'")
    wait_for 45 waiting_after_stop || harness "premise: worker never judged WAITING after $1 ended ($(explain))"
    first_waiting=$(q "select min(session_seq) from spawn_events where session_id = '$session' and source = 'observer'
                          and event_name = 'observation.recorded' and session_seq > $stopped
                          and kind -> 'detail' -> 'observation' ->> 'state' = 'WAITING'")
    touch "$WORK/settle.$1" || harness "cannot tell the engine to settle its screen"
    wait_for 30 engine_settled "$1" || harness "premise: engine did not settle within 30 s ($1; log: $(tail -n 3 "$WORK/engine.log" | tr '\n' ' '))"
    wait_for 30 screen_after || fail "no screen reading recorded after WAITING judgement that followed turn end ($(explain))"
}

echo "j04: [011 premise] a screen reading after the WAITING judgement that followed the first turn's end"
settle_after_waiting one.txt

echo "j04: [011 (1)] within 10 s of the screen reading, the latest judgement covers the latest fact and is WAITING"
wait_for 10 covered WAITING || fail "(1) 10 s after screen reading, latest judgement does not cover latest fact or is not WAITING ($(explain))"

echo "j04: [011 (2)] the report collected and the next task delivered within 30 s, with no input from anyone else"
wait_for 30 is_state "$task1" reported || fail "(2) idle worker's report not collected within 30 s (task $task1: $(jn_task_state "$task1"); $(explain))"
capture "$SPAWN_BIN" task accept --id "$task1"
[ "$status" -eq 0 ] || harness "task accept failed: $(err)"
task2=$(jn_task_assign "$mission" resident core "BB:WORK two.txt")
wait_for 30 engine_wrote two.txt || fail "(2) next task not delivered within 30 s (task $task2: $(jn_task_state "$task2"); $(explain))"
assert_eq "$(q "select count(*) from spawn_commands where session_id = '$session' and principal not in ('spawn-dispatch', 'bb-harness')")" \
    0 "(2) commands to the worker from anyone but the dispatcher"
assert_eq "$(q "select count(*) from spawn_commands where session_id = '$session' and principal = 'bb-harness'")" \
    1 "(2) the harness's commands to the worker (its start)"

wait_for 30 turn_ended_after_busy || harness "the busy turn of task $task2 never ended"
echo "j04: [011 premise] a screen reading after the WAITING judgement that followed the second turn's end; [011 (2)] the second report collected within 30 s"
settle_after_waiting two.txt
wait_for 30 is_state "$task2" reported || fail "(2) second report not collected within 30 s ($(explain))"

echo "j04: [011 (1)] after the second task, the latest judgement covers the latest fact within 15 s"
idle_window_starts() {
    covered WAITING || return 1
    facts_before=$(latest_fact) seen_before=$(observations)
    covered WAITING && [ "$(latest_fact)" = "$facts_before" ] && [ "$(observations)" = "$seen_before" ]
}
wait_for 15 idle_window_starts || fail "(1) after second task, latest judgement does not cover latest fact ($(explain))"
echo "j04: [011 (3)] no new observation in 20 s without a new fact; [011 (1)] a later fact is covered within 10 s"
sleep 20
if [ "$(latest_fact)" = "$facts_before" ]; then
    assert_eq "$(observations)" "$seen_before" "(3) observations written in 20 s without a new fact"
else
    wait_for 10 covered WAITING || fail "(1) a later fact is not covered ($(explain))"
fi

echo "j04: an unchanged judgement covers the facts after it; the idle worker got its next task unaided; no churn"
exit 0
