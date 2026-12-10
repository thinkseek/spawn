#!/bin/sh
# Objective 199 [recoverability], the controllers' drill, BUNDLE->X (drill 2
# of the owner's four; after 198, which checks each live controller against
# its commit): `spawn backup restore-drill --only controllers` also restores,
# from the newest bundle chain, the sources the controllers come from (as
# --only missions does: only manifest.json and repos/*, decrypted in a pipe),
# and for each controller, current and previous, X, the newest commit of its
# history the backup holds, extracted from the restored mirror, is X from the
# live source. The lag from X to the live commit is said, never a failure.
#
# Black box, on its own database, scratch HOME and GNUPGHOME, against 104's
# local R2 stand-in (186.sh's harness). Controllers are built by the
# checkout's deploy/controller.sh under the scratch SPAWN_LIVE.
#   (1) The bundle unit's run records backup.bundled (setup for the rest).
#   (2) The controllers unit's run passes; each record names the bundle: spawn
#       current a2 held a2 (lag 0, ok), prev a1 held a1; flake current b1
#       held b1; no scratch left; nothing live changed.
#   (3) A deploy after the bundle (spawn moved to a3, 3 hours after a2): the
#       drill passes; spawn's current is a3, held a2, lag 1 commit and 3
#       hours; its prev is a2, held a2 (lag 0).
#   (4) flake moved to a commit off every history the backup holds (a new
#       root): the drill fails, flake's record ok false saying the backup
#       holds no commit of its history, its current held null, its prev (b1)
#       held and ok; spawn's ok.
#   (5) A controllers drill killed when it extracts or lists the bundle
#       leaves no transcript in the clear and records nothing.
#   (6) A backup that cannot be restored (the newest bundle's object gone
#       from the stand-in): the drill exits 1 and records exactly one
#       backup.drilled.controllers, ok false, "the backup cannot be restored:
#       ...", with the drill fields alone (no controller, missions, current or
#       prev); nothing is left under the drill parent.
#   (7) No secret (the backup passphrase, the R2 secret key) is in any record
#       or output.
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.

set -eu

asserted=""
harness() {
    echo "199: harness: $*" >&2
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
SPAWN_DB_NAME="bb_199_drill_$run"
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
finish() { bb_backup_finish "$?" "199"; }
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
bb_backup_world 199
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
note() { echo "199: $*" >&2; }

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
        --text "199 mission: rebuild every controller from the backup and prove what runs is what was deployed"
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

# --- (1) the bundle unit records ----------------------------------------------------
capture unit_run "$units/spawn-backup-bundle.service"
cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || harness "the bundle unit's ExecStart exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun=$(newest backup.bundled)
[ -n "$bun" ] || harness "the bundle unit's run recorded no backup.bundled"
bkey=$(field "$bun" '.keys[0] // empty')
bevent=$(event_of "$bun")
[ -n "$bkey" ] && has_object "$bkey" || harness "the bundle's key [$bkey] is not in the R2 stand-in"
note "(1) checked: the bundle unit recorded $bkey"

# --- (2) the controllers drill unit ---------------------------------------------------
[ -f "$controllers_unit" ] || fail "(2) the checkout has no deploy/systemd/spawn-backup-restore-drill-controllers.service"
[ -f "$controllers_timer" ] || fail "(2) the checkout has no deploy/systemd/spawn-backup-restore-drill-controllers.timer"
grep -qE '^ExecStart=.* backup restore-drill --only controllers( |$)' "$controllers_unit" ||
    fail "(2) the controllers unit's ExecStart is not 'spawn backup restore-drill --only controllers': $(grep '^ExecStart=' "$controllers_unit")"
grep -qE '^OnCalendar=.' "$controllers_timer" || fail "(2) the controllers timer names no OnCalendar"
mkdir -p "$WORK/drills"
snapshot >"$WORK/live-before.txt"
capture unit_run "$controllers_unit" --into "$WORK/drills"
case $status in 3) fail "(2) the controllers unit names no ExecStart or EnvironmentFile" ;; esac
cat "$WORK/out.txt" "$WORK/err.txt" >"$WORK/drill1.log"
cat "$WORK/drill1.log" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || fail "(2) the controllers unit's run exited $status: $(tail -n 6 "$WORK/drill1.log" | tr '\n' ' ')"
grep -q -- '--only controllers' "$WORK/drill1.log" ||
    fail "(2) the drill does not say it drills the controllers: $(head -n 4 "$WORK/drill1.log" | tr '\n' ' ')"
grep -q "mission $m_outside" "$WORK/drill1.log" ||
    fail "(2) the drill does not name mission $m_outside, whose gate is outside the controllers"
[ "$(count_records backup.drilled.controllers)" = 2 ] ||
    fail "(2) the run left $(count_records backup.drilled.controllers) backup.drilled.controllers record(s), not 2 (one per controller)"
[ "$(count_records backup.drilled.missions)" = 0 ] && [ "$(count_records backup.drilled.transcripts)" = 0 ] ||
    fail "(2) a controllers drill recorded another drill's record"
spawn_rec=$(of spawn)
got=$(gotj "$spawn_rec" '[.ok, .reason, .bundle, .bundle_event_id, .missions, .current.commit, .current.live.ok, .current.held.commit, .current.held.lag_commits, .current.held.ok, .prev.commit, .prev.live.ok, .prev.held.commit, .prev.held.ok] | tojson')
want="[true,\"\",\"$bkey\",$bevent,[$m_spawn],\"$a2\",true,\"$a2\",0,true,\"$a1\",true,\"$a1\",true]"
[ "$got" = "$want" ] || fail "(2) spawn's record: expected $want, got $got"
flake_rec=$(of flake)
got=$(gotj "$flake_rec" '[.ok, .missions, .current.commit, .current.live.ok, .current.held.commit, .current.held.lag_commits, .prev] | tojson')
want="[true,[$m_flake],\"$b1\",true,\"$b1\",0,null]"
[ "$got" = "$want" ] || fail "(2) flake's record: expected $want, got $got"
left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 | head -n 3)
[ -z "$left" ] || fail "(2) the drill left its scratch: $left"
snapshot >"$WORK/live-after.txt"
cmp -s "$WORK/live-before.txt" "$WORK/live-after.txt" ||
    fail "(2) the drill changed live: $(diff "$WORK/live-before.txt" "$WORK/live-after.txt" | head -n 4 | tr '\n' ' ')"
note "(2) checked: the controllers unit drilled each controller, current and previous, and recorded one record each"

# --- (3) a deploy after the bundle -------------------------------------------------------
printf 'spawn, as deployed third\n' >"$WORK/seed/README.md"
git -C "$WORK/seed" add -A
GIT_COMMITTER_DATE='2026-11-15T05:00:30+00:00' git -C "$WORK/seed" commit -qm a3
a3=$(git -C "$WORK/seed" rev-parse HEAD)
git -C "$WORK/seed" push -q "$src_a" main:main
controller spawn "$src_a" "$a3"
drill_only "$WORK/drill2.log" --only controllers
[ "$status" -eq 0 ] || fail "(3) the drill after a deploy the bundle lacks exited $status: $(tail -n 6 "$WORK/drill2.log" | tr '\n' ' ')"
got=$(gotj "$(of spawn)" '[.ok, .current.commit, .current.live.ok, .current.held.commit, .current.held.lag_commits, .current.held.lag_hours, .current.held.ok, .prev.commit, .prev.held.commit, .prev.held.lag_commits] | tojson')
want="[true,\"$a3\",true,\"$a2\",1,3,true,\"$a2\",\"$a2\",0]"
[ "$got" = "$want" ] || fail "(3) spawn's record after a deploy the bundle lacks: expected $want, got $got"
note "(3) checked: a deploy newer than the bundle is drilled at the newest commit the backup holds, its lag said"

# --- (4) a controller off every history the backup holds ------------------------------
git init -q --initial-branch=main "$WORK/seed3"
mkdir -p "$WORK/seed3/gate" "$WORK/seed3/rsi/scenarios"
printf 'flake, rewritten\n' >"$WORK/seed3/gate/README.md"
printf '#!/bin/sh\necho scenario\n' >"$WORK/seed3/rsi/scenarios/001.sh" # controller.sh builds no tree without one (issue #677)
git -C "$WORK/seed3" add -A
git -C "$WORK/seed3" commit -qm c1
c1=$(git -C "$WORK/seed3" rev-parse HEAD)
git -C "$WORK/seed3" push -q -f "$src_b" main:main
git --git-dir="$src_b" update-ref refs/heads/old "$b1"
controller flake "$src_b" "$c1"
drill_only "$WORK/drill5.log" --only controllers
[ "$status" -eq 1 ] || fail "(4) the drill over a controller off the backed-up history exited $status, not 1"
rec=$(of flake)
[ "$(gotj "$rec" '.ok')" = false ] && gotj "$rec" '.reason' | grep -qF "holds no commit" ||
    fail "(4) flake's record over a commit the backup has no history of: $(printf '%s' "$rec" | head -c 400)"
[ "$(gotj "$rec" '[.current.commit, .current.held, .current.live.ok, .prev.commit, .prev.held.commit, .prev.held.ok] | tojson')" = "[\"$c1\",null,true,\"$b1\",\"$b1\",true]" ] ||
    fail "(4) flake's record parts: $(gotj "$rec" '[.current, .prev] | tojson' | head -c 400)"
[ "$(gotj "$(of spawn)" '.ok')" = true ] || fail "(4) spawn's record failed when only flake moved off the history"
note "(4) checked: a controller whose history the backup holds none of fails its record alone"

# --- (5) a drill killed part way leaves no transcript in the clear --------------------
real_tar=$(command -v tar)
mkdir -p "$WORK/killbin"
# It kills the nearest ancestor that is the drill (its command name is
# SPAWN_BIN's file name, as /proc's comm holds it: at most 15 bytes): its
# parent, unless a tar is ever started through a shell.
drill_comm=$(basename "$SPAWN_BIN" | cut -c1-15)
cat >"$WORK/killbin/tar" <<KILL
#!/bin/sh
case "\$1" in
-"\$KILL_AT"*)
    p=\$PPID
    while [ "\$p" -gt 1 ]; do
        case "\$(cat /proc/\$p/comm 2>/dev/null)" in "$drill_comm") break ;; esac
        p=\$(cut -d' ' -f4 /proc/\$p/stat 2>/dev/null || echo 1)
    done
    [ "\$p" -gt 1 ] && kill -KILL "\$p"
    exit 1 ;;
esac
exec "$real_tar" "\$@"
KILL
chmod +x "$WORK/killbin/tar"
killed_drill() { # killed_drill <t|x>: a controllers drill, its tar told to kill it
    (
        PATH=$WORK/killbin:$PATH
        KILL_AT=$1
        export PATH KILL_AT
        exec "$SPAWN_BIN" backup restore-drill --into "$WORK/drills" --only controllers
    )
}
marker='nothing needs a person'
grep -rqF "$marker" "$archive" || harness "the archive's transcripts do not hold the marker text"
# The extraction first: a drill that wrote the bundle to files (no tar -t
# at all) is caught there, with bundle.tar left.
for at in x t; do
    before=$(backup_records)
    rm -rf "$WORK/drills"
    mkdir -p "$WORK/drills"
    capture killed_drill "$at"
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
    [ "$status" -ne 0 ] || fail "(5) the drill whose tar kills it at -$at exited 0"
    left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
    [ -n "$left" ] || harness "the drill killed at -$at left no directory (it was killed before it made one)"
    jsonl=$(find "$left" -name '*.jsonl' | head -n 3)
    [ -z "$jsonl" ] || fail "(5) the drill killed at -$at left transcripts: $jsonl"
    clear=$(find "$left" -name bundle.raw -o -name bundle.tar | head -n 3)
    [ -z "$clear" ] || fail "(5) the drill killed at -$at left the bundle decrypted: $clear"
    plain=$(grep -rlF "$marker" "$left" | head -n 3)
    [ -z "$plain" ] || fail "(5) the drill killed at -$at left a transcript's text in the clear: $plain"
    [ "$(backup_records)" = "$before" ] || fail "(5) the drill killed at -$at recorded a drill"
    chmod -R u+rwX "$WORK/drills" && rm -rf "$WORK/drills"
done
note "(5) checked: a controllers drill killed at its listing or its extraction leaves no transcript in the clear"

# --- (6) a backup that cannot be restored ------------------------------------------
ukey=$(field "$(newest backup.bundled)" '.keys[0] // empty')
[ -n "$ukey" ] && has_object "$ukey" || harness "the newest bundle's key [$ukey] is not in the R2 stand-in"
uobj=$(object "$ukey")
mv "$uobj" "$WORK/unrestorable.keep"
mv "$uobj.json" "$WORK/unrestorable.json.keep"
before=$(count_records backup.drilled.controllers)
rm -rf "$WORK/drills"
drill_only "$WORK/drill-unrestorable.log" --only controllers
ustatus=$status
mv "$WORK/unrestorable.keep" "$uobj"
mv "$WORK/unrestorable.json.keep" "$uobj.json"
[ "$ustatus" -eq 1 ] || fail "(6) the drill over a backup that cannot be restored exited $ustatus, not 1: $(tail -n 3 "$WORK/drill-unrestorable.log" | tr '\n' ' ')"
[ "$(count_records backup.drilled.controllers)" = $((before + 1)) ] ||
    fail "(6) the drill over a backup that cannot be restored left $(($(count_records backup.drilled.controllers) - before)) controllers record(s), not 1"
rec=$(newest backup.drilled.controllers)
[ "$(field "$rec" '.ok')" = false ] && field "$rec" '.reason' | grep -q '^the backup cannot be restored: ' ||
    fail "(6) the record over a backup that cannot be restored: $(printf '%s' "$rec" | cut -d'|' -f2- | head -c 400)"
[ "$(field "$rec" '[has("controller"), has("missions"), has("current"), has("prev")] | tojson')" = '[false,false,false,false]' ] ||
    fail "(6) the record over a backup that cannot be restored has a controller's fields: $(field "$rec" 'keys | tojson')"
left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 2>/dev/null | head -n 3)
[ -z "$left" ] || fail "(6) the drill over a backup that cannot be restored left its scratch: $left"
note "(6) checked: a backup that cannot be restored fails the run (exit 1) with one record of the drill fields alone"

# --- (7) no secret ------------------------------------------------------------------
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(7) a secret (the passphrase or the R2 secret key) shows in $leak"
note "(7) checked: no secret in a record or the output"

echo "199: each controller's newest held commit is rebuilt from the backup, its lag said"
exit 0
