#!/bin/sh
# Domain matrix: Storage lifecycle, scratch owner/lease/release/sweep,
# disk_fall day vs 7-day worse rate, leaked test schemas, and storage alerts.
#
# Consolidates historical scenarios:
#   074, 085, 094, 097, 139, 140, 145, 155, 182, 202, 204, 215, 220,
#   222, 228, 232, 236.
#
# Exit status: 0 all checks passed; 1 assertion failed; 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-storage-gc
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] ||
    controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-storage-gc bb_mx_storage \
    psql jq od curl sed grep sha1sum cut awk find

fill_bytes() { # <path> <bytes>
    mkdir -p "$(dirname "$1")"
    head -c "$2" /dev/zero >"$1" || harness "cannot write $1"
}

# ---------------------------------------------------------------------------
# Case 1 (094, 140, 145, 155, 220, 232, 236):
# `spawn scratch claim|renew|release|sweep`, symlink/relative/lease refusals,
# releasing an already-deleted dir, `/api/core-lines` scratch walk & landed
# scratch bytes, and sweep removing landed build output.
# ---------------------------------------------------------------------------
case_scratch_leases_and_sweep() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    A=$(printf 'bb-140-a' | sha1sum | cut -c1-40)
    B=$(printf 'bb-140-b' | sha1sum | cut -c1-40)
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<SQL
select pg_temp.rec_h(-4, '{"type":"mission.added","id":1,"text":"Bb Storage: scratch","origin":"human","sources":[]}');
select pg_temp.rec_h(-4, '{"type":"task.assigned","id":1,"mission_id":1,"kind":"ephemeral","created_by":"resident","agent_id":"agent_w_1","session_id":"session_w_1","objective":7,"brief":"Obj 7"}');
select pg_temp.rec_h(-2, '{"type":"task.landed","id":1,"from":"$A","to":"$B"}');
select pg_temp.rec_h(-4, '{"type":"task.assigned","id":2,"mission_id":1,"kind":"ephemeral","created_by":"resident","agent_id":"agent_w_2","session_id":"session_w_2","objective":8,"brief":"Obj 8"}');
commit;
select spawn_control_refold();
SQL
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"

    S=$(cd "$WORK" && mkdir -p scratch && cd scratch && pwd -P)
    fill_bytes "$S/landed_obj/t/target/debug/bin" 4096
    printf 'Signature: 8a477f597d28d172789f06886806bc55\n' >"$S/landed_obj/t/target/CACHEDIR.TAG"
    fill_bytes "$S/landed_obj/src.rs" 200
    fill_bytes "$S/active_obj/work.txt" 1500
    fill_bytes "$S/gone_dir/tmp.dat" 512
    fill_bytes "$WORK/outside/target/secret" 1024
    ln -s "$WORK/outside" "$S/active_obj/link"
    ln -s "$S/landed_obj" "$S/alias"

    # Refusals (140): relative path, symlink dir, symlink build path, invalid lease hours.
    capture "$SPAWN_BIN" scratch claim relative/dir --agent rev-a --objective 1/7
    [ "$status" -ne 0 ] || check_failed "[140] relative scratch dir must be refused"
    capture "$SPAWN_BIN" scratch claim "$S/alias" --agent rev-a --objective 1/7
    [ "$status" -ne 0 ] || check_failed "[140] symlinked scratch dir must be refused"
    capture "$SPAWN_BIN" scratch claim "$S/active_obj" --agent rev-a --objective 1/8 --build link/target
    [ "$status" -ne 0 ] || check_failed "[140] symlinked build path must be refused"
    capture "$SPAWN_BIN" scratch claim "$S/active_obj" --agent rev-a --objective 1/8 --lease-hours 999
    [ "$status" -ne 0 ] || check_failed "[140] lease-hours > 168 must be refused"

    # Valid claims, renew, and releasing an already-removed folder (140/220).
    capture "$SPAWN_BIN" scratch claim "$S/landed_obj" --agent rev-e --objective 1/7 --build t/target
    [ "$status" -eq 0 ] || fail "[140] scratch claim landed_obj failed: $(err)"
    capture "$SPAWN_BIN" scratch claim "$S/active_obj" --agent rev-b --objective 1/8 --lease-hours 2
    [ "$status" -eq 0 ] || fail "[140] scratch claim active_obj failed: $(err)"
    capture "$SPAWN_BIN" scratch renew "$S/active_obj" --lease-hours 5
    [ "$status" -eq 0 ] || fail "[140] scratch renew active_obj failed: $(err)"
    capture "$SPAWN_BIN" scratch claim "$S/gone_dir" --agent rev-c --objective 1/8
    [ "$status" -eq 0 ] || fail "[220] scratch claim gone_dir failed: $(err)"
    python3 -I -c 'import shutil,sys; shutil.rmtree(sys.argv[1])' "$S/gone_dir"
    capture "$SPAWN_BIN" scratch release "$S/gone_dir"
    [ "$status" -eq 0 ] || check_failed "[220] releasing an already-gone scratch folder should exit 0: $(err)"

    # Seed an unowned directory (dead pid marker) for 094.
    sh -c 'exit 0' &
    dead=$!
    wait "$dead" || true
    fill_bytes "$S/orphan/data" 8192
    printf '%s 1\n' "$dead" >"$S/orphan/.spawn-owner"

    cat >"$SPAWN_WORKSPACE_ROOT/core-lines.json" <<JSON
{"ranges": {},
 "storage": {
   "scratch_roots": ["$S"],
   "scratch_bound_secs": 30
 }}
JSON

    start_serve
    bb_api_get /api/core-lines "$WORK/api.json"
    stop_serve

    expect_eq "$(jq -c '[.scratch.claimed[] | {agent, objective, landed}] | sort_by(.objective)' "$WORK/api.json")" \
        '[{"agent":"rev-e","objective":"1/007","landed":true},{"agent":"rev-b","objective":"1/008","landed":false}]' \
        "[140/155/232] /api/core-lines lists claimed scratch with landed status"
    expect_eq "$(jq -c '[.scratch.unowned[] | select(.path | endswith("/orphan"))] | length' "$WORK/api.json")" \
        '1' "[094/140] dead-pid scratch dir reported in scratch.unowned"

    # Release landed_obj so its tagged build dir becomes eligible; excuse any unreadable
    # host processes (145/236), verify dry-run keeps files, then --apply sweeps it.
    capture "$SPAWN_BIN" scratch release "$S/landed_obj"
    [ "$status" -eq 0 ] || fail "[145] scratch release landed_obj failed: $(err)"
    capture "$SPAWN_BIN" scratch sweep
    [ "$status" -eq 0 ] || fail "[145] scratch sweep dry-run failed: $(err)"
    awk -F'\t' '$1 == "unreadable" { print $2 }' "$WORK/out.txt" | sort >"$WORK/pairs.txt"
    set --
    while IFS= read -r pair; do
        [ -n "$pair" ] && set -- "$@" --excuse "$pair"
    done <"$WORK/pairs.txt"
    capture "$SPAWN_BIN" scratch sweep "$@"
    [ "$status" -eq 0 ] || fail "[145] scratch sweep reviewed failed: $(err)"
    digest=$(awk -F'\t' '$1 == "digest" { print $2 }' "$WORK/out.txt" | tail -n 1)
    [ -n "$digest" ] || fail "[145] scratch sweep printed no digest: $(out)"
    assert_file "$S/landed_obj/t/target/debug/bin"
    capture "$SPAWN_BIN" scratch sweep --apply "$@" --expect-digest "$digest"
    [ "$status" -eq 0 ] || fail "[145/236] scratch sweep --apply failed: $(err)"
    assert_no_file "$S/landed_obj/t/target/debug/bin"
    assert_file "$S/landed_obj/src.rs"
    assert_file "$S/active_obj/work.txt"
    note "case 1 (094/140/145/155/220/232/236) passed"
}

# ---------------------------------------------------------------------------
# Case 2 (074, 085, 097, 139, 182, 202, 204, 215, 222, 228):
# `storage.disk_fall` picks worse of day vs 7-day rate (222/228),
# `storage.leaked_test_schemas` reports 0 cleanly (139/182), and storage
# alerts (`disk_low`, `tmpfs_high`) open and surface on /api/alerts.
# ---------------------------------------------------------------------------
case_disk_fall_and_storage_alerts() {
    bb_db_reset
    now_ms=$(bb_db_now_ms)
    HOUR=3600000
    DAY=$((24 * HOUR))
    GB=1000000000
    printf '{"ranges": {}}\n' >"$SPAWN_WORKSPACE_ROOT/core-lines.json"

    # Seed 7 days of free_bytes dropping 2 GB/day earlier, then 12 GB over the last day -> basis="day".
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 \
        -v now="$now_ms" -v day="$DAY" -v hour="$HOUR" -v gb="$GB" <<'SQL'
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
select 'agent_control', 'session_control', null, 'control', null,
       jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record',
         jsonb_build_object('type', 'host.core_lines', 'values', jsonb_build_object(
           'storage.free_bytes',
           case when g < :day::bigint
                then 100::numeric * :gb::numeric + 12::numeric * :gb::numeric * g / :day::numeric
                else 112::numeric * :gb::numeric + 2::numeric * :gb::numeric * (g - :day::bigint) / :day::numeric end)))),
       row_number() over (order by g),
       :now::bigint - g
  from generate_series((7 * :day::bigint), 0, -:hour::bigint) g;
select spawn_alert_record('{"type":"alert.fired","key":"disk_low:root","kind":"disk_low","subject":"host","evidence":{"free_gb":32,"threshold_gb":40},"text":"free disk under 40 GiB","notice":false}'::jsonb);
select spawn_alert_record('{"type":"alert.fired","key":"tmpfs_high:/dev/shm","kind":"tmpfs_high","subject":"/dev/shm","evidence":{"used_pct":92},"text":"tmpfs above threshold","notice":false}'::jsonb);
SQL

    start_serve
    bb_api_get /api/core-lines "$WORK/api.json"
    bb_api_get /api/alerts "$WORK/alerts.json"
    stop_serve

    expect_eq "$(jq -c '[.diagnostics[] | select(.key == "storage.disk_fall") | {basis, positive: (.value > 10000000000)}]' "$WORK/api.json")" \
        '[{"basis":"day","positive":true}]' "[222/228] disk_fall picks steeper last-day drop (~12 GB/day)"
    expect_eq "$(jq -c '[.diagnostics[] | select(.key == "storage.leaked_test_schemas") | .value]' "$WORK/api.json")" \
        '[0]' "[139/182] leaked_test_schemas reports 0 cleanly"
    expect_eq "$(jq -c '[.[] | select(.state == "open") | .kind] | sort' "$WORK/alerts.json")" \
        '["disk_low","tmpfs_high"]' "[074/085/097/202/204/215] storage alerts exposed on /api/alerts"
    note "case 2 (074/085/097/139/182/202/204/215/222/228) passed"
}

case_scratch_leases_and_sweep
case_disk_fall_and_storage_alerts

bb_expect_failures_empty
note "ok"
