#!/usr/bin/env python3
"""Spawn Gradient A/B PR Verification Gate.

Base A (``--base``) vs Candidate B (``HEAD`` + working tree):
L1 contract_hygiene(10) -> L1.5 static_audit(20) -> L2 scoped_build(40)
-> L3 paired_ab(60) -> accepted(100). Stdlib only; every command is an argv
list (bench commands use shlex.split); shell=True is never used.
"""
from __future__ import annotations

import argparse
import json
import math
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

MARKER = "<!-- spawn-ab-pr-gate -->"
REGISTRY = "docs/feature-map/registry.json"
DOCS_PY = "scripts/check-docs.py"
HEALTH_PY = "scripts/check-code-health.py"
R1, R15, R2, R3, ROK = 10, 20, 40, 60, 100
LOC_REVIEW, LOC_REDLINE = 500, 1500
IMPROVED_AT, REGRESSED_AT = 1.05, 0.95
ENV_RE = re.compile(r"SPAWN_TEST_[A-Z0-9_]+")
CFG_TEST_RE = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")
TRAILER_RE = re.compile(r"(?im)^co-authored-by:")
HUNK_RE = re.compile(r"(?m)^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")


# --- process / git --------------------------------------------------------- #
def run(argv, cwd=None, timeout=None):
    t0 = time.perf_counter()
    try:
        p = subprocess.run([str(a) for a in argv], cwd=cwd, capture_output=True, text=True,
                           timeout=timeout, check=False)
        rc, out, err = p.returncode, p.stdout, p.stderr
    except subprocess.TimeoutExpired as e:
        rc, out, err = 124, e.stdout or "", (e.stderr or "") + "\n[timed out]"
    except OSError as e:
        rc, out, err = 127, "", str(e)
    if isinstance(out, bytes):
        out = out.decode("utf-8", "replace")
    if isinstance(err, bytes):
        err = err.decode("utf-8", "replace")
    return {"rc": rc, "out": out or "", "err": err or "", "ms": int((time.perf_counter() - t0) * 1000)}


def git(root, *args, timeout=None):
    return run(["git", "-C", str(root), *args], timeout=timeout)


def glines(root, *args):
    r = git(root, *args)
    return r["out"].splitlines() if r["rc"] == 0 else []


def iso_now():
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def ms_txt(ms):
    return f"{ms} ms" if ms < 1000 else f"{ms / 1000:.2f} s"


# --- registry exclusion glob semantics (mirror check-docs.py) -------------- #
def seg_match(pat, txt):
    pi = ti = mi = 0
    star = None
    while ti < len(txt):
        if pi < len(pat) and (pat[pi] == "?" or pat[pi] == txt[ti]):
            pi += 1; ti += 1
        elif pi < len(pat) and pat[pi] == "*":
            star, mi = pi, ti; pi += 1
        elif star is not None:
            mi += 1; pi, ti = star + 1, mi
        else:
            return False
    while pi < len(pat) and pat[pi] == "*":
        pi += 1
    return pi == len(pat)


def seg_match_all(pat, path):
    if not pat:
        return not path
    if pat[0] == "**":
        return seg_match_all(pat[1:], path) or (bool(path) and seg_match_all(pat, path[1:]))
    return bool(path) and seg_match(pat[0], path[0]) and seg_match_all(pat[1:], path[1:])


def glob_match(pattern, path):
    pattern, path = pattern.rstrip("/"), path.rstrip("/")
    if pattern.endswith("/**") and glob_match(pattern[:-3], path):
        return True
    return seg_match_all(pattern.split("/"), path.split("/"))


def load_registry(root):
    p = root / REGISTRY
    if not p.is_file():
        return None
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    reg = {f for feat in data.get("features", []) if isinstance(feat, dict)
           for f in (feat.get("files") or []) if isinstance(f, str)}
    ex = [e["pattern"] for e in data.get("boundary", {}).get("exclusions", [])
          if isinstance(e, dict) and isinstance(e.get("pattern"), str)] if isinstance(data.get("boundary"), dict) else []
    return {"registered": reg, "exclusions": ex}


def excluded(rel, pats):
    return any(glob_match(p, rel) for p in pats)


# --- changed files --------------------------------------------------------- #
def changed(root, base):
    out = set()
    for args in (["diff", "--name-only", f"{base}...HEAD"], ["diff", "--name-only"],
                 ["diff", "--cached", "--name-only"], ["ls-files", "--others", "--exclude-standard"]):
        out.update(glines(root, *args))
    return sorted(f for f in out if f)


def added_copied(root, base):
    out = set()
    for args in (["diff", "--name-only", "--diff-filter=AC", f"{base}...HEAD"],
                 ["diff", "--name-only", "--diff-filter=AC"],
                 ["diff", "--cached", "--name-only", "--diff-filter=AC"],
                 ["ls-files", "--others", "--exclude-standard"]):
        out.update(glines(root, *args))
    return sorted(f for f in out if f)


def added_line_numbers(root, base, rel):
    """Line numbers of ``rel`` that are new relative to ``base`` (base vs the
    working tree, so committed and uncommitted edits are both covered). Returns
    None when the delta is unknown -- untracked file, or absent from ``base``
    (added/renamed) -- which means "scan every production line"."""
    if git(root, "ls-files", "--error-unmatch", "--", rel)["rc"] != 0:
        return None
    if git(root, "cat-file", "-e", f"{base}:{rel}")["rc"] != 0:
        return None
    r = git(root, "diff", "--unified=0", "--no-color", base, "--", rel)
    if r["rc"] != 0:
        return None
    added = set()
    for m in HUNK_RE.finditer(r["out"]):
        start, count = int(m.group(1)), int(m.group(2)) if m.group(2) is not None else 1
        added.update(range(start, start + count))
    return added


def is_test_rust(rel):
    name = rel.rsplit("/", 1)[-1]
    return "/tests/" in rel or name == "tests.rs" or name.endswith("_tests.rs")


# --- closed 3-class A/B policy (mirrors spawn_core::stage_progress) -------- #
META_SURFACE_PATHS = ("scripts/ab-pr-gate.py", "scripts/check-code-health.py",
                      "scripts/meta-ab-eval.py", "evals/ab-gate-calibration",
                      "crates/spawn-cli/src/coord_cli/preflight.rs",
                      "crates/spawn-cli/src/gate", "crates/spawn-core/src/stage_progress.rs")
POLICY_HOTPATH_PATHS = ("crates/spawn-cli/src/dispatch", "crates/spawn-cli/src/grading",
                        "crates/spawn-core/src/grading", "crates/spawn-core/src/coord/fission.rs",
                        "crates/spawn-core/src/feature_coverage.rs", "crates/spawn-cli/src/supervise")


def path_touches(path, needle):
    """True when path is needle, inside needle/, or the needle.rs file."""
    return path == needle or path.startswith(needle + "/") or path.startswith(needle + ".rs")


def classify_ab_policy(commit_subjects, changed_files):
    """Mirror classify_ab_policy -> (policy, reason). Precedence meta > paired > direct.

    The recurring-objective branch is an objective-kind signal the PR gate lacks;
    it is classified on the Rust worker-prompt side.
    """
    paths = list(changed_files or [])
    if any(path_touches(p, n) for p in paths for n in META_SURFACE_PATHS):
        return "meta_ab_locked", "meta_verification_surface"
    summary = "\n".join(s for s in (commit_subjects or []) if s).lower()
    exempt = summary.startswith("fix(") or summary.startswith("docs(")
    perf = summary.startswith(("perf", "tune", "bench")) or any(
        k in summary for k in ("perf(", "benchmark", "speedup", "latency", "throughput", "ab test", "a/b"))
    if not exempt and perf:
        return "paired_ab_required", "performance_or_tuning_claim"
    if not exempt and any(path_touches(p, n) for p in paths for n in POLICY_HOTPATH_PATHS):
        return "paired_ab_required", "policy_or_hot_path_refactor"
    return "direct_verify", None


# --- L1 -------------------------------------------------------------------- #
def viol(rule, path, detail, line=None, stage="contract_hygiene"):
    return {"stage": stage, "rule": rule, "path": path or "", "line": line, "detail": detail}


def run_l1(root, base, allow_protected, spawn_bin=None):
    vs = []
    shas = glines(root, "rev-list", base + "..HEAD")
    for sha in shas:
        m = git(root, "log", "-1", "--format=%an%x1f%cn%x1f%B", sha)
        if m["rc"] != 0:
            continue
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
                seen_ws.add(line)
                vs.append(viol("whitespace", "", line[:200]))

    files = changed(root, base)
    if not allow_protected:
        for rel in files:
            if rel.startswith("rsi/") or rel == "rsi" or rel.startswith("scripts/rsi/"):
                vs.append(viol("protected-path", rel, "protected rsi/ or scripts/rsi/ touched without --allow-protected"))

    for rel in files:
        if not (rel.startswith("crates/") and rel.endswith(".rs")) or is_test_rust(rel):
            continue
        fp = root / rel
        if not fp.is_file():
            continue
        src = fp.read_text(encoding="utf-8", errors="replace")
        m = CFG_TEST_RE.search(src)
        added = added_line_numbers(root, base, rel)
        for i, raw in enumerate(src[:m.start()].splitlines() if m else src.splitlines(), 1):
            if added is not None and i not in added:
                continue
            hit = ENV_RE.search(raw)
            if hit:
                vs.append(viol("adr013-prod-test-env", rel, f"production code references {hit.group(0)} test env", i))
                break

    reg = load_registry(root)
    ac = added_copied(root, base)
    if reg is None:
        if ac:
            vs.append(viol("registry-missing", REGISTRY, "registry.json missing while files were added"))
    else:
        for rel in ac:
            if not excluded(rel, reg["exclusions"]) and rel not in reg["registered"]:
                vs.append(viol("registry-uncovered", rel, "added/copied file is not registered in registry.json"))
    spawn_meta = run_spawn_preflight(root, base, spawn_bin, vs)
    meta = {"commits_scanned": len(shas), "changed_files": len(files), "added_files": len(ac)}
    if spawn_meta is not None:
        meta["spawn_preflight"] = spawn_meta
    return vs, meta


def run_spawn_preflight(root, base, spawn_bin, vs):
    """Optional live cross-check: run the Rust 1-command L1 preflight and fold
    its violations into L1. Inert unless ``--spawn-bin`` is supplied."""
    if not spawn_bin:
        return None
    r = run([spawn_bin, "context", "preflight", "--repo-root", str(root), "--git-base", base],
            cwd=root, timeout=120)
    try:
        data = json.loads(r["out"])
    except ValueError:
        data = None
    if data is None:
        vs.append(viol("spawn-preflight-unavailable", spawn_bin,
                       f"preflight returned no JSON (rc={r['rc']}): {(r['err'] or r['out'])[-160:]}"))
        return {"ran": True, "ok": False, "rc": r["rc"]}
    for pv in data.get("violations", []):
        vs.append(viol("spawn-preflight:" + str(pv.get("code", "violation")),
                       pv.get("path") or "", str(pv.get("message", ""))[:200]))
    sp = data.get("stage_progress") or {}
    reached = sp.get("reached")
    return {"ran": True, "ok": bool(data.get("ok")), "rc": r["rc"], "elapsed_ms": data.get("elapsed_ms"),
            "reached": reached.get("stage") if isinstance(reached, dict) else reached,
            "failed_checks": sp.get("failed_checks")}


# --- base worktree ---------------------------------------------------------- #
def make_worktree(root, base):
    r = git(root, "rev-parse", "--verify", base)
    if r["rc"] != 0:
        raise ValueError(f"cannot resolve base {base!r}: {r['err'].strip()}")
    wt = tempfile.mkdtemp(prefix="ab-base-", dir=os.environ.get("TMPDIR") or tempfile.gettempdir())
    if git(root, "worktree", "add", "--detach", wt, r["out"].strip())["rc"] != 0:
        shutil.rmtree(wt, ignore_errors=True)
        raise ValueError(f"git worktree add failed for {base}")
    return wt


def drop_worktree(root, wt):
    if wt:
        git(root, "worktree", "remove", "--force", wt)
        shutil.rmtree(wt, ignore_errors=True)
        git(root, "worktree", "prune")


# --- L1.5 ------------------------------------------------------------------ #
def health(root):
    if not (root / HEALTH_PY).is_file():
        return {"ran": False, "ok": None, "ms": 0, "json": None}
    r = run([sys.executable, "-I", HEALTH_PY, "--json"], cwd=root, timeout=300)
    try:
        data = json.loads(r["out"])
    except ValueError:
        data = None
    return {"ran": True, "ok": bool(data and data.get("ok")) if data is not None else False,
            "ms": r["ms"], "json": data, "tail": (r["out"] + r["err"])[-400:]}


def diff_stats(root, base):
    ins = dele = files = 0
    for line in git(root, "diff", "--numstat", base)["out"].splitlines():
        p = line.split("\t")
        if len(p) < 3:
            continue
        files += 1
        if p[0].isdigit() and p[1].isdigit():  # binary numstat is '-'
            ins += int(p[0]); dele += int(p[1])
    net = ins - dele
    return {"files_changed": files, "insertions": ins, "deletions": dele, "net_loc": net,
            "redline": "OK" if net <= LOC_REVIEW else ("REVIEW" if net <= LOC_REDLINE else "REDLINE")}


def run_l15(root, base, wt):
    fails = []
    if (root / DOCS_PY).is_file():
        d = run([sys.executable, "-I", DOCS_PY], cwd=root, timeout=300)
        docs = {"ran": True, "ok": d["rc"] == 0, "elapsed_ms": d["ms"], "tail": (d["out"] + d["err"])[-500:]}
        if d["rc"] != 0:
            fails.append(viol("check-docs-failed", DOCS_PY, docs["tail"][-200:], stage="static_audit"))
    else:
        docs = {"ran": False, "ok": None, "elapsed_ms": 0}

    bh, ch = health(Path(wt)), health(root)
    if ch["ran"] and not ch["ok"]:
        for f in (ch["json"] or {}).get("findings", [])[:50]:
            fails.append(viol("code-health-finding", f.get("path", ""),
                              f"{f.get('rule')}: {f.get('detail')}", f.get("line"), "static_audit"))

    br, cr = (bh["json"] or {}).get("rust_ratchets", {}), (ch["json"] or {}).get("rust_ratchets", {})
    ratchets = {}
    for sig in sorted(set(br) | set(cr)):
        b, c = br.get(sig, {}).get("actual"), cr.get(sig, {}).get("actual")
        cap = cr.get(sig, {}).get("cap", br.get(sig, {}).get("cap"))
        delta = c - b if isinstance(b, int) and isinstance(c, int) else None
        ratchets[sig] = {"base": b, "cand": c, "cap": cap, "delta": delta}
        if isinstance(c, int) and isinstance(cap, int) and c > cap:
            fails.append(viol("ratchet-exceeded", "scripts/code-health-watch.json", f"{sig}: {c} > cap {cap}",
                              stage="static_audit"))
        if isinstance(b, int) and isinstance(c, int) and c > b:
            fails.append(viol("ratchet-regressed", "scripts/code-health-watch.json", f"{sig}: {b} -> {c}",
                              stage="static_audit"))

    bf, cf = len((bh["json"] or {}).get("findings", [])), len((ch["json"] or {}).get("findings", []))
    info = {
        "check_docs": docs,
        "code_health": {"base": {"ran": bh["ran"], "ok": bh["ok"], "elapsed_ms": bh["ms"]},
                        "cand": {"ran": ch["ran"], "ok": ch["ok"], "elapsed_ms": ch["ms"]}},
        "code_health_ms": {"base_ms": bh["ms"], "cand_ms": ch["ms"],
                           "speedup": round(bh["ms"] / ch["ms"], 3) if ch["ms"] > 0 else None},
        "ratchets": ratchets,
        "blocking_findings": {"base": bf if bh["ran"] else None, "cand": cf if ch["ran"] else None,
                              "delta": (cf - bf) if bh["ran"] and ch["ran"] else None},
        "diff_stats": diff_stats(root, base),
    }
    return info, fails


# --- L2 -------------------------------------------------------------------- #
def test_counts(text):
    p = f = 0
    for m in re.finditer(r"(\d+) passed; (\d+) failed", text):
        p, f = int(m.group(1)), int(m.group(2))
    return p, f


def run_l2(root, files, skip):
    if skip:
        return {"skipped": True, "checks": [], "failures": []}
    checks, fails = [], []
    ad = set(glines(root, "diff", "--name-only", "--diff-filter=AD", "HEAD"))
    ad.update(glines(root, "diff", "--cached", "--name-only", "--diff-filter=AD"))

    def rec(name, argv, timeout=900, tests=False):
        r = run(argv, cwd=root, timeout=timeout)
        full = r["out"] + r["err"]
        item = {"name": name, "argv": " ".join(argv), "ok": r["rc"] == 0, "elapsed_ms": r["ms"],
                "detail": full[-600:]}
        if tests:
            item["passed"], item["failed"] = test_counts(full)
        checks.append(item)
        if r["rc"] != 0:
            fails.append(viol("l2-command-failed", "", f"{name}: rc={r['rc']}", stage="scoped_build"))

    crates = sorted({p.split("/")[1] for p in files if p.startswith("crates/") and len(p.split("/")) > 2
                     and (root / "crates" / p.split("/")[1] / "Cargo.toml").is_file()})
    for c in crates:
        rec(f"clippy:{c}", ["cargo", "clippy", "-p", c, "--all-targets", "--locked", "--", "-D", "warnings"])
        # spawn-cli is bin-only (no src/lib.rs); run its unit tests via --bins.
        if (root / "crates" / c / "src" / "lib.rs").is_file():
            test_argv = ["cargo", "test", "-p", c, "--lib", "--locked"]
        else:
            test_argv = ["cargo", "test", "-p", c, "--bins", "--locked"]
        rec(f"test-lib:{c}", test_argv, tests=True)
    if any(p.startswith("web/") for p in files):
        rec("web-tsc", ["pnpm", "--dir", "web", "exec", "tsc", "--noEmit"])
        rec("web-dead-exports", ["node", "web/scripts/checkDeadExports.mjs", "--enforce"])
    shells = sorted(p for p in files if p.startswith("scripts/") and p.endswith(".sh") and (root / p).is_file())
    if shells:
        rec("shellcheck", ["shellcheck", "-S", "error", *shells])
    if any(p.startswith("docs/feature-map/") for p in files) or ad:
        rec("features-check", ["cargo", "run", "--bin", "spawn", "--locked", "--",
                               "features", "check", "--purity", "enforce", "--deps", "enforce"], timeout=1800)
    return {"skipped": False, "checks": checks, "failures": fails}


# --- L3 -------------------------------------------------------------------- #
def median(v):
    s = sorted(v)
    n = len(s)
    return 0.0 if not n else (s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2)


def pct(s, q):
    if not s:
        return 0.0
    k = (len(s) - 1) * q / 100
    lo, hi = math.floor(k), math.ceil(k)
    return float(s[lo]) if lo == hi else s[lo] + (s[hi] - s[lo]) * (k - lo)


def iqr(v):
    s = sorted(v)
    return round(pct(s, 75) - pct(s, 25), 3)


def verdict_for(speedup):
    return "IMPROVED" if speedup >= IMPROVED_AT else ("NEUTRAL_PLATEAU" if speedup >= REGRESSED_AT else "REGRESSED")


def run_l3(root, wt, benches, runs, strict):
    results, fails = [], []
    for metric, cmd in benches:
        argv = shlex.split(cmd)
        if not argv:
            fails.append(viol("bench-invalid", metric, "empty benchmark command", stage="paired_ab"))
            continue

        def once(cwd):
            return run(argv, cwd=cwd, timeout=600)

        wa, wb = once(wt), once(root)  # warmup pair, discarded
        if wa["rc"] or wb["rc"]:
            fails.append(viol("bench-command-failed", metric, f"warmup rc A={wa['rc']} B={wb['rc']}",
                              stage="paired_ab"))
        bs, cs = [], []
        for _ in range(runs):  # interleaved A, B
            a, b = once(wt), once(root)
            bs.append(a["ms"]); cs.append(b["ms"])
            if a["rc"] or b["rc"]:
                fails.append(viol("bench-command-failed", metric, f"run rc A={a['rc']} B={b['rc']}",
                                  stage="paired_ab"))
        bm, cm = median(bs), median(cs)
        speedup = round(bm / cm, 3) if cm > 0 else None
        verdict = verdict_for(speedup) if speedup is not None else "ERROR"
        results.append({"metric": metric, "cmd": cmd, "runs": runs,
                        "base_median_ms": round(bm, 2), "cand_median_ms": round(cm, 2),
                        "base_iqr_ms": iqr(bs), "cand_iqr_ms": iqr(cs), "speedup": speedup,
                        "verdict": verdict, "base_samples_ms": bs, "cand_samples_ms": cs})
        if verdict == "REGRESSED" and strict:
            fails.append(viol("bench-regression", metric, f"speedup {speedup} < {REGRESSED_AT} (strict)",
                              stage="paired_ab"))
    return {"benchmarks": results, "failures": fails, "strict": strict}


# --- progress delta -------------------------------------------------------- #
def delta(cur, prev_path):
    if not prev_path:
        return None
    try:
        pp = json.loads(Path(prev_path).read_text(encoding="utf-8")).get("stage_progress")
    except (OSError, ValueError, AttributeError):
        return None
    if not isinstance(pp, dict) or "rank" not in pp or "failed_checks" not in pp:
        return None
    cr, cf, pr, pf = cur["rank"], cur["failed_checks"], pp["rank"], pp["failed_checks"]
    if cr > pr or (cr == pr and cf < pf):
        return "advanced"
    if cr < pr or (cr == pr and cf > pf):
        return "regressed"
    return "stalled"


# --- markdown -------------------------------------------------------------- #
def badge(s):
    return {"pass": "✅ PASS", "fail": "❌ FAIL", "skip": "⏭️ SKIP"}.get(s, s)


def render_md(r):
    p = r["stage_progress"]
    L = [MARKER, "", f"# Spawn A/B PR Gate — {'✅ **ACCEPTED**' if r['verdict']=='accepted' else '❌ **REJECTED**'}", "",
         f"- **Base A:** `{r['base']['ref']}` @ `{r['base']['sha'][:10]}`",
         f"- **Candidate B:** `HEAD` @ `{r['candidate']['head_sha'][:10]}` + working tree"]
    ap = r.get("ab_policy") or {}
    if ap:
        policy_label = f"`{ap.get('policy')}`"
        if ap.get("reason"):
            policy_label += f" (`{ap['reason']}`)"
        if ap.get("override") and ap["override"] != "auto":
            policy_label += f" · override `{ap['override']}`"
        L.append(f"- **Verification Policy:** {policy_label}")
        header_benches = r["stages"].get("paired_ab", {}).get("info", {}).get("benchmarks") or []
        if ap.get("policy") == "paired_ab_required" and not header_benches:
            L.append("> Paired A/B recommended for L3 — provide paired Base A vs Candidate B "
                     "evidence (>=1.05x IMPROVED or 0.95–1.05x NEUTRAL_PLATEAU).")
        elif ap.get("policy") == "direct_verify":
            L.append("> DirectVerify — L3 A/B not required (deterministic tests/contracts).")
        elif ap.get("policy") == "meta_ab_locked":
            L.append("> MetaAB locked: frozen calibration 100% conservation + Meta-A/B; "
                     "PR-only, never self-merge.")
    if r.get("progress_delta"):
        icon = {"advanced": "🟢 advanced", "stalled": "⚪ stalled", "regressed": "🔴 regressed"}[r["progress_delta"]]
        L += [f"- **Progress delta vs previous round:** {icon}"]
    L += ["", "## Stage Gradient Ladder", "", "| Stage | Rank | Status | Elapsed |", "|---|---:|---|---:|"]
    for key, label, rank in (("contract_hygiene", "L1 ContractHygiene", R1),
                              ("static_audit", "L1.5 StaticAudit A/B", R15),
                              ("scoped_build", "L2 ScopedBuild", R2), ("paired_ab", "L3 Paired A/B", R3)):
        st = r["stages"].get(key, {})
        L.append(f"| {label} | {rank} | {badge(st.get('status','skip'))} | {ms_txt(st.get('elapsed_ms',0))} |")
    L.append(f"| **Accepted** | {ROK} | {'✅' if r['verdict']=='accepted' else '—'} | — |")

    i = r["stages"].get("static_audit", {}).get("info") or {}
    s = i.get("diff_stats") or {}
    docs = i.get("check_docs") or {}
    hm = i.get("code_health_ms") or {}
    bf = i.get("blocking_findings") or {}
    L += ["", "## Base (A) vs Candidate (B)", "",
          "| Signal | Base A | Candidate B | Note |", "|---|---:|---:|---|",
          f"| Diff files / insert / delete | — | {s.get('files_changed','-')} / +{s.get('insertions','-')} / -{s.get('deletions','-')} | net {s.get('net_loc','-')} LOC · **{s.get('redline','-')}** redline |",
          f"| check-docs | — | {badge('pass' if docs.get('ok') else ('skip' if not docs.get('ran') else 'fail'))} | {ms_txt(docs.get('elapsed_ms',0))} |",
          f"| check-code-health | {ms_txt(hm.get('base_ms',0))} | {ms_txt(hm.get('cand_ms',0))} | speedup {hm.get('speedup')}x |",
          f"| blocking findings | {bf.get('base','-')} | {bf.get('cand','-')} | delta {bf.get('delta','-')} |"]
    for sig, row in (i.get("ratchets") or {}).items():
        L.append(f"| ratchet `{sig}` | {row.get('base','-')} | {row.get('cand','-')} | cap {row.get('cap','-')} · delta {row.get('delta','-')} |")
    l2 = r["stages"].get("scoped_build", {})
    if l2.get("info") and not l2["info"].get("skipped"):
        tests = "; ".join(f"{c['name']} {c.get('passed','-')}p/{c.get('failed','-')}f"
                          for c in l2["info"].get("checks", []) if c["name"].startswith("test-lib"))
        L.append(f"| impacted crate tests | — | {tests or 'no impacted crates'} | |")
    elif r["options"].get("skip_l2"):
        L.append("| impacted crate tests | — | ⏭️ skipped (`--skip-l2`) | fast CI mode |")

    benches = r["stages"].get("paired_ab", {}).get("info", {}).get("benchmarks") or []
    if benches:
        L += ["", "## Paired A/B Benchmark", "",
              "| Metric | Base A median | Cand B median | Speedup | A IQR | B IQR | Verdict |",
              "|---|---:|---:|---:|---:|---:|---|"]
        for b in benches:
            L.append(f"| `{b['metric']}` | {b['base_median_ms']} ms | {b['cand_median_ms']} ms | {b['speedup']}x | "
                     f"{b['base_iqr_ms']} | {b['cand_iqr_ms']} | {b['verdict']} |")
    if r.get("violations"):
        L += ["", "## Structured Violations", "", "| Stage | Rule | Path | Detail |", "|---|---|---|---|"]
        for v in r["violations"]:
            d = str(v.get("detail", "")).replace("|", "\\|").replace("\n", " ")[:160]
            pth = str(v.get("path", "")).replace("|", "\\|")
            L.append(f"| {v.get('stage','')} | `{v.get('rule','')}` | {pth} | {d} |")
    return "\n".join(L).rstrip() + "\n"


# --- orchestration --------------------------------------------------------- #
def parse_benches(values):
    out = []
    for raw in values or []:
        if "=" not in raw:
            raise argparse.ArgumentTypeError(f"--bench expects name=command, got {raw!r}")
        name, cmd = (x.strip() for x in raw.split("=", 1))
        if not name or not cmd:
            raise argparse.ArgumentTypeError(f"--bench expects name=command, got {raw!r}")
        out.append((name, cmd))
    return out


def resolve_root(given):
    if given:
        root = Path(given).resolve()
        if not root.is_dir():
            raise ValueError(f"--root is not a directory: {root}")
        return root
    r = run(["git", "rev-parse", "--show-toplevel"])
    if r["rc"] != 0:
        raise ValueError("not inside a git worktree and --root not given")
    return Path(r["out"].strip()).resolve()


def main(argv=None):
    ap = argparse.ArgumentParser(description="Spawn 4-stage gradient A/B PR gate")
    ap.add_argument("--base", default="origin/main")
    ap.add_argument("--root", default=None)
    ap.add_argument("--prev-json", default=None)
    ap.add_argument("--skip-l2", action="store_true")
    ap.add_argument("--allow-protected", action="store_true")
    ap.add_argument("--bench", action="append", default=[], metavar="name=cmd")
    ap.add_argument("--bench-runs", type=int, default=5)
    ap.add_argument("--json-out", default=None)
    ap.add_argument("--md-out", default=None)
    ap.add_argument("--spawn-bin", default=None, help="optional spawn binary for the live L1 preflight cross-check")
    ap.add_argument("--no-strict-regression", action="store_true")
    ap.add_argument("--ab-policy", choices=("auto", "direct", "paired", "meta"), default="auto",
                    help="override the auto-classified 3-class verification policy")
    a = ap.parse_args(argv)
    try:
        root, benches = resolve_root(a.root), parse_benches(a.bench)
    except (ValueError, argparse.ArgumentTypeError) as e:
        print(f"ab-pr-gate: {e}", file=sys.stderr)
        return 2

    base = git(root, "rev-parse", "--verify", a.base)
    if base["rc"] != 0:
        print(f"ab-pr-gate: cannot resolve base {a.base!r}: {base['err'].strip()}", file=sys.stderr)
        return 2
    report = {"tool": "spawn-ab-pr-gate", "version": 1, "generated_at": iso_now(),
              "base": {"ref": a.base, "sha": base["out"].strip()},
              "candidate": {"root": str(root), "head_sha": git(root, "rev-parse", "HEAD")["out"].strip()},
              "options": {"skip_l2": a.skip_l2, "strict_regression": not a.no_strict_regression,
                          "allow_protected": a.allow_protected, "bench_runs": a.bench_runs},
              "stage_progress": {"reached": "contract_hygiene", "rank": R1, "failed_checks": 0},
              "verdict": "rejected", "progress_delta": None, "stages": {}, "violations": []}

    base_sha = base["out"].strip()
    commit_subjects = glines(root, "log", "--format=%s", f"{base_sha}..HEAD")
    changed_files = changed(root, a.base)
    auto_policy, auto_reason = classify_ab_policy(commit_subjects, changed_files)
    policy_override = {"direct": "direct_verify", "paired": "paired_ab_required",
                       "meta": "meta_ab_locked"}.get(a.ab_policy)
    report["ab_policy"] = {
        "policy": policy_override or auto_policy,
        "reason": auto_reason,
        "override": a.ab_policy,
    }

    def stage(key, status, ms, info=None):
        report["stages"][key] = {"status": status, "elapsed_ms": ms, "info": info or {}}

    def finish():
        report["progress_delta"] = delta(report["stage_progress"], a.prev_json)
        md = render_md(report)
        if a.json_out:
            jp = Path(a.json_out); jp.parent.mkdir(parents=True, exist_ok=True)
            jp.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        if a.md_out:
            mp = Path(a.md_out); mp.parent.mkdir(parents=True, exist_ok=True)
            mp.write_text(md, encoding="utf-8")
        sp = report["stage_progress"]
        print(f"ab-pr-gate: {report['verdict'].upper()} reached={sp['reached']} rank={sp['rank']} "
              f"failed_checks={sp['failed_checks']} delta={report['progress_delta']}")
        return 0 if report["verdict"] == "accepted" else 1

    def stop(reached, rank, fails, key, status, ms, info):
        report["violations"].extend(fails)
        stage(key, status, ms, info)
        report["stage_progress"] = {"reached": reached, "rank": rank, "failed_checks": len(fails)}
        return finish()

    t0 = time.perf_counter()
    l1v, l1meta = run_l1(root, a.base, a.allow_protected, a.spawn_bin)
    l1ms = int((time.perf_counter() - t0) * 1000)
    if l1v:
        return stop("contract_hygiene", R1, l1v, "contract_hygiene", "fail", l1ms, {"meta": l1meta, "violations": l1v})
    stage("contract_hygiene", "pass", l1ms, {"meta": l1meta})

    wt = None
    try:
        wt = make_worktree(root, a.base)
        t0 = time.perf_counter()
        info15, f15 = run_l15(root, a.base, wt)
        ms15 = int((time.perf_counter() - t0) * 1000)
        if f15:
            return stop("static_audit", R15, f15, "static_audit", "fail", ms15, info15)
        stage("static_audit", "pass", ms15, info15)

        files = changed_files
        t0 = time.perf_counter()
        l2 = run_l2(root, files, a.skip_l2)
        ms2 = int((time.perf_counter() - t0) * 1000)
        if l2["failures"]:
            return stop("scoped_build", R2, l2["failures"], "scoped_build", "fail", ms2, l2)
        stage("scoped_build", "skip" if a.skip_l2 else "pass", ms2, l2)

        t0 = time.perf_counter()
        l3 = run_l3(root, wt, benches, a.bench_runs, not a.no_strict_regression)
        ms3 = int((time.perf_counter() - t0) * 1000)
        if l3["failures"]:
            return stop("paired_ab", R3, l3["failures"], "paired_ab", "fail", ms3, l3)
        stage("paired_ab", "pass" if benches else "skip", ms3, l3)
        report["stage_progress"] = {"reached": "accepted", "rank": ROK, "failed_checks": 0}
        report["verdict"] = "accepted"
        return finish()
    finally:
        drop_worktree(root, wt)


if __name__ == "__main__":
    raise SystemExit(main())
