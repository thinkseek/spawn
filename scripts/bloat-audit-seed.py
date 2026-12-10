#!/usr/bin/env python3
"""Seed (SSD) semantic bloat auditor: deterministic evidence packet + one LLM verdict.

Static gates (check-code-health.py, web/scripts/checkDeadExports.mjs) catch size and
reference-count bloat. This asks Seed only what they cannot judge. --packet-only never
touches the network or the token file. The token is read from SPAWN_SEED_TOKEN_FILE and
used only in the Authorization header; it is never printed, logged or embedded in output.
"""
import argparse, importlib.util, json, os, re, subprocess, sys, urllib.error, urllib.request
from pathlib import Path

PACKET_CAP = 180 * 1024
CODE_PREFIX = ("crates/", "web/src/", "web/test/", "web/scripts/", "scripts/", "deploy/")
CODE_EXT = (".rs", ".ts", ".tsx", ".mjs", ".py", ".sh", ".sql")
PROMPT = """You are a strict anti-bloat reviewer for the spawn repository (Rust + TypeScript).
Static gates already enforce file sizes, suppression counts, dead exports and orphan files; do NOT repeat them.
Judge ONLY semantic bloat static rules cannot see, citing evidence from the packet:
- over-abstraction: single-caller wrappers, pass-through layers, needless traits/generics/config knobs
- semantic duplication: logic re-implemented instead of reusing an existing helper
- speculative or staged dead seams kept alive only by tests or #[allow]/#[expect]
- dead dual-track legacy shells kept beside their replacement
- synthetic test bloat: tests that pin implementation trivia or duplicate other tests
- AI-generated PR bloat: verbose scaffolding, restated comments, defensive code for impossible states
Evidence-only discipline: no finding without a file and symbol visible in the packet; prefer no finding to a guess.
Use confidence "high" only when deletion or inlining is clearly safe from the evidence shown.
Reply with ONLY one JSON object, no prose:
{"verdict":"pass"|"bloat_found","summary":"...","findings":[{"file":"...","line":0,"symbol":"...","category":"...","reason":"...","est_loc":0,"confidence":"high"|"medium"}]}"""


def git(root: Path, *args: str) -> str:
    return subprocess.check_output(["git", "-C", str(root), *args], stderr=subprocess.DEVNULL).decode("utf-8", "replace")


def code_file(p: str) -> bool:
    return p.startswith(CODE_PREFIX) and p.endswith(CODE_EXT)


def load_health():
    """Reuse the code-health checker's Rust masker and suppression counter (one source of truth)."""
    spec = importlib.util.spec_from_file_location("code_health", Path(__file__).resolve().parent / "check-code-health.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def bounded(chunks: list[tuple[str, str]], budget: int, per_file: int = 16000) -> dict[str, str]:
    out = {}
    for name, text in chunks:
        if budget <= 0: break
        cut = text[:min(per_file, budget)]
        out[name] = cut + ("\n... [truncated]" if len(cut) < len(text) else "")
        budget -= len(cut)
    return out


def diff_packet(root: Path, base: str, head: str) -> dict:
    rng, files, signals = f"{base}...{head}", [], {}
    for row in git(root, "diff", "--numstat", rng).splitlines():
        add, dele, path = row.split("\t", 2)
        a, d = (int(add), int(dele)) if add != "-" else (0, 0)
        files.append({"path": path, "added": a, "deleted": d, "net": a - d})
    files.sort(key=lambda f: (-f["net"], f["path"]))
    health, added_attrs = load_health(), []
    for line in git(root, "diff", "-U0", rng, "--", "*.rs").splitlines():
        if not line.startswith("+") or line.startswith("+++"): continue
        for m in health.RUST_ATTR.finditer(health.rust_mask(line[1:])):
            added_attrs.append(line[1:].strip()[:160])
            for sig, needles in health.RUST_SIGNALS.items():
                signals[sig] = signals.get(sig, 0) + any(n in m.group(1) for n in needles)
    code = [f["path"] for f in files if code_file(f["path"]) and f["added"]]
    hunks = [(p, git(root, "diff", "-U3", rng, "--", p)) for p in code]
    return {"mode": "diff", "base": base, "head": head, "net_added": sum(f["net"] for f in files),
            "files": files[:200], "added_rust_suppressions": signals, "added_suppression_lines": added_attrs[:60],
            "hunks": bounded(hunks, 140_000)}


def repo_packet(root: Path) -> dict:
    health = load_health()
    cfg = json.loads((root / "scripts" / "code-health-watch.json").read_text(encoding="utf-8"))
    watch, sizes, supp = cfg.get("large_files", {}), {}, []
    for p in (p for p in git(root, "ls-files", "-z").split("\0") if code_file(p)):
        fp = root / p
        if not fp.is_file(): continue
        src = fp.read_text("utf-8", "replace")
        sizes[p] = src.count("\n")
        if p.endswith(".rs"):
            c = health.rust_suppressions(src)
            if c["dead_or_unused"] or c["too_many_lines"]: supp.append((c["dead_or_unused"] * 3 + c["too_many_lines"], p, c, src))
    growing = sorted(({"path": p, "lines": sizes[p], "baseline": b, "delta": sizes[p] - b} for p, b in watch.items() if p in sizes),
                     key=lambda r: (-r["delta"], r["path"]))[:20]
    unwatched = sorted(({"path": p, "lines": n} for p, n in sizes.items() if n >= 1500 and p not in watch),
                       key=lambda r: (-r["lines"], r["path"]))[:25]
    supp.sort(key=lambda s: (-s[0], s[1]))
    excerpts = []
    for _, p, _, src in supp[:25]:
        lines, keep = src.splitlines(), []
        for i, ln in enumerate(lines):
            if re.search(r"#!?\[\s*(?:allow|expect)\s*\([^\]]*(?:dead_code|unused|too_many_lines)", ln):
                keep.append("\n".join(f"{j + 1}: {lines[j]}" for j in range(max(0, i - 1), min(len(lines), i + 4))))
        excerpts.append((p, "\n---\n".join(keep)))
    return {"mode": "repo", "head": git(root, "rev-parse", "HEAD").strip(), "code_files": len(sizes), "code_lines": sum(sizes.values()),
            "watched_growing": growing, "unwatched_large": unwatched,
            "suppression_hotspots": [{"path": p, **c} for _, p, c, _ in supp[:25]], "excerpts": bounded(excerpts, 120_000, 6000)}


def capped(packet: dict) -> str:
    """Serialize deterministically, dropping trailing excerpts/hunks until <= PACKET_CAP bytes."""
    key = "hunks" if packet["mode"] == "diff" else "excerpts"
    while True:
        text = json.dumps(packet, indent=1, sort_keys=True)
        if len(text.encode()) <= PACKET_CAP or not packet[key]: return text
        packet[key].pop(next(reversed(packet[key])))


def seed_request(base: str, token: str, path: str, body: dict | None = None) -> dict:
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(base.rstrip("/") + path, data=data, method="GET" if data is None else "POST", headers={
        "Authorization": f"Bearer {token}", "anthropic-version": "2023-06-01", "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=600) as resp: return json.load(resp)
    except urllib.error.HTTPError as exc:
        raise RuntimeError(f"seed {path}: HTTP {exc.code} {exc.reason}") from None
    except (urllib.error.URLError, TimeoutError, ValueError) as exc:
        raise RuntimeError(f"seed {path}: {type(exc).__name__}") from None


def pick_model(base: str, token: str) -> str:
    if os.environ.get("SPAWN_SEED_MODEL"): return os.environ["SPAWN_SEED_MODEL"]
    ids = sorted((m.get("id", "") for m in seed_request(base, token, "/v1/models").get("data", [])), reverse=True)
    for pred in (lambda i: i.startswith("model_api/seed-serving-dev-test"), lambda i: "seed-serving" in i):
        hit = [i for i in ids if pred(i)]
        if hit: return hit[0]
    raise RuntimeError("seed: no seed-serving model offered by /v1/models")


def parse_verdict(resp: dict) -> dict:
    text = "".join(b.get("text", "") for b in resp.get("content", []) if b.get("type") == "text").strip()
    text = re.sub(r"^```(?:json)?\s*|\s*```$", "", text)
    start, end = text.find("{"), text.rfind("}")
    if start < 0 or end < start: raise RuntimeError(f"seed: reply carried no JSON object (stop_reason={resp.get('stop_reason')})")
    res = json.loads(text[start:end + 1])
    if res.get("verdict") not in ("pass", "bloat_found") or not isinstance(res.get("findings", []), list):
        raise RuntimeError("seed: reply JSON missing a valid verdict/findings")
    res.setdefault("findings", [])
    return res


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Seed semantic bloat auditor")
    ap.add_argument("--mode", choices=("diff", "repo"), default="diff")
    ap.add_argument("--base", default="origin/main")
    ap.add_argument("--head", default="HEAD")
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    ap.add_argument("--output", type=Path)
    for opt in ("--packet-only", "--enforce", "--json"): ap.add_argument(opt, action="store_true")
    args = ap.parse_args(argv)
    root = args.root.resolve()
    try:
        packet = diff_packet(root, args.base, args.head) if args.mode == "diff" else repo_packet(root)
        text = capped(packet)
        if args.packet_only:
            print(text)
            if args.output: args.output.write_text(text + "\n", encoding="utf-8")
            return 0
        base = os.environ.get("SPAWN_SEED_BASE_URL", "https://super-relay.byted.org")
        token_file = os.environ.get("SPAWN_SEED_TOKEN_FILE", "/home/tiger/.local/state/spawn/secrets/ccr-super-relay.token")
        try: token = Path(token_file).read_text(encoding="utf-8").strip()
        except OSError: raise RuntimeError("seed: token file unreadable (SPAWN_SEED_TOKEN_FILE)") from None
        model = pick_model(base, token)
        resp = seed_request(base, token, "/v1/messages", {"model": model, "max_tokens": 32000, "system": PROMPT,
                                                           "messages": [{"role": "user", "content": text}]})
        res = parse_verdict(resp)
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as exc:
        print(f"bloat-audit-seed: {exc}", file=sys.stderr)
        return 2
    out = {"mode": args.mode, "model": model, "packet_bytes": len(text.encode()), **res}
    if args.json: print(json.dumps(out, indent=2))
    else:
        print(f"bloat-audit-seed: mode={args.mode} model={model} packet={out['packet_bytes']}B verdict={res['verdict']} findings={len(res['findings'])}")
        print(f"  {res.get('summary', '')}")
        for f in res["findings"]:
            print(f"  [{f.get('confidence')}] {f.get('file')}:{f.get('line')} {f.get('symbol')} ({f.get('category')}, ~{f.get('est_loc')} LOC) {f.get('reason')}")
    if args.output: args.output.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
    high = any(f.get("confidence") == "high" for f in res["findings"])
    return 1 if args.enforce and res["verdict"] == "bloat_found" and high else 0


if __name__ == "__main__":
    raise SystemExit(main())
