#!/bin/sh
set -eu
asserted=""
harness(){
echo "222: harness: $*" >&2
exit 2
}
[ -n "${SPAWN_BIN-}" ]&&[ -x "$SPAWN_BIN" ]||harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ]||harness "SPAWN_TEST_DATABASE_URL is required"
controller=$(cd "$(dirname "$0")/../.."&&pwd)
[ -f "$controller/scripts/blackbox/assertions.sh" ]||harness "no $controller/scripts/blackbox/assertions.sh"
for tool in psql jq od sed grep curl head;do
command -v "$tool" >/dev/null 2>&1||harness "$tool is not installed"
done
WORK=$(mktemp -d)||harness "mktemp failed"
[ -d "$WORK" ]||harness "mktemp gave no directory"
trap 'rm -rf "$WORK"' EXIT
run="$$_$(od -An -N4 -tu4 /dev/urandom|tr -d ' ')"
SPAWN_DB_NAME="bb_222_fall_$run"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL"||harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
database_made=""
test_made=""
serve_pid=""
stop_serve(){
[ -n "$serve_pid" ]||return 0
kill "$serve_pid" 2>/dev/null||true
wait "$serve_pid" 2>/dev/null||true
serve_pid=""
}
cleanup(){
stop_serve
if [ -n "$database_made" ];then
sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME" >/dev/null 2>&1||true
fi
if [ -n "$test_made" ];then
sh "$controller/scripts/blackbox/scenario-db.sh" drop "$TEST_DB_NAME" >/dev/null 2>&1||true
fi
rm -rf "$WORK"
}
finish(){
rc=$?
trap - EXIT
set +e
if [ "$rc" -ne 0 ]&&[ -s "$WORK/api.json" ];then
echo "222: the last answer's disk figures:" >&2
jq -c '[.diagnostics[]? | select(.key == "storage.disk_fall" or .key == "storage.free_bytes")]' "$WORK/api.json" >&2 2>/dev/null||true
fi
cleanup
if [ "$rc" -eq 0 ];then exit 0;fi
if [ "$rc" -eq 1 ]&&[ -n "$asserted" ];then exit 1;fi
[ "$rc" -eq 2 ]||echo "222: harness: unexpected exit $rc" >&2
exit 2
}
trap finish EXIT
trap 'exit 130' INT TERM
sh "$controller/scripts/blackbox/scenario-db.sh" sweep "${SPAWN_DB_NAME%"$run"}" >/dev/null 2>&1||true
psql -d postgres -tA -c "create database $SPAWN_DB_NAME" >/dev/null 2>&1||harness "cannot create the scenario database"
database_made=1
TEST_DB_NAME="${SPAWN_DB_NAME}_t"
psql -d postgres -tA -c "create database $TEST_DB_NAME" >/dev/null 2>&1||harness "cannot create the scenario's test database"
test_made=1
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
for name in SPAWN_SERVE_DATABASE_URL SPAWN_SESSION_BACKUP_STATUS SPAWN_FLEET_TEST_DATABASE_URL \
SPAWN_API_TOKEN http_proxy https_proxy HTTP_PROXY HTTPS_PROXY;do
unset "$name" 2>/dev/null||true
done
real_home=$(getent passwd "$(id -u)"|cut -d: -f6)
HOME=$WORK/home
export HOME
mkdir -p "$HOME"
[ "${HOME#"$WORK"/}" != "$HOME" ]||harness "HOME is not a scratch directory under WORK: $HOME"
[ -z "$real_home" ]||case $HOME/ in "$real_home"/*)harness "HOME $HOME is in the real home $real_home";esac
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_WORKSPACE_ROOT=$WORK/ws
SPAWN_CLAUDE_PROJECTS=$WORK/projects
SPAWN_CORE_LINES_FILE=$WORK/core-lines.json
export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT SPAWN_CLAUDE_PROJECTS SPAWN_CORE_LINES_FILE
mkdir -p "$SPAWN_WORKSPACE_ROOT" "$SPAWN_CLAUDE_PROJECTS" "$WORK/web"
printf '<!doctype html><title>spawn</title>\n' >"$WORK/web/index.html"
printf '{"ranges": {}}\n' >"$SPAWN_CORE_LINES_FILE"
tries=0
while :;do
capture env -u SPAWN_TEST_DATABASE_URL "$SPAWN_BIN" init-db
[ "$status" -eq 0 ]&&break
tries=$((tries+1))
[ "$tries" -lt 5 ]||harness "init-db failed $tries times: $(err)"
sleep 1
done
q(){ scalar "$1";}
note(){ echo "222: $*" >&2;}
HOUR=3600000
DAY=$((24*HOUR))
GB=1000000000
answer(){
rm -f "$WORK/serve.log" "$WORK/api.json"
SPAWN_TEST_DATABASE_URL="$server_url/$TEST_DB_NAME" \
"$SPAWN_BIN" serve --address "127.0.0.1:0" --web "$WORK/web" >"$WORK/serve.log" 2>&1&
serve_pid=$!
port=""
i=0
while [ "$i" -lt 100 ];do
i=$((i+1))
port=$(sed -n 's#^serve: http://[^ ]*:\([0-9][0-9]*\) .*#\1#p' "$WORK/serve.log" 2>/dev/null|head -n 1)
[ -n "$port" ]&&break
sleep 0.1
done
[ -n "$port" ]||harness "serve did not start ($1): $(head -c 400 "$WORK/serve.log")"
code=$(curl -s --noproxy '*' -o "$WORK/api.json" -w '%{http_code}' "http://127.0.0.1:$port/api/core-lines" 2>/dev/null)||code=000
[ "$code" = 200 ]||harness "GET /api/core-lines answered $code ($1): $(head -c 200 "$WORK/api.json")"
stop_serve
}
fall_said(){
jq -r '[.diagnostics[]? | select(.key == "storage.disk_fall")] | first
        | if . == null then "missing" else "\(.value // "none") \(.basis // "none")" end' "$WORK/api.json"
}
free_now(){
jq -r '[.diagnostics[]? | select(.key == "storage.free_bytes")] | first | .value // empty' "$WORK/api.json"
}
samples(){
cat >"$WORK/samples.sql" <<'SQL'
delete from spawn_events
 where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'host.core_lines';
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms)
select 'agent_control', 'session_control', null, 'control', null,
       jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record',
         jsonb_build_object('type', 'host.core_lines', 'values', jsonb_build_object('storage.free_bytes',
           case when g < :day::bigint
                then :free::numeric + :a::numeric * :gb::numeric * g / :day::numeric
                else :free::numeric + :a::numeric * :gb::numeric
                     + :b::numeric * :gb::numeric * (g - :day::bigint) / :day::numeric end)))),
       (select coalesce(max(session_seq), 0) from spawn_events where session_id = 'session_control') + row_number() over (order by g),
       :now::bigint - g
  from generate_series((7 * :day::bigint + 2 * :hour::bigint), :newest::bigint, -:hour::bigint) g
 where not (g between :gap_from::bigint and :gap_to::bigint);
SQL
now_ms=$(q "select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint")
case "$now_ms" in ''|*[!0-9]*)harness "no time from the database: [$now_ms]";esac
capture psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -v now="$now_ms" -v free="$1" -v a="$2" -v b="$3" \
-v newest="$4" -v gap_from="${5:--2}" -v gap_to="${6:--1}" -v day="$DAY" -v hour="$HOUR" -v gb="$GB" -f "$WORK/samples.sql"
[ "$status" -eq 0 ]||harness "seeding the samples failed: $(err)"
}
within_gb(){
case "$1" in ''|*[!0-9-]*)return 1;esac
d=$(($1-$2))
[ "${d#-}" -le $((2*GB)) ]
}
grew_said(){
jq -r '[.diagnostics[]? | select(.key == "storage.grew_most")] | first
        | if . == null then "missing" else "\(.store // "none") \(.value // "none")" end' "$WORK/api.json"
}
answer "no sample"
expect_eq "$(fall_said)" "none none" "(4) disk_fall with no sample"
F=$(free_now)
case "$F" in ''|*[!0-9]*)harness "the serve reads no free disk: [$F]";esac
note "(4) checked: no sample, no value and no basis (F = $F)"
samples "$F" 80 -10 "$HOUR"
answer "a week rising, a day falling 80 GB"
set -- $(fall_said)
within_gb "$1" 70625000000||check_failed "(1) disk_fall after a day that lost 80 GB: expected within 2 GB of 70625000000 (the windows' medians), got [$1]"
expect_eq "$2" day "(1) disk_fall's basis after a day that lost 80 GB"
set -- $(grew_said)
expect_eq "$1" unattributed "(1) the store that grew most with no store measured"
case "$2" in ''|*[!0-9-]*)check_failed "(1) the store that grew most has no value: [$2]";;*)[ "$2" -lt $((40*GB)) ]||check_failed "(1) the store that grew most says $2 a day, the day's fall, not the week's fit"
esac
note "(1) checked: a week that rose and a day that lost 80 GB says the day's fall"
F=$(free_now)
samples "$F" 80 -10 "$HOUR" $((23*HOUR)) $((28*HOUR))
answer "the window a day ago holding one sample, 29 h old"
set -- $(fall_said)
within_gb "$1" 63019000000||check_failed "(1b) disk_fall from one sample 29 h old at F + 77.92 GB: expected within 2 GB of 63019000000, got [$1]"
expect_eq "$2" day "(1b) disk_fall's basis from one sample 29 h old"
note "(1b) checked: the day's fall is scaled by the days between"
F=$(free_now)
samples "$F" -10 10 "$HOUR"
answer "a week falling, a day gaining 10 GB"
set -- $(fall_said)
case "$1" in ''|*[!0-9]*)check_failed "(2) disk_fall after a week that fell: expected above 0 (the fit's), got [$1]";;*)[ "$1" -gt 0 ]||check_failed "(2) disk_fall after a week that fell: expected above 0, got [$1]"
esac
expect_eq "$2" fit "(2) disk_fall's basis after a week that fell and a day that gained"
note "(2) checked: a week that fell and a day that gained says the fit's fall"
F=$(free_now)
samples "$F" 80 -10 $((37*HOUR))
answer "no sample in the last 37 h"
set -- $(fall_said)
case "$1" in ''|*[!0-9-]*)check_failed "(3) disk_fall with no sample in 37 h: expected the fit's (a number), got [$1]";;*)within_gb "$1" $((48*GB))&&check_failed "(3) disk_fall with no sample in 37 h reads the stale sample's 48 GB a day: [$1]"
esac
expect_eq "$2" fit "(3) disk_fall's basis with no sample in the last 37 h"
note "(3) checked: no day-old sample within 36 h says the fit's fall"
F=$(free_now)
now_ms=$(q "select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint")
tod=$((now_ms%DAY))
if [ "$tod" -lt $((2*60000)) ]||[ "$tod" -gt $((DAY-2*60000)) ];then
harness "(5) the UTC day is within 2 minutes of its turn; run again"
fi
cat >"$WORK/two.sql" <<'SQL'
delete from spawn_events
 where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'host.core_lines';
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms)
select 'agent_control', 'session_control', null, 'control', null,
       jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record',
         jsonb_build_object('type', 'host.core_lines', 'values', jsonb_build_object('storage.free_bytes', v.free)))),
       (select coalesce(max(session_seq), 0) from spawn_events where session_id = 'session_control') + v.n,
       v.at
  from (values (1, :a_at::bigint, :a_free::numeric), (2, :b_at::bigint, :b_free::numeric)) v(n, at, free);
SQL
capture psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 \
-v a_at=$((now_ms-DAY-60000)) -v a_free=$((F+25*GB)) \
-v b_at=$((now_ms-tod-60000)) -v b_free=$((F+10*GB)) -f "$WORK/two.sql"
[ "$status" -eq 0 ]||harness "seeding the two samples failed: $(err)"
answer "two samples, no fit"
set -- $(fall_said)
edge=$((tod+60000-6*HOUR))
if [ "${edge#-}" -lt $((2*60000)) ];then
harness "(5) midnight's sample is within 2 minutes of 6 h old; run again"
fi
if [ $((tod+60000)) -lt $((6*HOUR)) ];then
want=$((20*GB*(DAY / 1000)/((DAY + 60000 - (tod + 60000) / 2) / 1000)))
else
want=$((25*GB*(DAY / 1000)/((DAY + 60000) / 1000)))
fi
within_gb "$1" "$want"||check_failed "(5) disk_fall with no fit and F + 25 GB a day and a minute ago: expected within 2 GB of $want, got [$1]"
expect_eq "$2" day "(5) disk_fall's basis with no fit"
note "(5) checked: the day's fall is said when the fit has none"
if [ -s "$WORK/failures" ];then
asserted=1
echo "222: $(wc -l <"$WORK/failures") check(s) failed" >&2
exit 1
fi
echo "222: storage.disk_fall says the worse of the week's fit and the last day, with its basis"
exit 0
