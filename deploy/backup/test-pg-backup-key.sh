#!/usr/bin/env bash
# Offline key-file & Keep CREDENTIALS_DIRECTORY tests for deploy/backup/pg-backup.sh and lib.sh.
set -euo pipefail
umask 077

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=deploy/test-common.sh
. "$here/../test-common.sh"

work=$(mktemp -d "${TMPDIR:-/tmp}/test-pg-backup-key.XXXXXX")
trap 'rm_tree "$work"' EXIT

run() {
  local home=$1; shift; local -a vars=()
  while [ "$1" != -- ]; do vars+=("$1"); shift; done; shift
  status=0
  env -i PATH="$PATH" HOME="$home" SPAWN_ENV_FILE="$work/no-spawn.env" \
    SPAWN_R2_ENV_FILE="$work/no-r2.env" SPAWN_BACKUP_DIR="$home/backups" "${vars[@]}" \
    bash "$here/pg-backup.sh" "$@" >"$work/out" 2>&1 || status=$?
}
default_file() {
  local home=$1; shift
  env -i PATH="$PATH" HOME="$home" "$@" bash -c '. "$1"; printf "%s" "$SPAWN_BACKUP_KEY_FILE"' _ "$here/lib.sh"
}
made_up() { printf 'made-up-key-%s\n' "$1" >"$2"; chmod 600 "$2"; }

# 1. Default key resolution & precedence
h=$work/h1; mkdir -p "$h/.config/spawn" "$work/kd"
assert_eq "no key file -> backup.key" "$(default_file "$h")" "$h/.config/spawn/backup.key"
made_up a "$h/.config/spawn/backup.key"
assert_eq "backup.key only" "$(default_file "$h")" "$h/.config/spawn/backup.key"
made_up a "$h/.config/spawn/backup.key.k1"
assert_eq "backup.key.k1 beats backup.key" "$(default_file "$h")" "$h/.config/spawn/backup.key.k1"
assert_eq "explicit SPAWN_BACKUP_KEY_FILE kept" "$(default_file "$h" SPAWN_BACKUP_KEY_FILE="$work/e.key")" "$work/e.key"
assert_eq "SPAWN_BACKUP_KEY_DIR empty -> backup.key" "$(default_file "$h" SPAWN_BACKUP_KEY_DIR="$work/kd")" "$work/kd/backup.key"
made_up a "$work/kd/backup.key"; made_up a "$work/kd/backup.key.k1"
assert_eq "SPAWN_BACKUP_KEY_DIR k1 beats backup.key" "$(default_file "$h" SPAWN_BACKUP_KEY_DIR="$work/kd")" "$work/kd/backup.key.k1"

# 2. --init-key creates first key (600, 45 bytes) and refuses beside any key or dangling symlink
h=$work/h2; mkdir -p "$h"
run "$h" -- --init-key
check "--init-key creates mode-600 45-byte backup.key" bash -c '[ "$1" = 0 ] && [ "$(stat -c "%a %s" "$2")" = "600 45" ]' _ "$status" "$h/.config/spawn/backup.key"
run "$h" -- --init-key
check "--init-key again refused" bash -c '[ "$1" = 1 ] && grep -q "makes the first key only" "$2"' _ "$status" "$work/out"

for held in "backup.key.k1" "backup.key.k1 backup.key.k2" "backup.key.k2" "backup.key.copy"; do
  h=$work/h2-$(printf '%s' "$held" | tr -c 'a-z0-9.' -); mkdir -p "$h/.config/spawn"
  for n in $held; do made_up "$n" "$h/.config/spawn/$n"; done
  run "$h" -- --init-key
  check "--init-key beside ($held) refused" bash -c '[ "$1" = 1 ] && grep -q "makes the first key only" "$2"' _ "$status" "$work/out"
done

h=$work/h2-exp; mkdir -p "$h/keys" "$h/.config/spawn" "$h/tgt"
made_up b "$h/keys/backup.key.k2"
run "$h" SPAWN_BACKUP_KEY_FILE="$h/keys/mine.key" -- --init-key
assert_eq "--init-key explicit beside k2 refused" "$status" "1"
ln -s "$h/tgt/x" "$h/.config/spawn/backup.key"
run "$h" -- --init-key
check "--init-key refuses dangling backup.key symlink" bash -c '[ "$1" = 1 ] && [ -z "$(ls -A "$2")" ]' _ "$status" "$h/tgt"
ln -s "$h/tgt/y" "$h/keys/first.key"
run "$h" SPAWN_BACKUP_KEY_FILE="$h/keys/first.key" -- --init-key
check "--init-key refuses dangling explicit symlink" bash -c '[ "$1" = 1 ] && [ -z "$(ls -A "$2")" ]' _ "$status" "$h/tgt"

# 3. Backup run refuses extra key files other than k1's
for held in "backup.key.k1 backup.key.k2" "backup.key backup.key.k3" "backup.key.k1 backup.key.k1.copy"; do
  h=$work/h3-$(printf '%s' "$held" | tr -c 'a-z0-9.' -); mkdir -p "$h/.config/spawn"
  for n in $held; do made_up "$n" "$h/.config/spawn/$n"; done
  run "$h" --
  check "backup refused beside ($held)" bash -c '[ "$1" = 1 ] && grep -q "other than k1" "$2" && [ ! -e "$3/backups" ]' _ "$status" "$work/out" "$h"
done
for held in "backup.key" "backup.key.k1" "backup.key backup.key.k1"; do
  h=$work/h3ok-$(printf '%s' "$held" | tr -c 'a-z0-9.' -); mkdir -p "$h/.config/spawn"
  for n in $held; do made_up "$n" "$h/.config/spawn/$n"; done
  run "$h" --
  check "backup key check accepts ($held)" bash -c '[ "$1" != 0 ] && ! grep -q "other than k1" "$2"' _ "$status" "$work/out"
done

# 4. Keep Wave K3 CREDENTIALS_DIRECTORY precedence & fail-closed checks
cdir=$work/creds; h4=$work/h4; mkdir -p "$cdir" "$h4/.config/spawn"
made_up disk "$h4/.config/spawn/backup.key.k1"
assert_eq "empty CREDENTIALS_DIRECTORY falls back to disk k1" "$(default_file "$h4" CREDENTIALS_DIRECTORY="$cdir")" "$h4/.config/spawn/backup.key.k1"
printf 'keep-enc\n' >"$cdir/backup.encryption-key"; chmod 400 "$cdir/backup.encryption-key"
assert_eq "CREDENTIALS_DIRECTORY backup.encryption-key chosen" "$(default_file "$h4" CREDENTIALS_DIRECTORY="$cdir")" "$cdir/backup.encryption-key"
printf 'keep-k1\n' >"$cdir/backup.key.k1"; chmod 400 "$cdir/backup.key.k1"
assert_eq "CREDENTIALS_DIRECTORY backup.key.k1 wins" "$(default_file "$h4" CREDENTIALS_DIRECTORY="$cdir")" "$cdir/backup.key.k1"

r2_leg=$h4/.config/spawn/r2.env; cred_r2=$cdir/r2.credentials
printf 'SPAWN_R2_ENDPOINT=https://leg.ex\nSPAWN_R2_BUCKET=leg\nSPAWN_R2_ACCESS_KEY_ID=li\nSPAWN_R2_SECRET_ACCESS_KEY=ls\n' >"$r2_leg"; chmod 600 "$r2_leg"
printf 'SPAWN_R2_ENDPOINT=https://keep.ex/\nSPAWN_R2_BUCKET=keep\nSPAWN_R2_ACCESS_KEY_ID=ki\nSPAWN_R2_SECRET_ACCESS_KEY=ks\n' >"$cred_r2"; chmod 400 "$cred_r2"
check "load_r2 prefers Keep r2.credentials (0400)" env -i PATH="$PATH" HOME="$h4" CREDENTIALS_DIRECTORY="$cdir" SPAWN_R2_ENV_FILE="$r2_leg" \
  bash -c '. "$1"; PROG=t; load_r2; [ "$R2_BUCKET:$R2_ENDPOINT:$R2_ACCESS_KEY_ID:$R2_SECRET_ACCESS_KEY" = "keep:https://keep.ex:ki:ks" ]' _ "$here/lib.sh"
chmod 644 "$cred_r2"
check "load_r2 fails closed on mode 644" bash -c '! env -i PATH="$PATH" HOME="$1" CREDENTIALS_DIRECTORY="$2" SPAWN_R2_ENV_FILE="$3" bash -c ". \"\$1\"; PROG=t; load_r2" _ "$4" 2>/dev/null' _ "$h4" "$cdir" "$r2_leg" "$here/lib.sh"

cred_db=$cdir/spawn.database-url; printf 'postgres://keep@127.0.0.1/spawn_k\n' >"$cred_db"; chmod 400 "$cred_db"
check "load_live_url reads single-line Keep credential" env -i PATH="$PATH" HOME="$h4" CREDENTIALS_DIRECTORY="$cdir" \
  bash -c '. "$1"; PROG=t; load_live_url; [ "$LIVE_URL" = "postgres://keep@127.0.0.1/spawn_k" ]' _ "$here/lib.sh"
chmod 600 "$cred_db"; printf 'postgres://a@127.0.0.1/d\npostgres://b@127.0.0.1/d\n' >"$cred_db"; chmod 400 "$cred_db"
check "load_live_url rejects multi-line file" bash -c '! env -i PATH="$PATH" HOME="$1" CREDENTIALS_DIRECTORY="$2" bash -c ". \"\$1\"; PROG=t; load_live_url" _ "$3" 2>/dev/null' _ "$h4" "$cdir" "$here/lib.sh"
rm -f "$cred_db"; ln -s "$h4/.config/spawn/backup.key.k1" "$cred_db"
check "load_live_url rejects symlink" bash -c '! env -i PATH="$PATH" HOME="$1" CREDENTIALS_DIRECTORY="$2" bash -c ". \"\$1\"; PROG=t; load_live_url" _ "$3" 2>/dev/null' _ "$h4" "$cdir" "$here/lib.sh"

finish_suite "test-pg-backup-key"
