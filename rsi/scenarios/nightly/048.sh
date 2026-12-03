#!/bin/sh
set -eu
asserted=""
harness(){
echo "048: harness: $*" >&2
exit 2
}
[ -n "${SPAWN_BIN-}" ]&&[ -x "$SPAWN_BIN" ]||harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ]||harness "SPAWN_TEST_DATABASE_URL is required"
controller=$(cd "$(dirname "$0")/../.."&&pwd)
[ -f "$controller/scripts/blackbox/assertions.sh" ]||harness "no $controller/scripts/blackbox/assertions.sh"
for tool in psql git jq od bash sed grep awk curl node;do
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
SPAWN_DB_NAME="bb_048_backfill_$run"
. "$controller/scripts/blackbox/lib-herdr.sh"
herdr_setup "$WORK" "048"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL"||harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
database_made=""
loop_pid=""
serve_pid=""
stop_loop(){
if [ -n "$loop_pid" ];then
kill "$loop_pid" 2>/dev/null||true
wait "$loop_pid" 2>/dev/null||true
loop_pid=""
fi
}
cleanup(){
stop_loop
if [ -n "$serve_pid" ];then
kill "$serve_pid" 2>/dev/null||true
wait "$serve_pid" 2>/dev/null||true
fi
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
echo "048: the loop's last lines:" >&2
tail -n 15 "$WORK/loop.log" >&2
fi
if [ -s "$WORK/serve.log" ];then
echo "048: serve's last lines:" >&2
tail -n 5 "$WORK/serve.log" >&2
fi
if [ -s "$WORK/turns.log" ];then
echo "048: the engines' turns (time, agent, execution, plan):" >&2
cat "$WORK/turns.log" >&2
fi
if [ -s "$WORK/cost-7d.json" ];then
echo "048: the last 7 d answer (first 1500 bytes):" >&2
head -c 1500 "$WORK/cost-7d.json" >&2
echo >&2
fi
if [ -n "$database_made" ];then
echo "048: the tasks (id, mission, state, agent):" >&2
psql -d "$SPAWN_DB_NAME" -tA -c "select id, mission_id, state, agent_id
                from mission_tasks order by id" >&2 2>/dev/null||true
echo "048: the alerts (key, kind, subject, state, text):" >&2
psql -d "$SPAWN_DB_NAME" -tA -c "select key, kind, subject, state, left(coalesce(text, ''), 120)
                from spawn_alerts where not notice order by fired_at_ms" >&2 2>/dev/null||true
fi
fi
cleanup
if [ "$rc" -eq 0 ];then exit 0;fi
if [ "$rc" -eq 1 ]&&[ -n "$asserted" ];then exit 1;fi
[ "$rc" -eq 2 ]||echo "048: harness: unexpected exit $rc" >&2
exit 2
}
trap finish EXIT
trap 'exit 130' INT TERM
sh "$controller/scripts/blackbox/scenario-db.sh" sweep "${SPAWN_DB_NAME%"$run"}" >/dev/null 2>&1||true
psql -d postgres -tA -c "create database $SPAWN_DB_NAME" >/dev/null 2>&1||harness "cannot create the scenario database"
database_made=1
. "$controller/scripts/blackbox/assertions.sh"
fail(){
if ! psql -d "$SPAWN_DB_NAME" -tA -c 'select 1' >/dev/null 2>&1;then
harness "the database is unreachable (while checking: $*)"
fi
asserted=1
echo "blackbox: $*" >&2
exit 1
}
tree=$(pwd)
[ -f "$tree/web/package.json" ]&&[ -d "$tree/web/src" ]||harness "run from the tree under test: no web/src under $tree"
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
while [ $# -gt 0 ]; do
  case "$1" in --resume | --session-id) native=${2-}; shift;; esac
  shift
done
agent=$SPAWN_AGENT_ID
dir=$BB_PROJECTS/$(printf '%s' "$PWD" | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$dir"
transcript=$dir/$native.jsonl
count=0
stamp() { date -u -d "@$(( $(date +%s) - $1 ))" +%Y-%m-%dT%H:%M:%S.000Z; }
line() { # <timestamp> <rest>
  count=$((count + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$1" "$native" "$2" >>"$transcript"
}
message() { # <model> <in> <out> <cache write> <cache read> <age>
  id="msg_${SPAWN_EXECUTION_ID}_$count"
  at=$(stamp "$6")
  usage="\"usage\":{\"input_tokens\":$2,\"cache_creation_input_tokens\":$4,\"cache_read_input_tokens\":$5,\"output_tokens\":$3}"
  for block in first second; do
    line "$at" "\"type\":\"assistant\",\"message\":{\"id\":\"$id\",\"model\":\"$1\",\"role\":\"assistant\",\"type\":\"message\",\"content\":[{\"type\":\"text\",\"text\":\"$block block\"}],$usage}"
  done
}
turn() {
  name=$(printf '%s' "$typed_all" | sed -n 's/.*BB:PLAN:\([a-z0-9]*\).*/\1/p' | head -n 1)
  typed_all=
  plan=$BB_WORK/ctl/$name.plan
  if [ -z "$name" ] || [ ! -f "$plan" ]; then
    line "$(stamp 0)" '"type":"system","subtype":"turn_duration","durationMs":1'
    printf '\nidle\n❯ '
    return
  fi
  while read -r model in out cw cr age; do
    [ -n "$model" ] || continue
    message "$model" "$in" "$out" "$cw" "$cr" "$age"
  done <"$plan"
  id="toolu_${SPAWN_EXECUTION_ID}_$count"
  line "$(stamp 0)" "\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"$id\",\"name\":\"Bash\",\"input\":{}}],\"stop_reason\":\"tool_use\"}"
  printf 'done\n' >result.txt
  sleep 0.3
  line "$(stamp 0)" "\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$id\",\"content\":\"ok\"}]}"
  mkdir -p .spawn
  printf '## Outcome\ndone\n## What changed\nresult.txt\n## Open issues\nnone\n' >.spawn/report.md
  line "$(stamp 0)" '"type":"system","subtype":"turn_duration","durationMs":1'
  printf '%s %s %s %s\n' "$(date +%s%3N)" "$agent" "$SPAWN_EXECUTION_ID" "$name" >>"$BB_WORK/turns.log"
  printf '\nidle\n❯ '
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0
typed_all=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    typed_all="$typed_all $typed"
    if [ "$pending" = 0 ]; then
      line "$(stamp 0)" '"type":"user","message":{"role":"user","content":"prompt"}'
    fi
    pending=1
  elif [ "$pending" = 1 ]; then
    pending=0
    turn
  fi
done
ENGINE
chmod 755 "$WORK/claude"
for name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_JUDGE_MODEL SPAWN_MODEL_RELAY SPAWN_GATE \
SPAWN_DISPATCH SPAWN_SUPERVISOR CLAUDE_CONFIG_DIR SPAWN_CHEAP_MODEL SPAWN_SMALL_MODEL \
SPAWN_MODEL_PRICES SPAWN_API_TOKEN http_proxy https_proxy HTTP_PROXY HTTPS_PROXY;do
unset "$name" 2>/dev/null||true
done
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_GIT_REPO=$repo
SPAWN_WORKSPACE_ROOT=$WORK/ws
SPAWN_WORKSPACE_ROOT=$WORK/ws
SPAWN_CLAUDE_PROGRAM=$WORK/claude
SPAWN_CLAUDE_PROJECTS=$WORK/projects
BB_PROJECTS=$SPAWN_CLAUDE_PROJECTS
BB_WORK=$WORK
SPAWN_WORKER=worker-bb
SPAWN_LOOP_INTERVAL_MS=300
PRICES='{"bb-model-x":{"input":3,"output":15,"cache_write":3.75,"cache_read":0.3},"bb-model-y":{"input":1,"output":5,"cache_write":1.25,"cache_read":0.1}}'
SPAWN_MODEL_PRICES=$PRICES
SPAWN_ALERT_CHECK_SECS=2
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
export SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_WORKSPACE_ROOT SPAWN_CLAUDE_PROGRAM \
SPAWN_CLAUDE_PROJECTS BB_PROJECTS BB_WORK SPAWN_WORKER \
SPAWN_LOOP_INTERVAL_MS SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB SPAWN_MODEL_PRICES SPAWN_ALERT_CHECK_SECS \
SPAWN_MISSION_FILE SPAWN_STALL_ACTIVITY_SECS SPAWN_STALL_DELIVERY_SECS \
SPAWN_STALL_REVIEW_SECS SPAWN_STALL_GATE_SECS SPAWN_STALL_LANDING_SECS \
SPAWN_STALL_STOP_SECS SPAWN_STALL_HALTED_SECS
mkdir -p "$SPAWN_WORKSPACE_ROOT" "$WORK/ctl"
: >"$SPAWN_MISSION_FILE"
: >"$WORK/turns.log"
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
day=$(date -u +%F)
same_day(){
[ "$(date -u +%F)" = "$day" ]||harness "the UTC day changed during the run ($day to $(date -u +%F)); run it again"
}
start_loop(){
"$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1&
loop_pid=$!
}
wait_until(){
limit=$1
shift
deadline=$(($(now)+limit))
until "$@";do
[ "$(now)" -lt "$deadline" ]||return 1
sleep 0.5
done
}
reported(){ [ "$(q "select state from mission_tasks where id = $1")" = reported ];}
assign(){
printf '%s\n' "$3" >"$WORK/ctl/$1.plan"
capture "$SPAWN_BIN" task assign --mission "$2" --kind ephemeral --worker "$1" \
--brief "BB:PLAN:$1 Do the 048 task and report."
[ "$status" -eq 0 ]||harness "task assign ($1) failed: $(err)"
task=$(q "select max(id) from mission_tasks where mission_id = $2")
agent=$(q "select agent_id from mission_tasks where id = $task")
[ -n "$task" ]&&[ -n "$agent" ]||harness "task assign ($1) made no task with an agent"
eval "task_$1=\$task agent_$1=\$agent"
}
get(){ bb_http "$2" --noproxy '*' "$base$1";}
cost(){
code=$(get "/api/cost?window=$1" "$WORK/cost-$1.json")
[ "$code" = 200 ]||fail "$2 GET /api/cost?window=$1 answered $code: $(head -c 300 "$WORK/cost-$1.json" 2>/dev/null)"
jq -e 'type == "object"' "$WORK/cost-$1.json" >/dev/null 2>&1||fail "$2 GET /api/cost?window=$1 answered no JSON object: $(head -c 300 "$WORK/cost-$1.json")"
}
j(){ jq -r "$2" "$WORK/cost-$1.json";}
near(){ awk -v a="$1" -v b="$2" 'BEGIN { d = a - b; if (a == "" || a == "null") exit 1; exit !(d <= 0.000001 && d >= -0.000001) }';}
assert_usd(){
near "$1" "$2"||fail "$3: \$$1, expected \$$2"
}
usd_of(){ j "$1" "[.$2[] | select((.$3 | tostring) == \"$4\") | .usd] | if length == 1 then .[0] else \"none\" end";}
task_usd(){
code=$(get "/api/cost?window=7d" "$WORK/wait.json")
[ "$code" = 200 ]||return 1
jq -r "[.tasks[]? | select((.task | tostring) == \"$1\") | .usd][0] // \"none\"" "$WORK/wait.json" 2>/dev/null
}
costs(){ near "$(task_usd "$1")" "$2";}
alerts_for(){ q "select count(*) from spawn_alerts where kind = 'cost_budget' and subject = 'mission #$1'";}
for name in A B;do
capture "$SPAWN_BIN" mission add --text "048 cost mission $name"
[ "$status" -eq 0 ]||harness "mission add failed: $(err)"
id=$(jq -r .mission "$WORK/out.txt")
[ -n "$id" ]&&[ "$id" != null ]||harness "mission add printed no id: $(out)"
eval "mission_$name=\$id"
done
web=$WORK/web
mkdir -p "$web"
printf '<!doctype html><title>spawn</title>\n' >"$web/index.html"
start_serve(){
: >"$WORK/serve.log"
"$SPAWN_BIN" serve --address "127.0.0.1:0" --web "$web" >>"$WORK/serve.log" 2>&1&
serve_pid=$!
port=""
i=0
while [ "$i" -lt 100 ];do
i=$((i+1))
port=$(sed -n 's#^serve: http://[^ ]*:\([0-9][0-9]*\) .*#\1#p' "$WORK/serve.log" 2>/dev/null|head -n 1)
[ -n "$port" ]&&break
sleep 0.1
done
[ -n "$port" ]||harness "serve did not start: $(head -c 400 "$WORK/serve.log")"
base="http://127.0.0.1:$port"
ready=$(curl -sS --noproxy '*' -o /dev/null -w '%{http_code}' "$base/" 2>"$WORK/ready.err")||true
[ "$ready" = 200 ]||harness "serve (pid $serve_pid) named port $port and GET / there answered [$ready]: $(head -c 300 "$WORK/ready.err")"
}
stop_serve(){
kill "$serve_pid" 2>/dev/null||true
wait "$serve_pid" 2>/dev/null||true
serve_pid=""
}
start_loop
start_serve
code=$(get /api/missions "$WORK/missions.json")
[ "$code" = 200 ]||harness "GET /api/missions answered $code: $(head -c 300 "$WORK/missions.json")"
archive=$SPAWN_WORKSPACE_ROOT/.transcripts
archived(){
find "$archive/$1" -name '*.jsonl' -type f -exec cat {} + 2>/dev/null|jq -rs '
        [.[] | select(.type == "assistant" and .message.id != null and .message.usage != null)
         | {id: .message.id, model: .message.model,
            at: (((.timestamp[0:19] + "Z") | fromdateiso8601) * 1000 + (.timestamp[20:23] | tonumber)),
            t: [.message.usage.input_tokens // 0, .message.usage.output_tokens // 0,
                .message.usage.cache_creation_input_tokens // 0, .message.usage.cache_read_input_tokens // 0]}]
        | group_by(.id)
        | map({id: .[0].id, model: (sort_by(.at)[0].model), at: (map(.at) | min),
               t: [range(4) as $k | (map(.t[$k]) | max)]})
        | .[] | "\(.id) \(.at) \(.model) \(.t | map(tostring) | join(" "))"'
}
archive_tokens(){
archived "$1"|awk -v s="$2" -v u="$3" '
        $2 >= s && $2 < u { i += $4; o += $5; w += $6; r += $7 }
        END { printf "%d %d %d %d\n", i, o, w, r }'
}
message_at(){
archived "$1"|awk -v m="$2" -v i="$3" '$3 == m && $4 == i { print $2; exit }'
}
message_id(){
archived "$1"|awk -v m="$2" -v i="$3" '$3 == m && $4 == i { print $1; exit }'
}
minute(){ date -u -d "@$(($1/1000))" '+%Y-%m-%d %H:%M';}
ended(){ [ "$(q "select count(*) from agent_executions where agent_id = '$1' and ended_at_ms is null")" = 0 ];}
archived_count(){
[ "$(archived "$1"|wc -l)" -ge "$2" ]
}
figures(){
for w in 24h 7d;do
jq -r --arg w "$w" '
            "\($w) total \(.total.usd) \(.total.unpriced_tokens) \(.total.tokens | [.input, .output, .cache_write, .cache_read] | map(tostring) | join(" "))",
            (.missions[] | "\($w) mission \(.mission) \(.usd) \(.tokens | [.input, .output, .cache_write, .cache_read] | map(tostring) | join(" "))"),
            (.tasks[] | "\($w) task \(.task) \(.usd) \(.tokens | [.input, .output, .cache_write, .cache_read] | map(tostring) | join(" "))"),
            (.agents[] | "\($w) agent \(.agent) \(.usd) \(.tokens | [.input, .output, .cache_write, .cache_read] | map(tostring) | join(" "))")' \
"$WORK/cost-$w.json"|sort
done
}
assign h1 "$mission_A" "bb-model-x 100000 10000 0 0 0
bb-model-x 1000000 0 0 0 172800
bb-model-y 500000 0 0 0 950400"
assign h2 "$mission_B" "bb-model-x 10000 2000 0 0 0
bb-model-y 200000 40000 0 0 0
bb-model-z 5000 500 0 0 0"
for label in h1 h2;do
eval "task=\$task_$label agent=\$agent_$label"
wait_until 150 reported "$task"||harness "the task of worker $label was not reported within 150 s ($(q "select state from mission_tasks where id = $task"))"
wait_until 30 archived_count "$agent" 3||harness "worker $label's three messages were not archived within 30 s of its report ($(archived "$agent"|wc -l))"
capture "$SPAWN_BIN" task cancel --id "$task"
[ "$status" -eq 0 ]||harness "task cancel ($label) failed: $(err)"
wait_until 30 ended "$agent"||harness "worker $label's execution did not end within 30 s of its task's cancel"
done
wait_until 30 costs "$task_h2" 0.46||harness "h2's task does not cost \$0.46 within 30 s (041's recording): $(task_usd "$task_h2")"
h2_x=$(message_id "$agent_h2" bb-model-x 10000)
h2_y_at=$(message_at "$agent_h2" bb-model-y 200000)
h2_z_at=$(message_at "$agent_h2" bb-model-z 5000)
h1_old_at=$(message_at "$agent_h1" bb-model-y 500000)
[ -n "$h2_x" ]&&[ -n "$h2_y_at" ]&&[ -n "$h2_z_at" ]&&[ -n "$h1_old_at" ]||harness "the archive lacks a message of h1 or h2: $(archived "$agent_h1"|tr '\n' ';') $(archived "$agent_h2"|tr '\n' ';')"
kept_since=$h2_y_at
[ "$h2_z_at" -ge "$kept_since" ]||kept_since=$h2_z_at
stop_loop
stop_serve
psql -d "$SPAWN_DB_NAME" -v ON_ERROR_STOP=1 -q -c "
    delete from spawn_cost_messages where agent_id = '$agent_h1' or message_id = '$h2_x';
    delete from spawn_events where event_name = 'model.usage'
       and (agent_id = '$agent_h1' or kind -> 'detail' ->> 'message_id' = '$h2_x');" >/dev/null 2>&1||harness "cannot remove h1's and h2's first message's usage records"
[ "$(q "select count(*) from spawn_events where event_name = 'model.usage' and agent_id = '$agent_h2'")" -ge 2 ]||harness "h2's kept messages have no model.usage events left"
start_serve
cost 24h "(1)"
cost 7d "(1)"
assert_usd "$(j 7d .total.usd)" 0.40 "(1) the 7 d total with h1's and h2's first message's usage records removed (h2's kept \$0.40 only)"
assert_eq "$(j 7d .total.unpriced_tokens)" 5500 "(1) the 7 d unpriced tokens before history is counted"
assert_eq "$(j 7d '.counted_since_ms | tostring')" "$kept_since" \
"(1) the 7 d answer's counted_since_ms (the earliest message the record holds: h2's kept messages, $(minute "$kept_since") UTC)"
assert_eq "$(j 24h '.counted_since_ms | tostring')" "$kept_since" "(1) the 24 h answer's counted_since_ms"
cp "$WORK/cost-24h.json" "$WORK/before-24h.json"
cp "$WORK/cost-7d.json" "$WORK/before-7d.json"
start_loop
all_counted(){ near "$(task_usd "$task_h1")" 3.45;}
wait_until 30 all_counted||fail "(2) h1's task, whose messages are only in the archive, costs $(task_usd "$task_h1") over 7 d 30 s after the loop started, not \$3.45: the loop counts what the archive holds and the cost record lacks"
cost 24h "(2)"
cost 7d "(2)"
assert_usd "$(j 24h .total.usd)" 0.91 '(2) the 24 h total once history is counted (h1 $0.45, h2 $0.46)'
assert_usd "$(j 7d .total.usd)" 3.91 "(2) the 7 d total once history is counted (h1 \$3.45, h2 \$0.46; h1's 11-day message in neither)"
assert_usd "$(usd_of 24h missions mission "$mission_A")" 0.45 "(2) mission A's 24 h cost"
assert_usd "$(usd_of 7d missions mission "$mission_A")" 3.45 "(2) mission A's 7 d cost"
assert_usd "$(usd_of 7d missions mission "$mission_B")" 0.46 "(2) mission B's 7 d cost (h2's removed message counted again, once)"
assert_usd "$(usd_of 7d tasks task "$task_h2")" 0.46 "(2) h2's task's 7 d cost"
assert_usd "$(usd_of 7d agents agent "$agent_h1")" 3.45 "(2) h1's 7 d cost"
assert_usd "$(usd_of 24h tasks task "$task_h1")" 0.45 "(2) h1's task's 24 h cost"
h1_runs=$(q "select string_agg(execution_id, ' ') from agent_executions where agent_id = '$agent_h1'")
listed=$(j 7d "[.executions[]? | select(.agent == \"$agent_h1\")] | if length == 1 then \"\(.[0].execution) \(.[0].usd) \(.[0].task)\" else \"none\" end")
[ "${listed%% *}" = "$h1_runs" ]||fail "(2) the 7 d answer's executions of h1 [$listed] are not its one execution $h1_runs: $(j 7d "[.executions[]? | select(.agent == \"$agent_h1\")]"|tr -d '\n ')"
rest=${listed#* }
assert_usd "${rest%% *}" 3.45 "(2) h1's execution's 7 d cost"
assert_eq "${rest#* }" "$task_h1" "(2) the task of h1's execution (its messages timed before the task count for it)"
assert_eq "$(j 7d .total.unpriced_tokens)" 5500 "(2) the 7 d unpriced tokens"
assert_eq "$(j 7d '.counted_since_ms | tostring')" "$h1_old_at" \
"(2) counted_since_ms once history is counted: h1's 11-day message's time ($(minute "$h1_old_at") UTC)"
since7=$(j 7d .since_ms)
until7=$(j 7d .until_ms)
for agent in "$agent_h1" "$agent_h2";do
assert_eq "$(j 7d "[.agents[] | select(.agent == \"$agent\") | .tokens | [.input, .output, .cache_write, .cache_read] | map(tostring) | join(\" \")][0] // \"none\"")" \
"$(archive_tokens "$agent" "$since7" "$until7")" "(2) $agent's 7 d tokens against a recount of the archive over the answer's window"
done
assign l1 "$mission_A" "bb-model-x 50000 0 0 0 0"
wait_until 150 reported "$task_l1"||harness "the task of worker l1 was not reported within 150 s ($(q "select state from mission_tasks where id = $task_l1"))"
wait_until 30 costs "$task_l1" 0.15||fail "(3) l1's task does not cost \$0.15 within 30 s of its report: $(task_usd "$task_l1")"
wait_until 30 archived_count "$agent_l1" 1||harness "l1's message was not archived within 30 s"
sleep 5
cost 24h "(3)"
cost 7d "(3)"
assert_usd "$(j 24h .total.usd)" 1.06 '(3) the 24 h total after l1 (its $0.15 once: recorded live and archived)'
assert_usd "$(j 7d .total.usd)" 4.06 "(3) the 7 d total after l1"
for agent in "$agent_h1" "$agent_h2" "$agent_l1";do
assert_eq "$(j 7d "[.agents[] | select(.agent == \"$agent\") | .tokens | [.input, .output, .cache_write, .cache_read] | map(tostring) | join(\" \")][0] // \"none\"")" \
"$(archive_tokens "$agent" "$(j 7d .since_ms)" "$(j 7d .until_ms)")" "(3) $agent's 7 d tokens against a recount of the archive"
done
figures >"$WORK/figures-3.txt"
h1_native=$(find "$archive/$agent_h1" -name '*.jsonl' ! -name '*.*.jsonl' -type f|head -n 1)
[ -n "$h1_native" ]||harness "no archived transcript of h1 under $archive/$agent_h1"
cp "$h1_native" "${h1_native%.jsonl}.1.jsonl"
for round in 1 2;do
stop_loop
start_loop
sleep 10
cost 24h "(4)"
cost 7d "(4)"
figures >"$WORK/figures-4.txt"
if ! cmp -s "$WORK/figures-3.txt" "$WORK/figures-4.txt";then
fail "(4) after a second archived copy of h1's transcript and restart $round of the loop, the figures changed (was, now): $(diff "$WORK/figures-3.txt" "$WORK/figures-4.txt"|grep '^[<>]'|head -n 6|tr '\n' ' ')"
fi
done
[ -f "$tree/web/src/cost.ts" ]||fail "(5) there is no web/src/cost.ts"
cat >"$WORK/since.test.mjs" <<'TEST'
// costView's `since`: the window starts before the earliest counted message.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const env = process.env;
const { costView } = await import(pathToFileURL(`${env.BB_TREE}/web/src/cost.ts`).href);
const read = (name) => JSON.parse(readFileSync(`${env.BB_WORK}/${name}.json`, "utf8"));

test("before history is counted, both windows say since when", () => {
  for (const name of ["before-24h", "before-7d"]) {
    assert.equal(costView(read(name)).since, `Counted since ${env.BB_KEPT} UTC`, name);
  }
});

test("once it is, neither does", () => {
  for (const name of ["cost-24h", "cost-7d"]) {
    assert.equal(costView(read(name)).since, null, name);
  }
});

test("the rule, on its own", () => {
  const answer = { ...read("cost-24h") };
  assert.equal(costView({ ...answer, counted_since_ms: null }).since, null, "nothing counted: no note");
  assert.equal(costView({ ...answer, counted_since_ms: answer.since_ms }).since, null, "counted from the window's start");
  assert.equal(
    costView({ ...answer, since_ms: Date.UTC(2026, 10, 1), counted_since_ms: Date.UTC(2026, 10, 10, 17, 19, 59) }).since,
    "Counted since 2026-11-10 17:19 UTC",
  );
});
TEST
if ! BB_TREE=$tree BB_WORK=$WORK BB_KEPT="$(minute "$kept_since")" node --test "$WORK/since.test.mjs" >"$WORK/since.out" 2>&1;then
if grep -q "ERR_MODULE_NOT_FOUND\|SyntaxError\|ERR_UNKNOWN_FILE_EXTENSION\|ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX" "$WORK/since.out";then
fail "(5) web/src/cost.ts does not load with node alone (relative .ts imports, import type for types, no packages, erasable TypeScript only): $(grep -m 3 'Error' "$WORK/since.out"|tr '\n' ' ')"
fi
fail "(5) the page's words: $(grep -E 'AssertionError|expected|actual|is not a function|^not ok' "$WORK/since.out"|head -n 6|tr '\n' ' ')"
fi
echo "048: messages only the archive held are counted once by the loop, by 041's rules, and again adds nothing; the answer says since when it has counted and the page says it while a window starts before"
exit 0
