#!/bin/sh
# VACUUM (ANALYZE) or VACUUM (FULL, ANALYZE) system catalogs of a test database.
# usage: vacuum-catalogs.sh [--url-var SPAWN_FLEET_TEST_DATABASE_URL|SPAWN_TEST_DATABASE_URL] [--full [--apply]]
# Refuses (exit 2) on live-DB collision or unknown live URL; backs off (exit 3) when other sessions exist.
set -u
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=scripts/pg-url.sh
. "$here/pg-url.sh"

say() { echo "maintenance: catalogs: $*"; }
refuse() { echo "maintenance: catalogs: refused: $*" >&2; exit 2; }
err_withheld() { echo "maintenance: catalogs: error: $1" >&2; withheld "$scratch/err" >&2; exit 1; }

url_var=SPAWN_FLEET_TEST_DATABASE_URL full=0 apply=0
while [ $# -gt 0 ]; do
    case $1 in
    --url-var) [ $# -ge 2 ] || refuse "--url-var needs a name"; url_var=$2; shift ;;
    --full) full=1 ;;
    --apply) apply=1 ;;
    *) refuse "usage: vacuum-catalogs.sh [--url-var SPAWN_FLEET_TEST_DATABASE_URL|SPAWN_TEST_DATABASE_URL] [--full [--apply]]" ;;
    esac
    shift
done
case $url_var in
SPAWN_FLEET_TEST_DATABASE_URL) what="the fleet's test database"; url=${SPAWN_FLEET_TEST_DATABASE_URL-} ;;
SPAWN_TEST_DATABASE_URL) what="the gates' test database"; url=${SPAWN_TEST_DATABASE_URL-} ;;
*) refuse "--url-var names SPAWN_FLEET_TEST_DATABASE_URL or SPAWN_TEST_DATABASE_URL, not $url_var" ;;
esac
[ "$apply" = 0 ] || [ "$full" = 1 ] || refuse "--apply is for --full (a plain VACUUM runs without it)"

env_file=${SPAWN_ENV_FILE:-${HOME:-}/.local/share/spawn-rsi/spawn.env}
env_value() {
    ev_value=""
    if [ -f "$env_file" ]; then
        ev_value=$(sed -n "s/^$1=//p" "$env_file" | tail -n 1)
        case $ev_value in
        \"*\") ev_value=${ev_value#\"} ev_value=${ev_value%\"} ;;
        \'*\') ev_value=${ev_value#\'} ev_value=${ev_value%\'} ;;
        esac
    fi
    printf '%s' "$ev_value"
}

[ -n "$url" ] || url=$(env_value "$url_var")
if [ -z "$url" ]; then say "skipped: $url_var is not set"; exit 0; fi
if [ "${SPAWN_MAINTENANCE_CATALOGS:-1}" = 0 ]; then say "skipped: SPAWN_MAINTENANCE_CATALOGS=0"; exit 0; fi

live_file=$(env_value SPAWN_DATABASE_URL)
live_env=${SPAWN_DATABASE_URL-}
[ -n "$live_env$live_file" ] ||
    refuse "no live database URL is known (SPAWN_DATABASE_URL, in the environment or spawn.env): nothing proves the URL is not the live database"

pg_url_parse "$url" || refuse "$url_var is not one postgres URL"
test_port=${pg_url_port:-5432} test_database=$pg_url_database test_host=$pg_url_host
[ -n "$test_database" ] || refuse "$url_var names no database"
for live in "$live_env" "$live_file"; do
    [ -n "$live" ] || continue
    pg_url_parse "$live" || refuse "a live SPAWN_DATABASE_URL cannot be read, so it cannot be told apart"
    [ "${pg_url_port:-5432}" != "$test_port" ] || refuse "$url_var names the live database's port (the live server's cluster)"
    [ "$pg_url_database" != "$test_database" ] || refuse "$url_var names the live database's name"
done

withheld() {
    awk -v host="$test_host" -v port="$test_port" -v db="$test_database" '
        function swap(text, from, to,    at, out) {
            if (from == "") return text
            out = ""
            while ((at = index(text, from)) > 0) {
                out = out substr(text, 1, at - 1) to; text = substr(text, at + length(from))
            }
            return out text
        }
        { line = swap($0, host, "<host>"); line = swap(line, db, "<database>"); print swap(line, port, "<port>") }
    ' "$1" | head -n 5
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/vacuum-catalogs.XXXXXX") || {
    echo "maintenance: catalogs: error: no scratch directory" >&2; exit 1
}
trap 'rm -f "$scratch/err" "$scratch/out" "$scratch/before"; rmdir "$scratch"' EXIT
pg_url_export "$url" || exit 1
PGDATABASE=$test_database
if [ "$full" = 1 ]; then lock_timeout=5s; else lock_timeout=60s; fi
PGOPTIONS="${PGOPTIONS:+$PGOPTIONS }-c lock_timeout=$lock_timeout"
export PGDATABASE PGOPTIONS
q() { psql -X -qtA -v ON_ERROR_STOP=1 "$@" 2>"$scratch/err"; }

catalogs="select c.oid from pg_class c where c.relnamespace = 'pg_catalog'::regnamespace and c.relkind = 'r' and not c.relisshared"
size_sql="select coalesce(sum(pg_total_relation_size(oid)), 0) from ($catalogs) x"
list_sql="select string_agg(format('pg_catalog.%I', c.relname), ', ' order by c.relname) from pg_class c where c.oid in ($catalogs)"
each_sql="select c.relname || ' ' || pg_total_relation_size(c.oid) from pg_class c where c.oid in ($catalogs) order by c.relname"
others_sql="select count(*) from pg_stat_activity where datname = current_database()
            and pid <> pg_backend_pid() and usename is not null
            and coalesce(backend_type, 'client backend') = 'client backend'"

if ! before=$(q -c "$size_sql") || ! tables=$(q -c "$list_sql"); then
    err_withheld "the test database cannot be read:"
fi
count=$(printf '%s\n' "$tables" | tr ',' '\n' | grep -c .)
mb() { echo $((($1 + 524287) / 1048576)); }
size() { if [ "$1" -ge 1048576 ]; then echo "$(mb "$1") MB"; else echo "$((($1 + 512) / 1024)) kB"; fi; }

backs_off() {
    others=$(q -c "$others_sql") || err_withheld "pg_stat_activity cannot be read:"
    if [ "$others" != 0 ]; then
        say "backed off: $others other session(s) on $what; nothing vacuumed (run again when it is quiet)"
        exit 3
    fi
}

if [ "$full" = 0 ]; then
    if [ "${SPAWN_MAINTENANCE_DRY_RUN:-0}" = 1 ]; then
        say "would vacuum $count catalogs of $what ($(mb "$before") MB) (dry run)"; exit 0
    fi
    backs_off
    q -c "VACUUM (ANALYZE) $tables" >"$scratch/out" || err_withheld "VACUUM failed:"
    if grep -q 'WARNING' "$scratch/err"; then err_withheld "some catalogs were not vacuumed:"; fi
    after=$(q -c "$size_sql") || after=$before
    say "vacuumed $count catalogs of $what: $(mb "$before") MB before, $(mb "$after") MB after (space made reusable; nothing dropped)"
    exit 0
fi

q -c "$each_sql" >"$scratch/before" || err_withheld "the catalogs' sizes cannot be read:"
if [ "$apply" = 0 ]; then
    while read -r name bytes; do say "  $name: $(size "$bytes")"; done <"$scratch/before"
    say "would VACUUM (FULL, ANALYZE) $count catalogs of $what, $(mb "$before") MB now (dry run: --apply runs it; it removes no row)"
    exit 0
fi
backs_off
q -c "VACUUM (FULL, ANALYZE) $tables" >"$scratch/out" ||
    err_withheld "VACUUM FULL failed (nothing is lost: a catalog not rewritten is as it was):"
if grep -q 'WARNING' "$scratch/err"; then err_withheld "some catalogs were not rewritten:"; fi
q -c "$each_sql" | while read -r name bytes; do
    was=$(awk -v n="$name" '$1 == n { print $2 }' "$scratch/before")
    say "  $name: $(size "${was:-0}") -> $(size "$bytes")"
done
after=$(q -c "$size_sql") || after=$before
say "VACUUM (FULL, ANALYZE) of $count catalogs of $what: $(mb "$before") MB before, $(mb "$after") MB after (no row removed)"
