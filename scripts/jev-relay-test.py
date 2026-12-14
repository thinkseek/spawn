#!/usr/bin/env python3
"""Self-test of scripts/jev-relay.py against a fake hosted API on loopback."""

import http.client
import importlib.util
import io
import json
import pathlib
import socket
import struct
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = pathlib.Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("jev_relay", HERE / "jev-relay.py")
relay = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(relay)

FAKE_KEY = "ts-test-key-0123456789"
BODY = json.dumps({"model": "jev", "question": "state?"}).encode()


class Upstream:
    def __init__(self, behave):
        self.seen, self.release = [], threading.Event()
        up = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self):
                n = int(self.headers.get("Content-Length") or 0)
                up.seen.append({"path": self.path, "headers": dict(self.headers), "body": self.rfile.read(n)})
                behave(self, up)

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, args=(0.05,), daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_port}"

    def close(self):
        self.release.set()
        self.server.shutdown()
        self.server.server_close()


def send_resp(h, status, data, ctype=None, clen=None):
    h.send_response(status)
    if ctype:
        h.send_header("Content-Type", ctype)
    h.send_header("Content-Length", str(len(data) if clen is None else clen))
    h.end_headers()
    if data:
        h.wfile.write(data)
        h.wfile.flush()


def answer_json(status, payload):
    return lambda h, _: send_resp(h, status, json.dumps(payload).encode(), "application/json")


def answer_raw(status, data):
    return lambda h, _: send_resp(h, status, data)


def stall(_h, up):
    up.release.wait(30)


def drip(h, up):
    send_resp(h, 200, b"", "application/json", 100)
    for _ in range(100):
        if up.release.wait(0.3):
            return
        try:
            h.wfile.write(b" "); h.wfile.flush()
        except OSError:
            return


def cut_502(h, _up):
    send_resp(h, 502, b'{"err', "application/json", 100)
    h.close_connection = True


class RelayTest(unittest.TestCase):
    def setUp(self):
        self.log = io.StringIO()
        for k, v in (("KEY", FAKE_KEY), ("TIMEOUT", 1.0)):
            self.addCleanup(setattr, relay, k, getattr(relay, k))
            setattr(relay, k, v)
        self.addCleanup(setattr, relay.sys, "stderr", relay.sys.stderr)
        relay.sys.stderr = self.log

    def start(self, behave):
        up = Upstream(behave); self.addCleanup(up.close)
        self.addCleanup(setattr, relay, "BASE", relay.BASE)
        relay.BASE = up.url
        srv = ThreadingHTTPServer(("127.0.0.1", 0), relay.Relay)
        srv.daemon_threads = True
        threading.Thread(target=srv.serve_forever, args=(0.05,), daemon=True).start()
        self.addCleanup(srv.server_close); self.addCleanup(srv.shutdown)
        return up, srv.server_port

    def post(self, port, timeout=10):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
        self.addCleanup(c.close)
        c.request("POST", relay.PATH, body=BODY, headers={"Content-Type": "application/json"})
        r = c.getresponse()
        return r.status, r.read()

    def test_passthrough_deadlines_and_faults(self):
        # 200 passthrough with Bearer key
        up, port = self.start(answer_json(200, {"answers": {}}))
        st, body = self.post(port)
        self.assertEqual((st, json.loads(body)), (200, {"answers": {}}))
        self.assertEqual((up.seen[0]["headers"].get("Authorization"), up.seen[0]["body"]), (f"Bearer {FAKE_KEY}", BODY))
        self.assertRegex(self.log.getvalue(), r"jev-relay: 200 \d+ms \d+B\n")

        # Stall & drip cut at 1s deadline
        for behave, exact in ((stall, None), (drip, "relay: the hosted API did not answer within 1 s")):
            _, port = self.start(behave)
            t0 = time.monotonic(); st, body = self.post(port); dt = time.monotonic() - t0
            reason = json.loads(body)["error"]
            self.assertEqual(st, 502); self.assertLess(dt, 3.0)
            if exact: self.assertEqual(reason, exact)
            else: self.assertTrue(reason.startswith("relay: "))
            self.assertIn(reason, self.log.getvalue())

        # Cut 502, empty 503, unreachable upstream, worker exception
        _, port = self.start(cut_502)
        t0 = time.monotonic(); st, body = self.post(port)
        self.assertEqual(st, 502); self.assertLess(time.monotonic() - t0, 0.9)
        self.assertIn("answered 502 and its body could not be read", json.loads(body)["error"])
        self.assertNotIn("Traceback", self.log.getvalue())

        _, port = self.start(answer_raw(503, b""))
        st, body = self.post(port)
        self.assertEqual((st, json.loads(body)["error"]), (503, "relay: the hosted API answered 503: (no body)"))

        _, port = self.start(stall)
        with socket.socket() as p: p.bind(("127.0.0.1", 0)); dead = p.getsockname()[1]
        relay.BASE = f"http://127.0.0.1:{dead}"
        st, body = self.post(port)
        self.assertEqual(st, 502); self.assertIn("refused", json.loads(body)["error"].lower())

        self.addCleanup(setattr, relay, "forward", relay.forward)
        relay.forward = lambda _b: (_ for _ in ()).throw(RuntimeError("boom"))
        st, pay, reason = relay.call(BODY)
        self.assertEqual((st, reason, json.loads(pay)["error"]), (502, "relay: RuntimeError: boom", "relay: RuntimeError: boom"))

    def test_redaction_redirects_and_client_hangup(self):
        # 502 error redacts Bearer + api_key, omits headers
        _, port = self.start(answer_json(502, {"error": "backend down", "d": f"Bearer {FAKE_KEY}", "q": f"api_key={FAKE_KEY}"}))
        st, body = self.post(port)
        reason = json.loads(body)["error"]; log = self.log.getvalue()
        self.assertEqual(st, 502); self.assertNotIn(FAKE_KEY, body.decode()); self.assertNotIn(FAKE_KEY, log)
        for frag in ("backend down", "Bearer [redacted]", "api_key=[key]"):
            self.assertIn(frag, reason); self.assertIn(frag, log)
        self.assertNotIn("Content-Type", log)

        # Keys with whitespace/quotes/slashes never echo back or log
        half = len(FAKE_KEY) // 2
        for key in (" " + FAKE_KEY, FAKE_KEY + " ", "  " + FAKE_KEY + " ", FAKE_KEY[:half] + "  " + FAKE_KEY[half:], FAKE_KEY[:half] + '"' + FAKE_KEY[half:], FAKE_KEY[:half] + "/" + FAKE_KEY[half:]):
            relay.KEY = key; words = " ".join(key.split())
            for raw in (key.encode(), b"echo:" + key.encode() + b":end", json.dumps({"d": key}).encode(), json.dumps({"d": key}).replace("/", "\\/").encode(), b"api_key=" + words.encode()):
                self.log.truncate(0); self.log.seek(0)
                _, port = self.start(answer_raw(502, raw))
                st, body = self.post(port); log = self.log.getvalue()
                self.assertEqual(st, 502); self.assertIn("[key]", log)
                for part in (FAKE_KEY[:half], FAKE_KEY[half:]):
                    self.assertNotIn(part, body.decode()); self.assertNotIn(part, log)
        relay.KEY = FAKE_KEY

        # Redirects (301/302/303/307/308) not followed
        elsewhere = Upstream(answer_json(200, {"answers": {}})); self.addCleanup(elsewhere.close)
        for code in (301, 302, 303, 307, 308):
            def redir(h, _u, c=code):
                h.send_response(c); h.send_header("Location", elsewhere.url + relay.PATH); h.send_header("Content-Length", "0"); h.end_headers()
            up, port = self.start(redir); st, body = self.post(port)
            self.assertEqual((st, json.loads(body)["error"], elsewhere.seen), (code, f"relay: the hosted API answered {code}: (no body)", []))
            self.assertEqual(up.seen[0]["headers"].get("Authorization"), f"Bearer {FAKE_KEY}")

        # Client hangup logs one line, no traceback
        _, port = self.start(stall)
        cli = socket.create_connection(("127.0.0.1", port))
        cli.sendall(f"POST {relay.PATH} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {len(BODY)}\r\n\r\n".encode() + BODY)
        time.sleep(0.3); cli.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0)); cli.close()
        end = time.monotonic() + 5
        while "hung up" not in self.log.getvalue() and time.monotonic() < end:
            time.sleep(0.05)
        self.assertIn("jev-relay: the client hung up before the 502", self.log.getvalue())
        self.assertNotIn("Traceback", self.log.getvalue())

    def test_credentials_and_timeout_validation(self):
        with tempfile.TemporaryDirectory() as d:
            cred = pathlib.Path(d, relay.CREDENTIAL)
            both = {"CREDENTIALS_DIRECTORY": d, "TYPESAFE_API_KEY": "ts-env-key"}
            for raw, want in ((FAKE_KEY, FAKE_KEY), (FAKE_KEY + "\n", FAKE_KEY), (" " + FAKE_KEY + " ", " " + FAKE_KEY + " ")):
                cred.write_text(raw); self.assertEqual(relay.key_from(both), (want, None))
            cred.write_text(""); self.assertEqual(relay.key_from(both), ("", "the credential typesafe.api-key is empty"))
            cred.unlink(); k, why = relay.key_from(both)
            self.assertEqual(k, ""); self.assertTrue(why.startswith("the credential typesafe.api-key cannot be read (")); self.assertNotIn("ts-env-key", why)
        self.assertEqual(relay.key_from({"TYPESAFE_API_KEY": "ts-env-key"}), ("ts-env-key", None))
        self.assertEqual(relay.key_from({}), ("", "TYPESAFE_API_KEY is not set, and there is no credential typesafe.api-key"))
        self.assertEqual(relay.exit_status({"CREDENTIALS_DIRECTORY": "/x"}), relay.CREDENTIAL_EXIT)
        self.assertNotIn(relay.CREDENTIAL_EXIT, (0, 1, 243))
        self.assertEqual(relay.exit_status({"TYPESAFE_API_KEY": "ts-env-key"}), 1)
        for s, v in (("1", 1.0), ("12", 12.0), ("300", 300.0)):
            self.assertEqual(relay.timeout_from(s), v)
        for bad in ("0", "301", "-5", "soon", "", None):
            self.assertIsNone(relay.timeout_from(bad))


if __name__ == "__main__":
    unittest.main()
