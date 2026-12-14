#!/usr/bin/env bash
# Tests for deploy/backup/pg-restore-drill.sh --file against a throwaway DB and docker.
set -euo pipefail
umask 077

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
# shellcheck source=scripts/pg-url.sh
. "$root/scripts/pg-url.sh"
# shellcheck source=deploy/test-common.sh
. "$here/../test-common.sh"

: "${SPAWN_TEST_DATABASE_URL:?SPAWN_TEST_DATABASE_URL is required}"
pg_url_export "$SPAWN_TEST_DATABASE_URL" || exit 2
case "${PGHOST-}" in /*) ;; *) echo "test-pg-restore-drill: needs socket URL" >&2; exit 2 ;; esac
image=${SPAWN_PG_IMAGE:-postgres:16-alpine}
real_docker=$(command -v docker || true); [ -n "$real_docker" ] || exit 2

work=$(mktemp -d "${TMPDIR:-/tmp}/test-pg-restore-drill.XXXXXX")
db="drill_test_$$_$RANDOM"; others=""
cleanup() {
  for id in $others; do "$real_docker" rm -f "$id" >/dev/null 2>&1 || true; done
  psql -XAtq -d postgres -c "drop database if exists $db with (force)" >/dev/null 2>&1 || true
  rm_tree "$work"
}
trap cleanup EXIT

psql -XAtq -v ON_ERROR_STOP=1 -d postgres -c "create database $db" >/dev/null
psql -XAtq -v ON_ERROR_STOP=1 -d "$db" >/dev/null <<'SQL'
create table spawn_events (id bigint primary key);
create table spawn_commands (id bigint primary key);
create table mission_missions (id bigint primary key);
create table mission_tasks (id bigint primary key);
insert into spawn_events select generate_series(1, 30);
insert into spawn_commands select generate_series(1, 4);
insert into mission_missions select generate_series(1, 2);
insert into mission_tasks select generate_series(1, 5);
SQL

"$real_docker" run --rm --network none -v "$PGHOST:/socket" -e PGPASSWORD "$image" \
  pg_dump -h /socket -p "$PGPORT" -U "$PGUSER" -Fc "$db" >"$work/spawn-20260101-000000.dump"
printf 'SPAWN_DATABASE_URL=%s/%s\n' "$(pg_url_server "$SPAWN_TEST_DATABASE_URL")" "$db" >"$work/spawn.env"
chmod 600 "$work/spawn.env"
drill() { SPAWN_ENV_FILE=$work/spawn.env SPAWN_PG_IMAGE=$image SPAWN_DRILL_TMPFS_SIZE=256m bash "$here/pg-restore-drill.sh" --file "$work/spawn-20260101-000000.dump"; }

# 1. Good dump restores, matches counts, removes container
rc=0; drill >"$work/out" 2>&1 || rc=$?
assert_eq "good dump rc=0" "$rc" "0"
assert_grep "ok line" "pg-restore-drill: ok: " "$work/out"
own=$(sed -n 's/.*restored into a throwaway .* container (\(spawn-restore-drill-[0-9a-f]*\)).*/\1/p' "$work/out")
check "own container removed" bash -c '[ -n "$1" ] && [ -z "$("$2" ps -aq --filter "name=^$1\$")" ]' _ "$own" "$real_docker"

# 2. Drill server restart during restore is refused
mkdir -p "$work/bin"
cat >"$work/bin/docker" <<EOF
#!/bin/sh
if [ "\$1" = exec ] && [ "\$2" = -i ] && [ "\$4" = psql ]; then
  for a in "\$@"; do
    if [ "\$a" = "create database spawn_drill" ]; then
      "$real_docker" restart "\$3" >/dev/null
      for _ in \$(seq 120); do "$real_docker" exec "\$3" pg_isready -q -h 127.0.0.1 -U postgres 2>/dev/null && break; sleep 0.5; done
    fi
  done
fi
exec "$real_docker" "\$@"
EOF
chmod 755 "$work/bin/docker"
rc=0; PATH="$work/bin:$PATH" drill >"$work/out" 2>&1 || rc=$?
check "restarted drill server refused" bash -c '[ "$1" -ne 0 ] && grep -q "the drill server restarted during the restore" "$2"' _ "$rc" "$work/out"

# 3. Concurrent running container kept; stale stopped removed; young stopped kept
exists() { [ -n "$("$real_docker" ps -aq --no-trunc --filter "id=$1")" ]; }
concurrent=$("$real_docker" run -d --rm --network none --label "spawn.restore-drill=concurrent" "$image" sleep 600)
stale=$("$real_docker" create --network none --label "spawn.restore-drill=stale" "$image" sleep 1)
others="$concurrent $stale"; sleep 2
SPAWN_DRILL_LEFTOVER_AGE=1 drill >"$work/out" 2>&1
check "running concurrent drill kept" exists "$concurrent"
check "stale stopped leftover removed" bash -c '! "$1" ps -aq --no-trunc --filter "id=$2" | grep -q .' _ "$real_docker" "$stale"
young=$("$real_docker" create --network none --label "spawn.restore-drill=young" "$image" sleep 1)
others="$others $young"
drill >"$work/out" 2>&1
check "young stopped leftover kept" exists "$young"

finish_suite "restore drill"
