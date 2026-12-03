#!/bin/sh
set -eu
: "${SPAWN_TEST_DATABASE_URL:?the database tests need SPAWN_TEST_DATABASE_URL; they do not skip}"
harness(){
echo "check-tests: harness: $*" >&2
exit 2
}
for tool in cargo psql od find du;do
command -v "$tool" >/dev/null 2>&1||harness "$tool is not installed"
done
controller=$(cd "$(dirname "$0")/../.."&&pwd)
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL"||harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
work=$(mktemp -d)
log=$work/log
scratch=$(mktemp -d)
db=""
cleanup(){
set +e
chmod -R u+rwX "$scratch" 2>/dev/null||true
rm -rf "$work" "$scratch"
if [ -n "$db" ];then
sh "$controller/scripts/blackbox/scenario-db.sh" drop "$db" >/dev/null 2>&1||true
fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM
name="check_tests_$$_$(od -An -N4 -tu4 /dev/urandom|tr -d ' ')"
sh "$controller/scripts/blackbox/scenario-db.sh" sweep "check_tests_" >/dev/null 2>&1||true
sh "$controller/scripts/blackbox/scenario-db.sh" sweep "spawn_db_" >/dev/null 2>&1||true
psql -d postgres -qtAc "create database $name" >/dev/null 2>"$log"||harness "cannot create the run's database: $(head -c 300 "$log")"
db=$name
schemas(){
psql -d "$db" -qtA -v ON_ERROR_STOP=1 -c "select nspname from pg_namespace
        where nspname not in ('public', 'information_schema') and nspname not like 'pg\\_%'
        order by nspname" 2>"$log"||harness "listing the schemas failed: $(head -c 300 "$log")"
}
in_public(){
psql -d "$db" -qtA -v ON_ERROR_STOP=1 -c "select 'relation ' || relname from pg_class where relnamespace = 'public'::regnamespace
        union all select 'function ' || proname from pg_proc where pronamespace = 'public'::regnamespace
        union all select 'type ' || typname from pg_type where typnamespace = 'public'::regnamespace
        order by 1" 2>"$log"||harness "listing public failed: $(head -c 300 "$log")"
}
schemas >"$work/schemas"
in_public >"$work/public"
if ! cargo test --quiet --workspace --no-run >"$log" 2>&1;then
grep -E '^error' -A5 "$log"|head -n 40
exit 1
fi
if ! SPAWN_TEST_DATABASE_URL="$server_url/$db${pg_url_query:+?$pg_url_query}" TMPDIR="$scratch" \
cargo test --quiet --workspace --no-fail-fast >"$log" 2>&1;then
awk -f "$controller/scripts/rsi/failed-tests.awk" "$log"
grep -E 'FAILED|panicked|^error' -A5 "$log"|head -n 40
exit 1
fi
added(){ printf '%s\n' "$2"|grep -vxF -f "$1"|grep .|head -n 12|tr '\n' ' ';}
leftover=""
left=$(find "$scratch" -mindepth 1 -maxdepth 1 -printf '%f\n'|LC_ALL=C sort)
if [ -n "$left" ];then
count=$(printf '%s\n' "$left"|grep -c .)
size=$(du -sh "$scratch"|cut -f1)
echo "FAILED leftover-scratch: a passing cargo test --workspace left $count entries ($size) in its TMPDIR, which every test removes whatever the name: $(printf '%s\n' "$left"|head -n 12|tr '\n' ' ')"
leftover=1
fi
now=$(schemas)
if [ -n "$(added "$work/schemas" "$now")" ];then
echo "FAILED leftover-schema: a passing cargo test --workspace left schemas in its test database, which every case drops whatever the name: $(added "$work/schemas" "$now")"
leftover=1
fi
now=$(in_public)
if [ -n "$(added "$work/public" "$now")" ];then
echo "FAILED leftover-public: a passing cargo test --workspace left objects in public of its test database: $(added "$work/public" "$now")"
leftover=1
fi
[ -z "$leftover" ]||exit 1
