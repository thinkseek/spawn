#!/bin/sh
# Objective 116 [recoverability], two backup keys, part B2: `spawn store`
# opens the newest manifest with the key its object names
# (`x-amz-meta-spawn-seal`, none: k1). After a manifest of another key it
# puts every file whole under the sealing key and never names one of that
# manifest's segments again. Without the other key's file it refuses rather
# than start a fresh chain. Its record says `sealed_with`.
# (sync/design-backup-two-keys.md [R3], (6) N5; the lead's split of B,
# 11-13; after 114 (the header on every store PUT) and 115 (the record's
# field).)
#
# Black box against 104's local R2 stand-in ONLY: a second instance whose
# bucket is this scenario's own work bucket (bb116-work), under locktest/
# prefixes. The scenario reads neither r2-store.env nor r2.env, makes no
# call off the host, never names a real bucket and never names a keep
# bucket. Its own database, scratch HOME, GNUPGHOME and key directory
# (SPAWN_BACKUP_KEY_DIR); made-up keys, k1 under its old name at the start.
#   (1) Before the switch: `spawn store put` under two prefixes (A and B)
#       exits 0. Each record says "sealed_with": "k1".
#   (2) After the switch (backup.key renamed backup.key.k1, backup.key.k2
#       made, SPAWN_BACKUP_SEAL_KEY=k2), `spawn store plan` under A says
#       every file whole and all its bytes to send; a put under A exits 0. Its record
#       says sealed_with k2, every one of its files whole (whole = files,
#       unchanged 0, grown 0, segments_found 0), and its manifest's
#       generation is 2. No segment the k2 manifest names is a segment of A's
#       k1 manifest. Every object it wrote says k2. A second k2 put, nothing
#       changed, is as before two keys: unchanged 2, whole 0, segments_written
#       0, generation 3.
#   (3) With k1's file away, `spawn store get` (SPAWN_BACKUP_SEAL_KEY=k2)
#       restores a file of A's k2 manifest, byte for byte, and `spawn store
#       verify` exits 0.
#   (4) Still with k1's file away, a put under B (whose last manifest is
#       k1's) exits 2 and says "the last manifest is sealed with k1; its key
#       file <dir>/backup.key.k1 (or backup.key) is not on this host". It
#       writes no object.
#   (4b) With k1 back and SPAWN_BACKUP_SEAL_KEY=k2, B's newest manifest
#       (k1's) is read with k1: `spawn store get` restores a file of it byte
#       for byte, `spawn store verify` exits 0, `spawn store list` names it.
#   (5) With k1 back and B's manifest stripped of its header (as every store
#       object from before 114 is: no header means k1), a put under B with
#       SPAWN_BACKUP_SEAL_KEY=k2 exits 0: generation 2, every file whole,
#       record sealed_with k2.
#   (6) No key's passphrase and no R2 secret is in any output or record.
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.

set -eu

asserted=""
harness() {
    echo "116: harness: $*" >&2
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
SPAWN_DB_NAME="bb_116_store_$run"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL

# Configure this scenario's private PostgreSQL server.
bb_scenario_pg_url
db_password=${PGPASSWORD-}

database_made=""
r2_pid=""
r2s_pid=""
serve_pid=""
R2=$WORK/r2
GNUPGHOME=$WORK/gnupg
export GNUPGHOME
finish() { bb_backup_finish "$?" "116"; }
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

# Nothing of the owner's: no R2 or backup setting from outside, HOME and
# git's config in the scratch.
for name in SPAWN_R2_ENDPOINT SPAWN_R2_BUCKET SPAWN_R2_ACCESS_KEY_ID SPAWN_R2_SECRET_ACCESS_KEY \
    SPAWN_R2_ENV_FILE SPAWN_BACKUP_KEY_FILE SPAWN_BACKUP_KEY_DIR SPAWN_BACKUP_SEAL_KEY SPAWN_BACKUP_DRILL_DATABASE_URL SPAWN_BACKUP_R2_BUDGET_MB \
    SPAWN_BACKUP_R2_ALERT_MB SPAWN_BACKUP_R2_LIMIT_MB SPAWN_BACKUP_TRANSCRIPT_DAYS \
    SPAWN_BACKUP_PG_BIN SPAWN_BACKUP_DUMP_COMPRESS SPAWN_ENV_FILE SPAWN_BACKUP_DIR XDG_CONFIG_HOME \
    SPAWN_WORKSPACE_ROOT SPAWN_GIT_REPO; do
    unset "$name" 2>/dev/null || true
done
HOME=$WORK/home
mkdir -p "$HOME/.config/spawn"
export HOME
bb_scenario_git_config
mkdir -m 700 "$GNUPGHOME"

umask 077
# The key directory, with k1 under its old name; k2 waits outside it for
# the switch.
KD=$WORK/keys
mkdir -m 700 "$KD"
od -An -N32 -tx1 /dev/urandom | tr -d ' \n' >"$KD/backup.key"
od -An -N32 -tx1 /dev/urandom | tr -d ' \n' >"$WORK/k2.new"
k1_pass=$(cat "$KD/backup.key")
k2_pass=$(cat "$WORK/k2.new")
r2_secret=$(od -An -N20 -tx1 /dev/urandom | tr -d ' \n')
printf '%s' "$r2_secret" >"$WORK/r2.secret"
access_key="bb116$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')"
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
SPAWN_WORKSPACE_ROOT=$WORK/ws
bb_backup_transcript_archive

SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_R2_ENV_FILE=$WORK/r2.env
SPAWN_BACKUP_KEY_DIR=$KD
DRILL_URL="$server_url/postgres"
export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT SPAWN_R2_ENV_FILE SPAWN_BACKUP_KEY_DIR

bb_scenario_init_db

# --- helpers ----------------------------------------------------------------

add_missions() { # add_missions <from> <to>: control records by a real command
    i=$1
    while [ "$i" -le "$2" ]; do
        if [ $((i % 2)) -eq 0 ]; then src=$src_spawn; else src=$src_other; fi
        capture "$SPAWN_BIN" mission add --source "$src" \
            --text "116 mission $i: back the fleet's record up off this host, every hour, and prove it restores"
        [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
        i=$((i + 1))
    done
}
decrypt() { # decrypt <key file> <file> <out>
    gpg --batch --quiet --no-tty --pinentry-mode loopback --no-symkey-cache \
        --passphrase-file "$1" -o "$3" -d "$2" 2>"$WORK/gpg.err"
}
secrets_leaked() { # where a secret shows: the output or the database
    for secret in "$k1_pass" "$k2_pass" "$r2_secret"; do
        if grep -qF -- "$secret" "$WORK/backup.log" 2>/dev/null; then echo "the command's output"; return; fi
        if [ "$(q "select count(*) from spawn_events where kind::text like '%$secret%'")" != 0 ] ||
            [ "$(q "select count(*) from spawn_commands where action::text like '%$secret%'")" != 0 ]; then
            echo "the database"
            return
        fi
    done
}

# --- the source database ----------------------------------------------------------

add_missions 1 2
note() { echo "116: $*" >&2; }
rec_of() { printf '%s' "$1" | cut -d'|' -f2-; }
k1_shown="$KD/backup.key.k1 (or backup.key)"

# The store's own stand-in (its bucket the scenario's own work bucket).
R2S=$WORK/r2s
mkdir -p "$R2S"
store_bucket=bb116-work
: >"$R2S/requests.log"
python3 -I "$WORK/r2.py" "$R2S" "$store_bucket" "$access_key" "$WORK/r2.secret" 2>"$R2S/err" &
r2s_pid=$!
tries=0
while [ ! -s "$R2S/port" ]; do
    tries=$((tries + 1))
    [ "$tries" -lt 100 ] || harness "the store's R2 stand-in did not start: $(cat "$R2S/err")"
    kill -0 "$r2s_pid" 2>/dev/null || harness "the store's R2 stand-in exited: $(cat "$R2S/err")"
    sleep 0.1
done
umask 077
cat >"$WORK/r2-store.env" <<STOREENV
R2_ENDPOINT=http://127.0.0.1:$(cat "$R2S/port")
R2_ACCESS_KEY_ID=$access_key
R2_SECRET_ACCESS_KEY=$r2_secret
R2_BUCKETS=$store_bucket
STOREENV
umask 022
FROM=$WORK/store-from
mkdir -p "$FROM"
awk 'BEGIN { for (i = 1; i <= 300; i++) printf "{\"n\":%d,\"text\":\"a line of the first file\"}\n", i }' >"$FROM/a.jsonl"
awk 'BEGIN { for (i = 1; i <= 200; i++) printf "{\"n\":%d,\"text\":\"a line of the second file\"}\n", i }' >"$FROM/b.jsonl"
A=locktest/bb116a/
B=locktest/bb116b/

store_cmd() { # store_cmd <prefix> <verb> [args...] -- [NAME=value ...]
    sc_prefix=$1
    shift
    capture store_env "$sc_prefix" "$@"
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
}
store_env() {
    (
        se_prefix=$1
        shift
        se_args=""
        while [ "$#" -gt 0 ] && [ "$1" != -- ]; do
            se_args="$se_args $1"
            shift
        done
        [ "$#" -eq 0 ] || shift
        for se_setting in "$@"; do export "$se_setting"; done
        export SPAWN_STORE_ENV_FILE="$WORK/r2-store.env" SPAWN_STORE_BUCKET="$store_bucket" \
            SPAWN_BACKUP_PREFIX="$se_prefix"
        # shellcheck disable=SC2086
        exec "$SPAWN_BIN" store $se_args
    )
}
put() { # put <prefix> [NAME=value ...]
    pt_prefix=$1
    shift
    store_cmd "$pt_prefix" put --area transcripts --from "$FROM" -- "$@"
}
stored() { newest backup.stored; }
# The newest manifest object under <prefix>: its stand-in metadata file.
manifest_meta() {
    for mm in "$R2S"/objects/*.json; do
        [ -f "$mm" ] || continue
        k=$(jq -r .key "$mm")
        case $k in "$1"transcripts/manifests/*) printf '%s\t%s\n' "$k" "$mm" ;; esac
    done | sort | tail -n 1 | cut -f2
}
# open_manifest <meta file> <key file> <out>: the manifest decrypted
open_manifest() { decrypt "$2" "${1%.json}" "$3"; }
seal_of() { jq -r '.meta["x-amz-meta-spawn-seal"] // ""' "$1"; }
segment_meta() { # segment_meta <prefix> <name>
    sg_head=$(printf '%s' "$2" | cut -c1-2)
    echo "$R2S/objects/$(hexkey "$1transcripts/segments/$sg_head/$2").json"
}

# --- (1) before the switch: two prefixes, k1 -------------------------------------------
for p in "$A" "$B"; do
    put "$p"
    [ "$status" -eq 0 ] || fail "(1) \`spawn store put\` under $p before the switch exited $status: $(err | tail -n 2 | tr '\n' ' ')"
    rec=$(stored)
    [ "$(field "$rec" '.sealed_with')" = k1 ] || fail "(1) the backup.stored record under $p says sealed_with [$(field "$rec" '.sealed_with')], not [k1]"
done
a1_meta=$(manifest_meta "$A")
[ -n "$a1_meta" ] || harness "(1) no manifest under $A"
open_manifest "$a1_meta" "$KD/backup.key" "$WORK/a1.json" || harness "(1) A's k1 manifest does not open with k1: $(head -c 200 "$WORK/gpg.err")"
note "(1) checked: before the switch, the store's records say k1"

# --- (2) the switch: put whole under k2 after A's k1 manifest ---------------------------
mv "$KD/backup.key" "$KD/backup.key.k1"
mv "$WORK/k2.new" "$KD/backup.key.k2"
# What put will do, as plan says it first (rev-e's F1): every file whole.
store_cmd "$A" plan --area transcripts --from "$FROM" -- SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(2) \`spawn store plan\` under $A with SPAWN_BACKUP_SEAL_KEY=k2 exited $status: $(err | tail -n 2 | tr '\n' ' ')"
total=$(( $(wc -c <"$FROM/a.jsonl") + $(wc -c <"$FROM/b.jsonl") ))
want="2 file(s): 0 unchanged, 0 grown, 2 whole; $total bytes, $total of them to send"
grep -qF -- "$want" "$WORK/out.txt" || fail "(2) the plan before the first k2 put does not say [$want]: $(grep -m1 'file(s)' "$WORK/out.txt")"
put "$A" SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(2) \`spawn store put\` under $A with SPAWN_BACKUP_SEAL_KEY=k2 after a k1 manifest exited $status: $(err | tail -n 2 | tr '\n' ' ')"
rec=$(stored)
got=$(rec_of "$rec" | jq -c '{sealed_with, files, whole, unchanged, grown, segments_found}')
want='{"sealed_with":"k2","files":2,"whole":2,"unchanged":0,"grown":0,"segments_found":0}'
[ "$got" = "$want" ] || fail "(2) the record of the first k2 put after a k1 manifest: expected $want, got $got"
a2_meta=$(manifest_meta "$A")
[ "$a2_meta" != "$a1_meta" ] || fail "(2) no new manifest under $A"
[ "$(seal_of "$a2_meta")" = k2 ] || fail "(2) A's new manifest carries x-amz-meta-spawn-seal [$(seal_of "$a2_meta")], not [k2]"
open_manifest "$a2_meta" "$KD/backup.key.k2" "$WORK/a2.json" || fail "(2) A's new manifest does not open with k2: $(head -c 200 "$WORK/gpg.err")"
[ "$(jq -r .generation "$WORK/a2.json")" = 2 ] || fail "(2) A's k2 manifest is of generation [$(jq -r .generation "$WORK/a2.json")], not 2"
jq -r '.files[].segments[].name' "$WORK/a1.json" | sort -u >"$WORK/a1.names"
jq -r '.files[].segments[].name' "$WORK/a2.json" | sort -u >"$WORK/a2.names"
shared=$(comm -12 "$WORK/a1.names" "$WORK/a2.names" | grep -c . || true)
[ "$shared" = 0 ] || fail "(2) A's k2 manifest names $shared segment(s) of its k1 manifest"
[ -s "$WORK/a2.names" ] || harness "(2) A's k2 manifest names no segment"
while read -r name; do
    sm=$(segment_meta "$A" "$name")
    [ -f "$sm" ] || fail "(2) the k2 manifest's segment $name is not in the stand-in"
    [ "$(seal_of "$sm")" = k2 ] || fail "(2) the k2 segment $name carries x-amz-meta-spawn-seal [$(seal_of "$sm")], not [k2]"
done <"$WORK/a2.names"
# The same key's manifest after it: as before two keys (rev-e's F2).
put "$A" SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(2) a second k2 put under $A exited $status: $(err | tail -n 2 | tr '\n' ' ')"
got=$(rec_of "$(stored)" | jq -c '{sealed_with, files, unchanged, whole, segments_written}')
want='{"sealed_with":"k2","files":2,"unchanged":2,"whole":0,"segments_written":0}'
[ "$got" = "$want" ] || fail "(2) the second k2 put, nothing changed: expected $want, got $got"
a3_meta=$(manifest_meta "$A")
open_manifest "$a3_meta" "$KD/backup.key.k2" "$WORK/a3.json" || fail "(2) A's third manifest does not open with k2"
[ "$(jq -r .generation "$WORK/a3.json")" = 3 ] || fail "(2) A's third manifest is of generation [$(jq -r .generation "$WORK/a3.json")], not 3"
note "(2) checked: after a k1 manifest, the k2 plan and put are whole, of generation 2, and share no segment; the next k2 put reuses"

# --- (3) get and verify of the k2 manifest, k1's file away ------------------------------------
mv "$KD/backup.key.k1" "$WORK/aside.k1"
mkdir -p "$WORK/got"
store_cmd "$A" get --area transcripts --path a.jsonl --into "$WORK/got" -- SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(3) \`spawn store get\` of A's k2 manifest with k1's file away exited $status: $(err | tail -n 2 | tr '\n' ' ')"
cmp -s "$WORK/got/a.jsonl" "$FROM/a.jsonl" || fail "(3) the file \`spawn store get\` restored is not the original"
store_cmd "$A" verify --area transcripts -- SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(3) \`spawn store verify\` of A's k2 manifest exited $status: $(err | tail -n 2 | tr '\n' ' ')"
note "(3) checked: get and verify read the k2 manifest without k1"

# --- (4) B's last manifest is k1's, k1's file away: refused -----------------------------------
before=$(wc -l <"$R2S/requests.log" | tr -d ' ')
n_before=$(count_records backup.stored)
put "$B" SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 2 ] || fail "(4) a k2 put under $B (its last manifest k1's) with k1's file away exited $status, not 2"
want="the last manifest is sealed with k1; its key file $k1_shown is not on this host"
grep -qF -- "$want" "$WORK/err.txt" || fail "(4) the refusal does not say [$want]: $(err | tail -n 2 | tr '\n' ' ')"
! tail -n "+$((before + 1))" "$R2S/requests.log" | grep -q '^PUT ' || fail "(4) the refused put wrote: $(tail -n "+$((before + 1))" "$R2S/requests.log" | grep '^PUT ' | head -n 2 | tr '\n' ' ')"
[ "$(count_records backup.stored)" = "$n_before" ] || fail "(4) the refused put recorded a backup.stored"
mv "$WORK/aside.k1" "$KD/backup.key.k1"
note "(4) checked: without the last manifest's key, a put refuses and writes nothing"

# --- (4b) B's k1 manifest read with its own key while k2 seals (rev-e's F3) ----------------
mkdir -p "$WORK/got-b"
store_cmd "$B" get --area transcripts --path b.jsonl --into "$WORK/got-b" -- SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(4b) \`spawn store get\` of B's k1 manifest with SPAWN_BACKUP_SEAL_KEY=k2 exited $status: $(err | tail -n 2 | tr '\n' ' ')"
cmp -s "$WORK/got-b/b.jsonl" "$FROM/b.jsonl" || fail "(4b) the file restored from B's k1 manifest is not the original"
store_cmd "$B" verify --area transcripts -- SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(4b) \`spawn store verify\` of B's k1 manifest exited $status: $(err | tail -n 2 | tr '\n' ' ')"
store_cmd "$B" list --area transcripts -- SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] && grep -q '^b.jsonl ' "$WORK/out.txt" ||
    fail "(4b) \`spawn store list\` of B's k1 manifest (exit $status) does not name b.jsonl: $(head -c 200 "$WORK/out.txt")"
note "(4b) checked: get, verify and list read another key's newest manifest with its key"

# --- (5) a last manifest with no header is k1's ------------------------------------------------
b1_meta=$(manifest_meta "$B")
[ -n "$b1_meta" ] || harness "(5) no manifest under $B"
jq -c 'del(.meta["x-amz-meta-spawn-seal"])' "$b1_meta" >"$WORK/b1.meta" && cp "$WORK/b1.meta" "$b1_meta"
put "$B" SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(5) a k2 put under $B after a manifest with no header exited $status: $(err | tail -n 2 | tr '\n' ' ')"
rec=$(stored)
got=$(rec_of "$rec" | jq -c '{sealed_with, files, whole, unchanged}')
want='{"sealed_with":"k2","files":2,"whole":2,"unchanged":0}'
[ "$got" = "$want" ] || fail "(5) the record of the k2 put after a headerless manifest: expected $want, got $got"
b2_meta=$(manifest_meta "$B")
open_manifest "$b2_meta" "$KD/backup.key.k2" "$WORK/b2.json" || fail "(5) B's new manifest does not open with k2"
[ "$(jq -r .generation "$WORK/b2.json")" = 2 ] || fail "(5) B's k2 manifest is of generation [$(jq -r .generation "$WORK/b2.json")], not 2"
note "(5) checked: a manifest with no header is read as k1's"

# --- (6) no secret ------------------------------------------------------------------------------
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(6) a secret (a key's passphrase or the R2 secret key) shows in $leak"
note "(6) checked: no secret in a record or the output"

echo "116: the store reads each manifest with its own key and starts whole under a new one"
exit 0
