#!/usr/bin/env python3
"""W5-1: isolated zero-mock Spawn #727 eight-scenario proof harness.

The harness drives the real ``spawn`` binary, a disposable PostgreSQL 16
cluster, and an isolated ``spawn serve`` process. External vendor, Keep-agent,
and compute-node peers are *isolated simulations* implemented in this file;
they are not mocks of Spawn internals.

No credentials, passwords, or URL userinfo are written to the scorecard.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import http.server
import json
import os
import pathlib
import re
import secrets
import shutil
import socket
import socketserver
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
DEFAULT_WORK = pathlib.Path("/data01/autoprogram/w5-tmp/w5-1")
DEFAULT_PG_ROOT = pathlib.Path("/data01/autoprogram/w5-pg/w5-1")
DEFAULT_TARGET = pathlib.Path("/data01/autoprogram/w5-target/w5-1")
DEFAULT_OUT = pathlib.Path(
    "/data01/autoprogram/artifacts/wave5/epic-727-scorecard.json"
)
TOOLCHAIN = "/data00/spawn-gate-toolchain/current/bin"
INITIAL_PROMPT = "isolated checkpoint continuation"
ISSUE = "thinkseek/spawn#727"
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")

# Host clusters/databases that must never be touched even if the ephemeral
# port allocator happens to hand one of these out.
PROTECTED_PORTS = frozenset({5432, 15432, 15433, 55510})
PG_OWNER_MARKER = ".epic727-pg-owner"
HARNESS_OWNER_MARKER = ".epic727-owned"


class ScenarioFailure(RuntimeError):
    """An isolated assertion failed against the real product path."""


def free_port() -> int:
    """Return an ephemeral loopback port outside the protected host set."""
    for _ in range(200):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            port = int(sock.getsockname()[1])
        if port not in PROTECTED_PORTS:
            return port
    raise RuntimeError("could not allocate an unprotected ephemeral loopback port")


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    return True


def mask_identifier(value: Any) -> str:
    text = str(value or "")
    if "@" in text:
        local, domain = text.split("@", 1)
        return f"{local[:1] or '*'}***@{domain}"
    if len(text) <= 8:
        return "***"
    return f"{text[:4]}***{text[-4:]}"


_EMAIL_RE = re.compile(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}")


def redact(value: Any) -> Any:
    if isinstance(value, str):
        value = re.sub(
            r"(postgres(?:ql)?://)[^:/@\s]+:[^@/\s]+@",
            r"\1<redacted-owner>:<redacted-password>@",
            value,
        )
        value = re.sub(
            r"(?i)(password|token|secret|key)(\s*[=:]\s*)[^\s,;}\"]+",
            r"\1\2<redacted>",
            value,
        )
        # Defense in depth: no raw account email may survive anywhere in the
        # scorecard (per README redaction guarantee).
        value = _EMAIL_RE.sub(lambda match: mask_identifier(match.group(0)), value)
        return value
    if isinstance(value, list):
        return [redact(v) for v in value]
    if isinstance(value, dict):
        return {k: redact(v) for k, v in value.items()}
    return value


def now_ms() -> int:
    return int(time.time() * 1000)


def iso_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def sql_literal(value: Any) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, (dict, list)):
        text = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    else:
        text = str(value)
    return "'" + text.replace("'", "''") + "'"


class KeepState:
    """Minimal isolated Keep agent state consumed over its real HTTP socket."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.leases: list[dict[str, Any]] = []
        self.mode = "connected"
        self.node = "w5-isolated-keep-node"

    def snapshot(self) -> dict[str, Any]:
        with self.lock:
            return {
                "node": self.node,
                "mode": self.mode,
                "last_contact": iso_now(),
                "held": [{"lease": dict(item)} for item in self.leases],
            }

    def set_leases(self, leases: list[dict[str, Any]]) -> None:
        with self.lock:
            self.leases = leases

    def lease(self, entry_id: str, account: str) -> dict[str, Any]:
        return {
            "lease_id": f"lease-{entry_id}",
            "entry_id": entry_id,
            "kind": "claude_cli",
            "route": "anthropic",
            "node": "w5-node-a",
            "session": f"session-{entry_id}",
            "issued_at": iso_now(),
            "expires_at": iso_now(),
            "account": account,
        }


class VendorState:
    """Local isolated vendor HTTP receiver; counts only simulated calls."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.calls: list[dict[str, Any]] = []

    def record(self, payload: dict[str, Any], path: str) -> dict[str, Any]:
        with self.lock:
            index = len(self.calls) + 1
            receipt_id = f"sim-vendor-receipt-{index}"
            response = {
                "receipt_id": receipt_id,
                "actual_usd": 0.0123,
                "model": payload.get("model"),
                "simulated": True,
            }
            self.calls.append(
                {"path": path, "payload": payload, "receipt_id": receipt_id, "response": response}
            )
        return response


class VendorHandler(http.server.BaseHTTPRequestHandler):
    server_version = "w5-isolated-vendor/1.0"

    def log_message(self, fmt: str, *args: Any) -> None:
        return

    def do_POST(self) -> None:  # noqa: N802 - stdlib API
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        try:
            payload = json.loads(raw.decode() or "{}")
        except json.JSONDecodeError:
            payload = {"raw_bytes": length}
        if self.path == "/slow":
            time.sleep(1.5)
        body = json.dumps(self.server.state.record(payload, self.path)).encode()  # type: ignore[attr-defined]
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class KeepHandler(http.server.BaseHTTPRequestHandler):
    server_version = "w5-isolated-keep/1.0"

    def log_message(self, fmt: str, *args: Any) -> None:
        return

    def do_GET(self) -> None:  # noqa: N802
        if self.path.split("?", 1)[0] != "/v1/state":
            self.send_response(404)
            self.end_headers()
            return
        body = json.dumps(self.server.keep.snapshot()).encode()  # type: ignore[attr-defined]
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Environment:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.work = args.work_dir
        self.pg_root = args.pg_root
        self.out = args.out
        self.spawn = (args.spawn_bin or args.cargo_target_dir / "debug" / "spawn").resolve()
        self.spawn_hc = self.spawn.with_name("spawn-hc")
        self.psql = pathlib.Path(TOOLCHAIN) / "psql"
        self.pg_ctl = pathlib.Path(TOOLCHAIN) / "pg_ctl"
        self.initdb = pathlib.Path(TOOLCHAIN) / "initdb"
        self.pg_port = free_port()
        self.http_port = free_port()
        self.password = secrets.token_hex(24)
        self.db_url = (
            f"postgres://owner:{self.password}@127.0.0.1:{self.pg_port}/postgres"
        )
        # No ambient Spawn/PG overrides: serve derives its reader URL from this owner.
        self.base_env = {
            "PATH": TOOLCHAIN + os.pathsep + os.defpath,
            "HOME": str(self.work / "home"),
            "TMPDIR": str(self.work),
            "SPAWN_DATABASE_URL": self.db_url,
            "SPAWN_HERDR_CORE_PROGRAM": str(self.spawn_hc),
        }
        self.repo_head = self.git(["rev-parse", "HEAD"], REPO_ROOT)
        self.keep = KeepState()
        self.vendor = VendorState()
        self.vendor_server: http.server.ThreadingHTTPServer | None = None
        self.vendor_port = 0
        self.keep_server: http.server.ThreadingHTTPServer | None = None
        self.keep_sock = self.work / "keep.sock"
        self.serve_proc: subprocess.Popen[bytes] | None = None
        self.serve_log: Any = None
        self.pg_started = False
        self.pg_stop_confirmed = False
        self.teardown_errors: list[str] = []
        self._counter = 0

    def next_id(self, prefix: str) -> str:
        self._counter += 1
        return f"{prefix}-{self._counter:03d}-{secrets.token_hex(4)}"

    def setup(self) -> None:
        self.work.mkdir(parents=True, exist_ok=True)
        (self.work / "home").mkdir(parents=True, exist_ok=True)
        (self.work / "web").mkdir(parents=True, exist_ok=True)
        (self.work / "serve-root").mkdir(parents=True, exist_ok=True)
        self._prepare_pg_root()
        self.pg_root.parent.mkdir(parents=True, exist_ok=True)
        self.initdb_run()
        self._write_pg_owner_marker()
        self.pg_start()
        self.wait_pg()
        info = self.sql_json(
            "select json_build_object('port', inet_server_port(), "
            "'root', current_setting('data_directory'), 'version', current_setting('server_version'))"
        )
        assert_true(
            info["port"] == self.pg_port and pathlib.Path(info["root"]).resolve() == self.pg_root.resolve(),
            "connected database is not the harness postmaster",
        )
        self.postgres_version = info["version"]
        self.cli(["init-db"], check=True, timeout=120)
        self.start_vendor()
        self.start_keep()
        self.start_serve()
        self.wait_http()

    def _prepare_pg_root(self) -> None:
        """Fail closed before touching a pre-existing PG directory.

        A non-empty ``--pg-root`` without this harness's ownership marker is
        never deleted: it may be a host cluster or another run's data directory.
        """
        if not self.pg_root.exists():
            return
        if not self.pg_root.is_dir():
            raise RuntimeError(
                f"--pg-root {self.pg_root} exists and is not a directory; refusing"
            )
        if not any(self.pg_root.iterdir()):
            return
        marker = self.pg_root / PG_OWNER_MARKER
        if not marker.is_file():
            raise RuntimeError(
                f"--pg-root {self.pg_root} is non-empty and lacks {PG_OWNER_MARKER}; "
                "refusing to delete a directory this harness cannot prove it created"
            )
        pid = self._postmaster_pid()
        if pid is not None and _pid_alive(pid):
            raise RuntimeError(
                f"--pg-root {self.pg_root} is owned by this harness but a postmaster "
                f"(pid {pid}) is still running; refusing to delete live data"
            )
        shutil.rmtree(self.pg_root)

    def _write_pg_owner_marker(self) -> None:
        marker = self.pg_root / PG_OWNER_MARKER
        marker.write_text(
            json.dumps(
                {
                    "owner": "epic-727-isolated-harness",
                    "created_at_ms": now_ms(),
                    "pid": os.getpid(),
                    "repo_root": str(REPO_ROOT),
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )

    def _postmaster_pid(self) -> int | None:
        pid_file = self.pg_root / "postmaster.pid"
        try:
            first = pid_file.read_text(encoding="utf-8").splitlines()[0].strip()
            return int(first)
        except (OSError, IndexError, ValueError):
            return None

    def _pg_postmaster_alive(self) -> bool:
        pid = self._postmaster_pid()
        return pid is not None and _pid_alive(pid)

    def _harness_rmtree(self, path: pathlib.Path) -> None:
        """Remove a temp directory only when it carries this harness's marker."""
        if not path.exists():
            return
        if not path.is_dir() or not (path / HARNESS_OWNER_MARKER).is_file():
            raise RuntimeError(f"refusing to remove unmarked harness temp dir {path}")
        shutil.rmtree(path)

    def initdb_run(self) -> None:
        log = open(self.work / "initdb.log", "w", encoding="utf-8")
        proc = subprocess.run(
            [
                str(self.initdb),
                "-D",
                str(self.pg_root),
                "-U",
                "owner",
                "-A",
                "trust",
                "-E",
                "UTF8",
                "--no-locale",
            ],
            env=self.base_env,
            stdout=log,
            stderr=subprocess.STDOUT,
            timeout=120,
        )
        log.close()
        if proc.returncode != 0:
            raise RuntimeError(f"initdb failed; see {self.work / 'initdb.log'}")

    def pg_start(self) -> None:
        log = open(self.work / "pg.log", "w", encoding="utf-8")
        proc = subprocess.run(
            [
                str(self.pg_ctl),
                "-D",
                str(self.pg_root),
                "-l",
                str(self.work / "pg.log"),
                "-w",
                "start",
                "-o",
                f"-h 127.0.0.1 -p {self.pg_port} -c jit=off -c shared_buffers=64MB",
            ],
            env=self.base_env,
            stdout=log,
            stderr=subprocess.STDOUT,
            timeout=120,
        )
        log.close()
        if proc.returncode != 0:
            raise RuntimeError(f"pg_ctl start failed; see {self.work / 'pg.log'}")
        self.pg_started = True

    def wait_pg(self) -> None:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            proc = self.sql("select 1", check=False)
            if proc.returncode == 0 and proc.stdout.strip() == "1":
                return
            time.sleep(0.1)
        raise TimeoutError("PostgreSQL did not become ready")

    def sql(
        self, query: str, check: bool = True, timeout: int = 60
    ) -> subprocess.CompletedProcess[str]:
        env = self.base_env.copy()
        env["PGPASSWORD"] = self.password
        proc = subprocess.run(
            [
                str(self.psql),
                "-XAt",
                "-v",
                "ON_ERROR_STOP=1",
                "-h",
                "127.0.0.1",
                "-p",
                str(self.pg_port),
                "-U",
                "owner",
                "-d",
                "postgres",
            ],
            input=query,
            text=True,
            capture_output=True,
            env=env,
            timeout=timeout,
        )
        if check and proc.returncode != 0:
            raise RuntimeError(f"psql failed: {proc.stderr.strip()}\nSQL: {query[:500]}")
        return proc

    def sql_json(self, query: str) -> Any:
        proc = self.sql(query)
        text = proc.stdout.strip()
        if not text:
            return None
        return json.loads(text)

    def sql_text(self, query: str) -> str:
        return self.sql(query).stdout.strip()

    def cli(
        self,
        args: list[str],
        check: bool = True,
        timeout: int = 90,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = self.base_env.copy()
        if extra_env:
            env.update(extra_env)
        proc = subprocess.run(
            [str(self.spawn), *args],
            cwd=str(REPO_ROOT),
            env=env,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
        if check and proc.returncode != 0:
            raise RuntimeError(
                f"spawn {' '.join(args)} exited {proc.returncode}: "
                f"{proc.stderr.strip() or proc.stdout.strip()}"
            )
        return proc

    def cli_json(
        self, args: list[str], allow_rc: tuple[int, ...] = (0,)
    ) -> tuple[int, Any, str]:
        proc = self.cli(args, check=False)
        if proc.returncode not in allow_rc:
            raise RuntimeError(
                f"spawn {' '.join(args)} rc={proc.returncode}: {proc.stderr.strip()}"
            )
        text = proc.stdout.strip()
        data: Any = None
        if text:
            try:
                data = json.loads(text)
            except json.JSONDecodeError:
                # `spawn features verify` prints a baseline-format header first.
                brace = text.find("{")
                try:
                    data = json.loads(text[brace:]) if brace >= 0 else {"raw": text}
                except json.JSONDecodeError:
                    data = {"raw": text}
        return proc.returncode, data, proc.stderr.strip()

    def start_vendor(self) -> None:
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), VendorHandler)
        server.state = self.vendor  # type: ignore[attr-defined]
        self.vendor_server = server
        self.vendor_port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()

    def start_keep(self) -> None:
        if self.keep_sock.exists():
            self.keep_sock.unlink()
        server = socketserver.ThreadingUnixStreamServer(str(self.keep_sock), KeepHandler)
        server.keep = self.keep  # type: ignore[attr-defined]
        self.keep_server = server
        threading.Thread(target=server.serve_forever, daemon=True).start()

    def start_serve(self, trust_file: pathlib.Path | None = None) -> None:
        if self.serve_proc is not None:
            self.stop_serve()
        env = self.base_env.copy()
        env["SPAWN_KEEP_AGENT_SOCKET"] = str(self.keep_sock)
        if trust_file is not None:
            env["SPAWN_TRUST_ANCHORS_FILE"] = str(trust_file)
        log = open(self.work / f"serve-{self.http_port}.log", "w", encoding="utf-8")
        self.serve_log = log
        self.serve_proc = subprocess.Popen(
            [
                str(self.spawn),
                "serve",
                "--address",
                f"127.0.0.1:{self.http_port}",
                "--web",
                str(self.work / "web"),
            ],
            cwd=str(self.work / "serve-root"),
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
        )

    def stop_serve(self) -> None:
        proc = self.serve_proc
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
            self.serve_proc = None
        log = self.serve_log
        if log is not None:
            try:
                log.flush()
                log.close()
            finally:
                self.serve_log = None

    def restart_serve(self, trust_file: pathlib.Path | None = None) -> None:
        self.start_serve(trust_file)
        self.wait_http()

    def wait_http(self) -> None:
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            if self.serve_proc is not None and self.serve_proc.poll() is not None:
                raise RuntimeError(f"spawn serve exited; log: {self.serve_log_path_tail()}")
            try:
                status, _ = self.http("GET", "/api/home")
                if status == 200:
                    return
            except (OSError, urllib.error.URLError):
                pass
            time.sleep(0.1)
        raise TimeoutError("spawn serve did not answer /api/home")

    def serve_log_path_tail(self) -> str:
        path = self.work / f"serve-{self.http_port}.log"
        try:
            return path.read_text(errors="replace")[-2000:]
        except OSError:
            return "(log unavailable)"

    def http(
        self, method: str, path: str, body: Any = None, timeout: int = 20
    ) -> tuple[int, Any]:
        url = f"http://127.0.0.1:{self.http_port}{path}"
        data = None
        headers = {"Accept": "application/json", "Cache-Control": "no-cache"}
        if body is not None:
            data = json.dumps(body, ensure_ascii=False).encode()
            headers["Content-Type"] = "application/json"
            headers["Origin"] = f"http://127.0.0.1:{self.http_port}"
        request = urllib.request.Request(url, data=data, headers=headers, method=method)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(request, timeout=timeout) as response:
                raw = response.read()
                status = response.status
        except urllib.error.HTTPError as error:
            status = error.code
            raw = error.read()
        try:
            parsed = json.loads(raw.decode() or "null")
        except (UnicodeDecodeError, json.JSONDecodeError):
            parsed = {"raw": raw.decode(errors="replace")[:1000]}
        return status, parsed

    def git(self, args: list[str], cwd: pathlib.Path) -> str:
        env = self.base_env.copy()
        env["GIT_AUTHOR_NAME"] = "w5-isolated"
        env["GIT_AUTHOR_EMAIL"] = "w5@example.invalid"
        env["GIT_COMMITTER_NAME"] = "w5-isolated"
        env["GIT_COMMITTER_EMAIL"] = "w5@example.invalid"
        proc = subprocess.run(
            ["git", *args], cwd=cwd, env=env, text=True, capture_output=True, timeout=30
        )
        if proc.returncode != 0:
            raise RuntimeError(f"git {' '.join(args)}: {proc.stderr.strip()}")
        return proc.stdout.strip()

    def ensure_project_repo(self) -> pathlib.Path:
        repo = self.work / "project-repo"
        if not (repo / ".git").exists():
            repo.mkdir(parents=True, exist_ok=True)
            self.git(["init", "-q"], repo)
            (repo / "README.md").write_text("# isolated project\n", encoding="utf-8")
            self.git(["add", "README.md"], repo)
            self.git(["commit", "-qm", "initial"], repo)
        return repo

    def mission(self, title: str, source: pathlib.Path | None = None) -> int:
        source = source or self.ensure_project_repo()
        rc, data, err = self.cli_json(
            ["mission", "add", "--text", title, "--source", str(source)]
        )
        if rc != 0 or not isinstance(data, dict) or "mission" not in data:
            raise RuntimeError(f"mission add failed: {err} {data}")
        return int(data["mission"])

    def task(
        self,
        mission_id: int,
        brief: str,
        engine: str = "claude",
        model: str = "sim-model",
        placement: str = "local",
    ) -> int:
        args = [
            "task",
            "assign",
            "--mission",
            str(mission_id),
            "--kind",
            "ephemeral",
            "--worker",
            "w5-isolated-worker",
            "--brief",
            brief,
            "--engine",
            engine,
            "--placement",
            placement,
        ]
        if engine == "claude" or not model or model == "default":
            args += ["--model", "default"]
        else:
            args += ["--model-label", model]
        rc, data, err = self.cli_json(args)
        if rc != 0 or not isinstance(data, dict) or "task" not in data:
            raise RuntimeError(f"task assign failed: {err} {data}")
        return int(data["task"])

    def policy_account(
        self,
        account: str,
        provider: str,
        billing: str,
        pool: str,
        status: str = "active",
        reason: str | None = None,
        budget_usd: float = 10.0,
        verified: bool = True,
    ) -> dict[str, Any]:
        args = [
            "policy",
            "account",
            "set",
            "--id",
            account,
            "--provider",
            provider,
            "--billing",
            billing,
            "--status",
            status,
            "--pool",
            pool,
            "--budget-usd",
            str(budget_usd),
        ]
        if reason:
            args += ["--status-reason", reason]
        if verified:
            args.append("--verified")
        rc, data, err = self.cli_json(args)
        if rc != 0 or not isinstance(data, dict):
            raise RuntimeError(f"policy account set failed: {err} {data}")
        return data

    def policy_dispatch(
        self,
        *,
        entry: str = "initial",
        mission_id: int | None = None,
        task_id: int | None = None,
        engine: str = "claude",
        model: str = "sim-model",
        account: str | None = None,
        billing: str = "subscription",
        grant: str | None = None,
        max_usd: str | None = None,
        unavailable: bool = False,
        unavailable_reason: str | None = None,
        idempotency_key: str,
        outbound: bool = False,
        timeout_ms: int = 2000,
    ) -> tuple[int, dict[str, Any], str]:
        args = [
            "policy",
            "dispatch",
            "--entry",
            entry,
            "--engine",
            engine,
            "--model",
            model,
            "--billing",
            billing,
            "--idempotency-key",
            idempotency_key,
        ]
        if mission_id is not None:
            args += ["--mission", str(mission_id)]
        if task_id is not None:
            args += ["--task", str(task_id)]
        if account:
            args += ["--account", account]
        if grant:
            args += ["--grant", grant]
        if max_usd:
            args += ["--max-usd", max_usd]
        if unavailable:
            args.append("--unavailable")
            args += ["--unavailable-reason", unavailable_reason or "candidate unavailable"]
        if outbound:
            args += [
                "--outbound-url",
                f"http://127.0.0.1:{self.vendor_port}/call",
                "--timeout-ms",
                str(timeout_ms),
            ]
        rc, data, err = self.cli_json(args, allow_rc=(0, 2))
        if not isinstance(data, dict):
            data = {"raw": data}
        return rc, data, err

    def policy_set_global(self, policy: dict[str, Any]) -> None:
        rc, _, err = self.cli_json(
            ["policy", "set", "--scope", "global", "--json", json.dumps(policy)]
        )
        if rc != 0:
            raise RuntimeError(f"policy set failed: {err}")

    def version_info(self) -> dict[str, Any]:
        # spawn-hc has no Spawn build-SHA command. Bind both exact files to the
        # receipt emitted alongside them by the clean build (see README).
        receipt = self.spawn.parent / "epic-727.build"
        if not receipt.is_file():
            raise ScenarioFailure("missing epic-727.build; follow the README build steps")
        hashes = {}
        for name, path in (("spawn", self.spawn), ("spawn-hc", self.spawn_hc)):
            assert_true(os.access(path, os.X_OK), f"missing executable: {path}")
            with path.open("rb") as binary:
                digest = hashlib.sha256()
                for block in iter(lambda: binary.read(1024 * 1024), b""):
                    digest.update(block)
            hashes[name] = digest.hexdigest()
        manifest = receipt.read_text().splitlines()
        assert_true(manifest and manifest[0] == self.repo_head, "build receipt does not match checkout HEAD")
        assert_true(manifest[1:] == [f"{digest}  {name}" for name, digest in hashes.items()],
                    "binary hashes do not match build receipt")
        version = self.cli(["version"]).stdout.strip()
        match = re.fullmatch(r"spawn \S+ \(([0-9a-f]{40})\)", version)
        assert_true(match is not None and match[1] == self.repo_head, "spawn version lacks the full matching HEAD SHA")
        return {
            "repo_head": self.repo_head,
            "spawn_version": version,
            "spawn_build_sha": match[1],
            "spawn_hc_receipt_build_sha": manifest[0],
            "binary_sha256": hashes,
            "build_target_dir": str(self.spawn.parent),
        }

    def cleanup(self) -> None:
        try:
            self.stop_serve()
        except Exception as exc:  # teardown must still reach the DB guard below
            self.teardown_errors.append(
                f"stop_serve failed: {type(exc).__name__}: {exc}"
            )
        for server in (self.vendor_server, self.keep_server):
            if server is not None:
                try:
                    server.shutdown()
                    server.server_close()
                except Exception as exc:
                    self.teardown_errors.append(
                        f"simulation server close failed: {type(exc).__name__}: {exc}"
                    )
        try:
            if self.keep_sock.exists():
                self.keep_sock.unlink()
        except OSError as exc:
            self.teardown_errors.append(f"keep socket unlink failed: {exc}")

        stop_error: str | None = None
        if self.pg_started:
            try:
                proc = subprocess.run(
                    [
                        str(self.pg_ctl),
                        "-D",
                        str(self.pg_root),
                        "-m",
                        "fast",
                        "-w",
                        "stop",
                    ],
                    env=self.base_env,
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
                if proc.returncode != 0:
                    stop_error = (
                        f"pg_ctl -m fast -w stop exited {proc.returncode}: "
                        f"{(proc.stderr or proc.stdout).strip()[-800:]}"
                    )
            except Exception as exc:
                stop_error = f"pg_ctl stop failed: {type(exc).__name__}: {exc}"
            if self._pg_postmaster_alive():
                stop_error = (
                    (stop_error + "; ") if stop_error else ""
                ) + "postmaster PID is still alive after fast stop"
            self.pg_stop_confirmed = stop_error is None

        if stop_error:
            self.teardown_errors.append(stop_error)
            print(
                f"REFUSING to delete live PG root {self.pg_root}: {stop_error}",
                file=sys.stderr,
                flush=True,
            )

        # Never delete a PG directory we did not mark as ours, or one whose
        # postmaster is still alive. shutil.rmtree is only reached for a
        # marker-verified, fully stopped directory.
        if self.pg_root.exists():
            marker = self.pg_root / PG_OWNER_MARKER
            if not marker.is_file():
                msg = (
                    f"refusing to remove unmarked PG root {self.pg_root} "
                    f"(missing {PG_OWNER_MARKER})"
                )
                self.teardown_errors.append(msg)
                print(msg, file=sys.stderr, flush=True)
            elif (
                stop_error is not None
                or (self.pg_started and not self.pg_stop_confirmed)
                or self._pg_postmaster_alive()
            ):
                msg = f"refusing to remove unstopped PG root {self.pg_root}"
                self.teardown_errors.append(msg)
                print(msg, file=sys.stderr, flush=True)
            else:
                try:
                    shutil.rmtree(self.pg_root)
                except OSError as exc:
                    msg = f"failed to remove stopped PG root {self.pg_root}: {exc}"
                    self.teardown_errors.append(msg)
                    print(msg, file=sys.stderr, flush=True)


def assert_true(condition: bool, message: str) -> None:
    if not condition:
        raise ScenarioFailure(message)


def pool_by_id(subscriptions: dict[str, Any], pool_id: str) -> dict[str, Any] | None:
    for pool in subscriptions.get("pools", []):
        if pool.get("id") == pool_id:
            return pool
    return None


def scenario_s1(env: Environment) -> dict[str, Any]:
    account = "sim-first@example.invalid"
    pool_id = "anthropic:keep:sim-first"
    entry_id = "sim-first"
    env.keep.set_leases([env.keep.lease(entry_id, account)])
    account_view = env.policy_account(
        account, "anthropic", "subscription", pool_id, budget_usd=10
    )
    mid = env.mission("S1 first configuration")
    tid = env.task(mid, "Complete first isolated Agent task", model="sim-model")
    rc, grant, err = env.cli_json(
        [
            "policy",
            "grant",
            "--reason",
            "isolated user confirmation for first task",
            "--expires-in",
            "3600",
            "--account",
            account,
            "--model",
            "sim-model",
            "--entries",
            "initial",
            "--max-uses",
            "1",
        ]
    )
    assert_true(rc == 0 and grant.get("grant_id"), f"grant failed: {err} {grant}")
    grant_id = grant["grant_id"]
    rc, allowed, err = env.policy_dispatch(
        mission_id=mid,
        task_id=tid,
        account=account,
        grant=grant_id,
        idempotency_key="s1-first-dispatch",
    )
    assert_true(rc == 0 and allowed.get("decision") == "allow", f"dispatch not allowed: {err} {allowed}")

    status, subscriptions = env.http("GET", "/api/subscriptions")
    assert_true(status == 200, f"subscriptions status {status}")
    keep = subscriptions["keep"]
    assert_true(subscriptions.get("read_only") is True and keep.get("available") is True
                and keep.get("mode") == "connected" and keep.get("node") == env.keep.node,
                "subscription view did not report the connected fixture Keep node")
    assert_true([lease["entry_id"] for lease in keep["leases"]] == [entry_id],
                "subscription view did not report the fixture lease")
    pool = pool_by_id(subscriptions, pool_id)
    assert_true(pool is not None, f"missing merged pool {pool_id}")
    assert_true(pool.get("source") == "keep+budget", f"source={pool.get('source')}")
    assert_true(pool.get("counted_once") is True, "shared pool not counted once")
    assert_true(pool.get("available") is True, f"pool unavailable: {pool}")
    assert_true("w5-node-a" in pool.get("active_nodes", []), f"node scope missing: {pool}")
    assert_true(
        mask_identifier(account) in pool.get("accounts", []),
        f"account not masked in pool: {pool.get('accounts')}",
    )
    status, task_view = env.http("GET", f"/api/tasks/{tid}")
    assert_true(status == 200 and task_view.get("id") == tid, "task detail unavailable")
    status, home = env.http("GET", "/api/home")
    assert_true(status == 200, "home unavailable")
    mission_rows = [m for m in home.get("missions", {}).get("items", []) if m.get("id") == mid]
    assert_true(bool(mission_rows), "mission absent from home")

    # Real revocation ledger path; the simulated Keep peer also drops the lease.
    env.policy_account(
        account,
        "anthropic",
        "subscription",
        pool_id,
        status="revoked",
        reason="user revoked isolated subscription",
    )
    env.keep.set_leases([])
    status, after_revoke = env.http("GET", "/api/subscriptions")
    assert_true(status == 200 and after_revoke["keep"]["available"] is True
                and after_revoke["keep"]["leases"] == [], "Keep did not report lease removal")
    revoked_pool = pool_by_id(after_revoke, pool_id)
    assert_true(revoked_pool is not None, "revoked pool disappeared from view")
    assert_true(revoked_pool.get("available") is False, f"revoked pool still available: {revoked_pool}")
    rc, denied, err = env.policy_dispatch(
        mission_id=mid,
        task_id=tid,
        account=account,
        idempotency_key="s1-after-revoke",
    )
    assert_true(rc == 2 and denied.get("reason_code") == "account_revoked", f"revocation not enforced: {denied} {err}")

    return {
        "status": "PARTIAL_ISOLATED",
        "expected": "Supported login/account source, allowed scope, task creation, and revocation are visible without editing server config.",
        "observed": {
            "mission_id": mid,
            "task_id": tid,
            "grant_id": grant_id,
            "dispatch_decision": allowed.get("decision"),
            "pool_id": pool_id,
            "pool_source": pool.get("source"),
            "pool_counted_once": pool.get("counted_once"),
            "active_nodes": pool.get("active_nodes"),
            "masked_account": mask_identifier(account),
            "revoked_available": revoked_pool.get("available"),
            "revoked_reason": revoked_pool.get("unavailable_reason"),
            "post_revocation_code": denied.get("reason_code"),
            "keep_mode": keep["mode"],
            "keep_leases_before_after": [len(keep["leases"]), len(after_revoke["keep"]["leases"])],
        },
        "live_only_boundary": (
            "Cannot prove a real vendor OAuth login, browser click-through, Keep-agent socket on "
            "the production host, or permanent production revocation. The local Keep peer and "
            "vendor account are isolated simulations; no real credential was copied or sent."
        ),
        "reproducible_cmd": DEFAULT_REPRO,
    }


def _outbound_receipt(allowed: dict[str, Any]) -> tuple[str | None, Any]:
    """Extract the vendor receipt returned by ``policy dispatch --outbound-url``.

    The CLI serializes the outbound HTTP result as
    ``{"status": 200, "body": {receipt_id, actual_usd, ...}}``.
    """
    outbound = allowed.get("outbound")
    if not isinstance(outbound, dict):
        return None, outbound
    body = outbound.get("body")
    if isinstance(body, dict):
        receipt = body.get("receipt_id")
    else:
        receipt = outbound.get("receipt_id")
    return (receipt if isinstance(receipt, str) and receipt else None), outbound


def scenario_s2(env: Environment) -> dict[str, Any]:
    primary = "sim-primary@example.invalid"
    fallback = "sim-fallback@example.invalid"
    primary_pool = "anthropic:keep:sim-primary"
    # The independent fallback pool is an explicitly authorized, bounded
    # metered pool. Metered admission creates the unique idempotency-key
    # reservation that enforces "the task is delivered once"; subscription
    # admission has no reservation row, so replay dedupe is only provable on
    # this real reservation-backed path.
    fallback_pool = "anthropic:payg:sim-fallback"
    env.keep.set_leases(
        [env.keep.lease("sim-primary", primary), env.keep.lease("sim-fallback", fallback)]
    )
    env.policy_account(primary, "anthropic", "subscription", primary_pool)
    env.policy_account(fallback, "anthropic", "paid", fallback_pool, budget_usd=10.0)
    env.cli(["cost", "price", "set", "sim-model", "--price", "3,15,3.75,0.3"], check=True)
    mid = env.mission("S2 single account exhaustion")
    tid = env.task(mid, "Retry after primary quota exhaustion")

    env.policy_set_global({"locked_account": primary})
    env.policy_account(
        primary,
        "anthropic",
        "subscription",
        primary_pool,
        status="unavailable",
        reason="quota_exhausted_reset_at_fixture_time",
    )
    # Explicit user authorization for the independent fallback pool (the
    # "within authorization scope" fallback from issue #727).
    rc, grant, err = env.cli_json(
        [
            "policy", "grant",
            "--reason", "isolated user confirmation for independent fallback pool",
            "--expires-in", "3600",
            "--account", fallback,
            "--model", "sim-model",
            "--entries", "fallback",
            "--max-uses", "5",
            "--allow-paid",
        ]
    )
    assert_true(rc == 0 and isinstance(grant, dict) and grant.get("grant_id"), f"fallback grant failed: {err} {grant}")
    grant_id = grant["grant_id"]
    s2_calls_before = len(env.vendor.calls)

    rc, wait, err = env.policy_dispatch(
        mission_id=mid,
        task_id=tid,
        account=primary,
        idempotency_key="s2-primary-locked",
        outbound=True,
    )
    assert_true(rc == 2 and wait.get("decision") in {"wait", "deny"}, f"locked candidate not blocked: {wait} {err}")
    assert_true(
        wait.get("reason_code") in {"locked_candidate_unavailable", "account_unavailable"},
        f"unexpected lock code: {wait}",
    )

    # The lock must also refuse a candidate for a different pool while it is
    # still set: a locked account waits for its own recovery and does not
    # silently fall back. The vendor URL is configured so the zero-call proof
    # is non-tautological.
    locked_calls_before = len(env.vendor.calls)
    rc, locked_fallback, locked_err = env.policy_dispatch(
        entry="fallback",
        mission_id=mid,
        task_id=tid,
        account=fallback,
        billing="paid",
        max_usd="0.50",
        grant=grant_id,
        idempotency_key="s2-fallback-while-locked",
        outbound=True,
    )
    assert_true(
        rc == 2 and locked_fallback.get("reason_code") == "account_locked",
        f"lock did not refuse the fallback candidate: rc={rc} {locked_fallback} {locked_err}",
    )
    assert_true(
        len(env.vendor.calls) == locked_calls_before,
        "locked-account fallback reached the vendor",
    )
    env.policy_set_global({})

    # Independent authorized pool, first delivery: exactly one vendor call and
    # the real receipt returned by the outbound guard.
    before_calls = len(env.vendor.calls)
    rc, allowed, err = env.policy_dispatch(
        entry="fallback",
        mission_id=mid,
        task_id=tid,
        account=fallback,
        billing="paid",
        max_usd="0.50",
        grant=grant_id,
        idempotency_key="s2-fallback-once",
        outbound=True,
    )
    assert_true(rc == 0 and allowed.get("decision") == "allow", f"fallback denied: {err} {allowed}")
    assert_true(len(env.vendor.calls) == before_calls + 1, "fallback vendor call count != 1")
    call = env.vendor.calls[-1]
    assert_true(call["payload"].get("account_id") == fallback, "vendor call used wrong account")
    receipt_id, outbound = _outbound_receipt(allowed)
    assert_true(
        receipt_id is not None and receipt_id == call.get("receipt_id"),
        f"outbound guard did not record the actual vendor receipt: {outbound}",
    )
    assert_true(
        isinstance(allowed.get("reservation_id"), str) and allowed["reservation_id"],
        f"fallback dispatch has no idempotent reservation: {allowed}",
    )

    # Replay the SAME idempotency key: the original task is delivered once;
    # the unique reservation key blocks the second outbound execution and
    # the vendor receiver must not observe a second call.
    rc_replay, replay, replay_err = env.policy_dispatch(
        entry="fallback",
        mission_id=mid,
        task_id=tid,
        account=fallback,
        billing="paid",
        max_usd="0.50",
        grant=grant_id,
        idempotency_key="s2-fallback-once",
        outbound=True,
    )
    assert_true(
        len(env.vendor.calls) == before_calls + 1,
        f"idempotent replay produced a second vendor call (rc={rc_replay}): {replay_err} {replay}",
    )
    assert_true(
        rc_replay == 2 and (replay or {}).get("reservation_id") == allowed["reservation_id"],
        f"replay did not resolve to the original reservation: rc={rc_replay} {replay} {replay_err}",
    )

    rows = env.sql_json(
        f"""select jsonb_agg(jsonb_build_object(
            'entry', entry_point, 'decision', decision, 'code', reason_code,
            'account', account_id, 'reservation', reservation_id
        ) order by id) from spawn_dispatch_audit where task_id={tid}"""
    )
    # Mask every account identifier in the evidence; the scorecard must never
    # carry the raw fixture email addresses.
    audit = [
        {**row, "account": mask_identifier(row.get("account")) if row.get("account") else None}
        for row in (rows or [])
    ]
    codes = [(r["entry"], r["decision"], r["code"]) for r in audit]
    assert_true(any(code[2] == "locked_candidate_unavailable" for code in codes), f"missing wait audit: {codes}")
    assert_true(any(code[2] == "account_locked" for code in codes), f"missing locked-fallback audit: {codes}")
    # Both the first delivery and the replay are audited as attempts, but they
    # resolve to the SAME reservation; only one vendor call may occur.
    allow_reservations = {
        row.get("reservation")
        for row in audit
        if row.get("decision") == "allow" and row.get("reservation")
    }
    assert_true(
        len(allow_reservations) == 1 and allowed["reservation_id"] in allow_reservations,
        f"allow attempts did not share one reservation: {codes} {allow_reservations}",
    )
    reservations = env.sql_json(
        f"""select jsonb_agg(jsonb_build_object('state', state, 'outbound', outbound_dispatched,
            'settled', settled_micro_usd, 'actual', coalesce((select amount_micro_usd from spawn_budget_receipts r
            where r.reservation_id=spawn_budget_reservations.reservation_id limit 1),0),
            'idempotency_key', idempotency_key))
            from spawn_budget_reservations where task_id={tid}"""
    )

    # Direct subscription-path once-only proof: subscription admission creates
    # no metered reservation, so its dedicated spawn_dispatch_idempotency fence
    # must block the same-key replay at the outbound boundary.
    sub_account = "sim-sub-once@example.invalid"
    sub_pool = "anthropic:keep:sim-sub-once"
    env.keep.set_leases(
        [env.keep.lease("sim-primary", primary), env.keep.lease("sim-fallback", fallback)]
    )
    env.policy_account(sub_account, "anthropic", "subscription", sub_pool)
    sub_key = "s2-subscription-once"
    sub_before = len(env.vendor.calls)
    rc_sub, sub_allowed, sub_err = env.policy_dispatch(
        mission_id=mid,
        task_id=tid,
        account=sub_account,
        billing="subscription",
        idempotency_key=sub_key,
        outbound=True,
    )
    assert_true(
        rc_sub == 0 and sub_allowed.get("decision") == "allow",
        f"subscription first dispatch denied: {sub_err} {sub_allowed}",
    )
    assert_true(
        len(env.vendor.calls) == sub_before + 1,
        f"subscription first dispatch vendor calls != 1: {len(env.vendor.calls) - sub_before}",
    )
    assert_true(
        sub_allowed.get("reservation_id") is None,
        f"subscription dispatch must not create a metered reservation: {sub_allowed}",
    )
    sub_rc_replay, sub_replay, sub_replay_err = env.policy_dispatch(
        mission_id=mid,
        task_id=tid,
        account=sub_account,
        billing="subscription",
        idempotency_key=sub_key,
        outbound=True,
    )
    assert_true(
        len(env.vendor.calls) == sub_before + 1,
        f"subscription replay produced a second vendor call: rc={sub_rc_replay} {sub_replay_err}",
    )
    assert_true(
        sub_rc_replay == 2
        and "outbound_already_dispatched" in str((sub_replay or {}).get("reason") or ""),
        f"subscription replay not fenced outbound: rc={sub_rc_replay} {sub_replay} {sub_replay_err}",
    )
    sub_fence = env.sql_json(
        f"""select jsonb_build_object('state', state, 'billing_kind', billing_kind,
            'account_id', account_id) from spawn_dispatch_idempotency
            where idempotency_key='{sub_key}'"""
    )
    assert_true(
        isinstance(sub_fence, dict) and sub_fence.get("state") == "outbound",
        f"subscription fence not permanently outbound: {sub_fence}",
    )
    # The audit table does not store the key; scope via this task's
    # subscription audit rows (reservation_id is null for the non-metered path).
    sub_evidence = env.sql_json(
        f"""select jsonb_agg(evidence -> 'idempotent' order by id)
            from spawn_dispatch_audit
            where task_id={tid} and billing_kind='subscription' and reservation_id is null
              and evidence ? 'idempotent'"""
    )
    assert_true(
        sub_evidence == [False, True],
        f"subscription audit idempotency evidence mismatch: {sub_evidence}",
    )

    return {
        "status": "PARTIAL_ISOLATED",
        "expected": "Lock waits for the primary account and refuses fallback while locked; after clearing, an explicitly authorized independent pool is used exactly once, same-key paid replay is blocked at the reservation boundary without a second vendor call, and subscription admission is proven once-only through its dedicated idempotency fence (the replay is refused with outbound_already_dispatched and the fence stays outbound); every attempt is audited with masked accounts.",
        "observed": {
            "mission_id": mid,
            "task_id": tid,
            "audit": audit,
            "vendor_calls": len(env.vendor.calls) - s2_calls_before,
            "vendor_call_account": mask_identifier(call["payload"].get("account_id")),
            "vendor_receipt": receipt_id,
            "vendor_outbound_result": outbound,
            "reservation_id": allowed["reservation_id"],
            "replay_rc": rc_replay,
            "replay_decision": (replay or {}).get("decision") if isinstance(replay, dict) else None,
            "replay_reason": (replay or {}).get("reason") if isinstance(replay, dict) else None,
            "replay_error": replay_err[:500],
            "reservations": reservations,
            "subscription": {
                "first_rc": rc_sub,
                "first_decision": sub_allowed.get("decision"),
                "replay_rc": sub_rc_replay,
                "replay_reason": (sub_replay or {}).get("reason"),
                "vendor_calls_total": len(env.vendor.calls) - sub_before,
                "fence": sub_fence,
                "audit_idempotent": sub_evidence,
            },
        },
        "live_only_boundary": (
            "The vendor/model endpoint, Keep lease peer, and quota windows are isolated simulations. "
            "Once-only replay is proven on Spawn's real product boundaries: metered paid admission via "
            "its unique reservation, and subscription admission via the dedicated "
            "spawn_dispatch_idempotency outbound fence (same-key replay refused with "
            "outbound_already_dispatched). Real vendor quota recovery timing, production Keep leases, "
            "production-host deployment, and a signed provider receipt/invoice remain live-only; no "
            "real credential was copied or sent."
        ),
        "live_only_checkboxes": [
            "real vendor quota exhaustion window and timed account recovery",
            "real Keep-agent lease and production account-pool discovery",
            "real provider receipt signature and settlement invoice",
        ],
        "reproducible_cmd": DEFAULT_REPRO,
    }


def scenario_s3(env: Environment) -> dict[str, Any]:
    primary = "sim-s3-primary@example.invalid"
    secondary = "sim-s3-secondary@example.invalid"
    paid = "sim-s3-paid@example.invalid"
    env.policy_account(primary, "anthropic", "subscription", "anthropic:keep:s3-a", status="unavailable", reason="quota_exhausted")
    env.policy_account(secondary, "anthropic", "subscription", "anthropic:keep:s3-b", status="unavailable", reason="quota_exhausted")
    env.policy_account(paid, "anthropic", "paid", "anthropic:payg:s3", budget_usd=1.0)
    mid = env.mission("S3 all subscriptions exhausted")
    tid = env.task(mid, "Wait for subscription recovery")

    before = len(env.vendor.calls)
    rc, sub_denied, err = env.policy_dispatch(
        mission_id=mid,
        task_id=tid,
        account=primary,
        idempotency_key="s3-subscription-exhausted",
        outbound=True,
    )
    assert_true(rc == 2 and sub_denied.get("reason_code") == "account_unavailable", f"subscription not denied: {sub_denied} {err}")
    # The isolated vendor URL is configured for this refused paid call too,
    # so vendor_calls == 0 is an outbound-blocking proof rather than a call
    # made without any URL configured.
    rc, paid_denied, err = env.policy_dispatch(
        entry="fallback",
        mission_id=mid,
        task_id=tid,
        account=paid,
        billing="paid",
        max_usd="0.30",
        idempotency_key="s3-unauthorized-paid",
        outbound=True,
    )
    assert_true(rc == 2 and paid_denied.get("reason_code") == "paid_not_authorized", f"paid not blocked: {paid_denied} {err}")
    assert_true(len(env.vendor.calls) == before, "unauthorized paid call reached vendor")

    # Simulate the fault producer; read its event back through the product's typed fold.
    until = now_ms() + 1_800_000
    job_id = env.next_id("agent-s3")
    record = {
        "kind": "retry_scheduled",
        "task_id": tid,
        "record": {
            "attempt": 1,
            "job_id": job_id,
            "at_ms": now_ms(),
            "engine": "claude",
            "model": "sim-model",
            "quota_pool": "anthropic:keep:s3-a",
            "outcome": {"kind": "quota_exhausted"},
            "reason": "all isolated subscription pools exhausted",
            "next_retry_at_ms": until,
        },
        "max_attempts": 3,
        "next_retry_at_ms": until,
        "wake_seq": 1,
        "fault": {"kind": "quota_exhausted", "reset_at_ms": until},
    }
    kind = {
        "name": "agent.observed",
        "detail": {
            "terminal_address": f"task:{tid}",
            "fidelity": "control_only",
            "event_kind": "task_recovery.event",
            "metadata": record,
        },
    }
    key = f"task-recovery:retry:{tid}:1"
    env.sql(
        "select spawn_append_trusted('agent_control','session_control',null,'control',"
        + sql_literal(key)
        + ","
        + sql_literal(kind)
        + "::jsonb)"
    )
    duplicate = env.sql(
        "select out_inserted from spawn_append_trusted('agent_control','session_control',null,'control',"
        + sql_literal(key)
        + ","
        + sql_literal(kind)
        + "::jsonb)"
    )
    assert_true(duplicate.stdout.strip() == "f", "duplicate recovery event was not deduped")

    def recovery_view() -> dict[str, Any]:
        status, board = env.http("GET", "/api/missions")
        assert_true(status == 200, f"mission board unavailable: {status}")
        matches = [task.get("recovery") for mission in board["missions"] if mission["id"] == mid
                   for task in mission["tasks"] if task["id"] == tid]
        assert_true(len(matches) == 1 and isinstance(matches[0], dict), "task lacks typed recovery state")
        return matches[0]

    before_restart = recovery_view()
    phase = before_restart["phase"]
    assert_true(phase["kind"] == "scheduled_retry" and phase["next_retry_at_ms"] == until
                and phase["wake_seq"] == record["wake_seq"] and phase["fault"] == record["fault"]
                and before_restart["attempts"] == [record["record"]], "wrong pending recovery record")
    env.restart_serve()
    after_restart = recovery_view()
    assert_true(after_restart == before_restart, "typed pending recovery changed across serve restart")
    status, subs = env.http("GET", "/api/subscriptions")
    assert_true(status == 200, "subscriptions unavailable after restart")
    unavailable = [p for p in subs.get("pools", []) if p.get("available") is False]
    assert_true(len(unavailable) >= 2, f"expected exhausted pools, got {subs.get('pools')}")
    env.policy_set_global({})
    return {
        "status": "PARTIAL_ISOLATED",
        "expected": "No unauthorized PAYG call; a seeded retry folds into one pending attempt and survives a serve restart.",
        "observed": {
            "subscription_code": sub_denied.get("reason_code"),
            "paid_code": paid_denied.get("reason_code"),
            "outbound_url_configured": f"http://127.0.0.1:{env.vendor_port}/call",
            "vendor_calls": len(env.vendor.calls) - before,
            "recheck_at_ms": until,
            "pending_recovery": after_restart,
            "restart_survived": after_restart == before_restart,
            "duplicate_event_inserted": duplicate.stdout.strip(),
            "unavailable_pools": [p.get("id") for p in unavailable],
        },
        "live_only_boundary": (
            "The harness marks pools unavailable and inserts RetryScheduled via SQL; the typed "
            "read model and serve restart are real. No supervisor produces the fault, consumes "
            "a due wake, or enqueues a replacement job; no real vendor quota resets."
        ),
        "live_only_checkboxes": [
            "real vendor quota reset and timed recovery",
            "production overnight supervisor wake consumption",
        ],
        "reproducible_cmd": DEFAULT_REPRO,
    }


def seed_node(env: Environment, name: str, engine: str = "claude", model: str = "sim-model") -> str:
    node_id = secrets.token_hex(32)
    pubkey = secrets.token_hex(32)
    boot = secrets.token_hex(16)
    spec = {
        "v": 1,
        "name": name,
        "cell_id": "c0",
        "labels": ["linux", "amd64", "sandbox:namespace"],
        "resources_total": {"cores": 4, "mem_mb": 16384, "disk_mb": 65536},
        "capacities_total": {"agent_claude": 1, "agent_codex": 1},
        "tmpfs_budget_mb": 16384,
        "holds": {},
        "versions": {
            "spawn-hc": "1",
            "agent-runtime": "2",
            "agent-jail": "1",
            "context-pack": "1",
        },
        "engine_models": {"claude": ["sim-model"], "codex": ["sim-codex-model"]},
    }
    env.sql(
        f"""insert into spawn_node_state
        (name,node_id,pubkey,cell_id,status,enrolled_at_ms,boot_id,last_beat_ms,spec,spec_at_ms)
        values ({sql_literal(name)},{sql_literal(node_id)},decode({sql_literal(pubkey)},'hex'),'c0',
        'active',{now_ms()},{sql_literal(boot)},{now_ms()},{sql_literal(spec)}::jsonb,{now_ms()})
        on conflict (name) do update set node_id=excluded.node_id,status='active',spec=excluded.spec,
        boot_id=excluded.boot_id,last_beat_ms=excluded.last_beat_ms"""
    )
    return node_id


def enqueue_agent_job(env: Environment, mission_id: int, task_id: int) -> str:
    sha = env.repo_head
    rc, data, err = env.cli_json(
        [
            "remote-agent",
            "enqueue",
            "--engine",
            "claude",
            "--base-commit",
            sha,
            "--prompt",
            INITIAL_PROMPT,
            "--json",
        ]
    )
    assert_true(rc == 0 and data.get("job_id"), f"enqueue failed: {err} {data}")
    job_id = data["job_id"]
    env.sql(
        f"update spawn_remote_jobs set mission_id={mission_id},task_id={task_id} where job_id={sql_literal(job_id)}"
    )
    return job_id


def add_checkpoint(env: Environment, job_id: str, task_id: int, node_id: str) -> dict[str, str]:
    snapshot = "sha256:" + secrets.token_hex(32)
    tree = "sha256:" + secrets.token_hex(32)
    git_oid = secrets.token_hex(20)
    summary = "Isolated confirmed checkpoint: requirement captured, implementation pending"
    at = now_ms()
    env.sql(
        f"""insert into spawn_snapshots(id,git_oid,tree,project,state,created_at_ms)
        values ({sql_literal(snapshot)},{sql_literal(git_oid)},{sql_literal(tree)},'w5-isolated','live',{at});
        insert into spawn_remote_checkpoints
        (job_id,lease_epoch,turn_seq,node_id,snapshot_digest,tree_digest,source_event_id,idempotency_key,recorded_at_ms,summary)
        values ({sql_literal(job_id)},1,1,{sql_literal(node_id)},{sql_literal(snapshot)},{sql_literal(tree)},
        {sql_literal(f'src-{job_id}-1')},{sql_literal(f'idem-{job_id}-1')},{at},{sql_literal(summary)})"""
    )
    return {"snapshot": snapshot, "tree": tree, "summary": summary}


def scenario_s4(env: Environment) -> dict[str, Any]:
    mid = env.mission("S4 node interruption")
    tid = env.task(mid, "Continue after node loss")
    node_a = seed_node(env, "w5-node-s4-a")
    node_b = seed_node(env, "w5-node-s4-b")
    job_id = enqueue_agent_job(env, mid, tid)
    boot = env.sql_text(f"select boot_id from spawn_node_state where node_id={sql_literal(node_a)}")
    env.sql(
        f"""update spawn_remote_jobs set state='leased',node_id={sql_literal(node_a)},
        boot_id={sql_literal(boot)},lease_epoch=1,leased_at_ms={now_ms()},
        lease_expires_ms={now_ms()+60000},attempts=1 where job_id={sql_literal(job_id)}"""
    )
    digests = add_checkpoint(env, job_id, tid, node_a)

    status, checkpoints = env.http("GET", f"/api/tasks/{tid}/checkpoints")
    assert_true(status == 200, f"checkpoint GET {status}: {checkpoints}")
    # Assert the response BODY carries the confirmed digest fields, not just
    # a 200 status.
    entries = checkpoints.get("checkpoints") if isinstance(checkpoints, dict) else None
    assert_true(isinstance(entries, list) and entries, f"checkpoint body has no entries: {checkpoints}")
    confirmed = [
        row
        for row in entries
        if row.get("snapshot_digest") == digests["snapshot"]
        and row.get("tree_digest") == digests["tree"]
    ]
    assert_true(len(confirmed) == 1, f"confirmed checkpoint digests absent from body: {entries}")
    cp = confirmed[0]
    assert_true(
        cp.get("job_id") == job_id
        and cp.get("turn_seq") == 1
        and cp.get("lease_epoch") == 1
        and cp.get("node_id") == node_a,
        f"checkpoint fields mismatch: {cp}",
    )

    status, fork = env.http(
        "POST",
        f"/api/tasks/{tid}/checkpoints/action",
        {
            "action": "fork",
            "job_id": job_id,
            "idempotency_key": f"fork-{job_id}",
            "branch": f"fork/{job_id[-8:]}",
        },
    )
    assert_true(status == 200 and fork.get("ok") is True, f"fork failed {status}: {fork}")

    fence = env.sql_json(
        f"""select spawn_node_fence({sql_literal(node_a)},'w5-node-s4-a',
        array['leased','result_pending'],null,null,'node_lost',false)"""
    )
    assert_true(bool(fence), "fence returned no facts")
    after_fence = env.sql_json(
        f"select jsonb_build_object('state',state,'epoch',lease_epoch,'node',node_id) from spawn_remote_jobs where job_id={sql_literal(job_id)}"
    )
    assert_true(after_fence["state"] == "queued" and after_fence["epoch"] == 2, f"bad fence state: {after_fence}")

    late_result = {
        "result_sha256": secrets.token_hex(32),
        "log_sha256": secrets.token_hex(32),
        "log_bytes": 3,
        "exit_code": 0,
        "lease_epoch": 1,
    }
    accepted_text = env.sql_text(
        f"select spawn_node_gw_result({sql_literal(node_a)},{sql_literal(job_id)},1,{sql_literal(late_result)}::jsonb)"
    )
    accepted = accepted_text == "t"
    assert_true(not accepted, f"stale result accepted: {accepted_text}")
    stale_row = env.sql_json(
        f"select jsonb_build_object('state',state,'epoch',lease_epoch,'result',result_sha256) from spawn_remote_jobs where job_id={sql_literal(job_id)}"
    )
    assert_true(stale_row["state"] == "queued" and stale_row["epoch"] == 2 and not stale_row["result"], f"stale write overwrote: {stale_row}")

    # Recover onto a SECOND distinct replacement node, never the lost origin.
    rc, recover, err = env.cli_json(
        [
            "remote-agent",
            "recover",
            "--job-id",
            job_id,
            "--target-node",
            "w5-node-s4-b",
            "--checkpoint-turn",
            "1",
            "--json",
        ],
        allow_rc=(0, 1),
    )
    recovery = recover.get("recovery", {}) if isinstance(recover, dict) else {}
    new_job_id = recovery.get("new_job_id") if isinstance(recovery, dict) else None
    # A failed recovery is a hard FAILURE: no downgrade to partial evidence.
    assert_true(
        rc == 0 and recovery.get("ok") is True and bool(new_job_id),
        f"remote-agent recover onto replacement node failed: rc={rc} {recover} {err}",
    )
    successor = env.sql_json(
        f"select jsonb_build_object('node_id',node_id,'state',state,'epoch',lease_epoch,"
        f"'target_node_id',spec->>'target_node_id') from spawn_remote_jobs where job_id={sql_literal(new_job_id)}"
    )
    recovery_target = (
        recovery.get("target_node_id") if isinstance(recovery, dict) else None
    )
    assert_true(
        successor is not None
        and (successor.get("target_node_id") == node_b or recovery_target == node_b),
        f"successor did not target replacement node w5-node-s4-b: {successor} recovery={recovery_target}",
    )
    assert_true(
        successor.get("target_node_id") != node_a and recovery_target != node_a,
        "recovery unexpectedly targeted the lost origin node",
    )
    return {
        "status": "PARTIAL_ISOLATED",
        "expected": "Confirmed checkpoint digests/fields are readable through the API body; node loss fences the old lease; a late result cannot overwrite; CLI recovery creates one successor on a distinct replacement node.",
        "observed": {
            "mission_id": mid,
            "task_id": tid,
            "job_id": job_id,
            "origin_node": "w5-node-s4-a",
            "replacement_node": "w5-node-s4-b",
            "checkpoint_entry": {
                k: cp.get(k)
                for k in ("job_id", "turn_seq", "lease_epoch", "node_id", "snapshot_digest", "tree_digest")
            },
            "checkpoint_digests": digests,
            "fork_branch": fork.get("branch"),
            "fence_events": len(fence),
            "after_fence": after_fence,
            "stale_result_accepted": accepted,
            "stale_row": stale_row,
            "recovery_rc": rc,
            "new_job_id": new_job_id,
            "successor_row": successor,
            "recovery_plan": (recover.get("plan", {}) or {}).get("kind") if isinstance(recover, dict) else None,
        },
        "live_only_boundary": (
            "Node loss, heartbeat loss, and late writes are simulated at the database/node-protocol "
            "boundary; the harness does not run a real spawn-node binary, disconnect a physical "
            "machine overnight, or transfer the real CAS workspace/checkpoint payload cross-host "
            "over the network. The fence, stale-result rejection, checkpoint API body, and "
            "replacement-node successor creation are real Spawn code paths."
        ),
        "live_only_checkboxes": [
            "real spawn-node binary loss and restart on a separate host",
            "real cross-host CAS/workspace transfer and uncommitted-file digest verification",
            "real overnight disconnect and operator recovery window",
        ],
        "reproducible_cmd": DEFAULT_REPRO,
    }


def handoff_envelope(
    job_id: str,
    tid: int,
    project: str,
    source_model: str,
    target_model: str,
    snapshot: str,
    tree: str,
) -> dict[str, Any]:
    return {
        "version": 1,
        "goal": INITIAL_PROMPT,
        "constraints": ["Preserve task goal and acceptance evidence"],
        "data_boundary": {
            "cell_id": "c0",
            "project": project,
            "classification": {"level": "internal"},
            "required_labels": [],
        },
        "progress": {
            "checkpoint_turn_seq": 1,
            "checkpoint_lease_epoch": 1,
            "snapshot_digest": snapshot,
            "tree_digest": tree,
            "summary": "Checkpoint verified in isolated simulation",
            "completed_items": ["requirement captured"],
            "pending_items": ["implementation"],
        },
        "evidence": [{"kind": "test", "name": "isolated-requirement-check", "passed": True}],
        "native_session": {
            "kind": "portable_handoff_required",
            "reason": {"reason": "model_changed"},
        },
        "attribution": {
            "task_id": tid,
            "mission_id": str(tid),
            "lineage_root_job_id": job_id,
            "predecessor_job_id": job_id,
            "source_engine": "claude",
            "source_model": source_model,
            "target_engine": "codex",
            "target_model": target_model,
        },
    }


def scenario_s5(env: Environment) -> dict[str, Any]:
    mid = env.mission("S5 model handoff")
    tid = env.task(mid, "Switch model with preserved context")
    node_id = seed_node(env, "w5-node-s5", engine="codex", model="sim-codex-model")
    job_id = enqueue_agent_job(env, mid, tid)
    boot = env.sql_text(f"select boot_id from spawn_node_state where node_id={sql_literal(node_id)}")
    env.sql(
        f"""update spawn_remote_jobs set state='leased',node_id={sql_literal(node_id)},
        boot_id={sql_literal(boot)},lease_epoch=1,leased_at_ms={now_ms()},
        lease_expires_ms={now_ms()+60000},attempts=1 where job_id={sql_literal(job_id)}"""
    )
    digests = add_checkpoint(env, job_id, tid, node_id)

    denied_body = {
        "action": "handoff",
        "job_id": job_id,
        "idempotency_key": f"handoff-cross-{job_id}",
        "target_engine": "codex",
        "target_model": "sim-codex-model",
        "target_node_id": node_id,
        "handoff": handoff_envelope(
            job_id, tid, "other-project", "sim-model", "sim-codex-model",
            digests["snapshot"], digests["tree"],
        ),
    }
    denied_status, denied = env.http(
        "POST", f"/api/tasks/{tid}/checkpoints/action", denied_body
    )
    assert_true(denied_status == 403 and "cross-project" in json.dumps(denied), f"boundary not refused: {denied_status} {denied}")

    allowed_body = {
        "action": "handoff",
        "job_id": job_id,
        "idempotency_key": f"handoff-ok-{job_id}",
        "target_engine": "codex",
        "target_model": "sim-codex-model",
        "target_node_id": node_id,
        "handoff": handoff_envelope(
            job_id, tid, "spawn", "sim-model", "sim-codex-model",
            digests["snapshot"], digests["tree"],
        ),
    }
    status, allowed = env.http(
        "POST", f"/api/tasks/{tid}/checkpoints/action", allowed_body
    )
    assert_true(status == 200 and allowed.get("ok") is True, f"handoff failed: {status} {allowed}")
    approval = env.sql_json(
        f"""select kind #> '{{detail,record}}' from spawn_events where session_id='session_control'
        and source='control' and event_name='node.recorded'
        and source_event_id={sql_literal(f'checkpoint_action:{tid}:handoff-ok-{job_id}')}"""
    )
    assert_true(approval.get("type") == "checkpoint.action" and approval.get("handoff") == allowed_body["handoff"],
                "checkpoint action did not record the approved handoff")

    # The approved handoff must also survive loss of the old node/lease before
    # the CLI creates the portable successor on the destination model.
    fence = env.sql_json(
        f"""select spawn_node_fence({sql_literal(node_id)},'w5-node-s5',
        array['leased','result_pending'],null,null,'model_handoff',false)"""
    )
    assert_true(bool(fence), "model-handoff fence returned no facts")
    rc, recovered, err = env.cli_json(
        [
            "remote-agent",
            "recover",
            "--job-id",
            job_id,
            "--target-node",
            "w5-node-s5",
            "--checkpoint-turn",
            "1",
            "--target-engine",
            "codex",
            "--target-model",
            "sim-codex-model",
            "--json",
        ],
        allow_rc=(0, 1),
    )
    recovery_obj = recovered.get("recovery", {}) if isinstance(recovered, dict) else {}
    new_job = recovery_obj.get("new_job_id") if rc == 0 else None
    target_model = None
    handoff = None
    if new_job:
        target_model = env.sql_text(
            f"select spec #>> '{{inputs,model}}' from spawn_remote_jobs where job_id={sql_literal(new_job)}"
        )
        handoff = env.sql_json(
            f"select spec->'handoff' from spawn_remote_jobs where job_id={sql_literal(new_job)}"
        )
    assert_true(
        rc == 0 and new_job and target_model == "sim-codex-model",
        f"model recovery did not persist target: rc={rc} new={new_job} model={target_model} err={err}",
    )
    # Assert the real persisted handoff envelope fields (goal/constraints/
    # progress/target model), not only the inputs.model JSON path.
    assert_true(isinstance(handoff, dict), f"new job missing spec.handoff: {handoff}")
    assert_true(handoff.get("goal") == INITIAL_PROMPT, "successor goal differs from enqueued initial_prompt")
    constraints = handoff.get("constraints")
    assert_true(
        isinstance(constraints, list)
        and any(isinstance(c, str) and c.startswith("base_commit:") for c in constraints),
        f"handoff constraints missing base commit: {constraints}",
    )
    progress = handoff.get("progress") or {}
    assert_true(
        progress.get("snapshot_digest") == digests["snapshot"]
        and progress.get("tree_digest") == digests["tree"]
        and progress.get("checkpoint_turn_seq") == 1
        and progress.get("summary") == digests["summary"],
        f"handoff progress did not carry confirmed checkpoint: {progress}",
    )
    supplied = allowed_body["handoff"]
    lost = [field for field in ("completed_items", "pending_items")
            if progress.get(field) != supplied["progress"][field]]
    if not all(item in handoff.get("evidence", []) for item in supplied["evidence"]):
        lost.append("verification evidence")
    assert_true(not lost, f"successor lost approved handoff fields: {', '.join(lost)}")
    attribution = handoff.get("attribution") or {}
    assert_true(
        attribution.get("target_model") == "sim-codex-model"
        and attribution.get("target_engine") == "codex"
        and attribution.get("predecessor_job_id") == job_id,
        f"handoff attribution wrong: {attribution}",
    )

    # Grade route must return a real decision JSON; an rc=1 failure must not
    # be silently accepted as evidence.
    grade_rc, grade, grade_err = env.cli_json(
        ["grade", "route", "--brief", "Implement a small isolated harness task", "--json"],
        allow_rc=(0,),
    )
    assert_true(
        grade_rc == 0 and isinstance(grade, dict) and grade.get("routed_difficulty"),
        f"grade route did not return an honest decision: rc={grade_rc} {grade} {grade_err}",
    )
    return {
        "status": "PARTIAL_ISOLATED",
        "expected": "The successor retains the original goal, checkpoint summary, completed/pending work and verification evidence; cross-project handoff is refused and grade route returns a decision.",
        "observed": {
            "mission_id": mid,
            "task_id": tid,
            "job_id": job_id,
            "cross_boundary_status": denied_status,
            "cross_boundary_code": denied.get("error"),
            "handoff_branch": allowed.get("branch"),
            "cli_recovery_rc": rc,
            "recovery_output": json.dumps(recovered, ensure_ascii=False)[:2000],
            "new_job_id": new_job,
            "persisted_target_model": target_model,
            "persisted_handoff": handoff,
            "grade_route_rc": grade_rc,
            "grade_route_decision": {
                k: grade.get(k)
                for k in ("difficulty", "routed_difficulty", "policy", "zero_candidate_reason", "required_grade")
                if isinstance(grade, dict)
            },
        },
        "live_only_boundary": (
            "No real model provider call, provider-side session continuation, or native-session "
            "compatibility test is performed; the successor executor is a local protocol fixture. "
            "Cross-project refusal, approved handoff ledger, persisted spec.handoff fields, and "
            "the grade-router decision are real Spawn code paths."
        ),
        "live_only_checkboxes": [
            "real codex/claude provider call through the handoff target model",
            "native session compatibility and provider-side context resume",
            "real cross-host CAS checkpoint transfer for the successor executor",
        ],
        "reproducible_cmd": DEFAULT_REPRO,
    }


def scenario_s6(env: Environment) -> dict[str, Any]:
    mid = env.mission("S6 offline overnight automation")
    t0 = now_ms() - 3 * 3_600_000
    skip_rc, skip_auto, skip_err = env.cli_json(
        [
            "automation", "create", "--mission", str(mid), "--name", "skip missed slots",
            "--brief", "isolated skip policy", "--every", "3600", "--misfire", "skip",
            "--now-ms", str(t0), "--json",
        ]
    )
    catch_rc, catch_auto, catch_err = env.cli_json(
        [
            "automation", "create", "--mission", str(mid), "--name", "catch once",
            "--brief", "isolated catch-up policy", "--every", "3600", "--misfire",
            "catch_up_once", "--now-ms", str(t0), "--json",
        ]
    )
    assert_true(skip_rc == 0 and catch_rc == 0, f"automation create failed: {skip_err} {catch_err}")
    skip_id = skip_auto["id"]
    catch_id = catch_auto["id"]

    # Restart before the offline catch-up window to prove persistence.
    env.restart_serve()
    late = t0 + 3 * 3_600_000 + 120_000
    skip_tick_rc, skip_tick, skip_tick_err = env.cli_json(
        ["automation", "tick", "--now-ms", str(late), "--json"]
    )
    catch_tick_rc, catch_tick, catch_tick_err = env.cli_json(
        ["automation", "tick", "--now-ms", str(late), "--json"]
    )
    assert_true(skip_tick_rc == 0 and catch_tick_rc == 0, f"tick failed: {skip_tick_err} {catch_tick_err}")

    event_rc, event1, event_err = env.cli_json(
        [
            "automation", "create", "--mission", str(mid), "--name", "event inbox",
            "--brief", "event triggered draft", "--event-source", "sim-offline-inbox",
            "--event-type", "overnight-digest", "--outbound-channel", "sim-inbox",
            "--outbound-recipient", "offline@example.invalid", "--now-ms", str(t0), "--json",
        ]
    )
    assert_true(event_rc == 0, f"event automation create failed: {event_err}")
    event_auto_id = event1["id"]
    ev1_rc, ev1, ev1_err = env.cli_json(
        [
            "automation", "event", "--source", "sim-offline-inbox", "--event-id", "evt-overnight-1",
            "--event-type", "overnight-digest", "--summary", "first delivery",
            "--now-ms", str(late), "--json",
        ]
    )
    ev2_rc, ev2, ev2_err = env.cli_json(
        [
            "automation", "event", "--source", "sim-offline-inbox", "--event-id", "evt-overnight-1",
            "--event-type", "overnight-digest", "--summary", "duplicate",
            "--now-ms", str(late), "--json",
        ]
    )
    assert_true(ev1_rc == 0 and ev2_rc == 0, f"event ingest failed: {ev1_err} {ev2_err}")
    first_outcome = ev1["results"][0]["outcome"] if ev1.get("results") else None
    duplicate_outcome = ev2["results"][0]["outcome"] if ev2.get("results") else None
    assert_true(first_outcome == "admitted", f"event not admitted: {ev1}")
    assert_true(duplicate_outcome == "duplicate", f"event not deduped: {ev2}")
    run_id = ev1["results"][0].get("run_id")
    event_task_id = ev1["results"][0].get("task_id")
    assert_true(event_task_id, f"event run has no task: {ev1}")
    # Isolated completion of the linked task; the automation reconciler then
    # transitions the outbound run to draft-ready.
    env.sql(
        f"update mission_tasks set state='reported',updated_at_ms={late} where id={int(event_task_id)}"
    )
    reconcile_rc, reconcile, reconcile_err = env.cli_json(
        ["automation", "tick", "--now-ms", str(late + 500), "--json"]
    )
    assert_true(reconcile_rc == 0, f"reconcile tick failed: {reconcile_err}")

    deliver_rc, deliver, deliver_err = env.cli_json(
        ["automation", "deliver", "--run-id", str(run_id), "--now-ms", str(late + 1000), "--json"],
        allow_rc=(0, 1),
    )
    outbound = deliver.get("outbound_state", {}) if isinstance(deliver, dict) else {}
    assert_true(
        outbound.get("kind") == "publish_blocked",
        f"unauthorized outbound was not kept as draft: {deliver} {deliver_err}",
    )
    timeline = env.sql_json(
        f"""select jsonb_agg(jsonb_build_object(
            'automation',automation_id,'run',id,'status',status,'dedup',dedup_key,
            'outbound',outbound_state,'decision',decision_needed,'cost',cost_usd_micros)
            order by id) from spawn_automation_runs where mission_id={mid}"""
    )
    skip_runs = [r for r in timeline if r["automation"] == skip_id]
    catch_runs = [r for r in timeline if r["automation"] == catch_id]
    assert_true(len(skip_runs) == 0, f"skip policy produced runs: {skip_runs}")
    assert_true(len(catch_runs) == 1, f"catch-up should produce one run: {catch_runs}")
    status, api = env.http("GET", f"/api/automations")
    assert_true(status == 200 and isinstance(api.get("timeline"), list), "automation API unavailable")
    return {
        "status": "PARTIAL_ISOLATED",
        "expected": "Three missed slots skip zero runs; catch-up creates one; event replay is duplicate; unapproved outbound remains draft/blocked.",
        "observed": {
            "mission_id": mid,
            "skip_tick_lines": skip_tick.get("lines"),
            "catch_tick_lines": catch_tick.get("lines"),
            "event_first": first_outcome,
            "event_duplicate": duplicate_outcome,
            "event_run_id": run_id,
            "event_task_id": event_task_id,
            "reconcile_lines": reconcile.get("lines") if isinstance(reconcile, dict) else None,
            "deliver_rc": deliver_rc,
            "outbound_state": deliver.get("outbound_state") if isinstance(deliver, dict) else deliver_err[:500],
            "runs": timeline,
            "api_summary": api.get("summary"),
        },
        "live_only_boundary": (
            "No real client was disconnected overnight and no browser localStorage draft was "
            "tested. The clock is advanced deterministically; real external delivery and "
            "browser refresh/re-login persistence remain live-only."
        ),
        "reproducible_cmd": DEFAULT_REPRO,
    }


def seed_cost_sample(env: Environment, mission_id: int) -> dict[str, Any]:
    now = now_ms()
    repo_head = env.repo_head
    assert_true(SHA40_RE.match(repo_head), f"repo_head is not a 40-hex SHA: {repo_head}")
    jobs: list[str] = []
    for idx in range(1, 18):
        job_id = f"s7job{idx:04d}a"
        jobs.append(job_id)
        model = "model-api/requested-sim" if idx <= 2 else "model-api/missing-sim"
        env.sql(
            f"""insert into spawn_remote_jobs
            (job_id,cell_id,kind,state,mission_id,task_id,spec,cost,enqueued_at_ms,finished_at_ms,
             exit_code,attempts,base_commit)
            values ({sql_literal(job_id)},'c0','agent','completed',{mission_id},NULL,
            {sql_literal({'inputs': {'engine': 'claude', 'model': model}})}::jsonb,
            '{{"agent_claude":1}}'::jsonb,{now-600000},{now-idx*1000},0,1,
            {sql_literal(repo_head)})"""
        )
    for idx, job_id in enumerate(jobs[:2], start=1):
        message_id = f"s7-msg-{idx}"
        env.sql(
            f"""insert into spawn_cost_messages
            (message_id,execution_id,agent_id,session_id,task_id,mission_id,model,at_ms,
             input_tokens,output_tokens,cache_write_tokens,cache_read_tokens,usd,rates,
             event_id,event_at_ms,recorded_at_ms,usage_source,requested_model)
            values ({sql_literal(message_id)},{sql_literal('exec_'+job_id)},'agent-s7','session-s7',
            NULL,{mission_id},'vendor/reported-sim',{now-idx*1000},100000,10000,0,0,
            0.12,'{{"input":3,"output":15,"cache_write":3.75,"cache_read":0.3}}'::jsonb,
            0,{now-idx*1000},{now},'claude','model-api/requested-sim')"""
        )
    return {"jobs": jobs, "messages": ["s7-msg-1", "s7-msg-2"]}


def scenario_s7(env: Environment) -> dict[str, Any]:
    mid = env.mission("S7 single reconciliation")
    sample = seed_cost_sample(env, mid)
    repo_head = env.repo_head
    cost_path = f"/api/cost?window=24h&mission={mid}"
    status, cost1 = env.http("GET", cost_path)
    assert_true(status == 200, f"cost API {status}")
    coverage = cost1.get("coverage", {})
    assert_true(coverage.get("total") == 17, f"coverage total={coverage.get('total')}")
    assert_true(coverage.get("with_usage") == 2, f"with_usage={coverage.get('with_usage')}")
    assert_true(coverage.get("missing") == 15, f"missing={coverage.get('missing')}")
    assert_true(coverage.get("model_mismatch") == 2, f"mismatch={coverage.get('model_mismatch')}")
    assert_true(coverage.get("outcomes", {}).get("completed") == 17, f"outcomes={coverage.get('outcomes')}")
    status, cost2 = env.http("GET", cost_path)
    coverage2 = cost2.get("coverage", {})
    assert_true(
        json.dumps(coverage, sort_keys=True) == json.dumps(coverage2, sort_keys=True),
        "fixed-watermark coverage changed between recomputations",
    )
    before_bill = cost1.get("reconciliation", {}).get("summary", {})
    assert_true(before_bill.get("status") == "unreconciled_no_bill", f"expected no-bill state: {before_bill}")

    csv_path = env.work / "s7-bill.csv"
    period_start = now_ms() - 86_400_000
    period_end = now_ms() + 1000
    csv_path.write_text(
        "source,document_id,line_key,currency,period_start_ms,period_end_ms,amount,model,usage_source,message_id,execution_id,account\n"
        f"sim-vendor,s7-doc-001,line-1,USD,{period_start},{period_end},0.120000,"
        "vendor/reported-sim,claude,s7-msg-1,exec_s7job0001a,sim-vendor\n"
        f"sim-vendor,s7-doc-unmatched,line-missing-receipt,USD,{period_start},{period_end},0.070000,"
        ",,,,sim-vendor\n"
        f"sim-vendor,s7-doc-fx,line-fx,EUR,{period_start},{period_end},0.030000,"
        "vendor/reported-sim,claude,s7-msg-2,exec_s7job0002a,sim-vendor\n",
        encoding="utf-8",
    )
    rc, imported, err = env.cli_json(["cost", "bill", "import", "--csv", str(csv_path)])
    assert_true(rc == 0 and imported.get("inserted") == 3, f"bill import failed: {err} {imported}")
    rc, duplicate_import, err = env.cli_json(["cost", "bill", "import", "--csv", str(csv_path)])
    assert_true(rc == 0 and duplicate_import.get("inserted") == 0 and duplicate_import.get("skipped_duplicate") == 3, f"duplicate import changed rows: {duplicate_import}")
    bill_count = env.sql_json("select count(*) from spawn_cost_bills")
    assert_true(bill_count == 3, f"bill rows={bill_count}")
    missing_receipt_lines = env.sql_json(
        """select count(*) from spawn_cost_bills
           where source='sim-vendor' and document_id='s7-doc-unmatched'
             and execution_id is null and message_id is null"""
    )
    assert_true(missing_receipt_lines == 1, f"missing receipt line count={missing_receipt_lines}")
    attested = env.sql_json(
        "select count(*) from spawn_cost_messages where attestation_kind='bill' and attestation_ref like 'sim-vendor:s7-doc-001:%'"
    )
    assert_true(attested == 1, f"attestation count={attested}")

    # Assert the ACTUAL /api/cost reconciliation output after import. The
    # unmatched line has no execution_id/message_id, so it is a pool-level bill
    # allocation (summed into pool_actual_usd) rather than a per-execution
    # receipt link; its document is honestly reported "reconciled" (USD with
    # an in-window estimate) and must not be mislabeled unreconciled.
    status, cost_after_import = env.http("GET", cost_path)
    assert_true(status == 200, f"cost API after bill import {status}")
    post_rec = cost_after_import.get("reconciliation", {})
    post_summary = post_rec.get("summary", {})
    post_docs = {
        doc.get("document_id"): doc
        for doc in post_rec.get("documents", [])
        if isinstance(doc, dict)
    }
    unmatched_doc = post_docs.get("s7-doc-unmatched")
    assert_true(
        isinstance(unmatched_doc, dict) and unmatched_doc.get("status") == "reconciled",
        f"s7-doc-unmatched must be reported reconciled as a pool-level line, not unreconciled: {unmatched_doc}",
    )
    assert_true(
        unmatched_doc.get("unreconciled_reason") is None,
        f"unmatched pool document unexpectedly carries an unreconciled reason: {unmatched_doc}",
    )
    fx_doc = post_docs.get("s7-doc-fx")
    assert_true(
        isinstance(fx_doc, dict) and fx_doc.get("status") == "unreconciled_missing_fx",
        f"EUR document must remain unreconciled: {fx_doc}",
    )
    assert_true(
        post_summary.get("status") == "unreconciled_missing_fx"
        and post_summary.get("unreconciled_reasons") == ["missing_fx:EUR"],
        f"overall reconciliation should fail only on missing EUR FX: {post_summary}",
    )
    pool_amount = float(
        env.sql_text(
            """select coalesce(sum(amount),0) from spawn_cost_bills
               where source='sim-vendor' and document_id='s7-doc-unmatched'
                 and execution_id is null and message_id is null"""
        )
    )
    assert_true(abs(pool_amount - 0.07) < 1e-9, f"pool-level unmatched amount={pool_amount}")
    linked_receipt_lines = env.sql_json(
        """select count(*) from spawn_cost_bills
           where source='sim-vendor'
             and (execution_id is not null or message_id is not null)"""
    )
    assert_true(linked_receipt_lines == 2, f"linked receipt lines={linked_receipt_lines}")
    allocation_basis = post_rec.get("allocation_basis")
    assert_true(
        isinstance(allocation_basis, str) and allocation_basis in {"estimated_usd", "tokens", "none"},
        f"unexpected allocation basis: {allocation_basis}",
    )

    # Timeout with possible charge and a retried chain must be flagged, not auto-reversed.
    timeout_job = "s7timeout01a"
    env.sql(
        f"""insert into spawn_remote_jobs
        (job_id,cell_id,kind,state,mission_id,spec,cost,enqueued_at_ms,finished_at_ms,
         exit_code,attempts,result)
        values ({sql_literal(timeout_job)},'c0','agent','dead_letter',{mid},
        '{{"inputs":{{"engine":"claude","model":"model-api/requested-sim"}},"timeout_possible_charge":true}}'::jsonb,
        '{{"agent_claude":1}}'::jsonb,{now_ms()-120000},{now_ms()-60000},1,2,
        '{{"reason":"request_timeout"}}'::jsonb);
        insert into spawn_cost_messages
        (message_id,execution_id,agent_id,session_id,task_id,mission_id,model,at_ms,
         input_tokens,output_tokens,cache_write_tokens,cache_read_tokens,usd,rates,
         event_id,event_at_ms,recorded_at_ms,usage_source,requested_model)
        values ('s7-timeout-msg',{sql_literal('exec_'+timeout_job)},'agent-s7','session-s7',NULL,{mid},
        'vendor/reported-sim',{now_ms()-60000},1000,100,0,0,0.0015,
        '{{"input":3,"output":15,"cache_write":3.75,"cache_read":0.3}}'::jsonb,
        0,{now_ms()-60000},{now_ms()},'claude','model-api/requested-sim')"""
    )
    status, timeout_cost = env.http(
        "GET",
        f"/api/cost?window=24h&mission={mid}",
    )
    assert_true(status == 200, "timeout cost window failed")
    rec = timeout_cost.get("reconciliation", {})
    assert_true(
        rec.get("summary", {}).get("status") == "unreconciled_missing_fx",
        f"unsupported currency should remain explicitly unreconciled: {rec.get('summary')}",
    )
    fx_docs = [d for d in rec.get("documents", []) if d.get("document_id") == "s7-doc-fx"]
    assert_true(
        len(fx_docs) == 1 and fx_docs[0].get("status") == "unreconciled_missing_fx",
        f"EUR document not marked unreconciled: {fx_docs}",
    )
    potential = rec.get("summary", {}).get("potential_duplicate_charges")
    assert_true(potential and potential >= 1, f"duplicate charge not flagged: {rec.get('summary')}")
    # Timeout-with-retry risk is flagged but never auto-reversed.
    assert_true(
        rec.get("summary", {}).get("auto_reversed") is False,
        f"summary.auto_reversed must be explicitly false: {rec.get('summary')}",
    )
    duplicate_execs = [
        e for e in rec.get("executions", []) if e.get("potential_duplicate_charge") is True
    ]
    timeout_exec = next(
        (e for e in rec.get("executions", []) if e.get("execution") == "exec_s7timeout01a"),
        None,
    )
    assert_true(
        timeout_exec is not None and timeout_exec.get("potential_duplicate_charge") is True,
        f"timeout execution not flagged in API body: {timeout_exec}",
    )
    assert_true(
        all(e.get("auto_reversed") is False for e in duplicate_execs),
        f"duplicate-charge execution was auto-reversed: {duplicate_execs}",
    )
    return {
        "status": "PARTIAL_ISOLATED",
        "expected": "17 executions split 2 with usage / 15 missing; bill import is idempotent; pool-level unmatched bill line is distinguished from missing per-execution receipt linkage; EUR FX stays unreconciled; timeout duplicate risk is flagged without auto-reversal.",
        "observed": {
            "sample_jobs": len(sample["jobs"]),
            "base_commit": repo_head,
            "coverage": {
                k: coverage.get(k)
                for k in ["total", "collected", "missing", "with_usage", "model_mismatch", "unpriced"]
            },
            "outcomes": coverage.get("outcomes"),
            "fixed_watermark_equal": True,
            "initial_reconciliation": before_bill.get("status"),
            "bill_import": imported,
            "duplicate_import": duplicate_import,
            "bill_rows": bill_count,
            "bill_linkage": {
                "unlinked_pool_lines": missing_receipt_lines,
                "unlinked_pool_amount_usd": pool_amount,
                "linked_receipt_lines": linked_receipt_lines,
                "pool_allocation_basis": allocation_basis,
                "unmatched_document_status": unmatched_doc.get("status"),
                "unmatched_document_reason": unmatched_doc.get("unreconciled_reason"),
            },
            "bill_attested_messages": attested,
            "post_import_summary": {
                k: post_summary.get(k)
                for k in ["status", "unreconciled_reasons", "actual_usd", "estimated_usd", "potential_duplicate_charges", "auto_reversed"]
            },
            "reconciliation_status": rec.get("summary", {}).get("status"),
            "bill_documents": [
                {k: doc.get(k) for k in ["source", "document_id", "status", "unreconciled_reason"]}
                for doc in rec.get("documents", [])
            ],
            "potential_duplicate_charges": potential,
            "duplicate_execution_ids": [e.get("execution") for e in duplicate_execs],
            "duplicate_reason": next(
                (e.get("duplicate_charge_reason") for e in rec.get("executions", []) if e.get("potential_duplicate_charge")),
                None,
            ),
            "auto_reversed_summary": rec.get("summary", {}).get("auto_reversed"),
            "auto_reversed_executions": [e.get("auto_reversed") for e in duplicate_execs],
        },
        "live_only_boundary": (
            "Jobs/messages are SQL-seeded and the bill is a synthetic sanitized CSV, not a real "
            "vendor invoice or signed provider receipt. The harness proves coverage, idempotent "
            "import, pool-level allocation semantics, missing per-execution receipt linkage, "
            "missing-FX classification, and timeout duplicate flagging with no auto-reversal; "
            "real invoice matching, a live FX source, and real timeout-to-charge settlement remain "
            "live-only."
        ),
        "live_only_checkboxes": [
            "real redacted vendor invoice and signed provider receipt",
            "real FX rate feed and payment/settlement status",
            "real timeout-then-charge behavior from the model provider",
        ],
        "reproducible_cmd": DEFAULT_REPRO,
    }


def create_feature_fixture(env: Environment) -> tuple[pathlib.Path, int, str, str]:
    repo = env.work / "feature-repo"
    env._harness_rmtree(repo)
    (repo / "docs" / "feature-map").mkdir(parents=True, exist_ok=True)
    (repo / "gate").mkdir(exist_ok=True)
    (repo / "backlog").mkdir(exist_ok=True)
    (repo / HARNESS_OWNER_MARKER).write_text(
        "owner=epic-727-isolated-harness\n", encoding="utf-8"
    )
    registry = {
        "schema_version": 1,
        "initiative_id": "w5-isolated",
        "boundary": {
            "project_name": "W5 isolated feature fixture",
            "description": "Synthetic registry for signed proof verification.",
            "included_categories": ["tracked-source"],
            "exclusions": [],
        },
        "intent": [
            {
                "id": "w5-intent",
                "statement": "Isolated proof must preserve deployment, evidence, and live status truth.",
                "examples": [],
                "counterexamples": [],
            }
        ],
        "features": [
            {
                "id": "w5-isolated-feature",
                "title": "W5 isolated proof feature",
                "kind": "capability",
                "summary": "Synthetic feature used only for signed verification and tamper rejection.",
                "files": ["README.md"],
                "relations": [],
                "derives_from": ["w5-intent"],
                "provenance": {
                    "objectives": [],
                    "tasks": [],
                    "agents": [],
                    "commits": [],
                    "tests": [],
                    "deploys": [],
                    "artifacts": [],
                    "discussions": [],
                },
                "verification": {
                    "check": {"kind": "test", "command": "true"},
                    "invariants": ["leases_respected"],
                },
            }
        ],
    }
    (repo / "docs" / "feature-map" / "registry.json").write_text(
        json.dumps(registry, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    (repo / "README.md").write_text("# W5 proof fixture\n", encoding="utf-8")
    env.git(["init", "-q"], repo)
    env.git(["add", "README.md", "docs/feature-map/registry.json"], repo)
    env.git(["commit", "-qm", "feature baseline"], repo)
    sha = env.git(["rev-parse", "HEAD"], repo)
    mid = env.mission("S8 live traceability", source=repo)
    rc, _, err = env.cli_json(
        [
            "mission", "configure", "--id", str(mid), "--gate", str(repo / "gate"),
            "--resident", f"w5-s8-{mid}", "--backlog", str(repo / "backlog"),
            "--features", str(repo / "docs" / "feature-map" / "registry.json"),
        ]
    )
    assert_true(rc == 0, f"feature mission configure failed: {err}")
    return repo, mid, sha, sha


def generate_signing_key(env: Environment) -> tuple[pathlib.Path, str]:
    pem = env.work / "s8-signing.pem"
    key_hex = env.work / "s8-signing.key"
    pub_der = env.work / "s8-public.der"
    openssl_env = {"PATH": os.defpath}
    subprocess.run(["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(pem)],
                   env=openssl_env, check=True, capture_output=True)
    der = subprocess.run(
        ["openssl", "pkey", "-in", str(pem), "-outform", "DER"],
        env=openssl_env, check=True, capture_output=True,
    ).stdout
    seed = der[-32:].hex()
    key_hex.write_text(seed, encoding="utf-8")
    key_hex.chmod(0o600)
    pub = subprocess.run(
        ["openssl", "pkey", "-in", str(pem), "-pubout", "-outform", "DER"],
        env=openssl_env, check=True, capture_output=True,
    ).stdout[-32:]
    public_b64u = base64.urlsafe_b64encode(pub).decode().rstrip("=")
    pub_der.write_bytes(pub)
    return key_hex, public_b64u


def require_zero_live(mission: dict[str, Any]) -> int:
    count = mission["release_evidence"]["verification"]["counts"]["live"]
    assert_true(type(count) is int and count == 0, f"expected integer live count 0, got {count!r}")
    return count


def scenario_s8(env: Environment) -> dict[str, Any]:
    repo, mid, sha1, _ = create_feature_fixture(env)
    key_path, public_b64u = generate_signing_key(env)
    gate_scenarios = REPO_ROOT / "rsi" / "scenarios"
    rc, statement, err = env.cli_json(
        [
            "features", "verify", "--commit", sha1, "--repo", str(repo),
            "--mission", str(mid), "--signer", "w5-isolated-verifier",
            "--key", str(key_path), "--incremental", "--only", "w5-isolated-feature",
            "--gate", str(gate_scenarios),
        ],
        allow_rc=(0, 1),
    )
    assert_true(rc == 0 and isinstance(statement, dict) and statement.get("commit") == sha1, f"signed verify failed: {err} {statement}")
    assert_true("input_digest" in json.dumps(statement), "incremental statement lacks input_digest")
    verifier_digest = statement["verifier_digest"]
    trust_file = env.work / "trust.json"
    trust_file.write_text(
        json.dumps(
            {
                "gate_keys": {"w5-isolated-verifier": public_b64u},
                "gate_verifier_digests": {
                    "w5-isolated-verifier": [verifier_digest]
                },
            },
            indent=2,
        ),
        encoding="utf-8",
    )
    env.restart_serve(trust_file=trust_file)

    observe_rc, observe, observe_err = env.cli_json(
        [
            "features", "observe", "--mission", str(mid), "--commit", sha1,
            "--route", "/api/home", "--status", "healthy",
            "--source", "isolated-e2e", "--detail", "isolated runtime probe",
        ]
    )
    assert_true(observe_rc == 0 and observe.get("status") == "healthy", f"observe failed: {observe_err} {observe}")

    rc, reuse_stmt, reuse_err = env.cli_json(
        [
            "features", "verify", "--commit", sha1, "--repo", str(repo),
            "--mission", str(mid), "--signer", "w5-isolated-verifier",
            "--key", str(key_path), "--incremental", "--dry-run",
            "--only", "w5-isolated-feature", "--gate", str(gate_scenarios),
        ],
        allow_rc=(0, 1),
    )
    assert_true(rc == 0 and "reused=1" in reuse_err, f"valid proof not reused: {reuse_err} {reuse_stmt}")

    # Deployment facts: successful release, failed rollout, successful rollback, new release.
    c2 = "2222222222222222222222222222222222222222"
    c3 = "3333333333333333333333333333333333333333"
    for head, ok, reason in [
        (sha1, True, "isolated deploy baseline"),
        (c2, False, "isolated failed rollout"),
        (sha1, True, "isolated rollback to baseline"),
        (c3, True, "isolated new release"),
    ]:
        rc, deployed, err = env.cli_json(
            ["mission", "deployed", "--head", head, "--ok", "true" if ok else "false",
             "--by", "owner", "--reason", reason]
        )
        assert_true(rc == 0, f"deploy record failed: {err}")

    status, features = env.http("GET", "/api/features")
    assert_true(status == 200, f"features API {status}")
    live_anchor = features.get("live_anchor") or {}
    assert_true(live_anchor.get("head") == c3, f"live anchor not newest successful deploy: {live_anchor}")
    mission_map = next((m for m in features.get("missions", []) if m.get("id") == mid), None)
    assert_true(mission_map is not None, "fixture mission missing from feature API")
    feature_row = next((f for f in mission_map.get("features", []) if f.get("id") == "w5-isolated-feature"), None)
    assert_true(feature_row is not None, "feature card missing")
    deploy_live_count = require_zero_live(mission_map)

    # Replace the signature with a syntactically valid but wrong Ed25519
    # signature. CA proof resolution must refuse to reuse/promote it.
    wrong_sig = base64.urlsafe_b64encode(b"\0" * 64).decode().rstrip("=")
    env.sql(
        f"""update mission_feature_attestations set signature={sql_literal(wrong_sig)}
        where mission_id={mid} and commit={sql_literal(sha1)} and signer='w5-isolated-verifier'"""
    )
    rc, tampered_stmt, tamper_err = env.cli_json(
        [
            "features", "verify", "--commit", sha1, "--repo", str(repo),
            "--mission", str(mid), "--signer", "w5-isolated-verifier",
            "--key", str(key_path), "--incremental", "--dry-run",
            "--only", "w5-isolated-feature", "--gate", str(gate_scenarios),
        ],
        allow_rc=(0, 1),
    )
    assert_true(rc == 0 and "reused=0" in tamper_err and "executed=1" in tamper_err,
                f"tampered proof was reused: rc={rc} stderr={tamper_err} stmt={tampered_stmt}")

    # Remove the invalid fixture row and issue a fresh real signed baseline.
    env.sql(
        f"""delete from mission_feature_attestations
        where mission_id={mid} and commit={sql_literal(sha1)} and signer='w5-isolated-verifier'"""
    )
    rc, statement2, err = env.cli_json(
        [
            "features", "verify", "--commit", sha1, "--repo", str(repo),
            "--mission", str(mid), "--signer", "w5-isolated-verifier",
            "--key", str(key_path), "--incremental", "--only", "w5-isolated-feature",
            "--gate", str(gate_scenarios),
        ],
        allow_rc=(0, 1),
    )
    assert_true(rc == 0, f"re-sign failed: {err}")
    status, late_features = env.http("GET", "/api/features")
    assert_true(status == 200, f"late features API {status}")
    late_mission = next((m for m in late_features["missions"] if m.get("id") == mid), None)
    assert_true(late_mission is not None, "fixture mission missing after late attestation")
    live_count = require_zero_live(late_mission)
    probe_rows = env.sql_json(
        f"""select jsonb_agg(jsonb_build_object('target',target,'status',status,'source',source))
        from mission_feature_runtime_probes where mission_id={mid}"""
    )
    return {
        "status": "PARTIAL_ISOLATED",
        "expected": "Deployment version, trusted proof, feature card, rollback, tamper and late proof are separated; no proof means no Live promotion.",
        "observed": {
            "mission_id": mid,
            "commit": sha1,
            "verifier_digest": verifier_digest,
            "runtime_probe": observe,
            "deploy_events": 4,
            "latest_deploy": (features.get("deploy") or {}).get("head"),
            "live_anchor_head": live_anchor.get("head"),
            "feature_id": feature_row.get("id"),
            "feature_single_truth": feature_row.get("single_truth", {}).get("kind"),
            "live_count_after_new_deploy": deploy_live_count,
            "live_count_after_late_attestation": live_count,
            "valid_reuse_stderr": reuse_err[-500:],
            "tampered_reuse_stderr": tamper_err[-500:],
            "tampered_verify_rc": rc,
            "runtime_probe_rows": probe_rows,
            "server_build_head": features.get("server_build_head"),
        },
        "live_only_boundary": (
            "No production host deployment, systemd rollback, trusted verification endpoint, or "
            "real runtime observation is used. Deployment records and feature attestations are "
            "isolated control-plane fixtures; the production deploy/rollback chain remains live-only."
        ),
        "reproducible_cmd": DEFAULT_REPRO,
    }


DEFAULT_REPRO = (
    "CARGO_TARGET_DIR=/data01/autoprogram/w5-target/w5-1 "
    "TMPDIR=/data01/autoprogram/w5-tmp/w5-1 "
    "python3 -I evals/epic-727/run_scenarios.py "
    "--out /data01/autoprogram/artifacts/wave5/epic-727-scorecard.json"
)

SCENARIOS = [
    ("S1", "接入即用 / First configuration", scenario_s1),
    ("S2", "单账号耗尽 / Single-account exhaustion", scenario_s2),
    ("S3", "所有订阅耗尽 / All subscriptions exhausted", scenario_s3),
    ("S4", "节点中断 / Node interruption", scenario_s4),
    ("S5", "模型交接 / Model handoff", scenario_s5),
    ("S6", "离线一夜 / Overnight offline", scenario_s6),
    ("S7", "单次对账 / Single reconciliation", scenario_s7),
    ("S8", "Live 可追溯 / Live traceability", scenario_s8),
]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=pathlib.Path, default=DEFAULT_OUT)
    parser.add_argument("--work-dir", type=pathlib.Path, default=DEFAULT_WORK)
    parser.add_argument("--pg-root", type=pathlib.Path, default=DEFAULT_PG_ROOT)
    parser.add_argument("--cargo-target-dir", type=pathlib.Path, default=DEFAULT_TARGET)
    parser.add_argument("--spawn-bin", type=pathlib.Path, default=None)
    parser.add_argument("--only", choices=[sid for sid, _, _ in SCENARIOS], action="append")
    args = parser.parse_args()

    env = Environment(args)
    results: list[dict[str, Any]] = []
    version = env.version_info()  # Reject stale/unattributed binaries before touching PG.
    try:
        env.setup()
        version["postgres_version"] = env.postgres_version
        started = now_ms()
        selected = set(args.only or [sid for sid, _, _ in SCENARIOS])
        for scenario_id, name, runner in SCENARIOS:
            if scenario_id not in selected:
                continue
            scenario_started = now_ms()
            try:
                payload = runner(env)
                status = payload["status"]
                observed = payload.get("observed", {})
                boundary = payload["live_only_boundary"]
                expected = payload["expected"]
            except Exception as error:  # report every scenario honestly
                status = "FAIL"
                observed = {"error": f"{type(error).__name__}: {error}"}
                boundary = (
                    "The isolated harness failed before completing this scenario; inspect "
                    "observed.error and the disposable server/database logs."
                )
                expected = "All product-path assertions in the scenario should pass."
                payload = {}
            results.append(
                {
                    "id": scenario_id,
                    "name": name,
                    "status": status,
                    "expected": expected,
                    "observed": redact(observed),
                    "reproducible_cmd": DEFAULT_REPRO,
                    "redacted_evidence": redact(
                        payload.get("redacted_evidence", observed)
                    ),
                    "live_only_boundary": boundary,
                    "live_only_checkboxes": payload.get("live_only_checkboxes", []),
                    "duration_ms": now_ms() - scenario_started,
                }
            )
            print(f"{scenario_id} {status}", flush=True)
    finally:
        env.cleanup()

    version = locals().get("version", {})
    started = locals().get("started", now_ms())
    expected_ids = [sid for sid, _, _ in SCENARIOS]
    present_ids = [r["id"] for r in results]
    missing_ids = [sid for sid in expected_ids if sid not in present_ids]
    counts = {
        status: sum(r["status"] == status for r in results)
        for status in ("VERIFIED_ISOLATED", "PARTIAL_ISOLATED", "FAIL")
    }
    # Honest overall verdict. A scorecard is only "complete" when all eight
    # scenarios ran. Any failure or missing scenario is FAILED; all-verified is
    # ALL_VERIFIED_ISOLATED; eight clean runs with partial live boundaries is
    # ISOLATED_PARTIAL_EVIDENCE_NO_FAILURES.
    if env.teardown_errors or counts["FAIL"] > 0 or missing_ids or len(present_ids) < len(expected_ids):
        overall_status = "FAILED"
    elif all(r["status"] == "VERIFIED_ISOLATED" for r in results):
        overall_status = "ALL_VERIFIED_ISOLATED"
    elif (
        len(present_ids) == len(expected_ids)
        and counts["FAIL"] == 0
        and counts["PARTIAL_ISOLATED"] >= 1
    ):
        overall_status = "ISOLATED_PARTIAL_EVIDENCE_NO_FAILURES"
    else:
        overall_status = "FAILED"

    baseline_checkboxes = [
        "real multi-hour client disconnect and browser draft recovery",
        "real vendor OAuth/subscription login and revocation",
        "real vendor quota window and timed account recovery",
        "real Keep-agent lease and production account-pool discovery",
        "real redacted provider invoice/signed receipt and FX rate feed",
        "real production host deploy/rollback and trusted verification endpoint",
        "real spawn-node binary disconnect/replacement and cross-host CAS transfer",
        "real model-provider call and native session compatibility",
        "production overnight supervisor wake consumption",
    ]
    scenario_checkboxes = [
        item
        for result in results
        for item in result.get("live_only_checkboxes", [])
        if isinstance(item, str) and item
    ]
    live_only_checkboxes = list(
        dict.fromkeys(baseline_checkboxes + scenario_checkboxes)
    )
    scorecard = {
        "schema": "epic-727-isolated-scorecard/v1",
        "issue": ISSUE,
        "generated_at_ms": now_ms(),
        "started_at_ms": started,
        "duration_ms": now_ms() - started,
        "environment": redact(version),
        "isolation": {
            "postgres_root": str(args.pg_root),
            "postgres_owner_marker": PG_OWNER_MARKER,
            "postgres_port": env.pg_port,
            "protected_ports": sorted(PROTECTED_PORTS),
            "spawn_http_port": env.http_port,
            "spawn_database": "postgres",
            "ambient_spawn_database_url": "replaced with disposable owner URL",
            "ambient_spawn_serve_database_url": "not inherited",
            "vendor_simulation": "local HTTP receiver implemented by this harness",
            "keep_simulation": "local Unix-socket HTTP state implemented by this harness",
            "node_simulation": "database-backed node/job protocol fixture; no real spawn-node binary",
            "teardown_errors": env.teardown_errors,
            "secrets_in_scorecard": "none; account identifiers and emails are masked and URLs omit userinfo",
        },
        "scenarios_expected": len(expected_ids),
        "scenarios_present": len(present_ids),
        "missing_scenarios": missing_ids,
        "counts": counts,
        "overall_status": overall_status,
        "live_only_checkboxes": live_only_checkboxes,
        "scenarios": results,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    # Final global redaction pass: every top-level field (including boundaries,
    # expected text, and teardown errors) must be free of raw emails/secrets.
    scorecard = redact(scorecard)
    args.out.write_text(json.dumps(scorecard, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(
        json.dumps(
            {
                "out": str(args.out),
                "overall_status": overall_status,
                "counts": counts,
                "missing_scenarios": missing_ids,
                "teardown_errors": env.teardown_errors,
            },
            ensure_ascii=False,
        ),
        flush=True,
    )
    return 1 if overall_status == "FAILED" else 0


if __name__ == "__main__":
    sys.exit(main())
