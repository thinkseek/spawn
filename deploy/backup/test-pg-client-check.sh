#!/usr/bin/env bash
# Offline tests for deploy/backup/pg-client-check.sh (issue #348).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
check_sh=$here/pg-client-check.sh
# shellcheck source=deploy/test-common.sh
. "$here/../test-common.sh"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-pg-client-check.XXXXXX")
trap 'rm_tree "$scratch"' EXIT

make_pg() {
  local dir=$1 ver=$2 t; mkdir -p "$dir"
  for t in pg_dump pg_restore psql; do mk_exec "$dir/$t" "#!/bin/sh
echo \"\$(basename \"\$0\") (PostgreSQL) $ver\""; done
}
run_chk() {
  local -a ev=(); while [ "$#" -gt 0 ] && [ "$1" != -- ]; do ev+=("$1"); shift; done; [ "$#" -gt 0 ] && shift
  rc=0; env "${ev[@]}" bash "$check_sh" "$@" >"$scratch/out" 2>"$scratch/err" || rc=$?
}

make_pg "$scratch/pg17" '17.5'
make_pg "$scratch/pg17d" '17.5 (Debian 17.5-1.pgdg12+1)'
make_pg "$scratch/pg16" '16.4'
make_pg "$scratch/pg15" '15.10'
make_pg "$scratch/pg18" '18.0'
mkdir -p "$scratch/partial" "$scratch/empty"
mk_exec "$scratch/partial/pg_dump" '#!/bin/sh
echo "pg_dump (PostgreSQL) 17.5"'
mk_exec "$scratch/partial/psql" '#!/bin/sh
echo "psql (PostgreSQL) 17.5"'

for row in \
  "PG 17.5 passes|SPAWN_BACKUP_PG_BIN=$scratch/pg17|0|out|PostgreSQL client major >= 17 verified" \
  "PG 17.5 Debian passes|SPAWN_BACKUP_PG_BIN=$scratch/pg17d|0|out|pg_dump major 17 ok" \
  "PG 16.4 fails rc=2|SPAWN_BACKUP_PG_BIN=$scratch/pg16|2|err|require major >= 17" \
  "PG 15 fails rc=2|SPAWN_BACKUP_PG_BIN=$scratch/pg15|2|err|" \
  "PG 18 passes|SPAWN_BACKUP_PG_BIN=$scratch/pg18|0|out|" \
  "MIN_MAJOR=18 fails PG17|SPAWN_BACKUP_PG_BIN=$scratch/pg17 SPAWN_BACKUP_PG_MIN_MAJOR=18|2|err|require major >= 18" \
  "non-int MIN_MAJOR fails|SPAWN_BACKUP_PG_BIN=$scratch/pg17 SPAWN_BACKUP_PG_MIN_MAJOR=bad|2|err|" \
  "missing pg_restore fails|SPAWN_BACKUP_PG_BIN=$scratch/partial|2|err|pg_restore" \
  "nonexistent dir fails|SPAWN_BACKUP_PG_BIN=$scratch/no-such|2|err|"; do
  IFS='|' read -r lbl envs wrc stream needle <<<"$row"
  # shellcheck disable=SC2206
  ev=($envs); run_chk "${ev[@]}" --
  assert_eq "$lbl" "$rc" "$wrc"
  [ -z "$needle" ] || assert_grep "$lbl msg" "$needle" "$scratch/$stream"
done

make_pg "$scratch/disc/usr/lib/postgresql/17/bin" '17.2'
make_pg "$scratch/disc/usr/lib/postgresql/16/bin" '16.9'
run_chk "SPAWN_PG_VERSIONED_GLOBS=$scratch/disc/usr/lib/postgresql/*/bin" "PATH=$scratch/empty:/usr/bin:/bin" --
assert_eq "glob discovery selects PG17" "$rc" "0"
assert_grep "glob discovery names 17/bin" "in $scratch/disc/usr/lib/postgresql/17/bin" "$scratch/out"

make_pg "$scratch/old/usr/pgsql-16/bin" '16.9'
run_chk "SPAWN_PG_VERSIONED_GLOBS=$scratch/old/usr/pgsql-*/bin" "PATH=$scratch/empty:/usr/bin:/bin" --
assert_eq "glob discovery rejects PG16-only" "$rc" "2"

repo_root=$(cd "$here/../.." && pwd)
wired=0
for u in spawn-backup-verify.service spawn-backup-restore-drill.service \
  spawn-backup-restore-drill-controllers.service spawn-backup-restore-drill-missions.service \
  spawn-backup-restore-drill-sync.service spawn-backup-restore-drill-transcripts.service; do
  grep -q "ExecStartPre=.*deploy/backup/pg-client-check.sh" "$repo_root/deploy/systemd/$u" && wired=$((wired + 1))
done
assert_eq "all 6 backup units wire pg-client-check.sh" "$wired" "6"

finish_suite "test-pg-client-check"
