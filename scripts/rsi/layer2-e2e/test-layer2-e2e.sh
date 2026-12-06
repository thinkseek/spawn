#!/bin/sh
# Hermetic Layer-2 harness tests: no network, database, or real repository.
set -eu
umask 022

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
work=""

cleanup() {
    if [ -n "${work:-}" ] && [ -d "$work" ]; then
        if ! python3 -I -c \
            'import shutil, sys; shutil.rmtree(sys.argv[1])' \
            "$work" >/dev/null 2>&1; then
            echo "test-layer2-e2e: warning: failed to remove temporary directory" >&2
        fi
    fi
    work=""
}
trap cleanup 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

work=$(mktemp -d "${TMPDIR:-/tmp}/layer2-e2e-test.XXXXXX")

mkdir "$work/tmp"

echo "layer2-e2e test: dry-run end to end" >&2
if ! TMPDIR="$work/tmp" bash "$here/run-layer2-e2e.sh" --mode dry-run \
        >"$work/dry-verdict.json" 2>"$work/dry-run.log"; then
    echo "layer2-e2e test: dry-run failed; runner output:" >&2
    cat "$work/dry-run.log" >&2
    exit 1
fi

python3 -I - "$here" "$work" <<'PY'
import copy
import json
import subprocess
import sys
from pathlib import Path

here = Path(sys.argv[1])
work = Path(sys.argv[2])
verify = here / "verify_invariants.py"
runner = here / "run-layer2-e2e.sh"
cases_dir = work / "cases"
cases_dir.mkdir()

EXPECTED_GATES = {
    "zero_human_interventions",
    "zero_resident_missing",
    "fission_merge_convergence",
    "controller_tick_latency",
    "zero_stuck_healthy_idle",
}

BASE = {
    "human_interventions": 0,
    "resident_missing_count": 0,
    "split_count": 3,
    "merged_children": 3,
    "expected_children": 3,
    "all_domains_green": True,
    "tick_p99_ms": 12.5,
    "stuck_false_positives": 0,
    "unhealthy_stalls": 0,
    "controller_state": "idle",
    "idle_allowed": True,
    "idle_healthy": True,
    "landings": 6,
    "elapsed_hours": 2.0,
    "cost_usd": 1.25,
    "objectives": 5,
}

negative_count = 0
pass_count = 0


def invoke_raw(name, raw, expect_success):
    global negative_count, pass_count
    path = cases_dir / (name + ".json")
    path.write_bytes(raw)
    completed = subprocess.run(
        [sys.executable, "-I", str(verify), str(path)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=10,
        check=False,
    )
    try:
        verdict = json.loads(completed.stdout.decode("utf-8"))
    except Exception:
        raise AssertionError(
            f"{name}: stdout was not a JSON verdict (rc={completed.returncode})"
        )
    assert isinstance(verdict, dict), name
    assert set(verdict["gates"]) == EXPECTED_GATES, name
    assert "Traceback" not in completed.stderr.decode("utf-8", "replace"), name
    if expect_success:
        assert completed.returncode == 0, (name, verdict.get("errors"))
        assert verdict["ok"] is True and verdict["passed"] is True, name
        assert verdict["verdict"] == "PASS" and verdict["status"] == "pass", name
        assert all(verdict["gates"].values()), name
        pass_count += 1
    else:
        assert completed.returncode != 0, f"{name}: unexpectedly passed"
        assert verdict["ok"] is False and verdict["passed"] is False, name
        assert verdict["verdict"] == "FAIL" and verdict["status"] == "fail", name
        assert verdict["errors"], f"{name}: failure had no error explanation"
        negative_count += 1
    return verdict


def invoke(name, updates=None, remove=(), expect_success=False):
    payload = copy.deepcopy(BASE)
    for key in remove:
        payload.pop(key, None)
    if updates:
        payload.update(updates)
    return invoke_raw(
        name,
        json.dumps(payload).encode("utf-8"),
        expect_success=expect_success,
    )


# Dry-run verdict and metric arithmetic.
dry = json.loads((work / "dry-verdict.json").read_text(encoding="utf-8"))
assert dry["ok"] is True and dry["verdict"] == "PASS", dry.get("errors")
assert set(dry["gates"]) == EXPECTED_GATES
assert dry["metrics"] == {
    "landings_per_hour": 6.0,
    "usd_per_objective": 0.5,
    "tick_p99_ms": 12.5,
}, dry["metrics"]
assert list((work / "tmp").iterdir()) == [], "runner temp directory was not cleaned"

# Gate 1: human intervention.
invoke("gate1-human", {"human_interventions": 1})

# Gate 2: missing resident.
invoke("gate2-resident", {"resident_missing_count": 1})

# Gate 3: every convergence sub-condition.
invoke("gate3-no-split", {"split_count": 0})
invoke("gate3-merge-mismatch", {"merged_children": 2})
invoke("gate3-domains-red", {"all_domains_green": False})

# Gate 4: strict p99 boundary (1000.0 ms is not below 1000.0).
invoke("gate4-p99-equal-limit", {"tick_p99_ms": 1000.0})
invoke("gate4-p99-over-limit", {"tick_p99_ms": 1000.1})
invoke("boundary-p99-below-limit", {"tick_p99_ms": 999.999}, expect_success=True)

# Gate 5: stuck false positive, unhealthy stall, and unhealthy/disallowed idle.
invoke("gate5-stuck-false-positive", {"stuck_false_positives": 1})
invoke("gate5-unhealthy-stall", {"unhealthy_stalls": 1})
invoke("gate5-idle-unhealthy", {"idle_healthy": False})
invoke("gate5-idle-disallowed", {"idle_allowed": False})
invoke("gate5-controller-unhealthy", {"controller_state": "unreachable"})

# Every required field is fail-closed when absent.
required = [
    "human_interventions",
    "resident_missing_count",
    "split_count",
    "merged_children",
    "expected_children",
    "all_domains_green",
    "tick_p99_ms",
    "stuck_false_positives",
    "unhealthy_stalls",
    "controller_state",
    "idle_healthy",
    "landings",
    "elapsed_hours",
    "cost_usd",
    "objectives",
]
for field in required:
    invoke("missing-" + field, remove=(field,))

# Invalid types, ranges, and zero denominators.
invoke("invalid-human-string", {"human_interventions": "0"})
invoke("invalid-green-integer", {"all_domains_green": 1})
invoke("invalid-expected-zero", {"expected_children": 0})
invoke("invalid-p99-string", {"tick_p99_ms": "12.5"})
invoke("invalid-idle-health-string", {"idle_healthy": "true"})
invoke("invalid-elapsed-zero", {"elapsed_hours": 0})
invoke("invalid-objectives-zero", {"objectives": 0})
invoke("invalid-cost-negative", {"cost_usd": -0.01})
invoke("invalid-count-negative", {"stuck_false_positives": -1})

# Malformed JSON, non-object roots, non-finite numbers, and duplicate keys.
invoke_raw("malformed-json", b"{not-json", False)
invoke_raw("empty-json", b"", False)
invoke_raw("array-root", b"[]", False)
invoke_raw("null-root", b"null", False)
invoke_raw("nan-number", b'{"human_interventions": NaN}', False)
invoke_raw(
    "duplicate-key",
    b'{"human_interventions":0,"human_interventions":0}',
    False,
)

# Nearest-rank latency samples and direct metric passthrough are supported.
samples_payload = copy.deepcopy(BASE)
samples_payload.pop("tick_p99_ms")
samples_payload["tick_latencies_ms"] = [10.0, 20.0, 30.0]
samples_verdict = invoke_raw(
    "latency-samples",
    json.dumps(samples_payload).encode("utf-8"),
    True,
)
assert samples_verdict["metrics"]["tick_p99_ms"] == 30.0

direct_metrics = copy.deepcopy(BASE)
for key in ("landings", "elapsed_hours", "cost_usd", "objectives"):
    direct_metrics.pop(key)
direct_metrics["landings_per_hour"] = 3.0
direct_metrics["usd_per_objective"] = 0.25
invoke_raw(
    "direct-metrics",
    json.dumps(direct_metrics).encode("utf-8"),
    True,
)

wrapped = {"telemetry": BASE}
invoke_raw("wrapped-telemetry", json.dumps(wrapped).encode("utf-8"), True)

# Stdin mode is also isolated and never requires the script directory on
# sys.path.
stdin_run = subprocess.run(
    [sys.executable, "-I", str(verify)],
    input=json.dumps(BASE).encode("utf-8"),
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    timeout=10,
    check=False,
)
assert stdin_run.returncode == 0, stdin_run.stdout.decode("utf-8", "replace")
assert json.loads(stdin_run.stdout)["ok"] is True

# R2 regressions: unknown/not_started supervisor state, contradictory tick p99,
# large integer precision, duration underflow, and rate overflow fail closed.
invoke(
    "supervisor-not-started-with-healthy-top-level",
    {"supervisor": {"state": {"kind": "not_started", "reason": "no_session"}}},
)
invoke(
    "supervisor-not-started",
    {"supervisor": {"state": {"kind": "not_started", "reason": "no_session"}}},
    remove=("controller_state",),
)
invoke(
    "supervisor-stopped",
    {"supervisor": {"state": {"kind": "stopped"}}},
    remove=("controller_state",),
)
for bad_wrapped_name, bad_sup in (
    ("wrapped-telemetry-supervisor-not-started", {"kind": "not_started", "reason": "no_session"}),
    ("wrapped-telemetry-supervisor-stopped", {"kind": "stopped"}),
    ("wrapped-telemetry-supervisor-unknown", {"kind": "unknown_kind"}),
):
    bad_wrapped_verdict = invoke_raw(
        bad_wrapped_name,
        json.dumps({"supervisor": {"state": bad_sup}, "telemetry": BASE}).encode("utf-8"),
        False,
    )
    assert bad_wrapped_verdict["gates"]["zero_stuck_healthy_idle"] is False, bad_wrapped_name

bad_wrapped_run_verdict = invoke_raw(
    "wrapped-run-supervisor-not-started",
    json.dumps(
        {
            "supervisor": {"state": {"kind": "not_started", "reason": "no_session"}},
            "run": BASE,
        }
    ).encode("utf-8"),
    False,
)
assert bad_wrapped_run_verdict["gates"]["zero_stuck_healthy_idle"] is False
invoke_raw(
    "wrapped-telemetry-supervisor-running",
    json.dumps({"supervisor": {"state": {"kind": "running"}}, "telemetry": BASE}).encode("utf-8"),
    True,
)

# #498 regressions: outer `idle` / `idle_state` objects in dict, bool and
# str forms are validated beside the wrapped telemetry. The headline
# contradiction is an outer idle envelope claiming idle-but-unhealthy
# while the wrapped telemetry is the healthy BASE: the fifth gate must
# fail instead of trusting only the flat outer keys.
outer_idle_negative = [
    ("outer-idle-dict-unhealthy-false", {"idle": {"state": "idle", "healthy": False}}),
    ("outer-idle-dict-kind-needs-human", {"idle": {"kind": "needs_human"}}),
    ("outer-idle-dict-state-stuck", {"idle": {"state": "stuck"}}),
    ("outer-idle-dict-state-unreachable", {"idle": {"state": "unreachable"}}),
    ("outer-idle-dict-state-bad-type", {"idle": {"state": 7}}),
    ("outer-idle-dict-health-string", {"idle": {"state": "idle", "healthy": "true"}}),
    ("outer-idle-dict-allowed-false", {"idle": {"state": "idle", "allowed": False}}),
    ("outer-idle-str-stalled", {"idle": "stalled"}),
    ("outer-idle-str-empty", {"idle": "   "}),
    ("outer-idle-wrong-type", {"idle": 123}),
    ("outer-idle-null", {"idle": None}),
    (
        "outer-idle-state-dict-unhealthy-false",
        {"idle_state": {"state": "idle", "healthy": False}},
    ),
    ("outer-idle-state-str-degraded", {"idle_state": "degraded"}),
    ("outer-idle-state-dict-ok-false", {"idle_state": {"state": "idle", "ok": False}}),
]
for case_name, outer_fragment in outer_idle_negative:
    payload = dict(outer_fragment)
    payload["telemetry"] = BASE
    outer_verdict = invoke_raw(
        case_name, json.dumps(payload).encode("utf-8"), False
    )
    assert (
        outer_verdict["gates"]["zero_stuck_healthy_idle"] is False
    ), case_name

# The same contradiction is caught when the wrapped record is under `run`.
bad_run_outer = invoke_raw(
    "outer-idle-run-wrapper-contradiction",
    json.dumps({"idle": {"state": "idle", "healthy": False}, "run": BASE}).encode("utf-8"),
    False,
)
assert bad_run_outer["gates"]["zero_stuck_healthy_idle"] is False

outer_idle_positive = [
    ("outer-idle-dict-healthy", {"idle": {"state": "idle", "healthy": True}}),
    ("outer-idle-dict-active", {"idle": {"state": "running", "healthy": True}}),
    (
        "outer-idle-dict-full-aliases",
        {"idle_state": {"state": "idle", "idle_healthy": True, "idle_allowed": True}},
    ),
    ("outer-idle-bool-true", {"idle": True}),
    ("outer-idle-bool-false", {"idle": False}),
    ("outer-idle-str-idle", {"idle": "idle"}),
    ("outer-idle-state-str-healthy-idle", {"idle_state": "healthy_idle"}),
    (
        "outer-idle-both-forms-consistent",
        {"idle": "idle", "idle_state": {"state": "idle", "healthy": True}},
    ),
]
for case_name, outer_fragment in outer_idle_positive:
    payload = dict(outer_fragment)
    payload["telemetry"] = BASE
    invoke_raw(case_name, json.dumps(payload).encode("utf-8"), True)

# The exact #498 example shape: the gate fails and the diagnostic names the
# contradictory outer field (input values are never echoed).
headline_outer = invoke_raw(
    "issue-498-headline-outer-idle-contradiction",
    json.dumps(
        {"idle": {"state": "idle", "healthy": False}, "telemetry": BASE}
    ).encode("utf-8"),
    False,
)
assert headline_outer["gates"]["zero_stuck_healthy_idle"] is False
assert any("outer:idle.healthy" in error for error in headline_outer["errors"]), (
    headline_outer["errors"]
)

invoke(
    "contradictory-p99-over-limit",
    {"tick_p99_ms": 12.5, "tick_latencies_ms": [10.0, 1200.0]},
)
invoke(
    "contradictory-p99-mismatch",
    {"tick_p99_ms": 12.5, "tick_latencies_ms": [10.0, 50.0]},
)
invoke(
    "underflow-elapsed-ms",
    {"elapsed_ms": 1e-320},
    remove=("elapsed_hours",),
)
invoke_raw(
    "rate-overflow",
    json.dumps({**BASE, "landings": 10**308, "elapsed_hours": 1e-100}).encode("utf-8"),
    False,
)
exact_big_int = (1 << 53) + 1
big_int_verdict = invoke_raw(
    "exact-int-precision",
    json.dumps({**BASE, "split_count": exact_big_int, "merged_children": exact_big_int, "expected_children": exact_big_int}).encode("utf-8"),
    True,
)
assert big_int_verdict["ok"] is True
invoke_raw(
    "exact-int-unequal-2pow53",
    json.dumps({**BASE, "split_count": 1 << 53, "merged_children": 1 << 53, "expected_children": (1 << 53) + 1}).encode("utf-8"),
    False,
)

# Live-mode R2 regressions: duplicate JSON keys, paced slow-drip timeouts,
# malformed credential URL safety, and inherited GIT_DIR scrub in dry-run.
import http.server
import os
import threading
import time as pytime

server_stopping = threading.Event()
close_retry_lock = threading.Lock()
close_retry_hits = 0


class LiveFixtureHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        global close_retry_hits
        if self.path == "/dup":
            dup_body = (
                json.dumps(BASE)[:-1]
                + ',"resident_missing_count":1,"resident_missing_count":0}'
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(dup_body)))
            self.end_headers()
            self.wfile.write(dup_body)
        elif self.path == "/slow-headers":
            try:
                self.wfile.write(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n")
                self.wfile.flush()
                for idx in range(25):
                    if server_stopping.wait(0.10):
                        return
                    self.wfile.write(f"X-Slow-{idx}: 1\r\n".encode("ascii"))
                    self.wfile.flush()
                payload = json.dumps(BASE).encode("utf-8")
                self.wfile.write(f"Content-Length: {len(payload)}\r\n\r\n".encode("ascii") + payload)
                self.wfile.flush()
            except OSError:
                pass
        elif self.path == "/slow-chunked":
            payload = json.dumps(BASE).encode("utf-8")
            try:
                self.wfile.write(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")
                self.wfile.flush()
                step = max(1, len(payload) // 25)
                for idx in range(0, len(payload), step):
                    part = payload[idx : idx + step]
                    if server_stopping.wait(0.10):
                        return
                    self.wfile.write(f"{len(part):x}\r\n".encode("ascii") + part + b"\r\n")
                    self.wfile.flush()
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
            except OSError:
                pass
        elif self.path == "/slow-chunked-close-retry":
            with close_retry_lock:
                close_retry_hits += 1
                hit = close_retry_hits
            if hit == 1:
                payload = json.dumps(BASE).encode("utf-8")
                half = len(payload) // 2
                first_half = payload[:half]
                second_half = payload[half:]
                try:
                    self.wfile.write(
                        b"HTTP/1.1 200 OK\r\n"
                        b"Content-Type: application/json\r\n"
                        b"Connection: close\r\n"
                        b"Transfer-Encoding: chunked\r\n\r\n"
                    )
                    self.wfile.write(
                        f"{len(first_half):x}\r\n".encode("ascii") + first_half + b"\r\n"
                    )
                    self.wfile.flush()
                    if server_stopping.wait(0.35):
                        return
                    self.wfile.write(
                        f"{len(second_half):x}\r\n".encode("ascii")
                        + second_half
                        + b"\r\n0\r\n\r\n"
                    )
                    self.wfile.flush()
                except OSError:
                    pass
            else:
                try:
                    self.wfile.write(
                        b"HTTP/1.1 503 Service Unavailable\r\n"
                        b"Connection: close\r\n"
                        b"Content-Length: 0\r\n\r\n"
                    )
                    self.wfile.flush()
                except OSError:
                    pass
        else:
            self.send_response(404)
            self.end_headers()

    def log_message(self, _format, *_args):
        pass

server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), LiveFixtureHandler)
server_thread = threading.Thread(target=server.serve_forever, daemon=True)
server_thread.start()
try:
    port = server.server_address[1]
    dup_run = subprocess.run(
        [
            "bash",
            str(runner),
            "--mode",
            "live",
            "--base-url",
            f"http://127.0.0.1:{port}/dup",
            "--timeout",
            "2",
            "--request-timeout",
            "1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=10,
        check=False,
    )
    assert dup_run.returncode != 0, "live duplicate keys must fail closed"
    dup_verdict = json.loads(dup_run.stdout.decode("utf-8"))
    assert dup_verdict["ok"] is False
    assert "Traceback" not in dup_run.stderr.decode("utf-8", "replace")
    negative_count += 1

    for slow_path in ("/slow-headers", "/slow-chunked"):
        t0 = pytime.monotonic()
        slow_run = subprocess.run(
            [
                "bash",
                str(runner),
                "--mode",
                "live",
                "--base-url",
                f"http://127.0.0.1:{port}{slow_path}",
                "--timeout",
                "0.25",
                "--request-timeout",
                "0.25",
                "--poll-interval",
                "0.01",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=10,
            check=False,
        )
        elapsed = pytime.monotonic() - t0
        slow_stderr = slow_run.stderr.decode("utf-8", "replace")
        assert slow_run.returncode != 0, f"{slow_path} exceeded deadline yet passed"
        assert elapsed < 1.5, f"{slow_path} took {elapsed:.3f}s past 0.25s deadline"
        assert "Traceback" not in slow_stderr, f"{slow_path} leaked traceback: {slow_stderr}"
        assert json.loads(slow_run.stdout.decode("utf-8"))["ok"] is False
        negative_count += 1

    for trial in range(3):
        with close_retry_lock:
            close_retry_hits = 0
        close_run = subprocess.run(
            [
                "bash",
                str(runner),
                "--mode",
                "live",
                "--base-url",
                f"http://127.0.0.1:{port}/slow-chunked-close-retry",
                "--timeout",
                "0.80",
                "--request-timeout",
                "0.20",
                "--poll-interval",
                "0.05",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=10,
            check=False,
        )
        close_stderr = close_run.stderr.decode("utf-8", "replace")
        assert close_run.returncode != 0, f"trial {trial}: timed-out close retry leaked PASS"
        assert "Traceback" not in close_stderr, f"trial {trial} leaked traceback: {close_stderr}"
        assert json.loads(close_run.stdout.decode("utf-8"))["ok"] is False
        with close_retry_lock:
            assert close_retry_hits >= 2, f"trial {trial}: expected retry hits >= 2, got {close_retry_hits}"
    negative_count += 1
finally:
    server_stopping.set()
    server.shutdown()
    server.server_close()

bad_url_run = subprocess.run(
    [
        "bash",
        str(runner),
        "--mode",
        "live",
        "--base-url",
        "http://user:CANARY_CRED_999@[bad",
    ],
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    timeout=10,
    check=False,
)
assert bad_url_run.returncode == 2
bad_stderr = bad_url_run.stderr.decode("utf-8", "replace")
assert "CANARY_CRED_999" not in bad_stderr, "credential leaked on stderr"
assert "Traceback" not in bad_stderr, "traceback leaked on stderr"
negative_count += 1

hijack_env = os.environ.copy()
hijack_env["GIT_DIR"] = "/nonexistent/hijack.git"
hijack_env["GIT_WORK_TREE"] = "/nonexistent/wt"
hijack_env["TMPDIR"] = str(work / "tmp")
dry_hijack = subprocess.run(
    ["bash", str(runner), "--mode", "dry-run"],
    env=hijack_env,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    timeout=20,
    check=False,
)
assert dry_hijack.returncode == 0, dry_hijack.stderr.decode("utf-8", "replace")
assert json.loads(dry_hijack.stdout.decode("utf-8"))["ok"] is True
assert list((work / "tmp").iterdir()) == [], "dry-run leftover with GIT_DIR set"
pass_count += 1

print(
    f"layer2-e2e test: OK (dry-run, {negative_count} fail-closed cases, "
    f"{pass_count + 2} additional pass cases)"
)
PY
