#!/bin/sh
# Black box: Needs you says how long a mission has been without work as of
# now, not as of when its alert fired.
#
# The problem, on the live fleet (read-only /api/alerts and Home's needsYou
# under node over the live answers, 2026-11-12 01:17 +08; rev-b's 058 live
# check, lead 01:25): mission #6's `mission_idle` alert fired at 11-11
# 16:54Z, and its text says "mission #6 has had no task in work for 21 h 25
# min since its last task ended". Home's Needs you shows that text as it
# is (web/src/home.ts needsYou: an alert's detail is its `text`), so it
# says "21 h 25 min" an hour later, a day later, for as long as the alert
# is open. The alert's evidence carries `since_ms`, when the mission's
# last task ended.
#
# Home is now one server answer (`GET /api/home`, crates/spawn-cli/src/
# serve/home.rs): it says a mission without work on its row (status
# `idle`, the Missions card's "Idle: #<id> <name>" line) and keeps the
# `mission_idle` alert, with its words of the moment it fired, to the
# alerts log (actions.rs NOISY_ALERT_KINDS): Needs you never shows them.
#
# Required (read through `GET /api/alerts`, and Home through `GET /api/home`,
# as web/src/homeModel.ts normalizeHome reads it, under node):
#   (1) the open `mission_idle` alert keeps its `since_ms` (when the
#       mission's last task ended) and its words as it fired; /api/home,
#       worked out after it fired with its alerts and missions read, holds
#       no `mission_idle` item in Needs you and nowhere says the alert's
#       words of 15 min, 31 h on; it says mission #1 `idle` on its row.
#
# The history is seeded as the store holds it (control records folded by
# spawn_control_refold(); the alert as the loop's alert step writes it,
# 15 min after the mission's last task ended); `spawn serve` answers.
# Mission 1 takes its work from a backlog; its one task was cancelled 31 h
# ago. Each check is reported; the run fails if any failed.
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.
# Runs inside the gate's sandbox (scripts/rsi/gate.sh): needs SPAWN_BIN and
# SPAWN_TEST_DATABASE_URL, creates and drops its own database, no tmux, no
# network but loopback. Every wait is bounded in time.
set -eu

asserted=""
harness() {
    echo "071: harness: $*" >&2
    exit 2
}

[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is required"

controller=$(cd "$(dirname "$0")/../.." && pwd)
# Shared setup and exit-policy helpers; not a discovered scenario.
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
# The tree under test: the gate runs a scenario from the candidate's tree,
# and $controller is the deployed controller's copy, which lacks the
# candidate's web/src until it lands.
tree=$(pwd)
[ -f "$tree/web/package.json" ] && [ -d "$tree/web/src" ] ||
    harness "run from the tree under test: no web/src under $tree"
[ -f "$controller/scripts/blackbox/assertions.sh" ] ||
    harness "no $controller/scripts/blackbox/assertions.sh"
for tool in psql jq od curl sed grep sha1sum cut node; do
    command -v "$tool" >/dev/null 2>&1 || harness "$tool is not installed"
done

WORK=$(mktemp -d) || harness "mktemp failed"
# Not $$ alone: the gate's PID namespace makes it the same small number.
run="$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
SPAWN_DB_NAME="bb_071_idlefor_$run"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL
# A scratch HOME and Claude Code projects dir: nothing here reads or writes
# the real ones.
real_home=$HOME
HOME=$WORK/home
SPAWN_CLAUDE_PROJECTS=$WORK/home/projects
export HOME SPAWN_CLAUDE_PROJECTS
mkdir -p "$SPAWN_CLAUDE_PROJECTS" || harness "mkdir $SPAWN_CLAUDE_PROJECTS failed"
[ "$HOME" != "$real_home" ] && [ "${HOME#"$WORK"/}" != "$HOME" ] || harness "HOME is not a scratch directory under WORK: $HOME"

# Configure this scenario's private PostgreSQL server.
bb_scenario_pg_url

database_made=""
serve_pid=""
cleanup() {
    if [ -n "$serve_pid" ]; then
        kill "$serve_pid" 2>/dev/null || true
        wait "$serve_pid" 2>/dev/null || true
    fi
    # The database and the logins init-db made for it.
    bb_scenario_database_drop
    rm -rf "$WORK"
}
finish() {
    rc=$?
    trap - EXIT
    set +e
    if [ "$rc" -ne 0 ] && [ -s "$WORK/api.json" ]; then
        echo "071: the last answer (first 60 lines):" >&2
        head -n 60 "$WORK/api.json" >&2
    fi
    bb_scenario_finish "$rc" "071"
}
trap finish EXIT
trap 'exit 130' INT TERM

# Logins of this scenario's databases that a run killed before its cleanup
# left behind (scripts/blackbox/scenario-db.sh): this prefix only.
bb_scenario_database_create

. "$controller/scripts/blackbox/assertions.sh"

# A failed check is reported and the run goes on; the run fails at its end
# if any did. Unless the database is gone: then nothing read can be trusted.
: >"$WORK/failures"
check_failed() {
    bb_scenario_check_failed "$@"
}

for name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_JUDGE_MODEL SPAWN_MODEL_RELAY SPAWN_GATE \
    SPAWN_DISPATCH SPAWN_SUPERVISOR CLAUDE_CONFIG_DIR SPAWN_SERVE_TOKEN SPAWN_SERVE_DATABASE_URL; do
    unset "$name" 2>/dev/null || true
done
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_WORKSPACE_ROOT=$WORK/ws
export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT
mkdir -p "$SPAWN_WORKSPACE_ROOT"

bb_scenario_init_db


note() { echo "071: $*" >&2; }
expect_eq() { # <got> <want> <what>
    [ "$1" = "$2" ] || check_failed "$3: expected [$2], got [$1]"
}



# --- the history -------------------------------------------------------------------------

ctl=$WORK/ctl
mkdir -p "$ctl/rsi/backlog" "$ctl/rsi/scenarios"
printf '{"id": 1, "title": "Objective 1 of 071", "prompt": "Make objective 1 pass."}\n' >"$ctl/rsi/backlog/001.json"
cat >"$WORK/seed.sql" <<SQL
\set ON_ERROR_STOP 1
begin;
create function pg_temp.ms(h numeric) returns bigint language sql as \$\$
    select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint + round(h * 3600000)::bigint \$\$;
create temp sequence seed_seq start 100000;
create function pg_temp.rec(h numeric, r jsonb) returns void language sql as \$\$
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms)
    values ('agent_control', 'session_control', null, 'control', null,
            jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record', r)),
            nextval('seed_seq'), pg_temp.ms(h)) \$\$;

select pg_temp.rec(-40, '{"type":"mission.added","id":1,"text":"071 objectives","origin":"human","sources":[]}');
select pg_temp.rec(-40, jsonb_build_object('type', 'mission.configured', 'id', 1, 'accept', 'gate',
    'gate', '$ctl/rsi/scenarios',
    'objectives', jsonb_build_object('backlog', '$ctl/rsi/backlog', 'resident', 'rsi', 'workers', 1)));
select pg_temp.rec(-35, jsonb_build_object('type', 'task.assigned', 'id', 1, 'mission_id', 1,
    'objective', 1, 'kind', 'ephemeral', 'created_by', 'spawn-integrate',
    'agent_id', 'agent_worker_objective_1', 'session_id', 'session_worker_objective_1',
    'scenario', '$ctl/rsi/scenarios/objective-1', 'brief', 'Objective 1 of 071'));
select pg_temp.rec(-31, '{"type":"task.cancelled","id":1,"by":"human","reason":"071: the last task ends"}');
commit;
select spawn_control_refold();
SQL
capture psql -d "$SPAWN_DB_NAME" -q -f "$WORK/seed.sql"
[ "$status" -eq 0 ] || harness "seeding the history failed: $(err)"
ended=$(scalar "select id || ' ' || recorded_at_ms from spawn_events where kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled'")
end_id=${ended% *}
since_ms=${ended#* }
case "$end_id$since_ms" in '' | *[!0-9]*) harness "no task.cancelled record was seeded: [$ended]" ;; esac
[ "$(scalar "select state from mission_tasks where id = 1")" = cancelled ] || harness "task 1 did not fold to cancelled"

# The alert as the alert step fires it (crates/spawn-cli/src/alerts/missions.rs,
# mission_idle) 15 min after the task ended, its words then.
fired_h=$(awk -v s="$since_ms" -v now="$(scalar "select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint")" \
    'BEGIN { printf "%.6f", (s + 900000 - now) / 3600000 }')
cat >"$WORK/alert.sql" <<SQL
\set ON_ERROR_STOP 1
begin;
create function pg_temp.ms(h numeric) returns bigint language sql as \$\$
    select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint + round(h * 3600000)::bigint \$\$;
create temp sequence seed_seq start 200000;
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
values ('agent_control', 'session_control', null, 'control', null,
        jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record',
            jsonb_build_object('type', 'alert.fired', 'key', 'mission_idle:1:$end_id', 'kind', 'mission_idle',
                'subject', 'mission #1', 'notice', false,
                'text', 'mission #1 has had no task in work for 15 min since its last task ended: its objective backlog has nothing open to assign',
                'evidence', jsonb_build_object('mission', 1, 'since_ms', $since_ms, 'event_id', $end_id,
                    'idle_ms', 900000, 'reading_ms', $since_ms + 900000)))),
        nextval('seed_seq'), pg_temp.ms($fired_h));
commit;
select spawn_control_refold();
SQL
capture psql -d "$SPAWN_DB_NAME" -q -f "$WORK/alert.sql"
[ "$status" -eq 0 ] || harness "seeding the alert failed: $(err)"

web=$WORK/web
mkdir -p "$web"
printf '<!doctype html><title>spawn</title>\n' >"$web/index.html"
"$SPAWN_BIN" serve --address "127.0.0.1:0" --web "$web" >"$WORK/serve.log" 2>&1 &
serve_pid=$!
port=""
i=0
while [ "$i" -lt 100 ]; do
    i=$((i + 1))
    port=$(sed -n 's#^serve: http://[^ ]*:\([0-9][0-9]*\) .*#\1#p' "$WORK/serve.log" 2>/dev/null | head -n 1)
    [ -n "$port" ] && break
    sleep 0.1
done
[ -n "$port" ] || harness "serve did not start: $(head -c 400 "$WORK/serve.log")"
for path in alerts missions home; do
    code=$(curl -s --noproxy '*' -o "$WORK/$path.json" -w '%{http_code}' "http://127.0.0.1:$port/api/$path" 2>/dev/null) || code=000
    [ "$code" = 200 ] || harness "GET /api/$path answered $code"
done
cp "$WORK/alerts.json" "$WORK/api.json"
[ "$(jq -c --argjson s "$since_ms" '[.[] | select(.kind == "mission_idle") | [.subject, .state, .evidence.since_ms == $s, (.text | test("for 15 min since"))]]' "$WORK/alerts.json")" = '[["mission #1","open",true,true]]' ] ||
    harness "/api/alerts does not hold the seeded mission_idle alert: $(jq -c '[.[] | {kind, subject, state, evidence}]' "$WORK/alerts.json" | head -c 600)"

# --- (1) the item's words, as of now -----------------------------------------------------

cat >"$WORK/idle.test.mjs" <<'TEST'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const env = process.env;
const { normalizeHome, subjectWords } = await import(pathToFileURL(`${env.BB_TREE}/web/src/homeModel.ts`).href);
const alerts = JSON.parse(readFileSync(`${env.BB_WORK}/alerts.json`, "utf8"));
const home = normalizeHome(JSON.parse(readFileSync(`${env.BB_WORK}/home.json`, "utf8")));
const idle = alerts.find((alert) => alert.kind === "mission_idle" && alert.state === "open");
const fired = `mission #1 has had no task in work for 15 min since its last task ended: its objective backlog has nothing open to assign`;
// /api/home was worked out after the alert fired, with its alerts and missions read.
const readAfter = () => {
  assert.ok(idle, "the seeded mission_idle alert is open");
  assert.equal(idle.text, fired, "the alert's words, as it fired");
  assert.ok(home.generated_at_ms >= idle.fired_at_ms, `/api/home was worked out at ${home.generated_at_ms}, before the alert fired at ${idle.fired_at_ms}`);
  assert.deepEqual(home.freshness.incomplete.filter((read) => read.source === "alerts" || read.source === "missions"), [],
    "/api/home read the alerts and the missions");
};
const idleItems = () => home.action_required.items.filter((item) => item.subject.kind === "alert" && item.subject.alert_kind === "mission_idle");

test("(1) Home never says the alert's time as it fired; it says the mission idle", () => {
  readAfter();
  assert.equal(idle.evidence.since_ms, Number(env.BB_SINCE_MS), "the alert's since_ms: when the mission's last task ended");
  assert.deepEqual(idleItems().map((item) => item.key), [], "Needs you keeps mission_idle to the alerts log");
  assert.ok(!JSON.stringify(home).includes("for 15 min since"), "no word of /api/home says the alert's time as it fired");
  const row = home.missions.items.find((entry) => entry.id === 1);
  assert.equal(row?.status.kind, "idle", "mission #1's row on Home");
  assert.deepEqual(row.in_flight, [], "mission #1 has no task in work");
});
TEST
if ! BB_TREE=$tree BB_WORK=$WORK BB_SINCE_MS=$since_ms node --test "$WORK/idle.test.mjs" >"$WORK/idle.out" 2>&1; then
    check_failed "(1) /api/alerts and /api/home under web/src/homeModel.ts: $(grep -E '^not ok|AssertionError|expected|actual|Error' "$WORK/idle.out" | head -n 12 | tr '\n' ' ' | head -c 1200)"
fi
note "(1) checked: Home says the mission idle, never the alert's time as it fired"

if [ -s "$WORK/failures" ]; then
    asserted=1
    echo "071: $(wc -l <"$WORK/failures") check(s) failed" >&2
    exit 1
fi
echo "071: Home says a mission without work idle and never the time its alert fired with; the alert keeps its since_ms"
exit 0
