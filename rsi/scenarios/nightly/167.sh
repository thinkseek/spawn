#!/bin/sh
# Objective 167 [recoverability]: two bundles in one second never collide.
# A bundle's object name used to have one-second resolution
# (spawn-bundle-YYYYMMDD-HHMMSS), so a second `spawn backup bundle` in the
# same second as the one before named the same object. The bucket's lock
# refuses that PUT (409 ObjectLockedByBucketPolicy), and the bundle exited 1.
#
# Black box, on its own database, scratch HOME and GNUPGHOME, against 104's
# local R2 stand-in (it answers 409 to a second PUT of a name under
# bundles/, as R2's lock rules do). Bundles are made back to back, at most
# 40, until two of them have fallen in one UTC second twice (their keys'
# YYYYMMDD-HHMMSS):
#   (1) Every bundle exits 0, and the stand-in refused no PUT (no 409).
#   (2) Each bundle's record names one key, every key is another, and each
#       is an object in the bucket.
#   (3) The keys sort, by byte, in the order the bundles ran (their records'
#       order): a name stays chronological for whoever sorts names.
#   (4) A restore drill over the chain (the full bundle and every increment,
#       each read by its key) passes.
# If no two bundles fall in one second in 40 runs, the scenario proves
# nothing on this host: a harness failure (2).
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.

set -eu

asserted=""
harness() {
    echo "167: harness: $*" >&2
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
SPAWN_DB_NAME="bb_167_names_$run"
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
finish() { bb_backup_finish "$?" "167"; }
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
bb_backup_world 167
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
            --text "167 mission $i: back the fleet's record up off this host, every hour, and prove it restores"
        [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
        i=$((i + 1))
    done
}


note() { echo "167: $*" >&2; }

add_missions 1 2
: >"$WORK/keys.txt"
runs=0
same=0
last_second=""
while [ "$runs" -lt 40 ] && [ "$same" -lt 2 ]; do
    runs=$((runs + 1))
    lines=$(log_lines)
    backup bundle
    if [ "$status" -ne 0 ]; then
        if requests_since "$lines" | grep -q '^PUT bundles/.* 409 '; then
            fail "(1) bundle $runs, ${took} ms long, exited $status: the bucket refused its name, a name an earlier bundle had ($(requests_since "$lines" | grep '^PUT bundles/.* 409 ' | head -n 1))"
        fi
        harness "bundle $runs exited $status: $(err | tail -n 2 | tr '\n' ' ')"
    fi
    if requests_since "$lines" | grep -q ' 409 '; then
        fail "(1) bundle $runs exited 0, but the stand-in refused a PUT: $(requests_since "$lines" | grep ' 409 ' | head -n 1)"
    fi
    rec=$(newest backup.bundled)
    [ -n "$rec" ] || fail "(2) bundle $runs recorded no backup.bundled"
    [ "$(field "$rec" '.keys | length')" = 1 ] ||
        fail "(2) bundle $runs's record names $(field "$rec" '.keys | length') keys (skipped: $(field "$rec" '.skipped' | tr -d ' \n')): one"
    key=$(field "$rec" '.keys[0]')
    has_object "$key" || fail "(2) bundle $runs's key $key is no object in the bucket"
    if grep -qxF -- "$key" "$WORK/keys.txt"; then
        fail "(2) bundle $runs's key $key is an earlier bundle's"
    fi
    printf '%s\n' "$key" >>"$WORK/keys.txt"
    second=$(printf '%s' "$key" | grep -o '[0-9]\{8\}-[0-9]\{6\}' | head -n 1)
    [ -n "$second" ] || fail "(2) bundle $runs's key $key holds no YYYYMMDD-HHMMSS stamp"
    if [ "$second" = "$last_second" ]; then
        same=$((same + 1))
        note "bundles $((runs - 1)) and $runs fell in one second ($second)"
    fi
    last_second=$second
done
[ "$same" -ge 1 ] ||
    harness "no two of $runs bundles fell in one second on this host: nothing proved"
note "$runs bundles, $same pair(s) in one second"

# (3) the keys sort as the bundles ran
records backup.bundled | while IFS= read -r line; do field "$line" '.keys[0]'; done >"$WORK/recorded.txt"
cmp -s "$WORK/recorded.txt" "$WORK/keys.txt" ||
    harness "the records' keys are not the keys seen run by run"
LC_ALL=C sort "$WORK/keys.txt" >"$WORK/sorted.txt"
cmp -s "$WORK/keys.txt" "$WORK/sorted.txt" ||
    fail "(3) the keys do not sort as the bundles ran: $(diff "$WORK/keys.txt" "$WORK/sorted.txt" | grep '^[<>]' | head -n 4 | tr '\n' ' ')"

# (4) a drill reads the chain by its keys
mkdir "$WORK/drills"
capture "$SPAWN_BIN" backup restore-drill --into "$WORK/drills"
cat "$WORK/out.txt" "$WORK/err.txt" >"$WORK/drill.log"
[ "$status" -eq 0 ] ||
    fail "(4) the restore drill over the chain exited $status: $(tail -n 4 "$WORK/drill.log" | tr '\n' ' ')"
for key in $(cat "$WORK/keys.txt"); do
    grep -q "^GET $key 200" "$R2/requests.log" ||
        fail "(4) the drill never read $key"
done

leaked=$(secrets_leaked)
[ -z "$leaked" ] || fail "a secret shows in $leaked"

echo "167: $runs bundles, $same pair(s) in one second, every name another, sorted as they ran, the chain drilled"
