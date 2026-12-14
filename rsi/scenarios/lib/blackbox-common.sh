#!/bin/sh
# Shared POSIX sh helpers for black-box scenarios (top-level and nightly).
# Sourced after resolving `controller`; safe under caller's `set -eu`.

BB_SCENARIO_ID=""

if ! command -v harness >/dev/null 2>&1; then
    harness() {
        printf '%s: %s\n' "${BB_SCENARIO_ID:+$BB_SCENARIO_ID: }harness" "$*" >&2
        exit 2
    }
fi

bb_rm_tree() {
    [ -e "$1" ] || [ -L "$1" ] || return 0
    chmod -R u+rwX "$1" 2>/dev/null || true
    python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"
}

# shellcheck source=scripts/pg-url.sh
bb_scenario_pg_url() {
    . "$controller/scripts/pg-url.sh"
    pg_url_export "$SPAWN_TEST_DATABASE_URL" ||
        harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
    server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")
}

bb_scenario_home() {
    real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
    HOME=$WORK/home
    mkdir -p "$HOME"
    [ -z "$real_home" ] || case $HOME/ in "$real_home"/*) harness "HOME $HOME is in the real home $real_home" ;; esac
    export HOME
}

bb_scenario_runtime_bus() {
    real_runtime=${XDG_RUNTIME_DIR-}
    if [ -z "${DBUS_SESSION_BUS_ADDRESS-}" ] && [ -S "$real_runtime/bus" ]; then
        DBUS_SESSION_BUS_ADDRESS=unix:path=$real_runtime/bus
        export DBUS_SESSION_BUS_ADDRESS
    fi
}

bb_scenario_xdg_dirs() {
    bb_xd_root=${1:-$WORK}
    XDG_RUNTIME_DIR=$bb_xd_root/r XDG_STATE_HOME=$bb_xd_root/state XDG_CONFIG_HOME=$bb_xd_root/config
    mkdir -m 700 -p "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME"
    export XDG_RUNTIME_DIR XDG_STATE_HOME XDG_CONFIG_HOME
}

bb_scenario_git_config() {
    printf '[user]\n\tname = bb\n\temail = bb@localhost\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n' >"$WORK/gitconfig"
    GIT_CONFIG_GLOBAL=$WORK/gitconfig
    export GIT_CONFIG_GLOBAL
}

bb_scenario_require_tools() {
    for bb_rt_tool in "$@"; do
        command -v "$bb_rt_tool" >/dev/null 2>&1 || harness "$bb_rt_tool is not installed"
    done
}

bb_scenario_require_assertions() {
    [ -f "$controller/scripts/blackbox/assertions.sh" ] || harness "no $controller/scripts/blackbox/assertions.sh"
}

bb_scenario_new_work() {
    WORK=$(mktemp -d) || harness "mktemp failed"
    trap 'bb_rm_tree "$WORK"' EXIT
}

bb_scenario_db_name() {
    run="$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
    SPAWN_DB_NAME="$1_$run"
}

bb_scenario_psql_env() {
    SPAWN_PSQL=psql
    export WORK SPAWN_DB_NAME SPAWN_PSQL
}

bb_scenario_database_create() {
    sh "$controller/scripts/blackbox/scenario-db.sh" sweep "${SPAWN_DB_NAME%"$run"}" >/dev/null 2>&1 || true
    psql -d postgres -tA -c "create database $SPAWN_DB_NAME" >/dev/null 2>&1 ||
        harness "cannot create the scenario database"
    database_made=1
}

bb_scenario_database_drop() {
    [ -z "$database_made" ] ||
        sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME" >/dev/null 2>&1 || true
}

bb_scenario_init_db() {
    tries=0
    while :; do
        capture env -u SPAWN_TEST_DATABASE_URL "$SPAWN_BIN" init-db
        [ "$status" -eq 0 ] && break
        tries=$((tries + 1))
        [ "$tries" -lt 5 ] || harness "init-db failed $tries times: $(err)"
        sleep 1
    done
}

bb_scenario_assert_database() {
    psql -d "$SPAWN_DB_NAME" -tA -c 'select 1' >/dev/null 2>&1 ||
        harness "the database is unreachable (while checking: $*)"
}

bb_scenario_finish() {
    rc=$1
    cleanup
    [ "$rc" -eq 0 ] && exit 0
    [ "$rc" -eq 1 ] && [ -n "$asserted" ] && exit 1
    [ "$rc" -eq 2 ] || echo "$2: harness: unexpected exit $rc" >&2
    exit 2
}

bb_scenario_kill_pid() {
    [ -n "$1" ] || return 0
    kill "$1" 2>/dev/null || true
    wait "$1" 2>/dev/null || true
}

bb_stop_pid() { # <pid>: TERM, wait up to 30s, then KILL
    [ -n "$1" ] || return 0
    kill "$1" 2>/dev/null || true
    bb_sp_tries=0
    while :; do
        bb_sp_st=$(ps -o stat= -p "$1" 2>/dev/null | cut -c1) || bb_sp_st=""
        [ -n "$bb_sp_st" ] && [ "$bb_sp_st" != Z ] || break
        bb_sp_tries=$((bb_sp_tries + 1))
        if [ "$bb_sp_tries" -ge 300 ]; then
            kill -9 "$1" 2>/dev/null || true
            break
        fi
        sleep 0.1
    done
    wait "$1" 2>/dev/null || true
}

bb_scenario_stop_loop() {
    [ -z "${loop_pid-}" ] || { bb_scenario_kill_pid "$loop_pid"; loop_pid=""; }
}

bb_scenario_remove_work_writable() { bb_rm_tree "$WORK"; }

bb_scenario_install_db_fail() {
    fail() {
        bb_scenario_assert_database "$@"
        asserted=1
        echo "blackbox: $*" >&2
        exit 1
    }
}

# Resolve SPAWN_HC and set up private Herdr session + XDG dirs.
bb_herdr_setup() { # <session-prefix> [xdg-root]
    SPAWN_HC=${SPAWN_HERDR_CORE_PROGRAM-}
    if [ -z "$SPAWN_HC" ]; then
        bb_hc_dir=$(dirname "$SPAWN_BIN")
        if [ -x "$bb_hc_dir/spawn-hc" ]; then SPAWN_HC=$bb_hc_dir/spawn-hc
        elif [ -x "$(dirname "$bb_hc_dir")/spawn-hc" ]; then SPAWN_HC=$(dirname "$bb_hc_dir")/spawn-hc
        elif command -v spawn-hc >/dev/null 2>&1; then SPAWN_HC=$(command -v spawn-hc)
        fi
    fi
    [ -n "$SPAWN_HC" ] && [ -x "$SPAWN_HC" ] ||
        harness "spawn-hc is not installed (set SPAWN_HERDR_CORE_PROGRAM or build sibling spawn-hc beside SPAWN_BIN)"
    bb_scenario_xdg_dirs "${2:-$WORK}"
    hc_id=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
    SPAWN_HERDR_SESSION="$1-$hc_id" SPAWN_HERDR_CORE_PROGRAM=$SPAWN_HC
    export SPAWN_HERDR_SESSION SPAWN_HERDR_CORE_PROGRAM
}

bb_hc() {
    env -u HERDR_SOCKET_PATH -u HERDR_SESSION -u HERDR_PANE_ID \
        HC_SESSION="$SPAWN_HERDR_SESSION" \
        HC_SOCKET="$XDG_RUNTIME_DIR/herdr-core/$SPAWN_HERDR_SESSION.sock" \
        "$SPAWN_HC" "$@"
}

bb_stop_herdr() {
    [ -n "${SPAWN_HERDR_SESSION-}" ] && [ -S "${XDG_RUNTIME_DIR-}/herdr-core/$SPAWN_HERDR_SESSION.sock" ] || return 0
    for bb_addr in $(bb_hc ls --json --label "spawn_owner=$SPAWN_HERDR_SESSION" 2>/dev/null |
        jq -r '.terminals[]? | select(.state == "live") | .address // empty' 2>/dev/null || true); do
        bb_hc kill "$bb_addr" >/dev/null 2>&1 || true
    done
    bb_hc server stop >/dev/null 2>&1 || true
    bb_hc_wait=0
    while [ "$bb_hc_wait" -lt 20 ] && [ -S "${XDG_RUNTIME_DIR-}/herdr-core/$SPAWN_HERDR_SESSION.sock" ]; do
        bb_hc_wait=$((bb_hc_wait + 1))
        sleep 0.1
    done
}

if ! command -v check_failed >/dev/null 2>&1; then
    check_failed() {
        bb_scenario_assert_database "$@"
        echo "blackbox: $*" >&2
        echo "$*" >>"$WORK/failures"
    }
fi
if ! command -v expect_eq >/dev/null 2>&1; then
    expect_eq() { [ "$1" = "$2" ] || check_failed "$3: expected [$2], got [$1]"; }
fi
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

# bb_scenario_bootstrap <id> <db_prefix> [--no-runtime-dir] [tool ...]
bb_scenario_bootstrap() {
    BB_SCENARIO_ID=$1 bb_bs_db_prefix=$2 bb_bs_xdg=1
    shift 2
    if [ "${1-}" = "--no-runtime-dir" ]; then bb_bs_xdg=0; shift; fi
    [ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
    [ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is required"
    bb_scenario_require_assertions
    bb_scenario_require_tools "$@"
    bb_scenario_new_work
    bb_scenario_home
    bb_scenario_runtime_bus
    if [ "$bb_bs_xdg" -eq 1 ]; then
        XDG_RUNTIME_DIR=$WORK/runtime
        mkdir -m 700 "$XDG_RUNTIME_DIR"
        export XDG_RUNTIME_DIR
    fi
    bb_scenario_db_name "$bb_bs_db_prefix"
    bb_scenario_psql_env
    bb_scenario_pg_url
    database_made=""
}

bb_finish_begin() {
    rc=$?
    trap - EXIT
    set +e
}

bb_scenario_finish_hook() {
    bb_finish_begin
    [ "$rc" -eq 0 ] || "$1"
    bb_scenario_finish "$rc" "$BB_SCENARIO_ID"
}

if ! command -v note >/dev/null 2>&1; then
    note() { printf '%s%s\n' "${BB_SCENARIO_ID:+$BB_SCENARIO_ID: }" "$*" >&2; }
fi
if ! command -v q >/dev/null 2>&1; then q() { scalar "$1"; }; fi
if ! command -v now >/dev/null 2>&1; then now() { date +%s; }; fi

bb_wait_serve_port() { # <log-file> [max-tenths]
    bb_wsp_i=0 bb_wsp_max=${2:-100}
    while [ "$bb_wsp_i" -lt "$bb_wsp_max" ]; do
        bb_wsp_i=$((bb_wsp_i + 1))
        bb_wsp_p=$(sed -n 's#^serve: http://[^ ]*:\([0-9][0-9]*\) .*#\1#p' "$1" 2>/dev/null | head -n 1)
        if [ -n "$bb_wsp_p" ]; then printf '%s\n' "$bb_wsp_p"; return 0; fi
        sleep 0.1
    done
    return 1
}

bb_start_serve_web() { # <web-dir>
    "$SPAWN_BIN" serve --address "127.0.0.1:0" --web "$1" >"$WORK/serve.log" 2>&1 &
    serve_pid=$!
    port=$(bb_wait_serve_port "$WORK/serve.log" 100) ||
        harness "serve did not start: $(head -c 400 "$WORK/serve.log")"
    base="http://127.0.0.1:$port"
}

if ! command -v start_serve >/dev/null 2>&1; then start_serve() { bb_start_serve_web "$WORK/web"; }; fi
if ! command -v stop_serve >/dev/null 2>&1; then
    stop_serve() { [ -z "${serve_pid-}" ] || { bb_scenario_kill_pid "$serve_pid"; serve_pid=""; }; }
fi
if ! command -v start_loop >/dev/null 2>&1; then
    start_loop() {
        "$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1 &
        loop_pid=$!
    }
fi
if ! command -v stop_loop >/dev/null 2>&1; then stop_loop() { bb_scenario_stop_loop; }; fi

bb_run_loop_start() { # [script_path]
    rm -f "$WORK/loop.stop" "$WORK/loop.pid"
    sh "${1:-$WORK/run-loop}" &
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
    [ -z "$child" ] || kill -TERM "$child" 2>/dev/null || true
    i=0
    while kill -0 "$wrapper_pid" 2>/dev/null; do
        i=$((i + 1))
        if [ "$i" -eq 150 ] && [ -n "$child" ]; then kill -KILL "$child" 2>/dev/null || true; fi
        if [ "$i" -ge 200 ]; then kill -KILL "$wrapper_pid" 2>/dev/null || true; break; fi
        sleep 0.2
    done
    wait "$wrapper_pid" 2>/dev/null || true
    wrapper_pid=""
}

bb_clear_spawn_env() {
    for bb_env_name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_JUDGE_MODEL \
        SPAWN_MODEL_RELAY SPAWN_GATE SPAWN_DISPATCH SPAWN_SUPERVISOR \
        CLAUDE_CONFIG_DIR SPAWN_SERVE_TOKEN SPAWN_SERVE_DATABASE_URL \
        SPAWN_FLEET_TEST_DATABASE_URL SPAWN_INTEGRATE_WARM SPAWN_MISSION_FILE \
        SPAWN_CHEAP_MODEL SPAWN_SMALL_MODEL SPAWN_MODEL_PRICES SPAWN_API_TOKEN \
        SPAWN_ENVELOPE SPAWN_SLICE http_proxy https_proxy HTTP_PROXY HTTPS_PROXY \
        SPAWN_TERMINAL_BACKEND SPAWN_HERDR_MODE SPAWN_HERDR_SHARDS SPAWN_HERDR_PROGRAM \
        SPAWN_TMUX_SOCKET SPAWN_TMUX_PROGRAM TMUX TMUX_PANE TMUX_TMPDIR \
        HERDR_SOCKET_PATH HERDR_SESSION HERDR_PANE_ID HC_SOCKET HC_SESSION; do
        unset "$bb_env_name" 2>/dev/null || true
    done
}

bb_make_stub_web() { # [dir]
    bb_web_dir=${1:-$WORK/web}
    mkdir -p "$bb_web_dir"
    printf '<!doctype html><title>spawn</title>\n' >"$bb_web_dir/index.html"
}

bb_require_web_tree() {
    tree=$(pwd)
    [ -f "$tree/web/package.json" ] && [ -d "$tree/web/src" ] ||
        harness "run from the tree under test: no web/src under $tree"
}

bb_init_web_world() { # <id> [tools...]
    BB_SCENARIO_ID=$1
    shift
    bb_require_web_tree
    [ -d "$controller/web/node_modules" ] || harness "no node_modules in $controller/web"
    bb_scenario_require_tools "$@"
    bb_scenario_new_work
    cleanup() { bb_rm_tree "$WORK"; }
    finish() { bb_scenario_finish $? "$BB_SCENARIO_ID"; }
    trap finish EXIT
    trap 'exit 130' INT TERM
    : >"$WORK/failures"
    check_failed() { echo "blackbox: $*" >&2; echo "$*" >>"$WORK/failures"; }
}

bb_stage_web() {
    cp -a "$tree/web" "$WORK/web"
    bb_rm_tree "$WORK/web/node_modules"
    bb_rm_tree "$WORK/web/dist"
    ln -s "$controller/web/node_modules" "$WORK/web/node_modules"
}

bb_init_db_world() { # common db+assertions+failures setup for serve/loop worlds
    bb_scenario_database_create
    # shellcheck source=scripts/blackbox/assertions.sh
    . "$controller/scripts/blackbox/assertions.sh"
    bb_scenario_install_db_fail
    : >"$WORK/failures"
}

bb_init_serve_world() { # <id> <db_prefix> [tools...]
    bb_isw_id=$1 bb_isw_prefix=$2
    shift 2
    bb_scenario_bootstrap "$bb_isw_id" "$bb_isw_prefix" "$@"
    SPAWN_CLAUDE_PROJECTS=$WORK/home/projects
    mkdir -p "$SPAWN_CLAUDE_PROJECTS"
    export SPAWN_CLAUDE_PROJECTS
    serve_pid="" loop_pid=""
    cleanup() {
        bb_scenario_kill_pid "$serve_pid"
        bb_scenario_stop_loop
        bb_scenario_database_drop
        bb_scenario_remove_work_writable
    }
    scenario_diagnostics() {
        [ ! -s "$WORK/api.json" ] || { echo "$BB_SCENARIO_ID: last API answer (first 40 lines):" >&2; head -n 40 "$WORK/api.json" >&2; }
        [ ! -s "$WORK/serve.log" ] || { echo "$BB_SCENARIO_ID: serve.log tail:" >&2; tail -n 15 "$WORK/serve.log" >&2; }
    }
    finish() { bb_scenario_finish_hook scenario_diagnostics; }
    trap finish EXIT
    trap 'exit 130' INT TERM
    bb_init_db_world
    bb_clear_spawn_env
    SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME" SPAWN_WORKSPACE_ROOT=$WORK/ws
    export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT
    mkdir -p "$SPAWN_WORKSPACE_ROOT"
    bb_scenario_init_db
    bb_make_stub_web "$WORK/web"
}

bb_db_now_ms() {
    bb_now=$(scalar "select (floor(extract(epoch from clock_timestamp()) * 1000))::bigint")
    case "$bb_now" in '' | *[!0-9]*) harness "no time from database: [$bb_now]" ;; esac
    printf '%s\n' "$bb_now"
}

bb_db_reset() {
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 <<'SQL' >/dev/null || harness "bb_db_reset failed"
truncate table
    spawn_events, spawn_commands, spawn_session_state, spawn_agent_sessions,
    spawn_cost_messages, spawn_cost_archive_files, spawn_cost_session_messages,
    spawn_cost_session_files, spawn_follow_ups, spawn_session_fold_snapshots,
    spawn_attention_triage, spawn_agent_queue
restart identity cascade;
select spawn_control_refold();
SQL
}

bb_wait_port_file() { # <file> <label> [max_tenths] [pid]
    bb_wpf_i=0 bb_wpf_max=${3:-100}
    while [ ! -s "$1" ]; do
        bb_wpf_i=$((bb_wpf_i + 1))
        [ "$bb_wpf_i" -lt "$bb_wpf_max" ] || harness "$2 did not start"
        [ -z "${4-}" ] || kill -0 "$4" 2>/dev/null || harness "$2 exited early"
        sleep 0.1
    done
    cat "$1"
}

bb_serve_fetch() { # <path> [out-file]
    start_serve
    bb_api_get "$1" "${2:-$WORK/api.json}"
    stop_serve
}

bb_serve_get() { # <path=file> ...
    start_serve
    for bb_sg_pair in "$@"; do
        bb_api_get "${bb_sg_pair%%=*}" "${bb_sg_pair#*=}"
    done
    stop_serve
}

bb_spawn_ok() { # <label> <spawn-args...>
    bb_so_lbl=$1
    shift
    capture "$SPAWN_BIN" "$@"
    [ "$status" -eq 0 ] || fail "$bb_so_lbl failed: $(err)"
}

bb_spawn_refuse() { # <label> <spawn-args...>
    bb_sr_lbl=$1
    shift
    capture "$SPAWN_BIN" "$@"
    [ "$status" -ne 0 ] || check_failed "$bb_sr_lbl"
}

bb_alert_record() { # <json>
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -c "select spawn_alert_record('$1'::jsonb)" >/dev/null
}

bb_alert_fired() { # <key> <kind> <subject> <evidence_json> <text> [notice=false]
    bb_alert_record "$(printf '{"type":"alert.fired","key":"%s","kind":"%s","subject":"%s","evidence":%s,"text":"%s","notice":%s}' \
        "$1" "$2" "$3" "$4" "$5" "${6:-false}")"
}

bb_ctrl_type_count() { # <type> [extra_sql]
    q "select count(*) from spawn_events where session_id = 'session_control'
         and kind -> 'detail' -> 'record' ->> 'type' = '$1' ${2-}"
}

bb_check_http() { # <label> <want_code> <url> <out-file> [curl-args...]
    bb_ch_label=$1 bb_ch_want=$2 bb_ch_url=$3 bb_ch_out=$4
    shift 4
    code=$(curl -s -o "$bb_ch_out" -w '%{http_code}' "$@" "$bb_ch_url")
    assert_eq "$code" "$bb_ch_want" "$bb_ch_label"
}

bb_expect_fail() { # <label> <err_substr> <cmd...>
    bb_ef_label=$1 bb_ef_err=$2
    shift 2
    capture "$@"
    assert_eq "$status" 1 "$bb_ef_label exit"
    assert_contains "$(err)" "$bb_ef_err" "$bb_ef_label message"
}

bb_sql_seed_preamble() { # [now_ms]
    bb_ssp_base=${1:-(floor(extract(epoch from clock_timestamp()) * 1000))::bigint}
    case "$bb_ssp_base" in
    *[!0-9]*) ;;
    *) bb_ssp_base="$bb_ssp_base::bigint" ;;
    esac
    cat <<SQL
\\set ON_ERROR_STOP 1
begin;
create function pg_temp.ms(h numeric) returns bigint language sql as \$\$
    select $bb_ssp_base + round(h * 3600000)::bigint \$\$;
create temp sequence seed_seq start 100000;
create function pg_temp.ev(at bigint, a text, s text, ex text, src text, name text, det jsonb)
returns void language sql as \$\$
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms)
    values (a, s, ex, src, null, jsonb_build_object('name', name, 'detail', det),
            nextval('seed_seq'), at) \$\$;
create function pg_temp.rec(at bigint, r jsonb) returns void language sql as \$\$
    select pg_temp.ev(at, 'agent_control', 'session_control', null, 'control', 'control.recorded',
                      jsonb_build_object('record', r)) \$\$;
create function pg_temp.rec_h(h numeric, r jsonb) returns void language sql as \$\$
    select pg_temp.rec(pg_temp.ms(h), r) \$\$;
create function pg_temp.bridge(h numeric, name text, det jsonb) returns void language sql as \$\$
    select pg_temp.ev(pg_temp.ms(h), 'agent_worker_w_1', 'session_worker_w_1', 'exec_bb_w',
                      'bridge', name, det) \$\$;
SQL
}

bb_seed_stdin() { # [now_ms] (reads SQL body from stdin; appends commit if absent)
    {
        bb_sql_seed_preamble "${1-}"
        cat
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"
}

bb_seed_reset_sql() { # (resets DB, sets seed_now, runs preamble + stdin SQL)
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    bb_seed_stdin "$seed_now"
}

bb_web_css_resolver_js() {
    cat <<'JS'
const rules = (css) => [...css.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/([^{}]+)\{([^{}]*)\}/g)].map((m) => {
  const decls = new Map();
  for (const d of m[2].split(";")) {
    const i = d.indexOf(":");
    if (i > 0) decls.set(d.slice(0, i).trim(), d.slice(i + 1).trim());
  }
  return { selector: m[1].trim(), decls };
});
const makeResolver = (ordered) => (theme) => {
  const tokens = new Map();
  for (const r of ordered) {
    if (!r.selector.includes(`[data-theme="${theme}"]`) && !/(^|\s)@theme\b/.test(r.selector)) continue;
    for (const [k, v] of r.decls) if (k.startsWith("--")) tokens.set(k, v);
  }
  return (name) => {
    let v = tokens.get(name);
    for (let depth = 0; v !== undefined && depth < 8; depth++) {
      const ref = /^var\((--[\w-]+)\s*(?:,[^)]*)?\)$/.exec(v);
      if (!ref) return v;
      v = tokens.get(ref[1]);
    }
    return v ?? null;
  };
};
JS
}

bb_web_build() { # <label>
    if (cd "$WORK/web" && npm run build -- --configLoader runner --outDir "$WORK/dist") >"$WORK/build.out" 2>&1; then
        return 0
    fi
    check_failed "$1 UI does not build: $(grep -E 'error|Error' "$WORK/build.out" | head -n 5 | tr '\n' ' ' | head -c 500)"
    return 1
}

bb_seed_sql() { # <sql-file>
    capture psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -f "$1"
    [ "$status" -eq 0 ] || harness "seeding $1 failed: $(err)"
}

bb_api_get() { # <path> [out-file]
    bb_ag_out=${2:-$WORK/api.json}
    bb_ag_code=$(curl -sS --noproxy '*' -o "$bb_ag_out" -w '%{http_code}' "$base$1" 2>/dev/null) || bb_ag_code=000
    [ "$bb_ag_code" = 200 ] || harness "GET $1 answered $bb_ag_code: $(head -c 300 "$bb_ag_out" 2>/dev/null)"
}

bb_api_post() { # <path> <json> [out-file]
    curl -sS --noproxy '*' -X POST -H 'Content-Type: application/json' \
        -H "Origin: $base" -d "$2" -o "${3:-$WORK/api.json}" -w '%{http_code}' \
        "$base$1" 2>/dev/null || printf '000'
}

bb_git_bare_repo() { # <bare-dir> <seed-dir> [file] [content]
    git init -q --bare --initial-branch=main "$1"
    git init -q --initial-branch=main "$2"
    printf '%s\n' "${4:-seed}" >"$2/${3:-README.md}"
    git -C "$2" add "${3:-README.md}"
    git -C "$2" commit -q -m "initial seed"
    git -C "$2" remote add origin "$1"
    git -C "$2" push -q origin main
    git -C "$2" rev-parse HEAD
}

bb_expect_failures_empty() {
    [ ! -s "$WORK/failures" ] || {
        asserted=1
        echo "${BB_SCENARIO_ID:-blackbox}: $(wc -l <"$WORK/failures") check(s) failed" >&2
        exit 1
    }
}

bb_make_quiet_engine() { # [path]
    bb_engine >"${1:-$WORK/claude}" <<'ENGINE'
#!/usr/bin/env bash
printf 'Welcome to Claude Code\n\n❯ '
while :; do
  if bb_read_line typed; then printf 'you: %s\n\nidle\n❯ ' "$typed"; fi
done
ENGINE
    chmod 755 "${1:-$WORK/claude}"
}

bb_run_node_test() { # <label> <test_file> <out_file> [ENV=val ...]
    bb_nt_label=$1 bb_nt_file=$2 bb_nt_out=$3
    shift 3
    if ! env "$@" node --test "$bb_nt_file" >"$bb_nt_out" 2>&1; then
        check_failed "$bb_nt_label: $(grep -E 'not ok|AssertionError|expected|actual|Error' "$bb_nt_out" | head -n 10 | tr '\n' ' ' | head -c 900)"
    fi
}

bb_control_record() { # <json>
    bb_cr_id=$(psql -d "$SPAWN_DB_NAME" -tA -v ON_ERROR_STOP=1 \
        -c "select spawn_control_record('$1'::jsonb)" 2>"$WORK/rec.err" | head -n 1)
    case "$bb_cr_id" in '' | *[!0-9]*) harness "writing $1 failed: $(head -c 300 "$WORK/rec.err")" ;; esac
    printf '%s\n' "$bb_cr_id"
}

bb_export_loop_env() { # [repo] [claude_prog]
    SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME" SPAWN_GIT_REPO=${1:-$repo}
    SPAWN_WORKSPACE_ROOT=$WORK/ws SPAWN_CLAUDE_PROGRAM=${2:-$WORK/claude} SPAWN_CLAUDE_PROJECTS=$WORK/projects
    BB_PROJECTS=$SPAWN_CLAUDE_PROJECTS BB_WORK=$WORK BB_PATH=$PATH
    SPAWN_WORKER=worker-bb SPAWN_LOOP_INTERVAL_MS=300 SPAWN_ALERT_CHECK_SECS=2
    SPAWN_MISSION_FILE=$WORK/mission.md SPAWN_DISK_WARN_GB=0 SPAWN_DISK_FLOOR_GB=0
    for bb_sv in ACTIVITY DELIVERY REVIEW GATE LANDING STOP HALTED; do
        eval "SPAWN_STALL_${bb_sv}_SECS=1800"
        export "SPAWN_STALL_${bb_sv}_SECS"
    done
    export SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_WORKSPACE_ROOT SPAWN_CLAUDE_PROGRAM \
        SPAWN_CLAUDE_PROJECTS BB_PROJECTS BB_WORK BB_PATH SPAWN_WORKER SPAWN_LOOP_INTERVAL_MS \
        SPAWN_ALERT_CHECK_SECS SPAWN_MISSION_FILE SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB
}

# bb_init_loop_world <id> <db_prefix> <hc_prefix> <diag_fn> [tools...]
bb_init_loop_world() {
    bb_ilw_id=$1 bb_ilw_db=$2 bb_ilw_hc=$3 bb_ilw_diag=$4
    shift 4
    bb_scenario_bootstrap "$bb_ilw_id" "$bb_ilw_db" --no-runtime-dir "$@"
    bb_herdr_setup "$bb_ilw_hc" "$WORK"
    loop_pid="" serve_pid=""
    cleanup() {
        bb_scenario_stop_loop
        stop_serve
        bb_stop_herdr
        bb_scenario_database_drop
        bb_rm_tree "$WORK"
    }
    finish() { bb_scenario_finish_hook "$bb_ilw_diag"; }
    trap finish EXIT
    trap 'exit 130' INT TERM
    bb_init_db_world
    bb_scenario_git_config
    repo=$WORK/repo.git
    bb_git_bare_repo "$repo" "$WORK/seed" README.md base >/dev/null
    bb_clear_spawn_env
    bb_export_loop_env
    mkdir -p "$SPAWN_WORKSPACE_ROOT" "$SPAWN_CLAUDE_PROJECTS" "$WORK/ctl/scenarios"
    : >"$SPAWN_MISSION_FILE"
    bb_make_stub_web "$WORK/web"
}
