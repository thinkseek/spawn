#!/bin/sh
# Check: candidate schema.sql migrates base's database (with sample live rows),
# applies idempotently over itself, preserves view reads, and matches a fresh
# schema's table columns. Exit: 0 pass/skipped, 1 fail, 2 harness failure.
set -eu
: "${SPAWN_TEST_DATABASE_URL:?check-schema-upgrade needs SPAWN_TEST_DATABASE_URL}"
controller=$(cd "$(dirname "$0")/../.." && pwd)
schema=crates/spawn-postgres/sql/schema.sql
candidate=$(pwd)
base=${SPAWN_BASELINE_TREE-}

harness() {
    echo "check-schema-upgrade: $*" >&2
    exit 2
}
if [ ! -f "$candidate/$schema" ]; then
    echo "check-schema-upgrade: the candidate has no $schema: nothing to check"
    exit 0
fi
if [ -z "$base" ] || [ ! -f "$base/$schema" ]; then
    echo "check-schema-upgrade: no base tree with $schema (SPAWN_BASELINE_TREE): nothing to check"
    exit 0
fi
command -v psql >/dev/null 2>&1 || harness "no psql"

# shellcheck source=scripts/pg-url.sh
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL" ||
    harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"

run="$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
db="check_schema_upgrade_$run"
fresh="${db}_fresh"
work=$(mktemp -d) || harness "mktemp failed"
made=""
made_fresh=""
cleanup() {
    set +e
    [ -z "$made" ] || sh "$controller/scripts/blackbox/scenario-db.sh" drop "$db" >/dev/null 2>&1 || true
    [ -z "$made_fresh" ] || sh "$controller/scripts/blackbox/scenario-db.sh" drop "$fresh" >/dev/null 2>&1 || true
    python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

sh "$controller/scripts/blackbox/scenario-db.sh" sweep "check_schema_upgrade_" >/dev/null 2>&1 || true
psql -X -d postgres -tA -c "create database $db" >/dev/null 2>"$work/create.err" ||
    harness "cannot create the scratch database: $(head -n 3 "$work/create.err")"
made=1

apply() {
    tree=$1
    target=${2:-$db}
    lib="$tree/crates/spawn-postgres/src/lib.rs"
    ordered=""
    if [ -f "$lib" ]; then
        ordered=$(sed -n '/^#\[cfg(test)\]/q; /^[[:space:]]*\/\//d; s/.*include_str!("\.\.\/sql\/\([^"]*\.sql\)").*/\1/p' "$lib")
    fi
    : >"$work/apply.sql"
    if [ -n "$ordered" ]; then
        printf '%s\n' "$ordered" >"$work/order.list"
        while IFS= read -r name; do
            [ -n "$name" ] || continue
            part="$tree/crates/spawn-postgres/sql/$name"
            [ -f "$part" ] || harness "lib.rs includes missing SQL file: $name"
            cat "$part" >>"$work/apply.sql"
            printf '\n' >>"$work/apply.sql"
        done <"$work/order.list"
    else
        cat "$tree/$schema" >>"$work/apply.sql"
        for part in "$tree/crates/spawn-postgres/sql/"*.sql; do
            [ -f "$part" ] && [ "$part" != "$tree/$schema" ] || continue
            printf '\n' >>"$work/apply.sql"
            cat "$part" >>"$work/apply.sql"
        done
    fi
    psql -X -q -d "$target" -1 -v ON_ERROR_STOP=1 -f "$work/apply.sql" >"$work/apply.out" 2>&1
}
columns() {
    psql -X -d "$1" -tA -c "select format('%s #%s %s %s %s', c.table_name,
            row_number() over (partition by c.table_name order by c.ordinal_position),
            c.column_name, c.data_type, c.is_nullable)
          from information_schema.columns c
          join information_schema.tables t on t.table_schema = c.table_schema and t.table_name = c.table_name
         where c.table_schema = current_schema() and t.table_type = 'BASE TABLE'
         order by c.table_name, c.ordinal_position"
}
reachable() { psql -X -d "$db" -tA -c 'select 1' >/dev/null 2>&1; }
said() { grep -E 'ERROR|FATAL|error' "$work/apply.out" | head -n 5 | sed 's/^/  /'; }
must_apply() { # <tree> <target-db> <harness-msg> <fail-msg>
    if ! apply "$1" "$2"; then
        reachable || harness "$3"
        echo "check-schema-upgrade: $4:"
        said
        exit 1
    fi
}

must_apply "$base" "$db" "server stopped answering while base schema applied" \
    "the base's own schema.sql does not apply to an empty database"

psql -X -q -d "$db" -v ON_ERROR_STOP=1 >"$work/rows.out" 2>&1 <<'SQL' || {
do $$
begin
    if to_regclass('spawn_events') is not null then
        insert into spawn_events (agent_id, session_id, execution_id, source, kind, session_seq, recorded_at_ms)
        values ('agent_check', 'session_check', 'exec_check', 'bridge',
                '{"name": "execution.started", "detail": {"engine": "claude", "workspace": "/w/check"}}', 1, 1000),
               ('agent_check', 'session_check', 'exec_check', 'bridge',
                '{"name": "execution.ended", "detail": {"cause": "exited", "exit_code": 0}}', 2, 2000);
    end if;
    if to_regclass('mission_missions') is not null and to_regclass('mission_tasks') is not null then
        insert into mission_missions (id, text, origin, created_at_ms, updated_at_ms)
        values (900001, 'check-schema-upgrade', 'check', 1000, 1000);
        insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, created_by, created_at_ms, updated_at_ms)
        values (900001, 'ephemeral', 'agent_check', 'session_check', 'a task', 'check', 1000, 1000);
    end if;
end
$$;
SQL
    reachable || harness "the server stopped answering while the rows were written"
    echo "check-schema-upgrade: the rows a live database holds cannot be written into the base's schema:"
    grep -E 'ERROR|error' "$work/rows.out" | head -n 5 | sed 's/^/  /'
    exit 1
}

must_apply "$candidate" "$db" "server stopped answering while candidate schema applied" \
    "the candidate's schema.sql cannot migrate the base's database (a deploy would refuse it the same way)"
must_apply "$candidate" "$db" "server stopped answering while candidate schema applied again" \
    "the candidate's schema.sql applied once but not over itself (applied twice: every start applies it)"

if [ -n "$(psql -X -d "$db" -tA -c "select to_regclass('agent_executions')")" ]; then
    ended=$(psql -X -d "$db" -tA -c "select count(*) from agent_executions
        where session_id = 'session_check' and execution_id = 'exec_check'
          and ended_at_ms = 2000 and started_at_ms = 1000" 2>"$work/read.err") || {
        reachable || harness "the server stopped answering"
        echo "check-schema-upgrade: reading agent_executions failed:"
        sed 's/^/  /' "$work/read.err"
        exit 1
    }
    [ "$ended" = 1 ] || { echo "check-schema-upgrade: migration lost execution (found $ended)"; exit 1; }
fi
if [ -n "$(psql -X -d "$db" -tA -c "select to_regclass('mission_tasks')")" ]; then
    tasks=$(psql -X -d "$db" -tA -c "select count(*) from mission_tasks where mission_id = 900001") ||
        harness "the server stopped answering"
    [ "$tasks" = 1 ] || { echo "check-schema-upgrade: migration lost task (found $tasks)"; exit 1; }
fi

psql -X -d postgres -tA -c "create database $fresh" >/dev/null 2>"$work/create.err" ||
    harness "cannot create the fresh database: $(head -n 3 "$work/create.err")"
made_fresh=1
must_apply "$candidate" "$fresh" "server stopped answering while candidate schema applied fresh" \
    "the candidate's schema.sql does not apply to an empty database"

columns "$db" >"$work/migrated.cols" 2>"$work/cols.err" || {
    reachable || harness "the server stopped answering"
    harness "reading the migrated columns failed: $(head -n 3 "$work/cols.err")"
}
columns "$fresh" >"$work/fresh.cols" 2>"$work/cols.err" ||
    harness "reading the fresh columns failed: $(head -n 3 "$work/cols.err")"
[ -s "$work/fresh.cols" ] || harness "the fresh database has no columns to compare"
if ! diff "$work/fresh.cols" "$work/migrated.cols" >"$work/cols.diff"; then
    echo "check-schema-upgrade: migrated columns differ from fresh (< fresh, > migrated):"
    grep -E '^[<>]' "$work/cols.diff" | head -n 10 | sed 's/^/  /'
    exit 1
fi
echo "check-schema-upgrade: the candidate's schema.sql migrates the base's database, and applies over itself; every table's columns are as a fresh database has them"
