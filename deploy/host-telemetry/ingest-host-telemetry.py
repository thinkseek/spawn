#!/usr/bin/env python3
"""Restricted SSH ForceCommand receiver for external host telemetry snapshots.

Reads one JSON snapshot from stdin (capped at 8192 bytes), validates the host
name against an allowlist (`SPAWN_TELEMETRY_ALLOWED_HOSTS`, `--allowed-hosts`,
or default), and atomically writes `<out_dir>/<host>.json` with mode 0644.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from pathlib import Path
from typing import BinaryIO, Mapping

MAX_PAYLOAD_BYTES = 8192
DEFAULT_OUT_DIR = "/var/lib/spawn/hardware-extra"
DEFAULT_ALLOWED_HOSTS = frozenset({"vultr", "tx", "gcp-hk"})
HOST_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")


def parse_host_list(raw: str) -> frozenset[str]:
    tokens = re.split(r"[\s,]+", raw.strip())
    return frozenset(t for t in tokens if t)


def resolve_allowed_hosts(
    env: Mapping[str, str], cli_hosts: str | None = None
) -> frozenset[str]:
    if cli_hosts is not None and cli_hosts.strip():
        return parse_host_list(cli_hosts)
    env_hosts = env.get("SPAWN_TELEMETRY_ALLOWED_HOSTS", "").strip()
    if env_hosts:
        return parse_host_list(env_hosts)
    return DEFAULT_ALLOWED_HOSTS


def valid_host_name(name: str) -> bool:
    return bool(HOST_NAME_RE.fullmatch(name)) and ".." not in name


def write_atomic_0644(dest: Path, data: bytes) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_name(f".{dest.name}.tmp.{os.getpid()}")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        os.write(fd, data)
        os.fsync(fd)
        os.fchmod(fd, 0o644)
    finally:
        os.close(fd)
    os.replace(tmp, dest)


def ingest_stream(
    stream: BinaryIO,
    out_dir: Path,
    allowed_hosts: frozenset[str],
    *,
    original_command: str | None = None,
) -> tuple[bool, str]:
    raw = stream.read(MAX_PAYLOAD_BYTES + 1)
    if not raw:
        return False, "empty payload"
    if len(raw) > MAX_PAYLOAD_BYTES:
        return False, f"payload exceeds {MAX_PAYLOAD_BYTES} bytes"

    try:
        doc = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return False, "invalid json payload"

    if not isinstance(doc, dict):
        return False, "payload must be a json object"

    raw_name = doc.get("name")
    if not isinstance(raw_name, str):
        return False, "missing host name"
    name = raw_name.strip()
    if not valid_host_name(name):
        return False, f"invalid host name: {name!r}"
    if name not in allowed_hosts:
        return False, f"host not allowed: {name}"

    if original_command:
        cmd_tokens = original_command.strip().split()
        if cmd_tokens and cmd_tokens[0] != name:
            return False, f"command host {cmd_tokens[0]!r} does not match payload {name!r}"

    at_ms = doc.get("at_ms")
    if not isinstance(at_ms, int) or isinstance(at_ms, bool) or at_ms <= 0:
        return False, "invalid at_ms timestamp"

    normalized = json.dumps(doc, separators=(",", ":")).encode("utf-8") + b"\n"
    if len(normalized) > MAX_PAYLOAD_BYTES:
        return False, f"normalized payload exceeds {MAX_PAYLOAD_BYTES} bytes"

    write_atomic_0644(out_dir / f"{name}.json", normalized)
    return True, name


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Restricted SSH ForceCommand receiver for Spawn host telemetry."
    )
    parser.add_argument(
        "--out-dir",
        default=os.environ.get("SPAWN_TELEMETRY_OUT_DIR", DEFAULT_OUT_DIR),
        help="Destination directory for <host>.json snapshots.",
    )
    parser.add_argument(
        "--allowed-hosts",
        default=None,
        help="Comma- or whitespace-separated allowlist of host names.",
    )
    args = parser.parse_args(argv)
    allowed = resolve_allowed_hosts(os.environ, args.allowed_hosts)
    ok, msg = ingest_stream(
        sys.stdin.buffer,
        Path(args.out_dir),
        allowed,
        original_command=os.environ.get("SSH_ORIGINAL_COMMAND"),
    )
    if not ok:
        sys.stderr.write(f"ingest rejected: {msg}\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
