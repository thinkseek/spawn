#!/bin/sh
# Black box 186: missions-only restore drill (`spawn backup restore-drill --only
# missions`) & systemd units — restores repos without unpacking transcripts,
# fails on rewritten live history / bad --only / tampered ciphertext stream,
# leaves no plaintext transcript if killed mid-run, and leaks no secrets.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
# shellcheck source=rsi/scenarios/lib/backup-common.sh
. "$controller/rsi/scenarios/lib/backup-common.sh"

bb_init_backup_world 186 bb_186_drill 186 home
add_missions() { bb_backup_add_missions 186 "$1" "$2"; }

tree=$(pwd)
units=$tree/deploy/systemd
[ -f "$units/spawn-backup-bundle.service" ] || harness "no deploy/systemd/spawn-backup-bundle.service under $tree"
mkdir -p "$live_dir/bin"
ln -s "$SPAWN_BIN" "$live_dir/bin/spawn"
umask 077
cat >"$live_dir/spawn.env" <<ENV
SPAWN_DATABASE_URL=$SPAWN_DATABASE_URL
SPAWN_R2_ENV_FILE=$SPAWN_R2_ENV_FILE
SPAWN_BACKUP_KEY_FILE=$SPAWN_BACKUP_KEY_FILE
ENV
umask 022

unit_run() {
    ur_file=$1
    shift
    ur_exec=$(sed -n 's/^ExecStart=//p' "$ur_file" | head -n 1 | sed "s#%h#$HOME#g")
    ur_envfile=$(sed -n 's/^EnvironmentFile=//p' "$ur_file" | head -n 1 | sed "s#%h#$HOME#g")
    [ -n "$ur_exec" ] && [ -n "$ur_envfile" ] || return 3
    sed -n 's/^Environment=//p' "$ur_file" | sed "s#%h#$HOME#g" |
        sed '/^SPAWN_BACKUP_SYNC_DIR=/d' >"$WORK/unit.environment"
    (
        ur_caller_path=$PATH
        for ur_name in $(env | sed -n 's/^\(SPAWN_[A-Za-z0-9_]*\)=.*/\1/p; s/^\(PG[A-Z]*\)=.*/\1/p'); do
            unset "$ur_name"
        done
        unset GIT_CONFIG_GLOBAL
        set -a
        . "$ur_envfile"
        set +a
        while read -r ur_line; do
            for ur_setting in $ur_line; do export "$ur_setting"; done
        done <"$WORK/unit.environment"
        PATH="$live_dir/bin:${ur_caller_path:+$ur_caller_path:}$PATH"
        export PATH
        # shellcheck disable=SC2086
        exec $ur_exec "$@"
    )
}
snapshot() {
    for root in "$archive" "$src_spawn" "$src_other" "$src_empty" "$src_tag"; do
        find "$root" -type f | LC_ALL=C sort | while read -r file; do
            printf '%s %s %s\n' "$file" "$(size "$file")" "$(sha "$file")"
        done
    done
}
drill_only() {
    do_log=$1
    shift
    mkdir -p "$WORK/drills"
    capture "$SPAWN_BIN" backup restore-drill --into "$WORK/drills" "$@"
    cat "$WORK/out.txt" "$WORK/err.txt" >"$do_log"
    cat "$do_log" >>"$WORK/backup.log"
}
backup_records() {
    q "select count(*) from spawn_events where session_id = 'session_control'
        and kind -> 'detail' -> 'record' ->> 'type' like 'backup.drilled.%'"
}

add_missions 1 4
missions_unit=$units/spawn-backup-restore-drill-missions.service
missions_timer=$units/spawn-backup-restore-drill-missions.timer

# (1) bundle unit records backup.bundled
capture unit_run "$units/spawn-backup-bundle.service"
cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || harness "bundle unit exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun=$(newest backup.bundled)
[ -n "$bun" ] || harness "bundle unit recorded no backup.bundled"
bkey=$(field "$bun" '.keys[0] // empty')
bevent=$(event_of "$bun")
[ -n "$bkey" ] && has_object "$bkey" || harness "bundle key [$bkey] missing from R2"
[ "$(field "$bun" '.transcripts.sizes | keys | length')" -ge 2 ] || harness "bundle holds fewer than 2 transcripts"
note "(1) checked: the bundle unit recorded $bkey"

# (2) missions drill unit runs --only missions
[ -f "$missions_unit" ] || fail "(2) missing $missions_unit"
[ -f "$missions_timer" ] || fail "(2) missing $missions_timer"
grep -qE '^ExecStart=.* backup restore-drill --only missions( |$)' "$missions_unit" ||
    fail "(2) ExecStart is not restore-drill --only missions: $(grep '^ExecStart=' "$missions_unit")"
grep -qE '^OnCalendar=.' "$missions_timer" || fail "(2) missions timer names no OnCalendar"
mkdir -p "$WORK/drills"
snapshot >"$WORK/live-before.txt"
capture unit_run "$missions_unit" --into "$WORK/drills"
case $status in 3) fail "(2) missions unit lacks ExecStart or EnvironmentFile" ;; esac
cat "$WORK/out.txt" "$WORK/err.txt" >"$WORK/drill1.log"
cat "$WORK/drill1.log" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || fail "(2) missions unit exited $status: $(tail -n 4 "$WORK/drill1.log" | tr '\n' ' ')"
grep -q -- '--only missions' "$WORK/drill1.log" || fail "(2) drill log lacks '--only missions'"
[ "$(count_records backup.drilled.missions)" = 1 ] || fail "(2) expected 1 backup.drilled.missions record"
got=$(newest backup.drilled.missions | cut -d'|' -f2- | jq -c '{ok, reason, bundle, bundle_event_id, mismatches}')
want="{\"ok\":true,\"reason\":\"\",\"bundle\":\"$bkey\",\"bundle_event_id\":$bevent,\"mismatches\":0}"
[ "$got" = "$want" ] || fail "(2) backup.drilled.missions: expected $want, got $got"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(2) missions-only drill recorded transcripts"
left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 | head -n 3)
[ -z "$left" ] || fail "(2) drill left scratch: $left"
snapshot >"$WORK/live-after.txt"
cmp -s "$WORK/live-before.txt" "$WORK/live-after.txt" || fail "(2) drill modified live files"
note "(2) checked: missions unit drilled mission repos alone"

# (3) --keep holds manifest + repo bundles, no transcripts
drill_only "$WORK/drill2.log" --keep --only missions
[ "$status" -eq 0 ] || fail "(3) kept drill exited $status: $(tail -n 4 "$WORK/drill2.log" | tr '\n' ' ')"
kept=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
[ -n "$kept" ] || harness "--keep left no drill directory"
[ -z "$(find "$kept" -name '*.jsonl' | head -n 3)" ] || fail "(3) missions-only drill unpacked .jsonl"
[ -z "$(find "$kept" -path '*/transcripts*' | head -n 3)" ] || fail "(3) missions-only drill made transcripts/ paths"
[ -n "$(find "$kept" -path '*/unpacked/manifest.json' | head -n 1)" ] || fail "(3) kept drill lacks manifest.json"
[ -n "$(find "$kept" -path '*/unpacked/repos/*' -type f | head -n 1)" ] || fail "(3) kept drill lacks repo bundle"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(3) missions-only drill recorded transcripts"
bb_rm_tree "$kept"
note "(3) checked: kept directory holds no transcripts"

# (4) live force-pushed off backed-up history fails drill
git init -q --initial-branch=main "$WORK/seed3"
printf 'unrelated\n' >"$WORK/seed3/README.md"
git -C "$WORK/seed3" add -A
git -C "$WORK/seed3" commit -qm unrelated
git -C "$WORK/seed3" push -q -f "$src_other" main:main
drill_only "$WORK/drill3.log" --only missions
[ "$status" -eq 1 ] || fail "(4) rewritten source drill exited $status, not 1"
rec=$(newest backup.drilled.missions)
[ "$(field "$rec" '.ok')" = false ] && [ "$(field "$rec" '.mismatches')" -ge 1 ] ||
    fail "(4) rewritten source record mismatch: $(printf '%s' "$rec" | cut -d'|' -f2- | head -c 400)"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(4) missions-only drill recorded transcripts"
note "(4) checked: rewritten source fails missions record alone"

# (5) invalid --only values exit 2 and record nothing
before=$(backup_records)
for value in repos ""; do
    drill_only "$WORK/drill4.log" --only "$value"
    [ "$status" -eq 2 ] || fail "(5) --only '$value' exited $status, not 2"
done
[ "$(backup_records)" = "$before" ] || fail "(5) refused --only recorded a drill"
note "(5) checked: --only refuses invalid values"

# (6) drill killed mid-list / mid-extract leaves no plaintext transcripts
real_tar=$(command -v tar)
mkdir -p "$WORK/killbin"
cat >"$WORK/killbin/tar" <<KILL
#!/bin/sh
case "\$1" in -"\$KILL_AT"*) kill -KILL "\$PPID"; exit 1 ;; esac
exec "$real_tar" "\$@"
KILL
chmod +x "$WORK/killbin/tar"
killed_drill() {
    (
        PATH=$WORK/killbin:$PATH
        KILL_AT=$1
        export PATH KILL_AT
        exec "$SPAWN_BIN" backup restore-drill --into "$WORK/drills" --only missions
    )
}
marker='nothing needs a person'
grep -rqF "$marker" "$archive" || harness "archive lacks marker text"
for at in t x; do
    before=$(backup_records)
    bb_rm_tree "$WORK/drills"
    mkdir -p "$WORK/drills"
    capture killed_drill "$at"
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
    [ "$status" -ne 0 ] || fail "(6) drill killed at -$at exited 0"
    left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
    [ -n "$left" ] || harness "drill killed at -$at left no directory"
    [ -z "$(find "$left" -name '*.jsonl' | head -n 3)" ] || fail "(6) drill killed at -$at left transcripts"
    [ -z "$(find "$left" -name bundle.raw -o -name bundle.tar | head -n 3)" ] || fail "(6) drill killed at -$at left bundle decrypted"
    [ -z "$(grep -rlF "$marker" "$left" | head -n 3)" ] || fail "(6) drill killed at -$at left plaintext transcript text"
    [ "$(backup_records)" = "$before" ] || fail "(6) drill killed at -$at recorded a drill"
    bb_rm_tree "$WORK/drills"
done
note "(6) checked: killed drill leaves no plaintext transcript"

# (7) tampered ciphertext stream fails sha256 before extraction
obj=$(object "$bkey")
cp "$obj" "$WORK/object.keep"
mkdir -p "$WORK/fake/repos"
printf '{"kind":"full"}\n' >"$WORK/fake/manifest.json"
printf 'not a bundle\n' >"$WORK/fake/repos/x.bundle"
"$real_tar" -C "$WORK/fake" -cf "$WORK/fake.tar" ./manifest.json ./repos/x.bundle
gpg --batch --yes --quiet --pinentry-mode loopback --passphrase-file "$WORK/backup.key" \
    --symmetric --cipher-algo AES256 --output "$obj" "$WORK/fake.tar" || harness "cannot write replaced object"
drill_only "$WORK/drill5.log" --only missions
[ "$status" -eq 1 ] || fail "(7) replaced object drill exited $status, not 1"
rec=$(newest backup.drilled.missions)
[ "$(field "$rec" '.ok')" = false ] && field "$rec" '.reason' | grep -qF "decrypts to sha256" ||
    fail "(7) replaced object record mismatch: $(printf '%s' "$rec" | cut -d'|' -f2- | head -c 400)"
bb_rm_tree "$WORK/drills"
drill_only "$WORK/drill6.log" --keep --only missions
[ "$status" -eq 1 ] || fail "(7) kept replaced object drill exited $status, not 1"
kept=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
[ -n "$kept" ] || harness "--keep left no drill directory"
[ -z "$(find "$kept" -path '*/unpacked/*' -type f | head -n 3)" ] || fail "(7) drill extracted from bad sha256 stream"
bb_rm_tree "$WORK/drills"
cp "$WORK/object.keep" "$obj"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(7) missions-only drill recorded transcripts"
note "(7) checked: bad decrypted sha256 fails before extraction"

# (8) no secret leaked
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(8) secret leaked in $leak"
note "(8) checked: no secret in a record or the output"

echo "186: the mission repositories' restore drill runs on its own, unpacks no transcript, and records its resource alone"
exit 0
