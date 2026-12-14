#!/bin/sh
# Objective 201: Jev relay (`scripts/jev-relay.py`) credential loading via
# $CREDENTIALS_DIRECTORY/typesafe.api-key (precedence, trailing-newline strip,
# leading-space preservation, missing/empty exit 78, TYPESAFE_API_KEY fallback),
# 502 error redaction (raw/trim/json/quote/slash), and non-followed 3xx redirects.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

NAME=201
BB_SCENARIO_ID=201
controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

failures=0
check_failed() {
    echo "blackbox: $*" >&2
    failures=$((failures + 1))
}

tree=$(pwd)
relay_script=$tree/scripts/jev-relay.py
[ -f "$relay_script" ] || harness "no scripts/jev-relay.py in $tree"
bb_scenario_require_tools python3 curl od
bb_scenario_new_work
upstream_pid="" relay_pid="" elsewhere_pid=""
cleanup() {
    set +e
    for p in "$relay_pid" "$upstream_pid" "$elsewhere_pid"; do bb_scenario_kill_pid "$p"; done
    bb_rm_tree "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

made_up() { printf 'ts-201-%s-%s' "$1" "$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"; }
CRED_KEY=$(made_up credential)
ENV_KEY=$(made_up variable)

cat >"$WORK/upstream.py" <<'EOF'
import json, os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
seen, port_file = sys.argv[1], sys.argv[2]
echo = os.path.join(os.path.dirname(seen), "echo")
class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *_): pass
    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length") or 0))
        open(seen, "a").write((self.headers.get("Authorization") or "(none)") + "\n")
        status, body = 200, b'{"answers":{}}'
        mode = open(echo).read().strip() if os.path.exists(echo) else ""
        key = (self.headers.get("Authorization") or "")[len("Bearer "):]
        if mode == "raw": status, body = 502, key.encode()
        elif mode == "trim": status, body = 502, ("token=" + key.strip() + ";").encode()
        elif mode == "json":
            status, body = 502, json.dumps({"error": "unauthorized", "detail": "Bearer " + key, "key": key}).encode()
        elif mode == "jsonslash":
            status, body = 502, json.dumps({"error": "unauthorized", "key": key}).replace("/", "\\/").encode()
        elif mode.startswith("redirect "):
            to = open(os.path.join(os.path.dirname(seen), "redirect-to")).read().strip()
            self.send_response(int(mode.split()[1]))
            self.send_header("Location", to)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        open(seen, "a").write("GET " + (self.headers.get("Authorization") or "(none)") + "\n")
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()
srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
open(port_file + ".tmp", "w").write(str(srv.server_address[1]))
os.rename(port_file + ".tmp", port_file)
srv.serve_forever()
EOF
python3 -I "$WORK/upstream.py" "$WORK/seen" "$WORK/upstream.port" &
upstream_pid=$!
UPSTREAM="http://127.0.0.1:$(bb_wait_port_file "$WORK/upstream.port" "hosted API" 100 "$upstream_pid")"

relay() {
    relay_log=$1
    shift
    RELAY_PORT=""
    env -i PATH="$PATH" TYPESAFE_BASE_URL="$UPSTREAM" JEV_RELAY_ADDRESS="127.0.0.1:0" "$@" \
        python3 -I "$relay_script" >"$relay_log" 2>&1 &
    relay_pid=$!
}
relay_port() {
    n=0
    while [ "$n" -lt 100 ]; do
        RELAY_PORT=$(sed -n 's|^jev-relay: http://127\.0\.0\.1:\([0-9][0-9]*\)/.*|\1|p' "$relay_log" | head -n 1)
        [ -z "$RELAY_PORT" ] || return 0
        kill -0 "$relay_pid" 2>/dev/null || return 0
        n=$((n + 1))
        sleep 0.1
    done
}
post() {
    relay_port
    [ -n "$RELAY_PORT" ] || return 0
    n=0
    while [ "$n" -lt 100 ]; do
        if curl -s --noproxy '*' -o "$WORK/answer" "http://127.0.0.1:$RELAY_PORT/healthz" 2>/dev/null; then
            curl -s --noproxy '*' --max-time 10 -H 'Content-Type: application/json' \
                -d '{"model":"jev","question":"state?"}' "http://127.0.0.1:$RELAY_PORT/v1/systemone" || true
            return 0
        fi
        kill -0 "$relay_pid" 2>/dev/null || return 0
        n=$((n + 1))
        sleep 0.1
    done
}
stop_relay() { bb_scenario_kill_pid "$relay_pid"; relay_pid=""; }
exits_alone() {
    n=0
    while kill -0 "$relay_pid" 2>/dev/null && [ "$n" -lt 100 ]; do
        n=$((n + 1))
        sleep 0.1
    done
    if kill -0 "$relay_pid" 2>/dev/null; then
        check_failed "$2 relay still running after 10 s"
        stop_relay
        EXITED=running
        return 0
    fi
    EXITED=0
    wait "$relay_pid" || EXITED=$?
    relay_pid=""
    [ "$EXITED" -ne 0 ] || check_failed "$2 relay exited 0"
}
no_key_in() { ! grep -qF -e "$CRED_KEY" -e "$ENV_KEY" "$1" || check_failed "$2 key leaked in output"; }
redact() { sed -e 's/ts-201-[a-z]*-[0-9a-f]*/<key>/g' -e 's/te-[0-9a-f]\{16\}/<key>/g' -e 's/sh-[0-9a-f]\{16\}/<key>/g' "$1" | head -c 200; }

creds=$WORK/creds
mkdir -m 700 "$creds"

# (1) raw credential (no newline)
printf '%s' "$CRED_KEY" >"$creds/typesafe.api-key"
: >"$WORK/seen"
relay "$WORK/relay1.log" CREDENTIALS_DIRECTORY="$creds"
answer=$(post)
stop_relay
[ "$answer" = '{"answers":{}}' ] || check_failed "(1) bad answer: [$answer]"
[ "$(cat "$WORK/seen")" = "Bearer $CRED_KEY" ] || check_failed "(1) upstream did not see credential"
no_key_in "$WORK/relay1.log" "(1)"

# (2) trailing newline stripped; credential wins over TYPESAFE_API_KEY
printf '%s\n' "$CRED_KEY" >"$creds/typesafe.api-key"
: >"$WORK/seen"
relay "$WORK/relay2.log" CREDENTIALS_DIRECTORY="$creds" TYPESAFE_API_KEY="$ENV_KEY"
answer=$(post)
stop_relay
[ "$(cat "$WORK/seen")" = "Bearer $CRED_KEY" ] || check_failed "(2) upstream did not see credential over env"
no_key_in "$WORK/relay2.log" "(2)"

# (3) missing & (4) empty credential both exit 78
check_bad_cred() { # <num> <expected_msg> <log>
    : >"$WORK/seen"
    relay "$3" CREDENTIALS_DIRECTORY="$creds" TYPESAFE_API_KEY="$ENV_KEY"
    exits_alone "$3" "($1)"
    [ "$EXITED" = running ] || [ "$EXITED" = 78 ] || check_failed "($1) exited $EXITED, not 78"
    grep -qF "$2" "$3" || check_failed "($1) log missing '$2'"
    [ ! -s "$WORK/seen" ] || check_failed "($1) reached upstream without valid credential"
    no_key_in "$3" "($1)"
}
rm "$creds/typesafe.api-key"
check_bad_cred 3 "the credential typesafe.api-key cannot be read" "$WORK/relay3.log"
: >"$creds/typesafe.api-key"
check_bad_cred 4 "the credential typesafe.api-key is empty" "$WORK/relay4.log"

# (5) fallback to TYPESAFE_API_KEY without CREDENTIALS_DIRECTORY
: >"$WORK/seen"
relay "$WORK/relay5.log" TYPESAFE_API_KEY="$ENV_KEY"
answer=$(post)
stop_relay
[ "$(cat "$WORK/seen")" = "Bearer $ENV_KEY" ] || check_failed "(5) upstream did not see TYPESAFE_API_KEY"
no_key_in "$WORK/relay5.log" "(5)"

# (6) leading space preserved
SPACE_KEY=" $CRED_KEY"
printf '%s' "$SPACE_KEY" >"$creds/typesafe.api-key"
: >"$WORK/seen"
relay "$WORK/relay6.log" CREDENTIALS_DIRECTORY="$creds"
answer=$(post)
stop_relay
[ "$(cat "$WORK/seen")" = "Bearer $SPACE_KEY" ] || check_failed "(6) leading space was not preserved"
no_key_in "$WORK/relay6.log" "(6)"

# (7) 502 error echoing key: never returned or logged
QUOTE_KEY="ts-201-quo\"te-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
SLASH_KEY="ts-201-sla/sh-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
for case in raw trim json quote slash; do
    mode=$case PAD_KEY=" $CRED_KEY " FIND=$CRED_KEY
    if [ "$case" = quote ]; then
        mode=json PAD_KEY=$QUOTE_KEY FIND=${QUOTE_KEY#*\"}
    elif [ "$case" = slash ]; then
        mode=jsonslash PAD_KEY=$SLASH_KEY FIND=${SLASH_KEY#*/}
    fi
    printf '%s' "$PAD_KEY" >"$creds/typesafe.api-key"
    printf '%s' "$mode" >"$WORK/echo"
    : >"$WORK/seen"
    relay "$WORK/relay7$case.log" CREDENTIALS_DIRECTORY="$creds"
    post >/dev/null
    code=$(curl -s --noproxy '*' --max-time 10 -o "$WORK/answer7$case" -w '%{http_code}' -H 'Content-Type: application/json' \
        -d '{"model":"jev","question":"state?"}' "http://127.0.0.1:$RELAY_PORT/v1/systemone" || true)
    stop_relay
    [ "$(head -n 1 "$WORK/seen")" = "Bearer $PAD_KEY" ] || check_failed "(7 $case) upstream missed credential"
    [ "$code" = 502 ] || check_failed "(7 $case) got $code, not 502"
    grep -qF "the hosted API answered 502" "$WORK/answer7$case" ||
        check_failed "(7 $case) missing relay reason: [$(redact "$WORK/answer7$case")]"
    ! grep -qF "$FIND" "$WORK/answer7$case" || check_failed "(7 $case) key leaked in answer"
    ! grep -qF "$FIND" "$WORK/relay7$case.log" || check_failed "(7 $case) key leaked in log"
done
rm -f "$WORK/echo"

# (8) 3xx redirects not followed
mkdir "$WORK/elsewhere"
python3 -I "$WORK/upstream.py" "$WORK/elsewhere/seen" "$WORK/elsewhere/port" &
elsewhere_pid=$!
printf 'http://127.0.0.1:%s/v1/systemone' "$(bb_wait_port_file "$WORK/elsewhere/port" "second host" 100 "$elsewhere_pid")" >"$WORK/redirect-to"
printf '%s' "$CRED_KEY" >"$creds/typesafe.api-key"
for code in 301 302 303 307 308; do
    printf 'redirect %s' "$code" >"$WORK/echo"
    : >"$WORK/seen"
    : >"$WORK/elsewhere/seen"
    relay "$WORK/relay8$code.log" CREDENTIALS_DIRECTORY="$creds"
    post >/dev/null
    got=$(curl -s --noproxy '*' --max-time 10 -o "$WORK/answer8$code" -w '%{http_code}' -H 'Content-Type: application/json' \
        -d '{"model":"jev","question":"state?"}' "http://127.0.0.1:$RELAY_PORT/v1/systemone" || true)
    stop_relay
    [ "$got" = "$code" ] || check_failed "(8 $code) got $got, not $code"
    grep -qF "the hosted API answered $code" "$WORK/answer8$code" || check_failed "(8 $code) missing relay reason"
    [ ! -s "$WORK/elsewhere/seen" ] || check_failed "(8 $code) redirect reached second host"
done
rm -f "$WORK/echo"
bb_scenario_kill_pid "$elsewhere_pid"
elsewhere_pid=""

if [ "$failures" -gt 0 ]; then
    echo "$NAME: $failures check(s) failed" >&2
    exit 1
fi
echo "$NAME: Jev relay credential loading, redaction, and redirect checks passed"
