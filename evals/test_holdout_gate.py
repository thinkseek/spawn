"""Unit tests for the offline holdout regression gate."""

from __future__ import annotations

import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path

try:
    from evals import holdout_gate as gate
except ModuleNotFoundError:  # Direct execution: python3 evals/test_holdout_gate.py
    import holdout_gate as gate

REPO_ROOT = Path(__file__).resolve().parents[1]


def bare_case(case_id: str, pane: str = "❯") -> dict:
    return {
        "schema": gate.SCHEMA,
        "id": case_id,
        "kind": "screen_claude",
        "source": "crates/spawn-core/src/screen.rs",
        "marker": None,
        "input": {"pane": pane},
        "expected": {"state": "ready", "accepts_input": True},
    }


def empty_groups() -> dict[str, list[dict]]:
    return {split: [] for split in gate.SPLITS}


def write_json(path: Path, value: dict) -> None:
    path.write_text(json.dumps(value), encoding="utf-8")


class HoldoutGateTests(unittest.TestCase):
    def test_checked_in_assets_pass_without_architecture_violations(self) -> None:
        report = gate.run_gate(REPO_ROOT)
        self.assertTrue(report["ok"], report["failures"])
        self.assertFalse(report["rollback"])
        for split in gate.SPLITS:
            self.assertEqual(report["splits"][split]["passed"], 9)
            self.assertEqual(report["splits"][split]["total"], 9)
        self.assertEqual(
            report["architecture"],
            {
                "adr013_violations": 0,
                "sqlite_rule_engines": 0,
                "external_api_calls": 0,
            },
        )

    def test_exact_and_normalized_cross_split_leaks_fail_closed(self) -> None:
        groups = empty_groups()
        groups["train"].append(bare_case("train-one", "❯ Fix the bug"))
        groups["val"].append(bare_case("val-one", "❯ Fix the bug"))
        groups["holdout"].append(bare_case("holdout-one", "❯   fix THE bug"))
        errors = gate.find_leaks(groups)
        self.assertTrue(any("exact input leak" in error for error in errors), errors)
        self.assertTrue(any("normalized input leak" in error for error in errors), errors)

    def test_duplicate_ids_and_within_split_duplicates_are_rejected(self) -> None:
        groups = empty_groups()
        groups["train"].append(bare_case("same-id", "first"))
        groups["val"].append(bare_case("same-id", "second"))
        groups["holdout"].append(bare_case("holdout-one", "unique"))
        errors = gate.find_leaks(groups)
        self.assertTrue(any("duplicate case id" in error for error in errors), errors)

        groups = empty_groups()
        groups["train"].append(bare_case("train-a", "same pane"))
        groups["train"].append(bare_case("train-b", "same pane"))
        self.assertTrue(any("exact input leak" in error for error in gate.find_leaks(groups)))

    def test_baseline_threshold_allows_equal_boundary_only(self) -> None:
        baseline = (10, 10)
        current = (9, 10)
        self.assertFalse(gate.regression_exceeded(baseline, current, 1000))
        self.assertTrue(gate.regression_exceeded(baseline, current, 999))
        self.assertFalse(gate.regression_exceeded(baseline, (10, 10), 0))

    def test_architecture_audit_detects_sqlite_and_network_imports(self) -> None:
        with tempfile.TemporaryDirectory(dir=REPO_ROOT, prefix=".holdout-test-") as temp:
            root = Path(temp)
            sqlite_path = root / "sqlite_example.py"
            sqlite_path.write_text("import sqlite3\n", encoding="utf-8")
            network_path = root / "network_example.py"
            network_path.write_text("import urllib.request\n", encoding="utf-8")
            self.assertTrue(
                any("SQLite" in item for item in gate.python_violations(sqlite_path))
            )
            self.assertTrue(
                any("external API" in item for item in gate.python_violations(network_path))
            )

    def test_malformed_jsonl_is_invalid(self) -> None:
        with tempfile.TemporaryDirectory(dir=REPO_ROOT, prefix=".holdout-test-") as temp:
            path = Path(temp) / "train.jsonl"
            path.write_text('{"id": "broken"}\n', encoding="utf-8")
            with self.assertRaises(gate.GateError):
                gate.read_jsonl(path)

    def test_screen_and_routing_evaluators_are_deterministic(self) -> None:
        screen = bare_case("screen")
        for pane, state in [
            ("❯", "ready"),
            ("❯ draft", "drafted"),
            ("✻ Working…\n❯", "busy"),
            ("API Error: bad\n❯", "error"),
            ("unknown", "unknown"),
        ]:
            screen["input"]["pane"] = pane
            self.assertEqual(gate._screen_claude(screen)["state"], state)

        route = {
            "id": "route",
            "input": {"op": "parse_policy", "raw": " QUALITY-FIRST "},
        }
        self.assertEqual(
            gate._routing_policy(route), {"policy": "quality-first"}
        )
        route["input"] = {"op": "parse_policy", "raw": "random"}
        self.assertEqual(gate._routing_policy(route), {"policy": None})

    def _cli_root(self, root: Path) -> None:
        (root / "evals/holdout").mkdir(parents=True)
        (root / "evals/holdout_gate.py").write_text("", encoding="utf-8")
        (root / "evals/test_holdout_gate.py").write_text("", encoding="utf-8")
        (root / "AGENTS.md").write_text("train\nval\nholdout\n", encoding="utf-8")
        baseline = {
            "schema": gate.BASELINE_SCHEMA,
            "max_holdout_regression_bps": 0,
            "splits": {
                split: {"passed": 1, "total": 1} for split in gate.SPLITS
            },
        }
        write_json(root / "evals/holdout-baseline.json", baseline)
        for split in gate.SPLITS:
            case = {
                "schema": gate.SCHEMA,
                "id": f"{split}-case",
                "kind": "agents_text_rules",
                "source": "AGENTS.md",
                "marker": None,
                "input": {
                    "path": "AGENTS.md",
                    "contains": [split],
                    "excludes": [],
                },
                "expected": {"missing": [], "unexpected": []},
            }
            (root / f"evals/holdout/{split}.jsonl").write_text(
                json.dumps(case) + "\n", encoding="utf-8"
            )

    def test_cli_returns_explicit_rollback_code(self) -> None:
        with tempfile.TemporaryDirectory(dir=REPO_ROOT, prefix=".holdout-test-") as temp:
            root = Path(temp)
            self._cli_root(root)
            (root / "AGENTS.md").write_text("train\nval\n", encoding="utf-8")
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                code = gate.main(["--root", str(root), "--json"])
            self.assertEqual(code, gate.EXIT_ROLLBACK, output.getvalue())
            report = json.loads(output.getvalue())
            self.assertTrue(report["rollback"])
            self.assertEqual(report["splits"]["holdout"]["passed"], 0)

    def test_cli_returns_invalid_code_for_leak(self) -> None:
        with tempfile.TemporaryDirectory(dir=REPO_ROOT, prefix=".holdout-test-") as temp:
            root = Path(temp)
            self._cli_root(root)
            val_case = json.loads((root / "evals/holdout/train.jsonl").read_text())
            val_case["id"] = "val-leak"
            (root / "evals/holdout/val.jsonl").write_text(
                json.dumps(val_case) + "\n", encoding="utf-8"
            )
            stdout = io.StringIO()
            stderr = io.StringIO()
            with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                code = gate.main(["--root", str(root)])
            self.assertEqual(code, gate.EXIT_INVALID)
            self.assertIn("normalized input leak", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
