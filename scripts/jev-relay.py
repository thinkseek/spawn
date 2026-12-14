#!/usr/bin/env python3
"""Local loopback relay from Spawn's plain-HTTP Jev client to hosted TypeSafe API.

Forwards POST /v1/systemone over HTTPS with Bearer auth from LoadCredential
(typesafe.api-key) or TYPESAFE_API_KEY, never follows redirects, enforces a
whole-call TIMEOUT, and redacts keys/bearer tokens from error payloads and logs.
"""

import json
import os
import re
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CREDENTIAL = "typesafe.api-key"
CREDENTIAL_EXIT = 78  # EX_CONFIG
PATH = "/v1/systemone"
DEFAULT_TIMEOUT_SECS = 12
ERROR_CHARS = 300
MAX_BODY = 256 * 1024


def key_from(environ):
    directory = environ.get("CREDENTIALS_DIRECTORY", "")
    if directory:
        try:
            with open(os.path.join(directory, CREDENTIAL), "rb") as fh:
                key = fh.read().decode("utf-8")
            key = key[:-1] if key.endswith("\n") else key
        except OSError as error:
            return "", f"the credential {CREDENTIAL} cannot be read ({error.strerror})"
        except UnicodeDecodeError:
            return "", f"the credential {CREDENTIAL} is not UTF-8 text"
        if not key:
            return "", f"the credential {CREDENTIAL} is empty"
        return key, None
    key = environ.get("TYPESAFE_API_KEY", "")
    if not key:
        return "", f"TYPESAFE_API_KEY is not set, and there is no credential {CREDENTIAL}"
    return key, None


def exit_status(environ):
    return CREDENTIAL_EXIT if environ.get("CREDENTIALS_DIRECTORY", "") else 1


def timeout_from(text):
    try:
        value = float(text)
    except (TypeError, ValueError):
        return None
    return value if 1 <= value <= 300 else None


KEY, KEY_MISSING = key_from(os.environ)
BASE = os.environ.get("TYPESAFE_BASE_URL", "https://api.typesafe.ai").rstrip("/")
HOST, _, PORT = os.environ.get("JEV_RELAY_ADDRESS", "127.0.0.1:8790").rpartition(":")
HOST = HOST or "127.0.0.1"
TIMEOUT = timeout_from(os.environ.get("JEV_RELAY_TIMEOUT_SECS", str(DEFAULT_TIMEOUT_SECS)))


def error_text(payload):
    if isinstance(payload, bytes):
        payload = payload.decode("utf-8", "replace")
    text = str(payload)
    if KEY:
        escaped = json.dumps(KEY)[1:-1]
        for form in (KEY, escaped, escaped.replace("/", "\\/")):
            text = text.replace(form, "[key]")
    text = " ".join(text.split())
    words = " ".join(KEY.split())
    if words:
        text = text.replace(words, "[key]")
    return re.sub(r"(?i)bearer\s+\S+", "Bearer [redacted]", text)[:ERROR_CHARS]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def _err_resp(status, reason):
    return status, json.dumps({"error": reason}).encode(), reason


def forward(body):
    request = urllib.request.Request(BASE + PATH, data=body, method="POST", headers={"Content-Type": "application/json"})
    request.add_unredirected_header("Authorization", f"Bearer {KEY}")
    try:
        with OPENER.open(request, timeout=TIMEOUT) as response:
            return response.status, response.read(), None
    except urllib.error.HTTPError as error:
        try:
            text = error_text(error.read())
            return _err_resp(error.code, f"relay: the hosted API answered {error.code}: {text or '(no body)'}")
        except Exception as cut:
            return _err_resp(
                error.code,
                f"relay: the hosted API answered {error.code} and its body could not be read "
                f"({error_text(cut) or type(cut).__name__})",
            )
    except Exception as error:
        return _err_resp(502, f"relay: {error_text(error) or type(error).__name__}")


def forward_caught(body):
    try:
        return forward(body)
    except Exception as error:
        return _err_resp(502, f"relay: {type(error).__name__}: {error_text(error)}")


def call(body):
    result = []
    worker = threading.Thread(target=lambda: result.append(forward_caught(body)), daemon=True)
    worker.start()
    worker.join(TIMEOUT)
    if result:
        return result[0]
    return _err_resp(502, f"relay: the hosted API did not answer within {TIMEOUT:g} s")


class Relay(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def _reply(self, status, body, content_type="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/healthz":
            self._reply(200, b'{"ok":true}')
        else:
            self._reply(404, b'{"error":"not found"}')

    def do_POST(self):
        if self.path != PATH:
            self._reply(404, b'{"error":"only POST /v1/systemone is relayed"}')
            return
        try:
            length = int(self.headers.get("Content-Length", ""))
        except ValueError:
            self._reply(400, b'{"error":"Content-Length is required"}')
            return
        if length <= 0 or length > MAX_BODY:
            self._reply(413, b'{"error":"body is empty or too large"}')
            return
        body = self.rfile.read(length)
        if len(body) != length:
            self._reply(400, b'{"error":"body is shorter than Content-Length"}')
            return
        started = time.monotonic()
        status, payload, reason = call(body)
        elapsed = (time.monotonic() - started) * 1000
        line = f"jev-relay: {status} {elapsed:.0f}ms {len(body)}B"
        if status >= 400:
            line += f": {reason or error_text(payload) or '(no body)'}"
        sys.stderr.write(line + "\n")
        try:
            self._reply(status, payload)
        except (BrokenPipeError, ConnectionResetError):
            sys.stderr.write(f"jev-relay: the client hung up before the {status} after {elapsed:.0f}ms\n")

    def log_message(self, *_args):
        pass


def not_dumpable():
    try:
        import ctypes
        ctypes.CDLL(None, use_errno=True).prctl(4, 0, 0, 0, 0)  # PR_SET_DUMPABLE
    except (OSError, AttributeError, ImportError):
        return


def main():
    not_dumpable()
    if not KEY:
        sys.stderr.write(f"jev-relay: {KEY_MISSING}\n")
        sys.exit(exit_status(os.environ))
    if TIMEOUT is None:
        sys.exit("jev-relay: JEV_RELAY_TIMEOUT_SECS must be a number of seconds from 1 to 300")
    if HOST not in ("127.0.0.1", "::1", "[::1]", "localhost"):
        sys.exit(f"jev-relay: refusing to listen on {HOST}; use 127.0.0.1")
    server = ThreadingHTTPServer((HOST, int(PORT)), Relay)
    sys.stderr.write(f"jev-relay: http://{HOST}:{server.server_address[1]}{PATH} -> {BASE}{PATH} (timeout {TIMEOUT:g} s)\n")
    sys.stderr.flush()
    server.serve_forever()


if __name__ == "__main__":
    main()
