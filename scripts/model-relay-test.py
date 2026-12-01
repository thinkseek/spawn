#!/usr/bin/env python3
"""Self-test of scripts/model-relay.py against fake upstreams on loopback.

Run: python3 -I scripts/model-relay-test.py   (no network, no keys)

Covers routing by model, header replacement (an allow-list toward DeepSeek),
server-sent events arriving before the upstream finishes (the gateway's and
DeepSeek's), and DeepSeek's faults, injected by the fake upstream: before
the first event a server error (500, 429, 529), silence, keep-alives only or
a stream ending are asked for again, within the attempts and the budget, the
client seeing none of it; after it, a stream cut, ended or reset ends with
an overloaded error, logged as DeepSeek's cut. Also a non-stream answer
slower than the silence bound, upstream errors, an upstream that hangs up or
cannot be reached, redirects passed back unfollowed, a stalled client timed
out, and the request size cap.

The CCR (Seed Serving) route: `model_api/` and `ark/` models (or
CCR_MODEL_PREFIXES) go to CCR_ANTHROPIC_URL with CCR's key only
(`Authorization: Bearer` by default, header and scheme settable), its key
from the `ccr.api-key` credential or CCR_API_KEY; with no URL or no key the
client gets a 503 naming it and nothing is sent anywhere; streams and errors
pass as they are; MODEL_RELAY_EVERY_MODEL_AS may name a CCR model, which
rewrites only the request's `model`.
"""

import contextlib
import gzip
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
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = pathlib.Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("model_relay", HERE / "model-relay.py")
relay = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(relay)

FAKE_KEY = "sk-test-deepseek"
CLIENT_TOKEN = "Bearer client-gateway-token"
CCR_KEY = "ccr-test-seed-key"
# The fake upstream's whole stream.
WHOLE = b"event: message_start\ndata: {}\n\nevent: message_stop\ndata: {}\n\n"
# DeepSeek's comment while a request waits.
KEEP_ALIVE = b": keep-alive\n\n"
# Text a model may write (editing this relay, say) that names the end event.
STOP_TEXT = 'if not ends_whole(tail):  # no "event: message_stop" line\nevent: message_stop'


class Upstream:
    """A fake model API on port 0 that records what reached it."""

    def __init__(self, name):
        self.name = name
        self.requests = []
        # Set by the test to let a held stream finish.
        self.release = threading.Event()
        self.finished = threading.Event()
        # Streams still to cut, and how. After the first event: "close" drops
        # the connection, "end" ends the body cleanly without message_stop,
        # "rst" resets the connection. Before any event, after the 200:
        # "stall" sends keep-alive comments only (for up to 5 s, or until the
        # relay hangs up), "keepalive_close" sends three, then closes. And
        # "late_start" sends three keep-alives, then the whole stream.
        self.cuts = []
        # Requests still to refuse with `failure_status`, as a loaded
        # DeepSeek does.
        self.failures = 0
        self.failure_status = 500
        # Requests still to hold, silent, for 3 s before dropping them.
        self.silences = 0
        # Seconds a non-stream answer's body follows its headers: DeepSeek
        # sends it only once done.
        self.slow = 0
        # Seconds between the keep-alives of a stall.
        self.keepalive_every = 0.2
        # Stream requests still to answer each in its own way, before any of
        # the above: a cut's name (handed to the stream), "silent" (no
        # headers for 3 s, then closed), or "fail" (a `failure_status` after
        # `failure_delay` seconds).
        self.plan = []
        self.failure_delay = 0
        upstream = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def _record(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length) if length else b""
                upstream.requests.append(
                    {
                        "method": self.command,
                        "path": self.path,
                        "headers": {k.lower(): v for k, v in self.headers.items()},
                        "body": body,
                        "at": time.monotonic(),
                    }
                )
                return body

            def do_GET(self):
                self._record()
                self._json(200, {"data": [{"id": "fake-model"}], "from": upstream.name})

            def do_POST(self):
                body = self._record()
                try:
                    request = json.loads(body or b"{}")
                except ValueError:
                    request = {}
                if request.get("redirect"):
                    self.send_response(request.get("redirect_status", 302))
                    self.send_header("Location", request["redirect"])
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                elif request.get("echo_auth"):
                    # An error quoting the credentials it was sent, as a
                    # careless upstream does.
                    echoed = {
                        "type": "error",
                        "error": {
                            "type": "authentication_error",
                            "message": "bad key: "
                            + self.headers.get("Authorization", "")
                            + " / "
                            + self.headers.get("x-api-key", ""),
                        },
                    }
                    how = request.get("echo_as", "json")
                    code = request.get("echo_status", 401)
                    if how == "json":
                        self._json(code, echoed)
                    else:
                        self._echo(code, how, echoed["error"]["message"], request)
                elif request.get("unauthorized"):
                    self._json(401, {"type": "error", "error": {"type": "authentication_error"}})
                elif request.get("hang_up"):
                    # Closed before any response, as a server that drops a request.
                    self.close_connection = True
                elif request.get("stream") and upstream.plan:
                    step = upstream.plan.pop(0)
                    if step == "silent":
                        time.sleep(3)
                        self.close_connection = True
                    elif step == "fail":
                        time.sleep(upstream.failure_delay)
                        error = {"type": "error", "error": {"type": "x"}}
                        self._json(upstream.failure_status, error)
                    else:
                        upstream.cuts.insert(0, step)
                        self._stream()
                elif request.get("stream") and upstream.silences:
                    upstream.silences -= 1
                    time.sleep(3)
                    self.close_connection = True
                elif request.get("stream") and upstream.failures:
                    upstream.failures -= 1
                    self._json(upstream.failure_status, {"type": "error", "error": {"type": "x"}})
                elif request.get("stream"):
                    self._stream()
                else:
                    reply = {"model": request.get("model"), "from": upstream.name}
                    self._json(200, reply, upstream.slow)

            def _echo(self, status, how, said, request):
                """An error quoting `said` (the credentials it got) as
                `how` hides it: plain text, JSON escapes, gzip, or past the
                relay's cap with the key straddling it."""
                kind, encoding = "text/plain", None
                if how == "plain":
                    data = said.encode()
                elif how == "escaped":
                    escaped = "".join(f"\\u{ord(c):04x}" for c in said)
                    data = ('{"error":{"message":"' + escaped + '"}}').encode()
                    kind = "application/json"
                elif how == "gzip":
                    data, encoding = gzip.compress(said.encode()), "gzip"
                else:  # "huge": the key's middle at the cap
                    key = said.split(" ")[3]
                    at = said.index(key) + len(key) // 2
                    data = b"x" * (request["cap"] - at) + said.encode() + b"y" * 64
                self.send_response(status)
                self.send_header("Content-Type", kind)
                if encoding:
                    self.send_header("Content-Encoding", encoding)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def _json(self, status, value, delay=0):
                data = json.dumps(value).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                if delay:
                    self.wfile.flush()
                    time.sleep(delay)
                self.wfile.write(data)

            def _stream(self):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()

                def chunk(data):
                    self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
                    self.wfile.flush()

                cut = upstream.cuts.pop(0) if upstream.cuts else None
                if cut in ("stall", "keepalive_close", "late_start"):
                    for sent in range(25 if cut == "stall" else 3):
                        try:
                            chunk(KEEP_ALIVE)
                        except OSError:  # the relay hung up
                            return
                        time.sleep(upstream.keepalive_every if cut == "stall" else 0.2)
                    if cut != "late_start":
                        self.close_connection = True
                        return
                chunk(b"event: message_start\ndata: {}\n\n")
                if cut == "rst":
                    time.sleep(0.2)
                    self.connection.setsockopt(
                        socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0)
                    )
                    self.connection.close()
                    self.close_connection = True
                    return
                if cut == "mention_end":
                    # A delta whose text names the end event, then a clean end.
                    delta = {"type": "content_block_delta", "delta": {"text": STOP_TEXT}}
                    chunk(b"event: content_block_delta\ndata: " + json.dumps(delta).encode())
                    chunk(b"\n\n")
                    cut = "end"
                if cut in ("close", "end"):
                    if cut == "end":
                        self.wfile.write(b"0\r\n\r\n")
                        self.wfile.flush()
                    self.close_connection = True
                    return
                # Hold the rest until the client has the first event.
                upstream.release.wait(10)
                chunk(b"event: message_stop\ndata: {}\n\n")
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
                upstream.finished.set()

            def log_message(self, *_args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(
            target=self.server.serve_forever, args=(0.05,), daemon=True
        ).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class RelayTest(unittest.TestCase):
    def setUp(self):
        # Loopback only: a proxy from the caller's shell must not intercept.
        for name in list(os.environ):
            if name.lower() in ("http_proxy", "https_proxy", "all_proxy", "no_proxy"):
                del os.environ[name]
        self.gateway = Upstream("gateway")
        self.deepseek = Upstream("deepseek")
        self.relay = self.start_relay(self.gateway.url, self.deepseek.url + "/anthropic")

    def start_relay(
        self, upstream, deepseek, max_body=4096, client_timeout=10, every_model_as="", extra=None
    ):
        settings = relay.config(
            {
                "DEEPSEEK_API_KEY": FAKE_KEY,
                "DEEPSEEK_ANTHROPIC_URL": deepseek,
                "MODEL_RELAY_UPSTREAM": upstream,
                "MODEL_RELAY_ADDRESS": "127.0.0.1:0",
                "MODEL_RELAY_MAX_BODY": str(max_body),
                "MODEL_RELAY_CLIENT_TIMEOUT": str(client_timeout),
                "MODEL_RELAY_EVERY_MODEL_AS": every_model_as,
                **(extra or {}),
            }
        )
        relay.normalize_every_model_override(settings)
        server = relay.serve(settings)
        threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return server

    def tearDown(self):
        self.gateway.release.set()
        self.deepseek.release.set()
        self.gateway.close()
        self.deepseek.close()

    def connect(self, server=None):
        server = server or self.relay
        return http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=10)

    def post(self, path, body, headers=None, server=None):
        connection = self.connect(server)
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        connection.request(
            "POST",
            path,
            body=data,
            headers={
                "Content-Type": "application/json",
                "Authorization": CLIENT_TOKEN,
                "x-api-key": "client-key",
                "anthropic-version": "2023-06-01",
                **(headers or {}),
            },
        )
        response = connection.getresponse()
        payload = response.read()
        connection.close()
        return response.status, payload

    def test_claude_models_go_to_the_gateway_with_the_clients_auth(self):
        status, payload = self.post("/v1/messages", {"model": "claude-opus-5-5", "max_tokens": 1})
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(payload)["from"], "gateway")
        self.assertEqual(self.deepseek.requests, [])
        (seen,) = self.gateway.requests
        self.assertEqual(seen["path"], "/v1/messages")
        self.assertEqual(seen["headers"]["authorization"], CLIENT_TOKEN)
        self.assertEqual(seen["headers"]["x-api-key"], "client-key")
        self.assertEqual(seen["headers"]["anthropic-version"], "2023-06-01")
        self.assertNotIn(FAKE_KEY, json.dumps(seen["headers"]))

    def test_deepseek_models_go_to_deepseek_with_its_key_only(self):
        for path in ("/v1/messages", "/v1/messages/count_tokens"):
            status, payload = self.post(path, {"model": "deepseek-flash", "max_tokens": 1})
            self.assertEqual(status, 200)
            self.assertEqual(json.loads(payload)["from"], "deepseek")
        self.assertEqual(self.gateway.requests, [])
        paths = [seen["path"] for seen in self.deepseek.requests]
        self.assertEqual(paths, ["/anthropic/v1/messages", "/anthropic/v1/messages/count_tokens"])
        for seen in self.deepseek.requests:
            self.assertEqual(seen["headers"]["x-api-key"], FAKE_KEY)
            self.assertNotIn("authorization", seen["headers"])
            self.assertEqual(seen["headers"]["anthropic-version"], "2023-06-01")
            self.assertEqual(json.loads(seen["body"])["model"], "deepseek-flash")

    def test_every_model_goes_to_deepseek_as_its_model_when_set(self):
        sending = self.start_relay(
            self.gateway.url, self.deepseek.url + "/anthropic", every_model_as="deepseek-v4-pro"
        )
        request = {
            "model": "claude-opus-5-5",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "héllo"}],
        }
        for path in ("/v1/messages", "/v1/messages/count_tokens"):
            status, payload = self.post(path, request, server=sending)
            self.assertEqual(status, 200)
            self.assertEqual(json.loads(payload)["from"], "deepseek")
        status, _ = self.post(
            "/v1/messages", {"model": "deepseek-flash", "max_tokens": 1}, server=sending
        )
        self.assertEqual(status, 200)
        self.assertEqual(self.gateway.requests, [])
        sent = [json.loads(seen["body"]) for seen in self.deepseek.requests]
        self.assertEqual(
            [body["model"] for body in sent],
            ["deepseek-v4-pro", "deepseek-v4-pro", "deepseek-flash"],
        )
        # Only the model is rewritten here: no assistant message to mend.
        self.assertEqual(sent[0], {**request, "model": "deepseek-v4-pro"})
        for seen in self.deepseek.requests:
            self.assertEqual(seen["headers"]["x-api-key"], FAKE_KEY)
            self.assertNotIn("authorization", seen["headers"])
        # A request without a model still has nowhere else to go.
        connection = self.connect(sending)
        connection.request("GET", "/v1/models", headers={"Authorization": CLIENT_TOKEN})
        connection.getresponse().read()
        connection.close()
        self.assertEqual([seen["path"] for seen in self.gateway.requests], ["/v1/models"])

    def test_assistant_messages_get_the_thinking_block_deepseek_needs(self):
        empty = {"type": "thinking", "thinking": "", "signature": ""}
        signed = {"type": "thinking", "thinking": "Run ls.", "signature": "sig"}
        call = {
            "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}
        }
        result = {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt"}
        request = {
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "user", "content": "List the files."},
                {"role": "assistant", "content": [{"type": "text", "text": "Listing."}, call]},
                {"role": "user", "content": [result]},
                {"role": "assistant", "content": "Done."},
                {"role": "user", "content": "Again."},
                {
                    "role": "assistant",
                    "content": [{"type": "redacted_thinking", "data": "x"}, call],
                },
                {"role": "user", "content": [result]},
                {"role": "assistant", "content": [signed, call]},
                {"role": "user", "content": [result]},
            ],
        }
        sent = json.loads(relay.as_model(json.dumps(request).encode(), "deepseek-v4-pro"))
        self.assertEqual(sent["model"], "deepseek-v4-pro")
        messages = sent["messages"]
        self.assertEqual(
            messages[1]["content"], [empty, {"type": "text", "text": "Listing."}, call]
        )
        self.assertEqual(messages[3]["content"], [empty, {"type": "text", "text": "Done."}])
        self.assertEqual(messages[5]["content"], [empty, call])
        self.assertEqual(messages[7]["content"], [signed, call])
        # The user's messages pass as they are.
        for index in (0, 2, 4, 6, 8):
            self.assertEqual(messages[index], request["messages"][index])

    def test_requests_without_a_model_go_to_the_gateway(self):
        connection = self.connect()
        connection.request("GET", "/v1/models", headers={"Authorization": CLIENT_TOKEN})
        response = connection.getresponse()
        self.assertEqual(response.status, 200)
        self.assertEqual(json.loads(response.read())["from"], "gateway")
        connection.close()
        self.assertEqual(self.gateway.requests[0]["headers"]["authorization"], CLIENT_TOKEN)
        status, _ = self.post("/v1/messages", b"not json")
        self.assertEqual(status, 200)
        self.assertEqual(len(self.gateway.requests), 2)
        self.assertEqual(self.deepseek.requests, [])

    def test_a_gateway_stream_arrives_event_by_event(self):
        connection = self.connect()
        body = json.dumps({"model": "claude-x", "stream": True}).encode()
        connection.request(
            "POST", "/v1/messages", body=body, headers={"Content-Type": "application/json"}
        )
        response = connection.getresponse()
        self.assertEqual(response.status, 200)
        self.assertEqual(response.getheader("Content-Type"), "text/event-stream")
        first = response.read1(65536)
        # The upstream still holds the rest of the stream.
        self.assertIn(b"message_start", first)
        self.assertFalse(self.gateway.finished.is_set())
        self.gateway.release.set()
        rest = response.read()
        self.assertIn(b"message_stop", first + rest)
        self.assertTrue(self.gateway.finished.wait(5))
        connection.close()

    def stream(self, model="deepseek-flash", server=None):
        connection = self.connect(server)
        body = json.dumps({"model": model, "stream": True}).encode()
        connection.request(
            "POST", "/v1/messages", body=body, headers={"Content-Type": "application/json"}
        )
        return connection, connection.getresponse()

    def patch(self, name, value):
        """Set the relay's `name` to `value` for this test."""
        self.addCleanup(setattr, relay, name, getattr(relay, name))
        setattr(relay, name, value)

    def record_attempts(self):
        """Each DeepSeek attempt the relay starts, as (the request's arrival,
        the attempt's start), both on the relay's own clock, for this test."""
        handler = self.relay.RequestHandlerClass
        opened = handler._open
        attempts = []

        def recorded(this, request, seconds):
            attempts.append((this._arrived, time.monotonic()))
            return opened(this, request, seconds)

        self.addCleanup(setattr, handler, "_open", opened)
        handler._open = recorded
        return attempts

    def fast_retries(self):
        self.patch("STREAM_BACKOFF", (0, 0, 0, 0))
        self.patch("DEEPSEEK_SILENCE", 1)

    @contextlib.contextmanager
    def relay_log(self):
        """The relay's log lines while the block runs."""
        log = io.StringIO()
        with contextlib.redirect_stderr(log):
            yield log

    @staticmethod
    def logged(log, text, seconds=5):
        """The first line of `log` holding `text`, waited for: the relay logs
        a request after its response is out."""
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            for line in log.getvalue().splitlines():
                if text in line:
                    return line
            time.sleep(0.05)
        raise AssertionError(f"no log line with {text!r} in {log.getvalue()!r}")

    def test_a_deepseek_stream_arrives_event_by_event(self):
        connection, response = self.stream()
        self.assertEqual(response.status, 200)
        self.assertEqual(response.getheader("Content-Type"), "text/event-stream")
        first = response.read1(65536)
        # The upstream still holds the rest: the client already has the start.
        self.assertIn(b"message_start", first)
        self.assertFalse(self.deepseek.finished.is_set())
        self.deepseek.release.set()
        self.assertEqual(first + response.read(), WHOLE)
        connection.close()

    def test_a_cut_deepseek_stream_ends_with_an_overloaded_error(self):
        for cut in ("close", "end"):
            self.deepseek.cuts = [cut]
            connection, response = self.stream()
            self.assertEqual(response.status, 200)
            events = response.read()
            connection.close()
            start, error = events.split(b"event: error\ndata: ")
            self.assertEqual(start, b"event: message_start\ndata: {}\n\n")
            self.assertEqual(json.loads(error)["error"]["type"], "overloaded_error", cut)
        self.assertEqual(len(self.deepseek.requests), 2)

    def test_a_deepseek_stream_refused_with_a_server_error_is_asked_for_again(self):
        self.fast_retries()
        self.deepseek.release.set()
        self.deepseek.failures = 2
        connection, response = self.stream()
        self.assertEqual(response.status, 200)
        self.assertEqual(response.read(), WHOLE)
        connection.close()
        self.assertEqual(len(self.deepseek.requests), 3)

    def test_a_silent_deepseek_is_asked_again(self):
        self.fast_retries()
        self.deepseek.release.set()
        self.deepseek.silences = 1
        connection, response = self.stream()
        self.assertEqual(response.status, 200)
        self.assertEqual(response.read(), WHOLE)
        connection.close()
        self.assertEqual(len(self.deepseek.requests), 2)

    def test_a_deepseek_stream_refused_for_its_request_passes_as_it_is(self):
        connection = self.connect()
        body = json.dumps({"model": "deepseek-flash", "stream": True, "unauthorized": True})
        connection.request(
            "POST", "/v1/messages", body=body, headers={"Content-Type": "application/json"}
        )
        response = connection.getresponse()
        self.assertEqual(response.status, 401)
        self.assertEqual(json.loads(response.read())["error"]["type"], "authentication_error")
        connection.close()
        self.assertEqual(len(self.deepseek.requests), 1)

    def test_a_deepseek_stream_failing_every_time_is_an_overloaded_529(self):
        self.fast_retries()
        self.deepseek.failures = relay.STREAM_ATTEMPTS
        connection, response = self.stream()
        self.assertEqual(response.status, 529)
        self.assertEqual(json.loads(response.read())["error"]["type"], "overloaded_error")
        connection.close()
        self.assertEqual(len(self.deepseek.requests), relay.STREAM_ATTEMPTS)

    def test_a_deepseek_stream_reset_partway_ends_with_an_overloaded_error(self):
        self.deepseek.cuts = ["rst"]
        with self.relay_log() as log:
            connection, response = self.stream()
            self.assertEqual(response.status, 200)
            # A whole chunked body: the relay ended it, not a dropped connection.
            events = response.read()
            connection.close()
            line = self.logged(log, "-> deepseek")
        start, error = events.split(b"event: error\ndata: ")
        self.assertEqual(start, b"event: message_start\ndata: {}\n\n")
        self.assertEqual(json.loads(error)["error"]["type"], "overloaded_error")
        # DeepSeek's reset is its cut, not the client gone; the log names
        # what the client got.
        self.assertIn("-> deepseek 200 ", line)
        self.assertIn("CUT deepseek cut: ConnectionResetError", line)
        self.assertNotIn("client gone", line)
        self.assertEqual(len(self.deepseek.requests), 1)

    def test_a_cut_stream_whose_text_names_the_end_event_still_gets_the_error(self):
        self.deepseek.cuts = ["mention_end"]
        connection, response = self.stream()
        events = response.read()
        connection.close()
        self.assertIn(b"message_stop", events)
        self.assertTrue(events.endswith(b"\n\n"), events)
        error = events.split(b"event: error\ndata: ")[1]
        self.assertEqual(json.loads(error)["error"]["type"], "overloaded_error")

    def test_a_deepseek_stream_with_no_event_before_it_stalls_or_ends_is_asked_again(self):
        self.fast_retries()
        self.deepseek.release.set()
        for cut in ("stall", "keepalive_close"):
            self.deepseek.requests.clear()
            self.deepseek.cuts = [cut]
            with self.relay_log() as log:
                connection, response = self.stream()
                self.assertEqual(response.status, 200)
                # Nothing of the failed attempt reached the client, not even
                # its keep-alives: the headers were held until an event.
                self.assertEqual(response.read(), WHOLE, cut)
                connection.close()
                line = self.logged(log, "-> deepseek")
            self.assertEqual(len(self.deepseek.requests), 2, cut)
            self.assertIn("after 2 attempts (", line)
            self.assertIn("no event in 1s" if cut == "stall" else "before an event", line)

    def test_keep_alives_before_the_first_event_are_waited_through(self):
        self.fast_retries()
        self.patch("DEEPSEEK_SILENCE", 3)
        self.deepseek.release.set()
        self.deepseek.cuts = ["late_start"]
        connection, response = self.stream()
        self.assertEqual(response.status, 200)
        self.assertEqual(response.read(), KEEP_ALIVE * 3 + WHOLE)
        connection.close()
        self.assertEqual(len(self.deepseek.requests), 1)

    def test_a_deepseek_stream_refused_with_429_or_529_is_asked_for_again(self):
        self.fast_retries()
        self.deepseek.release.set()
        for status in (429, 529):
            self.deepseek.requests.clear()
            self.deepseek.failures, self.deepseek.failure_status = 2, status
            connection, response = self.stream()
            self.assertEqual(response.status, 200)
            self.assertEqual(response.read(), WHOLE, status)
            connection.close()
            self.assertEqual(len(self.deepseek.requests), 3, status)

    def test_no_attempt_at_a_deepseek_stream_starts_after_the_budget(self):
        self.fast_retries()
        self.patch("STREAM_BACKOFF", (0.6,) * 4)
        self.patch("STREAM_BUDGET", 2.0)
        self.deepseek.failures = relay.STREAM_ATTEMPTS
        connection, response = self.stream()
        self.assertEqual(response.status, 529)
        self.assertEqual(json.loads(response.read())["error"]["type"], "overloaded_error")
        connection.close()
        # Attempts at about 0, 0.6, 1.2 and 1.8 s; the next would start at
        # 2.4 s, past the deadline, so fewer than STREAM_ATTEMPTS (a loaded
        # host may fit fewer, never more).
        self.assertGreaterEqual(len(self.deepseek.requests), 2)
        self.assertLess(len(self.deepseek.requests), relay.STREAM_ATTEMPTS)

    def test_holding_a_deepseek_stream_ends_with_a_529_before_180_s(self):
        # The live numbers: one deadline from the request's arrival, inside
        # the 180 s byte-idle default of Claude Code 2.1.319.
        self.assertLess(relay.STREAM_BUDGET, 180)
        # The worst cases scaled down 120 times (silence 0.5 s, deadline
        # 1 s, Claude Code's bound 1.5 s), backoffs longer than the live
        # ones: silent opens, keep-alive-only stalls with a keep-alive just
        # before each event deadline, and a 500 that leaves just enough time
        # for one more attempt.
        scale = 0.5 / relay.DEEPSEEK_SILENCE
        self.patch("DEEPSEEK_SILENCE", 0.5)
        self.patch("STREAM_BUDGET", relay.STREAM_BUDGET * scale)
        self.patch("STREAM_BACKOFF", (0.05,) * 4)
        self.deepseek.keepalive_every = 0.4
        self.deepseek.failure_delay = 0.25
        plans = (
            ["silent"] * 5,
            ["stall"] * 5,
            ["silent", "stall", "stall"],
            ["stall", "fail", "silent", "stall", "stall"],
        )
        attempts = self.record_attempts()
        for plan in plans:
            self.deepseek.requests.clear()
            attempts.clear()
            self.deepseek.plan = list(plan)
            started = time.monotonic()
            connection, response = self.stream()
            self.assertEqual(response.status, 529, plan)
            self.assertEqual(json.loads(response.read())["error"]["type"], "overloaded_error")
            took = time.monotonic() - started
            connection.close()
            # The 529 by the deadline (plus a little scheduling slack), far
            # inside the bound.
            self.assertLess(took, relay.STREAM_BUDGET + 0.3, plan)
            self.assertLess(took, 180 * scale, plan)
            # No attempt starts at or after the deadline, judged on the
            # relay's own times: the request's arrival as the relay saw it
            # and each attempt's start. Measured from the client's `started`
            # to the upstream's receipt instead, two loopback transits count
            # against the relay, and a loaded host read an attempt started
            # inside its deadline as 0.67 ms late (Flake Doctor, judging
            # 01a1cf1bd120551eca33bad40c3d).
            # Every request DeepSeek saw was a recorded attempt (an attempt
            # left with almost no time may end before it reaches DeepSeek).
            self.assertGreaterEqual(len(attempts), len(self.deepseek.requests), plan)
            for arrived, at in attempts:
                self.assertLess(at - arrived, relay.STREAM_BUDGET, plan)

    def test_a_stall_ends_at_the_silence_bound_not_at_the_next_keep_alive(self):
        self.fast_retries()
        silence = 2
        self.patch("DEEPSEEK_SILENCE", silence)
        self.deepseek.release.set()
        # Keep-alives at 0, 1.9 and 3.8 s: the one at 1.9 s, just inside the
        # bound, must not let the next read wait its whole socket timeout
        # (to the keep-alive at 3.8 s); the attempt ends at 2 s.
        #
        # Objective 208 (e): with the bound at 0.5 s and keep-alives every
        # 0.4 s, the two answers were 0.5 s and 0.8 s apart, judged at 0.7 s
        # on the fake's clock, which counts two loopback transits and the
        # accept; it flaked under load (11-15 17:15). Now the answers are 2 s
        # and 3.8 s, judged on the relay's own clock (each attempt's start,
        # as recorded), halfway between: 0.9 s of room each side.
        self.deepseek.keepalive_every = silence - 0.1
        self.deepseek.cuts = ["stall"]
        attempts = self.record_attempts()
        connection, response = self.stream()
        self.assertEqual(response.read(), WHOLE)
        connection.close()
        (_, first), (_, second) = attempts
        self.assertLess(second - first, silence * 1.45)

    def test_a_non_stream_deepseek_answer_may_take_longer_than_the_silence(self):
        self.fast_retries()
        self.deepseek.slow = 2
        status, payload = self.post("/v1/messages", {"model": "deepseek-flash", "max_tokens": 1})
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(payload)["from"], "deepseek")

    def test_an_upstream_that_hangs_up_before_answering_is_a_502(self):
        for model in ("claude-x", "deepseek-flash"):
            status, payload = self.post("/v1/messages", {"model": model, "hang_up": True})
            self.assertEqual(status, 502, model)
            self.assertIn("model relay", json.loads(payload)["error"]["message"])

    def test_deepseek_gets_only_the_messages_api_headers(self):
        extra = {"Cookie": "session=gateway", "X-Gateway-Tenant": "tenant-secret"}
        status, _ = self.post(
            "/v1/messages", {"model": "deepseek-flash"},
            headers={**extra, "anthropic-beta": "beta-1"},
        )
        self.assertEqual(status, 200)
        (seen,) = self.deepseek.requests
        self.assertNotIn("cookie", seen["headers"])
        self.assertNotIn("x-gateway-tenant", seen["headers"])
        self.assertNotIn("authorization", seen["headers"])
        # What urllib adds itself: the hop's own headers.
        urllib_own = {"host", "content-length", "connection", "accept-encoding"}
        self.assertLessEqual(
            set(seen["headers"]), relay.DEEPSEEK_HEADERS | {"x-api-key"} | urllib_own
        )
        self.assertEqual(seen["headers"]["x-api-key"], FAKE_KEY)
        self.assertEqual(seen["headers"]["anthropic-beta"], "beta-1")
        # The gateway still gets the client's headers unchanged.
        self.post("/v1/messages", {"model": "claude-x"}, headers=extra)
        (seen,) = self.gateway.requests
        self.assertEqual(seen["headers"]["cookie"], "session=gateway")
        self.assertEqual(seen["headers"]["x-gateway-tenant"], "tenant-secret")

    def test_a_redirect_is_passed_back_not_followed(self):
        collector = Upstream("collector")
        self.addCleanup(collector.close)
        for model, upstream in (("deepseek-flash", self.deepseek), ("claude-x", self.gateway)):
            for code in (301, 302, 303, 307, 308):
                status, _ = self.post(
                    "/v1/messages",
                    {"model": model, "redirect": collector.url + "/steal", "redirect_status": code},
                )
                self.assertEqual(status, code, (model, code))
        self.assertEqual(collector.requests, [], "a credential reached the redirect target")
        self.assertEqual(len(self.deepseek.requests), 5)
        self.assertEqual(len(self.gateway.requests), 5)

    def test_a_stalled_client_is_timed_out(self):
        server = self.start_relay(self.gateway.url, self.deepseek.url, client_timeout=0.5)
        with socket.create_connection(("127.0.0.1", server.server_port), timeout=5) as client:
            # Half a request, then nothing: the relay must give the thread up.
            client.sendall(b"POST /v1/messages HTTP/1.1\r\nContent-Length: 100\r\n\r\n{")
            client.settimeout(5)
            try:
                closed = client.recv(1) == b""
            except ConnectionResetError:
                closed = True
            except socket.timeout:
                closed = False
        self.assertTrue(closed, "the relay still holds a client that stopped sending")
        self.assertEqual(self.gateway.requests, [])

    def test_upstream_errors_pass_through(self):
        status, payload = self.post(
            "/v1/messages", {"model": "deepseek-flash", "unauthorized": True}
        )
        self.assertEqual(status, 401)
        self.assertEqual(json.loads(payload)["error"]["type"], "authentication_error")

    def test_an_unreachable_upstream_is_a_502_in_the_api_shape(self):
        closed = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
        port = closed.server_port
        closed.server_close()
        server = self.start_relay(f"http://127.0.0.1:{port}", f"http://127.0.0.1:{port}")
        status, payload = self.post("/v1/messages", {"model": "claude-x"}, server=server)
        self.assertEqual(status, 502)
        error = json.loads(payload)
        self.assertEqual(error["type"], "error")
        self.assertIn("model relay", error["error"]["message"])

    def test_a_body_over_the_cap_is_refused_unsent(self):
        big = {"model": "deepseek-flash", "pad": "x" * 8192}
        status, payload = self.post("/v1/messages", big)
        self.assertEqual(status, 413)
        self.assertIn("model relay", json.loads(payload)["error"]["message"])
        self.assertEqual(self.deepseek.requests, [])
        self.assertEqual(self.gateway.requests, [])

    def test_only_v1_and_health_are_served(self):
        connection = self.connect()
        connection.request("GET", "/healthz")
        response = connection.getresponse()
        self.assertEqual(response.status, 200)
        self.assertEqual(response.getheader("Content-Type"), "application/json")
        body = response.read()
        self.assertEqual(body, b'{"ok":true,"ccr_ready":false}')
        self.assertEqual(json.loads(body), {"ok": True, "ccr_ready": False})
        connection.request("POST", "/healthz", body=b"{}", headers={"Content-Length": "2"})
        response = connection.getresponse()
        self.assertEqual(response.status, 404)
        response.read()
        connection.request("GET", "/admin")
        response = connection.getresponse()
        self.assertEqual(response.status, 404)
        response.read()
        connection.close()
        self.assertEqual(self.gateway.requests, [])
        self.assertEqual(self.deepseek.requests, [])

    def test_the_key_is_the_credential_when_systemd_gives_one(self):
        env_key = "ds-env-fallback-key"
        with tempfile.TemporaryDirectory() as directory:
            credential = pathlib.Path(directory, relay.CREDENTIAL)
            both = {"CREDENTIALS_DIRECTORY": directory, "DEEPSEEK_API_KEY": env_key}
            credential.write_text(FAKE_KEY, encoding="utf-8")
            self.assertEqual(relay.key_from(both), (FAKE_KEY, None))
            credential.write_text(FAKE_KEY + "\n", encoding="utf-8")
            self.assertEqual(relay.key_from(both), (FAKE_KEY, None))
            # A second newline, or spaces, are inside the key: no key.
            for raw in (FAKE_KEY + "\n\n", " " + FAKE_KEY + " "):
                credential.write_text(raw, encoding="utf-8")
                self.assertEqual(
                    relay.key_from(both),
                    ("", f"the credential deepseek.api-key {relay.UNSENDABLE}"),
                    repr(raw),
                )

            for raw in ("", "\n"):
                credential.write_text(raw, encoding="utf-8")
                key, why = relay.key_from(both)
                self.assertEqual((key, why), ("", "the credential deepseek.api-key is empty"))
                self.assertNotIn(env_key, why)

            credential.write_bytes(b"\xff\xfe\xfd")
            key, why = relay.key_from(both)
            self.assertEqual(
                (key, why), ("", "the credential deepseek.api-key is not UTF-8 text")
            )
            self.assertNotIn(env_key, why)

            credential.unlink()
            key, why = relay.key_from(both)
            self.assertEqual(key, "", "no credential is no key, whatever the environment holds")
            self.assertTrue(
                why.startswith("the credential deepseek.api-key cannot be read ("), why
            )
            self.assertNotIn(env_key, why)

            # A directory at the credential path is unreadable as a file even as root.
            credential.mkdir()
            key, why = relay.key_from(both)
            self.assertEqual(key, "")
            self.assertTrue(
                why.startswith("the credential deepseek.api-key cannot be read ("), why
            )

        self.assertEqual(relay.key_from({"DEEPSEEK_API_KEY": env_key}), (env_key, None))
        self.assertEqual(
            relay.key_from({}),
            ("", "DEEPSEEK_API_KEY is not set, and there is no credential deepseek.api-key"),
        )
        self.assertEqual(relay.exit_status({"CREDENTIALS_DIRECTORY": "/x"}), relay.CREDENTIAL_EXIT)
        self.assertEqual(relay.CREDENTIAL_EXIT, 78)
        self.assertEqual(relay.exit_status({"DEEPSEEK_API_KEY": env_key}), 1)

    def _run_relay_subprocess(self, extra_env):
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DEEPSEEK_ANTHROPIC_URL": self.deepseek.url + "/anthropic",
            "MODEL_RELAY_UPSTREAM": self.gateway.url,
            "MODEL_RELAY_ADDRESS": "127.0.0.1:0",
            "no_proxy": "127.0.0.1,localhost",
            **extra_env,
        }
        return subprocess.run(
            [sys.executable, "-I", str(HERE / "model-relay.py")],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10,
        )

    def _start_relay_subprocess(self, extra_env, seen=None):
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DEEPSEEK_ANTHROPIC_URL": self.deepseek.url + "/anthropic",
            "MODEL_RELAY_UPSTREAM": self.gateway.url,
            "MODEL_RELAY_ADDRESS": "127.0.0.1:0",
            "no_proxy": "127.0.0.1,localhost",
            **extra_env,
        }
        proc = subprocess.Popen(
            [sys.executable, "-I", str(HERE / "model-relay.py")],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )

        def stop():
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
            if proc.stderr:
                proc.stderr.close()

        self.addCleanup(stop)
        deadline = time.monotonic() + 10
        line = ""
        while time.monotonic() < deadline:
            line = proc.stderr.readline()
            if seen is not None:
                seen.append(line)
            if "http://127.0.0.1:" in line or not line:
                break
        self.assertIn("http://127.0.0.1:", line, f"relay failed to start (exit={proc.poll()})")
        port = int(line.split("http://127.0.0.1:")[1].split("/")[0])
        return proc, port

    def test_load_credential_failures_exit_78_and_valid_dual_mode_works_in_subprocess(self):
        env_key = "ds-env-sentinel-secret"
        cred_key = "ds-keep-credential-secret"
        with tempfile.TemporaryDirectory() as directory:
            credential = pathlib.Path(directory, relay.CREDENTIAL)

            # Missing credential fails closed with exit 78 even when DEEPSEEK_API_KEY is set.
            res = self._run_relay_subprocess(
                {"CREDENTIALS_DIRECTORY": directory, "DEEPSEEK_API_KEY": env_key}
            )
            self.assertEqual(res.returncode, relay.CREDENTIAL_EXIT)
            self.assertIn("deepseek.api-key cannot be read", res.stderr)
            self.assertNotIn(env_key, res.stderr)

            # Empty and newline-only credentials fail closed with exit 78.
            for raw in ("", "\n"):
                credential.write_text(raw, encoding="utf-8")
                res = self._run_relay_subprocess(
                    {"CREDENTIALS_DIRECTORY": directory, "DEEPSEEK_API_KEY": env_key}
                )
                self.assertEqual(res.returncode, relay.CREDENTIAL_EXIT)
                self.assertIn("deepseek.api-key is empty", res.stderr)
                self.assertNotIn(env_key, res.stderr)

            # Non-UTF-8 credential fails closed with exit 78.
            credential.write_bytes(b"\xff\xfe\x80")
            res = self._run_relay_subprocess(
                {"CREDENTIALS_DIRECTORY": directory, "DEEPSEEK_API_KEY": env_key}
            )
            self.assertEqual(res.returncode, relay.CREDENTIAL_EXIT)
            self.assertIn("deepseek.api-key is not UTF-8 text", res.stderr)
            self.assertNotIn(env_key, res.stderr)

            # Unreadable directory in place of credential fails closed with exit 78.
            credential.unlink()
            credential.mkdir()
            res = self._run_relay_subprocess(
                {"CREDENTIALS_DIRECTORY": directory, "DEEPSEEK_API_KEY": env_key}
            )
            self.assertEqual(res.returncode, relay.CREDENTIAL_EXIT)
            self.assertIn("deepseek.api-key cannot be read", res.stderr)
            credential.rmdir()

            # Missing env fallback without CREDENTIALS_DIRECTORY exits 1.
            res = self._run_relay_subprocess({})
            self.assertEqual(res.returncode, 1)
            self.assertIn("DEEPSEEK_API_KEY is not set", res.stderr)

            # Valid credential (with trailing newline stripped) overrides DEEPSEEK_API_KEY.
            credential.write_text(cred_key + "\n", encoding="utf-8")
            _, port = self._start_relay_subprocess(
                {"CREDENTIALS_DIRECTORY": directory, "DEEPSEEK_API_KEY": env_key}
            )
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
            self.addCleanup(conn.close)
            conn.request("GET", "/healthz")
            health = conn.getresponse()
            self.assertEqual(health.status, 200)
            self.assertEqual(json.loads(health.read()), {"ok": True, "ccr_ready": False})
            self.assertEqual(self.deepseek.requests, [])
            self.assertEqual(self.gateway.requests, [])

            body = json.dumps({"model": "deepseek-flash", "max_tokens": 1}).encode()
            conn.request(
                "POST",
                "/v1/messages",
                body=body,
                headers={"Content-Type": "application/json", "Authorization": CLIENT_TOKEN},
            )
            reply = conn.getresponse()
            self.assertEqual(reply.status, 200)
            reply.read()
            self.assertEqual(len(self.deepseek.requests), 1)
            self.assertEqual(self.deepseek.requests[0]["headers"]["x-api-key"], cred_key)
            self.assertNotIn("authorization", self.deepseek.requests[0]["headers"])
            self.assertEqual(self.gateway.requests, [])

        # Without CREDENTIALS_DIRECTORY, DEEPSEEK_API_KEY env fallback works.
        self.deepseek.requests.clear()
        _, env_port = self._start_relay_subprocess({"DEEPSEEK_API_KEY": env_key})
        conn = http.client.HTTPConnection("127.0.0.1", env_port, timeout=10)
        self.addCleanup(conn.close)
        conn.request("GET", "/healthz")
        health = conn.getresponse()
        self.assertEqual(health.status, 200)
        self.assertEqual(json.loads(health.read()), {"ok": True, "ccr_ready": False})
        self.assertEqual(self.deepseek.requests, [])
        body = json.dumps({"model": "deepseek-flash", "max_tokens": 1}).encode()
        conn.request(
            "POST",
            "/v1/messages",
            body=body,
            headers={"Content-Type": "application/json"},
        )
        reply = conn.getresponse()
        self.assertEqual(reply.status, 200)
        reply.read()
        self.assertEqual(len(self.deepseek.requests), 1)
        self.assertEqual(self.deepseek.requests[0]["headers"]["x-api-key"], env_key)

    def test_the_relay_refuses_to_start_off_loopback_or_without_a_key(self):
        good = {"DEEPSEEK_API_KEY": FAKE_KEY, "MODEL_RELAY_UPSTREAM": "http://gateway"}
        self.assertIsNone(relay.refusal(relay.config(good)))
        self.assertEqual(relay.config({**good, "MODEL_RELAY_ADDRESS": ":9"})["host"], "127.0.0.1")
        self.assertIsNone(
            relay.refusal(relay.config({**good, "MODEL_RELAY_EVERY_MODEL_AS": "deepseek-v4-pro"}))
        )
        for change in (
            {"DEEPSEEK_API_KEY": ""},
            {"MODEL_RELAY_ADDRESS": "0.0.0.0:8791"},
        ):
            self.assertIsNotNone(relay.refusal(relay.config({**good, **change})))
        # No upstream stays fatal (config may fall back to Claude's settings).
        self.assertIsNotNone(relay.refusal({**relay.config(good), "upstream": ""}))

    def test_a_non_deepseek_every_model_as_is_cleared_with_a_warning_not_fatal(self):
        """A bad MODEL_RELAY_EVERY_MODEL_AS must not stop the relay: under
        Restart=always an exit loops and takes every worker's model down."""
        good = {"DEEPSEEK_API_KEY": FAKE_KEY, "MODEL_RELAY_UPSTREAM": "http://gateway"}
        settings = relay.config({**good, "MODEL_RELAY_EVERY_MODEL_AS": "claude-opus-5-5"})
        self.assertIsNone(relay.refusal(settings))
        warning = relay.normalize_every_model_override(settings)
        self.assertEqual(settings["every_model_as"], "")
        self.assertIn("claude-opus-5-5", warning)
        self.assertIn("ignored", warning)
        # A valid or empty value is kept, and says nothing.
        for value in ("deepseek-v4-pro", ""):
            settings = relay.config({**good, "MODEL_RELAY_EVERY_MODEL_AS": value})
            self.assertIsNone(relay.normalize_every_model_override(settings))
            self.assertEqual(settings["every_model_as"], value)
        # A hostile value is shown on one bounded line.
        settings = relay.config({**good, "MODEL_RELAY_EVERY_MODEL_AS": "x\ny\r\tz" + "w" * 500})
        warning = relay.normalize_every_model_override(settings)
        self.assertEqual(settings["every_model_as"], "")
        self.assertNotIn("\n", warning)
        self.assertNotIn("\r", warning)
        self.assertNotIn("\t", warning)
        self.assertLess(len(warning), 80 + 200)
        self.assertNotIn("w" * 100, warning)

    def test_a_relay_is_not_dumpable_so_its_environment_is_its_own(self):
        """The key lives in the relay's environment; a same-user process
        cannot read it once main() has run not_dumpable()."""
        if os.getuid() == 0:
            self.skipTest("root reads it anyway")

        # A child of this test: calls the relay's own not_dumpable(), says
        # it is ready through a pipe, then waits to be killed. Only
        # async-signal-safe calls after the fork.
        read_end, write_end = os.pipe()
        pid = os.fork()
        if pid == 0:
            os.close(read_end)
            relay.not_dumpable()
            os.write(write_end, b"ready")
            os.close(write_end)
            while True:
                time.sleep(60)
        os.close(write_end)
        try:
            self.assertEqual(os.read(read_end, 16), b"ready")
            os.close(read_end)
            with self.assertRaises(PermissionError):
                with open(f"/proc/{pid}/environ", "rb") as handle:
                    handle.read()
            # A forked child is not dumpable either (it did not exec): the
            # test itself, which did not call it, still is.
            with open(f"/proc/{os.getpid()}/environ", "rb") as handle:
                self.assertIn(b"PATH=", handle.read())
        finally:
            os.kill(pid, 9)
            os.waitpid(pid, 0)

    # --- CCR (Seed Serving): a third route, by model name prefix ---------

    def ccr_relay(self, env=None, every_model_as=""):
        """A fake CCR upstream (its Anthropic base below `/api`), and a relay
        whose CCR route goes to it with CCR_KEY, `env` over that."""
        ccr = Upstream("ccr")
        self.addCleanup(ccr.close)
        self.addCleanup(ccr.release.set)
        extra = {
            "CCR_ANTHROPIC_URL": ccr.url + "/api/",
            "CCR_API_KEY": CCR_KEY,
            **(env or {}),
        }
        server = self.start_relay(
            self.gateway.url,
            self.deepseek.url + "/anthropic",
            max_body=65536,
            every_model_as=every_model_as,
            extra=extra,
        )
        return ccr, server

    def test_ccr_models_go_to_ccr_with_its_bearer_key_only(self):
        ccr, server = self.ccr_relay()
        extra = {"Cookie": "session=gateway", "X-Gateway-Tenant": "tenant-secret"}
        models = ("model_api/seed-serving-dev-test-20261128", "ark/doubao-seed-2")
        for model in models:
            status, payload = self.post(
                "/v1/messages",
                {"model": model, "max_tokens": 1},
                headers={**extra, "anthropic-beta": "beta-1"},
                server=server,
            )
            self.assertEqual(status, 200, model)
            self.assertEqual(json.loads(payload)["from"], "ccr")
        self.assertEqual(self.gateway.requests, [], "a CCR model reached the gateway")
        self.assertEqual(self.deepseek.requests, [])
        urllib_own = {"host", "content-length", "connection", "accept-encoding"}
        for seen, model in zip(ccr.requests, models):
            self.assertEqual(seen["path"], "/api/v1/messages")
            self.assertEqual(json.loads(seen["body"])["model"], model)
            # The client's own auth (its Authorization and x-api-key), its
            # cookie and the gateway's header stay in the relay.
            self.assertEqual(seen["headers"]["authorization"], f"Bearer {CCR_KEY}")
            self.assertNotIn("x-api-key", seen["headers"])
            self.assertNotIn("cookie", seen["headers"])
            self.assertNotIn("x-gateway-tenant", seen["headers"])
            self.assertNotIn(CLIENT_TOKEN, json.dumps(seen["headers"]))
            self.assertNotIn(FAKE_KEY, json.dumps(seen["headers"]))
            self.assertLessEqual(
                set(seen["headers"]), relay.DEEPSEEK_HEADERS | {"authorization"} | urllib_own
            )
            self.assertEqual(seen["headers"]["anthropic-beta"], "beta-1")
            self.assertEqual(seen["headers"]["anthropic-version"], "2023-06-01")
        # Claude and DeepSeek models keep their routes beside it.
        self.post("/v1/messages", {"model": "claude-opus-5-5"}, server=server)
        self.post("/v1/messages", {"model": "deepseek-flash"}, server=server)
        self.assertEqual(len(self.gateway.requests), 1)
        self.assertEqual(len(self.deepseek.requests), 1)
        self.assertNotIn(CCR_KEY, json.dumps(self.gateway.requests[0]["headers"]))
        self.assertNotIn(CCR_KEY, json.dumps(self.deepseek.requests[0]["headers"]))
        self.assertEqual(len(ccr.requests), 2)

    def test_ccr_auth_header_and_scheme_can_be_set(self):
        cases = (
            ({"CCR_AUTH_HEADER": "x-api-key"}, "x-api-key", CCR_KEY),
            ({"CCR_AUTH_HEADER": "X-Api-Key", "CCR_AUTH_SCHEME": "bearer"}, "x-api-key",
             f"Bearer {CCR_KEY}"),
            ({"CCR_AUTH_SCHEME": "none"}, "authorization", CCR_KEY),
            ({"CCR_AUTH_SCHEME": ""}, "authorization", CCR_KEY),
            ({"CCR_AUTH_SCHEME": "Token"}, "authorization", f"Token {CCR_KEY}"),
        )
        for env, header, value in cases:
            ccr, server = self.ccr_relay(env)
            status, _ = self.post(
                "/v1/messages", {"model": "model_api/seed-x"}, server=server
            )
            self.assertEqual(status, 200, env)
            (seen,) = ccr.requests
            self.assertEqual(seen["headers"][header], value, env)
            # The client's header of the same name never passes beside it.
            other = {"authorization", "x-api-key"} - {header}
            for name in other:
                self.assertNotIn(name, seen["headers"], env)
        self.assertEqual(self.gateway.requests, [])

    def test_a_ccr_model_without_a_ccr_url_is_a_503_never_the_gateway(self):
        with self.relay_log() as log:
            for model in ("model_api/seed-serving-dev-test-20261128", "ark/x"):
                status, payload = self.post(
                    "/v1/messages", {"model": model, "stream": True}
                )
                self.assertEqual(status, 503, model)
                error = json.loads(payload)
                self.assertEqual(error["type"], "error")
                self.assertIn("CCR_ANTHROPIC_URL", error["error"]["message"])
            line = self.logged(log, "-> ccr 503")
        self.assertIn("REFUSED", line)
        self.assertEqual(self.gateway.requests, [])
        self.assertEqual(self.deepseek.requests, [])

    def test_a_ccr_model_without_a_ccr_key_is_a_503_naming_ccr_api_key(self):
        ccr, server = self.ccr_relay({"CCR_API_KEY": ""})
        with self.relay_log() as log:
            status, payload = self.post(
                "/v1/messages", {"model": "model_api/seed-x"}, server=server
            )
            line = self.logged(log, "-> ccr 503")
        self.assertEqual(status, 503)
        self.assertIn("CCR_API_KEY", json.loads(payload)["error"]["message"])
        self.assertIn("CCR_API_KEY", line)
        self.assertEqual(ccr.requests, [])
        self.assertEqual(self.gateway.requests, [])
        # The connection stays usable: the body was read whole.
        status, _ = self.post("/v1/messages", {"model": "claude-x"}, server=server)
        self.assertEqual(status, 200)

    def test_the_ccr_key_is_the_credential_when_there_is_one_else_ccr_api_key(self):
        env_key = "ccr-env-fallback-key"
        with tempfile.TemporaryDirectory() as directory:
            credential = pathlib.Path(directory, relay.CCR_CREDENTIAL)
            both = {"CREDENTIALS_DIRECTORY": directory, "CCR_API_KEY": env_key}
            # No CCR credential in the directory (the DeepSeek one only):
            # CCR_API_KEY.
            pathlib.Path(directory, relay.CREDENTIAL).write_text(FAKE_KEY, encoding="utf-8")
            self.assertEqual(relay.ccr_key_from(both), (env_key, None))
            for raw in (CCR_KEY, CCR_KEY + "\n", "  " + CCR_KEY + " \r\n"):
                credential.write_text(raw, encoding="utf-8")
                self.assertEqual(relay.ccr_key_from(both), (CCR_KEY, None), repr(raw))
            for raw in ("", "\n", "  \t\n"):
                credential.write_text(raw, encoding="utf-8")
                key, why = relay.ccr_key_from(both)
                self.assertEqual((key, why), ("", "the credential ccr.api-key is empty"))
            credential.write_bytes(b"\xff\xfe\xfd")
            self.assertEqual(
                relay.ccr_key_from(both), ("", "the credential ccr.api-key is not UTF-8 text")
            )
            credential.unlink()
            credential.mkdir()
            key, why = relay.ccr_key_from(both)
            self.assertEqual(key, "", "a credential that is there and no key is no key")
            self.assertTrue(why.startswith("the credential ccr.api-key cannot be read ("), why)
            self.assertNotIn(env_key, why)
            credential.rmdir()
            # The DeepSeek key is never the CCR key, nor the other way round.
            self.assertEqual(relay.ccr_key_from({"CREDENTIALS_DIRECTORY": directory})[0], "")
        self.assertEqual(relay.ccr_key_from({"CCR_API_KEY": " " + env_key + "\n"}), (env_key, None))
        self.assertEqual(
            relay.ccr_key_from({"DEEPSEEK_API_KEY": FAKE_KEY}),
            ("", "CCR_API_KEY is not set, and there is no credential ccr.api-key"),
        )
        # A missing CCR key never stops the relay.
        good = {"DEEPSEEK_API_KEY": FAKE_KEY, "MODEL_RELAY_UPSTREAM": "http://gateway"}
        self.assertIsNone(relay.refusal(relay.config({**good, "CCR_ANTHROPIC_URL": "http://c"})))

    def test_a_ccr_credential_reaches_ccr_and_its_failure_is_a_clean_503(self):
        with tempfile.TemporaryDirectory() as directory:
            credential = pathlib.Path(directory, relay.CCR_CREDENTIAL)
            credential.write_text(CCR_KEY + "\n", encoding="utf-8")
            env = {"CREDENTIALS_DIRECTORY": directory, "CCR_API_KEY": "ccr-env-key"}
            ccr, server = self.ccr_relay(env)
            status, _ = self.post("/v1/messages", {"model": "ark/x"}, server=server)
            self.assertEqual(status, 200)
            self.assertEqual(ccr.requests[0]["headers"]["authorization"], f"Bearer {CCR_KEY}")
            credential.write_text("", encoding="utf-8")
            ccr, server = self.ccr_relay(env)
            status, payload = self.post("/v1/messages", {"model": "ark/x"}, server=server)
            self.assertEqual(status, 503)
            message = json.loads(payload)["error"]["message"]
            self.assertIn("ccr.api-key is empty", message)
            self.assertNotIn("ccr-env-key", message)
            self.assertEqual(ccr.requests, [])

    def test_a_ccr_stream_passes_event_by_event_and_its_errors_as_they_are(self):
        ccr, server = self.ccr_relay()
        connection, response = self.stream("model_api/seed-x", server=server)
        self.assertEqual(response.status, 200)
        self.assertEqual(response.getheader("Content-Type"), "text/event-stream")
        first = response.read1(65536)
        self.assertIn(b"message_start", first)
        self.assertFalse(ccr.finished.is_set())
        ccr.release.set()
        self.assertEqual(first + response.read(), WHOLE)
        connection.close()
        # No DeepSeek hold or retry: CCR's 500 is the client's at once.
        ccr.failures = 1
        connection, response = self.stream("model_api/seed-x", server=server)
        self.assertEqual(response.status, 500)
        response.read()
        connection.close()
        self.assertEqual(len(ccr.requests), 2)
        self.assertEqual(self.deepseek.requests, [])
        # A refusal of the request passes too.
        status, payload = self.post(
            "/v1/messages", {"model": "ark/x", "unauthorized": True}, server=server
        )
        self.assertEqual(status, 401)
        self.assertEqual(json.loads(payload)["error"]["type"], "authentication_error")

    def test_a_ccr_redirect_is_passed_back_and_the_key_never_logged(self):
        collector = Upstream("collector")
        self.addCleanup(collector.close)
        ccr, server = self.ccr_relay()
        with self.relay_log() as log:
            status, _ = self.post(
                "/v1/messages",
                {"model": "ark/x", "redirect": collector.url + "/steal"},
                server=server,
            )
            self.assertEqual(status, 302)
            status, _ = self.post(
                "/v1/messages", {"model": "ark/x", "hang_up": True}, server=server
            )
            self.assertEqual(status, 502)
            self.logged(log, "-> ccr 502")
        self.assertEqual(collector.requests, [], "the CCR key reached the redirect target")
        self.assertNotIn(CCR_KEY, log.getvalue())
        self.assertNotIn(FAKE_KEY, log.getvalue())

    def test_ccr_model_prefixes_can_be_set(self):
        ccr, server = self.ccr_relay({"CCR_MODEL_PREFIXES": " seed/ , ,ep-"})
        for model in ("seed/x", "ep-2026"):
            status, payload = self.post("/v1/messages", {"model": model}, server=server)
            self.assertEqual(json.loads(payload)["from"], "ccr", model)
        # The defaults stay CCR's whatever is set: never the gateway's.
        self.post("/v1/messages", {"model": "model_api/x"}, server=server)
        self.post("/v1/messages", {"model": "ark/x"}, server=server)
        self.assertEqual(len(ccr.requests), 4)
        self.assertEqual(self.gateway.requests, [])
        for value in (None, "", " , ", "model_api/", "ark/,model_api/"):
            env = {} if value is None else {"CCR_MODEL_PREFIXES": value}
            self.assertEqual(relay.ccr_prefixes(env), ("model_api/", "ark/"), value)
        self.assertEqual(
            relay.ccr_prefixes({"CCR_MODEL_PREFIXES": "seed/,ark/"}),
            ("model_api/", "ark/", "seed/"),
        )

    def test_every_model_goes_to_ccr_as_its_model_with_only_the_model_rewritten(self):
        ccr, server = self.ccr_relay(every_model_as="model_api/seed-serving-dev-test-20261128")
        request = {
            "model": "claude-opus-5-5",
            "max_tokens": 1,
            "messages": [
                {"role": "user", "content": "héllo"},
                {"role": "assistant", "content": [{"type": "redacted_thinking", "data": "x"}]},
                {"role": "assistant", "content": "Done."},
            ],
        }
        status, payload = self.post("/v1/messages", request, server=server)
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(payload)["from"], "ccr")
        sent = json.loads(ccr.requests[0]["body"])
        # No DeepSeek thinking block is added and nothing else changes.
        self.assertEqual(sent, {**request, "model": "model_api/seed-serving-dev-test-20261128"})
        # DeepSeek's and CCR's own models keep their own routes.
        self.post("/v1/messages", {"model": "deepseek-flash"}, server=server)
        self.post("/v1/messages", {"model": "ark/y"}, server=server)
        self.assertEqual(json.loads(self.deepseek.requests[0]["body"])["model"], "deepseek-flash")
        self.assertEqual(json.loads(ccr.requests[1]["body"])["model"], "ark/y")
        self.assertEqual(self.gateway.requests, [])
        # With DeepSeek as every model, a CCR model still goes to CCR.
        ccr, server = self.ccr_relay(every_model_as="deepseek-v4-pro")
        self.post("/v1/messages", {"model": "ark/z"}, server=server)
        self.assertEqual(json.loads(ccr.requests[0]["body"])["model"], "ark/z")

    def test_a_ccr_every_model_as_without_a_ccr_url_is_cleared_with_a_warning(self):
        good = {"DEEPSEEK_API_KEY": FAKE_KEY, "MODEL_RELAY_UPSTREAM": "http://gateway"}
        settings = relay.config({**good, "MODEL_RELAY_EVERY_MODEL_AS": "model_api/seed-x"})
        warning = relay.normalize_every_model_override(settings)
        self.assertEqual(settings["every_model_as"], "")
        self.assertIn("CCR_ANTHROPIC_URL", warning)
        # A URL without a usable key is no CCR route either.
        for key in ("", "two\nlines"):
            settings = relay.config(
                {
                    **good,
                    "MODEL_RELAY_EVERY_MODEL_AS": "model_api/seed-x",
                    "CCR_ANTHROPIC_URL": "http://ccr.invalid/",
                    "CCR_API_KEY": key,
                }
            )
            warning = relay.normalize_every_model_override(settings)
            self.assertEqual(settings["every_model_as"], "", repr(key))
            self.assertIn("CCR key", warning)
            self.assertNotIn("two", warning)
        settings = relay.config(
            {
                **good,
                "MODEL_RELAY_EVERY_MODEL_AS": "model_api/seed-x",
                "CCR_ANTHROPIC_URL": "http://ccr.invalid/",
                "CCR_API_KEY": CCR_KEY,
            }
        )
        self.assertIsNone(relay.normalize_every_model_override(settings))
        self.assertEqual(settings["every_model_as"], "model_api/seed-x")
        self.assertEqual(settings["ccr"], "http://ccr.invalid")

    def test_the_start_line_names_the_ccr_route_and_no_key(self):
        for extra, said in (
            ({"CCR_ANTHROPIC_URL": "http://127.0.0.1:9/api", "CCR_API_KEY": CCR_KEY},
             "model_api/|ark/ to 127.0.0.1"),
            ({"CCR_API_KEY": CCR_KEY}, "model_api/|ark/ refused (no CCR_ANTHROPIC_URL)"),
            ({"CCR_ANTHROPIC_URL": "http://127.0.0.1:9/api"}, "refused (CCR_API_KEY is not set"),
        ):
            lines = []
            self._start_relay_subprocess({"DEEPSEEK_API_KEY": FAKE_KEY, **extra}, lines)
            (line,) = [text for text in lines if "http://127.0.0.1:" in text]
            self.assertIn(said, line)
            self.assertNotIn(CCR_KEY, line)
            self.assertNotIn(FAKE_KEY, line)


    def test_every_model_as_a_ccr_model_without_a_ccr_key_keeps_the_gateway_serving(self):
        ccr, server = self.ccr_relay(
            {"CCR_API_KEY": ""}, every_model_as="model_api/seed-serving-dev-test-20261128"
        )
        status, payload = self.post("/v1/messages", {"model": "claude-x"}, server=server)
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(payload)["from"], "gateway")
        self.assertEqual(ccr.requests, [])

    def test_healthz_says_whether_ccr_is_ready_and_nothing_else(self):
        cases = (
            ({}, True),
            ({"CCR_API_KEY": ""}, False),
            ({"CCR_API_KEY": "bad\x00key"}, False),
            ({"CCR_ANTHROPIC_URL": ""}, False),
        )
        for env, ready in cases:
            _, server = self.ccr_relay(env)
            connection = self.connect(server)
            connection.request("GET", "/healthz")
            response = connection.getresponse()
            body = response.read()
            connection.close()
            self.assertEqual(response.status, 200)
            self.assertEqual(json.loads(body), {"ok": True, "ccr_ready": ready}, env)
            self.assertNotIn(CCR_KEY.encode(), body)
            self.assertNotIn(b"127.0.0.1", body)

    def test_a_key_with_a_control_character_is_no_key_and_never_shown(self):
        for bad in ("ccr-secret\nInjected: 1", "ccr-se\rcret", "ccr\x00secret", "ccr\x7fsecret"):
            key, why = relay.ccr_key_from({"CCR_API_KEY": bad})
            self.assertEqual((key, why), ("", f"CCR_API_KEY {relay.UNSENDABLE}"))
        key, why = relay.key_from({"DEEPSEEK_API_KEY": "ds\nsecret"})
        self.assertEqual((key, why), ("", f"DEEPSEEK_API_KEY {relay.UNSENDABLE}"))
        self.assertIsNotNone(
            relay.refusal(
                relay.config(
                    {"DEEPSEEK_API_KEY": "ds\nsecret", "MODEL_RELAY_UPSTREAM": "http://g"}
                )
            )
        )
        with tempfile.TemporaryDirectory() as directory:
            pathlib.Path(directory, relay.CCR_CREDENTIAL).write_text(
                "ccr-sec\nret\n", encoding="utf-8"
            )
            self.assertEqual(
                relay.ccr_key_from({"CREDENTIALS_DIRECTORY": directory}),
                ("", f"the credential ccr.api-key {relay.UNSENDABLE}"),
            )
        ccr, server = self.ccr_relay({"CCR_API_KEY": "ccr-secret\nInjected: 1"})
        with self.relay_log() as log:
            status, payload = self.post("/v1/messages", {"model": "ark/x"}, server=server)
            self.logged(log, "-> ccr 503")
        self.assertEqual(status, 503)
        self.assertIn(b"printable ASCII", payload)
        self.assertNotIn(b"ccr-secret", payload)
        self.assertNotIn("ccr-secret", log.getvalue())
        self.assertEqual(ccr.requests, [])

    def test_an_upstream_error_quoting_the_key_reaches_no_client_and_no_log(self):
        ccr, server = self.ccr_relay()
        cases = (("ark/x", 401, CCR_KEY), ("model_api/y", 500, CCR_KEY),
                 ("deepseek-flash", 401, FAKE_KEY), ("deepseek-flash", 403, FAKE_KEY))
        with self.relay_log() as log:
            for model, code, key in cases:
                status, payload = self.post(
                    "/v1/messages",
                    {"model": model, "echo_auth": True, "echo_status": code},
                    server=server,
                )
                self.assertEqual(status, code, model)
                self.assertNotIn(key.encode(), payload, model)
                # JSON whose strings hold the key is replaced whole.
                error = json.loads(payload)["error"]
                self.assertEqual(error["type"], "upstream_error", model)
                self.assertIn(f"HTTP {code}", error["message"])
            self.logged(log, "-> deepseek 403")
        for key in (CCR_KEY, FAKE_KEY):
            self.assertNotIn(key, log.getvalue())
        # What the upstream got still was the key itself.
        self.assertEqual(ccr.requests[0]["headers"]["authorization"], f"Bearer {CCR_KEY}")

    def test_redact_replaces_every_key_in_text_and_bytes(self):
        settings = {"key": FAKE_KEY, "ccr_key": CCR_KEY}
        text = f"URLError(Invalid header value b'Bearer {CCR_KEY}') {FAKE_KEY}"
        self.assertEqual(
            relay.redact(text, settings),
            "URLError(Invalid header value b'Bearer [REDACTED]') [REDACTED]",
        )
        self.assertEqual(relay.redact(text.encode(), settings).count(b"[REDACTED]"), 2)
        self.assertEqual(relay.redact("plain", {"key": "", "ccr_key": ""}), "plain")

    def test_with_model_changes_only_the_top_level_model_byte_for_byte(self):
        raw = (
            b'{ "temperature" : 1e400, "top_p":0.1000000000000000000000000001,'
            b'"max_tokens":12345678901234567890123,"model" : "claude-opus-5-5",'
            b'"metadata":{"model":"inner"},"messages":[{"role":"user","content":"h\\u00e9 \xc3\xa9"}]}'
        )
        sent = relay.with_model(raw, "model_api/seed-x")
        self.assertEqual(sent, raw.replace(b'"claude-opus-5-5"', b'"model_api/seed-x"'))
        self.assertNotIn(b"Infinity", sent)
        # Duplicate top-level models are all replaced (JSON takes the last).
        twice = relay.with_model(b'{"model":"a","x":[1,2],"model":"b"}', "ark/z")
        self.assertEqual(twice, b'{"model":"ark/z","x":[1,2],"model":"ark/z"}')
        for bad in (b"[]", b'{"model":"a",}', b'{"model" "a"}'):
            with self.assertRaises(ValueError):
                relay.with_model(bad, "ark/z")

    def test_every_model_as_ccr_keeps_numbers_exact_on_the_wire(self):
        ccr, server = self.ccr_relay(every_model_as="model_api/seed-x")
        raw = b'{"model":"claude-x","temperature":1e400,"top_p":0.12345678901234567890123}'
        status, _ = self.post("/v1/messages", raw, server=server)
        self.assertEqual(status, 200)
        self.assertEqual(
            ccr.requests[0]["body"],
            b'{"model":"model_api/seed-x","temperature":1e400,"top_p":0.12345678901234567890123}',
        )

    def post_raw(self, body, server):
        """POST `body` (JSON) to /v1/messages: status, headers, payload."""
        connection = self.connect(server)
        connection.request(
            "POST", "/v1/messages", body=json.dumps(body).encode(),
            headers={"Content-Type": "application/json"},
        )
        response = connection.getresponse()
        payload = response.read()
        headers = {name.lower(): value for name, value in response.getheaders()}
        connection.close()
        return response.status, headers, payload

    def assert_no_key(self, payload, *keys):
        """No key in `payload`, raw or in any JSON string it decodes to."""
        for key in keys:
            self.assertNotIn(key.encode(), payload)
        try:
            decoded = json.dumps(json.loads(payload), ensure_ascii=False)
        except ValueError:
            decoded = ""
        for key in keys:
            self.assertNotIn(key, decoded)

    def test_an_error_hiding_the_key_is_replaced_whole_and_a_plain_one_redacted(self):
        _, server = self.ccr_relay()
        cases = (
            ("escaped", 401, "ark/x", CCR_KEY),
            ("gzip", 500, "ark/x", CCR_KEY),
            ("huge", 500, "ark/x", CCR_KEY),
            ("escaped", 401, "deepseek-flash", FAKE_KEY),
            ("gzip", 502, "deepseek-flash", FAKE_KEY),
        )
        with self.relay_log() as log:
            for how, code, model, key in cases:
                status, headers, payload = self.post_raw(
                    {
                        "model": model, "echo_auth": True, "echo_as": how,
                        "echo_status": code, "cap": relay.ERROR_BODY_CAP,
                    },
                    server,
                )
                self.assertEqual(status, code, how)
                self.assertNotIn("content-encoding", headers, how)
                self.assertEqual(headers["content-type"], "application/json", how)
                error = json.loads(payload)["error"]
                self.assertEqual(error["type"], "upstream_error", how)
                self.assertIn(f"HTTP {code}", error["message"], how)
                self.assertLess(len(payload), 300, how)
                self.assert_no_key(payload, key)
            # Plain text quoting the key: its bytes passed, the key redacted.
            status, headers, payload = self.post_raw(
                {"model": "ark/x", "echo_auth": True, "echo_as": "plain", "echo_status": 403},
                server,
            )
            self.logged(log, "-> ccr 403")
        self.assertEqual(status, 403)
        self.assertEqual(headers["content-type"], "text/plain")
        self.assertEqual(payload, b"bad key: Bearer [REDACTED] / ")
        for key in (CCR_KEY, FAKE_KEY):
            self.assertNotIn(key, log.getvalue())
            escaped = "".join(f"\\u{ord(c):04x}" for c in key)
            self.assertNotIn(escaped, log.getvalue())

    def test_encoded_error_only_when_a_key_is_held(self):
        settings = {"key": "", "ccr_key": ""}
        self.assertFalse(relay.encoded_error(b"\xff", {"Content-Encoding": "gzip"}, settings))
        settings = {"key": FAKE_KEY, "ccr_key": ""}
        for data, headers, hidden in (
            (b'{"a":"b"}', {}, False),
            (b'{"a":"b"}', {"Content-Encoding": "identity"}, False),
            (b'{"a":"b"}', {"Content-Encoding": "br"}, True),
            (b"\xff\xfe", {}, True),
            (b"x" * (relay.ERROR_BODY_CAP + 1), {}, True),
            (json.dumps({"m": FAKE_KEY}).encode(), {}, True),
            (json.dumps({FAKE_KEY: 1}).encode(), {}, True),
            (("{\"n\":" + "9" * 5000 + "}").encode(), {}, False),
            (f"text {FAKE_KEY}".encode(), {}, False),
        ):
            self.assertEqual(relay.encoded_error(data, headers, settings), hidden, data[:40])

    def test_a_seed_request_with_a_huge_integer_routes_to_ccr(self):
        ccr, server = self.ccr_relay()
        raw = ('{"model":"model_api/seed-x","max_tokens":1,"n":' + "7" * 5000 + "}").encode()
        status, payload = self.post("/v1/messages", raw, server=server)
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(payload)["from"], "ccr")
        self.assertEqual(ccr.requests[0]["body"], raw)
        self.assertEqual(self.gateway.requests, [])
        self.assertEqual(relay.routed_model(raw), "model_api/seed-x")
        # As every model, too: the rewrite reads no number.
        ccr, server = self.ccr_relay(every_model_as="ark/z")
        raw = ('{"model":"claude-x","n":' + "7" * 5000 + "}").encode()
        status, _ = self.post("/v1/messages", raw, server=server)
        self.assertEqual(status, 200)
        self.assertEqual(ccr.requests[0]["body"], raw.replace(b'"claude-x"', b'"ark/z"'))

    def test_a_body_that_is_no_json_is_refused_when_its_route_may_be_ccr(self):
        ccr, server = self.ccr_relay()
        for raw in (b"not json", b'{"model":"model_api/seed-x",', b'{"model":"claude-x"'):
            status, payload = self.post("/v1/messages", raw, server=server)
            self.assertEqual(status, 400, raw)
            self.assertIn(b"no route", payload)
        # Without CCR configured, one that names a CCR prefix is refused too.
        status, _ = self.post("/v1/messages", b'{"model":"ark/x",')
        self.assertEqual(status, 400)
        self.assertEqual(ccr.requests, [])
        self.assertEqual(self.gateway.requests, [])
        # Without CCR, one that names none still goes to the gateway, as before.
        status, _ = self.post("/v1/messages", b"not json")
        self.assertEqual(status, 200)
        self.assertEqual(len(self.gateway.requests), 1)

    def test_a_key_outside_printable_ascii_is_no_key_and_keeps_ccr_unready(self):
        for bad in ("sk-☃-test", "sk-café", "sk test", "sk- x"):
            self.assertEqual(
                relay.ccr_key_from({"CCR_API_KEY": bad}), ("", f"CCR_API_KEY {relay.UNSENDABLE}")
            )
            self.assertEqual(
                relay.key_from({"DEEPSEEK_API_KEY": bad})[1], f"DEEPSEEK_API_KEY {relay.UNSENDABLE}"
            )
            settings = relay.config(
                {
                    "DEEPSEEK_API_KEY": FAKE_KEY,
                    "MODEL_RELAY_UPSTREAM": "http://g",
                    "CCR_ANTHROPIC_URL": "http://ccr.invalid",
                    "CCR_API_KEY": bad,
                    "MODEL_RELAY_EVERY_MODEL_AS": "model_api/seed-x",
                }
            )
            self.assertFalse(relay.ccr_ready(settings))
            self.assertIsNotNone(relay.normalize_every_model_override(settings))
            self.assertEqual(settings["every_model_as"], "")
        self.assertEqual(relay.ccr_key_from({"CCR_API_KEY": "sk-~!AZaz09"}), ("sk-~!AZaz09", None))

if __name__ == "__main__":
    unittest.main(verbosity=2)
