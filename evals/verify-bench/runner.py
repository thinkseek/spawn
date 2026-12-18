#!/usr/bin/env python3
"""Controlled multi-arm experiment runner using real spawn-gate v0.3.0 & check-code-health.py."""
from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import pathlib
import queue
import re
import shutil
import subprocess
import sys
import threading
import time
from typing import Any

import tasks

SPAWN_GATE = os.environ.get("SPAWN_GATE_BIN", "")
CLAUDE_BIN = os.environ.get("SPAWN_CLAUDE_BIN", "")
CODEX_BIN = os.environ.get("SPAWN_CODEX_BIN", "")
CHECK_HEALTH_SRC = str(pathlib.Path(__file__).resolve().parents[2] / "scripts" / "check-code-health.py")
WORK_ROOT = pathlib.Path(os.environ.get("SPAWN_VERIFY_BENCH_ROOT", "/data01/tmp/spawn-verify-bench"))
RUST_TEMPLATE = str(WORK_ROOT / "rust_template")
TARGET_POOL_ROOT = str(WORK_ROOT / "targets")
RUNS_TMP = str(WORK_ROOT / "runs")
RESULTS_FILE = str(WORK_ROOT / "results.jsonl")
EXTRA_CLAUDE_ENV: dict[str, str] = {}

BENCH_LOCK = threading.Lock()
WRITE_LOCK = threading.Lock()
MODEL_SEMS: dict[str, threading.Semaphore] = {
    "codex/gpt-6.2-sol": threading.Semaphore(4),
    "codex/gpt-6.3-astra": threading.Semaphore(4),
    "claude-fable-5-2": threading.Semaphore(3),
    "passthrough/glm-5-4-261123": threading.Semaphore(2),
    "passthrough/deepseek-v4-1-flash-261214": threading.Semaphore(2),
    "claude-opus-5-5": threading.Semaphore(2),
    "model_api/seed-serving-dev-test-20261128": threading.Semaphore(8),
    "model_api/seed-lite-20261124-1": threading.Semaphore(8),
}


def resolve_binaries(spawn_gate: str | None, claude_bin: str | None, codex_bin: str | None) -> None:
    global SPAWN_GATE, CLAUDE_BIN, CODEX_BIN
    for cand in (
        spawn_gate,
        os.environ.get("SPAWN_GATE_BIN"),
        "/data01/tmp/spawn-gate-v0.3.0",
        "/data/spawn-rsi/tmp/spawn-gate-verified",
        shutil.which("spawn-gate"),
    ):
        if cand and pathlib.Path(cand).exists():
            SPAWN_GATE = str(cand)
            break
    for cand in (
        claude_bin,
        os.environ.get("SPAWN_CLAUDE_BIN"),
        shutil.which("claude"),
        "/home/ckl/.bun/bin/claude",
    ):
        if cand and pathlib.Path(cand).exists():
            CLAUDE_BIN = str(cand)
            break
    for cand in (
        codex_bin,
        os.environ.get("SPAWN_CODEX_BIN"),
        shutil.which("codex"),
        "/home/ckl/.bun/bin/codex",
    ):
        if cand and pathlib.Path(cand).exists():
            CODEX_BIN = str(cand)
            break


def ensure_rust_pool(workers: int) -> None:
    """Create and pre-warm the Rust template and isolated per-worker CARGO_TARGET_DIR slots."""
    tpl = pathlib.Path(RUST_TEMPLATE)
    write_text(
        tpl / "Cargo.toml",
        '[workspace]\nmembers = ["crates/exp"]\nresolver = "2"\n\n'
        '[workspace.package]\nedition = "2024"\nversion = "0.1.0"\n\n'
        '[workspace.dependencies]\nserde = { version = "1", features = ["derive"] }\nserde_json = "1"\n',
    )
    write_text(
        tpl / "crates/exp/Cargo.toml",
        '[package]\nname = "exp"\nversion.workspace = true\nedition.workspace = true\n\n'
        '[dependencies]\nserde = { workspace = true }\nserde_json = { workspace = true }\n',
    )
    write_text(tpl / "crates/exp/src/lib.rs", '#![forbid(unsafe_code)]\npub fn ping() -> &\'static str { "ok" }\n')
    base_tgt = pathlib.Path(TARGET_POOL_ROOT) / "base"
    base_tgt.mkdir(parents=True, exist_ok=True)
    if not (base_tgt / "release").exists():
        env = {"CARGO_TARGET_DIR": str(base_tgt)}
        for args in (
            ["cargo", "test", "--quiet"],
            ["cargo", "clippy", "--quiet", "--", "-D", "warnings"],
            ["cargo", "build", "--release", "--quiet"],
        ):
            rc, out, err, _ = run_cmd(args, str(tpl), env=env, timeout=300)
            if rc != 0:
                raise RuntimeError(f"prewarm {args} failed: {err[:400]} {out[:200]}")
    for i in range(workers):
        slot_dir = pathlib.Path(TARGET_POOL_ROOT) / f"slot_{i}"
        if not slot_dir.exists():
            rc, _, err, _ = run_cmd(["cp", "--reflink=auto", "-a", str(base_tgt), str(slot_dir)], str(tpl), timeout=120)
            if rc != 0:
                shutil.copytree(base_tgt, slot_dir)

# Strictly match fence header on ONE line (never eat \n into the path!)
FENCE_ANY_RE = re.compile(r"```([^\n`]*)\n(.*?)```", re.DOTALL)


def run_cmd(
    cmd: list[str],
    cwd: str,
    env: dict[str, str] | None = None,
    timeout: int = 120,
) -> tuple[int, str, str, float]:
    t0 = time.monotonic()
    merged = os.environ.copy()
    merged["LC_ALL"] = "C.UTF-8"
    merged["LANG"] = "C.UTF-8"
    if env:
        merged.update(env)
    try:
        p = subprocess.run(
            cmd,
            cwd=cwd,
            env=merged,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        return p.returncode, p.stdout, p.stderr, time.monotonic() - t0
    except subprocess.TimeoutExpired as e:
        return 124, str(e.stdout or ""), f"TIMEOUT after {timeout}s: {e.stderr or ''}", time.monotonic() - t0


def call_llm(model: str, prompt: str, timeout: int = 180) -> dict[str, Any]:
    sem = MODEL_SEMS.get(model)
    total_wall = 0.0
    last_err = ""

    if model.startswith("codex/"):
        codex_model = model.split("/", 1)[1]
        for attempt in range(2):
            out_file = pathlib.Path(f"/tmp/codex_out_{os.getpid()}_{threading.get_ident()}_{attempt}.txt")
            cmd = [
                CODEX_BIN,
                "exec",
                "--skip-git-repo-check",
                "-m",
                codex_model,
                "-c",
                "model_reasoning_effort=low",
                "-o",
                str(out_file),
                "-",
            ]
            t0 = time.monotonic()
            if sem is not None:
                sem.acquire()
            try:
                p = subprocess.run(
                    cmd,
                    cwd="/tmp",
                    input=prompt,
                    capture_output=True,
                    text=True,
                    timeout=timeout,
                )
                rc, out, err = p.returncode, p.stdout, p.stderr
            except subprocess.TimeoutExpired as e:
                rc, out, err = 124, str(e.stdout or ""), f"TIMEOUT after {timeout}s"
            finally:
                if sem is not None:
                    sem.release()
            total_wall += time.monotonic() - t0
            text = out_file.read_text("utf-8", errors="ignore") if out_file.exists() else ""
            out_file.unlink(missing_ok=True)
            if rc == 0 and text.strip():
                m_tok = re.search(r"tokens used\s+([\d,]+)", out + "\n" + err)
                tot_tok = int(m_tok.group(1).replace(",", "")) if m_tok else 0
                return {
                    "ok": True,
                    "text": text,
                    "error": None,
                    "input_tokens": tot_tok,
                    "output_tokens": 0,
                    "cost_usd": 0.0,
                    "wall_s": total_wall,
                }
            last_err = f"codex rc={rc} err={err[:220]} out={out[:150]}"
            if attempt == 0:
                time.sleep(1.5)
        return {
            "ok": False,
            "text": "",
            "error": last_err,
            "input_tokens": 0,
            "output_tokens": 0,
            "cost_usd": 0.0,
            "wall_s": total_wall,
        }

    cmd = [
        CLAUDE_BIN,
        "-p",
        prompt,
        "--model",
        model,
        "--output-format",
        "json",
        "--no-session-persistence",
        "--tools",
        "",
    ]
    if not model.startswith("model_api/"):
        cmd.extend(["--effort", "low"])
    for attempt in range(2):
        if sem is not None:
            sem.acquire()
        try:
            rc, out, err, wall = run_cmd(cmd, cwd="/tmp", env=EXTRA_CLAUDE_ENV or None, timeout=timeout)
        finally:
            if sem is not None:
                sem.release()
        total_wall += wall
        if rc == 0 and out.strip():
            try:
                data = None
                for line in reversed(out.splitlines()):
                    s = line.strip()
                    if s.startswith("{") and s.endswith("}"):
                        cand = json.loads(s)
                        if "result" in cand or "usage" in cand:
                            data = cand
                            break
                if data is None:
                    idx = out.find("{")
                    data = json.loads(out[idx:]) if idx >= 0 else {}
                usage = data.get("usage") or {}
                return {
                    "ok": True,
                    "text": data.get("result") or "",
                    "error": None,
                    "input_tokens": int(usage.get("input_tokens", 0))
                    + int(usage.get("cache_read_input_tokens", 0))
                    + int(usage.get("cache_creation_input_tokens", 0)),
                    "output_tokens": int(usage.get("output_tokens", 0)),
                    "cost_usd": float(data.get("total_cost_usd") or 0.0),
                    "wall_s": total_wall,
                }
            except Exception as exc:
                last_err = f"json_parse: {exc} raw={out[:200]}"
        else:
            last_err = f"rc={rc} err={err[:250]} out={out[:150]}"
        if attempt == 0:
            time.sleep(1.5)
    return {
        "ok": False,
        "text": "",
        "error": last_err,
        "input_tokens": 0,
        "output_tokens": 0,
        "cost_usd": 0.0,
        "wall_s": total_wall,
    }


def extract_files(llm_text: str, expected_paths: list[str]) -> dict[str, str]:
    """Bulletproof extraction supporting ```lang:path, ```lang path, leading comment path, or ordered blocks."""
    found: dict[str, str] = {}
    blocks = [(m.group(1).strip(), m.group(2)) for m in FENCE_ANY_RE.finditer(llm_text)]
    for header, code in blocks:
        # Strip optional leading lang token (rust:, python:, rust , python )
        cleaned = re.sub(r"^(?:rust|rs|python|py)(?::|[ \t]+)", "", header).strip().lstrip("./")
        first_line = code.splitlines()[0].strip() if code.splitlines() else ""
        for exp in expected_paths:
            base = os.path.basename(exp)
            if (
                cleaned == exp
                or cleaned.endswith("/" + exp)
                or (cleaned and base == os.path.basename(cleaned))
                or (base in first_line and (first_line.startswith("//") or first_line.startswith("#")))
            ):
                found[exp] = code
                break
    # Fallback: single expected file -> take the largest code block
    if len(found) < len(expected_paths) and len(expected_paths) == 1 and blocks:
        best_code = max((code for _, code in blocks), key=len)
        found[expected_paths[0]] = best_code
    # Fallback: exact N blocks for N expected files -> assign in order
    if len(found) < len(expected_paths) and len(blocks) == len(expected_paths):
        for exp, (_, code) in zip(expected_paths, blocks):
            found.setdefault(exp, code)
    return found


def write_text(path: pathlib.Path, content: str, executable: bool = False) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    if executable:
        path.chmod(0o755)


def init_workspace(trial_dir: pathlib.Path, task_id: str, stage: str | None = None) -> None:
    if trial_dir.exists():
        shutil.rmtree(trial_dir)
    trial_dir.mkdir(parents=True, exist_ok=True)
    is_rust = task_id in ("rust_adt_ledger", "rust_perf_fold", "chain_rust_merkle")

    if is_rust:
        shutil.copytree(RUST_TEMPLATE, trial_dir, dirs_exist_ok=True)
        write_text(trial_dir / "scripts/check-code-health.py", pathlib.Path(CHECK_HEALTH_SRC).read_text("utf-8"))
        write_text(trial_dir / "scripts/code-health-watch.json", tasks.WATCH_JSON)

    if task_id == "rust_adt_ledger":
        write_text(trial_dir / "crates/exp/src/lib.rs", tasks.T1_STARTER_LIB)
        write_text(trial_dir / "crates/exp/src/ledger.rs", tasks.T1_STARTER_LEDGER)
        write_text(trial_dir / "crates/exp/tests/smoke_test.rs", tasks.T1_SMOKE_TEST)
        write_text(trial_dir / "crates/exp/tests/gate_test.rs", tasks.T1_GATE_TEST)
    elif task_id == "rust_perf_fold":
        write_text(trial_dir / "crates/exp/src/lib.rs", tasks.T2_STARTER_LIB)
        write_text(trial_dir / "crates/exp/src/fold.rs", tasks.T2_STARTER_FOLD)
        write_text(trial_dir / "crates/exp/src/bin/bench_fold.rs", tasks.T2_BENCH_BIN)
        write_text(trial_dir / "crates/exp/tests/smoke_test.rs", tasks.T2_SMOKE_TEST)
        write_text(trial_dir / "scripts/run-rust-bench.sh", tasks.RUST_BENCH_WRAPPER, executable=True)
    elif task_id == "py_perf_scanner":
        write_text(trial_dir / "scanner.py", tasks.T3_STARTER_SCANNER)
        write_text(trial_dir / "bench_scanner.py", tasks.T3_BENCH_SCRIPT)
        write_text(trial_dir / "tests/smoke_test.py", tasks.T3_SMOKE_TEST)
    elif task_id == "chain_rust_merkle":
        write_text(trial_dir / "crates/exp/src/lib.rs", tasks.T4_STARTER_LIB)
        write_text(trial_dir / "crates/exp/src/stage1_codec.rs", "//! stage1\n")
        write_text(trial_dir / "crates/exp/src/stage2_merkle.rs", "//! stage2\n")
        write_text(trial_dir / "crates/exp/src/stage3_chain.rs", "//! stage3\n")
        if stage is None:
            write_text(trial_dir / "crates/exp/tests/stage1_test.rs", tasks.T4_STAGE1_TEST)
            write_text(trial_dir / "crates/exp/tests/stage2_test.rs", tasks.T4_STAGE2_TEST)
            write_text(trial_dir / "crates/exp/tests/stage3_smoke.rs", tasks.T4_STAGE3_SMOKE)
    elif task_id == "chain_py_ab_engine":
        write_text(trial_dir / "stage1_parser.py", "# stage1\n")
        write_text(trial_dir / "stage2_stats.py", "# stage2\n")
        write_text(trial_dir / "stage3_rollup.py", "# stage3\n")
        write_text(trial_dir / "tests/stage1_test.py", tasks.T5_STAGE1_TEST)
        write_text(trial_dir / "tests/stage2_test.py", tasks.T5_STAGE2_TEST)
        write_text(trial_dir / "tests/stage3_smoke.py", tasks.T5_STAGE3_SMOKE)
        write_text(
            trial_dir / "tests/run_all.py",
            "import subprocess, sys\nfor f in ['tests/stage1_test.py','tests/stage2_test.py','tests/stage3_smoke.py']:\n    subprocess.check_call([sys.executable, f])\n",
        )

    write_text(trial_dir / "gate.toml", tasks.build_gate_toml(task_id, stage=stage))

    run_cmd(["git", "init", "-q"], str(trial_dir))
    run_cmd(["git", "config", "user.email", "exp@spawn.local"], str(trial_dir))
    run_cmd(["git", "config", "user.name", "Spawn Exp"], str(trial_dir))
    run_cmd(["git", "add", "-A"], str(trial_dir))
    run_cmd(["git", "commit", "-q", "-m", "base"], str(trial_dir))


def run_spawn_gate(
    trial_dir: pathlib.Path,
    profile: str,
    cargo_target: str,
    prev_verdict: pathlib.Path | None,
    verdict_out: pathlib.Path,
    needs_bench_lock: bool = False,
) -> tuple[int, dict[str, Any], float]:
    cmd = [
        SPAWN_GATE,
        "verify",
        "--manifest",
        "gate.toml",
        "--profile",
        profile,
        "--git-base",
        "HEAD",
        "--workspace",
        str(trial_dir),
        "--verdict-out",
        str(verdict_out),
        "--json",
    ]
    if prev_verdict and prev_verdict.exists():
        cmd.extend(["--prev-verdict", str(prev_verdict)])
    env = {"CARGO_TARGET_DIR": cargo_target}
    if needs_bench_lock:
        with BENCH_LOCK:
            rc, out, err, wall = run_cmd(cmd, str(trial_dir), env=env, timeout=150)
    else:
        rc, out, err, wall = run_cmd(cmd, str(trial_dir), env=env, timeout=150)
    data: dict[str, Any] = {}
    if verdict_out.exists():
        try:
            data = json.loads(verdict_out.read_text("utf-8"))
        except Exception:
            data = {"parse_error": out[:300] + err[:300]}
    else:
        data = {"raw_out": out[:400], "raw_err": err[:400]}
    return rc, data, wall


def format_gate_feedback(verdict: dict[str, Any], require_improved: bool, stall_count: int) -> str:
    sp = verdict.get("stage_progress") or {}
    reached = (sp.get("reached") or {}).get("stage", "unknown")
    rank = sp.get("rank", 0)
    failed_checks = sp.get("failed_checks", 0)
    delta_obj = verdict.get("progress_delta")
    delta = delta_obj.get("delta") if isinstance(delta_obj, dict) else None
    lines = [
        f"Spawn Gate REJECTED: stage_progress=[reached={reached}, rank={rank}/100, failed_checks={failed_checks}, delta={delta}]"
    ]
    if stall_count >= 2:
        lines.append("Stop-loss: Previous attempts stalled/regressed — change strategy instead of repeating the same edit.")
    ds = verdict.get("diff_stats") or {}
    if ds.get("bloat_ok") is False:
        lines.append(
            f"L1 Bloat Ceiling Violated: prod_net_loc={ds.get('prod_net_loc')} exceeds max_prod_net_loc={ds.get('max_prod_net_loc')}. Cut boilerplate!"
        )
    for st in verdict.get("stages") or []:
        if st.get("status") != "accepted":
            lines.append(f"- Stage `{st.get('id')}` ({st.get('kind')}) FAILED in {st.get('duration_ms')}ms:")
            prev_out = (st.get("stdout_preview") or "")[-1200:]
            prev_err = (st.get("stderr_preview") or "")[-1200:]
            if prev_out.strip():
                lines.append(f"  stdout:\n{prev_out.strip()}")
            if prev_err.strip():
                lines.append(f"  stderr:\n{prev_err.strip()}")
    for bm in verdict.get("benchmarks") or []:
        bv = (bm.get("verdict") or {}).get("verdict", "unknown")
        spd = bm.get("speedup")
        b_ms = bm.get("base_median_ms")
        c_ms = bm.get("cand_median_ms")
        if require_improved and bv != "improved":
            lines.append(
                f"- Paired A/B Benchmark `{bm.get('stage_id')}` did NOT improve sufficiently: "
                f"base={b_ms}ms vs cand={c_ms}ms (speedup={spd}x, verdict={bv}; MUST be >=1.05x `improved`). "
                f"Eliminate algorithmic bottlenecks & allocations!"
            )
    return "\n".join(lines)


def count_prod_loc(trial_dir: pathlib.Path, prod_files: list[str]) -> int:
    total = 0
    for rel in prod_files:
        p = trial_dir / rel
        if not p.exists():
            continue
        for line in p.read_text("utf-8", errors="ignore").splitlines():
            s = line.strip()
            if s and not s.startswith("//") and not s.startswith("#"):
                total += 1
    return total


def parse_code_health(trial_dir: pathlib.Path, is_rust: bool) -> dict[str, Any]:
    if not is_rust:
        return {"clean": True, "total_violations": 0, "signals": {}}
    rc, out, err, wall = run_cmd(
        ["python3", "-I", "scripts/check-code-health.py", "--enforce"],
        str(trial_dir),
        timeout=30,
    )
    signals: dict[str, int] = {}
    for sig in ("dead_or_unused", "too_many_lines", "too_many_arguments", "tagged_unit_variant", "bool_cartesian_struct"):
        m = re.search(rf"{sig}=(\d+)/\d+", out)
        if m:
            signals[sig] = int(m.group(1))
    return {
        "clean": rc == 0,
        "total_violations": sum(signals.values()),
        "signals": signals,
        "wall_ms": round(wall * 1000, 1),
        "raw_out": (out + "\n" + err).strip()[:400],
    }


def evaluate_final(
    trial_dir: pathlib.Path,
    task_id: str,
    prod_files: list[str],
    cargo_target: str,
) -> dict[str, Any]:
    """Run the IDENTICAL unseen holdout evaluation ruler across ALL arms."""
    is_rust = task_id in ("rust_adt_ledger", "rust_perf_fold", "chain_rust_merkle")
    env = {"CARGO_TARGET_DIR": cargo_target}
    prod_loc = count_prod_loc(trial_dir, prod_files)
    health = parse_code_health(trial_dir, is_rust)

    compiles = False
    clippy_warnings = 0
    holdout_passed = False
    holdout_detail = ""
    perf: dict[str, Any] = {}

    if is_rust:
        rc_chk, _, err_chk, _ = run_cmd(["cargo", "check", "--lib"], str(trial_dir), env=env, timeout=90)
        compiles = rc_chk == 0
        if compiles:
            rc_clip, out_clip, err_clip, _ = run_cmd(
                ["cargo", "clippy", "--lib", "--message-format=short"],
                str(trial_dir),
                env=env,
                timeout=90,
            )
            clippy_warnings = sum(
                1 for line in (out_clip + "\n" + err_clip).splitlines() if ": warning:" in line
            )
            # Inject hidden holdout test file ONLY now (never existed during generation!)
            holdout_src = {
                "rust_adt_ledger": tasks.T1_HOLDOUT_TEST,
                "rust_perf_fold": tasks.T2_HOLDOUT_TEST,
                "chain_rust_merkle": tasks.T4_HOLDOUT_TEST,
            }[task_id]
            write_text(trial_dir / "crates/exp/tests/holdout_eval.rs", holdout_src)
            rc_h, out_h, err_h, _ = run_cmd(
                ["cargo", "test", "--test", "holdout_eval"],
                str(trial_dir),
                env=env,
                timeout=90,
            )
            holdout_passed = rc_h == 0
            if not holdout_passed:
                holdout_detail = (out_h + "\n" + err_h)[-600:]
            # Remove holdout file before running paired_ab so git diff stays pure
            (trial_dir / "crates/exp/tests/holdout_eval.rs").unlink(missing_ok=True)
        else:
            holdout_detail = err_chk[-600:]
    else:
        rc_py = 0
        err_py = ""
        for rel in prod_files:
            r, _, e, _ = run_cmd(["python3", "-I", "-m", "py_compile", rel], str(trial_dir), timeout=20)
            if r != 0:
                rc_py = r
                err_py += e
        compiles = rc_py == 0
        if compiles:
            holdout_src = {
                "py_perf_scanner": tasks.T3_HOLDOUT_TEST,
                "chain_py_ab_engine": tasks.T5_HOLDOUT_TEST,
            }[task_id]
            hp = trial_dir / "tests/holdout_eval.py"
            write_text(hp, holdout_src)
            rc_h, out_h, err_h, _ = run_cmd(["python3", "-I", "tests/holdout_eval.py"], str(trial_dir), timeout=30)
            holdout_passed = rc_h == 0
            if not holdout_passed:
                holdout_detail = (out_h + "\n" + err_h)[-600:]
            hp.unlink(missing_ok=True)
        else:
            holdout_detail = err_py[-600:]

    # Run REAL spawn-gate interleaved paired_ab on perf tasks for ALL arms (if compiles)
    if task_id in ("rust_perf_fold", "py_perf_scanner") and compiles:
        rc_diff, _, _, _ = run_cmd(["git", "diff", "--quiet", "HEAD", "--"] + prod_files, str(trial_dir))
        if rc_diff == 0:
            perf = {"speedup": 1.0, "speedup_bps": 10000, "verdict": "unchanged_baseline"}
        else:
            bench_verdict_path = trial_dir / ".eval_paired_ab.json"
            write_text(trial_dir / "gate.toml", tasks.build_gate_toml(task_id))
            rc_ab, ab_data, _ = run_spawn_gate(
                trial_dir,
                profile="ab-pr",
                cargo_target=cargo_target,
                prev_verdict=None,
                verdict_out=bench_verdict_path,
                needs_bench_lock=True,
            )
            bms = ab_data.get("benchmarks") or []
            if bms:
                bm = bms[0]
                perf = {
                    "base_median_ms": bm.get("base_median_ms"),
                    "cand_median_ms": bm.get("cand_median_ms"),
                    "base_iqr_ms": bm.get("base_iqr_ms"),
                    "cand_iqr_ms": bm.get("cand_iqr_ms"),
                    "speedup": bm.get("speedup"),
                    "speedup_bps": bm.get("speedup_bps"),
                    "amdahl_e2e_speedup": bm.get("amdahl_e2e_speedup"),
                    "verdict": (bm.get("verdict") or {}).get("verdict"),
                    "command_failed": bm.get("command_failed"),
                }

    return {
        "compiles": compiles,
        "holdout_passed": holdout_passed,
        "holdout_detail": holdout_detail,
        "code_health_clean": health["clean"],
        "code_health_violations": health["total_violations"],
        "code_health_signals": health["signals"],
        "code_health_raw": health.get("raw_out", ""),
        "clippy_warnings": clippy_warnings,
        "prod_loc": prod_loc,
        "perf": perf,
    }


def run_binary_smoke(trial_dir: pathlib.Path, task_id: str, cargo_target: str) -> tuple[bool, float]:
    env = {"CARGO_TARGET_DIR": cargo_target}
    if task_id == "rust_adt_ledger":
        rc, _, _, w = run_cmd(["cargo", "test", "--test", "smoke_test"], str(trial_dir), env=env, timeout=90)
    elif task_id == "rust_perf_fold":
        rc, _, _, w = run_cmd(["cargo", "test", "--test", "smoke_test"], str(trial_dir), env=env, timeout=90)
    elif task_id == "py_perf_scanner":
        rc, _, _, w = run_cmd(["python3", "-I", "tests/smoke_test.py"], str(trial_dir), timeout=30)
    elif task_id == "chain_rust_merkle":
        rc, _, _, w = run_cmd(["cargo", "test", "--test", "stage3_smoke"], str(trial_dir), env=env, timeout=90)
    elif task_id == "chain_py_ab_engine":
        rc, _, _, w = run_cmd(["python3", "-I", "tests/stage3_smoke.py"], str(trial_dir), timeout=30)
    else:
        raise ValueError(task_id)
    return rc == 0, w


def run_single_trial(
    slot: int,
    model: str,
    task_id: str,
    arm: str,
    repeat: int,
) -> dict[str, Any]:
    trial_id = f"{model.replace('/', '_')}__{task_id}__{arm}__r{repeat}"
    trial_dir = pathlib.Path(RUNS_TMP) / trial_id
    cargo_target = f"{TARGET_POOL_ROOT}/slot_{slot}"
    t_start = time.monotonic()

    prod_files = {
        "rust_adt_ledger": ["crates/exp/src/ledger.rs"],
        "rust_perf_fold": ["crates/exp/src/fold.rs"],
        "py_perf_scanner": ["scanner.py"],
        "chain_rust_merkle": [
            "crates/exp/src/stage1_codec.rs",
            "crates/exp/src/stage2_merkle.rs",
            "crates/exp/src/stage3_chain.rs",
        ],
        "chain_py_ab_engine": [
            "stage1_parser.py",
            "stage2_stats.py",
            "stage3_rollup.py",
        ],
    }[task_id]

    full_spec = {
        "rust_adt_ledger": tasks.T1_SPEC,
        "rust_perf_fold": tasks.T2_SPEC,
        "py_perf_scanner": tasks.T3_SPEC,
        "chain_rust_merkle": tasks.T4_FULL_SPEC,
        "chain_py_ab_engine": tasks.T5_FULL_SPEC,
    }[task_id]

    require_improved = task_id in ("rust_perf_fold", "py_perf_scanner")
    gate_profile = "ab-pr" if require_improved else "pr"

    init_workspace(trial_dir, task_id, stage="stage1" if arm == "chained_modular" else None)

    llm_calls = 0
    in_toks = 0
    out_toks = 0
    cost_usd = 0.0
    llm_wall_s = 0.0
    gate_wall_s = 0.0
    gate_accepted = False
    stage_funnel: list[dict[str, Any]] = []
    errors: list[str] = []

    def do_llm(prompt: str) -> str:
        nonlocal llm_calls, in_toks, out_toks, cost_usd, llm_wall_s
        llm_calls += 1
        r = call_llm(model, prompt)
        in_toks += r["input_tokens"]
        out_toks += r["output_tokens"]
        cost_usd += r["cost_usd"]
        llm_wall_s += r["wall_s"]
        if not r["ok"]:
            errors.append(str(r["error"]))
        return r["text"]

    try:
        if arm == "no_verify":
            txt = do_llm(full_spec)
            files = extract_files(txt, prod_files)
            for rel, code in files.items():
                write_text(trial_dir / rel, code)
            gate_accepted = True  # unverified direct accept

        elif arm == "binary_end":
            prompt = full_spec
            for rnd in range(1, 4):
                txt = do_llm(prompt)
                files = extract_files(txt, prod_files)
                for rel, code in files.items():
                    write_text(trial_dir / rel, code)
                passed, gw = run_binary_smoke(trial_dir, task_id, cargo_target)
                gate_wall_s += gw
                stage_funnel.append({"round": rnd, "kind": "binary_end", "passed": passed, "wall_ms": round(gw * 1000, 1)})
                if passed:
                    gate_accepted = True
                    break
                # Sparse 0/1 binary feedback only!
                cur_snapshot = "\n".join(
                    f"--- {rel} ---\n{(trial_dir / rel).read_text('utf-8', errors='ignore')[:4000]}"
                    for rel in prod_files
                )
                prompt = (
                    f"{full_spec}\n\nYour previous attempt:\n{cur_snapshot}\n\n"
                    f"Result: Verification FAILED (exit code 1). Please fix all bugs and output the complete updated file(s)."
                )

        elif arm == "spawn_cascaded":
            prompt = full_spec
            prev_verdict: pathlib.Path | None = None
            stall_count = 0
            for rnd in range(1, 4):
                txt = do_llm(prompt)
                files = extract_files(txt, prod_files)
                for rel, code in files.items():
                    write_text(trial_dir / rel, code)
                if len(files) < len(prod_files):
                    missing = [p for p in prod_files if p not in files]
                    stage_funnel.append({"round": rnd, "passed": False, "wall_ms": 0.0, "reached": "missing_output"})
                    prompt = (
                        f"{full_spec}\n\nPrevious response did not include fenced code blocks for: {missing}. "
                        f"Output EVERY required file with exact ```lang:path fence tags."
                    )
                    continue
                cur_verdict = trial_dir / f".verdict_r{rnd}.json"
                rc, vdata, gw = run_spawn_gate(
                    trial_dir,
                    profile=gate_profile,
                    cargo_target=cargo_target,
                    prev_verdict=prev_verdict,
                    verdict_out=cur_verdict,
                    needs_bench_lock=require_improved,
                )
                gate_wall_s += gw
                bms = vdata.get("benchmarks") or []
                bm_ok = True
                if require_improved:
                    bm_ok = bool(bms) and ((bms[0].get("verdict") or {}).get("verdict") == "improved")
                stages_ran = [s for s in (vdata.get("stages") or []) if s.get("status") != "skipped_unchanged"]
                passed = (rc == 0) and (vdata.get("overall") == "passed") and bm_ok and (len(stages_ran) > 0)
                delta_obj = vdata.get("progress_delta")
                delta_name = delta_obj.get("delta") if isinstance(delta_obj, dict) else None
                if delta_name in ("stalled", "regressed"):
                    stall_count += 1
                else:
                    stall_count = 0
                stage_funnel.append({
                    "round": rnd,
                    "passed": passed,
                    "wall_ms": round(gw * 1000, 1),
                    "reached": ((vdata.get("stage_progress") or {}).get("reached") or {}).get("stage"),
                    "rank": (vdata.get("stage_progress") or {}).get("rank"),
                    "delta": delta_name,
                    "stages": [
                        {"id": s.get("id"), "status": s.get("status"), "ms": s.get("duration_ms")}
                        for s in (vdata.get("stages") or [])
                    ],
                })
                if passed:
                    gate_accepted = True
                    break
                fb = format_gate_feedback(vdata, require_improved=require_improved, stall_count=stall_count)
                cur_snapshot = "\n".join(
                    f"--- {rel} ---\n{(trial_dir / rel).read_text('utf-8', errors='ignore')[:4500]}"
                    for rel in prod_files
                )
                prompt = (
                    f"{full_spec}\n\nYour previous code:\n{cur_snapshot}\n\n"
                    f"=== SPAWN GATE DIAGNOSTICS (Round {rnd}) ===\n{fb}\n\n"
                    f"Fix every reported issue while keeping code clean and concise. Output the complete updated file(s)."
                )
                prev_verdict = cur_verdict

        elif arm == "chained_modular":
            # Modular 3-link chained Verify with per-link local retry + SHA-256 lock!
            if task_id == "chain_rust_merkle":
                stages = [
                    ("stage1", "crates/exp/src/stage1_codec.rs", tasks.T4_STAGE1_SPEC, "rust"),
                    ("stage2", "crates/exp/src/stage2_merkle.rs", tasks.T4_STAGE2_SPEC, "rust"),
                    ("stage3", "crates/exp/src/stage3_chain.rs", tasks.T4_STAGE3_SPEC, "rust"),
                ]
            else:
                stages = [
                    ("stage1", "stage1_parser.py", tasks.T5_STAGE1_SPEC, "python"),
                    ("stage2", "stage2_stats.py", tasks.T5_STAGE2_SPEC, "python"),
                    ("stage3", "stage3_rollup.py", tasks.T5_STAGE3_SPEC, "python"),
                ]

            locked_hashes: dict[str, str] = {}
            all_stages_passed = True

            for st_name, rel_path, st_spec, lang in stages:
                # For Rust chained task, materialize stage test only when entering that stage
                if task_id == "chain_rust_merkle":
                    test_map = {
                        "stage1": ("crates/exp/tests/stage1_test.rs", tasks.T4_STAGE1_TEST),
                        "stage2": ("crates/exp/tests/stage2_test.rs", tasks.T4_STAGE2_TEST),
                        "stage3": ("crates/exp/tests/stage3_smoke.rs", tasks.T4_STAGE3_SMOKE),
                    }
                    t_rel, t_src = test_map[st_name]
                    write_text(trial_dir / t_rel, t_src)
                # Update gate.toml to verify THIS link specifically (and commit base so git diff isolates this link!)
                write_text(trial_dir / "gate.toml", tasks.build_gate_toml(task_id, stage=st_name))
                run_cmd(["git", "add", "-A"], str(trial_dir))
                run_cmd(["git", "commit", "-q", "--allow-empty", "-m", f"checkpoint-before-{st_name}"], str(trial_dir))

                upstream_ctx = ""
                if locked_hashes:
                    parts = []
                    for up_path, up_sha in locked_hashes.items():
                        parts.append(
                            f"=== LOCKED UPSTREAM VERIFIED MODULE `{up_path}` (sha256={up_sha[:12]}) — DO NOT MODIFY ===\n"
                            + (trial_dir / up_path).read_text("utf-8", errors="ignore")
                        )
                    upstream_ctx = "\n\n".join(parts) + "\n\n"

                base_prompt = (
                    f"{upstream_ctx}{st_spec}\n\n"
                    f"Output ONLY a single fenced code block tagged ```{lang}:{rel_path} containing the complete file."
                )
                prompt = base_prompt
                prev_v: pathlib.Path | None = None
                st_ok = False
                for local_rnd in range(1, 3):  # up to 2 attempts per link (max 6 narrow calls total)
                    txt = do_llm(prompt)
                    files = extract_files(txt, [rel_path])
                    if rel_path in files:
                        write_text(trial_dir / rel_path, files[rel_path])
                    # Verify upstream locks untouched!
                    for up_path, up_sha in locked_hashes.items():
                        cur_sha = hashlib.sha256((trial_dir / up_path).read_bytes()).hexdigest()
                        assert cur_sha == up_sha, f"upstream lock broken: {up_path}"

                    cur_v = trial_dir / f".verdict_{st_name}_r{local_rnd}.json"
                    if rel_path not in files:
                        stage_funnel.append({"stage": st_name, "round": local_rnd, "passed": False, "wall_ms": 0.0, "reached": "missing_output"})
                        prompt = f"{base_prompt}\n\nPrevious response missed the fenced block for `{rel_path}`. Output the complete file now."
                        continue
                    rc, vdata, gw = run_spawn_gate(
                        trial_dir,
                        profile="pr",
                        cargo_target=cargo_target,
                        prev_verdict=prev_v,
                        verdict_out=cur_v,
                        needs_bench_lock=False,
                    )
                    gate_wall_s += gw
                    stages_ran = [s for s in (vdata.get("stages") or []) if s.get("status") != "skipped_unchanged"]
                    passed = (rc == 0) and (vdata.get("overall") == "passed") and (len(stages_ran) > 0)
                    stage_funnel.append({
                        "stage": st_name,
                        "round": local_rnd,
                        "passed": passed,
                        "wall_ms": round(gw * 1000, 1),
                        "reached": ((vdata.get("stage_progress") or {}).get("reached") or {}).get("stage"),
                    })
                    if passed:
                        st_ok = True
                        break
                    fb = format_gate_feedback(vdata, require_improved=False, stall_count=0)
                    cur_code = (trial_dir / rel_path).read_text("utf-8", errors="ignore")[:4500]
                    prompt = (
                        f"{base_prompt}\n\nYour previous `{rel_path}`:\n{cur_code}\n\n"
                        f"=== SPAWN LINK GATE ({st_name} Attempt {local_rnd}) ===\n{fb}\n\n"
                        f"Fix every issue in `{rel_path}` and output the complete updated file."
                    )
                    prev_v = cur_v

                # Lock this link's hash before moving to next link
                locked_hashes[rel_path] = hashlib.sha256((trial_dir / rel_path).read_bytes()).hexdigest()
                if not st_ok:
                    all_stages_passed = False

            gate_accepted = all_stages_passed

        # Evaluate ALL arms with the exact same hidden holdout & code-health & paired_ab ruler
        eval_res = evaluate_final(trial_dir, task_id, prod_files, cargo_target)

    finally:
        if trial_dir.exists():
            shutil.rmtree(trial_dir, ignore_errors=True)

    rec = {
        "trial_id": trial_id,
        "model": model,
        "task_id": task_id,
        "arm": arm,
        "repeat": repeat,
        "gate_accepted": gate_accepted,
        "compiles": eval_res["compiles"],
        "holdout_passed": eval_res["holdout_passed"],
        "holdout_detail": eval_res["holdout_detail"],
        "code_health_clean": eval_res["code_health_clean"],
        "code_health_violations": eval_res["code_health_violations"],
        "code_health_signals": eval_res["code_health_signals"],
        "code_health_raw": eval_res["code_health_raw"],
        "clippy_warnings": eval_res["clippy_warnings"],
        "prod_loc": eval_res["prod_loc"],
        "perf": eval_res["perf"],
        "llm_calls": llm_calls,
        "input_tokens": in_toks,
        "output_tokens": out_toks,
        "cost_usd": round(cost_usd, 6),
        "llm_wall_s": round(llm_wall_s, 2),
        "gate_wall_s": round(gate_wall_s, 2),
        "total_wall_s": round(time.monotonic() - t_start, 2),
        "stage_funnel": stage_funnel,
        "errors": errors,
    }
    with WRITE_LOCK:
        with open(RESULTS_FILE, "a", encoding="utf-8") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    return rec


def main() -> None:
    global WORK_ROOT, RUST_TEMPLATE, TARGET_POOL_ROOT, RUNS_TMP, RESULTS_FILE
    ap = argparse.ArgumentParser(description="Spawn multi-arm Verify benchmark runner")
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--repeats", type=int, default=2)
    ap.add_argument("--models", nargs="+", default=["model_api/seed-serving-dev-test-20261128"])
    ap.add_argument("--work-root", default=str(WORK_ROOT))
    ap.add_argument("--results-file", default="")
    ap.add_argument("--spawn-gate", default="")
    ap.add_argument("--claude-bin", default="")
    ap.add_argument("--codex-bin", default="")
    ap.add_argument("--only-smoke", action="store_true")
    args = ap.parse_args()

    WORK_ROOT = pathlib.Path(args.work_root)
    RUST_TEMPLATE = str(WORK_ROOT / "rust_template")
    TARGET_POOL_ROOT = str(WORK_ROOT / "targets")
    RUNS_TMP = str(WORK_ROOT / "runs")
    RESULTS_FILE = args.results_file or str(WORK_ROOT / "results.jsonl")

    resolve_binaries(args.spawn_gate or None, args.claude_bin or None, args.codex_bin or None)
    assert SPAWN_GATE, "spawn-gate binary not found; pass --spawn-gate or set SPAWN_GATE_BIN"
    assert pathlib.Path(CHECK_HEALTH_SRC).exists(), f"check-code-health.py not found at {CHECK_HEALTH_SRC}"

    pathlib.Path(RUNS_TMP).mkdir(parents=True, exist_ok=True)
    pathlib.Path(RESULTS_FILE).parent.mkdir(parents=True, exist_ok=True)
    ensure_rust_pool(args.workers)

    done: set[str] = set()
    if pathlib.Path(RESULTS_FILE).exists():
        for line in pathlib.Path(RESULTS_FILE).read_text("utf-8").splitlines():
            if line.strip():
                try:
                    done.add(json.loads(line)["trial_id"])
                except Exception:
                    pass

    single_tasks = ["rust_adt_ledger", "rust_perf_fold", "py_perf_scanner"]
    chain_tasks = ["chain_rust_merkle", "chain_py_ab_engine"]

    plan: list[tuple[str, str, str, int]] = []
    if args.only_smoke:
        plan = [
            (args.models[0], "rust_adt_ledger", "spawn_cascaded", 1),
            (args.models[0], "py_perf_scanner", "spawn_cascaded", 1),
            (args.models[0], "chain_rust_merkle", "chained_modular", 1),
        ]
    else:
        # Interleave models & tasks so per-model semaphores run at 100% utilization!
        per_model_plans: list[list[tuple[str, str, str, int]]] = []
        for m in args.models:
            mp: list[tuple[str, str, str, int]] = []
            for r in range(1, args.repeats + 1):
                for t in single_tasks:
                    for arm in ("no_verify", "binary_end", "spawn_cascaded"):
                        mp.append((m, t, arm, r))
                for t in chain_tasks:
                    for arm in ("no_verify", "binary_end", "spawn_cascaded", "chained_modular"):
                        mp.append((m, t, arm, r))
            per_model_plans.append(mp)
        max_len = max((len(x) for x in per_model_plans), default=0)
        for i in range(max_len):
            for mp in per_model_plans:
                if i < len(mp):
                    plan.append(mp[i])

    pending = [
        item for item in plan
        if f"{item[0].replace('/', '_')}__{item[1]}__{item[2]}__r{item[3]}" not in done
    ]
    print(f"Total plan={len(plan)} already_done={len(done)} pending={len(pending)} workers={args.workers}", flush=True)
    if not pending:
        return

    slot_q: queue.Queue[int] = queue.Queue()
    for i in range(args.workers):
        slot_q.put(i)

    def worker(item: tuple[str, str, str, int]) -> dict[str, Any]:
        slot = slot_q.get()
        try:
            return run_single_trial(slot, *item)
        finally:
            slot_q.put(slot)

    completed = 0
    t0 = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as ex:
        futs = {ex.submit(worker, item): item for item in pending}
        for fut in concurrent.futures.as_completed(futs):
            item = futs[fut]
            try:
                rec = fut.result()
                completed += 1
                spd = rec["perf"].get("speedup")
                spd_s = f" spd={spd}x" if spd else ""
                print(
                    f"[{completed}/{len(pending)}] {rec['model'].split('/')[-1]:22s} "
                    f"{rec['task_id']:18s} {rec['arm']:15s} r{rec['repeat']} | "
                    f"holdout={int(rec['holdout_passed'])} health={int(rec['code_health_clean'])}(v={rec['code_health_violations']}) "
                    f"clippy={rec['clippy_warnings']} loc={rec['prod_loc']}{spd_s} "
                    f"calls={rec['llm_calls']} ${rec['cost_usd']:.3f} {rec['total_wall_s']:.1f}s",
                    flush=True,
                )
            except Exception as exc:
                completed += 1
                print(f"[{completed}/{len(pending)}] ERROR on {item}: {exc}", flush=True)
    print(f"ALL DONE in {time.monotonic() - t0:.1f}s -> {RESULTS_FILE}", flush=True)


if __name__ == "__main__":
    main()
