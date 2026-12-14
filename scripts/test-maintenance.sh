#!/bin/sh
# Contract suite for scripts/maintenance.sh (TMPDIR scratch, backups, base cache, gate-pg, catalogs).
set -eu

maintenance=$(cd "$(dirname "$0")" && pwd)/maintenance.sh
# shellcheck source=scripts/disk.sh
. "$(dirname "$0")/disk.sh"
work=$(mktemp -d)
holders=""
cleanup() {
    # shellcheck disable=SC2086
    [ -z "$holders" ] || kill $holders 2>/dev/null || :
    chmod -R u+w "$work" 2>/dev/null || :
    python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$work"
}
trap cleanup EXIT

tmp=$work/tmp; backups=$work/backups; elsewhere=$work/elsewhere
mkdir -p "$tmp" "$backups" "$elsewhere/keep" "$work/home"
old() { touch -h -d '2 days ago' "$@"; }
stale() { touch -h -d '20 days ago' "$@"; }

# 1. TMPDIR entries: old/fresh/symlink/non-dir + gate_scratch owner records
mkdir -p "$tmp/spawn-gate.abc123/tree/.git/objects/aa" "$tmp/spawn-gate.def456" \
    "$tmp/spawn-gate-other" "$tmp/spawn-gate.toolong1" "$tmp/other-project"
echo x >"$tmp/spawn-gate.abc123/tree/.git/objects/aa/bb"
chmod a-w "$tmp/spawn-gate.abc123/tree/.git/objects/aa"
echo y >"$tmp/spawn-gate.fil123"
ln -s "$elsewhere" "$tmp/spawn-gate.lnk123"
old "$tmp/spawn-gate.abc123" "$tmp/spawn-gate-other" "$tmp/spawn-gate.toolong1" "$tmp/other-project" "$tmp/spawn-gate.fil123" "$tmp/spawn-gate.lnk123"

identity=$(proc_identity)
sleep 600 & gate_pid=$!; holders="$holders $gate_pid"
( : ) & dead_pid=$!; wait "$dead_pid"
record() { mkdir -p "$tmp/$1"; printf '%s %s %s\n' "$2" "$3" "${4:-$identity}" >"$tmp/$1/$GATE_SCRATCH_OWNER"; }
record spawn-gate.live01 "$gate_pid" "$(proc_start "$gate_pid")"; old "$tmp/spawn-gate.live01"
record spawn-gate.dead01 "$dead_pid" 12345
record spawn-gate.reuse1 "$gate_pid" "$(($(proc_start "$gate_pid") - 1))"
record spawn-gate.boot01 "$gate_pid" "$(proc_start "$gate_pid")" "00000000-0000-0000-0000-000000000000 ${identity#* }"
record spawn-gate.junk01 "not a" record
record spawn-gate.junk02 "not a" record; old "$tmp/spawn-gate.junk02"
record spawn-gate.ns0001 "$dead_pid" 12345 "${identity% *} pid:[1]"
record spawn-gate.held01 "$dead_pid" 12345; echo log >"$tmp/spawn-gate.held01/log"
( exec 3<"$tmp/spawn-gate.held01/log" && exec sleep 600 ) & holders="$holders $!"
own=$(TMPDIR="$tmp" gate_scratch); old "$own"; sleep 0.3

# 2. Backups, base cache & gate-pg templates
for ts in 20261101 20261102 20261103 20261104 20261105 20261106 20261107; do echo dump >"$backups/spawn-$ts-010101.dump"; done
for n in spawn-auto-20261101-000000.dump spawn-auto-20261102-000000.dump spawn-full-20261104T1216.dump \
    missions-20261104T1126.sql spawn-20261104T1401 pg-backup.state spawn-20261101-010101.dump.gpg; do echo owner >"$backups/$n"; done
mkdir "$backups/spawn-20261101-000000.dump"

hex_tail=123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
cache=$work/.cache/spawn/gate-base; servers=$work/.cache/spawn/gate-pg; mkdir -p "$cache" "$servers"
echo solved >"$cache/a$hex_tail"; echo unsolved >"$cache/b$hex_tail"; echo solved >"$cache/c$hex_tail.4242"; echo owner >"$cache/notes"; mkdir "$cache/d$hex_tail"
stale "$cache/b$hex_tail" "$cache/c$hex_tail.4242" "$cache/notes" "$cache/d$hex_tail"
for t in a b c; do mkdir "$servers/$t$hex_tail"; touch "$servers/$t$hex_tail.lock"; done
touch "$servers/a$hex_tail/ready" "$servers/b$hex_tail/ready"
stale "$servers/b$hex_tail/ready" "$servers/b$hex_tail" "$servers/a$hex_tail" "$servers/c$hex_tail"
mkdir "$servers/.d$hex_tail.Ab12Cd" "$servers/.e$hex_tail.Ef34Gh"; stale "$servers/.d$hex_tail.Ab12Cd"

run() {
    env HOME="$work/home" SPAWN_ENV_FILE="$work/home/no-spawn.env" SPAWN_FLEET_TEST_DATABASE_URL= \
        SPAWN_TEST_DATABASE_URL= SPAWN_DATABASE_URL= SPAWN_WORKSPACE_ROOT= TMPDIR="$tmp" SPAWN_BACKUP_DIR="$backups" XDG_CACHE_HOME="$work/.cache" "$@" \
        sh "$maintenance" >"$work/out" 2>&1
}
listing() { (cd "$1" && ls -A | LC_ALL=C sort | tr '\n' ' '); }
expect() { [ "$2" = "$3" ] && echo "ok   $1" || { echo "FAIL $1 (want [$3], got [$2])"; sed 's/^/     | /' "$work/out"; exit 1; }; }

# 3. Dry run deletes nothing; real run prunes only qualifying items; idempotent
bt=$(listing "$tmp"); bb=$(listing "$backups"); bc=$(listing "$cache"); bs=$(listing "$servers")
st=0; run SPAWN_MAINTENANCE_DRY_RUN=1 || st=$?
expect "dry run ok & skips both catalog URLs" "$st:$(grep -c '^maintenance: catalogs: skipped: SPAWN_\(FLEET_\)\{0,1\}TEST_DATABASE_URL is not set$' "$work/out"):$(grep -c 'would remove' "$work/out")" "0:2:11"
expect "dry run deletes nothing" "$(listing "$tmp")|$(listing "$backups")|$(listing "$cache")|$(listing "$servers")" "$bt|$bb|$bc|$bs"
expect "gate_scratch owner record & alive" "$(cat "$own/$GATE_SCRATCH_OWNER")|$(gate_scratch_owner "$own")" "$$ $(proc_start $$) $identity|alive"

st=0; run || st=$?
expect "real run ok" "$st" "0"
expect "tmp keeps non-spawn, live/held/fresh/junk01/ns/symlink" "$(listing "$tmp")" \
    "$(printf '%s\n' other-project spawn-gate-other "${own##*/}" spawn-gate.def456 spawn-gate.fil123 spawn-gate.held01 spawn-gate.junk01 spawn-gate.live01 spawn-gate.lnk123 spawn-gate.ns0001 spawn-gate.toolong1 | LC_ALL=C sort | tr '\n' ' ')"
expect "live count & held notice" "$(grep -c 'kept 2 whose gate runs' "$work/out"):$(grep -c "kept $tmp/spawn-gate.held01: its gate is gone, but a process still uses it" "$work/out"):$(listing "$elsewhere")" "1:1:keep "
expect "backups keep newest 5 dumps + owner files" "$(listing "$backups")" \
    "missions-20261104T1126.sql pg-backup.state spawn-20261101-000000.dump spawn-20261101-010101.dump.gpg spawn-20261103-010101.dump spawn-20261104-010101.dump spawn-20261104T1401 spawn-20261105-010101.dump spawn-20261106-010101.dump spawn-20261107-010101.dump spawn-auto-20261101-000000.dump spawn-auto-20261102-000000.dump spawn-full-20261104T1216.dump "
expect "base cache & gate-pg pruned cleanly" "$(listing "$cache")|$(cat "$cache/a$hex_tail")|$(listing "$servers")|$(listing "$servers/a$hex_tail")" \
    "a$hex_tail d$hex_tail notes |solved|.e$hex_tail.Ef34Gh a$hex_tail a$hex_tail.lock c$hex_tail c$hex_tail.lock |ready "
ab=$(listing "$backups"); run || st=$?; expect "second run idempotent" "$(listing "$backups")" "$ab"

# 4. Wall-clock floor, dead holders cleanup, bad settings, stand-in catalog status (3=ok, 2=fail)
mkdir "$tmp/spawn-gate.four01"; touch -d '4 hours ago' "$tmp/spawn-gate.four01"
st=0; run SPAWN_MAINTENANCE_SCRATCH_AGE_MIN=180 SPAWN_GATE_WALL_CLOCK_MINUTES=300 || st=$?
expect "wall-clock keeps 4h unrecorded scratch" "$st:$(listing "$tmp" | tr ' ' '\n' | grep -c -e spawn-gate.four01 -e spawn-gate.live01)" "0:2"
st=0; run SPAWN_MAINTENANCE_SCRATCH_AGE_MIN=180 || st=$?
expect "180m prunes 4h unrecorded but keeps live01" "$st:$(listing "$tmp" | tr ' ' '\n' | grep -e spawn-gate.four01 -e spawn-gate.live01 | tr '\n' ' ')" "0:spawn-gate.live01 "

# shellcheck disable=SC2086
kill $holders 2>/dev/null || true; wait $holders 2>/dev/null || true; holders=""
st=0; run || st=$?
expect "gone holders pruned, own stays" "$st:$(listing "$tmp" | tr ' ' '\n' | grep -c -e spawn-gate.live01 -e spawn-gate.held01 || true):$(ls -d "$own")" "0:0:$own"

st=0; run SPAWN_MAINTENANCE_SCRATCH_AGE_MIN=old SPAWN_MAINTENANCE_KEEP_DUMPS=2 || st=$?
expect "bad age fails after other steps" "$st:$(listing "$backups" | grep -o 'spawn-2026110[0-9]-010101.dump ' | tr -d '\n')" "1:spawn-20261106-010101.dump spawn-20261107-010101.dump "
st=0; run SPAWN_MAINTENANCE_KEEP_DUMPS=all || st=$?
expect "bad keep count fails deleting nothing" "$st:$(listing "$backups" | grep -c 'spawn-2026110' || true)" "1:1"

standin=$work/standin; mkdir -p "$standin"
cp "$maintenance" "$(dirname "$maintenance")/disk.sh" "$standin/"
printf '#!/bin/sh\necho "stand-in $*"\nexit "${STANDIN_STATUS:-0}"\n' >"$standin/vacuum-catalogs.sh"
standin_run() { env HOME="$work/home" SPAWN_WORKSPACE_ROOT= TMPDIR="$tmp" SPAWN_BACKUP_DIR="$backups" XDG_CACHE_HOME="$work/.cache" "$@" sh "$standin/maintenance.sh" >"$work/out" 2>&1; }
st=0; standin_run SPAWN_MAINTENANCE_DRY_RUN=1 STANDIN_STATUS=3 || st=$?
expect "catalog backoff (3) ok for both URLs" "$st:$(grep '^stand-in ' "$work/out" | tr '\n' ' ')" "0:stand-in --url-var SPAWN_FLEET_TEST_DATABASE_URL stand-in --url-var SPAWN_TEST_DATABASE_URL "
st=0; standin_run SPAWN_MAINTENANCE_DRY_RUN=1 STANDIN_STATUS=2 || st=$?
expect "catalog refusal (2) fails & names var" "$st:$(grep -c 'catalogs: the step failed or was refused for SPAWN_TEST_DATABASE_URL' "$work/out")" "1:1"

# 5. Stale workspace archives & idle worker TTL cleanup
ws_base=$work/data
ws_root=$ws_base/ws
mkdir -p "$ws_root/agent_worker_old/ro" "$ws_root/agent_worker_recent_file" \
    "$ws_root/agent_worker_held" "$ws_root/agent_worker_fresh" \
    "$ws_root/agent_resident_ops" "$ws_root/agent_supervisor" "$ws_root/.transcripts" \
    "$ws_base/ws-archive-20261205/sub" "$ws_base/ws-archive-fresh" \
    "$ws_base/archive/ws-20261201" "$ws_base/archive/ws-fresh"
echo x >"$ws_root/agent_worker_old/ro/file"
chmod a-w "$ws_root/agent_worker_old/ro"
echo fresh >"$ws_root/agent_worker_recent_file/touch.txt"
echo lock >"$ws_root/agent_worker_held/lock"
ln -s "$elsewhere" "$ws_root/agent_worker_link"
stale "$ws_root/agent_worker_old/ro/file" "$ws_root/agent_worker_old/ro" "$ws_root/agent_worker_old" \
    "$ws_root/agent_worker_recent_file" "$ws_root/agent_worker_held/lock" "$ws_root/agent_worker_held" \
    "$ws_root/agent_resident_ops" "$ws_root/agent_supervisor" "$ws_root/.transcripts" \
    "$ws_root/agent_worker_link" "$ws_base/ws-archive-20261205/sub" "$ws_base/ws-archive-20261205" \
    "$ws_base/archive/ws-20261201"
( exec 3<"$ws_root/agent_worker_held/lock" && exec sleep 600 ) & ws_holder=$!
holders="$holders $ws_holder"
sleep 0.2

bw=$(listing "$ws_root"); bp=$(listing "$ws_base"); ba=$(listing "$ws_base/archive")
st=0; run SPAWN_WORKSPACE_ROOT="$ws_root" SPAWN_MAINTENANCE_DRY_RUN=1 || st=$?
expect "workspace dry run finds 3 stale dirs & deletes nothing" \
    "$st:$(grep -c '^maintenance: workspaces: would remove ' "$work/out"):$(listing "$ws_root")|$(listing "$ws_base")|$(listing "$ws_base/archive")" \
    "0:3:$bw|$bp|$ba"

st=0; run SPAWN_WORKSPACE_ROOT="$ws_root" SPAWN_MAINTENANCE_WORKSPACE_AGE_DAYS=bad || st=$?
expect "bad workspace age fails deleting nothing" "$st:$(listing "$ws_root")" "1:$bw"

st=0; run SPAWN_WORKSPACE_ROOT="$ws_root" || st=$?
expect "workspace real run prunes only stale archives + idle worker" \
    "$st:$(listing "$ws_root")|$(listing "$ws_base")|$(listing "$ws_base/archive")|$(listing "$elsewhere")" \
    "0:.transcripts agent_resident_ops agent_supervisor agent_worker_fresh agent_worker_held agent_worker_link agent_worker_recent_file |archive ws ws-archive-fresh |ws-fresh |keep "
expect "workspace held notice logged" "$(grep -c "workspaces: kept $ws_root/agent_worker_held" "$work/out")" "1"

kill "$ws_holder" 2>/dev/null || true; wait "$ws_holder" 2>/dev/null || true; holders=""
st=0; run SPAWN_WORKSPACE_ROOT="$ws_root" || st=$?
expect "released worker dir pruned on next run" "$st:$(listing "$ws_root")" \
    "0:.transcripts agent_resident_ops agent_supervisor agent_worker_fresh agent_worker_link agent_worker_recent_file "

echo "maintenance: all cases pass"
