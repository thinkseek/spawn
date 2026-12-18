#!/usr/bin/env python3
"""Offline cryptographic verifier for evals/verify-bench/data/CHAIN-MANIFEST.json."""
from __future__ import annotations

import hashlib
import json
import pathlib
import statistics
import sys

DATA_DIR = pathlib.Path(__file__).resolve().parent / "data"
MANIFEST_PATH = DATA_DIR / "CHAIN-MANIFEST.json"
DOMAIN = b"spawn-verify-bench-chain-v1\n"


def verify_chain() -> dict:
    manifest = json.loads(MANIFEST_PATH.read_text("utf-8"))
    prev = manifest["genesis"]
    links = manifest["links"]
    assert len(links) == manifest["link_count"], "link_count mismatch"

    for idx, link in enumerate(links, 1):
        assert link["link_id"] == idx, f"non-contiguous link_id at {idx}"
        assert link["prev_link_hash"] == prev, f"broken continuity at link {idx}"
        fpath = DATA_DIR / link["file"]
        assert fpath.is_file(), f"missing artifact {fpath}"
        raw = fpath.read_bytes()
        assert len(raw) == link["bytes"], f"byte-length mismatch on {link['file']}"
        file_sha = "sha256:" + hashlib.sha256(raw).hexdigest()
        assert file_sha == link["file_sha256"], f"file sha256 mismatch on {link['file']}"
        payload = json.dumps(
            {
                "link_id": idx,
                "prev_link_hash": prev,
                "file": link["file"],
                "file_sha256": file_sha,
                "bytes": len(raw),
            },
            sort_keys=True,
            separators=(",", ":"),
        ).encode("utf-8")
        computed = "sha256:" + hashlib.sha256(DOMAIN + payload).hexdigest()
        assert computed == link["link_hash"], f"link_hash mismatch at link {idx}"
        prev = computed

    assert prev == manifest["head_hash"], "head_hash mismatch"
    return manifest


def print_recomputed_summary() -> None:
    l1 = json.loads((DATA_DIR / "link1_prod_gate_audit.json").read_text("utf-8"))
    l2 = [json.loads(line) for line in (DATA_DIR / "link2_desktop_4model_68.jsonl").read_text("utf-8").splitlines() if line.strip()]
    l3 = json.loads((DATA_DIR / "link3_negative_verify_12.json").read_text("utf-8"))
    l4 = json.loads((DATA_DIR / "link4_n252_gateway_seed_24.json").read_text("utf-8"))

    print(
        f"Link 1 (Prod PG): {l1['verdict_counts']['rejected']}/{l1['substantive_gate_judgements']} "
        f"({l1['substantive_interception_rate']*100:.1f}%) intercepted, "
        f"{l1['rejected_then_recovered_tasks']}/{l1['rejected_then_recovered_tasks'] + l1['rejected_never_accepted_tasks']} recovered"
    )
    for arm in ("no_verify", "binary_end", "spawn_cascaded", "chained_modular"):
        rs = [r for r in l2 if r["arm"] == arm]
        hold = sum(r["holdout_passed"] for r in rs)
        clean = sum(1 for r in rs if r["holdout_passed"] and r["code_health_clean"] and r["clippy_warnings"] == 0)
        clip = sum(r["clippy_warnings"] for r in rs)
        print(f"Link 2 (Desktop 68) {arm:16s}: holdout={hold}/{len(rs)} clean_land={clean}/{len(rs)} clippy={clip}")
    print(
        f"Link 3 (Negative Verify 12): RefAccept={l3['ref_true_accept_spawn']} "
        f"BinaryFAR={l3['binary_smoke_false_accept_count']}/{l3['total_mutants']} "
        f"SpawnFAR={l3['spawn_cascaded_false_accept_count']}/{l3['total_mutants']}"
    )
    lite_ch = l4["groups"]["model_api/seed-lite-20261124-1 | chained_modular"]
    lite_bin = l4["groups"]["model_api/seed-lite-20261124-1 | binary_end"]
    print(
        f"Link 4 (N252 Gateway 24, Seed Lite): chained_modular={lite_ch['adv_tests_passed']}/{lite_ch['adv_tests_total']} "
        f"({lite_ch['prod_loc_mean']:.0f} LOC, {lite_ch['total_wall_s_mean']:.1f}s) vs "
        f"binary_end={lite_bin['adv_tests_passed']}/{lite_bin['adv_tests_total']} "
        f"({lite_bin['prod_loc_mean']:.0f} LOC, {lite_bin['total_wall_s_mean']:.1f}s)"
    )


def main() -> int:
    manifest = verify_chain()
    print(f"verify-bench chain OK: {manifest['link_count']} links, head={manifest['head_hash']}")
    print_recomputed_summary()
    return 0


if __name__ == "__main__":
    sys.exit(main())
