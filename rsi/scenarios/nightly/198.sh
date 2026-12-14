#!/bin/sh
# Objective 198 [recoverability]: `spawn backup restore-drill --only controllers`
# verifies each live controller (current & prev) against its .controller commit,
# allowlists generated artifacts (.deps, web/node_modules, regular gate slots),
# flags symlink/byte/mode/extra-file drift, validates --only & mission selection,
# and rejects multi-source or missing-link controllers.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=198
controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
# shellcheck source=rsi/scenarios/lib/backup-common.sh
. "$controller/rsi/scenarios/lib/backup-common.sh"

bb_init_backup_world 198 bb_198_drill 198 home
bb_backup_stage_units

# Two mission sources whose trees become controllers (spawn: a1 -> a2; flake: b1).
src_a=$WORK/spawn.git src_b=$WORK/flake.git
git init -q --initial-branch=main "$WORK/seed"
mkdir -p "$WORK/seed/rsi/scenarios"
printf '#!/bin/sh\necho scenario\n' >"$WORK/seed/rsi/scenarios/001.sh"
chmod +x "$WORK/seed/rsi/scenarios/001.sh"
printf 'spawn, as deployed first\n' >"$WORK/seed/README.md"
ln -s README.md "$WORK/seed/LINK"
git -C "$WORK/seed" add -A
GIT_COMMITTER_DATE='2026-11-15T01:00:00+00:00' git -C "$WORK/seed" commit -qm a1
a1=$(git -C "$WORK/seed" rev-parse HEAD)
printf 'spawn, as deployed second\n' >"$WORK/seed/README.md"
git -C "$WORK/seed" add -A
GIT_COMMITTER_DATE='2026-11-15T02:00:00+00:00' git -C "$WORK/seed" commit -qm a2
a2=$(git -C "$WORK/seed" rev-parse HEAD)
git init -q --bare --initial-branch=main "$src_a"
git -C "$WORK/seed" push -q "$src_a" main:main

git init -q --initial-branch=main "$WORK/seed2"
mkdir -p "$WORK/seed2/gate" "$WORK/seed2/rsi/scenarios"
printf 'flake\n' >"$WORK/seed2/gate/README.md"
printf '#!/bin/sh\necho scenario\n' >"$WORK/seed2/rsi/scenarios/001.sh"
git -C "$WORK/seed2" add -A
git -C "$WORK/seed2" commit -qm b1
b1=$(git -C "$WORK/seed2" rev-parse HEAD)
git init -q --bare --initial-branch=main "$src_b"
git -C "$WORK/seed2" push -q "$src_b" main:main

ctl=$tree/deploy/controller.sh
[ -f "$ctl" ] || harness "no deploy/controller.sh under $tree"
controllers=$live_dir/controllers
deploy_ctl() {
    SPAWN_LIVE=$live_dir bash "$ctl" update "$1" "$2" "$3" >>"$WORK/controller.log" 2>&1 ||
        harness "controller.sh update $1 $3 failed: $(tail -n 3 "$WORK/controller.log" | tr '\n' ' ')"
}
writable() { chmod -R u+w "$(readlink -f "$controllers/$1")"; }
readonly_again() { chmod -R a-w "$(readlink -f "$controllers/$1")"; }
snap_live() { bb_backup_snapshot "$archive" "$src_a" "$src_b" "$controllers"; }

deploy_ctl spawn "$src_a" "$a1"
deploy_ctl spawn "$src_a" "$a2"
deploy_ctl flake "$src_b" "$b1"
[ "$(cat "$controllers/spawn/.controller")" = "$a2" ] &&
    [ "$(cat "$controllers/spawn.prev/.controller")" = "$a1" ] || harness "spawn controller != a2/a1"
writable spawn
printf '%064d\n' 0 >"$controllers/spawn/.deps"
mkdir -p "$controllers/spawn/web/node_modules/left"
printf 'installed\n' >"$controllers/spawn/web/node_modules/left/index.js"
readonly_again spawn

mission_with() {
    capture "$SPAWN_BIN" mission add --source "$1" --text "198 mission: controller drill"
    [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
    mw_id=$(jq -r .mission "$WORK/out.txt")
    [ -n "$mw_id" ] && [ "$mw_id" != null ] || harness "mission add printed no id"
    if [ -n "${2-}" ]; then
        capture "$SPAWN_BIN" mission configure --id "$mw_id" --gate "$2" --accept gate
        [ "$status" -eq 0 ] || harness "mission configure --gate $2 failed: $(err)"
    fi
    echo "$mw_id"
}
close_mission() {
    capture "$SPAWN_BIN" mission close --id "$1" --state "$2" --summary "198 close"
    [ "$status" -eq 0 ] || harness "mission close --id $1 failed: $(err)"
}
m_spawn=$(mission_with "$src_a" "$controllers/spawn/rsi/scenarios")
m_flake=$(mission_with "$src_b" "$controllers/flake/gate")
mission_with "$src_a" >/dev/null
mkdir -p "$WORK/elsewhere/gate"
m_outside=$(mission_with "$src_a" "$WORK/elsewhere/gate")

controllers_unit=$units/spawn-backup-restore-drill-controllers.service
controllers_timer=$units/spawn-backup-restore-drill-controllers.timer
run_records() {
    records backup.drilled.controllers | cut -d'|' -f2- | jq -sc '
        (map(.run // 0) | max) as $run | map(select((.run // 0) == $run)) | sort_by(.controller) | .[]'
}
of() { run_records | jq -c --arg c "$1" 'select(.controller == $c)'; }
gotj() { printf '%s' "$1" | jq -r "$2"; }

# Setup bundle (kept valid for 199)
capture bb_backup_unit_run "$units/spawn-backup-bundle.service"
cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
[ "$status" -eq 0 ] && [ -n "$(newest backup.bundled)" ] || harness "bundle unit setup failed"

# (1) controllers drill unit
[ -f "$controllers_unit" ] && [ -f "$controllers_timer" ] || fail "(1) missing controllers drill unit/timer"
grep -qE '^ExecStart=.* backup restore-drill --only controllers( |$)' "$controllers_unit" ||
    fail "(1) controllers unit ExecStart mismatch"
grep -qE '^OnCalendar=.' "$controllers_timer" || fail "(1) controllers timer lacks OnCalendar"
mkdir -p "$WORK/drills"
snap_live >"$WORK/live-before.txt"
capture bb_backup_unit_run "$controllers_unit" --into "$WORK/drills"
[ "$status" -ne 3 ] || fail "(1) controllers unit lacks ExecStart or EnvironmentFile"
cat "$WORK/out.txt" "$WORK/err.txt" >"$WORK/drill1.log"
cat "$WORK/drill1.log" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || fail "(1) controllers unit exited $status: $(tail -n 6 "$WORK/drill1.log" | tr '\n' ' ')"
grep -q -- '--only controllers' "$WORK/drill1.log" || fail "(1) log lacks '--only controllers'"
grep -q "mission $m_outside" "$WORK/drill1.log" || fail "(1) log lacks skipped outside mission $m_outside"
[ "$(count_records backup.drilled.controllers)" = 2 ] || fail "(1) expected 2 controller records"
[ "$(count_records backup.drilled.missions)" = 0 ] && [ "$(count_records backup.drilled.transcripts)" = 0 ] ||
    fail "(1) controllers drill wrote non-controller drill records"
spawn_rec=$(of spawn) flake_rec=$(of flake)
[ "$(gotj "$spawn_rec" '[.ok, .reason, .missions, .current.commit, .current.live.ok, .prev.commit, .prev.live.ok] | tojson')" \
    = "[true,\"\",[$m_spawn],\"$a2\",true,\"$a1\",true]" ] || fail "(1) spawn record mismatch"
[ "$(gotj "$flake_rec" '[.ok, .missions, .current.commit, .current.live.ok, .prev] | tojson')" \
    = "[true,[$m_flake],\"$b1\",true,null]" ] || fail "(1) flake record mismatch"
[ -z "$(find "$WORK/drills" -mindepth 1 -maxdepth 1 | head -n 3)" ] || fail "(1) drill left scratch"
snap_live >"$WORK/live-after.txt"
cmp -s "$WORK/live-before.txt" "$WORK/live-after.txt" || fail "(1) drill modified live files"
note "(1) checked: controllers unit"

# (2) generated artifacts & gate slots allowlist vs symlink drift
want_left_out='[".controller",".deps",".controller-slots","web/node_modules","bin/spawn-gate","bin/spawn-gate-linux-x86_64","bin/spawn-gate-linux-aarch64"]'
for rec in "$spawn_rec" "$flake_rec"; do
    [ "$(gotj "$rec" '.left_out | tojson')" = "$want_left_out" ] || fail "(2) left_out mismatch"
done
live_spawn=$(readlink -f "$controllers/spawn")
writable spawn
mkdir -p "$live_spawn/bin"
for gate_slot in spawn-gate spawn-gate-linux-x86_64 spawn-gate-linux-aarch64; do
    printf '#!/bin/sh\necho %s\n' "$gate_slot" >"$live_spawn/bin/$gate_slot"
    chmod 0755 "$live_spawn/bin/$gate_slot"
done
readonly_again spawn
bb_backup_drill_only "$WORK/drill2b.log" --only controllers
rec=$(of spawn)
[ "$status" -eq 0 ] && [ "$(gotj "$rec" '.ok')" = true ] && [ "$(gotj "$rec" '.current.live.ok')" = true ] ||
    fail "(2b) generated gate slots failed drill (status=$status)"
for gate_slot in spawn-gate spawn-gate-linux-x86_64 spawn-gate-linux-aarch64; do
    gotj "$rec" '.current.live.differing[]' | grep -qF "bin/$gate_slot" && fail "(2b) bin/$gate_slot reported as drift"
done
check_symlink_drift() { # <tag> <rel_path>
    writable spawn
    rm -f "$live_spawn/$2"
    ln -s ../../../../etc/hosts "$live_spawn/$2"
    readonly_again spawn
    bb_backup_drill_only "$WORK/drill$1.log" --only controllers
    rec=$(of spawn)
    [ "$status" -eq 1 ] && [ "$(gotj "$rec" '.ok')" = false ] &&
        gotj "$rec" '.current.live.differing[]' | grep -qF "$2" ||
        fail "($1) symlinked $2 did not report drift (status=$status)"
}
check_symlink_drift 2c bin/spawn-gate
check_symlink_drift 2d bin/spawn-gate-linux-x86_64
writable spawn
bb_rm_tree "$live_spawn/bin"
[ -f "$live_spawn/.controller-slots" ] && [ ! -L "$live_spawn/.controller-slots" ] || fail "(2e) missing .controller-slots"
mv "$live_spawn/.controller-slots" "$WORK/controller-slots.orig"
readonly_again spawn
check_symlink_drift 2e .controller-slots
writable spawn
rm -f "$live_spawn/.controller-slots"
mv "$WORK/controller-slots.orig" "$live_spawn/.controller-slots"
readonly_again spawn
note "(2) checked: allowlisted slots and symlink drift"

# (3) deploy advances current/prev
printf 'spawn, as deployed third\n' >"$WORK/seed/README.md"
git -C "$WORK/seed" add -A
GIT_COMMITTER_DATE='2026-11-15T05:00:30+00:00' git -C "$WORK/seed" commit -qm a3
a3=$(git -C "$WORK/seed" rev-parse HEAD)
git -C "$WORK/seed" push -q "$src_a" main:main
deploy_ctl spawn "$src_a" "$a3"
bb_backup_drill_only "$WORK/drill2.log" --only controllers
[ "$status" -eq 0 ] &&
    [ "$(gotj "$(of spawn)" '[.ok, .current.commit, .current.live.ok, .prev.commit, .prev.live.ok] | tojson')" \
        = "[true,\"$a3\",true,\"$a2\",true]" ] || fail "(3) post-deploy drill mismatch"
note "(3) checked: post-deploy current/prev"

# (4) live controller drift: bytes, exec bit, extra file
live_spawn=$(readlink -f "$controllers/spawn")
changed() {
    bb_backup_drill_only "$WORK/drill3.log" --only controllers
    rec=$(of spawn)
    [ "$status" -eq 1 ] && [ "$(gotj "$rec" '.ok')" = false ] && [ "$(gotj "$rec" '.current.live.ok')" = false ] &&
        gotj "$rec" '.current.live.differing[]' | grep -qF "$2" &&
        [ "$(gotj "$(of flake)" '.ok')" = true ] || fail "(4) drift check failed for $1"
}
writable spawn
cp "$live_spawn/README.md" "$WORK/readme.keep"
printf 'changed by hand\n' >>"$live_spawn/README.md"
changed "other bytes" "README.md: other bytes"
cp "$WORK/readme.keep" "$live_spawn/README.md"
chmod +x "$live_spawn/README.md"
changed "executable bit" "README.md: the executable bit differs"
chmod -x "$live_spawn/README.md"
printf 'not deployed\n' >"$live_spawn/extra.txt"
changed "extra file" "extra.txt: not in the commit"
rm -f "$live_spawn/extra.txt"
readonly_again spawn
bb_backup_drill_only "$WORK/drill4.log" --only controllers
[ "$status" -eq 0 ] || harness "controllers drill did not pass after restore"
note "(4) checked: byte/mode/extra-file drift"

# (5) invalid --only & zero secret leakage
before=$(bb_backup_drilled_count)
for value in repos controller ""; do
    bb_backup_drill_only "$WORK/drill6.log" --only "$value"
    [ "$status" -eq 2 ] || fail "(5) --only '$value' exited $status, not 2"
done
[ "$(bb_backup_drilled_count)" = "$before" ] || fail "(5) refused --only recorded a drill"
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(5) secret leaked in $leak"
note "(5) checked: --only validation and secrets"

# (6) mission selection: active current link only
m_closed=$(mission_with "$src_a" "$controllers/spawn/rsi/scenarios")
close_mission "$m_closed" done
built=$(basename "$(readlink -f "$controllers/spawn.prev")")
[ -d "$controllers/$built" ] && [ ! -L "$controllers/$built" ] && [ "$built" != spawn.prev ] ||
    harness "spawn.prev does not point to built tree: $built"
m_prev=$(mission_with "$src_a" "$controllers/spawn.prev/rsi/scenarios")
m_built=$(mission_with "$src_a" "$controllers/$built/rsi/scenarios")
bb_backup_drill_only "$WORK/drill7.log" --only controllers
[ "$status" -eq 0 ] &&
    [ "$(run_records | jq -r .controller | tr '\n' ' ')" = "flake spawn " ] &&
    [ "$(gotj "$(of spawn)" '.missions | tojson')" = "[$m_spawn]" ] || fail "(6) mission selection mismatch"
grep -q "skipped mission $m_prev: .*the previous controller" "$WORK/drill7.log" || fail "(6) m_prev not skipped"
grep -q "skipped mission $m_built: .*a built tree" "$WORK/drill7.log" || fail "(6) m_built not skipped"
note "(6) checked: active mission selection"

# (7) two sources naming one controller
m_two=$(mission_with "$src_a" "$controllers/flake/gate")
bb_backup_drill_only "$WORK/drill8.log" --only controllers
rec=$(of flake)
[ "$status" -eq 1 ] && [ "$(gotj "$rec" '.ok')" = false ] &&
    gotj "$rec" '.reason' | grep -q 'name 2 sources, not one' &&
    [ "$(gotj "$(of spawn)" '.ok')" = true ] || fail "(7) two-source controller check failed"
close_mission "$m_two" dropped
note "(7) checked: two sources fail flake alone"

# (8) missing current link
mkdir -p "$WORK/gone-target/gate"
ln -s "$WORK/gone-target" "$controllers/gone"
m_gone=$(mission_with "$src_a" "$controllers/gone/gate")
rm "$controllers/gone"
bb_backup_drill_only "$WORK/drill9.log" --only controllers
rec=$(of gone)
[ "$status" -eq 1 ] && [ "$(gotj "$rec" '.ok')" = false ] &&
    gotj "$rec" '.reason' | grep -q 'gone is not there' &&
    [ "$(gotj "$(of spawn)" '.ok')" = true ] && [ "$(gotj "$(of flake)" '.ok')" = true ] ||
    fail "(8) missing-link controller check failed"
close_mission "$m_gone" dropped
echo "198: controllers restore drill passed"
exit 0
