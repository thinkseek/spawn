#!/usr/bin/env python3
"""SSH ForceCommand receiver for Spawn external host telemetry snapshots."""
from __future__ import annotations

import json, os, re, sys
from pathlib import Path
from typing import BinaryIO, Mapping

MAX_BYTES = 8192
DEFAULT_OUT_DIR = "/home/spawn/.local/share/spawn-rsi/host-telemetry"
DEFAULT_ALLOWED = frozenset({"gcp-hk", "vultr", "tx"})
HOST_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")

def allowed_hosts(env: Mapping[str, str]) -> frozenset[str]:
    raw = env.get("SPAWN_TELEMETRY_ALLOWED_HOSTS", "").strip()
    return frozenset(t for t in re.split(r"[\s,]+", raw) if t) if raw else DEFAULT_ALLOWED

def ingest(host: str, stream: BinaryIO, out_dir: Path, allowed: frozenset[str]) -> tuple[bool, str]:
    if not HOST_RE.fullmatch(host) or ".." in host or host not in allowed:
        return False, f"disallowed host: {host!r}"
    raw = stream.read(MAX_BYTES + 1)
    if not raw or len(raw) > MAX_BYTES:
        return False, "empty or oversized payload"
    try:
        doc = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as exc:
        return False, f"invalid json: {exc}"
    if not isinstance(doc, dict) or doc.get("name") != host:
        return False, "payload name mismatch"
    at_ms = doc.get("at_ms")
    if not isinstance(at_ms, int) or isinstance(at_ms, bool) or at_ms <= 0:
        return False, "invalid at_ms"
    data = json.dumps(doc, separators=(",", ":")).encode("utf-8") + b"\n"
    if len(data) > MAX_BYTES:
        return False, "normalized payload exceeds limit"
    out_dir.mkdir(parents=True, exist_ok=True)
    dest = out_dir / f"{host}.json"
    tmp = dest.with_name(f".{dest.name}.tmp.{os.getpid()}")
    with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644), "wb") as fh:
        fh.write(data); fh.flush(); os.fsync(fh.fileno()); os.fchmod(fh.fileno(), 0o644)
    os.replace(tmp, dest)
    return True, host

def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if len(args) != 1:
        sys.stderr.write("usage: ingest-host-telemetry <host>\n"); return 2
    ok, msg = ingest(args[0], sys.stdin.buffer, Path(os.environ.get("SPAWN_TELEMETRY_OUT_DIR", DEFAULT_OUT_DIR)), allowed_hosts(os.environ))
    if not ok:
        sys.stderr.write(f"ingest rejected: {msg}\n"); return 1
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
