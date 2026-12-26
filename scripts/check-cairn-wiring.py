#!/usr/bin/env python3
"""Cairn wiring, proof-hash, SQL ghost-constant, and sibling Go parity ratchet.

Enforces three empirical invariants surfaced by multi-agent audits:
1. Every `spec/cairn/*.ca` kernel matches its sealed `.proof.json` (`sources` + `rust_sha256`).
2. Every `spec/cairn/*.ca` kernel has >= 1 non-test production Rust caller under `crates/`
   (prevents proved-but-unwired mirages).
3. Shared SQL boundary constants in `crates/spawn-postgres/sql/schema.sql` (and emitted Go
   artifacts when a sibling `../spawn-node` checkout exists) stay locked to the `.ca` SSOT.
"""

from __future__ import annotations

import hashlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

KERNELS: dict[str, dict[str, str]] = {
    "cas_gc_fence": {
        "rust": "crates/spawn-cas/src/cas_gc_fence_verified.rs",
        "caller_token": "cas_gc_fence_verified",
    },
    "l0_budget": {
        "rust": "crates/spawn-core/src/l0_budget/cairn_verified.rs",
        "caller_token": "spawn_l0_budget_",
        "go_sibling": "executor/l0_budget_verified.go",
    },
    "lease_fence": {
        "rust": "crates/spawn-core/src/node_proto/lease_fence_verified.rs",
        "caller_token": "lease_fence_verified",
        "go_sibling": "leases/lease_fence_verified.go",
    },
    "result_outcome": {
        "rust": "crates/spawn-core/src/node_proto/result_outcome_verified.rs",
        "caller_token": "result_outcome_verified",
        "go_sibling": "result/result_outcome_verified.go",
    },
    "tier_watermarks": {
        "rust": "crates/spawn-core/src/node_proto/tier_watermarks_verified.rs",
        "caller_token": "tier_watermarks_verified",
        "go_sibling": "tiers/tier_watermarks_verified.go",
    },
}


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def is_prod_rs(rel: Path, exclude: Path) -> bool:
    if rel == exclude or rel.suffix != ".rs":
        return False
    parts = rel.parts
    if "tests" in parts or "benches" in parts or "examples" in parts:
        return False
    name = rel.name
    if name == "tests.rs" or name.endswith("_tests.rs") or name.endswith("_test.rs"):
        return False
    return True


def strip_cfg_test(src: str) -> str:
    idx = src.find("#[cfg(test)]")
    return src if idx < 0 else src[:idx]


def main() -> int:
    errors: list[str] = []
    cairn_dir = ROOT / "spec" / "cairn"
    on_disk = sorted(p.stem for p in cairn_dir.glob("*.ca"))
    for stem in on_disk:
        if stem not in KERNELS:
            errors.append(f"unregistered spec/cairn/{stem}.ca: add wiring entry to scripts/check-cairn-wiring.py")

    prod_rs_files = [
        p.relative_to(ROOT)
        for p in (ROOT / "crates").rglob("*.rs")
    ]
    sibling_node = ROOT.parent / "spawn-node"
    go_checked = 0

    for stem, meta in sorted(KERNELS.items()):
        ca_path = cairn_dir / f"{stem}.ca"
        proof_path = cairn_dir / f"{stem}.proof.json"
        rust_rel = Path(meta["rust"])
        rust_path = ROOT / rust_rel
        for p in (ca_path, proof_path, rust_path):
            if not p.is_file():
                errors.append(f"missing required Cairn artifact: {p.relative_to(ROOT)}")
                continue
        if not (ca_path.is_file() and proof_path.is_file() and rust_path.is_file()):
            continue

        proof = json.loads(proof_path.read_text(encoding="utf-8"))
        ca_hash = sha256_file(ca_path)
        src_hashes = {s.get("sha256") for s in proof.get("sources", []) if isinstance(s, dict)}
        if ca_hash not in src_hashes:
            errors.append(f"{stem}: spec/cairn/{stem}.ca sha256 {ca_hash[:12]} drifted from {proof_path.name}")

        rust_hash = sha256_file(rust_path)
        want_rust = proof.get("rust_sha256")
        if want_rust != rust_hash:
            errors.append(f"{stem}: {rust_rel} sha256 {rust_hash[:12]} != proof rust_sha256 {str(want_rust)[:12]}")

        token = meta["caller_token"]
        callers = []
        for rel in prod_rs_files:
            if not is_prod_rs(rel, rust_rel):
                continue
            body = strip_cfg_test((ROOT / rel).read_text(encoding="utf-8", errors="ignore"))
            if token in body:
                callers.append(str(rel))
        if not callers:
            errors.append(f"{stem}: zero non-test production callers found for `{token}` (proved-but-unwired)")

        go_sibling = meta.get("go_sibling")
        want_go = proof.get("go_sha256")
        if go_sibling and isinstance(want_go, str):
            go_path = sibling_node / go_sibling
            if go_path.is_file():
                go_hash = sha256_file(go_path)
                go_checked += 1
                if go_hash != want_go:
                    errors.append(
                        f"{stem}: sibling ../spawn-node/{go_sibling} sha256 {go_hash[:12]} != proof go_sha256 {want_go[:12]}"
                    )

    # SQL ghost-constant anchor ratchet: keep schema.sql defaults aligned with Cairn SSOT.
    schema = (ROOT / "crates/spawn-postgres/sql/schema.sql").read_text(encoding="utf-8")
    l0_ca = (cairn_dir / "l0_budget.ca").read_text(encoding="utf-8")
    lease_ca = (cairn_dir / "lease_fence.ca").read_text(encoding="utf-8")
    if "4096" in l0_ca and not re.search(
        r"v_headroom\s+bigint\s*:=\s*coalesce\([\s\S]{0,260}?,\s*4096\)", schema
    ):
        errors.append("sql-anchor: spawn_node_place default v_headroom drifted from l0_budget.ca (4096)")
    if "10000" in lease_ca and "300000" in lease_ca:
        if not re.search(r"between\s+10000\s+and\s+300000", schema):
            errors.append("sql-anchor: spawn_node_failover_policy bounds drifted from lease_fence.ca (10000..300000)")

    intent_count = len(list((ROOT / "spec" / "intent").glob("*.ca")))
    if errors:
        for e in errors:
            print(f"check-cairn-wiring: FAIL: {e}", file=sys.stderr)
        return 1
    print(
        f"check-cairn-wiring: OK (wired_kernels={len(KERNELS)}/{len(on_disk)}, "
        f"sibling_go_checked={go_checked}, sql_anchors=2, spec_intent_audit_only={intent_count})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
