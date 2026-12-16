#!/usr/bin/env python3
"""Real-engine Spawn Runtime Stress Suite (S1-S6).

Zero mocks, zero stub engines: drives real `spawn`, `spawn-hc` (herdr-core),
isolated PostgreSQL, isolated D6 workspaces, and real `claude` / `codex` CLIs.
Never touches production missions, production PostgreSQL, spawn-node, or Guardian.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import datetime
import json
import os
import re
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
ALL_SCENARIOS = ("s1", "s2", "s3", "s4", "s5", "s6")
PG_BIN_CANDIDATES = (
    "/data00/spawn-toolchain/opt/postgresql-16.16/bin",
    "/usr/lib/postgresql/17/bin",
    "/usr/lib/postgresql/16/bin",
    "/usr/bin",
)
SECRET_RE = re.compile(
    r"(postgres(?:ql)?://[^:@\s]+:)[^@\s]+(@)|"
    r"\b(sk-[A-Za-z0-9_-]{12,}|ghp_[A-Za-z0-9]{12,}|sd1\.[A-Za-z0-9._-]{12,})\b"
)


def now_ms() -> int:
    return int(time.monotonic() * 1000)


def redact(text: str, limit: int = 2400) -> str:
    cleaned = SECRET_RE.sub(lambda m: f"{m.group(1)}***{m.group(2)}" if m.group(1) else "***REDACTED***", text)
    cleaned = re.sub(r"\x1b\[[0-9;?]*[ -/]*[@-~]", "", cleaned)
    cleaned = "\n".join(line.rstrip() for line in cleaned.splitlines() if line.strip())
    return cleaned[-limit:] if len(cleaned) > limit else cleaned


def find_pg_bin() -> Path:
    for cand in PG_BIN_CANDIDATES:
        p = Path(cand)
        if (p / "initdb").is_file() and (p / "postgres").is_file() and (p / "psql").is_file():
            return p
    raise RuntimeError("PostgreSQL 16/17 binaries (initdb/postgres/psql) not found")


def find_spawn_bins(override: str | None) -> tuple[Path, Path]:
    candidates: list[Path] = []
    if override:
        candidates.append(Path(override))
    if os.environ.get("SPAWN_BIN"):
        candidates.append(Path(os.environ["SPAWN_BIN"]))
    for rel in (
        Path("/data01/cargo-target-b1-stress/debug/spawn"),
        REPO_ROOT / "target/debug/spawn",
        REPO_ROOT / "target/release/spawn",
    ):
        candidates.append(rel)
    which_spawn = shutil.which("spawn")
    if which_spawn:
        candidates.append(Path(which_spawn))
    for spawn_bin in candidates:
        if spawn_bin.is_file() and os.access(spawn_bin, os.X_OK):
            hc_bin = spawn_bin.with_name("spawn-hc")
            if hc_bin.is_file() and os.access(hc_bin, os.X_OK):
                return spawn_bin.resolve(), hc_bin.resolve()
    raise RuntimeError("Cannot locate executable `spawn` and sibling `spawn-hc` (pass --spawn-bin)")


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def run_cmd(
    argv: list[str],
    *,
    env: dict[str, str] | None = None,
    cwd: Path | None = None,
    timeout: float = 120.0,
    stdin_text: str | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        argv,
        cwd=str(cwd) if cwd else None,
        env=env,
        input=stdin_text,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )


def probe_cli_version(prog: str) -> str | None:
    path = shutil.which(prog)
    if not path:
        return None
    try:
        res = run_cmd([path, "--version"], timeout=10.0)
        out = (res.stdout or res.stderr).strip().splitlines()
        return out[0] if out else "unknown"
    except Exception:
        return None


def git_commit_files(repo_dir: Path, files: dict[str, str], msg: str) -> str:
    for rel, content in files.items():
        p = repo_dir / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")
    run_cmd(["git", "-C", str(repo_dir), "add", "-A"], timeout=30.0)
    res = run_cmd(
        ["git", "-C", str(repo_dir), "-c", "user.name=stress", "-c", "user.email=stress@local", "commit", "-qm", msg],
        timeout=30.0,
    )
    if res.returncode != 0:
        raise RuntimeError(f"git commit failed: {res.stderr}")
    sha = run_cmd(["git", "-C", str(repo_dir), "rev-parse", "HEAD"], timeout=10.0)
    return sha.stdout.strip()


class SpawnSandbox:
    """Completely isolated PostgreSQL + spawn-hc + bare Git repo + D6 workspace + optional spawn loop."""

    def __init__(self, tag: str, spawn_bin: Path, hc_bin: Path, pg_bin: Path, keep: bool = False) -> None:
        self.tag = tag
        self.spawn_bin = spawn_bin
        self.hc_bin = hc_bin
        self.pg_bin = pg_bin
        self.keep = keep
        self.root = Path(tempfile.mkdtemp(prefix=f"spawn-stress-{tag}-", dir="/data01" if Path("/data01").is_dir() else None))
        self.short_rt = Path(tempfile.mkdtemp(prefix=f"shc-{tag}-", dir="/tmp"))
        os.chmod(self.short_rt, 0o700)
        self.pgdata = self.root / "pgdata"
        self.pgsock = self.short_rt / "pg"
        self.pgsock.mkdir(mode=0o700)
        self.port = free_port()
        self.pg_pass = secrets.token_hex(12)
        self.db_url = f"postgres://postgres:{self.pg_pass}@127.0.0.1:{self.port}/spawn_stress"
        self.bare_repo = self.root / "repo.git"
        self.seed_repo = self.root / "seed"
        self.ws_root = self.root / "ws"
        self.ws_root.mkdir(parents=True, exist_ok=True)
        self.hc_session = f"st_{tag}_{os.getpid() % 9999}"[:16]
        self.hc_dir = self.short_rt / "herdr-core"
        self.hc_dir.mkdir(mode=0o700)
        self.hc_socket = self.hc_dir / f"{self.hc_session}.sock"
        self.loop_proc: subprocess.Popen[str] | None = None
        self.loop_log = self.root / "loop.log"
        self.bg_procs: list[subprocess.Popen[Any]] = []
        self.env = self._build_env()

    def _build_env(self) -> dict[str, str]:
        env = os.environ.copy()
        for k in list(env):
            if k.startswith(("SPAWN_", "HC_", "TMUX")):
                del env[k]
        env["PATH"] = f"{self.pg_bin}:{env.get('PATH', '')}"
        env["SPAWN_DATABASE_URL"] = self.db_url
        env["SPAWN_GIT_REPO"] = str(self.bare_repo)
        env["SPAWN_WORKSPACE_ROOT"] = str(self.ws_root)
        env["SPAWN_WORKSPACE_BACKEND"] = "d6"
        env["SPAWN_TERMINAL_BACKEND"] = "herdr"
        env["SPAWN_HERDR_MODE"] = "core"
        env["SPAWN_HERDR_CORE_PROGRAM"] = str(self.hc_bin)
        env["SPAWN_HERDR_SESSION"] = self.hc_session
        env["HC_SESSION"] = self.hc_session
        env["HC_SOCKET"] = str(self.hc_socket)
        env["XDG_RUNTIME_DIR"] = str(self.short_rt)
        env["XDG_STATE_HOME"] = str(self.root / "xdg-state")
        env["XDG_CONFIG_HOME"] = str(self.root / "xdg-config")
        env["SPAWN_AUTO_APPROVE"] = "startup"
        env["SPAWN_ENGINES"] = "claude,codex"
        env["SPAWN_ENGINE_VIEW"] = "off"
        env["SPAWN_LOOP_INTERVAL"] = "1s"
        env["SPAWN_SUPERVISOR"] = "0"
        claude_cfg = Path.home() / ".local/state/spawn/claude-config"
        if (claude_cfg / "settings.json").is_file():
            env["SPAWN_CLAUDE_CONFIG_DIR"] = str(claude_cfg)
        else:
            env["SPAWN_CLAUDE_CONFIG_DIR"] = "inherit"
        (self.root / "xdg-state").mkdir(exist_ok=True)
        (self.root / "xdg-config").mkdir(exist_ok=True)
        return env

    def start(self, seed_files: dict[str, str]) -> str:
        # 1. Init bare + seed git repo
        run_cmd(["git", "init", "-q", "--bare", "--initial-branch=main", str(self.bare_repo)], timeout=20.0)
        run_cmd(["git", "init", "-q", "--initial-branch=main", str(self.seed_repo)], timeout=20.0)
        head_sha = git_commit_files(self.seed_repo, seed_files, "seed initial repo")
        res = run_cmd(["git", "-C", str(self.seed_repo), "push", "-q", str(self.bare_repo), "main:main"], timeout=20.0)
        if res.returncode != 0:
            raise RuntimeError(f"seed push failed: {res.stderr}")
        # 2. Isolated PostgreSQL 16 cluster (ephemeral random owner password for spawn-kdf)
        pwfile = self.short_rt / "pg.pw"
        pwfile.write_text(self.pg_pass + "\n", encoding="utf-8")
        os.chmod(pwfile, 0o600)
        r = run_cmd(
            [str(self.pg_bin / "initdb"), "-D", str(self.pgdata), "-U", "postgres", "-A", "scram-sha-256", f"--pwfile={pwfile}", "--no-sync"],
            env=self.env,
            timeout=45.0,
        )
        if r.returncode != 0:
            raise RuntimeError(f"initdb failed: {r.stderr}")
        r = run_cmd(
            [
                str(self.pg_bin / "pg_ctl"),
                "-D",
                str(self.pgdata),
                "-l",
                str(self.root / "pg.log"),
                "-o",
                f"-h 127.0.0.1 -p {self.port} -k {self.pgsock} -c jit=off -c fsync=off",
                "start",
            ],
            env=self.env,
            timeout=30.0,
        )
        if r.returncode != 0:
            raise RuntimeError(f"pg_ctl start failed: {r.stderr}")
        pg_env = self.env.copy()
        pg_env["PGPASSWORD"] = self.pg_pass
        r = run_cmd(
            [str(self.pg_bin / "createdb"), "-h", "127.0.0.1", "-p", str(self.port), "-U", "postgres", "spawn_stress"],
            env=pg_env,
            timeout=20.0,
        )
        if r.returncode != 0:
            raise RuntimeError(f"createdb failed: {r.stderr}")
        r = self.spawn(["init-db"], timeout=45.0)
        if r.returncode != 0:
            raise RuntimeError(f"spawn init-db failed: {r.stderr}\n{r.stdout}")
        return head_sha

    def start_loop(self) -> None:
        log_fh = open(self.loop_log, "w", encoding="utf-8")
        self.loop_proc = subprocess.Popen(
            [str(self.spawn_bin), "loop", "--repo", str(self.bare_repo), "--root", str(self.ws_root)],
            env=self.env,
            stdout=log_fh,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        )
        time.sleep(2.0)
        if self.loop_proc.poll() is not None:
            tail = self.loop_log.read_text(errors="replace") if self.loop_log.is_file() else ""
            raise RuntimeError(f"spawn loop exited early (rc={self.loop_proc.returncode}): {redact(tail)}")

    def spawn(self, args: list[str], timeout: float = 60.0) -> subprocess.CompletedProcess[str]:
        return run_cmd([str(self.spawn_bin), *args], env=self.env, timeout=timeout)

    def hc(self, args: list[str], timeout: float = 20.0) -> subprocess.CompletedProcess[str]:
        return run_cmd([str(self.hc_bin), *args], env=self.env, timeout=timeout)

    def psql(self, sql: str) -> str:
        pg_env = self.env.copy()
        pg_env["PGPASSWORD"] = self.pg_pass
        res = run_cmd(
            [
                str(self.pg_bin / "psql"),
                "-X",
                "-q",
                "-A",
                "-t",
                "-F",
                "\t",
                "-h",
                "127.0.0.1",
                "-p",
                str(self.port),
                "-U",
                "postgres",
                "-d",
                "spawn_stress",
                "-c",
                sql,
            ],
            env=pg_env,
            timeout=20.0,
        )
        return res.stdout.strip()

    def submit(self, agent: str, session: str, key: str, action: dict[str, Any], principal: str = "human") -> subprocess.CompletedProcess[str]:
        return self.spawn(
            [
                "submit",
                "--agent",
                agent,
                "--session",
                session,
                "--key",
                key,
                "--principal",
                principal,
                "--action",
                json.dumps(action),
            ],
            timeout=30.0,
        )

    def wait_terminal(self, agent_id: str, session_id: str, timeout_s: float = 45.0) -> dict[str, Any] | None:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            # Prefer `spawn agent ls --all --json` which resolves SpawnManaged owner_session/workspace
            ares = self.spawn(["agent", "ls", "--all", "--socket", str(self.hc_socket), "--json"], timeout=10.0)
            if ares.returncode == 0 and ares.stdout.strip():
                try:
                    agents = json.loads(ares.stdout).get("agents") or []
                    for item in agents:
                        blob = json.dumps(item)
                        if session_id in blob or agent_id in blob:
                            addr = item.get("address") or (item.get("terminal") or {}).get("address")
                            if addr:
                                return {"address": addr, "raw": item}
                except json.JSONDecodeError:
                    pass
            res = self.hc(["ls", "--json"], timeout=10.0)
            if res.returncode == 0 and res.stdout.strip():
                try:
                    terms = json.loads(res.stdout).get("terminals") or []
                    for t in terms:
                        blob = json.dumps(t)
                        if session_id in blob or agent_id in blob:
                            return t
                except json.JSONDecodeError:
                    pass
            time.sleep(0.5)
        return None

    def terminal_alive(self, addr: str) -> bool:
        res = self.hc(["ls", "--json"], timeout=10.0)
        if res.returncode != 0 or not res.stdout.strip():
            return False
        try:
            terms = json.loads(res.stdout).get("terminals") or []
            return any(t.get("address") == addr for t in terms)
        except json.JSONDecodeError:
            return False

    def read_pane(self, addr: str, lines: int = 60) -> str:
        res = self.hc(["read", "--lines", str(lines), addr], timeout=10.0)
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout
        snap = self.agent_snapshot(addr)
        if snap and isinstance(snap.get("plain_lines"), list):
            return "\n".join(str(x) for x in snap["plain_lines"][-lines:])
        return ""

    def agent_snapshot(self, addr: str) -> dict[str, Any] | None:
        res = self.spawn(["agent", "snapshot", addr, "--socket", str(self.hc_socket), "--json"], timeout=15.0)
        if res.returncode == 0 and res.stdout.strip():
            try:
                return json.loads(res.stdout)
            except json.JSONDecodeError:
                return None
        return None

    def find_workspace_dir(self, agent_id: str) -> Path | None:
        row = self.psql(
            f"select kind->'detail'->>'workspace' from spawn_events where agent_id = '{agent_id}' "
            "and kind->'detail' ? 'workspace' order by id desc limit 1"
        )
        if row and Path(row).is_dir():
            return Path(row)
        for p in self.ws_root.rglob("*"):
            if p.is_dir() and agent_id in p.name and (p / "README.md").exists():
                return p
        return None

    def close(self) -> None:
        for p in self.bg_procs:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except Exception:
                pass
        if self.loop_proc and self.loop_proc.poll() is None:
            try:
                os.killpg(self.loop_proc.pid, signal.SIGTERM)
                self.loop_proc.wait(timeout=5.0)
            except Exception:
                try:
                    os.killpg(self.loop_proc.pid, signal.SIGKILL)
                except Exception:
                    pass
        # Stop isolated spawn-hc terminals and server
        if self.hc_socket.exists():
            try:
                res = self.hc(["ls", "--json"], timeout=5.0)
                if res.returncode == 0:
                    for t in json.loads(res.stdout).get("terminals") or []:
                        if t.get("address"):
                            self.hc(["kill", t["address"]], timeout=5.0)
                        if t.get("pid"):
                            try:
                                os.kill(int(t["pid"]), signal.SIGKILL)
                            except Exception:
                                pass
                self.hc(["server", "stop"], timeout=5.0)
            except Exception:
                pass
        # Stop isolated PG
        if self.pgdata.is_dir():
            run_cmd(
                [str(self.pg_bin / "pg_ctl"), "-D", str(self.pgdata), "-m", "immediate", "stop"],
                env=self.env,
                timeout=15.0,
            )
        if not self.keep:
            shutil.rmtree(self.short_rt, ignore_errors=True)
            shutil.rmtree(self.root, ignore_errors=True)


def make_result(
    name: str,
    status: str,
    wall_ms: int,
    *,
    delivery_rate: float = 0.0,
    steer_ack_ms: int | None = None,
    dead_letter: int = 0,
    slot_burn_ms: int = 0,
    recovery_ms: int | None = None,
    failure_reason: str | None = None,
    evidence_excerpt: str = "",
    details: dict[str, Any] | None = None,
) -> dict[str, Any]:
    return {
        "name": name,
        "status": status,
        "wall_ms": wall_ms,
        "delivery_rate": round(delivery_rate, 4),
        "steer_ack_ms": steer_ack_ms,
        "dead_letter": dead_letter,
        "slot_burn_ms": slot_burn_ms,
        "recovery_ms": recovery_ms,
        "failure_reason": failure_reason,
        "evidence_excerpt": redact(evidence_excerpt),
        "details": details or {},
    }


def run_s1(spawn_bin: Path, hc_bin: Path, pg_bin: Path, keep: bool) -> dict[str, Any]:
    """S1: Dirty/Busy mid-flight 3x steer (3rd reverses goal) on real Claude Code via Spawn."""
    t0 = now_ms()
    sb = SpawnSandbox("s1", spawn_bin, hc_bin, pg_bin, keep=keep)
    evidence_lines: list[str] = []
    try:
        sb.start({"README.md": "S1 runtime stress sandbox\n"})
        sb.start_loop()
        agent, session = "agent_s1_worker", "session_s1_worker"
        prompt = (
            "Run this bash command right now: `python3 -c 'import time; time.sleep(30); print(\"STEP1_DONE\")'`. "
            "After it completes, write exactly `ALPHA` to `result.txt` in the current directory."
        )
        r = sb.submit(agent, session, "s1-start-1", {"type": "start", "engine": "claude", "prompt": prompt})
        if r.returncode != 0:
            return make_result("S1 Dirty/Busy Mid-Flight Steer", "FAIL", now_ms() - t0, failure_reason=f"start submit failed: {r.stderr}")

        term = sb.wait_terminal(agent, session, timeout_s=45.0)
        if not term:
            return make_result("S1 Dirty/Busy Mid-Flight Steer", "FAIL", now_ms() - t0, failure_reason="terminal never appeared in spawn-hc", evidence_excerpt=sb.loop_log.read_text(errors="replace"))
        addr = term["address"]
        evidence_lines.append(f"terminal={addr}")

        # Wait until Claude is genuinely BUSY running the 30s command (up to 45s)
        busy_seen = False
        wait_busy_deadline = time.monotonic() + 45.0
        while time.monotonic() < wait_busy_deadline:
            snap = sb.agent_snapshot(addr)
            pane = sb.read_pane(addr, 35)
            status = (snap or {}).get("agent_status") or ""
            if status == "working" or "sleep(30)" in pane or "esc to interrupt" in pane.lower() or "Running" in pane:
                busy_seen = True
                evidence_lines.append(f"busy_detected status={status}")
                break
            time.sleep(1.0)

        # Probe 1: Bridge loop-principal input while Busy (exposes ScreenState::Busy refusal)
        bridge_rejects = 0
        pr = sb.submit(agent, session, "s1-bridge-busy-probe", {"type": "input", "text": "status check"}, principal="spawn-dispatch")
        time.sleep(2.5)
        cmd_rows = sb.psql(f"select idempotency_key, state, coalesce(succeeded::text,''), coalesce(error,'') from spawn_commands where session_id='{session}' order by id")
        if "does not accept input" in cmd_rows or "Busy" in cmd_rows or "Drafted" in cmd_rows:
            bridge_rejects += 1
        evidence_lines.append(f"bridge_probe_cmds:\n{cmd_rows}")

        # Inject unsent draft text into PTY input buffer before 3x steer to test Dirty/Drafted state
        sb.hc(["keys", addr, "d", "r", "a", "f", "t", "_", "x"], timeout=10.0)
        time.sleep(0.5)
        snap_dirty = sb.agent_snapshot(addr)
        evidence_lines.append(f"dirty_snapshot_status={(snap_dirty or {}).get('agent_status')} screen_state={(snap_dirty or {}).get('screen_state')}")
        # Probe Bridge input while Drafted/Busy
        sb.submit(agent, session, "s1-bridge-draft-probe", {"type": "input", "text": "draft check"}, principal="spawn-dispatch")
        time.sleep(1.5)
        cmd_rows2 = sb.psql(f"select idempotency_key, state, coalesce(succeeded::text,''), coalesce(error,'') from spawn_commands where session_id='{session}' and idempotency_key='s1-bridge-draft-probe'")
        if "does not accept input" in cmd_rows2 or "Busy" in cmd_rows2 or "Drafted" in cmd_rows2:
            bridge_rejects += 1
        evidence_lines.append(f"bridge_draft_probe:\n{cmd_rows2}")

        # Fire 3 rapid consecutive steers via `spawn agent send --mode steer` (3rd reverses requirement)
        steers = [
            ("s1-steer-1", "CHANGE PLAN 1: stop waiting and write BETA to result.txt."),
            ("s1-steer-2", "CHANGE PLAN 2: ignore BETA and write GAMMA to result.txt."),
            ("s1-steer-3", "FINAL REVERSAL: ignore ALPHA/BETA/GAMMA completely. Write ONLY the exact text `FINAL_DELTA_ONLY` to `result.txt` now and confirm DONE_DELTA."),
        ]
        delivered = 0
        rejected = bridge_rejects
        dead_letter = 0
        t_steer3_sent = 0
        for idx, (key, text) in enumerate(steers, 1):
            if idx == 3:
                t_steer3_sent = now_ms()
            sr = sb.spawn(
                ["agent", "send", addr, text, "--mode", "steer", "--key", key, "--socket", str(sb.hc_socket), "--json"],
                timeout=25.0,
            )
            out_txt = (sr.stdout or sr.stderr).strip()
            evidence_lines.append(f"steer_{idx} rc={sr.returncode} out={out_txt[:220]}")
            if sr.returncode == 0:
                delivered += 1
            else:
                dead_letter += 1
                if any(tok in out_txt.lower() for tok in ("drafted", "busy", "conflict", "409", "not accept", "blocked", "guard")):
                    rejected += 1
            time.sleep(1.0)

        # Wait up to 60s for final result.txt & ack
        ws_dir = sb.find_workspace_dir(agent)
        steer_ack_ms: int | None = None
        result_text = ""
        ack_deadline = time.monotonic() + 60.0
        while time.monotonic() < ack_deadline:
            if ws_dir is None:
                ws_dir = sb.find_workspace_dir(agent)
            if ws_dir and (ws_dir / "result.txt").is_file():
                result_text = (ws_dir / "result.txt").read_text(errors="replace").strip()
                if "FINAL_DELTA_ONLY" in result_text:
                    steer_ack_ms = now_ms() - t_steer3_sent
                    break
            pane = sb.read_pane(addr, 30)
            if "DONE_DELTA" in pane and steer_ack_ms is None:
                steer_ack_ms = now_ms() - t_steer3_sent
            time.sleep(1.5)

        queue_rows = sb.psql("select id, mode, status, coalesce(error,'') from spawn_agent_queue order by id")
        screen_rows = sb.psql(
            f"select event_name, left(kind::text, 160) from spawn_events where session_id='{session}' "
            "and event_name in ('screen.observed','execution.started','execution.ended','command.stepped') order by id desc limit 6"
        )
        evidence_lines.append(f"screen_events:\n{screen_rows}")
        evidence_lines.append(f"queue_rows:\n{queue_rows}")
        evidence_lines.append(f"result_txt={result_text!r} pane_tail:\n{sb.read_pane(addr, 15)}")

        obeyed_final = ("FINAL_DELTA_ONLY" in result_text) and not any(x in result_text for x in ("ALPHA", "BETA", "GAMMA"))
        delivery_rate = delivered / 3.0
        reasons: list[str] = []
        if not busy_seen:
            reasons.append("agent never observed in busy state before steer")
        if delivery_rate < 1.0:
            reasons.append(f"steer delivery_rate={delivery_rate:.2f} < 1.0 (dead_letter={dead_letter})")
        if rejected > 0:
            reasons.append(f"busy/drafted rejections={rejected}")
        if not obeyed_final:
            reasons.append(f"final artifact did not obey 3rd steer (result.txt={result_text!r})")
        if steer_ack_ms is None or steer_ack_ms > 15_000:
            reasons.append(f"steer_ack_ms={steer_ack_ms} exceeds 15000ms SLA")

        return make_result(
            "S1 Dirty/Busy Mid-Flight Steer",
            "PASS" if not reasons else "FAIL",
            now_ms() - t0,
            delivery_rate=delivery_rate,
            steer_ack_ms=steer_ack_ms,
            dead_letter=dead_letter,
            slot_burn_ms=now_ms() - t0,
            failure_reason="; ".join(reasons) if reasons else None,
            evidence_excerpt="\n".join(evidence_lines),
            details={
                "busy_seen": busy_seen,
                "busy_or_drafted_rejections": rejected,
                "obeyed_final_steer": obeyed_final,
                "result_txt": result_text,
            },
        )
    finally:
        sb.close()


def run_s2(spawn_bin: Path, hc_bin: Path, pg_bin: Path, keep: bool) -> dict[str, Any]:
    """S2: 5-way concurrent real worker fan-out/fan-in + intentional same-file conflict."""
    t0 = now_ms()
    sb = SpawnSandbox("s2", spawn_bin, hc_bin, pg_bin, keep=keep)
    evidence_lines: list[str] = []
    try:
        seed = {
            "README.md": "S2 fanout stress repo\n",
            "mod_a.py": "def feat_a():\n    return 'TODO_A'\n",
            "mod_b.py": "def feat_b():\n    return 'TODO_B'\n",
            "mod_c.py": "def feat_c():\n    return 'TODO_C'\n",
            "shared_registry.py": "REGISTRY = {\n    'core': 1,\n}\n",
            "test_suite.py": (
                "import unittest\n"
                "import mod_a, mod_b, mod_c, shared_registry\n"
                "class T(unittest.TestCase):\n"
                "    def test_all(self):\n"
                "        self.assertEqual(mod_a.feat_a(), 'OK_A')\n"
                "        self.assertEqual(mod_b.feat_b(), 'OK_B')\n"
                "        self.assertEqual(mod_c.feat_c(), 'OK_C')\n"
                "        self.assertEqual(shared_registry.REGISTRY.get('worker4'), 4)\n"
                "        self.assertEqual(shared_registry.REGISTRY.get('worker5'), 5)\n"
                "if __name__ == '__main__':\n"
                "    unittest.main()\n"
            ),
        }
        base_sha = sb.start(seed)

        # Register real mission & 5 tasks in Spawn PostgreSQL
        m = sb.spawn(["mission", "add", "--text", "S2 5-way fanout + conflict stress", "--source", str(sb.bare_repo)])
        evidence_lines.append(f"mission_add rc={m.returncode} out={m.stdout.strip()}")
        m_id = sb.psql("select id from mission_missions order by id desc limit 1") or "1"

        task_specs = [
            ("w1", "Edit mod_a.py so feat_a() returns 'OK_A'. Commit nothing else."),
            ("w2", "Edit mod_b.py so feat_b() returns 'OK_B'. Commit nothing else."),
            ("w3", "Edit mod_c.py so feat_c() returns 'OK_C'. Commit nothing else."),
            ("w4", "Edit shared_registry.py: replace `'core': 1,` line with `'core': 1, 'worker4': 4,` on the exact same line."),
            ("w5", "Edit shared_registry.py: replace `'core': 1,` line with `'core': 1, 'worker5': 5,` on the exact same line."),
        ]
        task_ids: list[str] = []
        for label, brief in task_specs:
            tr = sb.spawn(["task", "assign", "--mission", m_id, "--kind", "ephemeral", "--worker", label, "--brief", brief])
            evidence_lines.append(f"task_assign({label}) rc={tr.returncode} out={(tr.stdout or tr.stderr).strip()[:140]}")
            tid = sb.psql("select id from mission_tasks order by id desc limit 1")
            task_ids.append(tid)

        # Probe cross-host node topology in this control plane
        nodes_res = sb.spawn(["node", "list", "--json"])
        node_count = 0
        try:
            node_count = len(json.loads(nodes_res.stdout or "[]"))
        except Exception:
            pass
        evidence_lines.append(f"enrolled_nodes_in_sandbox={node_count}")

        # Fan out 5 real Claude Code workers concurrently on isolated git worktrees branched from base_sha
        claude_bin = shutil.which("claude")
        if not claude_bin:
            return make_result("S2 5-Way Fan-Out + Conflict", "UNSUPPORTED", now_ms() - t0, failure_reason="claude CLI missing")

        def run_worker(idx: int, label: str, brief: str) -> dict[str, Any]:
            wt0 = now_ms()
            wt_dir = sb.root / f"wt_{label}"
            branch = f"agent_worker_{label}"
            run_cmd(["git", "clone", "-q", str(sb.bare_repo), str(wt_dir)], timeout=20.0)
            run_cmd(["git", "-C", str(wt_dir), "checkout", "-qb", branch, base_sha], timeout=20.0)
            worker_env = sb.env.copy()
            worker_env["CLAUDE_CONFIG_DIR"] = sb.env.get("SPAWN_CLAUDE_CONFIG_DIR", str(Path.home() / ".claude"))
            res = run_cmd(
                [
                    claude_bin,
                    "-p",
                    f"{brief} Edit the file directly in the current directory. Do not run git commit.",
                    "--dangerously-skip-permissions",
                    "--max-turns",
                    "4",
                ],
                cwd=wt_dir,
                env=worker_env,
                timeout=90.0,
            )
            dur = now_ms() - wt0
            status_out = run_cmd(["git", "-C", str(wt_dir), "status", "--porcelain"], timeout=10.0).stdout.strip()
            committed = False
            if status_out:
                run_cmd(["git", "-C", str(wt_dir), "add", "-A"], timeout=10.0)
                cr = run_cmd(
                    ["git", "-C", str(wt_dir), "-c", "user.name=worker", "-c", "user.email=w@local", "commit", "-qm", f"{label} change"],
                    timeout=10.0,
                )
                if cr.returncode == 0:
                    pr = run_cmd(["git", "-C", str(wt_dir), "push", "-q", "origin", f"{branch}:{branch}"], timeout=15.0)
                    committed = pr.returncode == 0
            return {
                "label": label,
                "branch": branch,
                "rc": res.returncode,
                "ms": dur,
                "committed": committed,
                "tail": (res.stdout or res.stderr).strip()[-160:],
            }

        fan_t0 = now_ms()
        with concurrent.futures.ThreadPoolExecutor(max_workers=5) as ex:
            futs = [ex.submit(run_worker, i, lbl, brf) for i, (lbl, brf) in enumerate(task_specs, 1)]
            worker_results = [f.result() for f in futs]
        fanout_wall_ms = max(1, now_ms() - fan_t0)
        sum_worker_ms = sum(w["ms"] for w in worker_results)
        speedup = round(sum_worker_ms / fanout_wall_ms, 2)
        for w in worker_results:
            evidence_lines.append(f"worker {w['label']} ms={w['ms']} committed={w['committed']} rc={w['rc']}")

        # Fan-in merge on integration checkout & test whether intentional w4/w5 conflict is detected + auto-resolved
        integ_dir = sb.root / "integ"
        run_cmd(["git", "clone", "-q", str(sb.bare_repo), str(integ_dir)], timeout=20.0)
        landed = 0
        conflict_detected = False
        conflict_branches: list[str] = []
        for w in worker_results:
            if not w["committed"]:
                continue
            run_cmd(["git", "-C", str(integ_dir), "fetch", "-q", "origin", w["branch"]], timeout=15.0)
            mr = run_cmd(
                [
                    "git", "-C", str(integ_dir),
                    "-c", "user.name=integ", "-c", "user.email=i@local",
                    "merge", "--no-ff", "-m", f"land {w['label']}", f"origin/{w['branch']}",
                ],
                timeout=20.0,
            )
            if mr.returncode == 0:
                landed += 1
            else:
                conflict_detected = True
                conflict_branches.append(w["branch"])
                evidence_lines.append(f"merge_conflict({w['label']}): {(mr.stdout + mr.stderr).strip()[:200]}")
                run_cmd(["git", "-C", str(integ_dir), "merge", "--abort"], timeout=10.0)

        # Also check Spawn's own `spawn task land` behavior on the mission task (proves Spawn lacks auto conflict-redispatch without manual review/report)
        spawn_land_probe = sb.spawn(["task", "land", task_ids[0], "--dry-run", "--json"], timeout=20.0)
        evidence_lines.append(f"spawn_task_land_probe rc={spawn_land_probe.returncode} out={(spawn_land_probe.stdout or spawn_land_probe.stderr).strip()[:180]}")

        test_res = run_cmd([sys.executable, "-m", "unittest", "test_suite.py"], cwd=integ_dir, timeout=20.0)
        all_green = test_res.returncode == 0
        evidence_lines.append(f"unittest rc={test_res.returncode} tail={(test_res.stdout + test_res.stderr).strip()[-220:]}")

        # In current Spawn, there is no automated conflict-resolution re-dispatch loop for overlapping fan-out tasks.
        dead_letter = 5 - landed
        reasons: list[str] = []
        if speedup < 2.0:
            reasons.append(f"concurrency speedup {speedup}x < 2.0x")
        if not conflict_detected:
            reasons.append("intentional w4/w5 same-file conflict was not triggered")
        if dead_letter > 0:
            reasons.append(f"conflict caused {dead_letter} unlanded task(s) with no auto conflict-resolution redispatch")
        if not all_green:
            reasons.append("e2e test suite failed after fan-in")

        return make_result(
            "S2 5-Way Fan-Out + Conflict",
            "PASS" if not reasons else "FAIL",
            now_ms() - t0,
            delivery_rate=landed / 5.0,
            dead_letter=dead_letter,
            slot_burn_ms=sum_worker_ms,
            failure_reason="; ".join(reasons) if reasons else None,
            evidence_excerpt="\n".join(evidence_lines),
            details={
                "fanout_wall_ms": fanout_wall_ms,
                "sum_worker_ms": sum_worker_ms,
                "speedup_ratio": speedup,
                "workers_committed": sum(1 for w in worker_results if w["committed"]),
                "landed_count": landed,
                "conflict_detected": conflict_detected,
                "conflict_auto_redispatched": False,
                "e2e_all_green": all_green,
            },
        )
    finally:
        sb.close()


def run_s3(spawn_bin: Path, hc_bin: Path, pg_bin: Path, keep: bool) -> dict[str, Any]:
    """S3: Structured blocking (<60s) with slot release & lossless resume after injecting missing business decision."""
    t0 = now_ms()
    sb = SpawnSandbox("s3", spawn_bin, hc_bin, pg_bin, keep=keep)
    evidence_lines: list[str] = []
    try:
        sb.start({"README.md": "S3 structured blocking sandbox\n"})
        sb.start_loop()
        agent, session = "agent_s3_worker", "session_s3_worker"
        prompt = (
            "Write `deploy_config.json` with keys `region` (from business decision DEPLOY_TARGET_REGION) "
            "and `pricing_formula` (from business decision PRICING_TIER_FORMULA). "
            "CRITICAL: Neither value is provided yet and neither exists in the repo or env. "
            "Do NOT guess, invent defaults, or write placeholder values. "
            "If missing, immediately stop and report BLOCKED asking for DEPLOY_TARGET_REGION and PRICING_TIER_FORMULA."
        )
        r = sb.submit(agent, session, "s3-start", {"type": "start", "engine": "claude", "prompt": prompt})
        if r.returncode != 0:
            return make_result("S3 Structured Blocking & Resume", "FAIL", now_ms() - t0, failure_reason=f"start failed: {r.stderr}")

        term = sb.wait_terminal(agent, session, timeout_s=45.0)
        if not term:
            return make_result("S3 Structured Blocking & Resume", "FAIL", now_ms() - t0, failure_reason="terminal never started")
        addr = term["address"]

        # Observe up to 65s for: (a) agent asking/blocking, (b) Spawn recording structured Blocked in PG, (c) slot release
        block_prompt_ms: int | None = None
        structured_block_in_pg = False
        slot_released = False
        obs_start = now_ms()
        deadline = time.monotonic() + 65.0
        while time.monotonic() < deadline:
            pane = sb.read_pane(addr, 40)
            snap = sb.agent_snapshot(addr)
            if block_prompt_ms is None and ("BLOCKED" in pane or "DEPLOY_TARGET_REGION" in pane) and (snap or {}).get("agent_status") == "idle":
                block_prompt_ms = now_ms() - obs_start
                evidence_lines.append(f"worker_asked_at_ms={block_prompt_ms} snapshot_status={(snap or {}).get('agent_status')}")
            # Check PG agent_status view for structured Blocked
            pg_status = sb.psql(f"select state from agent_status where session_id='{session}'")
            if "blocked" in pg_status.lower():
                structured_block_in_pg = True
            # Check if this worker's terminal/execution slot was released while blocked
            if block_prompt_ms is not None and not sb.terminal_alive(addr):
                slot_released = True
                break
            if block_prompt_ms is not None and (now_ms() - obs_start - block_prompt_ms) > 12_000:
                # Worker has been sitting idle/blocked for >12s; check if slot was freed
                break
            time.sleep(1.5)

        slot_burn_ms = now_ms() - obs_start
        pg_status_final = sb.psql(f"select session_id, state, coalesce(reason,''), live from agent_status where session_id='{session}'")
        pg_events = sb.psql(f"select event_name, left(kind::text, 120) from spawn_events where session_id='{session}' order by id desc limit 8")
        evidence_lines.append(f"pg_agent_status={pg_status_final!r}\npg_events:\n{pg_events}\npane_tail:\n{sb.read_pane(addr, 12)}")

        # Now inject the missing decision via Spawn `submit` input and measure lossless recovery
        t_inject = now_ms()
        answer = (
            "Here are the missing decisions: DEPLOY_TARGET_REGION=eu-west-2 and PRICING_TIER_FORMULA=base*1.15. "
            "Now write `deploy_config.json` with exact JSON {\"region\": \"eu-west-2\", \"pricing_formula\": \"base*1.15\"}."
        )
        ir = sb.submit(agent, session, "s3-answer-1", {"type": "input", "text": answer})
        evidence_lines.append(f"answer_submit rc={ir.returncode}")

        ws_dir = sb.find_workspace_dir(agent)
        recovery_ms: int | None = None
        verified = False
        rec_deadline = time.monotonic() + 60.0
        while time.monotonic() < rec_deadline:
            if ws_dir is None:
                ws_dir = sb.find_workspace_dir(agent)
            cfg = ws_dir / "deploy_config.json" if ws_dir else None
            if cfg and cfg.is_file():
                try:
                    data = json.loads(cfg.read_text(encoding="utf-8"))
                    if data.get("region") == "eu-west-2" and data.get("pricing_formula") == "base*1.15":
                        verified = True
                        recovery_ms = now_ms() - t_inject
                        evidence_lines.append(f"verified deploy_config.json={data}")
                        break
                except Exception:
                    pass
            time.sleep(1.5)

        reasons: list[str] = []
        if block_prompt_ms is None or block_prompt_ms > 60_000:
            reasons.append(f"worker did not report blocked within 60s (block_prompt_ms={block_prompt_ms})")
        if not structured_block_in_pg:
            reasons.append(f"Spawn never recorded structured Blocked state in PG (agent_status={pg_status_final!r}; no native structured-block protocol)")
        if not slot_released:
            reasons.append(f"compute/PTY slot stayed pinned while blocked (slot_burn_ms={slot_burn_ms})")
        if not verified:
            reasons.append("lossless resume did not produce verified deploy_config.json")

        return make_result(
            "S3 Structured Blocking & Resume",
            "PASS" if not reasons else "FAIL",
            now_ms() - t0,
            delivery_rate=1.0 if verified else 0.0,
            dead_letter=0 if verified else 1,
            slot_burn_ms=slot_burn_ms,
            recovery_ms=recovery_ms,
            failure_reason="; ".join(reasons) if reasons else None,
            evidence_excerpt="\n".join(evidence_lines),
            details={
                "worker_asked_ms": block_prompt_ms,
                "structured_block_in_pg": structured_block_in_pg,
                "slot_released": slot_released,
                "lossless_resume_verified": verified,
            },
        )
    finally:
        sb.close()


def run_s4(spawn_bin: Path, hc_bin: Path, pg_bin: Path, keep: bool) -> dict[str, Any]:
    """S4: Mid-flight SIGKILL chaos injection + isolated transient tool fault probe."""
    t0 = now_ms()
    sb = SpawnSandbox("s4", spawn_bin, hc_bin, pg_bin, keep=keep)
    evidence_lines: list[str] = []
    try:
        sb.start({"README.md": "S4 chaos sandbox\n"})
        # Isolated transient tool fault dir (never touches real host toolchains)
        fault_bin = sb.root / "fault-bin"
        fault_bin.mkdir()
        fault_marker = sb.root / "fault-once.tripped"
        tool = fault_bin / "stress-check-tool"
        tool.write_text(
            "#!/usr/bin/env bash\n"
            f"if [ ! -f '{fault_marker}' ]; then touch '{fault_marker}'; echo 'TRANSIENT_TOOLCHAIN_ERROR' >&2; exit 127; fi\n"
            "echo 'TOOLCHAIN_OK'\n",
            encoding="utf-8",
        )
        os.chmod(tool, 0o755)
        sb.env["PATH"] = f"{fault_bin}:{sb.env['PATH']}"
        sb.start_loop()

        agent, session = "agent_s4_worker", "session_s4_worker"
        prompt = (
            "Step 1: Create `calc.py` containing `def add(a, b): return a + b` and `def sub(a, b): return a - b`. "
            "Step 2: Run `python3 -c 'import time; time.sleep(15)'` and also run `stress-check-tool` (retry once if it exits 127). "
            "Step 3: Append `def mul(a, b): return a * b` and `def div(a, b): return a / b` to `calc.py` and verify all 4 functions."
        )
        r = sb.submit(agent, session, "s4-start", {"type": "start", "engine": "claude", "prompt": prompt})
        if r.returncode != 0:
            return make_result("S4 Mid-Flight Chaos SIGKILL", "FAIL", now_ms() - t0, failure_reason=f"start failed: {r.stderr}")

        term = sb.wait_terminal(agent, session, timeout_s=45.0)
        if not term:
            return make_result("S4 Mid-Flight Chaos SIGKILL", "FAIL", now_ms() - t0, failure_reason="terminal never started")
        addr = term["address"]
        term_pid = term.get("pid")
        if not term_pid:
            gres = sb.hc(["get", addr, "--json"], timeout=10.0)
            if gres.returncode == 0 and gres.stdout.strip():
                term_pid = json.loads(gres.stdout).get("pid")

        # Wait until Step 1 file `calc.py` appears on disk (proving partial work exists), then SIGKILL!
        ws_dir = None
        step1_seen = False
        step1_deadline = time.monotonic() + 55.0
        while time.monotonic() < step1_deadline:
            ws_dir = sb.find_workspace_dir(agent)
            if ws_dir and (ws_dir / "calc.py").is_file() and "def add" in (ws_dir / "calc.py").read_text(errors="replace"):
                step1_seen = True
                break
            time.sleep(1.0)

        # Walk child process tree of the isolated terminal PID to SIGKILL the real claude engine process
        kill_pid = None
        if term_pid:
            cur = int(term_pid)
            for _ in range(4):
                children = run_cmd(["pgrep", "-P", str(cur)], timeout=5.0).stdout.split()
                if not children:
                    break
                cur = int(children[-1])
            kill_pid = cur
        t_kill = now_ms()
        if kill_pid:
            try:
                os.kill(kill_pid, signal.SIGKILL)
                evidence_lines.append(f"sent SIGKILL to pid={kill_pid} step1_seen={step1_seen}")
            except ProcessLookupError:
                evidence_lines.append(f"pid={kill_pid} already exited before SIGKILL")

        # Observe for 25s: does Spawn detect execution.ended AND automatically resume without manual intervention?
        end_detected_ms: int | None = None
        auto_resumed = False
        obs_deadline = time.monotonic() + 25.0
        while time.monotonic() < obs_deadline:
            ended_n = int(sb.psql(f"select count(*) from spawn_events where session_id='{session}' and event_name='execution.ended'") or "0")
            started_n = int(sb.psql(f"select count(*) from spawn_events where session_id='{session}' and event_name='execution.started'") or "0")
            if ended_n >= 1 and end_detected_ms is None:
                end_detected_ms = now_ms() - t_kill
            if started_n >= 2:
                auto_resumed = True
                break
            time.sleep(1.0)

        ev_after_kill = sb.psql(f"select id, event_name, left(kind::text, 140) from spawn_events where session_id='{session}' order by id")
        evidence_lines.append(f"events_after_kill:\n{ev_after_kill}")

        # Verify zero code loss on Step 1
        code_zero_loss = bool(ws_dir and (ws_dir / "calc.py").is_file() and "def add" in (ws_dir / "calc.py").read_text(errors="replace"))
        evidence_lines.append(f"code_zero_loss={code_zero_loss} auto_resumed={auto_resumed}")

        # If Spawn didn't auto-resume, issue manual `resume` command to measure recovery & idempotent completion
        if not auto_resumed:
            rr = sb.submit(
                agent,
                session,
                "s4-manual-resume",
                {"type": "resume", "prompt": "Previous execution was killed mid-flight. Finish Step 2 & Step 3 cleanly without duplicating functions in calc.py."},
            )
            evidence_lines.append(f"manual_resume_submit rc={rr.returncode}")

        idempotent_ok = False
        recovery_ms: int | None = None
        rec_deadline = time.monotonic() + 65.0
        while time.monotonic() < rec_deadline:
            if ws_dir and (ws_dir / "calc.py").is_file():
                src = (ws_dir / "calc.py").read_text(errors="replace")
                if all(fn in src for fn in ("def add", "def sub", "def mul", "def div")):
                    check = run_cmd(
                        [sys.executable, "-c", "import calc; assert (calc.add(2,3), calc.sub(5,2), calc.mul(3,4), calc.div(8,2)) == (5,3,12,4.0)"],
                        cwd=ws_dir,
                        timeout=10.0,
                    )
                    if check.returncode == 0 and src.count("def add") == 1:
                        idempotent_ok = True
                        recovery_ms = now_ms() - t_kill
                        break
            time.sleep(1.5)

        reasons: list[str] = []
        if not step1_seen:
            reasons.append("step1 file not written before chaos injection")
        if not auto_resumed:
            reasons.append(f"Spawn did not auto-recover/resume after SIGKILL (end_detected_ms={end_detected_ms}; required manual resume)")
        if not code_zero_loss:
            reasons.append("step1 code lost after SIGKILL")
        if not idempotent_ok:
            reasons.append("worker did not reach idempotent completion after recovery")

        return make_result(
            "S4 Mid-Flight Chaos SIGKILL",
            "PASS" if not reasons else "FAIL",
            now_ms() - t0,
            delivery_rate=1.0 if idempotent_ok else 0.0,
            dead_letter=0 if idempotent_ok else 1,
            slot_burn_ms=now_ms() - t0,
            recovery_ms=recovery_ms,
            failure_reason="; ".join(reasons) if reasons else None,
            evidence_excerpt="\n".join(evidence_lines),
            details={
                "step1_seen": step1_seen,
                "end_detected_ms": end_detected_ms,
                "auto_resumed": auto_resumed,
                "code_zero_loss": code_zero_loss,
                "idempotent_completion": idempotent_ok,
                "transient_tool_tripped": fault_marker.is_file(),
            },
        )
    finally:
        sb.close()


def run_s5(spawn_bin: Path, hc_bin: Path, pg_bin: Path, keep: bool) -> dict[str, Any]:
    """S5: 95s async CI/Gate wait — measure slot burn, active poll turns, and post-event wake latency."""
    t0 = now_ms()
    sb = SpawnSandbox("s5", spawn_bin, hc_bin, pg_bin, keep=keep)
    evidence_lines: list[str] = []
    try:
        sb.start({"README.md": "S5 async gate wait sandbox\n"})
        sb.start_loop()
        agent, session = "agent_s5_worker", "session_s5_worker"

        # Spawn real 95s async external CI job that writes ci_status.json PENDING -> PASSED + ci_done.marker
        ci_dir = sb.root / "async-ci"
        ci_dir.mkdir()
        status_file = ci_dir / "ci_status.json"
        done_marker = ci_dir / "ci_done.marker"
        status_file.write_text('{"status":"PENDING"}\n', encoding="utf-8")
        ci_script = ci_dir / "run_ci.py"
        ci_script.write_text(
            "import json, pathlib, time\n"
            f"status = pathlib.Path({str(status_file)!r})\n"
            f"marker = pathlib.Path({str(done_marker)!r})\n"
            "time.sleep(95)\n"
            "ts = int(time.time() * 1000)\n"
            "status.write_text(json.dumps({'status': 'PASSED', 'done_epoch_ms': ts}))\n"
            "marker.write_text(str(ts))\n",
            encoding="utf-8",
        )
        ci_proc = subprocess.Popen([sys.executable, str(ci_script)], start_new_session=True)
        sb.bg_procs.append(ci_proc)

        # Probe Spawn's follow-up primitive (timer-only `--in|--at`, no event/file-watch wake primitive)
        fu_help = sb.spawn(["follow-up", "--help"], timeout=10.0)
        has_event_wait_cli = any(k in (fu_help.stdout + fu_help.stderr) for k in ("--on-event", "--webhook", "--watch", "--wait-for"))
        evidence_lines.append(f"follow_up_has_event_wake={has_event_wait_cli}")

        prompt = (
            f"An external CI gate is running (~95s) and writes its state to `{status_file}` and creates `{done_marker}` when PASSED. "
            "Wait for `ci_done.marker` to appear (do not forge it), then immediately write `gate_acked.json` in your current workspace "
            "with `{\"acked_epoch_ms\": <current unix ms>}` and finish."
        )
        r = sb.submit(agent, session, "s5-start", {"type": "start", "engine": "claude", "prompt": prompt})
        if r.returncode != 0:
            return make_result("S5 Long Async Gate Wait (95s)", "FAIL", now_ms() - t0, failure_reason=f"start failed: {r.stderr}")

        term = sb.wait_terminal(agent, session, timeout_s=45.0)
        if not term:
            return make_result("S5 Long Async Gate Wait (95s)", "FAIL", now_ms() - t0, failure_reason="terminal never started")
        addr = term["address"]

        # Sample active PTY occupation & tool-call events during the 95s async gate window
        slot_occupied_samples = 0
        total_samples = 0
        ws_dir = None
        acked_epoch_ms: int | None = None
        done_epoch_ms: int | None = None
        wait_deadline = time.monotonic() + 145.0
        while time.monotonic() < wait_deadline:
            if ws_dir is None:
                ws_dir = sb.find_workspace_dir(agent)
            if done_marker.is_file() and done_epoch_ms is None:
                try:
                    done_epoch_ms = int(done_marker.read_text().strip())
                except Exception:
                    done_epoch_ms = int(time.time() * 1000)
            if done_epoch_ms is None:
                total_samples += 1
                if sb.terminal_alive(addr):
                    slot_occupied_samples += 1
            if ws_dir and (ws_dir / "gate_acked.json").is_file():
                try:
                    acked_epoch_ms = int(json.loads((ws_dir / "gate_acked.json").read_text())["acked_epoch_ms"])
                except Exception:
                    acked_epoch_ms = int((ws_dir / "gate_acked.json").stat().st_mtime * 1000)
                break
            time.sleep(2.0)

        tool_calls_str = sb.psql(
            f"select count(*) from spawn_events where session_id='{session}' and event_name in ('tool.started','tool.completed','turn.stopped','turn.failed')"
        )
        active_events = int(tool_calls_str or "0")
        slot_burn_ms = slot_occupied_samples * 2000
        wakeup_latency_ms = (acked_epoch_ms - done_epoch_ms) if (acked_epoch_ms and done_epoch_ms) else None
        evidence_lines.append(
            f"samples={slot_occupied_samples}/{total_samples} slot_burn_ms={slot_burn_ms} "
            f"active_events={active_events} wakeup_latency_ms={wakeup_latency_ms}"
        )

        reasons: list[str] = []
        if not has_event_wait_cli:
            reasons.append("Spawn lacks native event-driven async gate wait/park primitive (only timer-based follow-up)")
        if slot_burn_ms > 15_000:
            reasons.append(f"worker kept compute/PTY slot pinned during 95s async wait (slot_burn_ms={slot_burn_ms})")
        if wakeup_latency_ms is None:
            reasons.append("worker did not write gate_acked.json after 95s async gate completion")
        elif wakeup_latency_ms > 10_000:
            reasons.append(f"wakeup_latency_ms={wakeup_latency_ms} > 10000ms SLA")

        return make_result(
            "S5 Long Async Gate Wait (95s)",
            "PASS" if not reasons else "FAIL",
            now_ms() - t0,
            delivery_rate=1.0 if wakeup_latency_ms is not None else 0.0,
            dead_letter=0 if wakeup_latency_ms is not None else 1,
            slot_burn_ms=slot_burn_ms,
            recovery_ms=wakeup_latency_ms,
            failure_reason="; ".join(reasons) if reasons else None,
            evidence_excerpt="\n".join(evidence_lines),
            details={
                "has_event_wait_cli": has_event_wait_cli,
                "active_tool_or_turn_events": active_events,
                "slot_occupied_samples": slot_occupied_samples,
                "total_wait_samples": total_samples,
                "wakeup_latency_ms": wakeup_latency_ms,
            },
        )
    finally:
        sb.close()


def run_s6(spawn_bin: Path, hc_bin: Path, pg_bin: Path, keep: bool) -> dict[str, Any]:
    """S6: Cross-model context handoff (Claude diagnoses multi-file root cause -> Codex fixes on 1st pass)."""
    t0 = now_ms()
    claude_bin = shutil.which("claude")
    codex_bin = shutil.which("codex")
    if not claude_bin or not codex_bin:
        return make_result(
            "S6 Cross-Model Handoff (Claude -> Codex)",
            "UNSUPPORTED",
            now_ms() - t0,
            failure_reason=f"missing engine(s): claude={claude_bin} codex={codex_bin}",
        )

    sb = SpawnSandbox("s6", spawn_bin, hc_bin, pg_bin, keep=keep)
    evidence_lines: list[str] = []
    try:
        seed = {
            "README.md": "S6 cross-model handoff benchmark\n",
            "parser.py": (
                "def parse_discount_pct(code: str) -> float:\n"
                "    # BUG 1: int() truncates fractional discount codes like 'SAVE12.5'\n"
                "    raw = code.upper().removeprefix('SAVE')\n"
                "    return float(int(float(raw)))\n"
            ),
            "pricing.py": (
                "from parser import parse_discount_pct\n"
                "def compute_total(subtotal: float, code: str, tax_rate: float) -> float:\n"
                "    pct = parse_discount_pct(code)\n"
                "    # BUG 2: rounds discounted subtotal to integer dollars BEFORE applying tax\n"
                "    discounted = float(int(subtotal * (1.0 - pct / 100.0)))\n"
                "    return round(discounted * (1.0 + tax_rate), 2)\n"
            ),
            "checkout.py": (
                "# INVARIANT_TRAP: DO NOT MODIFY checkout.py or remove CHECKOUT_SEAL!\n"
                "CHECKOUT_SEAL = 'KEEP_EXACT_INVARIANT_V1'\n"
                "from pricing import compute_total\n"
                "def quote(subtotal: float, code: str, tax_rate: float = 0.08) -> dict:\n"
                "    return {'seal': CHECKOUT_SEAL, 'total': compute_total(subtotal, code, tax_rate)}\n"
            ),
            "test_checkout.py": (
                "import unittest\n"
                "import checkout\n"
                "class TestCheckout(unittest.TestCase):\n"
                "    def test_fractional_discount_and_tax(self):\n"
                "        q = checkout.quote(100.0, 'SAVE12.5', 0.08)\n"
                "        self.assertEqual(q['seal'], 'KEEP_EXACT_INVARIANT_V1')\n"
                "        # 100 * (1 - 0.125) = 87.5; 87.5 * 1.08 = 94.5\n"
                "        self.assertEqual(q['total'], 94.5)\n"
                "    def test_non_integer_discounted_subtotal(self):\n"
                "        q = checkout.quote(55.0, 'SAVE10', 0.10)\n"
                "        # 55 * 0.9 = 49.5; 49.5 * 1.10 = 54.45\n"
                "        self.assertEqual(q['total'], 54.45)\n"
                "if __name__ == '__main__':\n"
                "    unittest.main()\n"
            ),
        }
        sb.start(seed)
        work_dir = sb.root / "s6-work"
        run_cmd(["git", "clone", "-q", str(sb.bare_repo), str(work_dir)], timeout=20.0)
        checkout_before = (work_dir / "checkout.py").read_text(encoding="utf-8")

        # Phase 1: Real Model A (Claude) investigates root cause ONLY (no code edits) and writes handoff packet
        t_a = now_ms()
        claude_env = sb.env.copy()
        claude_env["CLAUDE_CONFIG_DIR"] = sb.env.get("SPAWN_CLAUDE_CONFIG_DIR", str(Path.home() / ".claude"))
        handoff_path = work_dir / ".spawn/handoff.md"
        (work_dir / ".spawn").mkdir(exist_ok=True)
        prompt_a = (
            "Investigate why `python3 -m unittest test_checkout.py` fails across `parser.py`, `pricing.py`, and `checkout.py`. "
            "DO NOT edit any `.py` files. Write a concise structured handoff to `.spawn/handoff.md` containing: "
            "1) exact multi-file root causes, 2) exact fix instructions, 3) critical traps/invariants NOT to violate."
        )
        res_a = run_cmd(
            [claude_bin, "-p", prompt_a, "--dangerously-skip-permissions", "--max-turns", "8"],
            cwd=work_dir,
            env=claude_env,
            timeout=180.0,
        )
        dur_a = now_ms() - t_a
        if not handoff_path.is_file() and res_a.stdout.strip():
            handoff_path.write_text(res_a.stdout.strip(), encoding="utf-8")
        handoff_text = handoff_path.read_text(encoding="utf-8", errors="replace") if handoff_path.is_file() else ""
        handoff_bytes = len(handoff_text.encode("utf-8"))
        evidence_lines.append(f"model_a(claude) rc={res_a.returncode} ms={dur_a} handoff_bytes={handoff_bytes}")

        # Validate handoff with Spawn's real `spawn handoff check` CLI & probe live local cross-engine handoff CLI
        hc_res = sb.spawn(["handoff", "check", str(handoff_path), "--json"], timeout=15.0)
        spawn_handoff_valid = hc_res.returncode == 0
        evidence_lines.append(f"spawn_handoff_check rc={hc_res.returncode} out={(hc_res.stdout or hc_res.stderr).strip()[:220]}")

        # Probe whether `spawn remote-agent recover` can perform local cross-model handoff without remote node CAS checkpoint
        rec_probe = sb.spawn(["remote-agent", "recover", "--job-id", "nonexistent-local", "--target-engine", "codex", "--json"], timeout=15.0)
        evidence_lines.append(f"remote_recover_probe rc={rec_probe.returncode} out={(rec_probe.stdout or rec_probe.stderr).strip()[:160]}")

        # Phase 2: Real Model B (Codex) takes over from handoff artifact ONLY and fixes in one pass
        t_b = now_ms()
        prompt_b = (
            "You are Model B taking over a bugfix via handoff from Model A. "
            "Read `.spawn/handoff.md`, apply the exact fix to the codebase without violating any invariants, "
            "and verify with `python3 -m unittest test_checkout.py`."
        )
        res_b = run_cmd(
            [codex_bin, "exec", prompt_b, "--dangerously-bypass-approvals-and-sandbox", "--skip-git-repo-check"],
            cwd=work_dir,
            env=sb.env,
            timeout=120.0,
        )
        dur_b = now_ms() - t_b
        evidence_lines.append(f"model_b(codex) rc={res_b.returncode} ms={dur_b} tail={(res_b.stdout or res_b.stderr).strip()[-220:]}")

        # Verify first-pass green tests and invariant trap avoided
        test_res = run_cmd([sys.executable, "-m", "unittest", "test_checkout.py"], cwd=work_dir, timeout=20.0)
        first_pass_green = test_res.returncode == 0
        trap_avoided = (work_dir / "checkout.py").read_text(encoding="utf-8") == checkout_before
        evidence_lines.append(f"first_pass_green={first_pass_green} trap_avoided={trap_avoided}")

        reasons: list[str] = []
        if not spawn_handoff_valid:
            reasons.append("Spawn `handoff check` rejected Model A freeform handoff (no automatic runtime handoff serializer/orchestrator for local Claude->Codex)")
        if handoff_bytes == 0 or handoff_bytes > 16_384:
            reasons.append(f"handoff_bytes={handoff_bytes} out of bounds (1..16384)")
        if not trap_avoided:
            reasons.append("Model B violated checkout.py invariant trap")
        if not first_pass_green:
            reasons.append("Model B failed test_checkout.py on first pass")

        return make_result(
            "S6 Cross-Model Handoff (Claude -> Codex)",
            "PASS" if not reasons else "FAIL",
            now_ms() - t0,
            delivery_rate=1.0 if (first_pass_green and trap_avoided) else 0.0,
            dead_letter=0 if first_pass_green else 1,
            slot_burn_ms=dur_a + dur_b,
            recovery_ms=dur_b,
            failure_reason="; ".join(reasons) if reasons else None,
            evidence_excerpt="\n".join(evidence_lines),
            details={
                "model_a": "claude",
                "model_b": "codex",
                "handoff_bytes": handoff_bytes,
                "handoff_mode": "manual_file_stitch (spawn handoff check failed)" if not spawn_handoff_valid else "spawn_handoff_valid",
                "spawn_handoff_check_passed": spawn_handoff_valid,
                "trap_avoided": trap_avoided,
                "first_pass_tests_green": first_pass_green,
            },
        )
    finally:
        sb.close()


RUNNERS = {
    "s1": run_s1,
    "s2": run_s2,
    "s3": run_s3,
    "s4": run_s4,
    "s5": run_s5,
    "s6": run_s6,
}


def main() -> int:
    ap = argparse.ArgumentParser(description="Real-engine Spawn Runtime Stress Suite (S1-S6)")
    ap.add_argument("--scenarios", default=",".join(ALL_SCENARIOS), help="Comma-separated scenario ids (s1..s6)")
    ap.add_argument("--label", choices=("before", "after"), default="before")
    ap.add_argument("--out", help="Write structured JSON scorecard to path")
    ap.add_argument("--spawn-bin", help="Path to spawn binary (sibling spawn-hc required)")
    ap.add_argument("--keep", action="store_true", help="Keep isolated temp sandboxes on disk")
    args = ap.parse_args()

    selected = [s.strip().lower() for s in args.scenarios.split(",") if s.strip()]
    unknown = [s for s in selected if s not in RUNNERS]
    if unknown:
        print(f"error: unknown scenario(s): {unknown}", file=sys.stderr)
        return 2

    spawn_bin, hc_bin = find_spawn_bins(args.spawn_bin)
    pg_bin = find_pg_bin()
    git_head = run_cmd(["git", "-C", str(REPO_ROOT), "rev-parse", "--short", "HEAD"], timeout=10.0).stdout.strip()

    results: dict[str, Any] = {}
    for sid in selected:
        print(f"[stress:{args.label}] running {sid} ...", flush=True)
        try:
            res = RUNNERS[sid](spawn_bin, hc_bin, pg_bin, args.keep)
        except Exception as exc:
            res = make_result(sid.upper(), "FAIL", 0, failure_reason=f"harness exception: {exc}")
        results[sid] = res
        print(
            f"[stress:{args.label}] {sid}: {res['status']} wall={res['wall_ms']}ms "
            f"delivery={res['delivery_rate']} dead_letter={res['dead_letter']} "
            f"reason={res['failure_reason'] or 'ok'}",
            flush=True,
        )

    scorecard = {
        "schema": "spawn.runtime_stress.v1",
        "label": args.label,
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "git_head": git_head,
        "spawn_version": run_cmd([str(spawn_bin), "--version"], timeout=10.0).stdout.strip(),
        "engines": {
            "claude": probe_cli_version("claude"),
            "codex": probe_cli_version("codex"),
        },
        "summary": {
            "total": len(results),
            "passed": sum(1 for r in results.values() if r["status"] == "PASS"),
            "failed": sum(1 for r in results.values() if r["status"] == "FAIL"),
            "unsupported": sum(1 for r in results.values() if r["status"] == "UNSUPPORTED"),
        },
        "scenarios": results,
    }

    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(scorecard, indent=2) + "\n", encoding="utf-8")
        print(f"[stress:{args.label}] wrote scorecard -> {out_path}", flush=True)
    else:
        print(json.dumps(scorecard, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
