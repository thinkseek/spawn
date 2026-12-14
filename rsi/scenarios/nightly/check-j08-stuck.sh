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
case "$SPENT_WITHIN" in '' | *[!0-9]*) harness "BB_019_SPENT_WITHIN is a number of seconds" ;; esac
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
        jn_dump_tail "j08: the loop's last lines" "$WORK/loop.log" 15
        if [ -n "$database_made" ]; then
            echo "j08: tasks / deliveries / stops:" >&2
            psql -d "$SPAWN_DB_NAME" -tA -c "select id, state, agent_id from mission_tasks order by id" >&2 2>/dev/null || true
            psql -d "$SPAWN_DB_NAME" -tA -c "select idempotency_key, coalesce(succeeded::text, 'open'),
                       left(coalesce(error, ''), 90) from spawn_commands
                  where idempotency_key like 'deliver-%' or (session_id = 'session_resident_core' and action ->> 'type' = 'stop')
                  order by id" >&2 2>/dev/null || true
            jn_dump_supervisor_digests "j08: supervisor digests"
        fi
    fi
    cleanup
    jn_finish_exit "$rc" j08
}
trap finish EXIT
trap 'exit 130' INT TERM

bb_scenario_database_create
repo=$WORK/repo.git source=$WORK/source.git
jn_seed_bares "$WORK/seed" "$repo" "$source"
base=$(git --git-dir="$source" rev-parse main)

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
    if [ -n "$work" ]; then
      set -- $work
      printf 'done\n' >"$1"
      write_report "$1"
      printf 'wrote %s %s\n' "$(date +%s)" "$1" >>"$BB_WORK/engine.log"
      work=
    fi
    line '"type":"system","subtype":"turn_duration","durationMs":1'
    printf '\nidle\n❯ '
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

session=session_resident_core agent=agent_resident_core
mission006=$(jn_mission_add "006 model switch")
jn_resident_add core "Owns the 006 concern."
task=$(jn_task_assign "$mission006" resident core "work for the cheap profile" --model cheap)
jn_submit_ok bb-harness "$agent" "$session" bb-start-core '{"type":"start","engine":"claude","prompt":""}'

start_loop

# --- Part 006 (parallel subshell): failed switch Stop --------------------------

part_006() {
    WORK=$WORK/cap-006
    mkdir -p "$WORK"
    PING_PART=006 pings=0 next_ping=0 asserted=""
    harness() { echo "j08: [006] harness: $*" >&2; exit 2; }
    p006_finish() { bb_finish_begin; jn_finish_exit "$rc" "j08: [006]"; }
    trap p006_finish EXIT
    trap 'exit 130' INT TERM

    wait_or_harness() {
        lim=$1 what=$2; shift 2
        jn_wait_for "$lim" 0.25 "$@" || harness "$what did not happen within $lim s"
    }
    stop_q() { q "select $1 from spawn_commands where session_id = '$session' and action ->> 'type' = 'stop' $2"; }
    stops() { stop_q "count(*)" "and principal = 'spawn-dispatch'"; }
    stop_keys() { stop_q "count(distinct idempotency_key)" "and principal = 'spawn-dispatch'"; }
    stops_succeeded() { stop_q "count(*)" "and succeeded"; }
    stop_finished() { [ "$(stop_q "count(*)" "and state in ('finished', 'failed')")" -ge 1 ]; }
    stops_failed() { stop_q "count(*)" "and principal = 'spawn-dispatch' and state in ('finished', 'failed') and not succeeded"; }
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

    echo "j08: [006 (1)] the switch Stop of a resident on the default profile, which fails"
    deadline=$(($(now) + 120))
    until [ "$(stops)" -ge 1 ]; do
        if [ "$(now)" -ge "$deadline" ]; then
            jn_session_waiting "$session" ||
                harness "the resident was never judged waiting (judged: $(q "select observation ->> 'state' from spawn_session_state where session_id = '$session'"))"
            fail "no Stop of the worker within 120 s of a cheap task for a worker on the default profile"
        fi
        sleep 0.25
    done
    [ "$(q "select coalesce(kind -> 'detail' ->> 'model', 'default') from spawn_events
            where session_id = '$session' and event_name = 'execution.started'
            order by session_seq desc limit 1")" = default ] ||
        harness "the resident does not run on the default profile"
    wait_or_harness 90 "the supervisor judged waiting at its prompt" jn_session_waiting session_supervisor
    wait_or_harness 60 "the first Stop finished" stop_finished
    [ "$(stops_succeeded)" -eq 0 ] || harness "a Stop succeeded although the terminal refuses to die"
    [ "$(stops_failed)" -ge 1 ] || harness "the first Stop did not fail"

    echo "j08: [006 (1)][006 (2)][006 (3)] retries under new keys, at most 5, then the escalation"
    deadline=$(($(now) + 240))
    next_ping=$(($(now) + 8))
    while [ "$(escalated006)" -eq 0 ]; do
        [ "$(stops_succeeded)" -eq 0 ] || harness "a Stop succeeded although the terminal refuses to die"
        if [ "$(now)" -ge "$deadline" ]; then
            [ "$(stop_keys)" -ge 2 ] || fail "(1) failed switch Stop never retried under a new key (Stops: $(stops), task: $(jn_task_state "$task"))"
            fail "(3) no digest escalated task #$task within 240 s ($(stops) Stops under $(stop_keys) keys, task: $(jn_task_state "$task"))"
        fi
        [ "$(stops)" -le 5 ] || fail "(2) more than 5 Stops for one task without an escalation ($(stops))"
        age_failed_stops
        ping_supervisor
        sleep 0.5
    done
    [ "$(stop_keys)" -ge 2 ] || fail "(1) escalated, but the failed switch Stop was never retried under a new key"
    [ "$(stop_keys)" -eq "$(stops)" ] || fail "(1) a Stop key was used twice"

    echo "j08: [006 (2)] no Stop after the escalation"
    settled=$(stops)
    [ "$settled" -le 5 ] || fail "(2) $settled Stops for one task (at most 5)"
    end=$(($(now) + 6))
    while [ "$(now)" -lt "$end" ]; do age_failed_stops; sleep 0.5; done
    assert_eq "$(stops)" "$settled" "(2) Stops of the worker after the escalation"
    echo "j08: [006 (4)] the task stays assigned, never delivered"
    assert_eq "$(jn_task_state "$task")" assigned "(4) the task's state"
    assert_eq "$(jn_ctrl_count "$task" task.delivered)" 0 "(4) task.delivered records of the task"

    echo "j08: [006] failed switch Stop retried under new keys ($settled Stops), escalated; task stayed assigned"
    exit 0
}

( part_006 ) &
s006_pid=$!

# --- Part 019 (foreground): delivery that never typed --------------------------

wait_until() {
    lim=$1; shift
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
    total=$1 ok=$2 open=$3 refusals=$4 typed=$5
    free=$((refusals < 10 ? refusals : 10))
    if [ "$ok" -eq 0 ] && [ "$open" -eq 0 ] && [ "$typed" -eq 0 ] && [ $((total - free)) -gt 3 ]; then
        echo spent
    else
        echo "attempts $total, succeeded $ok, open $open, refused as not ready $refusals, may have typed $typed"
    fi
}
is_spent() { [ "$(spent_state "$1")" = spent ]; }
spent_at() { attempts_of "$1" "max(finished_at_ms)"; }
control() {
    q "select coalesce(max(id), 0) from spawn_events
        where session_id = 'session_control' and event_name = 'control.recorded'
          and kind -> 'detail' -> 'record' ->> 'type' = '$1'
          and kind -> 'detail' -> 'record' ->> 'id' = '$2'"
}
rec() { q "select kind -> 'detail' -> 'record' $2 from spawn_events where id = $1"; }
reissue_of() {
    q "select coalesce(string_agg(kind -> 'detail' -> 'record' ->> 'id', ' '), '') from spawn_events
        where session_id = 'session_control'
          and kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
          and kind -> 'detail' -> 'record' ->> 'reissue_of' = '$1'"
}
reissued() { [ -n "$(reissue_of "$1")" ]; }
escalated() { [ "$(jn_digest_count "$1")" -ge 1 ]; }
delivered() { case "$(jn_task_state "$1")" in delivered | reported | accepted) return 0 ;; esac; return 1; }

for name in frail1 frail2; do
    wait_until 120 jn_session_waiting "session_resident_$name" || harness "resident $name was never judged waiting"
done
wait_until 90 jn_session_waiting session_supervisor || harness "the supervisor was never judged waiting"

: >"$WORK/broken-1"
: >"$WORK/broken-2"
t1=$(jn_task_assign "$mission" resident frail1 "Write f1. BB:FRAIL1 BB:WORK f1.txt")
t3=$(jn_task_assign "$mission" resident frail2 "Write f2. BB:FRAIL2 BB:WORK f2.txt")

echo "j08: [019 (1)] task #$t1's delivery, refused before typing, is spent within $SPENT_WITHIN s"
wait_until "$SPENT_WITHIN" is_spent "$t1" ||
    fail "(1) task #$t1's delivery was not spent within $SPENT_WITHIN s: $(spent_state "$t1")"
t1_spent=$(spent_at "$t1")
t1_attempts=$(attempts_of "$t1" "count(*)")

echo "j08: [019 (2)] re-issued, not escalated, no sooner than $((REISSUE_AFTER * 1000 - 500)) ms and within $((REISSUE_AFTER + 20)) s"
deadline=$((t1_spent / 1000 + REISSUE_AFTER + 20))
until reissued "$t1"; do
    if [ "$(now)" -ge "$deadline" ]; then
        if escalated "session_resident_frail1 deliver-$t1-0"; then
            fail "(2) task #$t1 was escalated ('$(jn_digest_text "session_resident_frail1 deliver-$t1-0" | grep -F "task #$t1" | head -n 1)'), not re-issued; state $(jn_task_state "$t1")"
        fi
        fail "(2) task #$t1 was not re-issued within $((REISSUE_AFTER + 20)) s; state $(jn_task_state "$t1")"
    fi
    ping_supervisor
    sleep 0.5
done
t2=$(reissue_of "$t1")
rm -f "$WORK/broken-1"
case "$t2" in *" "*) fail "(2) task #$t1 was re-issued more than once: tasks $t2" ;; esac
cancelled=$(control task.cancelled "$t1")
[ "$cancelled" -gt 0 ] || fail "(2) task #$t1 was re-issued as #$t2 but has no task.cancelled record"
assert_eq "$(jn_task_state "$t1")" cancelled "(2) task #$t1's state after its re-issue"
assert_eq "$(rec "$cancelled" "->> 'by'")" spawn-dispatch "(2) the task.cancelled record's by"
assert_eq "$(rec "$cancelled" "->> 'reissued_as'")" "$t2" "(2) the task.cancelled record's reissued_as"
assert_eq "$(rec "$cancelled" "-> 'attempts' ->> 0 is not null")" t "(2) the task.cancelled record names its attempts"
assert_eq "$(q "select jsonb_array_length(kind -> 'detail' -> 'record' -> 'attempts') from spawn_events where id = $cancelled")" \
    "$t1_attempts" "(2) the attempts named by the task.cancelled record"
assert_eq "$(q "select count(*) from spawn_events, jsonb_array_elements(kind -> 'detail' -> 'record' -> 'attempts') a
                 where id = $cancelled and a ->> 'key' like 'deliver-$t1-0%'")" "$t1_attempts" \
    "(2) the attempts of the task.cancelled record that name their key"
reissue_at=$(q "select recorded_at_ms from spawn_events where id = $cancelled")
[ $((reissue_at - t1_spent)) -ge $((REISSUE_AFTER * 1000 - 500)) ] ||
    fail "(2) task #$t1 re-issued $(((reissue_at - t1_spent) / 1000)) s after last attempt, before $REISSUE_AFTER s"
assigned=$(control task.assigned "$t2")
t1_assigned=$(control task.assigned "$t1")
for field in mission_id kind agent_id session_id brief model; do
    assert_eq "$(jn_control_field "$assigned" "$field")" "$(jn_control_field "$t1_assigned" "$field")" \
        "(2) the re-issue #$t2's $field against task #$t1's"
done
[ "$(jn_digest_count "session_resident_frail1 deliver-$t1-0")" -eq 0 ] ||
    fail "(2) task #$t1's spent delivery, re-issued, was escalated to the supervisor too"

echo "j08: [019 (3)] the re-issue #$t2, the host fixed, is delivered within 60 s, the only one, never escalated"
wait_until 60 delivered "$t2" || fail "(3) re-issue #$t2 not delivered within 60 s: $(spent_state "$t2")"
assert_eq "$(reissue_of "$t1")" "$t2" "(3) the re-issues of task #$t1"
[ "$(jn_digest_count "session_resident_frail1 deliver-$t2-0")" -eq 0 ] || fail "(3) re-issue #$t2's delivery was escalated"

echo "j08: [019 (4)] task #$t3 re-issued, the re-issue spent, then escalated naming both; never re-issued again"
wait_until $((SPENT_WITHIN + REISSUE_AFTER + 20)) reissued "$t3" ||
    fail "(4) task #$t3 was not re-issued: $(spent_state "$t3")"
t4=$(reissue_of "$t3")
case "$t4" in *" "*) fail "(4) task #$t3 was re-issued more than once: tasks $t4" ;; esac
wait_until "$SPENT_WITHIN" is_spent "$t4" || fail "(4) re-issue #$t4 not spent within $SPENT_WITHIN s: $(spent_state "$t4")"
t4_tag="session_resident_frail2 deliver-$t4-0"
wait_until 60 escalated "$t4_tag" || fail "(4) re-issue #$t4 not escalated within 60 s (tag '$t4_tag')"
line=$(jn_digest_text "$t4_tag" | grep -F "task #$t4" | head -n 1)
assert_contains "$line" "task #$t4" "(4) the escalation of the spent re-issue"
assert_contains "$line" "#$t3" "(4) the escalation of the spent re-issue (the task it re-issued)"
[ "$(jn_digest_count "session_resident_frail2 deliver-$t3-0")" -eq 0 ] || fail "(4) task #$t3's spent delivery was escalated too"
sleep "$((REISSUE_AFTER + 2)).5"
assert_eq "$(reissue_of "$t4")" "" "(4) the re-issues of the spent re-issue #$t4"

echo "j08: [019 (5)] after a deploy (source.moved), exactly one more attempt of #$t4's delivery, which succeeds"
rm -f "$WORK/broken-2"
git -C "$WORK/seed" commit -q --allow-empty -m "deploy: the host is fixed"
git -C "$WORK/seed" push -q "$source" main:main
moved_to=$(git --git-dir="$source" rev-parse main)
before_moved=$(jn_last_event)
capture "$SPAWN_BIN" mission moved --source "$source" --from "$base" --to "$moved_to"
[ "$status" -eq 0 ] || fail "(5) spawn mission moved exited $status: $(err)"
moved=$(q "select coalesce(min(id), 0) from spawn_events where session_id = 'session_control' and id > $before_moved and kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'")
[ "$moved" -gt 0 ] || fail "(5) spawn mission moved recorded no source.moved ($(out | tr -d '\n ' | head -c 120))"
moved_ms=$(q "select recorded_at_ms from spawn_events where id = $moved")
wait_until 60 delivered "$t4" ||
    fail "(5) spent re-issue #$t4 not delivered within 60 s of deploy ($(q "select count(*) from spawn_commands where idempotency_key like 'deliver-$t4-0%' and created_at_ms >= $moved_ms") attempts)"
after=$(q "select string_agg(idempotency_key || ':' || coalesce(succeeded::text, 'open'), ' ' order by id)
            from spawn_commands where idempotency_key like 'deliver-$t4-0%' and created_at_ms >= $moved_ms")
assert_eq "$after" "deliver-$t4-0-moved-$moved:true" "(5) the attempts of #$t4's delivery after the deploy"

jn_wait_subshell "$s006_pid" "j08: [006]"
s006_pid=""

echo "j08: spent delivery re-issued once, spent re-issue escalated and retried after deploy; failed switch Stop retried and escalated"
exit 0
