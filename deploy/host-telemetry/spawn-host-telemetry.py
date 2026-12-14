#!/usr/bin/env python3
"""Publish external host hardware and monthly traffic telemetry to Spawn.

Designed to run once per minute from systemd (spawn-host-telemetry.timer):
- Computes CPU utilization from 1-minute /proc/stat interval deltas using only
  the first 8 columns (excluding guest/guest_nice double-counting), falling
  back to a 2.0-second sample on cold start, reboot/counter reset, or gap
  outside [5s, 3600s].
- Accumulates monthly NIC tx/rx counters and persists them atomically BEFORE
  upload so a failed upload never loses traffic accounting.
- Persists `last_cpu_*` ONLY after successful SSH delivery.
- Reports root filesystem capacity in `disks` using df/disk/space.rs ceil
  rounding so relay hosts surface disk details and disk pressure alerts.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import platform
import socket
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Callable, Mapping

CPU_MIN_INTERVAL_SEC = 5.0
CPU_MAX_INTERVAL_SEC = 3600.0
CPU_FALLBACK_SLEEP_SEC = 2.0
SSH_TIMEOUT_SEC = 12
SSH_RETRY_BACKOFFS_SEC = (1.0, 3.0)
DEFAULT_STATE_FILE = "/var/lib/spawn-host-telemetry/state.json"


def parse_proc_stat(text: str) -> tuple[int, int] | None:
    """Return (total, idle) ticks from Linux /proc/stat using columns 1..8."""
    for line in text.splitlines():
        if line.startswith("cpu "):
            parts = line.split()[1:]
            nums: list[int] = []
            for token in parts:
                try:
                    nums.append(int(token))
                except ValueError:
                    return None
            if len(nums) < 4:
                return None
            # Columns 9-10 (guest, guest_nice) are already included in user/nice.
            total = sum(nums[:8])
            idle = nums[3] + (nums[4] if len(nums) > 4 else 0)
            return total, idle
    return None


def read_proc_stat(path: str = "/proc/stat") -> tuple[int, int] | None:
    try:
        return parse_proc_stat(Path(path).read_text(encoding="utf-8"))
    except OSError:
        return None


def compute_cpu_delta(
    prev: tuple[int, int], curr: tuple[int, int]
) -> float | None:
    dt_ticks = curr[0] - prev[0]
    di_ticks = curr[1] - prev[1]
    if dt_ticks <= 0 or di_ticks < 0:
        return None
    busy = max(0, dt_ticks - di_ticks)
    pct = (busy / dt_ticks) * 100.0
    return round(min(100.0, max(0.0, pct)), 1)


def measure_cpu_pct(
    state: Mapping[str, Any],
    *,
    read_stat: Callable[[], tuple[int, int] | None] = read_proc_stat,
    sleep_fn: Callable[[float], None] = time.sleep,
    now_fn: Callable[[], float] = time.time,
) -> tuple[float | None, tuple[int, int, float] | None]:
    """Measure CPU % via interval delta, or 2.0s fallback when state is unusable."""
    first = read_stat()
    first_at = now_fn()
    if first is None:
        return None, None

    prev_total = state.get("last_cpu_total")
    prev_idle = state.get("last_cpu_idle")
    prev_at = state.get("last_cpu_at")
    if (
        isinstance(prev_total, int)
        and not isinstance(prev_total, bool)
        and isinstance(prev_idle, int)
        and not isinstance(prev_idle, bool)
        and isinstance(prev_at, (int, float))
        and not isinstance(prev_at, bool)
    ):
        gap = first_at - float(prev_at)
        if CPU_MIN_INTERVAL_SEC <= gap <= CPU_MAX_INTERVAL_SEC:
            delta = compute_cpu_delta((prev_total, prev_idle), first)
            if delta is not None:
                return delta, (first[0], first[1], first_at)

    # Cold start, reboot/counter reset, or stale/too-short interval: 2.0s sample.
    sleep_fn(CPU_FALLBACK_SLEEP_SEC)
    second = read_stat()
    second_at = now_fn()
    if second is None:
        return None, (first[0], first[1], first_at)
    pct = compute_cpu_delta(first, second)
    return pct, (second[0], second[1], second_at)


def read_load1(path: str = "/proc/loadavg") -> float | None:
    try:
        token = Path(path).read_text(encoding="utf-8").split()[0]
        value = float(token)
    except (OSError, IndexError, ValueError):
        return None
    if value < 0.0:
        return None
    return round(value, 2)


def read_meminfo(path: str = "/proc/meminfo") -> tuple[int | None, int | None]:
    total_kb: int | None = None
    avail_kb: int | None = None
    try:
        lines = Path(path).read_text(encoding="utf-8").splitlines()
    except OSError:
        return None, None
    for line in lines:
        if line.startswith("MemTotal:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                total_kb = int(parts[1])
        elif line.startswith("MemAvailable:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                avail_kb = int(parts[1])
    return (
        total_kb * 1024 if total_kb is not None else None,
        avail_kb * 1024 if avail_kb is not None else None,
    )


def detect_root_fs_type(mounts_path: str = "/proc/mounts") -> str:
    try:
        lines = Path(mounts_path).read_text(encoding="utf-8").splitlines()
    except OSError:
        return "unknown"
    fs_type = "unknown"
    for line in lines:
        parts = line.split()
        if len(parts) >= 3 and parts[1] == "/" and parts[2] != "rootfs":
            fs_type = parts[2]
    return fs_type


def root_disk_from_statvfs(st: Any, fs_type: str = "unknown") -> dict[str, Any]:
    """Build a NodeDisk-compatible root disk dict matching df/disk/space.rs."""
    unit = st.f_frsize if st.f_frsize > 0 else st.f_bsize
    total_bytes = int(st.f_blocks) * int(unit)
    free_bytes = int(st.f_bfree) * int(unit)
    used_bytes = max(0, total_bytes - free_bytes)
    avail_bytes = int(st.f_bavail) * int(unit)
    room = used_bytes + avail_bytes
    if room == 0:
        used_pct = 0
    else:
        used_pct = min(100, (used_bytes * 100 + room - 1) // room)
    rdonly_flag = getattr(os, "ST_RDONLY", 1)
    read_only = bool(getattr(st, "f_flag", 0) & rdonly_flag)
    return {
        "mount_point": "/",
        "fs_type": fs_type or "unknown",
        "role": "root",
        "read_only": read_only,
        "total_bytes": total_bytes,
        "avail_bytes": avail_bytes,
        "used_pct": used_pct,
    }


def read_root_disk(
    path: str = "/", mounts_path: str = "/proc/mounts"
) -> dict[str, Any] | None:
    try:
        st = os.statvfs(path)
    except OSError:
        return None
    return root_disk_from_statvfs(st, detect_root_fs_type(mounts_path))


def detect_default_iface(route_path: str = "/proc/net/route") -> str | None:
    try:
        lines = Path(route_path).read_text(encoding="utf-8").splitlines()[1:]
    except OSError:
        return None
    for line in lines:
        parts = line.split()
        if len(parts) >= 2 and parts[1] == "00000000":
            return parts[0]
    return None


def read_nic_bytes(iface: str, sys_net_root: str = "/sys/class/net") -> tuple[int, int] | None:
    base = Path(sys_net_root) / iface / "statistics"
    try:
        tx = int((base / "tx_bytes").read_text(encoding="utf-8").strip())
        rx = int((base / "rx_bytes").read_text(encoding="utf-8").strip())
    except (OSError, ValueError):
        return None
    return tx, rx


def update_monthly_traffic(
    state: Mapping[str, Any],
    month: str,
    nic_counters: tuple[int, int] | None,
) -> dict[str, Any]:
    """Advance monthly tx/rx accumulators while preserving last_cpu_* fields."""
    updated = dict(state)
    if nic_counters is None:
        updated.setdefault("month", month)
        updated.setdefault("tx_bytes", 0)
        updated.setdefault("rx_bytes", 0)
        return updated

    nic_tx, nic_rx = nic_counters
    if updated.get("month") != month:
        updated["month"] = month
        updated["tx_bytes"] = 0
        updated["rx_bytes"] = 0
        updated["last_nic_tx"] = nic_tx
        updated["last_nic_rx"] = nic_rx
        return updated

    prev_tx = updated.get("last_nic_tx")
    prev_rx = updated.get("last_nic_rx")
    cur_tx = int(updated.get("tx_bytes", 0))
    cur_rx = int(updated.get("rx_bytes", 0))

    if isinstance(prev_tx, int) and not isinstance(prev_tx, bool):
        delta_tx = nic_tx - prev_tx if nic_tx >= prev_tx else nic_tx
        cur_tx += max(0, delta_tx)
    if isinstance(prev_rx, int) and not isinstance(prev_rx, bool):
        delta_rx = nic_rx - prev_rx if nic_rx >= prev_rx else nic_rx
        cur_rx += max(0, delta_rx)

    updated["tx_bytes"] = cur_tx
    updated["rx_bytes"] = cur_rx
    updated["last_nic_tx"] = nic_tx
    updated["last_nic_rx"] = nic_rx
    return updated


def load_state(path: Path) -> dict[str, Any]:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
        return raw if isinstance(raw, dict) else {}
    except (OSError, ValueError):
        return {}


def save_state_atomic(path: Path, state: Mapping[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.tmp.{os.getpid()}")
    data = json.dumps(state, sort_keys=True, separators=(",", ":")).encode("utf-8")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(fd, data)
        os.fsync(fd)
    finally:
        os.close(fd)
    os.replace(tmp, path)


def build_ssh_command(
    target: str,
    host_name: str,
    *,
    ssh_key: str | None = None,
    ssh_port: str | None = None,
) -> list[str]:
    cmd = [
        "ssh",
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=2",
        "-o",
        "StrictHostKeyChecking=accept-new",
    ]
    if ssh_key:
        cmd.extend(["-i", ssh_key])
    if ssh_port:
        cmd.extend(["-p", str(ssh_port)])
    cmd.extend([target, host_name])
    return cmd


def deliver_via_ssh(
    cmd: list[str],
    payload: bytes,
    *,
    run_fn: Callable[..., Any] = subprocess.run,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> bool:
    """Deliver snapshot over SSH with 3 attempts (1s, 3s backoff, timeout=12s)."""
    attempts = len(SSH_RETRY_BACKOFFS_SEC) + 1
    for attempt in range(attempts):
        try:
            proc = run_fn(
                cmd,
                input=payload,
                capture_output=True,
                timeout=SSH_TIMEOUT_SEC,
                check=False,
            )
            if proc.returncode == 0:
                return True
        except (subprocess.TimeoutExpired, OSError):
            pass
        if attempt < len(SSH_RETRY_BACKOFFS_SEC):
            sleep_fn(SSH_RETRY_BACKOFFS_SEC[attempt])
    return False


def build_traffic_block(
    state: Mapping[str, Any], env: Mapping[str, str]
) -> dict[str, Any] | None:
    month = state.get("month")
    if not isinstance(month, str) or not month:
        return None
    tx_bytes = int(state.get("tx_bytes", 0))
    rx_bytes = int(state.get("rx_bytes", 0))
    traffic: dict[str, Any] = {
        "month": month,
        "tx_bytes": tx_bytes,
        "rx_bytes": rx_bytes,
    }
    raw_cap = env.get("SPAWN_TELEMETRY_CAP_BYTES", "").strip()
    if raw_cap.isdigit() and int(raw_cap) > 0:
        cap_bytes = int(raw_cap)
        traffic["cap_bytes"] = cap_bytes
        cap_kind = env.get("SPAWN_TELEMETRY_CAP_KIND", "").strip()
        if cap_kind in ("hard", "free"):
            traffic["cap_kind"] = cap_kind
        if cap_kind == "hard" and tx_bytes >= cap_bytes:
            traffic["tripped"] = True
    tier = env.get("SPAWN_TELEMETRY_TIER", "").strip()
    if tier:
        traffic["tier"] = tier
    raw_rate = env.get("SPAWN_TELEMETRY_USD_PER_GB", "").strip()
    if raw_rate:
        try:
            rate = float(raw_rate)
        except ValueError:
            rate = -1.0
        if rate >= 0.0:
            billable = max(0, tx_bytes - int(traffic.get("cap_bytes", 0)))
            traffic["est_usd"] = round((billable / (1024**3)) * rate, 4)
    return traffic


def run_once(
    env: Mapping[str, str],
    *,
    dry_run: bool = False,
    read_stat: Callable[[], tuple[int, int] | None] = read_proc_stat,
    read_nic: Callable[[str], tuple[int, int] | None] = read_nic_bytes,
    read_disk: Callable[[], dict[str, Any] | None] = read_root_disk,
    sleep_fn: Callable[[float], None] = time.sleep,
    now_fn: Callable[[], float] = time.time,
    run_fn: Callable[..., Any] = subprocess.run,
) -> tuple[bool, dict[str, Any]]:
    """Collect telemetry, persist monthly traffic before upload, and deliver."""
    host_name = env.get("SPAWN_TELEMETRY_HOST", "").strip() or socket.gethostname()
    state_path = Path(env.get("SPAWN_TELEMETRY_STATE_FILE", DEFAULT_STATE_FILE))
    prev_state = load_state(state_path)

    cpu_pct, cpu_sample = measure_cpu_pct(
        prev_state,
        read_stat=read_stat,
        sleep_fn=sleep_fn,
        now_fn=now_fn,
    )
    now_s = now_fn()
    month = dt.datetime.fromtimestamp(now_s, tz=dt.timezone.utc).strftime("%Y-%m")

    iface = env.get("SPAWN_TELEMETRY_IFACE", "").strip() or detect_default_iface()
    nic_counters = read_nic(iface) if iface else None

    # Persist monthly NIC counters BEFORE upload while preserving previous last_cpu_*.
    pre_upload_state = update_monthly_traffic(prev_state, month, nic_counters)
    save_state_atomic(state_path, pre_upload_state)

    mem_total, mem_avail = read_meminfo()
    root_disk = read_disk()
    raw_labels = env.get("SPAWN_TELEMETRY_LABELS", "")
    labels = [item.strip() for item in raw_labels.split(",") if item.strip()]

    snapshot: dict[str, Any] = {
        "name": host_name,
        "at_ms": int(now_s * 1000),
        "arch": platform.machine() or None,
        "os": platform.system().lower() or None,
        "labels": labels,
        "cores": os.cpu_count(),
        "load1": read_load1(),
        "cpu_pct": cpu_pct,
        "mem_total_bytes": mem_total,
        "mem_available_bytes": mem_avail,
        "disk_total_bytes": root_disk["total_bytes"] if root_disk else None,
        "disk_free_bytes": root_disk["avail_bytes"] if root_disk else None,
        "disks": [root_disk] if root_disk else [],
        "traffic": build_traffic_block(pre_upload_state, env),
    }
    payload = json.dumps(snapshot, separators=(",", ":")).encode("utf-8")

    if dry_run:
        sys.stdout.write(payload.decode("utf-8") + "\n")
        return True, snapshot

    target = env.get("SPAWN_TELEMETRY_SSH_TARGET", "").strip()
    if not target:
        sys.stderr.write("SPAWN_TELEMETRY_SSH_TARGET is not set\n")
        return False, snapshot

    cmd = build_ssh_command(
        target,
        host_name,
        ssh_key=env.get("SPAWN_TELEMETRY_SSH_KEY", "").strip() or None,
        ssh_port=env.get("SPAWN_TELEMETRY_SSH_PORT", "").strip() or None,
    )
    delivered = deliver_via_ssh(cmd, payload, run_fn=run_fn, sleep_fn=sleep_fn)
    if delivered and cpu_sample is not None:
        post_upload_state = dict(pre_upload_state)
        post_upload_state["last_cpu_total"] = cpu_sample[0]
        post_upload_state["last_cpu_idle"] = cpu_sample[1]
        post_upload_state["last_cpu_at"] = cpu_sample[2]
        save_state_atomic(state_path, post_upload_state)
    return delivered, snapshot


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Publish Spawn external host telemetry.")
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print JSON payload to stdout without uploading over SSH.",
    )
    args = parser.parse_args(argv)
    ok, _ = run_once(os.environ, dry_run=args.dry_run)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
