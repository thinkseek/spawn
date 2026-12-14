#!/bin/sh
# Black-box check of scripts/model-relay.py against stub gateway & DeepSeek
# upstreams: routing, model mapping + thinking block + header stripping,
# pre-event stream retries, mid-stream overloaded_error, 413 body cap, and
# non-fatal invalid MODEL_RELAY_EVERY_MODEL_AS. Exit: 0 pass, 1 fail, 2 harness.
set -eu
base=${SPAWN_BASELINE_TREE-}
if [ -n "$base" ] && [ -d "$base" ]; then
    same=1
    for path in scripts/model-relay.py scripts/model-relay-test.py deploy/systemd/spawn-model-relay.service \
        rsi/scenarios/check-model-relay.sh; do
        if [ -e "$path" ] || [ -e "$base/$path" ]; then
            diff -rq -- "$base/$path" "$path" >/dev/null 2>&1 || { same=""; echo "changed against the base: $path"; }
        fi
    done
    if [ -n "$same" ]; then
        echo "check-model-relay: the relay and its unit are the base's: not run"
        exit 0
    fi
fi
relay=$PWD/scripts/model-relay.py
[ -f "$relay" ] || { echo "check-model-relay: harness: no $relay" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "check-model-relay: harness: python3 is not installed" >&2; exit 2; }
work=$(mktemp -d) || { echo "check-model-relay: harness: mktemp failed" >&2; exit 2; }
trap 'python3 -I -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$work"' EXIT
cat >"$work/check.py" <<'PY'
import json, os, subprocess, sys, threading, time, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

RELAY, WORK = sys.argv[1], sys.argv[2]
KEY = "ds-check-key-0123456789"
failures, relays, startup_lines = [], [], {}


class Harness(Exception):
    pass


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


class Stub:
    def __init__(self, name):
        self.name, self.seen, self.replies, self.lock = name, [], [], threading.Lock()
        stub = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def log_message(self, *_): pass

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                with stub.lock:
                    stub.seen.append({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body})
                    reply = stub.replies.pop(0) if stub.replies else ("json", 500, {"error": "no reply scripted"})
                if reply[0] == "json":
                    data = json.dumps(reply[2]).encode()
                    self.send_response(reply[1])
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                elif reply[0] == "stream":
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Connection", "close")
                    self.end_headers()
                    for chunk in reply[1]:
                        self.wfile.write(chunk)
                        self.wfile.flush()
                        time.sleep(0.05)
                    self.close_connection = True

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_port}"


def start_relay(gateway, deepseek, extra):
    env = {k: v for k, v in os.environ.items() if k.lower() not in ("http_proxy", "https_proxy", "all_proxy", "no_proxy")}
    env.update({"DEEPSEEK_API_KEY": KEY, "DEEPSEEK_ANTHROPIC_URL": deepseek.url + "/anthropic",
                "MODEL_RELAY_UPSTREAM": gateway.url, "MODEL_RELAY_ADDRESS": "127.0.0.1:0",
                "no_proxy": "127.0.0.1,localhost"})
    env.pop("MODEL_RELAY_EVERY_MODEL_AS", None)
    env.update(extra)
    log = open(os.path.join(WORK, f"relay-{len(relays)}.log"), "w")
    proc = subprocess.Popen([sys.executable, "-I", RELAY], env=env, stderr=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True)
    relays.append(proc)
    deadline, line, before = time.monotonic() + 15, "", []
    while time.monotonic() < deadline:
        line = proc.stderr.readline()
        if "http://127.0.0.1:" in line or not line:
            break
        before.append(line)
    if "http://127.0.0.1:" not in line:
        raise Harness(f"the relay did not start: {line.strip() or 'no output'} (exit {proc.poll()})")
    port = int(line.split("http://127.0.0.1:")[1].split("/")[0])
    url = f"http://127.0.0.1:{port}"
    startup_lines[url] = before + [line]
    threading.Thread(target=lambda: [log.write(r) or log.flush() for r in proc.stderr], daemon=True).start()
    return url


def post(base, body, headers=None, raw=None):
    data = raw if raw is not None else json.dumps(body).encode()
    req = urllib.request.Request(base + "/v1/messages", data=data, method="POST",
                                 headers={"Content-Type": "application/json", "anthropic-version": "2023-06-01", **(headers or {})})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=60) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def event_stream(*events):
    return [f"event: {name}\ndata: {json.dumps(data)}\n\n".encode() for name, data in events]


WHOLE = event_stream(
    ("message_start", {"type": "message_start", "message": {"id": "m1", "role": "assistant", "content": []}}),
    ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "whole answer"}}),
    ("content_block_stop", {"type": "content_block_stop", "index": 0}),
    ("message_stop", {"type": "message_stop"}),
)
CLIENT_AUTH = {"Authorization": "Bearer gateway-token-of-the-client", "x-api-key": "client-own-key", "Cookie": "session=client-cookie"}
HISTORY = [{"role": "user", "content": "hello"}, {"role": "assistant", "content": "earlier answer"}, {"role": "user", "content": "go on"}]


def main():
    gateway, deepseek = Stub("gateway"), Stub("deepseek")
    plain = start_relay(gateway, deepseek, {"MODEL_RELAY_MAX_BODY": "4096"})
    mapped = start_relay(gateway, deepseek, {"MODEL_RELAY_EVERY_MODEL_AS": "deepseek-check"})
    try:
        misnamed = start_relay(gateway, deepseek, {"MODEL_RELAY_EVERY_MODEL_AS": "claude-not-deepseek"})
    except Harness as error:
        misnamed = None
        check(False, f"(6) non-deepseek MODEL_RELAY_EVERY_MODEL_AS must not stop relay: {error}")

    # (1) route by model
    gateway.replies.append(("json", 200, {"type": "message", "from": "gateway"}))
    status, body = post(plain, {"model": "claude-check-1", "messages": HISTORY, "max_tokens": 8}, CLIENT_AUTH)
    check(status == 200 and b'"gateway"' in body, f"(1) claude-* answered by gateway (status {status})")
    got = gateway.seen[-1] if gateway.seen else {"headers": {}, "body": b"{}", "path": ""}
    check(got["path"] == "/v1/messages", f"(1) gateway path ({got['path']})")
    check(got["headers"].get("authorization") == CLIENT_AUTH["Authorization"]
          and got["headers"].get("x-api-key") == CLIENT_AUTH["x-api-key"], "(1) client auth untouched")
    check(json.loads(got["body"]).get("model") == "claude-check-1", "(1) original model kept")
    check(not deepseek.seen, "(1) DeepSeek never sees it")

    # (2) model mapping
    deepseek.replies.append(("json", 200, {"type": "message", "from": "deepseek"}))
    before = len(gateway.seen)
    status, body = post(mapped, {"model": "claude-check-2", "messages": HISTORY, "max_tokens": 8}, CLIENT_AUTH)
    check(status == 200 and b'"deepseek"' in body, f"(2) mapped claude-* answered by DeepSeek (status {status})")
    check(len(gateway.seen) == before, "(2) gateway never sees it")
    got = deepseek.seen[-1] if deepseek.seen else {"headers": {}, "body": b"{}", "path": ""}
    sent = json.loads(got["body"] or b"{}")
    check(got["path"] == "/anthropic/v1/messages", f"(2) DeepSeek endpoint ({got['path']})")
    check(sent.get("model") == "deepseek-check", f"(2) mapped model ({sent.get('model')})")
    assistant = [m for m in sent.get("messages", []) if m.get("role") == "assistant"]
    first = assistant[0]["content"][0] if assistant and isinstance(assistant[0].get("content"), list) and assistant[0]["content"] else {}
    check(first.get("type") == "thinking", f"(2) assistant opens with thinking block ({first.get('type')})")
    check(got["headers"].get("x-api-key") == KEY, "(2) relay x-api-key set")
    check("authorization" not in got["headers"] and "cookie" not in got["headers"], "(2) client auth/cookie stripped")

    # (3) pre-event stream retries
    deepseek.seen.clear()
    deepseek.replies.extend([("json", 500, {"error": "busy"}), ("stream", [b": keep-alive\n\n"]), ("stream", WHOLE)])
    status, body = post(plain, {"model": "deepseek-chat", "stream": True, "messages": HISTORY, "max_tokens": 8})
    check(status == 200, f"(3) stream returns 200 ({status})")
    check(b"whole answer" in body and b"event: message_stop" in body, "(3) full stream through message_stop")
    check(b"event: error" not in body and b"keep-alive" not in body, "(3) no failed attempt bytes")
    check(len(deepseek.seen) == 3, f"(3) DeepSeek saw 3 attempts ({len(deepseek.seen)})")

    # (4) mid-stream cut emits overloaded_error
    deepseek.replies.append(("stream", WHOLE[:3]))
    status, body = post(plain, {"model": "deepseek-chat", "stream": True, "messages": HISTORY, "max_tokens": 8})
    check(status == 200 and b"whole answer" in body, f"(4) partial stream forwarded ({status})")
    check(b"event: error" in body and b"overloaded_error" in body, "(4) ends with overloaded_error")

    # (5) body cap
    seen = len(gateway.seen) + len(deepseek.seen)
    status, _ = post(plain, None, raw=json.dumps({"model": "claude-check-5", "messages": [{"role": "user", "content": "x" * 8192}]}).encode())
    check(status == 413, f"(5) over-cap body returns 413 ({status})")
    check(len(gateway.seen) + len(deepseek.seen) == seen, "(5) reaches neither upstream")

    # (6) non-deepseek MODEL_RELAY_EVERY_MODEL_AS ignored
    if misnamed is None:
        return
    said = "".join(startup_lines.get(misnamed, []))
    check("claude-not-deepseek" in said and "ignored" in said, "(6) warns invalid mapping ignored")
    check("others to 127.0.0.1" in said, "(6) routes others to gateway")
    gateway.replies.append(("json", 200, {"type": "message", "from": "gateway"}))
    before, ds_before = len(gateway.seen), len(deepseek.seen)
    status, body = post(misnamed, {"model": "claude-check-6", "messages": HISTORY, "max_tokens": 8}, CLIENT_AUTH)
    check(status == 200 and b'"gateway"' in body, f"(6) claude-* answered by gateway ({status})")
    check(len(gateway.seen) == before + 1 and len(deepseek.seen) == ds_before, "(6) DeepSeek never sees it")

    for proc in relays:
        if proc.poll() is not None:
            raise Harness(f"relay exited during check (exit {proc.returncode})")


try:
    main()
except Harness as error:
    print(f"check-model-relay: harness: {error}", file=sys.stderr)
    sys.exit(2)
except Exception as error:
    print(f"check-model-relay: harness: unexpected {error!r}", file=sys.stderr)
    sys.exit(2)
finally:
    for proc in relays:
        proc.kill()
        proc.wait()
if failures:
    for name in os.listdir(WORK):
        if name.startswith("relay-"):
            for line in open(os.path.join(WORK, name)).read().splitlines()[-5:]:
                print(f"  {name}: {line}")
    sys.exit(1)
print("check-model-relay: route, mapping, stream retry, cut signal, body cap and ignored bad mapping hold")
PY
python3 -I "$work/check.py" "$relay" "$work"
