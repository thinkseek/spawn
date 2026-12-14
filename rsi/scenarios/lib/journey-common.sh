#!/bin/sh
# Shared POSIX sh helpers for nightly journey scenarios (check-j*.sh, 029.sh, 175.sh).
# Sourced after resolving `controller`; safe under caller's `set -eu`.

# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

jn_finish_exit() { # <rc> <label>
    [ "$1" -eq 0 ] && exit 0
    [ "$1" -eq 1 ] && [ -n "${asserted-}" ] && exit 1
    [ "$1" -eq 130 ] && exit 130
    [ "$1" -eq 2 ] || printf '%s: harness: unexpected exit %s\n' "$2" "$1" >&2
    exit 2
}

jn_wait_subshell() { # <pid> <label>
    jn_ws_rc=0
    wait "$1" || jn_ws_rc=$?
    case "$jn_ws_rc" in
    0) ;;
    1) asserted=1; printf '%s: assertion failed (above)\n' "$2" >&2; exit 1 ;;
    *) harness "$2 exited $jn_ws_rc" ;;
    esac
}

jn_dump_tail() { # <label> <file> [lines]
    [ -s "$2" ] || return 0
    printf '%s:\n' "$1" >&2
    grep -v '^[[:space:]]*$' "$2" | tail -n "${3:-15}" >&2 || true
}

jn_dump_gate_records() { # <label> [db]
    [ -n "${database_made-}" ] || return 0
    printf '%s:\n' "$1" >&2
    psql -d "${2:-$SPAWN_DB_NAME}" -tA -c "select r ->> 'id', r ->> 'verdict',
           coalesce(r ->> 'class', '-'), left(coalesce(r ->> 'reason', ''), 160)
        from spawn_events e, lateral (select e.kind -> 'detail' -> 'record' as r) x
        where e.session_id = 'session_control' and r ->> 'type' = 'task.gated'
        order by e.session_seq" >&2 2>/dev/null || true
}

jn_dump_supervisor_digests() { # <label> [db]
    [ -n "${database_made-}" ] || return 0
    printf '%s:\n' "$1" >&2
    psql -d "${2:-$SPAWN_DB_NAME}" -tA -c "select id, action -> 'tags' from spawn_commands
        where session_id = 'session_supervisor' and principal = 'spawn-dispatch'
          and action ->> 'type' = 'input' and succeeded order by id" >&2 2>/dev/null || true
}

jn_seed_bares() { # <seed_dir> <bare1> [bare2 ...]
    jn_sb_seed=$1
    shift
    git init -q --initial-branch=main "$jn_sb_seed"
    printf 'base\n' >"$jn_sb_seed/README.md"
    git -C "$jn_sb_seed" add -A
    git -C "$jn_sb_seed" commit -qm base
    for jn_sb_bare in "$@"; do
        git init -q --bare --initial-branch=main "$jn_sb_bare"
        git -C "$jn_sb_seed" push -q "$jn_sb_bare" main:main
    done
}

jn_make_stub_gate() { # <gate_dir>
    mkdir -p "$1"
    printf '#!/bin/sh\nexit 0\n' >"$1/check-ok.sh"
    printf '# nothing protected\n' >"$1/protected"
}

jn_make_accept_gate() { # <gate_dir> <fake_gate_path> [judged_log]
    jn_make_stub_gate "$1"
    {
        echo '#!/bin/sh'
        [ -z "${3-}" ] || { : >"$3"; printf 'printf "%%s %%s\\n" "$2" "$3" >>'\''%s'\''\n' "$3"; }
        echo 'printf '\''{"verdict":"accepted"}\n'\'' >"$SPAWN_GATE_VERDICT"'
        echo 'echo '\''{"verdict":"accepted"}'\'''
    } >"$2"
    chmod 755 "$2"
}

jn_clear_env() {
    bb_clear_spawn_env
    for jn_ce_v in SPAWN_GATE_MIN_FREE_GB SPAWN_GATE_MIN_FREE_MEMORY_MB \
        SPAWN_INTEGRATE_GATES SPAWN_TEST_DATABASE_LOG SPAWN_GATE_HOST_FAULT_BACKOFF_SECS \
        SPAWN_STALL_DELIVERY_SECS SPAWN_STALL_ACTIVITY_SECS SPAWN_STALL_REVIEW_SECS \
        SPAWN_STALL_GATE_SECS SPAWN_STALL_LANDING_SECS SPAWN_STALL_STOP_SECS \
        SPAWN_STALL_HALTED_SECS SPAWN_DELIVERY_RETRY_SECS SPAWN_REISSUE_AFTER_SECS \
        SPAWN_DELIVERY_NOT_READY_MS SPAWN_LOOP_INTERVAL_MS SPAWN_EXEC_IMAGE \
        SPAWN_SUPERVISED SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB; do
        unset "$jn_ce_v" 2>/dev/null || true
    done
}

jn_export_loop_env() { # <repo> <claude_prog> [supervisor=0|1]
    bb_export_loop_env "$1" "$2"
    unset SPAWN_ALERT_CHECK_SECS SPAWN_MISSION_FILE 2>/dev/null || true
    mkdir -p "$SPAWN_WORKSPACE_ROOT"
    if [ "${3:-0}" = 1 ]; then
        SPAWN_SUPERVISOR=1 SPAWN_MISSION_FILE=$WORK/mission.md
        export SPAWN_SUPERVISOR SPAWN_MISSION_FILE
        : >"$SPAWN_MISSION_FILE"
    fi
}

jn_init_herdr_world() { # <id> <db_prefix> <herdr_prefix> [tools...]
    jn_ihw_id=$1 jn_ihw_db=$2 jn_ihw_hp=$3
    shift 3
    bb_scenario_bootstrap "$jn_ihw_id" "$jn_ihw_db" --no-runtime-dir "$@"
    # shellcheck source=scripts/blackbox/lib-herdr.sh
    . "$controller/scripts/blackbox/lib-herdr.sh"
    herdr_setup "$WORK" "$jn_ihw_hp"
    database_made="" loop_pid=""
    # shellcheck source=scripts/blackbox/assertions.sh
    . "$controller/scripts/blackbox/assertions.sh"
    bb_scenario_install_db_fail
    bb_scenario_git_config
}

jn_init_db_retry() { bb_scenario_init_db; }

jn_integrate_once() { # <gate_prog> <root> <log> [env args...]
    jn_io_g=$1 jn_io_r=$2 jn_io_l=$3
    shift 3
    capture env -u SPAWN_TEST_DATABASE_URL SPAWN_GATE="$jn_io_g" \
        SPAWN_GATE_MIN_FREE_GB=0 SPAWN_GATE_MIN_FREE_MEMORY_MB=1 "$@" \
        "$SPAWN_BIN" integrate --once --root "$jn_io_r"
    cat "${CAP:-$WORK}/out.txt" "${CAP:-$WORK}/err.txt" >>"$jn_io_l"
    [ "$status" -eq 0 ] || fail "integrate exited $status: $(err | tail -n 3)"
}

jn_write_put_engine() { # <path> <engine_log>
    cat >"$1" <<EOF
#!/bin/sh
printf 'Welcome to Claude Code\n\n❯ '
while IFS= read -r line; do
  case "\$line" in
  put\ *)
    set -- \${line#put }
    printf '%s\n' "\$2" >"\$1" || exit 3
    printf '%s %s\n' "\$1" "\$2" >>'$2'
    [ "\$3" = exit ] && exit 0
    printf '\nwrote %s\n❯ ' "\$1" ;;
  *) printf '\n%s\n❯ ' "echo: \$line" ;;
  esac
done
EOF
    chmod 755 "$1"
}

jn_write_engine() { # <path> (reads body from stdin after standard transcript header)
    {
        cat <<'HEADER'
#!/usr/bin/env bash
native= mode=new settings=
while [ $# -gt 0 ]; do
  case "$1" in
  --resume) native=${2-}; mode=resume; shift ;;
  --session-id) native=${2-}; mode=new; shift ;;
  --settings) settings=${2-}; shift ;;
  esac
  shift
done
dir=$BB_PROJECTS/$(printf '%s' "$PWD" | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$dir"
transcript=$dir/$native.jsonl
count=0
line() {
  count=$((count + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" "$native" "$1" \
    >>"$transcript"
}
tool_use() { line "\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"$1\",\"name\":\"Bash\",\"input\":{}}]}"; }
tool_res() { line "\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$1\",\"content\":\"ok\"}]}"; }
turn_ends() { printf '\n%s\n❯ ' "$1"; sleep 1; line '"type":"system","subtype":"turn_duration","durationMs":1'; }
write_report() {
  mkdir -p .spawn
  printf '## Outcome\ndone\n## What changed\n%s\n## Open issues\nnone\n' "$1" >.spawn/report.md
}
wait_pushed() { # <git_dir> <agent> <file> [secs]
  wp_end=$(($(date +%s) + ${4:-30}))
  until [ "$(git --git-dir="$1" show "refs/heads/spawn/$2:$3" 2>/dev/null)" = "$(cat "$3")" ]; do
    [ "$(date +%s)" -ge "$wp_end" ] && break
    sleep 0.2
  done
}
report_written() { # <file> <git_dir> <agent> [secs] [summary]
  turn_ends "wrote $1"
  wait_pushed "$2" "$3" "$1" "${4:-30}"
  line '"type":"user","message":{"role":"user","content":"report"}'
  sleep 2
  write_report "${5:-$1}"
}
HEADER
        cat
    } | bb_engine >"$1"
    chmod 755 "$1"
}

jn_write_run_loop() { # <path>
    cat >"$1" <<'EOF'
#!/bin/sh
while [ ! -f "$WORK/loop.stop" ]; do
    SPAWN_DATABASE_URL=${BB_LOOP_DATABASE_URL:-$SPAWN_DATABASE_URL} "$SPAWN_BIN" loop \
        --repo "$BB_REPO" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1 &
    child=$!
    printf '%s\n' "$child" >"$WORK/loop.pid"
    printf '%s start %s\n' "$(date +%s%3N)" "$child" >>"$WORK/loop-runs.log"
    status=0
    wait "$child" || status=$?
    printf '%s exit %s %s\n' "$(date +%s%3N)" "$child" "$status" >>"$WORK/loop-runs.log"
    [ ! -f "$WORK/loop.stop" ] || exit 0
    sleep 5
done
EOF
}

jn_start_run_loop() { bb_run_loop_start "${1:-$WORK/run-loop.sh}"; }

jn_mission_add() { # <text> [extra args...]
    jn_ma_text=$1
    shift
    capture "$SPAWN_BIN" mission add --text "$jn_ma_text" "$@"
    [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
    jn_ma_id=$(jq -r .mission "${CAP:-$WORK}/out.txt")
    [ -n "$jn_ma_id" ] && [ "$jn_ma_id" != null ] || harness "mission add printed no id: $(out)"
    printf '%s\n' "$jn_ma_id"
}

jn_mission_add_gated() { # <text> <source> <gate> [extra configure args...]
    jn_mag_text=$1 jn_mag_src=$2 jn_mag_gate=$3
    shift 3
    jn_mag_id=$(jn_mission_add "$jn_mag_text" --source "$jn_mag_src")
    capture "$SPAWN_BIN" mission configure --id "$jn_mag_id" --gate "$jn_mag_gate" --accept gate "$@"
    [ "$status" -eq 0 ] || harness "mission configure failed: $(err)"
    printf '%s\n' "$jn_mag_id"
}

jn_resident_add() { # <name> <charter> [--start]
    capture "$SPAWN_BIN" resident propose --name "$1" --charter "$2"
    [ "$status" -eq 0 ] || harness "resident propose $1 failed: $(err)"
    capture "$SPAWN_BIN" resident approve --name "$1"
    [ "$status" -eq 0 ] || harness "resident approve $1 failed: $(err)"
    [ "${3-}" != "--start" ] || jn_submit_ok bb-harness "agent_resident_$1" "session_resident_$1" \
        "bb-start-$1" '{"type":"start","engine":"claude","prompt":""}'
}

jn_task_assign() { # <mission> <kind> <worker> <brief> [extra args...]
    jn_ta_m=$1 jn_ta_k=$2 jn_ta_w=$3 jn_ta_b=$4
    shift 4
    capture "$SPAWN_BIN" task assign --mission "$jn_ta_m" --kind "$jn_ta_k" \
        --worker "$jn_ta_w" --brief "$jn_ta_b" "$@"
    [ "$status" -eq 0 ] || harness "task assign ($jn_ta_w) failed: $(err)"
    jn_ta_id=$(jq -r .task "${CAP:-$WORK}/out.txt")
    [ -n "$jn_ta_id" ] && [ "$jn_ta_id" != null ] || harness "task assign printed no id: $(out)"
    printf '%s\n' "$jn_ta_id"
}

jn_submit_ok() { # <principal> <agent> <session> <key> <action>
    capture "$SPAWN_BIN" submit --principal "$1" --agent "$2" --session "$3" --key "$4" --action "$5"
    [ "$status" -eq 0 ] || harness "submit $4 failed: $(err)"
}

jn_wait_for() { # <secs> <sleep> <cmd...>
    jn_wf_lim=$1 jn_wf_slp=$2
    shift 2
    jn_wf_end=$(($(now) + jn_wf_lim))
    until "$@"; do
        [ "$(now)" -lt "$jn_wf_end" ] || return 1
        sleep "$jn_wf_slp"
    done
}

jn_jq_is() { printf '%s' "$1" | jq -e "$2" >/dev/null 2>&1; }
jn_task_state() { q "select state from mission_tasks where id = $1"; }
jn_halted() { q "select coalesce(halted, '') from mission_missions where id = $1"; }
jn_baseline() { q "select coalesce(baseline, '') from mission_missions where id = $1"; }
jn_mcol() { q "select coalesce((to_jsonb(m) ->> '$2'), '') from mission_missions m where id = $1"; }
jn_tcol() { q "select coalesce((to_jsonb(t) ->> '$2'), '') from mission_tasks t where id = $1"; }
jn_last_event() { q "select coalesce(max(id), 0) from spawn_events"; }
jn_rec_ms() { q "select recorded_at_ms from spawn_events where id = $1"; }
jn_tasks_line() { q "select string_agg(id || ':' || state, ' ' order by id) from mission_tasks"; }
jn_control_field() { q "select coalesce(kind -> 'detail' -> 'record' ->> '$2', '') from spawn_events where id = $1"; }
jn_now_ms() { date +%s%3N; }
jn_secs() { awk -v ms="$1" 'BEGIN { printf "%.1f", ms / 1000 }'; }
jn_holds() { # <commit> <path> <dir1> [dir2...]
    jn_h_c=$1 jn_h_p=$2
    shift 2
    for jn_h_d in "$@"; do
        git --git-dir="$jn_h_d" cat-file -e "$jn_h_c:$jn_h_p" 2>/dev/null && return 0
    done
    return 1
}

jn_ctrl_count() { # <task_id> <type> [verdict]
    jn_cc_v=${3-}
    q "select count(*) from spawn_events where session_id = 'session_control'
        and kind -> 'detail' -> 'record' ->> 'type' = '$2'
        and kind -> 'detail' -> 'record' ->> 'id' = '$1'
        and ('$jn_cc_v' = '' or kind -> 'detail' -> 'record' ->> 'verdict' = '$jn_cc_v')"
}
jn_ctrl_at() { # <task_id> <type>
    q "select min(recorded_at_ms) from spawn_events where session_id = 'session_control'
        and kind -> 'detail' -> 'record' ->> 'type' = '$2'
        and kind -> 'detail' -> 'record' ->> 'id' = '$1'"
}
jn_ctrl_field() { # <task_id> <type> <field> [verdict]
    jn_cf_v=${4-}
    q "select kind -> 'detail' -> 'record' ->> '$3' from spawn_events where session_id = 'session_control'
          and kind -> 'detail' -> 'record' ->> 'type' = '$2' and kind -> 'detail' -> 'record' ->> 'id' = '$1'
          and ('$jn_cf_v' = '' or kind -> 'detail' -> 'record' ->> 'verdict' = '$jn_cf_v') order by id desc limit 1"
}
jn_ctrl_records() { # <type> <key> <val>
    sql "select e.recorded_at_ms || '|' || (e.kind -> 'detail' -> 'record')::text from spawn_events e
          where e.session_id = 'session_control' and e.kind -> 'detail' -> 'record' ->> 'type' = '$1'
            and e.kind -> 'detail' -> 'record' ->> '$2' = '$3' order by e.session_seq"
}
jn_first_verdict() { # <task_id> <after_id>
    q "select e.id || ' ' || (e.kind -> 'detail' -> 'record' ->> 'verdict') from spawn_events e
        where e.session_id = 'session_control' and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
          and e.kind -> 'detail' -> 'record' ->> 'verdict' <> 'stale'
          and e.kind -> 'detail' -> 'record' ->> 'id' = '$1' and e.id > $2 order by e.id limit 1"
}
jn_expect_fields() { # <event_id> <label> key=val ...
    jn_ef_id=$1 jn_ef_lbl=$2
    shift 2
    for jn_ef_kv in "$@"; do
        assert_eq "$(jn_control_field "$jn_ef_id" "${jn_ef_kv%%=*}")" "${jn_ef_kv#*=}" "$jn_ef_lbl ${jn_ef_kv%%=*}"
    done
}
jn_expect_mcols() { # <mission_id> <label> col=val ...
    jn_em_id=$1 jn_em_lbl=$2
    shift 2
    for jn_em_kv in "$@"; do
        assert_eq "$(jn_mcol "$jn_em_id" "${jn_em_kv%%=*}")" "${jn_em_kv#*=}" "$jn_em_lbl ${jn_em_kv%%=*}"
    done
}
jn_check_due() { # <ran> <due> <label>
    case "$2" in
    '' | *[!0-9]*) measured_fail "$3 missing due time" ;;
    *) [ -n "$1" ] && [ "$1" -ge "$2" ] || measured_fail "$3 ran at ${1:-none} before due $2" ;;
    esac
}

JN_DIGEST_TAGS="select c.id, tag from spawn_commands c,
    lateral jsonb_array_elements_text(
        case when jsonb_typeof(c.action -> 'tags') = 'array' then c.action -> 'tags' else '[]'::jsonb end) tag
    where c.session_id = 'session_supervisor' and c.principal = 'spawn-dispatch'
      and c.action ->> 'type' = 'input' and c.state = 'finished' and c.succeeded"
jn_digest_count() { q "select count(*) from ($JN_DIGEST_TAGS) d where d.tag like '$1'"; }
jn_digest_text() { sql "select action ->> 'text' from spawn_commands where id = (select min(d.id) from ($JN_DIGEST_TAGS) d where d.tag = '$1')"; }
jn_gate_verdicts() {
    q "select coalesce(string_agg(kind -> 'detail' -> 'record' ->> 'verdict', ' ' order by id), '')
         from spawn_events where session_id = 'session_control'
          and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
          and kind -> 'detail' -> 'record' ->> 'id' = '$1'"
}
jn_session_waiting() {
    [ "$(q "select coalesce(observation ->> 'state', '') from spawn_session_state where session_id = '$1'")" = WAITING ] &&
        [ "$(q "select count(*) from agent_executions where session_id = '$1' and ended_at_ms is null")" -ge 1 ]
}
jn_ping_supervisor() { # <part> (uses globals pings, next_ping)
    [ "$(now)" -ge "${next_ping:-0}" ] || return 0
    next_ping=$(($(now) + 8)) pings=$((${pings:-0} + 1))
    jn_submit_ok bb-harness agent_supervisor session_supervisor "bb-ping-$1-$pings" '{"type":"input","text":"ping"}'
}

# --- 028 recovery shared suite (check-j06-recover-a & check-j07-recover-b) ----

jn_recover_write_relay() { # <work_dir>
    cat >"$1/relay.py" <<'EOF'
import json, os, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
work = sys.argv[1]
relay = os.path.join(work, "relay")
BODIES = {
    200: {"id": "msg_bb", "type": "message", "role": "assistant", "model": "claude-bb",
          "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
          "usage": {"input_tokens": 1, "output_tokens": 1}},
    529: {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}},
    401: {"type": "error", "error": {"type": "authentication_error",
          "message": "OAuth token has expired. Please obtain a new token or refresh your existing token."}},
    400: {"type": "error", "error": {"type": "invalid_request_error",
          "message": "prompt is too long: 210511 tokens > 200000 maximum"}},
}
def words(p):
    try: return open(p).read().split()
    except OSError: return []
class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args): pass
    def answer(self, st, body):
        data = json.dumps(body).encode()
        self.send_response(st)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def do_GET(self): self.answer(200, {"ok": True})
    def do_POST(self):
        n = int(self.headers.get("content-length") or 0)
        if n: self.rfile.read(n)
        agent = self.headers.get("x-bb-agent", "-")
        native = self.headers.get("x-claude-code-session-id", "-")
        tok = self.headers.get("authorization", "").replace("Bearer ", "", 1) or "-"
        mode, st = words(os.path.join(relay, agent)) or ["ok"], 200
        if mode[0] == "overloaded": st = 529
        elif mode[0] == "auth" and tok != (mode[1] if len(mode) > 1 else ""): st = 401
        elif mode[0] == "too_long":
            p = os.path.join(relay, agent + ".exhausted")
            ex = words(p)
            if not ex:
                open(p, "w").write(native + "\n")
                ex = [native]
            if native in ex: st = 400
        open(os.path.join(work, "relay.log"), "a").write("%d %s %s %d %s\n" % (time.time() * 1000, agent, native, st, tok))
        self.answer(st, BODIES[st])
srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
open(os.path.join(work, "relay.port.partial"), "w").write(str(srv.server_address[1]))
os.rename(os.path.join(work, "relay.port.partial"), os.path.join(work, "relay.port"))
srv.serve_forever()
EOF
}

jn_recover_write_engine() { # <path>
    jn_write_engine "$1" <<'ENGINE'
agent=$SPAWN_AGENT_ID
base=$(printf '%s' "$settings" | jq -r '.env.ANTHROPIC_BASE_URL // empty' 2>/dev/null)
printf '%s\n' "$$" >"$BB_WORK/pid-$agent"
api_error() {
  text=$(printf '%s' "$3" | jq -Rs .)
  msg="\"id\":\"msg_$count\",\"model\":\"<synthetic>\",\"role\":\"assistant\",\"type\":\"message\""
  line "\"type\":\"assistant\",\"isApiErrorMessage\":true,\"error\":\"$1\",\"apiErrorStatus\":$2,\"message\":{$msg,\"stop_reason\":\"stop_sequence\",\"content\":[{\"type\":\"text\",\"text\":$text}]}"
  printf '\nclaude: %s\n\n❯ ' "$3"
}
ask() {
  token=$(jq -r '.claudeAiOauth.accessToken // empty' "$CLAUDE_CONFIG_DIR/.credentials.json" 2>/dev/null)
  code=$(curl -s --noproxy '*' -o /dev/null -w '%{http_code}' --max-time 10 -X POST \
    -H "x-bb-agent: $agent" -H "x-claude-code-session-id: $native" \
    -H "authorization: Bearer $token" -H 'content-type: application/json' \
    --data '{"model":"claude-bb","max_tokens":1,"messages":[{"role":"user","content":"next step"}]}' \
    "$base/v1/messages" 2>/dev/null) || code=000
}
step() {
  if [ -f "$BB_WORK/ctl/$agent.exit" ]; then rm -f "$BB_WORK/ctl/$agent.exit"; printf '\nbye\n'; exit 0; fi
  if [ -f "$BB_WORK/ctl/$agent.enospc" ]; then
    printf '\nError: ENOSPC: no space left on device, write\n    at Object.writeFileSync (node:fs:2425:20)\n'
    exit 1
  fi
  if [ -f "$BB_WORK/ctl/$agent.edit" ]; then
    rm -f "$BB_WORK/ctl/$agent.edit"
    dd if="$BB_WORK/patch" of=data/big.bin bs=1048576 seek=7 conv=notrunc 2>/dev/null || exit 3
    printf 'edited\n' >>"$BB_WORK/engine.log"; printf '\nedited\n'; exit 0
  fi
  ask
  case "$code" in
  200) ;;
  529) api_error overloaded 529 'API Error: 529 {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}'; return 1 ;;
  401)
    e401='API Error: 401 {"type":"error","error":{"type":"authentication_error",'
    e401="${e401}\"message\":\"OAuth token has expired. Please obtain a new token or refresh your existing token.\"}} · Please run /login"
    api_error authentication_failed 401 "$e401"; return 1 ;;
  400) api_error invalid_request 400 'Prompt is too long'; return 1 ;;
  *) api_error unknown null "API Error: Connection error. (HTTP $code)"; return 1 ;;
  esac
  n=0
  [ -f work.txt ] && n=$(wc -l <work.txt)
  n=$((n + 1)) id="toolu_${SPAWN_EXECUTION_ID}_$count"
  line "\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"$id\",\"name\":\"Bash\",\"input\":{}}],\"stop_reason\":\"tool_use\"}"
  printf 'work %s\n' "$n" >>work.txt
  printf '%s %s\n' "$(date +%s%3N)" "$n" >"$BB_WORK/last-$agent.$$" && mv -f "$BB_WORK/last-$agent.$$" "$BB_WORK/last-$agent"
  sleep 0.2
  line "\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$id\",\"content\":\"ok\"}]}"
  sleep 0.8
}
turns=0
turn() {
  turns=$((turns + 1)) how=$mode lines=0 valid=valid
  [ "$turns" -le 1 ] || how=input
  if [ -f work.txt ]; then
    lines=$(wc -l <work.txt)
    valid=$(awk 'BEGIN { ok = 1 } $0 != "work " NR { ok = 0 } END { print ok ? "valid" : "invalid" }' work.txt)
  fi
  printf '%s %s %s %s %s %s %s %s\n' "$(date +%s%3N)" "$agent" "$SPAWN_SESSION_ID" \
    "$SPAWN_EXECUTION_ID" "$native" "$how" "$lines" "$valid" >>"$BB_WORK/turns.log"
  if [ -f "$BB_WORK/big-agent" ] && [ "$agent" = "$(cat "$BB_WORK/big-agent" 2>/dev/null)" ] && [ ! -f "$BB_WORK/big.written" ]; then
    mkdir -p data || exit 3
    cp "$BB_WORK/big.v1" data/big.bin || exit 3
    printf 'small text\n' >data/notes.txt || exit 3
    printf 'wrote\n' >>"$BB_WORK/engine.log"
    : >"$BB_WORK/big.written"
  fi
  printf '\n✻ Working… (esc to interrupt)\n\n❯ '
  while step; do :; done
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in *BB:WORK*) : >"$BB_WORK/working-$agent" ;; esac
  elif [ "$pending" = 1 ]; then
    pending=0
    if [ -f "$BB_WORK/working-$agent" ]; then turn
    else line '"type":"system","subtype":"turn_duration","durationMs":1'; printf '\nidle\n❯ '
    fi
  fi
done
ENGINE
}

jn_recover_credentials() { # <token> <expires_ms>
    printf '{"claudeAiOauth":{"accessToken":"%s","expiresAt":%s}}\n' "$1" "$2" >"$WORK/claude-config/.credentials.json.partial"
    mv "$WORK/claude-config/.credentials.json.partial" "$WORK/claude-config/.credentials.json"
}

jn_recover_diagnostics() { # <id>
    jn_dump_tail "$1: the loop's last lines" "$WORK/loop.log" 12
    jn_dump_tail "$1: the engines' last turns" "$WORK/turns.log" 8
    [ -z "${database_made-}" ] || {
        printf '%s: interruption records:\n' "$1" >&2
        psql -d "$SPAWN_DB_NAME" -tA -c "select r ->> 'type', r ->> 'execution_id', r ->> 'cause', r ->> 'path'
            from spawn_events e, lateral (select e.kind -> 'detail' -> 'record' as r) x
            where e.session_id = 'session_control' and r ->> 'type' like 'execution.%'
            order by e.session_seq" >&2 2>/dev/null || true
    }
}

jn_recover_export_env() { # <loop_db_url> <relay_port>
    jn_clear_env
    jn_export_loop_env "$repo" "$WORK/claude" 1
    unset SPAWN_LOOP_INTERVAL_MS 2>/dev/null || true
    BB_LOOP_DATABASE_URL=$1 BB_REPO=$repo CLAUDE_CONFIG_DIR=$WORK/claude-config
    SPAWN_MODEL_RELAY="http://127.0.0.1:$2" SPAWN_DISK_WARN_GB=2 SPAWN_DISK_FLOOR_GB=1
    SPAWN_RECOVER_BACKOFF_SECS=2 SPAWN_RECOVER_MODEL_BACKOFF_SECS=2
    SPAWN_RECOVER_AUTH_RETRY_SECS=600 SPAWN_RECOVER_PROBE_SECS=2
    export BB_LOOP_DATABASE_URL BB_REPO CLAUDE_CONFIG_DIR SPAWN_MODEL_RELAY \
        SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB SPAWN_RECOVER_BACKOFF_SECS \
        SPAWN_RECOVER_MODEL_BACKOFF_SECS SPAWN_RECOVER_AUTH_RETRY_SECS SPAWN_RECOVER_PROBE_SECS
    mkdir -p "$WORK/state"
    : >"$WORK/turns.log"
    : >"$WORK/relay.log"
    : >"$WORK/loop-runs.log"
}

jn_rec_init() { # <id> <db_prefix> <extra_pid_var> [extra_tools...]
    jn_ri_id=$1 jn_ri_db=$2 jn_ri_pv=$3
    shift 3
    jn_init_herdr_world "$jn_ri_id" "$jn_ri_db" "$jn_ri_id" psql git jq od bash sed awk curl python3 sha256sum "$@"
    wrapper_pid="" relay_pid=""
    eval "$jn_ri_pv=''"
    stop_loop() { bb_run_loop_stop; }
    cleanup() {
        stop_loop
        herdr_cleanup
        eval "jn_ri_extra=\${$jn_ri_pv-}"
        for pid in $relay_pid $jn_ri_extra; do bb_scenario_kill_pid "$pid"; done
        bb_scenario_database_drop
        bb_scenario_remove_work_writable
    }
    finish() {
        bb_finish_begin
        [ "$rc" -eq 0 ] || jn_recover_diagnostics "$BB_SCENARIO_ID"
        cleanup
        jn_finish_exit "$rc" "$BB_SCENARIO_ID"
    }
    trap finish EXIT
    trap 'exit 130' INT TERM
    bb_scenario_database_create
    measured_fail() { fail "$*"; }
    note() { echo "$BB_SCENARIO_ID: $*"; }
    repo=$WORK/repo.git
    jn_seed_bares "$WORK/seed" "$repo"
    mkdir -p "$WORK/relay" "$WORK/ctl" "$WORK/claude-config"
    jn_recover_write_relay "$WORK"
    jn_recover_write_engine "$WORK/claude"
    jn_write_run_loop "$WORK/run-loop.sh"
}

jn_rec_assign_labels() { # <mission> <labels> [big_mission]
    jn_resident_add keeper "Holds a task of the 028 mission."
    for jn_rl_l in $2; do
        if [ "$jn_rl_l" = keeper ]; then
            jn_rl_t=$(jn_task_assign "$1" resident keeper "Work through the steps until stopped. BB:WORK")
        elif [ "$jn_rl_l" = exit ] && [ -n "${3-}" ]; then
            jn_rl_t=$(jn_task_assign "$3" ephemeral "$jn_rl_l" "Work through the steps until stopped. BB:WORK")
        else
            jn_rl_t=$(jn_task_assign "$1" ephemeral "$jn_rl_l" "Work through the steps until stopped. BB:WORK")
        fi
        jn_rec_put "$jn_rl_l" task "$jn_rl_t"
        jn_rec_put "$jn_rl_l" agent "$(jn_tcol "$jn_rl_t" agent_id)"
        jn_rec_put "$jn_rl_l" session "$(jn_tcol "$jn_rl_t" session_id)"
    done
}

jn_rec_put() { printf '%s\n' "$3" >"$WORK/state/$1.$2"; }
jn_rec_get() { cat "$WORK/state/$1.$2" 2>/dev/null || true; }
jn_rec_live_exec() { q "select execution_id from agent_executions where session_id = '$1' and ended_at_ms is null order by started_at_ms desc, execution_id desc limit 1"; }
jn_rec_ended_at() { q "select ended_at_ms from agent_executions where session_id = '$1' and execution_id = '$2'"; }
jn_rec_end_of() { q "select coalesce(cause, '-') || ' exit_code=' || coalesce(exit_code::text, 'null') from agent_executions where session_id = '$1' and execution_id = '$2'"; }
jn_rec_records_of() { jn_ctrl_records "$1" execution_id "$2"; }
jn_rec_interrupted() { jn_rec_records_of execution.interrupted "$1" | awk -F'|' -v t="${2:-0}" '$1 >= t { print; exit }'; }
jn_rec_cleared() { jn_rec_records_of execution.cleared "$1" | awk -F'|' -v t="${2:-0}" '$1 >= t { print; exit }'; }
jn_rec_attempt_of() { printf '%s' "$1" | jq -r '.attempt // empty'; }
jn_rec_max_command() { q "select coalesce(max(id), 0) from spawn_commands"; }
jn_rec_commands_after() {
    sql "select id || '|' || principal || '|' || idempotency_key || '|' || (action ->> 'type') || '|'
                || created_at_ms || '|' || coalesce(succeeded::text, 'open')
           from spawn_commands where session_id = '$1' and id > $2 and principal not like 'bb-%'
            and action ->> 'type' in ('resume', 'start', 'input') order by id"
}
jn_rec_revival_key() {
    q "select id || '|' || (action ->> 'type') || '|' || created_at_ms || '|' || coalesce(succeeded::text, 'open')
         from spawn_commands where session_id = '$1' and idempotency_key = 'recover-$2-$3'"
}
jn_rec_turn_after() { awk -v a="$1" -v t="$2" '$2 == a && $1 > t { print; exit }' "$WORK/turns.log"; }
jn_rec_last_line() {
    jn_rl=$(cat "$WORK/last-$1" 2>/dev/null) || jn_rl=""
    case "$jn_rl" in [0-9]*\ [0-9]*) echo "$jn_rl" ;; *) echo "0 0" ;; esac
}
jn_rec_working() { set -- "$(jn_rec_last_line "$1")"; [ "$(($(jn_now_ms) - ${1%% *}))" -lt 3000 ]; }
jn_rec_branch_git() {
    for jn_gd in "$SPAWN_WORKSPACE_ROOT"/.sources/*.git "$repo"; do
        git --git-dir="$jn_gd" rev-parse -q --verify "refs/heads/$1" >/dev/null 2>&1 && { echo "$jn_gd"; return 0; }
    done
    echo none
}
jn_rec_branch_show() {
    jn_gd=$(jn_rec_branch_git "$1")
    [ "$jn_gd" = none ] || git --git-dir="$jn_gd" show "refs/heads/$1:work.txt" 2>/dev/null || true
}
jn_rec_branch_lines() { jn_rec_branch_show "$1" | wc -l | tr -d ' '; }
jn_rec_branch_valid() { jn_rec_branch_show "$1" | awk 'BEGIN { ok = 1 } $0 != "work " NR { ok = 0 } END { print ok ? "valid" : "invalid" }'; }
jn_rec_relay_requests() {
    awk -v a="$1" -v f="$2" -v t="$3" -v s="${4-}" \
        '$2 == a && $1 >= f && $1 <= t && (s == "" || $4 == s) { n++ } END { print n + 0 }' "$WORK/relay.log"
}
jn_rec_loop_exits_since() { awk -v t="$1" '$2 == "exit" && $1 >= t { n++ } END { print n + 0 }' "$WORK/loop-runs.log"; }
jn_rec_describe() { # <label> <fault ms> <cmd id>
    jn_da=$(jn_rec_get "$1" agent) jn_ds=$(jn_rec_get "$1" session)
    jn_sent=$(jn_rec_commands_after "$jn_ds" "$3" | awk -F'|' -v t="$2" '{ printf "%s%s %s by %s %.1f s after", (n++ ? "; " : ""), $4, $3, $2, ($5 - t) / 1000 }')
    jn_trn=$(jn_rec_turn_after "$jn_da" "$2")
    if [ -n "$jn_trn" ]; then
        # shellcheck disable=SC2086
        set -- "$2" $jn_trn
        printf 'revivals [%s]; its engine worked again %s s after (%s, native %s, found %s lines, %s)' \
            "${jn_sent:-none}" "$(jn_secs $(($2 - $1)))" "$7" "$(printf '%s' "$6" | cut -c1-8)" "$8" "$9"
    else
        printf 'revivals [%s]; its engine never worked again' "${jn_sent:-none}"
    fi
}
jn_rec_snapshot() { # <label>
    jn_ss=$(jn_rec_get "$1" session)
    jn_rec_put "$1" exec "$(jn_rec_live_exec "$jn_ss")"
    jn_rec_put "$1" native "$(q "select e.kind -> 'detail' ->> 'native_session_id' from spawn_events e
        where e.session_id = '$jn_ss' and e.event_name = 'session.native_started' order by e.id desc limit 1")"
    jn_rec_put "$1" command "$(jn_rec_max_command)"
    jn_rec_put "$1" written "$(jn_rec_last_line "$(jn_rec_get "$1" agent)" | cut -d' ' -f2)"
    jn_rec_put "$1" fault "$(jn_now_ms)"
}
jn_rec_wait_working() { # <labels>
    jn_ww_end=$(($(date +%s) + 120))
    for jn_ww_l in $1; do
        jn_ww_a=$(jn_rec_get "$jn_ww_l" agent)
        until [ "$(jn_rec_branch_lines "$jn_ww_a")" -ge 3 ] && jn_rec_working "$jn_ww_a"; do
            [ "$(date +%s)" -lt "$jn_ww_end" ] || harness "$jn_ww_a did not start working within 120 s (tasks: $(jn_tasks_line))"
            sleep 0.5
        done
    done
}
jn_rec_check_branches() { # <labels>
    for jn_cb_l in $1; do
        jn_cb_a=$(jn_rec_get "$jn_cb_l" agent)
        [ "$(jn_rec_branch_valid "$jn_cb_a")" = valid ] ||
            measured_fail "(10) $jn_cb_a's branch work.txt is not lines 1..n in order: work was lost or doubled"
    done
}
jn_rec_check_worked() { # <check> <label> <from ms> <resume|new> <bound ms>
    jn_cw_a=$(jn_rec_get "$2" agent)
    until [ -n "$(jn_rec_turn_after "$jn_cw_a" "$(jn_rec_get "$2" fault)")" ] || [ "$(jn_now_ms)" -ge $(($3 + $5)) ]; do sleep 0.5; done
    jn_cw_t=$(jn_rec_turn_after "$jn_cw_a" "$(jn_rec_get "$2" fault)") jn_cw_w=$(jn_rec_get "$2" written)
    [ -n "$jn_cw_t" ] || { measured_fail "($1) $jn_cw_a's engine never worked again"; return 0; }
    # shellcheck disable=SC2086
    set -- "$@" $jn_cw_t
    jn_rec_put "$2" resumed "$6"
    jn_rec_put "$2" took "$(($6 - $3))"
    [ "$(($6 - $3))" -le "$5" ] ||
        measured_fail "($1) $jn_cw_a's engine worked again $(jn_secs $(($6 - $3))) s after; within $(jn_secs "$5") s"
    jn_cw_nat=$(jn_rec_get "$2" native)
    if [ "$4" = resume ]; then
        [ "${10}" = "$jn_cw_nat" ] ||
            measured_fail "($1) $jn_cw_a went on in another native session (${10}, was $jn_cw_nat); it resumes its own"
    else
        [ "${10}" != "$jn_cw_nat" ] && [ "${11}" = new ] ||
            measured_fail "($1) $jn_cw_a went on in its exhausted native session ($jn_cw_nat, ${11}); a handoff starts a new one"
    fi
    [ "${12}" -ge "${jn_cw_w:-0}" ] && [ "${13}" = valid ] ||
        measured_fail "($1) $jn_cw_a's workspace held ${12} lines (${13}) when it went on; it had written ${jn_cw_w:-0}: work was lost"
}
jn_rec_check_int() { # <check> <exec> <from_ms> <jq_expr> <missing_msg> <mismatch_msg> -> sets rec_at, rec_json
    jn_ci_r=$(jn_rec_interrupted "$2" "$3")
    if [ -z "$jn_ci_r" ]; then
        measured_fail "($1) $5"
        return 1
    fi
    rec_at=${jn_ci_r%%|*} rec_json=${jn_ci_r#*|}
    jn_jq_is "$rec_json" "$4" || measured_fail "($1) $6: $rec_json"
    return 0
}
jn_rec_check_cleared() { # <check> <exec> <from_ms> <ref_ms> <max_ms> <what>
    jn_cc_r=$(jn_rec_cleared "$2" "$3")
    if [ -z "$jn_cc_r" ]; then
        measured_fail "($1) no execution.cleared for $6"
    elif [ "$5" -gt 0 ] && [ "$((${jn_cc_r%%|*} - $4))" -gt "$5" ]; then
        measured_fail "($1) $6 cleared $(jn_secs $((${jn_cc_r%%|*} - $4))) s after; within $(jn_secs "$5") s"
    fi
}
jn_submit_raw() { # <agent> <session> <key> <action>
    capture "$SPAWN_BIN" submit --agent "$1" --session "$2" --key "$3" --action "$4"
    [ "$status" -eq 0 ] || fail "submit $3 exited $status: $(err)"
}
jn_exec_ended() { q "select count(*) from agent_executions where session_id = '$1' and ended_at_ms is not null"; }
jn_cmd_ok() { # <key> <label> [wait_secs]
    if [ -n "${3-}" ]; then
        jn_wait_for "$3" 0.25 sh -c "[ \"\$(psql -d \"$SPAWN_DB_NAME\" -tA -c \"select state from spawn_commands where idempotency_key = '$1'\")\" = finished ]" ||
            harness "$2: the loop did not finish command $1 within $3 s"
    fi
    jn_co_s=$(q "select state || ' ' || coalesce(succeeded::text, '') || ' ' || coalesce(error, '') from spawn_commands where idempotency_key = '$1'")
    case "$jn_co_s" in
    "finished true "*) ;;
    *"pane never became ready"* | *"does not accept input"* | *"terminal disappeared"*) harness "$2: $jn_co_s" ;;
    *) fail "$2: $jn_co_s" ;;
    esac
}

jn_append_record() { # <json>
    q "select out_id from spawn_append_trusted('agent_control', 'session_control', null,
         'control', null, jsonb_build_object('name', 'control.recorded',
         'detail', jsonb_build_object('record', \$j\$$1\$j\$::jsonb)))"
}

jn_start_fake_judge() { # <work_dir> -> sets judge_pid, judge_port
    mkdir -p "$1/judge"
    cat >"$1/judge/judge.py" <<'PY'
import json, os, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
work = sys.argv[1]
class Judge(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *_args): pass
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        try: session = json.loads(body).get("state", {}).get("session_id", "")
        except ValueError: session = ""
        try: stuck_s = open(os.path.join(work, "stuck-sessions")).read().split()
        except OSError: stuck_s = []
        stuck = 0.9 if session in stuck_s else 0.05
        ans = json.dumps({"answers": {"semantic_state": {"choice": "WAITING", "confidence": 0.9},
            "needs_human": {"noul": 0.3}, "stuck": {"noul": stuck}}}).encode()
        with open(os.path.join(work, "judge.log"), "a") as log:
            log.write("%d %s %s\n" % (int(time.time() * 1000), session, stuck))
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(ans)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(ans)
srv = HTTPServer(("127.0.0.1", 0), Judge)
with open(os.path.join(work, "judge.port.partial"), "w") as f: f.write(str(srv.server_address[1]))
os.rename(os.path.join(work, "judge.port.partial"), os.path.join(work, "judge.port"))
srv.serve_forever()
PY
    : >"$1/stuck-sessions"
    : >"$1/judge.log"
    python3 -I "$1/judge/judge.py" "$1" >"$1/judge.out" 2>&1 &
    judge_pid=$!
    judge_port=$(bb_wait_port_file "$1/judge.port" "the fake judge" 100 "$judge_pid")
}

jn_git_rev() { git --git-dir="$1" rev-parse --verify --quiet "$2" || echo none; }

jn_ctrl_event_id() { # <min|max> <type> <id> [extra_sql]
    q "select coalesce($1(id), 0) from spawn_events where session_id = 'session_control'
          and kind -> 'detail' -> 'record' ->> 'type' = '$2'
          and kind -> 'detail' -> 'record' ->> 'id' = '$3' ${4-}"
}

jn_wait_int() { # <secs> <cmd...>
    jn_wi_end=$(($(now) + $1))
    shift
    while :; do
        integrate_once
        "$@" && return 0
        [ "$(now)" -lt "$jn_wi_end" ] || return 1
        sleep 0.5
    done
}

jn_wait_state() { # <task> <state> <secs> <fail_fn> <msg>
    jn_ws_t=$1 jn_ws_st=$2 jn_ws_s=$3 jn_ws_fn=$4 jn_ws_msg=$5
    jn_ws_end=$(($(now) + jn_ws_s))
    until [ "$(jn_task_state "$jn_ws_t")" = "$jn_ws_st" ]; do
        [ "$(now)" -lt "$jn_ws_end" ] || "$jn_ws_fn" "$jn_ws_msg (state: $(jn_task_state "$jn_ws_t"))"
        sleep 0.5
    done
}

jn_expect_contains_all() { # <haystack> <label> <needle...>
    jn_ec_h=$1 jn_ec_l=$2
    shift 2
    for jn_ec_n in "$@"; do
        assert_contains "$jn_ec_h" "$jn_ec_n" "$jn_ec_l"
    done
}
