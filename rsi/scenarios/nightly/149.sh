#!/bin/sh
# Objective 149 [recoverability], the transcript and mission restore drill
# runs daily and judges the backup against its record:
# `spawn backup bundle` records each transcript's sha256 as bundled
# (`transcripts.sha256`), `spawn backup restore-drill` checks every restored
# transcript against it, and deploy/systemd/spawn-backup-restore-drill.service
# runs the drill with the bundle unit's environment, so its records reach the
# store the bundle's records are in.
#
# Black box, on its own database, scratch HOME and GNUPGHOME, against 104's
# local R2 stand-in. The bundle and the first drill run as their units run
# them: the unit file's ExecStart, with %h the scratch HOME, in an
# environment of the unit's EnvironmentFile and Environment lines only
# (spawn.env in the scratch HOME names the database, R2 and the key); the
# drill's ExecStart is given `--into <scratch>`, so nothing goes to /data/tmp.
#   (1) The bundle unit's run records backup.bundled with transcripts.sha256:
#       for every file its sizes name, the sha256 of the live file's first
#       size bytes.
#   (2) The drill unit's run, in the same environment, passes (exit 0), says
#       "<n> of <n> files as the newest record's sha256", records
#       backup.drilled.transcripts and backup.drilled.missions ok in the same
#       store, naming the bundle unit's record, leaves no scratch directory,
#       and changes nothing live (the archive and every source, by path, size
#       and sha256).
#   (3) Live moves on, append-only (a transcript grows, a commit is pushed):
#       the drill still passes; the grown file is information, not a failure.
#   (4) A live transcript changed inside the backed-up range (same size, one
#       byte other): the drill fails (exit 1), transcripts ok false with a
#       mismatch, missions ok true.
#   (5) A newest bundle record made before 149 (the same record without
#       transcripts.sha256, inserted as the store writes control records):
#       with live put back, the drill passes, says the record names no
#       per-file sha256 and the files are judged against live only.
#   (6) A newest record naming, for one file, the sha256 of other bytes
#       (backup and live agree): the drill fails (exit 1), transcripts ok
#       false with that one mismatch, named; missions ok true.
#   (7) No secret (the backup passphrase, the R2 secret key) is in any record
#       or output.
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.

set -eu

asserted=""
harness() {
    echo "149: harness: $*" >&2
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
SPAWN_DB_NAME="bb_149_drill_$run"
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
finish() { bb_backup_finish "$?" "149"; }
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
bb_backup_world 149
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
            --text "149 mission $i: back the fleet's record up off this host, every hour, and prove it restores"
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
# Every file of the live archive and the sources: path, size, sha256.
snapshot() {
    for root in "$archive" "$src_spawn" "$src_other" "$src_empty" "$src_tag"; do
        find "$root" -type f | LC_ALL=C sort | while read -r file; do
            printf '%s %s %s\n' "$file" "$(size "$file")" "$(sha "$file")"
        done
    done
}
note() { echo "149: $*" >&2; }
drill() { # drill <log>: run the restore drill into the scratch parent
    mkdir -p "$WORK/drills"
    capture "$SPAWN_BIN" backup restore-drill --into "$WORK/drills"
    cat "$WORK/out.txt" "$WORK/err.txt" >"$1"
    cat "$1" >>"$WORK/backup.log"
}

add_missions 1 4

# --- (1) the bundle unit records each transcript's sha256 --------------------------
capture unit_run "$units/spawn-backup-bundle.service"
cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || harness "the bundle unit's ExecStart exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun=$(newest backup.bundled)
[ -n "$bun" ] || harness "the bundle unit's run recorded no backup.bundled"
bkey=$(field "$bun" '.keys[0] // empty')
bevent=$(event_of "$bun")
[ -n "$bkey" ] && has_object "$bkey" || harness "the bundle's key [$bkey] is not in the R2 stand-in"
files=$(field "$bun" '.transcripts.sizes | keys | length')
[ "$files" -ge 2 ] || harness "the bundle record names $files transcript(s)"
for path in $(field "$bun" '.transcripts.sizes | keys[]'); do
    bytes=$(field "$bun" ".transcripts.sizes[\"$path\"]")
    want=$(head -c "$bytes" "$archive/$path" | sha256sum | cut -d' ' -f1)
    got=$(field "$bun" ".transcripts.sha256[\"$path\"] // \"none\"")
    [ "$got" = "$want" ] || fail "(1) the bundle record's sha256 of $path: expected $want (its first $bytes bytes), got $got"
done
note "(1) checked: the bundle record names each transcript's sha256 ($files files)"

# --- (2) the drill unit, in the same environment, passes and records -----------------
[ -f "$units/spawn-backup-restore-drill.service" ] ||
    fail "(2) the checkout has no deploy/systemd/spawn-backup-restore-drill.service"
mkdir -p "$WORK/drills"
snapshot >"$WORK/live-before.txt"
capture unit_run "$units/spawn-backup-restore-drill.service" --into "$WORK/drills"
case $status in 3) fail "(2) the drill unit names no ExecStart or EnvironmentFile" ;; esac
cat "$WORK/out.txt" "$WORK/err.txt" >"$WORK/drill1.log"
cat "$WORK/drill1.log" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || fail "(2) the drill unit's run exited $status: $(tail -n 4 "$WORK/drill1.log" | tr '\n' ' ')"
grep -qxF "restore-drill: transcripts: $files of $files files as the newest record's sha256" "$WORK/drill1.log" ||
    fail "(2) the drill does not say all $files files are as the record's sha256: $(grep '^restore-drill: transcripts' "$WORK/drill1.log" | tr '\n' ' ' | head -c 400)"
for kind in backup.drilled.transcripts backup.drilled.missions; do
    [ "$(count_records "$kind")" = 1 ] || fail "(2) the drill unit's run left $(count_records "$kind") $kind record(s) in the bundle's store, not 1"
    rec=$(newest "$kind")
    got=$(printf '%s' "$rec" | cut -d'|' -f2- | jq -c '{ok, reason, bundle, bundle_event_id, mismatches}')
    want="{\"ok\":true,\"reason\":\"\",\"bundle\":\"$bkey\",\"bundle_event_id\":$bevent,\"mismatches\":0}"
    [ "$got" = "$want" ] || fail "(2) $kind: expected $want, got $got"
done
left=$(find "$WORK/drills" -mindepth 1 -maxdepth 1 | head -n 3)
[ -z "$left" ] || fail "(2) the drill left its scratch: $left"
snapshot >"$WORK/live-after.txt"
cmp -s "$WORK/live-before.txt" "$WORK/live-after.txt" ||
    fail "(2) the drill changed live: $(diff "$WORK/live-before.txt" "$WORK/live-after.txt" | head -n 4 | tr '\n' ' ')"
note "(2) checked: the drill unit's run passed against the record and recorded in the bundle's store"

# --- (3) live moves on, append-only ----------------------------------------------------
supervisor_file=$(find "$archive/agent_supervisor" -name '*.jsonl' | head -n 1)
worker_file=$(find "$archive/agent_worker_objective_7" -name '*.jsonl' | head -n 1)
printf '{"type":"assistant","uuid":"s-grown","message":{"role":"assistant","content":"grown since the bundle"}}\n' >>"$supervisor_file"
printf 'after the bundle\n' >"$WORK/seed/after.txt"
git -C "$WORK/seed" add -A
git -C "$WORK/seed" commit -qm "after the bundle"
git -C "$WORK/seed" push -q "$src_spawn" work:refs/heads/spawn/agent_worker_objective_7
drill "$WORK/drill2.log"
[ "$status" -eq 0 ] || fail "(3) the drill after live grew (append-only) exited $status: $(tail -n 4 "$WORK/drill2.log" | tr '\n' ' ')"
grep -q ' 1 grown since' "$WORK/drill2.log" ||
    fail "(3) the drill does not count the grown transcript: $(grep '^restore-drill: transcripts' "$WORK/drill2.log" | tr '\n' ' ' | head -c 400)"
[ "$(field "$(newest backup.drilled.transcripts)" '.ok')" = true ] || fail "(3) the transcripts' record is not ok after live grew"
note "(3) checked: a transcript grown since the bundle is information, not a failure"

# --- (4) a live transcript changed inside the backed-up range -----------------------
cp "$worker_file" "$WORK/worker.keep"
printf 'X' | dd of="$worker_file" bs=1 seek=5 conv=notrunc 2>/dev/null || harness "cannot change a byte of $worker_file"
[ "$(size "$worker_file")" = "$(size "$WORK/worker.keep")" ] || harness "the changed transcript's size moved"
drill "$WORK/drill3.log"
[ "$status" -eq 1 ] || fail "(4) the drill over a transcript changed inside its backed-up range exited $status, not 1: $(tail -n 4 "$WORK/drill3.log" | tr '\n' ' ')"
rec=$(newest backup.drilled.transcripts)
[ "$(field "$rec" '.ok')" = false ] && [ "$(field "$rec" '.mismatches')" -ge 1 ] ||
    fail "(4) the transcripts' record: $(printf '%s' "$rec" | cut -d'|' -f2-)"
[ "$(field "$(newest backup.drilled.missions)" '.ok')" = true ] || fail "(4) the missions' record is not ok"
cp "$WORK/worker.keep" "$worker_file"
note "(4) checked: a byte changed inside the backed-up range fails the transcripts"

# --- (5) a record bundled before 149 -------------------------------------------------
old=$(printf '%s' "$bun" | cut -d'|' -f2- | jq -c 'del(.transcripts.sha256)')
old_event=$(sql "begin;
    select pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms, commit_xid)
    values ('agent_control', 'session_control', null, 'control', null,
            jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record', '$old'::jsonb)),
            (select coalesce(max(session_seq), 0) + 1 from spawn_events where session_id = 'session_control'),
            (floor(extract(epoch from clock_timestamp()) * 1000))::bigint,
            pg_current_xact_id())
    returning id;
    commit;" | grep -E '^[0-9]+$' | head -n 1)
case "$old_event" in '' | *[!0-9]*) harness "the record without sha256 was not inserted: [$old_event]" ;; esac
drill "$WORK/drill4.log"
[ "$status" -eq 0 ] || fail "(5) the drill over a record without per-file sha256 exited $status: $(tail -n 4 "$WORK/drill4.log" | tr '\n' ' ')"
grep -q 'names no per-file sha256' "$WORK/drill4.log" ||
    fail "(5) the drill does not say the record names no per-file sha256: $(grep '^restore-drill: transcripts' "$WORK/drill4.log" | tr '\n' ' ' | head -c 400)"
[ "$(field "$(newest backup.drilled.transcripts)" '.bundle_event_id')" = "$old_event" ] ||
    fail "(5) the drill did not judge the newest record ($old_event)"
note "(5) checked: a record without per-file sha256 is said and judged against live"

# --- (6) a record whose sha256 is not the restored bytes ------------------------------
# The newest record names, for one file, the sha256 of other bytes; the
# backup and live agree with each other, so only the record can say no.
insert_record() { # insert_record <record json>: as the store writes control records; prints the event id
    sql "begin;
    select pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms, commit_xid)
    values ('agent_control', 'session_control', null, 'control', null,
            jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record', '$1'::jsonb)),
            (select coalesce(max(session_seq), 0) + 1 from spawn_events where session_id = 'session_control'),
            (floor(extract(epoch from clock_timestamp()) * 1000))::bigint,
            pg_current_xact_id())
    returning id;
    commit;" | grep -E '^[0-9]+$' | head -n 1
}
one=$(field "$bun" '.transcripts.sizes | keys[0]')
other_sha=$(printf 'not these bytes\n' | sha256sum | cut -d' ' -f1)
wrong=$(printf '%s' "$bun" | cut -d'|' -f2- | jq -c --arg path "$one" --arg sha "$other_sha" '.transcripts.sha256[$path] = $sha')
wrong_event=$(insert_record "$wrong")
case "$wrong_event" in '' | *[!0-9]*) harness "the record with another sha256 was not inserted: [$wrong_event]" ;; esac
drill "$WORK/drill5.log"
[ "$status" -eq 1 ] || fail "(6) the drill over a record naming another sha256 for $one exited $status, not 1: $(tail -n 4 "$WORK/drill5.log" | tr '\n' ' ')"
rec=$(newest backup.drilled.transcripts)
[ "$(field "$rec" '.bundle_event_id')" = "$wrong_event" ] && [ "$(field "$rec" '.ok')" = false ] &&
    [ "$(field "$rec" '.mismatches')" = 1 ] ||
    fail "(6) the transcripts' record over a record naming another sha256: $(printf '%s' "$rec" | cut -d'|' -f2-)"
grep -qF "transcripts/$one: the restored bytes are not the sha256 the newest record names" "$WORK/drill5.log" ||
    fail "(6) the drill does not name $one as not the record's sha256: $(grep 'mismatch' "$WORK/drill5.log" | head -n 2 | tr '\n' ' ')"
[ "$(field "$(newest backup.drilled.missions)" '.ok')" = true ] || fail "(6) the missions' record is not ok"
note "(6) checked: restored bytes that are not the record's sha256 fail, with live the same"

# --- (7) no secret ------------------------------------------------------------------
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(7) a secret (the passphrase or the R2 secret key) shows in $leak"
note "(7) checked: no secret in a record or the output"

echo "149: the restore drill runs as its unit, judges the backup against its record, and records in the bundle's store"
exit 0
