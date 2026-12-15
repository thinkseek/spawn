#!/usr/bin/env python3
"""Code-health watch (#380), script risk observability (#386), Rust ratchets and unused Cargo dep checker."""
from __future__ import annotations

import argparse, ast, json, os, re, subprocess, sys
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:
    tomllib = None  # type: ignore[assignment]

WATCH_PREFIX = ("crates/", "scripts/", "deploy/", "web/src/")
WATCH_EXT = (".rs", ".sql", ".sh", ".py", ".ts", ".tsx")
HEREDOC_RE = re.compile(r"(?<!<)<<(-?)\s*\\?([\"']?)([A-Za-z_][A-Za-z0-9_-]*)\2(?=\s|$|[;&|)])")
STRICT_RE = re.compile(r"(?:^|[;&|(\s])set\s+(?:-[a-zA-Z]*[eu][a-zA-Z]*|-o\s+(?:errexit|nounset))\b")
TRAP_RE = re.compile(r"(?:^|[;&|(\s])trap\s+")
# Rust lexer tokens to blank out: line/block comments, raw/byte/plain strings and char literals.
RUST_TOK = re.compile(r'//[^\n]*|/\*|(?<!\w)b?r(#*)"|(?<!\w)b?"(?:\\.|[^"\\])*"|(?<!\w)b?\'(?:\\.|[^\\\'\n])\'', re.S)
RUST_ATTR = re.compile(r"#!?\[\s*(?:allow|expect)\s*\(([^\]]*)\)\s*\]")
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
WORD_RE = re.compile(r"\w+")
STALE_SHRINK = 200
PRUNE_DIRS = {".git", "target", "node_modules", "dist", ".venv", "__pycache__", ".cache"}
SHELL_RULES = (
    ("shell-rm-rf-unsafe", re.compile(r"\brm\s+(?:-[a-zA-Z]*r[a-zA-Z]*f|-[a-zA-Z]*f[a-zA-Z]*r|-r\s+-f|-f\s+-r)\b")),
    ("shell-eval", re.compile(r"(?:^|[;&|(\s])eval\s+")),
    ("shell-pipe-download", re.compile(r"\b(?:curl|wget)\b[^|;\n]*\|\s*(?:sudo\s+)?(?:ba|da|z|k)?sh\b")),
    ("shell-xtrace-on", re.compile(r"(?:^|[;&|(\s])set\s+(?:-[a-zA-Z]*x[a-zA-Z]*|-o\s+xtrace)\b")),
    ("shell-caddy-reload", re.compile(r"\bsystemctl\s+reload\s+caddy\b")),
    ("shell-world-writable", re.compile(r"\bchmod\s+(?:-[A-Za-z]+\s+|--\s+)*0?(?:777|666)\b")),
)


def shell_lines(src: str) -> list[tuple[int, str, str]]:
    """Return active (lineno, raw, code) tuples skipping comments and heredocs."""
    out, delim, tabs = [], None, False
    for ln, raw in enumerate(src.splitlines(), 1):
        if delim is not None:
            if (raw.lstrip("\t") if tabs else raw) == delim: delim = None
            continue
        code = re.sub(r"(?:^|[\s;|&])#.*", "", raw)
        m = HEREDOC_RE.search(code)
        if m and not re.search(r"\(\([^)]*<<", code): tabs, delim = (m.group(1) == "-"), m.group(3)
        out.append((ln, raw, code))
    return out


def rust_mask(src: str) -> str:
    """Blank comments (nested /* */ too), strings and raw strings, keeping newlines."""
    out, i = [], 0
    while (m := RUST_TOK.search(src, i)):
        out.append(src[i:m.start()])
        if m.group(0) == "/*":
            depth, end = 1, m.end()
            while depth and end < len(src):
                two = src[end:end + 2]
                if two in ("/*", "*/"): depth, end = depth + (1 if two == "/*" else -1), end + 2
                else: end += 1
        elif m.group(1) is not None:
            k = src.find('"' + m.group(1), m.end())
            end = len(src) if k < 0 else k + 1 + len(m.group(1))
        else: end = m.end()
        out.append(re.sub(r"[^\n]", " ", src[m.start():end])); i = end
    return "".join(out) + src[i:]


def rust_suppressions(masked: str) -> dict[str, int]:
    """Count #[allow|expect(..)] / #![..] attributes per bloat signal in already-masked Rust source."""
    counts = dict.fromkeys(RUST_SIGNALS, 0)
    for m in RUST_ATTR.finditer(masked):
        for sig, needles in RUST_SIGNALS.items(): counts[sig] += any(n in m.group(1) for n in needles)
    return counts


def _brace_end(src: str, i: int) -> int:
    """Index of the `}` matching the `{` at src[i] (len(src) if unbalanced)."""
    depth = 0
    for j in range(i, len(src)):
        depth += (src[j] == "{") - (src[j] == "}")
        if depth == 0: return j
    return len(src)


def _split_top(body: str) -> list[str]:
    """Split on commas at bracket depth 0 (fields/variants may nest braces, parens, brackets)."""
    out, cur, depth = [], [], 0
    for c in body:
        depth += (c in "{[(") - (c in "}])")
        if c == "," and depth == 0: out.append("".join(cur)); cur = []
        else: cur.append(c)
    out.append("".join(cur))
    return out


def is_test_path(p: str) -> bool:
    """Rust test targets (integration `tests/` dirs, `tests.rs`, `*_tests.rs`) are not shipped code."""
    name = p.rsplit("/", 1)[-1]
    return "/tests/" in p or name == "tests.rs" or name.endswith("_tests.rs")


def rust_prod_mask(masked: str) -> str:
    """Blank each #[cfg(test)] module/item in already-masked source so test-only fixtures never count."""
    s, end_pos = masked, 0
    for m in CFG_TEST.finditer(s):
        # A nested cfg(test) sits inside an already-blanked block: ITEM_HEAD's leading \s*
        # would skip past the blanked braces into the next real item, so ignore it outright.
        if m.start() < end_pos: continue
        h = ITEM_HEAD.match(s, m.end())
        if not h: continue
        brace, semi = s.find("{", h.end()), s.find(";", h.end())
        if brace < 0: stop = semi + 1 if semi >= 0 else m.end()
        elif 0 <= semi < brace: stop = semi + 1
        else: stop = _brace_end(s, brace) + 1
        s = s[:m.start()] + re.sub(r"[^\n]", " ", s[m.start():stop]) + s[stop:]
        end_pos = max(end_pos, stop)
    return s


def rust_adt(masked: str) -> dict[str, int]:
    """Count bare unit variants in serde(tag=..) enums and structs with >=3 bool/Option<bool> fields."""
    s, out = rust_prod_mask(masked), dict.fromkeys(ADT_SIGNALS, 0)
    bare = lambda item: bool(BARE_VARIANT.fullmatch(re.sub(r"#\[[^\]]*\]", "", item).strip()))
    for m in SERDE_TAG.finditer(s):
        h, b = ITEM_HEAD.match(s, m.end()), -1
        if h and h.group(1) == "enum": b = s.find("{", h.end())
        if b >= 0: out["tagged_unit_variant"] += sum(map(bare, _split_top(s[b + 1:_brace_end(s, b)])))
    for m in re.finditer(r"\bstruct\s+[A-Za-z_]\w*", s):
        b = s.find("{", m.end())
        if b < 0 or 0 <= s.find(";", m.end()) < b: continue  # unit/tuple struct
        fields = [re.sub(r"#\[[^\]]*\]", "", f).strip() for f in _split_top(s[b + 1:_brace_end(s, b)])]
        out["bool_cartesian_struct"] += sum(bool(BOOL_FIELD.fullmatch(f)) for f in fields) >= 3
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


def _list_files(root: Path) -> list[str]:
    """git ls-files in a worktree; otherwise (a `git archive` export) a sorted walk skipping symlinks and generated dirs."""
    if (root / ".git").exists():
        return [p for p in subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"]).decode("utf-8", "replace").split("\0") if p]
    out = []
    for d, dirs, files in os.walk(root, followlinks=False):
        dirs[:] = sorted(x for x in dirs if x not in PRUNE_DIRS and not os.path.islink(os.path.join(d, x)))
        out += [Path(d, f).relative_to(root).as_posix() for f in sorted(files) if not os.path.islink(os.path.join(d, f))]
    return out


def analyze(root: Path) -> dict:
    """Run #380 large-file watch and #386 script risk checks under root."""
    cfg = json.loads((root / "scripts" / "code-health-watch.json").read_text(encoding="utf-8"))
    if not isinstance(cfg, dict): raise ValueError("config must be a JSON object")
    headroom, watch, libs, allow = cfg.get("headroom_lines", 1000), cfg.get("large_files", {}), cfg.get("shell_libs", []), cfg.get("allowlist", {})
    caps = cfg.get("rust_ratchets", {})
    if not isinstance(caps, dict) or any(k not in RUST_SIGNALS or type(v) is not int or v < 0 for k, v in caps.items()):
        raise ValueError("invalid rust_ratchets in code-health-watch.json")
    if (type(headroom) is not int or headroom < 0 or not isinstance(watch, dict) or not isinstance(libs, list) or not isinstance(allow, dict)
            or any(not isinstance(k, str) or type(v) is not int or v < 0 for k, v in watch.items()) or any(not isinstance(x, str) for x in libs)
            or any(not isinstance(k, str) or not isinstance(v, list) or any(not isinstance(r, str) for r in v) for k, v in allow.items())):
        raise ValueError("invalid schema in code-health-watch.json")
    shell_libs = set(libs)
    tracked = _list_files(root)
    test_only = {p for p in tracked if p.endswith(".rs") and is_test_path(p)}
    for p in tracked:
        fp = root / p
        if not (p.endswith(".rs") and fp.is_file()) or p in test_only: continue
        raw = fp.read_text("utf-8", "replace")
        if "cfg(test)" not in raw: continue
        src = rust_mask(raw)
        if INNER_CFG_TEST.match(src): test_only.add(p); continue
        base = p.rsplit("/", 1)[0] + "/" if p.rsplit("/", 1)[-1] in ("mod.rs", "lib.rs", "main.rs") else p[:-3] + "/"
        for name in re.findall(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]\s*(?:#\[[^\]]*\]\s*)*mod\s+(\w+)\s*;", src):
            test_only.update({base + name + ".rs", base + name + "/mod.rs"})
    tset, seen_watch, rows, blocking, fired, sh_active, ack, sh_n, py_n = set(tracked), set(), [], [], {}, {}, 0, 0, 0
    rust, cargo_tomls, crate_idents = dict.fromkeys(RUST_SIGNALS, 0), [], {}

    def flag(p: str, ln: int, r: str, d: str, allow_ok: bool = True) -> None:
        nonlocal ack
        if allow_ok: fired.setdefault(p, set()).add(r)
        if allow_ok and r in allow.get(p, ()): ack += 1; return
        blocking.append({"path": p, "line": ln, "rule": r, "detail": d})

    for p in tracked:
        fp = root / p
        if not fp.is_file(): continue
        if p.startswith(WATCH_PREFIX) and p.endswith(WATCH_EXT):
            n = fp.read_bytes().count(b"\n")
            if p in watch:
                seen_watch.add(p)
                base, limit = watch[p], watch[p] + headroom
                rows.append({"path": p, "lines": n, "baseline": base, "delta": n - base, "remaining": limit - n})
                if n > limit: flag(p, 0, "watch-max-exceeded", f"{n} > {limit}", False)
                if base - n >= STALE_SHRINK: flag(p, 0, "watch-baseline-stale", f"{n} is {base - n} below baseline {base}; lower it", False)
            elif n >= 2000: flag(p, 0, "large-file-unwatched", f"{n} >= 2000", False)
        if p.startswith("crates/") and p.endswith(".rs"):
            masked = rust_mask(fp.read_text("utf-8", "replace"))
            for sig, c in rust_suppressions(masked).items(): rust[sig] += c
            if p not in test_only:
                for sig, c in rust_adt(masked).items(): rust[sig] += c
            parts = p.split("/")
            if len(parts) >= 4 and parts[2] == "src":
                crate_idents.setdefault(parts[1], set()).update(WORD_RE.findall(masked))
        elif p.startswith("crates/") and p.endswith("/Cargo.toml") and p.count("/") == 2:
            cargo_tomls.append(p)
        if not p.startswith(("scripts/", "deploy/")): continue
        if p.endswith(".sh"):
            sh_n += 1
            src = fp.read_text("utf-8", "replace")
            slines, first = shell_lines(src), src.partition("\n")[0]
            sh_active[p] = "\n".join(c for _, _, c in slines)
            if p not in shell_libs and (os.access(fp, os.X_OK) or first.startswith("#!")) and not (
                    re.match(r"^#!.*\s-[a-zA-Z]*[eu]", first) or any(STRICT_RE.search(c) for _, _, c in slines)):
                flag(p, 1, "shell-strict-flags", "missing set -e/-u")
            for ln, raw, code in slines:
                if "# risk-audit:" in raw: continue
                for rule, pat in SHELL_RULES:
                    if pat.search(code): flag(p, ln, rule, raw.strip()[:80])
        elif p.endswith(".py"):
            py_n += 1
            src = fp.read_text("utf-8", "replace")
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
        idents = crate_idents.get(crate, ())
        for dep in cargo_deps((root / cargo).read_text("utf-8", "replace")):
            ident = dep.replace("-", "_")
            if ident not in idents:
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
    return {"ok": not blocking, "headroom_lines": headroom, "large_files_watched": len(watch), "large_files": rows, "scripts_scanned": {"sh": sh_n, "py": py_n}, "acknowledged": ack,
            "rust_ratchets": {s: {"actual": rust[s], "cap": caps.get(s)} for s in RUST_SIGNALS}, "findings": blocking}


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
    for opt in ("--report", "--json", "--enforce", "--ratchet-down"): ap.add_argument(opt, action="store_true")
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    args = ap.parse_args(argv)
    try: res = analyze(args.root.resolve())
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"code-health config/git error: {exc}", file=sys.stderr); return 2
    if args.ratchet_down:
        print(f"code-health: ratcheted down {ratchet_down(args.root.resolve(), res)} baseline(s)/cap(s)", file=sys.stderr)
        res = analyze(args.root.resolve())
    if args.json: print(json.dumps(res, indent=2))
    else:
        print(f"code-health: watched={res['large_files_watched']} headroom=+{res['headroom_lines']} sh={res['scripts_scanned']['sh']} py={res['scripts_scanned']['py']} ack={res['acknowledged']} blocking={len(res['findings'])}")
        for tag, items in (("top", res["large_files"][:5]), ("grow", [x for x in res["large_files"] if x["delta"] > 0][:5])):
            for r in items: print(f"  {tag:4s} {r['path']}: {r['lines']} ({r['delta']:+d}, rem {r['remaining']})")
        print("  rust " + " ".join(f"{s}={v['actual']}/{v['cap']}" for s, v in res["rust_ratchets"].items()))
        for f in res["findings"]: print(f"  FAIL {f['path']}:{f['line']} [{f['rule']}] {f['detail']}")
    return 1 if (args.enforce and not res["ok"]) else 0


if __name__ == "__main__":
    raise SystemExit(main())
