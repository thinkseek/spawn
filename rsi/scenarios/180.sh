#!/bin/sh
# Black box 180: daily host.storage_bytes extent-deduplicated reading outside
# owner quiet-hold; skips during hold, deduplicates reflinks & exclusions, and
# skips repeat within 24h. Exits 6 (cannot_judge) if TMPDIR lacks reflinks.
set -eu

asserted=""
cannot_judge() {
    echo "180: cannot_judge: $*" >&2
    exit 6
}
tree=$(pwd)
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

extents=$tree/scripts/storage-extents.py
[ -f "$extents" ] || extents=$controller/scripts/storage-extents.py
diag_180() {
    [ ! -s "$WORK/loop.log" ] || { echo "180: storage lines:" >&2; grep -i "storage" "$WORK/loop.log" | tail -n 8 >&2 || true; }
    if [ -n "$database_made" ]; then
        psql -d "$SPAWN_DB_NAME" -tA -c "select recorded_at_ms, kind -> 'detail' -> 'record' -> 'sources'
            from spawn_events where kind -> 'detail' -> 'record' ->> 'type' = 'host.storage_bytes' order by id" >&2 2>/dev/null || true
    fi
}
bb_init_loop_world 180 bb_180_storage_bytes bb-180 diag_180 psql jq od sed grep head cp sync python3 nice
finish() {
    bb_finish_begin
    if [ "$rc" -ne 0 ] && [ "$rc" -ne 6 ]; then diag_180; fi
    cleanup
    if [ "$rc" -eq 0 ]; then exit 0; fi
    if [ "$rc" -eq 6 ]; then exit 6; fi
    if [ "$rc" -eq 1 ] && [ -n "$asserted" ]; then exit 1; fi
    [ "$rc" -eq 2 ] || echo "180: harness: unexpected exit $rc" >&2
    exit 2
}
trap finish EXIT
bb_make_quiet_engine

unset SPAWN_SESSION_BACKUP_STATUS SPAWN_FLEET_TEST_DATABASE_URL SPAWN_STORAGE_EXTENTS \
    SPAWN_QUIET_HOLD_FILE XDG_CACHE_HOME 2>/dev/null || true
SPAWN_DISPATCH=0
SPAWN_CORE_LINES_FILE=$WORK/core-lines.json
quiet=$WORK/owner-gate.state
SPAWN_STORAGE_EXTENTS=$extents
export SPAWN_DISPATCH SPAWN_CORE_LINES_FILE SPAWN_STORAGE_EXTENTS

tries=0
while :; do
    capture env -u SPAWN_TEST_DATABASE_URL "$SPAWN_BIN" init-db
    [ "$status" -eq 0 ] && break
    tries=$((tries + 1))
    [ "$tries" -lt 5 ] || harness "init-db failed $tries times: $(err)"
    sleep 1
done

start_loop_180() {
    env -u SPAWN_TEST_DATABASE_URL "$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1 &
    loop_pid=$!
}
readings() { q "select count(*) from spawn_events where kind -> 'detail' -> 'record' ->> 'type' = 'host.storage_bytes'"; }

KIB=1024
MIB=1048576
scratch=$WORK/scratch
cache=$HOME/.cache
mkdir -p "$scratch/pg" "$cache" "$SPAWN_WORKSPACE_ROOT/.transcripts/agent_a" "$SPAWN_CLAUDE_PROJECTS/-bb"
blob() { head -c "$2" /dev/urandom >"$1"; }
blob "$scratch/a.bin" $((4 * MIB))
blob "$scratch/pg/held.bin" $((2 * MIB))
blob "$cache/c.bin" $((1 * MIB))
blob "$SPAWN_WORKSPACE_ROOT/.transcripts/agent_a/t.jsonl" $((256 * KIB))
blob "$SPAWN_CLAUDE_PROJECTS/-bb/s.jsonl" $((256 * KIB))
sync "$scratch/a.bin" "$cache/c.bin"
cp --reflink=always "$scratch/a.bin" "$scratch/a-reflink.bin" 2>/dev/null ||
    cannot_judge "TMPDIR's file system makes no reflinks (cp --reflink=always failed under $WORK)"
cp --reflink=always "$cache/c.bin" "$scratch/c-reflink.bin" ||
    harness "build cache file could not be reflinked into scratch"
cp --reflink=never "$scratch/a.bin" "$scratch/a-plain.bin"
sync
cat >"$SPAWN_CORE_LINES_FILE" <<EOF
{"storage": {"scratch_roots": ["$scratch"], "scratch_exclude": ["$scratch/pg"], "quiet_hold_file": "$quiet"}}
EOF

now_ms=$(bb_db_now_ms)
cat >"$WORK/seed.sql" <<SQL
\set ON_ERROR_STOP 1
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms)
select 'agent_control', 'session_control', null, 'control', null,
       jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record',
           '{"type": "host.storage_bytes", "sources": {"scratch": {"bytes": 1}}}'::jsonb)),
       coalesce(max(session_seq), 0) + 1, $((now_ms - 2 * 86400000))
  from spawn_events where session_id = 'session_control';
SQL
bb_seed_sql "$WORK/seed.sql"
expect_eq "$(readings)" 1 "the seeded reading"

# (1) owner hold suppresses reading
printf 'IN PROGRESS fd-bb at 10:00\n' >"$quiet"
start_loop_180
held() { grep -q "storage bytes: not measured (owner gate)" "$WORK/loop.log"; }
if wait_until 60 held; then
    sleep 2
    expect_eq "$(readings)" 1 "(1) readings while quiet-hold says IN PROGRESS"
else
    check_failed "(1) loop did not log owner gate deferral within 60 s"
fi
stop_loop
note "(1) checked: no reading during a hold"

# (2) reading taken once hold ends
printf 'ENDED fd-bb at 10:05\n' >"$quiet"
start_loop_180
read_once() { [ "$(readings)" -ge 2 ]; }
if wait_until 120 read_once; then
    sources=$(q "select kind -> 'detail' -> 'record' -> 'sources' from spawn_events
                  where kind -> 'detail' -> 'record' ->> 'type' = 'host.storage_bytes' order by id desc limit 1")
    expect_eq "$(printf '%s' "$sources" | jq -c '.scratch.bytes')" $((8 * MIB)) "(2) scratch deduplicated bytes"
    expect_eq "$(printf '%s' "$sources" | jq -c '.build_cache.bytes')" $((1 * MIB)) "(2) build cache bytes"
    expect_eq "$(printf '%s' "$sources" | jq -c '.transcripts.bytes')" $((512 * KIB)) "(2) transcripts bytes"
    expect_eq "$(printf '%s' "$sources" | jq -c '.test_databases.bytes')" 0 "(2) test databases (none configured)"
    expect_eq "$(printf '%s' "$sources" | jq -c '.session_backups | has("not_measured")')" true "(2) session backups not_measured"
else
    check_failed "(2) loop recorded no host.storage_bytes reading within 120 s"
fi
stop_loop
note "(2) checked: the reading"

# (3) restart within the day takes no second reading
before=$(readings)
start_loop_180
sleep 8
expect_eq "$(readings)" "$before" "(3) readings after restart within the day"
stop_loop
note "(3) checked: no second reading within the day"

bb_expect_failures_empty
echo "180: the loop reads the real bytes on disk daily, each extent once, outside the owner's holds"
exit 0
