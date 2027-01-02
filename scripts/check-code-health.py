#!/usr/bin/env python3
"""Code-health watch (#380), script risk observability (#386), Rust ratchets and unused Cargo dep checker."""
from __future__ import annotations

import argparse, ast, collections, json, os, re, shlex, subprocess, sys
from pathlib import Path
from typing import NamedTuple

try:
    import tomllib
except ModuleNotFoundError:
    tomllib = None  # type: ignore[assignment]

WATCH_PREFIX = ("crates/", "scripts/", "deploy/", "web/src/")
WATCH_EXT = (".rs", ".sql", ".sh", ".bash", ".py", ".ts", ".tsx")
SHELL_BASENAMES = frozenset({"sh", "bash", "dash", "zsh", "ksh", "ash", "mksh", "yash"})
_ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
STRICT_RE = re.compile(r"(?:^|[;&|(\s])set\s+(?:-[a-zA-Z]*[eu][a-zA-Z]*|-o\s+(?:errexit|nounset))\b")
TRAP_RE = re.compile(r"(?:^|[;&|(\s])trap\s+")
# Rust lexer trigger candidates: comment starts and quote/char opens. A lone '/'
# (division/path) is intentionally absent: the hand scanner only acts on // and /*.
# One C-level scan enumerates candidates; the small state machine resolves each extent,
# replacing the original repeated full-alternation search (one regex search per token).
RUST_TRIG_RE = re.compile(r"//|/\*|\"|'")
RUST_WORD_RE = re.compile(r"\w")
# Blank every character except newlines (preserves line structure / indices-of-lines).
BLANK_KEEP_NL = re.compile(r"[^\n]")
# All attribute brackets stripped before matching field/variant shapes.
ATTR_BRACKETS = re.compile(r"#\[[^\]]*\]")
# `#[cfg(test)]` followed by any number of outer attributes then `mod name;`.
CFG_TEST_MOD = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]\s*(?:#\[[^\]]*\]\s*)*mod\s+(\w+)\s*;")
RUST_ATTR = re.compile(r"#!?\[\s*(?:allow|expect)\s*\(([^\]]*)\)\s*\]")
RUST_CFG_ATTR = re.compile(r"#!?\[\s*cfg_attr\s*\(([^\]]*)\]")
RUST_NESTED_ATTR = re.compile(r"\b(?:allow|expect)\s*\(([^)]*)\)")
RUST_SIGNALS = {"dead_or_unused": ("dead_code", "unused"), "too_many_lines": ("too_many_lines",), "too_many_arguments": ("too_many_arguments",)}
# ADT hygiene ratchets (CORE.md Rule #4): counted definitions, not #[allow] suppressions, so no needles.
ADT_SIGNALS = ("tagged_unit_variant", "bool_cartesian_struct")
RUST_SIGNALS.update(dict.fromkeys(ADT_SIGNALS, ()))
SERDE_TAG = re.compile(r"#\[\s*serde\s*\([^\]]*\btag\s*=[^\]]*\]")
CFG_TEST = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")  # outer only; INNER_CFG_TEST covers `#![cfg(test)]`
INNER_CFG_TEST = re.compile(r"\s*#!\[\s*cfg\s*\(\s*test\s*\)\s*\]")
ITEM_HEAD = re.compile(r"\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:(?:unsafe|async|const|extern)\s+)*(mod|struct|enum|fn|impl|trait|const|static|type|use|union)\b")
BOOL_FIELD = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?[A-Za-z_]\w*\s*:\s*(?:bool|Option\s*<\s*bool\s*>)\s*")
BARE_VARIANT = re.compile(r"[A-Za-z_]\w*(?:\s*=[^=].*)?")
STRUCT_HEAD = re.compile(r"\bstruct\s+[A-Za-z_]\w*")
WORD_RE = re.compile(r"\w+")
# Structural delimiters for linear brace matching / top-level comma splitting.
BRACE_RE = re.compile(r"[{}]")
TOP_DELIM_RE = re.compile(r"[,{}\[\]()]")
STALE_SHRINK = 200
COUPLING_DEBT_TRIGGER = 40.0
COUPLING_RADIUS_TRIGGER = 5.0
COUPLING_RADIUS_MIN_TOUCHES = 4
COUPLING_HEADROOM_TRIGGER = 150
COUPLING_HEADROOM_MIN_TOUCHES = 3
COUPLING_STATIC_FAN_TRIGGER = 6
COUPLING_STATIC_MIN_TOUCHES = 3
CRATE_REF_RE = re.compile(r"\bcrate\s*::\s*([A-Za-z_]\w*)")
PRUNE_DIRS = {".git", "target", "node_modules", "dist", ".venv", "__pycache__", ".cache"}
SHELL_COMMENT_RE = re.compile(r"""'(?:[^']*)'|"(?:\\.|[^"\\])*"|(?:^|(?<=[\s;|&]))#.*""")
SHELL_RULES = (
    # (name, pattern, literal anchors): the pattern can only match when one anchor occurs,
    # so the C regex is skipped entirely on the vast majority of lines.
    ("shell-rm-rf-unsafe", re.compile(r"\brm\s+(?:-[a-zA-Z]*[rR][a-zA-Z]*[fF]|-[a-zA-Z]*[fF][a-zA-Z]*[rR]|(?:-[rR]|--recursive)\s+(?:-[fF]|--force)|(?:-[fF]|--force)\s+(?:-[rR]|--recursive))\b"), ("rm",)),
    ("shell-eval", re.compile(r"(?:^|[;&|(\s])eval\s+"), ("eval",)),
    ("shell-pipe-download", re.compile(r"\b(?:curl|wget)\b[^|;\n]*\|\s*(?:sudo\s+)?(?:ba|da|z|k)?sh\b"), ("curl", "wget")),
    ("shell-xtrace-on", re.compile(r"(?:^|[;&|(\s])set\s+(?:-[a-zA-Z]*x[a-zA-Z]*|-o\s+xtrace)\b"), ("set",)),
    ("shell-caddy-reload", re.compile(r"\bsystemctl\s+reload\s+caddy\b"), ("caddy",)),
    ("shell-world-writable", re.compile(r"\bchmod\s+(?:-[A-Za-z]+\s+|--\s+)*0?(?:777|666)\b"), ("chmod",)),
)


def _ansi_c_decode(body: str) -> str | None:
    if re.search(r"\\(?:[^abefnrtvE\\'\"?0-7xuU]|$)", body): return None
    try: return ast.literal_eval("'" + body.replace(r"\e", r"\x1b").replace(r"\E", r"\x1b").replace(r"\?", "?") + "'")
    except (SyntaxError, ValueError): return None
def _normalize_shell_quotes(line: str) -> str:
    if "$'" not in line and '$"' not in line and "`" not in line: return line
    out, i, n, quote, bt = [], 0, len(line), "", False
    while i < n:
        ch = line[i]
        if quote == "'":
            out.append(ch); i += 1; quote = "" if ch == "'" else quote
        elif ch == "\\" and i + 1 < n:
            out.append(line[i:i + 2]); i += 2
        elif quote == '"':
            if ch == '"': quote = ""; out.append(ch); i += 1
            elif ch == "`": out.append('" ; '); quote = ""; bt = True; i += 1
            else: out.append(ch); i += 1
        elif ch in "'\"": quote = ch; out.append(ch); i += 1
        elif ch == "$" and i + 1 < n and line[i + 1] == "'":
            j = i + 2
            while j < n and line[j] != "'": j += 2 if line[j] == "\\" else 1
            if j >= n: out.append(line[i:]); break
            d = _ansi_c_decode(line[i + 2:j])
            out.append(shlex.quote(d) if d is not None else line[i:j + 1]); i = j + 1
        elif ch == "$" and i + 1 < n and line[i + 1] == '"':
            out.append('"'); quote = '"'; i += 2
        elif ch == "`":
            if bt: out.append(' ; "'); quote = '"'; bt = False
            else: out.append(" ; ")
            i += 1
        else: out.append(ch); i += 1
    return "".join(out)
def _shlex_tokens(line: str) -> list[str]:
    """Tokenize a shell command line (quotes/escapes resolved, ``<<`` in quotes kept literal)."""
    line = _normalize_shell_quotes(line)
    lex = shlex.shlex(line, posix=True, punctuation_chars=True)
    lex.whitespace_split = True
    lex.commenters = ""
    try:
        return list(lex)
    except ValueError:
        return line.split()


_REDIR_OPS = frozenset({"<", ">", ">>", "<<", "<<<", "<<-", "<&", ">&", ">|"})
_CMD_SEP_OPS = frozenset({";", ";;", "&&", "||", "&", "(", ")", "\n"})
_PIPE_OPS = frozenset({"|", "|&"})


def _heredoc_ops(tokens: list[str]) -> list[tuple[int, str, bool]]:
    """Return ``(token_index, delimiter, strip_tabs)`` per heredoc operator (``((..))`` excluded)."""
    ops: list[tuple[int, str, bool]] = []
    arith = 0
    i, n = 0, len(tokens)
    while i < n:
        tok = tokens[i]
        if tok == "((":
            arith += 1
        elif tok == "))" and arith:
            arith -= 1
        elif tok in ("<<", "<<-") and not arith:
            strip_tabs, j, delim = tok == "<<-", i + 1, ""
            if j < n:
                if tokens[j] == "-":
                    strip_tabs, j = True, j + 1
                    delim = tokens[j] if j < n else ""
                elif tokens[j].startswith("-") and len(tokens[j]) > 1:
                    strip_tabs, delim = True, tokens[j][1:]
                else:
                    delim = tokens[j]
            if delim:
                ops.append((i, delim, strip_tabs))
                i = j + 1
                continue
        i += 1
    return ops


def _redir_free_words(tokens: list[str]) -> list[str]:
    """Command words with redirections, their targets and fd prefixes removed."""
    words: list[str] = []
    i, n = 0, len(tokens)
    while i < n:
        tok = tokens[i]
        if tok in _REDIR_OPS:
            i += 2 if i + 1 < n else 1
            continue
        if tok.isdigit() and i + 1 < n and tokens[i + 1] in _REDIR_OPS:
            i += 1
            continue
        words.append(tok)
        i += 1
    return words


_SHELL_RESERVED = frozenset({"if", "then", "elif", "else", "while", "until", "do", "!", "{", "}"})
_SUDO_ARG_OPTS = frozenset({"-u", "-g", "-h", "-p", "-C", "-D", "-R", "-T", "-t", "-U", "-r", "-a", "--user", "--group", "--host", "--prompt", "--close-from", "--chdir", "--chroot", "--command-timeout", "--other-user", "--role", "--type"})


def _words_are_shell(words: list[str]) -> bool:
    """Whether a simple command runs shell code from stdin (sh/bash, source /dev/stdin)."""
    idx, n = 0, len(words)
    while idx < n:
        word = words[idx]
        if _ENV_ASSIGN_RE.match(word) or word in _SHELL_RESERVED:
            idx += 1
            continue
        base = word.rsplit("/", 1)[-1]
        if base == "sudo":
            idx += 1
            while idx < n and words[idx].startswith("-"):
                opt = words[idx]
                idx += 1
                if opt == "--":
                    break
                if opt in _SUDO_ARG_OPTS:
                    idx += 1
            continue
        if base == "env":
            idx += 1
            while idx < n:
                w = words[idx]
                if w == "--":
                    idx += 1
                    break
                if w in ("-u", "--unset", "-C", "--chdir"):
                    idx += 2
                    continue
                if w.startswith(("--unset=", "--chdir=")):
                    idx += 1
                    continue
                if w in ("-S", "--split-string") or w.startswith(("--split-string=", "-S")):
                    if w in ("-S", "--split-string"):
                        payload = words[idx + 1] if idx + 1 < n else ""
                    elif w.startswith("--split-string="):
                        payload = w.split("=", 1)[1]
                    else:
                        payload = w[2:]
                    return _words_are_shell(_redir_free_words(_shlex_tokens(payload)))
                if w.startswith("-") and w != "-":
                    idx += 1
                    continue
                break
            continue
        if base in ("timeout", "nice"):
            idx += 1
            opts = ("-s", "--signal", "-k", "--kill-after") if base == "timeout" else ("-n", "--adjustment")
            while idx < n and words[idx].startswith("-"):
                opt = words[idx]; idx += 1
                if opt == "--": break
                if opt in opts: idx += 1
            if base == "timeout" and idx < n: idx += 1  # duration
            continue
        if base in ("command", "builtin", "exec", "nohup", "time", "busybox"):
            idx += 1
            while idx < n and words[idx].startswith("-"):
                opt = words[idx]
                idx += 1
                if opt == "--":
                    break
                if base == "exec" and opt == "-a":
                    idx += 1
            continue
        if base in SHELL_BASENAMES:
            return True
        if base in ("source", "."):
            return any(a == "/dev/stdin" or a.startswith("/dev/fd/") or a.startswith("<(") for a in words[idx + 1:])
        return False
    return False


def _heredoc_is_shell(tokens: list[str], op_idx: int) -> bool:
    """Whether the heredoc at ``op_idx`` feeds shell code (its command or a downstream pipe)."""
    start, end = 0, len(tokens)
    for i, tok in enumerate(tokens):
        if tok in _CMD_SEP_OPS:
            if i < op_idx:
                start = i + 1
            elif i > op_idx:
                end = i
                break
    parts: list[list[str]] = []
    cur: list[str] = []
    for tok in tokens[start:end]:
        if tok in _PIPE_OPS:
            parts.append(cur); cur = []
        else:
            cur.append(tok)
    parts.append(cur)
    first = sum(1 for i in range(start, op_idx) if tokens[i] in _PIPE_OPS)
    return any(_words_are_shell(_redir_free_words(part)) for part in parts[first:])


def shell_lines(src: str) -> list[tuple[int, str, str, bool]]:
    """Return active (lineno, raw, code, is_body) tuples skipping comments and data heredocs.

    Heredoc bodies fed to a shell interpreter (``sh``/``bash`` directly, piped,
    wrapped in ``sudo``/``env -S``, redirection-first or ``source /dev/stdin``)
    are scanned as shell code with ``is_body=True``; data heredocs (cat, python,
    psql) are skipped. ``is_body`` keeps script-level strict-flag/trap checks on
    outer script lines only.
    """
    raw_lines = src.splitlines()
    out: list[tuple[int, str, str, bool]] = []
    pending: list[tuple[int, str, str]] = []
    heredocs: list[tuple[str, bool, bool]] = []
    body_start: int | None = None
    idx, total = 0, len(raw_lines)
    while idx < total:
        ln, raw = idx + 1, raw_lines[idx]
        idx += 1
        if heredocs:
            delim, tabs, scan_body = heredocs[0]
            if (raw.lstrip("\t") if tabs else raw) == delim:
                heredocs.pop(0)
                body_start = None
                continue
            if scan_body:
                code = raw if "#" not in raw else SHELL_COMMENT_RE.sub(lambda m: m.group(0) if m.group(0)[0] in "'\"" else "", raw)
                out.append((ln, raw, code, True))
            elif body_start is None:
                body_start = idx - 1
            continue
        code = raw if "#" not in raw else SHELL_COMMENT_RE.sub(lambda m: m.group(0) if m.group(0)[0] in "'\"" else "", raw)
        if code.endswith("\\") and (len(code) - len(code.rstrip("\\"))) % 2 == 1:
            # Shell continuation: drop the trailing backslash and join the next line.
            pending.append((ln, raw, code[:-1] if code.endswith("\\") else code))
            continue
        if pending:
            pending.append((ln, raw, code))
            logical = "".join(p[2] for p in pending)
            if "<<" in logical:
                tokens = _shlex_tokens(logical)
                for op_idx, delim, strip_tabs in _heredoc_ops(tokens):
                    heredocs.append((delim, strip_tabs, _heredoc_is_shell(tokens, op_idx)))
            out.extend((p[0], p[1], p[2], False) for p in pending)
            pending = []
            continue
        if "<<" in code:
            tokens = _shlex_tokens(code)
            for op_idx, delim, strip_tabs in _heredoc_ops(tokens):
                heredocs.append((delim, strip_tabs, _heredoc_is_shell(tokens, op_idx)))
        out.append((ln, raw, code, False))
    if body_start is not None:  # unterminated heredoc: fail closed, scan as code
        for ln, raw in enumerate(raw_lines[body_start:], start=body_start + 1):
            code = raw if "#" not in raw else SHELL_COMMENT_RE.sub(lambda m: m.group(0) if m.group(0)[0] in "'\"" else "", raw)
            out.append((ln, raw, code, True))
    for pln, praw, pcode in pending:
        out.append((pln, praw, pcode, False))
    return out


class TokenSpan(NamedTuple):
    """A blanked Rust token's half-open span in the original source, plus its kind."""

    start: int
    end: int
    kind: str  # line_comment | block_comment | raw_string | string | char


class RustScan(NamedTuple):
    """Result of scanning one Rust file: the newline-preserving mask and token spans.

    ``masked`` is the exact string every ratchet rule has always consumed; ``spans``
    records the comment/string regions in raw coordinates so a future linear lexer can
    replace the regex search loop behind ``scan_rust`` without touching rule logic.
    """

    raw: str
    masked: str
    spans: tuple[TokenSpan, ...] = ()


def _blank_keep_newlines(text: str) -> str:
    return BLANK_KEEP_NL.sub(" ", text)


def _blank_token(text: str) -> str:
    """Blank one lexed token. Single-line tokens are filled in C; multi-line ones keep LF."""
    if "\n" not in text:
        return " " * len(text)
    return _blank_keep_newlines(text)


_ASCII_WORD = bytes(int(chr(i).isalnum() or i == 95) for i in range(128))
def _is_word_char(ch: str) -> bool:
    if not ch: return False
    o = ord(ch)
    return bool(_ASCII_WORD[o]) if o < 128 else RUST_WORD_RE.match(ch) is not None


def scan_rust(src: str) -> RustScan:
    """Blank comments (nested /* */ too), strings and raw strings, keeping newlines.

    Linear trigger scanner: one ``//|/*|"|'`` regex pass enumerates candidate token starts and
    a small hand-written state machine resolves each extent. It is semantically identical
    to the original alternation loop (verified against it on the full tracked corpus, edge
    batteries and randomized fuzz) while avoiding a fresh full-alternation regex search per
    token. Each blanked token is recorded as a :class:`TokenSpan`.
    """
    n = len(src)
    out: list[str] = []
    spans: list[TokenSpan] = []
    pos = 0  # exclusive end of the last committed token / first unprocessed char
    for tm in RUST_TRIG_RE.finditer(src):
        j = tm.start()
        if j < pos:
            continue  # trigger inside an already-committed token
        c = src[j]
        if c == "/" and j + 1 < n and src[j + 1] == "/":
            e = src.find("\n", j + 2)
            e = n if e < 0 else e
            out.append(src[pos:j]); out.append(_blank_token(src[j:e]))
            spans.append(TokenSpan(j, e, "line_comment"))
            pos = e
        elif c == "/" and j + 1 < n and src[j + 1] == "*":
            depth, e = 1, j + 2
            while depth and e < n:
                two = src[e:e + 2]
                if two == "/*":
                    depth += 1; e += 2
                elif two == "*/":
                    depth -= 1; e += 2
                else:
                    e += 1
            out.append(src[pos:j]); out.append(_blank_token(src[j:e]))
            spans.append(TokenSpan(j, e, "block_comment"))
            pos = e
        elif c == '"':
            # Raw string? Walk back over the hashes immediately before the opening quote.
            k = j
            while k > 0 and src[k - 1] == "#":
                k -= 1
            start = -1
            if k > 0 and src[k - 1] == "r":
                rpos = k - 1
                bpos = rpos - 1 if rpos > 0 and src[rpos - 1] == "b" else -1
                if bpos >= 0:
                    if bpos == 0 or not _is_word_char(src[bpos - 1]):
                        start = bpos
                elif rpos == 0 or not _is_word_char(src[rpos - 1]):
                    start = rpos
            if start >= 0:
                hashes = src[k:j]
                q = src.find('"' + hashes, j + 1)
                e = n if q < 0 else q + 1 + len(hashes)
                out.append(src[pos:start]); out.append(_blank_token(src[start:e]))
                spans.append(TokenSpan(start, e, "raw_string"))
                pos = e
                continue
            # Plain (byte) string: optional b prefix; the lookbehind is at the prefix start.
            ts = j - 1 if j > 0 and src[j - 1] == "b" else j
            if ts == 0 or not _is_word_char(src[ts - 1]):
                e, ok = j + 1, False
                while e < n:
                    ch = src[e]
                    if ch == "\\":
                        e += 2; continue
                    if ch == '"':
                        e += 1; ok = True; break
                    e += 1
                if ok:
                    out.append(src[pos:ts]); out.append(_blank_token(src[ts:e]))
                    spans.append(TokenSpan(ts, e, "string"))
                    pos = e
        elif c == "'":
            ts = j - 1 if j > 0 and src[j - 1] == "b" else j
            if ts == 0 or not _is_word_char(src[ts - 1]):
                # Exactly one body char: an escaped pair (\. ) or one non \ ' LF char then '.
                e, ok = j + 1, False
                if e < n and src[e] == "\\":
                    e += 2
                    if e < n and src[e] == "'":
                        e += 1; ok = True
                elif e < n and src[e] not in ("\\", "'", "\n") and e + 1 < n and src[e + 1] == "'":
                    e += 2; ok = True
                if ok:
                    out.append(src[pos:ts]); out.append(_blank_token(src[ts:e]))
                    spans.append(TokenSpan(ts, e, "char"))
                    pos = e
    out.append(src[pos:])
    return RustScan(src, "".join(out), tuple(spans))


def rust_suppressions(masked: str) -> dict[str, int]:
    """Count #[allow|expect(..)] / #![..] and cfg_attr-nested attributes per bloat signal."""
    counts = dict.fromkeys(RUST_SIGNALS, 0)
    bodies = [m.group(1) for m in RUST_ATTR.finditer(masked)]
    for m in RUST_CFG_ATTR.finditer(masked):
        bodies.extend(n.group(1) for n in RUST_NESTED_ATTR.finditer(m.group(1)))
    for body in bodies:
        for sig, needles in RUST_SIGNALS.items(): counts[sig] += any(n in body for n in needles)
    return counts


def _brace_end(src: str, i: int) -> int:
    """Index of the `}` matching the `{` at src[i] (len(src) if unbalanced).

    Scans only brace positions via a C regex; depth arithmetic runs once per brace
    rather than once per source character, which matters for large cfg(test) bodies.
    """
    depth = 0
    for m in BRACE_RE.finditer(src, i):
        if m.group(0) == "{":
            depth += 1
        else:
            depth -= 1
        if depth == 0:
            return m.start()
    return len(src)


def _split_top(body: str) -> list[str]:
    """Split on commas at bracket depth 0 (fields/variants may nest braces, parens, brackets)."""
    out: list[str] = []
    depth, start = 0, 0
    for m in TOP_DELIM_RE.finditer(body):
        ch, pos = m.group(0), m.start()
        if ch in "{[(":
            depth += 1
        elif ch in "}])":
            depth -= 1
        elif ch == "," and depth == 0:
            out.append(body[start:pos])
            start = pos + 1
    out.append(body[start:])
    return out


def is_test_path(p: str) -> bool:
    """Rust test targets (integration `tests/` dirs, `tests.rs`, `*_tests.rs`) are not shipped code."""
    name = p.rsplit("/", 1)[-1]
    return "/tests/" in p or name == "tests.rs" or name.endswith("_tests.rs")


def rust_prod_mask(masked: str) -> str:
    """Blank each #[cfg(test)] module/item in already-masked source so test-only fixtures never count."""
    # Blanking is length-preserving, so every match coordinate stays valid against the
    # original string. Collect all ranges first (honouring the nesting guard) and rebuild
    # once: this copies each character once instead of re-copying the whole file per block.
    ranges: list[tuple[int, int]] = []
    end_pos = 0
    for m in CFG_TEST.finditer(masked):
        # A nested cfg(test) sits inside an already-blanked block: ITEM_HEAD's leading \s*
        # would skip past the blanked braces into the next real item, so ignore it outright.
        if m.start() < end_pos: continue
        h = ITEM_HEAD.match(masked, m.end())
        if not h: continue
        brace, semi = masked.find("{", h.end()), masked.find(";", h.end())
        if brace < 0: stop = semi + 1 if semi >= 0 else m.end()
        elif 0 <= semi < brace: stop = semi + 1
        else: stop = _brace_end(masked, brace) + 1
        ranges.append((m.start(), stop))
        end_pos = max(end_pos, stop)
    if not ranges:
        return masked
    parts: list[str] = []
    cursor = 0
    for start, stop in ranges:
        parts.append(masked[cursor:start])
        parts.append(_blank_keep_newlines(masked[start:stop]))
        cursor = stop
    parts.append(masked[cursor:])
    return "".join(parts)


def rust_adt(masked: str) -> dict[str, int]:
    """Count bare unit variants in serde(tag=..) enums and structs with >=3 bool/Option<bool> fields."""
    if "serde" not in masked and "bool" not in masked: return dict.fromkeys(ADT_SIGNALS, 0)
    s, out = rust_prod_mask(masked), dict.fromkeys(ADT_SIGNALS, 0)

    def bare(item: str) -> bool:
        if "#[" in item:
            item = ATTR_BRACKETS.sub("", item)
        return bool(BARE_VARIANT.fullmatch(item.strip()))

    for m in SERDE_TAG.finditer(s):
        h, b = ITEM_HEAD.match(s, m.end()), -1
        if h and h.group(1) == "enum": b = s.find("{", h.end())
        if b >= 0: out["tagged_unit_variant"] += sum(map(bare, _split_top(s[b + 1:_brace_end(s, b)])))
    if "bool" not in s: return out
    for m in STRUCT_HEAD.finditer(s):
        b = s.find("{", m.end())
        if b < 0 or 0 <= s.find(";", m.end()) < b: continue  # unit/tuple struct
        body = s[b + 1:_brace_end(s, b)]
        # Every BOOL_FIELD match contains the literal `bool`; skip the whole split/match
        # for the majority of structs that have no bool/Option<bool> field.
        if "bool" not in body: continue
        bool_fields = 0
        for f in _split_top(body):
            if "#[" in f:
                f = ATTR_BRACKETS.sub("", f)
            if BOOL_FIELD.fullmatch(f.strip()):
                bool_fields += 1
                if bool_fields >= 3:
                    out["bool_cartesian_struct"] += 1
                    break
    return out


def _strip_toml_comment(line: str) -> str:
    """Strip an unquoted `#` comment from one TOML line."""
    quote, esc = "", False
    for i, ch in enumerate(line):
        if quote:
            if quote == '"' and not esc and ch == "\\": esc = True; continue
            if ch == quote and not esc: quote = ""
            esc = False
        elif ch in ('"', "'"): quote = ch
        elif ch == "#": return line[:i]
    return line


def _cargo_deps_fallback(src: str) -> list[str]:
    """Minimal stdlib TOML parser for [dependencies] and [target.*.dependencies] on Python < 3.11."""
    deps: set[str] = set()
    in_deps, depth = False, 0
    for raw in src.splitlines():
        line = _strip_toml_comment(raw).strip()
        if not line: continue
        if depth == 0 and line.startswith("[") and not line.startswith("[[") and line.endswith("]"):
            hdr = line[1:-1].strip()
            in_deps = hdr == "dependencies" or (hdr.startswith("target.") and hdr.endswith(".dependencies"))
            continue
        if in_deps and depth == 0 and "=" in line:
            lhs = line.split("=", 1)[0].strip()
            head = lhs.split(".", 1)[0].strip()
            if len(head) >= 2 and head[0] == head[-1] and head[0] in ('"', "'"): head = head[1:-1]
            if head: deps.add(head)
        quote, esc = "", False
        for ch in line:
            if quote:
                if quote == '"' and not esc and ch == "\\": esc = True; continue
                if ch == quote and not esc: quote = ""
                esc = False
            elif ch in ('"', "'"): quote = ch
            elif ch in "{[": depth += 1
            elif ch in "}]": depth = max(0, depth - 1)
    return sorted(deps)


def cargo_deps(src: str) -> list[str]:
    """Return sorted unique [dependencies] and [target.*.dependencies] keys from Cargo.toml."""
    if tomllib is None:
        return _cargo_deps_fallback(src)
    data = tomllib.loads(src)
    deps = set(data["dependencies"]) if isinstance(data.get("dependencies"), dict) else set()
    targets = data.get("target")
    if isinstance(targets, dict):
        for cfg in targets.values():
            if isinstance(cfg, dict) and isinstance(cfg.get("dependencies"), dict):
                deps.update(cfg["dependencies"])
    return sorted(deps)


def dep_ident_used(blob: str, ident: str) -> bool:
    """Whether ``ident`` occurs as a whole ``\\w+`` token in masked crate source.

    Equivalent to ``ident in set(WORD_RE.findall(blob))`` but answers the single
    membership question with C-level ``str.find`` scans plus boundary checks, avoiding
    materializing ~1M word strings per run. Cargo dependency keys are word runs after
    ``-`` -> ``_``; unusual keys containing non-word chars fall back to the exact set.
    """
    if not ident:
        return False
    if all(_is_word_char(ch) for ch in ident):
        n, length, start = len(blob), len(ident), 0
        while True:
            i = blob.find(ident, start)
            if i < 0:
                return False
            before = blob[i - 1] if i > 0 else ""
            after = blob[i + length] if i + length < n else ""
            if not _is_word_char(before) and not _is_word_char(after):
                return True
            start = i + 1
    return ident in set(WORD_RE.findall(blob))


def _list_files(root: Path) -> list[str]:
    """git ls-files in a worktree; otherwise (a `git archive` export) a sorted walk skipping symlinks and generated dirs."""
    if (root / ".git").exists():
        return [p for p in subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"]).decode("utf-8", "replace").split("\0") if p]
    out = []
    for d, dirs, files in os.walk(root, followlinks=False):
        dirs[:] = sorted(x for x in dirs if x not in PRUNE_DIRS and not os.path.islink(os.path.join(d, x)))
        out += [Path(d, f).relative_to(root).as_posix() for f in sorted(files) if not os.path.islink(os.path.join(d, f))]
    return out


class SourceCache:
    """Per-:func:`analyze` cache of file bytes/text and Rust scans.

    A tracked file is consulted by the ``cfg(test)`` pre-pass, the line-count watch, the
    main rule scan and (for scripts) the shell/python parsers. Loading and masking each
    path at most once removes duplicate reads and the duplicate regex pass that used to
    run on every ``cfg(test)`` Rust file. All caches are private to one analysis run.
    """

    def __init__(self, root: Path) -> None:
        self.root = root
        self._bytes: dict[str, bytes] = {}
        self._text: dict[str, str] = {}
        self._rust: dict[str, RustScan] = {}

    def bytes(self, p: str) -> bytes:
        data = self._bytes.get(p)
        if data is None:
            data = (self.root / p).read_bytes()
            self._bytes[p] = data
        return data

    def text(self, p: str) -> str:
        text = self._text.get(p)
        if text is None:
            text = self.bytes(p).decode("utf-8", "replace")
            self._text[p] = text
        return text

    def newline_count(self, p: str) -> int:
        # UTF-8 continuation bytes never contain 0x0A, so this is exactly the
        # read_bytes().count(b"\n") the watch rows historically used.
        return self.bytes(p).count(b"\n")

    def rust_scan(self, p: str) -> RustScan:
        scan = self._rust.get(p)
        if scan is None:
            scan = scan_rust(self.text(p))
            self._rust[p] = scan
        return scan


def _module_key(path: str) -> str | None:
    """Map a tracked path to its coarse architectural module key for coupling analysis."""
    parts = path.split("/")
    if parts[0] == "crates" and len(parts) >= 4 and parts[2] == "src":
        return f"{parts[1]}::{parts[3].removesuffix('.rs')}"
    if parts[0] == "crates" and len(parts) >= 3:
        return f"{parts[1]}::{parts[2]}"
    if len(parts) >= 3 and parts[0] == "web" and parts[1] == "src":
        return f"web/src/{parts[2]}" if len(parts) >= 4 else "web/src"
    return parts[0] if parts[0] in ("scripts", "deploy") else None


def _is_coupling_test_path(path: str, test_only: set[str]) -> bool:
    name = path.rsplit("/", 1)[-1]
    return (
        path in test_only
        or "/__tests__/" in path
        or name.endswith((".test.ts", ".test.tsx", ".spec.ts", ".spec.tsx", "-test.py"))
        or (path.startswith(("scripts/", "deploy/")) and name.startswith("test-"))
    )


def _static_rust_coupling(
    crate_src: dict[str, list[str]], test_only: set[str], cache: SourceCache
) -> dict[str, dict[str, int]]:
    """Compute production-only Rust cross-module fan-in, fan-out, and cross-crate edges."""
    ws_idents = {c.replace("-", "_"): c for c in crate_src}
    known_mods = {
        m for files in crate_src.values() for p in files
        if p not in test_only and (m := _module_key(p)) is not None
    }
    ext_re = (
        re.compile(rf"(?<![A-Za-z0-9_:])({'|'.join(re.escape(k) for k in sorted(ws_idents))})\s*::\s*([A-Za-z_]\w*)")
        if ws_idents else None
    )
    out_edges: dict[str, set[str]] = collections.defaultdict(set)
    in_edges: dict[str, set[str]] = collections.defaultdict(set)
    cross_crates: dict[str, set[str]] = collections.defaultdict(set)
    for crate, files in crate_src.items():
        for p in files:
            if p in test_only or not (src_mod := _module_key(p)):
                continue
            prod = rust_prod_mask(cache.rust_scan(p).masked)
            for mod_name in CRATE_REF_RE.findall(prod):
                dst = f"{crate}::{mod_name}"
                if dst != src_mod and dst in known_mods:
                    out_edges[src_mod].add(dst); in_edges[dst].add(src_mod)
            if ext_re is not None:
                for dep_ident, seg in ext_re.findall(prod):
                    dep_crate = ws_idents[dep_ident]
                    if dep_crate == crate:
                        continue
                    cross_crates[src_mod].add(dep_crate)
                    cand = f"{dep_crate}::{seg}"
                    dst = cand if cand in known_mods else f"{dep_crate}::lib"
                    if dst != src_mod:
                        out_edges[src_mod].add(dst); in_edges[dst].add(src_mod)
    return {
        m: {
            "fan_in": len(in_edges.get(m, ())),
            "fan_out": len(out_edges.get(m, ())),
            "cross_crate_out": len(cross_crates.get(m, ())),
            "static_coupling": len(in_edges.get(m, ())) * len(out_edges.get(m, ())),
        }
        for m in known_mods | set(out_edges) | set(in_edges)
    }


def _git_cochange_commits(root: Path, window: int, git_dir: Path | None = None) -> list[list[str]]:
    if git_dir is not None:
        if not git_dir.exists():
            return []
        cmd = ["git", "--git-dir", str(git_dir), "log", "-n", str(window), "--no-merges", "--name-only", "--pretty=format:COMMIT:%H"]
    else:
        if not (root / ".git").exists():
            return []
        cmd = ["git", "-C", str(root), "log", "-n", str(window), "--no-merges", "--name-only", "--pretty=format:COMMIT:%H"]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        return []
    commits: list[list[str]] = []
    cur: list[str] = []
    for raw_line in proc.stdout.splitlines():
        line = raw_line.strip()
        if line.startswith("COMMIT:"):
            if cur: commits.append(cur)
            cur = []
        elif line and line.startswith(WATCH_PREFIX):
            cur.append(line)
    if cur: commits.append(cur)
    return commits


def analyze_coupling(
    root: Path,
    crate_src: dict[str, list[str]],
    test_only: set[str],
    rows: list[dict],
    cache: SourceCache,
    window: int = 100,
    git_dir: Path | None = None,
) -> dict:
    """Measure Coupling Complexity (static fan-in/out + co-change blast radius) and Compress-History triggers."""
    static = _static_rust_coupling(crate_src, test_only, cache)
    min_headroom: dict[str, int] = {}
    for r in rows:
        if (m := _module_key(r["path"])) is not None:
            min_headroom[m] = r["remaining"] if m not in min_headroom else min(min_headroom[m], r["remaining"])

    commits = _git_cochange_commits(root, window, git_dir=git_dir)
    touches, radius_sum, test_sum, xcrate_touches = (collections.Counter() for _ in range(4))
    pair_counts: collections.Counter[tuple[str, str]] = collections.Counter()
    cross_crate_commits = 0
    for files in commits:
        prod_files = [f for f in files if not _is_coupling_test_path(f, test_only)]
        test_count = len(files) - len(prod_files)
        mods = sorted({m for f in prod_files if (m := _module_key(f)) is not None})
        if not mods:
            continue
        is_xcrate = len({f.split("/")[1] for f in prod_files if f.startswith("crates/")}) >= 2
        cross_crate_commits += int(is_xcrate)
        for i, m in enumerate(mods):
            touches[m] += 1; radius_sum[m] += len(mods); test_sum[m] += test_count
            if is_xcrate: xcrate_touches[m] += 1
            for other in mods[i + 1:]:
                pair_counts[(m, other)] += 1

    modules, candidates = [], []
    zero_st = {"fan_in": 0, "fan_out": 0, "cross_crate_out": 0, "static_coupling": 0}
    for m in sorted(set(static) | set(touches) | set(min_headroom)):
        t = touches.get(m, 0)
        avg_r = round(radius_sum[m] / t, 2) if t else 0.0
        debt = round(t * avg_r, 1) if t else 0.0
        st = static.get(m, zero_st)
        hr = min_headroom.get(m)
        reasons = [
            tag for cond, tag in (
                (hr is not None and hr <= COUPLING_HEADROOM_TRIGGER and t >= COUPLING_HEADROOM_MIN_TOUCHES, "headroom_critical"),
                (debt >= COUPLING_DEBT_TRIGGER, "high_cochange_debt"),
                (t >= COUPLING_RADIUS_MIN_TOUCHES and avg_r >= COUPLING_RADIUS_TRIGGER, "high_blast_radius"),
                (st["fan_in"] >= COUPLING_STATIC_FAN_TRIGGER and st["fan_out"] >= COUPLING_STATIC_FAN_TRIGGER and t >= COUPLING_STATIC_MIN_TOUCHES, "high_static_coupling"),
            ) if cond
        ]
        entry = {
            "module": m, "touches": t, "avg_cochange_radius": avg_r, "cochange_debt": debt,
            "cross_crate_touches": xcrate_touches.get(m, 0),
            "test_cochange_ratio": round(test_sum[m] / t, 2) if t else 0.0,
            **st, "min_headroom": hr, "reasons": reasons,
        }
        modules.append(entry)
        if reasons: candidates.append(entry)
    modules.sort(key=lambda x: (-x["cochange_debt"], -x["static_coupling"], x["module"]))
    candidates.sort(key=lambda x: (-len(x["reasons"]), -x["cochange_debt"], -x["static_coupling"], x["module"]))
    return {
        "window_commits": window, "analyzed_commits": len(commits), "cross_crate_commits": cross_crate_commits,
        "compress_history_due": bool(candidates), "compress_candidates": candidates,
        "top_modules": modules[:15],
        "top_cochange_pairs": [{"a": a, "b": b, "commits": c} for (a, b), c in pair_counts.most_common(10)],
    }


def analyze(root: Path, *, include_coupling: bool = False, coupling_window: int = 100, git_dir: Path | None = None) -> dict:
    """Run #380 large-file watch and #386 script risk checks under root."""
    cfg = json.loads((root / "scripts" / "code-health-watch.json").read_text(encoding="utf-8"))
    if not isinstance(cfg, dict): raise ValueError("config must be a JSON object")
    headroom, watch, libs, allow = cfg.get("headroom_lines", 1000), cfg.get("large_files", {}), cfg.get("shell_libs", []), cfg.get("allowlist", {})
    caps = cfg.get("rust_ratchets", {})
    if not isinstance(caps, dict):
        raise ValueError("invalid rust_ratchets in code-health-watch.json")
    missing_caps = sorted(set(RUST_SIGNALS) - set(caps))
    unknown_caps = sorted(set(caps) - set(RUST_SIGNALS))
    if missing_caps or unknown_caps:
        raise ValueError(
            "invalid rust_ratchets in code-health-watch.json: "
            f"missing={missing_caps} unknown={unknown_caps}"
        )
    if any(type(v) is not int or v < 0 for v in caps.values()):
        raise ValueError("invalid rust_ratchets in code-health-watch.json")
    if (type(headroom) is not int or headroom < 0 or not isinstance(watch, dict) or not isinstance(libs, list) or not isinstance(allow, dict)
            or any(not isinstance(k, str) or type(v) is not int or v < 0 for k, v in watch.items()) or any(not isinstance(x, str) for x in libs)
            or any(not isinstance(k, str) or not isinstance(v, list) or any(not isinstance(r, str) for r in v) for k, v in allow.items())):
        raise ValueError("invalid schema in code-health-watch.json")
    shell_libs = set(libs)
    tracked = _list_files(root)
    cache = SourceCache(root)
    test_only = {p for p in tracked if p.endswith(".rs") and is_test_path(p)}
    for p in tracked:
        fp = root / p
        if not (p.endswith(".rs") and fp.is_file()) or p in test_only: continue
        raw = cache.text(p)
        if "cfg(test)" not in raw: continue
        src = cache.rust_scan(p).masked
        if INNER_CFG_TEST.match(src): test_only.add(p); continue
        base = p.rsplit("/", 1)[0] + "/" if p.rsplit("/", 1)[-1] in ("mod.rs", "lib.rs", "main.rs") else p[:-3] + "/"
        for name in CFG_TEST_MOD.findall(src):
            test_only.update({base + name + ".rs", base + name + "/mod.rs"})
    tset, seen_watch, rows, blocking, fired, sh_active, ack, sh_n, py_n = set(tracked), set(), [], [], {}, {}, 0, 0, 0
    rust, cargo_tomls, crate_src = dict.fromkeys(RUST_SIGNALS, 0), [], {}

    def flag(p: str, ln: int, r: str, d: str, allow_ok: bool = True) -> None:
        nonlocal ack
        if allow_ok: fired.setdefault(p, set()).add(r)
        if allow_ok and r in allow.get(p, ()): ack += 1; return
        blocking.append({"path": p, "line": ln, "rule": r, "detail": d})

    for p in tracked:
        fp = root / p
        if not fp.is_file(): continue
        if p.startswith(WATCH_PREFIX) and p.endswith(WATCH_EXT):
            n = cache.newline_count(p)
            if p in watch:
                seen_watch.add(p)
                base, limit = watch[p], watch[p] + headroom
                rows.append({"path": p, "lines": n, "baseline": base, "delta": n - base, "remaining": limit - n})
                if n > limit: flag(p, 0, "watch-max-exceeded", f"{n} > {limit}", False)
                if base - n >= STALE_SHRINK: flag(p, 0, "watch-baseline-stale", f"{n} is {base - n} below baseline {base}; lower it", False)
            elif n >= 2000: flag(p, 0, "large-file-unwatched", f"{n} >= 2000", False)
        if p.startswith("crates/") and p.endswith(".rs"):
            masked = cache.rust_scan(p).masked
            for sig, c in rust_suppressions(masked).items(): rust[sig] += c
            if p not in test_only:
                for sig, c in rust_adt(masked).items(): rust[sig] += c
            parts = p.split("/")
            if len(parts) >= 4 and parts[2] == "src":
                crate_src.setdefault(parts[1], []).append(p)
        elif p.startswith("crates/") and p.endswith("/Cargo.toml") and p.count("/") == 2:
            cargo_tomls.append(p)
        if not p.startswith(("scripts/", "deploy/")): continue
        if p.endswith((".sh", ".bash")):
            sh_n += 1
            src = cache.text(p)
            slines, first = shell_lines(src), src.partition("\n")[0]
            sh_active[p] = "\n".join(c for _ln, _raw, c, is_body in slines if not is_body)
            if p not in shell_libs and (os.access(fp, os.X_OK) or first.startswith("#!")) and not (
                    re.match(r"^#!.*\s-[a-zA-Z]*[eu]", first)
                    or any(STRICT_RE.search(c) for _ln, _raw, c, is_body in slines if not is_body)):
                flag(p, 1, "shell-strict-flags", "missing set -e/-u")
            for ln, raw, code, _is_body in slines:
                if "# risk-audit:" in raw: continue
                for rule, pat, anchors in SHELL_RULES:
                    if anchors and not any(a in code for a in anchors): continue
                    if pat.search(code): flag(p, ln, rule, raw.strip()[:80])
        elif p.endswith(".py"):
            py_n += 1
            src = cache.text(p)
            lines = src.splitlines()
            try: tree = ast.parse(src, filename=p)
            except SyntaxError as exc: flag(p, exc.lineno or 1, "python-syntax-error", str(exc)); continue
            for n in (x for x in ast.walk(tree) if isinstance(x, ast.ExceptHandler)):
                hdr = lines[n.lineno - 1]
                if n.type is None and "# risk-audit:" not in hdr: flag(p, n.lineno, "python-bare-except", hdr.strip()[:80])
                elif n.type is not None and len(n.body) == 1 and isinstance(n.body[0], ast.Pass):
                    ctx = hdr + "\n" + lines[n.body[0].lineno - 1]
                    if "# noqa" not in ctx and "# risk-audit:" not in ctx: flag(p, n.lineno, "python-except-pass", hdr.strip()[:80])
    for cargo in sorted(cargo_tomls):
        crate = cargo.split("/")[1]
        # All crate src masks are already cached from the main scan; join with a newline
        # (a non-word separator) so whole-token membership is identical to the per-file sets.
        blob = "\n".join(cache.rust_scan(p).masked for p in crate_src.get(crate, ()))
        for dep in cargo_deps((root / cargo).read_text("utf-8", "replace")):
            ident = dep.replace("-", "_")
            if not dep_ident_used(blob, ident):
                flag(cargo, 0, f"unused-cargo-dep:{dep}", f"{dep} ({ident}) not referenced in crates/{crate}/src/")
    for p, req in (("scripts/rsi/gate.sh", ("verdict", "host_fault", "main_red")), ("scripts/rsi/nightly.sh", ("verdict",))):
        if p in sh_active:
            if not TRAP_RE.search(sh_active[p]): flag(p, 1, "rsi-trap-missing", "missing trap handler")
            if any(t not in sh_active[p] for t in req): flag(p, 1, "gate-telemetry-missing", f"missing telemetry ({','.join(req)})")
    for p in sorted(set(watch) - seen_watch): flag(p, 0, "watch-entry-missing", "watched path missing", False)
    for p, rs in sorted(allow.items()):
        for r in rs:
            if r not in fired.get(p, ()): flag(p, 0, "allowlist-stale", f"unused rule {r}", False)
    for p in sorted(shell_libs - tset): flag(p, 0, "config-stale", "missing shell_lib", False)
    for sig, cap in sorted(caps.items()):
        if rust[sig] > cap: flag("crates/", 0, "rust-ratchet-exceeded", f"{sig}: {rust[sig]} > cap {cap}", False)
    rows.sort(key=lambda r: (-r["lines"], r["path"]))
    out = {"ok": not blocking, "headroom_lines": headroom, "large_files_watched": len(watch), "large_files": rows, "scripts_scanned": {"sh": sh_n, "py": py_n}, "acknowledged": ack,
           "rust_ratchets": {s: {"actual": rust[s], "cap": caps.get(s)} for s in RUST_SIGNALS}, "findings": blocking}
    if include_coupling:
        out["coupling"] = analyze_coupling(root, crate_src, test_only, rows, cache, window=coupling_window, git_dir=git_dir)
    return out


def ratchet_down(root: Path, res: dict) -> int:
    """Tighten large_files baselines and rust_ratchets caps in place to current actuals."""
    path = root / "scripts" / "code-health-watch.json"
    text, n = path.read_text(encoding="utf-8"), 0
    lowered = [(r["path"], r["lines"]) for r in res["large_files"] if r["delta"] < 0]
    lowered += [(s, v["actual"]) for s, v in res["rust_ratchets"].items() if v["cap"] is not None and v["actual"] < v["cap"]]
    for key, val in lowered:
        text, k = re.subn(rf'("{re.escape(key)}"\s*:\s*)\d+', rf"\g<1>{val}", text, count=1)
        n += k
    path.write_text(text, encoding="utf-8")
    return n


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint for code-health watch and script risk checks."""
    ap = argparse.ArgumentParser(description="Code-health watch and script risk checker")
    for opt in ("--report", "--json", "--enforce", "--ratchet-down", "--coupling"): ap.add_argument(opt, action="store_true")
    ap.add_argument("--coupling-window", type=int, default=100)
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    ap.add_argument("--git-dir", type=Path, default=None)
    args = ap.parse_args(argv)
    if not (1 <= args.coupling_window <= 2000):
        print("code-health config/git error: --coupling-window must be 1..=2000", file=sys.stderr); return 2
    gdir = args.git_dir.resolve() if args.git_dir is not None else None
    try: res = analyze(args.root.resolve(), include_coupling=args.coupling, coupling_window=args.coupling_window, git_dir=gdir)
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"code-health config/git error: {exc}", file=sys.stderr); return 2
    if args.ratchet_down:
        print(f"code-health: ratcheted down {ratchet_down(args.root.resolve(), res)} baseline(s)/cap(s)", file=sys.stderr)
        res = analyze(args.root.resolve(), include_coupling=args.coupling, coupling_window=args.coupling_window, git_dir=gdir)
    if args.json: print(json.dumps(res, indent=2))
    else:
        print(f"code-health: watched={res['large_files_watched']} headroom=+{res['headroom_lines']} sh={res['scripts_scanned']['sh']} py={res['scripts_scanned']['py']} ack={res['acknowledged']} blocking={len(res['findings'])}")
        for tag, items in (("top", res["large_files"][:5]), ("grow", [x for x in res["large_files"] if x["delta"] > 0][:5])):
            for r in items: print(f"  {tag:4s} {r['path']}: {r['lines']} ({r['delta']:+d}, rem {r['remaining']})")
        print("  rust " + " ".join(f"{s}={v['actual']}/{v['cap']}" for s, v in res["rust_ratchets"].items()))
        if "coupling" in res:
            cp = res["coupling"]
            print(f"  coupling commits={cp['analyzed_commits']}/{cp['window_commits']} cross_crate={cp['cross_crate_commits']} compress_due={cp['compress_history_due']} candidates={len(cp['compress_candidates'])}")
            for c in cp["compress_candidates"][:5]:
                hr = f" rem={c['min_headroom']}" if c["min_headroom"] is not None else ""
                print(f"    compress {c['module']}: debt={c['cochange_debt']} touches={c['touches']} radius={c['avg_cochange_radius']} fan={c['fan_in']}/{c['fan_out']} test_ratio={c['test_cochange_ratio']}{hr} [{','.join(c['reasons'])}]")
            for p in cp["top_cochange_pairs"][:5]:
                print(f"    pair     {p['a']} <-> {p['b']}: {p['commits']}")
        for f in res["findings"]: print(f"  FAIL {f['path']}:{f['line']} [{f['rule']}] {f['detail']}")
    return 1 if (args.enforce and not res["ok"]) else 0


if __name__ == "__main__":
    raise SystemExit(main())
