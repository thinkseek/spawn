#!/bin/sh
set -eu
asserted=""
harness(){
echo "023: harness: $*" >&2
exit 2
}
[ -n "${SPAWN_BIN-}" ]&&[ -x "$SPAWN_BIN" ]||harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ]||harness "SPAWN_TEST_DATABASE_URL is required"
controller=$(cd "$(dirname "$0")/../.."&&pwd)
[ -f "$controller/scripts/blackbox/assertions.sh" ]||harness "no $controller/scripts/blackbox/assertions.sh"
for tool in psql git jq od bash sed grep awk python3;do
command -v "$tool" >/dev/null 2>&1||harness "$tool is not installed"
done
MEASURE=${BB_023_MEASURE:-}
IDLE_MAX=150
BUSY_MAX=10500
DELIVER_MAX_MS=4000
RETRY_SLACK_MS=1500
STALL_SECS=20
STALL_SLACK_MS=2500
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
herdr_setup "$WORK" "023"
SPAWN_DB_NAME="bb_023_wake_$run"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL"||harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
database_made=""
loop_pid=""
cleanup(){
if [ -n "$loop_pid" ];then
kill "$loop_pid" 2>/dev/null||true
wait "$loop_pid" 2>/dev/null||true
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
echo "023: the loop's last lines:" >&2
tail -n 15 "$WORK/loop.log" >&2
fi
if [ -n "$database_made" ];then
echo "023: the tasks (id state agent):" >&2
psql -d "$SPAWN_DB_NAME" -tA -c "select id, state, agent_id from mission_tasks order by id" >&2 2>/dev/null||true
echo "023: the delivery attempts (key, ok, created, finished, error):" >&2
psql -d "$SPAWN_DB_NAME" -tA -c "select idempotency_key, coalesce(succeeded::text, 'open'),
                       created_at_ms, finished_at_ms, left(coalesce(error, ''), 70)
                  from spawn_commands where idempotency_key like 'deliver-%' order by id" >&2 2>/dev/null||true
fi
fi
cleanup
if [ "$rc" -eq 0 ];then exit 0;fi
if [ "$rc" -eq 1 ]&&[ -n "$asserted" ];then exit 1;fi
[ "$rc" -eq 2 ]||echo "023: harness: unexpected exit $rc" >&2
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
measured_fail(){
if [ -n "$MEASURE" ];then
echo "023: (measure) would fail: $*"
else
fail "$*"
fi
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
source=$WORK/source.git
git init -q --initial-branch=main "$WORK/seed"
printf 'base\n' >"$WORK/seed/README.md"
git -C "$WORK/seed" add -A
git -C "$WORK/seed" commit -qm base
for bare in "$repo" "$source";do
git init -q --bare --initial-branch=main "$bare"
git -C "$WORK/seed" push -q "$bare" main:main
done
bb_engine >"$WORK/claude" <<'ENGINE'
#!/usr/bin/env bash
native=
while [ $# -gt 0 ]; do
  case "$1" in --resume | --session-id) native=$2 ;; esac
  shift
done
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
hang=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    if [ "$pending" = 0 ]; then
      line '"type":"user","message":{"role":"user","content":"prompt"}'
    fi
    pending=1
    case "$typed" in *"BB:HANG"*) hang=1 ;; esac
  elif [ "$pending" = 1 ]; then
    if [ -n "$hang" ]; then
      printf '\n✻ Working… (esc to interrupt)\n\n❯ '
      while :; do sleep 3600; done
    fi
    line '"type":"system","subtype":"turn_duration","durationMs":1'
    printf '\nidle\n❯ '
    pending=0
  fi
done
ENGINE
chmod 755 "$WORK/claude"
herdr_use_fault_proxy "$WORK" --refuse-stage-agent "$WORK/broken:agent_resident_frail"
for name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_JUDGE_MODEL SPAWN_MODEL_RELAY SPAWN_GATE \
SPAWN_DISPATCH CLAUDE_CONFIG_DIR SPAWN_LOOP_INTERVAL_MS SPAWN_STALL_DELIVERY_SECS \
SPAWN_STALL_ACTIVITY_SECS SPAWN_STALL_REVIEW_SECS SPAWN_STALL_GATE_SECS \
SPAWN_STALL_LANDING_SECS SPAWN_STALL_STOP_SECS SPAWN_STALL_HALTED_SECS \
SPAWN_DELIVERY_RETRY_SECS SPAWN_REISSUE_AFTER_SECS;do
unset "$name" 2>/dev/null||true
done
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_GIT_REPO=$repo
SPAWN_WORKSPACE_ROOT=$WORK/ws
SPAWN_CLAUDE_PROGRAM=$WORK/claude
SPAWN_CLAUDE_PROJECTS=$WORK/projects
BB_PROJECTS=$SPAWN_CLAUDE_PROJECTS
SPAWN_WORKER=worker-bb
SPAWN_SUPERVISOR=1
SPAWN_MISSION_FILE=$WORK/mission.md
SPAWN_DISK_WARN_GB=0
SPAWN_DISK_FLOOR_GB=0
SPAWN_STALL_ACTIVITY_SECS=$STALL_SECS
SPAWN_STALL_DELIVERY_SECS=1800
SPAWN_STALL_REVIEW_SECS=1800
SPAWN_STALL_GATE_SECS=1800
SPAWN_STALL_LANDING_SECS=1800
SPAWN_STALL_STOP_SECS=1800
SPAWN_STALL_HALTED_SECS=1800
export SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_WORKSPACE_ROOT SPAWN_CLAUDE_PROGRAM \
SPAWN_CLAUDE_PROJECTS BB_PROJECTS SPAWN_WORKER SPAWN_SUPERVISOR \
SPAWN_MISSION_FILE SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB SPAWN_STALL_ACTIVITY_SECS \
SPAWN_STALL_DELIVERY_SECS SPAWN_STALL_REVIEW_SECS SPAWN_STALL_GATE_SECS \
SPAWN_STALL_LANDING_SECS SPAWN_STALL_STOP_SECS SPAWN_STALL_HALTED_SECS
mkdir -p "$SPAWN_WORKSPACE_ROOT"
: >"$SPAWN_MISSION_FILE"
tries=0
while :;do
capture "$SPAWN_BIN" init-db
[ "$status" -eq 0 ]&&break
tries=$((tries+1))
[ "$tries" -lt 5 ]||harness "init-db failed $tries times: $(err)"
sleep 1
done
now(){ date +%s;}
now_ms(){ echo $(($(date +%s%N)/1000000));}
q(){ scalar "$1";}
task_state(){ q "select state from mission_tasks where id = $1";}
index_keys(){
q "select coalesce(string_agg(keys, ' ' order by keys), '') from (
         select string_agg(a.attname, ',' order by k.ord) as keys
           from pg_index i
           join pg_class t on t.oid = i.indrelid
           cross join lateral unnest(i.indkey::int2[]) with ordinality as k(attnum, ord)
           join pg_attribute a on a.attrelid = i.indrelid and a.attnum = k.attnum
          where t.oid = 'spawn_commands'::regclass and i.indpred is null
            and k.ord <= i.indnkeyatts
          group by i.indexrelid) x"
}
snapshot(){
sql "select relname, seq_scan, coalesce(idx_scan, 0) from pg_stat_user_tables" >"$1"
sql "select xact_commit from pg_stat_database where datname = current_database()" >"$1.xact"
}
delta(){
awk -F'|' -v xa="$(cat "$1.xact")" -v xb="$(cat "$2.xact")" '
        NR == FNR { seq[$1] = $2; idx[$1] = $3; next }
        { s = $2 - seq[$1]; i = $3 - idx[$1]; ts += s; ti += i
          if (s + i > 0) top[$1] = s + i }
        END {
            n = 0; line = ""
            while (n < 6) {
                best = ""; for (t in top) if (best == "" || top[t] > top[best]) best = t
                if (best == "") break
                line = line " " best "=" top[best]; delete top[best]; n++
            }
            printf "%d %d %d %d%s\n", ts + ti, ts, ti, xb - xa, line
        }' "$1" "$2"
}
waiting(){
[ "$(q "select coalesce(observation ->> 'state', '') from spawn_session_state
            where session_id = '$1'")" = WAITING ]&&[ "$(q "select count(*) from agent_executions
                where session_id = '$1' and ended_at_ms is null")" -ge 1 ]
}
all_waiting(){
for session in session_supervisor session_resident_alpha session_resident_frail \
session_resident_idle;do
waiting "$session"||return 1
done
}
pings=0
ping_supervisor(){
pings=$((pings+1))
capture "$SPAWN_BIN" submit --principal bb-harness --agent agent_supervisor \
--session session_supervisor --key "bb-ping-$pings" \
--action '{"type":"input","text":"ping"}'
[ "$status" -eq 0 ]||harness "submit of a ping to the supervisor failed: $(err)"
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
assign(){
capture "$SPAWN_BIN" task assign --mission "$mission" --kind resident --worker "$1" \
--brief "$2"
[ "$status" -eq 0 ]||harness "task assign for $1 failed: $(err)"
jq -r .task "$WORK/out.txt"
}
record_at(){
q "select min(recorded_at_ms) from spawn_events
        where session_id = 'session_control' and event_name = 'control.recorded'
          and kind -> 'detail' -> 'record' ->> 'type' = '$1'
          and kind -> 'detail' -> 'record' ->> 'id' = '$2'"
}
keys=$(index_keys)
for want in session_id,id session_id,principal,id;do
case " $keys " in
*" $want "*);;
*)measured_fail "(1) spawn_commands has no plain index on ($want) after \`spawn init-db\` (its plain indexes' keys: $keys; the per-session reads of the dispatch facts scan the table)"
esac
done
capture "$SPAWN_BIN" mission add --text "023 wake on change" --source "$source"
[ "$status" -eq 0 ]||harness "mission add failed: $(err)"
mission=$(jq -r .mission "$WORK/out.txt")
[ -n "$mission" ]&&[ "$mission" != null ]||harness "mission add printed no id: $(out)"
for name in alpha frail idle;do
capture "$SPAWN_BIN" resident propose --name "$name" --charter "Owns the 023 $name concern."
[ "$status" -eq 0 ]||harness "resident propose $name failed: $(err)"
capture "$SPAWN_BIN" resident approve --name "$name"
[ "$status" -eq 0 ]||harness "resident approve $name failed: $(err)"
capture "$SPAWN_BIN" submit --principal bb-harness --agent "agent_resident_$name" \
--session "session_resident_$name" --key "bb-start-$name" \
--action '{"type":"start","engine":"claude","prompt":""}'
[ "$status" -eq 0 ]||harness "submit of $name's start failed: $(err)"
done
"$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1&
loop_pid=$!
wait_until 150 all_waiting||harness "the supervisor and the three residents were not all judged waiting within 150 s"
quiet_since=$(now)
last_seen=$(q "select coalesce(max(id), 0) from spawn_events")
deadline=$(($(now)+90))
while :;do
sleep 1
latest=$(q "select coalesce(max(id), 0) from spawn_events")
open=$(q "select count(*) from spawn_commands where state not in ('finished', 'failed', 'cancelled')")
if [ "$latest" != "$last_seen" ]||[ "$open" -ne 0 ];then
last_seen=$latest
quiet_since=$(now)
fi
[ $(($(now)-quiet_since)) -lt 5 ]||break
[ "$(now)" -lt "$deadline" ]||harness "the fleet never went quiet for 5 s within 90 s (events still appended)"
done
idle_from=$(q "select coalesce(max(id), 0) from spawn_events")
snapshot "$WORK/idle.before"
sleep 60
snapshot "$WORK/idle.mid"
sleep 60
snapshot "$WORK/idle.after"
idle_events=$(q "select count(*) from spawn_events where id > $idle_from")
first=$(delta "$WORK/idle.before" "$WORK/idle.mid")
second=$(delta "$WORK/idle.mid" "$WORK/idle.after")
echo "023: idle minutes: first ${first%% *} scans, second ${second%% *}"
if [ "${second%% *}" -lt "${first%% *}" ];then
high=$first
set -- $second
else
high=$second
set -- $first
fi
idle_high=${high%% *}
idle_high_top=$(printf '%s\n' "$high"|cut -d' ' -f5-)
idle_scans=$1 idle_seq=$2 idle_idx=$3 idle_xact=$4
shift 4
idle_top="$*"
echo "023: idle minute: $idle_scans scans ($idle_seq sequential, $idle_idx by index), $idle_xact transactions, $idle_events events appended; most:$idle_top"
[ "$idle_high" -le $((2*IDLE_MAX)) ]||measured_fail "(2) the higher of the two idle minutes (no task open, no command pending, $idle_events events appended, nothing due) cost $idle_high table scans (most: $idle_high_top), more than $((2*IDLE_MAX)) (twice IDLE_MAX): something reads everything once in the two minutes (a slower schedule than a minute, or a cost that settles), which the lower minute cannot see"
[ "$idle_scans" -le "$IDLE_MAX" ]||measured_fail "(2) an idle minute (no task open, no command pending, $idle_events events appended, nothing due) cost $idle_scans table scans ($idle_seq sequential, $idle_idx by index; most:$idle_top), more than $IDLE_MAX (one watermark read per pass at 120 passes a minute, and slack): the loop reads everything on every pass whether or not anything changed"
snapshot "$WORK/busy.before"
busy_start=$(now_ms)
: >"$WORK/broken"
t1=$(assign alpha "Look into it. BB:HANG")
t2=$(assign frail "Write it. BB:FRAIL")
for id in "$t1" "$t2";do
[ -n "$id" ]&&[ "$id" != null ]||harness "task assign printed no id"
done
fixed_ms=""
pinged=""
while :;do
elapsed=$((($(now_ms) - busy_start)/1000))
[ "$elapsed" -lt 60 ]||break
for at in 5 15 35 45;do
if [ "$elapsed" -ge "$at" ];then
case " $pinged " in *" $at "*);;*)ping_supervisor
pinged="$pinged $at"
esac
fi
done
if [ -z "$fixed_ms" ]&&[ "$elapsed" -ge 32 ];then
rm -f "$WORK/broken"
fixed_ms=$(now_ms)
fi
sleep 0.25
done
snapshot "$WORK/busy.after"
set -- $(delta "$WORK/busy.before" "$WORK/busy.after")
busy_scans=$1 busy_seq=$2 busy_idx=$3 busy_xact=$4
shift 4
busy_top="$*"
echo "023: busy minute: $busy_scans scans ($busy_seq sequential, $busy_idx by index), $busy_xact transactions; most:$busy_top"
assigned_ms=$(record_at task.assigned "$t1")
delivered_ms=$(record_at task.delivered "$t1")
[ -n "$delivered_ms" ]||fail "(3) task #$t1, assigned to the idle resident alpha, was never delivered in the busy minute (state $(task_state "$t1"))"
echo "023: task #$t1 delivered $((delivered_ms-assigned_ms)) ms after its assignment"
[ $((delivered_ms-assigned_ms)) -le "$DELIVER_MAX_MS" ]||fail "(3) task #$t1 was delivered $((delivered_ms-assigned_ms)) ms after its assignment, more than $DELIVER_MAX_MS ms"
sql "select created_at_ms, coalesce(finished_at_ms, 0), coalesce(succeeded::text, 'open')
       from spawn_commands
      where idempotency_key = 'deliver-$t2-0' or idempotency_key like 'deliver-$t2-0-retry-%'
      order by id" >"$WORK/attempts"
attempts=$(grep -c . "$WORK/attempts"||true)
[ "$attempts" -ge 4 ]||fail "(3) task #$t2's delivery, refused before typing until the fix 32 s in, was attempted $attempts times in the busy minute; its retries are due every 5 s"
gaps=$(awk -F'|' 'NR > 1 { printf "%s ", $1 - finished } { finished = $2 }' "$WORK/attempts")
echo "023: task #$t2's attempts, each after the one before finished (ms): $gaps"
prev_finished=""
ok_at=""
expected_wait_ms=5000
while IFS='|' read -r created finished outcome;do
if [ -n "$prev_finished" ];then
gap=$((created-prev_finished))
[ "$gap" -ge $((expected_wait_ms-100)) ]||fail "(3) a retry of task #$t2's delivery was made $gap ms after the attempt before it finished, sooner than not_ready_wait_ms ($expected_wait_ms ms)"
[ "$gap" -le $((expected_wait_ms+RETRY_SLACK_MS)) ]||fail "(3) a retry of task #$t2's delivery was made $gap ms after the attempt before it finished: due at $expected_wait_ms ms, late by more than $RETRY_SLACK_MS ms"
expected_wait_ms=$((expected_wait_ms*2))
[ "$expected_wait_ms" -le 60000 ]||expected_wait_ms=60000
fi
prev_finished=$finished
if [ "$outcome" = true ]&&[ -z "$ok_at" ];then ok_at=$created;fi
done <"$WORK/attempts"
[ -n "$ok_at" ]||fail "(3) task #$t2's delivery did not go through after the host was fixed 32 s in ($attempts attempts, none succeeded)"
[ "$ok_at" -ge "$fixed_ms" ]||fail "(3) task #$t2's delivery succeeded before the host was fixed"
tag_like="session_resident_alpha stall-$t1-activity-%"
sql "select tag, min(c.created_at_ms), count(*) from spawn_commands c,
            lateral jsonb_array_elements_text(
                case when jsonb_typeof(c.action -> 'tags') = 'array'
                     then c.action -> 'tags' else '[]'::jsonb end) tag
      where c.session_id = 'session_supervisor' and c.principal = 'spawn-dispatch'
        and c.action ->> 'type' = 'input' and tag like '$tag_like'
      group by tag order by 2" >"$WORK/stalls"
[ -s "$WORK/stalls" ]||fail "(3) task #$t1 (delivered, its worker busy and quiet) never had its activity stall escalated to the supervisor within the busy minute (SPAWN_STALL_ACTIVITY_SECS=$STALL_SECS)"
lateness=""
while IFS='|' read -r tag digest_ms copies;do
[ "$copies" -eq 1 ]||fail "(3) task #$t1's stall '$tag' was escalated $copies times; once per stall"
last_fact=$(q "select max(recorded_at_ms) from spawn_events
                    where session_id = 'session_resident_alpha' and source <> 'observer'
                      and event_name not in ('artifact.committed', 'merge.conflicted')
                      and recorded_at_ms < $digest_ms")
if [ -z "$last_fact" ]||[ "$last_fact" -lt "$delivered_ms" ];then last_fact=$delivered_ms;fi
due=$((last_fact+STALL_SECS*1000))
lateness="$lateness $((digest_ms-due))"
[ "$digest_ms" -ge $((due-500)) ]||fail "(3) task #$t1's stall '$tag' was escalated $((due-digest_ms)) ms before it was due (alpha's last fact + $STALL_SECS s)"
[ "$digest_ms" -le $((due+STALL_SLACK_MS)) ]||fail "(3) task #$t1's stall '$tag' was escalated $((digest_ms-due)) ms after it was due (alpha's last fact + $STALL_SECS s), late by more than $STALL_SLACK_MS ms: a timer must wake the loop"
done <"$WORK/stalls"
echo "023: task #$t1's stall digests, each after its due time (ms):$lateness"
slices=$(q "select count(distinct (recorded_at_ms - $busy_start) / 500) from spawn_events
             where recorded_at_ms >= $busy_start and recorded_at_ms < $busy_start + 60000")
echo "023: busy minute: events in $slices of its 120 half-second slices"
[ "$busy_scans" -le "$BUSY_MAX" ]||measured_fail "(3) the busy minute cost $busy_scans table scans ($busy_seq sequential, $busy_idx by index; most:$busy_top; events in $slices of its 120 half-second slices), more than $BUSY_MAX (the highest of 23 runs of unchanged loop code in objective 243, 9,549, plus 10%): a step costs more on the passes where something changed, or runs on passes where nothing had"
if [ -n "$MEASURE" ];then
echo "023: measured (BB_023_MEASURE=1): idle $idle_scans, busy $busy_scans scans a minute"
asserted=1
exit 1
fi
echo "023: an idle minute cost $idle_scans table scans, a busy one $busy_scans; deliveries, retries and the stall happened when due"
exit 0
