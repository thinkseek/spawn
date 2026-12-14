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
bb_backup_stage_units
bb_backup_add_missions 186 1 4

missions_unit=$units/spawn-backup-restore-drill-missions.service
missions_timer=$units/spawn-backup-restore-drill-missions.timer
snap_live() { bb_backup_snapshot "$archive" "$src_spawn" "$src_other" "$src_empty" "$src_tag"; }

# (1) bundle unit records backup.bundled
capture bb_backup_unit_run "$units/spawn-backup-bundle.service"
cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || harness "bundle unit exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun=$(newest backup.bundled)
[ -n "$bun" ] || harness "bundle unit recorded no backup.bundled"
bkey=$(field "$bun" '.keys[0] // empty') bevent=$(event_of "$bun")
[ -n "$bkey" ] && has_object "$bkey" || harness "bundle key [$bkey] missing from R2"
[ "$(field "$bun" '.transcripts.sizes | keys | length')" -ge 2 ] || harness "bundle holds fewer than 2 transcripts"
note "(1) checked: the bundle unit recorded $bkey"

# (2) missions drill unit runs --only missions
[ -f "$missions_unit" ] || fail "(2) missing $missions_unit"
[ -f "$missions_timer" ] || fail "(2) missing $missions_timer"
grep -qE '^ExecStart=.* backup restore-drill --only missions( |$)' "$missions_unit" ||
    fail "(2) ExecStart is not restore-drill --only missions"
grep -qE '^OnCalendar=.' "$missions_timer" || fail "(2) missions timer names no OnCalendar"
mkdir -p "$WORK/drills"
snap_live >"$WORK/live-before.txt"
capture bb_backup_unit_run "$missions_unit" --into "$WORK/drills"
[ "$status" -ne 3 ] || fail "(2) missions unit lacks ExecStart or EnvironmentFile"
cat "$WORK/out.txt" "$WORK/err.txt" >"$WORK/drill1.log"
cat "$WORK/drill1.log" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || fail "(2) missions unit exited $status: $(tail -n 4 "$WORK/drill1.log" | tr '\n' ' ')"
grep -q -- '--only missions' "$WORK/drill1.log" || fail "(2) drill log lacks '--only missions'"
[ "$(count_records backup.drilled.missions)" = 1 ] || fail "(2) expected 1 backup.drilled.missions record"
got=$(newest backup.drilled.missions | cut -d'|' -f2- | jq -c '{ok, reason, bundle, bundle_event_id, mismatches}')
want="{\"ok\":true,\"reason\":\"\",\"bundle\":\"$bkey\",\"bundle_event_id\":$bevent,\"mismatches\":0}"
[ "$got" = "$want" ] || fail "(2) backup.drilled.missions: expected $want, got $got"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(2) missions-only drill recorded transcripts"
[ -z "$(find "$WORK/drills" -mindepth 1 -maxdepth 1 | head -n 3)" ] || fail "(2) drill left scratch"
snap_live >"$WORK/live-after.txt"
cmp -s "$WORK/live-before.txt" "$WORK/live-after.txt" || fail "(2) drill modified live files"
note "(2) checked: missions unit drilled mission repos alone"

# (3) --keep holds manifest + repo bundles, no transcripts
bb_backup_drill_only "$WORK/drill2.log" --keep --only missions
[ "$status" -eq 0 ] || fail "(3) kept drill exited $status: $(tail -n 4 "$WORK/drill2.log" | tr '\n' ' ')"
kept=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
[ -n "$kept" ] || harness "--keep left no drill directory"
[ -z "$(find "$kept" -name '*.jsonl' -o -path '*/transcripts*' | head -n 3)" ] || fail "(3) unpacked transcripts"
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
bb_backup_drill_only "$WORK/drill3.log" --only missions
[ "$status" -eq 1 ] || fail "(4) rewritten source drill exited $status, not 1"
rec=$(newest backup.drilled.missions)
[ "$(field "$rec" '.ok')" = false ] && [ "$(field "$rec" '.mismatches')" -ge 1 ] ||
    fail "(4) rewritten source record mismatch"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(4) missions-only drill recorded transcripts"
note "(4) checked: rewritten source fails missions record alone"

# (5) invalid --only values exit 2 and record nothing
before=$(bb_backup_drilled_count)
for value in repos ""; do
    bb_backup_drill_only "$WORK/drill4.log" --only "$value"
    [ "$status" -eq 2 ] || fail "(5) --only '$value' exited $status, not 2"
done
[ "$(bb_backup_drilled_count)" = "$before" ] || fail "(5) refused --only recorded a drill"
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
marker='nothing needs a person'
grep -rqF "$marker" "$archive" || harness "archive lacks marker text"
for at in t x; do
    before=$(bb_backup_drilled_count)
    bb_rm_tree "$WORK/drills"
    mkdir -p "$WORK/drills"
    capture env PATH="$WORK/killbin:$PATH" KILL_AT="$at" "$SPAWN_BIN" backup restore-drill --into "$WORK/drills" --only missions
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
    [ "$status" -ne 0 ] || fail "(6) drill killed at -$at exited 0"
    left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
    [ -n "$left" ] || harness "drill killed at -$at left no directory"
    [ -z "$(find "$left" \( -name '*.jsonl' -o -name bundle.raw -o -name bundle.tar \) | head -n 3)" ] ||
        fail "(6) drill killed at -$at left transcripts or decrypted bundle"
    [ -z "$(grep -rlF "$marker" "$left" | head -n 3)" ] || fail "(6) drill killed at -$at left plaintext transcript"
    [ "$(bb_backup_drilled_count)" = "$before" ] || fail "(6) drill killed at -$at recorded a drill"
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
bb_backup_drill_only "$WORK/drill5.log" --only missions
[ "$status" -eq 1 ] || fail "(7) replaced object drill exited $status, not 1"
rec=$(newest backup.drilled.missions)
[ "$(field "$rec" '.ok')" = false ] && field "$rec" '.reason' | grep -qF "decrypts to sha256" ||
    fail "(7) replaced object record mismatch"
bb_rm_tree "$WORK/drills"
bb_backup_drill_only "$WORK/drill6.log" --keep --only missions
[ "$status" -eq 1 ] || fail "(7) kept replaced object drill exited $status, not 1"
kept=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
[ -n "$kept" ] || harness "--keep left no drill directory"
[ -z "$(find "$kept" -path '*/unpacked/*' -type f | head -n 3)" ] || fail "(7) extracted from bad sha256 stream"
bb_rm_tree "$WORK/drills"
cp "$WORK/object.keep" "$obj"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(7) missions-only drill recorded transcripts"
note "(7) checked: bad decrypted sha256 fails before extraction"

# (8) no secret leaked
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(8) secret leaked in $leak"
echo "186: missions-only restore drill passed"
exit 0
