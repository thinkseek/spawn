#!/bin/sh
# Create the fleet's private PostgreSQL 16 test cluster under $FLEET_PG (Unix socket only).
set -eu

pg_bin=${PG_BIN:-/usr/lib/postgresql/16/bin}
root=${FLEET_PG:-$HOME/.local/share/spawn-rsi/fleet-pg}
url_file=${FLEET_PG_URL_FILE:-$HOME/.config/spawn/fleet-test-database.url}
admin_file=${FLEET_PG_ADMIN_FILE:-$HOME/.config/spawn/fleet-test-admin.pw}
port=${FLEET_PG_PORT:-5442}
case ${FLEET_PG_SUPERUSER:-0} in
1) superuser=superuser ;;
0) superuser=nosuperuser ;;
*) echo "fleet-test-db: FLEET_PG_SUPERUSER is 0 or 1" >&2 && exit 1 ;;
esac

die() { echo "fleet-test-db: $*" >&2; exit 1; }

[ -x "$pg_bin/initdb" ] || die "no PostgreSQL 16 at $pg_bin (PG_BIN)"
umask 077
mkdir -p "$root/sock" "$(dirname "$url_file")" "$(dirname "$admin_file")"
chmod 700 "$root" "$root/sock"

if [ -f "$root/data/PG_VERSION" ]; then
    [ -f "$url_file" ] || die "$root/data exists but $url_file does not; remove $root to start over"
    echo "fleet-test-db: $root/data exists; nothing to do"
    exit 0
fi
[ ! -e "$admin_file" ] || die "$admin_file exists but $root/data does not; remove it to start over"

password() { od -An -N24 -tx1 /dev/urandom | tr -d ' \n'; }
password >"$admin_file"
fleet_password=$(password)

"$pg_bin/initdb" -D "$root/data" -U spawn_fleet_admin --pwfile="$admin_file" \
    --auth-local=scram-sha-256 --auth-host=reject -E UTF8 --locale=C.UTF-8 >/dev/null
cat >>"$root/data/postgresql.conf" <<EOF

# deploy/fleet-test-db.sh: the fleet's test server.
listen_addresses = ''
port = $port
unix_socket_directories = '$root/sock'
unix_socket_permissions = 0700
fsync = off
synchronous_commit = off
full_page_writes = off
max_connections = 200
shared_buffers = 256MB
EOF

"$pg_bin/pg_ctl" -D "$root/data" -l "$root/setup.log" -w start >/dev/null
stop() { "$pg_bin/pg_ctl" -D "$root/data" -m fast -w stop >/dev/null; }
if ! PGPASSWORD=$(cat "$admin_file") "$pg_bin/psql" -X -q -v ON_ERROR_STOP=1 \
    -h "$root/sock" -p "$port" -U spawn_fleet_admin -d postgres <<EOF
create role spawn_fleet login $superuser createdb createrole noreplication nobypassrls
    password '$fleet_password';
create database spawn_fleet_test owner spawn_fleet;
grant execute on function pg_stat_file(text, boolean) to spawn_fleet;
grant pg_signal_backend to spawn_fleet;
EOF
then
    stop
    die "creating the login and the database failed (above)"
fi
stop

socket=$(printf '%s' "$root/sock" | sed 's|%|%25|g; s|/|%2F|g')
printf 'postgres://spawn_fleet:%s@%s:%s/spawn_fleet_test?sslmode=disable\n' \
    "$fleet_password" "$socket" "$port" >"$url_file"
chmod 600 "$url_file" "$admin_file"
echo "fleet-test-db: cluster in $root/data, URL in $url_file; install the unit (see this script's header)"
