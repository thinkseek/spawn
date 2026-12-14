#!/usr/bin/env python3
"""Unit tests for deploy/host-telemetry publisher and ingest receiver."""

from __future__ import annotations

import importlib.util
import io
import json
import os
import stat
import subprocess
import tempfile
import types
import unittest
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent


def _load_module(name: str, filename: str) -> types.ModuleType:
    spec = importlib.util.spec_from_file_location(name, HERE / filename)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


publisher = _load_module("spawn_host_telemetry", "spawn-host-telemetry.py")
ingest = _load_module("ingest_host_telemetry", "ingest-host-telemetry.py")


class FakeProc:
    def __init__(self, returncode: int) -> None:
        self.returncode = returncode
        self.stdout = b""
        self.stderr = b""


class FakeStatvfs:
    def __init__(
        self,
        *,
        f_frsize: int,
        f_bsize: int,
        f_blocks: int,
        f_bfree: int,
        f_bavail: int,
        f_flag: int = 0,
    ) -> None:
        self.f_frsize = f_frsize
        self.f_bsize = f_bsize
        self.f_blocks = f_blocks
        self.f_bfree = f_bfree
        self.f_bavail = f_bavail
        self.f_flag = f_flag


class PublisherTests(unittest.TestCase):
    def test_proc_stat_ignores_guest_columns_and_computes_interval_delta(self) -> None:
        raw = "cpu  100 10 50 800 40 0 0 0 80 5\ncpu0 50 5 25 400 20 0 0 0 40 2\n"
        self.assertEqual(publisher.parse_proc_stat(raw), (1000, 840))

        sleeps: list[float] = []
        state = {
            "last_cpu_total": 1000,
            "last_cpu_idle": 840,
            "last_cpu_at": 1000.0,
        }
        pct, sample = publisher.measure_cpu_pct(
            state,
            read_stat=lambda: (2000, 1440),  # dt=1000, di=600 -> 40.0% busy
            sleep_fn=sleeps.append,
            now_fn=lambda: 1060.0,
        )
        self.assertEqual(pct, 40.0)
        self.assertEqual(sample, (2000, 1440, 1060.0))
        self.assertEqual(sleeps, [])

    def test_cold_start_uses_two_second_fallback(self) -> None:
        readings = iter([(1000, 800), (2000, 1500)])
        times = iter([500.0, 502.0])
        sleeps: list[float] = []

        pct, sample = publisher.measure_cpu_pct(
            {},
            read_stat=lambda: next(readings),
            sleep_fn=sleeps.append,
            now_fn=lambda: next(times),
        )
        self.assertEqual(sleeps, [2.0])
        self.assertEqual(pct, 30.0)
        self.assertEqual(sample, (2000, 1500, 502.0))

    def test_reboot_counter_reset_and_out_of_range_gaps_use_fallback(self) -> None:
        # Reboot: current counter < previous counter -> falls back to 2.0s sample.
        readings = iter([(200, 150), (400, 300)])
        times = iter([1060.0, 1062.0])
        sleeps: list[float] = []
        pct, sample = publisher.measure_cpu_pct(
            {"last_cpu_total": 5000, "last_cpu_idle": 4000, "last_cpu_at": 1000.0},
            read_stat=lambda: next(readings),
            sleep_fn=sleeps.append,
            now_fn=lambda: next(times),
        )
        self.assertEqual(sleeps, [2.0])
        self.assertEqual(pct, 25.0)
        self.assertEqual(sample, (400, 300, 1062.0))

        # Gap > 1h (3601s) and gap < 5s (3s) both trigger 2.0s fallback.
        for gap in (3601.0, 3.0):
            r = iter([(1000, 900), (2000, 1700)])
            t = iter([1000.0 + gap, 1002.0 + gap])
            s: list[float] = []
            pct2, _ = publisher.measure_cpu_pct(
                {"last_cpu_total": 500, "last_cpu_idle": 450, "last_cpu_at": 1000.0},
                read_stat=lambda r=r: next(r),
                sleep_fn=s.append,
                now_fn=lambda t=t: next(t),
            )
            self.assertEqual(s, [2.0])
            self.assertEqual(pct2, 20.0)

    def test_month_rollover_resets_traffic_but_keeps_cpu_state(self) -> None:
        prev = {
            "month": "2026-11",
            "tx_bytes": 500_000,
            "rx_bytes": 900_000,
            "last_nic_tx": 1_000_000,
            "last_nic_rx": 2_000_000,
            "last_cpu_total": 12345,
            "last_cpu_idle": 10000,
            "last_cpu_at": 1700000000.0,
        }
        rolled = publisher.update_monthly_traffic(prev, "2026-12", (1_005_000, 2_010_000))
        self.assertEqual(rolled["month"], "2026-12")
        self.assertEqual(rolled["tx_bytes"], 0)
        self.assertEqual(rolled["rx_bytes"], 0)
        self.assertEqual(rolled["last_nic_tx"], 1_005_000)
        self.assertEqual(rolled["last_nic_rx"], 2_010_000)
        # CPU state must survive month rollover intact.
        self.assertEqual(rolled["last_cpu_total"], 12345)
        self.assertEqual(rolled["last_cpu_idle"], 10000)
        self.assertEqual(rolled["last_cpu_at"], 1700000000.0)

        # Same-month delta accumulation.
        next_state = publisher.update_monthly_traffic(rolled, "2026-12", (1_015_000, 2_040_000))
        self.assertEqual(next_state["tx_bytes"], 10_000)
        self.assertEqual(next_state["rx_bytes"], 30_000)

    def test_ssh_retry_backoff_and_preserves_cpu_state_on_total_failure(self) -> None:
        base_ts = 1_797_206_400.0  # 2026-12-14T00:00:00Z
        with tempfile.TemporaryDirectory() as tmpdir:
            state_file = Path(tmpdir) / "state.json"
            initial_state = {
                "month": "2026-12",
                "tx_bytes": 100,
                "rx_bytes": 200,
                "last_nic_tx": 1000,
                "last_nic_rx": 2000,
                "last_cpu_total": 1000,
                "last_cpu_idle": 800,
                "last_cpu_at": base_ts,
            }
            publisher.save_state_atomic(state_file, initial_state)
            env = {
                "SPAWN_TELEMETRY_HOST": "vultr",
                "SPAWN_TELEMETRY_SSH_TARGET": "telemetry@control.example",
                "SPAWN_TELEMETRY_STATE_FILE": str(state_file),
                "SPAWN_TELEMETRY_IFACE": "eth0",
            }
            seen_cmds: list[list[str]] = []
            seen_timeouts: list[Any] = []
            sleeps: list[float] = []

            def fail_all(cmd: list[str], **kwargs: Any) -> FakeProc:
                seen_cmds.append(cmd)
                seen_timeouts.append(kwargs.get("timeout"))
                raise subprocess.TimeoutExpired(cmd=cmd, timeout=12)

            ok, _ = publisher.run_once(
                env,
                read_stat=lambda: (2000, 1500),
                read_nic=lambda _iface: (1500, 2800),
                read_disk=lambda: {
                    "mount_point": "/",
                    "fs_type": "ext4",
                    "role": "root",
                    "read_only": False,
                    "total_bytes": 1000,
                    "avail_bytes": 200,
                    "used_pct": 80,
                },
                sleep_fn=sleeps.append,
                now_fn=lambda: base_ts + 60.0,
                run_fn=fail_all,
            )
            self.assertFalse(ok)
            self.assertEqual(len(seen_cmds), 3)
            self.assertEqual(sleeps, [1.0, 3.0])
            self.assertEqual(seen_timeouts, [12, 12, 12])
            self.assertIn("-T", seen_cmds[0])
            self.assertIn("ServerAliveInterval=5", seen_cmds[0])

            # Traffic persisted before upload; last_cpu_* preserved on total failure.
            saved = publisher.load_state(state_file)
            self.assertEqual(saved["tx_bytes"], 600)
            self.assertEqual(saved["rx_bytes"], 1000)
            self.assertEqual(saved["last_cpu_total"], 1000)
            self.assertEqual(saved["last_cpu_idle"], 800)
            self.assertEqual(saved["last_cpu_at"], base_ts)

            # Succeeding on retry attempt 2 updates last_cpu_*.
            attempts = {"n": 0}
            retry_sleeps: list[float] = []

            def succeed_second(cmd: list[str], **kwargs: Any) -> FakeProc:
                attempts["n"] += 1
                return FakeProc(1 if attempts["n"] == 1 else 0)

            ok2, snap2 = publisher.run_once(
                env,
                read_stat=lambda: (3000, 2200),
                read_nic=lambda _iface: (1700, 2900),
                read_disk=lambda: {
                    "mount_point": "/",
                    "fs_type": "ext4",
                    "role": "root",
                    "read_only": False,
                    "total_bytes": 1000,
                    "avail_bytes": 200,
                    "used_pct": 80,
                },
                sleep_fn=retry_sleeps.append,
                now_fn=lambda: base_ts + 120.0,
                run_fn=succeed_second,
            )
            self.assertTrue(ok2)
            self.assertEqual(retry_sleeps, [1.0])
            self.assertEqual(snap2["cpu_pct"], 30.0)  # dt=2000, di=1400 -> 30.0%
            saved2 = publisher.load_state(state_file)
            self.assertEqual(saved2["last_cpu_total"], 3000)
            self.assertEqual(saved2["last_cpu_idle"], 2200)
            self.assertEqual(saved2["last_cpu_at"], base_ts + 120.0)

    def test_root_disk_used_pct_matches_df_and_disk_space_ceil(self) -> None:
        # 1000 blocks total, 100 free to root (900 used), 50 avail to non-root
        # (5% root reserve). df/disk/space.rs computes ceil(900 / (900 + 50)) = ceil(94.73%) = 95%.
        st = FakeStatvfs(
            f_frsize=4096,
            f_bsize=4096,
            f_blocks=1000,
            f_bfree=100,
            f_bavail=50,
            f_flag=0,
        )
        disk = publisher.root_disk_from_statvfs(st, fs_type="ext4")
        self.assertEqual(disk["mount_point"], "/")
        self.assertEqual(disk["fs_type"], "ext4")
        self.assertEqual(disk["role"], "root")
        self.assertFalse(disk["read_only"])
        self.assertEqual(disk["total_bytes"], 1000 * 4096)
        self.assertEqual(disk["avail_bytes"], 50 * 4096)
        self.assertEqual(disk["used_pct"], 95)


class IngestTests(unittest.TestCase):
    def test_valid_payload_writes_atomically_with_0644(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            out_dir = Path(tmpdir)
            payload = json.dumps({"name": "vultr", "at_ms": 1_796_000_000_000}).encode("utf-8")
            ok, msg = ingest.ingest_stream(
                io.BytesIO(payload),
                out_dir,
                frozenset({"vultr", "tx"}),
                original_command="vultr",
            )
            self.assertTrue(ok, msg)
            dest = out_dir / "vultr.json"
            self.assertTrue(dest.exists())
            mode = stat.S_IMODE(dest.stat().st_mode)
            self.assertEqual(mode, 0o644)
            self.assertEqual(json.loads(dest.read_text(encoding="utf-8"))["name"], "vultr")

    def test_validation_rejects_oversized_disallowed_traversal_and_mismatch(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            out_dir = Path(tmpdir)
            allowed = frozenset({"vultr"})

            # Oversized (> 8192 bytes).
            big = json.dumps({"name": "vultr", "at_ms": 1, "pad": "x" * 9000}).encode("utf-8")
            ok, _ = ingest.ingest_stream(io.BytesIO(big), out_dir, allowed)
            self.assertFalse(ok)

            # Disallowed host.
            other = json.dumps({"name": "rogue", "at_ms": 1}).encode("utf-8")
            ok, _ = ingest.ingest_stream(io.BytesIO(other), out_dir, allowed)
            self.assertFalse(ok)

            # Path traversal.
            bad_name = json.dumps({"name": "../etc", "at_ms": 1}).encode("utf-8")
            ok, _ = ingest.ingest_stream(io.BytesIO(bad_name), out_dir, frozenset({"../etc"}))
            self.assertFalse(ok)

            # SSH_ORIGINAL_COMMAND mismatch.
            good = json.dumps({"name": "vultr", "at_ms": 1}).encode("utf-8")
            ok, _ = ingest.ingest_stream(
                io.BytesIO(good), out_dir, allowed, original_command="tx"
            )
            self.assertFalse(ok)

            # Invalid JSON and invalid at_ms.
            ok, _ = ingest.ingest_stream(io.BytesIO(b"{not json"), out_dir, allowed)
            self.assertFalse(ok)
            bad_ts = json.dumps({"name": "vultr", "at_ms": True}).encode("utf-8")
            ok, _ = ingest.ingest_stream(io.BytesIO(bad_ts), out_dir, allowed)
            self.assertFalse(ok)

            # Nothing written to out_dir.
            self.assertEqual(list(out_dir.iterdir()), [])

    def test_resolve_allowed_hosts_precedence(self) -> None:
        self.assertEqual(
            ingest.resolve_allowed_hosts({"SPAWN_TELEMETRY_ALLOWED_HOSTS": "a, b"}, "c"),
            frozenset({"c"}),
        )
        self.assertEqual(
            ingest.resolve_allowed_hosts({"SPAWN_TELEMETRY_ALLOWED_HOSTS": "a, b"}, None),
            frozenset({"a", "b"}),
        )
        self.assertEqual(
            ingest.resolve_allowed_hosts({}, None),
            ingest.DEFAULT_ALLOWED_HOSTS,
        )


if __name__ == "__main__":
    unittest.main()
