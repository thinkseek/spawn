#!/usr/bin/env python3
"""Unit tests for scripts/cost-roi-analyze.py (v2)."""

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
            thread_id TEXT, type TEXT, updated_at TEXT, payload_json TEXT, inline_work_output TEXT
        );
        CREATE TABLE orchestration_v2_projection_runs (thread_id TEXT, requested_at TEXT, status TEXT);
        """
    )
    db.execute("INSERT INTO projection_projects VALUES ('p1', 'oge', '/home/t/oge')")
    db.execute("INSERT INTO projection_projects VALUES ('p2', 'tiger', '/home/tiger')")
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('thread:delegated-task:oge-1', 'p1', 'ArkPlan W10 [gpt-6.2-astra]: Implement #1479 MCP tape run & verify', 'arkPlan', '{}', 'arkPlan')")
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('thread:delegated-task:ds-1', 'p2', 'W1 · PA 修 #15 + Wave5 037 主动摘要', 'arkPlan', '{}', 'arkPlan')")
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('root-coord', 'p2', '待启动与优化项目梳理', 'ano', '{}', 'ano')")
    db.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES ('thread:delegated-task:oge-1', 'arkPlan', '{\"nativeThreadRef\":{\"nativeId\":\"sess-1\"}}')")
    db.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES ('thread:delegated-task:ds-1', 'arkPlan', '{\"nativeThreadRef\":{\"nativeId\":\"sess-2\"}}')")
    db.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES ('root-coord', 'ano', '{\"nativeThreadRef\":{\"nativeId\":\"sess-3\"}}')")
    db.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES ('thread:delegated-task:ds-1', 'file_change', '2026-12-30T01:00:00Z', ?, '')", (json.dumps({"fileName": "/home/tiger/projects/pa/src/main.rs"}),))
    for i in range(16):
        db.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('thread:delegated-task:ds-1', 'command_execution', '2026-12-30T01:00:00Z', ?, ?)",
            (json.dumps({"input": f"sed -n '1,80p' f{i}.rs"}), "x" * 20000),
        )
        db.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('root-coord', 'command_execution', '2026-12-30T01:00:00Z', ?, ?)",
            (json.dumps({"input": f"cat f{i}.rs"}), "x" * 20000),
        )
    db.execute("INSERT INTO orchestration_v2_projection_runs VALUES ('thread:delegated-task:ds-1', '2026-12-30T01:00:00Z', 'completed')")
    db.commit()
    db.close()

    scan = {
        "models": ["gpt-6.2-astra", "deepseek-v4-1-flash-261214", "gemini-4-neon"],
        "sessions": ["sess-1", "sess-2", "sess-3"],
        "files": {
            "/home/t/.t3/ark-claude/sess-1.jsonl": {"r": [[now_ms - 3600_000, 0, 0, 10_000_000, 50_000_000, 0, 1_000_000, 0, "dk1"]]},
            "/home/t/.t3/ark-claude/sess-2.jsonl": {"r": [[now_ms - 7200_000, 1, 1, 2_000_000, 18_000_000, 0, 500_000, 0, "dk2"]]},
            "/home/t/.t3/other/sess-3.jsonl": {"r": [[now_ms - 1800_000, 2, 2, 20_000_000, 150_000_000, 0, 1_000_000, 0, "dk3"]]},
        },
    }
    (root / "usage-scan-cache-v18.json").write_text(json.dumps(scan), "utf-8")


class CostRoiAnalyzeTests(unittest.TestCase):
    def test_v2_classification_models_cases_and_conservation(self) -> None:
        now_ms = 1_798_600_000_000
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            make_fixture(root, now_ms)
            snap = MOD.analyze(root, "n252", now_ms, skip_git=True)
            self.assertEqual(snap["analyzer_version"], "cost-roi-v2")
            w7 = snap["window_7d"]
            self.assertEqual(w7["free_cheap_tokens"] + w7["scarce_tokens"], w7["matched_tokens"])
            # Implement #1479 & verify must be routine_misuse, NOT micro_review
            self.assertEqual(w7["gpt62"]["routine_misuse_pct"], 100)
            self.assertEqual(len(w7["gpt62"]["cases"]), 1)
            # Root coordinator must NOT pollute tool_bloat; only child ds-1 appears
            self.assertEqual(len(w7["tool_bloat"]), 1)
            self.assertIn("PA", w7["tool_bloat"][0]["title"])
            # Direction routing: PA -> pa_mobile, root-coord -> spawn_platform
            dir_ids = {d["id"]: d for d in w7["directions"]}
            self.assertIn("pa_mobile", dir_ids)
            self.assertIn("spawn_platform", dir_ids)
            self.assertNotIn("eval_misc", dir_ids)
            self.assertTrue(len(w7["models"]) >= 3)
            self.assertTrue(len(snap["daily_trend"]) >= 1)
            out = root / "out" / "latest.json"
            MOD.write_atomic_0600(out, json.dumps(snap).encode("utf-8"))
            self.assertEqual(out.stat().st_mode & 0o777, 0o600)


if __name__ == "__main__":
    unittest.main()
