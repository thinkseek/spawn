# shellcheck shell=sh
# Preamble for POSIX black-box scenarios (rsi/scenarios/0xx.sh).
# Expects PHASE, PHASE_DB, SPAWN_BIN, SPAWN_TEST_DATABASE_URL; optional PHASE_TOOLS,
# PHASE_LOOP_TAIL, phase_cleanup, phase_diagnose. Exit: 0 pass, 1 fail, 2 harness.

asserted=""
harness() { echo "$PHASE: harness: $*" >&2; exit 2; }
phase_rm_tree() { python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"; }

[ -n "${PHASE-}" ] || { echo "phase.sh: PHASE is not set" >&2; exit 2; }
[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is required"

controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/scripts/blackbox/assertions.sh" ] || harness "no $controller/scripts/blackbox/assertions.sh"
for tool in psql git jq od bash sed ${PHASE_TOOLS-}; do
    command -v "$tool" >/dev/null 2>&1 || harness "$tool is not installed"
done

WORK=$(mktemp -d) || harness "mktemp failed"
trap 'phase_rm_tree "$WORK"' EXIT
real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
HOME=$WORK/home
mkdir -p "$HOME"
[ -z "$real_home" ] || case $HOME/ in "$real_home"/*) harness "HOME $HOME is in the real home $real_home" ;; esac
export HOME
real_runtime=${XDG_RUNTIME_DIR-}
if [ -z "${DBUS_SESSION_BUS_ADDRESS-}" ] && [ -S "$real_runtime/bus" ]; then
    DBUS_SESSION_BUS_ADDRESS=unix:path=$real_runtime/bus; export DBUS_SESSION_BUS_ADDRESS
fi
run="$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
# shellcheck source=scripts/blackbox/lib-herdr.sh
. "$controller/scripts/blackbox/lib-herdr.sh"
herdr_setup "$WORK" "p$PHASE"
trap 'set +e; herdr_cleanup >/dev/null 2>&1 || true; chmod -R u+rwX "$WORK" 2>/dev/null || true; phase_rm_tree "$WORK"' EXIT
SPAWN_DB_NAME="bb_${PHASE}_${PHASE_DB:?PHASE_DB is not set}_$run"
SPAWN_PSQL=psql
export WORK SPAWN_DB_NAME SPAWN_PSQL

# shellcheck source=scripts/pg-url.sh
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL" || harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")

database_made="" loop_pid=""
phase_teardown() {
    set +e
    if command -v phase_cleanup >/dev/null 2>&1; then phase_cleanup || true; fi
    if [ -n "$loop_pid" ]; then kill "$loop_pid" 2>/dev/null || true; wait "$loop_pid" 2>/dev/null || true; fi
    herdr_cleanup || true
    [ -z "$database_made" ] || sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME" >/dev/null 2>&1 || true
    chmod -R u+rwX "$WORK" 2>/dev/null || true
    phase_rm_tree "$WORK"
    return 0
}
phase_finish() {
    rc=$?; trap - EXIT; set +e
    if [ "$rc" -ne 0 ]; then
        if [ -s "$WORK/loop.log" ]; then
            echo "$PHASE: the loop's last lines:" >&2
            tail -n "${PHASE_LOOP_TAIL:-10}" "$WORK/loop.log" >&2
        fi
        if command -v phase_diagnose >/dev/null 2>&1; then phase_diagnose >&2 2>/dev/null || true; fi
    fi
    phase_teardown
    if [ "$rc" -eq 0 ]; then exit 0; fi
    if [ "$rc" -eq 1 ] && [ -n "$asserted" ]; then exit 1; fi
    [ "$rc" -eq 2 ] || echo "$PHASE: harness: unexpected exit $rc" >&2
    exit 2
}
trap phase_finish EXIT
trap 'exit 130' INT TERM

sh "$controller/scripts/blackbox/scenario-db.sh" sweep "${SPAWN_DB_NAME%"$run"}" >/dev/null 2>&1 || true
psql -d postgres -tA -c "create database $SPAWN_DB_NAME" >/dev/null 2>&1 || harness "cannot create the scenario database"
database_made=1

# shellcheck source=scripts/blackbox/assertions.sh
. "$controller/scripts/blackbox/assertions.sh"

fail() {
    if ! psql -d "$SPAWN_DB_NAME" -tA -c 'select 1' >/dev/null 2>&1; then
        harness "the database is unreachable (while checking: $*)"
    fi
    asserted=1; echo "blackbox: $*" >&2; exit 1
}
