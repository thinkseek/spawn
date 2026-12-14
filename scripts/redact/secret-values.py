#!/usr/bin/env python3
"""Credential value collector and byte-span locator for value-based secret scans.

Stdlib only, module-only (exits 2 if executed directly; never prints a value).
Entrypoints:
  read(home, root="/") -> (values, missing, unreadable, accepted)
  read_named(home, root="/") -> ({value: {source_names}}, missing, unreadable, accepted)
  read_dead(home, root="/") -> {values only in RETIRED and marked dead}
  locate(home, root="/") -> metadata/spans/watch/probe dict (never values)
"""
import base64
import glob
import json
import os
import re
import sys
import urllib.parse

_REC = None
_CTX = None
_DERIVE = None
_STAT = None
_TRIED = None
_BARRIER = None
LOCATE_TRIES = 3

KV = [".local/share/spawn-rsi/spawn.env", ".config/spawn/r2.env", ".config/spawn/typesafe.env",
      ".hermes/.env", ".config/spawn/model-relay.env", ".config/spawn/r2-store.env"]
MIXED = [".config/spawn/gate-env"]
RETIRED = ".config/spawn/retired-values.env"
RETIRED_NOTE = " (retired)"
DEAD_PREFIX = "DEAD_"
WHOLE = [".config/spawn/test-database.url", ".config/spawn/backup.key",
         ".config/spawn/fleet-test-database.url", ".config/spawn/fleet-test-admin.pw"]
JSON_LEAVES = [".claude/.credentials.json"]

KEEP_DIR = "/run/keep"
KEEP = {"typesafe.api-key": ".config/spawn/typesafe.env",
        "deepseek.api-key": ".config/spawn/model-relay.env"}
WHOLE_ABSOLUTE = ["/data/tmp/ccd-pg/url", "/data/tmp/ccd-pg/pw"] + [KEEP_DIR + "/" + k for k in KEEP]
ACCEPTED_MISSING = {".hermes/.env", "/data/tmp/ccd-pg/url", "/data/tmp/ccd-pg/pw", RETIRED}
RENAMED = {".config/spawn/backup.key": ".config/spawn/backup.key.k1"}
MOVED_TO_KEEP = {rel: KEEP_DIR + "/" + k for k, rel in KEEP.items() if rel}
KEEP_STATIC_KV = {
    ".local/share/spawn-rsi/spawn.env": [KEEP_DIR + "/orb.spawn.env", KEEP_DIR + "/gcp-edge.spawn.env"],
    ".config/spawn/r2.env": [KEEP_DIR + "/spawn.r2.env"],
    ".config/spawn/r2-store.env": [KEEP_DIR + "/orb.spawn.r2-store.env"],
}
KEEP_STATIC_WHOLE = {
    ".config/spawn/backup.key": [KEEP_DIR + "/spawn.backup.key.k1", KEEP_DIR + "/spawn.backup.key.k2"],
}

NOT_SECRET = {"SPAWN_SERVE_OPEN_NETWORKS", "SPAWN_TMUX_SOCKET", "SPAWN_SERVE_ADDRESS",
              "SPAWN_JUDGE_MODEL", "SPAWN_JUDGE_URL", "SPAWN_MODEL_RELAY", "SPAWN_WORKSPACE_BACKEND"}
BUCKET_KEYS = {"SPAWN_R2_BUCKET", "R2_BUCKETS"}
BUCKET = re.compile(r"[a-z0-9][a-z0-9-]{1,61}[a-z0-9]")
PATH_KEY = re.compile(r"(_DIR|_PATH|_FILE|_ROOT|_BIN|_LOG|DIR)$")
NOT_SECRET_LEAF_URL = {"serverUrl", "authorizationServerUrl", "authServerMetadataUrl", "resourceMetadataUrl"}
NOT_SECRET_LEAF_NAME = {"serverName"}
PLAIN_URL = re.compile(r"https?://[^\s@?#]+")
PLAIN_NAME = re.compile(r"[A-Za-z0-9_.:-]{1,64}")
KEY_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,63}")
URL_PASSWORD = re.compile(r"://([^:/@\s]+):([^@\s]+)@")
PASSWORD_NOTE = " (the password inside its URL)"
SHORT_PASSWORD_AROUND = [("=", ""), ("='", "'"), ('="', '"'), (": ", ""), ('": "', '"'), ('":"', '"')]
SHORT_PASSWORD_NOTE = " (a short password inside its URL, looked for in its contexts: user:password@ and others)"

SETTINGS_ENV = [".claude/settings.json", ".claude/settings.local.json"]
SETTINGS_ENV_GLOBS = ["projects/.claude/settings*.json", "projects/*/.claude/settings*.json",
                      ".local/share/spawn-rsi/ws/*/.claude/settings*.json"]
SETTINGS_ENV_GLOBS_ABSOLUTE = ["/data/tmp/ccd/*/.claude/settings*.json"]
ACCEPTED_MISSING |= set(SETTINGS_ENV)

CREDENTIAL_WORDS = {"TOKEN", "KEY", "SECRET", "PASSWORD", "PASSWD", "PASS", "PWD", "AUTH",
                    "CREDENTIAL", "CREDENTIALS", "COOKIE", "APIKEY", "BEARER", "JWT", "SIGNATURE",
                    "PRIVATE", "SESSION", "DSN"}
CREDENTIAL_ENDINGS = ("PASSWORD", "PASSWD", "APIKEY", "SECRET", "TOKEN")
CREDENTIAL_NAME_ENDINGS = (("DATABASE", "URL"),)
NAME_WORDS = re.compile(r"[_.\-]+|(?<=[a-z0-9])(?=[A-Z])")
VALUE_PARTS = r"[\s=:,;?&/@\"']+"
MODEL_NAME = re.compile(r"[A-Za-z0-9_.:\[\]-]{1,64}")
URL_HOST = re.compile(r"://(?:[^/@\s?#]*@)?([^/:?#\s]+)")
FILE_NAME = re.compile(r".+\.(?:pem|crt|cer|json|jsonl|js|ts|py|sh|txt|log|toml|yaml|yml|conf|sock|so|tar|gz|zip|md)")
PATH_WORDS = {"PATH", "DIR", "FILE", "HOME", "CERTS"}
MAIL_WORDS = {"EMAIL", "MAIL", "AUTHOR", "COMMITTER"}
EMAIL = re.compile(r"(?<![:/\w.+-])[\w.+-]+@[\w-]+(?:\.[\w-]+)+(?![\w/-])")


def _name_words(name):
    return [w.upper() for w in NAME_WORDS.split(name) if w]


def _credential_name(name):
    return any(w in CREDENTIAL_WORDS or w.endswith(CREDENTIAL_ENDINGS) for w in _name_words(name))


def credential_name(name):
    """Whether a variable name is a credential name (includes *_DATABASE_URL)."""
    words = _name_words(name)
    return _credential_name(name) or any(tuple(words[-len(e):]) == e for e in CREDENTIAL_NAME_ENDINGS)


def _is_model_name(name, value):
    words = _name_words(name)
    return (bool(words) and words[-1] == "MODEL" and bool(MODEL_NAME.fullmatch(value))
            and not _token_shaped(value, r"[_.:\[\]-]"))


def _mail_name(name):
    return any(w in MAIL_WORDS for w in _name_words(name))


def _plain_host(host):
    plain = urllib.parse.unquote(host)
    if plain != host:
        return plain.startswith("/") and not _token_shaped(plain, r"/")
    return not _token_shaped(host, r"\.")


def _is_path_setting(name, value):
    words = _name_words(name)
    if not words or words[-1] not in PATH_WORDS or "://" in value:
        return False
    pieces = [p for p in value.split(":") if p]
    return bool(pieces) and all(p[0] in "/~.$" for p in pieces)


def _older_copies(home, rel):
    folder, base = os.path.split(rel)
    try:
        names = os.listdir(os.path.join(home, folder))
    except OSError:
        return []
    return sorted(os.path.join(folder, n) for n in names
                  if n.startswith(base) and n != base and os.path.isfile(os.path.join(home, folder, n)))


def _token_shaped(text, separators):
    return any(len(part) >= 16 and any(c.isdigit() for c in part) for part in re.split(separators, text))


def _is_path(v, key):
    return v.startswith("/") and (bool(key and PATH_KEY.search(key)) or os.path.lexists(v))


def _kv_value(value):
    v = value.strip()
    if v[:1] in ("'", '"'):
        close = v.find(v[0], 1)
        if close > 0:
            return v[1:close]
    return re.split(r"\s+#", v, maxsplit=1)[0]


def _add_credentials_only(vals, name, value, source):
    global _DERIVE
    bare = _kv_value(value)
    if _credential_name(name):
        _add(vals, bare, name, source, name)
    elif _is_model_name(name, bare) or _is_path_setting(name, bare):
        return
    else:
        _add_passwords(vals, bare, source, name)
        if URL_PASSWORD.search(bare):
            _add(vals, bare, name, source, name)
    hosts = {m.group(1) for m in URL_HOST.finditer(bare)}
    for part in re.split(VALUE_PARTS, EMAIL.sub(" ", bare) if _mail_name(name) else bare):
        if not _token_shaped(part, r"$^") or FILE_NAME.fullmatch(part):
            continue
        if part in hosts and _plain_host(part):
            continue
        _add(vals, part, None, source, name)
        plain = urllib.parse.unquote(part)
        if plain != part:
            _DERIVE = part
            try:
                _add(vals, plain, None, source, name)
            finally:
                _DERIVE = None


def _add(vals, v, key=None, source="", shown_key=""):
    v = v.strip().strip('"').strip("'")
    if _is_path(v, key):
        return
    if len(v) >= 8:
        vals.setdefault(v, set()).add((source, shown_key, False))
        _note(v, _place(v))
    _add_passwords(vals, v, source, shown_key)


def _add_passwords(vals, text, source, shown_key):
    for m in URL_PASSWORD.finditer(text):
        user, pw = m.group(1), m.group(2)
        if len(pw) >= 6:
            vals.setdefault(pw, set()).add((source, shown_key, True))
            _note(pw, _place(pw))
        elif len(user) + len(pw) >= 6:
            pair = (user + ":" + pw).encode("utf-8", "surrogateescape")
            shapes = [user + ":" + pw + "@", ":" + user + ":" + pw,
                      base64.b64encode(pair).decode("ascii").rstrip("=")]
            forms = [{"form": "pair", "pre": "", "post": "@"},
                     {"form": "pair", "pre": ":", "post": ""}, {"form": "b64"}]
            for word in ("PASSWORD", "Password", "password"):
                shapes += [word + before + pw + after for before, after in SHORT_PASSWORD_AROUND]
                forms += [{"form": "word", "pre": word + before, "post": after}
                          for before, after in SHORT_PASSWORD_AROUND]
            for k, shape in enumerate(shapes):
                vals.setdefault(shape, set()).add((source, shown_key, SHORT_PASSWORD_NOTE))
                if _REC is not None:
                    _note(shape, dict(forms[k], t="short", k=k, user=_place(user), pw=_place(pw)))


def _names(vals):
    def shown(source, key, password):
        ok = (bool(key) and bool(KEY_NAME.fullmatch(key)) and not _token_shaped(key, r"_")
              and not any(v in key for v in vals))
        note = PASSWORD_NOTE if password is True else (password or "")
        return source + (":" + key if ok else "") + note
    return {v: {shown(*where) for where in wheres} for v, wheres in vals.items()}


def _not_secret_leaf(key, node):
    if key in NOT_SECRET_LEAF_URL:
        if not PLAIN_URL.fullmatch(node):
            return False
        host, _, path = node.split("://", 1)[1].partition("/")
        return not any(_token_shaped(part, r"$^") for part in host.split(".") + path.split("/"))
    if key in NOT_SECRET_LEAF_NAME:
        return bool(PLAIN_NAME.fullmatch(node)) and not _token_shaped(node, r"[_.:-]")
    return False


def _leaves(node, vals, source, key="", ptr=(), path=""):
    if isinstance(node, dict):
        order = sorted(node)
        for name, child in node.items():
            _leaves(child, vals, source, name if isinstance(name, str) else "", ptr + (order.index(name),), path)
    elif isinstance(node, list):
        for index, child in enumerate(node):
            _leaves(child, vals, source, key, ptr + (index,), path)
    elif isinstance(node, str) and len(node) >= 16 and not _not_secret_leaf(key, node):
        _context(path, None, node, ptr)
        _add(vals, node, None, source, key)


class Unplaced(Exception):
    """locate() found a value whose place cannot be named or verified."""


class Unsettled(Unplaced):
    """locate() saw sources or watched directories change across all tries."""


def _barrier(point):
    if _BARRIER is not None:
        _BARRIER(point)


def _stamp(st):
    return (st.st_size, st.st_mtime_ns, st.st_dev, st.st_ino, st.st_ctime_ns)


def _context(path, number, text, ptr=None):
    global _CTX
    if _REC is not None:
        _CTX = {"path": path, "line": number, "ptr": list(ptr) if ptr is not None else None, "text": text}


def _span(text, start, end):
    try:
        return [len(text[:start].encode("utf-8", "surrogateescape")),
                len(text[:end].encode("utf-8", "surrogateescape"))]
    except UnicodeEncodeError:
        raise Unplaced("a value in text that is not bytes of the file") from None


def _place(x):
    if _REC is None:
        return None
    text = _CTX["text"] if _CTX else None
    if text is None:
        raise Unplaced("a value read outside any text")
    at = text.find(x)
    if at >= 0:
        return {"t": "raw", "span": _span(text, at, at + len(x))}
    if _DERIVE is not None:
        part_at = text.find(_DERIVE)
        plain = urllib.parse.unquote(_DERIVE)
        sub_at = plain.find(x)
        if part_at >= 0 and sub_at >= 0:
            return {"t": "pct", "span": _span(text, part_at, part_at + len(_DERIVE)),
                    "sub": _span(plain, sub_at, sub_at + len(x))}
    raise Unplaced("a value whose place in its source was not found")


def _note(value, place):
    if _REC is not None:
        where = {"path": _CTX["path"], "line": _CTX["line"], "ptr": _CTX["ptr"]}
        where.update(place)
        _REC.append((value, where))


def _short_name(shown):
    source, _, key = shown.split(" (", 1)[0].partition(":")
    return os.path.basename(source) + (":" + key if key else "")


def _reader_lines(data):
    return re.split(rb"\r\n|\r|\n|\0", data)


def _held(where, cache, stats):
    path = where["path"]
    if path not in cache:
        with open(path, "rb") as f:
            before = _stamp(os.fstat(f.fileno()))
            data = f.read()
            if before != stats.get(path) or _stamp(os.fstat(f.fileno())) != before:
                raise Unsettled("a source that is not the file collected")
            cache[path] = data
    data = cache[path]
    if where["ptr"] is None:
        base = _reader_lines(data)[where["line"]]
    else:
        node = json.loads(data.replace(b"\0", b"\n").decode("utf-8", "surrogateescape"))
        for index in where["ptr"]:
            node = node[sorted(node)[index]] if isinstance(node, dict) else node[index]
        if not isinstance(node, str):
            raise Unplaced("a pointer that does not name a string")
        base = node.encode("utf-8", "surrogateescape")

    def at(place):
        start, end = place["span"]
        if end > len(base):
            raise Unplaced("a span past its text")
        part = base[start:end]
        if place["t"] == "raw":
            return part
        plain = urllib.parse.unquote(part.decode("utf-8", "surrogateescape")).encode("utf-8", "surrogateescape")
        start, end = place["sub"]
        return plain[start:end]

    if where["t"] != "short":
        return at(where)
    user, pw = at(where["user"]), at(where["pw"])
    if where["form"] == "pair":
        return where["pre"].encode() + user + b":" + pw + where["post"].encode()
    if where["form"] == "b64":
        return base64.b64encode(user + b":" + pw).rstrip(b"=")
    return where["pre"].encode() + pw + where["post"].encode()


def _check_places(recorded, stats):
    cache = {}
    for value, where in recorded:
        try:
            held = _held(where, cache, stats)
        except Unplaced:
            raise
        except OSError:
            raise Unsettled("a source gone or unreadable since it was collected") from None
        except (LookupError, ValueError, TypeError):
            raise Unplaced("a place the reader cannot read") from None
        if held != value.encode("utf-8", "surrogateescape"):
            raise Unplaced("a place that does not hold its value as the reader reads it")


def _glob_watch(pattern):
    folder = os.path.dirname(pattern)
    parent, last = os.path.split(folder)
    if glob.has_magic(last):
        raise ValueError("a settings glob whose last directory part is a pattern")
    if not glob.has_magic(parent):
        return ([folder], []) if os.path.isdir(folder) else ([], [folder])
    parts = parent.split("/")
    if sum(1 for part in parts if glob.has_magic(part)) > 1:
        raise ValueError("a settings glob with more than one wildcard directory level")
    first = next(i for i, part in enumerate(parts) if glob.has_magic(part))
    base = "/".join(parts[:first]) or "/"
    probed = [os.path.join(d, last) for d in sorted(d for d in glob.glob(parent) if os.path.isdir(d))]
    return [base] + [p for p in probed if os.path.isdir(p)], probed


def _watch_set(home, root, tried):
    directories = {os.path.dirname(path) for path in tried}
    probed = set()
    patterns = ([os.path.join(home, p) for p in SETTINGS_ENV_GLOBS]
                + [os.path.join(root, p.lstrip("/")) for p in SETTINGS_ENV_GLOBS_ABSOLUTE])
    for pattern in patterns:
        watched, probes = _glob_watch(pattern)
        directories.update(watched)
        probed.update(probes)
    return sorted(directories), sorted(probed)


def _watch_stamps(directories, probed):
    watch = []
    for directory in directories:
        try:
            mtime = os.stat(directory).st_mtime_ns
        except OSError:
            mtime = None
        watch.append({"path": directory, "mtime_ns": mtime})
    return watch, [{"path": path, "exists": os.path.isdir(path)} for path in probed]


def _sources_hold(stats):
    for path, stamp in stats.items():
        try:
            if _stamp(os.stat(path)) != stamp:
                return False
        except OSError:
            return False
    return True


def _collect_placed(home, root):
    global _REC, _CTX, _STAT, _DERIVE, _TRIED
    _REC, _CTX, _STAT, _DERIVE, _TRIED = [], None, {}, None, set()
    try:
        vals, missing, unreadable, accepted, _ = _collect(home, root)
        return vals, missing, unreadable, accepted, _REC, _STAT, _TRIED
    finally:
        _REC, _CTX, _STAT, _DERIVE, _TRIED = None, None, None, None, None


def locate(home, root="/"):
    """Locate credential value spans, source stamps, and watch/probe state (never values)."""
    tried_before = set()
    for _ in range(LOCATE_TRIES):
        directories, probed = _watch_set(home, root, tried_before)
        watch, probe = _watch_stamps(directories, probed)
        try:
            vals, missing, unreadable, accepted, recorded, stats, tried = _collect_placed(home, root)
            _barrier("enumerated")
            if set(vals) - {v for v, _ in recorded}:
                raise Unplaced("a value that was not placed")
            _check_places(recorded, stats)
        except Unsettled:
            continue
        _barrier("checked")
        settled = ((directories, probed) == _watch_set(home, root, tried)
                   and (watch, probe) == _watch_stamps(directories, probed)
                   and _sources_hold(stats))
        tried_before = tried
        if settled:
            break
    else:
        raise Unsettled("the sources or their directories changed in each collection")
    names = _names(vals)
    entries, seen = [], set()
    for value, where in recorded:
        where = dict(where, name=_short_name(sorted(names[value])[0]))
        key = json.dumps(where, sort_keys=True)
        if key not in seen:
            seen.add(key)
            entries.append(where)

    def absolute(shown):
        return os.path.join(root, shown.lstrip("/")) if shown.startswith("/") else os.path.join(home, shown)

    return {"sources": [{"path": p, "size": s, "mtime_ns": m, "dev": d, "ino": i, "ctime_ns": c}
                        for p, (s, m, d, i, c) in sorted(stats.items())],
            "entries": entries, "missing": missing, "unreadable": unreadable, "accepted": accepted,
            "accepted_paths": [absolute(shown) for shown in accepted], "watch": watch, "probe": probe}


def read(home, root="/"):
    vals, missing, unreadable, accepted = read_named(home, root)
    return set(vals), missing, unreadable, accepted


def read_named(home, root="/"):
    vals, missing, unreadable, accepted, _ = _collect(home, root)
    return _names(vals), missing, unreadable, accepted


def read_dead(home, root="/"):
    vals, _, _, _, dead = _collect(home, root)
    retired = {RETIRED, *_older_copies(home, RETIRED)}
    return {v for v, wheres in vals.items()
            if all(source in retired and key in dead for source, key, _ in wheres)}


def _gave(vals, shown):
    return any(source == shown for wheres in vals.values() for source, _, _ in wheres)


def _iter_kv(got, path):
    for number, line in enumerate(got or []):
        _context(path, number, line)
        s = line.strip()
        if not s or s.startswith("#") or "=" not in s:
            continue
        key, value = s.split("=", 1)
        yield key, key.replace("export ", "").strip(), value


def _kv_source(vals, got, path, shown):
    for key, name, value in _iter_kv(got, path):
        if name in NOT_SECRET:
            continue
        bare = value.strip().strip('"').strip("'")
        if name in BUCKET_KEYS and bare and all(BUCKET.fullmatch(b.strip()) for b in bare.split(",")):
            continue
        _add(vals, _kv_value(value), name, shown, name)
        _add(vals, value, name, shown, name)
        _add_passwords(vals, key, shown, "")


def _collect(home, root):
    def under_root(path):
        return os.path.join(root, path.lstrip("/"))

    vals, missing, unreadable, accepted, dead = {}, [], [], [], set()

    def accept_missing(shown):
        missing.remove(shown)
        accepted.append(shown)

    def lines(path, shown, optional=False):
        if _TRIED is not None:
            _TRIED.add(path)
        if not os.path.lexists(path):
            if not optional:
                (accepted if shown in ACCEPTED_MISSING else missing).append(shown)
            return None
        try:
            with open(path, encoding="utf-8", errors="surrogateescape") as f:
                if _STAT is not None:
                    _STAT[path] = _stamp(os.fstat(f.fileno()))
                return re.split("[\n\0]", f.read())
        except OSError:
            unreadable.append(shown)
            return None

    def add_whole(path, shown, optional=False):
        for number, line in enumerate(lines(path, shown, optional=optional) or []):
            _context(path, number, line)
            _add(vals, line, None, shown, "")

    for rel in KV:
        p = os.path.join(home, rel)
        _kv_source(vals, lines(p, rel), p, rel)
    for keeps in KEEP_STATIC_KV.values():
        for keep in keeps:
            p = under_root(keep)
            _kv_source(vals, lines(p, keep, optional=True), p, keep)
    for rel, keep in MOVED_TO_KEEP.items():
        if rel in missing and os.path.isfile(under_root(keep)) and os.path.getsize(under_root(keep)) > 0:
            accept_missing(rel)
    for rel, keeps in KEEP_STATIC_KV.items():
        if rel in missing and any(_gave(vals, keep) for keep in keeps):
            accept_missing(rel)

    mixed_sources = ([older for rel in KV for older in _older_copies(home, rel)]
                     + [shown for rel in MIXED for shown in [rel] + _older_copies(home, rel)])
    for shown in mixed_sources:
        p = os.path.join(home, shown)
        for key, name, value in _iter_kv(lines(p, shown), p):
            _add_credentials_only(vals, name, value, shown)
            _add_passwords(vals, key, shown, "")

    retired_by_name = {}
    for shown in [RETIRED] + _older_copies(home, RETIRED):
        p = os.path.join(home, shown)
        for _, name, value in _iter_kv(lines(p, shown), p):
            if name.startswith(DEAD_PREFIX):
                if shown == RETIRED:
                    dead.add(name[len(DEAD_PREFIX):])
                continue
            bare = _kv_value(value).strip().strip('"').strip("'")
            retired_by_name.setdefault(name, set()).add(bare)
            if len(bare) >= 8:
                vals.setdefault(bare, set()).add((shown, name, RETIRED_NOTE))
                _note(bare, _place(bare))
            _add_passwords(vals, bare, shown, name)
    dead = {name for name in dead if len(retired_by_name.get(name, ())) == 1}

    settings = [(os.path.join(home, rel), rel) for rel in SETTINGS_ENV]
    for pattern in SETTINGS_ENV_GLOBS:
        settings += [(p, os.path.relpath(p, home)) for p in sorted(glob.glob(os.path.join(home, pattern)))]
    for pattern in SETTINGS_ENV_GLOBS_ABSOLUTE:
        settings += [(p, "/" + os.path.relpath(p, root)) for p in sorted(glob.glob(under_root(pattern)))]
    for path, shown in settings:
        got = lines(path, shown)
        if got is None:
            continue
        try:
            doc = json.loads("\n".join(got))
        except ValueError:
            unreadable.append(shown)
            continue
        env = doc.get("env") if isinstance(doc, dict) else None
        for name, value in (env.items() if isinstance(env, dict) else []):
            if isinstance(name, str) and isinstance(value, str):
                _context(path, None, value, (sorted(doc).index("env"), sorted(env).index(name)))
                _add_credentials_only(vals, name, value, shown)

    for rel in WHOLE:
        add_whole(os.path.join(home, rel), rel)
        if rel in RENAMED and rel in missing and os.path.isfile(os.path.join(home, RENAMED[rel])):
            accept_missing(rel)
        for older in _older_copies(home, rel):
            add_whole(os.path.join(home, older), older)
    for rel, keeps in KEEP_STATIC_WHOLE.items():
        for keep in keeps:
            add_whole(under_root(keep), keep, optional=True)
        if rel in missing and os.path.isfile(under_root(keeps[0])) and os.path.getsize(under_root(keeps[0])) > 0:
            accept_missing(rel)
    for path in WHOLE_ABSOLUTE:
        add_whole(under_root(path), path)
    for rel, keep in MOVED_TO_KEEP.items():
        if keep in missing and _gave(vals, rel):
            accept_missing(keep)
    for rel in JSON_LEAVES:
        p = os.path.join(home, rel)
        got = lines(p, rel)
        if got is not None:
            try:
                _leaves(json.loads("\n".join(got)), vals, rel, path=p)
            except ValueError:
                unreadable.append(rel)
    return vals, missing, unreadable, accepted, dead


if __name__ == "__main__":
    print("secret-values.py is a module: it has no command and writes no value anywhere (see its header)",
          file=sys.stderr)
    sys.exit(2)
