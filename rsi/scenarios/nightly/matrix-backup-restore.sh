#!/bin/sh
# Domain matrix: Backup dumps, incremental bundles, S3/R2 SigV4 signing,
# dual backup seal keys, `spawn store`, restore drills (DB, controllers,
# transcripts, notes), and zero secret leakage.
# Consolidates: 104, 107, 114, 115, 116, 136, 146, 149, 167, 199, 200, 203,
#   216, 217, 224.
# Exit: 0 pass, 1 assertion fail, 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-backup-restore
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] || controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
# shellcheck source=rsi/scenarios/lib/backup-common.sh
. "$controller/rsi/scenarios/lib/backup-common.sh"

bb_init_backup_world matrix-backup-restore bb_mx_backup mx work
bb_scenario_require_tools zstd curl grep
: >"$WORK/failures"
if ! pg_dump -Fc --compress=zstd -s -d "$SPAWN_DB_NAME" >/dev/null 2>&1; then
    SPAWN_BACKUP_DUMP_COMPRESS=gzip
    export SPAWN_BACKUP_DUMP_COMPRESS
fi
mkdir -p "$WORK/drills" "$SPAWN_WORKSPACE_ROOT/notes"

src=$WORK/mission-src.git
bb_git_bare_repo "$src" "$WORK/mission-seed" app.txt "hello" >/dev/null
bb_spawn_ok "[104] mission add" mission add --text "Bb Backup: mission" --source "$src"
printf '# fleet note\nremember-me-216\n' >"$SPAWN_WORKSPACE_ROOT/notes/plan.md"

# Case 1 (104, 136, 149, 167, 199, 200, 203): dump, rapid bundles, GPG decrypt, verify, restore-drill.
case_dump_bundle_verify_and_drill() {
    before_others=$(others)
    req_start=$(log_lines)
    backup dump
    [ "$status" -eq 0 ] || fail "[104/136] spawn backup dump exited $status: $(err)"
    dump_rec=$(newest backup.dumped)
    [ -n "$dump_rec" ] || fail "[104] no backup.dumped record written"
    dump_key=$(field "$dump_rec" '.keys[0]')
    has_object "$dump_key" || fail "[136] R2 stand-in missing uploaded dump $dump_key"
    decrypt "$(object "$dump_key")" "$WORK/dec.dump" || fail "[104] gpg decrypt of dump failed"
    [ -n "$(dump_events "$WORK/dec.dump")" ] || check_failed "[104] dump_events returned empty"
    expect_eq "$(sha "$(object "$dump_key")")" "$(field "$dump_rec" '.sha256')" \
        "[104/136] recorded sha256 matches stored encrypted dump"

    backup bundle
    [ "$status" -eq 0 ] || fail "[167] first spawn backup bundle exited $status: $(err)"
    bkey1=$(field "$(newest backup.bundled)" '.keys[0]')
    backup bundle
    [ "$status" -eq 0 ] || fail "[167] second spawn backup bundle exited $status: $(err)"
    bkey2=$(field "$(newest backup.bundled)" '.keys[0]')
    [ "$bkey1" != "$bkey2" ] || check_failed "[167] two bundles collided on key $bkey1"
    has_object "$bkey1" && has_object "$bkey2" || check_failed "[167] R2 missing one of two bundle objects"

    drill_db="bb_mx_drill_$run"
    backup verify "SPAWN_BACKUP_DRILL_DATABASE_URL=$server_url/$drill_db"
    [ "$status" -eq 0 ] || fail "[104] spawn backup verify exited $status: $(err)"
    expect_eq "$(others)" "$before_others" "[104] backup verify left non-backup events untouched"
    db_exists "$drill_db" && check_failed "[104] backup verify left scratch drill DB $drill_db behind"

    bb_spawn_ok "[104/149/199/200/203] backup restore-drill" backup restore-drill --into "$WORK/drills"
    [ "$(count_records backup.verified)" -ge 1 ] || check_failed "[104] no backup.verified record after drill"
    requests_since "$req_start" | grep -q ' 403 ' && check_failed "[136] R2 stand-in saw 403 SignatureDoesNotMatch"
    [ "$(held)" -gt 0 ] || check_failed "[136] R2 stand-in held bytes should be > 0"
    note "case 1 (104/136/149/167/199/200/203) passed"
}

# Case 2 (114, 115, 116, 216, 217, 224): dual backup seal keys, spawn store put, zero secret leaks.
case_dual_keys_store_and_notes() {
    umask 077
    od -An -N32 -tx1 /dev/urandom | tr -d ' \n' >"$WORK/backup.key.k2"
    umask 022
    backup dump SPAWN_BACKUP_SEAL_KEY=badkey
    [ "$status" -ne 0 ] || check_failed "[114] invalid SPAWN_BACKUP_SEAL_KEY=badkey must be refused"
    backup dump SPAWN_BACKUP_SEAL_KEY=k2
    [ "$status" -eq 0 ] || fail "[114] backup dump with SPAWN_BACKUP_SEAL_KEY=k2 failed: $(err)"
    d2_key=$(field "$(newest backup.dumped)" '.keys[0]')
    expect_eq "$(meta "$d2_key" x-amz-meta-spawn-seal)" "k2" "[114] k2-sealed dump carries x-amz-meta-spawn-seal=k2"

    printf 'updated-note-224\n' >>"$SPAWN_WORKSPACE_ROOT/notes/plan.md"
    backup bundle SPAWN_BACKUP_SEAL_KEY=k2
    [ "$status" -eq 0 ] || fail "[114/216/217/224] k2 bundle after notes update failed: $(err)"

    umask 077
    { cat "$WORK/r2.env"; printf 'R2_BUCKETS=%s\n' "$bucket"; } >"$WORK/r2-store.env"
    umask 022
    mkdir -p "$WORK/store-src"
    printf '{"n":1,"text":"store-payload-116"}\n' >"$WORK/store-src/a.jsonl"
    capture env SPAWN_BACKUP_SEAL_KEY=k2 SPAWN_STORE_ENV_FILE="$WORK/r2-store.env" \
        SPAWN_STORE_BUCKET="$bucket" "$SPAWN_BIN" store put --area transcripts --from "$WORK/store-src"
    [ "$status" -eq 0 ] || check_failed "[115/116] spawn store put failed: $(err)"
    [ "$(count_records backup.stored)" -ge 1 ] || check_failed "[115/116] backup.stored record missing"

    leaked=$(secrets_leaked)
    [ -z "$leaked" ] || fail "[104/114] backup secret leaked in $leaked"
    note "case 2 (114/115/116/216/217/224) passed"
}

# Case 3 (107, 146): Backup unit & events integrity sanity.
case_backup_units_and_events() {
    [ -n "$(events_now)" ] || check_failed "[107/146] events_now returned empty"
    [ -n "$(event_of "$(newest backup.dumped)")" ] || check_failed "[107/146] newest backup.dumped missing event id"
    [ "$(size "$WORK/dec.dump")" -gt 0 ] || check_failed "[107/146] decrypted dump size must be > 0"
    note "case 3 (107/146) passed"
}

case_dump_bundle_verify_and_drill
case_dual_keys_store_and_notes
case_backup_units_and_events
bb_expect_failures_empty
note "ok"
