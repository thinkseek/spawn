#!/bin/sh
# Black box 065: host.storage samples, /api/fleet health.storage, and
# web/src/resources.ts storageView (archive growth, Claude Code transcripts,
# workspaces, database + 5 largest tables, days_left).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

diag_065() {
    [ ! -s "$WORK/loop.log" ] || { echo "065: the loop's last lines:" >&2; tail -n 10 "$WORK/loop.log" >&2; }
    if [ -n "$database_made" ]; then
        echo "065: the host.storage records:" >&2
        psql -d "$SPAWN_DB_NAME" -tA -c "select recorded_at_ms, kind -> 'detail' -> 'record' from spawn_events
            where kind -> 'detail' -> 'record' ->> 'type' = 'host.storage' order by id" >&2 2>/dev/null || true
    fi
    [ ! -s "$WORK/api.json" ] || { echo "065: the answer's storage:" >&2; jq -c '.health.storage' "$WORK/api.json" >&2 2>/dev/null || true; }
}
bb_init_loop_world 065 bb_065_runs bb-065 diag_065 psql git jq od bash sed grep awk curl node df head
bb_require_web_tree
[ -f "$tree/web/src/home.ts" ] || harness "no web/src/home.ts under $tree"
bb_make_quiet_engine
bb_scenario_init_db

near() {
    [ -n "$1" ] && [ "$1" != null ] &&
        awk -v g="$1" -v w="$2" -v s="$3" 'BEGIN { d = g - w; if (d < 0) d = -d; exit !(d <= s) }'
}

MIB=1048576
root=$SPAWN_WORKSPACE_ROOT
projects=$SPAWN_CLAUDE_PROJECTS
mkdir -p "$root/.transcripts/agent_a" "$root/.transcripts/agent_b" "$root/agent_c" "$projects/-bb-one" "$projects/-bb-two"
blob() { head -c "$2" /dev/zero >"$1"; }
blob "$root/.transcripts/agent_a/a1.jsonl" $((3 * MIB))
blob "$root/.transcripts/agent_a/a2.jsonl" $((4 * MIB))
blob "$root/.transcripts/agent_b/b1.jsonl" $((5 * MIB))
blob "$root/agent_c/big.bin" $((2 * MIB))
blob "$projects/-bb-one/s1.jsonl" $((MIB / 2))
blob "$projects/-bb-one/s2.jsonl" $((MIB / 4))
blob "$projects/-bb-two/s3.jsonl" $((MIB / 4))

cat >"$WORK/seed.sql" <<SQL
\set ON_ERROR_STOP 1
create temp sequence seed_seq start 100000;
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms)
select 'agent_control', 'session_control', null, 'control', null,
       jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record', r)),
       nextval('seed_seq'), (floor(extract(epoch from clock_timestamp()) * 1000))::bigint - ago_ms
  from (values
    (561600000::bigint, jsonb_build_object('type', 'host.storage', 'archive_bytes', 5 * $MIB, 'archive_files', 1,
                                           'projects_bytes', 9 * $MIB, 'projects_files', 40)),
    (7200000::bigint, jsonb_build_object('type', 'host.storage', 'archive_bytes', 11 * $MIB, 'archive_files', 3,
                                         'projects_bytes', 9 * $MIB, 'projects_files', 40))) v(ago_ms, r)
 order by ago_ms desc;
SQL
bb_seed_sql "$WORK/seed.sql"
oldest_ms=$(q "select min(recorded_at_ms) from spawn_events where kind -> 'detail' -> 'record' ->> 'type' = 'host.storage'")
seeded_max=$(q "select max(id) from spawn_events")

# (1) the loop's sample
start_loop
sampled() {
    [ -n "$(q "select id from spawn_events where id > $seeded_max
                 and kind -> 'detail' -> 'record' ->> 'type' = 'host.storage' limit 1")" ]
}
if wait_until 60 sampled; then
    expect_eq "$(q "select (kind -> 'detail' -> 'record') - 'type' from spawn_events where id > $seeded_max
                      and kind -> 'detail' -> 'record' ->> 'type' = 'host.storage' order by id limit 1" |
        jq -cS '{archive_bytes, archive_files, projects_bytes, projects_files}')" \
        "{\"archive_bytes\":$((12 * MIB)),\"archive_files\":3,\"projects_bytes\":$MIB,\"projects_files\":3}" \
        "(1) the loop's host.storage sample at its start"
else
    check_failed "(1) the loop recorded no host.storage sample within 60 s of its start"
fi
note "(1) checked: the loop's sample"

# (2) GET /api/fleet health.storage
db_before=$(scalar "select pg_database_size(current_database())")
table_sizes() {
    scalar "select coalesce(json_object_agg(c.relname, pg_total_relation_size(c.oid)), '{}')
              from pg_class c join pg_namespace n on n.oid = c.relnamespace
             where c.relkind in ('r', 'p') and n.nspname = 'public'" | jq -c . ||
        harness "psql's table sizes are not JSON"
}
tables_before=$(table_sizes)
start_serve
bb_api_get /api/fleet "$WORK/api.json"
df_free=$(df -B1 --output=avail "$root" | tail -n 1 | tr -d ' ')
db_bytes=$(scalar "select pg_database_size(current_database())")
tables_after=$(table_sizes)
[ -n "$tables_before" ] && [ -n "$tables_after" ] || harness "psql read no table sizes"
for value in "$df_free" "$db_before" "$db_bytes"; do
    case "$value" in '' | *[!0-9]*) harness "df or psql read nothing: [$df_free] [$db_before] [$db_bytes]" ;; esac
done
storage() { jq -c ".health.storage | $1" "$WORK/api.json"; }

expect_eq "$(storage '.archive | {path, bytes, files}')" \
    "{\"path\":\"$root/.transcripts\",\"bytes\":$((12 * MIB)),\"files\":3}" "(2) the archive: 12 MiB in 3 files"
expect_eq "$(storage '.projects | {path, bytes, files, before}')" \
    "{\"path\":\"$projects\",\"bytes\":$MIB,\"files\":3,\"before\":40}" "(2) Claude Code's projects"
expect_eq "$(storage '.workspaces | {path, bytes}')" \
    "{\"path\":\"$root\",\"bytes\":$((2 * MIB))}" "(2) the workspaces: 2 MiB outside archive"
read_at=$(storage '.read_at_ms')
asked_ms=$(bb_db_now_ms)
near "$read_at" "$asked_ms" 600000 || check_failed "(2) read_at_ms [$read_at] outside 10 min of [$asked_ms]"
growth=$(storage '.growth_bytes_per_day')
if [ "$read_at" != null ] && [ -n "$read_at" ]; then
    want_growth=$(awk -v b=$((7 * MIB)) -v ms=$((read_at - oldest_ms)) 'BEGIN { printf "%d", b * 86400000 / ms }')
    near "$growth" "$want_growth" "$((want_growth / 100))" ||
        check_failed "(2) growth_bytes_per_day [$growth], expected ~[$want_growth]"
fi
free=$(storage '.free_bytes')
slack=$((df_free / 100 > 64 * MIB ? df_free / 100 : 64 * MIB))
near "$free" "$df_free" "$slack" || check_failed "(2) free_bytes [$free] vs df [$df_free] (slack $slack)"
if [ "$(storage 'has("persistent_growth_bytes_per_day")')" = true ]; then
    persistent=$(storage '.persistent_growth_bytes_per_day')
    if [ "$free" != null ] && [ "$persistent" != null ] && [ "$persistent" -gt 0 ] 2>/dev/null; then
        expect_eq "$(storage '.days_left')" "$((free / persistent))" "(2) days_left over persistent growth"
    else
        expect_eq "$(storage '.days_left')" null "(2) days_left null without persistent growth > 0"
    fi
elif [ "$free" != null ] && [ "$growth" != null ] && [ "$growth" -gt 0 ] 2>/dev/null; then
    expect_eq "$(storage '.days_left')" "$((free / growth))" "(2) days_left over growth"
fi
got_db=$(storage '.database.bytes')
awk -v g="$got_db" -v lo="$((db_before - db_before / 100))" -v hi="$((db_bytes + db_bytes / 100))" \
    'BEGIN { exit !(g ~ /^[0-9]+$/ && g >= lo && g <= hi) }' ||
    check_failed "(2) database.bytes [$got_db] outside [$db_before..$db_bytes] (1% slack)"

table_problems=$(jq -r --argjson b "$tables_before" --argjson a "$tables_after" '
    def slack(x): ([x / 100, 8192] | max);
    (.health.storage.database.tables // null) as $t
    | if ($t | type) != "array" then "the tables are not a list: \($t | tojson)"
      else
        ([($b | length), 5] | min) as $want | ([$t[].name]) as $names | ($t | map(.bytes) | min) as $low
        | (if ($t | length) != $want then "\($t | length) tables listed, not \($want)" else empty end),
          ($t[] | . as $r
            | if $b[$r.name] == null or $a[$r.name] == null then "\($r.name | tojson) is no table of the database"
              elif ($r.bytes | type) != "number"
                   or $r.bytes < $b[$r.name] - slack($b[$r.name])
                   or $r.bytes > $a[$r.name] + slack($a[$r.name])
              then "\($r.name) at \($r.bytes | tojson) bytes, outside [\($b[$r.name])..\($a[$r.name])]"
              else empty end),
          (range(1; $t | length) as $i
            | select(($t[$i - 1].bytes | type) == "number" and ($t[$i].bytes | type) == "number"
                     and $t[$i - 1].bytes < $t[$i].bytes)
            | "\($t[$i - 1].name) (\($t[$i - 1].bytes)) before larger \($t[$i].name) (\($t[$i].bytes))"),
          ($b | to_entries[]
            | select(.key as $k | $names | any(. == $k) | not)
            | select(($low | type) == "number" and .value > $low + slack($low))
            | "\(.key) (\(.value)) left out, larger than smallest listed (\($low))")
      end' "$WORK/api.json" 2>&1) || harness "jq could not read tables: $table_problems"
[ -z "$table_problems" ] || check_failed "(2) 5 largest tables: $(printf '%s' "$table_problems" | tr '\n' ';' | head -c 700)"
note "(2) checked: the answer"

# (3) web/src/resources.ts storageView
cat >"$WORK/storage.test.mjs" <<'TEST'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const env = process.env;
const { storageView } = await import(pathToFileURL(`${env.BB_TREE}/web/src/resources.ts`).href);
const storage = JSON.parse(readFileSync(`${env.BB_WORK}/api.json`, "utf8")).health.storage;
const mb = (bytes) => `${(bytes / 1024 ** 2).toFixed(1)} MB`;
const NAMED = ["Transcript archive", "Claude Code transcripts", "Workspaces", "Database"];
const named = (view, name) => {
  const found = view.rows.filter((r) => r.name === name);
  assert.equal(found.length, 1, `one "${name}" row`);
  return found[0];
};
test("(3) the rows: what uses the disk", () => {
  const view = storageView(storage);
  assert.deepEqual(view.rows.map((r) => r.name).filter((n) => NAMED.includes(n)), NAMED);
  assert.deepEqual([named(view, NAMED[0]).size, named(view, NAMED[0]).note],
    ["12.0 MB", `grows about ${mb(storage.growth_bytes_per_day)} a day`]);
  assert.deepEqual([named(view, NAMED[1]).size, named(view, NAMED[1]).note], ["1.0 MB", "3 files, down from 40"]);
  assert.equal(named(view, NAMED[2]).size, "2.0 MB");
  assert.match(named(view, NAMED[3]).note, new RegExp(`^largest: ${storage.database.tables[0].name} \\d+\\.\\d (MB|GB)(, |$)`));
});
test("(3) without a fall, without a growth, and in GB", () => {
  const steady = storageView({ ...storage, projects: { ...storage.projects, before: 3 } });
  assert.equal(named(steady, NAMED[1]).note, "3 files");
  const young = storageView({ ...storage, growth_bytes_per_day: null, days_left: null });
  assert.deepEqual([named(young, NAMED[0]).note, young.lasts], ["not measured yet", null]);
  assert.equal(named(storageView({ ...storage, archive: { ...storage.archive, bytes: 3 * 1024 ** 3 } }), NAMED[0]).size, "3.0 GB");
});
test("(3) how long the disk lasts", () => {
  const lasts = storageView(storage).lasts;
  if (storage.days_left == null) assert.equal(lasts, null);
  else assert.ok(typeof lasts === "string" && lasts.startsWith(`about ${storage.days_left.toLocaleString("en-US")} days at `));
});
TEST
bb_run_node_test "(3) web/src/resources.ts storageView over the answer" "$WORK/storage.test.mjs" "$WORK/storage.out" \
    BB_TREE="$tree" BB_WORK="$WORK"
note "(3) checked: the card's words"

bb_expect_failures_empty
echo "065: the page says what uses the disk, what the archive grows by, how long the disk lasts, and when Claude Code's transcripts fall"
exit 0
