#!/bin/sh
# Objective 114 [recoverability], two backup keys, part A (dumps, bundles,
# verify, the restore drill): every new dump and bundle is sealed with the
# key SPAWN_BACKUP_SEAL_KEY names (unset: k1) and says so, in its record
# (`sealed_with`) and on its object (`x-amz-meta-spawn-seal`); verify and the
# drill read each with the key its record names (none: k1); the first bundle
# under a new key is full, and a reader that lacks a key says which.
# (sync/design-backup-two-keys.md revision 2, rev-g PASS; the owner,
# lead-mac 10:01.)
#
# Black box, on its own database, scratch HOME, GNUPGHOME and key directory
# (SPAWN_BACKUP_KEY_DIR, never the real ~/.config/spawn), against 104's local
# R2 stand-in, with 104's two mission sources and transcript archive. Made-up
# keys: k1 starts as the old name `backup.key`; k2 is made at the switch.
#   (1) Before the switch (SPAWN_BACKUP_SEAL_KEY unset, only `backup.key`):
#       `spawn backup dump` and `spawn backup bundle` exit 0; their records
#       say `"sealed_with": "k1"` and every object they stored carries
#       `x-amz-meta-spawn-seal: k1`; so does every object `spawn store put`
#       stores (a second stand-in, its bucket bb114-work, under a locktest/
#       prefix; never a real bucket, and neither r2-store.env nor r2.env is
#       read).
#   (1b) The runbook's window: `backup.key.k2` made, `backup.key` still
#       there, SPAWN_BACKUP_SEAL_KEY unset. A dump exits 0, says k1 in its
#       record and on its object, and decrypts with `backup.key` and not
#       with `backup.key.k2`; a bundle exits 0, an increment on (1)'s full
#       bundle, saying k1 in its record and on its object; verify exits 0,
#       its record saying k1 for the dump and the bundle.
#   (2) The switch (`backup.key` renamed `backup.key.k1`,
#       SPAWN_BACKUP_SEAL_KEY=k2): a dump exits 0, says k2 in its
#       record and on its object, and the object decrypts with k2 to its
#       record's sha256, and not with k1; a store put (a fresh prefix: the
#       store reading an older key's manifest is objective 116's) stores
#       objects that all say k2, and its manifest decrypts with k2 to a
#       manifest, and not with k1.
#   (3) `spawn backup verify` then exits 0: its record says `sealed_with`
#       k2 (the dump) and `bundle.sealed_with` k1 (yesterday's bundle). With
#       the dump's object header changed to k1 under its k2 record, verify
#       exits 1, reason exactly "record says k2, object says k1"; with the
#       bundle's changed to k2 under its k1 record, "record says k1, object
#       says k2".
#   (4) With k1's file away: verify exits 1, its reason "the bundle is
#       sealed with k1; its key file <dir>/backup.key.k1 (or backup.key) is
#       not on this host"; the drill exits 2 and records both resources
#       failed, reason exactly "the bundle chain is sealed with k1; its key
#       file <dir>/backup.key.k1 (or backup.key) is not on this host".
#       With k1 back and the k1 bundle's object stripped of its header (as
#       every bundle stored before this objective is), the drill exits 0 and
#       both resources pass: no header means k1.
#   (5) The first bundle under k2 is full with no base (a full k1 bundle is
#       there from this week), says k2 in its record and on its object, and
#       decrypts with k2 and not k1; the next is an increment on it.
#   (6) A host with only k2 and SPAWN_BACKUP_SEAL_KEY unset drills the k2
#       chain: exit 0, both resources ok.
#   (7) A host with only k1, the newest chain k2: the drill exits 2, both
#       resources failed, reason exactly "the bundle chain is sealed with
#       k2; its key file <dir>/backup.key.k2 is not on this host".
#   (8) The newest object's x-amz-meta-spawn-seal changed to k1 in the
#       stand-in, its record saying k2: the drill exits 1, both resources
#       failed, the reason holding "record says k2, object says k1".
#   (9) SPAWN_BACKUP_SEAL_KEY set to a value that is no key name (a made-up
#       secret-shaped value, as a key's content put there by mistake) and to
#       k3 (no file): each dump exits 2, stores nothing and records the
#       refusal, naming "SPAWN_BACKUP_SEAL_KEY is not a backup key name (k
#       and a number from 1, as k2)" or backup.key.k3; neither falls back to
#       k1.
#   (10) A newest bundle record whose sealed_with is that value: the drill
#       exits 2, both resources failed, reason exactly "the sealed_with of
#       backup.bundled record <its event id> is not a backup key name (k and
#       a number from 1, as k2)".
#   (11) No key's passphrase and no R2 secret is in any output or record.
#   (12) The same value as an object's x-amz-meta-spawn-seal: verify exits 1
#       with reason exactly "the x-amz-meta-spawn-seal of <the dump's object
#       key> is not a backup key name (k and a number from 1, as k2)"; the
#       drill exits 1, both resources failed, the reason holding "the
#       x-amz-meta-spawn-seal of <the bundle's object key> is not a backup
#       key name". The value is in no output of any run and in no record but
#       the one (10) planted (cc-astra A53: a value that is not a name can
#       hold anything, so it is never echoed).
#
# Exit status: 0 every check passed; 1 an assertion failed (the behaviour is
# missing or wrong); 2 a harness or infrastructure failure. Any unexpected
# exit is reported as 2.

set -eu

asserted=""
harness() {
    echo "114: harness: $*" >&2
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
SPAWN_DB_NAME="bb_114_keys_$run"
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
finish() { bb_backup_finish "$?" "114"; }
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
access_key="bb114$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')"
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
            --text "114 mission $i: back the fleet's record up off this host, every hour, and prove it restores"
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

add_missions 1 4
note() { echo "114: $*" >&2; }
rec_of() { printf '%s' "$1" | cut -d'|' -f2-; }
drill() { # drill <log> [NAME=value ...]: the restore drill into a fresh scratch parent
    dl_log=$1
    shift
    mkdir -p "$WORK/drills"
    capture drill_env "$@"
    cat "$WORK/out.txt" "$WORK/err.txt" >"$dl_log"
    cat "$dl_log" >>"$WORK/backup.log"
}
drill_env() {
    (
        for dl_setting in "$@"; do export "$dl_setting"; done
        exec "$SPAWN_BIN" backup restore-drill --into "$WORK/drills"
    )
}
# both_failed <check> <exact reason or empty> <substring or empty> <bundle key>
both_failed() {
    for kind in backup.drilled.transcripts backup.drilled.missions; do
        rec=$(newest "$kind")
        [ "$(field "$rec" '.ok')" = false ] || fail "$1 $kind is not failed: $(rec_of "$rec")"
        got=$(field "$rec" '.reason')
        if [ -n "$2" ] && [ "$got" != "$2" ]; then
            fail "$1 $kind's reason: expected [$2], got [$got]"
        fi
        if [ -n "$3" ]; then
            case $got in *"$3"*) ;; *) fail "$1 $kind's reason [$got] does not hold [$3]" ;; esac
        fi
        [ "$(field "$rec" '.bundle')" = "$4" ] || fail "$1 $kind names the bundle [$(field "$rec" '.bundle')], not [$4]"
    done
}
both_passed() { # both_passed <check> <bundle key>
    for kind in backup.drilled.transcripts backup.drilled.missions; do
        rec=$(newest "$kind")
        [ "$(field "$rec" '.ok')" = true ] && [ "$(field "$rec" '.bundle')" = "$2" ] ||
            fail "$1 $kind: expected ok true on $2, got $(rec_of "$rec")"
    done
}
sealed() { # sealed <check> <record> <key name>: the record and every object it stored say <key name>
    [ "$(field "$2" '.sealed_with')" = "$3" ] ||
        fail "$1 the $(field "$2" '.type') record's sealed_with is [$(field "$2" '.sealed_with')], not [$3]"
    for k in $(field "$2" '.keys[]'); do
        has_object "$k" || harness "$1 the record's key $k is not in the stand-in"
        [ "$(meta "$k" x-amz-meta-spawn-seal)" = "$3" ] ||
            fail "$1 the object $k carries x-amz-meta-spawn-seal [$(meta "$k" x-amz-meta-spawn-seal)], not [$3]"
    done
}
opens_only_with() { # opens_only_with <check> <record> <key file> <other key file>
    k=$(field "$2" '.keys[0]')
    decrypt "$3" "$(object "$k")" "$WORK/opened" ||
        fail "$1 $k does not decrypt with its key: $(head -c 200 "$WORK/gpg.err")"
    [ "$(sha "$WORK/opened")" = "$(field "$2" '.sha256')" ] || fail "$1 $k decrypts to another sha256 than its record's"
    rm -f "$WORK/opened"
    if decrypt "$4" "$(object "$k")" "$WORK/opened"; then
        fail "$1 $k also decrypts with the other key"
    fi
    rm -f "$WORK/opened"
}
k1_shown="$KD/backup.key.k1 (or backup.key)"

# The store's own stand-in: a second instance of the same R2 stand-in, its
# bucket a work bucket's name of this scenario's own (never a real bucket),
# and a store credential file naming it. Nothing here reads r2-store.env or
# r2.env, and no call leaves the host.
R2S=$WORK/r2s
mkdir -p "$R2S"
store_bucket=bb114-work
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
mkdir -p "$WORK/store-from"
printf 'one\n' >"$WORK/store-from/a.jsonl"
store_put() { # store_put <prefix> [NAME=value ...]: `spawn store put` into the store's stand-in
    sp_prefix=$1
    shift
    capture store_env "SPAWN_BACKUP_PREFIX=$sp_prefix" "$@"
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
}
store_env() {
    (
        for sp_setting in "$@"; do export "$sp_setting"; done
        export SPAWN_STORE_ENV_FILE="$WORK/r2-store.env" SPAWN_STORE_BUCKET="$store_bucket"
        exec "$SPAWN_BIN" store put --area transcripts --from "$WORK/store-from"
    )
}
store_sealed() { # store_sealed <check> <prefix> <key name>: every store object under <prefix> says <key name>
    n=0
    for meta_json in "$R2S"/objects/*.json; do
        [ -f "$meta_json" ] || continue
        case $(jq -r .key "$meta_json") in "$2"*) ;; *) continue ;; esac
        n=$((n + 1))
        got=$(jq -r '.meta["x-amz-meta-spawn-seal"] // ""' "$meta_json")
        [ "$got" = "$3" ] || fail "$1 the store's object $(jq -r .key "$meta_json") carries x-amz-meta-spawn-seal [$got], not [$3]"
    done
    [ "$n" -ge 2 ] || harness "$1 the store put $n object(s) under $2, not a segment and a manifest"
}

# A value that is no key name, shaped as a secret (made up): never echoed.
not_a_name=bb114-made-up-key-content-5e1c7a9f04d2b863
rule="is not a backup key name (k and a number from 1, as k2)"

# --- (1) before the switch: k1 under its old name -----------------------------------
backup dump
[ "$status" -eq 0 ] || fail "(1) \`spawn backup dump\` before the switch exited $status: $(err | tail -n 2 | tr '\n' ' ')"
dump1=$(newest backup.dumped)
sealed "(1)" "$dump1" k1
backup bundle
[ "$status" -eq 0 ] || fail "(1) \`spawn backup bundle\` before the switch exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun1=$(newest backup.bundled)
[ "$(field "$bun1" '.kind')" = full ] || harness "the first bundle is not full: $(rec_of "$bun1")"
sealed "(1)" "$bun1" k1
bkey1=$(field "$bun1" '.keys[0]')
store_put locktest/bb114k1/
[ "$status" -eq 0 ] || fail "(1) \`spawn store put\` before the switch exited $status: $(err | tail -n 2 | tr '\n' ' ')"
store_sealed "(1)" locktest/bb114k1/ k1
note "(1) checked: before the switch, a dump, a bundle and the store's objects say k1"

# --- (1b) k2 made, the switch not yet made --------------------------------------------
# The runbook's window (the lead, 13:2x): `backup.key` and `backup.key.k2`
# both on the host, SPAWN_BACKUP_SEAL_KEY unset, for as long as the switch
# waits on its proof. Hourly dumps and a daily bundle fall into it: they
# stay k1, and the k1 chain goes on.
cp "$WORK/k2.new" "$KD/backup.key.k2"
chmod 600 "$KD/backup.key.k2"
sleep 1.1
backup dump
[ "$status" -eq 0 ] || fail "(1b) \`spawn backup dump\` with backup.key and backup.key.k2, the seal key unset, exited $status: $(err | tail -n 2 | tr '\n' ' ')"
dump1b=$(newest backup.dumped)
sealed "(1b)" "$dump1b" k1
opens_only_with "(1b)" "$dump1b" "$KD/backup.key" "$KD/backup.key.k2"
sleep 1.1
backup bundle
[ "$status" -eq 0 ] || fail "(1b) \`spawn backup bundle\` with backup.key and backup.key.k2, the seal key unset, exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun1b=$(newest backup.bundled)
got=$(rec_of "$bun1b" | jq -c '{kind, base_event_id}')
want="{\"kind\":\"incremental\",\"base_event_id\":$(event_of "$bun1")}"
[ "$got" = "$want" ] || fail "(1b) the bundle with backup.key.k2 present, the seal key unset: expected $want (the k1 chain goes on), got $got"
sealed "(1b)" "$bun1b" k1
# The k1 chain's newest object, the one verify and the drill read from now.
bkey1=$(field "$bun1b" '.keys[0]')
backup verify "SPAWN_BACKUP_DRILL_DATABASE_URL=$DRILL_URL"
[ "$status" -eq 0 ] || fail "(1b) verify with backup.key and backup.key.k2, the seal key unset, exited $status: $(err | tail -n 2 | tr '\n' ' ')"
ver=$(newest backup.verified)
got=$(rec_of "$ver" | jq -c '{ok, sealed_with, bundle: {ok: .bundle.ok, sealed_with: .bundle.sealed_with}}')
want='{"ok":true,"sealed_with":"k1","bundle":{"ok":true,"sealed_with":"k1"}}'
[ "$got" = "$want" ] || fail "(1b) the verify record: expected $want, got $got"
note "(1b) checked: with k2 made and the seal key unset, a dump, a bundle and verify stay k1"

# --- (2) the switch -----------------------------------------------------------------------
mv "$KD/backup.key" "$KD/backup.key.k1"
sleep 1.1
backup dump SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(2) the first dump with SPAWN_BACKUP_SEAL_KEY=k2 exited $status: $(err | tail -n 2 | tr '\n' ' ')"
dump2=$(newest backup.dumped)
sealed "(2)" "$dump2" k2
opens_only_with "(2)" "$dump2" "$KD/backup.key.k2" "$KD/backup.key.k1"
store_put locktest/bb114k2/ SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(2) \`spawn store put\` with SPAWN_BACKUP_SEAL_KEY=k2 exited $status: $(err | tail -n 2 | tr '\n' ' ')"
store_sealed "(2)" locktest/bb114k2/ k2
# One of them opened (rev-g): the newest manifest decrypts with k2 to a
# manifest, and not with k1.
man_meta=$(grep -l '"key": *"locktest/bb114k2/transcripts/manifests/' "$R2S"/objects/*.json | head -n 1)
[ -n "$man_meta" ] || harness "(2) no store manifest under locktest/bb114k2/"
man_obj=${man_meta%.json}
decrypt "$KD/backup.key.k2" "$man_obj" "$WORK/manifest.json" ||
    fail "(2) the store's k2 manifest does not decrypt with k2: $(head -c 200 "$WORK/gpg.err")"
[ "$(jq -r '.version' "$WORK/manifest.json" 2>/dev/null)" = 2 ] || fail "(2) the store's k2 manifest, decrypted with k2, is no manifest"
rm -f "$WORK/manifest.json"
if decrypt "$KD/backup.key.k1" "$man_obj" "$WORK/manifest.json"; then
    fail "(2) the store's k2 manifest also decrypts with k1"
fi
rm -f "$WORK/manifest.json"
note "(2) checked: after the switch, the dump says k2 and opens with k2 only; the store's objects say k2"

# --- (3) verify reads each half with its own key ------------------------------------------
backup verify SPAWN_BACKUP_SEAL_KEY=k2 "SPAWN_BACKUP_DRILL_DATABASE_URL=$DRILL_URL"
[ "$status" -eq 0 ] || fail "(3) verify between the switch and the first k2 bundle exited $status: $(err | tail -n 2 | tr '\n' ' ')"
ver=$(newest backup.verified)
got=$(rec_of "$ver" | jq -c '{ok, sealed_with, bundle: {ok: .bundle.ok, sealed_with: .bundle.sealed_with}}')
want='{"ok":true,"sealed_with":"k2","bundle":{"ok":true,"sealed_with":"k1"}}'
[ "$got" = "$want" ] || fail "(3) the verify record: expected $want, got $got"
# Each half checks its object's header against its record (rev-e's F2):
# the dump's header made k1 under its k2 record, then the bundle's k2 under
# its k1 record.
header_swapped() { # header_swapped <check> <object key> <header value> <expected reason>
    hs_file="$(object "$2").json"
    cp "$hs_file" "$WORK/meta.saved"
    jq -c --arg v "$3" '.meta["x-amz-meta-spawn-seal"] = $v' "$WORK/meta.saved" >"$hs_file"
    backup verify SPAWN_BACKUP_SEAL_KEY=k2 "SPAWN_BACKUP_DRILL_DATABASE_URL=$DRILL_URL"
    hs_status=$status
    cp "$WORK/meta.saved" "$hs_file"
    [ "$hs_status" -eq 1 ] || fail "$1 verify with $2's header [$3] exited $hs_status, not 1"
    ver=$(newest backup.verified)
    [ "$(field "$ver" '.ok')" = false ] && [ "$(field "$ver" '.reason')" = "$4" ] ||
        fail "$1 verify with $2's header [$3]: expected ok false, reason [$4], got $(rec_of "$ver" | jq -c '{ok, reason}')"
}
header_swapped "(3)" "$(field "$dump2" '.keys[0]')" k1 "record says k2, object says k1"
header_swapped "(3)" "$bkey1" k2 "record says k1, object says k2"
# (12): a header that is no key name is refused by where it is.
dkey2=$(field "$dump2" '.keys[0]')
header_swapped "(12)" "$dkey2" "$not_a_name" "the x-amz-meta-spawn-seal of $dkey2 $rule"
note "(3) checked: verify reads the k2 dump and the k1 bundle, each checked against its header"

# --- (4) k1's file away --------------------------------------------------------------------
mv "$KD/backup.key.k1" "$WORK/aside.k1"
backup verify SPAWN_BACKUP_SEAL_KEY=k2 "SPAWN_BACKUP_DRILL_DATABASE_URL=$DRILL_URL"
[ "$status" -eq 1 ] || fail "(4) verify with k1's file away exited $status, not 1: $(err | tail -n 2 | tr '\n' ' ')"
ver=$(newest backup.verified)
want="the bundle is sealed with k1; its key file $k1_shown is not on this host"
[ "$(field "$ver" '.ok')" = false ] && [ "$(field "$ver" '.reason')" = "$want" ] ||
    fail "(4) the verify record with k1's file away: expected ok false, reason [$want], got $(rec_of "$ver" | jq -c '{ok, reason}')"
drill "$WORK/drill4.log" SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 2 ] || fail "(4) the drill of the k1 chain with k1's file away exited $status, not 2: $(tail -n 3 "$WORK/drill4.log" | tr '\n' ' ')"
both_failed "(4)" "the bundle chain is sealed with k1; its key file $k1_shown is not on this host" "" "$bkey1"
mv "$WORK/aside.k1" "$KD/backup.key.k1"
# An object with no header reads as k1 (rev-e's R3-1): today's bundles have
# none. The k1 chain's object without its header, its record still k1: the
# drill restores it.
k1_meta="$(object "$bkey1").json"
cp "$k1_meta" "$WORK/meta.saved"
jq -c 'del(.meta["x-amz-meta-spawn-seal"])' "$WORK/meta.saved" >"$k1_meta"
drill "$WORK/drill4b.log"
k1_status=$status
cp "$WORK/meta.saved" "$k1_meta"
[ "$k1_status" -eq 0 ] || fail "(4) the drill of the k1 chain whose object has no header exited $k1_status, not 0: $(tail -n 3 "$WORK/drill4b.log" | tr '\n' ' ')"
both_passed "(4)" "$bkey1"
note "(4) checked: a missing k1 is named by verify and the drill; an object with no header reads as k1"

# --- (5) the first bundle under k2 is full ----------------------------------------------
sleep 1.1
backup bundle SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(5) the first bundle under k2 exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun2=$(newest backup.bundled)
got=$(rec_of "$bun2" | jq -c '{kind, base_event_id}')
[ "$got" = '{"kind":"full","base_event_id":null}' ] ||
    fail "(5) the first bundle under k2, with a full k1 bundle this week: expected {\"kind\":\"full\",\"base_event_id\":null}, got $got"
sealed "(5)" "$bun2" k2
opens_only_with "(5)" "$bun2" "$KD/backup.key.k2" "$KD/backup.key.k1"
sleep 1.1
backup bundle SPAWN_BACKUP_SEAL_KEY=k2
[ "$status" -eq 0 ] || fail "(5) the second bundle under k2 exited $status: $(err | tail -n 2 | tr '\n' ' ')"
bun3=$(newest backup.bundled)
got=$(rec_of "$bun3" | jq -c '{kind, base_event_id}')
want="{\"kind\":\"incremental\",\"base_event_id\":$(event_of "$bun2")}"
[ "$got" = "$want" ] || fail "(5) the second bundle under k2: expected $want, got $got"
sealed "(5)" "$bun3" k2
bkey3=$(field "$bun3" '.keys[0]')
note "(5) checked: the first k2 bundle is full, the next an increment on it"

# --- (6) a k2-only host, the seal key unset, drills the k2 chain ----------------------------
mv "$KD/backup.key.k1" "$WORK/aside.k1"
drill "$WORK/drill6.log"
[ "$status" -eq 0 ] || fail "(6) the drill of the k2 chain on a k2-only host exited $status: $(tail -n 3 "$WORK/drill6.log" | tr '\n' ' ')"
both_passed "(6)" "$bkey3"
mv "$WORK/aside.k1" "$KD/backup.key.k1"
note "(6) checked: a k2-only host drills the k2 chain"

# --- (7) a k1-only host, the newest chain k2 ---------------------------------------------
mv "$KD/backup.key.k2" "$WORK/aside.k2"
drill "$WORK/drill7.log"
[ "$status" -eq 2 ] || fail "(7) the drill of the k2 chain on a k1-only host exited $status, not 2: $(tail -n 3 "$WORK/drill7.log" | tr '\n' ' ')"
both_failed "(7)" "the bundle chain is sealed with k2; its key file $KD/backup.key.k2 is not on this host" "" "$bkey3"
mv "$WORK/aside.k2" "$KD/backup.key.k2"
note "(7) checked: a missing k2 is named by the drill"

# --- (8) the record and the object disagree ---------------------------------------------
meta_file="$(object "$bkey3").json"
cp "$meta_file" "$WORK/meta.saved"
jq -c '.meta["x-amz-meta-spawn-seal"] = "k1"' "$WORK/meta.saved" >"$meta_file"
drill "$WORK/drill8.log"
[ "$status" -eq 1 ] || fail "(8) the drill with the object saying k1 and its record k2 exited $status, not 1: $(tail -n 3 "$WORK/drill8.log" | tr '\n' ' ')"
both_failed "(8)" "" "record says k2, object says k1" "$bkey3"
cp "$WORK/meta.saved" "$meta_file"
note "(8) checked: a record and an object that disagree are refused"

# --- (9) a sealing key with no name or no file --------------------------------------------
for bad in "$not_a_name" k3; do
    before=$(log_lines)
    n_before=$(count_records backup.dumped)
    backup dump "SPAWN_BACKUP_SEAL_KEY=$bad"
    case $bad in k3) shown=k3 says=backup.key.k3 ;; *) shown="a value that is no key name" says="SPAWN_BACKUP_SEAL_KEY $rule" ;; esac
    [ "$status" -eq 2 ] || fail "(9) a dump with SPAWN_BACKUP_SEAL_KEY=$shown exited $status, not 2"
    ! requests_since "$before" | grep -q '^PUT ' || fail "(9) a dump with SPAWN_BACKUP_SEAL_KEY=$shown stored: $(requests_since "$before" | grep '^PUT ' | head -n 2 | tr '\n' ' ')"
    [ "$(count_records backup.dumped)" -eq $((n_before + 1)) ] || fail "(9) a dump with SPAWN_BACKUP_SEAL_KEY=$shown recorded no refusal"
    ref=$(newest backup.dumped)
    got=$(field "$ref" '[(.keys | length), (.skipped[0].reason // "")] | @tsv' | sed "s/$not_a_name/<the value>/g")
    case $got in "0	"*"$says"*) ;; *) fail "(9) the refusal with SPAWN_BACKUP_SEAL_KEY=$shown: expected no key and a reason naming [$says], got [$got]" ;; esac
done
note "(9) checked: a seal key value that is no name, or a name with no file, refuses and never falls back"

# --- (12) the header: a value that is no name, never echoed --------------------------------
# Before (10) plants its record, so the drill reads bun3's chain.
meta_file="$(object "$bkey3").json"
cp "$meta_file" "$WORK/meta.saved"
jq -c --arg v "$not_a_name" '.meta["x-amz-meta-spawn-seal"] = $v' "$WORK/meta.saved" >"$meta_file"
drill "$WORK/drill12.log"
d12=$status
cp "$WORK/meta.saved" "$meta_file"
[ "$d12" -eq 1 ] || fail "(12) the drill with the bundle's header no name exited $d12, not 1: $(tail -n 3 "$WORK/drill12.log" | sed "s/$not_a_name/<the value>/g" | tr '\n' ' ')"
both_failed "(12)" "" "the x-amz-meta-spawn-seal of $bkey3 is not a backup key name" "$bkey3"
# --- (10) a record whose key name is no name ---------------------------------------------------
forged=$(rec_of "$bun3" | jq -c --arg key "${bkey3%.gpg}-114-forged.gpg" --arg bad "$not_a_name" '.sealed_with = $bad | .keys = [$key]')
forged_event=$(sql "begin;
    select pg_advisory_xact_lock(1399957401, hashtext('session_control'));
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms, commit_xid)
    values ('agent_control', 'session_control', null, 'control', null,
            jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record', '$forged'::jsonb)),
            (select coalesce(max(session_seq), 0) + 1 from spawn_events where session_id = 'session_control'),
            (floor(extract(epoch from clock_timestamp()) * 1000))::bigint,
            pg_current_xact_id())
    returning id;
    commit;" | grep -E '^[0-9]+$' | head -n 1)
case "$forged_event" in '' | *[!0-9]*) harness "the forged record was not inserted: [$forged_event]" ;; esac
drill "$WORK/drill10.log"
[ "$status" -eq 2 ] || fail "(10) the drill of a record whose sealed_with is no name exited $status, not 2: $(tail -n 3 "$WORK/drill10.log" | sed "s/$not_a_name/<the value>/g" | tr '\n' ' ')"
both_failed "(10)" "the sealed_with of backup.bundled record $forged_event $rule" "" "${bkey3%.gpg}-114-forged.gpg"
note "(10) checked: a key name that is no name is refused by its record, never echoed"

# --- (11) no secret ------------------------------------------------------------------------
leak=$(secrets_leaked)
[ -z "$leak" ] || fail "(11) a secret (a key's passphrase or the R2 secret key) shows in $leak"
note "(11) checked: no secret in a record or the output"

# --- (12) nowhere echoed: every run's output, and every record but the one
# (10) planted.
if grep -qF -- "$not_a_name" "$WORK/backup.log"; then
    fail "(12) a value that is no key name is echoed in the output: $(grep -F -- "$not_a_name" "$WORK/backup.log" | head -n 1 | sed "s/$not_a_name/<the value>/g" | cut -c1-200)"
fi
in_records=$(q "select count(*) from spawn_events where id <> $forged_event and kind::text like '%$not_a_name%'")
in_commands=$(q "select count(*) from spawn_commands where action::text like '%$not_a_name%'")
[ "$in_records" = 0 ] && [ "$in_commands" = 0 ] ||
    fail "(12) a value that is no key name is copied into $in_records record(s) and $in_commands command(s)"
note "(12) checked: a value that is no key name is refused by where it is, and never echoed"

echo "114: dumps and bundles say the key that sealed them; verify and the drill read each with its own"
exit 0
