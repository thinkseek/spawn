#!/bin/sh
# Journey j06, recover (a): folds 028 (1)-(5), (10) (crash, exit, context,
# model 529, auth 401, branch integrity) and 003 (a),(b),(e) (20 MiB remount,
# 1 MiB in-place edit, fork from first checkpoint).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=j06
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"
jn_rec_init j06 bb_j06_recover watch_pid openssl dd

MIB=1048576
keystream() {
    head -c "$2" /dev/zero | openssl enc -aes-256-ctr -nosalt -K "$1" -iv 00000000000000000000000000000000
}
keystream "$(printf '%064d' 3)" $((20 * MIB)) >"$WORK/big.v1"
keystream "$(printf '%064d' 7)" "$MIB" >"$WORK/patch"
cp "$WORK/big.v1" "$WORK/big.v2"
dd if="$WORK/patch" of="$WORK/big.v2" bs="$MIB" seek=7 conv=notrunc 2>/dev/null
[ "$(wc -c <"$WORK/big.v1" | tr -d ' ')" -eq $((20 * MIB)) ] || harness "openssl did not produce 20 MiB"
sha_v1=$(sha256sum "$WORK/big.v1" | cut -d' ' -f1)
sha_v2=$(sha256sum "$WORK/big.v2" | cut -d' ' -f1)
[ "$sha_v1" != "$sha_v2" ] || harness "the edit changed nothing"

python3 -I "$WORK/relay.py" "$WORK" >"$WORK/relay.out" 2>&1 &
relay_pid=$!
jn_wait_for 10 0.1 test -s "$WORK/relay.port" || harness "the fake relay did not start: $(cat "$WORK/relay.out")"
relay_port=$(cat "$WORK/relay.port")
token_old="bb-token-1-$run" token_new="bb-token-2-$run"
jn_recover_credentials "$token_old" "$(($(date +%s) * 1000 + 3600000))"

jn_recover_export_env "$server_url/$SPAWN_DB_NAME" "$relay_port"
: >"$WORK/engine.log"
bb_scenario_init_db

# --- the agents ----------------------------------------------------------------

mission=$(jn_mission_add "028 recovery")
big_mission=$(jn_mission_add "028 recovery, 003's large file" --source "$repo")
labels="crash exit context model auth keeper"
jn_rec_assign_labels "$mission" "$labels" "$big_mission"
big_agent=$(jn_rec_get exit agent) big_session=$(jn_rec_get exit session)
printf '%s\n' "$big_agent" >"$WORK/big-agent"
big_workspace=$SPAWN_WORKSPACE_ROOT/$big_agent

: >"$WORK/mount.log"
(
    last=""
    while [ ! -f "$WORK/watch.stop" ]; do
        if [ -e "$big_workspace" ]; then st=present; else st=absent; fi
        if [ "$st" != "$last" ]; then printf '%s %s\n' "$(date +%s%3N)" "$st" >>"$WORK/mount.log"; last=$st; fi
        sleep 0.05
    done
) &
watch_pid=$!
unmounted_between() { awk -v f="$1" -v t="$2" '$2 == "absent" && $1 >= f && $1 <= t { n++ } END { exit n ? 0 : 1 }' "$WORK/mount.log"; }

jn_start_run_loop
jn_rec_wait_working "$labels"
grep -qx wrote "$WORK/engine.log" || harness "the engine did not write 003's files"
note "every agent works: $(for l in $labels; do printf '%s=%s ' "$l" "$(jn_rec_branch_lines "$(jn_rec_get "$l" agent)")"; done)"

# --- faults (1)-(5) at once ----------------------------------------------------

for label in $labels; do jn_rec_snapshot "$label"; done
t0=$(jn_now_ms)
kill -KILL "$(cat "$WORK/pid-$(jn_rec_get crash agent)")"
: >"$WORK/ctl/$(jn_rec_get exit agent).exit"
: >"$WORK/ctl/$(jn_rec_get keeper agent).exit"
printf 'too_long\n' >"$WORK/relay/$(jn_rec_get context agent)"
printf 'overloaded\n' >"$WORK/relay/$(jn_rec_get model agent)"
printf 'auth %s\n' "$token_new" >"$WORK/relay/$(jn_rec_get auth agent)"

model_cleared="" renewed=""
phase1() {
    while [ "$(jn_now_ms)" -lt "$1" ]; do
        if [ -z "$model_cleared" ] && [ "$(jn_now_ms)" -ge $((t0 + 10000)) ]; then
            printf 'ok\n' >"$WORK/relay/$(jn_rec_get model agent)"
            model_cleared=$(jn_now_ms)
        fi
        if [ -z "$renewed" ] && [ "$(jn_now_ms)" -ge $((t0 + 14000)) ]; then
            jn_recover_credentials "$token_new" "$(($(date +%s) * 1000 + 3600000))"
            renewed=$(jn_now_ms)
        fi
        sleep 0.5
    done
}
phase1 $((t0 + 15000))

check_resume() { # <check> <label> <cause> <jq evidence test> <what>
    n=$1 label=$2 cause=$3 test_expr=$4 what=$5
    agent=$(jn_rec_get "$label" agent) session=$(jn_rec_get "$label" session) exec=$(jn_rec_get "$label" exec)
    ended=$(jn_rec_ended_at "$session" "$exec")
    jn_rec_put "$label" ended "$ended"
    [ -n "$ended" ] || measured_fail "($n) $agent's execution $exec did not end after $what"
    if jn_rec_check_int "$n" "$exec" "$(jn_rec_get "$label" fault)" \
        ".cause == \"$cause\" and .path == \"resume\" and ((.evidence // {}) | $test_expr)" \
        "$agent $exec ended after $what ($(jn_rec_end_of "$session" "$exec")), no execution.interrupted ($cause): $(jn_rec_describe "$label" "$(jn_rec_get "$label" fault)" "$(jn_rec_get "$label" command)")" \
        "$agent's interruption after $what is not cause $cause, path resume, with its evidence"; then
        [ -n "$ended" ] && [ "$((rec_at - ended))" -le 5000 ] ||
            measured_fail "($n) $agent's interruption was recorded $(jn_secs $((rec_at - ${ended:-0}))) s after its end; within 5 s"
        jn_jq_is "$rec_json" "(.due_ms // 0) <= ($rec_at + 1000)" ||
            measured_fail "($n) $agent's first resume is not due at once: $rec_json"
        attempt=$(jn_rec_attempt_of "$rec_json")
        revival=$(jn_rec_revival_key "$session" "$exec" "$attempt")
        if [ -z "$revival" ]; then
            measured_fail "($n) no command recover-$exec-$attempt resumed $agent: $(jn_rec_describe "$label" "$(jn_rec_get "$label" fault)" "$(jn_rec_get "$label" command)")"
        else
            [ "$(printf '%s' "$revival" | cut -d'|' -f2)" = resume ] &&
                [ "$(($(printf '%s' "$revival" | cut -d'|' -f3) - rec_at))" -le 5000 ] ||
                measured_fail "($n) recover-$exec-$attempt is not a resume within 5 s of the record: $revival"
        fi
        jn_rec_check_worked "$n" "$label" "$ended" resume 20000
    fi
}

echo "j06: [028 (1)] crash: interrupted crashed (signal 9), resume by key, works again with every line"
check_resume 1 crash crashed '(.signal == 9 or .signal == "SIGKILL" or .signal == "KILL")' "its engine was killed (SIGKILL)"
note "(1) crash: $(jn_rec_describe crash "$t0" "$(jn_rec_get crash command)")"

phase1 $((t0 + 45000))

echo "j06: [028 (2)] exit: a worker and the resident, interrupted exited (exit_code 0), resumed with every line"
check_resume 2 exit exited '.exit_code == 0' "its engine exited 0 with its task unfinished"
note "(2) exit (worker): $(jn_rec_describe exit "$t0" "$(jn_rec_get exit command)")"
check_resume 2 keeper exited '.exit_code == 0' "its engine exited 0 with its task unfinished"
note "(2) exit (resident): $(jn_rec_describe keeper "$t0" "$(jn_rec_get keeper command)")"

echo "j06: [028 (3)] context: interrupted context_exhausted, handoff, a start, a new native session with every line"
label=context
agent=$(jn_rec_get $label agent) session=$(jn_rec_get $label session) exec=$(jn_rec_get $label exec)
failed_at=$(q "select min(recorded_at_ms) from spawn_events where session_id = '$session'
    and execution_id = '$exec' and event_name = 'turn.failed' and recorded_at_ms >= $t0")
if jn_rec_check_int 3 "$exec" "$(jn_rec_get $label fault)" \
    '.cause == "context_exhausted" and .path == "handoff" and (.evidence.text | test("Prompt is too long"))' \
    "$agent's model answered 'prompt is too long' (turn.failed at ${failed_at:-never}), no execution.interrupted: $(jn_rec_describe $label "$t0" "$(jn_rec_get $label command)")" \
    "$agent's interruption is not context_exhausted, path handoff, naming the text"; then
    attempt=$(jn_rec_attempt_of "$rec_json")
    revival=$(jn_rec_revival_key "$session" "$exec" "$attempt")
    [ "$(printf '%s' "$revival" | cut -d'|' -f2)" = start ] ||
        measured_fail "(3) no start recover-$exec-$attempt began a new native session for $agent (got [$revival])"
fi
jn_rec_check_worked 3 $label "${failed_at:-$t0}" new 30000
note "(3) context: $(jn_rec_describe $label "$t0" "$(jn_rec_get $label command)")"

echo "j06: [028 (4)] model: interrupted model_unavailable (529), wait, the backoff, at most 4 requests, cleared, the same native session"
label=model
agent=$(jn_rec_get $label agent) session=$(jn_rec_get $label session) exec=$(jn_rec_get $label exec)
records=$(jn_rec_records_of execution.interrupted "$exec" | awk -F'|' -v t="$(jn_rec_get $label fault)" '$1 >= t')
first=$(printf '%s\n' "$records" | sed -n 1p)
if [ -z "$first" ]; then
    measured_fail "(4) $agent's turn failed with 529 and no execution.interrupted names it: $(jn_rec_describe $label "$t0" "$(jn_rec_get $label command)")"
else
    json=${first#*|}
    jn_jq_is "$json" '.cause == "model_unavailable" and .path == "wait" and .evidence.status == 529' ||
        measured_fail "(4) $agent's interruption is not model_unavailable, path wait, status 529: $json"
    j=0
    while IFS='|' read -r at body; do
        [ -n "$at" ] && jn_jq_is "$body" '.cause == "model_unavailable"' || continue
        j=$((j + 1)) k=$(jn_rec_attempt_of "$body") due=$(printf '%s' "$body" | jq -r '.due_ms // 0')
        step=$((1 << (j - 1)))
        [ "$step" -le 4 ] || step=4
        turn=$(printf '%s' "$body" | jq -r '.evidence.event_id // empty')
        case "$turn" in
        '' | *[!0-9]*) turn_at="" ;;
        *) turn_at=$(sql "select recorded_at_ms from spawn_events where id = $turn and event_name = 'turn.failed'") ;;
        esac
        if [ -z "$turn_at" ]; then
            measured_fail "(4) $agent's retry $j names no turn.failed as its evidence: $body"
        else
            [ "$due" -ge $((turn_at + 2000 * step)) ] ||
                measured_fail "(4) $agent's retry $j is due $(jn_secs $((due - turn_at))) s after event $turn; backoff is $((2 * step)) s"
        fi
        sent=$(jn_rec_revival_key "$session" "$exec" "$k")
        [ -z "$sent" ] || [ "$(printf '%s' "$sent" | cut -d'|' -f3)" -ge $((due - 500)) ] ||
            measured_fail "(4) recover-$exec-$k was sent before it was due ($sent, due $due)"
    done <<EOF
$records
EOF
fi
during=$(jn_rec_relay_requests "$agent" "$t0" "$model_cleared")
[ "$during" -le 4 ] ||
    measured_fail "(4) $agent's engine asked the overloaded model $during times in its 10 s; a backoff from 2 s allows 4"
ok_at=$(awk -v a="$agent" -v t="$model_cleared" '$2 == a && $1 >= t && $4 == 200 { print $1; exit }' "$WORK/relay.log")
jn_rec_check_cleared 4 "$exec" "$model_cleared" "$model_cleared" 0 "$agent's model wait"
jn_rec_check_worked 4 $label "$model_cleared" resume 12000
[ -z "$(jn_rec_commands_after "$session" "$(jn_rec_get $label command)" | awk -F'|' '$4 == "start"')" ] ||
    measured_fail "(4) $agent was handed off to a new session for a model outage; a wait is not counted toward a handoff"
note "(4) model 529 for 10 s: $during requests, first answer ${ok_at:+$(jn_secs $((ok_at - model_cleared))) s after}; $(jn_rec_describe $label "$t0" "$(jn_rec_get $label command)")"

echo "j06: [028 (5)] auth: interrupted model_auth (401, the credentials file), wait, no early revival, cleared within 6 s, the same native session"
label=auth
agent=$(jn_rec_get $label agent) session=$(jn_rec_get $label session) exec=$(jn_rec_get $label exec)
if jn_rec_check_int 5 "$exec" "$(jn_rec_get $label fault)" \
    '.cause == "model_auth" and .path == "wait" and .evidence.status == 401 and (.evidence.credentials.path | test("credentials.json$"))' \
    "$agent's turn failed with 401 and no execution.interrupted names it: $(jn_rec_describe $label "$t0" "$(jn_rec_get $label command)")" \
    "$agent's interruption is not model_auth, path wait, status 401, naming the credentials file"; then
    before=$(jn_rec_commands_after "$session" "$(jn_rec_get $label command)" | awk -F'|' -v r="$renewed" '$5 < r')
    [ -z "$before" ] || measured_fail "(5) $agent was revived before its credentials changed: $before"
    [ "$(jn_rec_relay_requests "$agent" $((rec_at + 1)) "$renewed" 401)" -le 1 ] ||
        measured_fail "(5) $agent asked the model $(jn_rec_relay_requests "$agent" $((rec_at + 1)) "$renewed" 401) times with the expired login"
    jn_rec_check_cleared 5 "$exec" "$rec_at" "$renewed" 6000 "$agent's login wait"
fi
jn_rec_check_worked 5 $label "$renewed" resume 12000
note "(5) login expired, renewed after $(jn_secs $((renewed - t0))) s: $(jn_rec_describe $label "$t0" "$(jn_rec_get $label command)")"

# --- 003: large file across remounts, edit, and fork ---------------------------

until_ended() {
    jn_wait_for 180 0.25 sh -c "[ \"\$(psql -d \"$SPAWN_DB_NAME\" -tA -c \"select count(*) from agent_executions where session_id = '$1' and ended_at_ms is not null\")\" -ge \"$2\" ]" ||
        harness "execution $2 of $1 did not end within 180 s"
}
sha_in() { if [ -f "$1/data/big.bin" ]; then sha256sum "$1/data/big.bin" | cut -d' ' -f1; else echo missing; fi; }
head_commit() {
    git_dir=$(jn_rec_branch_git "$big_agent")
    [ "$git_dir" != none ] && git --git-dir="$git_dir" rev-parse --verify --quiet "refs/heads/$big_agent" || echo none
}
loop_from=$(jn_now_ms)

echo "j06: [003 (a)] the 20 MiB file and the text file are back, byte for byte, after the exit worker's recovery remounted it"
unmounted_between "$(jn_rec_get exit fault)" "$(jn_rec_get exit resumed)" || fail "the workspace is still mounted after the execution ended"
[ -d "$big_workspace" ] || fail "the resume mounted no workspace"
assert_eq "$(cat "$big_workspace/data/notes.txt" 2>/dev/null || echo missing)" "small text" "(a) the text file after the remount"
got=$(sha_in "$big_workspace")
[ "$got" != missing ] || fail "(a) data/big.bin is missing after the remount: the large file was lost at unmount"
assert_eq "$got" "$sha_v1" "(a) sha256 of data/big.bin after the remount"

echo "j06: [003 (b)] the text file is on the branch; a 1 MiB in-place edit, checkpointed at the engine's exit, survives the next remount"
git --git-dir="$(jn_rec_branch_git "$big_agent")" cat-file -e "refs/heads/$big_agent:data/notes.txt" 2>/dev/null || fail "(b) data/notes.txt is not on the branch"
commit1=$(head_commit)

edit_at=$(jn_now_ms) ended_before=$(jn_exec_ended "$big_session")
: >"$WORK/ctl/$big_agent.edit"
until_ended "$big_session" $((ended_before + 1))
grep -qx edited "$WORK/engine.log" 2>/dev/null || harness "the engine did not edit the file"
deadline=$(($(jn_now_ms) + 30000))
until [ -n "$(jn_rec_turn_after "$big_agent" "$edit_at")" ] || [ "$(jn_now_ms)" -ge "$deadline" ]; do sleep 0.5; done
remounted=$(jn_rec_turn_after "$big_agent" "$edit_at" | cut -d' ' -f1)
[ -n "$remounted" ] || fail "(b) second resume: the exit worker was not revived within 30 s of its exit after the edit"
unmounted_between "$edit_at" "$remounted" || fail "the workspace is still mounted after the second execution ended"
commit2=$(head_commit)
[ "$commit2" != "$commit1" ] &&
    [ "$(git --git-dir="$(jn_rec_branch_git "$big_agent")" show "$commit2:data/big.bin" 2>/dev/null | sha256sum | cut -d' ' -f1)" = "$sha_v2" ] ||
    fail "(b) the edit of the large file made no checkpoint commit"
assert_eq "$(sha_in "$big_workspace")" "$sha_v2" "(b) sha256 of the edited data/big.bin after the remount"

jn_submit_raw "$big_agent" "$big_session" k_stop '{"type":"stop"}'
jn_cmd_ok k_stop "stop" 90
until_ended "$big_session" $((ended_before + 2))
assert_eq "$(jn_exec_ended "$big_session")" 3 "three executions of the session ended"
[ ! -e "$big_workspace" ] || fail "the workspace is still mounted after the stop"

echo "j06: [003 (e)] a second agent started from the first checkpoint commit gets the original bytes"
jn_wait_for 60 0.5 git --git-dir="$repo" cat-file -e "$commit1^{commit}" ||
    harness "the first checkpoint $commit1 was not published to the scenario's repository within 60 s"
fork_agent=agent_fork fork_session=session_fork fork_workspace=$SPAWN_WORKSPACE_ROOT/agent_fork
jn_submit_raw "$fork_agent" "$fork_session" k_fork "{\"type\":\"start\",\"engine\":\"claude\",\"prompt\":\"\",\"from\":\"$commit1\"}"
jn_cmd_ok k_fork "start of a second agent from the first checkpoint" 90
assert_eq "$(git --git-dir="$repo" rev-parse --verify --quiet "refs/heads/$fork_agent" || echo none)" "$commit1" "(e) the fork's branch starts at the first checkpoint"
assert_eq "$(cat "$fork_workspace/data/notes.txt" 2>/dev/null || echo missing)" "small text" "(e) the text file in the fork"
assert_eq "$(sha_in "$fork_workspace")" "$sha_v1" "(e) sha256 of data/big.bin in a mount of the first checkpoint"
jn_submit_raw "$fork_agent" "$fork_session" k_fork_stop '{"type":"stop"}'
jn_cmd_ok k_fork_stop "stop of the fork" 90
[ "$(jn_rec_loop_exits_since "$loop_from")" -eq 0 ] ||
    fail "tick exited: the loop exited $(jn_rec_loop_exits_since "$loop_from") times: $(grep -v '^\s*$' "$WORK/loop.log" | tail -n 3)"
note "003: a 20 MiB file kept across Spawn's remounts, an edit and a fork"

sleep 3
echo "j06: [028 (10)] no work lost: every branch of this half holds work 1..n"
jn_rec_check_branches "$labels"

: >"$WORK/watch.stop"
note "every end recorded with its cause and path, every agent revived with its work (no line lost)"
exit 0
