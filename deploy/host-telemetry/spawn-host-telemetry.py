#!/usr/bin/env python3
"""Publish external host hardware and monthly traffic telemetry to Spawn."""
from __future__ import annotations

import datetime as dt, grp, json, os, platform, pwd, socket, subprocess, sys, time
from pathlib import Path
from typing import Any, Callable, Mapping

CFG_PATH = Path(os.environ.get("SPAWN_TELEMETRY_CONFIG", "/etc/spawn-telemetry/config.json"))
STATE_PATH = Path(os.environ.get("SPAWN_TELEMETRY_STATE", "/var/lib/spawn-host-telemetry/state.json"))
SSH_KEY, SSH_KNOWN_HOSTS = "/etc/spawn-telemetry/id_ed25519", "/etc/spawn-telemetry/known_hosts"
CPU_MIN_SEC, CPU_MAX_SEC, CPU_FALLBACK_SEC = 5.0, 3600.0, 2.0
SSH_TIMEOUT_SEC, SSH_BACKOFFS, GIB = 12, (1.0, 3.0), 1024**3

def _is_int(v: Any) -> bool: return isinstance(v, int) and not isinstance(v, bool)
def _is_num(v: Any) -> bool: return isinstance(v, (int, float)) and not isinstance(v, bool)

def parse_proc_stat(text: str) -> tuple[int, int] | None:
    """Return (total, idle) ticks from Linux /proc/stat columns 1..8."""
    for line in text.splitlines():
        if line.startswith("cpu "):
            try:
                vals = [int(x) for x in line.split()[1:]]
            except ValueError:
                return None
            return (sum(vals[:8]), vals[3] + (vals[4] if len(vals) > 4 else 0)) if len(vals) >= 4 else None
    return None

def read_proc_stat(path: str = "/proc/stat") -> tuple[int, int] | None:
    try:
        return parse_proc_stat(Path(path).read_text(encoding="utf-8"))
    except OSError as exc:
        sys.stderr.write(f"read_proc_stat error: {exc}\n")
        return None

def compute_cpu_delta(prev: tuple[int, int], curr: tuple[int, int]) -> float | None:
    dt_ticks, di_ticks = curr[0] - prev[0], curr[1] - prev[1]
    if dt_ticks <= 0 or di_ticks < 0:
        return None
    return round(min(100.0, max(0.0, (max(0, dt_ticks - di_ticks) / dt_ticks) * 100.0)), 1)

def measure_cpu_pct(
    state: Mapping[str, Any], *, read_stat: Callable[[], tuple[int, int] | None] = read_proc_stat,
    sleep_fn: Callable[[float], None] = time.sleep, now_fn: Callable[[], float] = time.time,
) -> tuple[float | None, tuple[int, int, float] | None]:
    first, first_ts = read_stat(), now_fn()
    if first is None:
        return None, None
    pt, pi, pts = state.get("last_cpu_total"), state.get("last_cpu_idle"), state.get("last_cpu_ts")
    if _is_int(pt) and _is_int(pi) and _is_num(pts) and CPU_MIN_SEC <= first_ts - float(pts) <= CPU_MAX_SEC:
        delta = compute_cpu_delta((pt, pi), first)
        if delta is not None:
            return delta, (first[0], first[1], first_ts)
    sleep_fn(CPU_FALLBACK_SEC)
    second, second_ts = read_stat(), now_fn()
    if second is None:
        return None, (first[0], first[1], first_ts)
    return compute_cpu_delta(first, second), (second[0], second[1], second_ts)

def read_load1(path: str = "/proc/loadavg") -> float | None:
    try:
        val = float(Path(path).read_text(encoding="utf-8").split()[0])
    except (OSError, IndexError, ValueError) as exc:
        sys.stderr.write(f"read_load1 error: {exc}\n")
        return None
    return round(val, 2) if val >= 0.0 else None

def read_meminfo(path: str = "/proc/meminfo") -> tuple[int | None, int | None]:
    vals: dict[str, int] = {}
    try:
        for line in Path(path).read_text(encoding="utf-8").splitlines():
            parts = line.split()
            if len(parts) >= 2 and parts[0] in ("MemTotal:", "MemAvailable:") and parts[1].isdigit():
                vals[parts[0]] = int(parts[1]) * 1024
    except OSError as exc:
        sys.stderr.write(f"read_meminfo error: {exc}\n")
    return vals.get("MemTotal:"), vals.get("MemAvailable:")

def root_disk_from_statvfs(st: Any, fs_type: str = "unknown") -> dict[str, Any]:
    unit = st.f_frsize if st.f_frsize > 0 else st.f_bsize
    total, avail = int(st.f_blocks) * int(unit), int(st.f_bavail) * int(unit)
    used = max(0, total - int(st.f_bfree) * int(unit))
    room = used + avail
    used_pct = 0 if room == 0 else min(100, (used * 100 + room - 1) // room)
    ro = bool(getattr(st, "f_flag", 0) & getattr(os, "ST_RDONLY", 1))
    return {"mount_point": "/", "fs_type": fs_type or "unknown", "role": "root", "read_only": ro, "total_bytes": total, "avail_bytes": avail, "used_pct": used_pct}

def read_root_disk(path: str = "/", mounts_path: str = "/proc/mounts") -> dict[str, Any] | None:
    fs_type = "unknown"
    try:
        for line in Path(mounts_path).read_text(encoding="utf-8").splitlines():
            parts = line.split()
            if len(parts) >= 3 and parts[1] == "/" and parts[2] != "rootfs":
                fs_type = parts[2]
    except OSError as exc:
        sys.stderr.write(f"read_mounts error: {exc}\n")
    try:
        return root_disk_from_statvfs(os.statvfs(path), fs_type)
    except OSError as exc:
        sys.stderr.write(f"read_root_disk error: {exc}\n")
        return None

def read_nic_bytes(iface: str, sys_net: str = "/sys/class/net") -> tuple[int, int] | None:
    base = Path(sys_net) / iface / "statistics"
    try:
        return int((base / "tx_bytes").read_text(encoding="utf-8").strip()), int((base / "rx_bytes").read_text(encoding="utf-8").strip())
    except (OSError, ValueError) as exc:
        sys.stderr.write(f"read_nic_bytes({iface}) error: {exc}\n")
        return None

def update_monthly_traffic(
    state: Mapping[str, Any], month: str, iface: str, counters: tuple[int, int] | None, updated_utc: str
) -> dict[str, Any]:
    out = {**state, "updated_utc": updated_utc}
    if counters is None:
        out.setdefault("month", month); out.setdefault("month_tx_bytes", 0); out.setdefault("month_rx_bytes", 0)
        if iface: out.setdefault("iface", iface)
        return out
    raw_tx, raw_rx = counters
    if out.get("month") != month:
        return {**out, "month": month, "month_tx_bytes": 0, "month_rx_bytes": 0, "iface": iface, "last_raw_tx": raw_tx, "last_raw_rx": raw_rx}
    tx_acc, rx_acc = int(out.get("month_tx_bytes", 0)), int(out.get("month_rx_bytes", 0))
    if out.get("iface") == iface:
        ptx, prx = out.get("last_raw_tx"), out.get("last_raw_rx")
        if _is_int(ptx): tx_acc += max(0, raw_tx - ptx if raw_tx >= ptx else raw_tx)
        if _is_int(prx): rx_acc += max(0, raw_rx - prx if raw_rx >= prx else raw_rx)
    return {**out, "month_tx_bytes": tx_acc, "month_rx_bytes": rx_acc, "iface": iface, "last_raw_tx": raw_tx, "last_raw_rx": raw_rx}

def build_traffic(state: Mapping[str, Any], cfg: Mapping[str, Any]) -> dict[str, Any] | None:
    month = state.get("month")
    if not isinstance(month, str) or not month:
        return None
    tx, rx = int(state.get("month_tx_bytes", 0)), int(state.get("month_rx_bytes", 0))
    traffic: dict[str, Any] = {"month": month, "tx_bytes": tx, "rx_bytes": rx}
    cap_gib, free_gib, price = cfg.get("cap_gib"), cfg.get("free_gib"), cfg.get("price_per_gib")
    cap_kind = cfg.get("cap_kind") if cfg.get("cap_kind") in ("hard", "free") else None
    cap_bytes = None
    if _is_num(cap_gib) and cap_gib > 0:
        cap_bytes, cap_kind = int(cap_gib * GIB), cap_kind or "hard"
    elif _is_num(free_gib) and free_gib > 0:
        cap_bytes, cap_kind = int(free_gib * GIB), cap_kind or "free"
    if cap_bytes is not None:
        traffic["cap_bytes"], traffic["cap_kind"] = cap_bytes, cap_kind
        if cap_kind == "hard" and tx >= cap_bytes: traffic["tripped"] = True
    if isinstance(cfg.get("tier"), str) and cfg["tier"].strip(): traffic["tier"] = cfg["tier"].strip()
    if _is_num(price) and price >= 0:
        free_bytes = int(free_gib * GIB) if (_is_num(free_gib) and free_gib > 0) else (cap_bytes or 0)
        traffic["est_usd"] = round((max(0, tx - free_bytes) / GIB) * float(price), 4)
    return traffic

def load_json_dict(path: Path) -> dict[str, Any]:
    if not path.exists(): return {}
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError) as exc:
        sys.stderr.write(f"load_json_dict({path}) error: {exc}\n")
        return {}

def write_atomic(path: Path, data: bytes, mode: int = 0o644, owner: str | None = None) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.tmp.{os.getpid()}")
    with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, mode), "wb") as fh:
        fh.write(data); fh.flush(); os.fsync(fh.fileno()); os.fchmod(fh.fileno(), mode)
    if owner:
        user, _, group = owner.partition(":")
        pw = pwd.getpwnam(user)
        os.chown(tmp, pw.pw_uid, grp.getgrnam(group).gr_gid if group else pw.pw_gid)
    os.replace(tmp, path)

def deliver_ssh(target: str, payload: bytes, *, run_fn: Callable[..., Any] = subprocess.run, sleep_fn: Callable[[float], None] = time.sleep) -> bool:
    cmd = ["ssh", "-T", "-i", SSH_KEY, "-o", f"UserKnownHostsFile={SSH_KNOWN_HOSTS}", "-o", "StrictHostKeyChecking=yes", "-o", "BatchMode=yes", "-o", "ConnectTimeout=6", "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2", target]
    for attempt in range(len(SSH_BACKOFFS) + 1):
        try:
            proc = run_fn(cmd, input=payload, capture_output=True, timeout=SSH_TIMEOUT_SEC, check=False)
            if proc.returncode == 0: return True
            sys.stderr.write(f"ssh attempt {attempt + 1}/3 rc={proc.returncode}: {(proc.stderr or b'').decode('utf-8', 'replace').strip()}\n")
        except (subprocess.TimeoutExpired, OSError) as exc:
            sys.stderr.write(f"ssh attempt {attempt + 1}/3 error: {exc}\n")
        if attempt < len(SSH_BACKOFFS): sleep_fn(SSH_BACKOFFS[attempt])
    return False

def run_once(
    cfg_path: Path = CFG_PATH, state_path: Path = STATE_PATH, *,
    read_stat: Callable[[], tuple[int, int] | None] = read_proc_stat, read_nic: Callable[[str], tuple[int, int] | None] = read_nic_bytes,
    read_disk: Callable[[], dict[str, Any] | None] = read_root_disk, sleep_fn: Callable[[float], None] = time.sleep,
    now_fn: Callable[[], float] = time.time, run_fn: Callable[..., Any] = subprocess.run,
) -> tuple[bool, dict[str, Any]]:
    cfg = load_json_dict(cfg_path)
    if not cfg:
        sys.stderr.write(f"missing or invalid config: {cfg_path}\n"); return False, {}
    prev_state = load_json_dict(state_path)
    cpu_pct, cpu_sample = measure_cpu_pct(prev_state, read_stat=read_stat, sleep_fn=sleep_fn, now_fn=now_fn)
    now_s = now_fn()
    now_dt = dt.datetime.fromtimestamp(now_s, tz=dt.timezone.utc)
    month, updated_utc, iface = now_dt.strftime("%Y-%m"), now_dt.strftime("%Y-%m-%dT%H:%M:%SZ"), str(cfg.get("iface") or "").strip()
    pre_state = update_monthly_traffic(prev_state, month, iface, read_nic(iface) if iface else None, updated_utc)
    write_atomic(state_path, json.dumps(pre_state, sort_keys=True, separators=(",", ":")).encode("utf-8"), 0o600)
    mem_total, mem_avail, root_disk = *read_meminfo(), read_disk()
    snapshot: dict[str, Any] = {
        "name": str(cfg.get("name") or socket.gethostname()).strip(), "at_ms": int(now_s * 1000),
        "arch": platform.machine() or None, "os": platform.system().lower() or None,
        "labels": list(cfg.get("labels") or []), "cores": os.cpu_count(), "load1": read_load1(), "cpu_pct": cpu_pct,
        "mem_total_bytes": mem_total, "mem_available_bytes": mem_avail,
        "disk_total_bytes": root_disk["total_bytes"] if root_disk else None,
        "disk_free_bytes": root_disk["avail_bytes"] if root_disk else None,
        "disks": [root_disk] if root_disk else [], "traffic": build_traffic(pre_state, cfg),
    }
    payload = json.dumps(snapshot, separators=(",", ":")).encode("utf-8") + b"\n"
    if cfg.get("local_out"):
        try:
            write_atomic(Path(cfg["local_out"]), payload, 0o644, cfg.get("local_owner") or None); delivered = True
        except (OSError, KeyError) as exc:
            sys.stderr.write(f"local_out error: {exc}\n"); delivered = False
    elif cfg.get("ssh_target"):
        delivered = deliver_ssh(str(cfg["ssh_target"]), payload, run_fn=run_fn, sleep_fn=sleep_fn)
    else:
        sys.stderr.write("config must specify local_out or ssh_target\n"); delivered = False
    if delivered and cpu_sample is not None:
        post_state = {**pre_state, "last_cpu_total": cpu_sample[0], "last_cpu_idle": cpu_sample[1], "last_cpu_ts": cpu_sample[2]}
        write_atomic(state_path, json.dumps(post_state, sort_keys=True, separators=(",", ":")).encode("utf-8"), 0o600)
    return delivered, snapshot

if __name__ == "__main__":
    raise SystemExit(0 if run_once()[0] else 1)
