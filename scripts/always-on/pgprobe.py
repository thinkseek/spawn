#!/usr/bin/env python3
"""Facts about one disposable PostgreSQL server of the Always-On gates.

    pgprobe.py cgroup --pid PID [--unit UNIT]
        One JSON object on stdout: the cgroup the process is in (v1 or v2),
        its CPU quota, memory and swap limits, memory use and peak, its OOM
        counters, the systemd scope's properties, and the host's swap. Facts
        only: score.py judges them against thresholds.json.

    pgprobe.py sample-loop --psql PSQL --sock DIR --db NAME --pgdata DIR
                           --out FILE --phase-file FILE --stop-file FILE
        Every --interval seconds, one JSON line: client connections (the
        sampler's own excluded), active ones, deadlocks summed over every
        database, the RSS of the postmaster's process tree, the cgroup's
        memory use, and the phase named in --phase-file. A failed probe is
        a line with "ok": false, never a skipped line. Stops when the stop
        file exists or on SIGTERM.

Linux only (/proc, /sys/fs/cgroup). Reads; writes nothing but --out.
"""

import argparse
import json
import os
import pathlib
import signal
import subprocess
import sys
import time

CGROUP_ROOT = pathlib.Path("/sys/fs/cgroup")
PROC_ROOT = pathlib.Path("/proc")
PROBE_SQL = (
    "select count(*) filter (where backend_type = 'client backend' and pid <> pg_backend_pid()),"
    " count(*) filter (where backend_type = 'client backend' and state = 'active'"
    " and pid <> pg_backend_pid()),"
    " (select coalesce(sum(deadlocks), 0) from pg_stat_database)"
    " from pg_stat_activity"
)


def read_text(path):
    try:
        return pathlib.Path(path).read_text().strip()
    except OSError:
        return None


def read_int(path):
    text = read_text(path)
    if text is None or text == "max":
        return None
    try:
        return int(text)
    except ValueError:
        return None


def keyed_counts(path):
    text = read_text(path)
    out = {}
    for line in (text or "").splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[1].isdigit():
            out[parts[0]] = int(parts[1])
    return out


def host_swap_kb():
    for line in (read_text(PROC_ROOT / "meminfo") or "").splitlines():
        if line.startswith("SwapTotal:"):
            return int(line.split()[1])
    return None


def systemd_props(unit):
    if not unit:
        return None
    try:
        out = subprocess.run(
            ["systemctl", "--user", "show", unit,
             "-p", "CPUQuotaPerSecUSec", "-p", "MemoryMax", "-p", "MemorySwapMax"],
            capture_output=True, text=True, timeout=10, check=False,
        ).stdout
    except (OSError, subprocess.TimeoutExpired) as err:
        return {"error": str(err)}
    props = {}
    for line in out.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            props[key.strip()] = value.strip()
    return props


def cgroup_paths(pid):
    """(version, {controller: dir}) for the process, or raises OSError."""
    lines = (PROC_ROOT / str(pid) / "cgroup").read_text().splitlines()
    unified = None
    v1 = {}
    for line in lines:
        parts = line.split(":", 2)
        if len(parts) != 3:
            continue
        _, ctrls, rel = parts
        if not ctrls:
            unified = rel
        for ctrl in filter(None, ctrls.split(",")):
            v1[ctrl] = rel
    if "memory" in v1 or "cpu" in v1:
        dirs = {}
        if "memory" in v1:
            dirs["memory"] = CGROUP_ROOT / "memory" / v1["memory"].lstrip("/")
        if "cpu" in v1:
            for mount in ("cpu", "cpu,cpuacct"):
                candidate = CGROUP_ROOT / mount / v1["cpu"].lstrip("/")
                if candidate.exists():
                    dirs["cpu"] = candidate
                    break
        return 1, dirs
    if unified is None:
        raise OSError(f"no cgroup of pid {pid} in {lines}")
    path = CGROUP_ROOT / unified.lstrip("/")
    return 2, {"memory": path, "cpu": path}


def cgroup_facts(pid, unit):
    facts = {
        "pid": pid,
        "pid_alive": (PROC_ROOT / str(pid)).exists(),
        "unit": unit,
        "systemd_props": systemd_props(unit),
        "host_swap_total_kb": host_swap_kb(),
        "cgroup_version": None,
        "cgroup_dir": None,
        "cpu_quota_cores": None,
        "memory_max_bytes": None,
        "swap_max_bytes": None,
        "memory_current_bytes": None,
        "memory_peak_bytes": None,
        "oom_kill": None,
        "oom_counter_source": None,
        "errors": [],
    }
    try:
        version, dirs = cgroup_paths(pid)
    except OSError as err:
        facts["errors"].append(str(err))
        return facts
    facts["cgroup_version"] = version
    mem = dirs.get("memory")
    cpu = dirs.get("cpu")
    facts["cgroup_dir"] = str(mem or cpu)
    if version == 2:
        cpu_max = read_text(cpu / "cpu.max") if cpu else None
        if cpu_max:
            quota, period = (cpu_max.split() + ["100000"])[:2]
            if quota != "max":
                facts["cpu_quota_cores"] = int(quota) / int(period)
        facts["memory_max_bytes"] = read_int(mem / "memory.max")
        facts["swap_max_bytes"] = read_int(mem / "memory.swap.max")
        facts["memory_current_bytes"] = read_int(mem / "memory.current")
        facts["memory_peak_bytes"] = read_int(mem / "memory.peak")
        events = keyed_counts(mem / "memory.events")
        if "oom_kill" in events:
            facts["oom_kill"] = events["oom_kill"]
            facts["oom_counter_source"] = "memory.events"
    else:
        if cpu:
            quota = read_int(cpu / "cpu.cfs_quota_us")
            period = read_int(cpu / "cpu.cfs_period_us")
            if quota is not None and quota > 0 and period:
                facts["cpu_quota_cores"] = quota / period
        if mem:
            limit = read_int(mem / "memory.limit_in_bytes")
            facts["memory_max_bytes"] = limit
            memsw = read_int(mem / "memory.memsw.limit_in_bytes")
            if memsw is not None and limit is not None:
                facts["swap_max_bytes"] = max(0, memsw - limit)
            facts["memory_current_bytes"] = read_int(mem / "memory.usage_in_bytes")
            facts["memory_peak_bytes"] = read_int(mem / "memory.max_usage_in_bytes")
            control = keyed_counts(mem / "memory.oom_control")
            if "oom_kill" in control:
                facts["oom_kill"] = control["oom_kill"]
                facts["oom_counter_source"] = "memory.oom_control"
    if facts["memory_max_bytes"] is not None and facts["memory_max_bytes"] >= 1 << 60:
        facts["memory_max_bytes"] = None
    return facts


def tree_rss_kb(pgdata):
    try:
        with open(os.path.join(pgdata, "postmaster.pid")) as handle:
            root = int(handle.readline().strip())
    except (OSError, ValueError):
        return 0, None
    children = {}
    for stat in PROC_ROOT.glob("[0-9]*/stat"):
        try:
            fields = stat.read_text().rsplit(")", 1)[1].split()
            children.setdefault(int(fields[1]), []).append(int(stat.parent.name))
        except (OSError, IndexError, ValueError):
            continue
    pids, stack = {root}, [root]
    while stack:
        for child in children.get(stack.pop(), []):
            if child not in pids:
                pids.add(child)
                stack.append(child)
    total = 0
    for pid in pids:
        for line in (read_text(PROC_ROOT / str(pid) / "status") or "").splitlines():
            if line.startswith("VmRSS:"):
                total += int(line.split()[1])
                break
    return total, root


def sample_once(args, cg_dir):
    phase = read_text(args.phase_file) or ""
    env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
    env["PGCONNECT_TIMEOUT"] = "5"
    try:
        proc = subprocess.run(
            [args.psql, "-X", "-h", args.sock, "-U", "postgres", "-d", args.db,
             "-v", "ON_ERROR_STOP=1", "-Atqc", PROBE_SQL],
            capture_output=True, text=True, timeout=15, check=False, env=env,
        )
        out, err, rc = proc.stdout.strip(), proc.stderr.strip(), proc.returncode
    except (OSError, subprocess.TimeoutExpired) as exc:
        out, err, rc = "", str(exc), -1
    parts = out.split("|")
    if rc != 0 or len(parts) != 3 or not all(p.isdigit() for p in parts):
        return {"t": time.time(), "phase": phase, "ok": False, "rc": rc, "error": err[:240]}
    rss_kb, _ = tree_rss_kb(args.pgdata)
    current = None
    if cg_dir is not None:
        current = read_int(cg_dir / "memory.current") or read_int(cg_dir / "memory.usage_in_bytes")
    return {
        "t": time.time(),
        "phase": phase,
        "ok": True,
        "conns": int(parts[0]),
        "active": int(parts[1]),
        "deadlocks": int(parts[2]),
        "rss_kb": rss_kb,
        "cg_mem_bytes": current,
    }


def sample_loop(args):
    stop = {"now": False}
    signal.signal(signal.SIGTERM, lambda *_: stop.update(now=True))
    cg_dir = None
    _, root = tree_rss_kb(args.pgdata)
    if root is not None:
        try:
            _, dirs = cgroup_paths(root)
            cg_dir = dirs.get("memory")
        except OSError:
            cg_dir = None
    with open(args.out, "a", encoding="utf-8") as out:
        while True:
            out.write(json.dumps(sample_once(args, cg_dir), sort_keys=True) + "\n")
            out.flush()
            if stop["now"] or os.path.exists(args.stop_file):
                return 0
            time.sleep(args.interval)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    cg = sub.add_parser("cgroup")
    cg.add_argument("--pid", type=int, required=True)
    cg.add_argument("--unit", default=None)
    loop = sub.add_parser("sample-loop")
    for name in ("--psql", "--sock", "--db", "--pgdata", "--out", "--phase-file", "--stop-file"):
        loop.add_argument(name, required=True)
    loop.add_argument("--interval", type=float, default=0.5)
    args = parser.parse_args()
    if args.cmd == "cgroup":
        print(json.dumps(cgroup_facts(args.pid, args.unit), sort_keys=True))
        return 0
    return sample_loop(args)


if __name__ == "__main__":
    sys.exit(main())
