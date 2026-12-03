#!/bin/sh
set -eu
asserted=""
harness(){
echo "212: harness: $*" >&2
exit 2
}
[ -n "${SPAWN_BIN-}" ]&&[ -x "$SPAWN_BIN" ]||harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ]||harness "SPAWN_TEST_DATABASE_URL is required"
controller=$(cd "$(dirname "$0")/../.."&&pwd)
[ -f "$controller/scripts/blackbox/assertions.sh" ]||harness "no $controller/scripts/blackbox/assertions.sh"
for tool in psql jq od curl sed grep cut awk tr head;do
command -v "$tool" >/dev/null 2>&1||harness "$tool is not installed"
done
WORK=$(mktemp -d)||harness "mktemp failed"
trap 'rm -rf "$WORK"' EXIT
real_home=$(getent passwd "$(id -u)"|cut -d: -f6)
run="$$_$(od -An -N4 -tu4 /dev/urandom|tr -d ' ')"
SPAWN_DB_NAME="bb_212_duplicate_$run"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL
HOME=$WORK/home
SPAWN_CLAUDE_PROJECTS=$WORK/home/projects
export HOME SPAWN_CLAUDE_PROJECTS
mkdir -p "$SPAWN_CLAUDE_PROJECTS"||harness "mkdir $SPAWN_CLAUDE_PROJECTS failed"
[ "${HOME#"$WORK"/}" != "$HOME" ]||harness "HOME is not a scratch directory under WORK: $HOME"
[ -z "$real_home" ]||case $HOME/ in "$real_home"/*)harness "HOME $HOME is in the real home $real_home";esac
real_runtime=${XDG_RUNTIME_DIR-}
if [ -z "${DBUS_SESSION_BUS_ADDRESS-}" ]&&[ -S "$real_runtime/bus" ];then
DBUS_SESSION_BUS_ADDRESS=unix:path=$real_runtime/bus
export DBUS_SESSION_BUS_ADDRESS
fi
XDG_RUNTIME_DIR=$WORK/runtime
mkdir -m 700 "$XDG_RUNTIME_DIR"
export XDG_RUNTIME_DIR
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL"||harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
database_made=""
serve_pid=""
cleanup(){
if [ -n "$serve_pid" ];then
kill "$serve_pid" 2>/dev/null||true
wait "$serve_pid" 2>/dev/null||true
fi
if [ -n "$database_made" ];then
sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME" >/dev/null 2>&1||true
fi
rm -rf "$WORK"
}
finish(){
rc=$?
trap - EXIT
set +e
if [ "$rc" -ne 0 ]&&[ -s "$WORK/out.txt" ];then
echo "212: the last output (first 60 lines):" >&2
head -n 60 "$WORK/out.txt" >&2
fi
cleanup
if [ "$rc" -eq 0 ];then exit 0;fi
if [ "$rc" -eq 1 ]&&[ -n "$asserted" ];then exit 1;fi
[ "$rc" -eq 2 ]||echo "212: harness: unexpected exit $rc" >&2
exit 2
}
trap finish EXIT
trap 'exit 130' INT TERM
sh "$controller/scripts/blackbox/scenario-db.sh" sweep "${SPAWN_DB_NAME%"$run"}" >/dev/null 2>&1||true
psql -d postgres -tA -c "create database $SPAWN_DB_NAME" >/dev/null 2>&1||harness "cannot create the scenario database"
database_made=1
. "$controller/scripts/blackbox/assertions.sh"
: >"$WORK/failures"
check_failed(){
if ! psql -d "$SPAWN_DB_NAME" -tA -c 'select 1' >/dev/null 2>&1;then
harness "the database is unreachable (while checking: $*)"
fi
echo "blackbox: $*" >&2
echo "$*" >>"$WORK/failures"
}
for name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_JUDGE_MODEL SPAWN_MODEL_RELAY SPAWN_GATE \
SPAWN_DISPATCH SPAWN_SUPERVISOR CLAUDE_CONFIG_DIR SPAWN_SERVE_TOKEN SPAWN_SERVE_DATABASE_URL;do
unset "$name" 2>/dev/null||true
done
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_WORKSPACE_ROOT=$WORK/ws
export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT
mkdir -p "$SPAWN_WORKSPACE_ROOT"
tries=0
while :;do
capture "$SPAWN_BIN" init-db
[ "$status" -eq 0 ]&&break
tries=$((tries+1))
[ "$tries" -lt 5 ]||harness "init-db failed $tries times: $(err)"
sleep 1
done
note(){ echo "212: $*" >&2;}
expect_eq(){
case "$1" in *jq-failed*)harness "$3: a jq filter failed";esac
[ "$1" = "$2" ]||check_failed "$3: expected [$2], got [$1]"
}
sup_role=$(scalar "select spawn_login_role('spawn_supervisor')")
[ -n "$sup_role" ]||harness "this database has no supervisor login"
sup_pw="bb212$(od -An -N12 -tx1 /dev/urandom|tr -d ' \n')"
printf 'alter role "%s" password '"'"'%s'"'"'\n' "$sup_role" "$sup_pw"|psql -d "$SPAWN_DB_NAME" -qtA -v ON_ERROR_STOP=1 -f - >/dev/null 2>"$WORK/role.err"||harness "cannot set the supervisor login's password: $(head -c 300 "$WORK/role.err")"
escape(){ printf '%s' "$1"|sed 's/\\/\\\\/g; s/:/\\:/g';}
printf '%s:%s:%s:%s:%s\n' "$(escape "$pg_url_host")" "$pg_url_port" "$SPAWN_DB_NAME" "$sup_role" "$sup_pw" > \
"$WORK/sup.pass"
chmod 600 "$WORK/sup.pass"
sup_url="$pg_url_scheme://$sup_role@$(pg_url_encode_host "$pg_url_host"):$pg_url_port/$SPAWN_DB_NAME"
BRIEF="Audit the judge's verdicts of the last run."
assign(){
m=$1
shift
capture env -u PGPASSWORD SPAWN_DATABASE_URL="$sup_url" PGPASSFILE="$WORK/sup.pass" \
"$SPAWN_BIN" task assign --mission "$m" --kind ephemeral --worker judge --brief "$BRIEF" "$@"
if [ "$status" -eq 0 ];then out|jq -r '.task';else echo "";fi
}
mission_add(){
capture "$SPAWN_BIN" mission add --text "$1"
[ "$status" -eq 0 ]||harness "mission add failed: $(err)"
out|jq -r '.mission // .id'
}
count_tasks(){ scalar "select count(*) from mission_tasks where mission_id = $1";}
repeats_of(){
scalar "select coalesce(kind -> 'detail' -> 'record' ->> 'duplicate_of', '') from spawn_events
             where session_id = 'session_control'
               and kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
               and kind -> 'detail' -> 'record' ->> 'id' = '$1'"
}
m1=$(mission_add "212 judge audit")
m2=$(mission_add "212 another mission")
[ -n "$m1" ]&&[ "$m1" != null ]&&[ -n "$m2" ]&&[ "$m2" != null ]||harness "missions not made: [$m1] [$m2]"
first=$(assign "$m1")
[ -n "$first" ]&&[ "$first" != null ]||harness "the supervisor's first assign failed: $(err)"
second=$(assign "$m1")
expect_eq "$second" "" "(1) the same brief while task $first is assigned is refused"
grep -q "task $first of mission $m1 has the same brief and is assigned" "$WORK/err.txt"||check_failed "(1) the refusal names task $first, mission $m1 and its state: [$(head -c 300 "$WORK/err.txt")]"
BRIEF_SAVED=$BRIEF
BRIEF="  $BRIEF_SAVED
"
spaced=$(assign "$m1")
BRIEF=$BRIEF_SAVED
expect_eq "$spaced" "" "(1) the same brief with other leading and trailing space is refused"
expect_eq "$(count_tasks "$m1")" 1 "(1) no task is made by a refused assign"
note "(1) checked: refused, naming the task"
elsewhere=$(assign "$m2")
[ -n "$elsewhere" ]||check_failed "(2) the same brief in another mission is assigned: $(head -c 300 "$WORK/err.txt")"
capture "$SPAWN_BIN" task assign --mission "$m1" --kind ephemeral --worker crawl --brief "Crawl arXiv."
[ "$status" -eq 0 ]||check_failed "(2) another brief in the same mission is assigned: $(err)"
note "(2) checked: no duplicate across missions or briefs"
again=$(assign "$m1" --again)
[ -n "$again" ]||check_failed "(3) --again assigns the duplicate: $(head -c 300 "$WORK/err.txt")"
capture "$SPAWN_BIN" mission list
[ "$status" -eq 0 ]||harness "mission list failed: $(err)"
same=$(out|jq --argjson m "$m1" --arg b "$BRIEF" '[.. | objects | select(has("tasks")) | select(.id == $m) | .tasks[] | select(.brief == $b)] | length' 2>/dev/null||echo jq-failed)
expect_eq "$same" 2 "(3) mission $m1 lists two tasks with the brief after --again"
note "(3) checked: --again"
for t in "$first" "$again";do
[ -n "$t" ]||continue
capture "$SPAWN_BIN" task cancel --id "$t"
[ "$status" -eq 0 ]||harness "task cancel $t failed: $(err)"
done
fresh=$(assign "$m1")
[ -n "$fresh" ]||check_failed "(4) with every task of the brief cancelled it is assigned: $(head -c 300 "$WORK/err.txt")"
note "(4) checked: cancelled is not in flight"
capture "$SPAWN_BIN" task assign --mission "$m1" --kind ephemeral --worker judge --brief "$BRIEF"
owners=""
if [ "$status" -eq 0 ];then owners=$(out|jq -r '.task');fi
if [ -z "$owners" ]||[ "$owners" = null ];then
check_failed "(5) the owner's duplicate of task $fresh is assigned: $(err)"
else
expect_eq "$(repeats_of "$owners")" "$fresh" "(5) the owner's duplicate's record names the task it repeats"
fi
[ -z "$again" ]||expect_eq "$(repeats_of "$again")" "$first" "(5) the record of (3)'s --again names the task it repeats"
note "(5) checked: the owner's duplicate is assigned and names what it repeats"
accept_task(){
scalar "select spawn_task_delivered($1, 1)" >/dev/null
scalar "select spawn_task_reported($1, 'done')" >/dev/null
capture "$SPAWN_BIN" task accept --id "$1"
[ "$status" -eq 0 ]||harness "task accept $1 failed: $(err)"
[ "$(scalar "select state from mission_tasks where id = $1")" = accepted ]||harness "task $1 is $(scalar "select state from mission_tasks where id = $1"), not accepted"
}
BRIEF="$BRIEF_SAVED (ungated)"
m4=$(mission_add "212 ungated mission")
[ -n "$m4" ]&&[ "$m4" != null ]||harness "the ungated mission was not made"
[ "$(scalar "select gate is null from mission_missions where id = $m4")" = t ]||harness "mission $m4 has a gate"
done_task=$(assign "$m4")
[ -n "$done_task" ]||harness "the supervisor's assign in mission $m4 failed: $(err)"
accept_task "$done_task"
done_again=$(assign "$m4")
[ -n "$done_again" ]||check_failed "(6) the brief of task $done_task, accepted in mission $m4 with no gate, is refused: $(head -c 300 "$WORK/err.txt")"
BRIEF="$BRIEF_SAVED (gated)"
m3=$(mission_add "212 gated mission")
[ -n "$m3" ]&&[ "$m3" != null ]||harness "the gated mission was not made"
scalar "select spawn_mission_configure($m3, '$WORK/scenarios', 'review', null, null)" >/dev/null
[ "$(scalar "select gate is not null from mission_missions where id = $m3")" = t ]||harness "mission $m3 has no gate"
gated=$(assign "$m3")
[ -n "$gated" ]||harness "the supervisor's assign in the gated mission failed: $(err)"
refused_while(){
[ "$(scalar "select state from mission_tasks where id = $gated")" = "$1" ]||harness "task $gated is $(scalar "select state from mission_tasks where id = $gated"), not $1"
dup=$(assign "$m3")
expect_eq "$dup" "" "(6) the same brief while task $gated is $1 is refused"
grep -q "task $gated of mission $m3 has the same brief and is $1" "$WORK/err.txt"||check_failed "(6) the refusal names task $gated, mission $m3 and $1: [$(head -c 300 "$WORK/err.txt")]"
}
scalar "select spawn_task_delivered($gated, 1)" >/dev/null
refused_while delivered
scalar "select spawn_task_reported($gated, 'done')" >/dev/null
refused_while reported
capture "$SPAWN_BIN" task reject --id "$gated" --note "made-up: again"
[ "$status" -eq 0 ]||harness "task reject $gated failed: $(err)"
refused_while revise
accept_task "$gated"
waiting=$(assign "$m3")
expect_eq "$waiting" "" "(6) the same brief while task $gated is accepted in a gated mission is refused"
grep -q "task $gated of mission $m3 has the same brief and is accepted" "$WORK/err.txt"||check_failed "(6) the refusal names task $gated, mission $m3 and accepted: [$(head -c 300 "$WORK/err.txt")]"
note "(6) checked: accepted is done without a gate, in flight with one"
integrator(){ scalar "select spawn_integrator_record('$1'::jsonb)" >/dev/null;}
rev=$(scalar "select revisions from mission_tasks where id = $gated")
integrator "{\"type\": \"task.gated\", \"id\": $gated, \"revision\": ${rev:-0}, \"verdict\": \"accepted\", \"base\": \"1111111111111111111111111111111111111111\", \"candidate\": \"2222222222222222222222222222222222222222\", \"judging\": \"0193a2b4c5d6e7f80123456789abcdef\"}"
[ "$(scalar "select state from mission_tasks where id = $gated")" = landing ]||harness "task $gated is $(scalar "select state from mission_tasks where id = $gated") after its gate accepted it, not landing"
landing_dup=$(assign "$m3")
expect_eq "$landing_dup" "" "(7) the same brief while task $gated is landing is refused"
grep -q "task $gated of mission $m3 has the same brief and is landing" "$WORK/err.txt"||check_failed "(7) the refusal names task $gated, mission $m3 and landing: [$(head -c 300 "$WORK/err.txt")]"
integrator "{\"type\": \"task.landed\", \"id\": $gated, \"from\": \"1111111111111111111111111111111111111111\", \"to\": \"2222222222222222222222222222222222222222\", \"judging\": \"0193a2b4c5d6e7f80123456789abcdef\"}"
[ "$(scalar "select state from mission_tasks where id = $gated")" = landed ]||harness "task $gated is $(scalar "select state from mission_tasks where id = $gated") after task.landed, not landed"
after_landed=$(assign "$m3")
[ -n "$after_landed" ]||check_failed "(7) the brief of task $gated, landed, is refused: $(head -c 300 "$WORK/err.txt")"
BRIEF=$BRIEF_SAVED
note "(7) checked: landing is in flight, landed is done"
TAB=$(printf '\t')
CR=$(printf '\r')
BARE="$BRIEF_SAVED (trim)"
m5=$(mission_add "212 trim mission")
[ -n "$m5" ]&&[ "$m5" != null ]||harness "the trim mission was not made"
BRIEF="$TAB $BARE$CR
"
padded=$(assign "$m5")
if [ -z "$padded" ]||[ "$padded" = null ];then
check_failed "(8) a brief with a tab, a space, a CR and an LF around it is assigned: $(head -c 300 "$WORK/err.txt")"
else
BRIEF=$BARE
bare_dup=$(assign "$m5")
expect_eq "$bare_dup" "" "(8) the bare text of task $padded's brief (stored with a tab, a space, a CR and an LF around it) is refused"
grep -q "task $padded of mission $m5 has the same brief and is assigned" "$WORK/err.txt"||check_failed "(8) the refusal of the bare text names task $padded: [$(head -c 300 "$WORK/err.txt")]"
BRIEF="$TAB$BARE$CR"
tabcr_dup=$(assign "$m5")
expect_eq "$tabcr_dup" "" "(8) the bare text with a tab before and a CR after is refused"
grep -q "task $padded of mission $m5 has the same brief and is assigned" "$WORK/err.txt"||check_failed "(8) the refusal of the tab/CR brief names task $padded: [$(head -c 300 "$WORK/err.txt")]"
expect_eq "$(count_tasks "$m5")" 1 "(8) no task is made by a refused assign"
fi
BRIEF=$BRIEF_SAVED
note "(8) checked: both briefs trimmed of space, tab, CR and LF"
owner_assign(){
capture "$SPAWN_BIN" task assign --mission "$1" --kind ephemeral --worker judge --brief "$BRIEF"
if [ "$status" -eq 0 ];then out|jq -r '.task';else echo "";fi
}
BRIEF="$BRIEF_SAVED (two in flight)"
m6=$(mission_add "212 two in flight")
[ -n "$m6" ]&&[ "$m6" != null ]||harness "the two-in-flight mission was not made"
lowest=$(assign "$m6")
[ -n "$lowest" ]&&[ "$lowest" != null ]||harness "the supervisor's assign in mission $m6 failed: $(err)"
next_owner=$(owner_assign "$m6")
if [ -z "$next_owner" ]||[ "$next_owner" = null ];then
check_failed "(9) the owner's duplicate of task $lowest is assigned: $(err)"
else
two_dup=$(assign "$m6")
expect_eq "$two_dup" "" "(9) the same brief while tasks $lowest and $next_owner are in flight is refused"
grep -q "task $lowest of mission $m6 has the same brief and is assigned" "$WORK/err.txt"||check_failed "(9) the refusal names task $lowest, the lowest id in flight, not $next_owner: [$(head -c 300 "$WORK/err.txt")]"
last_owner=$(owner_assign "$m6")
if [ -z "$last_owner" ]||[ "$last_owner" = null ];then
check_failed "(9) the owner's second duplicate is assigned: $(err)"
else
expect_eq "$(repeats_of "$last_owner")" "$lowest" \
"(9) the owner's second duplicate's record names task $lowest, the lowest id in flight"
fi
fi
BRIEF=$BRIEF_SAVED
note "(9) checked: the lowest id in flight is named"
if [ -s "$WORK/failures" ];then
asserted=1
echo "212: $(wc -l <"$WORK/failures") check(s) failed" >&2
exit 1
fi
echo "212: the supervisor's exact duplicate brief in flight is refused, naming the task; --again and a cancelled task let it through; the owner's is assigned, naming what it repeats"
exit 0
