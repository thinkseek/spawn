#!/bin/sh
# Black box: a task the closure rule cancels has a `task.cancelled` record
# (GitHub issue #4).
#
# A resident `core` holds an assigned task, a reported one and an accepted
# one; it is retired. A second mission holds an assigned and a reported
# ephemeral task; it is dropped. Checked, for each of the four tasks the
# closure rule cancels:
#   (1) its state is `cancelled`;
#   (2) `spawn task stages --id N` ends with the stage `cancelled`;
#   (3) the control stream holds exactly one `task.cancelled` record for it;
#   (4) the accepted task (which the rule lets go on) is not cancelled and has
#       no such record;
#   (5) rebuilding the tables from the log (`spawn_control_refold()`) and
#       migrating again (`spawn init-db`) change none of this: the record is
#       written once, by the writer, and replaying the log never adds one.
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# error exits 2, never 1.
#
# Fails with 1 at (2) where retiring a resident or dropping a mission only
# updates the tables. Runs inside the gate's sandbox (scripts/rsi/gate.sh):
# needs SPAWN_BIN and SPAWN_TEST_DATABASE_URL, creates and drops its own
# database, no tmux, no network.
#
# What a run reads of the tree under test, all of it (scripts/rsi/gate.sh
# "Results reused from the base"): SPAWN_BIN, run for init-db, mission
# add/close, resident propose/approve/retire, task assign/accept/stages and
# submit, none of which reads the working directory; everything else is the
# controller's scripts, psql and a scratch directory of its own.
# reads: binary
set -eu

asserted=""
BB_SCENARIO_ID=007
controller=$(cd "$(dirname "$0")/../.." && pwd)
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
bb_scenario_bootstrap 007 bb_007_cancelled psql jq od
database_made=""
cleanup() {
    bb_scenario_database_drop
    bb_scenario_remove_work
}
trap bb_default_finish EXIT
trap 'exit 130' INT TERM

bb_scenario_database_create

. "$controller/scripts/blackbox/assertions.sh"

bb_scenario_install_db_fail

for name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_SUPERVISOR CLAUDE_CONFIG_DIR; do
    unset "$name" 2>/dev/null || true
done
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
export SPAWN_DATABASE_URL

# init_db: `spawn init-db`. The test server is shared: another run's init-db
# can collide on cluster-wide objects ("tuple concurrently updated").
# init-db is idempotent.
init_db() {
    tries=0
    while :; do
        capture "$SPAWN_BIN" init-db
        [ "$status" -eq 0 ] && return 0
        tries=$((tries + 1))
        [ "$tries" -lt 5 ] || harness "init-db failed $tries times: $(err)"
        sleep 1
    done
}
init_db



# spawn <args...>: the CLI, which must succeed (setup only).
spawn_ok() {
    capture "$SPAWN_BIN" "$@"
    [ "$status" -eq 0 ] || harness "spawn $*: exit $status: $(err)"
}

# assign <mission> <kind> <worker>: a task; prints its id.
assign() {
    spawn_ok task assign --mission "$1" --kind "$2" --worker "$3" --brief "work of $3"
    task=$(jq -r .task "$WORK/out.txt")
    [ -n "$task" ] && [ "$task" != null ] || harness "task assign printed no id: $(out)"
    echo "$task"
}

# deliver_and_report <task>: the dispatcher's bookkeeping through its own SQL
# functions: delivered by a command into the task's session, then reported.
deliver_and_report() {
    session=$(q "select session_id from mission_tasks where id = $1")
    agent=$(q "select agent_id from mission_tasks where id = $1")
    spawn_ok submit --principal bb-harness --agent "$agent" --session "$session" \
        --key "bb-deliver-$1" --action '{"type":"input","text":"the task"}'
    command=$(q "select id from spawn_commands where idempotency_key = 'bb-deliver-$1'")
    [ "$(q "select spawn_task_delivered($1, $command)")" = t ] || harness "task $1 not delivered"
    [ "$(q "select spawn_task_reported($1, 'done')")" = t ] || harness "task $1 not reported"
}

state_of() { q "select state from mission_tasks where id = $1"; }
cancelled_records() {
    q "select count(*) from spawn_events
        where session_id = 'session_control' and event_name = 'control.recorded'
          and kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled'
          and kind -> 'detail' -> 'record' ->> 'id' = '$1'"
}
# last_stage <task>: sets $stage to the last stage `spawn task stages` shows.
last_stage() {
    capture "$SPAWN_BIN" task stages --id "$1"
    [ "$status" -eq 0 ] || fail "spawn task stages --id $1 exited $status: $(err)"
    stage=$(jq -r 'if type == "array" and length > 0 then .[-1].stage else "none" end' \
        "$WORK/out.txt") || fail "spawn task stages --id $1 printed no JSON array: $(out)"
}

# --- a retired resident and a dropped mission ---------------------------------

spawn_ok mission add --text "007 resident work"
resident_mission=$(jq -r .mission "$WORK/out.txt")
spawn_ok mission add --text "007 dropped mission"
dropped_mission=$(jq -r .mission "$WORK/out.txt")
spawn_ok resident propose --name core --charter "Owns the 007 concern."
spawn_ok resident approve --name core

resident_assigned=$(assign "$resident_mission" resident core)
resident_reported=$(assign "$resident_mission" resident core)
resident_accepted=$(assign "$resident_mission" resident core)
deliver_and_report "$resident_reported"
deliver_and_report "$resident_accepted"
spawn_ok task accept --id "$resident_accepted"

dropped_assigned=$(assign "$dropped_mission" ephemeral a)
dropped_reported=$(assign "$dropped_mission" ephemeral b)
deliver_and_report "$dropped_reported"

spawn_ok resident retire --name core
spawn_ok mission close --id "$dropped_mission" --state dropped

cancelled="$resident_assigned $resident_reported $dropped_assigned $dropped_reported"

# check <when>: every assertion, after <when>.
check() {
    for task in $cancelled; do
        assert_eq "$(state_of "$task")" cancelled "(1) task $task's state $1"
        last_stage "$task"
        assert_eq "$stage" cancelled "(2) the last stage of task $task $1"
        assert_eq "$(cancelled_records "$task")" 1 "(3) task.cancelled records of task $task $1"
    done
    assert_eq "$(state_of "$resident_accepted")" accepted \
        "(4) the accepted task $resident_accepted's state $1"
    assert_eq "$(cancelled_records "$resident_accepted")" 0 \
        "(4) task.cancelled records of the accepted task $resident_accepted $1"
    last_stage "$resident_accepted"
    assert_eq "$stage" reviewed \
        "(4) the last stage of the accepted task $resident_accepted $1"
}

check "after the retirement and the drop"

# --- replaying the log ----------------------------------------------------------

sql "select spawn_control_refold()" >/dev/null 2>"$WORK/err.txt" ||
    harness "spawn_control_refold() failed: $(err)"
check "(5) after the tables were rebuilt from the log"
init_db
check "(5) after init-db ran again"

echo "007: retirement and a drop recorded task.cancelled once for each cancelled task; replays add none"
exit 0
