#!/bin/sh
# Drop a test database (or sweep aged leftovers by prefix) and its cluster-wide logins.
# usage: sh scripts/blackbox/scenario-db.sh drop <database> | sweep <prefix>
# Honors SPAWN_PSQL, SPAWN_SCENARIO_DB_DROP_SECS (1..3600, default 60),
# SPAWN_SCENARIO_DB_SWEEP_MINUTES (default 180). Never touches port 15433.
set -u

here=$(cd "$(dirname "$0")/../.." && pwd)
sql_file=$here/scripts/blackbox/drop-logins.sql
psql_command=${SPAWN_PSQL:-psql}

usage() { echo "usage: scenario-db.sh drop <database> | sweep <prefix>" >&2; exit 2; }
[ "$#" -eq 2 ] || usage
action=$1 name=$2
case "$name" in *[!A-Za-z0-9_]*) echo "scenario-db: not a plain name: $name" >&2; exit 2 ;; esac
case "$action" in
drop) [ -n "$name" ] || usage ;;
sweep) ;;
*) usage ;;
esac
if [ "${PGPORT-}" = 15433 ]; then
    echo "$action $name: skipped: port 15433 is the live server"
    exit 0
fi

drop_secs=${SPAWN_SCENARIO_DB_DROP_SECS:-60}
case "$drop_secs" in '' | *[!0-9]* | 0*)
    echo "scenario-db: SPAWN_SCENARIO_DB_DROP_SECS is a whole number of seconds from 1 to 3600, not '$drop_secs'" >&2
    exit 2 ;;
esac
[ "$drop_secs" -le 3600 ] || {
    echo "scenario-db: SPAWN_SCENARIO_DB_DROP_SECS is a whole number of seconds from 1 to 3600, not '$drop_secs'" >&2
    exit 2
}
bound="set statement_timeout = '${drop_secs}s'"
sql=$(cat "$sql_file") || exit 1

if [ "$action" = drop ]; then
    # shellcheck disable=SC2086
    if ! dropped=$($psql_command -X -d postgres -tAq -c "$bound" -c "drop database if exists $name with (force)" 2>&1); then
        echo "scenario-db: could not drop database $name: $(printf '%s\n' "$dropped" | tail -n 1)" >&2
    fi
    database=$name prefix=""
else
    database="" prefix=$name
    minutes=${SPAWN_SCENARIO_DB_SWEEP_MINUTES:-180}
    case "$minutes" in
    *[!0-9]*)
        echo "scenario-db: SPAWN_SCENARIO_DB_SWEEP_MINUTES is a whole number of minutes, not '$minutes': no database is swept" >&2
        minutes="" ;;
    esac
    if [ -n "$prefix" ] && [ -n "$minutes" ]; then
        # shellcheck disable=SC2086
        leftovers=$($psql_command -X -d postgres -tAq -c "$bound" -c \
            "select d.datname from pg_database d
              where starts_with(d.datname, '$prefix')
                and d.datname not in ('postgres', 'template0', 'template1', 'spawn_test')
                and not exists (select 1 from pg_stat_activity a where a.datname = d.datname)
                and (pg_stat_file('base/' || d.oid || '/PG_VERSION', true)).modification
                    <= now() - make_interval(mins => $minutes)" 2>/dev/null) || {
            echo "scenario-db: sweep $prefix: cannot read the age of its databases: no database is swept" >&2
            leftovers=""
        }
        set -f
        for left in $leftovers; do
            case "$left" in
            *[!A-Za-z0-9_]*) ;;
            *)
                # shellcheck disable=SC2086
                dropped=$($psql_command -X -d postgres -tAq -c "$bound" -c "drop database if exists $left" 2>&1) ||
                    echo "scenario-db: could not drop database $left: $(printf '%s\n' "$dropped" | tail -n 1)" >&2 ;;
            esac
        done
        set +f
    fi
fi

# shellcheck disable=SC2086
output=$($psql_command -X -d postgres -tAq -c "$bound" \
    -c "select set_config('spawn_logins.database', '$database', false) is null,
               set_config('spawn_logins.prefix', '$prefix', false) is null" \
    -c "$sql" \
    -c "select 'result: ' || current_setting('spawn_logins.result', true)" 2>&1)
result=$(printf '%s\n' "$output" | sed -n 's/^result: //p' | tail -n 1)
case "$result" in
"dropped "* | "skipped: "*) echo "$action $name: $result"; exit 0 ;;
esac
echo "scenario-db: $action $name failed:" >&2
printf '%s\n' "$output" | tail -n 5 >&2
exit 1
