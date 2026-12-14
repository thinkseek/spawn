#!/bin/sh
# Black box 176: core metric set (2026-11-14) — 3 lines (storage, performance,
# sustainability), not_measured_yet, alert_figures, diagnostics, ignored_ranges,
# coreLinesView, and loop guardrail_out_of_range alerts.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

tests_made=""
diag_176() {
    [ ! -s "$WORK/lines.json" ] || { echo "176: last answer:" >&2; head -c 4000 "$WORK/lines.json" >&2; echo >&2; }
    [ ! -s "$WORK/loop.log" ] || { echo "176: loop tail:" >&2; tail -n 10 "$WORK/loop.log" >&2; }
    if [ -n "$database_made" ]; then
        psql -d "$SPAWN_DB_NAME" -tA -c "select subject, state, evidence::text
            from spawn_alerts where kind = 'guardrail_out_of_range' order by fired_event_id" >&2 2>/dev/null || true
    fi
}
bb_init_loop_world 176 bb_176_core_set bb-176 diag_176 psql git jq od bash sed grep awk curl node
bb_require_web_tree
[ -f "$tree/web/src/home.ts" ] || harness "no web/src/home.ts under $tree"
TESTS_DB="bb_176_tests_$run"
cleanup() {
    bb_scenario_stop_loop
    stop_serve
    bb_stop_herdr
    if [ -n "$tests_made" ]; then
        psql -d postgres -q -c "drop database if exists $TESTS_DB with (force)" >/dev/null 2>&1 || true
    fi
    bb_scenario_database_drop
    bb_rm_tree "$WORK"
}
bb_make_quiet_engine

SPAWN_ALERT_GUARDRAIL_SECS=1
SPAWN_GUARDRAIL_RAISE_SECS=6
SPAWN_GUARDRAIL_CLEAR_SECS=6
export SPAWN_ALERT_GUARDRAIL_SECS SPAWN_GUARDRAIL_RAISE_SECS SPAWN_GUARDRAIL_CLEAR_SECS
bb_scenario_init_db

lines_json() { bb_http "$WORK/lines.json" --noproxy '*' "$base/api/core-lines"; }
alerts_json() { bb_api_get /api/alerts "$WORK/alerts.json"; }
answer() { jq -c "$1" "$WORK/lines.json"; }

seed_now=$(bb_db_now_ms)
{
    bb_sql_seed_preamble "$seed_now"
    cat <<'SQL'
create function pg_temp.bridge(h numeric, name text, detail jsonb) returns void language sql as $$
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms)
    values ('agent_worker_w_1', 'session_worker_w_1', 'exec_bb_176_w', 'bridge', null,
            jsonb_build_object('name', name, 'detail', detail), nextval('seed_seq'), pg_temp.ms(h)) $$;
select pg_temp.bridge(-10, 'execution.started', '{"engine":"claude","workspace":"local:/w/a","command_id":176}');
select pg_temp.bridge(-2, 'execution.ended', '{"cause":"exited","exit_code":0}');
select pg_temp.rec_h(-5, '{"type":"mission.resumed","id":1}');
commit;
SQL
} >"$WORK/seed.sql"
bb_seed_sql "$WORK/seed.sql"

S=$WORK/scratch
mkdir -p "$S/idle" "$SPAWN_WORKSPACE_ROOT/nightly"
head -c 400000 /dev/zero >"$S/idle/data"
find "$S/idle" -exec touch -h -d '2 days ago' {} + || harness "cannot age the idle folder"
idle_bytes=$(find "$S/idle" -type f -printf '%s\n' | awk '{ s += $1 } END { print s }')
printf '{"v":1,"main":"bbbb","at":%s,"state":"red","failed":["023.sh"],"last_green":"aaaa","red_since":"bbbb","flaky":[],"skipped":[],"gates_beside":0,"skipped_runs":0,"judged_at":%s}\n' \
    "$((seed_now - 3600000))" "$((seed_now - 3600000))" >"$SPAWN_WORKSPACE_ROOT/nightly/supply.json"

psql -d postgres -tA -c "create database $TESTS_DB" >/dev/null 2>&1 || harness "cannot create $TESTS_DB"
tests_made=1
SPAWN_TEST_DATABASE_URL="$server_url/$TESTS_DB"
export SPAWN_TEST_DATABASE_URL
unset SPAWN_FLEET_TEST_DATABASE_URL SPAWN_CORE_LINES_FILE 2>/dev/null || true
sh -c 'exit 0' &
dead_pid=$!
wait "$dead_pid" || true
[ ! -e "/proc/$dead_pid" ] || harness "exited process $dead_pid still exists"
psql -d "$TESTS_DB" -q -v ON_ERROR_STOP=1 >/dev/null 2>&1 <<SQL || harness "seeding test database failed"
create schema spawn_test_${dead_pid}_a_0_old;
comment on schema spawn_test_${dead_pid}_a_0_old is '{"made_at_ms": $((seed_now - 25 * 3600000))}';
SQL

cat >"$SPAWN_WORKSPACE_ROOT/core-lines.json" <<JSON
{"ranges": {
  "storage.bytes_per_landing": {"max": 52428800},
  "observability.interventions_per_agent_hour": {"max": 0.1},
  "storage.free_bytes": {"min": 1000000000000000000},
  "storage.unowned_scratch_bytes": {"max": 0},
  "recoverability.nightly_red": {"max": 0},
  "storage.leaked_test_schemas": {"max": 0},
  "storage.days_left": {"min": 180},
  "storage.database_ratio": {"max": 10},
  "storage.free_bites": {"min": 1}
 },
 "storage": {"scratch_roots": ["$S"]}}
JSON
start_serve

# (1)-(4) /api/core-lines
walked() {
    [ "$(lines_json)" = 200 ] &&
        [ "$(answer '[(.diagnostics // [])[] | select(.key == "storage.unowned_scratch_bytes") | .value | numbers] | length')" = 1 ]
}
if ! wait_until 60 walked; then
    code=$(lines_json)
    [ "$code" = 200 ] || harness "GET /api/core-lines answered $code: $(head -c 300 "$WORK/lines.json")"
    check_failed "(3) no storage.unowned_scratch_bytes value within 60 s"
fi
cp "$WORK/lines.json" "$WORK/answer.json"

want_lines='[{"line":"storage","north_star":"storage.bytes_per_landing",'
want_lines="$want_lines"' "guardrails":["storage.rebuildable_bytes","storage.kept_share"]},'
want_lines="$want_lines"'{"line":"performance","north_star":"performance.report_to_live",'
want_lines="$want_lines"' "guardrails":["performance.gate_time","performance.decided_nothing","performance.first_pass"]},'
want_lines="$want_lines"'{"line":"sustainability","north_star":"observability.interventions_per_agent_hour",'
want_lines="$want_lines"' "guardrails":["recoverability.restores_passed","observability.needs_you_right","observability.unpriced_share","recoverability.cloud_dump_age"]}]'
expect_eq "$(answer '[.lines[] | {line, north_star: .north_star.key, guardrails: [.guardrails[].key]}]')" \
    "$(printf '%s' "$want_lines" | jq -c .)" "(1) the three lines in order, each north star and its guardrails"
note "(1) checked: the lines"

want_s='[{"key":"storage.bytes_per_landing","value":null,"range":{"max":52428800},"state":"not_measured_yet"},'
want_s="$want_s"'{"key":"storage.rebuildable_bytes","value":null,"range":null,"state":"not_measured_yet"},'
want_s="$want_s"'{"key":"storage.kept_share","value":null,"range":null,"state":"not_measured_yet"}]'
expect_eq "$(answer '[.lines[0] | ([.north_star] + .guardrails)[] | {key, value, range, state}]')" \
    "$want_s" "(2) storage north star, S1 and S2: not measured yet"
expect_eq "$(answer '[.lines[1:][] | ([.north_star] + .guardrails)[] | select(.state == "not_measured_yet") | .key]')" '[]' \
    "(2) no performance or sustainability figure is not measured yet"
expect_eq "$(answer '.lines[2].north_star | {value, window, range, state}')" \
    '{"value":0.125,"window":"24h","range":{"max":0.1},"state":"out"}' "(2) sustainability north star"
note "(2) checked: not measured yet, and a real value"

want_af='[{"line":"sustainability","key":"recoverability.cloud_bundle_age"},'
want_af="$want_af"'{"line":"sustainability","key":"recoverability.nightly_age"},'
want_af="$want_af"'{"line":"sustainability","key":"recoverability.nightly_red"}]'
expect_eq "$(answer '[(.alert_figures // [])[] | {line, key}]')" "$want_af" "(3) alert figures with line"
expect_eq "$(answer '[(.diagnostics // [])[] | select(.key == "storage.free_bytes") | {valued: (.value | type == "number"), range, state}]')" \
    '[{"valued":true,"range":null,"state":"no_range"}]' "(3) free disk diagnostic"
expect_eq "$(answer '[(.alert_figures // [])[] | select(.key == "recoverability.nightly_red") | {line, value, range, state}]')" \
    '[{"line":"sustainability","value":1,"range":{"max":0},"state":"out"}]' "(3) nightly_red alert figure"
want_diag='["storage.free_bytes","storage.unowned_scratch_bytes","storage.disk_fall",'
want_diag="$want_diag"'"storage.grew_most","storage.archive_growth","storage.leaked_test_schemas","storage.landed_scratch_bytes"]'
expect_eq "$(answer '[(.diagnostics // [])[].key]')" "$want_diag" "(3) diagnostics in order"
expect_eq "$(answer '[(.diagnostics // [])[] | select(.key == "storage.unowned_scratch_bytes") | {name, value, range, state}]')" \
    "[{\"name\":\"Scratch nobody owns\",\"value\":$idle_bytes,\"range\":{\"max\":0},\"state\":\"out\"}]" \
    "(3) scratch nobody owns"
expect_eq "$(answer '[.lines[] | ([.north_star] + .guardrails)[].key]
    | map(select(. == "storage.free_bytes" or . == "storage.unowned_scratch_bytes"
        or startswith("storage.disk_") or . == "performance.usd_per_landing"))')" \
    '[]' "(3) no alert figure or diagnostic is on a line"
expect_eq "$(answer '[(.diagnostics // [])[] | select(.line != null) | {line, key, value, range, state}]')" \
    '[{"line":"storage","key":"storage.leaked_test_schemas","value":1,"range":{"max":0},"state":"out"}]' \
    "(3) leaked test schemas diagnostic"
note "(3) checked: the alert figures and the diagnostics"

dropped='["storage.days_left","storage.database_ratio","storage.test_database_bytes","storage.test_database_schemas","observability.not_measured"]'
expect_eq "$(jq -c --argjson d "$dropped" \
    '[(.lines[] | ([.north_star] + .guardrails)[]), (.alert_figures // [])[], (.diagnostics // [])[] | .key | select(IN($d[]))]' \
    "$WORK/lines.json")" '[]' "(4) no dropped figure in lists"
want_ign='[{"key":"storage.database_ratio","reason":"retired by the owner'\''s core metric set (2026-11-14)"},'
want_ign="$want_ign"'{"key":"storage.days_left","reason":"retired by the owner'\''s core metric set (2026-11-14)"},'
want_ign="$want_ign"'{"key":"storage.free_bites","reason":"unknown figure"},'
want_ign="$want_ign"'{"key":"storage.free_bytes","reason":"an alert of its own (disk_low, objective 204)"}]'
expect_eq "$(answer '.ignored_ranges | sort_by(.key)')" "$want_ign" "(4) ignored ranges reasons"
note "(4) checked: the dropped figures"

# (5) web/src/coreLines.ts
cat >"$WORK/set.test.mjs" <<'TEST'
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
const { coreLinesView } = await import(`${process.env.BB_TREE}/web/src/coreLines.ts`);
const answer = JSON.parse(readFileSync(`${process.env.BB_WORK}/answer.json`, "utf8"));

test("(5) the three rows, not measured yet, the diagnostics apart", () => {
  const view = coreLinesView(answer);
  assert.deepEqual(view.rows.map((r) => r.line), ["Storage", "Performance", "Sustainability"]);
  assert.deepEqual(view.rows[0].north_star,
    { name: "Bytes a landing leaves behind", value: "not measured yet", range: "50.0 MB or less", tone: "muted" });
  assert.deepEqual(view.rows[0].guardrails.map((m) => m.value), ["not measured yet", "not measured yet"]);
  const star = view.rows[2].north_star;
  assert.match(star.name, /^Human interventions per agent-hour/);
  assert.equal(star.tone, "warning");
  assert.ok(!["not measured yet", "not collected yet"].includes(star.value));
  const names = view.rows.flatMap((r) => [r.north_star, ...r.guardrails]).map((m) => m.name);
  assert.ok(!names.includes("Free disk") && !names.some((n) => n.startsWith("Scratch nobody owns")));
  assert.equal(view.diagnostics.length, 7);
  assert.match(view.diagnostics[0].name, /^Free disk/);
  assert.notEqual(view.diagnostics[0].tone, "warning");
  assert.deepEqual(view.diagnostics[1].tone, "warning");
  assert.match(view.diagnostics[1].name, /^Scratch nobody owns/);
});
TEST
bb_run_node_test "(5) web/src/coreLines.ts" "$WORK/set.test.mjs" "$WORK/set.out" BB_TREE="$tree" BB_WORK="$WORK"
note "(5) checked: the card's model"

# (6) loop alerts
start_loop
alert_of() {
    alerts_json
    jq -c --arg s "guardrail $1" '[.[] | select(.kind == "guardrail_out_of_range" and .subject == $s)]' "$WORK/alerts.json"
}
open_for() { [ "$(alert_of "$1" | jq '[.[] | select(.state == "open")] | length')" = 1 ]; }
for pair in "observability.interventions_per_agent_hour:sustainability" \
    "recoverability.nightly_red:sustainability" "storage.leaked_test_schemas:storage"; do
    key=${pair%%:*}
    line=${pair#*:}
    wait_until 60 open_for "$key" || check_failed "(6) $key has no open guardrail_out_of_range alert within 60 s"
    expect_eq "$(alert_of "$key" | jq -c '[.[] | .evidence | {line, key}]')" \
        "[{\"line\":\"$line\",\"key\":\"$key\"}]" "(6) $key alert names $line"
done
sleep 12
alerts_json
expect_eq "$(jq -c '[.[] | select(.kind == "guardrail_out_of_range") | .subject] | unique' "$WORK/alerts.json")" \
    '["guardrail observability.interventions_per_agent_hour","guardrail recoverability.nightly_red","guardrail storage.leaked_test_schemas"]' \
    "(6) no alert for plain diagnostics"
note "(6) checked: the alerts"

bb_expect_failures_empty
echo "176: the Core lines answer and card are the owner's core metric set: three lines, figures not measured yet said so, alert figures and diagnostics apart, dropped figures retired"
exit 0
