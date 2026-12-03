#!/bin/sh
# Shared, side-effect-free function definitions for black-box scenarios.
#
# This file lives below rsi/scenarios/lib/ so neither the gate's top-level
# `*.sh` discovery nor the nightly `nightly/*.sh` discovery treats it as a
# scenario. Each caller sources it after defining `harness` and resolving
# `controller`; scenario-specific setup, diagnostics, and assertions stay in
# the scenario itself.
#
# The helpers deliberately use the caller's existing globals (WORK, run,
# SPAWN_DB_NAME, asserted, and so on), just as the original inline blocks did.
# They are POSIX sh and must remain safe under the caller's `set -eu`.

# Export the PG* variables for this scenario's private database server and
# retain the server URL used by the scenario's own commands.
# shellcheck source=scripts/pg-url.sh
bb_scenario_pg_url() {
    . "$controller/scripts/pg-url.sh"
    pg_url_export "$SPAWN_TEST_DATABASE_URL" ||
        harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
    server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
}

# Give the scenario a scratch HOME and reject an accidental path inside the
# real account's home. The early EXIT trap still removes WORK on a refusal.
bb_scenario_home() {
    real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
    HOME=$WORK/home
    mkdir -p "$HOME"
    [ -z "$real_home" ] || case $HOME/ in "$real_home"/*) harness "HOME $HOME is in the real home $real_home" ;; esac
    export HOME
}

# Keep systemd's user manager reachable while the scenario uses private
# runtime state. real_runtime remains available to scenario-specific cleanup.
bb_scenario_runtime_bus() {
    real_runtime=${XDG_RUNTIME_DIR-}
    if [ -z "${DBUS_SESSION_BUS_ADDRESS-}" ] && [ -S "$real_runtime/bus" ]; then
        DBUS_SESSION_BUS_ADDRESS=unix:path=$real_runtime/bus
        export DBUS_SESSION_BUS_ADDRESS
    fi
}

# Use one deterministic, non-signing Git identity for all fixture repositories.
bb_scenario_git_config() {
    cat >"$WORK/gitconfig" <<'EOF'
[user]
	name = bb
	email = bb@localhost
[init]
	defaultBranch = main
[commit]
	gpgsign = false
EOF
    GIT_CONFIG_GLOBAL=$WORK/gitconfig
    export GIT_CONFIG_GLOBAL
}

# Remove databases orphaned by an interrupted earlier run with this prefix,
# then create this run's database. The caller's cleanup uses database_made.
bb_scenario_database_create() {
    sh "$controller/scripts/blackbox/scenario-db.sh" sweep "${SPAWN_DB_NAME%"$run"}" >/dev/null 2>&1 || true
    psql -d postgres -tA -c "create database $SPAWN_DB_NAME" >/dev/null 2>&1 ||
        harness "cannot create the scenario database"
    database_made=1
}

# Drop the scenario database and the logins init-db created for it.
bb_scenario_database_drop() {
    if [ -n "$database_made" ]; then
        sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME" >/dev/null 2>&1 || true
    fi
}

# Database creation can race the server's startup. Keep the original five
# bounded attempts and report captured stderr through the scenario's harness.
bb_scenario_init_db() {
    tries=0
    while :; do
        capture "$SPAWN_BIN" init-db
        [ "$status" -eq 0 ] && break
        tries=$((tries + 1))
        [ "$tries" -lt 5 ] || harness "init-db failed $tries times: $(err)"
        sleep 1
    done
}

# A missing database invalidates every subsequent black-box observation.
bb_scenario_assert_database() {
    if ! psql -d "$SPAWN_DB_NAME" -tA -c 'select 1' >/dev/null 2>&1; then
        harness "the database is unreachable (while checking: $*)"
    fi
}

# Implementation behind a scenario's local fail wrapper. Keeping the wrapper
# preserves its position after scripts/blackbox/assertions.sh's default fail.
bb_scenario_fail() {
    bb_scenario_assert_database "$@"
    asserted=1
    echo "blackbox: $*" >&2
    exit 1
}

# Implementation behind the local collecting-check wrapper used by scenarios
# that report all failures instead of stopping at the first one.
bb_scenario_check_failed() {
    bb_scenario_assert_database "$@"
    echo "blackbox: $*" >&2
    echo "$*" >>"$WORK/failures"
}

# Common exit-status policy after a scenario's custom diagnostics and cleanup.
bb_scenario_finish() {
    rc=$1
    cleanup
    if [ "$rc" -eq 0 ]; then exit 0; fi
    if [ "$rc" -eq 1 ] && [ -n "$asserted" ]; then exit 1; fi
    [ "$rc" -eq 2 ] || echo "$2: harness: unexpected exit $rc" >&2
    exit 2
}

# Stop the scenario's loop, if one is running, and make repeated cleanup safe.
bb_scenario_stop_loop() {
    if [ -n "$loop_pid" ]; then
        kill "$loop_pid" 2>/dev/null || true
        wait "$loop_pid" 2>/dev/null || true
        loop_pid=""
    fi
}
