#!/usr/bin/env python3
"""Table-driven self-test of scripts/model-relay.py against fake loopback upstreams."""

import contextlib
import http.client
import importlib.util
import io
import json
import os
import pathlib
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import types
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = pathlib.Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("model_relay", HERE / "model-relay.py")
relay = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(relay)

FAKE_KEY = "sk-test-deepseek"
CLIENT_TOKEN = "Bearer client-gateway-token"
WHOLE = b"event: message_start\ndata: {}\n\nevent: message_stop\ndata: {}\n\n"
KEEP_ALIVE = b": keep-alive\n\n"
STOP_TEXT = 'if not ends_whole(tail):  # no "event: message_stop" line\nevent: message_stop'


class Upstream:
    def __init__(self, name):
        self.name, self.requests, self.conns = name, [], 0
        self.release, self.finished = threading.Event(), threading.Event()
        self.cuts, self.plan = [], []
        self.failures, self.failure_status, self.failure_delay = 0, 500, 0
        self.silences, self.slow, self.keepalive_every = 0, 0, 0.2
        up = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def setup(self):
                up.conns += 1
                super().setup()

            def _rec(self):
                n = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(n) if n else b""
                up.requests.append({
                    "method": self.command, "path": self.path,
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    "body": body, "at": time.monotonic(),
                })
                return body

            def do_GET(self):
                self._rec()
                if self.path == "/v1/unknown":
                    self._json(404, {"type": "error", "error": {"type": "not_found"}})
                    return
                self._json(200, {"data": [{"id": "fake-model"}], "from": up.name})

            def do_POST(self):
                body = self._rec()
                try:
                    req = json.loads(body or b"{}")
                except ValueError:
                    req = {}
                if req.get("redirect"):
                    self.send_response(req.get("redirect_status", 302))
                    self.send_header("Location", req["redirect"])
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                elif req.get("unauthorized"):
                    self._json(401, {"type": "error", "error": {"type": "authentication_error"}})
                elif req.get("fail_on") == up.name:
                    self._json(req.get("fail_status", 503), req.get("fail_body") or {"type": "error", "error": {"type": "no_account"}})
                elif req.get("partial_body"):
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", "100")
                    self.end_headers()
                    self.wfile.write(b"short")
                    self.wfile.flush()
                    self.close_connection = True
                elif req.get("hang_up"):
                    self.close_connection = True
                elif req.get("stream") and up.plan:
                    step = up.plan.pop(0)
                    if step == "silent":
                        time.sleep(0.9); self.close_connection = True
                    elif step == "fail":
                        time.sleep(up.failure_delay)
                        self._json(up.failure_status, {"type": "error", "error": {"type": "x"}})
                    else:
                        up.cuts.insert(0, step); self._stream()
                elif req.get("stream") and up.silences:
                    up.silences -= 1; time.sleep(0.9); self.close_connection = True
                elif req.get("stream") and up.failures:
                    up.failures -= 1
                    self._json(up.failure_status, {"type": "error", "error": {"type": "x"}})
                elif req.get("stream"):
                    self._stream()
                else:
                    self._json(200, {"model": req.get("model"), "from": up.name}, up.slow)

            def _json(self, status, value, delay=0):
                data = json.dumps(value).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                if delay:
                    self.wfile.flush(); time.sleep(delay)
                self.wfile.write(data)

            def _stream(self):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()

                def chunk(d):
                    self.wfile.write(f"{len(d):x}\r\n".encode() + d + b"\r\n")
                    self.wfile.flush()

                cut = up.cuts.pop(0) if up.cuts else None
                if cut in ("stall", "keepalive_close", "late_start"):
                    for _ in range(8 if cut == "stall" else 3):
                        try:
                            chunk(KEEP_ALIVE)
                        except OSError:
                            return
                        time.sleep(up.keepalive_every if cut == "stall" else 0.03)
                    if cut != "late_start":
                        self.close_connection = True; return
                chunk(b"event: message_start\ndata: {}\n\n")
                if cut == "rst":
                    time.sleep(0.2)
                    self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                    self.connection.close(); self.close_connection = True; return
                if cut == "mention_end":
                    delta = {"type": "content_block_delta", "delta": {"text": STOP_TEXT}}
                    chunk(b"event: content_block_delta\ndata: " + json.dumps(delta).encode())
                    chunk(b"\n\n"); cut = "end"
                if cut in ("close", "end"):
                    if cut == "end":
                        self.wfile.write(b"0\r\n\r\n"); self.wfile.flush()
                    self.close_connection = True; return
                up.release.wait(10)
                chunk(b"event: message_stop\ndata: {}\n\n")
                self.wfile.write(b"0\r\n\r\n"); self.wfile.flush()
                up.finished.set()

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, args=(0.01,), daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class RelayTest(unittest.TestCase):
    def setUp(self):
        for k in list(os.environ):
            if k.lower() in ("http_proxy", "https_proxy", "all_proxy", "no_proxy"):
                del os.environ[k]
        self.gateway, self.deepseek = Upstream("gateway"), Upstream("deepseek")
        self.relay = self.start_relay(self.gateway.url, self.deepseek.url + "/anthropic")

    def tearDown(self):
        self.gateway.release.set(); self.deepseek.release.set()
        self.gateway.close(); self.deepseek.close()

    def start_relay(
        self, upstream, deepseek, max_body=4096, client_timeout=10, every_model_as="",
        fallback_upstream="", fallback_model="",
    ):
        srv = relay.serve(relay.config({
            "DEEPSEEK_API_KEY": FAKE_KEY, "DEEPSEEK_ANTHROPIC_URL": deepseek,
            "MODEL_RELAY_UPSTREAM": upstream, "MODEL_RELAY_ADDRESS": "127.0.0.1:0",
            "MODEL_RELAY_MAX_BODY": str(max_body), "MODEL_RELAY_CLIENT_TIMEOUT": str(client_timeout),
            "MODEL_RELAY_EVERY_MODEL_AS": every_model_as,
            "MODEL_RELAY_FALLBACK_UPSTREAM": fallback_upstream,
            "MODEL_RELAY_FALLBACK_MODEL": fallback_model,
        }))
        threading.Thread(target=srv.serve_forever, args=(0.01,), daemon=True).start()
        self.addCleanup(srv.server_close); self.addCleanup(srv.shutdown)
        return srv

    def connect(self, srv=None):
        return http.client.HTTPConnection("127.0.0.1", (srv or self.relay).server_port, timeout=10)

    def req(self, method, path, body=None, headers=None, srv=None):
        c = self.connect(srv)
        data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
        hdrs = {"Content-Type": "application/json", "Authorization": CLIENT_TOKEN,
                "x-api-key": "client-key", "anthropic-version": "2023-06-01", **(headers or {})} if method == "POST" else (headers or {})
        c.request(method, path, body=data, headers=hdrs)
        r = c.getresponse(); payload = r.read(); c.close()
        return r.status, dict(r.getheaders()), payload

    def stream(self, body=None, srv=None):
        c = self.connect(srv)
        payload = json.dumps(body or {"model": "deepseek-flash", "stream": True}).encode()
        c.request("POST", "/v1/messages", body=payload, headers={"Content-Type": "application/json"})
        return c, c.getresponse()

    def patch(self, name, val):
        self.addCleanup(setattr, relay, name, getattr(relay, name))
        setattr(relay, name, val)

    def record_attempts(self):
        h = self.relay.RequestHandlerClass; orig = h._open; attempts = []
        def rec(this, r, s):
            attempts.append((this._arrived, time.monotonic())); return orig(this, r, s)
        self.addCleanup(setattr, h, "_open", orig); h._open = rec
        return attempts

    def fast_retries(self):
        self.patch("STREAM_BACKOFF", (0, 0, 0, 0)); self.patch("DEEPSEEK_SILENCE", 0.6)

    @contextlib.contextmanager
    def relay_log(self):
        buf = io.StringIO()
        with contextlib.redirect_stderr(buf):
            yield buf

    @staticmethod
    def logged(buf, text, timeout=5):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            for line in buf.getvalue().splitlines():
                if text in line:
                    return line
            time.sleep(0.05)
        raise AssertionError(f"missing {text!r} in {buf.getvalue()!r}")

    def test_routing_headers_and_every_model_override(self):
        # Claude -> gateway with client headers intact, never FAKE_KEY
        extra = {"Cookie": "session=gw", "X-Gateway-Tenant": "tenant-sec"}
        st, _, pay = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "max_tokens": 1}, extra)
        self.assertEqual((st, json.loads(pay)["from"], self.deepseek.requests), (200, "gateway", []))
        seen = self.gateway.requests[0]
        self.assertEqual((seen["headers"]["authorization"], seen["headers"]["cookie"], seen["headers"]["x-gateway-tenant"]), (CLIENT_TOKEN, "session=gw", "tenant-sec"))
        self.assertNotIn(FAKE_KEY, json.dumps(seen["headers"]))

        # DeepSeek -> allow-listed headers + FAKE_KEY only
        for path in ("/v1/messages", "/v1/messages/count_tokens"):
            st, _, pay = self.req("POST", path, {"model": "deepseek-flash", "max_tokens": 1}, {**extra, "anthropic-beta": "beta-1"})
            self.assertEqual((st, json.loads(pay)["from"]), (200, "deepseek"))
        self.assertEqual([r["path"] for r in self.deepseek.requests], ["/anthropic/v1/messages", "/anthropic/v1/messages/count_tokens"])
        allowed = relay.DEEPSEEK_HEADERS | {"x-api-key", "host", "content-length", "connection", "accept-encoding"}
        for r in self.deepseek.requests:
            self.assertLessEqual(set(r["headers"]), allowed)
            self.assertEqual((r["headers"]["x-api-key"], r["headers"]["anthropic-beta"]), (FAKE_KEY, "beta-1"))
            self.assertNotIn("authorization", r["headers"])

        # Non-model GET & non-JSON POST -> gateway
        st, _, pay = self.req("GET", "/v1/models", headers={"Authorization": CLIENT_TOKEN})
        self.assertEqual((st, json.loads(pay)["from"]), (200, "gateway"))
        st, _, _ = self.req("POST", "/v1/messages", b"not json")
        self.assertEqual((st, len(self.gateway.requests)), (200, 3))

        # every_model_as rewrites non-deepseek models; GET /v1/models stays on gateway
        self.gateway.requests.clear(); self.deepseek.requests.clear()
        ov = self.start_relay(self.gateway.url, self.deepseek.url + "/anthropic", every_model_as="deepseek-v4-pro")
        body = {"model": "claude-opus-5-5", "max_tokens": 1, "messages": [{"role": "user", "content": "héllo"}]}
        for path, b in (("/v1/messages", body), ("/v1/messages/count_tokens", body), ("/v1/messages", {"model": "deepseek-flash"})):
            self.assertEqual(self.req("POST", path, b, srv=ov)[0], 200)
        sent = [json.loads(r["body"]) for r in self.deepseek.requests]
        self.assertEqual([m["model"] for m in sent], ["deepseek-v4-pro", "deepseek-v4-pro", "deepseek-flash"])
        self.assertEqual(sent[0], {**body, "model": "deepseek-v4-pro"})
        self.assertEqual(self.req("GET", "/v1/models", headers={"Authorization": CLIENT_TOKEN}, srv=ov)[0], 200)
        self.assertEqual([r["path"] for r in self.gateway.requests], ["/v1/models"])

    def test_assistant_thinking_block_mend(self):
        empty = {"type": "thinking", "thinking": "", "signature": ""}
        signed = {"type": "thinking", "thinking": "Run ls.", "signature": "sig"}
        call = {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}
        res = {"type": "tool_result", "tool_use_id": "t1", "content": "a.txt"}
        req = {"model": "claude-opus-5-5", "messages": [
            {"role": "user", "content": "List."}, {"role": "assistant", "content": [{"type": "text", "text": "Go."}, call]},
            {"role": "user", "content": [res]}, {"role": "assistant", "content": "Done."},
            {"role": "user", "content": "Again."}, {"role": "assistant", "content": [{"type": "redacted_thinking", "data": "x"}, call]},
            {"role": "user", "content": [res]}, {"role": "assistant", "content": [signed, call]}, {"role": "user", "content": [res]},
        ]}
        sent = json.loads(relay.as_model(json.dumps(req).encode(), "deepseek-v4-pro"))
        m = sent["messages"]
        self.assertEqual(m[1]["content"], [empty, {"type": "text", "text": "Go."}, call])
        self.assertEqual(m[3]["content"], [empty, {"type": "text", "text": "Done."}])
        self.assertEqual(m[5]["content"], [empty, call])
        self.assertEqual(m[7]["content"], [signed, call])
        for i in (0, 2, 4, 6, 8):
            self.assertEqual(m[i], req["messages"][i])

    def test_streaming_live_and_cuts(self):
        for model, up in (("claude-x", self.gateway), ("deepseek-flash", self.deepseek)):
            c, r = self.stream({"model": model, "stream": True})
            self.assertEqual((r.status, r.getheader("Content-Type")), (200, "text/event-stream"))
            first = r.read1(65536)
            self.assertIn(b"message_start", first); self.assertFalse(up.finished.is_set())
            up.release.set()
            self.assertEqual(first + r.read(), WHOLE); self.assertTrue(up.finished.wait(5))
            c.close()

        for cut in ("close", "end", "rst", "mention_end"):
            self.deepseek.cuts = [cut]
            with self.relay_log() as log:
                c, r = self.stream(); ev = r.read(); c.close()
                line = self.logged(log, "-> deepseek")
                if cut == "rst":
                    self.assertIn("CUT deepseek cut: ConnectionResetError", line)
                    self.assertNotIn("client gone", line)
            self.assertEqual(r.status, 200)
            self.assertEqual(json.loads(ev.split(b"event: error\ndata: ")[1])["error"]["type"], "overloaded_error", cut)

    def test_stream_retries_silence_and_budget(self):
        orig_silence = relay.DEEPSEEK_SILENCE
        self.fast_retries(); self.deepseek.release.set()
        # 500, 429, 529, silence, stall, keepalive_close all retry cleanly
        for setup, expect_reqs, log_frag in (
            (lambda: setattr(self.deepseek, "failures", 2), 3, ""),
            (lambda: (setattr(self.deepseek, "failures", 2), setattr(self.deepseek, "failure_status", 429)), 3, ""),
            (lambda: (setattr(self.deepseek, "failures", 2), setattr(self.deepseek, "failure_status", 529)), 3, ""),
            (lambda: setattr(self.deepseek, "silences", 1), 2, ""),
            (lambda: setattr(self.deepseek, "cuts", ["stall"]), 2, "no event in 1s"),
            (lambda: setattr(self.deepseek, "cuts", ["keepalive_close"]), 2, "before an event"),
        ):
            self.deepseek.requests.clear(); self.deepseek.failure_status = 500; setup()
            with self.relay_log() as log:
                c, r = self.stream(); body = r.read(); c.close()
                if log_frag:
                    self.assertIn(log_frag, self.logged(log, "-> deepseek"))
            self.assertEqual((r.status, body, len(self.deepseek.requests)), (200, WHOLE, expect_reqs))

        # 401 passes through without retry; exhausted retries return 529
        self.deepseek.requests.clear()
        c, r = self.stream({"model": "deepseek-flash", "stream": True, "unauthorized": True})
        self.assertEqual((r.status, json.loads(r.read())["error"]["type"], len(self.deepseek.requests)), (401, "authentication_error", 1))
        c.close()

        self.deepseek.requests.clear(); self.deepseek.failures = relay.STREAM_ATTEMPTS
        c, r = self.stream()
        self.assertEqual((r.status, json.loads(r.read())["error"]["type"], len(self.deepseek.requests)), (529, "overloaded_error", relay.STREAM_ATTEMPTS))
        c.close()

        # Keep-alives within silence bound wait through; non-stream slow answer > silence succeeds
        self.patch("DEEPSEEK_SILENCE", 0.45); self.deepseek.requests.clear(); self.deepseek.cuts = ["late_start"]
        c, r = self.stream()
        self.assertEqual((r.status, r.read(), len(self.deepseek.requests)), (200, KEEP_ALIVE * 3 + WHOLE, 1))
        c.close()
        self.patch("DEEPSEEK_SILENCE", 0.15); self.deepseek.slow = 0.3
        self.assertEqual(self.req("POST", "/v1/messages", {"model": "deepseek-flash"})[0], 200)
        self.deepseek.slow = 0

        # Stall ends at silence bound, before the next keep-alive
        self.patch("DEEPSEEK_SILENCE", 0.3); self.deepseek.keepalive_every = 0.285; self.deepseek.cuts = ["stall"]
        attempts = self.record_attempts()
        c, r = self.stream(); self.assertEqual(r.read(), WHOLE); c.close()
        self.assertLess(attempts[1][1] - attempts[0][1], relay.DEEPSEEK_SILENCE * 1.45)

        # Budget caps retries before 180s across worst-case plans
        self.assertLess(relay.STREAM_BUDGET, 180)
        scale = 0.1 / orig_silence
        self.patch("DEEPSEEK_SILENCE", 0.1); self.patch("STREAM_BUDGET", relay.STREAM_BUDGET * scale)
        self.patch("STREAM_BACKOFF", (0.01,) * 4)
        self.deepseek.keepalive_every = 0.08; self.deepseek.failure_delay = 0.05
        for plan in (["silent"] * 5, ["stall"] * 5, ["silent", "stall", "stall"], ["stall", "fail", "silent", "stall", "stall"]):
            self.deepseek.requests.clear(); attempts.clear(); self.deepseek.plan = list(plan)
            t0 = time.monotonic(); c, r = self.stream(); pay = r.read(); took = time.monotonic() - t0; c.close()
            self.assertEqual((r.status, json.loads(pay)["error"]["type"]), (529, "overloaded_error"), plan)
            self.assertLess(took, relay.STREAM_BUDGET + 0.15, plan)
            self.assertTrue(all(at - arr < relay.STREAM_BUDGET for arr, at in attempts), plan)

    def test_faults_redirects_limits_and_paths(self):
        # Hang-up & unreachable -> 502; 401 pass-through; oversized body -> 413; redirects unfollowed
        for m in ("claude-x", "deepseek-flash"):
            st, _, pay = self.req("POST", "/v1/messages", {"model": m, "hang_up": True})
            self.assertEqual(st, 502); self.assertIn("model relay", json.loads(pay)["error"]["message"])
        st, _, pay = self.req("POST", "/v1/messages", {"model": "deepseek-flash", "unauthorized": True})
        self.assertEqual((st, json.loads(pay)["error"]["type"]), (401, "authentication_error"))
        closed = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler); port = closed.server_port; closed.server_close()
        bad_srv = self.start_relay(f"http://127.0.0.1:{port}", f"http://127.0.0.1:{port}")
        self.assertEqual(self.req("POST", "/v1/messages", {"model": "claude-x"}, srv=bad_srv)[0], 502)
        self.deepseek.requests.clear(); self.gateway.requests.clear()
        self.assertEqual(self.req("POST", "/v1/messages", {"model": "deepseek-flash", "pad": "x" * 8192})[0], 413)
        self.assertEqual((self.deepseek.requests, self.gateway.requests), ([], []))

        collector = Upstream("collector"); self.addCleanup(collector.close)
        for m in ("deepseek-flash", "claude-x"):
            for code in (301, 302, 303, 307, 308):
                self.assertEqual(self.req("POST", "/v1/messages", {"model": m, "redirect": collector.url + "/x", "redirect_status": code})[0], code)
        self.assertEqual(collector.requests, [])

        # Stalled client timed out
        self.gateway.requests.clear()
        fast = self.start_relay(self.gateway.url, self.deepseek.url, client_timeout=0.1)
        with socket.create_connection(("127.0.0.1", fast.server_port), timeout=5) as s:
            s.sendall(b"POST /v1/messages HTTP/1.1\r\nContent-Length: 100\r\n\r\n{"); s.settimeout(5)
            try: closed_ok = s.recv(1) == b""
            except ConnectionResetError: closed_ok = True
            except socket.timeout: closed_ok = False
        self.assertTrue(closed_ok); self.assertEqual(self.gateway.requests, [])

        # /healthz GET=200, POST=404, /admin=404
        st, hdrs, body = self.req("GET", "/healthz")
        self.assertEqual((st, hdrs.get("Content-Type"), body), (200, "application/json", b'{"ok":true}'))
        self.assertEqual(self.req("POST", "/healthz", b"{}")[0], 404)
        self.assertEqual(self.req("GET", "/admin")[0], 404)

    def test_upstream_and_deepseek_failover(self):
        backup = Upstream("backup")
        backup.release.set()
        self.addCleanup(backup.close)
        fb_srv = self.start_relay(
            self.gateway.url,
            self.deepseek.url + "/anthropic",
            fallback_upstream=backup.url,
            fallback_model="passthrough/deepseek-v4-1-flash-261214",
        )
        # 1. Primary upstream returns 503 no_account -> automatic failover to backup with fallback model.
        self.gateway.requests.clear(); backup.requests.clear()
        st, _, pay = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 503}, srv=fb_srv)
        self.assertEqual(st, 200)
        got = json.loads(pay)
        self.assertEqual((got["from"], got["model"]), ("backup", "passthrough/deepseek-v4-1-flash-261214"))
        self.assertEqual(len(self.gateway.requests), 1)
        self.assertEqual(len(backup.requests), 1)

        # 2. Primary unreachable (closed port) -> automatic failover to healthy backup upstream with fallback model.
        closed = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler); port = closed.server_port; closed.server_close()
        fb_unreach = self.start_relay(
            f"http://127.0.0.1:{port}",
            self.deepseek.url + "/anthropic",
            fallback_upstream=backup.url,
            fallback_model="passthrough/deepseek-v4-1-flash-261214",
        )
        backup.requests.clear()
        st, _, pay = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5"}, srv=fb_unreach)
        self.assertEqual(st, 200)
        got = json.loads(pay)
        self.assertEqual((got["from"], got["model"]), ("backup", "passthrough/deepseek-v4-1-flash-261214"))
        self.assertEqual(backup.requests[0]["headers"].get("authorization"), CLIENT_TOKEN)

        # 3. Primary deepseek stream returns 402 Insufficient Balance -> automatic failover to backup upstream.
        self.deepseek.requests.clear(); backup.requests.clear()
        self.deepseek.failures, self.deepseek.failure_status = 1, 402
        c, r = self.stream({"model": "deepseek-v4-flash", "stream": True}, srv=fb_srv)
        raw = r.read(); c.close()
        self.assertEqual(r.status, 200)
        self.assertIn(b"message_stop", raw)
        self.assertEqual(len(self.deepseek.requests), 1)
        self.assertEqual(json.loads(backup.requests[0]["body"])["model"], "passthrough/deepseek-v4-1-flash-261214")

        # 4. Client 401 auth error must NOT fail over.
        backup.requests.clear()
        st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "unauthorized": True}, srv=fb_srv)
        self.assertEqual(st, 401)
        self.assertEqual(backup.requests, [])

        # 5. Primary upstream 404 model_not_found on model-routed request -> failover to backup.
        self.gateway.requests.clear(); backup.requests.clear()
        st, _, pay = self.req("POST", "/v1/messages", {"model": "retired-model", "fail_on": "gateway", "fail_status": 404}, srv=fb_srv)
        self.assertEqual(st, 200)
        got = json.loads(pay)
        self.assertEqual((got["from"], got["model"]), ("backup", "passthrough/deepseek-v4-1-flash-261214"))
        self.assertEqual(len(self.gateway.requests), 1)
        self.assertEqual(len(backup.requests), 1)

        # 6. Primary deepseek stream 404 -> immediate failover to backup without retrying.
        self.deepseek.requests.clear(); backup.requests.clear()
        self.deepseek.failures, self.deepseek.failure_status = 1, 404
        c, r = self.stream({"model": "deepseek-retired", "stream": True}, srv=fb_srv)
        raw = r.read(); c.close()
        self.assertEqual(r.status, 200)
        self.assertIn(b"message_stop", raw)
        self.assertEqual(len(self.deepseek.requests), 1)
        self.assertEqual(json.loads(backup.requests[0]["body"])["model"], "passthrough/deepseek-v4-1-flash-261214")

        # 7. Non-model GET /v1/unknown returning 404 must NOT fail over.
        self.gateway.requests.clear(); backup.requests.clear()
        st, _, _ = self.req("GET", "/v1/unknown", srv=fb_srv)
        self.assertEqual(st, 404)
        self.assertEqual(len(self.gateway.requests), 1)
        self.assertEqual(backup.requests, [])

    def test_policy_blocked_400_failover_without_tripping_breaker(self):
        backup = Upstream("backup")
        self.addCleanup(backup.close)
        fb_srv = self.start_relay(
            self.gateway.url,
            self.deepseek.url + "/anthropic",
            fallback_upstream=backup.url,
            fallback_model="passthrough/deepseek-v4-1-flash-261214",
        )
        blocked_body = {
            "error": {
                "message": "Request blocked by AsterGate (prompt screening).",
                "type": "policy_blocked",
            },
            "type": "error",
        }
        self.gateway.requests.clear(); backup.requests.clear()
        st, _, pay = self.req(
            "POST",
            "/v1/messages",
            {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 400, "fail_body": blocked_body},
            srv=fb_srv,
        )
        self.assertEqual(st, 200)
        got = json.loads(pay)
        self.assertEqual((got["from"], got["model"]), ("backup", "passthrough/deepseek-v4-1-flash-261214"))
        self.assertEqual((len(self.gateway.requests), len(backup.requests)), (1, 1))
        self.assertEqual(fb_srv.breaker.state(("upstream", self.gateway.url)), "closed")

        # Repeated policy_blocked 400s must still never trip the circuit breaker.
        for _ in range(3):
            st, _, _ = self.req(
                "POST",
                "/v1/messages",
                {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 400, "fail_body": blocked_body},
                srv=fb_srv,
            )
            self.assertEqual(st, 200)
        self.assertEqual(fb_srv.breaker.state(("upstream", self.gateway.url)), "closed")

        # Normal 400 invalid_request_error must NOT fail over and must pass through verbatim.
        invalid_body = {
            "error": {
                "message": "messages: invalid role",
                "type": "invalid_request_error",
            },
            "type": "error",
        }
        self.gateway.requests.clear(); backup.requests.clear()
        st, _, pay = self.req(
            "POST",
            "/v1/messages",
            {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 400, "fail_body": invalid_body},
            srv=fb_srv,
        )
        self.assertEqual(st, 400)
        self.assertEqual(json.loads(pay), invalid_body)
        self.assertEqual((len(self.gateway.requests), backup.requests), (1, []))
        self.assertEqual(fb_srv.breaker.state(("upstream", self.gateway.url)), "closed")

    def test_keepalive_reuse_discard_on_error_and_pool_bounds(self):
        # 5 sequential POSTs reuse 1 persistent HTTP keep-alive connection.
        self.gateway.conns = 0
        for i in range(5):
            st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "n": i})
            self.assertEqual(st, 200)
        self.assertEqual(self.gateway.conns, 1)

        # Partial Content-Length body discards the socket instead of reusing it.
        c = self.connect()
        try:
            c.request(
                "POST", "/v1/messages",
                body=json.dumps({"model": "claude-opus-5-5", "partial_body": True}).encode(),
                headers={"Content-Type": "application/json", "Authorization": CLIENT_TOKEN},
            )
            r = c.getresponse()
            with self.assertRaises(http.client.IncompleteRead):
                r.read()
        finally:
            c.close()
        before_next = self.gateway.conns
        st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5"})
        self.assertEqual(st, 200)
        self.assertGreater(self.gateway.conns, before_next)

        # Stream cut without message_stop discards the socket immediately.
        self.deepseek.conns = 0
        self.deepseek.cuts = ["end"]
        c, r = self.stream({"model": "deepseek-flash", "stream": True})
        ev = r.read(); c.close()
        self.assertIn(b"overloaded_error", ev)
        before_next = self.deepseek.conns
        self.deepseek.release.set()
        c, r = self.stream({"model": "deepseek-flash", "stream": True})
        self.assertEqual(r.read(), WHOLE); c.close()
        self.assertGreater(self.deepseek.conns, before_next)

        # Bounded idle count & TTL eviction in ConnectionPool.
        pool = relay.ConnectionPool(max_idle=2, idle_ttl=0.05)
        self.addCleanup(pool.close_all)
        key = ("http", "127.0.0.1", self.gateway.server.server_port)
        conns = []
        for _ in range(3):
            conn = pool._make(key, 5)
            conn.connect()
            conns.append(conn)
            pool.release(key, conn)
        self.assertEqual(len(pool._idle[key]), 2)
        self.assertIsNone(conns[0].sock)
        time.sleep(0.08)
        acquired, reused = pool._acquire(key, 5)
        self.assertFalse(reused)
        acquired.close()
        self.assertEqual(pool._idle, {})

        # Stale closed idle socket triggers one transparent reconnect.
        self.gateway.conns = 0
        self.assertEqual(self.req("POST", "/v1/messages", {"model": "claude-opus-5-5"})[0], 200)
        gw_key = ("http", "127.0.0.1", self.gateway.server.server_port)
        for c_idle, _ in self.relay.pool._idle.get(gw_key, ()):
            c_idle.sock.close()
        self.assertEqual(self.req("POST", "/v1/messages", {"model": "claude-opus-5-5"})[0], 200)

    def test_single_pass_json_parse(self):
        orig_json = relay.json
        orig_loads = orig_json.loads
        calls = 0

        def counting_loads(*args, **kwargs):
            nonlocal calls
            calls += 1
            return orig_loads(*args, **kwargs)

        self.addCleanup(setattr, relay, "json", orig_json)
        relay.json = types.SimpleNamespace(loads=counting_loads, dumps=orig_json.dumps)

        # Direct deepseek non-stream: 1 parse (not 2x routed_model + wants_stream).
        calls = 0
        self.assertEqual(self.req("POST", "/v1/messages", {"model": "deepseek-flash", "stream": False})[0], 200)
        self.assertEqual(calls, 1)

        # every_model_as + failover: 1 parse (not 4x), and fallback keeps un-mended content.
        backup = Upstream("backup")
        self.addCleanup(backup.close)
        ov = self.start_relay(
            self.gateway.url,
            self.deepseek.url + "/anthropic",
            every_model_as="deepseek-v4-pro",
            fallback_upstream=backup.url,
            fallback_model="passthrough/fb",
        )
        self.deepseek.requests.clear(); backup.requests.clear()
        calls = 0
        payload = {
            "model": "claude-opus-5-5",
            "stream": False,
            "fail_on": "deepseek",
            "fail_status": 503,
            "messages": [{"role": "assistant", "content": "plain"}],
        }
        st, _, _ = self.req("POST", "/v1/messages", payload, srv=ov)
        self.assertEqual(st, 200)
        self.assertEqual(calls, 1)
        ds_msg = orig_loads(self.deepseek.requests[0]["body"])["messages"][0]["content"]
        fb_msg = orig_loads(backup.requests[0]["body"])["messages"][0]["content"]
        self.assertIsInstance(ds_msg, list)
        self.assertEqual(fb_msg, "plain")

    def test_circuit_breaker_transitions_and_failover(self):
        now = [100.0]
        cb = relay.CircuitBreaker(threshold=2, cooldown=60.0, clock=lambda: now[0])
        k = ("upstream", "http://primary")
        self.assertEqual(cb.allow(k), (True, False))
        self.assertFalse(cb.record_failure(k))
        self.assertEqual(cb.state(k), "closed")
        cb.record_success(k)
        self.assertFalse(cb.record_failure(k))
        self.assertTrue(cb.record_failure(k))
        self.assertEqual(cb.state(k), "open")
        self.assertEqual(cb.allow(k), (False, False))
        now[0] += 59.0
        self.assertEqual(cb.allow(k), (False, False))
        now[0] += 1.0
        self.assertEqual(cb.allow(k), (True, True))
        self.assertEqual(cb.allow(k), (False, False))
        self.assertTrue(cb.record_failure(k, is_probe=True))
        self.assertEqual(cb.state(k), "open")
        now[0] += 60.0
        self.assertEqual(cb.allow(k), (True, True))
        cb.record_success(k)
        self.assertEqual(cb.state(k), "closed")
        self.assertEqual(cb.allow(k), (True, False))

        # release_probe re-opens half_open and is a no-op when closed.
        cb.release_probe(k)
        self.assertEqual(cb.state(k), "closed")
        cb.record_failure(k)
        cb.record_failure(k)
        self.assertEqual(cb.state(k), "open")
        now[0] += 60.0
        self.assertEqual(cb.allow(k), (True, True))
        self.assertEqual(cb.state(k), "half_open")
        cb.release_probe(k)
        self.assertEqual(cb.state(k), "open")
        self.assertEqual(cb.allow(k), (False, False))

        # Integration: 2 consecutive 429s trip straight to fallback; probe closes after cooldown.
        backup = Upstream("backup")
        self.addCleanup(backup.close)
        clock = [1000.0]
        srv = self.start_relay(
            self.gateway.url,
            self.deepseek.url + "/anthropic",
            fallback_upstream=backup.url,
            fallback_model="passthrough/fb",
        )
        srv.breaker._clock = lambda: clock[0]

        # 402 fails over immediately with zero retry.
        self.gateway.requests.clear(); backup.requests.clear()
        st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 402}, srv=srv)
        self.assertEqual((st, len(self.gateway.requests), len(backup.requests)), (200, 1, 1))
        self.assertEqual(srv.breaker.state(("upstream", self.gateway.url)), "closed")

        # 2 consecutive 429s open the circuit; 3rd request skips primary entirely.
        self.gateway.requests.clear(); backup.requests.clear()
        for _ in range(2):
            st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 429}, srv=srv)
            self.assertEqual(st, 200)
        self.assertEqual(srv.breaker.state(("upstream", self.gateway.url)), "open")
        self.assertEqual((len(self.gateway.requests), len(backup.requests)), (2, 2))
        st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5"}, srv=srv)
        self.assertEqual((st, len(self.gateway.requests), len(backup.requests)), (200, 2, 3))

        # After 60s cooldown, 1 half-open probe succeeds and closes the circuit.
        clock[0] += 60.0
        st, _, pay = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5"}, srv=srv)
        self.assertEqual((st, json.loads(pay)["from"]), (200, "gateway"))
        self.assertEqual(srv.breaker.state(("upstream", self.gateway.url)), "closed")
        self.assertEqual((len(self.gateway.requests), len(backup.requests)), (3, 3))

        # Half-open non-stream probe returning out-of-set 501 passes 501 through and re-opens (never wedges).
        for _ in range(2):
            st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 429}, srv=srv)
            self.assertEqual(st, 200)
        self.assertEqual(srv.breaker.state(("upstream", self.gateway.url)), "open")
        clock[0] += 60.0
        st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 501}, srv=srv)
        self.assertEqual(st, 501)
        self.assertEqual(srv.breaker.state(("upstream", self.gateway.url)), "open")
        clock[0] += 60.0
        st, _, pay = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5"}, srv=srv)
        self.assertEqual((st, json.loads(pay)["from"]), (200, "gateway"))
        self.assertEqual(srv.breaker.state(("upstream", self.gateway.url)), "closed")

        # DeepSeek stream: 2 consecutive 529s trip circuit immediately without full backoff.
        self.patch("STREAM_BACKOFF", (0, 0, 0, 0))
        self.deepseek.requests.clear(); backup.requests.clear()
        self.deepseek.failures, self.deepseek.failure_status = 2, 529
        backup.release.set()
        c, r = self.stream({"model": "deepseek-v4-flash", "stream": True}, srv=srv)
        raw = r.read(); c.close()
        self.assertEqual(r.status, 200)
        self.assertIn(b"message_stop", raw)
        self.assertEqual((len(self.deepseek.requests), len(backup.requests)), (2, 1))
        self.assertEqual(srv.breaker.state(("deepseek", self.deepseek.url + "/anthropic")), "open")

        # Single-upstream relay (no fallback) never trips circuit breaker on repeated 429s.
        for _ in range(3):
            st, _, _ = self.req("POST", "/v1/messages", {"model": "claude-opus-5-5", "fail_on": "gateway", "fail_status": 429})
            self.assertEqual(st, 429)
        self.assertEqual(self.relay.breaker.state(("upstream", self.gateway.url)), "closed")

    def test_credentials_subprocess_config_and_not_dumpable(self):
        env_key, cred_key = "ds-env-sentinel", "ds-keep-cred"
        with tempfile.TemporaryDirectory() as d:
            cred = pathlib.Path(d, relay.CREDENTIAL)
            both = {"CREDENTIALS_DIRECTORY": d, "DEEPSEEK_API_KEY": env_key}
            for raw, want in ((FAKE_KEY, FAKE_KEY), (FAKE_KEY + "\n", FAKE_KEY), (FAKE_KEY + "\n\n", FAKE_KEY + "\n"), (" " + FAKE_KEY + " ", " " + FAKE_KEY + " ")):
                cred.write_text(raw, encoding="utf-8")
                self.assertEqual(relay.key_from(both), (want, None))

            base_env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DEEPSEEK_ANTHROPIC_URL": self.deepseek.url + "/anthropic",
                        "MODEL_RELAY_UPSTREAM": self.gateway.url, "MODEL_RELAY_ADDRESS": "127.0.0.1:0", "no_proxy": "127.0.0.1,localhost"}
            run_sub = lambda extra: subprocess.run([sys.executable, "-I", str(HERE / "model-relay.py")], env={**base_env, **extra}, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10)

            for setup, msg in (
                (lambda: cred.unlink(), "cannot be read"),
                (lambda: cred.write_text("", encoding="utf-8"), "is empty"),
                (lambda: cred.write_text("\n", encoding="utf-8"), "is empty"),
                (lambda: cred.write_bytes(b"\xff\xfe\x80"), "not UTF-8"),
                (lambda: (cred.unlink(), cred.mkdir()), "cannot be read"),
            ):
                setup()
                self.assertEqual(relay.key_from(both)[0], "")
                r = run_sub(both)
                self.assertEqual(r.returncode, 78); self.assertIn(msg, r.stderr); self.assertNotIn(env_key, r.stderr)
            cred.rmdir()
            self.assertEqual(run_sub({}).returncode, 1)

            # Dual mode live subprocess: credential overrides env; env works alone
            cred.write_text(cred_key + "\n", encoding="utf-8")
            for extra, expect_key in ((both, cred_key), ({"DEEPSEEK_API_KEY": env_key}, env_key)):
                self.deepseek.requests.clear()
                proc = subprocess.Popen([sys.executable, "-I", str(HERE / "model-relay.py")], env={**base_env, **extra}, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
                self.addCleanup(lambda p=proc: (p.terminate(), p.wait(timeout=5), p.stderr.close()) if p.poll() is None else p.stderr.close())
                line = ""
                for _ in range(50):
                    line = proc.stderr.readline()
                    if "http://127.0.0.1:" in line or not line: break
                port = int(line.split("http://127.0.0.1:")[1].split("/")[0])
                c = http.client.HTTPConnection("127.0.0.1", port, timeout=10); self.addCleanup(c.close)
                c.request("GET", "/healthz"); self.assertEqual(c.getresponse().status, 200)
                c.close()
                c = http.client.HTTPConnection("127.0.0.1", port, timeout=10); self.addCleanup(c.close)
                c.request("POST", "/v1/messages", body=b'{"model":"deepseek-flash","max_tokens":1}', headers={"Content-Type": "application/json", "Authorization": CLIENT_TOKEN})
                res = c.getresponse(); res.read()
                self.assertEqual((res.status, self.deepseek.requests[0]["headers"]["x-api-key"]), (200, expect_key))

        # Config refusal + normalize_every_model_override
        good = {"DEEPSEEK_API_KEY": FAKE_KEY, "MODEL_RELAY_UPSTREAM": "http://gateway"}
        self.assertIsNone(relay.refusal(relay.config(good)))
        self.assertEqual(relay.config({**good, "MODEL_RELAY_ADDRESS": ":9"})["host"], "127.0.0.1")
        for bad in ({"DEEPSEEK_API_KEY": ""}, {"MODEL_RELAY_ADDRESS": "0.0.0.0:8791"}):
            self.assertIsNotNone(relay.refusal(relay.config({**good, **bad})))
        self.assertIsNotNone(relay.refusal({**relay.config(good), "upstream": ""}))
        for val, cleared in (("deepseek-v4-pro", False), ("", False), ("claude-opus-5-5", True), ("x\ny\r\tz" + "w" * 500, True)):
            cfg = relay.config({**good, "MODEL_RELAY_EVERY_MODEL_AS": val})
            warn = relay.normalize_every_model_override(cfg)
            self.assertEqual(cfg["every_model_as"], "" if cleared else val)
            if cleared:
                self.assertIsNotNone(warn); self.assertFalse(any(ch in warn for ch in "\n\r\t")); self.assertLess(len(warn), 280)
            else:
                self.assertIsNone(warn)

        # PR_SET_DUMPABLE=0 blocks /proc/<pid>/environ
        if os.getuid() != 0:
            rfd, wfd = os.pipe(); pid = os.fork()
            if pid == 0:
                os.close(rfd); relay.not_dumpable(); os.write(wfd, b"ok"); os.close(wfd)
                while True: time.sleep(60)
            os.close(wfd)
            try:
                self.assertEqual(os.read(rfd, 8), b"ok"); os.close(rfd)
                with self.assertRaises(PermissionError):
                    open(f"/proc/{pid}/environ", "rb").read()
            finally:
                os.kill(pid, 9); os.waitpid(pid, 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
