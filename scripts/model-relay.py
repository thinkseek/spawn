#!/usr/bin/env python3
"""Local relay between Spawn's Claude Code engines and their model APIs.

Engines reach their models through this relay (`ANTHROPIC_BASE_URL` in the
inline `--settings` the Bridge passes). Every request under `/v1/` is routed
by the `model` of its JSON body:

- `deepseek-*` goes to DeepSeek's Anthropic-compatible endpoint with only
  the headers in `DEEPSEEK_HEADERS` from the client (no auth, cookie or
  gateway header) plus `x-api-key: $DEEPSEEK_API_KEY`.
- A model whose name starts with one of `CCR_MODEL_PREFIXES` (`model_api/`
  and `ark/` by default: Seed Serving's labels) goes to the CCR endpoint
  `CCR_ANTHROPIC_URL` (Anthropic-compatible), as DeepSeek's do: only the
  headers in `DEEPSEEK_HEADERS` from the client, plus the CCR key in
  `CCR_AUTH_HEADER` (`Authorization: Bearer <key>` by default, as CCR's
  super-relay takes it; `CCR_AUTH_SCHEME` sets the word before the key).
  Such a model is never sent to the gateway:
  with no `CCR_ANTHROPIC_URL`, or no CCR key, the client gets a 503 that
  names what is missing. Its streams pass as they arrive, with no hold
  (the hold below is DeepSeek's alone).
- Everything else goes unchanged to the upstream gateway, with the client's
  own auth headers. The relay never holds the gateway's token.
- With `MODEL_RELAY_EVERY_MODEL_AS` set (a `deepseek-*` name, or a CCR
  model when `CCR_ANTHROPIC_URL` is set), every model the gateway would
  get goes to that model's endpoint instead, as that model (any other
  value is cleared and ignored, with a warning at start, not refused,
  so the relay does not crash-loop). For when the gateway cannot
  serve (its quota spent), so engines keep working without a restart; unset
  it to send them back. The request's `model` is rewritten, and its history
  made one DeepSeek takes (checked 2026-11-07 with deepseek-v4-pro):
  DeepSeek always thinks, and refuses an assistant message without a
  thinking block ("must be passed back") or with a `redacted_thinking` one.
  So each assistant message gets an empty thinking block first where it has
  none, and a redacted one becomes empty. Signed thinking blocks, tool calls
  and everything else pass as they are. Sent as a CCR model, only the
  request's `model` is rewritten.

Responses, server-sent events included, are passed on as they arrive, with
one hold for DeepSeek's streams. Loaded, DeepSeek (seen 2026-11-07) answered
500 after 15 s to a quarter or more of requests, held requests over 120 s
without headers, sent a 200 and then only keep-alive comments, and closed
streams partway without `message_stop`, over HTTP/1.1 and HTTP/2 alike:

- Nothing reaches the client before the stream's first event (a line that
  is neither blank nor a `:` comment such as DeepSeek's keep-alive). Until
  then a failed attempt is asked for again: a SERVER_ERRORS status,
  DEEPSEEK_SILENCE seconds without headers or without an event (keep-alives
  are no progress), a stream that ends or breaks. Up to STREAM_ATTEMPTS
  attempts, all within STREAM_BUDGET seconds of the request's arrival; then
  the client gets a 529 `overloaded_error`, which Claude Code retries as it
  does the API's.
  This is the only real protection: the client never sees a failed attempt.
- From the first event on, the stream passes as it arrives and a cut can no
  longer be mended. A stream DeepSeek breaks off, or ends without
  `message_stop`, ends with an `overloaded_error` event instead of a dropped
  connection, which names the cause. It does not save the turn: once a
  content block has finished and output is shown, Claude Code (checked in
  2.1.319) keeps the partial output and ends the turn whatever the relay
  sends ("Server error mid-response" after the event, "Connection lost
  mid-response" after a dropped connection); before that it retries on
  either.

Holding a stream until whole (tried first) left the client without content
for minutes on a long answer, and Claude Code gave up on it after 5 to 8
minutes, pings or not. Waiting for the first event costs a retried request
its place in DeepSeek's queue. The hold has one deadline, STREAM_BUDGET
(120 s) from the request's arrival: every wait (for headers, for the first
event, for a socket read) is capped at what is left of it, so the client
has its first byte or its 529 within 120 s, well inside the 180 s
byte-idle default of Claude Code (2.1.319).

A request that is not streamed waits up to TIMEOUT for its answer, DeepSeek's
too: DeepSeek sends a non-streamed body only once it is done, so a silence
bound would cut every long answer (seen 2026-11-07 17:23), and Claude Code
falls back to such a request when a stream fails.

A redirect is passed back to the client, never followed: following it would
send the request's credentials to whatever host it names.

No key the relay holds (DeepSeek's, CCR's) reaches a client or the log: a
key holding anything but printable ASCII is refused at load (no header could carry
it, and the error would quote it), and every key is replaced by [REDACTED]
in the relay's own error answers, in the log, and in an upstream's answer
that is not a success (read whole first, up to ERROR_BODY_CAP bytes). Such
an answer that could hide a key where no replacement finds it (compressed,
cut at the cap, not UTF-8, or JSON escaping it) is replaced whole by a
relay error naming only its status.

A request body that is no JSON has no route: it is refused (400) when CCR is
configured or the body names a CCR prefix, never sent to the gateway.

`GET /healthz` answers `{"ok":true,"ccr_ready":<bool>}`: whether CCR models
are served (a CCR_ANTHROPIC_URL and a usable CCR key), and nothing else.

The DeepSeek key stays in this process. It never enters Spawn's environment,
the engine's environment, the event log, or an agent's terminal.

The key (Wave K1): under systemd's LoadCredential, the unit's credential
`deepseek.api-key` (Keep's /run/keep/deepseek.api-key, copied by systemd into
the unit's own $CREDENTIALS_DIRECTORY), and only that: with a credentials
directory and no readable, non-empty UTF-8 `deepseek.api-key` in it, the relay
refuses to start (exit 78) and says which. Without a credentials directory
(the unit before its move), DEEPSEEK_API_KEY.

The CCR key, like it: the credential `ccr.api-key` when the credentials
directory holds one (read, its surrounding whitespace dropped; unreadable,
not UTF-8, empty or holding a control character, CCR requests get a 503
that says which), else
CCR_API_KEY. A missing CCR key never stops the relay: only CCR requests
are refused, and DeepSeek and the gateway serve on.

Environment:
  CREDENTIALS_DIRECTORY   set by systemd for a unit with LoadCredential=
  DEEPSEEK_API_KEY        the key when there is no credentials directory
  DEEPSEEK_ANTHROPIC_URL  default https://api.deepseek.com/anthropic
  CCR_ANTHROPIC_URL       the CCR (Seed Serving) Anthropic-compatible
                          endpoint; unset, CCR models are refused (503)
  CCR_MODEL_PREFIXES      comma-separated model name prefixes sent to CCR
                          besides "model_api/" and "ark/", which always are
  CCR_API_KEY             the CCR key when there is no ccr.api-key credential
  CCR_AUTH_HEADER         the header the CCR key goes in, default
                          authorization
  CCR_AUTH_SCHEME         a word before the key in it; default bearer
                          ("Bearer <key>") in authorization, none in any
                          other header; none, raw or empty for the bare key
  MODEL_RELAY_EVERY_MODEL_AS  a deepseek-* model (or, with
                          CCR_ANTHROPIC_URL and a CCR key, a CCR model) every model
                          the gateway would get is sent as; unset (the
                          default) for none; any other value is cleared and
                          ignored, with a warning at start
  MODEL_RELAY_UPSTREAM    the gateway every other model goes to; default the
                          `env.ANTHROPIC_BASE_URL` of Claude Code's user
                          settings ($CLAUDE_CONFIG_DIR or ~/.claude), which
                          is where the engines would go without the relay
  MODEL_RELAY_ADDRESS     default 127.0.0.1:8791; a bare port (":8791" or
                          "8791") means host 127.0.0.1
  MODEL_RELAY_MAX_BODY    request cap in bytes, default 32 MiB (the
                          Messages API's own limit)
  MODEL_RELAY_CLIENT_TIMEOUT  seconds a client socket may stall (a request
                          that stops arriving, a stream it stops reading),
                          default 60
  http_proxy, https_proxy honored for both upstreams; no_proxy too
"""

import json
import os
import re
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# Headers that describe one hop, never forwarded either way.
HOP = {
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
    # Compressed bodies would hold back server-sent events until a block
    # fills; the hop to the client is loopback, so plain is free.
    "accept-encoding",
}
# The only client headers DeepSeek gets: the Messages API's own. Anything
# else (the gateway's auth, cookies, a gateway's custom header) stays here;
# DeepSeek gets its own key.
DEEPSEEK_HEADERS = {"content-type", "accept", "anthropic-version", "anthropic-beta", "user-agent"}
# A model's first token can take minutes behind a long prompt, and a stream
# may pause as long between events.
TIMEOUT = 600
# The most of an upstream's answer that is not a success the relay reads
# and passes on (it is read whole, to redact any key it quotes).
ERROR_BODY_CAP = 1024 * 1024
CHUNK = 64 * 1024
# A DeepSeek stream is asked for this many times in all before the client is
# told the upstream is overloaded; the waits between attempts, in seconds.
STREAM_ATTEMPTS = 5
STREAM_BACKOFF = (2, 4, 8, 16)
# The bytes kept of a stream's end, to find its `message_stop` in.
STREAM_TAIL = CHUNK + 64
# Statuses of an upstream that could not serve this time: asked again.
SERVER_ERRORS = {429, 500, 502, 503, 504, 529}
# Seconds a DeepSeek stream may send nothing at all (no headers, not even
# its keep-alive comment, which it sends every 10-15 s while a request
# waits), and after its headers the seconds it may send no event, its
# keep-alives not counting: then the attempt is over. Seen 2026-11-07: a
# request held over 120 s without headers.
DEEPSEEK_SILENCE = 60
# Seconds from a DeepSeek stream request's arrival to its first byte or its
# 529, whatever DeepSeek does: inside Claude Code's 180 s byte-idle default,
# with room to spare.
STREAM_BUDGET = 120


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """Hands a 3xx back as an HTTPError instead of following it."""

    def redirect_request(self, *_args, **_kwargs):
        return None


def opener():
    """An opener with the environment's proxies (read now, as urlopen
    would) that never follows a redirect."""
    return urllib.request.build_opener(NoRedirect)


# The key's name as a credential: Keep's file name, LoadCredential's name.
CREDENTIAL = "deepseek.api-key"
# The exit status when systemd gives a credentials directory but the
# credential in it is no key (unreadable, not UTF-8 or empty): the unit lists
# it in RestartPreventExitStatus beside 243, so such a start stops once,
# saying why, as a missing file does, rather than restarting every 3 s.
CREDENTIAL_EXIT = 78  # EX_CONFIG


def key_from(environ):
    """(the API key, why there is none): the credential CREDENTIAL in
    $CREDENTIALS_DIRECTORY when systemd gives the relay one, and nothing else
    then; else DEEPSEEK_API_KEY. A why names the credential or the variable,
    never a value. The key is the file's text as Keep writes it (the raw value,
    no newline); one trailing newline, as a file written by hand ends, is taken
    off, and nothing else. A key holding anything but printable ASCII
    (unsendable()) is no key: it would break the header it goes in, and the
    error would quote it."""
    directory = environ.get("CREDENTIALS_DIRECTORY", "")
    if directory:
        try:
            with open(os.path.join(directory, CREDENTIAL), "rb") as credential:
                key = credential.read().decode("utf-8")
            key = key[:-1] if key.endswith("\n") else key
        except OSError as error:
            return "", f"the credential {CREDENTIAL} cannot be read ({error.strerror})"
        except UnicodeDecodeError:
            return "", f"the credential {CREDENTIAL} is not UTF-8 text"
        if not key:
            return "", f"the credential {CREDENTIAL} is empty"
        if unsendable(key):
            return "", f"the credential {CREDENTIAL} {UNSENDABLE}"
        return key, None
    key = environ.get("DEEPSEEK_API_KEY", "")
    if not key:
        return "", f"DEEPSEEK_API_KEY is not set, and there is no credential {CREDENTIAL}"
    if unsendable(key):
        return "", f"DEEPSEEK_API_KEY {UNSENDABLE}"
    return key, None


# Why a key that unsendable() refuses is no key.
UNSENDABLE = "holds a character other than printable ASCII (0x21-0x7E)"


def unsendable(key):
    """Whether `key` holds anything but printable ASCII without spaces
    (0x21-0x7E): a control character no header value may hold (and
    http.client's refusal of one quotes it), a space, or a character
    outside ASCII, which http.client cannot send (Latin-1 only) or would
    send as other bytes than the provider issued."""
    return any(not 0x21 <= ord(c) <= 0x7E for c in key)


def exit_status(environ):
    """The status the relay exits with when it has no key: CREDENTIAL_EXIT
    under a credentials directory (the unit stays stopped), else 1."""
    return CREDENTIAL_EXIT if environ.get("CREDENTIALS_DIRECTORY", "") else 1


# The CCR key's name as a credential (LoadCredential's name).
CCR_CREDENTIAL = "ccr.api-key"
# The model name prefixes always sent to CCR (Seed Serving's labels), never
# to the gateway; CCR_MODEL_PREFIXES adds to them.
CCR_DEFAULT_PREFIXES = "model_api/,ark/"


def ccr_key_from(environ):
    """(the CCR key, why there is none): the credential CCR_CREDENTIAL when
    $CREDENTIALS_DIRECTORY holds one (its text, surrounding whitespace
    dropped), else CCR_API_KEY. A credential that is there but is no key
    (unreadable, not UTF-8, empty, or holding anything but printable ASCII) is
    no key: the environment is not read then. A why names the credential or
    the variable, never a value."""
    directory = environ.get("CREDENTIALS_DIRECTORY", "")
    path = os.path.join(directory, CCR_CREDENTIAL) if directory else ""
    if path and os.path.lexists(path):
        try:
            with open(path, "rb") as credential:
                key = credential.read().decode("utf-8").strip()
        except OSError as error:
            return "", f"the credential {CCR_CREDENTIAL} cannot be read ({error.strerror})"
        except UnicodeDecodeError:
            return "", f"the credential {CCR_CREDENTIAL} is not UTF-8 text"
        if not key:
            return "", f"the credential {CCR_CREDENTIAL} is empty"
        if unsendable(key):
            return "", f"the credential {CCR_CREDENTIAL} {UNSENDABLE}"
        return key, None
    key = environ.get("CCR_API_KEY", "").strip()
    if not key:
        return "", f"CCR_API_KEY is not set, and there is no credential {CCR_CREDENTIAL}"
    if unsendable(key):
        return "", f"CCR_API_KEY {UNSENDABLE}"
    return key, None


def ccr_prefixes(environ):
    """The model name prefixes CCR serves: CCR_DEFAULT_PREFIXES always (a
    `model_api/` or `ark/` label never reaches the gateway, whatever is
    set), then those CCR_MODEL_PREFIXES adds, comma separated, once each."""
    named = [
        prefix.strip()
        for prefix in (CCR_DEFAULT_PREFIXES + "," + (environ.get("CCR_MODEL_PREFIXES") or ""))
        .split(",")
        if prefix.strip()
    ]
    return tuple(dict.fromkeys(named))


def ccr_ready(settings):
    """Whether CCR models are served: a CCR_ANTHROPIC_URL and a usable key."""
    return bool(settings["ccr"] and settings["ccr_key"])


REDACTED = "[REDACTED]"


def redact(text, settings):
    """`text` (str or bytes) with every key the relay holds (DeepSeek's,
    CCR's) replaced by REDACTED: what goes to a client or the log never
    carries one, whatever an exception or an upstream's error quotes."""
    for key in (settings.get("key"), settings.get("ccr_key")):
        if not key:
            continue
        if isinstance(text, bytes):
            text = text.replace(key.encode("utf-8"), REDACTED.encode())
        else:
            text = text.replace(key, REDACTED)
    return text


def is_ccr(model, settings):
    """Whether `model` is one CCR serves, by its name's prefix."""
    return bool(model) and model.startswith(settings["ccr_prefixes"])


def ccr_header(environ):
    """The header the CCR key goes in: CCR_AUTH_HEADER, else
    `authorization` (CCR's super-relay takes `Authorization: Bearer`)."""
    return (environ.get("CCR_AUTH_HEADER") or "").strip() or "authorization"


def ccr_scheme(environ):
    """The word before the CCR key: CCR_AUTH_SCHEME when set (`none`, `raw`
    or empty for the bare key), else `bearer` in `authorization` and
    nothing in any other header."""
    scheme = environ.get("CCR_AUTH_SCHEME")
    if scheme is None:
        return "bearer" if ccr_header(environ).lower() == "authorization" else ""
    scheme = scheme.strip()
    return "" if scheme.lower() in ("", "none", "raw") else scheme


def ccr_auth(settings):
    """(header name, value) carrying the CCR key: the key in
    CCR_AUTH_HEADER, after its scheme when it has one (`bearer` gives
    `Bearer <key>`)."""
    scheme = settings["ccr_auth_scheme"]
    if scheme:
        scheme = scheme[:1].upper() + scheme[1:]
        return settings["ccr_auth_header"], f"{scheme} {settings['ccr_key']}"
    return settings["ccr_auth_header"], settings["ccr_key"]


def settings_upstream():
    """`env.ANTHROPIC_BASE_URL` of Claude Code's user settings, if any."""
    home = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.expanduser("~/.claude")
    try:
        with open(os.path.join(home, "settings.json"), encoding="utf-8") as file:
            return json.load(file).get("env", {}).get("ANTHROPIC_BASE_URL", "")
    except (OSError, ValueError, AttributeError):
        return ""


def config(environ):
    """The relay's settings from `environ`."""
    host, _, port = environ.get("MODEL_RELAY_ADDRESS", "127.0.0.1:8791").rpartition(":")
    key, key_missing = key_from(environ)
    ccr_key, ccr_key_missing = ccr_key_from(environ)
    return {
        "key": key,
        "key_missing": key_missing,
        "deepseek": environ.get(
            "DEEPSEEK_ANTHROPIC_URL", "https://api.deepseek.com/anthropic"
        ).rstrip("/"),
        "ccr": (environ.get("CCR_ANTHROPIC_URL") or "").strip().rstrip("/"),
        "ccr_prefixes": ccr_prefixes(environ),
        "ccr_key": ccr_key,
        "ccr_key_missing": ccr_key_missing,
        "ccr_auth_header": ccr_header(environ),
        "ccr_auth_scheme": ccr_scheme(environ),
        "upstream": (environ.get("MODEL_RELAY_UPSTREAM") or settings_upstream()).rstrip("/"),
        # An empty host would bind every interface; a bare port means loopback.
        "host": host or "127.0.0.1",
        "port": int(port),
        "max_body": int(environ.get("MODEL_RELAY_MAX_BODY", str(32 * 1024 * 1024))),
        "client_timeout": float(environ.get("MODEL_RELAY_CLIENT_TIMEOUT", "60")),
        "every_model_as": environ.get("MODEL_RELAY_EVERY_MODEL_AS", ""),
    }


def parse_request(body):
    """`body` read as JSON with every number kept as its text (so a huge
    integer never trips Python's int_max_str_digits), or None when it is no
    JSON."""
    try:
        return json.loads(body, parse_int=str, parse_float=str, parse_constant=str)
    except (ValueError, UnicodeDecodeError, RecursionError):
        return None


def routed_model(body):
    """The `model` a JSON request body names, or "" for anything else."""
    request = parse_request(body)
    model = request.get("model", "") if isinstance(request, dict) else ""
    return model if isinstance(model, str) else ""


EMPTY_THINKING = {"type": "thinking", "thinking": "", "signature": ""}


def as_model(body, model):
    """`body` (a JSON object naming a model) naming `model` instead, its
    assistant messages each with a thinking block DeepSeek takes."""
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
            dict(EMPTY_THINKING)
            if isinstance(block, dict) and block.get("type") == "redacted_thinking"
            else block
            for block in content
        ]
        thinks = (isinstance(block, dict) and block.get("type") == "thinking" for block in content)
        if not any(thinks):
            content.insert(0, dict(EMPTY_THINKING))
        message["content"] = content
    return json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode()


JSON_SPACE = re.compile(r"[ \t\n\r]*")


def with_model(body, model):
    """`body` (a JSON object naming a model) naming `model` instead, and
    nothing else changed, byte for byte: CCR takes the history as Claude
    Code sends it. Only the top-level `model` values' text is replaced, so
    no number is read and written again (a float would round, `1e400`
    would become an invalid `Infinity`)."""
    text = body.decode("utf-8")
    decoder = json.JSONDecoder(parse_int=str, parse_float=str, parse_constant=str)
    spans = []
    at = JSON_SPACE.match(text, 0).end()
    if text[at : at + 1] != "{":
        raise ValueError("not a JSON object")
    at = JSON_SPACE.match(text, at + 1).end()
    while text[at : at + 1] != "}":
        if text[at : at + 1] != '"':
            raise ValueError("a JSON object key expected")
        name, at = json.decoder.scanstring(text, at + 1)
        at = JSON_SPACE.match(text, at).end()
        if text[at : at + 1] != ":":
            raise ValueError("':' expected")
        start = JSON_SPACE.match(text, at + 1).end()
        _, at = decoder.raw_decode(text, start)
        if name == "model":
            spans.append((start, at))
        at = JSON_SPACE.match(text, at).end()
        if text[at : at + 1] == ",":
            at = JSON_SPACE.match(text, at + 1).end()
            if text[at : at + 1] != '"':
                raise ValueError("a JSON object key expected after ','")
        elif text[at : at + 1] != "}":
            raise ValueError("',' or '}' expected")
    for start, end in reversed(spans):
        text = text[:start] + json.dumps(model) + text[end:]
    return text.encode("utf-8")


def unroutable(body, settings):
    """Whether a request `body` that is no JSON must be refused rather than
    sent to the gateway: when CCR is configured (CCR_ANTHROPIC_URL), or the
    body names a CCR prefix anywhere."""
    return bool(settings["ccr"]) or any(
        prefix.encode() in body for prefix in settings["ccr_prefixes"]
    )


def held_keys(settings):
    """The keys the relay holds (DeepSeek's, CCR's), those that are set."""
    return [key for key in (settings.get("key"), settings.get("ccr_key")) if key]


def json_strings(value):
    """Every string in the JSON `value`, its keys included."""
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for name, item in value.items():
            yield name
            yield from json_strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from json_strings(item)


def encoded_error(data, headers, settings):
    """Whether the upstream's answer `data` (read up to ERROR_BODY_CAP + 1
    bytes), with `headers`, may hold a key the relay holds where redact()
    cannot find it: compressed (a Content-Encoding other than identity),
    cut at the cap (a key may straddle it), not UTF-8, or JSON whose
    decoded strings hold a key (`\\uXXXX` escapes). Without a key held,
    never."""
    keys = held_keys(settings)
    if not keys:
        return False
    encoding = (headers.get("Content-Encoding") or "").strip().lower()
    if encoding not in ("", "identity") or len(data) > ERROR_BODY_CAP:
        return True
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        return True
    try:
        decoded = json.loads(text, parse_int=str, parse_float=str, parse_constant=str)
    except (ValueError, RecursionError):
        return False
    return any(key in string for string in json_strings(decoded) for key in keys)


def wants_stream(body):
    """Whether the JSON request `body` asks for a stream."""
    request = parse_request(body)
    return isinstance(request, dict) and request.get("stream") is True


def error_body(message, kind="api_error"):
    """An error in the Messages API's shape, which Claude Code shows."""
    return json.dumps(
        {"type": "error", "error": {"type": kind, "message": f"model relay: {message}"}}
    ).encode()


class ClientGone(Exception):
    """A write to the client failed: it went away, or stopped reading for
    longer than the client timeout. Only this counts as the client's; any
    other error once a response has started is the upstream's."""


def sse_lines(data):
    """The whole lines in `data`, part of a server-sent event stream, without
    their line ends."""
    return [line.rstrip(b"\r") for line in data.split(b"\n")[:-1]]


def has_event(data):
    """Whether `data`, the start of a stream, holds a line of an event: one
    that is neither blank nor a comment (DeepSeek's `: keep-alive`)."""
    return any(line and not line.startswith(b":") for line in sse_lines(data))


def read_timeout(response, seconds):
    """Make the next socket reads of `response` wait at most `seconds`.
    http.client keeps its socket private (`fp.raw._sock`); without it, reads
    keep the timeout the request was opened with."""
    sock = getattr(getattr(getattr(response, "fp", None), "raw", None), "_sock", None)
    if sock is not None:
        sock.settimeout(max(seconds, 0.001))


def ends_whole(tail):
    """Whether `tail`, the end of a stream, holds its `message_stop` event.
    Matched as a whole line: the same words inside an event's JSON data
    (a model writing about this relay) are never a line of their own, since
    a JSON string holds no raw newline."""
    return any(
        line.startswith(b"event:") and line[6:].strip() == b"message_stop"
        for line in sse_lines(tail)
    )


def handler(settings):
    """A request handler class bound to `settings`."""

    class Relay(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        # The client socket's timeout: a client that stalls (a body that
        # never arrives, an idle keep-alive, a stream left unread) frees its
        # thread instead of holding it forever.
        timeout = settings["client_timeout"]

        def _send(self, data=b"", headers=False):
            """Write to the client the headers sent so far (with `headers`),
            then `data`. Any failure is the client's: ClientGone."""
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

        def _relay(self):
            started = self._arrived = time.monotonic()
            # Set once the response's status line is out: an error after it
            # can only cut the connection.
            self._started = False
            # What the log reports: the status the client got (502 when the
            # upstream failed before any) and the body bytes it was sent.
            self._status, self._sent = 502, 0
            if self.path == "/healthz" and self.command == "GET":
                # Whether CCR models are served too: a boolean, never the
                # URL or anything of the key.
                ready = json.dumps({"ok": True, "ccr_ready": ccr_ready(settings)})
                self._reply(200, ready.replace(" ", "").encode())
                return
            if not self.path.startswith("/v1/"):
                # Any body stays unread, so the connection cannot be reused.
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
                # The body stays unread, so the connection cannot be reused.
                self._reply(
                    413, error_body(f"body over {settings['max_body']} bytes"), close=True
                )
                return
            body = self.rfile.read(length) if length else b""
            if len(body) != length:
                self._reply(400, error_body("body is shorter than Content-Length"), close=True)
                return
            if body and parse_request(body) is None and unroutable(body, settings):
                # Its model cannot be read, so its route cannot be known: a
                # Seed Serving request must never reach the gateway.
                self._reply(
                    400, error_body("the request body is no JSON, so its model has no route")
                )
                return
            model = routed_model(body) if body else ""
            sent_as = model
            own_route = model.startswith("deepseek-") or is_ccr(model, settings)
            if model and not own_route and settings["every_model_as"]:
                sent_as = settings["every_model_as"]
                try:
                    if is_ccr(sent_as, settings):
                        body = with_model(body, sent_as)
                    else:
                        body = as_model(body, sent_as)
                except (ValueError, UnicodeDecodeError, RecursionError):
                    self._reply(400, error_body(f"the request cannot be sent as {sent_as}"))
                    return
            headers = {
                name: value
                for name, value in self.headers.items()
                if name.lower() not in HOP
            }
            # Why the request is refused unsent, if it is: a 503 to the client.
            refused = ""
            if sent_as.startswith("deepseek-"):
                route, base = "deepseek", settings["deepseek"]
                headers = {
                    name: value
                    for name, value in headers.items()
                    if name.lower() in DEEPSEEK_HEADERS
                }
                headers["x-api-key"] = settings["key"]
            elif is_ccr(sent_as, settings):
                route, base = "ccr", settings["ccr"]
                # The client's auth, cookies and gateway headers stay here,
                # as toward DeepSeek; CCR gets its own key.
                header, value = ccr_auth(settings)
                headers = {
                    name: value
                    for name, value in headers.items()
                    if name.lower() in DEEPSEEK_HEADERS and name.lower() != header.lower()
                }
                if not base:
                    refused = (
                        "CCR_ANTHROPIC_URL is not set, so no CCR model is served "
                        "(and none is sent to the gateway)"
                    )
                elif not settings["ccr_key"]:
                    refused = settings["ccr_key_missing"] or "CCR_API_KEY is not set"
                else:
                    headers[header] = value
            else:
                route, base = "upstream", settings["upstream"]
            request = None if refused else urllib.request.Request(
                base + self.path,
                data=body if self.command not in ("GET", "HEAD") else None,
                method=self.command,
                headers=headers,
            )
            # An error's first bytes, logged: the upstream's reason, never a
            # request's content.
            self._error_head = b""
            # Why a response stopped partway, if it did: the client sees only
            # a connection lost.
            cut = ""
            # The attempts at a DeepSeek stream, and why each failed one failed.
            self._attempts, self._failures = 1, []
            try:
                if refused:
                    self._reply(503, error_body(f"{route}: {refused}"))
                elif route == "deepseek" and wants_stream(body):
                    cut = self._pass_deepseek_stream(request)
                else:
                    try:
                        response = opener().open(request, timeout=TIMEOUT)
                    except urllib.error.HTTPError as error:
                        response = error
                    status = response.status if hasattr(response, "status") else response.code
                    self._pass(response, status)
            except ClientGone as error:
                # The client went away; the upstream response is dropped with it.
                self.close_connection = True
                cut = f"client gone: {error}"
            except Exception as error:  # the upstream: network, TLS, a timeout, a reset
                if not self._started:
                    try:
                        reason = redact(f"{route}: {error}", settings)
                        self._reply(502, error_body(reason), close=True)
                    except ClientGone as gone:
                        cut = f"client gone: {gone}"
                else:
                    self.close_connection = True
                    cut = f"{route} cut: {error!r}"
            elapsed = (time.monotonic() - started) * 1000
            self._log(
                f"model-relay: {self.command} {self.path.split('?')[0]} "
                f"{model or '-'}{'' if sent_as == model else ' as ' + sent_as} "
                f"-> {route} {self._status} {elapsed:.0f}ms "
                f"{len(body)}B in {self._sent}B out"
                + (
                    f" {self._error_head.decode('utf-8', 'replace')!r}"
                    if self._error_head
                    else ""
                )
                + (
                    f" after {self._attempts} attempts ({'; '.join(self._failures)})"
                    if self._attempts > 1
                    else ""
                )
                + (f" REFUSED {refused}" if refused else "")
                + (f" CUT {cut}" if cut else "")
                + "\n"
            )

        def _log(self, line):
            """Write `line` to the log, every key the relay holds redacted."""
            sys.stderr.write(redact(line, settings))

        def _pass(self, response, status):
            """Send `response` to the client as it arrives; one that is not a
            success is read whole first and sent with every key the relay
            holds redacted (an upstream may quote the key it was sent). An
            upstream error while reading it propagates; a failed write is
            ClientGone."""
            if not 200 <= status < 300:
                self._pass_error(response, status)
                return
            with response:
                self._started = True
                self._status = status
                self.send_response(status)
                length = response.headers.get("Content-Length")
                for name, value in response.headers.items():
                    if name.lower() not in HOP:
                        self.send_header(name, value)
                if length is not None:
                    self.send_header("Content-Length", length)
                else:
                    self.send_header("Transfer-Encoding", "chunked")
                self._send(headers=True)
                while True:
                    # read1 returns what has arrived, without waiting to fill
                    # the buffer: each event goes on as soon as it lands.
                    chunk = response.read1(CHUNK)
                    if not chunk:
                        break
                    self._sent += len(chunk)
                    if length is None:
                        self._chunk(chunk)
                    else:
                        self._send(chunk)
                if length is None:
                    self._send(b"0\r\n\r\n")
                elif self._sent != int(length):
                    self.close_connection = True

        def _pass_error(self, response, status):
            """Send the answer `response` that is not a success: read whole
            (up to ERROR_BODY_CAP bytes), every key the relay holds redacted
            (redact()), or, when a key could hide in it where redact()
            cannot see it (encoded_error()), a relay error naming only the
            status, none of the upstream's bytes or headers."""
            with response:
                data = response.read(ERROR_BODY_CAP + 1)
                self._started = True
                self._status = status
                self.send_response(status)
                if encoded_error(data, response.headers, settings):
                    data = error_body(f"upstream returned HTTP {status}", "upstream_error")
                    self.send_header("Content-Type", "application/json")
                else:
                    data = redact(data, settings)
                    for name, value in response.headers.items():
                        if name.lower() not in HOP:
                            self.send_header(name, redact(value, settings))
                self.send_header("Content-Length", str(len(data)))
                self._send(data, headers=True)
                self._sent = len(data)
                self._error_head = data[:300]

        def _chunk(self, data):
            self._send(f"{len(data):x}\r\n".encode() + data + b"\r\n")

        def _open(self, request, seconds):
            """One attempt at a DeepSeek request, waited for at most `seconds`
            of wall clock (connect, TLS and headers together): its response,
            its status and "", or None, None and why. The open runs in a
            thread, since a socket timeout bounds each step, not their sum;
            one given up on closes its own response when it comes."""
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
            status = response.status if hasattr(response, "status") else response.code
            return response, status, ""

        def _first_event(self, response, deadline):
            """Read DeepSeek's 200 stream up to its first event, keep-alive
            comments before it being no progress. Returns the bytes read and
            "", or None and why: the stream ended or broke first, or brought
            no event by `deadline` (monotonic). The response is then closed.
            Each read waits only for what is left until the deadline, so
            neither a keep-alive just before it nor a silence after one
            stretches the attempt."""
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
                    # The live stream gets the open's own timeout back.
                    read_timeout(response, DEEPSEEK_SILENCE)
                    return data, ""
            except TimeoutError:
                why = f"no event in {time.monotonic() - began:.0f}s"
            except Exception as error:  # a reset: nothing was sent yet
                why = f"cut before an event: {error!r}"[:120]
            response.close()
            return None, why

        def _pass_deepseek_stream(self, request):
            """DeepSeek's stream for `request`, held until its first event and
            asked for again until then (see the module's notes). Records the
            attempts and their failures; returns why the stream was cut after
            it started, if it was."""
            # One deadline for the whole hold, from the request's arrival:
            # every wait below is capped at what is left of it.
            end = self._arrived + STREAM_BUDGET
            self._attempts = 0
            while True:
                self._attempts += 1
                response, status, why = self._open(
                    request, min(DEEPSEEK_SILENCE, end - time.monotonic())
                )
                if response is not None and status == 200:
                    deadline = min(time.monotonic() + DEEPSEEK_SILENCE, end)
                    start, why = self._first_event(response, deadline)
                    if start is not None:
                        return self._pass_live(response, start)
                elif response is not None and status not in SERVER_ERRORS:
                    # A refusal of the request itself: asking again cannot mend it.
                    self._pass(response, status)
                    return ""
                elif response is not None:
                    response.close()
                    why = str(status)
                self._failures.append(why)
                backoff = STREAM_BACKOFF[min(self._attempts, len(STREAM_BACKOFF)) - 1]
                # No attempt starts at or after the deadline, its backoff included.
                if self._attempts >= STREAM_ATTEMPTS or time.monotonic() + backoff >= end:
                    body = error_body(
                        f"DeepSeek failed {self._attempts} times; try again", "overloaded_error"
                    )
                    self._reply(529, body)
                    return ""
                time.sleep(backoff)

        def _pass_live(self, response, start):
            """Send DeepSeek's 200 stream from `start` (its bytes up to the
            first event) as it arrives. A stream DeepSeek breaks off (a reset,
            a timeout) or ends without `message_stop` gets an
            `overloaded_error` event. Returns why it was cut, if it was; a
            failed write to the client raises ClientGone."""
            with response:
                self._started = True
                self._status = 200
                self.send_response(200)
                for name, value in response.headers.items():
                    if name.lower() not in HOP:
                        self.send_header(name, value)
                self.send_header("Transfer-Encoding", "chunked")
                self._send(headers=True)
                chunk, tail, cut = start, b"", ""
                while chunk:
                    self._chunk(chunk)
                    self._sent += len(chunk)
                    tail = (tail + chunk)[-STREAM_TAIL:]
                    try:
                        chunk = response.read1(CHUNK)
                    except Exception as error:  # DeepSeek's side only
                        chunk, cut = b"", f"deepseek cut: {error!r}"
                if not ends_whole(tail):
                    cut = cut or "deepseek ended the stream without message_stop"
                    message = "DeepSeek cut the stream partway; try again"
                    event = b"event: error\ndata: " + error_body(message, "overloaded_error")
                    self._chunk(event + b"\n\n")
                self._send(b"0\r\n\r\n")
                return cut

        do_POST = _relay
        do_GET = _relay
        do_PUT = _relay
        do_PATCH = _relay
        do_DELETE = _relay

        def log_message(self, *_args):
            pass

    return Relay


def serve(settings):
    """A server for `settings`, bound and not yet serving."""
    server = ThreadingHTTPServer((settings["host"], settings["port"]), handler(settings))
    server.daemon_threads = True
    return server


def refusal(settings):
    """Why the relay must not start with `settings`, or None."""
    if not settings["key"]:
        return settings.get("key_missing") or "DEEPSEEK_API_KEY is not set"
    if not settings["upstream"]:
        return "no upstream; set MODEL_RELAY_UPSTREAM"
    # A bad MODEL_RELAY_EVERY_MODEL_AS is not refused here: an exit under
    # systemd's Restart=always would loop and take every worker's model
    # down. normalize_every_model_override() clears it with a warning.
    # Whoever reaches the relay spends the key, so it serves loopback only.
    if settings["host"] not in ("127.0.0.1", "::1", "[::1]", "localhost"):
        return f"refusing to listen on {settings['host']}; use 127.0.0.1"
    return None


EVERY_MODEL_AS_SHOWN = 80


def normalize_every_model_override(settings):
    """Clears a MODEL_RELAY_EVERY_MODEL_AS that names neither a deepseek-*
    model nor, with CCR_ANTHROPIC_URL set and a usable CCR key, a CCR model
    (else every gateway request would be refused 503), so the relay serves
    the normal route instead of exiting (and crash-looping under
    Restart=always). Returns the one-line warning to write, or None when
    the setting is empty or valid. The value shown is flattened to one line
    and at most EVERY_MODEL_AS_SHOWN characters."""
    value = settings["every_model_as"]
    if not value or value.startswith("deepseek-"):
        return None
    if is_ccr(value, settings) and ccr_ready(settings):
        return None
    settings["every_model_as"] = ""
    shown = "".join(c if c.isprintable() else "?" for c in value)
    if len(shown) > EVERY_MODEL_AS_SHOWN:
        shown = shown[: EVERY_MODEL_AS_SHOWN - 3] + "..."
    return (
        f"model-relay: MODEL_RELAY_EVERY_MODEL_AS names {shown!r}, not a "
        "deepseek-* model (nor a CCR model with CCR_ANTHROPIC_URL and a CCR key set); "
        "ignored, every model keeps its normal route"
    )


def not_dumpable():
    """Makes this process not dumpable (prctl PR_SET_DUMPABLE=0): another
    process of this user can no longer read its environment, where the
    key lives. A child it execs is dumpable again (the kernel resets the
    flag at execve), so nothing else changes. Best effort: a kernel without
    prctl leaves the relay as it was."""
    try:
        import ctypes

        ctypes.CDLL(None, use_errno=True).prctl(4, 0, 0, 0, 0)  # PR_SET_DUMPABLE
    except Exception:  # noqa: BLE001 - a relay must start whatever the kernel says
        pass


def main():
    not_dumpable()  # its memory (and, without a credential, its environment) holds the key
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
    every = settings["every_model_as"]
    others = (
        f"others to {'CCR' if is_ccr(every, settings) else deepseek} as {every}"
        if every
        else f"others to {upstream}"
    )
    prefixes = "|".join(settings["ccr_prefixes"])
    if not settings["ccr"]:
        ccr = f"{prefixes} refused (no CCR_ANTHROPIC_URL)"
    elif not settings["ccr_key"]:
        ccr = f"{prefixes} refused ({settings['ccr_key_missing']})"
    else:
        ccr = f"{prefixes} to {urllib.parse.urlsplit(settings['ccr']).hostname}"
    sys.stderr.write(
        f"model-relay: http://{settings['host']}:{server.server_port}/v1/ -> "
        f"deepseek-* to {deepseek}, {ccr}, {others}\n"
    )
    sys.stderr.flush()
    server.serve_forever()


if __name__ == "__main__":
    main()
