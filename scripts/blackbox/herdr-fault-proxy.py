#!/usr/bin/env python3
"""JSON-RPC fault-injection proxy in front of `spawn-hc` (herdr-core) for scenarios."""

import argparse
import contextlib
import json
import os
import signal
import socket
import subprocess
import sys
import threading
import time


def read_text(path):
    try:
        with open(path, "r", encoding="utf-8") as fh:
            return fh.read()
    except OSError:
        return ""


def terminal_matches(label, target):
    if not label or not target:
        return False
    strip = lambda s: s[6:] if s.startswith("spawn-") else s
    return label == target or strip(label) == strip(target)


def norm(text):
    return (text or "").lower().replace("_", "-")


def iter_json_lines(sock):
    buf = b""
    while True:
        chunk = sock.recv(65536)
        if not chunk:
            break
        buf += chunk
        while b"\n" in buf:
            raw, buf = buf.split(b"\n", 1)
            try:
                msg = json.loads(raw.decode("utf-8"))
            except (ValueError, UnicodeDecodeError):
                msg = None
            yield raw, msg


class FaultPolicy:
    def __init__(self, args):
        self.log_path = args.log
        self.read_delay_ms = args.read_delay_ms
        self.refuse_stage_terminals = args.refuse_stage_terminals
        self.refuse_stage_file = args.refuse_stage_file
        self.refuse_stage_agents = [spec.split(":", 1) for spec in (args.refuse_stage_agent or [])]
        self.refuse_kill_file = args.refuse_kill_file
        self.log_lock = threading.Lock()

    def record(self, method):
        if not self.log_path:
            return
        name = "capture-pane" if method == "terminal.read" else method
        with self.log_lock, open(self.log_path, "a", encoding="utf-8") as fh:
            fh.write(f"{int(time.time() * 1000)} {name}\n")

    def maybe_delay(self, method):
        if method == "terminal.read" and self.read_delay_ms > 0:
            time.sleep(self.read_delay_ms / 1000.0)

    def refuses_kill(self):
        return bool(self.refuse_kill_file and os.path.exists(self.refuse_kill_file))

    def should_pend_stage(self, info):
        labels = info.get("labels") if isinstance(info, dict) else None
        if not isinstance(labels, dict):
            return False
        term, ws = labels.get("spawn_terminal", ""), labels.get("spawn_workspace", "")
        if self.refuse_stage_terminals:
            for item in (ln.strip() for ln in read_text(self.refuse_stage_terminals).splitlines() if ln.strip()):
                if terminal_matches(term, item):
                    return True
        if self.refuse_stage_file:
            held = read_text(self.refuse_stage_file).strip()
            if held and terminal_matches(term, held):
                return True
        nws, nterm = norm(ws), norm(term)
        for flag_file, substr in self.refuse_stage_agents:
            if os.path.exists(flag_file) and (norm(substr) in nws or norm(substr) in nterm):
                return True
        return False


def relay_upstream_to_client(up_sock, cli_sock, pending, pending_lock, policy):
    try:
        for raw, msg in iter_json_lines(up_sock):
            out = raw
            if isinstance(msg, dict) and "id" in msg and "result" in msg:
                with pending_lock:
                    method = pending.pop(msg.get("id"), None)
                if method == "terminal.get" and isinstance(msg.get("result"), dict) and policy.should_pend_stage(msg["result"]):
                    msg["result"]["reason"] = "spawn_pending"
                    out = json.dumps(msg, separators=(",", ":")).encode("utf-8")
            cli_sock.sendall(out + b"\n")
    except OSError:
        return
    finally:
        with contextlib.suppress(OSError):
            cli_sock.shutdown(socket.SHUT_WR)


def handle_client(cli_sock, upstream_path, policy):
    try:
        up_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        up_sock.connect(upstream_path)
    except OSError:
        cli_sock.close()
        return

    pending, pending_lock = {}, threading.Lock()
    t = threading.Thread(target=relay_upstream_to_client, args=(up_sock, cli_sock, pending, pending_lock, policy), daemon=True)
    t.start()
    try:
        for raw, msg in iter_json_lines(cli_sock):
            if isinstance(msg, dict) and isinstance(msg.get("method"), str):
                method, req_id = msg["method"], msg.get("id")
                policy.record(method)
                policy.maybe_delay(method)
                if method == "terminal.kill" and policy.refuses_kill():
                    if req_id is not None:
                        err = {
                            "jsonrpc": "2.0", "id": req_id,
                            "error": {"code": -32000, "message": "kill-session refused by the scenario", "data": {"kind": "refused"}},
                        }
                        cli_sock.sendall((json.dumps(err) + "\n").encode("utf-8"))
                    continue
                if req_id is not None:
                    with pending_lock:
                        pending[req_id] = method
            up_sock.sendall(raw + b"\n")
    except OSError:
        return
    finally:
        with contextlib.suppress(OSError):
            up_sock.shutdown(socket.SHUT_WR)
        t.join(timeout=2.0)
        up_sock.close()
        cli_sock.close()


def socket_alive(path):
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.connect(path)
        return True
    except OSError:
        return False


def start_upstream(program, session, sock_path):
    if socket_alive(sock_path):
        return
    os.makedirs(os.path.dirname(sock_path), mode=0o700, exist_ok=True)
    with contextlib.suppress(OSError):
        os.unlink(sock_path)
    env = {**os.environ, "HC_SESSION": session, "HC_SOCKET": sock_path}
    res = subprocess.run([program, "server", "start"], env=env, capture_output=True, text=True)
    if res.returncode != 0 and not socket_alive(sock_path):
        raise RuntimeError(f"upstream server start failed ({res.returncode}): {res.stderr.strip()}")
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        if socket_alive(sock_path):
            return
        time.sleep(0.02)
    raise RuntimeError(f"upstream socket {sock_path} did not accept connections")


def run_server(args, ready_write_fd=None):
    if args.upstream_program:
        start_upstream(args.upstream_program, args.upstream_session, args.upstream_socket)
    os.makedirs(os.path.dirname(args.listen), mode=0o700, exist_ok=True)
    if os.path.exists(args.listen):
        if socket_alive(args.listen):
            if ready_write_fd is not None:
                os.write(ready_write_fd, b"ready\n")
                os.close(ready_write_fd)
            return
        os.unlink(args.listen)

    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(args.listen)
    os.chmod(args.listen, 0o600)
    srv.listen(128)
    if args.pidfile:
        with open(args.pidfile, "w", encoding="utf-8") as fh:
            fh.write(f"{os.getpid()}\n")
    if ready_write_fd is not None:
        os.write(ready_write_fd, b"ready\n")
        os.close(ready_write_fd)

    policy, stopping = FaultPolicy(args), False

    def handle_sig(_signum, _frame):
        nonlocal stopping
        stopping = True
        with contextlib.suppress(OSError):
            srv.close()

    signal.signal(signal.SIGTERM, handle_sig)
    signal.signal(signal.SIGINT, handle_sig)
    while not stopping:
        try:
            cli, _ = srv.accept()
        except OSError:
            break
        threading.Thread(target=handle_client, args=(cli, args.upstream_socket, policy), daemon=True).start()
    with contextlib.suppress(OSError):
        os.unlink(args.listen)


def parse_args():
    parser = argparse.ArgumentParser(description="Fault-injection JSON-RPC proxy for spawn-hc")
    parser.add_argument("--server-start", action="store_true")
    parser.add_argument("--upstream-program")
    parser.add_argument("--upstream-session")
    parser.add_argument("--upstream-socket", required=True)
    parser.add_argument("--listen", required=True)
    parser.add_argument("--pidfile")
    parser.add_argument("--args-file")
    parser.add_argument("--log")
    parser.add_argument("--read-delay-ms", type=int, default=0)
    parser.add_argument("--refuse-stage-terminals")
    parser.add_argument("--refuse-stage-file")
    parser.add_argument("--refuse-stage-agent", action="append", default=[])
    parser.add_argument("--refuse-kill-file")
    args, unknown = parser.parse_known_args()
    if args.args_file and os.path.exists(args.args_file):
        with open(args.args_file, "r", encoding="utf-8") as fh:
            extra = json.load(fh)
        args = parser.parse_args(extra + sys.argv[1:])
    elif unknown:
        parser.error(f"unrecognized arguments: {unknown}")
    return args


def main():
    args = parse_args()
    if socket_alive(args.listen):
        return 0
    if args.server_start:
        if args.upstream_program:
            start_upstream(args.upstream_program, args.upstream_session, args.upstream_socket)
        rfd, wfd = os.pipe()
        if os.fork() > 0:
            os.close(wfd)
            data = os.read(rfd, 32)
            os.close(rfd)
            return 0 if data.startswith(b"ready") else 1
        os.close(rfd)
        os.setsid()
        devnull = os.open(os.devnull, os.O_RDWR)
        for fd in (0, 1, 2):
            os.dup2(devnull, fd)
        if devnull > 2:
            os.close(devnull)
        run_server(args, ready_write_fd=wfd)
        return 0
    run_server(args)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
