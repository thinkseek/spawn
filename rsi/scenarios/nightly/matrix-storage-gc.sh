#!/bin/sh
# Domain matrix: Storage lifecycle, scratch owner/lease/release/sweep,
# disk_fall day vs 7-day worse rate, leaked test schemas, and storage alerts.
# Consolidates: 074, 085, 094, 097, 139, 140, 145, 155, 182, 202, 204, 215,
#   220, 222, 228, 232, 236.
# Exit: 0 pass, 1 assertion fail, 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-storage-gc
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] || controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-storage-gc bb_mx_storage psql jq od curl sed grep sha1sum cut awk find

fill_bytes() {
    mkdir -p "$(dirname "$1")"
    head -c "$2" /dev/zero >"$1" || harness "cannot write $1"
}

# Case 1 (094, 140, 145, 155, 220, 232, 236): scratch claim|renew|release|sweep & /api/core-lines scratch walk.
case_scratch_leases_and_sweep() {
    A=$(printf 'bb-140-a' | sha1sum | cut -c1-40)
    B=$(printf 'bb-140-b' | sha1sum | cut -c1-40)
    bb_seed_reset_sql <<SQL
select pg_temp.rec_h(-4, '{"type":"mission.added","id":1,"text":"Bb Storage: scratch","origin":"human","sources":[]}');
select pg_temp.rec_h(-4, '{"type":"task.assigned","id":1,"mission_id":1,"kind":"ephemeral","created_by":"resident","agent_id":"agent_w_1","session_id":"session_w_1","objective":7,"brief":"Obj 7"}');
select pg_temp.rec_h(-2, '{"type":"task.landed","id":1,"from":"$A","to":"$B"}');
select pg_temp.rec_h(-4, '{"type":"task.assigned","id":2,"mission_id":1,"kind":"ephemeral","created_by":"resident","agent_id":"agent_w_2","session_id":"session_w_2","objective":8,"brief":"Obj 8"}');
commit;
select spawn_control_refold();
SQL
    S=$(cd "$WORK" && mkdir -p scratch && cd scratch && pwd -P)
    fill_bytes "$S/landed_obj/t/target/debug/bin" 4096
    printf 'Signature: 8a477f597d28d172789f06886806bc55\n' >"$S/landed_obj/t/target/CACHEDIR.TAG"
    fill_bytes "$S/landed_obj/src.rs" 200
    fill_bytes "$S/active_obj/work.txt" 1500
    fill_bytes "$S/gone_dir/tmp.dat" 512
    fill_bytes "$WORK/outside/target/secret" 1024
    ln -s "$WORK/outside" "$S/active_obj/link"
    ln -s "$S/landed_obj" "$S/alias"

    bb_spawn_refuse "[140] relative scratch dir must be refused" scratch claim relative/dir --agent rev-a --objective 1/7
    bb_spawn_refuse "[140] symlinked scratch dir must be refused" scratch claim "$S/alias" --agent rev-a --objective 1/7
    bb_spawn_refuse "[140] symlinked build path must be refused" scratch claim "$S/active_obj" --agent rev-a --objective 1/8 --build link/target
    bb_spawn_refuse "[140] lease-hours > 168 must be refused" scratch claim "$S/active_obj" --agent rev-a --objective 1/8 --lease-hours 999

    bb_spawn_ok "[140] scratch claim landed_obj" scratch claim "$S/landed_obj" --agent rev-e --objective 1/7 --build t/target
    bb_spawn_ok "[140] scratch claim active_obj" scratch claim "$S/active_obj" --agent rev-b --objective 1/8 --lease-hours 2
    bb_spawn_ok "[140] scratch renew active_obj" scratch renew "$S/active_obj" --lease-hours 5
    bb_spawn_ok "[220] scratch claim gone_dir" scratch claim "$S/gone_dir" --agent rev-c --objective 1/8
    bb_rm_tree "$S/gone_dir"
    capture "$SPAWN_BIN" scratch release "$S/gone_dir"
    [ "$status" -eq 0 ] || check_failed "[220] releasing an already-gone scratch folder should exit 0: $(err)"

    sh -c 'exit 0' &
    dead=$!
    wait "$dead" || true
    fill_bytes "$S/orphan/data" 8192
    printf '%s 1\n' "$dead" >"$S/orphan/.spawn-owner"

    printf '{"ranges":{},"storage":{"scratch_roots":["%s"],"scratch_bound_secs":30}}\n' "$S" >"$SPAWN_WORKSPACE_ROOT/core-lines.json"
    bb_serve_fetch /api/core-lines
    expect_eq "$(jq -c '[.scratch.claimed[] | {agent, objective, landed}] | sort_by(.objective)' "$WORK/api.json")" \
        '[{"agent":"rev-e","objective":"1/007","landed":true},{"agent":"rev-b","objective":"1/008","landed":false}]' \
        "[140/155/232] /api/core-lines lists claimed scratch with landed status"
    expect_eq "$(jq -c '[.scratch.unowned[] | select(.path | endswith("/orphan"))] | length' "$WORK/api.json")" \
        '1' "[094/140] dead-pid scratch dir reported in scratch.unowned"

    bb_spawn_ok "[145] scratch release landed_obj" scratch release "$S/landed_obj"
    bb_spawn_ok "[145] scratch sweep dry-run" scratch sweep
    awk -F'\t' '$1 == "unreadable" { print $2 }' "$WORK/out.txt" | sort >"$WORK/pairs.txt"
    set --
    while IFS= read -r pair; do
        [ -n "$pair" ] && set -- "$@" --excuse "$pair"
    done <"$WORK/pairs.txt"
    bb_spawn_ok "[145] scratch sweep reviewed" scratch sweep "$@"
    digest=$(awk -F'\t' '$1 == "digest" { print $2 }' "$WORK/out.txt" | tail -n 1)
    [ -n "$digest" ] || fail "[145] scratch sweep printed no digest: $(out)"
    assert_file "$S/landed_obj/t/target/debug/bin"
    bb_spawn_ok "[145/236] scratch sweep --apply" scratch sweep --apply "$@" --expect-digest "$digest"
    assert_no_file "$S/landed_obj/t/target/debug/bin"
    assert_file "$S/landed_obj/src.rs"
    assert_file "$S/active_obj/work.txt"
    note "case 1 (094/140/145/155/220/232/236) passed"
}

# Case 2 (074, 085, 097, 139, 182, 202, 204, 215, 222, 228): disk_fall rate, leaked_test_schemas, storage alerts.
case_disk_fall_and_storage_alerts() {
    HOUR=3600000 DAY=$((24 * 3600000)) GB=1000000000
    printf '{"ranges": {}}\n' >"$SPAWN_WORKSPACE_ROOT/core-lines.json"
    bb_seed_reset_sql <<SQL
select pg_temp.rec(pg_temp.ms(0) - g, jsonb_build_object('type','host.core_lines','values',
    jsonb_build_object('storage.free_bytes',
        case when g < $DAY::bigint
             then 100::numeric * $GB::numeric + 12::numeric * $GB::numeric * g / $DAY::numeric
             else 112::numeric * $GB::numeric + 2::numeric * $GB::numeric * (g - $DAY::bigint) / $DAY::numeric end)))
  from generate_series((7 * $DAY::bigint), 0, -$HOUR::bigint) g;
commit;
select spawn_alert_record('{"type":"alert.fired","key":"disk_low:root","kind":"disk_low","subject":"host","evidence":{"free_gb":32,"threshold_gb":40},"text":"free disk under 40 GiB","notice":false}'::jsonb);
select spawn_alert_record('{"type":"alert.fired","key":"tmpfs_high:/dev/shm","kind":"tmpfs_high","subject":"/dev/shm","evidence":{"used_pct":92},"text":"tmpfs above threshold","notice":false}'::jsonb);
SQL
    bb_serve_get "/api/core-lines=$WORK/api.json" "/api/alerts=$WORK/alerts.json"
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
