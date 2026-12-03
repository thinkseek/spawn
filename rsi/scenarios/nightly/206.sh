#!/bin/sh
set -eu
asserted=""
harness(){
echo "206: harness: $*" >&2
exit 2
}
[ -n "${SPAWN_BIN-}" ]&&[ -x "$SPAWN_BIN" ]||harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ]||harness "SPAWN_TEST_DATABASE_URL is required"
controller=$(cd "$(dirname "$0")/../.."&&pwd)
[ -f "$controller/scripts/blackbox/assertions.sh" ]||harness "no $controller/scripts/blackbox/assertions.sh"
for tool in psql git jq od bash sed grep awk curl python3;do
command -v "$tool" >/dev/null 2>&1||harness "$tool is not installed"
done
WORK=$(mktemp -d)||harness "mktemp failed"
trap 'rm -rf "$WORK"' EXIT
real_home=$(getent passwd "$(id -u)"|cut -d: -f6)
HOME=$WORK/home
mkdir -p "$HOME"
[ -z "$real_home" ]||case $HOME/ in "$real_home"/*)harness "HOME $HOME is in the real home $real_home";esac
export HOME
real_runtime=${XDG_RUNTIME_DIR-}
if [ -z "${DBUS_SESSION_BUS_ADDRESS-}" ]&&[ -S "$real_runtime/bus" ];then
DBUS_SESSION_BUS_ADDRESS=unix:path=$real_runtime/bus
export DBUS_SESSION_BUS_ADDRESS
fi
run="$$_$(od -An -N4 -tu4 /dev/urandom|tr -d ' ')"
. "$controller/scripts/blackbox/lib-herdr.sh"
herdr_setup "$WORK" "206"
SPAWN_DB_NAME="bb_206_runs_$run"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL"||harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
database_made=""
loop_pid=""
serve_pid=""
relay_pid=""
stop_world(){
for pid in "$loop_pid" "$serve_pid" "$relay_pid";do
[ -n "$pid" ]||continue
kill "$pid" 2>/dev/null||true
wait "$pid" 2>/dev/null||true
done
loop_pid="" serve_pid="" relay_pid=""
sessions=$(herdr_pane_pids)
server=$(herdr_server_pid)
herdr_kill_server
i=0
while :;do
left=""
[ -z "$server" ]||! kill -0 "$server" 2>/dev/null||left="$left server:$server"
if [ -n "$sessions" ];then
left="$left$(cat /proc/[0-9]*/stat 2>/dev/null|awk -v want=" $(echo $sessions) " '
                { pid = $1; sub(/.*\) /, ""); split($0, f, " ")
                  if (index(want, " " f[4] " ")) printf " %s", pid }')"
fi
[ -n "$left" ]||break
i=$((i+1))
if [ "$i" -ge 50 ];then
break
fi
sleep 0.2
done
printf '%s' "$left" >"$WORK/left" 2>/dev/null||true
for pid in $left;do
kill -KILL "${pid#server:}" 2>/dev/null||true
done
}
cleanup(){
stop_world
herdr_cleanup
if [ -n "$database_made" ];then
sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME" >/dev/null 2>&1||true
fi
chmod -R u+rwX "$WORK" 2>/dev/null||true
rm -rf "$WORK"
}
finish(){
rc=$?
trap - EXIT
set +e
if [ "$rc" -ne 0 ];then
if [ -s "$WORK/loop.log" ];then
echo "206: the loop's last lines:" >&2
tail -n 10 "$WORK/loop.log" >&2
fi
if [ -s "$WORK/engines.log" ];then
echo "206: the engines' starts (ms|resident|execution|start|pid|native):" >&2
cat "$WORK/engines.log" >&2
fi
fi
cleanup
if [ "$rc" -eq 0 ];then exit 0;fi
if [ "$rc" -eq 1 ]&&[ -n "$asserted" ];then exit 1;fi
[ "$rc" -eq 2 ]||echo "206: harness: unexpected exit $rc" >&2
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
expect_eq(){
[ "$1" = "$2" ]||check_failed "$3: expected [$2], got [$1]"
}
cat >"$WORK/gitconfig" <<'EOF'
[user]
	name = bb
	email = bb@localhost
[init]
	defaultBranch = main
[commit]
	gpgsign = false
EOF
GIT_CONFIG_GLOBAL=$WORK/gitconfig
export GIT_CONFIG_GLOBAL
repo=$WORK/repo.git
git init -q --bare --initial-branch=main "$repo"
git init -q --initial-branch=main "$WORK/seed"
printf 'base\n' >"$WORK/seed/README.md"
git -C "$WORK/seed" add -A
git -C "$WORK/seed" commit -qm base
git -C "$WORK/seed" push -q "$repo" main:main
bb_engine >"$WORK/claude" <<'ENGINE'
#!/usr/bin/env bash
native=
settings=
while [ $# -gt 0 ]; do
  case "$1" in
  --resume) native=$2 ;;
  --session-id) native=$2 ;;
  --settings) settings=$2 ;;
  esac
  shift
done
key=$(printf '%s' "$SPAWN_SESSION_ID" | tr -c 'A-Za-z0-9_' '_')
printf '%s' "$settings" >"$BB_WORK/settings-$key.json"
dir=$BB_PROJECTS/$(printf '%s' "$PWD" | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$dir"
transcript=$dir/$native.jsonl
count=0
line() {
  count=$((count + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" "$native" "$1" \
    >>"$transcript"
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0
while :; do
  if bb_read_line typed; then
    printf '%s\n' "$typed" >>"$BB_WORK/typed-$key.log"
    printf 'you: %s\n' "$typed"
    if [ "$pending" = 0 ]; then
      line '"type":"user","message":{"role":"user","content":"prompt"}'
    fi
    pending=1
  elif [ "$pending" = 1 ]; then
    printf '\nidle\n❯ '
    sleep 1
    line '"type":"system","subtype":"turn_duration","durationMs":1'
    pending=0
  fi
done
ENGINE
chmod 755 "$WORK/claude"
for name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_JUDGE_MODEL SPAWN_MODEL_RELAY SPAWN_GATE \
SPAWN_DISPATCH SPAWN_SUPERVISOR CLAUDE_CONFIG_DIR SPAWN_CHEAP_MODEL SPAWN_SMALL_MODEL \
SPAWN_MODEL_PRICES SPAWN_API_TOKEN SPAWN_ENVELOPE SPAWN_SLICE http_proxy https_proxy \
HTTP_PROXY HTTPS_PROXY;do
unset "$name" 2>/dev/null||true
done
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_GIT_REPO=$repo
SPAWN_WORKSPACE_ROOT=$WORK/ws
SPAWN_CLAUDE_PROGRAM=$WORK/claude
SPAWN_CLAUDE_PROJECTS=$WORK/projects
BB_PROJECTS=$SPAWN_CLAUDE_PROJECTS
BB_WORK=$WORK
SPAWN_WORKER=worker-bb
SPAWN_LOOP_INTERVAL_MS=300
SPAWN_ALERT_CHECK_SECS=2
SPAWN_ALERT_MISSION_IDLE_SECS=8
SPAWN_RECOVER_BACKOFF_SECS=1
SPAWN_STALL_ACTIVITY_SECS=1800
SPAWN_STALL_DELIVERY_SECS=1800
SPAWN_STALL_REVIEW_SECS=1800
SPAWN_STALL_GATE_SECS=1800
SPAWN_STALL_LANDING_SECS=1800
SPAWN_STALL_STOP_SECS=1800
SPAWN_STALL_HALTED_SECS=1800
SPAWN_MISSION_FILE=$WORK/mission.md
SPAWN_DISK_WARN_GB=0
SPAWN_DISK_FLOOR_GB=0
SPAWN_SUPERVISOR=1
export SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_WORKSPACE_ROOT SPAWN_CLAUDE_PROGRAM \
SPAWN_CLAUDE_PROJECTS BB_PROJECTS BB_WORK SPAWN_WORKER \
SPAWN_LOOP_INTERVAL_MS SPAWN_ALERT_CHECK_SECS SPAWN_ALERT_MISSION_IDLE_SECS \
SPAWN_RECOVER_BACKOFF_SECS SPAWN_STALL_ACTIVITY_SECS SPAWN_STALL_DELIVERY_SECS \
SPAWN_STALL_REVIEW_SECS SPAWN_STALL_GATE_SECS SPAWN_STALL_LANDING_SECS \
SPAWN_STALL_STOP_SECS SPAWN_STALL_HALTED_SECS SPAWN_MISSION_FILE \
SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB SPAWN_SUPERVISOR
cat >"$WORK/relay.py" <<'RELAY'
import os, socket, sys
work = sys.argv[1]
server = socket.socket()
server.bind(("127.0.0.1", 0))
server.listen(16)
with open(os.path.join(work, "relay.port.partial"), "w") as f:
    f.write(str(server.getsockname()[1]))
os.rename(os.path.join(work, "relay.port.partial"), os.path.join(work, "relay.port"))
while True:
    connection, _ = server.accept()
    connection.close()
RELAY
python3 "$WORK/relay.py" "$WORK" >"$WORK/relay.log" 2>&1&
relay_pid=$!
tries=0
until [ -s "$WORK/relay.port" ];do
tries=$((tries+1))
[ "$tries" -lt 100 ]||harness "the fake model relay did not start: $(head -c 300 "$WORK/relay.log")"
sleep 0.1
done
SPAWN_MODEL_RELAY=http://127.0.0.1:$(cat "$WORK/relay.port")
SPAWN_SMALL_MODEL=bb-206-small
export SPAWN_MODEL_RELAY SPAWN_SMALL_MODEL
mkdir -p "$SPAWN_WORKSPACE_ROOT" "$WORK/ctl/scenarios" "$WORK/ctl/backlog" "$WORK/web"
: >"$SPAWN_MISSION_FILE"
: >"$WORK/engines.log"
printf '<!doctype html><title>spawn</title>\n' >"$WORK/web/index.html"
tries=0
while :;do
capture "$SPAWN_BIN" init-db
[ "$status" -eq 0 ]&&break
tries=$((tries+1))
[ "$tries" -lt 5 ]||harness "init-db failed $tries times: $(err)"
sleep 1
done
now(){ date +%s;}
q(){ scalar "$1";}
note(){ echo "206: $*" >&2;}
wait_until(){
limit=$1
shift
deadline=$(($(now)+limit))
until "$@";do
[ "$(now)" -lt "$deadline" ]||return 1
sleep 0.5
done
}
record(){
id=$(psql -d "$SPAWN_DB_NAME" -tA -v ON_ERROR_STOP=1 -c "select spawn_control_record('$1'::jsonb)" 2>"$WORK/rec.err"|head -n 1)
case "$id" in ''|*[!0-9]*)harness "writing $1 failed: $(head -c 300 "$WORK/rec.err")";esac
echo "$id"
}
objective_assign(){
psql -d "$SPAWN_DB_NAME" -tA -v ON_ERROR_STOP=1 \
-c "select spawn_objective_assign($1, $2, '$WORK/ctl/scenarios/$2.sh', 'Objective $2 of 206 mission $1', null)" 2> \
"$WORK/assign.err"|head -n 1||true
}
task_state(){ q "select state from mission_tasks where id = $1";}
delivered(){ [ "$(task_state "$1")" = delivered ];}
worker_typed(){
for f in "$WORK"/typed-*.log;do
[ -f "$f" ]||continue
grep -qi "task #$t1\b" "$f"&&{
worker_key=${f#"$WORK"/typed-}
worker_key=${worker_key%.log}
return 0
}
done
return 1
}
capture "$SPAWN_BIN" resident propose --name bbone --charter "Owns the 206 work."
[ "$status" -eq 0 ]||harness "resident propose failed: $(err)"
capture "$SPAWN_BIN" resident approve --name bbone
[ "$status" -eq 0 ]||harness "resident approve failed: $(err)"
record '{"type":"mission.added","id":1,"text":"206 mission 1","origin":"human","sources":[]}' >/dev/null
record "{\"type\":\"mission.configured\",\"id\":1,\"accept\":\"gate\",\"gate\":\"$WORK/ctl/scenarios\",\"objectives\":{\"backlog\":\"$WORK/ctl/backlog\",\"resident\":\"bbone\",\"workers\":1}}" >/dev/null
t1=$(objective_assign 1 1)
[ -n "$t1" ]||harness "spawn_objective_assign failed: $(head -c 300 "$WORK/assign.err")"
"$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1&
loop_pid=$!
wait_until 90 delivered "$t1"||harness "task #$t1 was not delivered within 90 s (it is $(task_state "$t1"))"
worker_key=""
wait_until 30 worker_typed||{
for f in "$WORK"/typed-*.log "$WORK"/settings-*.json;do [ -f "$f" ]&&echo "206: seen ${f#"$WORK"/}: $(head -c 160 "$f"|tr '\n' ' ')" >&2;done
harness "no engine was typed task #$t1 within 30 s of its delivery"
}
resident_key=$(printf '%s' session_resident_bbone|tr -c 'A-Za-z0-9_' '_')
supervisor_key=session_supervisor
supervisor_started(){ [ -s "$WORK/settings-$supervisor_key.json" ];}
wait_until 60 supervisor_started||harness "the supervisor's engine was not started within 60 s of the loop's start"
keys=$(printf '%s\n%s\n%s\n' "$worker_key" "$resident_key" "$supervisor_key"|sort -u)
for key in $keys;do
[ -s "$WORK/settings-$key.json" ]||harness "the engine of $key was handed no --settings"
jq -e 'type == "object"' "$WORK/settings-$key.json" >/dev/null 2>&1||harness "the engine of $key was handed --settings that are no JSON object: $(head -c 300 "$WORK/settings-$key.json")"
done
note "engines: the task went to $worker_key; the resident is $resident_key; the supervisor is $supervisor_key"
relayed=$keys
kill "$relay_pid" 2>/dev/null||true
wait "$relay_pid" 2>/dev/null||true
relay_pid=""
record '{"type":"mission.added","id":2,"text":"206 ephemeral worker","origin":"human","sources":[]}' >/dev/null
mission2=2
capture "$SPAWN_BIN" task assign --mission "$mission2" --kind ephemeral --worker eph \
--brief "Do the 206 task and report."
[ "$status" -eq 0 ]||harness "task assign (eph) failed: $(err)"
t2=$(q "select max(id) from mission_tasks where mission_id = $mission2")
eph_session=$(q "select session_id from mission_tasks where id = $t2")
[ -n "$eph_session" ]||harness "task $t2 names no session"
eph_key=$(printf '%s' "$eph_session"|tr -c 'A-Za-z0-9_' '_')
eph_typed(){ grep -qi "task #$t2\b" "$WORK/typed-$eph_key.log" 2>/dev/null;}
wait_until 90 eph_typed||harness "task #$t2 was not typed into the ephemeral worker $eph_session within 90 s (it is $(task_state "$t2"))"
[ -s "$WORK/settings-$eph_key.json" ]||harness "the engine of $eph_key was handed no --settings"
keys="$keys
$eph_key"
note "the relay stopped; the ephemeral worker is $eph_key"
for f in "$WORK"/settings-*.json;do
[ -f "$f" ]||continue
key=${f#"$WORK"/settings-}
key=${key%.json}
case " $(printf '%s' "$keys"|tr '\n' ' ') " in *" $key "*);;*)keys="$keys
$key";esac
done
started=0
for key in $keys;do
started=$((started+1))
expect_eq "$(jq -r '.crossSessionInbound // "unset"' "$WORK/settings-$key.json")" refuse \
"(1) crossSessionInbound in the --settings handed to the engine of $key"
done
note "(1) checked: $started engines"
for key in $relayed;do
f=$WORK/settings-$key.json
expect_eq "$(jq -r '.env.ANTHROPIC_BASE_URL // "unset"' "$f")" "$SPAWN_MODEL_RELAY" \
"(2) the model relay handed to the engine of $key"
expect_eq "$(jq -r '.env.ANTHROPIC_DEFAULT_HAIKU_MODEL // "unset"' "$f")" bb-206-small \
"(2) the small model handed to the engine of $key"
done
expect_eq "$(jq -r '.env // "unset"' "$WORK/settings-$eph_key.json")" unset \
"(2) env handed to the ephemeral worker started with the relay down"
for key in $keys;do
f=$WORK/settings-$key.json
expect_eq "$(jq -r '(.permissions.deny // []) | length > 0' "$f")" true \
"(2) a permissions.deny list handed to the engine of $key"
expect_eq "$(jq -r '.skipDangerousModePermissionPrompt' "$f")" true \
"(2) skipDangerousModePermissionPrompt handed to the engine of $key"
done
note "(2) checked: the relay, the deny list and the prompt skip"
grep -qi "task #$t1\b" "$WORK/typed-$worker_key.log"||check_failed "(3) task #$t1 was not typed into the engine of $worker_key"
eph_typed||check_failed "(3) task #$t2 was not typed into the ephemeral worker $eph_key"
say(){
capture "$SPAWN_BIN" submit --principal bb-harness --agent "$1" --session "$2" \
--key "bb-206-$run-$2" --action "{\"type\":\"input\",\"text\":\"BB:SAY $3\"}"
[ "$status" -eq 0 ]||harness "submit of a line to $2 failed: $(err)"
}
said(){
grep -qF "BB:SAY $2" "$WORK/typed-$1.log" 2>/dev/null
}
say agent_supervisor session_supervisor "206 to the supervisor"
say agent_resident_bbone session_resident_bbone "206 to the resident"
wait_until 30 said "$supervisor_key" "206 to the supervisor"||check_failed "(3) a line submitted to the supervisor was not typed into its engine within 30 s"
wait_until 30 said "$resident_key" "206 to the resident"||check_failed "(3) a line submitted to the resident was not typed into its engine within 30 s"
note "(3) checked: the two tasks and two submitted lines were typed in"
stop_world
jobs -p >"$WORK/jobs.left"
alive=""
while IFS= read -r job;do
if [ -n "$job" ]&&kill -0 "$job" 2>/dev/null;then alive="$alive job:$job";fi
done <"$WORK/jobs.left"
[ ! -s "$WORK/left" ]||alive="$alive$(cat "$WORK/left")"
[ -z "$alive" ]||check_failed "(4) processes outlive the scenario 10 s after its end:$alive"
if [ -s "$WORK/failures" ];then
asserted=1
echo "206: $(wc -l <"$WORK/failures"|tr -d ' ') check(s) failed" >&2
exit 1
fi
echo "206: every engine (the supervisor, the resident, an ephemeral worker started with the relay down) is handed crossSessionInbound refuse beside its relay or none and its deny list, and Spawn's typed input still lands"
exit 0
