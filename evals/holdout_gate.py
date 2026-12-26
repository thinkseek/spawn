#!/usr/bin/env python3
"""Deterministic offline train/val/holdout gate for non-code Spawn assets.

Exit codes: 0 = no holdout regression, 1 = rollback threshold exceeded,
2 = invalid dataset, source asset, baseline, or architecture invariant.
Only the Python standard library is used; no network or database is opened.
"""

from __future__ import annotations

import argparse
import ast
import json
import re
import sys
import unicodedata
from pathlib import Path
from typing import Any

SPLITS = ("train", "val", "holdout")
SCHEMA = "spawn.holdout-case.v1"
BASELINE_SCHEMA = "spawn.holdout-baseline.v1"
EXIT_OK = 0
EXIT_ROLLBACK = 1
EXIT_INVALID = 2
ADR013_ENV_RE = re.compile(r"SPAWN_[A-Z0-9_]*TEST[A-Z0-9_]*")
NETWORK_MODULES = {
    "aiohttp",
    "anthropic",
    "google",
    "http",
    "httpx",
    "openai",
    "requests",
    "socket",
    "ssl",
    "subprocess",
    "urllib",
}
SQLITE_MODULES = {"sqlite", "sqlite3"}
ALLOWED_CASE_KEYS = {"schema", "id", "kind", "source", "marker", "input", "expected"}
SUPPORTED_KINDS = {
    "agents_byte_budget",
    "agents_text_rules",
    "allowed_markdown_docs",
    "screen_claude",
    "routing_policy",
}
POLICIES = {
    "auto": "auto",
    "subscription-first": "subscription-first",
    "quality-first": "quality-first",
    "speed-first": "speed-first",
}
DATA_SCOPES = {
    "public": "public",
    "internal": "internal",
    "confidential": "confidential",
    "local_only": "local_only",
    "local-only": "local_only",
}


class GateError(ValueError):
    """A fail-closed gate input or invariant violation."""


def canonical(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def normalized(value: Any) -> Any:
    def normalize_string(text: str) -> str:
        folded = unicodedata.normalize("NFKC", text).casefold()
        return "".join(char for char in folded if char.isalnum())

    if isinstance(value, dict):
        return {
            normalize_string(str(key)): normalized(item)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [normalized(item) for item in value]
    if isinstance(value, str):
        return normalize_string(value)
    return value


def safe_repo_path(root: Path, relative: str) -> Path:
    candidate = Path(relative)
    if candidate.is_absolute() or ".." in candidate.parts:
        raise GateError(f"path must stay inside repository: {relative!r}")
    resolved = (root / candidate).resolve()
    try:
        resolved.relative_to(root.resolve())
    except ValueError as exc:
        raise GateError(f"path escapes repository: {relative!r}") from exc
    return resolved


def require_object(value: Any, label: str) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise GateError(f"{label} must be an object")
    return value


def require_int(value: Any, label: str, minimum: int = 0) -> int:
    if type(value) is not int or value < minimum:
        raise GateError(f"{label} must be an integer >= {minimum}")
    return value


def require_string(value: Any, label: str) -> str:
    if not isinstance(value, str) or not value:
        raise GateError(f"{label} must be a non-empty string")
    return value


def read_jsonl(path: Path) -> list[dict[str, Any]]:
    cases: list[dict[str, Any]] = []
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError as exc:
        raise GateError(f"cannot read {path}: {exc}") from exc
    for line_number, line in enumerate(lines, 1):
        if not line.strip():
            raise GateError(f"{path}:{line_number}: blank JSONL line")
        try:
            case = json.loads(
                line,
                parse_constant=lambda value: (_ for _ in ()).throw(
                    ValueError(f"non-finite JSON number {value}")
                ),
            )
        except (json.JSONDecodeError, ValueError) as exc:
            raise GateError(f"{path}:{line_number}: invalid JSON: {exc}") from exc
        if not isinstance(case, dict):
            raise GateError(f"{path}:{line_number}: case must be an object")
        missing = ALLOWED_CASE_KEYS - case.keys()
        extra = case.keys() - ALLOWED_CASE_KEYS
        if missing or extra:
            raise GateError(
                f"{path}:{line_number}: keys mismatch missing={sorted(missing)} "
                f"extra={sorted(extra)}"
            )
        if case["schema"] != SCHEMA:
            raise GateError(f"{path}:{line_number}: unsupported schema {case['schema']!r}")
        if case["kind"] not in SUPPORTED_KINDS:
            raise GateError(f"{path}:{line_number}: unsupported kind {case['kind']!r}")
        require_string(case["id"], f"{path}:{line_number}: id")
        require_string(case["source"], f"{path}:{line_number}: source")
        if case["marker"] is not None:
            require_string(case["marker"], f"{path}:{line_number}: marker")
        require_object(case["input"], f"{case['id']}.input")
        cases.append(case)
    if not cases:
        raise GateError(f"{path}: dataset is empty")
    return cases


def validate_sources(root: Path, groups: dict[str, list[dict[str, Any]]]) -> None:
    for split, cases in groups.items():
        for case in cases:
            source = safe_repo_path(root, case["source"])
            if not source.is_file():
                raise GateError(f"{split}/{case['id']}: missing source {case['source']}")
            if case["marker"] is not None:
                text = source.read_text(encoding="utf-8")
                if case["marker"] not in text:
                    raise GateError(
                        f"{split}/{case['id']}: source marker {case['marker']!r} "
                        f"not found in {case['source']}"
                    )


def find_leaks(groups: dict[str, list[dict[str, Any]]]) -> list[str]:
    errors: list[str] = []
    ids: dict[str, str] = {}
    exact: dict[str, tuple[str, str]] = {}
    fuzzy: dict[str, tuple[str, str]] = {}
    for split in SPLITS:
        for case in groups[split]:
            cid = case["id"]
            where = f"{split}/{cid}"
            if cid in ids:
                errors.append(f"duplicate case id {cid!r} in {ids[cid]} and {where}")
            ids[cid] = where
            identity = [case["kind"], case["input"]]
            for label, table, fingerprint in (
                ("exact", exact, canonical(identity)),
                ("normalized", fuzzy, canonical(normalized(identity))),
            ):
                if fingerprint in table:
                    other_split, other_id = table[fingerprint]
                    errors.append(
                        f"{label} input leak: {other_split}/{other_id} == {where}"
                    )
                else:
                    table[fingerprint] = (split, cid)
    return errors


def _text_rules(root: Path, case: dict[str, Any]) -> dict[str, Any]:
    data = case["input"]
    if set(data) != {"path", "contains", "excludes"}:
        raise GateError(f"{case['id']}: text rules require path/contains/excludes")
    path = safe_repo_path(root, require_string(data["path"], "path"))
    text = path.read_text(encoding="utf-8")
    contains = data["contains"]
    excludes = data["excludes"]
    if not isinstance(contains, list) or not isinstance(excludes, list):
        raise GateError(f"{case['id']}: contains/excludes must be arrays")
    missing = [item for item in contains if item not in text]
    unexpected = [item for item in excludes if item in text]
    return {"missing": missing, "unexpected": unexpected}


def _byte_budget(root: Path, case: dict[str, Any]) -> dict[str, Any]:
    data = case["input"]
    if set(data) != {"path", "max_bytes"}:
        raise GateError(f"{case['id']}: byte budget requires path/max_bytes")
    path = safe_repo_path(root, require_string(data["path"], "path"))
    maximum = require_int(data["max_bytes"], "max_bytes", 1)
    actual = path.stat().st_size
    return {"within_budget": actual <= maximum}


def _allowed_docs(root: Path, case: dict[str, Any]) -> dict[str, Any]:
    data = case["input"]
    if set(data) != {"directory"}:
        raise GateError(f"{case['id']}: allowed docs requires directory")
    directory = safe_repo_path(root, require_string(data["directory"], "directory"))
    files = sorted(path.name for path in directory.glob("*.md") if path.is_file())
    return {"files": files}


def _screen_claude(case: dict[str, Any]) -> dict[str, Any]:
    data = case["input"]
    if set(data) != {"pane"}:
        raise GateError(f"{case['id']}: screen case requires pane")
    pane = require_string(data["pane"], "pane")
    plain = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", pane)
    lines = [line.strip() for line in plain.splitlines() if line.strip()][-40:]
    if any("Do you trust the contents" in line for line in lines):
        state = "permission"
    elif any(
        line.startswith("API Error")
        or (line.startswith("⎿") and "hook error" in line)
        for line in lines
    ):
        state = "error"
    elif any(
        "esc to interrupt" in line
        or "Running…" in line
        or "Nucleating…" in line
        or "ctrl+x ctrl+s to send now" in line
        or (line[:1] in "✻✽✳✢✶✷✸✹" and ("…" in line or " for " in line))
        for line in lines
    ):
        state = "busy"
    else:
        prompt = next(
            (
                line
                for line in reversed(lines)
                if line.startswith("❯")
                or line == "$"
                or line.startswith("$ ")
            ),
            None,
        )
        if prompt is None:
            state = "unknown"
        else:
            body = prompt[1:].strip()
            if not body or body.casefold() == "send a message to try again":
                state = "ready"
            else:
                state = "drafted"
    return {"state": state, "accepts_input": state in {"ready", "error"}}


def _routing_policy(case: dict[str, Any]) -> dict[str, Any]:
    data = case["input"]
    op = require_string(data.get("op"), "op")
    if op == "parse_policy":
        raw = require_string(data.get("raw"), "raw").strip().casefold()
        return {"policy": POLICIES.get(raw)}
    if op == "parse_scope":
        raw = require_string(data.get("raw"), "raw").strip().casefold()
        return {"scope": DATA_SCOPES.get(raw)}

    def verdict(reason: str | None) -> dict[str, Any]:
        return {"admitted": reason is None, "reason": reason}

    if op == "capability":
        required = require_string(data.get("required"), "required")
        available = data.get("available")
        if not isinstance(available, list):
            raise GateError(f"{case['id']}: available must be an array")
        return verdict(None if required in available else "missing_capability")
    if op == "data_scope":
        scope = DATA_SCOPES.get(require_string(data.get("scope"), "scope"))
        allowed = data.get("allowed_scopes")
        if scope is None or not isinstance(allowed, list):
            raise GateError(f"{case['id']}: invalid scope or allowed_scopes")
        normalized_allowed = {DATA_SCOPES.get(item) for item in allowed}
        permitted = scope in normalized_allowed if allowed else scope == "public"
        return verdict(None if permitted else "data_scope_disallowed")
    if op == "budget":
        mode = require_string(data.get("paid_mode"), "paid_mode")
        billing = data.get("billing", "pay_per_use")
        if billing not in {"pay_per_use", "paid_overflow"}:
            return verdict(None)
        if mode == "subscription_only":
            return verdict("paid_disallowed")
        if mode not in {"allow_paid_up_to_cap", "allow_paid_unbounded"}:
            raise GateError(f"{case['id']}: unsupported paid_mode {mode!r}")
        cash = data.get("cash_micro_usd")
        if cash is not None:
            require_int(cash, "cash_micro_usd")
        incremental = require_int(data.get("incremental_micro_usd", 0), "incremental")
        cap = data.get("cap_micro_usd")
        if cap is not None:
            require_int(cap, "cap_micro_usd", 1)
        if (mode == "allow_paid_up_to_cap" or cap is not None) and cash is None:
            return verdict("unpriced_paid_blocked")
        if cap is not None and incremental > cap:
            return verdict("over_budget")
        return verdict(None)
    if op == "queue":
        wait = require_int(data.get("queue_wait_secs"), "queue_wait_secs")
        limit = require_int(data.get("max_queue_wait_secs"), "max_queue_wait_secs", 1)
        return verdict("queue_wait_exceeded" if wait > limit else None)
    if op == "model":
        model = require_string(data.get("model"), "model")
        allowed = data.get("allowed_models")
        if not isinstance(allowed, list):
            raise GateError(f"{case['id']}: allowed_models must be an array")
        return verdict(
            "model_unsupported" if allowed and model not in allowed else None
        )
    raise GateError(f"{case['id']}: unsupported routing op {op!r}")


def evaluate_case(root: Path, case: dict[str, Any]) -> dict[str, Any]:
    kind = case["kind"]
    if kind == "agents_text_rules":
        return _text_rules(root, case)
    if kind == "agents_byte_budget":
        return _byte_budget(root, case)
    if kind == "allowed_markdown_docs":
        return _allowed_docs(root, case)
    if kind == "screen_claude":
        return _screen_claude(case)
    if kind == "routing_policy":
        return _routing_policy(case)
    raise GateError(f"{case['id']}: no evaluator for {kind}")


def python_violations(path: Path) -> list[str]:
    try:
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    except (OSError, SyntaxError) as exc:
        return [f"cannot parse {path}: {exc}"]
    violations: list[str] = []
    for node in ast.walk(tree):
        modules: list[tuple[str, str]] = []
        if isinstance(node, ast.Import):
            modules.extend((alias.name, alias.name) for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            modules.append((node.module, node.module))
        for module, display in modules:
            root_module = module.split(".", 1)[0]
            if root_module in SQLITE_MODULES:
                violations.append(f"SQLite rule-engine import: {display}")
            if root_module in NETWORK_MODULES:
                violations.append(f"external API/process import: {display}")
    return violations


def architecture_violations(root: Path, data_dir: Path) -> list[str]:
    violations: list[str] = []
    for relative in ("evals/holdout_gate.py", "evals/test_holdout_gate.py"):
        violations.extend(python_violations(root / relative))
    paths = [root / "evals/holdout_gate.py", root / "evals/test_holdout_gate.py"]
    paths.extend(sorted(data_dir.glob("*.jsonl")))
    for path in paths:
        if not path.is_file():
            violations.append(f"missing architecture scan target: {path}")
            continue
        for line_number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            match = ADR013_ENV_RE.search(line)
            if match:
                violations.append(
                    f"ADR-013 test-environment token {match.group(0)} "
                    f"at {path}:{line_number}"
                )
    return violations


def load_baseline(path: Path) -> dict[str, tuple[int, int]]:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise GateError(f"cannot load baseline {path}: {exc}") from exc
    if not isinstance(raw, dict) or raw.get("schema") != BASELINE_SCHEMA:
        raise GateError(f"baseline schema must be {BASELINE_SCHEMA}")
    threshold = raw.get("max_holdout_regression_bps")
    require_int(threshold, "max_holdout_regression_bps")
    splits = raw.get("splits")
    if not isinstance(splits, dict):
        raise GateError("baseline splits must be an object")
    rates: dict[str, tuple[int, int]] = {}
    for split in SPLITS:
        entry = splits.get(split)
        if not isinstance(entry, dict):
            raise GateError(f"baseline missing {split}")
        passed = require_int(entry.get("passed"), f"baseline.{split}.passed")
        total = require_int(entry.get("total"), f"baseline.{split}.total", 1)
        if passed > total:
            raise GateError(f"baseline.{split}.passed exceeds total")
        rates[split] = (passed, total)
    raw_threshold = raw["max_holdout_regression_bps"]
    rates["_threshold"] = (raw_threshold, 1)
    return rates


def regression_exceeded(
    baseline: tuple[int, int],
    current: tuple[int, int],
    threshold_bps: int,
) -> bool:
    base_passed, base_total = baseline
    current_passed, current_total = current
    # Compare (baseline_rate - current_rate) * 10000 > threshold exactly.
    numerator = (
        base_passed * current_total - current_passed * base_total
    ) * 10_000
    denominator = base_total * current_total
    return numerator > threshold_bps * denominator


def rate_text(passed: int, total: int) -> str:
    return f"{passed * 100.0 / total:.2f}%"


def run_gate(
    root: Path,
    data_dir: Path | None = None,
    baseline_path: Path | None = None,
    threshold_bps: int | None = None,
) -> dict[str, Any]:
    root = root.resolve()
    data_dir = data_dir or root / "evals/holdout"
    baseline_path = baseline_path or root / "evals/holdout-baseline.json"
    architecture = architecture_violations(root, data_dir)
    if architecture:
        raise GateError("architecture violations:\n" + "\n".join(architecture))
    groups = {split: read_jsonl(data_dir / f"{split}.jsonl") for split in SPLITS}
    validate_sources(root, groups)
    leaks = find_leaks(groups)
    if leaks:
        raise GateError("dataset leakage:\n" + "\n".join(leaks))

    scores: dict[str, dict[str, Any]] = {}
    failures: list[dict[str, Any]] = []
    for split in SPLITS:
        passed = 0
        for case in groups[split]:
            try:
                observed = evaluate_case(root, case)
            except GateError as exc:
                raise GateError(f"{split}/{case['id']}: {exc}") from exc
            except OSError as exc:
                raise GateError(f"{split}/{case['id']}: {exc}") from exc
            if observed == case["expected"]:
                passed += 1
            else:
                failures.append(
                    {
                        "split": split,
                        "id": case["id"],
                        "expected": case["expected"],
                        "observed": observed,
                    }
                )
        total = len(groups[split])
        scores[split] = {
            "passed": passed,
            "total": total,
            "rate": rate_text(passed, total),
        }

    baseline = load_baseline(baseline_path)
    if threshold_bps is None:
        threshold_bps = baseline["_threshold"][0]
    require_int(threshold_bps, "threshold_bps")
    holdout_current = (scores["holdout"]["passed"], scores["holdout"]["total"])
    regression = regression_exceeded(
        baseline["holdout"], holdout_current, threshold_bps
    )
    return {
        "schema_version": 1,
        "ok": not regression,
        "rollback": regression,
        "threshold_bps": threshold_bps,
        "splits": scores,
        "baseline": {
            split: {"passed": baseline[split][0], "total": baseline[split][1]}
            for split in SPLITS
        },
        "failures": failures,
        "architecture": {
            "adr013_violations": 0,
            "sqlite_rule_engines": 0,
            "external_api_calls": 0,
        },
    }


def print_human(report: dict[str, Any]) -> None:
    print(f"holdout gate: {'ROLLBACK' if report['rollback'] else 'PASS'}")
    for split in SPLITS:
        score = report["splits"][split]
        base = report["baseline"][split]
        print(
            f"  {split:<7} {score['passed']}/{score['total']} "
            f"({score['rate']}) baseline {base['passed']}/{base['total']}"
        )
    print(f"  holdout regression threshold: {report['threshold_bps']} bps")
    arch = report["architecture"]
    print(
        "  architecture: ADR-013=0 SQLite rule engines=0 "
        "external API calls=0"
    )
    for failure in report["failures"]:
        print(
            f"  FAIL {failure['split']}/{failure['id']}: "
            f"expected {canonical(failure['expected'])}, "
            f"observed {canonical(failure['observed'])}"
        )


def main(argv: list[str] | None = None) -> int:
    default_root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=default_root)
    parser.add_argument("--data-dir", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--max-regression-bps", type=int)
    parser.add_argument("--json", action="store_true", dest="as_json")
    args = parser.parse_args(argv)
    try:
        report = run_gate(
            args.root,
            data_dir=args.data_dir,
            baseline_path=args.baseline,
            threshold_bps=args.max_regression_bps,
        )
    except GateError as exc:
        if args.as_json:
            print(json.dumps({"ok": False, "invalid": True, "error": str(exc)}))
        else:
            print(f"holdout gate: INVALID\n{exc}", file=sys.stderr)
        return EXIT_INVALID
    if args.as_json:
        print(json.dumps(report, ensure_ascii=False, sort_keys=True))
    else:
        print_human(report)
    return EXIT_ROLLBACK if report["rollback"] else EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())
