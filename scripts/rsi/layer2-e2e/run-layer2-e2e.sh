#!/usr/bin/env bash
# Run the Layer-2 harness in deterministic dry-run or read-only live mode.
set -eu
umask 022

# Scrub inherited Git environment overrides before any dry-run git commands.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
      GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
      GIT_NAMESPACE GIT_SUPER_PREFIX GIT_PREFIX \
      GIT_CONFIG GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
mode="dry-run"
base_url=""
status_path=""
overall_timeout="30"
request_timeout="5"
poll_interval="1"

usage() {
    cat <<'EOF'
usage:
  run-layer2-e2e.sh [--mode dry-run]
  run-layer2-e2e.sh --mode live --base-url URL [options]

options:
  --status-path PATH       GET path when URL has no path (default: /api/status)
  --timeout SECONDS        overall polling budget (default: 30)
  --request-timeout SEC    per-HTTP-request timeout (default: 5)
  --poll-interval SEC      delay between unsuccessful polls (default: 1)
  -h, --help               show this help

If --base-url includes a non-root path, that exact read-only GET endpoint is
polled.  Live mode never connects to a database and never prints response
bodies.  The final stdout value is verify_invariants.py's JSON verdict.
EOF
}

fail_usage() {
    echo "run-layer2-e2e: $1" >&2
    usage >&2
    exit 2
}

while [ "$#" -gt 0 ]; do
    case $1 in
        --mode)
            [ "$#" -ge 2 ] || fail_usage "--mode requires a value"
            mode=$2
            shift 2
            ;;
        --mode=*)
            mode=${1#*=}
            shift
            ;;
        --base-url)
            [ "$#" -ge 2 ] || fail_usage "--base-url requires a value"
            base_url=$2
            shift 2
            ;;
        --base-url=*)
            base_url=${1#*=}
            shift
            ;;
        --status-path)
            [ "$#" -ge 2 ] || fail_usage "--status-path requires a value"
            status_path=$2
            shift 2
            ;;
        --status-path=*)
            status_path=${1#*=}
            shift
            ;;
        --timeout)
            [ "$#" -ge 2 ] || fail_usage "--timeout requires a value"
            overall_timeout=$2
            shift 2
            ;;
        --timeout=*)
            overall_timeout=${1#*=}
            shift
            ;;
        --request-timeout)
            [ "$#" -ge 2 ] || fail_usage "--request-timeout requires a value"
            request_timeout=$2
            shift 2
            ;;
        --request-timeout=*)
            request_timeout=${1#*=}
            shift
            ;;
        --poll-interval)
            [ "$#" -ge 2 ] || fail_usage "--poll-interval requires a value"
            poll_interval=$2
            shift 2
            ;;
        --poll-interval=*)
            poll_interval=${1#*=}
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            fail_usage "unknown argument"
            ;;
    esac
done

case "$mode" in
    dry-run|live) ;;
    *) fail_usage "--mode must be dry-run or live" ;;
esac
if [ "$mode" = "live" ] && [ -z "$base_url" ]; then
    fail_usage "live mode requires --base-url"
fi
if [ "$mode" = "dry-run" ] && [ -n "$base_url" ]; then
    fail_usage "--base-url is only valid with --mode live"
fi

work_root=""
# The trap invokes this on EXIT and on HUP/INT/TERM.
# shellcheck disable=SC2317
cleanup() {
    if [ -n "$work_root" ] && [ -d "$work_root" ]; then
        if ! python3 -I -c \
            'import shutil, sys; shutil.rmtree(sys.argv[1])' \
            "$work_root" >/dev/null 2>&1; then
            echo "run-layer2-e2e: warning: failed to remove temporary directory" >&2
        fi
    fi
    work_root=""
}
trap cleanup 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

work_root=$(mktemp -d "${TMPDIR:-/tmp}/layer2-e2e.XXXXXX")

if [ "$mode" = "dry-run" ]; then
    project="$work_root/project"
    test_log="$work_root/test-all.log"

    echo "layer2-e2e dry-run: building isolated fixture" >&2
    bash "$here/init-3domain-fixture.sh" "$project" >&2

    GIT_AUTHOR_NAME="Layer2 E2E"
    GIT_AUTHOR_EMAIL="layer2-e2e@example.invalid"
    GIT_COMMITTER_NAME="Layer2 E2E"
    GIT_COMMITTER_EMAIL="layer2-e2e@example.invalid"
    GIT_AUTHOR_DATE="2001-01-01T00:00:00+0000"
    GIT_COMMITTER_DATE="2001-01-01T00:00:00+0000"
    export GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
    export GIT_AUTHOR_DATE GIT_COMMITTER_DATE

    initial_main=$(git -C "$project" rev-parse --verify HEAD)
    for domain in billing inventory notifications; do
        git -C "$project" branch -q "fission/$domain" "$initial_main"
    done

    for domain in billing inventory notifications; do
        git -C "$project" checkout -q "fission/$domain"
        printf 'domain=%s\nchild=1\n' "$domain" \
            >"$project/$domain/fission-child.txt"
        git -C "$project" add -- "$domain/fission-child.txt"
        git -C "$project" -c commit.gpgsign=false commit -q \
            -m "feat($domain): fission child"

        changed=$(git -C "$project" diff-tree --no-commit-id --name-only -r HEAD)
        if [ "$changed" != "$domain/fission-child.txt" ]; then
            echo "layer2-e2e dry-run: branch $domain changed unexpected paths" >&2
            exit 1
        fi

        git -C "$project" checkout -q main
        git -C "$project" -c commit.gpgsign=false merge -q \
            --no-ff --no-edit "fission/$domain"
    done

    for domain in billing inventory notifications; do
        if [ ! -f "$project/$domain/fission-child.txt" ]; then
            echo "layer2-e2e dry-run: merge did not land $domain" >&2
            exit 1
        fi
    done
    if [ -n "$(git -C "$project" status --porcelain)" ]; then
        echo "layer2-e2e dry-run: fixture worktree is not clean after merges" >&2
        exit 1
    fi

    if ! "$project/test-all.sh" >"$test_log" 2>&1; then
        echo "layer2-e2e dry-run: domain tests failed" >&2
        cat "$test_log" >&2
        exit 1
    fi
    echo "layer2-e2e dry-run: three disjoint branches merged; tests green" >&2

    cat >"$work_root/telemetry.json" <<'EOF'
{
  "human_interventions": 0,
  "resident_missing_count": 0,
  "split_count": 3,
  "merged_children": 3,
  "expected_children": 3,
  "all_domains_green": true,
  "tick_p99_ms": 12.5,
  "stuck_false_positives": 0,
  "unhealthy_stalls": 0,
  "controller_state": "idle",
  "idle_allowed": true,
  "idle_healthy": true,
  "landings": 3,
  "elapsed_hours": 0.5,
  "cost_usd": 1.5,
  "objectives": 3
}
EOF
    if python3 -I "$here/verify_invariants.py" "$work_root/telemetry.json"; then
        exit 0
    else
        verdict_rc=$?
        exit "$verdict_rc"
    fi
fi

# Live mode: read-only HTTP GET polling.  There is deliberately no database
# URL, psql invocation, or database driver anywhere in this path.
telemetry="$work_root/live-telemetry.json"
fetch_rc=0
python3 -I - "$base_url" "$status_path" "$telemetry" \
    "$overall_timeout" "$request_timeout" "$poll_interval" <<'PY' || fetch_rc=$?
import http.client
import json
import math
import socket
import sys
import threading
import time
import urllib.error
import urllib.parse

(base_url, status_path, output_path, timeout_text,
 request_text, interval_text) = sys.argv[1:]


def bounded_number(text, name, *, strict):
    try:
        value = float(text)
    except ValueError:
        raise SystemExit(2)
    if not math.isfinite(value) or value < 0 or (strict and value == 0):
        raise SystemExit(2)
    return value


overall = bounded_number(timeout_text, "timeout", strict=False)
request_timeout = bounded_number(request_text, "request-timeout", strict=True)
interval = bounded_number(interval_text, "poll-interval", strict=False)

try:
    parts = urllib.parse.urlsplit(base_url)
    if "@" in parts.netloc:
        raise ValueError("userinfo forbidden")
    host = parts.hostname
    port = parts.port
    username = parts.username
    password = parts.password
    if parts.scheme not in ("http", "https") or not host:
        raise ValueError("unsupported scheme or host")
    if username is not None or password is not None:
        raise ValueError("userinfo forbidden")
    if parts.fragment:
        raise ValueError("fragment forbidden")
except ValueError:
    raise SystemExit(2)

if port is None:
    port = 443 if parts.scheme == "https" else 80

if status_path:
    if not status_path.startswith("/") or status_path.startswith("//"):
        raise SystemExit(2)
    path = status_path
    query = ""
elif parts.path and parts.path != "/":
    path = parts.path
    query = parts.query
else:
    path = "/api/status"
    query = ""

request_target = f"{path}?{query}" if query else path
conn_cls = (
    http.client.HTTPSConnection
    if parts.scheme == "https"
    else http.client.HTTPConnection
)


class DuplicateKeyError(ValueError):
    pass


def reject_constant(_value):
    raise ValueError("non-finite JSON constant")


def reject_duplicate_keys(pairs):
    out = {}
    for key, val in pairs:
        if key in out:
            raise DuplicateKeyError()
        out[key] = val
    return out


MAX_BYTES = 4 * 1024 * 1024
deadline = time.monotonic() + overall
attempt_num = 0


def abort_connection(state, lock):
    with lock:
        state["aborted"] = True
        sock = state.get("sock")
        resp = state.get("response")
        conn = state.get("conn")
        conn_sock = getattr(conn, "sock", None) if conn is not None else None
    sockets = []
    for candidate in (sock, conn_sock):
        if candidate is not None and not any(
            candidate is existing for existing in sockets
        ):
            sockets.append(candidate)
    for target_sock in sockets:
        try:
            target_sock.shutdown(socket.SHUT_RDWR)
        except Exception:
            pass
        try:
            target_sock.close()
        except Exception:
            pass
    for resource in (resp, conn):
        if resource is not None:
            try:
                resource.close()
            except Exception:
                pass


def run_attempt(attempt_deadline, state, state_lock):
    conn = None
    sock = None
    response = None
    try:
        with state_lock:
            if state["aborted"]:
                return
        rem = attempt_deadline - time.monotonic()
        if rem <= 0:
            return
        conn = conn_cls(host, port, timeout=rem)
        with state_lock:
            if state["aborted"]:
                return
            state["conn"] = conn
        conn.connect()
        sock = conn.sock
        with state_lock:
            state["sock"] = sock
            if state["aborted"]:
                return
        rem = attempt_deadline - time.monotonic()
        if rem <= 0:
            raise TimeoutError()
        if sock is not None:
            sock.settimeout(rem)
        conn.request(
            "GET",
            request_target,
            headers={"Accept": "application/json", "User-Agent": "spawn-layer2-e2e/1.0"},
        )
        rem = attempt_deadline - time.monotonic()
        if rem <= 0:
            raise TimeoutError()
        if conn.sock is not None:
            sock = conn.sock
        with state_lock:
            state["sock"] = sock
            if state["aborted"]:
                return
        if sock is not None:
            sock.settimeout(rem)
        response = conn.getresponse()
        with state_lock:
            state["response"] = response
            if state["aborted"]:
                return
        if response.status == 200:
            chunks = []
            total = 0
            reader = getattr(response, "read1", response.read)
            while True:
                with state_lock:
                    if state["aborted"]:
                        return
                rem = attempt_deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError()
                if sock is not None:
                    sock.settimeout(rem)
                chunk = reader(4096)
                if not chunk:
                    break
                total += len(chunk)
                if total > MAX_BYTES:
                    raise ValueError("response exceeds limit")
                chunks.append(chunk)
            if time.monotonic() > attempt_deadline:
                raise TimeoutError()
            raw = b"".join(chunks)
            text = raw.decode("utf-8")
            try:
                value = json.loads(
                    text,
                    parse_constant=reject_constant,
                    object_pairs_hook=reject_duplicate_keys,
                )
                if isinstance(value, dict):
                    with state_lock:
                        if not state["aborted"] and time.monotonic() <= attempt_deadline:
                            state["raw"] = raw
            except DuplicateKeyError:
                # Preserve exact raw JSON bytes so verify_invariants.py
                # emits a fail-closed duplicate-key verdict.
                with state_lock:
                    if not state["aborted"] and time.monotonic() <= attempt_deadline:
                        state["raw"] = raw
    except Exception:
        # Error text can contain connection details and concurrent aborts can
        # raise transport/IO errors; fail closed without emitting tracebacks.
        pass
    finally:
        for resource in (response, conn, sock):
            if resource is not None:
                try:
                    resource.close()
                except Exception:
                    pass


while True:
    now = time.monotonic()
    if attempt_num > 0 and now >= deadline:
        break
    attempt_num += 1
    rem_total = max(0.0, deadline - now)
    if overall > 0 and rem_total <= 0:
        break
    attempt_limit = request_timeout if overall == 0 else min(request_timeout, rem_total)
    attempt_deadline = now + attempt_limit
    state = {
        "conn": None,
        "sock": None,
        "response": None,
        "raw": None,
        "aborted": False,
    }
    state_lock = threading.Lock()

    worker = threading.Thread(
        target=run_attempt,
        args=(attempt_deadline, state, state_lock),
        daemon=True,
    )
    worker.start()
    join_budget = max(0.0, attempt_deadline - time.monotonic())
    worker.join(timeout=join_budget)
    if worker.is_alive() or time.monotonic() > attempt_deadline:
        abort_connection(state, state_lock)
        worker.join(timeout=0.05)
    else:
        with state_lock:
            payload = None if state["aborted"] else state["raw"]
        if payload is not None:
            with open(output_path, "wb") as handle:
                handle.write(payload)
            raise SystemExit(0)

    remaining = deadline - time.monotonic()
    if remaining <= 0:
        break
    time.sleep(min(interval, remaining))

raise SystemExit(3)
PY

if [ "$fetch_rc" -eq 2 ]; then
    echo "layer2-e2e live: invalid base URL, path, or timeout value" >&2
    exit 2
fi
if [ "$fetch_rc" -ne 0 ]; then
    echo "layer2-e2e live: no readable JSON status response before timeout" >&2
    # The verifier still receives JSON input and fails closed with a complete
    # missing-field verdict rather than reporting a successful collection.
    printf '{}\n' >"$telemetry"
fi

if python3 -I "$here/verify_invariants.py" "$telemetry"; then
    exit 0
else
    verdict_rc=$?
    exit "$verdict_rc"
fi
