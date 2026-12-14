#!/bin/sh
# Shared POSIX helpers for black-box scenarios (assertions, SQL, HTTP, pane, bb_engine).
set -eu

fail() { echo "blackbox: $*" >&2; exit 1; }
assert_eq() { [ "$1" = "$2" ] || fail "${3:-value}: expected [$2], got [$1]"; }
assert_contains() { case "$1" in *"$2"*) ;; *) fail "${3:-text}: expected to contain [$2], got [$1]" ;; esac; }
assert_not_contains() { case "$1" in *"$2"*) fail "${3:-text}: must not contain [$2]" ;; esac; }
assert_file() { [ -f "$1" ] || fail "missing file $1"; }
assert_no_file() { [ ! -e "$1" ] || fail "unexpected path $1"; }
sql() { $SPAWN_PSQL -d "$SPAWN_DB_NAME" -tA -c "$1"; }
scalar() { sql "$1" | head -1; }
capture() { status=0; "$@" >"$WORK/out.txt" 2>"$WORK/err.txt" || status=$?; return 0; }
out() { cat "$WORK/out.txt"; }
err() { cat "$WORK/err.txt"; }

bb_http() { # <file> <curl arguments...>
    bb_http_out=$1; shift
    bb_http_url="" bb_http_method=GET
    for bb_http_arg in "$@"; do
        case $bb_http_arg in
        http://* | https://*) bb_http_url=$bb_http_arg ;;
        -X | --request | -d | --data | --data-* | -F | --form) bb_http_method=POST ;;
        esac
    done
    bb_http_try=1 bb_http_first=""
    while :; do
        bb_http_rc=0
        bb_http_code=$(curl -sS -o "$bb_http_out" -w '%{http_code}' "$@" 2>"$bb_http_out.curl") || bb_http_rc=$?
        if [ "$bb_http_rc" -eq 0 ]; then
            if [ -n "$bb_http_first" ]; then
                printf 'answered on a retry; the first try: %s\n' "$bb_http_first" >"$bb_http_out.why"
            else
                : >"$bb_http_out.why"
            fi
            break
        fi
        bb_http_text=$(tr '\n' ' ' <"$bb_http_out.curl" | head -c 300)
        bb_http_alive=unknown
        if [ -n "${serve_pid-}" ]; then
            bb_http_alive=no
            if kill -0 "$serve_pid" 2>/dev/null; then bb_http_alive=yes; fi
        fi
        bb_http_why="curl exit $bb_http_rc: $bb_http_text (serve running: $bb_http_alive)"
        bb_http_again=no
        case $bb_http_rc in
        7) bb_http_again=yes ;;
        52 | 56) if [ "$bb_http_method" = GET ]; then bb_http_again=yes; fi ;;
        esac
        if [ "$bb_http_try" -eq 1 ] && [ "$bb_http_again" = yes ]; then
            bb_http_first=$bb_http_why
            echo "blackbox: $bb_http_method $bb_http_url: $bb_http_why; retrying once" >&2
            bb_http_try=2; sleep 1; continue
        fi
        printf '%s%s\n' "$bb_http_why" \
            "${bb_http_first:+; it failed on the retry too, the first try: $bb_http_first}" >"$bb_http_out.why"
        echo "blackbox: $bb_http_method $bb_http_url: no answer: $(cat "$bb_http_out.why")" >&2
        bb_http_code=000
        break
    done
    printf '%s\n' "${bb_http_code:-000}"
}
bb_http_why() { [ -s "$1.why" ] && printf ' (%s)' "$(cat "$1.why")"; }

wait_for() { # <quarter-seconds> <command...>
    limit=$1; shift; n=0
    while [ "$n" -lt "$limit" ]; do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 0.25; n=$((n + 1))
    done
    return 1
}

pane() {
    if command -v herdr_pane_text >/dev/null 2>&1; then
        herdr_pane_text "$(terminal)" 80
    elif [ -n "${SPAWN_HERDR_REAL_CORE_PROGRAM:-${SPAWN_HERDR_CORE_PROGRAM-}}" ] && [ -n "${HC_SOCKET-}" ]; then
        "${SPAWN_HERDR_REAL_CORE_PROGRAM:-$SPAWN_HERDR_CORE_PROGRAM}" read --lines 80 "$(terminal)"
    fi
}

terminal() {
    if command -v herdr_first_terminal >/dev/null 2>&1; then
        herdr_first_terminal
    elif [ -n "${SPAWN_HERDR_REAL_CORE_PROGRAM:-${SPAWN_HERDR_CORE_PROGRAM-}}" ] && [ -n "${HC_SOCKET-}" ]; then
        "${SPAWN_HERDR_REAL_CORE_PROGRAM:-$SPAWN_HERDR_CORE_PROGRAM}" ls --json 2>/dev/null | jq -r '(.terminals // [])[0].address // empty'
    fi
}

supervisor_turn_dump() {
    {
        echo "-- gave up waiting for: $1"
        echo "-- spawn_commands, newest 10:"
        sql "select concat_ws(' | ', id, principal, idempotency_key, session_id, state, 'attempt ' || lease_attempt,
                              'succeeded ' || coalesce(succeeded::text, '-'), 'created ' || created_at_ms,
                              'finished ' || coalesce(finished_at_ms::text, '-'), 'error ' || coalesce(left(error, 200), '-'),
                              coalesce(action ->> 'type', '-'), left(coalesce(action ->> 'text', ''), 160))
               from spawn_commands order by id desc limit 10" 2>&1
        echo "-- spawn_events, newest 40, oldest first:"
        sql "select concat_ws(' | ', e.id, e.recorded_at_ms, e.session_id, e.event_name, left(e.kind::text, 300))
               from (select * from spawn_events order by id desc limit 40) e order by e.id" 2>&1
        hs_dump_sock=${HERDR_UPSTREAM_SOCKET:-${HC_SOCKET-}}
        hs_dump_bin=${SPAWN_HERDR_REAL_CORE_PROGRAM:-${SPAWN_HERDR_CORE_PROGRAM-}}
        if [ -z "${WORK-}" ] || [ -z "$hs_dump_sock" ] || [ -z "$hs_dump_bin" ]; then
            echo "-- panes skipped: no scenario herdr-core socket under \$WORK or \$HERDR_SHORT_RUNTIME"
        elif [ -S "$hs_dump_sock" ]; then
            hs_dump_sess=${HERDR_UPSTREAM_SESSION:-${HC_SESSION-}}
            for addr in $(HC_SOCKET=$hs_dump_sock HC_SESSION=$hs_dump_sess "$hs_dump_bin" ls --json 2>/dev/null | jq -r '(.terminals // [])[] | .address // empty'); do
                echo "-- pane $addr, last 30 lines:"
                HC_SOCKET=$hs_dump_sock HC_SESSION=$hs_dump_sess "$hs_dump_bin" read --lines 30 "$addr" 2>&1 | tail -n 30
            done
        else
            echo "-- panes skipped: herdr-core socket not running ($hs_dump_sock)"
        fi
    } 2>&1 | sed -E 's#(://)[^@[:space:]]*@#\1***@#g' >&2 || true
}

bb_engine() {
    IFS= read -r bb_engine_first || fail "bb_engine: no engine on standard input"
    case $bb_engine_first in '#!'*bash*) ;; *) fail "bb_engine: the engine's first line is not a bash #! line: $bb_engine_first" ;; esac
    printf '%s\n' "$bb_engine_first"
    cat <<'READ'
# bb_read_line VAR: scripts/blackbox/assertions.sh's (bb_engine).
bb_rl_held=
bb_rl_ended=
bb_read_line() {
  [ -z "$bb_rl_ended" ] || exit 0
  local bb_rl_part bb_rl_status bb_rl_waits=0
  while :; do
    bb_rl_part='' bb_rl_status=0
    IFS= read -r -t 1 bb_rl_part || bb_rl_status=$?
    bb_rl_held=$bb_rl_held$bb_rl_part
    if [ "$bb_rl_status" != 0 ] && { [ "$bb_rl_status" -le 128 ] || [ -z "$bb_rl_held" ]; }; then
      [ "$bb_rl_status" != 1 ] || bb_rl_ended=1
      return "$bb_rl_status"
    fi
    if [ "$bb_rl_status" != 0 ]; then
      bb_rl_waits=$((bb_rl_waits + 1))
      [ "$bb_rl_waits" -ge 10 ] || continue
    fi
    printf -v "$1" '%s' "$bb_rl_held"
    bb_rl_held=
    return 0
  done
}
READ
    cat
}

# bb_skip_if_unchanged <skip-message> <paths...>
# Exits 0 if SPAWN_BASELINE_TREE is set and none of <paths...> differ from it.
bb_skip_if_unchanged() {
    bb_siu_msg=$1; shift
    bb_siu_base=${SPAWN_BASELINE_TREE-}
    [ -n "$bb_siu_base" ] && [ -d "$bb_siu_base" ] || return 0
    bb_siu_same=1
    for bb_siu_p in "$@"; do
        if [ -e "$bb_siu_p" ] || [ -e "$bb_siu_base/$bb_siu_p" ]; then
            diff -rq -- "$bb_siu_base/$bb_siu_p" "$bb_siu_p" >/dev/null 2>&1 || {
                bb_siu_same=""
                echo "changed against the base: $bb_siu_p"
            }
        fi
    done
    if [ -n "$bb_siu_same" ]; then echo "$bb_siu_msg"; exit 0; fi
}

# bb_poll_http <url> <out-file> -> sets $code (up to 50 x 0.1s)
bb_poll_http() {
    code="" bb_ph_i=0
    while [ "$bb_ph_i" -lt 50 ]; do
        bb_ph_i=$((bb_ph_i + 1))
        code=$(curl -s -o "$2" -w '%{http_code}' "$1" 2>/dev/null) || code=""
        [ -n "$code" ] && [ "$code" != 000 ] && break
        sleep 0.1
    done
}

bb_must_spawn() { capture "$SPAWN_BIN" "$@"; [ "$status" -eq 0 ] || harness "spawn $*: $(err)"; }
bb_task_state() { q "select state from mission_tasks where id = $1"; }
bb_record_id_agg() {
    q "select $1(e.id) from spawn_events e where e.session_id = 'session_control'
         and e.kind -> 'detail' -> 'record' ->> 'type' = '$2'
         and e.kind -> 'detail' -> 'record' ->> 'id' = '$3'"
}

# bb_claude_engine: wraps stdin (without shebang) with bb_engine + shared fake-Claude transcript preamble.
bb_claude_engine() {
    {
        cat <<'PREAMBLE'
#!/usr/bin/env bash
[ -n "${BB_PATH-}" ] && PATH=$BB_PATH && export PATH
native= start=new
while [ $# -gt 0 ]; do
  case "$1" in
  --resume) native=${2-} start=resume; shift ;;
  --session-id) native=${2-}; shift ;;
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
    "$SPAWN_EXECUTION_ID" "$count" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" "$native" "$1" >>"$transcript"
}
line_at() {
  count=$((count + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$1" "$native" "$2" >>"$transcript"
}
PREAMBLE
        cat
    } | bb_engine
}
