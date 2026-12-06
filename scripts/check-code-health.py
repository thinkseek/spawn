#!/usr/bin/env python3
"""Code-health watch (#380) and script risk observability (#386) checker."""
import argparse, ast, json, os, re, subprocess, sys
from pathlib import Path

WATCH_PREFIX = ("crates/", "scripts/", "deploy/", "web/src/")
WATCH_EXT = (".rs", ".sql", ".sh", ".py", ".ts", ".tsx")
HEREDOC_RE = re.compile(r"(?<!<)<<(-?)\s*\\?([\"']?)([A-Za-z_][A-Za-z0-9_-]*)\2(?=\s|$|[;&|)])")
STRICT_RE = re.compile(r"(?:^|[;&|(\s])set\s+(?:-[a-zA-Z]*[eu][a-zA-Z]*|-o\s+(?:errexit|nounset))\b")
TRAP_RE = re.compile(r"(?:^|[;&|(\s])trap\s+")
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


def analyze(root: Path) -> dict:
    """Run #380 large-file watch and #386 script risk checks under root."""
    cfg = json.loads((root / "scripts" / "code-health-watch.json").read_text(encoding="utf-8"))
    if not isinstance(cfg, dict): raise ValueError("config must be a JSON object")
    headroom, watch, libs, allow = cfg.get("headroom_lines", 1000), cfg.get("large_files", {}), cfg.get("shell_libs", []), cfg.get("allowlist", {})
    if (type(headroom) is not int or headroom < 0 or not isinstance(watch, dict) or not isinstance(libs, list) or not isinstance(allow, dict)
            or any(not isinstance(k, str) or type(v) is not int or v < 0 for k, v in watch.items()) or any(not isinstance(x, str) for x in libs)
            or any(not isinstance(k, str) or not isinstance(v, list) or any(not isinstance(r, str) for r in v) for k, v in allow.items())):
        raise ValueError("invalid schema in code-health-watch.json")
    shell_libs = set(libs)
    tracked = [p for p in subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"]).decode("utf-8", "replace").split("\0") if p]
    tset, seen_watch, rows, blocking, fired, sh_active, ack, sh_n, py_n = set(tracked), set(), [], [], {}, {}, 0, 0, 0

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
            elif n >= 2000: flag(p, 0, "large-file-unwatched", f"{n} >= 2000", False)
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
    for p, req in (("scripts/rsi/gate.sh", ("verdict", "host_fault", "main_red")), ("scripts/rsi/nightly.sh", ("verdict",))):
        if p in sh_active:
            if not TRAP_RE.search(sh_active[p]): flag(p, 1, "rsi-trap-missing", "missing trap handler")
            if any(t not in sh_active[p] for t in req): flag(p, 1, "gate-telemetry-missing", f"missing telemetry ({','.join(req)})")
    for p in sorted(set(watch) - seen_watch): flag(p, 0, "watch-entry-missing", "watched path missing", False)
    for p, rs in sorted(allow.items()):
        for r in rs:
            if r not in fired.get(p, ()): flag(p, 0, "allowlist-stale", f"unused rule {r}", False)
    for p in sorted(shell_libs - tset): flag(p, 0, "config-stale", "missing shell_lib", False)
    rows.sort(key=lambda r: (-r["lines"], r["path"]))
    return {"ok": not blocking, "headroom_lines": headroom, "large_files_watched": len(watch), "large_files": rows, "scripts_scanned": {"sh": sh_n, "py": py_n}, "acknowledged": ack, "findings": blocking}


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint for code-health watch and script risk checks."""
    ap = argparse.ArgumentParser(description="Code-health watch and script risk checker")
    for opt in ("--report", "--json", "--enforce"): ap.add_argument(opt, action="store_true")
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    args = ap.parse_args(argv)
    try: res = analyze(args.root.resolve())
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"code-health config/git error: {exc}", file=sys.stderr); return 2
    if args.json: print(json.dumps(res, indent=2))
    else:
        print(f"code-health: watched={res['large_files_watched']} headroom=+{res['headroom_lines']} sh={res['scripts_scanned']['sh']} py={res['scripts_scanned']['py']} ack={res['acknowledged']} blocking={len(res['findings'])}")
        for tag, items in (("top", res["large_files"][:5]), ("grow", [x for x in res["large_files"] if x["delta"] > 0][:5])):
            for r in items: print(f"  {tag:4s} {r['path']}: {r['lines']} ({r['delta']:+d}, rem {r['remaining']})")
        for f in res["findings"]: print(f"  FAIL {f['path']}:{f['line']} [{f['rule']}] {f['detail']}")
    return 1 if (args.enforce and not res["ok"]) else 0


if __name__ == "__main__":
    raise SystemExit(main())
