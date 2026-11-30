#!/usr/bin/env python3
"""Self-test of score.py: good fixtures pass, every mutation fails its check.

    python3 scripts/always-on/selftest.py

Builds each dimension's raw outputs in a temporary directory, scores them
with the real thresholds.json, and checks: the good fixture's verdict (GO for
D6 and the control plane, INCOMPLETE for provenance and cross-node, whose
blocked / not-yet-measured checks never pass), then one mutation per case,
each of which must turn its named check to fail (or not_run) and the verdict
away from GO; and pgprobe.py's cgroup v1/v2 and RSS readers over fake /proc
and /sys/fs/cgroup trees. Needs nothing but python3; no PostgreSQL, no cargo.
"""

import copy
import json
import pathlib
import sys
import tempfile

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import score  # noqa: E402  (the scorer beside this file)


def d6_run(n):
    return {
        "operations": {
            "checkpoint_changed": {"p50_ms": 20.0, "p95_ms": 80.0, "p99_ms": 95.0, "n": n * 12},
            "merge_base": {"p50_ms": 40.0, "p95_ms": 90.0, "p99_ms": 98.0, "n": n * 2},
            "land_main": {"p50_ms": 6.0, "p95_ms": 11.0, "p99_ms": 13.0, "n": n},
        },
        "always_on_d6": {
            "max_bytes_per_landing": 5_460_000, "expected_landings": n, "landings_completed": n,
            "merged_files_verified": n, "logical_written_bytes": n * 5_500_000,
            "cdc_shifted_files": n, "cdc_shifted_logical_bytes": n * 5_243_500,
            "cdc_unique_stored_bytes": n * 1_300_000, "cdc_dedup_ratio": 3.1,
            "cdc_fixed_block_dedup_ratio": 1.0, "slo_cdc_dedup_passed": True,
            "crash_restart_drill": drill(),
        },
    }


def drill(**extra):
    base = {
        "verified": True, "lost_refs": 0, "lost_commits": 0, "corrupt_objects": 0,
        "sigkill_executed": True, "exit_signal": 9, "committed_before_kill": 6,
        "journal_entries_before_commit": 10, "journal_entries_after_commit": 11,
        "torn_tail_present_before_commit": True, "torn_tail_healed_on_disk": True,
        "torn_tail_healed_and_committed": True, "post_torn_commit_reconciled": True,
        "reconcile_pre_last_journal_seq": 10, "reconcile_post_entries_considered": 1,
        "reconcile_post_last_journal_seq": 11, "reconcile_converged_entries_considered": 0,
        "verifier_pid": 4242, "recovery_ms": 120.0, "snapshots_verified": 17,
    }
    base.update(extra)
    return base


def steps(*names):
    return "".join(json.dumps({"step": n, "rc": 0, "seconds": 1}) + "\n" for n in names)


def fixture_d6():
    files = {f"d6_{n}_r{r}.json": d6_run(n) for n in (8, 16) for r in (1, 2)}
    files["pg_restart_verify.json"] = drill(inject_torn_tail=True)
    files["steps.jsonl"] = steps("d6_8_r1", "d6_16_r1", "d6_8_r2", "d6_16_r2", "pg_restart_verify")
    return files, {"repeats": "2", "l1_fs_type": "tmpfs"}


def control_plane_report():
    return {
        "dimension_b_pg16": {
            "event_log_xid8": {
                "events_written": 1024, "events_target": 1024, "events_per_sec": 300.0,
                "out_of_order_reads": 0, "duplicate_reads": 0, "missing_reads": 0, "unexpected_reads": 0,
                "deadlocks": 0, "write_errors": 0, "read_errors": 0,
                "deterministic_commit_id_inversions": 4, "commit_id_inversions": 5,
                "xmin_holdbacks_attempted": 2, "xmin_holdbacks_verified": 2, "xmin_premature_leaks": 0,
            },
            "sharded_bridge_claim": {
                "commands_claimed_unique": 256, "commands_target": 256, "claims_per_sec": 120.0,
                "duplicate_claims": 0, "unclaimed_commands": 0, "wrong_shard_claims": 0, "deadlocks": 0,
                "submit_errors": 0, "claim_errors": 0, "finish_errors": 0,
                "per_shard_counts": {"shard_0": 64, "shard_1": 64, "shard_2": 64, "shard_3": 64},
            },
        },
        "dimension_c_attribution": {
            "bridge_driven": True, "tasks_total": 16, "tasks_fully_attributed": 16, "attribution_gaps": 0,
            "completeness_pct": 100.0, "total_work_duration_ms": 856, "total_tokens": 243200,
            "unpriced_tokens": 0, "total_cost_usd": 0.732, "negative_cases_total": 12,
            "negative_cases_caught": 12,
            "field_gaps": {f: 0 for f in ("agent_id", "execution_id", "task_id", "model_label", "transcript_ref",
                                          "duration_ms", "cost_or_tokens", "landing_record")},
        },
    }


def cgroup(**extra):
    base = {"pid": 77, "pid_alive": True, "unit": "ao-pg.scope", "cgroup_version": 2,
            "cpu_quota_cores": 1.0, "memory_max_bytes": 1073741824, "swap_max_bytes": 0,
            "host_swap_total_kb": 0, "memory_peak_bytes": 500_000_000, "oom_kill": 0,
            "oom_counter_source": "memory.events", "systemd_props": {"MemorySwapMax": "0"}, "errors": []}
    base.update(extra)
    return base


SERVE_LOG = (
    "running 1 test\n"
    "[stress:spawn-serve-1000] reqs=1000 reads=900 writes=100 failures=0 too_many_clients=0 samples=40 "
    "peak_role_conns=8/8 peak_pg_stat_activity=14/22 elapsed_ms=812.0 rps=1231.5 p50_ms=3.10 p95_ms=40.00 "
    "p99_ms=60.00\n"
    "test serve::tests::thousand_concurrent_http_requests_stay_bounded_under_1c1g_pg ... ok\n"
    "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1999 filtered out\n"
)


def samples(*conns):
    return "".join(json.dumps({"ok": True, "phase": "cp_bench", "conns": c, "active": 1, "deadlocks": 3,
                               "rss_kb": 400_000, "cg_mem_bytes": 600_000_000}) + "\n" for c in conns)


def fixture_control_plane():
    files = {
        "cp.json": control_plane_report(),
        "cgroup_start.json": cgroup(),
        "cgroup_end.json": cgroup(),
        "pg.json": {"server_version": "17.12", "server_version_num": 170012, "max_connections": 30},
        "samples.jsonl": samples(3, 14, 9, 2),
        "serve.log": SERVE_LOG,
        "pg_server.log": "LOG:  database system is ready to accept connections\n",
        "steps.jsonl": steps("cp_bench", "serve_build", "serve_burst"),
    }
    return files, {"pg_limit": "systemd", "serve_test": "run"}


def fixture_provenance():
    return {"cp.json": control_plane_report(), "steps.jsonl": steps("cp_bench")}, {}


def fixture_cross_node():
    files = {
        "r2.json": {"requested": True, "prefix": "locktest/always-on/ao.Ab12Cd/", "seeded_events": 2000,
                    "seeded_max_id": 2003, "dump_rc": 0, "verify_rc": 0},
        "verify.log": "spawn backup verify: locktest/always-on/ao.Ab12Cd/postgres/hourly/spawn-x.dump.gpg "
                      "restored to its record (2004 events, max id 2004) into spawn_drill_1; no bundle to open yet\n",
        "steps.jsonl": steps("init_db", "seed", "backup_dump", "backup_verify"),
    }
    return files, {}


FIXTURES = {"d6": fixture_d6, "control_plane": fixture_control_plane,
            "provenance": fixture_provenance, "cross_node": fixture_cross_node}
GOOD_VERDICT = {"d6": "GO", "control_plane": "GO", "provenance": "INCOMPLETE", "cross_node": "INCOMPLETE"}


def cp_ev(f):
    return f["cp.json"]["dimension_b_pg16"]["event_log_xid8"]


def cp_sh(f):
    return f["cp.json"]["dimension_b_pg16"]["sharded_bridge_claim"]


def cp_attr(f):
    return f["cp.json"]["dimension_c_attribution"]


def d6_ao(f, n=16, r=1):
    return f[f"d6_{n}_r{r}.json"]["always_on_d6"]


# (dimension, case, mutation(files, inputs), check that must fail or not run)
CASES = [
    ("d6", "missing_run", lambda f, i: f.pop("d6_8_r2.json"), "d6.8.landings_verified"),
    ("d6", "malformed_restart", lambda f, i: f.__setitem__("pg_restart_verify.json", "{not json"),
     "d6.force_kill_self_heal"),
    ("d6", "l1_not_tmpfs", lambda f, i: i.__setitem__("l1_fs_type", "ext4"), "d6.l1_tmpfs"),
    ("d6", "lost_commit", lambda f, i: d6_ao(f)["crash_restart_drill"].__setitem__("lost_commits", 1),
     "d6.zero_data_loss"),
    ("d6", "restart_lost_ref", lambda f, i: f["pg_restart_verify.json"].__setitem__("lost_refs", 1),
     "d6.zero_data_loss"),
    ("d6", "corrupt_object", lambda f, i: d6_ao(f, 8)["crash_restart_drill"].__setitem__("corrupt_objects", 2),
     "d6.zero_corruption"),
    ("d6", "torn_tail_not_healed",
     lambda f, i: d6_ao(f)["crash_restart_drill"].__setitem__("torn_tail_healed_on_disk", False),
     "d6.zero_corruption"),
    ("d6", "journal_not_reconciled",
     lambda f, i: d6_ao(f)["crash_restart_drill"].__setitem__("reconcile_converged_entries_considered", 1),
     "d6.zero_corruption"),
    ("d6", "no_sigkill", lambda f, i: d6_ao(f)["crash_restart_drill"].__setitem__("sigkill_executed", False),
     "d6.force_kill_self_heal"),
    ("d6", "too_few_commits_before_kill",
     lambda f, i: d6_ao(f)["crash_restart_drill"].__setitem__("committed_before_kill", 2), "d6.force_kill_self_heal"),
    ("d6", "restart_without_torn_tail", lambda f, i: f["pg_restart_verify.json"].__setitem__("inject_torn_tail", False),
     "d6.force_kill_self_heal"),
    ("d6", "landing_over_50mib", lambda f, i: d6_ao(f, 16, 2).__setitem__("max_bytes_per_landing", 60_000_000),
     "d6.16.bytes_per_landing"),
    ("d6", "partial_landings", lambda f, i: d6_ao(f).__setitem__("landings_completed", 15), "d6.16.landings_verified"),
    ("d6", "low_cdc_dedup", lambda f, i: d6_ao(f).__setitem__("cdc_dedup_ratio", 1.5), "d6.16.fastcdc_effective"),
    ("d6", "fixed_block_cheating_corpus", lambda f, i: d6_ao(f, 8).__setitem__("cdc_fixed_block_dedup_ratio", 1.5),
     "d6.8.fastcdc_effective"),
    ("d6", "slow_checkpoint", lambda f, i: f["d6_8_r1.json"]["operations"]["checkpoint_changed"].__setitem__(
        "p95_ms", 700.0), "d6.8.checkpoint_p95"),
    ("d6", "slow_merge", lambda f, i: f["d6_16_r2.json"]["operations"]["merge_base"].__setitem__("p95_ms", 1500.0),
     "d6.16.merge_p95"),
    ("d6", "short_land_sample", lambda f, i: f["d6_16_r1.json"]["operations"]["land_main"].__setitem__("n", 15),
     "d6.16.land_p95"),
    ("d6", "unstable_p95", lambda f, i: f["d6_8_r2.json"]["operations"]["merge_base"].__setitem__("p95_ms", 300.0),
     "d6.8.p95_stable"),
    ("d6", "one_repeat", lambda f, i: i.__setitem__("repeats", "1"), "d6.16.p95_stable"),
    ("d6", "failed_step", lambda f, i: f.__setitem__("steps.jsonl", f["steps.jsonl"].replace('"rc": 0', '"rc": 1', 1)),
     "harness.steps"),
    ("control_plane", "taskset_envelope", lambda f, i: i.__setitem__("pg_limit", "taskset"), "cp.envelope"),
    ("control_plane", "two_cpus", lambda f, i: f["cgroup_start.json"].__setitem__("cpu_quota_cores", 2.0),
     "cp.envelope"),
    ("control_plane", "no_memory_limit", lambda f, i: f["cgroup_start.json"].__setitem__("memory_max_bytes", None),
     "cp.envelope"),
    ("control_plane", "swap_allowed", lambda f, i: f["cgroup_start.json"].update(
        swap_max_bytes=1 << 30, host_swap_total_kb=1 << 20), "cp.envelope"),
    ("control_plane", "pg16", lambda f, i: f["pg.json"].update(server_version="16.16", server_version_num=160016),
     "cp.pg_version"),
    ("control_plane", "max_conn_100", lambda f, i: f["pg.json"].__setitem__("max_connections", 100),
     "cp.max_connections"),
    ("control_plane", "probe_error", lambda f, i: f.__setitem__(
        "samples.jsonl", f["samples.jsonl"] + json.dumps({"ok": False, "error": "psql"}) + "\n"), "cp.monitor"),
    ("control_plane", "too_few_samples", lambda f, i: f.__setitem__("samples.jsonl", samples(3, 4)), "cp.monitor"),
    ("control_plane", "peak_22", lambda f, i: f.__setitem__("samples.jsonl", samples(3, 22, 4)),
     "cp.peak_connections"),
    ("control_plane", "pg_deadlock", lambda f, i: f.__setitem__(
        "samples.jsonl", f["samples.jsonl"] + samples(2).replace('"deadlocks": 3', '"deadlocks": 4')),
     "cp.no_deadlocks"),
    ("control_plane", "writer_deadlock", lambda f, i: cp_ev(f).__setitem__("deadlocks", 1), "cp.no_deadlocks"),
    ("control_plane", "missed_read", lambda f, i: cp_ev(f).__setitem__("missing_reads", 1), "cp.event_delivery"),
    ("control_plane", "duplicate_read", lambda f, i: cp_ev(f).__setitem__("duplicate_reads", 1),
     "cp.event_delivery"),
    ("control_plane", "too_few_events", lambda f, i: cp_ev(f).update(events_written=512, events_target=512),
     "cp.event_delivery"),
    ("control_plane", "xmin_leak", lambda f, i: cp_ev(f).__setitem__("xmin_premature_leaks", 1),
     "cp.xid8_watermark"),
    ("control_plane", "no_det_inversions", lambda f, i: cp_ev(f).__setitem__("deterministic_commit_id_inversions", 0),
     "cp.xid8_watermark"),
    ("control_plane", "double_claim", lambda f, i: cp_sh(f).__setitem__("duplicate_claims", 1),
     "cp.shard_claim_integrity"),
    ("control_plane", "slow_claims", lambda f, i: cp_sh(f).__setitem__("claims_per_sec", 10.0),
     "cp.shard_claim_throughput"),
    ("control_plane", "one_shard", lambda f, i: cp_sh(f).__setitem__("per_shard_counts", {"shard_0": 256}),
     "cp.shard_claim_throughput"),
    ("control_plane", "oom_kill", lambda f, i: f["cgroup_end.json"].__setitem__("oom_kill", 1), "cp.no_oom"),
    ("control_plane", "oom_counter_unreadable", lambda f, i: f["cgroup_end.json"].__setitem__("oom_kill", None),
     "cp.no_oom"),
    ("control_plane", "postmaster_gone", lambda f, i: f["cgroup_end.json"].__setitem__("pid_alive", False),
     "cp.no_oom"),
    ("control_plane", "oom_in_log", lambda f, i: f.__setitem__(
        "pg_server.log", "LOG:  server process (PID 9) was terminated by signal 9: Killed\n"), "cp.no_oom"),
    ("control_plane", "serve_failures", lambda f, i: f.__setitem__("serve.log", SERVE_LOG.replace(
        "failures=0", "failures=3")), "cp.serve_burst_1000"),
    ("control_plane", "serve_filtered_out", lambda f, i: f.__setitem__("serve.log", SERVE_LOG.replace(
        "1 passed", "0 passed")), "cp.serve_burst_1000"),
    ("control_plane", "serve_skipped", lambda f, i: i.__setitem__("serve_test", "skipped"), "cp.serve_burst_1000"),
    ("control_plane", "cp_report_missing", lambda f, i: f.pop("cp.json"), "cp.event_delivery"),
    ("provenance", "attribution_gap", lambda f, i: cp_attr(f).__setitem__("attribution_gaps", 1),
     "prov.completeness"),
    ("provenance", "missing_transcript_ref", lambda f, i: cp_attr(f)["field_gaps"].__setitem__("transcript_ref", 1),
     "prov.field.transcript_ref"),
    ("provenance", "missing_model_label_key", lambda f, i: cp_attr(f)["field_gaps"].pop("model_label"),
     "prov.field.model_label"),
    ("provenance", "zero_duration", lambda f, i: cp_attr(f).__setitem__("total_work_duration_ms", 0),
     "prov.real_duration"),
    ("provenance", "unpriced_tokens", lambda f, i: cp_attr(f).__setitem__("unpriced_tokens", 10),
     "prov.tokens_and_cost"),
    ("provenance", "missed_negative", lambda f, i: cp_attr(f).__setitem__("negative_cases_caught", 11),
     "prov.falsification"),
    ("provenance", "too_few_negatives", lambda f, i: cp_attr(f).update(negative_cases_total=8,
                                                                         negative_cases_caught=8),
     "prov.falsification"),
    ("provenance", "not_bridge", lambda f, i: cp_attr(f).__setitem__("bridge_driven", False), "prov.bridge_driven"),
    ("cross_node", "verify_failed", lambda f, i: f["r2.json"].__setitem__("verify_rc", 1), "xn.r2_roundtrip"),
    ("cross_node", "short_restore", lambda f, i: f.__setitem__("verify.log", f["verify.log"].replace(
        "2004 events", "1000 events")), "xn.r2_roundtrip"),
    ("cross_node", "live_prefix", lambda f, i: f["r2.json"].__setitem__("prefix", "postgres/"), "xn.r2_roundtrip"),
    ("cross_node", "no_credentials", lambda f, i: f.__setitem__("r2.json", {"requested": False}),
     "xn.r2_roundtrip"),
]


def write_tree(root, files):
    for name, text in files.items():
        path = pathlib.Path(root) / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)


def pgprobe_cases():
    """pgprobe's cgroup and RSS readers over fake /proc and /sys/fs/cgroup trees."""
    import pgprobe
    failures = []
    scope = "user.slice/user-1000.slice/user@1000.service/app.slice/ao-pg-x.scope"
    with tempfile.TemporaryDirectory(prefix="ao-selftest.") as tmp:
        pgprobe.PROC_ROOT = pathlib.Path(tmp, "proc")
        pgprobe.CGROUP_ROOT = pathlib.Path(tmp, "cg2")
        write_tree(tmp, {
            "proc/meminfo": "MemTotal: 1000 kB\nSwapTotal:   2097148 kB\n",
            "proc/123/cgroup": f"0::/{scope}\n",
            f"cg2/{scope}/cpu.max": "100000 100000\n",
            f"cg2/{scope}/memory.max": "1073741824\n",
            f"cg2/{scope}/memory.swap.max": "0\n",
            f"cg2/{scope}/memory.events": "low 0\nhigh 0\nmax 7\noom 1\noom_kill 1\n",
            f"cg2/{scope}/memory.peak": "500000000\n",
            "proc/123/stat": "123 (postgres) S 1 123\n",
            "proc/123/status": "Name: postgres\nVmRSS:\t   1000 kB\n",
            "proc/124/stat": "124 (postgres: writer) S 123 123\n",
            "proc/124/status": "VmRSS:\t   2000 kB\n",
            "proc/200/stat": "200 (other (x)) S 1 200\n",
            "proc/200/status": "VmRSS:\t   9000 kB\n",
            "pgdata/postmaster.pid": "123\n/pgdata\n",
        })
        v2 = pgprobe.cgroup_facts(123, None)
        want = {"cgroup_version": 2, "cpu_quota_cores": 1.0, "memory_max_bytes": 1073741824, "swap_max_bytes": 0,
                "oom_kill": 1, "oom_counter_source": "memory.events", "memory_peak_bytes": 500000000,
                "host_swap_total_kb": 2097148, "pid_alive": True}
        failures += [f"pgprobe v2 {k}: {v2.get(k)!r} != {v!r}" for k, v in want.items() if v2.get(k) != v]
        rss, root = pgprobe.tree_rss_kb(str(pathlib.Path(tmp, "pgdata")))
        if (rss, root) != (3000, 123):
            failures.append(f"pgprobe tree_rss_kb: {(rss, root)} != (3000, 123)")
        pathlib.Path(tmp, f"cg2/{scope}/memory.max").write_text("max\n")
        if pgprobe.cgroup_facts(123, None)["memory_max_bytes"] is not None:
            failures.append("pgprobe v2: memory.max 'max' read as a limit")

        pgprobe.CGROUP_ROOT = pathlib.Path(tmp, "cg1")
        write_tree(tmp, {
            "proc/321/cgroup": f"12:memory:/{scope}\n4:cpu,cpuacct:/{scope}\n1:name=systemd:/{scope}\n0::/{scope}\n",
            f"cg1/memory/{scope}/memory.limit_in_bytes": "1073741824\n",
            f"cg1/memory/{scope}/memory.max_usage_in_bytes": "600000000\n",
            f"cg1/memory/{scope}/memory.oom_control": "oom_kill_disable 0\nunder_oom 0\noom_kill 0\n",
            f"cg1/cpu,cpuacct/{scope}/cpu.cfs_quota_us": "100000\n",
            f"cg1/cpu,cpuacct/{scope}/cpu.cfs_period_us": "100000\n",
        })
        v1 = pgprobe.cgroup_facts(321, None)
        want = {"cgroup_version": 1, "cpu_quota_cores": 1.0, "memory_max_bytes": 1073741824, "swap_max_bytes": None,
                "oom_kill": 0, "oom_counter_source": "memory.oom_control", "memory_peak_bytes": 600000000}
        failures += [f"pgprobe v1 {k}: {v1.get(k)!r} != {v!r}" for k, v in want.items() if v1.get(k) != v]
        # The scorer's envelope over these real facts: v1 with host swap needs the scope's MemorySwapMax=0.
        if score.swap_ok(v1):
            failures.append("swap_ok accepted v1 facts with host swap and no MemorySwapMax=0")
        v1["systemd_props"] = {"MemorySwapMax": "0"}
        if not score.swap_ok(v1):
            failures.append("swap_ok refused v1 facts with MemorySwapMax=0")
    return failures


def run(dim, files, inputs, thresholds, sha):
    with tempfile.TemporaryDirectory(prefix="ao-selftest.") as tmp:
        for name, content in files.items():
            text = content if isinstance(content, str) else json.dumps(content)
            (pathlib.Path(tmp) / name).write_text(text)
        return score.score_dimension(dim, tmp, inputs, thresholds, sha, {"git": {"sha": "0" * 40}})


def main():
    thresholds, sha = score.load_thresholds(score.HERE / "thresholds.json")
    failures = []
    for dim, make in FIXTURES.items():
        files, inputs = make()
        doc = run(dim, files, inputs, thresholds, sha)
        bad = [c for c in doc["checks"] if c["status"] == "fail"]
        if doc["verdict"] != GOOD_VERDICT[dim] or bad:
            failures.append(f"good {dim}: verdict {doc['verdict']}, failing {[(c['id'], c.get('reason')) for c in bad]}")
    for dim, case, mutate, check_id in CASES:
        files, inputs = FIXTURES[dim]()
        files, inputs = copy.deepcopy(files), copy.deepcopy(inputs)
        mutate(files, inputs)
        doc = run(dim, files, inputs, thresholds, sha)
        status = {c["id"]: c["status"] for c in doc["checks"]}.get(check_id)
        if status not in ("fail", "not_run") or doc["verdict"] == "GO":
            failures.append(f"{dim}/{case}: {check_id} is {status}, verdict {doc['verdict']}")
    with tempfile.TemporaryDirectory(prefix="ao-selftest.") as tmp:
        for dim, make in FIXTURES.items():
            files, inputs = make()
            doc = run(dim, files, inputs, thresholds, sha)
            (pathlib.Path(tmp) / f"{dim}.json").write_text(json.dumps(doc))
        overall = score.summarize(tmp)
        if overall != "INCOMPLETE" or not (pathlib.Path(tmp) / "summary.md").read_text().startswith("# Always-On"):
            failures.append(f"summary: {overall}")
        (pathlib.Path(tmp) / "d6.json").unlink()
        if score.summarize(tmp) != "INCOMPLETE":
            failures.append("summary with a dimension missing is not INCOMPLETE")
    failures += pgprobe_cases()
    if failures:
        print("always-on selftest FAILED:\n  " + "\n  ".join(failures))
        return 1
    print(f"always-on selftest: {len(FIXTURES)} good fixtures, {len(CASES)} mutations and the cgroup v1/v2 "
          "readers behave")
    return 0


if __name__ == "__main__":
    sys.exit(main())
