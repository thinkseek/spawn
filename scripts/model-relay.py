#!/usr/bin/env python3
"""Local loopback relay between Spawn's Claude Code engines and model APIs.

Routes `deepseek-*` (and all models when MODEL_RELAY_EVERY_MODEL_AS=deepseek-*) to
DeepSeek's Anthropic endpoint with allow-listed headers + LoadCredential/env key,
and forwards all other `/v1/*` requests to MODEL_RELAY_UPSTREAM with client auth.
DeepSeek streams are buffered until the first non-comment SSE event and retried within
STREAM_BUDGET; redirects are never followed.
"""

import json
import os
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HOP = {
    "connection", "keep-alive", "proxy-authenticate", "proxy-authorization",
    "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade",
    "host", "content-length", "accept-encoding",
}
DEEPSEEK_HEADERS = {"content-type", "accept", "anthropic-version", "anthropic-beta", "user-agent"}
TIMEOUT = 600
CHUNK = 64 * 1024
STREAM_ATTEMPTS = 5
STREAM_BACKOFF = (2, 4, 8, 16)
STREAM_TAIL = CHUNK + 64
SERVER_ERRORS = {429, 500, 502, 503, 504, 529}
FAILOVER_ERRORS = {402, 429, 500, 502, 503, 504, 529}


def is_failover_status(status, has_model):
    return status in FAILOVER_ERRORS or (status == 404 and has_model)
DEEPSEEK_SILENCE = 60
STREAM_BUDGET = 120
CREDENTIAL = "deepseek.api-key"
CREDENTIAL_EXIT = 78  # EX_CONFIG
EMPTY_THINKING = {"type": "thinking", "thinking": "", "signature": ""}
EVERY_MODEL_AS_SHOWN = 80


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args, **_kwargs):
        return None


def opener():
    return urllib.request.build_opener(NoRedirect)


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
    key = environ.get("DEEPSEEK_API_KEY", "")
    if not key:
        return "", f"DEEPSEEK_API_KEY is not set, and there is no credential {CREDENTIAL}"
    return key, None


def exit_status(environ):
    return CREDENTIAL_EXIT if environ.get("CREDENTIALS_DIRECTORY", "") else 1


def settings_upstream():
    home = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.expanduser("~/.claude")
    try:
        with open(os.path.join(home, "settings.json"), encoding="utf-8") as fh:
            return json.load(fh).get("env", {}).get("ANTHROPIC_BASE_URL", "")
    except (OSError, ValueError, AttributeError):
        return ""


def config(environ):
    host, _, port = environ.get("MODEL_RELAY_ADDRESS", "127.0.0.1:8791").rpartition(":")
    key, key_missing = key_from(environ)
    return {
        "key": key,
        "key_missing": key_missing,
        "deepseek": environ.get("DEEPSEEK_ANTHROPIC_URL", "https://api.deepseek.com/anthropic").rstrip("/"),
        "upstream": (environ.get("MODEL_RELAY_UPSTREAM") or settings_upstream()).rstrip("/"),
        "host": host or "127.0.0.1",
        "port": int(port),
        "max_body": int(environ.get("MODEL_RELAY_MAX_BODY", str(32 * 1024 * 1024))),
        "client_timeout": float(environ.get("MODEL_RELAY_CLIENT_TIMEOUT", "60")),
        "every_model_as": environ.get("MODEL_RELAY_EVERY_MODEL_AS", ""),
        "fallback_upstream": environ.get("MODEL_RELAY_FALLBACK_UPSTREAM", "").rstrip("/"),
        "fallback_model": environ.get("MODEL_RELAY_FALLBACK_MODEL", "").strip(),
    }


def routed_model(body):
    try:
        model = json.loads(body).get("model", "")
    except (ValueError, AttributeError, UnicodeDecodeError):
        return ""
    return model if isinstance(model, str) else ""


def as_model(body, model):
    request = json.loads(body)
    request["model"] = model
    for message in request.get("messages") or []:
        if not isinstance(message, dict) or message.get("role") != "assistant":
            continue
        content = message.get("content")
        if isinstance(content, str):
            content = [{"type": "text", "text": content}] if content else []
        if not isinstance(content, list):
            continue
        content = [
            dict(EMPTY_THINKING) if isinstance(b, dict) and b.get("type") == "redacted_thinking" else b
            for b in content
        ]
        if not any(isinstance(b, dict) and b.get("type") == "thinking" for b in content):
            content.insert(0, dict(EMPTY_THINKING))
        message["content"] = content
    return json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode()


def replace_model(body, model):
    if not body or not model:
        return body
    try:
        request = json.loads(body)
    except (ValueError, UnicodeDecodeError):
        return body
    if not isinstance(request, dict):
        return body
    request["model"] = model
    return json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode()


def wants_stream(body):
    try:
        return json.loads(body).get("stream") is True
    except (ValueError, AttributeError, UnicodeDecodeError):
        return False


def error_body(message, kind="api_error"):
    return json.dumps({"type": "error", "error": {"type": kind, "message": f"model relay: {message}"}}).encode()


class ClientGone(Exception):
    """Write to client failed or timed out."""


def sse_lines(data):
    return [line.rstrip(b"\r") for line in data.split(b"\n")[:-1]]


def has_event(data):
    return any(line and not line.startswith(b":") for line in sse_lines(data))


def read_timeout(response, seconds):
    sock = getattr(getattr(getattr(response, "fp", None), "raw", None), "_sock", None)
    if sock is not None:
        sock.settimeout(max(seconds, 0.001))


def ends_whole(tail):
    return any(line.startswith(b"event:") and line[6:].strip() == b"message_stop" for line in sse_lines(tail))


def handler(settings):
    class Relay(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        timeout = settings["client_timeout"]

        def _send(self, data=b"", headers=False):
            try:
                if headers:
                    self.end_headers()
                if data:
                    self.wfile.write(data)
                self.wfile.flush()
            except OSError as error:
                raise ClientGone(repr(error)) from error

        def _reply(self, status, body, close=False):
            self._status, self._sent = status, len(body)
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            if close:
                self.send_header("Connection", "close")
                self.close_connection = True
            self._send(body, headers=True)

        def _start_upstream_response(self, status, response_headers, length=None):
            self._started = True
            self._status = status
            self.send_response(status)
            for name, value in response_headers.items():
                if name.lower() not in HOP:
                    self.send_header(name, value)
            if length is not None:
                self.send_header("Content-Length", length)
            else:
                self.send_header("Transfer-Encoding", "chunked")
            self._send(headers=True)

        def _relay(self):
            started = self._arrived = time.monotonic()
            self._started, self._status, self._sent = False, 502, 0
            if self.path == "/healthz" and self.command == "GET":
                self._reply(200, b'{"ok":true}')
                return
            if not self.path.startswith("/v1/"):
                self._reply(404, error_body("only /v1/ is relayed"), close=True)
                return
            if "chunked" in self.headers.get("Transfer-Encoding", "").lower():
                self._reply(411, error_body("send a Content-Length"), close=True)
                return
            try:
                length = int(self.headers.get("Content-Length") or 0)
            except ValueError:
                self._reply(400, error_body("Content-Length is not a number"), close=True)
                return
            if length < 0 or length > settings["max_body"]:
                self._reply(413, error_body(f"body over {settings['max_body']} bytes"), close=True)
                return
            body = self.rfile.read(length) if length else b""
            if len(body) != length:
                self._reply(400, error_body("body is shorter than Content-Length"), close=True)
                return

            orig_body = body
            model = routed_model(body) if body else ""
            sent_as = model
            if model and not model.startswith("deepseek-") and settings["every_model_as"]:
                sent_as = settings["every_model_as"]
                body = as_model(body, sent_as)
            orig_headers = {k: v for k, v in self.headers.items() if k.lower() not in HOP}
            if sent_as.startswith("deepseek-"):
                route, base = "deepseek", settings["deepseek"]
                headers = {k: v for k, v in orig_headers.items() if k.lower() in DEEPSEEK_HEADERS}
                headers["x-api-key"] = settings["key"]
            else:
                route, base = "upstream", settings["upstream"]
                headers = orig_headers
            request = urllib.request.Request(
                base + self.path,
                data=body if self.command not in ("GET", "HEAD") else None,
                method=self.command,
                headers=headers,
            )

            fb_base = settings.get("fallback_upstream") or settings["upstream"]
            fb_model = settings.get("fallback_model") or ""
            can_failover = bool(
                (settings.get("fallback_upstream") or fb_model)
                and fb_base
                and (fb_base != base or (fb_model and fb_model != sent_as))
            )

            def open_fallback(reason):
                nonlocal route, sent_as, body
                self._failures.append(reason)
                self._attempts += 1
                target_model = fb_model or sent_as
                fb_body = replace_model(orig_body, target_model) if fb_model else orig_body
                if target_model.startswith("deepseek-"):
                    fb_url = settings["deepseek"] + self.path
                    fb_headers = {k: v for k, v in orig_headers.items() if k.lower() in DEEPSEEK_HEADERS}
                    fb_headers["x-api-key"] = settings["key"]
                else:
                    fb_url = fb_base + self.path
                    fb_headers = dict(orig_headers)
                fb_req = urllib.request.Request(
                    fb_url,
                    data=fb_body if self.command not in ("GET", "HEAD") else None,
                    method=self.command,
                    headers=fb_headers,
                )
                route, sent_as, body = "fallback", target_model, fb_body
                try:
                    resp = opener().open(fb_req, timeout=TIMEOUT)
                except urllib.error.HTTPError as err:
                    resp = err
                fb_status = resp.status if hasattr(resp, "status") else resp.code
                self._pass(resp, fb_status)

            self._error_head, cut, self._attempts, self._failures = b"", "", 1, []
            try:
                if route == "deepseek" and wants_stream(body):
                    cut = self._pass_deepseek_stream(request, allow_failover=can_failover)
                    if cut == "__failover__" and not self._started:
                        cut = ""
                        open_fallback(f"deepseek {self._failures[-1] if self._failures else 'failed'}")
                else:
                    try:
                        response = opener().open(request, timeout=TIMEOUT)
                    except urllib.error.HTTPError as error:
                        response = error
                    except Exception as error:
                        if can_failover and not self._started:
                            open_fallback(f"{route} {type(error).__name__}")
                            response = None
                        else:
                            raise
                    if response is not None:
                        status = response.status if hasattr(response, "status") else response.code
                        if can_failover and not self._started and is_failover_status(status, bool(sent_as)):
                            try:
                                self._error_head = response.read(300)
                            except OSError as read_err:
                                self._error_head = repr(read_err).encode()[:300]
                            response.close()
                            open_fallback(f"{route} {status}")
                        else:
                            self._pass(response, status)
            except ClientGone as error:
                self.close_connection = True
                cut = f"client gone: {error}"
            except Exception as error:
                if not self._started:
                    try:
                        self._reply(502, error_body(f"{route}: {error}"), close=True)
                    except ClientGone as gone:
                        cut = f"client gone: {gone}"
                else:
                    self.close_connection = True
                    cut = f"{route} cut: {error!r}"
            elapsed = (time.monotonic() - started) * 1000
            err_part = f" {self._error_head.decode('utf-8', 'replace')!r}" if self._error_head else ""
            att_part = f" after {self._attempts} attempts ({'; '.join(self._failures)})" if self._attempts > 1 else ""
            cut_part = f" CUT {cut}" if cut else ""
            sys.stderr.write(
                f"model-relay: {self.command} {self.path.split('?')[0]} "
                f"{model or '-'}{'' if sent_as == model else ' as ' + sent_as} "
                f"-> {route} {self._status} {elapsed:.0f}ms "
                f"{len(body)}B in {self._sent}B out{err_part}{att_part}{cut_part}\n"
            )

        def _pass(self, response, status):
            with response:
                length = response.headers.get("Content-Length")
                self._start_upstream_response(status, response.headers, length)
                while True:
                    chunk = response.read1(CHUNK)
                    if not chunk:
                        break
                    if status >= 400 and len(self._error_head) < 300:
                        self._error_head += chunk[: 300 - len(self._error_head)]
                    self._sent += len(chunk)
                    if length is None:
                        self._chunk(chunk)
                    else:
                        self._send(chunk)
                if length is None:
                    self._send(b"0\r\n\r\n")
                elif self._sent != int(length):
                    self.close_connection = True

        def _chunk(self, data):
            self._send(f"{len(data):x}\r\n".encode() + data + b"\r\n")

        def _open(self, request, seconds):
            got, lock, done = {}, threading.Lock(), threading.Event()

            def run():
                try:
                    response = opener().open(request, timeout=max(seconds, 0.001))
                except urllib.error.HTTPError as error:
                    response = error
                except Exception as error:
                    got["why"] = repr(error)[:120]
                    done.set()
                    return
                with lock:
                    if got.get("given up"):
                        response.close()
                        return
                    got["response"] = response
                done.set()

            threading.Thread(target=run, daemon=True).start()
            done.wait(seconds)
            with lock:
                if "response" not in got:
                    got["given up"] = True
                    return None, None, got.get("why") or f"no headers in {seconds:.1f}s"
            response = got["response"]
            return response, (response.status if hasattr(response, "status") else response.code), ""

        def _first_event(self, response, deadline):
            began, data = time.monotonic(), b""
            try:
                while not has_event(data):
                    left = deadline - time.monotonic()
                    if left <= 0:
                        why = f"no event in {time.monotonic() - began:.0f}s"
                        break
                    read_timeout(response, left)
                    chunk = response.read1(CHUNK)
                    if not chunk:
                        why = "ended before an event"
                        break
                    data += chunk
                else:
                    read_timeout(response, DEEPSEEK_SILENCE)
                    return data, ""
            except TimeoutError:
                why = f"no event in {time.monotonic() - began:.0f}s"
            except Exception as error:
                why = f"cut before an event: {error!r}"[:120]
            response.close()
            return None, why

        def _pass_deepseek_stream(self, request, allow_failover=False):
            end = self._arrived + STREAM_BUDGET
            self._attempts = 0
            while True:
                self._attempts += 1
                response, status, why = self._open(request, min(DEEPSEEK_SILENCE, end - time.monotonic()))
                if response is not None and status == 200:
                    start, why = self._first_event(response, min(time.monotonic() + DEEPSEEK_SILENCE, end))
                    if start is not None:
                        return self._pass_live(response, start)
                elif response is not None and status not in SERVER_ERRORS:
                    if allow_failover and is_failover_status(status, True):
                        try:
                            self._error_head = response.read(300)
                        except OSError as read_err:
                            self._error_head = repr(read_err).encode()[:300]
                        response.close()
                        self._failures.append(str(status))
                        return "__failover__"
                    self._pass(response, status)
                    return ""
                elif response is not None:
                    response.close()
                    why = str(status)
                self._failures.append(why)
                backoff = STREAM_BACKOFF[min(self._attempts, len(STREAM_BACKOFF)) - 1]
                if self._attempts >= STREAM_ATTEMPTS or time.monotonic() + backoff >= end:
                    if allow_failover:
                        return "__failover__"
                    self._reply(529, error_body(f"DeepSeek failed {self._attempts} times; try again", "overloaded_error"))
                    return ""
                time.sleep(backoff)

        def _pass_live(self, response, start):
            with response:
                self._start_upstream_response(200, response.headers, length=None)
                chunk, tail, cut = start, b"", ""
                while chunk:
                    self._chunk(chunk)
                    self._sent += len(chunk)
                    tail = (tail + chunk)[-STREAM_TAIL:]
                    try:
                        chunk = response.read1(CHUNK)
                    except Exception as error:
                        chunk, cut = b"", f"deepseek cut: {error!r}"
                if not ends_whole(tail):
                    cut = cut or "deepseek ended the stream without message_stop"
                    event = b"event: error\ndata: " + error_body("DeepSeek cut the stream partway; try again", "overloaded_error")
                    self._chunk(event + b"\n\n")
                self._send(b"0\r\n\r\n")
                return cut

        do_POST = do_GET = do_PUT = do_PATCH = do_DELETE = _relay

        def log_message(self, *_args):
            pass

    return Relay


def serve(settings):
    server = ThreadingHTTPServer((settings["host"], settings["port"]), handler(settings))
    server.daemon_threads = True
    return server


def refusal(settings):
    if not settings["key"]:
        return settings.get("key_missing") or "DEEPSEEK_API_KEY is not set"
    if not settings["upstream"]:
        return "no upstream; set MODEL_RELAY_UPSTREAM"
    if settings["host"] not in ("127.0.0.1", "::1", "[::1]", "localhost"):
        return f"refusing to listen on {settings['host']}; use 127.0.0.1"
    return None


def normalize_every_model_override(settings):
    value = settings["every_model_as"]
    if not value or value.startswith("deepseek-"):
        return None
    settings["every_model_as"] = ""
    shown = "".join(c if c.isprintable() else "?" for c in value)
    if len(shown) > EVERY_MODEL_AS_SHOWN:
        shown = shown[: EVERY_MODEL_AS_SHOWN - 3] + "..."
    return (
        f"model-relay: MODEL_RELAY_EVERY_MODEL_AS names {shown!r}, not a "
        "deepseek-* model; ignored, every model keeps its normal route"
    )


def not_dumpable():
    try:
        import ctypes
        ctypes.CDLL(None, use_errno=True).prctl(4, 0, 0, 0, 0)  # PR_SET_DUMPABLE
    except (OSError, AttributeError, ImportError):
        return


def main():
    not_dumpable()
    settings = config(os.environ)
    problem = refusal(settings)
    if problem:
        sys.stderr.write(f"model-relay: {problem}\n")
        sys.exit(exit_status(os.environ) if not settings["key"] else 1)
    warning = normalize_every_model_override(settings)
    if warning:
        sys.stderr.write(warning + "\n")
    server = serve(settings)
    upstream = urllib.parse.urlsplit(settings["upstream"]).hostname
    deepseek = urllib.parse.urlsplit(settings["deepseek"]).hostname
    others = f"others to {deepseek} as {settings['every_model_as']}" if settings["every_model_as"] else f"others to {upstream}"
    sys.stderr.write(
        f"model-relay: http://{settings['host']}:{server.server_port}/v1/ -> "
        f"deepseek-* to {deepseek}, {others}\n"
    )
    sys.stderr.flush()
    server.serve_forever()


if __name__ == "__main__":
    main()
