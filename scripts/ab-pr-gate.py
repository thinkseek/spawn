#!/usr/bin/env python3
"""Spawn A/B PR Gate + Meta-Eval / Gain-Ledger / Trigger modes.
Runs L1 contract_hygiene -> L1.5 static_audit -> L2 scoped_build -> L3 paired_ab and hosts
``--meta-eval`` (frozen corpus conservation), ``--ledger-report`` (``--reconcile-e2e``) and
``--check-trigger``. Stdlib-only; argv lists only (bench cmds shlex.split); no shell=True.
"""
from __future__ import annotations
import argparse, hashlib, json, math, os, re, shlex, shutil, subprocess, sys, tempfile, time
from datetime import datetime, timezone
from pathlib import Path
MARKER = "<!-- spawn-ab-pr-gate -->"
REGISTRY = "docs/feature-map/registry.json"
CORPUS_DIR = "evals/ab-gate-calibration"
CORPUS, SUMS, LEDGER = CORPUS_DIR + "/corpus.json", CORPUS_DIR + "/SHA256SUMS", CORPUS_DIR + "/ledger.jsonl"
DOCS_PY, HEALTH_PY = "scripts/check-docs.py", "scripts/check-code-health.py"
R1, R15, R2, R3, ROK = 10, 20, 40, 60, 100
LOC_REVIEW, LOC_REDLINE = 500, 1500
IMPROVED_AT, REGRESSED_AT, DEFAULT_MAX_PROD_NET = 1.05, 0.95, 450
ENV_RE = re.compile(r"SPAWN_TEST_[A-Z0-9_]+")
CFG_TEST_RE = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")
TRAILER_RE = re.compile(r"(?im)^co-authored-by:")
HUNK_RE = re.compile(r"(?m)^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")
# --- process / git --------------------------------------------------------- #
def run(argv, cwd=None, timeout=None):
    """Run one argv list; return rc/out/err and wall ms (never raises)."""
    t0 = time.perf_counter()
    try:
        p = subprocess.run([str(a) for a in argv], cwd=cwd, capture_output=True, text=True, timeout=timeout, check=False)
        rc, out, err = p.returncode, p.stdout, p.stderr
    except subprocess.TimeoutExpired as e:
        rc, out, err = 124, e.stdout or "", (e.stderr or "") + "\n[timed out]"
    except OSError as e:
        rc, out, err = 127, "", str(e)
    if isinstance(out, bytes): out = out.decode("utf-8", "replace")
    if isinstance(err, bytes): err = err.decode("utf-8", "replace")
    return {"rc": rc, "out": out or "", "err": err or "", "ms": int((time.perf_counter() - t0) * 1000)}
def git(root, *args, timeout=None): return run(["git", "-C", str(root), *args], timeout=timeout)
def glines(root, *args):
    r = git(root, *args)
    return r["out"].splitlines() if r["rc"] == 0 else []
def iso_now(): return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
def ms_txt(ms): return f"{ms} ms" if ms < 1000 else f"{ms / 1000:.2f} s"
def tmp_dir(prefix): return tempfile.mkdtemp(prefix=prefix, dir=os.environ.get("TMPDIR") or None)
def table(headers, rows):
    """Compact GFM table builder."""
    return ["| " + " | ".join(headers) + " |", "|" + "---|" * len(headers)] + [ "| " + " | ".join(str(c) for c in row) + " |" for row in rows]
# --- registry glob semantics (mirror check-docs.py) ------------------------ #
def glob_match(pattern, path):
    """Small ``**``/``*``/``?`` matcher for registry exclusion patterns."""
    pattern, path = pattern.rstrip("/"), path.rstrip("/")
    rx, i = ["^"], 0
    while i < len(pattern):
        c = pattern[i]
        if c == "*" and i + 1 < len(pattern) and pattern[i + 1] == "*":
            i += 2
            if i < len(pattern) and pattern[i] == "/": i += 1; rx.append("(?:.*/)?")
            else: rx.append(".*")
        elif c == "*": rx.append("[^/]*"); i += 1
        elif c == "?": rx.append("[^/]"); i += 1
        else: rx.append(re.escape(c)); i += 1
    rx.append("$")
    return re.match("".join(rx), path) is not None
def load_registry(root):
    p = root / REGISTRY
    if not p.is_file(): return None
    try: data = json.loads(p.read_text(encoding="utf-8"))
    except (OSError, ValueError): return None
    reg = {f for feat in data.get("features", []) if isinstance(feat, dict) for f in (feat.get("files") or []) if isinstance(f, str)}
    bd = data.get("boundary") if isinstance(data.get("boundary"), dict) else {}
    ex = [e["pattern"] for e in bd.get("exclusions", []) if isinstance(e, dict) and isinstance(e.get("pattern"), str)]
    return {"registered": reg, "exclusions": ex}
def excluded(rel, pats): return any(glob_match(p, rel) for p in pats)
# --- changed files + production/test LOC split ---------------------------- #
def _diff_names(root, base, ac=False):
    filt = ["--diff-filter=AC"] if ac else []
    out = set()
    for args in (["diff", "--name-only", *filt, f"{base}...HEAD"], ["diff", "--name-only", *filt], ["diff", "--cached", "--name-only", *filt], ["ls-files", "--others", "--exclude-standard"]):
        out.update(glines(root, *args))
    return sorted(f for f in out if f)
def changed(root, base): return _diff_names(root, base)
def added_copied(root, base): return _diff_names(root, base, True)
def added_line_numbers(root, base, rel):
    """Added-side line numbers vs base; None = unknown/new -> scan every line."""
    if git(root, "ls-files", "--error-unmatch", "--", rel)["rc"] != 0: return None
    if git(root, "cat-file", "-e", f"{base}:{rel}")["rc"] != 0: return None
    r = git(root, "diff", "--unified=0", "--no-color", base, "--", rel)
    if r["rc"] != 0: return None
    added = set()
    for m in HUNK_RE.finditer(r["out"]):
        added.update(range(int(m.group(1)), int(m.group(1)) + (int(m.group(2)) if m.group(2) else 1)))
    return added

def is_test_rust(rel):
    n = rel.rsplit("/", 1)[-1]
    return "/tests/" in rel or n == "tests.rs" or n.endswith("_tests.rs")

def is_non_prod(rel):
    """Docs/evals/tests/data-manifests are non-production for the LOC cap."""
    n = rel.rsplit("/", 1)[-1]
    if rel.startswith(("docs/", "evals/")) or rel.startswith("tests/") or "/tests/" in rel: return True
    if n == "tests.rs" or n.endswith("_tests.rs"): return True
    if n.startswith("test-") and n.endswith(".sh"): return True
    if n.endswith("-test.py") or n.endswith(".md"): return True
    return n in ("registry.json", "SHA256SUMS", "ledger.jsonl")

def diff_stats(root, base):
    ins = dele = pins = pdel = tins = tdel = files = 0
    for line in git(root, "diff", "--numstat", base)["out"].splitlines():
        p = line.split("\t")
        if len(p) < 3: continue
        files += 1
        if p[0].isdigit() and p[1].isdigit():  # binary numstat is '-'
            i, d = int(p[0]), int(p[1]); ins += i; dele += d
            if is_non_prod(p[2]): tins += i; tdel += d
            else: pins += i; pdel += d
    net, pnet, tnet = ins - dele, pins - pdel, tins - tdel
    return {"files_changed": files, "insertions": ins, "deletions": dele, "net_loc": net, "prod_insertions": pins, "prod_deletions": pdel, "prod_net_loc": pnet, "test_insertions": tins, "test_deletions": tdel, "test_net_loc": tnet, "redline": "OK" if net <= LOC_REVIEW else ("REVIEW" if net <= LOC_REDLINE else "REDLINE")}
# --- closed 3-class A/B policy (mirrors spawn_core::stage_progress) -------- #
META_SURFACE_PATHS = ("scripts/ab-pr-gate.py", "scripts/check-code-health.py", "scripts/meta-ab-eval.py", "evals/ab-gate-calibration", "crates/spawn-cli/src/coord_cli/preflight.rs", "crates/spawn-cli/src/gate", "crates/spawn-core/src/stage_progress.rs")
POLICY_HOTPATH_PATHS = ("crates/spawn-cli/src/dispatch", "crates/spawn-cli/src/grading", "crates/spawn-core/src/grading", "crates/spawn-core/src/coord/fission.rs", "crates/spawn-core/src/feature_coverage.rs", "crates/spawn-cli/src/supervise")

def path_touches(path, needle): return path == needle or path.startswith(needle + "/") or path.startswith(needle + ".rs")

def classify_ab_policy(commit_subjects, changed_files):
    """Mirror classify_ab_policy -> (policy, reason); precedence meta > paired > direct."""
    paths = list(changed_files or [])
    if any(path_touches(p, n) for p in paths for n in META_SURFACE_PATHS):
        return "meta_ab_locked", "meta_verification_surface"
    summary = "\n".join(s for s in (commit_subjects or []) if s).lower()
    exempt = summary.startswith(("fix(", "docs("))
    perf = summary.startswith(("perf", "tune", "bench")) or any( k in summary for k in ("perf(", "benchmark", "speedup", "latency", "throughput", "ab test", "a/b"))
    if not exempt and perf: return "paired_ab_required", "performance_or_tuning_claim"
    if not exempt and any(path_touches(p, n) for p in paths for n in POLICY_HOTPATH_PATHS):
        return "paired_ab_required", "policy_or_hot_path_refactor"
    return "direct_verify", None
# --- L1 -------------------------------------------------------------------- #
def viol(rule, path, detail, line=None, stage="contract_hygiene"):
    return {"stage": stage, "rule": rule, "path": path or "", "line": line, "detail": detail}

def ledger_append_only(root, base):
    """True when LEDGER keeps every base line as an exact prefix and only appends JSON objects."""
    bl = glines(root, "show", f"{base}:{LEDGER}")
    try: cl = (root / LEDGER).read_text(encoding="utf-8").splitlines()
    except OSError: return False
    if cl[:len(bl)] != bl: return False
    try: return all(not ln.strip() or isinstance(json.loads(ln), dict) for ln in cl[len(bl):])
    except ValueError: return False

def run_l1(root, base, allow_protected, spawn_bin=None):
    vs, shas = [], glines(root, "rev-list", base + "..HEAD")
    for sha in shas:
        m = git(root, "log", "-1", "--format=%an%x1f%cn%x1f%B", sha)
        if m["rc"] != 0: continue
        an, cn, body = (m["out"].split("\x1f", 2) + ["", "", ""])[:3]
        if "bytedance user" in (an + " " + cn).lower():
            vs.append(viol("commit-identity", sha[:12], f"forbidden author/committer {an!r}/{cn!r}"))
        if TRAILER_RE.search(body or ""):
            vs.append(viol("commit-trailer", sha[:12], "commit carries a Co-Authored-By trailer"))
    seen_ws = set()
    for args in (["diff", "--check", base + "...HEAD"], ["diff", "--check"], ["diff", "--cached", "--check"]):
        for line in git(root, *args)["out"].splitlines():
            line = line.strip()
            if line and line not in seen_ws:
                seen_ws.add(line); vs.append(viol("whitespace", "", line[:200]))
    files = changed(root, base)
    if not allow_protected:
        for rel in files:
            if rel == "rsi" or rel.startswith(("rsi/", "scripts/rsi/")):
                vs.append(viol("protected-path", rel, "protected rsi/ or scripts/rsi/ touched without --allow-protected"))
            # The corpus is protected once frozen at base; its initial bootstrap
            # addition is the authorizing freeze and is allowed (CI passes no flag).
            if rel.startswith(CORPUS_DIR + "/") and git(root, "cat-file", "-e", f"{base}:{rel}")["rc"] == 0:
                if rel == LEDGER and ledger_append_only(root, base): continue
                rule = "ledger-history-tampered" if rel == LEDGER else "frozen-corpus-tampered"
                vs.append(viol(rule, rel, "ledger history must stay strict append-only JSONL" if rel == LEDGER else "frozen calibration corpus modified without --allow-protected"))
    for rel in files:
        if not (rel.startswith("crates/") and rel.endswith(".rs")) or is_test_rust(rel): continue
        fp = root / rel
        if not fp.is_file(): continue
        src = fp.read_text(encoding="utf-8", errors="replace")
        m = CFG_TEST_RE.search(src)
        added = added_line_numbers(root, base, rel)
        for i, raw in enumerate(src[:m.start()].splitlines() if m else src.splitlines(), 1):
            if added is not None and i not in added: continue
            hit = ENV_RE.search(raw)
            if hit:
                vs.append(viol("adr013-prod-test-env", rel, f"production code references {hit.group(0)} test env", i)); break
    reg, ac = load_registry(root), added_copied(root, base)
    if reg is None:
        if ac: vs.append(viol("registry-missing", REGISTRY, "registry.json missing while files were added"))
    else:
        for rel in ac:
            if not excluded(rel, reg["exclusions"]) and rel not in reg["registered"]:
                vs.append(viol("registry-uncovered", rel, "added/copied file is not registered in registry.json"))
    spawn_meta = run_spawn_preflight(root, base, spawn_bin, vs)
    meta = {"commits_scanned": len(shas), "changed_files": len(files), "added_files": len(ac)}
    if spawn_meta is not None: meta["spawn_preflight"] = spawn_meta
    return vs, meta

def run_spawn_preflight(root, base, spawn_bin, vs):
    """Optional live Rust preflight cross-check; inert unless --spawn-bin given."""
    if not spawn_bin: return None
    r = run([spawn_bin, "context", "preflight", "--repo-root", str(root), "--git-base", base], cwd=root, timeout=120)
    try: data = json.loads(r["out"])
    except ValueError: data = None
    if data is None:
        vs.append(viol("spawn-preflight-unavailable", spawn_bin, f"preflight no JSON rc={r['rc']}: {(r['err'] or r['out'])[-160:]}"))
        return {"ran": True, "ok": False, "rc": r["rc"]}
    for pv in data.get("violations", []):
        vs.append(viol("spawn-preflight:" + str(pv.get("code", "violation")), pv.get("path") or "", str(pv.get("message", ""))[:200]))
    sp = data.get("stage_progress") or {}
    reached = sp.get("reached")
    return {"ran": True, "ok": bool(data.get("ok")), "rc": r["rc"], "elapsed_ms": data.get("elapsed_ms"), "reached": reached.get("stage") if isinstance(reached, dict) else reached, "failed_checks": sp.get("failed_checks")}
# --- base worktree --------------------------------------------------------- #
def make_worktree(root, base):
    r = git(root, "rev-parse", "--verify", base)
    if r["rc"] != 0: raise ValueError(f"cannot resolve base {base!r}: {r['err'].strip()}")
    wt = tmp_dir("ab-base-")
    if git(root, "worktree", "add", "--detach", wt, r["out"].strip())["rc"] != 0:
        shutil.rmtree(wt, ignore_errors=True); raise ValueError(f"git worktree add failed for {base}")
    return wt

def drop_worktree(root, wt):
    if wt:
        git(root, "worktree", "remove", "--force", wt)
        shutil.rmtree(wt, ignore_errors=True); git(root, "worktree", "prune")
# --- L1.5 ------------------------------------------------------------------ #
def health(root):
    if not (root / HEALTH_PY).is_file(): return {"ran": False, "ok": None, "ms": 0, "json": None}
    r = run([sys.executable, "-I", HEALTH_PY, "--json"], cwd=root, timeout=300)
    try: data = json.loads(r["out"])
    except ValueError: data = None
    return {"ran": True, "ok": bool(data and data.get("ok")) if data is not None else False, "ms": r["ms"], "json": data}

def run_l15(root, base, wt, max_prod_net, allow_large_pr):
    fails = []
    if (root / DOCS_PY).is_file():
        d = run([sys.executable, "-I", DOCS_PY], cwd=root, timeout=300)
        docs = {"ran": True, "ok": d["rc"] == 0, "elapsed_ms": d["ms"], "tail": (d["out"] + d["err"])[-500:]}
        if d["rc"] != 0: fails.append(viol("check-docs-failed", DOCS_PY, docs["tail"][-200:], stage="static_audit"))
    else:
        docs = {"ran": False, "ok": None, "elapsed_ms": 0}
    bh, ch = health(Path(wt)), health(root)
    if ch["ran"] and not ch["ok"]:
        for f in (ch["json"] or {}).get("findings", [])[:50]:
            fails.append(viol("code-health-finding", f.get("path", ""), f"{f.get('rule')}: {f.get('detail')}", f.get("line"), "static_audit"))
    br, cr = (bh["json"] or {}).get("rust_ratchets", {}), (ch["json"] or {}).get("rust_ratchets", {})
    ratchets = {}
    for sig in sorted(set(br) | set(cr)):
        b, c = br.get(sig, {}).get("actual"), cr.get(sig, {}).get("actual")
        cap = cr.get(sig, {}).get("cap", br.get(sig, {}).get("cap"))
        ratchets[sig] = {"base": b, "cand": c, "cap": cap, "delta": c - b if isinstance(b, int) and isinstance(c, int) else None}
        if isinstance(c, int) and isinstance(cap, int) and c > cap:
            fails.append(viol("ratchet-exceeded", "scripts/code-health-watch.json", f"{sig}: {c} > cap {cap}", stage="static_audit"))
        if isinstance(b, int) and isinstance(c, int) and c > b:
            fails.append(viol("ratchet-regressed", "scripts/code-health-watch.json", f"{sig}: {b} -> {c}", stage="static_audit"))
    stats = diff_stats(root, base)
    if not allow_large_pr and stats["prod_net_loc"] > max_prod_net and stats["prod_net_loc"] > 0:
        fails.append(viol("prod-bloat-exceeded", "", f"prod_net_loc={stats['prod_net_loc']} > --max-prod-net {max_prod_net} " "(docs/tests/evals excluded; --allow-large-pr authorizes a large PR)", stage="static_audit"))
    bf, cf = len((bh["json"] or {}).get("findings", [])), len((ch["json"] or {}).get("findings", []))
    info = {"check_docs": docs, "code_health": {"base": {"ran": bh["ran"], "ok": bh["ok"], "elapsed_ms": bh["ms"]}, "cand": {"ran": ch["ran"], "ok": ch["ok"], "elapsed_ms": ch["ms"]}}, "code_health_ms": {"base_ms": bh["ms"], "cand_ms": ch["ms"], "speedup": round(bh["ms"] / ch["ms"], 3) if ch["ms"] > 0 else None}, "ratchets": ratchets, "blocking_findings": {"base": bf if bh["ran"] else None, "cand": cf if ch["ran"] else None, "delta": cf - bf if bh["ran"] and ch["ran"] else None}, "diff_stats": stats}
    return info, fails
# --- L2 -------------------------------------------------------------------- #
def test_counts(text):
    p = f = 0
    for m in re.finditer(r"(\d+) passed; (\d+) failed", text): p, f = int(m.group(1)), int(m.group(2))
    return p, f

def run_l2(root, files, skip):
    if skip: return {"skipped": True, "checks": [], "failures": []}
    checks, fails = [], []
    ad = set(glines(root, "diff", "--name-only", "--diff-filter=AD", "HEAD")) | set(glines(root, "diff", "--cached", "--name-only", "--diff-filter=AD"))
    def rec(name, argv, timeout=900, tests=False):
        r = run(argv, cwd=root, timeout=timeout); full = r["out"] + r["err"]
        item = {"name": name, "argv": " ".join(argv), "ok": r["rc"] == 0, "elapsed_ms": r["ms"], "detail": full[-600:]}
        if tests: item["passed"], item["failed"] = test_counts(full)
        checks.append(item)
        if r["rc"] != 0: fails.append(viol("l2-command-failed", "", f"{name}: rc={r['rc']}", stage="scoped_build"))
    crates = sorted({p.split("/")[1] for p in files if p.startswith("crates/") and len(p.split("/")) > 2 and (root / "crates" / p.split("/")[1] / "Cargo.toml").is_file()})
    for c in crates:
        rec(f"clippy:{c}", ["cargo", "clippy", "-p", c, "--all-targets", "--locked", "--", "-D", "warnings"])
        # spawn-cli is bin-only (no src/lib.rs); run its unit tests via --bins.
        targv = ["cargo", "test", "-p", c, "--lib", "--locked"] if (root / "crates" / c / "src" / "lib.rs").is_file() else ["cargo", "test", "-p", c, "--bins", "--locked"]
        rec(f"test-lib:{c}", targv, tests=True)
    if any(p.startswith("web/") for p in files):
        rec("web-tsc", ["pnpm", "--dir", "web", "exec", "tsc", "--noEmit"])
        rec("web-dead-exports", ["node", "web/scripts/checkDeadExports.mjs", "--enforce"])
    shells = sorted(p for p in files if p.startswith("scripts/") and p.endswith(".sh") and (root / p).is_file())
    if shells: rec("shellcheck", ["shellcheck", "-S", "error", *shells])
    if any(p.startswith("docs/feature-map/") for p in files) or ad:
        rec("features-check", ["cargo", "run", "--bin", "spawn", "--locked", "--", "features", "check", "--purity", "enforce", "--deps", "enforce"], timeout=1800)
    return {"skipped": False, "checks": checks, "failures": fails}
# --- L3 -------------------------------------------------------------------- #
def median(v):
    s, n = sorted(v), len(v)
    return 0.0 if not n else (s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2)

def verdict_for(s): return "IMPROVED" if s >= IMPROVED_AT else ("NEUTRAL_PLATEAU" if s >= REGRESSED_AT else "REGRESSED")

def gain_per_100_loc(speedup, prod_net):
    """Speedup gain over baseline per 100 net prod LOC (null unless positive LOC)."""
    if speedup is None or not isinstance(prod_net, (int, float)) or prod_net <= 0: return None
    return round((speedup - 1.0) * 100.0 / prod_net, 4)

def run_l3(root, wt, benches, runs, strict, prod_net_loc, policy):
    results, fails = [], []
    for metric, cmd in benches:
        argv = shlex.split(cmd)
        if not argv:
            fails.append(viol("bench-invalid", metric, "empty benchmark command", stage="paired_ab")); continue
        def once(cwd): return run(argv, cwd=cwd, timeout=600)
        wa, wb = once(wt), once(root)  # warmup pair discarded
        if wa["rc"] or wb["rc"]: fails.append(viol("bench-command-failed", metric, f"warmup rc A={wa['rc']} B={wb['rc']}", stage="paired_ab"))
        bs, cs = [], []
        for _ in range(runs):  # interleaved A, B
            a, b = once(wt), once(root); bs.append(a["ms"]); cs.append(b["ms"])
            if a["rc"] or b["rc"]: fails.append(viol("bench-command-failed", metric, f"run rc A={a['rc']} B={b['rc']}", stage="paired_ab"))
        bm, cm = median(bs), median(cs)
        speedup = round(bm / cm, 3) if cm > 0 else None
        verdict = verdict_for(speedup) if speedup is not None else "ERROR"
        results.append({"metric": metric, "cmd": cmd, "runs": runs, "base_median_ms": round(bm, 2), "cand_median_ms": round(cm, 2), "speedup": speedup, "gain_per_100_prod_loc": gain_per_100_loc(speedup, prod_net_loc), "verdict": verdict, "base_samples_ms": bs, "cand_samples_ms": cs})
        if verdict == "REGRESSED" and strict:
            fails.append(viol("bench-regression", metric, f"speedup {speedup} < {REGRESSED_AT} (strict)", stage="paired_ab"))
    if policy == "paired_ab_required" and prod_net_loc > 200 and results and all( b["speedup"] is not None and b["speedup"] < IMPROVED_AT for b in results):
        fails.append(viol("low-roi-bloat", "", f"paired policy + {prod_net_loc} net prod LOC but all {len(results)} bench(es) < {IMPROVED_AT}x", stage="paired_ab"))
    return {"benchmarks": results, "failures": fails, "strict": strict}
# --- progress delta + markdown -------------------------------------------- #
def delta(cur, prev_path):
    if not prev_path: return None
    try: pp = json.loads(Path(prev_path).read_text(encoding="utf-8")).get("stage_progress")
    except (OSError, ValueError, AttributeError): return None
    if not isinstance(pp, dict) or "rank" not in pp or "failed_checks" not in pp: return None
    cr, cf, pr, pf = cur["rank"], cur["failed_checks"], pp["rank"], pp["failed_checks"]
    if cr > pr or (cr == pr and cf < pf): return "advanced"
    if cr < pr or (cr == pr and cf > pf): return "regressed"
    return "stalled"

def badge(s): return {"pass": "✅ PASS", "fail": "❌ FAIL", "skip": "⏭️ SKIP"}.get(s, s)

def render_md(r):
    L = [MARKER, "", f"# Spawn A/B PR Gate — {'✅ **ACCEPTED**' if r['verdict']=='accepted' else '❌ **REJECTED**'}", "", f"- **Base A:** `{r['base']['ref']}` @ `{r['base']['sha'][:10]}`", f"- **Candidate B:** `HEAD` @ `{r['candidate']['head_sha'][:10]}` + working tree"]
    ap = r.get("ab_policy") or {}
    if ap:
        label = f"`{ap.get('policy')}`" + (f" (`{ap['reason']}`)" if ap.get("reason") else "")
        if ap.get("override") and ap["override"] != "auto": label += f" · override `{ap['override']}`"
        L.append(f"- **Verification Policy:** {label}")
        benches = r["stages"].get("paired_ab", {}).get("info", {}).get("benchmarks") or []
        if ap.get("policy") == "paired_ab_required" and not benches:
            L.append("> Paired A/B recommended for L3 — provide paired Base A vs Candidate B evidence (>=1.05x IMPROVED or 0.95–1.05x NEUTRAL_PLATEAU).")
        elif ap.get("policy") == "direct_verify":
            L.append("> DirectVerify — L3 A/B not required (deterministic tests/contracts).")
        elif ap.get("policy") == "meta_ab_locked":
            L.append("> MetaAB locked: frozen calibration 100% conservation + Meta-A/B; PR-only, never self-merge.")
    if r.get("progress_delta"):
        icon = {"advanced": "🟢 advanced", "stalled": "⚪ stalled", "regressed": "🔴 regressed"}[r["progress_delta"]]
        L.append(f"- **Progress delta vs previous round:** {icon}")
    ladder = (("contract_hygiene", "L1 ContractHygiene", R1), ("static_audit", "L1.5 StaticAudit A/B", R15), ("scoped_build", "L2 ScopedBuild", R2), ("paired_ab", "L3 Paired A/B", R3))
    L += ["", "## Stage Gradient Ladder", ""] + table(["Stage", "Rank", "Status", "Elapsed"], [(label, rank, badge(r["stages"].get(k, {}).get("status", "skip")), ms_txt(r["stages"].get(k, {}).get("elapsed_ms", 0))) for k, label, rank in ladder] + [("**Accepted**", ROK, "✅" if r["verdict"] == "accepted" else "—", "—")])
    i = r["stages"].get("static_audit", {}).get("info") or {}
    s, docs, hm, bf = i.get("diff_stats") or {}, i.get("check_docs") or {}, i.get("code_health_ms") or {}, i.get("blocking_findings") or {}
    L += ["", "## Base (A) vs Candidate (B)", ""] + table(["Signal", "Base A", "Candidate B", "Note"], [ ("Diff files / insert / delete", "—", f"{s.get('files_changed','-')} / +{s.get('insertions','-')} / -{s.get('deletions','-')}", f"net {s.get('net_loc','-')} · prod_net {s.get('prod_net_loc','-')} · test_net {s.get('test_net_loc','-')} · **{s.get('redline','-')}**"), ("check-docs", "—", badge("pass" if docs.get("ok") else ("skip" if not docs.get("ran") else "fail")), ms_txt(docs.get("elapsed_ms", 0))), ("check-code-health", ms_txt(hm.get("base_ms", 0)), ms_txt(hm.get("cand_ms", 0)), f"speedup {hm.get('speedup')}x"), ("blocking findings", bf.get("base", "-"), bf.get("cand", "-"), f"delta {bf.get('delta','-')}")])
    for sig, row in (i.get("ratchets") or {}).items():
        L.append(f"| ratchet `{sig}` | {row.get('base','-')} | {row.get('cand','-')} | cap {row.get('cap','-')} · delta {row.get('delta','-')} |")
    l2 = r["stages"].get("scoped_build", {})
    if l2.get("info") and not l2["info"].get("skipped"):
        tests = "; ".join(f"{c['name']} {c.get('passed','-')}p/{c.get('failed','-')}f" for c in l2["info"].get("checks", []) if c["name"].startswith("test-lib"))
        L.append(f"| impacted crate tests | — | {tests or 'no impacted crates'} | |")
    elif r["options"].get("skip_l2"):
        L.append("| impacted crate tests | — | ⏭️ skipped (`--skip-l2`) | fast CI mode |")
    benches = r["stages"].get("paired_ab", {}).get("info", {}).get("benchmarks") or []
    if benches:
        L += ["", "## Paired A/B Benchmark", ""] + table(["Metric", "Base A median", "Cand B median", "Speedup", "Gain/100 prod LOC", "Verdict"], [(f"`{b['metric']}`", f"{b['base_median_ms']} ms", f"{b['cand_median_ms']} ms", f"{b['speedup']}x", b.get("gain_per_100_prod_loc"), b["verdict"]) for b in benches])
    if r.get("violations"):
        L += ["", "## Structured Violations", ""] + table(["Stage", "Rule", "Path", "Detail"], [(v.get("stage", ""), f"`{v.get('rule','')}`", str(v.get("path", "")).replace("|", "\\|"), str(v.get("detail", "")).replace("|", "\\|").replace("\n", " ")[:160]) for v in r["violations"]])
    return "\n".join(L).rstrip() + "\n"
# --- frozen-corpus Meta-Eval ---------------------------------------------- #
PROD_ENV_RS = 'pub fn connect() -> String {\n    std::env::var("SPAWN_TEST_DATABASE_URL").unwrap_or_default()\n}\n'
CFGTEST_RS = ('pub fn add(a: i32, b: i32) -> i32 { a + b }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n' 'fn env_only_in_test() {\n        let _ = std::env::var("SPAWN_TEST_DATABASE_URL");\n    }\n}\n')
# kind -> (candidate files, registered?, add build/** exclusion?)
FIXTURE_CASES = { "commit_trailer": ({"scripts/trailer_tool.py": "print('trailer')\n"}, True, False), "wild_file": ({"scripts/wild_unregistered.py": "print('wild')\n"}, False, False), "adr013_prod": ({"crates/demo/src/lib.rs": PROD_ENV_RS}, True, False), "protected_rsi": ({"scripts/rsi/guard.sh": "#!/usr/bin/env bash\necho guard\n"}, True, False), "registered_file": ({"scripts/ok_tool.py": "print('ok')\n"}, True, False), "excluded_glob": ({"build/out.dat": "artifact\n"}, False, True), "cfg_test_env": ({"crates/demo/src/lib.rs": CFGTEST_RS}, True, False), "docs_only": ({"docs/note.md": "# Note\n"}, True, False)}

def build_fixture(d, fx):
    """Materialize one deterministic frozen fixture git repo."""
    files, registered, excl_build = FIXTURE_CASES[fx["kind"]]
    run(["git", "init", "-q", "-b", "main", d]); git(d, "config", "user.name", "Meta Eval"); git(d, "config", "user.email", "meta@example.com")
    (Path(d) / "README.md").write_text("# Meta fixture\n", encoding="utf-8")
    regs = ["README.md"] + (list(files) if registered else [])
    excl = [{"pattern": ".git/**"}, {"pattern": "target/**"}] + ([{"pattern": "build/**"}] if excl_build else [])
    rp = Path(d) / REGISTRY; rp.parent.mkdir(parents=True, exist_ok=True)
    rp.write_text(json.dumps({"boundary": {"exclusions": excl}, "features": [{"id": "fx", "files": regs}]}, indent=2) + "\n", encoding="utf-8")
    git(d, "add", "-A"); git(d, "commit", "-q", "-m", "base"); git(d, "checkout", "-q", "-b", "candidate")
    for rel, content in files.items():
        fp = Path(d) / rel; fp.parent.mkdir(parents=True, exist_ok=True); fp.write_text(content, encoding="utf-8")
    git(d, "add", "-A")
    if fx["kind"] == "commit_trailer":
        git(d, "commit", "-q", "-m", "feat: trailer case", "-m", "Co-Authored-By: Bot <bot@example.com>")
    else:
        git(d, "commit", "-q", "-m", f"feat: {fx['kind']}")
    return d

def verify_corpus_checksum(root):
    sd = root / CORPUS_DIR
    sums, corpus = sd / "SHA256SUMS", sd / "corpus.json"
    if not sums.is_file() or not corpus.is_file(): return False, "corpus or SHA256SUMS missing"
    expected = next((ln.split()[0] for ln in sums.read_text().splitlines() if len(ln.split()) >= 2 and ln.split()[1].lstrip("*") == "corpus.json"), None)
    if not expected: return False, "SHA256SUMS has no corpus.json entry"
    actual = hashlib.sha256(corpus.read_bytes()).hexdigest()
    return actual == expected, f"expected {expected[:12]} actual {actual[:12]}"

def write_outputs(report, md, json_out, md_out):
    if json_out:
        jp = Path(json_out); jp.parent.mkdir(parents=True, exist_ok=True)
        jp.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    if md_out:
        mp = Path(md_out); mp.parent.mkdir(parents=True, exist_ok=True); mp.write_text(md, encoding="utf-8")

def render_meta_md(r):
    L = [MARKER, "", "# Frozen Meta-A/B Evaluation", "", f"- **Landing mode:** `{r['landing_mode']}`", f"- **Corpus checksum:** {'✅ verified' if r['checksum_ok'] else '❌ MISMATCH'}", f"- **Recall:** {r.get('recall', 0.0):.2f} ({r.get('caught_bad', 0)}/{r.get('total_bad', 4)}) · " f"**Precision:** {r.get('precision', 0.0):.2f} ({r.get('accepted_good', 0)}/{r.get('total_good', 4)})", f"- **Paired replay latency:** Base {r.get('base_total_ms', 0)} ms vs Candidate {r.get('cand_total_ms', 0)} ms → " f"{r.get('latency_speedup')}x (`{r.get('latency_verdict', 'n/a')}`)", f"- **Math vectors:** {r.get('math_passed', 0)}/{r.get('math_total', 3)} passed", "", ""]
    L += table(["Fixture", "Class", "Expected", "Candidate rule", "Result"], [(f"`{f['id']}`", f["cls"], f"`{f['expect_rule'] or 'accept'}`", f"`{f.get('rule') or ('accepted' if f['rc'] == 0 else 'rc='+str(f['rc']))}`", "✅" if f["ok"] else "❌") for f in r["fixtures"]])
    if r.get("error"): L += ["", f"**Blocking error:** `{r['error']}`"]
    return "\n".join(L).rstrip() + "\n"

def run_meta_eval(root, base, allow_protected, json_out, md_out):
    ok_sum, detail = verify_corpus_checksum(root)
    rep = {"tool": "spawn-ab-pr-gate", "mode": "meta_eval", "generated_at": iso_now(), "landing_mode": "semi_auto_pr", "checksum_ok": ok_sum, "checksum_detail": detail, "error": None, "fixtures": [], "math_vectors": [], "math_passed": 0}
    if not ok_sum:
        rep["error"] = "CORPUS_CHECKSUM_MISMATCH"; write_outputs(rep, render_meta_md(rep), json_out, md_out)
        print("meta-eval: CORPUS_CHECKSUM_MISMATCH", file=sys.stderr); return 1
    tampered = [f for f in changed(root, base) if f.startswith(CORPUS_DIR + "/")]
    if tampered and not allow_protected:
        rep.update(error="FROZEN_CORPUS_TAMPERED", tampered_paths=tampered)
        write_outputs(rep, render_meta_md(rep), json_out, md_out)
        print("meta-eval: FROZEN_CORPUS_TAMPERED", file=sys.stderr); return 1
    corpus = json.loads((root / CORPUS).read_text(encoding="utf-8"))
    candidate = str(Path(__file__).resolve())
    meta_dir = Path(tmp_dir("ab-meta-")); base_wt = None
    try:
        base_script = None
        try:
            base_wt = make_worktree(root, base)
        except ValueError:
            base_wt = None
        if base_wt:
            bp = Path(base_wt) / "scripts" / "ab-pr-gate.py"
            if bp.is_file(): base_script = str(bp)
        rep_dir = meta_dir / "reports"; rep_dir.mkdir(parents=True, exist_ok=True)
        cand_total = base_total = 0
        for spec in corpus["fixtures"]:
            fx = meta_dir / "fx" / spec["id"]; build_fixture(str(fx), spec)
            cj = rep_dir / f"cand-{spec['id']}.json"
            rc = run([sys.executable, "-I", candidate, "--root", str(fx), "--base", "main", "--skip-l2", "--json-out", str(cj)], timeout=300)
            cand_total += rc["ms"]; rules = set()
            if cj.is_file():
                try: rules = {v.get("rule") for v in json.loads(cj.read_text(encoding="utf-8")).get("violations", [])}
                except (OSError, ValueError): rules = set()
            caught_rule = (spec["rule"] in rules) if spec["rule"] else rc["rc"] == 0
            ok = (rc["rc"] == 0) if spec["expect"] == "accept" else (rc["rc"] != 0 and caught_rule)
            item = {"id": spec["id"], "cls": spec["class"], "expect": spec["expect"], "expect_rule": spec["rule"], "rc": rc["rc"], "rule": next(iter(rules), None), "cand_ms": rc["ms"], "ok": bool(ok)}
            if base_script:  # interleaved paired replay
                rb = run([sys.executable, "-I", base_script, "--root", str(fx), "--base", "main", "--skip-l2"], timeout=300)
                base_total += rb["ms"]; item["base_ms"] = rb["ms"]
            rep["fixtures"].append(item)
        math_rows, math_ok = [], 0
        for v in corpus["math_vectors"]:
            got = verdict_for(float(v["speedup"])); good = got == v["verdict"]; math_ok += int(good)
            math_rows.append({"speedup": v["speedup"], "expected": v["verdict"], "got": got, "ok": good})
        rep["math_vectors"], rep["math_passed"], rep["math_total"] = math_rows, math_ok, len(math_rows)
        bad = [f for f in rep["fixtures"] if f["cls"] == "bad"]; goodf = [f for f in rep["fixtures"] if f["cls"] == "good"]
        caught = sum(f["ok"] for f in bad); accepted = sum(f["ok"] for f in goodf)
        rep.update(total_bad=len(bad), total_good=len(goodf), caught_bad=caught, accepted_good=accepted, recall=round(caught / len(bad), 4) if bad else 0.0, precision=round(accepted / len(goodf), 4) if goodf else 0.0, cand_total_ms=cand_total, base_total_ms=base_total, latency_speedup=round(base_total / cand_total, 3) if cand_total else None, latency_verdict=verdict_for(base_total / cand_total) if cand_total else "ERROR")
        if rep["recall"] < 1.0: rep["error"] = "RECALL_BREACH"
        elif rep["precision"] < 1.0: rep["error"] = "PRECISION_BREACH"
        elif math_ok != len(math_rows): rep["error"] = "MATH_VECTOR_BREACH"
        write_outputs(rep, render_meta_md(rep), json_out, md_out)
        print(f"meta-eval: recall={rep['recall']} precision={rep['precision']} math={math_ok}/{len(math_rows)} " f"latency={rep['latency_speedup']}x error={rep['error']}")
        return 1 if rep["error"] else 0
    finally:
        drop_worktree(root, base_wt); shutil.rmtree(meta_dir, ignore_errors=True)
# --- gain ledger + bare-baseline E2E reconciliation ----------------------- #
def amdahl_speedup(w, s):
    """Amdahl 1/((1-w)+w/s); None for an untimed stage."""
    if not isinstance(s, (int, float)) or s <= 0: return None
    return 1.0 / ((1.0 - w) + w / s)

def drift_class(eta):
    if eta is None: return "UNKNOWN"
    return "POSITIVE_SYNERGY" if eta > 1.05 else ("CONSISTENT" if eta >= 0.95 else "HIDDEN_REGRESSION_DRIFT")

def ledger_rows(root):
    rows = []
    for ln in (root / LEDGER).read_text(encoding="utf-8").splitlines():
        ln = ln.strip()
        if not ln: continue
        e = json.loads(ln); lb, la = e.get("local_before_ms"), e.get("local_after_ms")
        sp = lb / la if isinstance(lb, (int, float)) and isinstance(la, (int, float)) and la else None
        am = amdahl_speedup(e.get("stage_weight_e2e", 0.0), sp)
        rows.append({"pr": e.get("pr"), "commit": e.get("commit"), "scope_stage": e.get("scope_stage"), "chain": e.get("chain"), "weight": e.get("stage_weight_e2e"), "before_ms": lb, "after_ms": la, "local_speedup": round(sp, 4) if sp else None, "amdahl_e2e_speedup": round(am, 4) if am else None, "prod_net_loc": e.get("prod_net_loc"), "policy": e.get("ab_policy"), "note": e.get("note")})
    return rows

def replay_static_gates(head_root, b0_root, rounds=5):
    """Interleaved paired check-docs + check-code-health --enforce runs."""
    def once(cwd):
        d = run([sys.executable, "-I", DOCS_PY], cwd=cwd, timeout=300)
        h = run([sys.executable, "-I", HEALTH_PY, "--enforce"], cwd=cwd, timeout=300)
        return {"total_ms": d["ms"] + h["ms"], "docs_ms": d["ms"], "health_ms": h["ms"], "rc": [d["rc"], h["rc"]]}
    b0t, ht, b0h, hh, samples = [], [], [], [], []
    for rnd in range(rounds):
        first_b0 = rnd % 2 == 0
        a, b = (once(b0_root), once(head_root)) if first_b0 else (once(head_root), once(b0_root))
        b0r, hr = (a, b) if first_b0 else (b, a)
        b0t.append(b0r["total_ms"]); ht.append(hr["total_ms"]); b0h.append(b0r["health_ms"]); hh.append(hr["health_ms"])
        samples.append({"round": rnd + 1, "b0_total_ms": b0r["total_ms"], "head_total_ms": hr["total_ms"], "b0_docs_ms": b0r["docs_ms"], "head_docs_ms": hr["docs_ms"], "b0_health_ms": b0r["health_ms"], "head_health_ms": hr["health_ms"], "b0_rc": b0r["rc"], "head_rc": hr["rc"]})
    bm, hm = median(b0t), median(ht)
    return {"rounds": rounds, "b0_total_median_ms": round(bm, 1), "head_total_median_ms": round(hm, 1), "b0_health_median_ms": round(median(b0h), 1), "head_health_median_ms": round(median(hh), 1), "actual_e2e_speedup": round(bm / hm, 4) if hm > 0 else None, "samples": samples}

def render_ledger_md(r):
    L = [MARKER, "", "# Cumulative Gain Ledger & E2E Reconciliation", "", f"- **Generated:** {r['generated_at']} · **Landing mode:** `{r['landing_mode']}`", "", "## (a) Partial Stage Gains", ""]
    L += table(["PR", "Stage", "Weight", "Before ms", "After ms", "Local x", "Amdahl x", "Prod net", "Policy"], [(f"#{e['pr']}", f"`{e['scope_stage']}`", e["weight"], e["before_ms"], e["after_ms"], e["local_speedup"], e["amdahl_e2e_speedup"], e["prod_net_loc"], f"`{e['policy']}`") for e in r["entries"]])
    L += ["", "## (b) Amdahl Theoretical Conversion", "", f"- Static-audit chain: {', '.join('`'+e['scope_stage']+'`' for e in r['chain_entries']) or '—'}", f"- **Chained theoretical E2E speedup (product): {r['chained_theory_speedup']}x**"]
    rc = r.get("reconcile")
    if rc:
        L += ["", "## (c) Direct Bare-Baseline vs Full HEAD End-to-End Actuals", "", f"- **Bare B0:** `{rc['anchor']}` @ `{rc['anchor_sha'][:10]}` · **Full HEAD:** `{rc['head_sha'][:10]}` ({rc['rounds']} interleaved rounds)", f"- Static gate median total: **B0 {rc['b0_total_median_ms']} ms** vs **HEAD {rc['head_total_median_ms']} ms** " f"(health {rc['b0_health_median_ms']} → {rc['head_health_median_ms']} ms)", f"- **Actual E2E speedup: {rc['actual_e2e_speedup']}x** · Amdahl theory: **{r['chained_theory_speedup']}x**", f"- **eta = actual / theory = {rc['eta']}** → **{rc['drift_class']}**", ""]
        L += table(["Round", "B0 ms", "HEAD ms", "B0 rc", "HEAD rc"], [(s["round"], s["b0_total_ms"], s["head_total_ms"], s["b0_rc"], s["head_rc"]) for s in rc["samples"]])
    return "\n".join(L).rstrip() + "\n"

def run_ledger(root, anchor, reconcile, json_out, md_out):
    entries = ledger_rows(root)
    chain = [e for e in entries if e.get("chain") == "static_audit" and e["amdahl_e2e_speedup"] is not None]
    theory = math.prod(e["amdahl_e2e_speedup"] for e in chain) if chain else None
    rep = {"tool": "spawn-ab-pr-gate", "mode": "ledger_report", "generated_at": iso_now(), "landing_mode": "semi_auto_pr", "entries": entries, "chain_entries": chain, "chained_theory_speedup": round(theory, 4) if theory else None, "reconcile": None}
    if reconcile:
        if not anchor:
            print("ledger-report: --reconcile-e2e requires --anchor <sha>", file=sys.stderr); return 2
        wt = None
        try:
            wt = make_worktree(root, anchor)
            recon = replay_static_gates(root, wt)
            eta = round(recon["actual_e2e_speedup"] / theory, 4) if theory and recon["actual_e2e_speedup"] else None
            recon.update(anchor=anchor, anchor_sha=git(root, "rev-parse", anchor)["out"].strip(), head_sha=git(root, "rev-parse", "HEAD")["out"].strip(), eta=eta, drift_class=drift_class(eta))
            rep["reconcile"] = recon
        finally:
            drop_worktree(root, wt)
    write_outputs(rep, render_ledger_md(rep), json_out, md_out)
    rc = rep["reconcile"]
    if rc:
        print(f"ledger: B0 {rc['b0_total_median_ms']}ms HEAD {rc['head_total_median_ms']}ms actual {rc['actual_e2e_speedup']}x " f"theory {rep['chained_theory_speedup']}x eta {rc['eta']} {rc['drift_class']}")
    else:
        print(f"ledger: {len(entries)} entries chained theory {rep['chained_theory_speedup']}x")
    return 0
# --- event-driven optimization trigger ------------------------------------- #
def run_check_trigger(path):
    data = json.loads(Path(path).read_text(encoding="utf-8")); triggers = []
    sb = data.get("send_backs_per_landed")
    if isinstance(sb, (int, float)) and sb > 2.0: triggers.append(f"send_backs_per_landed={sb} > 2.0")
    gp, bp = data.get("gate_p50_ms"), data.get("baseline_gate_p50_ms")
    drift = (gp - bp) / bp * 100.0 if isinstance(gp, (int, float)) and isinstance(bp, (int, float)) and bp > 0 else data.get("p50_drift_pct", 0.0)
    if isinstance(drift, (int, float)) and drift > 20.0: triggers.append(f"p50_drift_pct={round(drift, 2)} > 20.0")
    misses = data.get("repeated_l1_misses")
    if isinstance(misses, int) and misses >= 3: triggers.append(f"repeated_l1_misses={misses} >= 3")
    print(json.dumps({"should_optimize": bool(triggers), "triggers": triggers, "landing_mode": "semi_auto_pr"}, ensure_ascii=False))
    return 0
# --- orchestration --------------------------------------------------------- #
def parse_benches(values):
    out = []
    for raw in values or []:
        if "=" not in raw: raise argparse.ArgumentTypeError(f"--bench expects name=command, got {raw!r}")
        name, cmd = (x.strip() for x in raw.split("=", 1))
        if not name or not cmd: raise argparse.ArgumentTypeError(f"--bench expects name=command, got {raw!r}")
        out.append((name, cmd))
    return out

def resolve_root(given):
    if given:
        root = Path(given).resolve()
        if not root.is_dir(): raise ValueError(f"--root is not a directory: {root}")
        return root
    r = run(["git", "rev-parse", "--show-toplevel"])
    if r["rc"] != 0: raise ValueError("not inside a git worktree and --root not given")
    return Path(r["out"].strip()).resolve()

def main(argv=None):
    ap = argparse.ArgumentParser(description="Spawn 4-stage gradient A/B PR gate + meta/ledger/trigger modes")
    ap.add_argument("--base", default="origin/main"); ap.add_argument("--root", default=None); ap.add_argument("--prev-json", default=None)
    ap.add_argument("--skip-l2", action="store_true"); ap.add_argument("--allow-protected", action="store_true")
    ap.add_argument("--allow-large-pr", action="store_true", help="disable the hard prod-LOC bloat block")
    ap.add_argument("--max-prod-net", type=int, default=DEFAULT_MAX_PROD_NET)
    ap.add_argument("--bench", action="append", default=[], metavar="name=cmd"); ap.add_argument("--bench-runs", type=int, default=5)
    ap.add_argument("--json-out", default=None); ap.add_argument("--md-out", default=None)
    ap.add_argument("--spawn-bin", default=None); ap.add_argument("--no-strict-regression", action="store_true")
    ap.add_argument("--ab-policy", choices=("auto", "direct", "paired", "meta"), default="auto")
    ap.add_argument("--meta-eval", action="store_true"); ap.add_argument("--ledger-report", action="store_true")
    ap.add_argument("--reconcile-e2e", action="store_true"); ap.add_argument("--anchor", default=None)
    ap.add_argument("--check-trigger", default=None, metavar="scorecard.json")
    a = ap.parse_args(argv)
    if a.check_trigger:
        try: return run_check_trigger(a.check_trigger)
        except (OSError, ValueError, json.JSONDecodeError) as e:
            print(f"ab-pr-gate: trigger failed: {e}", file=sys.stderr); return 2
    try:
        root = resolve_root(a.root); benches = parse_benches(a.bench)
    except (ValueError, argparse.ArgumentTypeError) as e:
        print(f"ab-pr-gate: {e}", file=sys.stderr); return 2
    if a.meta_eval: return run_meta_eval(root, a.base, a.allow_protected, a.json_out, a.md_out)
    if a.ledger_report: return run_ledger(root, a.anchor, a.reconcile_e2e, a.json_out, a.md_out)
    base = git(root, "rev-parse", "--verify", a.base)
    if base["rc"] != 0:
        print(f"ab-pr-gate: cannot resolve base {a.base!r}: {base['err'].strip()}", file=sys.stderr); return 2
    report = {"tool": "spawn-ab-pr-gate", "version": 1, "generated_at": iso_now(), "base": {"ref": a.base, "sha": base["out"].strip()}, "candidate": {"root": str(root), "head_sha": git(root, "rev-parse", "HEAD")["out"].strip()}, "options": {"skip_l2": a.skip_l2, "strict_regression": not a.no_strict_regression, "allow_protected": a.allow_protected, "bench_runs": a.bench_runs, "max_prod_net": a.max_prod_net, "allow_large_pr": a.allow_large_pr}, "stage_progress": {"reached": "contract_hygiene", "rank": R1, "failed_checks": 0}, "verdict": "rejected", "progress_delta": None, "stages": {}, "violations": []}
    base_sha = base["out"].strip()
    subjects = glines(root, "log", "--format=%s", f"{base_sha}..HEAD"); files = changed(root, a.base)
    auto_policy, auto_reason = classify_ab_policy(subjects, files)
    policy = {"direct": "direct_verify", "paired": "paired_ab_required", "meta": "meta_ab_locked"}.get(a.ab_policy) or auto_policy
    report["ab_policy"] = {"policy": policy, "reason": auto_reason, "override": a.ab_policy}
    def stage(key, status, ms, info=None): report["stages"][key] = {"status": status, "elapsed_ms": ms, "info": info or {}}
    def finish():
        report["progress_delta"] = delta(report["stage_progress"], a.prev_json); write_outputs(report, render_md(report), a.json_out, a.md_out)
        sp = report["stage_progress"]
        print(f"ab-pr-gate: {report['verdict'].upper()} reached={sp['reached']} rank={sp['rank']} failed_checks={sp['failed_checks']} delta={report['progress_delta']}")
        return 0 if report["verdict"] == "accepted" else 1
    def stop(reached, rank, fails, key, status, ms, info):
        report["violations"].extend(fails); stage(key, status, ms, info)
        report["stage_progress"] = {"reached": reached, "rank": rank, "failed_checks": len(fails)}; return finish()
    t0 = time.perf_counter()
    l1v, l1meta = run_l1(root, a.base, a.allow_protected, a.spawn_bin); l1ms = int((time.perf_counter() - t0) * 1000)
    if l1v: return stop("contract_hygiene", R1, l1v, "contract_hygiene", "fail", l1ms, {"meta": l1meta, "violations": l1v})
    stage("contract_hygiene", "pass", l1ms, {"meta": l1meta})
    wt = None
    try:
        wt = make_worktree(root, a.base)
        t0 = time.perf_counter(); info15, f15 = run_l15(root, a.base, wt, a.max_prod_net, a.allow_large_pr); ms15 = int((time.perf_counter() - t0) * 1000)
        if f15: return stop("static_audit", R15, f15, "static_audit", "fail", ms15, info15)
        stage("static_audit", "pass", ms15, info15); prod_net = info15["diff_stats"]["prod_net_loc"]
        t0 = time.perf_counter(); l2 = run_l2(root, files, a.skip_l2); ms2 = int((time.perf_counter() - t0) * 1000)
        if l2["failures"]: return stop("scoped_build", R2, l2["failures"], "scoped_build", "fail", ms2, l2)
        stage("scoped_build", "skip" if a.skip_l2 else "pass", ms2, l2)
        t0 = time.perf_counter(); l3 = run_l3(root, wt, benches, a.bench_runs, not a.no_strict_regression, prod_net, policy); ms3 = int((time.perf_counter() - t0) * 1000)
        if l3["failures"]: return stop("paired_ab", R3, l3["failures"], "paired_ab", "fail", ms3, l3)
        stage("paired_ab", "pass" if benches else "skip", ms3, l3)
        report["stage_progress"] = {"reached": "accepted", "rank": ROK, "failed_checks": 0}; report["verdict"] = "accepted"
        return finish()
    finally:
        drop_worktree(root, wt)
if __name__ == "__main__":
    raise SystemExit(main())
