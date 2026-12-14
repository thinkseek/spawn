#!/usr/bin/env bash
# Throwaway-PG contract suite for scripts/vacuum-catalogs.sh.
set -euo pipefail
umask 077

here=$(cd "$(dirname "$0")" && pwd)
PROG=test-vacuum-catalogs
pg_bin=${PG_BIN:-/usr/lib/postgresql/16/bin}
for tool in "$pg_bin/initdb" "$pg_bin/pg_ctl"; do [ -x "$tool" ] || { echo "$PROG: no $tool (PG_BIN)" >&2; exit 2; }; done
command -v psql >/dev/null || { echo "$PROG: no psql" >&2; exit 2; }
# shellcheck source=deploy/test-common.sh
. "$here/../deploy/test-common.sh"

real_home=$(cd "$(getent passwd "$(id -u)" | cut -d: -f6)" && pwd -P)
scratch=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/vacuum-catalogs-test.XXXXXX")" && pwd -P)
case "$scratch/" in "$real_home"/*) rmdir "$scratch"; echo "$PROG: scratch in real home" >&2; exit 2 ;; esac
fake_home=$scratch/home; mkdir -m 700 "$fake_home"
cleanup() { "$pg_bin/pg_ctl" -D "$scratch/data" -m immediate stop >/dev/null 2>&1 || true; rm_tree "$scratch"; }
trap cleanup EXIT
export HOME=$fake_home XDG_CONFIG_HOME=$fake_home/.config XDG_CACHE_HOME=$fake_home/.cache
guard_scratch_home "$scratch" "$real_home" HOME
unset SPAWN_DATABASE_URL SPAWN_FLEET_TEST_DATABASE_URL SPAWN_ENV_FILE SPAWN_MAINTENANCE_DRY_RUN \
  SPAWN_MAINTENANCE_CATALOGS PGHOST PGPORT PGDATABASE PGUSER PGPASSWORD PGOPTIONS

port=$((20000 + RANDOM % 20000)); socket=$scratch/sock; mkdir -m 700 "$socket"
"$pg_bin/initdb" -D "$scratch/data" -A trust -U drill_admin >/dev/null
"$pg_bin/pg_ctl" -D "$scratch/data" -l "$scratch/pg.log" -w -o "-k $socket -p $port -c listen_addresses=''" start >/dev/null
enc_socket=${socket//\//%2F}; database=fleet_catalog_test
admin() { psql -X -qtA -v ON_ERROR_STOP=1 -h "$socket" -p "$port" -U drill_admin "$@"; }
admin -d postgres -c "create role fleet_login login" -c "create role other_login login" -c "create database $database owner fleet_login" >/dev/null
admin -d "$database" -c "grant connect on database $database to other_login" >/dev/null

fleet_url="postgres://fleet_login@$enc_socket:$port/$database"
other_url="postgres://other_login@$enc_socket:$port/$database"
live_elsewhere="postgres://live@$enc_socket:$((port + 1))/live_db"
last_vacuum() { admin -d "$database" -c "select coalesce(last_vacuum::text,'never') from pg_stat_all_tables where relid='pg_catalog.pg_class'::regclass"; }
schemas() { admin -d "$database" -c "select count(*) from pg_namespace"; }
catalog_bytes() { admin -d "$database" -c "select sum(pg_total_relation_size(oid)) from pg_class where relnamespace='pg_catalog'::regnamespace and relkind='r' and not relisshared"; }
catalog_rows() {
  admin -d "$database" -c "select relname from pg_class where relnamespace='pg_catalog'::regnamespace and relkind='r' and not relisshared and relname not in ('pg_statistic','pg_statistic_ext_data') order by relname" |
    while read -r n; do printf '%s %s\n' "$n" "$(admin -d "$database" -c "select count(*) from pg_catalog.$n")"; done
}
withheld() { ! grep -qF -e "$port" -e "$database" "$out"; }
step() {
  local vars=(); while [ $# -gt 0 ] && [ "$1" != -- ]; do vars+=("$1"); shift; done
  [ $# -eq 0 ] || shift; guard_scratch_home "$scratch" "$real_home" HOME
  out=$scratch/out; set +e; (for v in "${vars[@]}"; do export "${v?}"; done; exec sh "$here/vacuum-catalogs.sh" "$@") >"$out" 2>&1; status=$?; set -e
}

# 1-4: skip unset, refuse unknown live URL / live port / live db name, dry-run
step HOME="$HOME" PATH="$PATH"
check "1: unset URL skipped" bash -c '[ "$1" -eq 0 ] && grep -q "skipped: SPAWN_FLEET_TEST_DATABASE_URL is not set" "$2"' _ "$status" "$out"
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url"
check "2: no live URL refused (rc=2)" bash -c '[ "$1" -eq 2 ] && grep -q "no live database URL is known" "$2" && [ "$3" = never ]' _ "$status" "$out" "$(last_vacuum)"

mkdir -p "$fake_home/.local/share/spawn-rsi"
printf 'SPAWN_DATABASE_URL="postgres://live@%s:%s/live_db"\n' "$enc_socket" "$port" >"$fake_home/.local/share/spawn-rsi/spawn.env"
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url"
check "3a: live port refused & withheld" bash -c '[ "$1" -eq 2 ] && grep -q "names the live database'\''s port" "$2"' _ "$status" "$out" && check "3a withheld" withheld
printf 'SPAWN_DATABASE_URL=%s\n' "$live_elsewhere" >"$fake_home/.local/share/spawn-rsi/spawn.env"
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url" SPAWN_DATABASE_URL="postgres://live@$enc_socket:$((port + 2))/$database"
check "3b: live db name refused & withheld" bash -c '[ "$1" -eq 2 ] && grep -q "names the live database'\''s name" "$2" && [ "$3" = never ]' _ "$status" "$out" "$(last_vacuum)" && check "3b withheld" withheld

step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url" SPAWN_MAINTENANCE_DRY_RUN=1
check "4: dry-run vacuums nothing" bash -c '[ "$1" -eq 0 ] && grep -qE "would vacuum [0-9]+ catalogs .* \(dry run\)" "$2" && [ "$3" = never ]' _ "$status" "$out" "$(last_vacuum)"

# 5-8: owner vacuum, non-owner & unreachable failures (withheld), bad flags, SPAWN_TEST_DATABASE_URL from spawn.env
{ echo "set client_min_messages = warning;"
  for n in $(seq 1 300); do printf 'create schema churn_%s; create table churn_%s.t (a int, b text); drop schema churn_%s cascade;\n' "$n" "$n" "$n"; done
} | psql -X -q -v ON_ERROR_STOP=1 -h "$socket" -p "$port" -U fleet_login -d "$database" >/dev/null
psql -X -q -v ON_ERROR_STOP=1 -h "$socket" -p "$port" -U fleet_login -d "$database" -c "create schema spawn_test_4242_kept; create table spawn_test_4242_kept.t (a int)" >/dev/null
before=$(schemas)
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url"
check "5: owner vacuums catalogs & keeps schemas/tables" bash -c '[ "$1" -eq 0 ] && grep -qE "vacuumed [0-9]+ catalogs .*\(space made reusable; nothing dropped\)" "$2" && [ "$3" != never ] && [ "$4" = "$5" ] && [ "$6" = 0 ]' _ "$status" "$out" "$(last_vacuum)" "$(schemas)" "$before" "$(admin -d "$database" -c 'select count(*) from spawn_test_4242_kept.t')"
check "5: withheld" withheld

step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$other_url"
check "6a: non-owner exits 1 & withheld" bash -c '[ "$1" -eq 1 ] && grep -q "some catalogs were not vacuumed" "$2"' _ "$status" "$out" && check "6a withheld" withheld
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="postgres://fleet_login@$enc_socket%2Fnone:$port/$database"
check "6b: unreachable exits 1 & withheld" bash -c '[ "$1" -eq 1 ] && grep -q "the test database cannot be read" "$2"' _ "$status" "$out" && check "6b withheld" withheld

step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url" -- --url-var SPAWN_DATABASE_URL
check "7a: bad --url-var exits 2" bash -c '[ "$1" -eq 2 ] && grep -q "names SPAWN_FLEET_TEST_DATABASE_URL or SPAWN_TEST_DATABASE_URL" "$2"' _ "$status" "$out"
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url" -- --apply
check "7b: --apply without --full exits 2" test "$status" -eq 2

printf 'SPAWN_DATABASE_URL=%s\nSPAWN_TEST_DATABASE_URL="%s"\n' "$live_elsewhere" "$fleet_url" >"$fake_home/.local/share/spawn-rsi/spawn.env"
bv=$(last_vacuum); sleep 1
step HOME="$HOME" PATH="$PATH" -- --url-var SPAWN_TEST_DATABASE_URL
check "8: gates test db vacuumed from spawn.env" bash -c '[ "$1" -eq 0 ] && grep -q "vacuumed [0-9]* catalogs of the gates'\'' test database" "$2" && [ "$3" != "$4" ]' _ "$status" "$out" "$(last_vacuum)" "$bv"
printf 'SPAWN_DATABASE_URL=%s\n' "$live_elsewhere" >"$fake_home/.local/share/spawn-rsi/spawn.env"

# 9-10: bloat, backoff on active session (rc=3), --full dry-run vs --full --apply shrinks >50%
{ echo "set client_min_messages = warning;"
  for n in $(seq 1 1500); do printf 'create schema b_%s; create table b_%s.t (a int primary key, b text, c jsonb, d timestamptz, e int, f int, g text, h text, i bigint, j bigint, k bool, l bool); create view b_%s.v as select * from b_%s.t; create function b_%s.f(x int) returns int language sql as $$ select x + 1 $$;\n' "$n" "$n" "$n" "$n" "$n"; done
  for n in $(seq 1 1500); do printf 'drop schema b_%s cascade;\n' "$n"; done
} | psql -X -q -v ON_ERROR_STOP=1 -h "$socket" -p "$port" -U fleet_login -d "$database" >/dev/null

psql -X -q -h "$socket" -p "$port" -U other_login -d "$database" -c "select pg_sleep(60)" >"$scratch/sleeper.out" 2>&1 & sleeper=$!
for _ in $(seq 1 50); do [ "$(admin -d "$database" -c "select count(*) from pg_stat_activity where usename='other_login'")" = 1 ] && break; sleep 0.1; done
bv=$(last_vacuum); bb=$(catalog_bytes)
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url"
check "9a: plain backs off (rc=3)" bash -c '[ "$1" -eq 3 ] && grep -q "backed off: 1 other session(s)" "$2" && [ "$3" = "$4" ]' _ "$status" "$out" "$(last_vacuum)" "$bv"
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url" -- --full --apply
check "9b: --full --apply backs off (rc=3)" bash -c '[ "$1" -eq 3 ] && [ "$2" = "$3" ]' _ "$status" "$(catalog_bytes)" "$bb"
admin -d "$database" -c "select pg_terminate_backend(pid) from pg_stat_activity where usename='other_login'" >/dev/null; wait "$sleeper" 2>/dev/null || true
for _ in $(seq 1 50); do [ "$(admin -d "$database" -c "select count(*) from pg_stat_activity where usename='other_login'")" = 0 ] && break; sleep 0.1; done

rb=$(catalog_rows); bb=$(catalog_bytes)
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url" -- --full
check "10a: --full dry-run rewrites nothing" bash -c '[ "$1" -eq 0 ] && grep -qE "^maintenance: catalogs:   pg_attribute: [0-9]+ (MB|kB)$" "$2" && [ "$3" = "$4" ]' _ "$status" "$out" "$(catalog_bytes)" "$bb"
step HOME="$HOME" PATH="$PATH" SPAWN_FLEET_TEST_DATABASE_URL="$fleet_url" -- --full --apply
ba=$(catalog_bytes)
check "10b: --full --apply shrinks >50% & keeps rows/tables" bash -c '[ "$1" -eq 0 ] && [ "$2" -lt $(( $3 / 2 )) ] && [ "$4" = "$5" ] && [ "$6" = 0 ] && grep -qE "VACUUM \(FULL, ANALYZE\) of [0-9]+ catalogs .*\(no row removed\)" "$7"' _ "$status" "$ba" "$bb" "$(catalog_rows)" "$rb" "$(admin -d "$database" -c 'select count(*) from spawn_test_4242_kept.t')" "$out"
check "10b withheld" withheld

if [ "$failures" -gt 0 ]; then echo "$PROG: $failures check(s) failed"; exit 1; fi
echo "$PROG: all cases pass"
