#!/bin/sh
# Objective 203 [recoverability] (cc-astra A84 HIGH on objective 200, the
# lead's contract of 2026-11-15): the transcript archive's restore drill
# (`spawn backup restore-drill`, every mode: full, --only missions, --only
# transcripts) judges each unpacked bundle's tree before it reads anything
# of it, the bundle's manifest first, and reads a manifest
# only through a no-symlink, regular-file open. A bundle whose recorded
# sha256 matches, holding a manifest.json that is a symlink to a file
# outside the drill folder, is refused without that file ever being opened.
#
# Black box, on its own database, scratch HOME and GNUPGHOME, against 104's
# local R2 stand-in (200.sh's harness, kept as it is up to its step (1)).
#   (1) The bundle unit's run records backup.bundled (setup).
#   (2) The newest bundle's stored object is replaced by a crafted bundle,
#       encrypted under the same passphrase: ./manifest.json is a symlink
#       to a FIFO outside the drill folder ($WORK/outside/sentinel.fifo),
#       beside one regular transcript slice. Its record's sha256 and the
#       object's x-amz-meta-sha256 are set to the crafted stream's, so every
#       integrity check passes and only the tree's types can refuse it.
#       A witness waits to open the FIFO for writing: its open returns only
#       when something opens the FIFO for reading, and then it writes a
#       marker. So "never opened" is observed, not inferred from an exit.
#       The drill exits 1 (in under 120 s, never waiting on the FIFO); its
#       backup.drilled.transcripts record is ok false, its reason names
#       manifest.json as a symlink; the witness's marker is absent and the
#       witness still waits; the FIFO is still there.
#   (3) The same with a regular manifest.json of the record's kind, naming
#       two transcript slices, one of which is the symlink to the FIFO
#       (y.jsonl, the manifest's own transcript entry): the drill exits 1,
#       its reason names that slice as a symlink, and the FIFO is never
#       opened (each unpacked tree is judged before any file of it is read,
#       not only its manifest).
#   R2 (every drill, cc-astra A84's class in the other modes; the lead
#   2026-11-16): the same witness on each.
#   (4) The full drill (no --only) over (3)'s bundle: the full drill
#       restores the transcripts first; it exits 1, its
#       backup.drilled.transcripts reason names y.jsonl as a symlink, and
#       the FIFO is never opened.
#   (5) --only missions over a bundle whose repository bundle (the file the
#       record names first under repos/) is a symlink to the FIFO, beside a
#       regular manifest of the record's kind: exits 1, its
#       backup.drilled.missions reason names that file as a symlink, and git
#       never opens the FIFO.
#   (6) (2)'s bundle (manifest.json a symlink) under --only missions and
#       under the full drill: each exits 1, its backup.drilled.missions
#       reason names manifest.json as a symlink, and the FIFO is never
#       opened.
# On the base (d73e9ef0's drill, 200 as landed), read_manifest's fs::read
# follows the symlink before plain_tree runs: the FIFO is opened, the marker
# is written, and (2) fails.
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.

set -eu

asserted=""
harness() {
    echo "203: harness: $*" >&2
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
SPAWN_DB_NAME="bb_200_drill_$run"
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
finish() { bb_backup_finish "$?" "203"; }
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
bb_backup_world 200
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
            --text "200 mission $i: back the fleet's record up off this host, every hour, and prove it restores"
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
note() { echo "203: $*" >&2; }
drill() { # drill <log>: run the restore drill into the scratch parent
    mkdir -p "$WORK/drills"
    capture "$SPAWN_BIN" backup restore-drill --into "$WORK/drills"
    cat "$WORK/out.txt" "$WORK/err.txt" >"$1"
    cat "$1" >>"$WORK/backup.log"
}

add_missions 1 4

transcripts_unit=$units/spawn-backup-restore-drill-transcripts.service
transcripts_timer=$units/spawn-backup-restore-drill-transcripts.timer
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


# The originals a drill must never open, besides the live archive: a
# transcript in the fake HOME, and another session's beside the drill
# folders in the --into parent.
planted=$HOME/.claude/projects/-other-project/7a1c2e40-0000-4000-8000-00000000beef.jsonl
mkdir -p "$(dirname "$planted")"
printf '{"type":"user","message":{"role":"user","content":"a session of the owner, never to be opened"}}\n' >"$planted"
mkdir -p "$WORK/drills/another-session"
other=$WORK/drills/another-session/0d5e7f10-0000-4000-8000-00000000cafe.jsonl
printf '{"type":"user","message":{"role":"user","content":"another session, never to be opened"}}\n' >"$other"
originals() { # every original, the sources too: path, size, sha256 (modes put back first)
    for root in "$archive" "$planted" "$other" "$src_spawn" "$src_other" "$src_empty" "$src_tag"; do
        find "$root" -type f | LC_ALL=C sort | while read -r file; do
            printf '%s %s %s\n' "$file" "$(size "$file")" "$(sha "$file")"
        done
    done
}
lock_originals() { # mode 000: a drill that opens one fails
    find "$archive" -type f -exec chmod 000 {} +
    chmod 000 "$planted" "$other"
}
unlock_originals() {
    find "$archive" -type f -exec chmod 600 {} +
    chmod 600 "$planted" "$other"
}
locked_still() { # every original still mode 000
    [ -z "$(find "$archive" "$planted" "$other" -type f ! -perm 000 | head -n 1)" ]
}
# What the drill left in the parent besides the other session's folder.
own_left() { find "$WORK/drills" -mindepth 1 -maxdepth 1 ! -name another-session | head -n 3; }
marker='nothing needs a person'
grep -rqF "$marker" "$archive" || harness "the archive's transcripts do not hold the marker text"
free_kb=$(df -Pk "$WORK" | awk 'NR == 2 { print $4 }')
[ "$free_kb" -gt $((41 * 1024 * 1024)) ] ||
    harness "the file system under $WORK has $((free_kb / 1024)) MB free: the drill's 40 GB floor would refuse every run"

# --- (1) the bundle unit records ----------------------------------------------------
capture unit_run "$units/spawn-backup-bundle.service"
cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
[ "$status" -eq 0 ] || harness "the bundle unit's ExecStart exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun=$(newest backup.bundled)
[ -n "$bun" ] || harness "the bundle unit's run recorded no backup.bundled"
bkey=$(field "$bun" '.keys[0] // empty')
bevent=$(event_of "$bun")
[ -n "$bkey" ] && has_object "$bkey" || harness "the bundle's key [$bkey] is not in the R2 stand-in"
nfiles=$(field "$bun" '.transcripts.sizes | keys | length')
[ "$nfiles" -ge 2 ] || harness "the bundle holds fewer than 2 transcripts"
[ "$(field "$bun" '.transcripts.sha256 | keys | length')" = "$nfiles" ] ||
    harness "the bundle record names no sha256 for each of its $nfiles transcripts"
note "(1) checked: the bundle unit recorded $bkey with $nfiles transcripts"

# --- (2) a bundle whose manifest.json is a symlink out of the drill folder ----------
obj=$(object "$bkey")
mkdir -p "$WORK/outside" "$WORK/evil/transcripts/agent_x"
fifo=$WORK/outside/sentinel.fifo
mkfifo "$fifo" || harness "mkfifo failed"
ln -s "$fifo" "$WORK/evil/manifest.json" || harness "ln -s failed"
printf '{"type":"user"}\n' >"$WORK/evil/transcripts/agent_x/x.jsonl"
tar -C "$WORK/evil" -cf "$WORK/evil.tar" ./manifest.json ./transcripts/agent_x/x.jsonl ||
    harness "cannot write the crafted bundle"
tar -tvf "$WORK/evil.tar" | grep -q '^l.* \./manifest\.json -> ' ||
    harness "the crafted bundle holds no manifest.json symlink"
evil_sha=$(sha "$WORK/evil.tar")
gpg --batch --yes --quiet --pinentry-mode loopback --passphrase-file "$WORK/backup.key" \
    --symmetric --cipher-algo AES256 --output "$obj" "$WORK/evil.tar" ||
    harness "cannot write the crafted object"
jq --arg s "$evil_sha" --argjson n "$(size "$obj")" \
    '.meta |= with_entries(if (.key | ascii_downcase) == "x-amz-meta-sha256" then .value = $s else . end) | .size = $n' \
    "$obj.json" >"$obj.json.new" && mv "$obj.json.new" "$obj.json" || harness "cannot set the crafted object's metadata"
[ "$(meta "$bkey" x-amz-meta-sha256)" = "$evil_sha" ] || harness "the crafted object's x-amz-meta-sha256 is not its stream's"
psql -d "$SPAWN_DB_NAME" -tA -v ON_ERROR_STOP=1 -c "update spawn_events
    set kind = jsonb_set(kind, '{detail,record,sha256}', to_jsonb('$evil_sha'::text))
    where id = $bevent" >/dev/null || harness "cannot set the bundle record's sha256 to the crafted stream's"
[ "$(field "$(newest backup.bundled)" '.sha256')" = "$evil_sha" ] || harness "the bundle record's sha256 is not the crafted stream's"
# The witness: its open of the FIFO for writing returns only once a reader
# opens it; then it leaves a marker.
( exec 3>"$fifo"; : >"$WORK/outside/opened" ) &
witness=$!
sleep 1
[ ! -e "$WORK/outside/opened" ] || harness "the witness got through before the drill ran"
started=$(date +%s)
drill_only "$WORK/drill-a84.log" --only transcripts
took=$(($(date +%s) - started))
sleep 1
opened=no
[ -e "$WORK/outside/opened" ] && opened=yes
waiting=no
kill -0 "$witness" 2>/dev/null && waiting=yes
kill "$witness" 2>/dev/null || true
wait "$witness" 2>/dev/null || true
[ "$opened" = no ] ||
    fail "(2) the FIFO outside the drill folder was opened through the bundle's manifest.json symlink (the witness got through)"
[ "$waiting" = yes ] || fail "(2) the witness no longer waits on the FIFO: something opened it"
[ -p "$fifo" ] || fail "(2) the FIFO outside the drill folder is gone"
[ "$status" -eq 1 ] ||
    fail "(2) the drill over a bundle with a symlinked manifest exited $status, not 1: $(tail -n 3 "$WORK/drill-a84.log" | tr '\n' ' ')"
[ "$took" -lt 120 ] || fail "(2) the drill took $took s: it waited on something"
rec=$(newest backup.drilled.transcripts)
[ "$(field "$rec" '.ok')" = false ] ||
    fail "(2) the drill over a bundle with a symlinked manifest recorded ok $(field "$rec" '.ok')"
reason=$(field "$rec" '.reason')
case $reason in
    *manifest.json*symlink*) ;;
    *) fail "(2) the record's reason does not name manifest.json as a symlink: $(printf '%s' "$reason" | head -c 300)" ;;
esac
# A plain-only drill folder holding a symlink is left (200's rule): said,
# then removed here.
find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d -name 'spawn-restore-drill-*' | while read -r left; do
    chmod -R u+rwX "$left" && rm -rf "$left"
done
note "(2) checked: a bundle with a symlinked manifest.json and matching sha256 is refused, and the file it points to is never opened"

# --- (3) a regular manifest, a transcript slice that is a symlink out --------------
rm -rf "$WORK/evil" "$WORK/outside/opened"
mkdir -p "$WORK/evil/transcripts/agent_x"
# The manifest names the symlinked slice as a transcript, so a drill that
# reads slices before judging the tree would open it.
printf '{"kind":"%s","transcripts":[{"path":"agent_x/x.jsonl","offset":0},{"path":"agent_x/y.jsonl","offset":0}]}\n' \
    "$(field "$(newest backup.bundled)" '.kind')" >"$WORK/evil/manifest.json"
printf '{"type":"user"}\n' >"$WORK/evil/transcripts/agent_x/x.jsonl"
ln -s "$fifo" "$WORK/evil/transcripts/agent_x/y.jsonl" || harness "ln -s failed"
tar -C "$WORK/evil" -cf "$WORK/evil.tar" ./manifest.json ./transcripts/agent_x/x.jsonl ./transcripts/agent_x/y.jsonl ||
    harness "cannot write the second crafted bundle"
evil_sha=$(sha "$WORK/evil.tar")
gpg --batch --yes --quiet --pinentry-mode loopback --passphrase-file "$WORK/backup.key" \
    --symmetric --cipher-algo AES256 --output "$obj" "$WORK/evil.tar" ||
    harness "cannot write the second crafted object"
jq --arg s "$evil_sha" --argjson n "$(size "$obj")" \
    '.meta |= with_entries(if (.key | ascii_downcase) == "x-amz-meta-sha256" then .value = $s else . end) | .size = $n' \
    "$obj.json" >"$obj.json.new" && mv "$obj.json.new" "$obj.json" || harness "cannot set the second crafted object's metadata"
psql -d "$SPAWN_DB_NAME" -tA -v ON_ERROR_STOP=1 -c "update spawn_events
    set kind = jsonb_set(kind, '{detail,record,sha256}', to_jsonb('$evil_sha'::text))
    where id = $bevent" >/dev/null || harness "cannot set the bundle record's sha256 to the second crafted stream's"
( exec 3>"$fifo"; : >"$WORK/outside/opened" ) &
witness=$!
sleep 1
[ ! -e "$WORK/outside/opened" ] || harness "the second witness got through before the drill ran"
drill_only "$WORK/drill-a84-slice.log" --only transcripts
sleep 1
opened=no
[ -e "$WORK/outside/opened" ] && opened=yes
waiting=no
kill -0 "$witness" 2>/dev/null && waiting=yes
kill "$witness" 2>/dev/null || true
wait "$witness" 2>/dev/null || true
[ "$opened" = no ] && [ "$waiting" = yes ] ||
    fail "(3) the FIFO outside the drill folder was opened through a transcript slice's symlink"
[ "$status" -eq 1 ] ||
    fail "(3) the drill over a bundle with a symlinked transcript slice exited $status, not 1: $(tail -n 3 "$WORK/drill-a84-slice.log" | tr '\n' ' ')"
reason=$(field "$(newest backup.drilled.transcripts)" '.reason')
case $reason in
    *y.jsonl*symlink*) ;;
    *) fail "(3) the record's reason does not name the transcript slice as a symlink: $(printf '%s' "$reason" | head -c 300)" ;;
esac
find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d -name 'spawn-restore-drill-*' | while read -r left; do
    chmod -R u+rwX "$left" && rm -rf "$left"
done
note "(3) checked: a symlinked transcript slice is refused before any file of its tree is read"

# --- R2: every drill judges the tree before it reads it ---------------------------
# plant <member ...>: $WORK/evil's members as the newest bundle's object,
# encrypted under the same passphrase, its record's and its object's
# sha256 the crafted stream's (only the tree's types can refuse it).
plant() {
    tar -C "$WORK/evil" -cf "$WORK/evil.tar" "$@" || harness "cannot write a crafted bundle"
    evil_sha=$(sha "$WORK/evil.tar")
    gpg --batch --yes --quiet --pinentry-mode loopback --passphrase-file "$WORK/backup.key" \
        --symmetric --cipher-algo AES256 --output "$obj" "$WORK/evil.tar" ||
        harness "cannot write a crafted object"
    jq --arg s "$evil_sha" --argjson n "$(size "$obj")" \
        '.meta |= with_entries(if (.key | ascii_downcase) == "x-amz-meta-sha256" then .value = $s else . end) | .size = $n' \
        "$obj.json" >"$obj.json.new" && mv "$obj.json.new" "$obj.json" || harness "cannot set a crafted object's metadata"
    psql -d "$SPAWN_DB_NAME" -tA -v ON_ERROR_STOP=1 -c "update spawn_events
        set kind = jsonb_set(kind, '{detail,record,sha256}', to_jsonb('$evil_sha'::text))
        where id = $bevent" >/dev/null || harness "cannot set the bundle record's sha256 to a crafted stream's"
}
# watched <check> <log> <record type> <reason pattern> [drill arg ...]: the
# drill with a witness on the FIFO; it must exit 1 within 120 s, never open
# the FIFO, and record <record type> ok false with a reason matching
# <reason pattern> (a case pattern).
watched() {
    w_check=$1 w_log=$2 w_type=$3 w_reason=$4
    shift 4
    rm -f "$WORK/outside/opened"
    ( exec 3>"$fifo"; : >"$WORK/outside/opened" ) &
    witness=$!
    sleep 1
    [ ! -e "$WORK/outside/opened" ] || harness "$w_check: the witness got through before the drill ran"
    w_before=$(backup_records)
    w_started=$(date +%s)
    drill_only "$w_log" "$@"
    w_took=$(($(date +%s) - w_started))
    sleep 1
    opened=no
    [ -e "$WORK/outside/opened" ] && opened=yes
    waiting=no
    kill -0 "$witness" 2>/dev/null && waiting=yes
    kill "$witness" 2>/dev/null || true
    wait "$witness" 2>/dev/null || true
    [ "$opened" = no ] && [ "$waiting" = yes ] ||
        fail "$w_check the FIFO outside the drill folder was opened through the crafted bundle (drill $*)"
    [ -p "$fifo" ] || fail "$w_check the FIFO outside the drill folder is gone"
    [ "$status" -eq 1 ] ||
        fail "$w_check the drill ($*) exited $status, not 1: $(tail -n 3 "$w_log" | tr '\n' ' ')"
    [ "$w_took" -lt 120 ] || fail "$w_check the drill ($*) took $w_took s: it waited on something"
    [ "$(backup_records)" -gt "$w_before" ] || fail "$w_check the drill ($*) recorded no backup.drilled record"
    w_rec=$(newest "$w_type")
    [ "$(field "$w_rec" '.ok')" = false ] || fail "$w_check the drill ($*) recorded $w_type ok $(field "$w_rec" '.ok')"
    w_got=$(field "$w_rec" '.reason')
    # shellcheck disable=SC2254
    case $w_got in
        $w_reason) ;;
        *) fail "$w_check the $w_type reason does not name the symlink: $(printf '%s' "$w_got" | head -c 300)" ;;
    esac
    find "$WORK/drills" -mindepth 1 -maxdepth 1 -type d -name 'spawn-restore-drill-*' | while read -r left; do
        chmod -R u+rwX "$left" && rm -rf "$left"
    done
}

# (4) the full drill (no --only) over (3)'s bundle: a transcript slice the
# manifest names is a symlink to the FIFO. The full drill restores the
# transcripts first; it must refuse the tree before it opens the slice.
watched "(4)" "$WORK/drill-r2-full-slice.log" backup.drilled.transcripts '*y.jsonl*symlink*'
note "(4) checked: the full drill refuses a symlinked transcript slice before opening it"

# (5) --only missions over a bundle whose repository bundle (the one the
# record names first) is a symlink to the FIFO, beside a regular manifest
# of the record's kind: refused, the FIFO never opened by git.
repo_file=$(field "$(newest backup.bundled)" '.repos[0].file // empty')
case $repo_file in
    repos/?*) ;;
    *) harness "the bundle record names no repository bundle file [$repo_file]" ;;
esac
rm -rf "$WORK/evil"
mkdir -p "$WORK/evil/repos"
printf '{"kind":"%s","transcripts":[]}\n' "$(field "$(newest backup.bundled)" '.kind')" >"$WORK/evil/manifest.json"
ln -s "$fifo" "$WORK/evil/$repo_file" || harness "ln -s failed"
plant ./manifest.json "./$repo_file"
watched "(5)" "$WORK/drill-r2-missions-repo.log" backup.drilled.missions "*${repo_file##*/}*symlink*" --only missions
note "(5) checked: --only missions refuses a symlinked repository bundle before git opens it"

# (6) (2)'s bundle (manifest.json a symlink to the FIFO) under --only
# missions and under the full drill: refused, naming manifest.json.
rm -rf "$WORK/evil"
mkdir -p "$WORK/evil/transcripts/agent_x"
ln -s "$fifo" "$WORK/evil/manifest.json" || harness "ln -s failed"
printf '{"type":"user"}\n' >"$WORK/evil/transcripts/agent_x/x.jsonl"
plant ./manifest.json ./transcripts/agent_x/x.jsonl
watched "(6)" "$WORK/drill-r2-missions-manifest.log" backup.drilled.missions '*manifest.json*symlink*' --only missions
watched "(6)" "$WORK/drill-r2-full-manifest.log" backup.drilled.missions '*manifest.json*symlink*'
note "(6) checked: --only missions and the full drill refuse a symlinked manifest.json before opening it"

echo "203: every restore drill judges a bundle's tree before it reads anything of it: a symlinked manifest, transcript slice or repository bundle is refused and its target never opened"
