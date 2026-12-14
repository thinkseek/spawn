#!/bin/sh
# Journey j08, stuck: folds 019 (1)-(5) (spent delivery re-issued once,
# escalated when re-issue spent, retried once after deploy) and 006 (1)-(4)
# (failed model-switch Stop retried under new keys, <=5 stops, escalated, task stays assigned).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=j08
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"
jn_init_herdr_world j08 bb_j08_stuck j08 psql git jq od bash sed grep python3
SPENT_WITHIN=${BB_019_SPENT_WITHIN:-160}
case "$SPENT_WITHIN" in '' | *[!0-9]*) harness "BB_019_SPENT_WITHIN must be numeric" ;; esac
s006_pid=""
cleanup() {
    bb_scenario_kill_pid "$s006_pid"
    bb_scenario_kill_pid "$loop_pid"
    herdr_cleanup
    bb_scenario_database_drop
    bb_scenario_remove_work_writable
}
finish() {
    bb_finish_begin
    if [ "$rc" -ne 0 ]; then
        jn_dump_tail "j08: loop.log" "$WORK/loop.log" 15
        jn_dump_supervisor_digests "j08: supervisor digests"
    fi
    cleanup
    jn_finish_exit "$rc" j08
}
trap finish EXIT
trap 'exit 130' INT TERM

bb_scenario_database_create
repo=$WORK/repo.git
source=$WORK/source.git
jn_seed_bares "$WORK/seed" "$repo" "$source"
base=$(jn_git_rev "$source" main)

jn_write_engine "$WORK/claude" <<'ENGINE'
printf 'Welcome to Claude Code\n\n❯ '
pending=0
work=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in *"BB:WORK "*) [ -n "$work" ] || work=${typed#*BB:WORK } ;; esac
  elif [ "$pending" = 1 ]; then
    if [ -n "$work" ]; then
      # shellcheck disable=SC2086
      set -- $work
      printf 'done\n' >"$1"
      write_report "$1"
      printf 'wrote %s %s\n' "$(date +%s)" "$1" >>"$BB_WORK/engine.log"
      work=
    fi
    turn_ends idle
    pending=0
  fi
done
ENGINE

herdr_use_fault_proxy "$WORK" \
    --refuse-kill-file "$WORK/refuse-kill" \
    --refuse-stage-agent "$WORK/broken-1:agent_resident_frail1" \
    --refuse-stage-agent "$WORK/broken-2:agent_resident_frail2"
: >"$WORK/refuse-kill"

jn_clear_env
jn_export_loop_env "$repo" "$WORK/claude" 1
RETRY_SECS=1
REISSUE_AFTER=5
SPAWN_DELIVERY_RETRY_SECS=$RETRY_SECS
SPAWN_REISSUE_AFTER_SECS=$REISSUE_AFTER
SPAWN_DELIVERY_NOT_READY_MS=100
export SPAWN_DELIVERY_RETRY_SECS SPAWN_REISSUE_AFTER_SECS SPAWN_DELIVERY_NOT_READY_MS
: >"$WORK/engine.log"
bb_scenario_init_db

pings=0
next_ping=0
PING_PART=019
ping_supervisor() { jn_ping_supervisor "$PING_PART"; }

mission=$(jn_mission_add "019 re-issue" --source "$source")
for name in frail1 frail2; do
    jn_resident_add "$name" "Owns the 019 $name concern." --start
done

session=session_resident_core
agent=agent_resident_core
mission006=$(jn_mission_add "006 model switch")
jn_resident_add core "Owns the 006 concern."
task=$(jn_task_assign "$mission006" resident core "work for the cheap profile" --model cheap)
jn_submit_ok bb-harness "$agent" "$session" bb-start-core '{"type":"start","engine":"claude","prompt":""}'

start_loop

# --- Part 006 (parallel subshell): failed switch Stop --------------------------

part_006() {
    WORK=$WORK/cap-006
    mkdir -p "$WORK"
    PING_PART=006
    pings=0
    next_ping=0
    asserted=""
    harness() { echo "j08: [006] harness: $*" >&2; exit 2; }
    p006_finish() { bb_finish_begin; jn_finish_exit "$rc" "j08: [006]"; }
    trap p006_finish EXIT
    trap 'exit 130' INT TERM

    stop_q() { q "select $1 from spawn_commands where session_id = '$session' and action ->> 'type' = 'stop' $2"; }
    stops() { stop_q "count(*)" "and principal = 'spawn-dispatch'"; }
    stop_keys() { stop_q "count(distinct idempotency_key)" "and principal = 'spawn-dispatch'"; }
    stops_succeeded() { stop_q "count(*)" "and succeeded"; }
    stop_finished() { [ "$(stop_q "count(*)" "and state in ('finished', 'failed')")" -ge 1 ]; }
    age_failed_stops() {
        sql "update spawn_commands set created_at_ms = created_at_ms - 7200000, finished_at_ms = finished_at_ms - 7200000
              where session_id = '$session' and action ->> 'type' = 'stop'
                and state in ('finished', 'failed') and not succeeded
                and finished_at_ms > (extract(epoch from clock_timestamp()) * 1000)::bigint - 3600000" >/dev/null
    }
    escalated006() {
        q "select count(*) from spawn_commands c
            where c.session_id = 'session_supervisor' and c.principal = 'spawn-dispatch'
              and c.action ->> 'type' = 'input' and position('task #$task' in c.action ->> 'text') > 0
              and exists (select 1 from jsonb_array_elements_text(
                              case when jsonb_typeof(c.action -> 'tags') = 'array' then c.action -> 'tags' else '[]'::jsonb end) tag
                           where tag like '$session %' and tag <> '$session approved-core')"
    }

    echo "j08: [006 (1)] failed switch Stop"
    has_stop() { [ "$(stops)" -ge 1 ]; }
    if ! jn_wait_for 120 0.25 has_stop; then
        jn_session_waiting "$session" || harness "resident never waiting"
        fail "no Stop within 120 s"
    fi
    [ "$(q "select coalesce(kind -> 'detail' ->> 'model', 'default') from spawn_events
            where session_id = '$session' and event_name = 'execution.started'
            order by session_seq desc limit 1")" = default ] || harness "resident not on default profile"
    jn_wait_for 90 0.25 jn_session_waiting session_supervisor || harness "supervisor never waiting"
    jn_wait_for 60 0.25 stop_finished || harness "first Stop did not finish"
    [ "$(stops_succeeded)" -eq 0 ] || harness "Stop unexpectedly succeeded"
    [ "$(stop_q "count(*)" "and principal = 'spawn-dispatch' and state in ('finished', 'failed') and not succeeded")" -ge 1 ] ||
        harness "first Stop did not fail"

    echo "j08: [006 (1)-(3)] retries under new keys, <=5, escalated"
    deadline=$(($(now) + 240))
    next_ping=$(($(now) + 8))
    while [ "$(escalated006)" -eq 0 ]; do
        [ "$(stops_succeeded)" -eq 0 ] || harness "Stop unexpectedly succeeded"
        if [ "$(now)" -ge "$deadline" ]; then
            [ "$(stop_keys)" -ge 2 ] || fail "(1) failed Stop never retried ($(stops) Stops)"
            fail "(3) no escalation within 240 s ($(stops) Stops, $(stop_keys) keys)"
        fi
        [ "$(stops)" -le 5 ] || fail "(2) >5 Stops without escalation ($(stops))"
        age_failed_stops
        ping_supervisor
        sleep 0.5
    done
    [ "$(stop_keys)" -ge 2 ] || fail "(1) escalated without retry under new key"
    [ "$(stop_keys)" -eq "$(stops)" ] || fail "(1) reused Stop key"

    echo "j08: [006 (2)(4)] settled and task stays assigned"
    settled=$(stops)
    [ "$settled" -le 5 ] || fail "(2) $settled Stops (>5)"
    end=$(($(now) + 6))
    while [ "$(now)" -lt "$end" ]; do
        age_failed_stops
        sleep 0.5
    done
    assert_eq "$(stops)" "$settled" "(2) Stops after escalation"
    assert_eq "$(jn_task_state "$task")" assigned "(4) task state"
    assert_eq "$(jn_ctrl_count "$task" task.delivered)" 0 "(4) task.delivered count"
    exit 0
}

( part_006 ) &
s006_pid=$!

# --- Part 019 (foreground): delivery that never typed --------------------------

wait_until() {
    lim=$1
    shift
    deadline=$(($(now) + lim))
    until "$@"; do
        [ "$(now)" -lt "$deadline" ] || return 1
        ping_supervisor
        sleep 0.5
    done
}
attempts_of() {
    q "select $2 from spawn_commands where idempotency_key = 'deliver-$1-0' or idempotency_key like 'deliver-$1-0-retry-%'"
}
spent_state() {
    line=$(attempts_of "$1" "count(*) || ' ' ||
        count(*) filter (where succeeded) || ' ' ||
        count(*) filter (where state not in ('finished', 'failed', 'cancelled')) || ' ' ||
        count(*) filter (where error like '%does not accept input%') || ' ' ||
        count(*) filter (where error like '%may have been typed%')")
    # shellcheck disable=SC2086
    set -- $line
    free=$(($4 < 10 ? $4 : 10))
    if [ "$2" -eq 0 ] && [ "$3" -eq 0 ] && [ "$5" -eq 0 ] && [ $(($1 - free)) -gt 3 ]; then
        echo spent
    else
        echo "total=$1 ok=$2 open=$3 refusals=$4 typed=$5"
    fi
}
is_spent() { [ "$(spent_state "$1")" = spent ]; }
reissue_of() {
    q "select coalesce(string_agg(kind -> 'detail' -> 'record' ->> 'id', ' '), '') from spawn_events
        where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
          and kind -> 'detail' -> 'record' ->> 'reissue_of' = '$1'"
}
reissued() { [ -n "$(reissue_of "$1")" ]; }
escalated() { [ "$(jn_digest_count "$1")" -ge 1 ]; }
delivered() {
    case "$(jn_task_state "$1")" in delivered | reported | accepted) return 0 ;; esac
    return 1
}

for name in frail1 frail2; do
    wait_until 120 jn_session_waiting "session_resident_$name" || harness "resident $name never waiting"
done
wait_until 90 jn_session_waiting session_supervisor || harness "supervisor never waiting"

: >"$WORK/broken-1"
: >"$WORK/broken-2"
t1=$(jn_task_assign "$mission" resident frail1 "Write f1. BB:FRAIL1 BB:WORK f1.txt")
t3=$(jn_task_assign "$mission" resident frail2 "Write f2. BB:FRAIL2 BB:WORK f2.txt")

echo "j08: [019 (1)] spent delivery"
wait_until "$SPENT_WITHIN" is_spent "$t1" || fail "(1) #$t1 not spent within $SPENT_WITHIN s: $(spent_state "$t1")"
t1_spent=$(attempts_of "$t1" "max(finished_at_ms)")
t1_attempts=$(attempts_of "$t1" "count(*)")

echo "j08: [019 (2)] re-issue once"
deadline=$((t1_spent / 1000 + REISSUE_AFTER + 20))
until reissued "$t1"; do
    if [ "$(now)" -ge "$deadline" ]; then
        escalated "session_resident_frail1 deliver-$t1-0" && fail "(2) #$t1 escalated instead of re-issued"
        fail "(2) #$t1 not re-issued within $((REISSUE_AFTER + 20)) s"
    fi
    ping_supervisor
    sleep 0.5
done
t2=$(reissue_of "$t1")
rm -f "$WORK/broken-1"
case "$t2" in *" "*) fail "(2) #$t1 re-issued multiple times: $t2" ;; esac
cancelled=$(jn_ctrl_event_id max task.cancelled "$t1")
[ "$cancelled" -gt 0 ] || fail "(2) #$t1 missing task.cancelled"
assert_eq "$(jn_task_state "$t1")" cancelled "(2) #$t1 state"
jn_expect_fields "$cancelled" "(2) task.cancelled" by=spawn-dispatch reissued_as="$t2"
assert_eq "$(q "select jsonb_array_length(kind -> 'detail' -> 'record' -> 'attempts') from spawn_events where id = $cancelled")" \
    "$t1_attempts" "(2) attempts length"
assert_eq "$(q "select count(*) from spawn_events, jsonb_array_elements(kind -> 'detail' -> 'record' -> 'attempts') a
                 where id = $cancelled and a ->> 'key' like 'deliver-$t1-0%'")" "$t1_attempts" "(2) attempts keys"
reissue_at=$(jn_rec_ms "$cancelled")
[ $((reissue_at - t1_spent)) -ge $((REISSUE_AFTER * 1000 - 500)) ] || fail "(2) #$t1 re-issued before $REISSUE_AFTER s"
assigned=$(jn_ctrl_event_id max task.assigned "$t2")
t1_assigned=$(jn_ctrl_event_id max task.assigned "$t1")
for field in mission_id kind agent_id session_id brief model; do
    assert_eq "$(jn_control_field "$assigned" "$field")" "$(jn_control_field "$t1_assigned" "$field")" "(2) reissue $field"
done
assert_eq "$(jn_digest_count "session_resident_frail1 deliver-$t1-0")" 0 "(2) no escalation of #$t1"

echo "j08: [019 (3)] re-issue delivered"
wait_until 60 delivered "$t2" || fail "(3) #$t2 not delivered: $(spent_state "$t2")"
assert_eq "$(reissue_of "$t1")" "$t2" "(3) re-issues of #$t1"
assert_eq "$(jn_digest_count "session_resident_frail1 deliver-$t2-0")" 0 "(3) no escalation of #$t2"

echo "j08: [019 (4)] spent re-issue escalated"
wait_until $((SPENT_WITHIN + REISSUE_AFTER + 20)) reissued "$t3" || fail "(4) #$t3 not re-issued: $(spent_state "$t3")"
t4=$(reissue_of "$t3")
case "$t4" in *" "*) fail "(4) #$t3 re-issued multiple times: $t4" ;; esac
wait_until "$SPENT_WITHIN" is_spent "$t4" || fail "(4) #$t4 not spent: $(spent_state "$t4")"
t4_tag="session_resident_frail2 deliver-$t4-0"
wait_until 60 escalated "$t4_tag" || fail "(4) #$t4 not escalated"
line=$(jn_digest_text "$t4_tag" | grep -F "task #$t4" | head -n 1)
jn_expect_contains_all "$line" "(4) escalation" "task #$t4" "#$t3"
assert_eq "$(jn_digest_count "session_resident_frail2 deliver-$t3-0")" 0 "(4) no escalation of #$t3"
sleep "$((REISSUE_AFTER + 2)).5"
assert_eq "$(reissue_of "$t4")" "" "(4) no second re-issue"

echo "j08: [019 (5)] deploy retry"
rm -f "$WORK/broken-2"
git -C "$WORK/seed" commit -q --allow-empty -m "deploy: host fixed"
git -C "$WORK/seed" push -q "$source" main:main
moved_to=$(jn_git_rev "$source" main)
before_moved=$(jn_last_event)
capture "$SPAWN_BIN" mission moved --source "$source" --from "$base" --to "$moved_to"
[ "$status" -eq 0 ] || fail "(5) mission moved exited $status: $(err)"
moved=$(q "select coalesce(min(id), 0) from spawn_events where session_id = 'session_control'
            and id > $before_moved and kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'")
[ "$moved" -gt 0 ] || fail "(5) no source.moved recorded"
moved_ms=$(jn_rec_ms "$moved")
wait_until 60 delivered "$t4" || fail "(5) #$t4 not delivered after deploy"
after=$(q "select string_agg(idempotency_key || ':' || coalesce(succeeded::text, 'open'), ' ' order by id)
            from spawn_commands where idempotency_key like 'deliver-$t4-0%' and created_at_ms >= $moved_ms")
assert_eq "$after" "deliver-$t4-0-moved-$moved:true" "(5) deploy attempt"

jn_wait_subshell "$s006_pid" "j08: [006]"
s006_pid=""
echo "j08: passed"
exit 0
