#!/usr/bin/env python3
"""Cross-repo 5-link cryptographic chain proof & sealed verdict verifier for Spawn mobile clients.

Links (L0..L4, each binds prev_hash == previous output_hash; fail-closed) + L5 sealed verdict:
  L0 spec_intent_anchor        L1 cairn_formal_wiring (Rust + 4 Go siblings + SQL anchors)
  L2 feature_map_graph_purity  L3 cross_repo_contract_parity (18 fixtures + 25 ADT/INV-2 + matrix)
  L4 dual_client_automated_e2e (Android receipt + mandatory --apk + web-e2e.sh + real-serve iOS smoke)
"""
from __future__ import annotations

import argparse, copy, hashlib, json, os, re, secrets, shutil, socket, subprocess, sys, time, urllib.request
from pathlib import Path
from typing import Any

PROTECTED_PG_PORTS = {5432, 15432, 15433, 55510, 56741, 56742}
OWNER_MARKER = ".spawn-mobile-chain-pg-owner"
GO_SIBLINGS = {"l0_budget": "executor/l0_budget_verified.go", "lease_fence": "leases/lease_fence_verified.go", "result_outcome": "result/result_outcome_verified.go", "tier_watermarks": "tiers/tier_watermarks_verified.go"}
CANONICAL_LINK_NAMES = ("spec_intent_anchor", "cairn_formal_wiring", "feature_map_graph_purity", "cross_repo_contract_parity", "dual_client_automated_e2e")
ENVELOPE_KEYS = frozenset({"schema_version", "verdict", "generated_at_utc", "continuity_ratio", "tightness_min", "tamper_selftest_passed", "integrity_errors", "root_hash"})
PROOF_KEYS = ENVELOPE_KEYS | {"links", "envelope_sha256"}
ALIGNMENT_MATRIX = [dict(zip(("capability", "spawn_web_ios", "android_cap", "status"), row)) for row in (
    ("home_closed_adt", "web/src/homeModel.ts", "cap-home-closed-adt-read-model", "aligned"),
    ("delivery_scorecard_mece", "crates/spawn-postgres/src/delivery_outcome.rs", "cap-delivery-scorecard-readonly-v101", "aligned"),
    ("feature_map_priority", "web/src/features.ts", "cap-feature-map-mindmap", "aligned"),
    ("master_control_outbox", "web/src/outbox.ts", "cap-master-feed-history-outbox", "aligned"),
    ("nodes_and_governance", "web/src/nodes.ts", "cap-mesh-nodes-telemetry", "aligned"),
    ("capabilities_grading_episodes", "web/src/grading.ts", "cap-capabilities-grading-episodes", "aligned"),
    ("subagent_isolation_policy", "web/src/components/PushCardView.tsx", "cap-subagent-readonly-lockout", "aligned_inv2_readonly"),
    ("pwa_push_mobile_shell", "web/src/pwa/sw.js", "cap-wcag-adaptive-shell-and-r8-build", "aligned"),
    ("e2e_v2_crypto", "crates/spawn-node-proto/testdata/spawn-e2e-v2", "cap-spawn-e2e-v2-crypto", "parked_until_consumer"),
)]
SMOKE_JS = """import { findChrome, launchBrowser } from __CDP__;
const origin = __ORIGIN__, outDir = __OUT__, token = process.env.SPAWN_SMOKE_TOKEN || "";
if (!token) throw new Error("missing SPAWN_SMOKE_TOKEN");
const chrome = findChrome(); if (!chrome) throw new Error("no chromium found");
const browser = await launchBrowser({ binary: chrome }), checks = [];
try { for (const vp of [{ name: "iphone", width: 390, height: 844, scale: 2, mobile: true }, { name: "ipad", width: 740, height: 1100, scale: 2, mobile: true }]) {
  const page = await browser.newPage(vp);
  await page.beforeLoad(`try { if (location.origin === ${JSON.stringify(origin)}) localStorage.setItem("spawn.serve.token", ${JSON.stringify(token)}); } catch {}`);
  await page.goto(origin + "/#/push?p=" + encodeURIComponent(JSON.stringify({ title: "Chain smoke", status: "delivered", cost_micro_usd: 12000, link: "/#/missions" })));
  await page.waitFor(() => document.body.innerText.includes("Chain smoke"), { what: vp.name + " push card" });
  const meta = await page.evaluate(() => ({ capable: document.querySelector('meta[name="apple-mobile-web-app-capable"]')?.content, title: document.querySelector('meta[name="apple-mobile-web-app-title"]')?.content, viewport: document.querySelector('meta[name="viewport"]')?.content, overflow: document.documentElement.scrollWidth - window.innerWidth }));
  await page.screenshot(outDir + "/ios-pwa-" + vp.name + "-push.png");
  await page.evaluate(() => { history.replaceState(null, "", "#/"); location.reload(); });
  await page.waitFor(() => document.querySelector("main") !== null && !document.body.innerText.includes("输入令牌"), { what: vp.name + " authenticated shell" });
  await new Promise((r) => setTimeout(r, 900));
  const fleetOverflow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
  await page.screenshot(outDir + "/ios-pwa-" + vp.name + "-home.png");
  const routes = [
    { h: "#/inbox", s: "inbox", t: '[aria-label="待处理队列"]' },
    { h: "#/features", s: "features", t: "导图" },
    { h: "#/grading", s: "grading", t: "模型评估与路由" },
    { h: "#/scorecard", s: "scorecard", t: "系统交付综合分" },
    { h: "#/hardware", s: "hardware", t: "硬件监控" },
  ];
  const routeOverflows = {};
  let activeTabClipped = false;
  for (const rt of routes) {
    await page.evaluate((h) => { location.hash = h; }, rt.h);
    await page.waitFor((w) => document.querySelector("main") !== null && (w.startsWith("[") ? document.querySelector(w) !== null : document.body.innerText.includes(w)), { what: vp.name + " " + rt.s }, rt.t);
    await new Promise((r) => setTimeout(r, 700));
    routeOverflows[rt.s] = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
    const clipped = await page.evaluate(() => { const a = document.querySelector('nav a[aria-current="page"]'), n = a?.closest("nav"); if (!a || !n) return true; const ar = a.getBoundingClientRect(), nr = n.getBoundingClientRect(); return ar.left < nr.left - 1 || ar.right > nr.right + 1; });
    if (clipped) activeTabClipped = true;
    await page.screenshot(outDir + "/ios-pwa-" + vp.name + "-" + rt.s + ".png");
  }
  checks.push({ vp: vp.name, meta, fleetOverflow, routeOverflows, activeTabClipped, errors: page.errors }); await page.close();
} } finally { await browser.close(); } console.log(JSON.stringify(checks));"""

canonical_json = lambda obj: json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
sha256_bytes = lambda data: hashlib.sha256(data).hexdigest()

def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""): h.update(chunk)
    return h.hexdigest()

def sha256_dir(root: Path) -> str:
    h = hashlib.sha256()
    for p in sorted(root.rglob("*")):
        if p.is_file():
            h.update(p.relative_to(root).as_posix().encode("utf-8") + b"\0" + sha256_file(p).encode("ascii") + b"\n")
    return h.hexdigest()

def run_cmd(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None, timeout: int = 300) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, cwd=str(cwd) if cwd else None, env=env, text=True, capture_output=True, timeout=timeout)

def git_head(repo: Path) -> str:
    res = run_cmd(["git", "-C", str(repo), "rev-parse", "HEAD"], timeout=15)
    return res.stdout.strip() if res.returncode == 0 else "unknown"

def make_link(index: int, name: str, prev_hash: str, inputs: dict[str, Any], evidence: dict[str, Any], tightness: float, passed: bool) -> dict[str, Any]:
    payload = {"index": index, "name": name, "prev_hash": prev_hash, "passed": passed, "tightness": round(float(tightness), 6), "inputs": inputs, "evidence": evidence}
    payload["output_hash"] = sha256_bytes(canonical_json(payload))
    return payload

def verify_chain_integrity(links: Any) -> tuple[bool, float, list[str]]:
    if not isinstance(links, list) or len(links) != len(CANONICAL_LINK_NAMES):
        return False, 0.0, [f"expected {len(CANONICAL_LINK_NAMES)} list links (L0..L4)"]
    errors, expected_prev, valid_edges = [], "0" * 64, 0
    for i, link in enumerate(links):
        if not isinstance(link, dict):
            errors.append(f"L{i}: non-dict link"); expected_prev = ""; continue
        if type(link.get("index")) is not int or link.get("index") != i: errors.append(f"L{i}: index mismatch {link.get('index')}")
        if link.get("name") != CANONICAL_LINK_NAMES[i]: errors.append(f"L{i}: name mismatch {link.get('name')}")
        if link.get("prev_hash") != expected_prev: errors.append(f"L{i}: prev_hash break")
        else: valid_edges += 1
        if link.get("output_hash") != sha256_bytes(canonical_json({k: v for k, v in link.items() if k != "output_hash"})):
            errors.append(f"L{i}: output_hash tamper detected")
        expected_prev = str(link.get("output_hash", ""))
    return not errors, round(valid_edges / len(links), 6), errors

def compute_envelope_sha256(proof: dict[str, Any]) -> str:
    return sha256_bytes(canonical_json({k: v for k, v in proof.items() if k not in ("envelope_sha256", "links")}))

def _rehash_chain(links: list[dict[str, Any]]) -> list[dict[str, Any]]:
    out, prev = copy.deepcopy(links), "0" * 64
    for l in out:
        l["prev_hash"] = prev
        l["output_hash"] = sha256_bytes(canonical_json({k: v for k, v in l.items() if k != "output_hash"}))
        prev = l["output_hash"]
    return out

def verify_sealed_proof(proof: Any) -> tuple[bool, list[str]]:
    if not isinstance(proof, dict): return False, ["proof must be a JSON object"]
    extra, missing = sorted(set(proof) - PROOF_KEYS), sorted(PROOF_KEYS - set(proof))
    links = proof.get("links")
    ok, ratio, errs = verify_chain_integrity(links)
    if extra: errs.append(f"unexpected top-level keys: {extra}")
    if missing: errs.append(f"missing top-level keys: {missing}")
    if type(proof.get("schema_version")) is not int or proof.get("schema_version") != 1: errs.append(f"schema_version={proof.get('schema_version')!r}")
    if not isinstance(proof.get("generated_at_utc"), str) or not proof["generated_at_utc"].strip(): errs.append("invalid generated_at_utc")
    if proof.get("integrity_errors") != []: errs.append(f"integrity_errors={proof.get('integrity_errors')!r}")
    if proof.get("root_hash") != (links[-1].get("output_hash") if isinstance(links, list) and links and isinstance(links[-1], dict) else None): errs.append("root_hash mismatch")
    if proof.get("envelope_sha256") != compute_envelope_sha256(proof): errs.append("envelope_sha256 tamper detected")
    if proof.get("verdict") != "CHAIN_VERIFIED_TIGHT": errs.append(f"verdict={proof.get('verdict')}")
    if ratio != 1.0 or type(proof.get("continuity_ratio")) not in (int, float) or float(proof["continuity_ratio"]) != 1.0: errs.append(f"continuity_ratio={proof.get('continuity_ratio')}")
    if type(proof.get("tightness_min")) not in (int, float) or float(proof["tightness_min"]) != 1.0 or not isinstance(links, list) or any(not isinstance(l, dict) or l.get("passed") is not True or type(l.get("tightness")) not in (int, float) or float(l["tightness"]) != 1.0 for l in links): errs.append("tightness<1.0")
    if proof.get("tamper_selftest_passed") is not True: errs.append("tamper_selftest_passed!=true")
    return ok and not errs, errs

def tamper_selftest(links: list[dict[str, Any]]) -> bool:
    if not isinstance(links, list) or len(links) < 3: return False
    b1, b2, b3, b5 = copy.deepcopy(links), copy.deepcopy(links), copy.deepcopy(links[:-1]), copy.deepcopy(links)
    b1[2]["prev_hash"], b2[1]["passed"], b5[0]["name"] = "f" * 64, False, "tampered"
    good = {"schema_version": 1, "verdict": "CHAIN_VERIFIED_TIGHT", "generated_at_utc": "2026-01-01T00:00:00Z", "continuity_ratio": 1.0, "tightness_min": 1.0, "tamper_selftest_passed": True, "integrity_errors": [], "root_hash": links[-1]["output_hash"], "links": copy.deepcopy(links)}
    good["envelope_sha256"] = compute_envelope_sha256(good)
    def mut(rehash: bool, **kw: Any) -> dict[str, Any]:
        m = copy.deepcopy(good); m.update(kw)
        if rehash: m["envelope_sha256"] = compute_envelope_sha256(m)
        return m
    y_links = copy.deepcopy(links); y_links[0]["passed"] = "yes"; y_links = _rehash_chain(y_links)
    bad_sealed = [mut(False, generated_at_utc="1999-01-01T00:00:00Z"), mut(True, verdict="FAKE"), mut(True, tightness_min=0.5),
                  mut(True, extra_key=1), mut(True, integrity_errors=["x"]), mut(True, schema_version=999),
                  mut(True, links=y_links, root_hash=y_links[-1]["output_hash"])]
    return all(not verify_chain_integrity(b)[0] for b in (b1, b2, b3, None, b5)) and verify_sealed_proof(good)[0] and all(not verify_sealed_proof(m)[0] for m in bad_sealed)

def link_l0(spawn_repo: Path, android_repo: Path, node_repo: Path) -> dict[str, Any]:
    anchors = {
        "spawn_manual": spawn_repo / "docs/SPAWN-MANUAL.tree.md", "spawn_registry": spawn_repo / "docs/feature-map/registry.json",
        "android_registry": android_repo / "docs/feature-map/registry.json", "android_feature_map_md": android_repo / "docs/feature-map.md",
        "spawn_ios_manifest": spawn_repo / "web/src/pwa/manifest.webmanifest", "spawn_ios_sw": spawn_repo / "web/src/pwa/sw.js",
        "spawn_head_ref": spawn_repo / "docs/api.md",
    }
    hashes, missing = {}, []
    for k, p in sorted(anchors.items()):
        if p.is_file(): hashes[k] = sha256_file(p)
        else: missing.append(k)
    ca_files = sorted((spawn_repo / "spec/cairn").glob("*.ca"))
    for ca in ca_files: hashes[f"cairn:{ca.stem}"] = sha256_file(ca)
    s_reg = json.loads((spawn_repo / "docs/feature-map/registry.json").read_text(encoding="utf-8"))
    a_reg = json.loads((android_repo / "docs/feature-map/registry.json").read_text(encoding="utf-8"))
    s_int, a_int = {x["id"] for x in s_reg.get("intent", [])}, {x["id"] for x in a_reg.get("intent", [])}
    shared = sorted(s_int & a_int)
    s_feats = [f for f in s_reg.get("features", []) if f.get("kind") != "domain"]
    g_s, g_a = sum(1 for f in s_feats if f.get("derives_from")), sum(1 for c in a_reg.get("capabilities", []) if c.get("derives_from"))
    total = len(s_feats) + len(a_reg.get("capabilities", []))
    intent_ratio = (g_s + g_a) / total if total else 0.0
    anchor_ratio = len(hashes) / (len(anchors) + len(ca_files)) if (anchors or ca_files) else 0.0
    tightness = min(intent_ratio, anchor_ratio)
    passed = (not missing) and bool(ca_files) and len(shared) == len(s_int) and tightness == 1.0
    return make_link(0, "spec_intent_anchor", "0" * 64,
        {"spawn_head": git_head(spawn_repo), "android_head": git_head(android_repo), "node_head": git_head(node_repo)},
        {"anchors_hashed": len(hashes), "missing": missing, "hashes": hashes, "shared_intents": shared,
         "grounded_spawn": f"{g_s}/{len(s_feats)}", "grounded_android": f"{g_a}/{len(a_reg.get('capabilities', []))}", "intent_grounding_ratio": round(intent_ratio, 6)},
        tightness, passed)

def link_l1(prev_hash: str, spawn_repo: Path, node_repo: Path) -> dict[str, Any]:
    res = run_cmd([sys.executable, "-I", str(spawn_repo / "scripts/check-cairn-wiring.py")], cwd=spawn_repo, timeout=60)
    out = (res.stdout + "\n" + res.stderr).strip()
    m = re.search(r"wired_kernels=(\d+)/(\d+),\s*sibling_go_checked=(\d+),\s*sql_anchors=(\d+)", out)
    go_checked, go_mismatches = 0, []
    for stem, rel in sorted(GO_SIBLINGS.items()):
        pf, gp = spawn_repo / "spec/cairn" / f"{stem}.proof.json", node_repo / rel
        want = json.loads(pf.read_text(encoding="utf-8")).get("go_sha256") if pf.is_file() else None
        if not gp.is_file() or not isinstance(want, str): go_mismatches.append(f"{stem}:missing")
        elif sha256_file(gp) != want: go_mismatches.append(f"{stem}:sha256_mismatch")
        else: go_checked += 1
    if m and res.returncode == 0:
        w, total, _, sql_n = int(m.group(1)), int(m.group(2)), int(m.group(3)), int(m.group(4))
        tightness = min((w / total) if total else 0.0, go_checked / len(GO_SIBLINGS), 1.0 if sql_n >= 2 else 0.0)
    else: w = total = sql_n = 0; tightness = 0.0
    return make_link(1, "cairn_formal_wiring", prev_hash, {"spawn_repo": spawn_repo.name, "node_repo": node_repo.name},
        {"exit_code": res.returncode, "wired_kernels": f"{w}/{total}", "sibling_go_checked": go_checked, "sibling_go_mismatches": go_mismatches, "sql_anchors": sql_n, "output_tail": out[-400:]},
        tightness, res.returncode == 0 and not go_mismatches and tightness == 1.0)

def link_l2(prev_hash: str, spawn_repo: Path, android_repo: Path, spawn_bin: Path) -> dict[str, Any]:
    env = {**os.environ, "PATH": f"{spawn_bin.parent}:{os.environ.get('PATH', '')}"}
    r_sd = run_cmd([sys.executable, "-I", str(spawn_repo / "scripts/check-docs.py")], cwd=spawn_repo, env=env, timeout=90)
    r_sf = run_cmd([str(spawn_bin), "features", "check", "--root", str(spawn_repo), "--purity", "enforce", "--deps", "enforce"], cwd=spawn_repo, env=env, timeout=120)
    r_ad, r_af = run_cmd([sys.executable, "-I", str(android_repo / "scripts/check-docs.py")], cwd=android_repo, timeout=60), run_cmd([sys.executable, "-I", str(android_repo / "scripts/check-features.py"), "--json"], cwd=android_repo, timeout=60)
    try: a_rep = json.loads(r_af.stdout) if r_af.returncode == 0 else {}
    except json.JSONDecodeError: a_rep = {}
    checks = [r_sd.returncode == 0, r_sf.returncode == 0, r_ad.returncode == 0, r_af.returncode == 0 and bool(a_rep.get("ok")), len(a_rep.get("isolated_capabilities", ["?"])) == 0, len(a_rep.get("cycles", ["?"])) == 0, len(a_rep.get("dangling_edges", ["?"])) == 0]
    return make_link(2, "feature_map_graph_purity", prev_hash, {"spawn_bin_sha256": sha256_file(spawn_bin)},
        {"spawn_docs_rc": r_sd.returncode, "spawn_features_rc": r_sf.returncode, "spawn_features_tail": (r_sf.stdout + r_sf.stderr).strip()[-350:], "android_docs_rc": r_ad.returncode, "android_features_rc": r_af.returncode, "android_capabilities": a_rep.get("capabilities"), "android_relations_total": a_rep.get("relations_total"), "android_isolated": a_rep.get("isolated_capabilities"), "android_wild": len(a_rep.get("wild", [])), "android_stale": len(a_rep.get("stale", []))}, sum(checks) / len(checks), all(checks))
def _ts_tags(t: str, n: str) -> set[str]:
    m = re.search(rf"const\s+{re.escape(n)}\s*=\s*\[(.*?)\]\s*as\s+const", t, flags=re.S); return set(re.findall(r'"([a-z0-9_]+)"', m.group(1))) if m else set()
def _kt_tags(t: str, k: str) -> set[str]:
    i = t.find(k); m = re.search(r"listOf\((.*?)\)", t[i:i + 2000], flags=re.S) if i >= 0 else None; return set(re.findall(r'"([a-z0-9_]+)"', m.group(1))) if m else set()
def _ts_union_tags(t: str, n: str) -> set[str]:
    m = re.search(rf"export type {re.escape(n)}\s*=([\s\S]*?);\s*(?:\n\n|\nexport |\Z)", t); return set(re.findall(r'kind:\s*"([a-z_]+)"', m.group(1))) if m else set()
def link_l3(prev_hash: str, spawn_repo: Path, node_repo: Path, android_repo: Path) -> dict[str, Any]:
    pairs = [("home-answer.json", spawn_repo / "web/test/fixtures/home-answer.json", android_repo / "app/src/test/resources/home/home-answer.json"),
             ("home-recovery-blocked.json", spawn_repo / "web/test/fixtures/home-recovery-blocked.json", android_repo / "app/src/test/resources/home/home-recovery-blocked.json"),
             ("spawn-e2e-v2/vectors.json", spawn_repo / "web/test/fixtures/spawn-e2e-v2/vectors.json", android_repo / "app/src/test/resources/spawn-e2e-v2/vectors.json"),
             ("spawn-e2e-v2/reject.json", spawn_repo / "web/test/fixtures/spawn-e2e-v2/reject.json", android_repo / "app/src/test/resources/spawn-e2e-v2/reject.json"),
             ("android-gui-v1/MANIFEST.sha256", node_repo / "testdata/android-gui-v1/MANIFEST.sha256", android_repo / "app/src/test/resources/android-gui-v1/MANIFEST.sha256")]
    for line in (node_repo / "testdata/android-gui-v1/MANIFEST.sha256").read_text(encoding="utf-8").splitlines():
        parts = line.split()
        if len(parts) == 2: name = parts[1].lstrip("*"); pairs.append((f"android-gui-v1/{name}", node_repo / "testdata/android-gui-v1" / name, android_repo / "app/src/test/resources/android-gui-v1" / name))
    fixtures = {lbl: a.is_file() and b.is_file() and sha256_file(a) == sha256_file(b) for lbl, a, b in pairs}
    rd = lambda p: p.read_text(encoding="utf-8")
    ts_home, ts_rec, ts_as = rd(spawn_repo / "web/src/homeModel.ts"), rd(spawn_repo / "web/src/taskRecovery.ts"), rd(spawn_repo / "web/src/agentStatus.ts")
    kt_norm, kt_models = rd(android_repo / "app/src/main/java/dev/spawn/android/data/network/HomeNormalizer.kt"), rd(android_repo / "app/src/main/java/dev/spawn/android/data/model/HomeModels.kt")
    kt_fleet = rd(android_repo / "app/src/main/java/dev/spawn/android/data/model/FleetModels.kt")
    kt_score, kt_feat = rd(android_repo / "app/src/main/java/dev/spawn/android/data/model/DeliveryScorecardModels.kt"), rd(android_repo / "app/src/main/java/dev/spawn/android/data/model/FeatureMapModels.kt")
    kt_feat_ui = rd(android_repo / "app/src/main/java/dev/spawn/android/ui/features/FeatureMapScreen.kt")
    kt_node = rd(android_repo / "app/src/main/java/dev/spawn/android/data/model/NodeModels.kt")
    kt_gov, kt_api = rd(android_repo / "app/src/main/java/dev/spawn/android/data/model/RuntimeGovernanceModels.kt"), rd(android_repo / "app/src/main/java/dev/spawn/android/data/network/SpawnApiClient.kt")
    ts_ep, ts_gr = rd(spawn_repo / "web/src/episodes.ts"), rd(spawn_repo / "web/src/grading.ts")
    ts_nd, ts_ft = rd(spawn_repo / "web/src/nodes.ts"), rd(spawn_repo / "web/src/features.ts")
    rs_gr = rd(spawn_repo / "crates/spawn-core/src/grading.rs")
    _kt_enum = lambda name: set(re.findall(r'[A-Z_]+\("([a-z_]+)"', kt_models.split(f"enum class {name}", 1)[1].split("}", 1)[0]))
    _kt_file_enum = lambda src, name: set(re.findall(r'[A-Z_]+\("([a-z_]+)"', src.split(f"enum class {name}", 1)[1].split("}", 1)[0]))
    ts_r, kt_r, ts_s, kt_s = _ts_tags(ts_home, "REASON_KINDS"), _kt_tags(kt_norm, "private fun reason("), _ts_tags(ts_home, "SUBJECT_KINDS"), _kt_tags(kt_norm, "private fun actionSubject(")
    ts_b, kt_b = _ts_tags(ts_home, "BUCKETS"), _kt_enum("AgentLiveBucket")
    ts_a, kt_a, ts_tn, kt_tn, ts_ch, kt_ch = _ts_tags(ts_home, "ASKS"), _kt_enum("AskCode"), _ts_tags(ts_home, "TONES"), _kt_enum("SystemHealthTone"), _ts_tags(ts_home, "CHOICE_ACTIONS"), _kt_enum("ChoiceAction")
    ts_oh, kt_oh, ts_dc, kt_dc = _ts_tags(ts_home, "OPS_HANDLERS"), _kt_enum("OpsHandler"), _ts_tags(ts_home, "DOWN_CAUSES"), _kt_enum("SupervisorDownCause")
    ts_sr, kt_sr, ts_hns, kt_hns, ts_at, kt_at = _ts_tags(ts_home, "SOURCES"), _kt_enum("HomeSource"), _ts_tags(ts_home, "NODE_STATES"), _kt_enum("HomeNodeState"), _ts_tags(ts_home, "ACTION_TONES"), _kt_enum("ActionTone")
    ts_fa_m = re.search(r"export type Ask\s*=([\s\S]*?);\s*(?:\n\n|\nexport |\Z)", ts_as)
    ts_fa = set(re.findall(r'what:\s*"([a-z_]+)"', ts_fa_m.group(1))) if ts_fa_m else set()
    kt_fa = set(re.findall(r'"([a-z_]+)"\s*->', kt_fleet.split("private fun normalizeAsk(", 1)[1].split("private fun normalizeEnd(", 1)[0]))
    ts_fs = _ts_union_tags(ts_as, "AgentStatus")
    kt_fs = set(re.findall(r'"([a-z_]+)"\s*->', kt_fleet.split("fun normalizeAgentStatus(", 1)[1].split("private fun normalizeAsk(", 1)[0]))
    ts_fe_m = re.search(r"export type End\s*=([\s\S]*?);\s*(?:\n\n|\nexport |\Z)", ts_as)
    ts_fe = set(re.findall(r'how:\s*"([a-z_]+)"', ts_fe_m.group(1))) if ts_fe_m else set()
    kt_fe = set(re.findall(r'"([a-z_]+)"\s*->', kt_fleet.split("private fun normalizeEnd(", 1)[1].split("private fun normalizeHealth(", 1)[0]))
    ts_eo = _ts_tags(ts_ep, "EPISODE_OUTCOMES")
    kt_eo = set(re.findall(r'[A-Z_]+\("([a-z_]+)"', kt_gov.split("enum class EpisodeOutcome", 1)[1].split("companion object", 1)[0])) - {"unknown"}
    rs_ps_m = re.search(r"pub const ALL:\s*\[Self;\s*\d+\]\s*=\s*\[(.*?)\];", rs_gr.split("impl PresetState", 1)[1].split("impl_str_enum!", 1)[0], flags=re.S)
    rs_ps = {x.lower() for x in re.findall(r"Self::([A-Za-z]+)", rs_ps_m.group(1))} if rs_ps_m else set()
    ts_ps_m = re.search(r"export type PresetState\s*=([\s\S]*?);", ts_gr)
    ts_ps = (set(re.findall(r'"([a-z_]+)"', ts_ps_m.group(1))) - {"unknown"}) if ts_ps_m else set()
    kt_ps = set(re.findall(r'"([a-z_]+)"', kt_gov.split("fun stateLabel()", 1)[1].split("}", 1)[0]))
    ts_ns_m = re.search(r"export type NodeState\s*=([\s\S]*?);", ts_nd)
    ts_ns = set(re.findall(r'"([a-z_]+)"', ts_ns_m.group(1))) if ts_ns_m else set()
    kt_ns = _kt_file_enum(kt_node, "NodeState")
    ts_ft, kt_ft = _ts_tags(ts_ft, "STATES"), _kt_file_enum(kt_feat, "FeatureState")
    ts_h, kt_h, ts_hr, kt_hr = _ts_union_tags(ts_rec, "HandlerKind"), _kt_tags(kt_norm, "private fun taskHandlerKind("), _ts_union_tags(ts_rec, "HumanDecisionReason"), _kt_tags(kt_norm, "private fun humanDecisionReason(")
    inv2_bad = [m for m in re.findall(r"\bfun\s+([A-Za-z0-9_]+)\s*\(", kt_api) if any(tok in m.lower() for tok in ("input", "sendkey", "key", "act", "approval", "restart", "reassign", "resume"))]
    a_ids = {c["id"] for c in json.loads(rd(android_repo / "docs/feature-map/registry.json")).get("capabilities", [])}
    adt = {"home_reason_kinds": bool(ts_r) and ts_r == kt_r, "home_subject_kinds": bool(ts_s) and ts_s == kt_s, "home_agent_buckets": bool(ts_b) and ts_b == kt_b,
           "home_ask_codes": bool(ts_a) and ts_a == kt_a, "fleet_agent_asks": bool(ts_fa) and ts_fa == kt_fa,
           "fleet_agent_statuses": bool(ts_fs) and ts_fs == kt_fs, "fleet_agent_ends": bool(ts_fe) and ts_fe == kt_fe,
           "episode_outcomes": bool(ts_eo) and ts_eo == kt_eo, "grading_preset_states": bool(rs_ps) and rs_ps == ts_ps and ts_ps <= kt_ps,
           "node_states": bool(ts_ns) and ts_ns == kt_ns, "feature_states": bool(ts_ft) and ts_ft == kt_ft,
           "feature_cairn_proof_parity": all(k in kt_feat for k in ("cairn_proof", "verified_ok", "unit_names")) and "Cairn 已验证" in kt_feat_ui,
           "home_ops_handlers": bool(ts_oh) and ts_oh == kt_oh, "home_down_causes": bool(ts_dc) and ts_dc == kt_dc,
           "home_sources": bool(ts_sr) and ts_sr == kt_sr, "home_node_states": bool(ts_hns) and ts_hns == kt_hns, "home_action_tones": bool(ts_at) and ts_at == kt_at,
           "home_health_tones": bool(ts_tn) and ts_tn == kt_tn, "home_choice_actions": bool(ts_ch) and ts_ch == kt_ch,
           "home_upgrade_and_residents": all(k in kt_norm for k in ("private fun upgrade(", "private fun residentState(", "private fun attentionBucket(")),
           "home_handler_kind_object_parity": bool(ts_h) and ts_h == kt_h and bool(ts_hr) and ts_hr == kt_hr and 'string(raw["handler"]' not in kt_norm and 'optString(task["handler"]' not in kt_norm,
           "scorecard_mece_6axis": all(k in kt_score for k in ("wall_clock_ms", "compute_ms", "queue_ms", "cost", "events", "activity_window", "isConserved()")),
           "feature_priority_parity": all(k in kt_feat for k in ("priority_summary", "priority_score", "derives_from", "chain")),
           "android_inv2_readonly_guard": not inv2_bad, "alignment_matrix_complete": all(row["android_cap"] in a_ids for row in ALIGNMENT_MATRIX)}
    total = len(fixtures) + len(adt); tightness = (sum(fixtures.values()) + sum(adt.values())) / total if total else 0.0
    return make_link(3, "cross_repo_contract_parity", prev_hash, {"fixtures_checked": len(fixtures), "adt_checks": len(adt)},
        {"fixtures_mismatched": [k for k, v in fixtures.items() if not v], "adt_checks": adt, "inv2_violations": inv2_bad, "home_reason_diff": {"only_ts": sorted(ts_r - kt_r), "only_kt": sorted(kt_r - ts_r)},
         "home_subject_diff": {"only_ts": sorted(ts_s - kt_s), "only_kt": sorted(kt_s - ts_s)}, "home_bucket_diff": {"only_ts": sorted(ts_b - kt_b), "only_kt": sorted(kt_b - ts_b)}, "alignment_matrix": ALIGNMENT_MATRIX}, tightness, tightness == 1.0)

def free_port(avoid: set[int]) -> int:
    for _ in range(128):
        with socket.socket() as s: s.bind(("127.0.0.1", 0)); port = int(s.getsockname()[1])
        if port not in avoid: return port
    raise RuntimeError("no free port")

def run_real_serve_ios_pwa_smoke(spawn_repo: Path, spawn_bin: Path, pg_bin: Path, artifacts: Path) -> dict[str, Any]:
    web_dist = spawn_repo / "web/dist"
    if not (web_dist / "index.html").is_file(): return {"ok": False, "error": "missing web/dist/index.html"}
    pg_root = Path(f"/data01/t3-worktrees/ios-smoke-pg-{secrets.token_hex(4)}")
    pg_root.mkdir(parents=True, exist_ok=False)
    (pg_root / OWNER_MARKER).write_text(f"pid={os.getpid()}\n", encoding="utf-8")
    pgdata, pw_file, smoke_js = pg_root / "pgdata", pg_root / "pg.pw", pg_root / "ios-real-serve-smoke.mjs"
    pg_port = free_port(PROTECTED_PG_PORTS)
    serve_port = free_port(PROTECTED_PG_PORTS | {pg_port})
    pg_pw, token = secrets.token_urlsafe(16), "ios-smoke-" + secrets.token_hex(12)
    pw_file.write_text(pg_pw + "\n", encoding="utf-8"); os.chmod(pw_file, 0o600)
    base_url = f"http://127.0.0.1:{serve_port}"
    serve_proc, pg_started, log_fh = None, False, None
    def must_run(cmd: list[str], step: str, env: dict[str, str] | None = None) -> None:
        r = run_cmd(cmd, env=env, timeout=60)
        if r.returncode != 0: raise RuntimeError(f"{step} failed (rc={r.returncode}): {(r.stderr or r.stdout)[-400:]}")
    try:
        must_run([str(pg_bin / "initdb"), "-D", str(pgdata), "-U", "spawn_owner", "--pwfile", str(pw_file), "--auth=scram-sha-256", "--encoding=UTF8", "--no-locale"], "initdb")
        must_run([str(pg_bin / "pg_ctl"), "-D", str(pgdata), "-l", str(artifacts / "ios-smoke-pg.log"), "-o", f"-h 127.0.0.1 -p {pg_port} -k {pg_root} -c jit=off", "start"], "pg_ctl start")
        pg_started = True
        must_run([str(pg_bin / "psql"), "-h", "127.0.0.1", "-p", str(pg_port), "-U", "spawn_owner", "-d", "postgres", "-v", "ON_ERROR_STOP=1", "-c", "CREATE DATABASE spawn_ios"], "create database", env={**os.environ, "PGPASSWORD": pg_pw})
        se = {**os.environ, "SPAWN_DATABASE_URL": f"postgres://spawn_owner:{pg_pw}@127.0.0.1:{pg_port}/spawn_ios", "SPAWN_SERVE_TOKEN": token, "SPAWN_WEB_DIR": str(web_dist)}
        must_run([str(spawn_bin), "init-db"], "spawn init-db", env=se)
        log_fh = (artifacts / "ios-smoke-serve.log").open("w", encoding="utf-8")
        serve_proc = subprocess.Popen([str(spawn_bin), "serve", "--address", f"127.0.0.1:{serve_port}", "--web-dir", str(web_dist)], cwd=str(spawn_repo), env=se, stdout=log_fh, stderr=subprocess.STDOUT, text=True)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        deadline, ready = time.monotonic() + 20.0, False
        while time.monotonic() < deadline:
            try:
                with opener.open(urllib.request.Request(f"{base_url}/api/home", headers={"Authorization": f"Bearer {token}"}), timeout=3) as resp:
                    if resp.status == 200: ready = True; break
            except Exception: time.sleep(0.25)
        if not ready: return {"ok": False, "error": "spawn serve did not become ready"}
        def get_text(path: str) -> tuple[int, str]:
            with opener.open(urllib.request.Request(f"{base_url}{path}", headers={"Authorization": f"Bearer {token}"}), timeout=5) as resp:
                return resp.status, resp.read().decode("utf-8", errors="replace")
        c_m, m_body = get_text("/manifest.webmanifest"); c_sw, sw_body = get_text("/sw.js")
        c_h, h_body = get_text("/api/home"); c_d, d_body = get_text("/api/scorecard/delivery?since=7d")
        manifest, d_json = json.loads(m_body), json.loads(d_body)
        sw_ver = "spawn-shell-v4-" in sw_body
        sw_no_api = '!url.pathname.startsWith("/api/")' in sw_body and '!request.headers.has("Authorization")' in sw_body
        js = SMOKE_JS.replace("__CDP__", json.dumps(str(spawn_repo / "web/e2e/cdp.mjs"))).replace("__ORIGIN__", json.dumps(base_url)).replace("__OUT__", json.dumps(str(artifacts)))
        smoke_js.write_text(js, encoding="utf-8"); os.chmod(smoke_js, 0o600)
        # Pass ephemeral loopback token via env only (never persisted into artifacts or script).
        r_js = run_cmd([shutil.which("node") or "/home/tiger/.local/bin/node", str(smoke_js)], cwd=spawn_repo / "web", env={**os.environ, "SPAWN_SMOKE_TOKEN": token}, timeout=120)
        b_checks = json.loads(r_js.stdout) if r_js.returncode == 0 else []
        b_ok = r_js.returncode == 0 and len(b_checks) == 2 and all(
            c["meta"]["capable"] == "yes" and "viewport-fit=cover" in (c["meta"]["viewport"] or "")
            and c["meta"]["overflow"] <= 1 and c["fleetOverflow"] <= 1 and set(c["routeOverflows"]) == {"inbox", "features", "grading", "scorecard", "hardware"} and all(v <= 1 for v in c["routeOverflows"].values()) and c.get("activeTabClipped") is False and not c["errors"] for c in b_checks)
        ok = c_m == 200 and manifest.get("display") == "standalone" and c_sw == 200 and sw_ver and sw_no_api and c_h == 200 and "system_status" in json.loads(h_body) and c_d == 200 and d_json.get("window_mode") == "cohort_created" and b_ok
        return {"ok": ok, "web_dist_sha256": sha256_dir(web_dist), "manifest_standalone": manifest.get("display") == "standalone",
                "sw_etag_versioned": sw_ver, "sw_excludes_api_and_auth": sw_no_api, "api_home_status": c_h, "api_scorecard_status": c_d,
                "scorecard_window_mode": d_json.get("window_mode"), "browser_checks": b_checks, "browser_err": "" if r_js.returncode == 0 else r_js.stderr[-400:]}
    finally:
        smoke_js.unlink(missing_ok=True)
        if serve_proc is not None:
            serve_proc.terminate()
            try: serve_proc.wait(timeout=10)
            except subprocess.TimeoutExpired: serve_proc.kill()
        if log_fh is not None: log_fh.close()
        if pg_started:
            stop = run_cmd([str(pg_bin / "pg_ctl"), "-D", str(pgdata), "-m", "fast", "-w", "stop"], timeout=30)
            if stop.returncode == 0 and not (pgdata / "postmaster.pid").exists() and (pg_root / OWNER_MARKER).is_file(): shutil.rmtree(pg_root)
        elif (pg_root / OWNER_MARKER).is_file(): shutil.rmtree(pg_root)

def link_l4(prev_hash: str, spawn_repo: Path, android_repo: Path, spawn_bin: Path, pg_bin: Path, android_report_path: Path, artifacts: Path, apk_path: Path | None) -> dict[str, Any]:
    s_sha, a_head, s_head = sha256_file(spawn_bin), git_head(android_repo), git_head(spawn_repo)
    disk_apk = sha256_file(apk_path) if (apk_path is not None and apk_path.is_file()) else None
    android_ok, a_sum = False, {"ok": False, "error": f"missing {android_report_path}"}
    if android_report_path.is_file():
        ar = json.loads(android_report_path.read_text(encoding="utf-8"))
        apk_ok = apk_path is not None and disk_apk is not None and ar.get("apk_sha256") == disk_apk
        android_ok = ar.get("ok") is True and ar.get("spawn_bin_sha256") == s_sha and ar.get("android_head") == a_head and ar.get("spawn_head") == s_head and apk_ok and len(ar.get("journeys", [])) >= 6 and all(bool(j.get("passed")) for j in ar.get("journeys", []))
        a_sum = {"ok": android_ok, "emulator_serial": ar.get("emulator_serial"), "apk_sha256": ar.get("apk_sha256"), "bound_apk_sha_match": apk_ok,
                 "apk_sha_verified_from_disk": disk_apk is not None, "bound_spawn_bin_match": ar.get("spawn_bin_sha256") == s_sha,
                 "bound_android_head_match": ar.get("android_head") == a_head, "bound_spawn_head_match": ar.get("spawn_head") == s_head,
                 "journeys_passed": sum(1 for j in ar.get("journeys", []) if j.get("passed")), "journeys_total": len(ar.get("journeys", []))}
    r_web = run_cmd(["bash", str(spawn_repo / "scripts/web-e2e.sh"), "--skip-build"], cwd=spawn_repo, timeout=300)
    ios_smoke = run_real_serve_ios_pwa_smoke(spawn_repo, spawn_bin, pg_bin, artifacts)
    checks = [android_ok, r_web.returncode == 0, bool(ios_smoke.get("ok"))]
    return make_link(4, "dual_client_automated_e2e", prev_hash, {"spawn_bin_sha256": s_sha, "spawn_head": s_head, "android_head": a_head},
        {"android_emulator_e2e": a_sum, "web_e2e_ok": r_web.returncode == 0, "web_e2e_tail": (r_web.stdout + r_web.stderr).strip()[-350:], "ios_real_serve_smoke": ios_smoke},
        sum(checks) / len(checks), all(checks))

def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--verify", default="")
    for flag, kw in (("--spawn-repo", {"default": str(Path(__file__).resolve().parent.parent)}), ("--node-repo", {"default": ""}), ("--android-repo", {"default": ""}),
                     ("--spawn-bin", {"default": ""}), ("--pg-bin", {"default": "/data00/spawn-gate-toolchain/current/bin"}), ("--android-report", {"default": ""}),
                     ("--artifacts-dir", {"default": ""}), ("--out", {"default": ""}), ("--apk", {"default": ""})):
        ap.add_argument(flag, **kw)
    args = ap.parse_args()
    if args.verify:
        proof = json.loads(Path(args.verify).read_text(encoding="utf-8"))
        v_ok, v_errs = verify_sealed_proof(proof)
        print(json.dumps({"ok": v_ok, "verdict": proof.get("verdict") if isinstance(proof, dict) else None, "root_hash": proof.get("root_hash") if isinstance(proof, dict) else None, "envelope_sha256": proof.get("envelope_sha256") if isinstance(proof, dict) else None, "errors": v_errs}, ensure_ascii=False, indent=2))
        return 0 if v_ok else 1
    for req in ("android_repo", "spawn_bin", "android_report", "artifacts_dir", "out", "apk"):
        if not getattr(args, req): ap.error(f"--{req.replace('_', '-')} is required unless --verify is used")
    spawn_repo = Path(args.spawn_repo).resolve()
    node_repo = Path(args.node_repo).resolve() if args.node_repo else (spawn_repo.parent / "spawn-node").resolve()
    if not node_repo.is_dir() and Path("/home/tiger/projects/spawn-node").is_dir(): node_repo = Path("/home/tiger/projects/spawn-node")
    android_repo, spawn_bin, pg_bin = Path(args.android_repo).resolve(), Path(args.spawn_bin).resolve(), Path(args.pg_bin).resolve()
    android_report, apk_path = Path(args.android_report).resolve(), Path(args.apk).resolve()
    artifacts, out_path = Path(args.artifacts_dir).resolve(), Path(args.out).resolve()
    artifacts.mkdir(parents=True, exist_ok=True); out_path.parent.mkdir(parents=True, exist_ok=True)
    l0 = link_l0(spawn_repo, android_repo, node_repo); l1 = link_l1(l0["output_hash"], spawn_repo, node_repo)
    l2 = link_l2(l1["output_hash"], spawn_repo, android_repo, spawn_bin); l3 = link_l3(l2["output_hash"], spawn_repo, node_repo, android_repo)
    links = [l0, l1, l2, l3, link_l4(l3["output_hash"], spawn_repo, android_repo, spawn_bin, pg_bin, android_report, artifacts, apk_path)]
    ok, ratio, errs = verify_chain_integrity(links); tamper_ok, t_min = tamper_selftest(links), min(float(l["tightness"]) for l in links)
    verdict = "CHAIN_VERIFIED_TIGHT" if (ok and tamper_ok and all(l["passed"] for l in links) and ratio == 1.0 and t_min == 1.0) else "CHAIN_BROKEN_OR_LOOSE"
    proof = {"schema_version": 1, "verdict": verdict, "generated_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "continuity_ratio": ratio, "tightness_min": round(t_min, 6), "tamper_selftest_passed": tamper_ok, "integrity_errors": errs, "root_hash": links[-1]["output_hash"], "links": links}
    proof["envelope_sha256"] = compute_envelope_sha256(proof)
    out_path.write_text(json.dumps(proof, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"verdict": verdict, "continuity_ratio": ratio, "tightness_min": round(t_min, 6), "tamper_selftest_passed": tamper_ok, "envelope_sha256": proof["envelope_sha256"], "links": [{"index": l["index"], "name": l["name"], "passed": l["passed"], "tightness": l["tightness"]} for l in links], "out": str(out_path)}, ensure_ascii=False, indent=2))
    return 0 if verdict == "CHAIN_VERIFIED_TIGHT" else 1

if __name__ == "__main__":
    try: raise SystemExit(main())
    except Exception as exc: print(f"verify-mobile-chain: FAIL: {exc}", file=sys.stderr); raise SystemExit(1)
