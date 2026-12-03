#!/bin/sh
set -eu
: "${SPAWN_TEST_DATABASE_URL:?the black-box scenarios need SPAWN_TEST_DATABASE_URL}"
controller=$(cd "$(dirname "$0")/../.."&&pwd)
. "$controller/scripts/pg-url.sh"
if ! pg_url_export "$SPAWN_TEST_DATABASE_URL";then
echo "check-blackbox: SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL" >&2
exit 2
fi
SPAWN_PSQL=psql SPAWN_PG_BASE=$(pg_url_server "$SPAWN_TEST_DATABASE_URL") \
bash "$controller/scripts/blackbox/run-scenarios.sh"
