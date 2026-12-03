#!/bin/sh
set -eu
asserted=""
harness(){
echo "089: harness: $*" >&2
exit 2
}
[ -n "${SPAWN_BIN-}" ]&&[ -x "$SPAWN_BIN" ]||harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ]||harness "SPAWN_TEST_DATABASE_URL is required"
tree=$(pwd)
controller=$(cd "$(dirname "$0")/../.."&&pwd)
[ -f "$controller/scripts/blackbox/assertions.sh" ]||harness "no $controller/scripts/blackbox/assertions.sh"
[ -f "$tree/web/src/home.ts" ]||harness "no web/src/home.ts under $tree (run from the candidate's tree)"
for tool in psql git jq od bash sed grep awk curl node;do
command -v "$tool" >/dev/null 2>&1||harness "$tool is not installed"
done
WORK=$(mktemp -d)||harness "mktemp failed"
run="$$_$(od -An -N4 -tu4 /dev/urandom|tr -d ' ')"
SPAWN_DB_NAME="bb_089_guardrail_$run"
. "$controller/scripts/blackbox/lib-herdr.sh"
herdr_setup "$WORK" "089"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL"||harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
database_made=""
test_made=""
loop_pid=""
serve_pid=""
cleanup(){
for pid in "$loop_pid" "$serve_pid";do
[ -n "$pid" ]||continue
kill "$pid" 2>/dev/null||true
wait "$pid" 2>/dev/null||true
done
herdr_cleanup
if [ -n "$database_made" ];then
sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME" >/dev/null 2>&1||true
fi
if [ -n "$test_made" ];then
sh "$controller/scripts/blackbox/scenario-db.sh" drop "${SPAWN_DB_NAME}_t" >/dev/null 2>&1||true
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
echo "089: the loop's last lines:" >&2
tail -n 10 "$WORK/loop.log" >&2
fi
if [ -n "$database_made" ];then
echo "089: the database_size alerts (key, subject, state, evidence, cleared evidence):" >&2
psql -d "$SPAWN_DB_NAME" -tA -c "select key, subject, state, evidence::text, coalesce(cleared_evidence::text, '')
                from spawn_alerts where kind = 'database_size' order by fired_event_id" >&2 2>/dev/null||true
fi
fi
cleanup
if [ "$rc" -eq 0 ];then exit 0;fi
if [ "$rc" -eq 1 ]&&[ -n "$asserted" ];then exit 1;fi
[ "$rc" -eq 2 ]||echo "089: harness: unexpected exit $rc" >&2
exit 2
}
trap finish EXIT
trap 'exit 130' INT TERM
sh "$controller/scripts/blackbox/scenario-db.sh" sweep "${SPAWN_DB_NAME%"$run"}" >/dev/null 2>&1||true
psql -d postgres -tA -c "create database $SPAWN_DB_NAME" >/dev/null 2>&1||harness "cannot create the scenario database"
database_made=1
psql -d postgres -tA -c "create database ${SPAWN_DB_NAME}_t" >/dev/null 2>&1||harness "cannot create the scenario's test database"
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
printf 'Welcome to Claude Code\n\n❯ '
while :; do
  if bb_read_line typed; then printf 'you: %s\n\nidle\n❯ ' "$typed"; fi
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
SPAWN_CLAUDE_PROGRAM=$WORK/claude
SPAWN_CLAUDE_PROJECTS=$WORK/projects
real_home=$HOME
HOME=$WORK/home
mkdir -p "$HOME" "$SPAWN_CLAUDE_PROJECTS"
[ "$HOME" != "$real_home" ]&&[ "${HOME#"$WORK"/}" != "$HOME" ]||harness "HOME is not a scratch directory under WORK: $HOME"
SPAWN_WORKER=worker-bb
SPAWN_LOOP_INTERVAL_MS=300
SPAWN_ALERT_CHECK_SECS=2
SPAWN_ALERT_GUARDRAIL_SECS=1
SPAWN_GUARDRAIL_RAISE_SECS=6
SPAWN_GUARDRAIL_CLEAR_SECS=6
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
export HOME SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_WORKSPACE_ROOT SPAWN_CLAUDE_PROGRAM \
SPAWN_CLAUDE_PROJECTS SPAWN_WORKER SPAWN_LOOP_INTERVAL_MS \
SPAWN_ALERT_CHECK_SECS SPAWN_ALERT_GUARDRAIL_SECS SPAWN_GUARDRAIL_RAISE_SECS SPAWN_GUARDRAIL_CLEAR_SECS SPAWN_STALL_ACTIVITY_SECS SPAWN_STALL_DELIVERY_SECS \
SPAWN_STALL_REVIEW_SECS SPAWN_STALL_GATE_SECS SPAWN_STALL_LANDING_SECS \
SPAWN_STALL_STOP_SECS SPAWN_STALL_HALTED_SECS SPAWN_MISSION_FILE \
SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB
mkdir -p "$SPAWN_WORKSPACE_ROOT" "$WORK/ctl/scenarios" "$WORK/web"
: >"$SPAWN_MISSION_FILE"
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
note(){ echo "089: $*" >&2;}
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
start_serve(){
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
[ -n "$port" ]||harness "serve did not start: $(head -c 400 "$WORK/serve.log")"
base="http://127.0.0.1:$port"
}
alerts_json(){
code=$(curl -s --noproxy '*' -o "$WORK/alerts.json" -w '%{http_code}' "$base/api/alerts" 2>/dev/null)||code=000
[ "$code" = 200 ]||harness "GET /api/alerts answered $code: $(head -c 300 "$WORK/alerts.json" 2>/dev/null)"
}
test_url=$WORK/test.url
(umask 077&&printf '%s\n' "$server_url/${SPAWN_DB_NAME}_t" >"$test_url")||harness "cannot write the URL file"
unset SPAWN_TEST_DATABASE_URL SPAWN_FLEET_TEST_DATABASE_URL 2>/dev/null||true
ranges=$SPAWN_WORKSPACE_ROOT/core-lines.json
write_ranges(){
printf '{"ranges": {"storage.leaked_test_schemas": {"max": %s}, "storage.database_ratio": {"max": 1000000000000}},\n "storage": {"test_database_url_files": [{"name": "bb", "url_file": "%s"}]}}\n' \
"$1" "$test_url" >"$ranges"
}
write_ranges -1
started=$(q "select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint")
"$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1&
loop_pid=$!
start_serve
alert_of(){
alerts_json
jq -c --arg s "guardrail $1" '[.[] | select(.kind == "guardrail_out_of_range" and .subject == $s)]' "$WORK/alerts.json"
}
open_for(){ [ "$(alert_of "$1"|jq '[.[] | select(.state == "open")] | length')" = 1 ];}
if wait_until 60 open_for storage.leaked_test_schemas;then
expect_eq "$(alert_of storage.leaked_test_schemas|jq -c '[.[] | .evidence | {line, key, name, range, valued: (.value | type == "number")}]')" \
'[{"line":"storage","key":"storage.leaked_test_schemas","name":"Leaked test schemas","range":{"max":-1},"valued":true}]' \
"(1) leaked test schemas' guardrail_out_of_range alert: its evidence"
expect_eq "$(alert_of storage.leaked_test_schemas|jq -c --argjson t "$started" '[.[] | {
        held: (.fired_at_ms - .evidence.out_since_ms >= 6000),
        since: (.evidence.out_since_ms >= $t),
        text: ((.text | test("[Ss]torage")) and (.text | contains("Leaked test schemas")))}]')" \
'[{"held":true,"since":true,"text":true}]' \
"(1) raised only after 6 s out of range, counted from a reading of this loop; its text names the line and the figure"
else
check_failed "(1) leaked test schemas (out of a range of -1 or less from the first reading) has no open guardrail_out_of_range alert 60 s after the loop started: $(alert_of storage.leaked_test_schemas|head -c 400)"
fi
expect_eq "$(alert_of storage.database_ratio|jq -c 'length')" 0 "(1) no alert for the database against its log (in its range)"
alerts_json
expect_eq "$(jq -c '[.[] | select(.kind == "guardrail_out_of_range") | .subject] | unique' "$WORK/alerts.json")" '["guardrail storage.leaked_test_schemas"]' \
"(1) no other guardrail alert (the other figures have no range)"
note "(1) checked: the alert"
moved=$(q "select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint")
write_ranges 1000000000000000000
cleared(){ [ "$(alert_of storage.leaked_test_schemas|jq -c '[.[] | .state]')" = '["cleared"]' ];}
if wait_until 60 cleared;then
expect_eq "$(alert_of storage.leaked_test_schemas|jq -c --argjson t "$moved" '[.[] | {
        held: (.cleared_at_ms - $t >= 6000),
        evidence: (.cleared_evidence | {key, state, range})}]')" \
'[{"held":true,"evidence":{"key":"storage.leaked_test_schemas","state":"in","range":{"max":1000000000000000000}}}]' \
"(2) cleared only after 6 s back in range; its cleared evidence the reading"
else
check_failed "(2) leaked test schemas' alert did not clear within 60 s of its range moving to 10^18 or less: $(alert_of storage.leaked_test_schemas|head -c 400)"
fi
note "(2) checked: the clearing"
if [ -s "$WORK/failures" ];then
asserted=1
echo "089: $(wc -l <"$WORK/failures") check(s) failed" >&2
exit 1
fi
echo "089: a guardrail held out of range raises one alert, and it clears once held back in range"
exit 0
