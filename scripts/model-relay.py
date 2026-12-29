#!/usr/bin/env python3
"""Local loopback relay between Spawn's Claude Code engines and model APIs.

Routes `deepseek-*` (and all models when MODEL_RELAY_EVERY_MODEL_AS=deepseek-*) to
DeepSeek's Anthropic endpoint with allow-listed headers + LoadCredential/env key,
and forwards all other `/v1/*` requests to MODEL_RELAY_UPSTREAM with client auth.
DeepSeek streams are buffered until the first non-comment SSE event and retried within
STREAM_BUDGET; redirects are never followed.
"""

import http.client
import json
import os
import ssl
import sys
import threading
import time
import urllib.parse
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
CB_TRIP_STATUSES = {429, 502, 529}
CB_FAILURE_THRESHOLD = 2
CB_COOLDOWN_SECS = 60.0
POOL_MAX_IDLE = 16
POOL_IDLE_TTL = 60.0


def is_failover_status(status, has_model):
    return status in FAILOVER_ERRORS or (status == 404 and has_model)


POLICY_BLOCKED_PEEK_LIMIT = 8192


def is_policy_blocked_400(body):
    try:
        parsed = json.loads(body)
    except (ValueError, UnicodeDecodeError):
        return False
    if not isinstance(parsed, dict):
        return False
    err = parsed.get("error")
    if not isinstance(err, dict):
        return False
    if err.get("type") == "policy_blocked":
        return True
    msg = err.get("message")
    if isinstance(msg, str):
        low = msg.lower()
        return "prompt screening" in low or "policy_blocked" in low
    return False
DEEPSEEK_SILENCE = 60
STREAM_BUDGET = 120
CREDENTIAL = "deepseek.api-key"
CREDENTIAL_EXIT = 78  # EX_CONFIG
EMPTY_THINKING = {"type": "thinking", "thinking": "", "signature": ""}
EVERY_MODEL_AS_SHOWN = 80


def parse_target(url):
    parts = urllib.parse.urlsplit(url)
    scheme = parts.scheme.lower()
    if scheme not in ("http", "https"):
        raise ValueError(f"unsupported upstream scheme: {scheme!r}")
    host = parts.hostname or ""
    port = parts.port or (443 if scheme == "https" else 80)
    target = (parts.path or "/") + (f"?{parts.query}" if parts.query else "")
    return (scheme, host, port), target


class PooledResponse:
    def __init__(self, pool, key, conn, response, method):
        self._pool, self._key, self._conn = pool, key, conn
        self.response, self._method = response, method
        self.status, self.headers = response.status, response.headers
        self._closed = self._broken = False
        self._complete = (
            method == "HEAD" or response.status in (204, 304)
            or (not response.chunked and response.length == 0)
        )

    def set_timeout(self, seconds):
        if self._conn.sock is not None:
            self._conn.sock.settimeout(max(seconds, 0.001))

    def _finish_check(self):
        r = self.response
        if (r.chunked and r.isclosed()) or (not r.chunked and r.length in (None, 0)):
            self._complete = True
        else:
            self._broken = True

    def read1(self, n=-1):
        try:
            chunk = self.response.read1(n)
        except BaseException:
            self._broken = True
            raise
        if not chunk:
            self._finish_check()
        return chunk

    def read(self, n=-1):
        try:
            data = self.response.read(n)
        except BaseException:
            self._broken = True
            raise
        if n is None or n < 0:
            self._finish_check()
        elif self.response.isclosed() and (self.response.chunked or self.response.length == 0):
            self._complete = True
        return data

    def mark_broken(self):
        self._broken = True

    def close(self):
        if self._closed:
            return
        self._closed = True
        reusable = False
        try:
            r = self.response
            if self._complete and not self._broken and not r.will_close:
                if not r.isclosed() and (self._method == "HEAD" or r.status in (204, 304) or r.length == 0):
                    r.read()
                reusable = r.isclosed() and self._conn.sock is not None
        except (OSError, http.client.HTTPException):
            reusable = False
        if reusable:
            self._pool.release(self._key, self._conn)
            return
        try:
            self.response.close()
        finally:
            self._conn.close()

    def __enter__(self):
        return self

    def __exit__(self, exc_type, _exc, _tb):
        if exc_type is not None:
            self._broken = True
        self.close()


class ConnectionPool:
    def __init__(self, max_idle=POOL_MAX_IDLE, idle_ttl=POOL_IDLE_TTL, ssl_context=None):
        self.max_idle, self.idle_ttl = max_idle, idle_ttl
        self._ssl = ssl_context or ssl.create_default_context()
        self._lock, self._idle = threading.Lock(), {}

    def _make(self, key, timeout):
        scheme, host, port = key
        if scheme == "https":
            return http.client.HTTPSConnection(host, port, timeout=timeout, context=self._ssl)
        return http.client.HTTPConnection(host, port, timeout=timeout)

    def _acquire(self, key, timeout):
        now, stale, conn = time.monotonic(), [], None
        with self._lock:
            bucket = self._idle.get(key)
            while bucket:
                cand, ts = bucket.pop()
                if now - ts <= self.idle_ttl and cand.sock is not None:
                    conn = cand
                    break
                stale.append(cand)
            if bucket is not None and not bucket:
                del self._idle[key]
        for old in stale:
            old.close()
        if conn is not None:
            conn.timeout = timeout
            try:
                conn.sock.settimeout(timeout)
                return conn, True
            except OSError:
                conn.close()
        return self._make(key, timeout), False

    def release(self, key, conn):
        if conn.sock is None:
            conn.close()
            return
        now, evicted = time.monotonic(), []
        with self._lock:
            kept = []
            for cand, ts in self._idle.get(key, ()):
                if now - ts <= self.idle_ttl and cand.sock is not None:
                    kept.append((cand, ts))
                else:
                    evicted.append(cand)
            kept.append((conn, now))
            while len(kept) > self.max_idle:
                evicted.append(kept.pop(0)[0])
            self._idle[key] = kept
        for old in evicted:
            old.close()

    def close_all(self):
        with self._lock:
            conns = [c for bucket in self._idle.values() for c, _ in bucket]
            self._idle.clear()
        for conn in conns:
            conn.close()

    def request(self, method, url, body=None, headers=None, timeout=TIMEOUT):
        key, target = parse_target(url)
        timeout = max(timeout, 0.001)
        req_headers = dict(headers or {})
        if body is not None and not any(k.lower() == "content-length" for k in req_headers):
            req_headers["Content-Length"] = str(len(body))
        for attempt in (0, 1):
            conn, reused = self._acquire(key, timeout)
            try:
                conn.request(method, target, body=body, headers=req_headers)
                return PooledResponse(self, key, conn, conn.getresponse(), method)
            except (
                http.client.RemoteDisconnected,
                BrokenPipeError,
                ConnectionResetError,
                ConnectionAbortedError,
                ssl.SSLEOFError,
            ):
                conn.close()
                if reused and attempt == 0:
                    continue
                raise
            except BaseException:
                conn.close()
                raise


class CircuitBreaker:
    def __init__(self, threshold=CB_FAILURE_THRESHOLD, cooldown=CB_COOLDOWN_SECS, clock=time.monotonic):
        self.threshold, self.cooldown, self._clock = threshold, cooldown, clock
        self._lock, self._entries = threading.Lock(), {}

    def allow(self, key):
        now = self._clock()
        with self._lock:
            state, failures, opened_at = self._entries.get(key, ("closed", 0, 0.0))
            if state == "closed":
                return True, False
            if state == "open" and now - opened_at >= self.cooldown:
                self._entries[key] = ("half_open", failures, opened_at)
                return True, True
            return False, False

    def record_success(self, key):
        with self._lock:
            self._entries[key] = ("closed", 0, 0.0)

    def record_failure(self, key, is_probe=False):
        now = self._clock()
        with self._lock:
            state, failures, opened_at = self._entries.get(key, ("closed", 0, 0.0))
            if is_probe or state == "half_open":
                self._entries[key] = ("open", self.threshold, now)
                return True
            if state == "closed":
                failures += 1
                if failures >= self.threshold:
                    self._entries[key] = ("open", failures, now)
                    return True
                self._entries[key] = ("closed", failures, opened_at)
                return False
            return True

    def release_probe(self, key):
        now = self._clock()
        with self._lock:
            state, _, _ = self._entries.get(key, ("closed", 0, 0.0))
            if state == "half_open":
                self._entries[key] = ("open", self.threshold, now)

    def state(self, key):
        with self._lock:
            return self._entries.get(key, ("closed", 0, 0.0))[0]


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


def parse_request_json(body):
    if not body:
        return None
    try:
        parsed = json.loads(body)
    except (ValueError, UnicodeDecodeError):
        return None
    return parsed if isinstance(parsed, dict) else None


def as_model_parsed(parsed, model):
    request = dict(parsed)
    request["model"] = model
    messages = parsed.get("messages")
    if isinstance(messages, list):
        mended = []
        for message in messages:
            if not isinstance(message, dict) or message.get("role") != "assistant":
                mended.append(message)
                continue
            content = message.get("content")
            if isinstance(content, str):
                content = [{"type": "text", "text": content}] if content else []
            if not isinstance(content, list):
                mended.append(message)
                continue
            content = [
                dict(EMPTY_THINKING) if isinstance(b, dict) and b.get("type") == "redacted_thinking" else b
                for b in content
            ]
            if not any(isinstance(b, dict) and b.get("type") == "thinking" for b in content):
                content.insert(0, dict(EMPTY_THINKING))
            msg = dict(message)
            msg["content"] = content
            mended.append(msg)
        request["messages"] = mended
    return json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode()


def as_model(body, model):
    return as_model_parsed(json.loads(body), model)


def replace_model_parsed(parsed, orig_body, model):
    if parsed is None or not model:
        return orig_body
    request = dict(parsed)
    request["model"] = model
    return json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode()


def error_body(message, kind="api_error"):
    return json.dumps({"type": "error", "error": {"type": kind, "message": f"model relay: {message}"}}).encode()


class ClientGone(Exception):
    """Write to client failed or timed out."""


def sse_lines(data):
    return [line.rstrip(b"\r") for line in data.split(b"\n")[:-1]]


def has_event(data):
    return any(line and not line.startswith(b":") for line in sse_lines(data))


def read_timeout(response, seconds):
    if hasattr(response, "set_timeout"):
        response.set_timeout(seconds)
        return
    sock = getattr(getattr(getattr(response, "fp", None), "raw", None), "_sock", None)
    if sock is not None:
        sock.settimeout(max(seconds, 0.001))


def ends_whole(tail):
    return any(line.startswith(b"event:") and line[6:].strip() == b"message_stop" for line in sse_lines(tail))


def handler(settings, pool=None, breaker=None):
    pool = pool or ConnectionPool()
    breaker = breaker or CircuitBreaker()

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
            parsed = parse_request_json(orig_body)
            raw_model = parsed.get("model", "") if parsed is not None else ""
            model = raw_model if isinstance(raw_model, str) else ""
            is_stream = parsed.get("stream") is True if parsed is not None else False
            sent_as = model
            if model and not model.startswith("deepseek-") and settings["every_model_as"]:
                sent_as = settings["every_model_as"]
                body = as_model_parsed(parsed, sent_as)
            orig_headers = {k: v for k, v in self.headers.items() if k.lower() not in HOP}
            if sent_as.startswith("deepseek-"):
                route, base = "deepseek", settings["deepseek"]
                headers = {k: v for k, v in orig_headers.items() if k.lower() in DEEPSEEK_HEADERS}
                headers["x-api-key"] = settings["key"]
            else:
                route, base = "upstream", settings["upstream"]
                headers = orig_headers
            req_url = base + self.path
            req_body = body if self.command not in ("GET", "HEAD") else None
            request = (self.command, req_url, req_body, headers)
            cb_key = (route, base)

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
                fb_body = replace_model_parsed(parsed, orig_body, target_model) if fb_model else orig_body
                if target_model.startswith("deepseek-"):
                    fb_url = settings["deepseek"] + self.path
                    fb_headers = {k: v for k, v in orig_headers.items() if k.lower() in DEEPSEEK_HEADERS}
                    fb_headers["x-api-key"] = settings["key"]
                else:
                    fb_url = fb_base + self.path
                    fb_headers = dict(orig_headers)
                route, sent_as, body = "fallback", target_model, fb_body
                resp = pool.request(
                    self.command,
                    fb_url,
                    body=fb_body if self.command not in ("GET", "HEAD") else None,
                    headers=fb_headers,
                    timeout=TIMEOUT,
                )
                self._pass(resp, resp.status)

            self._error_head, cut, self._attempts, self._failures = b"", "", 1, []
            is_probe = False
            try:
                allowed, is_probe = breaker.allow(cb_key) if can_failover else (True, False)
                if not allowed:
                    open_fallback(f"{route} circuit open")
                elif route == "deepseek" and is_stream:
                    cut = self._pass_deepseek_stream(
                        request, allow_failover=can_failover, cb_key=cb_key, is_probe=is_probe,
                    )
                    if cut == "__failover__" and not self._started:
                        cut = ""
                        open_fallback(f"deepseek {self._failures[-1] if self._failures else 'failed'}")
                else:
                    try:
                        response = pool.request(self.command, req_url, body=req_body, headers=headers, timeout=TIMEOUT)
                    except Exception as error:
                        if can_failover and not self._started:
                            breaker.record_failure(cb_key, is_probe=is_probe)
                            open_fallback(f"{route} {type(error).__name__}")
                            response = None
                        else:
                            raise
                    if response is not None:
                        status = response.status
                        if can_failover and not self._started and is_failover_status(status, bool(sent_as)):
                            if status in CB_TRIP_STATUSES or is_probe:
                                breaker.record_failure(cb_key, is_probe=is_probe)
                            try:
                                self._error_head = response.read(300)
                            except OSError as read_err:
                                self._error_head = repr(read_err).encode()[:300]
                            response.mark_broken()
                            response.close()
                            open_fallback(f"{route} {status}")
                        elif can_failover and not self._started and status == 400:
                            raw_len = response.headers.get("Content-Length")
                            can_peek = True
                            if raw_len not in (None, ""):
                                try:
                                    can_peek = int(raw_len) <= POLICY_BLOCKED_PEEK_LIMIT
                                except ValueError:
                                    can_peek = False
                            prefix = response.read(POLICY_BLOCKED_PEEK_LIMIT + 1) if can_peek else b""
                            if can_peek and len(prefix) <= POLICY_BLOCKED_PEEK_LIMIT and is_policy_blocked_400(prefix):
                                self._error_head = prefix[:300]
                                response.mark_broken()
                                response.close()
                                open_fallback(f"{route} 400 policy_blocked")
                            else:
                                if can_failover and status < 500:
                                    breaker.record_success(cb_key)
                                self._pass(response, status, prefix=prefix)
                        else:
                            if can_failover and status < 500:
                                breaker.record_success(cb_key)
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
            finally:
                if is_probe:
                    breaker.release_probe(cb_key)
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

        def _pass(self, response, status, prefix=b""):
            with response:
                length = response.headers.get("Content-Length")
                self._start_upstream_response(status, response.headers, length)
                if prefix:
                    if status >= 400 and len(self._error_head) < 300:
                        self._error_head += prefix[: 300 - len(self._error_head)]
                    self._sent += len(prefix)
                    if length is None:
                        self._chunk(prefix)
                    else:
                        self._send(prefix)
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
                    response.mark_broken()
                    self.close_connection = True

        def _chunk(self, data):
            self._send(f"{len(data):x}\r\n".encode() + data + b"\r\n")

        def _open(self, request, seconds):
            method, url, req_body, headers = request
            got, lock, done = {}, threading.Lock(), threading.Event()

            def run():
                try:
                    response = pool.request(method, url, body=req_body, headers=headers, timeout=max(seconds, 0.001))
                except Exception as error:
                    got["why"] = repr(error)[:120]
                    done.set()
                    return
                with lock:
                    if got.get("given up"):
                        response.mark_broken()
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
            return response, response.status, ""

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
            response.mark_broken()
            response.close()
            return None, why

        def _pass_deepseek_stream(self, request, allow_failover=False, cb_key=None, is_probe=False):
            end = self._arrived + STREAM_BUDGET
            self._attempts = 0
            while True:
                self._attempts += 1
                response, status, why = self._open(request, min(DEEPSEEK_SILENCE, end - time.monotonic()))
                tripped = False
                if response is not None and status == 200:
                    start, why = self._first_event(response, min(time.monotonic() + DEEPSEEK_SILENCE, end))
                    if start is not None:
                        if allow_failover and cb_key is not None:
                            breaker.record_success(cb_key)
                        return self._pass_live(response, start)
                    if allow_failover and cb_key is not None and is_probe:
                        tripped = breaker.record_failure(cb_key, is_probe=True)
                elif response is not None and status not in SERVER_ERRORS:
                    if allow_failover and is_failover_status(status, True):
                        if is_probe and cb_key is not None:
                            breaker.record_failure(cb_key, is_probe=True)
                        try:
                            self._error_head = response.read(300)
                        except OSError as read_err:
                            self._error_head = repr(read_err).encode()[:300]
                        response.mark_broken()
                        response.close()
                        self._failures.append(str(status))
                        return "__failover__"
                    if allow_failover and cb_key is not None and status < 500:
                        breaker.record_success(cb_key)
                    self._pass(response, status)
                    return ""
                elif response is not None:
                    response.mark_broken()
                    response.close()
                    why = str(status)
                    if allow_failover and cb_key is not None and (status in CB_TRIP_STATUSES or is_probe):
                        tripped = breaker.record_failure(cb_key, is_probe=is_probe)
                elif allow_failover and cb_key is not None:
                    tripped = breaker.record_failure(cb_key, is_probe=is_probe)
                self._failures.append(why)
                if tripped and allow_failover:
                    return "__failover__"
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
                        response.mark_broken()
                        chunk, cut = b"", f"deepseek cut: {error!r}"
                if not ends_whole(tail):
                    response.mark_broken()
                    cut = cut or "deepseek ended the stream without message_stop"
                    event = b"event: error\ndata: " + error_body("DeepSeek cut the stream partway; try again", "overloaded_error")
                    self._chunk(event + b"\n\n")
                self._send(b"0\r\n\r\n")
                return cut

        do_POST = do_GET = do_PUT = do_PATCH = do_DELETE = _relay

        def log_message(self, *_args):
            pass

    return Relay


class RelayServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, server_address, handler_class, pool, breaker):
        self.pool = pool
        self.breaker = breaker
        super().__init__(server_address, handler_class)

    def server_close(self):
        self.pool.close_all()
        super().server_close()


def serve(settings):
    pool = ConnectionPool()
    breaker = CircuitBreaker()
    return RelayServer((settings["host"], settings["port"]), handler(settings, pool, breaker), pool, breaker)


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
