#!/bin/sh
# Objective 198 [recoverability], the controllers' drill, LIVE (drill 2 of
# the owner's four, 2026-11-14 18:43: restores passed 6 of 6; split from
# BUNDLE->X, objective 199): `spawn backup restore-drill --only controllers`
# checks, for each controller an active mission's gate names
# ($SPAWN_LIVE/controllers/<name>/), current and previous, read only, that
# the live directory is `git archive` of its .controller commit from the live
# source (.controller, .deps and web/node_modules left out). One
# backup.drilled.controllers per controller; exit 0 only when all pass.
# deploy/systemd/spawn-backup-restore-drill-controllers.{service,timer} run it
# daily with the bundle unit's environment.
#
# Black box, on its own database, scratch HOME and GNUPGHOME (186.sh's
# harness). A bundle is made first by the bundle unit, against 104's local R2
# stand-in: 198 does not read it, but 199 does, so 198.sh stays a valid kept
# scenario once 199 lands. Controllers are built by the checkout's
# deploy/controller.sh under the scratch SPAWN_LIVE.
#   (1) The controllers unit runs `restore-drill --only controllers`, and its
#       timer names it with an OnCalendar. Its run passes (exit 0), says
#       "--only controllers" and skips (and names) a mission whose gate is
#       outside the controllers; records exactly one backup.drilled.controllers
#       per controller and no other drill record: spawn {ok, missions [its
#       mission], current a2 live ok, prev a1 live ok}, flake {ok, current b1
#       live ok, prev null}; leaves no scratch directory; changes nothing live
#       (the controllers and every source, by path, size, sha256).
#   (2) .deps and web/node_modules in the live controller are not compared
#       (spawn passed in (1) with both there), and each record's left_out
#       names .controller, .deps and web/node_modules.
#   (3) A deploy (spawn moved to a3): the drill passes; spawn's current is a3,
#       its prev a2, both live ok.
#   (4) The live controller changed (other bytes, the executable bit, a file
#       the commit lacks), each in turn: the drill fails (exit 1), spawn's
#       record ok false naming the path, flake's ok.
#   (5) --only repos, controller or an empty value (never transcripts,
#       which objective 200 takes): exit 2, nothing recorded; no secret (the backup passphrase, the R2 secret key) is in
#       any record or output.
#   (6) Which missions name a controller: an active one under the current
#       link only. A closed (done) mission under spawn is not among spawn's
#       missions; a mission gated under spawn.prev and one under the built
#       tree spawn.prev points at are each skipped and named (the previous
#       controller; a built tree), and neither gets a record of its own.
#   (7) Two sources name one controller (a second mission, of spawn's
#       source, gated under flake): the drill fails (exit 1), flake's record
#       ok false saying its missions name 2 sources; spawn's ok.
#   (8) A mission gated under a controller whose current link is not there
#       (controllers/gone/): the drill fails (exit 1), gone's record ok false
#       saying the link is not there; spawn's and flake's ok.
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.

set -eu

asserted=""
harness() {
    echo "198: harness: $*" >&2
    exit 2
}

[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is required"

controller=$(cd "$(dirname "$0")/../.." && pwd)
# Shared setup and exit-policy helpers; not a discovered scenario.
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
# Shared backup/R2/restore harness helpers; not a discovered scenario.
. "$controller/rsi/scenarios/lib/backup-common.sh"
[ -f "$controller/scripts/blackbox/assertions.sh" ] ||
    harness "no $controller/scripts/blackbox/assertions.sh"
for tool in psql pg_dump pg_restore gpg git jq od sha256sum python3 tar gzip awk sed cmp; do
    command -v "$tool" >/dev/null 2>&1 || harness "$tool is not installed"
done

WORK=$(mktemp -d) || harness "mktemp failed"
# Gone again if a check below refuses, before the cleanup is set.
trap 'rm -rf "$WORK"' EXIT
# A scratch HOME in WORK: nothing here reads or writes the real home, nor
# is left outside it (cc-rules (a), 2026-11-12).
bb_scenario_home
# The runtime directory too (backlog S20): what Spawn keeps there (a
# launch's environment file, its terminals' leaders) stays in WORK, never
# in the real one. systemd's user manager stays reachable by its bus.
bb_scenario_runtime_bus
XDG_RUNTIME_DIR=$WORK/runtime
mkdir -m 700 "$XDG_RUNTIME_DIR"
export XDG_RUNTIME_DIR
# Not $$ alone: the gate's PID namespace makes it the same small number.
run="$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
SPAWN_DB_NAME="bb_198_drill_$run"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL

# Configure this scenario's private PostgreSQL server.
bb_scenario_pg_url
db_password=${PGPASSWORD-}

database_made=""
r2_pid=""
serve_pid=""
R2=$WORK/r2
GNUPGHOME=$WORK/gnupg
export GNUPGHOME
finish() { bb_backup_finish "$?" "198"; }
trap finish EXIT
trap 'exit 130' INT TERM

# Logins of this scenario's databases that a run killed before its cleanup
# left behind (scripts/blackbox/scenario-db.sh): this prefix only.
bb_scenario_database_create

. "$controller/scripts/blackbox/assertions.sh"

# An assertion exits 1, unless the database is gone: then nothing the
# scenario read can be trusted, and that is the harness's failure.
fail() {
    bb_scenario_fail "$@"
}
# --- the world ----------------------------------------------------------------

# The shared scratch world and this run's keys.
bb_backup_world 198
# The local stand-in for R2, on this scenario's bucket.
bb_r2_stand_in

# Two mission sources whose trees become controllers. spawn: a1 (an
# executable script, a symlink, a file), then a2 (the file changed). flake:
# b1.
src_a=$WORK/spawn.git
src_b=$WORK/flake.git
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
printf '#!/bin/sh\necho scenario\n' >"$WORK/seed2/rsi/scenarios/001.sh" # controller.sh builds no tree without one (issue #677)
git -C "$WORK/seed2" add -A
git -C "$WORK/seed2" commit -qm b1
b1=$(git -C "$WORK/seed2" rev-parse HEAD)
git init -q --bare --initial-branch=main "$src_b"
git -C "$WORK/seed2" push -q "$src_b" main:main
# The transcript archive, as the Bridge keeps it beside the workspaces.
# Where the units put it: %h/.local/share/spawn-rsi/ws, under the scratch HOME.
live_dir=$HOME/.local/share/spawn-rsi
SPAWN_WORKSPACE_ROOT=$live_dir/ws
bb_backup_transcript_archive

SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_R2_ENV_FILE=$WORK/r2.env
SPAWN_BACKUP_KEY_FILE=$WORK/backup.key
DRILL_URL="$server_url/postgres"
export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT SPAWN_R2_ENV_FILE SPAWN_BACKUP_KEY_FILE

bb_scenario_init_db

# --- the units, as systemd runs them --------------------------------------------
# The checkout under test is the working directory (the gate runs scenarios
# from the candidate's tree); the units are its deploy/systemd files.
tree=$(pwd)
units=$tree/deploy/systemd
[ -f "$units/spawn-backup-bundle.service" ] ||
    harness "no deploy/systemd/spawn-backup-bundle.service under $tree: run from the checkout"
mkdir -p "$live_dir/bin"
ln -s "$SPAWN_BIN" "$live_dir/bin/spawn"
umask 077
cat >"$live_dir/spawn.env" <<ENV
SPAWN_DATABASE_URL=$SPAWN_DATABASE_URL
SPAWN_R2_ENV_FILE=$SPAWN_R2_ENV_FILE
SPAWN_BACKUP_KEY_FILE=$SPAWN_BACKUP_KEY_FILE
ENV
umask 022
# unit_run <unit file> [arg ...]: the unit's ExecStart (%h the scratch HOME)
# in an environment of its EnvironmentFile and Environment lines only: every
# SPAWN_*, PG* and git setting of this script's is unset first. Exit 3: the
# unit names no ExecStart or EnvironmentFile.
unit_run() {
    ur_file=$1
    shift
    ur_exec=$(sed -n 's/^ExecStart=//p' "$ur_file" | head -n 1 | sed "s#%h#$HOME#g")
    ur_envfile=$(sed -n 's/^EnvironmentFile=//p' "$ur_file" | head -n 1 | sed "s#%h#$HOME#g")
    [ -n "$ur_exec" ] && [ -n "$ur_envfile" ] || return 3
    # The bundle unit's notes folder (objective 216) is the live one: left
    # out here, as nothing live is read; 216.sh runs it on a scratch folder.
    sed -n 's/^Environment=//p' "$ur_file" | sed "s#%h#$HOME#g" |
        sed '/^SPAWN_BACKUP_SYNC_DIR=/d' >"$WORK/unit.environment"
    (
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
        # shellcheck disable=SC2086 # ExecStart is a command line, split as systemd does
        exec $ur_exec "$@"
    )
}
# Every file of the live archive, the sources and the controllers: path, size, sha256.
snapshot() {
    for root in "$archive" "$src_a" "$src_b" "$live_dir/controllers"; do
        find "$root" -type f | LC_ALL=C sort | while read -r file; do
            printf '%s %s %s\n' "$file" "$(size "$file")" "$(sha "$file")"
        done
    done
}
note() { echo "198: $*" >&2; }

# --- the controllers, as deploy/controller.sh builds them -------------------------
ctl=$tree/deploy/controller.sh
[ -f "$ctl" ] || harness "no deploy/controller.sh under $tree"
controllers=$live_dir/controllers
controller() { # controller <name> <git-dir> <commit>: built and made current
    SPAWN_LIVE=$live_dir bash "$ctl" update "$1" "$2" "$3" >>"$WORK/controller.log" 2>&1 ||
        harness "deploy/controller.sh update $1 $3 failed: $(tail -n 3 "$WORK/controller.log" | tr '\n' ' ')"
}
writable() { chmod -R u+w "$(readlink -f "$controllers/$1")"; }
readonly_again() { chmod -R a-w "$(readlink -f "$controllers/$1")"; }
controller spawn "$src_a" "$a1"
controller spawn "$src_a" "$a2"
controller flake "$src_b" "$b1"
[ "$(cat "$controllers/spawn/.controller")" = "$a2" ] && [ "$(cat "$controllers/spawn.prev/.controller")" = "$a1" ] ||
    harness "the spawn controller is not a2 with a1 before it"
# What deploy/controller.sh adds and git does not hold: a deps file and
# installed packages.
writable spawn
printf '%064d\n' 0 >"$controllers/spawn/.deps"
mkdir -p "$controllers/spawn/web/node_modules/left"
printf 'installed\n' >"$controllers/spawn/web/node_modules/left/index.js"
readonly_again spawn

# The missions: one per controller, gated by it; one with no gate; one
# whose gate is outside the controllers.
mission_with() { # mission_with <source> [<gate>]: the new mission's id
    capture "$SPAWN_BIN" mission add --source "$1" \
        --text "198 mission: rebuild every controller from the backup and prove what runs is what was deployed"
    [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
    mw_id=$(jq -r .mission "$WORK/out.txt")
    [ -n "$mw_id" ] && [ "$mw_id" != null ] || harness "mission add printed no id: $(out)"
    if [ -n "${2-}" ]; then
        capture "$SPAWN_BIN" mission configure --id "$mw_id" --gate "$2" --accept gate
        [ "$status" -eq 0 ] || harness "mission configure --gate $2 exited $status: $(err)"
    fi
    echo "$mw_id"
}
m_spawn=$(mission_with "$src_a" "$controllers/spawn/rsi/scenarios")
m_flake=$(mission_with "$src_b" "$controllers/flake/gate")
mission_with "$src_a" >/dev/null
mkdir -p "$WORK/elsewhere/gate"
m_outside=$(mission_with "$src_a" "$WORK/elsewhere/gate")

controllers_unit=$units/spawn-backup-restore-drill-controllers.service
controllers_timer=$units/spawn-backup-restore-drill-controllers.timer
drill_only() { # drill_only <log> [arg ...]: the drill with the given arguments, into the scratch parent
    do_log=$1
    shift
    mkdir -p "$WORK/drills"
    capture "$SPAWN_BIN" backup restore-drill --into "$WORK/drills" "$@"
    cat "$WORK/out.txt" "$WORK/err.txt" >"$do_log"
    cat "$do_log" >>"$WORK/backup.log"
}
backup_records() { q "select count(*) from spawn_events where session_id = 'session_control'
    and kind -> 'detail' -> 'record' ->> 'type' like 'backup.drilled.%'"; }
# The newest run's controllers records, one JSON line each, by controller.
run_records() {
    records backup.drilled.controllers | cut -d'|' -f2- | jq -sc '
        (map(.run // 0) | max) as $run | map(select((.run // 0) == $run)) | sort_by(.controller) | .[]'
}
of() { run_records | jq -c --arg c "$1" 'select(.controller == $c)'; }
gotj() { printf '%s' "$1" | jq -r "$2"; }

# --- setup: a bundle, as the bundle unit makes it -----------------------------------
# Not read by this drill; there so a drill that also reads the backup (199)
# runs this contract as it is.
capture unit_run "$units/spawn-backup-bundle.service"
cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || harness "the bundle unit's ExecStart exited $status: $(err | tail -n 2 | tr '\n' ' ')"
[ -n "$(newest backup.bundled)" ] || harness "the bundle unit's run recorded no backup.bundled"

# --- (1) the controllers drill unit ---------------------------------------------------
[ -f "$controllers_unit" ] || fail "(1) the checkout has no deploy/systemd/spawn-backup-restore-drill-controllers.service"
[ -f "$controllers_timer" ] || fail "(1) the checkout has no deploy/systemd/spawn-backup-restore-drill-controllers.timer"
grep -qE '^ExecStart=.* backup restore-drill --only controllers( |$)' "$controllers_unit" ||
    fail "(1) the controllers unit's ExecStart is not 'spawn backup restore-drill --only controllers': $(grep '^ExecStart=' "$controllers_unit")"
grep -qE '^OnCalendar=.' "$controllers_timer" || fail "(1) the controllers timer names no OnCalendar"
mkdir -p "$WORK/drills"
snapshot >"$WORK/live-before.txt"
capture unit_run "$controllers_unit" --into "$WORK/drills"
case $status in 3) fail "(1) the controllers unit names no ExecStart or EnvironmentFile" ;; esac
cat "$WORK/out.txt" "$WORK/err.txt" >"$WORK/drill1.log"
cat "$WORK/drill1.log" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || fail "(1) the controllers unit's run exited $status: $(tail -n 6 "$WORK/drill1.log" | tr '\n' ' ')"
grep -q -- '--only controllers' "$WORK/drill1.log" ||
    fail "(1) the drill does not say it drills the controllers: $(head -n 4 "$WORK/drill1.log" | tr '\n' ' ')"
grep -q "mission $m_outside" "$WORK/drill1.log" ||
    fail "(1) the drill does not name mission $m_outside, whose gate is outside the controllers"
[ "$(count_records backup.drilled.controllers)" = 2 ] ||
    fail "(1) the run left $(count_records backup.drilled.controllers) backup.drilled.controllers record(s), not 2 (one per controller)"
[ "$(count_records backup.drilled.missions)" = 0 ] && [ "$(count_records backup.drilled.transcripts)" = 0 ] ||
    fail "(1) a controllers drill recorded another drill's record"
spawn_rec=$(of spawn)
got=$(gotj "$spawn_rec" '[.ok, .reason, .missions, .current.commit, .current.live.ok, .prev.commit, .prev.live.ok] | tojson')
want="[true,\"\",[$m_spawn],\"$a2\",true,\"$a1\",true]"
[ "$got" = "$want" ] || fail "(1) spawn's record: expected $want, got $got"
flake_rec=$(of flake)
got=$(gotj "$flake_rec" '[.ok, .missions, .current.commit, .current.live.ok, .prev] | tojson')
want="[true,[$m_flake],\"$b1\",true,null]"
[ "$got" = "$want" ] || fail "(1) flake's record: expected $want, got $got"
left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 | head -n 3)
[ -z "$left" ] || fail "(1) the drill left its scratch: $left"
snapshot >"$WORK/live-after.txt"
cmp -s "$WORK/live-before.txt" "$WORK/live-after.txt" ||
    fail "(1) the drill changed live: $(diff "$WORK/live-before.txt" "$WORK/live-after.txt" | head -n 4 | tr '\n' ' ')"
note "(1) checked: the controllers unit drilled each controller, current and previous, and recorded one record each"

# --- (2) what the controller adds is left out ------------------------------------------
want_left_out='[".controller",".deps",".controller-slots","web/node_modules","bin/spawn-gate","bin/spawn-gate-linux-x86_64","bin/spawn-gate-linux-aarch64"]'
for rec in "$spawn_rec" "$flake_rec"; do
    [ "$(gotj "$rec" '.left_out | tojson')" = "$want_left_out" ] ||
        fail "(2) a record's left_out is $(gotj "$rec" '.left_out | tojson'), not $want_left_out"
done
note "(2) checked: .deps, web/node_modules and the three generated gate slots (bin/spawn-gate plus the linux-x86_64 and linux-aarch64 slots) were there and not compared; left_out names them"

# A deployed controller ships the built gate binaries at the three gate
# slots (the legacy bin/spawn-gate fifth controller.sh build argument plus
# the two pinned per-architecture slots the multi-arch generation carries).
# They are generated artifacts git does not hold: planting regular
# executable files at all three must NOT make the drill fail.
writable spawn
live_spawn_link=$(readlink -f "$controllers/spawn")
mkdir -p "$live_spawn_link/bin"
for gate_slot in spawn-gate spawn-gate-linux-x86_64 spawn-gate-linux-aarch64; do
    printf '#!/bin/sh\necho %s\n' "$gate_slot" >"$live_spawn_link/bin/$gate_slot"
    chmod 0755 "$live_spawn_link/bin/$gate_slot"
done
readonly_again spawn
drill_only "$WORK/drill2b.log" --only controllers
[ "$status" -eq 0 ] || fail "(2b) the drill over a controller with the generated gate slots exited $status: $(tail -n 6 "$WORK/drill2b.log" | tr '\n' ' ')"
rec=$(of spawn)
[ "$(gotj "$rec" '.ok')" = true ] && [ "$(gotj "$rec" '.current.live.ok')" = true ] ||
    fail "(2b) spawn's record with the generated gate slots is not ok: $(printf '%s' "$rec" | head -c 500)"
for gate_slot in spawn-gate spawn-gate-linux-x86_64 spawn-gate-linux-aarch64; do
    if gotj "$rec" '.current.live.differing[]' | grep -qF "bin/$gate_slot"; then
        fail "(2b) the generated bin/$gate_slot was reported as drift: $(gotj "$rec" '.current.live.differing | tojson')"
    fi
done
# A symlink at the legacy slot is not the installed regular artifact: the
# drill must compare it and name the drift (fail-closed).
writable spawn
rm -f "$live_spawn_link/bin/spawn-gate"
ln -s ../../../../etc/hosts "$live_spawn_link/bin/spawn-gate"
readonly_again spawn
drill_only "$WORK/drill2c.log" --only controllers
[ "$status" -eq 1 ] || fail "(2c) the drill over a symlinked bin/spawn-gate exited $status, not 1"
rec=$(of spawn)
[ "$(gotj "$rec" '.ok')" = false ] || fail "(2c) spawn's record over a symlinked bin/spawn-gate is ok"
gotj "$rec" '.current.live.differing[]' | grep -qF 'bin/spawn-gate' ||
    fail "(2c) the symlinked bin/spawn-gate drift was not named: $(gotj "$rec" '.current.live.differing | tojson')"
# A tampered per-architecture slot (symlink at the x86_64 path) is likewise
# compared and named even though its strict regular form is allowlisted.
writable spawn
rm -f "$live_spawn_link/bin/spawn-gate-linux-x86_64"
ln -s ../../../../etc/hosts "$live_spawn_link/bin/spawn-gate-linux-x86_64"
readonly_again spawn
drill_only "$WORK/drill2d.log" --only controllers
[ "$status" -eq 1 ] || fail "(2d) the drill over a symlinked bin/spawn-gate-linux-x86_64 exited $status, not 1"
rec=$(of spawn)
[ "$(gotj "$rec" '.ok')" = false ] || fail "(2d) spawn's record over a symlinked arch slot is ok"
gotj "$rec" '.current.live.differing[]' | grep -qF 'bin/spawn-gate-linux-x86_64' ||
    fail "(2d) the symlinked arch-slot drift was not named: $(gotj "$rec" '.current.live.differing | tojson')"
# Remove the planted bin directory so later sections see the original tree.
writable spawn
rm -rf "$live_spawn_link/bin"
readonly_again spawn
note "(2b) checked: the regular generated gate slots (legacy plus both arch slots) are allowlisted; symlinks at the legacy and x86_64 slots are reported as drift"

# Symlinked .controller-slots must drift (fail-closed), then restore.
writable spawn
[ -f "$live_spawn_link/.controller-slots" ] && [ ! -L "$live_spawn_link/.controller-slots" ] || fail "(2e) missing regular .controller-slots"
mv "$live_spawn_link/.controller-slots" "$WORK/controller-slots.orig"
ln -s ../../../../etc/hosts "$live_spawn_link/.controller-slots"
readonly_again spawn
drill_only "$WORK/drill2e.log" --only controllers
rec=$(of spawn)
[ "$status" -eq 1 ] && [ "$(gotj "$rec" '.ok')" = false ] && gotj "$rec" '.current.live.differing[]' | grep -qF '.controller-slots' ||
    fail "(2e) symlinked .controller-slots did not report drift (status=$status)"
writable spawn
rm -f "$live_spawn_link/.controller-slots" && mv "$WORK/controller-slots.orig" "$live_spawn_link/.controller-slots"
readonly_again spawn

# --- (3) a deploy -------------------------------------------------------
printf 'spawn, as deployed third\n' >"$WORK/seed/README.md"
git -C "$WORK/seed" add -A
GIT_COMMITTER_DATE='2026-11-15T05:00:30+00:00' git -C "$WORK/seed" commit -qm a3
a3=$(git -C "$WORK/seed" rev-parse HEAD)
git -C "$WORK/seed" push -q "$src_a" main:main
controller spawn "$src_a" "$a3"
drill_only "$WORK/drill2.log" --only controllers
[ "$status" -eq 0 ] || fail "(3) the drill after a deploy exited $status: $(tail -n 6 "$WORK/drill2.log" | tr '\n' ' ')"
got=$(gotj "$(of spawn)" '[.ok, .current.commit, .current.live.ok, .prev.commit, .prev.live.ok] | tojson')
want="[true,\"$a3\",true,\"$a2\",true]"
[ "$got" = "$want" ] || fail "(3) spawn's record after a deploy: expected $want, got $got"
note "(3) checked: after a deploy the drill reads the new current controller and the one before it"

# --- (4) the live controller changed --------------------------------------------------
live_spawn=$(readlink -f "$controllers/spawn")
changed() { # changed <what> <path text>: the drill fails on spawn alone, naming it
    drill_only "$WORK/drill3.log" --only controllers
    [ "$status" -eq 1 ] || fail "(4) the drill over a live controller with $1 exited $status, not 1"
    rec=$(of spawn)
    [ "$(gotj "$rec" '.ok')" = false ] && [ "$(gotj "$rec" '.current.live.ok')" = false ] ||
        fail "(4) spawn's record over $1: $(printf '%s' "$rec" | head -c 400)"
    gotj "$rec" '.current.live.differing[]' | grep -qF "$2" ||
        fail "(4) spawn's record over $1 does not name [$2]: $(gotj "$rec" '.current.live.differing | tojson')"
    [ "$(gotj "$(of flake)" '.ok')" = true ] || fail "(4) flake's record failed when only spawn changed"
}
writable spawn
cp "$live_spawn/README.md" "$WORK/readme.keep"
printf 'changed by hand\n' >>"$live_spawn/README.md"
changed "other bytes" "README.md: other bytes"
cp "$WORK/readme.keep" "$live_spawn/README.md"
chmod +x "$live_spawn/README.md"
changed "the executable bit" "README.md: the executable bit differs"
chmod -x "$live_spawn/README.md"
printf 'not deployed\n' >"$live_spawn/extra.txt"
changed "a file the commit lacks" "extra.txt: not in the commit"
rm -f "$live_spawn/extra.txt"
readonly_again spawn
drill_only "$WORK/drill4.log" --only controllers
[ "$status" -eq 0 ] || harness "the controllers drill does not pass again after the live tree was put back: $(tail -n 4 "$WORK/drill4.log" | tr '\n' ' ')"
note "(4) checked: other bytes, the executable bit and an extra file in a live controller each fail its record alone"

# --- (5) --only's values; no secret -------------------------------------------------
before=$(backup_records)
for value in repos controller ""; do
    drill_only "$WORK/drill6.log" --only "$value"
    [ "$status" -eq 2 ] || fail "(5) --only '$value' exited $status, not 2: $(tail -n 2 "$WORK/drill6.log" | tr '\n' ' ')"
done
[ "$(backup_records)" = "$before" ] || fail "(5) a refused --only recorded a drill ($before before, $(backup_records) after)"
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(5) a secret (the passphrase or the R2 secret key) shows in $leak"
note "(5) checked: --only refuses repos, controller and an empty value; no secret in a record or the output"

# --- (6) which missions name a controller ---------------------------------------------
close_mission() { # close_mission <id> <state>
    capture "$SPAWN_BIN" mission close --id "$1" --state "$2" --summary "198: the controller's drill no longer reads this one"
    [ "$status" -eq 0 ] || harness "mission close --id $1 --state $2 exited $status: $(err)"
}
m_closed=$(mission_with "$src_a" "$controllers/spawn/rsi/scenarios")
close_mission "$m_closed" done
built=$(basename "$(readlink -f "$controllers/spawn.prev")")
[ -d "$controllers/$built" ] && [ ! -L "$controllers/$built" ] && [ "$built" != spawn.prev ] ||
    harness "spawn.prev does not point at a built tree under the controllers: $built"
m_prev=$(mission_with "$src_a" "$controllers/spawn.prev/rsi/scenarios")
m_built=$(mission_with "$src_a" "$controllers/$built/rsi/scenarios")
drill_only "$WORK/drill7.log" --only controllers
[ "$status" -eq 0 ] || fail "(6) the drill with a closed, a previous-gated and a built-gated mission exited $status: $(tail -n 6 "$WORK/drill7.log" | tr '\n' ' ')"
[ "$(run_records | jq -r .controller | tr '\n' ' ')" = "flake spawn " ] ||
    fail "(6) the run recorded controllers [$(run_records | jq -r .controller | tr '\n' ' ')], not flake and spawn alone"
[ "$(gotj "$(of spawn)" '.missions | tojson')" = "[$m_spawn]" ] ||
    fail "(6) spawn's missions are $(gotj "$(of spawn)" '.missions | tojson'), not [$m_spawn] (mission $m_closed is closed)"
grep -q "skipped mission $m_prev: .*the previous controller" "$WORK/drill7.log" ||
    fail "(6) the drill does not skip and name mission $m_prev, gated under spawn.prev: $(grep skipped "$WORK/drill7.log" | tr '\n' ' ')"
grep -q "skipped mission $m_built: .*a built tree" "$WORK/drill7.log" ||
    fail "(6) the drill does not skip and name mission $m_built, gated under the built $built: $(grep skipped "$WORK/drill7.log" | tr '\n' ' ')"
note "(6) checked: only active missions under a current link name a controller; spawn.prev and a built tree are skipped and named"

# --- (7) two sources name one controller ------------------------------------------------
m_two=$(mission_with "$src_a" "$controllers/flake/gate")
drill_only "$WORK/drill8.log" --only controllers
[ "$status" -eq 1 ] || fail "(7) the drill with two sources under flake exited $status, not 1"
rec=$(of flake)
[ "$(gotj "$rec" '.ok')" = false ] && gotj "$rec" '.reason' | grep -q 'name 2 sources, not one' ||
    fail "(7) flake's record with two sources: $(printf '%s' "$rec" | head -c 400)"
[ "$(gotj "$(of spawn)" '.ok')" = true ] || fail "(7) spawn's record failed when only flake had two sources"
close_mission "$m_two" dropped
note "(7) checked: a controller its missions name by two sources fails its record alone"

# --- (8) a controller whose current link is not there ------------------------------------
mkdir -p "$WORK/gone-target/gate"
ln -s "$WORK/gone-target" "$controllers/gone"
m_gone=$(mission_with "$src_a" "$controllers/gone/gate")
rm "$controllers/gone"
drill_only "$WORK/drill9.log" --only controllers
[ "$status" -eq 1 ] || fail "(8) the drill with controllers/gone missing exited $status, not 1"
rec=$(of gone)
[ "$(gotj "$rec" '.ok')" = false ] && gotj "$rec" '.reason' | grep -q 'gone is not there' ||
    fail "(8) gone's record: $(printf '%s' "$rec" | head -c 400)"
[ "$(gotj "$(of spawn)" '.ok')" = true ] && [ "$(gotj "$(of flake)" '.ok')" = true ] ||
    fail "(8) spawn's or flake's record failed when only gone's link was missing"
close_mission "$m_gone" dropped
note "(8) checked: a named controller with no current link fails its record"

echo "198: each live controller is its own commit's tree, what deploy/controller.sh adds left out"
exit 0
