#!/bin/sh
# Journey j05, operator: CLI contract (bb010, 001), spawn run (bb060),
# submit (bb020), mission configure (027), task stages (007 (2)), command
# gateway & grants (bb080), tick & workspace (bb030), serve & HTTP API (bb100),
# and /api/scorecard parity (017 (4)). Four isolated DBs, one Herdr session.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
bb_scenario_bootstrap j05 bb_j05 --no-runtime-dir psql git jq od curl sed grep cmp diff timeout
J=$WORK
bb_herdr_setup bb-j05 "$J"

databases=""
serve_pid=""
guarded_pid=""
part=""
finish() {
    rc=$?
    trap - EXIT
    set +e
    if [ "$rc" -ne 0 ] && [ "$rc" -ne 130 ]; then
        echo "j05: failed in part $part" >&2
        if [ "$part" = 027 ] && [ -n "${SPAWN_DB_NAME-}" ]; then
            echo "j05: the mission's configuration records:" >&2
            psql -d "$SPAWN_DB_NAME" -tA -c "select kind -> 'detail' -> 'record' from spawn_events
                where kind -> 'detail' -> 'record' ->> 'type' = 'mission.configured' order by id" >&2 2>/dev/null || true
        fi
        if [ "$part" = 017 ] && [ -s "${WORK-}/card.json" ]; then
            echo "j05: the scorecard's answer (first 60 lines):" >&2
            head -n 60 "$WORK/card.json" >&2
        fi
    fi
    bb_scenario_kill_pid "$serve_pid"
    bb_scenario_kill_pid "$guarded_pid"
    bb_stop_herdr
    for db in $databases; do
        sh "$controller/scripts/blackbox/scenario-db.sh" drop "$db" >/dev/null 2>&1 || true
    done
    bb_rm_tree "$J"
    if [ "$rc" -eq 0 ]; then exit 0; fi
    if [ "$rc" -eq 1 ] && [ -n "$asserted" ]; then exit 1; fi
    [ "$rc" -eq 2 ] || [ "$rc" -eq 130 ] || echo "j05: harness: unexpected exit $rc" >&2
    [ "$rc" -eq 130 ] && exit 130
    exit 2
}
trap finish EXIT
trap 'exit 130' INT TERM

sh "$controller/scripts/blackbox/scenario-db.sh" sweep "bb_j05" >/dev/null 2>&1 || true
# shellcheck source=scripts/blackbox/assertions.sh
. "$controller/scripts/blackbox/assertions.sh"

terminal() {
    bb_hc ls --json --label "spawn_owner=$SPAWN_HERDR_SESSION" 2>/dev/null |
        jq -r '[.terminals[]? | select(.state == "live") | .address][0] // empty'
}
pane() {
    t=$(terminal)
    [ -n "$t" ] || return 1
    bb_hc read --lines 80 "$t"
}
fail() {
    bb_scenario_assert_database "$@"
    asserted=1
    echo "blackbox: [$part] $*" >&2
    exit 1
}

bb_clear_spawn_env
bb_scenario_git_config
repo=$J/repo.git
bb_git_bare_repo "$repo" "$J/seed" README.md base >/dev/null

cat >"$J/claude" <<'FAKE'
#!/bin/sh
printf 'Welcome to Claude Code\n\n❯ '
while IFS= read -r line; do
  printf '\n%s\n❯ ' "echo: $line"
done
FAKE
chmod 755 "$J/claude"

SPAWN_GIT_REPO=$repo
SPAWN_CLAUDE_PROGRAM=$J/claude
SPAWN_WORKER=worker-bb
export SPAWN_GIT_REPO SPAWN_CLAUDE_PROGRAM SPAWN_WORKER

database() {
    SPAWN_DB_NAME="bb_j05_$1_$run"
    psql -d postgres -tA -c "create database $SPAWN_DB_NAME" >/dev/null 2>&1 ||
        harness "cannot create the database $SPAWN_DB_NAME"
    databases="$databases $SPAWN_DB_NAME"
    SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
    WORK=$J/$1
    SPAWN_WORKSPACE_ROOT=$WORK/ws
    mkdir -p "$SPAWN_WORKSPACE_ROOT"
    export SPAWN_DB_NAME SPAWN_DATABASE_URL WORK SPAWN_WORKSPACE_ROOT
}
expect_fail() { # <label> <err_substr> <cmd...>
    ef_label=$1 ef_err=$2
    shift 2
    capture "$@"
    assert_eq "$status" 1 "$ef_label exit"
    assert_contains "$(err)" "$ef_err" "$ef_label message"
}
assert_counts() { # <cmds> <events> <label>
    assert_eq "$(scalar 'select count(*) from spawn_commands')" "$1" "$3 commands"
    assert_eq "$(scalar 'select count(*) from spawn_events')" "$2" "$3 events"
}
assert_empty_store() { assert_counts 0 0 "$1"; }
spawn_ok() { capture "$SPAWN_BIN" "$@"; [ "$status" -eq 0 ] || harness "spawn $*: exit $status: $(err)"; }
doctor_run() { # <label> <jq_expr> [env_args...]
    dr_label=$1 dr_jq=$2
    shift 2
    capture env -u SPAWN_CONFIG -u SPAWN_MODEL_RELAY -u SPAWN_JUDGE_URL -u SPAWN_MODEL_PREFLIGHT \
        -u SPAWN_DEFAULT_MODEL -u SPAWN_CHEAP_MODEL -u SPAWN_SMALL_MODEL -u SPAWN_JUDGE_MODEL \
        "$@" "$SPAWN_BIN" doctor --root "$WORK" --json
    assert_eq "$status" 0 "doctor --json $dr_label exit"
    out | jq -e --arg want "$WORK/.caches" "$dr_jq" >/dev/null || fail "doctor --json $dr_label payload invalid: [$(out)]"
}
assert_no_leak() {
    for leaked in "$@"; do
        ! printf '%s\n%s\n' "$(out)" "$(err)" | grep -qF "$leaked" || fail "doctor --json leaked synthetic credential marker $leaked"
    done
}
poll_http() { # <url> <out-file> -> sets code
    code="" i=0
    while [ "$i" -lt 50 ]; do
        i=$((i + 1))
        code=$(curl -s -o "$2" -w '%{http_code}' "$1" 2>/dev/null) || code=""
        [ -n "$code" ] && [ "$code" != 000 ] && break
        sleep 0.1
    done
}
check_http() { # <label> <want_code> <url> <out-file> [curl-args...]
    ch_label=$1 ch_want=$2 ch_url=$3 ch_out=$4
    shift 4
    code=$(curl -s -o "$ch_out" -w '%{http_code}' "$@" "$ch_url")
    assert_eq "$code" "$ch_want" "$ch_label"
}
gw_ok() { # <label> <agent> <session> <key> <action> [ret]
    go_label=$1; shift
    gw_ins "$@"
    assert_eq "$status" 0 "$go_label"
}
assert_cmds() { assert_eq "$(scalar 'select count(*) from spawn_commands')" "$1" "$2"; }
init_db_ok() { capture "$SPAWN_BIN" init-db; assert_eq "$status" 0 "init-db exit"; assert_contains "$(out)" "schema installed" "init-db output"; }

# === Database A: bb010, 001, bb060, bb020, 027, 007 (2) ===
database a

part=bb010
echo "j05: [bb010 cli contract] init-db is repeatable"
init_db_ok
capture "$SPAWN_BIN" init-db
assert_eq "$status" 0 "second init-db exit"

echo "j05: [bb010 cli contract] the usage, an unknown command, retired commands"
expect_fail "no subcommand" \
    "usage: spawn <init-db|submit|tick|loop|mission|task|resident|integrate|serve|fleet|tail|run|version>" \
    "$SPAWN_BIN"
expect_fail "unknown subcommand" "unknown command nonsense" "$SPAWN_BIN" nonsense
for gone in dispatch charter hook corpus judge; do
    expect_fail "$gone" "unknown command $gone" "$SPAWN_BIN" "$gone"
done

echo "j05: [001] spawn version"
capture "$SPAWN_BIN" version
assert_eq "$status" 0 "001: spawn version exit"
assert_eq "$(out | grep -c '^spawn ')" 1 "001: lines of spawn version starting with 'spawn '"

echo "j05: [bb010 cli contract] a missing or invalid flag fails before the store"
expect_fail "missing --action" "--action" "$SPAWN_BIN" submit --agent agent_x --session session_x
expect_fail "invalid action" "--action" "$SPAWN_BIN" submit --agent agent_x --session session_x --key k1 --action 'nope'

echo "j05: [bb010 cli contract] spawn say validates arguments before the store"
expect_fail "say missing args" "say expects <agent> and <message> (got 0 positional arguments)" "$SPAWN_BIN" say
expect_fail "say missing message" "say expects <agent> and <message> (got 1 positional arguments)" "$SPAWN_BIN" say agent_x
expect_fail "say blank message" "message must not be empty" "$SPAWN_BIN" say agent_x "   "
assert_cmds 0 "no command was written"

echo "j05: [bb010 cli contract] spawn status and spawn status --json"
expect_fail "status unknown flag" "unknown flag --bogus" "$SPAWN_BIN" status --bogus 1
capture "$SPAWN_BIN" status --json
assert_eq "$status" 0 "status --json exit"
out | jq -e '
    .schema_version == 1 and (.generated_at_ms | type == "number") and
    (.summary | type == "object" and .sessions_total == 0 and .sessions_live == 0 and
        .sessions_attention == 0 and .open_tasks == 0 and .open_alerts == 0) and
    (.sessions | type == "array" and length == 0) and
    (.tasks | type == "array" and length == 0) and (.alerts | type == "array" and length == 0)
' >/dev/null || fail "status --json payload did not match schema v1: [$(out)]"
capture "$SPAWN_BIN" status
assert_eq "$status" 0 "status table exit"
assert_contains "$(out)" "SPAWN STATUS" "status table header"
assert_empty_store "status"

echo "j05: [bb010 cli contract] spawn task commits/diff/land validate arguments before the store"
for sub in commits diff land; do
    expect_fail "task $sub missing id" "task <id> is required" "$SPAWN_BIN" task "$sub"
    expect_fail "task $sub unknown flag" "unknown flag --bogus" "$SPAWN_BIN" task "$sub" 1 --bogus
done
expect_fail "task land mutually exclusive flags" "use either --ff-only or --squash, not both" \
    "$SPAWN_BIN" task land 1 --ff-only --squash
assert_empty_store "task review validation"

echo "j05: [bb010 cli contract] spawn doctor --json reports model_endpoints without leaking credentials"
doctor_run "unconfigured" '
    (.ok | type == "boolean") and (.tools | type == "object") and
    (.model_endpoints | type == "object" and .preflight_mode == "warn" and
        (.model_relay | .env_var == "SPAWN_MODEL_RELAY" and .status == "not_configured" and .target == null) and
        (.judge | .env_var == "SPAWN_JUDGE_URL" and .status == "not_configured" and .target == null) and
        (.model_slots | has("default") and has("cheap") and has("small") and has("judge"))) and
    (.warnings | type == "array")'
doctor_run "unreachable redaction" '
    (.model_endpoints.model_relay | .status == "unreachable" and .target == "127.0.0.1:1" and (.remediation | type == "string")) and
    (.model_endpoints.judge | .status == "unreachable" and .target == "127.0.0.1:1" and (.remediation | type == "string"))' \
    SPAWN_MODEL_RELAY="http://u:RelayPass55@127.0.0.1:1?api_key=RelayTok66" \
    SPAWN_JUDGE_URL="http://j:JudgePass77@127.0.0.1:1?token=JudgeTok88"
assert_no_leak RelayPass55 RelayTok66 JudgePass77 JudgeTok88
assert_empty_store "doctor"

echo "j05: [bb010 cli contract] spawn doctor --json reports shared_build_caches (disabled, enabled read-only, invalid redacted)"
doctor_run "shared_build_caches disabled" '
    .shared_build_caches | type == "object" and .enabled == false and .status == "disabled" and
        .path == null and .exists == false and .writable == false and .error == null and
        (.managed_env_vars | type == "array" and length == 8 and
            index("ZIG_GLOBAL_CACHE_DIR") != null and index("GOCACHE") != null)' \
    -u SPAWN_SHARED_BUILD_CACHES -u SPAWN_SHARED_BUILD_CACHE_DIR
[ ! -e "$WORK/.caches" ] || fail "$WORK/.caches already existed before read-only doctor check"
doctor_run "shared_build_caches enabled" '
    .shared_build_caches | .enabled == true and .status == "ok" and .path == $want and
        .exists == false and .writable == true and .error == null and (.managed_env_vars | length == 8)' \
    -u SPAWN_SHARED_BUILD_CACHE_DIR SPAWN_SHARED_BUILD_CACHES=1
[ ! -e "$WORK/.caches" ] || fail "spawn doctor must stay read-only and never create $WORK/.caches"
doctor_run "shared_build_caches invalid" '
    (.shared_build_caches | .enabled == false and .status == "invalid" and .path == null and
        .exists == false and .writable == false and (.error | type == "string")) and
    (.warnings | map(select(contains("shared build caches configuration invalid"))) | length >= 1)' \
    -u SPAWN_SHARED_BUILD_CACHES \
    SPAWN_SHARED_BUILD_CACHE_DIR="http://user:CacheSecret99@127.0.0.1/cache?token=CacheTok00"
assert_no_leak CacheSecret99 CacheTok00
assert_empty_store "doctor shared_build_caches"

part=bb060
echo "j05: [bb060 the program is required]"
expect_fail "run without a program" "spawn: run needs a program after --" "$SPAWN_BIN" run
expect_fail "run with an empty --" "spawn: run needs a program after --" "$SPAWN_BIN" run --

echo "j05: [bb060 no exit file: the program still runs and its code is forwarded]"
capture env SPAWN_EXIT_FILE= "$SPAWN_BIN" run -- sh -c 'printf "engine-out\n"; exit 7'
assert_eq "$status" 7 "exit code without SPAWN_EXIT_FILE"
assert_eq "$(out)" "engine-out" "stdout forwarded without SPAWN_EXIT_FILE"
assert_eq "$(err)" "" "no error without SPAWN_EXIT_FILE"
capture "$SPAWN_BIN" init-db
assert_eq "$status" 0 "init-db exit"

echo "j05: [bb060 the full path: run, forward stdout, write the real exit code]"
exits=$WORK/exits
capture env SPAWN_ENGINE=claude SPAWN_AGENT_ID=agent_bb SPAWN_SESSION_ID=session_bb \
    SPAWN_EXECUTION_ID=exec_bb SPAWN_EXIT_FILE="$exits/exec_bb" \
    "$SPAWN_BIN" run -- sh -c 'printf "engine-said-hi\n"; exit 7'
assert_eq "$status" 7 "exit code with an exit file"
assert_eq "$(out)" "engine-said-hi" "stdout forwarded with an exit file"
assert_eq "$(err)" "" "no error on the exit-file path"
assert_file "$exits/exec_bb"
assert_eq "$(cat "$exits/exec_bb")" 7 "the exit file holds the exit code"
assert_no_file "$exits/exec_bb.partial"
assert_eq "$(scalar 'select count(*) from spawn_events')" 0 "the runner appends no event"

capture env SPAWN_EXIT_FILE="$exits/exec_bb" "$SPAWN_BIN" run -- sh -c 'exit 0'
assert_eq "$status" 0 "exit code of a clean run"
assert_eq "$(cat "$exits/exec_bb")" 0 "the exit file holds the new code"

echo "j05: [bb060 a program that cannot start writes no exit file]"
expect_fail "program cannot start" "spawn: start $WORK/no-such-program:" \
    env SPAWN_EXIT_FILE="$exits/exec_missing" "$SPAWN_BIN" run -- "$WORK/no-such-program"
assert_no_file "$exits/exec_missing"

echo "j05: [bb060 a program killed by a signal has no exit code]"
capture env SPAWN_EXIT_FILE="$exits/exec_signal" "$SPAWN_BIN" run -- sh -c 'kill -TERM $$'
assert_eq "$status" 1 "signal-killed program exits 1"
assert_file "$exits/exec_signal"
assert_eq "$(cat "$exits/exec_signal")" "" "a signal death leaves an empty exit file"

echo "j05: [bb060 the output goes to the pane only]"
capture env SPAWN_ENGINE=codex SPAWN_ENGINE_OUTPUT="$WORK/copy/out.jsonl" \
    SPAWN_EXIT_FILE="$exits/exec_lines" "$SPAWN_BIN" run -- sh -c 'printf "line-1\nline-2\n"; exit 5'
assert_eq "$status" 5 "exit code with an output copy asked for"
assert_eq "$(out)" "line-1
line-2" "every output line reaches the pane"
assert_eq "$(err)" "" "no error with an output copy asked for"
assert_no_file "$WORK/copy/out.jsonl"
assert_eq "$(cat "$exits/exec_lines")" 5 "the exit file holds the exit code"
assert_eq "$(scalar 'select count(*) from spawn_events')" 0 "no run appended an event"

part=bb020
echo "j05: [bb020 first submit]"
capture "$SPAWN_BIN" init-db
assert_eq "$status" 0 "init-db exit"
submit_id() {
    capture "$SPAWN_BIN" submit "$@"
    assert_eq "$status" 0 "submit exit"
    assert_contains "$(out)" "command=" "submit output names the command"
    sid=$(out | sed -n 's/^command=//p')
    case "$sid" in '' | *[!0-9]*) fail "submit printed no numeric command id: [$(out)]" ;; esac
}
submit_id --agent agent_001 --session session_001 --key key-1 \
    --action '{"type":"start","engine":"claude","prompt":"hello"}'
first=$sid
assert_counts 1 1 "first submit"
assert_eq "$(scalar "select state || '|' || principal || '|' || idempotency_key || '|' || agent_id || '|'
    || session_id || '|' || (action ->> 'type') || '|' || (action ->> 'prompt') from spawn_commands where id = $first")" \
    "pending|spawn|key-1|agent_001|session_001|start|hello" "first command fields"
assert_eq "$(scalar "select event_name || '|' || source || '|' || source_event_id || '|'
    || (kind -> 'detail' ->> 'command_id') || '|' || agent_id || '|' || session_id || '|' || session_seq from spawn_events")" \
    "command.accepted|gateway|cmd_${first}:accepted|${first}|agent_001|session_001|1" "first event fields"

echo "j05: [bb020 same (principal, key) is the same command]"
capture "$SPAWN_BIN" submit --agent agent_001 --session session_001 --key key-1 \
    --action '{"type":"start","engine":"claude","prompt":"hello"}'
assert_eq "$status" 0 "repeat submit exit"
assert_eq "$(out)" "command=$first" "repeat returns the same id"
assert_counts 1 1 "repeat submit"

echo "j05: [bb020 a different key is a different command]"
submit_id --agent agent_001 --session session_001 --key key-2 --action '{"type":"input","text":"go"}'
second=$sid
[ "$second" != "$first" ] || fail "new key returned the old id $first"
assert_counts 2 2 "new key"
assert_eq "$(scalar "select state || '|' || (action ->> 'type') from spawn_commands where id = $second")" "pending|input" "second command state/type"
assert_eq "$(scalar "select source_event_id || '|' || session_seq from spawn_events where source_event_id = 'cmd_${second}:accepted'")" \
    "cmd_${second}:accepted|2" "second event key/seq"

echo "j05: [bb020 --principal is recorded, and keys are scoped per principal]"
submit_id --principal alice --agent agent_002 --session session_002 --key key-1 --action '{"type":"stop"}'
third=$sid
[ "$third" != "$first" ] || fail "same key under another principal returned $first"
assert_eq "$(scalar "select principal from spawn_commands where id = $third")" "alice" "--principal is recorded"
assert_counts 3 3 "other principal"
assert_eq "$(scalar "select source_event_id from spawn_events where source_event_id = 'cmd_${third}:accepted'")" "cmd_${third}:accepted" "principal event source key"
capture "$SPAWN_BIN" submit --principal alice --agent agent_002 --session session_002 --key key-1 --action '{"type":"stop"}'
assert_eq "$status" 0 "principal repeat exit"
assert_eq "$(out)" "command=$third" "principal repeat returns the same id"
assert_cmds 3 "principal repeat leaves three rows"

echo "j05: [bb020 rejections write nothing]"
expect_fail "invalid agent id" "identifier must be" "$SPAWN_BIN" submit --agent bad --session session_001 --key key-3 --action '{"type":"stop"}'
expect_fail "empty principal" "label length 0" "$SPAWN_BIN" submit --principal '' --agent agent_001 --session session_001 --key key-4 --action '{"type":"stop"}'
expect_fail "invalid action" "--action is not a command action" "$SPAWN_BIN" submit --agent agent_001 --session session_001 --key key-5 --action '{"type":"nope"}'
expect_fail "missing action" "--action is required" "$SPAWN_BIN" submit --agent agent_001 --session session_001 --key key-6
assert_counts 3 3 "rejections"

part=027
gate=$WORK/gate
backlog=$WORK/backlog
mkdir -p "$gate" "$backlog"
printf '# nothing protected\n' >"$gate/protected"
gate=$(cd "$gate" && pwd)
backlog=$(cd "$backlog" && pwd)

row() {
    q "select jsonb_build_object('gate', gate, 'accept', accept, 'budget', budget, 'objectives', objectives)::text
         from mission_missions where id = $mission"
}
want() {
    q "select jsonb_build_object('gate', $1, 'accept', '$2', 'budget', $3::jsonb, 'objectives', $4::jsonb)::text"
}
configure() { capture "$SPAWN_BIN" mission configure --id "$mission" "$@"; }
check_cfg() {
    cc_tag=$1
    cc_want=$2
    shift 2
    configure "$@"
    [ "$status" -eq 0 ] || fail "$cc_tag \`configure $*\` exited $status: $(err | head -n 1)"
    [ "$(row)" = "$cc_want" ] || fail "$cc_tag \`configure $*\` left $(row), not $cc_want"
}
OBJ="'{\"backlog\": \"$backlog\", \"resident\": \"rsi\", \"workers\": 3}'"
OBJ2="'{\"backlog\": \"$backlog\", \"resident\": \"rsi\", \"workers\": 2}'"

capture "$SPAWN_BIN" mission add --text "027 configure" --source "$repo"
[ "$status" -eq 0 ] || harness "mission add failed: $(err)"
mission=$(jq -r .mission "$WORK/out.txt")
[ -n "$mission" ] && [ "$mission" != null ] || harness "mission add printed no id: $(out)"
configure --gate "$gate" --accept gate --minutes 45 --tool-calls 60 --backlog "$backlog" --resident rsi --workers 3
[ "$status" -eq 0 ] || harness "the first, full configure exited $status: $(err)"
full=$(want "'$gate'" gate "'{\"minutes\": 45, \"tool_calls\": 60}'" "$OBJ")
[ "$(row)" = "$full" ] || harness "the full configure stored $(row), not $full"

echo "j05: [027 (1)] one number"
expected=$(want "'$gate'" gate "'{\"minutes\": 45, \"tool_calls\": 200}'" "$OBJ")
check_cfg "(1)" "$expected" --tool-calls 200
printed=$(out)

echo "j05: [027 (2)] before and after"
side() {
    printf '%s' "$printed" | jq -c --arg s "$1" '.[$s] | {gate, accept, budget, objectives}' 2>/dev/null |
        while IFS= read -r json; do
            q "select '$(printf '%s' "$json" | sed "s/'/''/g")'::jsonb::text"
        done
}
[ "$(side before)" = "$full" ] || fail "(2) output before is [$(side before)], not $full"
[ "$(side after)" = "$expected" ] || fail "(2) output after is [$(side after)], not $expected"

echo "j05: [027 (3)] the record holds the whole result"
record=$(q "select (kind -> 'detail' -> 'record') - 'type' - 'id' from spawn_events
             where kind -> 'detail' -> 'record' ->> 'type' = 'mission.configured'
               and kind -> 'detail' -> 'record' ->> 'id' = '$mission' order by id desc limit 1")
recorded=$(q "select jsonb_build_object('gate', r -> 'gate', 'accept', r -> 'accept',
                                        'budget', r -> 'budget', 'objectives', r -> 'objectives')::text
                from (select '$(printf '%s' "$record" | sed "s/'/''/g")'::jsonb as r) x")
[ "$recorded" = "$expected" ] || fail "(3) mission.configured record holds $recorded, not $expected"

echo "j05: [027 (4)] one setting of a group"
check_cfg "(4)" "$(want "'$gate'" gate "'{\"minutes\": 45, \"tool_calls\": 200}'" "$OBJ2")" --workers 2
check_cfg "(4)" "$(want "'$gate'" gate "'{\"minutes\": 90, \"tool_calls\": 200}'" "$OBJ2")" --minutes 90

echo "j05: [027 (5)] clearing is explicit"
check_cfg "(5)" "$(want "'$gate'" gate null "$OBJ2")" --no-budget
before=$(row)
configure --no-gate
[ "$status" -ne 0 ] || fail "(5) \`configure --no-gate\` on a mission with objectives succeeded"
[ "$(row)" = "$before" ] || fail "(5) refused \`configure --no-gate\` changed mission to $(row)"
check_cfg "(5)" "$(want "'$gate'" gate null null)" --no-objectives
check_cfg "(5)" "$(want null review null null)" --no-gate --accept review

echo "j05: [027 (6)] nothing given, nothing changed"
configure --gate "$gate" --accept gate --tool-calls 7
[ "$status" -eq 0 ] || fail "(6) reconfigure exited $status: $(err | head -n 1)"
before=$(row)
configure
[ "$(row)" = "$before" ] || fail "(6) \`configure --id $mission\` with no setting changed mission"

part=007
assign() {
    spawn_ok task assign --mission "$1" --kind "$2" --worker "$3" --brief "work of $3"
    task=$(jq -r .task "$WORK/out.txt")
    [ -n "$task" ] && [ "$task" != null ] || harness "task assign printed no id: $(out)"
    echo "$task"
}
deliver_and_report() {
    session=$(q "select session_id from mission_tasks where id = $1")
    agent=$(q "select agent_id from mission_tasks where id = $1")
    spawn_ok submit --principal bb-harness --agent "$agent" --session "$session" \
        --key "bb-deliver-$1" --action '{"type":"input","text":"the task"}'
    command=$(q "select id from spawn_commands where idempotency_key = 'bb-deliver-$1'")
    [ "$(q "select spawn_task_delivered($1, $command)")" = t ] || harness "task $1 not delivered"
    [ "$(q "select spawn_task_reported($1, 'done')")" = t ] || harness "task $1 not reported"
}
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

echo "j05: [007 (2)] the last stage of each cancelled task"
for task in "$resident_assigned" "$resident_reported" "$dropped_assigned" "$dropped_reported"; do
    capture "$SPAWN_BIN" task stages --id "$task"
    [ "$status" -eq 0 ] || fail "spawn task stages --id $task exited $status: $(err)"
    stage=$(jq -r 'if type == "array" and length > 0 then .[-1].stage else "none" end' \
        "$WORK/out.txt") || fail "spawn task stages --id $task printed no JSON array: $(out)"
    assert_eq "$stage" cancelled "(2) the last stage of task $task after the retirement and the drop"
done

# === Database B: blackbox 080 ===
database b
part=bb080
gw_sql() { capture "$SPAWN_PSQL" -d "$SPAWN_DB_NAME" -tA -c "$1"; }
gw_ins() { gw_sql "insert into agent_commands (agent_id, session_id, idempotency_key, action) values ('$1', '$2', '$3', '$4'::jsonb)${5:+ returning id}"; }

echo "j05: [bb080 No grant at all]"
init_db_ok
me=$(scalar 'select session_user')
[ -n "$me" ] || fail "could not read session_user"
assert_eq "$(scalar "select count(*) from spawn_grants where principal <> 'spawn_supervisor'")" 0 "no non-supervisor grant"

gw_ins agent_x session_x gw_1 '{"type":"stop"}'
[ "$status" -ne 0 ] || fail "an insert into agent_commands without a grant was accepted"
assert_contains "$(err)" "has no grant for agent agent_x" "gateway names agent"
assert_contains "$(err)" "principal $me" "gateway names principal"
assert_empty_store "refused gateway insert"

echo "j05: [bb080 The CLI path bypasses the gateway]"
submit_id --agent agent_cli --session session_cli --key cli_1 --action '{"type":"stop"}'
cli_id=$sid
assert_eq "$cli_id" "$(scalar 'select max(id) from spawn_commands')" "submit returns queued id"
assert_eq "$(scalar "select principal || '|' || agent_id || '|' || session_id from spawn_commands where id = $cli_id")" "spawn|agent_cli|session_cli" "CLI command fields"
assert_eq "$(scalar "select count(*) from spawn_grants where principal <> 'spawn_supervisor'")" 0 "submit needed no grant"
assert_eq "$(scalar "select count(*) from spawn_events where event_name = 'command.accepted'")" 1 "submit records event"

echo "j05: [bb080 A grant for one agent only]"
gw_sql "insert into spawn_grants (principal, agent_id) values (session_user, 'agent_x')"
assert_eq "$status" 0 "inserting a grant row succeeds"
assert_eq "$(scalar "select count(*) from spawn_grants where principal <> 'spawn_supervisor'")" 1 "one grant row"
assert_eq "$(scalar "select agent_id from spawn_grants where principal = '$me'")" "agent_x" "grant names agent_x"

gw_ins agent_y session_y gw_y '{"type":"input","text":"hi"}'
[ "$status" -ne 0 ] || fail "a grant for agent_x authorized agent_y"
assert_contains "$(err)" "has no grant for agent agent_y" "gateway refuses unlisted agent"
assert_cmds 1 "refused agent_y queues nothing"

gw_ok "granted insert accepted" agent_x session_x gw_2 '{"type":"stop"}' ret
gw_id=$(out | head -1)
[ -n "$gw_id" ] || fail "granted insert returned no id"
assert_eq "$gw_id" "$(scalar 'select max(id) from spawn_commands')" "trigger returns queued id"
assert_cmds 2 "granted insert lands"
assert_eq "$(scalar "select agent_id || '|' || session_id || '|' || idempotency_key || '|' || principal || '|' || state || '|' || (action ->> 'type') from spawn_commands where id = $gw_id")" \
    "agent_x|session_x|gw_2|$me|pending|stop" "gateway row fields"
assert_eq "$(scalar "select count(*) from spawn_events where source_event_id = 'cmd_${gw_id}:accepted'")" 1 "gateway records accepted event"

gw_ok "repeated granted insert accepted" agent_x session_x gw_2 '{"type":"stop"}' ret
assert_eq "$(out | head -1)" "$gw_id" "repeated key returns first id"
assert_cmds 2 "repeated key queues no second command"

echo "j05: [bb080 Grants still do not gate the CLI]"
capture "$SPAWN_BIN" submit --agent agent_cli2 --session session_cli2 --key cli_2 --action '{"type":"stop"}'
assert_eq "$status" 0 "submit succeeds for an agent with no grant"
assert_eq "$(scalar "select count(*) from spawn_grants where principal = '$me' and agent_id = 'agent_cli2'")" 0 "no grant added for CLI"
assert_eq "$(scalar "select count(*) from spawn_commands where agent_id = 'agent_cli2'")" 1 "CLI submit queued"
assert_cmds 3 "only CLI command added"

echo "j05: [bb080 A wildcard grant authorizes any agent]"
gw_sql "insert into spawn_grants (principal, agent_id) values (session_user, '*')"
assert_eq "$status" 0 "inserting wildcard grant succeeds"
gw_ok "wildcard grant authorizes unlisted agent" agent_z session_z gw_3 '{"type":"stop"}' ret
star_id=$(out | head -1)
assert_eq "$star_id" "$(scalar 'select max(id) from spawn_commands')" "wildcard returns queued id"
assert_eq "$(scalar "select agent_id from spawn_commands where id = $star_id")" "agent_z" "wildcard lands"
assert_cmds 4 "wildcard added one command"

# === Database C: blackbox 030 ===
database c
part=bb030
echo "j05: [bb030 tick] init-db"
init_db_ok
tick_count() { out | tr ' ' '\n' | sed -n "s/^$1=//p"; }

echo "j05: [bb030 tick] an unknown engine, opencode, and a tick without a repository"
expect_fail "unknown engine" "--action is not a command action" \
    "$SPAWN_BIN" submit --agent agent_ws --session session_ws --key k_bad --action '{"type":"start","engine":"nope","prompt":"x"}'
expect_fail "opencode engine" "unknown engine opencode" \
    "$SPAWN_BIN" submit --agent agent_ws --session session_ws --key k_opencode --action '{"type":"start","engine":"opencode","prompt":"x"}'
assert_cmds 0 "no command was written"
expect_fail "tick without repo" "--repo or SPAWN_GIT_REPO is required" \
    sh -c 'unset SPAWN_GIT_REPO SPAWN_WORKSPACE_ROOT; exec "$0" tick' "$SPAWN_BIN"

echo "j05: [bb030 tick] one start command, one tick: the workspace and the pane"
submit_id --agent agent_ws --session session_ws --key k1 \
    --action '{"type":"start","engine":"claude","prompt":"probe workspace 030"}'
assert_eq "$(scalar 'select count(*) from spawn_commands')" 1 "one command was written"
workspace="$SPAWN_WORKSPACE_ROOT/agent_ws"
capture "$SPAWN_BIN" tick
assert_eq "$status" 0 "first tick exit"
assert_eq "$(tick_count commands)" 1 "first tick handles one command"
assert_eq "$(tick_count sessions)" 1 "first tick counts the submitted session"
assert_file "$workspace/README.md"
assert_eq "$(cat "$workspace/README.md")" "base" "workspace holds base content"
assert_no_file "$workspace/.git"
pane_shows_prompt() { pane | grep -F "echo: probe workspace 030" >/dev/null; }
wait_for 60 pane_shows_prompt || fail "prompt text never reached the pane: $(pane 2>&1)"
assert_eq "$(scalar 'select count(*) from agent_executions')" 1 "one execution row"
assert_eq "$(scalar "select state || '|' || succeeded from spawn_commands where idempotency_key = 'k1'")" "finished|t" "command finished/succeeded"

echo "j05: [bb030 tick] a second tick starts no second execution"
capture "$SPAWN_BIN" tick
assert_eq "$status" 0 "second tick exit"
assert_eq "$(tick_count commands)" 0 "second tick handles no command"
assert_eq "$(tick_count sessions)" 1 "second tick still counts the session"
assert_eq "$(scalar 'select count(*) from agent_executions')" 1 "second tick starts no second execution"
assert_eq "$(bb_hc ls --json --label "spawn_owner=$SPAWN_HERDR_SESSION" | jq '[.terminals[]? | select(.state == "live")] | length')" \
    1 "one terminal for one execution"
assert_file "$workspace/README.md"
assert_eq "$(cat "$workspace/README.md")" "base" "workspace still holds base content"
bb_stop_herdr

# === Database D: blackbox 100, then 017 (4) ===
database d
part=bb100
echo "j05: [bb100 serve] an empty store"
capture "$SPAWN_BIN" init-db
assert_eq "$status" 0 "init-db exit"

web=$WORK/web
bb_make_stub_web "$web"
bb_start_serve_web "$web"

poll_http "$base/api/overview" "$WORK/overview.json"
[ "$code" = 200 ] || fail "serve did not answer on port $port"
assert_contains "$(cat "$WORK/overview.json")" '"sessions":[]' "overview lists no session on empty store"
check_http "session endpoint status for unknown session" 200 "$base/api/session/session_absent" "$WORK/session.json"
assert_contains "$(cat "$WORK/session.json")" '"session_id":"session_absent"' "session endpoint echoes id"
assert_contains "$(cat "$WORK/session.json")" '"timeline":[]' "unknown session has empty timeline"

echo "j05: [bb100 serve] one real event, then every read leaves the store alone"
capture "$SPAWN_BIN" submit --agent agent_serve --session session_serve --key serve-1 --action '{"type":"stop"}'
assert_eq "$status" 0 "submit exit"
capture "$SPAWN_BIN" tick
assert_eq "$status" 0 "tick exit"
before=$(scalar 'select count(*) from spawn_events')

curl -fsS "$base/api/overview" >"$WORK/overview.json" 2>/dev/null
assert_contains "$(cat "$WORK/overview.json")" '"session_id":"session_serve"' "overview shows judged session"
curl -fsS "$base/api/session/session_serve" >"$WORK/session.json" 2>/dev/null
assert_contains "$(cat "$WORK/session.json")" '"event_name":"command.accepted"' "session endpoint shows timeline event"
assert_contains "$(cat "$WORK/session.json")" '"event_count":' "session endpoint reports freshness"
check_http "index status" 200 "$base/" "$WORK/index.html"
assert_contains "$(cat "$WORK/index.html")" "spawn" "index served from web directory"
check_http "path traversal status" 404 "$base/../Cargo.toml" /dev/null

echo "j05: [bb100 off loopback: no token, no server]"
expect_fail "serve on 0.0.0.0 without token" "without SPAWN_SERVE_TOKEN" \
    env -u SPAWN_SERVE_TOKEN SPAWN_SERVE_ADDRESS="0.0.0.0:0" timeout 5 "$SPAWN_BIN" serve --web "$web"

echo "j05: [bb100 with a token, every API request carries it]"
token=bb-serve-token-$$
SPAWN_SERVE_TOKEN=$token "$SPAWN_BIN" serve --address "0.0.0.0:0" --web "$web" >"$WORK/guarded.log" 2>&1 &
guarded_pid=$!
guarded_port=$(bb_wait_serve_port "$WORK/guarded.log" 50) || fail "guarded serve did not start: $(cat "$WORK/guarded.log")"
guarded="http://127.0.0.1:$guarded_port"
wait_for 40 curl -fsS -H "Authorization: Bearer $token" "$guarded/api/overview" ||
    fail "guarded serve did not answer on port $guarded_port: $(cat "$WORK/guarded.log")"

check_http "API request without a token" 401 "$guarded/api/overview" "$WORK/denied.json"
assert_contains "$(cat "$WORK/denied.json")" '"error":"unauthorized"' "401 body"
check_http "wrong bearer" 401 "$guarded/api/overview" /dev/null -H "Authorization: Bearer wrong-$token"
check_http "pane wrong ?token=" 401 "$guarded/api/pane/session_serve?token=wrong" /dev/null
check_http "pane no token" 401 "$guarded/api/pane/session_serve" /dev/null
check_http "API request with bearer token" 200 "$guarded/api/overview" "$WORK/overview.json" -H "Authorization: Bearer $token"
assert_contains "$(cat "$WORK/overview.json")" '"session_id":"session_serve"' "guarded overview shows session"
check_http "API request with ?token=" 200 "$guarded/api/session/session_serve?after=0&token=$token" "$WORK/session.json"
assert_contains "$(cat "$WORK/session.json")" '"event_name":"command.accepted"' "?token= beside endpoint params"
check_http "static index without token" 200 "$guarded/" /dev/null
assert_eq "$(scalar 'select count(*) from spawn_events')" "$before" "serving appended no event"
bb_scenario_kill_pid "$guarded_pid"
guarded_pid=""

part=017
cat >"$WORK/seed.sql" <<'SQL'
\set ON_ERROR_STOP 1
begin;
select pg_advisory_xact_lock(1399957401, hashtext('session_control'));
create function pg_temp.ms(h numeric) returns bigint language sql as $$
    select (extract(epoch from timestamptz '2026-10-02 00:00:00+00') * 1000)::bigint + round(h * 3600000)::bigint $$;
create temp sequence seed_seq;
select setval('seed_seq', coalesce(max(session_seq), 0) + 1, false)
  from spawn_events where session_id = 'session_control';
create function pg_temp.rec(h numeric, r jsonb) returns void language sql as $$
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms, commit_xid)
    values ('agent_control', 'session_control', null, 'control', null,
            jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record', r)),
            nextval('seed_seq'), pg_temp.ms(h), pg_current_xact_id()) $$;
create function pg_temp.cmd(p text, k text, a text, s text, act jsonb, ok boolean, e text, h numeric) returns void language sql as $$
    insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state,
                                succeeded, error, created_at_ms, finished_at_ms)
    values (p, k, a, s, act, 'finished', ok, e, pg_temp.ms(h), pg_temp.ms(h) + 1000) $$;
create function pg_temp.assign(h numeric, id int, m int, kind text, agent text, session text, objective int, by_ text) returns void language sql as $$
    select pg_temp.rec(h, jsonb_build_object('type', 'task.assigned', 'id', id, 'mission_id', m,
        'kind', kind, 'agent_id', agent, 'session_id', session,
        'brief', coalesce('Objective ' || objective, 'Task ' || id), 'created_by', by_, 'objective', objective, 'model', 'default')) $$;
create function pg_temp.gated(h numeric, id int, verdict text, gate_ms bigint) returns void language sql as $$
    select pg_temp.rec(h, jsonb_build_object('type', 'task.gated', 'id', id, 'verdict', verdict,
        'base', 'b' || id, 'candidate', 'c' || id, 'reason', 'r', 'note', 'fix it',
        'log', '| == candidate: build' || chr(10) || '| ok' || chr(10)
               || case when gate_ms is null then '! the gate gave no verdict'
                       else '| stage gate ' || verdict || ' ' || gate_ms || 'ms total' end)) $$;
create function pg_temp.simple(h numeric, type_ text, id int) returns void language sql as $$
    select pg_temp.rec(h, jsonb_build_object('type', type_, 'id', id)) $$;
create function pg_temp.deliv(h numeric, id int, cid int) returns void language sql as $$
    select pg_temp.rec(h, jsonb_build_object('type', 'task.delivered', 'id', id, 'command_id', cid)) $$;
create function pg_temp.rep(h numeric, id int) returns void language sql as $$
    select pg_temp.rec(h, jsonb_build_object('type', 'task.reported', 'id', id, 'report', 'done', 'commit', null)) $$;
create function pg_temp.land(h numeric, id int, frm text, to_ text) returns void language sql as $$
    select pg_temp.rec(h, jsonb_build_object('type', 'task.landed', 'id', id, 'from', frm, 'to', to_)) $$;
create function pg_temp.rev(h numeric, id int, ok boolean, note text) returns void language sql as $$
    select pg_temp.rec(h, jsonb_build_object('type', 'task.reviewed', 'id', id, 'accepted', ok, 'note', note)) $$;

select pg_temp.rec(-47, '{"type":"mission.added","id":1,"text":"017 gated","origin":"human","sources":[]}');
select pg_temp.rec(-47, '{"type":"mission.configured","id":1,"gate":"/nonexistent/017","accept":"gate","budget":null,"objectives":null}');
select pg_temp.rec(-47, '{"type":"mission.added","id":2,"text":"017 review","origin":"human","sources":[]}');
select pg_temp.rec(-47, '{"type":"resident.proposed","name":"r1","charter":"c","proposed_by":"human"}');
select pg_temp.rec(-47, '{"type":"resident.approved","name":"r1"}');

select pg_temp.assign(-40, 1, 1, 'resident', 'agent_resident_r1', 'session_resident_r1', 1, 'spawn-integrate'),
       pg_temp.deliv(-40, 1, 1), pg_temp.rep(-38, 1), pg_temp.gated(-37, 1, 'accepted', 900000), pg_temp.land(-37, 1, 'm0', 'm1');
select pg_temp.assign(-30, 2, 1, 'resident', 'agent_resident_r1', 'session_resident_r1', 2, 'spawn-integrate'),
       pg_temp.deliv(-30, 2, 2), pg_temp.rep(-29, 2), pg_temp.gated(-28, 2, 'rejected', 300000),
       pg_temp.deliv(-27.5, 2, 3), pg_temp.rep(-27, 2), pg_temp.gated(-26, 2, 'accepted', 900000), pg_temp.land(-26, 2, 'm1', 'm2');
select pg_temp.assign(-20, 3, 1, 'resident', 'agent_resident_r1', 'session_resident_r1', 3, 'spawn-integrate'),
       pg_temp.deliv(-20, 3, 4), pg_temp.rep(-16, 3), pg_temp.gated(-15, 3, 'accepted', 1500000), pg_temp.land(-15, 3, 'm2', 'm3');
select pg_temp.assign(1, 4, 1, 'resident', 'agent_resident_r1', 'session_resident_r1', 11, 'spawn-integrate'), pg_temp.deliv(1, 4, 5),
       pg_temp.assign(2, 5, 1, 'ephemeral', 'agent_worker_b_5', 'session_worker_b_5', 12, 'spawn-integrate'), pg_temp.deliv(2, 5, 6),
       pg_temp.rep(3, 4), pg_temp.gated(4, 4, 'rejected', 300000), pg_temp.deliv(4.5, 4, 7),
       pg_temp.rep(5, 5), pg_temp.rep(6, 4), pg_temp.gated(7, 4, 'accepted', 600000), pg_temp.land(7, 4, 'm3', 'm4'),
       pg_temp.gated(8, 5, 'conflict', null), pg_temp.deliv(8.5, 5, 8), pg_temp.rep(9, 5), pg_temp.gated(10, 5, 'accepted', 900000), pg_temp.land(10, 5, 'm4', 'm5');
select pg_temp.assign(12, 10, 2, 'ephemeral', 'agent_worker_g_10', 'session_worker_g_10', null, 'human'),
       pg_temp.deliv(12, 10, 9), pg_temp.rep(14, 10), pg_temp.rev(15, 10, false, 'redo it'),
       pg_temp.deliv(15, 10, 10), pg_temp.rep(16, 10), pg_temp.rev(17, 10, true, null);
select pg_temp.assign(18, 11, 2, 'ephemeral', 'agent_worker_h_11', 'session_worker_h_11', null, 'spawn_supervisor'),
       pg_temp.deliv(18, 11, 11), pg_temp.rep(19, 11), pg_temp.rev(20, 11, true, null);
select pg_temp.assign(20, 6, 1, 'ephemeral', 'agent_worker_c_6', 'session_worker_c_6', 13, 'spawn-integrate'), pg_temp.simple(24, 'task.cancelled', 6);
select pg_temp.assign(24, 7, 1, 'ephemeral', 'agent_worker_c_7', 'session_worker_c_7', 13, 'spawn-integrate'),
       pg_temp.deliv(24, 7, 12), pg_temp.rep(26, 7), pg_temp.gated(27, 7, 'accepted', 600000), pg_temp.land(27, 7, 'm5', 'm6');
select pg_temp.assign(30, 8, 1, 'resident', 'agent_resident_r1', 'session_resident_r1', 14, 'spawn-integrate'),
       pg_temp.deliv(30.01, 8, 13), pg_temp.rep(31, 8), pg_temp.gated(32, 8, 'aborted', null),
       pg_temp.rec(32.2, '{"type":"mission.halted","id":1,"reason":"3 gate aborts in a row"}'),
       pg_temp.rec(32.5, '{"type":"mission.resumed","id":1}'),
       pg_temp.rec(33, '{"type":"task.gated","id":8,"verdict":"no_room","free_kb":1,"min_gb":10,"tmpdir":"/t","reason":"no room to judge now","log":"","escalate":false}'),
       pg_temp.gated(34, 8, 'accepted', 1200000), pg_temp.land(34, 8, 'm6', 'm7');
select pg_temp.assign(40, 9, 1, 'resident', 'agent_resident_r1', 'session_resident_r1', 15, 'spawn-integrate'), pg_temp.deliv(40, 9, 14),
       pg_temp.assign(46, 12, 2, 'ephemeral', 'agent_worker_i_12', 'session_worker_i_12', null, 'human');
select spawn_control_refold();

select pg_temp.cmd('spawn-dispatch', 'deliver-1-0', 'agent_resident_r1', 'session_resident_r1', '{"type":"input","text":"Task #1"}', true, null, -40);
select pg_temp.cmd('spawn-dispatch', 'deliver-4-0', 'agent_resident_r1', 'session_resident_r1', '{"type":"input","text":"Task #4"}', true, null, 1);
select pg_temp.cmd('human', 'board-1', 'agent_resident_r1', 'session_resident_r1', '{"type":"input","text":"a note from the board"}', true, null, 5);
select pg_temp.cmd('spawn-dispatch', 'deliver-6-0', 'agent_worker_c_6', 'session_worker_c_6',
    '{"type":"start","engine":"claude","prompt":"Task #6"}', false, 'start terminal: new-session for spawn-exec_1 failed: command too long', 20 + 10 / 3600.0);
select pg_temp.cmd('spawn-dispatch', 'deliver-6-0-retry-1', 'agent_worker_c_6', 'session_worker_c_6',
    '{"type":"start","engine":"claude","prompt":"Task #6"}', false, 'start terminal: new-session for spawn-exec_2 failed: command too long', 20 + 80 / 3600.0);
select pg_temp.cmd('spawn-dispatch', 'deliver-6-0-retry-2', 'agent_worker_c_6', 'session_worker_c_6',
    '{"type":"start","engine":"claude","prompt":"Task #6"}', false, 'start terminal: new-session for spawn-exec_3 failed: command too long', 20 + 210 / 3600.0);
select pg_temp.cmd('spawn-dispatch', 'deliver-6-0-retry-3', 'agent_worker_c_6', 'session_worker_c_6',
    '{"type":"start","engine":"claude","prompt":"Task #6"}', false, 'start terminal: new-session for spawn-exec_4 failed: command too long', 20 + 460 / 3600.0);
select pg_temp.cmd('spawn', 'cli-stop-1', 'agent_worker_c_6', 'session_worker_c_6', '{"type":"stop"}', false, 'session_worker_c_6 runs no execution', 21);
select pg_temp.cmd('human', 'board-2', 'agent_supervisor', 'session_supervisor', '{"type":"input","text":"how is mission 1 doing?"}', true, null, 22);
select pg_temp.cmd('spawn-dispatch', 'deliver-7-0', 'agent_worker_c_7', 'session_worker_c_7', '{"type":"start","engine":"claude","prompt":"Task #7"}', true, null, 24);
select pg_temp.cmd('spawn-dispatch', 'deliver-8-0', 'agent_resident_r1', 'session_resident_r1', '{"type":"input","text":"Task #8"}', false, 'pane state Busy does not accept input', 30 + 5 / 3600.0);
select pg_temp.cmd('spawn-dispatch', 'deliver-8-0-retry-1', 'agent_resident_r1', 'session_resident_r1', '{"type":"input","text":"Task #8"}', true, null, 30 + 20 / 3600.0);
select pg_temp.cmd('spawn-dispatch', 'dispatch-digest-1-a', 'agent_supervisor', 'session_supervisor',
    '{"type":"input","text":"stalled: task #9","tags":["session_resident_r1 stall-9-activity-1"]}', true, null, 45);
select pg_temp.cmd('spawn-dispatch', 'dispatch-digest-2-b', 'agent_supervisor', 'session_supervisor',
    '{"type":"input","text":"stalled: task #9","tags":["session_resident_r1 stall-9-activity-1","session_worker_i_12 report-12-0"]}', true, null, 45.5);
commit;
SQL
bb_seed_sql "$WORK/seed.sql"
[ "$(scalar "select string_agg(id || ':' || state, ' ' order by id) from mission_tasks")" = \
    "1:landed 2:landed 3:landed 4:landed 5:landed 6:cancelled 7:landed 8:landed 9:delivered 10:accepted 11:accepted 12:assigned" ] ||
    harness "seeded history folded to unexpected tasks"

tr_dir=$SPAWN_WORKSPACE_ROOT/.transcripts
msg() {
    printf '{"type":"assistant","timestamp":"%s","sessionId":"s","message":{"id":"%s","model":"%s","role":"assistant","usage":' "$1" "$2" "$3"
    printf '{"input_tokens":%s,"cache_creation_input_tokens":%s,"cache_read_input_tokens":%s,"output_tokens":%s}}}\n' "$4" "$5" "$6" "$7"
}
user_line() { printf '{"type":"user","timestamp":"%s","sessionId":"s","message":{"role":"user","content":"go"}}\n' "$1"; }
mkdir -p "$tr_dir/agent_resident_r1" "$tr_dir/agent_worker_b_5" "$tr_dir/agent_worker_c_7" \
    "$tr_dir/agent_worker_g_10" "$tr_dir/agent_worker_h_11" "$tr_dir/agent_supervisor"
native=0a0a0a0a-0000-4000-8000-000000000001
{
    msg 2026-09-30T09:00:00.000Z msg_p1 claude-opus-5-5 0 0 0 3000
    user_line 2026-10-02T01:30:00.000Z
    msg 2026-10-02T02:00:00.000Z msg_a1 claude-opus-5-5 100 1000 5000 400
    msg 2026-10-02T02:00:01.000Z msg_a1 claude-opus-5-5 100 1000 5000 400
    msg 2026-10-03T07:00:00.000Z msg_e1 claude-sonnet-5-5 10 0 2000 90
    msg 2026-10-03T14:00:00.000Z msg_x1 claude-opus-5-5 0 0 0 1000
} >"$tr_dir/agent_resident_r1/$native.jsonl"
{
    msg 2026-10-03T07:00:00.000Z msg_e1 claude-sonnet-5-5 10 0 2000 90
    msg 2026-10-03T17:00:00.000Z msg_f1 claude-opus-5-5 50 0 1000 50
} >"$tr_dir/agent_resident_r1/$native.1.jsonl"
msg 2026-10-02T03:00:00.000Z msg_b1 claude-opus-5-5 200 0 3000 300 >"$tr_dir/agent_worker_b_5/0a0a0a0a-0000-4000-8000-000000000002.jsonl"
msg 2026-10-03T01:00:00.000Z msg_d1 claude-sonnet-5-5 20 500 1000 80 >"$tr_dir/agent_worker_c_7/0a0a0a0a-0000-4000-8000-000000000003.jsonl"
msg 2026-10-02T13:00:00.000Z msg_g1 claude-sonnet-5-5 30 0 0 70 >"$tr_dir/agent_worker_g_10/0a0a0a0a-0000-4000-8000-000000000004.jsonl"
msg 2026-10-02T19:00:00.000Z msg_h1 claude-haiku-5-5 5 0 0 15 >"$tr_dir/agent_worker_h_11/0a0a0a0a-0000-4000-8000-000000000005.jsonl"
{
    msg 2026-10-02T22:00:00.000Z msg_s1 claude-opus-5-5 10 0 0 90
    printf '{"type":"assistant","timestamp":"2026-10-02T22:00:02.000Z","sessionId":"s","message":{"id":"msg_s2","model":"<synthetic>","role":"assistant","content":[]}}\n'
    msg 2026-10-04T02:00:00.000Z msg_s3 claude-opus-5-5 0 0 0 99999
} >"$tr_dir/agent_supervisor/0a0a0a0a-0000-4000-8000-000000000006.jsonl"

echo "j05: [017 (1)] the scorecard answers (the CLI side of (4))"
SINCE=2026-10-02T00:00:00Z
UNTIL=2026-10-04T00:00:00Z
capture "$SPAWN_BIN" scorecard --since "$SINCE" --until "$UNTIL" --json
cp "$WORK/out.txt" "$WORK/card.json"
[ "$status" -eq 0 ] || fail "(1) \`spawn scorecard\` exited $status: $(err | head -c 400)"
jq -e . "$WORK/card.json" >/dev/null 2>&1 || fail "(1) scorecard answer is not JSON: $(head -c 400 "$WORK/card.json")"

echo "j05: [017 (4)] the dashboard's Scorecard reads the same numbers"
poll_http "$base/api/scorecard?since=$SINCE&until=$UNTIL" "$WORK/api.json"
[ "$code" = 200 ] || fail "(4) GET /api/scorecard answered $code: $(head -c 300 "$WORK/api.json" 2>/dev/null)"
jq -S . "$WORK/api.json" >"$WORK/api.sorted" 2>/dev/null || fail "(4) /api/scorecard is not JSON"
jq -S . "$WORK/card.json" >"$WORK/card.sorted"
cmp -s "$WORK/api.sorted" "$WORK/card.sorted" ||
    fail "(4) /api/scorecard differs from \`spawn scorecard --json\`: $(diff "$WORK/card.sorted" "$WORK/api.sorted" | head -n 12 | tr '\n' ' ')"

echo "j05: the operator's CLI and API answered as blackbox 010, 020, 030, 060, 080, 100, 001, 027, 007 (2) and 017 (4) require"
exit 0
