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

# ===========================================================================
# Wave 2B: canonical nightly-scenario boilerplate.
#
# The nightly scripts used to carry the same sixty-odd setup lines and the
# same exit/cleanup wrappers verbatim. The helpers below are the hoisted
# copies of those exact blocks; a refactored scenario keeps its header, its
# `# reads:` directives and every scenario-specific step, and calls these.
# Every helper stays POSIX sh and safe under the caller's `set -eu`.
# ===========================================================================

# Label the shared harness prefixes its diagnostics with. Set by
# bb_scenario_bootstrap (or directly by a scenario that keeps granular
# setup). The legacy per-scenario `harness()` baked the id into its text;
# this variable reproduces that text exactly.
BB_SCENARIO_ID=""

# The canonical `<id>: harness: <msg>` reporter, exiting 2. It is only
# installed when the caller has not already defined harness itself, so the
# older rsi/scenarios/*.sh callers that define harness before sourcing this
# file keep their own (id-bearing) implementation untouched.
if ! command -v harness >/dev/null 2>&1; then
    harness() {
        if [ -n "$BB_SCENARIO_ID" ]; then
            printf '%s: harness: %s\n' "$BB_SCENARIO_ID" "$*" >&2
        else
            printf 'harness: %s\n' "$*" >&2
        fi
        exit 2
    }
fi

# Require every listed tool on PATH. Same message and exit code as the
# inline `for tool in ...` loop.
bb_scenario_require_tools() {
    for bb_rt_tool in "$@"; do
        command -v "$bb_rt_tool" >/dev/null 2>&1 || harness "$bb_rt_tool is not installed"
    done
}

# The assertions library must sit next to this shared library's tree.
bb_scenario_require_assertions() {
    [ -f "$controller/scripts/blackbox/assertions.sh" ] ||
        harness "no $controller/scripts/blackbox/assertions.sh"
}

# Create the scratch WORK and arm the early EXIT trap that removes it until
# the scenario installs its own finish trap.
bb_scenario_new_work() {
    WORK=$(mktemp -d) || harness "mktemp failed"
    trap 'rm -rf "$WORK"' EXIT
}

# Private XDG runtime directory under WORK (mode 700), replacing the inline
# three-line block. Must run after bb_scenario_runtime_bus, which captures
# the real XDG_RUNTIME_DIR first.
bb_scenario_runtime_dir() {
    XDG_RUNTIME_DIR=$WORK/runtime
    mkdir -m 700 "$XDG_RUNTIME_DIR"
    export XDG_RUNTIME_DIR
}

# The run suffix: not $$ alone, because the gate's PID namespace makes it
# the same small number. The od/tr pipeline is copied verbatim.
bb_scenario_new_run() {
    run="$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
}

# Name this run's database from a prefix such as `bb_007_cancelled`.
bb_scenario_db_name() {
    bb_scenario_new_run
    SPAWN_DB_NAME="$1_$run"
}

# The local psql command prefix and the exported globals the helpers use.
bb_scenario_psql_env() {
    SPAWN_PSQL=psql
    export WORK SPAWN_DB_NAME SPAWN_PSQL
}

# Remove a background child by pid value (not variable name), tolerating a
# process that has already exited. Unlike the *_pid clear helpers it does
# not clear the caller's variable; cleanup runs once.
bb_scenario_kill_pid() {
    [ -n "$1" ] || return 0
    kill "$1" 2>/dev/null || true
    wait "$1" 2>/dev/null || true
}

# Some scenarios create read-only files/directories under WORK; the
# chmod makes the recursive removal succeed. The chmod is best-effort and
# the rm still runs, matching the inline block.
bb_scenario_remove_work_writable() {
    chmod -R u+rwX "$WORK" 2>/dev/null || true
    rm -rf "$WORK"
}

# Install the database-liveness-aware `fail` after scripts/blackbox/
# assertions.sh has (re)defined the plain one. Replaces the identical
# three-line `fail() { bb_scenario_fail "$@"; }` wrapper.
bb_scenario_install_db_fail() {
    fail() { bb_scenario_fail "$@"; }
}

# Canonical collecting check used by the scenarios that report every
# failure. Defined only when the caller has not supplied its own variant.
if ! command -v check_failed >/dev/null 2>&1; then
    check_failed() {
        bb_scenario_check_failed "$@"
    }
fi

# Canonical equality assertion routed through check_failed. Defined only
# when the caller has not supplied its own variant.
if ! command -v expect_eq >/dev/null 2>&1; then
    expect_eq() { # <got> <want> <what>
        [ "$1" = "$2" ] || check_failed "$3: expected [$2], got [$1]"
    }
fi

# Poll a command until it succeeds within <seconds> (half-second beats),
# using the same epoch-second clock as the inline `now() { date +%s; }`.
# Defined only when the caller has not supplied its own variant.
if ! command -v wait_until >/dev/null 2>&1; then
    wait_until() { # <seconds> <command...>
        limit=$1
        shift
        deadline=$(($(date +%s) + limit))
        until "$@"; do
            [ "$(date +%s)" -lt "$deadline" ] || return 1
            sleep 0.5
        done
    }
fi

# One-call canonical preamble for a standard nightly scenario:
#   bb_scenario_bootstrap <id> <db_prefix> [--no-runtime-dir] [tool ...]
#
# Reproduces, in the original order, the env checks, the assertions-lib
# check, the required-tool loop, WORK plus its early trap, the scratch
# HOME, the systemd bus bridge, the private runtime dir, the run suffix
# and database name, the psql environment, the Postgres URL resolution and
# the `database_made` marker. `--no-runtime-dir` omits the private
# XDG_RUNTIME_DIR block for scenarios that deliberately keep the real one.
# Scenario-specific steps that used to be interleaved stay in the script at
# their original position; the granular helpers below are used there.
bb_scenario_bootstrap() {
    BB_SCENARIO_ID=$1
    bb_bs_db_prefix=$2
    shift 2
    bb_bs_xdg=1
    if [ "${1-}" = "--no-runtime-dir" ]; then
        bb_bs_xdg=0
        shift
    fi
    [ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
    [ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is required"
    bb_scenario_require_assertions
    bb_scenario_require_tools "$@"
    bb_scenario_new_work
    bb_scenario_home
    bb_scenario_runtime_bus
    if [ "$bb_bs_xdg" -eq 1 ]; then
        bb_scenario_runtime_dir
    fi
    bb_scenario_db_name "$bb_bs_db_prefix"
    bb_scenario_psql_env
    bb_scenario_pg_url
    database_made=""
}

# Diagnostics-only finish prefix: capture the triggering status first,
# disarm EXIT re-entry and relax errexit. The scenario keeps its own
# `if [ "$rc" -ne 0 ]; then ... fi` dump and then calls
# bb_scenario_finish "$rc" "$BB_SCENARIO_ID" (or bb_default_finish).
bb_finish_begin() {
    rc=$?
    trap - EXIT
    set +e
}

# Finish wrapper for a scenario whose failure diagnostics live in
# `scenario_diagnostics`. The hook runs only on a nonzero status, exactly
# like the inline `if [ "$rc" -ne 0 ]; then ... fi`.
bb_scenario_finish_hook() {
    rc=$?
    trap - EXIT
    set +e
    if [ "$rc" -ne 0 ]; then
        "$1"
    fi
    bb_scenario_finish "$rc" "$BB_SCENARIO_ID"
}

# One-line progress note, the exact `note() { echo "<id>: $*" >&2; }`.
if ! command -v note >/dev/null 2>&1; then
    note() {
        if [ -n "$BB_SCENARIO_ID" ]; then
            printf '%s: %s\n' "$BB_SCENARIO_ID" "$*" >&2
        else
            printf '%s\n' "$*" >&2
        fi
    }
fi

# `q() { scalar "$1"; }` shorthand over the assertions library.
if ! command -v q >/dev/null 2>&1; then
    q() { scalar "$1"; }
fi

# Epoch-second clock used by the poll helpers; every nightly scenario that
# defines `now` uses exactly `date +%s`.
if ! command -v now >/dev/null 2>&1; then
    now() { date +%s; }
fi

# Canonical serve launcher for the dominant nightly template: a private
# 127.0.0.1 ephemeral port, 100 tenth-second port probes, a 400-byte log
# excerpt in the harness message. Sets serve_pid/port/base as globals.
if ! command -v start_serve >/dev/null 2>&1; then
    start_serve() {
        "$SPAWN_BIN" serve --address "127.0.0.1:0" --web "$WORK/web" >"$WORK/serve.log" 2>&1 &
        serve_pid=$!
        port=""
        i=0
        while [ "$i" -lt 100 ]; do
            i=$((i + 1))
            port=$(sed -n 's#^serve: http://[^ ]*:\([0-9][0-9]*\) .*#\1#p' "$WORK/serve.log" 2>/dev/null | head -n 1)
            [ -n "$port" ] && break
            sleep 0.1
        done
        [ -n "$port" ] || harness "serve did not start: $(head -c 400 "$WORK/serve.log")"
        base="http://127.0.0.1:$port"
    }
fi

# Canonical serve stopper (the guarded variant every scenario converges on).
if ! command -v stop_serve >/dev/null 2>&1; then
    stop_serve() {
        [ -n "${serve_pid-}" ] || return 0
        kill "$serve_pid" 2>/dev/null || true
        wait "$serve_pid" 2>/dev/null || true
        serve_pid=""
    }
fi

# start_serve for scenarios whose web directory is the $web global rather
# than $WORK/web. Same probe and diagnostics as the canonical launcher.
bb_start_serve_web() { # <web-dir>
    "$SPAWN_BIN" serve --address "127.0.0.1:0" --web "$1" >"$WORK/serve.log" 2>&1 &
    serve_pid=$!
    port=""
    i=0
    while [ "$i" -lt 100 ]; do
        i=$((i + 1))
        port=$(sed -n 's#^serve: http://[^ ]*:\([0-9][0-9]*\) .*#\1#p' "$WORK/serve.log" 2>/dev/null | head -n 1)
        [ -n "$port" ] && break
        sleep 0.1
    done
    [ -n "$port" ] || harness "serve did not start: $(head -c 400 "$WORK/serve.log")"
    base="http://127.0.0.1:$port"
}

# Canonical `spawn loop` launcher for the simple loop family.
if ! command -v start_loop >/dev/null 2>&1; then
    start_loop() {
        "$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1 &
        loop_pid=$!
    }
fi

# Canonical loop stopper, identical to the bb_scenario_stop_loop body.
if ! command -v stop_loop >/dev/null 2>&1; then
    stop_loop() {
        bb_scenario_stop_loop
    }
fi

# The `run-loop` wrapper family: start a scenario-written loop script and wait
# for its pid file, and stop it with the bounded TERM/KILL escalation. The
# constants are the canonical 100/150/200 tenths/twentieths beats.
bb_run_loop_start() {
    rm -f "$WORK/loop.stop" "$WORK/loop.pid"
    sh "$WORK/run-loop" &
    wrapper_pid=$!
    i=0
    until [ -s "$WORK/loop.pid" ]; do
        i=$((i + 1))
        [ "$i" -lt 100 ] || harness "the loop did not start"
        sleep 0.1
    done
}

bb_run_loop_stop() {
    [ -n "${wrapper_pid-}" ] || return 0
    : >"$WORK/loop.stop"
    child=$(cat "$WORK/loop.pid" 2>/dev/null || true)
    if [ -n "$child" ]; then kill -TERM "$child" 2>/dev/null || true; fi
    i=0
    while kill -0 "$wrapper_pid" 2>/dev/null; do
        i=$((i + 1))
        if [ "$i" -eq 150 ] && [ -n "$child" ]; then kill -KILL "$child" 2>/dev/null || true; fi
        if [ "$i" -ge 200 ]; then
            kill -KILL "$wrapper_pid" 2>/dev/null || true
            break
        fi
        sleep 0.2
    done
    wait "$wrapper_pid" 2>/dev/null || true
    wrapper_pid=""
}

# ===========================================================================
# Wave S2B: shared helpers for domain-matrix and tightened journey scenarios.
# ===========================================================================

# Unset inherited Spawn/Claude runtime overrides so every scenario starts from
# a deterministic environment.
bb_clear_spawn_env() {
    for bb_env_name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_JUDGE_MODEL \
        SPAWN_MODEL_RELAY SPAWN_GATE SPAWN_DISPATCH SPAWN_SUPERVISOR \
        CLAUDE_CONFIG_DIR SPAWN_SERVE_TOKEN SPAWN_SERVE_DATABASE_URL \
        SPAWN_FLEET_TEST_DATABASE_URL SPAWN_INTEGRATE_WARM SPAWN_MISSION_FILE; do
        unset "$bb_env_name" 2>/dev/null || true
    done
}

# Create a minimal static index.html for `spawn serve --web`.
bb_make_stub_web() { # [dir]
    bb_web_dir=${1:-$WORK/web}
    mkdir -p "$bb_web_dir"
    printf '<!doctype html><title>spawn</title>\n' >"$bb_web_dir/index.html"
}

# Verify the caller is running from the repository tree containing web/src.
bb_require_web_tree() {
    tree=$(pwd)
    [ -f "$tree/web/package.json" ] && [ -d "$tree/web/src" ] ||
        harness "run from the tree under test: no web/src under $tree"
}

# One-call setup for database + serve contract matrix scenarios.
bb_init_serve_world() { # <id> <db_prefix> [tools...]
    bb_isw_id=$1
    bb_isw_prefix=$2
    shift 2
    bb_scenario_bootstrap "$bb_isw_id" "$bb_isw_prefix" "$@"
    SPAWN_CLAUDE_PROJECTS=$WORK/home/projects
    mkdir -p "$SPAWN_CLAUDE_PROJECTS"
    export SPAWN_CLAUDE_PROJECTS
    serve_pid=""
    loop_pid=""
    cleanup() {
        bb_scenario_kill_pid "$serve_pid"
        bb_scenario_stop_loop
        bb_scenario_database_drop
        bb_scenario_remove_work_writable
    }
    scenario_diagnostics() {
        if [ -s "$WORK/api.json" ]; then
            echo "$BB_SCENARIO_ID: last API answer (first 40 lines):" >&2
            head -n 40 "$WORK/api.json" >&2
        fi
        if [ -s "$WORK/serve.log" ]; then
            echo "$BB_SCENARIO_ID: serve.log tail:" >&2
            tail -n 15 "$WORK/serve.log" >&2
        fi
    }
    finish() { bb_scenario_finish_hook scenario_diagnostics; }
    trap finish EXIT
    trap 'exit 130' INT TERM
    bb_scenario_database_create
    # shellcheck source=scripts/blackbox/assertions.sh
    . "$controller/scripts/blackbox/assertions.sh"
    bb_scenario_install_db_fail
    : >"$WORK/failures"
    bb_clear_spawn_env
    SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
    SPAWN_WORKSPACE_ROOT=$WORK/ws
    export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT
    mkdir -p "$SPAWN_WORKSPACE_ROOT"
    bb_scenario_init_db
    bb_make_stub_web "$WORK/web"
}

# Current database clock in epoch milliseconds.
bb_db_now_ms() {
    bb_now=$(scalar "select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint")
    case "$bb_now" in '' | *[!0-9]*) harness "no time from database: [$bb_now]" ;; esac
    printf '%s\n' "$bb_now"
}

# Reset all runtime event/control/cost tables between matrix cases in one DB.
bb_db_reset() {
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 <<'SQL' >/dev/null || harness "bb_db_reset failed"
truncate table
    spawn_events,
    spawn_commands,
    spawn_session_state,
    spawn_agent_sessions,
    spawn_cost_messages,
    spawn_cost_archive_files,
    spawn_cost_session_messages,
    spawn_cost_session_files,
    spawn_follow_ups,
    spawn_session_fold_snapshots,
    spawn_attention_triage,
    spawn_agent_queue
restart identity cascade;
select spawn_control_refold();
SQL
}

# Emit reusable pg_temp SQL seed helpers anchored to <now_ms>.
bb_sql_seed_preamble() { # <now_ms>
    cat <<SQL
\\set ON_ERROR_STOP 1
begin;
create function pg_temp.ms(h numeric) returns bigint language sql as \$\$
    select $1::bigint + round(h * 3600000)::bigint \$\$;
create temp sequence seed_seq start 100000;
create function pg_temp.rec(at bigint, r jsonb) returns void language sql as \$\$
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms)
    values ('agent_control', 'session_control', null, 'control', null,
            jsonb_build_object('name', 'control.recorded', 'detail', jsonb_build_object('record', r)),
            nextval('seed_seq'), at) \$\$;
create function pg_temp.rec_h(h numeric, r jsonb) returns void language sql as \$\$
    select pg_temp.rec(pg_temp.ms(h), r) \$\$;
SQL
}

# Execute a prepared SQL seed file against the scenario database.
bb_seed_sql() { # <sql-file>
    capture psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -f "$1"
    [ "$status" -eq 0 ] || harness "seeding $1 failed: $(err)"
}

# GET <path> from the running serve instance and require HTTP 200.
bb_api_get() { # <path> [out-file]
    bb_ag_out=${2:-$WORK/api.json}
    bb_ag_code=$(curl -sS --noproxy '*' -o "$bb_ag_out" -w '%{http_code}' "$base$1" 2>/dev/null) || bb_ag_code=000
    [ "$bb_ag_code" = 200 ] || harness "GET $1 answered $bb_ag_code: $(head -c 300 "$bb_ag_out" 2>/dev/null)"
}

# POST JSON <body_json> to <path> with same-origin header and print HTTP status.
bb_api_post() { # <path> <json> [out-file]
    bb_ap_out=${3:-$WORK/api.json}
    curl -sS --noproxy '*' -X POST -H 'Content-Type: application/json' \
        -H "Origin: $base" -d "$2" -o "$bb_ap_out" -w '%{http_code}' \
        "$base$1" 2>/dev/null || printf '000'
}

# Initialize a bare git repo on main plus a seed checkout with one commit.
bb_git_bare_repo() { # <bare-dir> <seed-dir> [file] [content]
    bb_gr_bare=$1
    bb_gr_seed=$2
    bb_gr_file=${3:-README.md}
    bb_gr_body=${4:-seed}
    git init -q --bare --initial-branch=main "$bb_gr_bare"
    git init -q --initial-branch=main "$bb_gr_seed"
    printf '%s\n' "$bb_gr_body" >"$bb_gr_seed/$bb_gr_file"
    git -C "$bb_gr_seed" add "$bb_gr_file"
    git -C "$bb_gr_seed" commit -q -m "initial seed"
    git -C "$bb_gr_seed" remote add origin "$bb_gr_bare"
    git -C "$bb_gr_seed" push -q origin main
    git -C "$bb_gr_seed" rev-parse HEAD
}

# Fail the collecting scenario cleanly if any check recorded a failure.
bb_expect_failures_empty() {
    if [ -s "$WORK/failures" ]; then
        asserted=1
        exit 1
    fi
}
