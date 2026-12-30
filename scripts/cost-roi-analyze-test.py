#!/usr/bin/env python3
"""Unit tests for scripts/cost-roi-analyze.py."""

import importlib.util
import json
import pathlib
import sqlite3
import tempfile
import unittest

MOD_PATH = pathlib.Path(__file__).resolve().with_name("cost-roi-analyze.py")
SPEC = importlib.util.spec_from_file_location("cost_roi_analyze", MOD_PATH)
assert SPEC and SPEC.loader
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


def make_fixture(root: pathlib.Path, now_ms: int) -> None:
    db = sqlite3.connect(root / "statev2.sqlite")
    db.executescript(
        """
        CREATE TABLE projection_projects (project_id TEXT, title TEXT, workspace_root TEXT);
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT, project_id TEXT, title TEXT, default_provider TEXT, payload_json TEXT, provider_instance_id TEXT
        );
        CREATE TABLE orchestration_v2_projection_subagents (thread_id TEXT, child_thread_id TEXT);
        CREATE TABLE orchestration_v2_projection_provider_threads (
            thread_id TEXT, provider_instance_id TEXT, payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_turn_items (
            thread_id TEXT, type TEXT, payload_json TEXT, inline_work_output TEXT
        );
        CREATE TABLE orchestration_v2_projection_runs (thread_id TEXT, status TEXT);
        """
    )
    db.execute("INSERT INTO projection_projects VALUES ('p1', 'oge', '/home/t/oge')")
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('t-oge', 'p1', 'ArkPlan W5 [gpt-6.2-astra]: Implement #10', 'arkPlan', '{}', 'arkPlan')")
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('t-ds', 'p1', 'Implement #11 [deepseek-v4.1-flash]', 'arkPlan', '{}', 'arkPlan')")
    db.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES ('t-oge', 'arkPlan', '{\"nativeThreadRef\":{\"nativeId\":\"sess-1\"}}')")
    db.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES ('t-ds', 'arkPlan', '{\"nativeThreadRef\":{\"nativeId\":\"sess-2\"}}')")
    for i in range(16):
        db.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('t-ds', 'command_execution', ?, ?)",
            (json.dumps({"input": f"sed -n '1,80p' f{i}.rs"}), "x" * 20000),
        )
    db.execute("INSERT INTO orchestration_v2_projection_runs VALUES ('t-ds', 'completed')")
    db.commit()
    db.close()

    scan = {
        "models": ["gpt-6.2-astra", "deepseek-v4-1-flash-261214"],
        "sessions": ["sess-1", "sess-2"],
        "files": {
            "/home/t/.t3/ark-claude/sess-1.jsonl": {
                "r": [[now_ms - 3600_000, 0, 0, 10_000_000, 50_000_000, 0, 1_000_000, 0, "dk1"]]
            },
            "/home/t/.t3/ark-claude/sess-2.jsonl": {
                "r": [[now_ms - 7200_000, 1, 1, 2_000_000, 18_000_000, 0, 500_000, 0, "dk2"]]
            },
        },
    }
    (root / "usage-scan-cache-v18.json").write_text(json.dumps(scan), "utf-8")


class CostRoiAnalyzeTests(unittest.TestCase):
    def test_analyze_snapshot_schema_and_conservation(self) -> None:
        now_ms = 1_800_000_000_000
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            make_fixture(root, now_ms)
            snap = MOD.analyze(root, "n252", now_ms)
            self.assertEqual(snap["analyzer_version"], "cost-roi-v1")
            w7 = snap["window_7d"]
            self.assertEqual(w7["matched_tokens"], 81_500_000)
            self.assertEqual(w7["free_cheap_tokens"] + w7["scarce_tokens"], w7["matched_tokens"])
            self.assertEqual(w7["gpt62"]["total_raw_tokens"], 61_000_000)
            self.assertEqual(w7["gpt62"]["routine_misuse_pct"], 100)
            self.assertEqual(len(w7["tool_bloat"]), 1)
            self.assertEqual(w7["tool_bloat"][0]["read_cmds"], 16)
            self.assertIn(snap["health"]["kind"], ("Watch", "Alert"))
            out = root / "out" / "latest.json"
            MOD.write_atomic_0600(out, json.dumps(snap).encode("utf-8"))
            self.assertEqual(out.stat().st_mode & 0o777, 0o600)


if __name__ == "__main__":
    unittest.main()
