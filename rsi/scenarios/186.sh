#!/bin/sh
# Objective 186 [recoverability], the mission repositories' restore drill
# runs on its own (the owner's 18:43 order: restores passed 6 of 6):
# `spawn backup restore-drill --only missions` restores every mission source
# from the newest bundle chain, unpacks from each bundle by name only its
# manifest and its repository bundles (never a transcript slice), checks
# each restored mirror whole (`git fsck --full`) and its refs against live,
# and records `backup.drilled.missions` alone (one record per resource; the
# transcripts' record is left as it was).
# deploy/systemd/spawn-backup-restore-drill-missions.{service,timer} run it
# daily with the bundle unit's environment; R2 is only read, with the
# host's own bundle credentials (no read-only token is on the host).
#
# Black box, on its own database, scratch HOME and GNUPGHOME, against 104's
# local R2 stand-in (as 149.sh). The bundle and the first drill run as their
# units run them: the unit file's ExecStart, with %h the scratch HOME, in an
# environment of the unit's EnvironmentFile and Environment lines only; the
# drill's ExecStart is given `--into <scratch>`.
#   (1) The bundle unit's run records backup.bundled (setup for the rest).
#   (2) The missions drill unit runs `restore-drill --only missions`, and its
#       timer names it with an OnCalendar. Its run passes (exit 0), says
#       "--only missions", records exactly one backup.drilled.missions
#       {ok true, reason "", the bundle's key and event, 0 mismatches} and no
#       backup.drilled.transcripts, leaves no scratch directory, and changes
#       nothing live (the archive and every source, by path, size, sha256).
#   (3) With --keep, the kept drill directory holds no transcript: no
#       *.jsonl and no path under transcripts/, but each bundle's manifest
#       and a repository bundle.
#   (4) Live's main of one source rewritten off the backed-up history (a
#       force push of an unrelated commit): the drill fails (exit 1), its
#       missions record is ok false with at least one mismatch, and still no
#       backup.drilled.transcripts is recorded.
#   (5) --only with anything but missions or transcripts (objective 200
#       takes transcripts; here repos and an empty value): exit 2, nothing
#       recorded.
#   (6) A missions-only drill killed part way (R2, rev-f's R1 F1), once when
#       it lists the bundle and once when it extracts from it, leaves no
#       transcript in the clear in its directory: no *.jsonl, no bundle.raw
#       or bundle.tar, no file holding a transcript's text; and records
#       nothing. The bundle is decrypted in a pipe, never written in the clear.
#   (7) The newest bundle's stored bytes replaced by another ciphertext under
#       the same passphrase, its metadata (the sha256 header) left as it was:
#       the missions-only drill fails (exit 1) on the decrypted stream's
#       sha256, its record ok false saying so, and (with --keep) nothing was
#       extracted from it.
#   (8) No secret (the backup passphrase, the R2 secret key) is in any record
#       or output.
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.

set -eu

asserted=""
harness() {
    echo "186: harness: $*" >&2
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
SPAWN_DB_NAME="bb_186_drill_$run"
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
finish() { bb_backup_finish "$?" "186"; }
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
bb_backup_world 186
# The local stand-in for R2, on this scenario's bucket.
bb_r2_stand_in

# Two mission sources: Spawn's, with an agent's branch holding its work,
# and another.
src_spawn=$WORK/spawn.git
src_other=$WORK/other.git
git init -q --initial-branch=main "$WORK/seed"
printf 'spawn\n' >"$WORK/seed/README.md"
mkdir -p "$WORK/seed/crates"
printf 'fn main() {}\n' >"$WORK/seed/crates/main.rs"
git -C "$WORK/seed" add -A
git -C "$WORK/seed" commit -qm base
git init -q --bare --initial-branch=main "$src_spawn"
git -C "$WORK/seed" push -q "$src_spawn" main:main
git -C "$WORK/seed" checkout -q -b work
printf 'the agent work, checkpointed\n' >"$WORK/seed/work.txt"
git -C "$WORK/seed" add -A
git -C "$WORK/seed" commit -qm "spawn checkpoint exec_7"
git -C "$WORK/seed" push -q "$src_spawn" work:refs/heads/spawn/agent_worker_objective_7
git init -q --initial-branch=main "$WORK/seed2"
printf 'other\n' >"$WORK/seed2/README.md"
git -C "$WORK/seed2" add -A
git -C "$WORK/seed2" commit -qm other
git init -q --bare --initial-branch=main "$src_other"
git -C "$WORK/seed2" push -q "$src_other" main:main
# As the live missions/supply-pa.git was seeded (a mirror clone leaves its
# remote-tracking ref): not a branch, not the mission's history.
remote_ref=refs/remotes/github/main
git --git-dir="$src_other" update-ref "$remote_ref" "$(git -C "$WORK/seed2" rev-parse HEAD)"
# A third source with nothing in it yet (a mission added before its first
# push): no branches, no tags. `git bundle create` refuses to make an empty
# bundle, so the record has to say what there is by name, not a git error.
src_empty=$WORK/empty.git
git init -q --bare --initial-branch=main "$src_empty"
# A fourth source that will change in the increment in ways that need no
# bytes: a tag added at a commit the full already holds, and a branch
# removed. Its main and its scratch branch are in the full bundle.
src_tag=$WORK/tag.git
git init -q --bare --initial-branch=main "$src_tag"
git -C "$WORK/seed2" push -q "$src_tag" main:main
git --git-dir="$src_tag" update-ref refs/heads/scratch "$(git -C "$WORK/seed2" rev-parse HEAD)"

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

# --- helpers ----------------------------------------------------------------

add_missions() { # add_missions <from> <to>: control records by a real command
    i=$1
    while [ "$i" -le "$2" ]; do
        if [ $((i % 2)) -eq 0 ]; then src=$src_spawn; else src=$src_other; fi
        capture "$SPAWN_BIN" mission add --source "$src" \
            --text "186 mission $i: back the fleet's record up off this host, every hour, and prove it restores"
        [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
        i=$((i + 1))
    done
}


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
        # shellcheck disable=SC2086 # ExecStart is a command line, split as systemd does
        exec $ur_exec "$@"
    )
}
# Every file of the live archive and the sources: path, size, sha256.
snapshot() {
    for root in "$archive" "$src_spawn" "$src_other" "$src_empty" "$src_tag"; do
        find "$root" -type f | LC_ALL=C sort | while read -r file; do
            printf '%s %s %s\n' "$file" "$(size "$file")" "$(sha "$file")"
        done
    done
}
note() { echo "186: $*" >&2; }
drill() { # drill <log>: run the restore drill into the scratch parent
    mkdir -p "$WORK/drills"
    capture "$SPAWN_BIN" backup restore-drill --into "$WORK/drills"
    cat "$WORK/out.txt" "$WORK/err.txt" >"$1"
    cat "$1" >>"$WORK/backup.log"
}

add_missions 1 4

missions_unit=$units/spawn-backup-restore-drill-missions.service
missions_timer=$units/spawn-backup-restore-drill-missions.timer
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

# --- (1) the bundle unit records ----------------------------------------------------
capture unit_run "$units/spawn-backup-bundle.service"
cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || harness "the bundle unit's ExecStart exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun=$(newest backup.bundled)
[ -n "$bun" ] || harness "the bundle unit's run recorded no backup.bundled"
bkey=$(field "$bun" '.keys[0] // empty')
bevent=$(event_of "$bun")
[ -n "$bkey" ] && has_object "$bkey" || harness "the bundle's key [$bkey] is not in the R2 stand-in"
[ "$(field "$bun" '.transcripts.sizes | keys | length')" -ge 2 ] || harness "the bundle holds fewer than 2 transcripts"
note "(1) checked: the bundle unit recorded $bkey"

# --- (2) the missions drill unit: missions alone ---------------------------------------
[ -f "$missions_unit" ] || fail "(2) the checkout has no deploy/systemd/spawn-backup-restore-drill-missions.service"
[ -f "$missions_timer" ] || fail "(2) the checkout has no deploy/systemd/spawn-backup-restore-drill-missions.timer"
grep -qE '^ExecStart=.* backup restore-drill --only missions( |$)' "$missions_unit" ||
    fail "(2) the missions unit's ExecStart is not 'spawn backup restore-drill --only missions': $(grep '^ExecStart=' "$missions_unit")"
grep -qE '^OnCalendar=.' "$missions_timer" || fail "(2) the missions timer names no OnCalendar"
mkdir -p "$WORK/drills"
snapshot >"$WORK/live-before.txt"
capture unit_run "$missions_unit" --into "$WORK/drills"
case $status in 3) fail "(2) the missions unit names no ExecStart or EnvironmentFile" ;; esac
cat "$WORK/out.txt" "$WORK/err.txt" >"$WORK/drill1.log"
cat "$WORK/drill1.log" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || fail "(2) the missions unit's run exited $status: $(tail -n 4 "$WORK/drill1.log" | tr '\n' ' ')"
grep -q -- '--only missions' "$WORK/drill1.log" ||
    fail "(2) the drill does not say it drills the missions alone: $(head -n 4 "$WORK/drill1.log" | tr '\n' ' ')"
[ "$(count_records backup.drilled.missions)" = 1 ] ||
    fail "(2) the missions unit's run left $(count_records backup.drilled.missions) backup.drilled.missions record(s), not 1"
got=$(newest backup.drilled.missions | cut -d'|' -f2- | jq -c '{ok, reason, bundle, bundle_event_id, mismatches}')
want="{\"ok\":true,\"reason\":\"\",\"bundle\":\"$bkey\",\"bundle_event_id\":$bevent,\"mismatches\":0}"
[ "$got" = "$want" ] || fail "(2) backup.drilled.missions: expected $want, got $got"
[ "$(count_records backup.drilled.transcripts)" = 0 ] ||
    fail "(2) a missions-only drill recorded $(count_records backup.drilled.transcripts) backup.drilled.transcripts record(s), not 0"
left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 | head -n 3)
[ -z "$left" ] || fail "(2) the drill left its scratch: $left"
snapshot >"$WORK/live-after.txt"
cmp -s "$WORK/live-before.txt" "$WORK/live-after.txt" ||
    fail "(2) the drill changed live: $(diff "$WORK/live-before.txt" "$WORK/live-after.txt" | head -n 4 | tr '\n' ' ')"
note "(2) checked: the missions unit drilled the mission repositories alone and recorded their record only"

# --- (3) the kept drill directory holds no transcript ---------------------------------
drill_only "$WORK/drill2.log" --keep --only missions
[ "$status" -eq 0 ] || fail "(3) the kept missions-only drill exited $status: $(tail -n 4 "$WORK/drill2.log" | tr '\n' ' ')"
kept=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
[ -n "$kept" ] || harness "--keep left no drill directory under $WORK/drills"
jsonl=$(find "$kept" -name '*.jsonl' | head -n 3)
[ -z "$jsonl" ] || fail "(3) the missions-only drill unpacked transcripts: $jsonl"
under=$(find "$kept" -path '*/transcripts*' | head -n 3)
[ -z "$under" ] || fail "(3) the missions-only drill made paths under transcripts/: $under"
[ -n "$(find "$kept" -path '*/unpacked/manifest.json' | head -n 1)" ] || fail "(3) the kept drill holds no bundle manifest"
[ -n "$(find "$kept" -path '*/unpacked/repos/*' -type f | head -n 1)" ] || fail "(3) the kept drill holds no repository bundle"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(3) a missions-only drill recorded the transcripts"
chmod -R u+rwX "$kept" && rm -rf "$kept"
note "(3) checked: a missions-only drill unpacks the manifest and the repository bundles, never a transcript"

# --- (4) live rewritten off the backed-up history ---------------------------------------
git init -q --initial-branch=main "$WORK/seed3"
printf 'unrelated\n' >"$WORK/seed3/README.md"
git -C "$WORK/seed3" add -A
git -C "$WORK/seed3" commit -qm unrelated
git -C "$WORK/seed3" push -q -f "$src_other" main:main
drill_only "$WORK/drill3.log" --only missions
[ "$status" -eq 1 ] || fail "(4) the drill over a source rewritten since the bundle exited $status, not 1: $(tail -n 4 "$WORK/drill3.log" | tr '\n' ' ')"
rec=$(newest backup.drilled.missions)
[ "$(field "$rec" '.ok')" = false ] && [ "$(field "$rec" '.mismatches')" -ge 1 ] ||
    fail "(4) the missions record over a rewritten source: $(printf '%s' "$rec" | cut -d'|' -f2- | head -c 400)"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(4) a missions-only drill recorded the transcripts"
note "(4) checked: a source rewritten off the backed-up history fails the missions record alone"

# --- (5) --only takes missions or transcripts ------------------------------------------------------
before=$(backup_records)
for value in repos ""; do
    drill_only "$WORK/drill4.log" --only "$value"
    [ "$status" -eq 2 ] || fail "(5) --only '$value' exited $status, not 2: $(tail -n 2 "$WORK/drill4.log" | tr '\n' ' ')"
done
[ "$(backup_records)" = "$before" ] || fail "(5) a refused --only recorded a drill ($before before, $(backup_records) after)"
note "(5) checked: --only refuses repos and an empty value with nothing recorded"

# --- (6) a drill killed part way leaves no transcript in the clear --------------------
# A tar first on PATH kills the drill (its parent) when its first argument
# asks it to list (-t...) or to extract (-x...), as a timeout, MemoryMax or a reboot would, at the
# moment the most is unpacked.
real_tar=$(command -v tar)
mkdir -p "$WORK/killbin"
cat >"$WORK/killbin/tar" <<KILL
#!/bin/sh
case "\$1" in
-"\$KILL_AT"*) kill -KILL "\$PPID"; exit 1 ;;
esac
exec "$real_tar" "\$@"
KILL
chmod +x "$WORK/killbin/tar"
killed_drill() { # killed_drill <t|x>: a missions-only drill, its tar told to kill it
    (
        PATH=$WORK/killbin:$PATH
        KILL_AT=$1
        export PATH KILL_AT
        exec "$SPAWN_BIN" backup restore-drill --into "$WORK/drills" --only missions
    )
}
marker='nothing needs a person'
grep -rqF "$marker" "$archive" || harness "the archive's transcripts do not hold the marker text"
for at in t x; do
    before=$(backup_records)
    rm -rf "$WORK/drills"
    mkdir -p "$WORK/drills"
    capture killed_drill "$at"
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
    [ "$status" -ne 0 ] || fail "(6) the drill whose tar kills it at -$at exited 0"
    left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
    [ -n "$left" ] || harness "the drill killed at -$at left no directory (it was killed before it made one)"
    jsonl=$(find "$left" -name '*.jsonl' | head -n 3)
    [ -z "$jsonl" ] || fail "(6) the drill killed at -$at left transcripts: $jsonl"
    clear=$(find "$left" -name bundle.raw -o -name bundle.tar | head -n 3)
    [ -z "$clear" ] || fail "(6) the drill killed at -$at left the bundle decrypted: $clear"
    plain=$(grep -rlF "$marker" "$left" | head -n 3)
    [ -z "$plain" ] || fail "(6) the drill killed at -$at left a transcript's text in the clear: $plain"
    [ "$(backup_records)" = "$before" ] || fail "(6) the drill killed at -$at recorded a drill"
    chmod -R u+rwX "$WORK/drills" && rm -rf "$WORK/drills"
done
note "(6) checked: a missions-only drill killed at its listing or its extraction leaves no transcript in the clear"

# --- (7) a bundle whose decrypted stream is not its record's sha256 -----------------
# The stored object's bytes are replaced by another ciphertext under the same
# passphrase (a small tar holding a manifest), its metadata left as it was:
# the object's sha256 header still matches the record, so only the
# decrypted stream's sha256 can tell, and nothing may be extracted first.
obj=$(object "$bkey")
cp "$obj" "$WORK/object.keep"
mkdir -p "$WORK/fake/repos"
printf '{"kind":"full"}\n' >"$WORK/fake/manifest.json"
printf 'not a bundle\n' >"$WORK/fake/repos/x.bundle"
"$real_tar" -C "$WORK/fake" -cf "$WORK/fake.tar" ./manifest.json ./repos/x.bundle
gpg --batch --yes --quiet --pinentry-mode loopback --passphrase-file "$WORK/backup.key" \
    --symmetric --cipher-algo AES256 --output "$obj" "$WORK/fake.tar" ||
    harness "cannot write the replaced object"
drill_only "$WORK/drill5.log" --only missions
[ "$status" -eq 1 ] || fail "(7) the drill over a replaced object exited $status, not 1: $(tail -n 3 "$WORK/drill5.log" | tr '\n' ' ')"
rec=$(newest backup.drilled.missions)
[ "$(field "$rec" '.ok')" = false ] && field "$rec" '.reason' | grep -qF "decrypts to sha256" ||
    fail "(7) the missions record over a replaced object: $(printf '%s' "$rec" | cut -d'|' -f2- | head -c 400)"
rm -rf "$WORK/drills"
drill_only "$WORK/drill6.log" --keep --only missions
[ "$status" -eq 1 ] || fail "(7) the kept drill over a replaced object exited $status, not 1"
kept=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d | head -n 1)
[ -n "$kept" ] || harness "--keep left no drill directory under $WORK/drills"
extracted=$(find "$kept" -path '*/unpacked/*' -type f | head -n 3)
[ -z "$extracted" ] || fail "(7) the drill extracted from a stream that is not the record's sha256: $extracted"
chmod -R u+rwX "$WORK/drills" && rm -rf "$WORK/drills"
cp "$WORK/object.keep" "$obj"
[ "$(count_records backup.drilled.transcripts)" = 0 ] || fail "(7) a missions-only drill recorded the transcripts"
note "(7) checked: a bundle whose decrypted stream is not its record's sha256 fails the missions drill, and nothing is extracted from it"

# --- (8) no secret ------------------------------------------------------------------
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(8) a secret (the passphrase or the R2 secret key) shows in $leak"
note "(8) checked: no secret in a record or the output"

echo "186: the mission repositories' restore drill runs on its own, unpacks no transcript, and records its resource alone"
exit 0
