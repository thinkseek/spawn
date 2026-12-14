#!/usr/bin/env python3
"""Unit tests for deploy/host-telemetry publisher and ingest receiver."""

from __future__ import annotations

import importlib.util
import io
import json
import stat
import subprocess
import tempfile
import types
import unittest
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent


def _load(name: str, filename: str) -> types.ModuleType:
    spec = importlib.util.spec_from_file_location(name, HERE / filename)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


pub = _load("spawn_host_telemetry", "spawn-host-telemetry.py")
ing = _load("ingest_host_telemetry", "ingest-host-telemetry.py")


class FakeProc:
    def __init__(self, rc: int) -> None:
        self.returncode, self.stdout, self.stderr = rc, b"", b""


class FakeStatvfs:
    def __init__(self, f_frsize: int, f_bsize: int, f_blocks: int, f_bfree: int, f_bavail: int, f_flag: int = 0) -> None:
        self.f_frsize, self.f_bsize, self.f_blocks = f_frsize, f_bsize, f_blocks
        self.f_bfree, self.f_bavail, self.f_flag = f_bfree, f_bavail, f_flag


class PublisherTests(unittest.TestCase):
    def test_proc_stat_first_8_cols_and_interval_delta(self) -> None:
        raw = "cpu  100 10 50 800 40 0 0 0 80 5\ncpu0 50 5 25 400 20 0 0 0 40 2\n"
        self.assertEqual(pub.parse_proc_stat(raw), (1000, 840))
        sleeps: list[float] = []
        pct, sample = pub.measure_cpu_pct(
            {"last_cpu_total": 1000, "last_cpu_idle": 840, "last_cpu_ts": 1000.0},
            read_stat=lambda: (2000, 1440), sleep_fn=sleeps.append, now_fn=lambda: 1060.0,
        )
        self.assertEqual((pct, sample, sleeps), (40.0, (2000, 1440, 1060.0), []))

    def test_cold_start_reboot_and_out_of_range_gaps_fallback_2s(self) -> None:
        r, t, sleeps = iter([(1000, 800), (2000, 1500)]), iter([500.0, 502.0]), []
        pct, sample = pub.measure_cpu_pct({}, read_stat=lambda: next(r), sleep_fn=sleeps.append, now_fn=lambda: next(t))
        self.assertEqual((sleeps, pct, sample), ([2.0], 30.0, (2000, 1500, 502.0)))

        # Reboot counter reset + stale (>3600s) + too-short (<5s) gaps all fall back to 2.0s.
        cases = [
            ({"last_cpu_total": 5000, "last_cpu_idle": 4000, "last_cpu_ts": 1000.0}, [(200, 150), (400, 300)], 60.0, 25.0),
            ({"last_cpu_total": 500, "last_cpu_idle": 450, "last_cpu_ts": 1000.0}, [(1000, 900), (2000, 1700)], 3601.0, 20.0),
            ({"last_cpu_total": 500, "last_cpu_idle": 450, "last_cpu_ts": 1000.0}, [(1000, 900), (2000, 1700)], 3.0, 20.0),
        ]
        for state, pairs, gap, expected in cases:
            ri, ti, sl = iter(pairs), iter([1000.0 + gap, 1002.0 + gap]), []
            got, _ = pub.measure_cpu_pct(state, read_stat=lambda ri=ri: next(ri), sleep_fn=sl.append, now_fn=lambda ti=ti: next(ti))
            self.assertEqual((sl, got), ([2.0], expected))

    def test_month_rollover_resets_traffic_and_keeps_cpu_state(self) -> None:
        prev = {
            "month": "2026-11", "month_tx_bytes": 500_000, "month_rx_bytes": 900_000,
            "iface": "enp1s0", "last_raw_tx": 1_000_000, "last_raw_rx": 2_000_000,
            "last_cpu_total": 12345, "last_cpu_idle": 10000, "last_cpu_ts": 1700000000.0,
        }
        rolled = pub.update_monthly_traffic(prev, "2026-12", "enp1s0", (1_005_000, 2_010_000), "2026-12-01T00:00:00Z")
        self.assertEqual((rolled["month"], rolled["month_tx_bytes"], rolled["month_rx_bytes"]), ("2026-12", 0, 0))
        self.assertEqual((rolled["last_raw_tx"], rolled["last_raw_rx"]), (1_005_000, 2_010_000))
        self.assertEqual((rolled["last_cpu_total"], rolled["last_cpu_idle"], rolled["last_cpu_ts"]), (12345, 10000, 1700000000.0))
        nxt = pub.update_monthly_traffic(rolled, "2026-12", "enp1s0", (1_015_000, 2_040_000), "2026-12-01T00:01:00Z")
        self.assertEqual((nxt["month_tx_bytes"], nxt["month_rx_bytes"]), (10_000, 30_000))

    def test_ssh_retry_and_preserves_cpu_state_on_total_failure(self) -> None:
        base_ts = 1_797_206_400.0
        disk = {"mount_point": "/", "fs_type": "ext4", "role": "root", "read_only": False, "total_bytes": 1000, "avail_bytes": 200, "used_pct": 80}
        with tempfile.TemporaryDirectory() as td:
            cfg_p, st_p = Path(td) / "config.json", Path(td) / "state.json"
            cfg_p.write_text(json.dumps({"name": "vultr", "iface": "enp1s0", "labels": ["relay"], "tier": "VPS", "ssh_target": "spawn@control.example", "cap_gib": 1000, "cap_kind": "hard"}), encoding="utf-8")
            st_p.write_text(json.dumps({"month": "2026-12", "month_tx_bytes": 100, "month_rx_bytes": 200, "iface": "enp1s0", "last_raw_tx": 1000, "last_raw_rx": 2000, "last_cpu_total": 1000, "last_cpu_idle": 800, "last_cpu_ts": base_ts}), encoding="utf-8")

            seen_cmds, seen_to, sleeps = [], [], []
            def fail_all(cmd: list[str], **kw: Any) -> FakeProc:
                seen_cmds.append(cmd); seen_to.append(kw.get("timeout"))
                raise subprocess.TimeoutExpired(cmd=cmd, timeout=12)

            ok, snap = pub.run_once(cfg_p, st_p, read_stat=lambda: (2000, 1500), read_nic=lambda _: (1500, 2800), read_disk=lambda: disk, sleep_fn=sleeps.append, now_fn=lambda: base_ts + 60.0, run_fn=fail_all)
            self.assertFalse(ok)
            self.assertEqual((len(seen_cmds), sleeps, seen_to), (3, [1.0, 3.0], [12, 12, 12]))
            for flag in ("-T", pub.SSH_KEY, f"UserKnownHostsFile={pub.SSH_KNOWN_HOSTS}", "StrictHostKeyChecking=yes", "BatchMode=yes", "ConnectTimeout=6", "ServerAliveInterval=5", "ServerAliveCountMax=2"):
                self.assertIn(flag, seen_cmds[0])
            self.assertEqual((snap["disk_total_bytes"], snap["disk_free_bytes"], snap["disks"]), (1000, 200, [disk]))
            saved = pub.load_json_dict(st_p)
            self.assertEqual((saved["month_tx_bytes"], saved["month_rx_bytes"]), (600, 1000))
            self.assertEqual((saved["last_cpu_total"], saved["last_cpu_idle"], saved["last_cpu_ts"]), (1000, 800, base_ts))

            n, r_sleeps = {"c": 0}, []
            def ok_second(cmd: list[str], **kw: Any) -> FakeProc:
                n["c"] += 1
                return FakeProc(1 if n["c"] == 1 else 0)

            ok2, snap2 = pub.run_once(cfg_p, st_p, read_stat=lambda: (3000, 2200), read_nic=lambda _: (1700, 2900), read_disk=lambda: disk, sleep_fn=r_sleeps.append, now_fn=lambda: base_ts + 120.0, run_fn=ok_second)
            self.assertTrue(ok2)
            self.assertEqual((r_sleeps, snap2["cpu_pct"]), ([1.0], 30.0))
            saved2 = pub.load_json_dict(st_p)
            self.assertEqual((saved2["last_cpu_total"], saved2["last_cpu_idle"], saved2["last_cpu_ts"]), (3000, 2200, base_ts + 120.0))

    def test_local_out_and_free_tier_traffic(self) -> None:
        base_ts = 1_797_206_400.0
        with tempfile.TemporaryDirectory() as td:
            cfg_p, st_p, out_p = Path(td) / "config.json", Path(td) / "state.json", Path(td) / "gcp-edge.json"
            cfg_p.write_text(json.dumps({"name": "gcp-edge", "iface": "ens4", "local_out": str(out_p), "free_gib": 1, "price_per_gib": 0.12, "tier": "GCP"}), encoding="utf-8")
            st_p.write_text(json.dumps({"month": "2026-12", "month_tx_bytes": 2 * pub.GIB, "month_rx_bytes": 0, "iface": "ens4", "last_raw_tx": 100, "last_raw_rx": 0, "last_cpu_total": 1000, "last_cpu_idle": 900, "last_cpu_ts": base_ts}), encoding="utf-8")
            ok, _ = pub.run_once(cfg_p, st_p, read_stat=lambda: (2000, 1700), read_nic=lambda _: (100 + pub.GIB, 50), read_disk=lambda: None, now_fn=lambda: base_ts + 60.0)
            self.assertTrue(ok)
            self.assertEqual(stat.S_IMODE(out_p.stat().st_mode), 0o644)
            doc = json.loads(out_p.read_text(encoding="utf-8"))
            self.assertEqual((doc["traffic"]["cap_kind"], doc["traffic"]["est_usd"]), ("free", 0.24))

    def test_root_disk_ceil_used_pct(self) -> None:
        st = FakeStatvfs(f_frsize=4096, f_bsize=4096, f_blocks=1000, f_bfree=100, f_bavail=50)
        d = pub.root_disk_from_statvfs(st, fs_type="ext4")
        self.assertEqual((d["mount_point"], d["fs_type"], d["role"], d["read_only"]), ("/", "ext4", "root", False))
        self.assertEqual((d["total_bytes"], d["avail_bytes"], d["used_pct"]), (1000 * 4096, 50 * 4096, 95))


class IngestTests(unittest.TestCase):
    def test_valid_write_atomic_0644_and_allowlist(self) -> None:
        self.assertEqual(ing.allowed_hosts({}), frozenset({"gcp-hk", "vultr", "tx"}))
        self.assertEqual(ing.allowed_hosts({"SPAWN_TELEMETRY_ALLOWED_HOSTS": "a, b"}), frozenset({"a", "b"}))
        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td)
            raw = json.dumps({"name": "vultr", "at_ms": 1_796_000_000_000}).encode("utf-8")
            ok, msg = ing.ingest("vultr", io.BytesIO(raw), out_dir, ing.DEFAULT_ALLOWED)
            self.assertTrue(ok, msg)
            dest = out_dir / "vultr.json"
            self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o644)
            self.assertEqual(json.loads(dest.read_text(encoding="utf-8"))["name"], "vultr")

    def test_rejects_disallowed_oversized_mismatch_and_bad_at_ms(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_dir, allowed = Path(td), frozenset({"vultr"})
            bad_cases = [
                ("rogue", json.dumps({"name": "rogue", "at_ms": 1}).encode(), allowed),
                ("../etc", json.dumps({"name": "../etc", "at_ms": 1}).encode(), frozenset({"../etc"})),
                ("vultr", b"", allowed),
                ("vultr", json.dumps({"name": "vultr", "at_ms": 1, "pad": "x" * 9000}).encode(), allowed),
                ("vultr", b"{bad json", allowed),
                ("vultr", json.dumps({"name": "tx", "at_ms": 1}).encode(), allowed),
                ("vultr", json.dumps({"name": "vultr", "at_ms": True}).encode(), allowed),
                ("vultr", json.dumps({"name": "vultr", "at_ms": 0}).encode(), allowed),
            ]
            for host, data, allow in bad_cases:
                ok, _ = ing.ingest(host, io.BytesIO(data), out_dir, allow)
                self.assertFalse(ok)
            self.assertEqual(list(out_dir.iterdir()), [])
            self.assertEqual(ing.main([]), 2)


if __name__ == "__main__":
    unittest.main()
