#!/usr/bin/env python3
"""Scorer of the Always-On gates (docs/always-on-gates.md).

    score.py dim NAME --raw DIR --out FILE [--input KEY=VALUE]... [--binary NAME=PATH]...
                      [--pg-bin DIR] [--thresholds FILE]
        Judges one dimension's raw outputs against thresholds.json and writes
        <out>: inputs, measured values, thresholds, pass / fail / not_run per
        check, the environment's fingerprint and the git commit. Exit 0 GO,
        1 NO-GO, 3 INCOMPLETE (no check failed, at least one did not run).

    score.py summary --out-dir DIR
        Reads <dir>/{d6,control_plane,provenance,cross_node}.json and writes
        <dir>/summary.json and <dir>/summary.md. Exit as above, for the whole.

Fail-closed: a raw file that is missing or malformed fails every check that
reads it; a check that cannot run here is not_run with its reason, never a
pass. Thresholds live only in thresholds.json.
"""

import argparse
import datetime
import hashlib
import json
import os
import pathlib
import platform
import re
import shutil
import socket
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
SCHEMA_VERSION = 1
TITLES = {
    "d6": "D6 storage & concurrent branches",
    "control_plane": "Control plane on 1C/1G PG17 & sharding",
    "provenance": "Context & work-hour completeness",
    "cross_node": "Cross-node ops",
}
ORDER = ["d6", "control_plane", "provenance", "cross_node"]
EXIT_CODES = {"GO": 0, "NO-GO": 1, "INCOMPLETE": 3}
OOM_LOG = re.compile(r"out of memory|terminated by signal 9|oom-kill|Killed process", re.I)
VERIFY_LINE = re.compile(r"restored to its record \((\d+) events, max id (\d+)\)")


class NotRun(Exception):
    """A check that cannot run in this environment; its message is the reason."""


class Raw:
    """One dimension's raw directory. Unreadable files read as None."""

    def __init__(self, root):
        self.root = pathlib.Path(root)

    def text(self, name):
        try:
            return (self.root / name).read_text(errors="replace")
        except OSError:
            return None

    def json(self, name):
        text = self.text(name)
        try:
            return None if text is None else json.loads(text)
        except ValueError:
            return None

    def jsonl(self, name):
        text = self.text(name)
        if text is None:
            return None
        rows = []
        for line in text.splitlines():
            if line.strip():
                try:
                    rows.append(json.loads(line))
                except ValueError:
                    rows.append({"ok": False, "error": "unparseable line"})
        return rows


def need(value, what):
    if value is None:
        raise ValueError(f"raw output missing or unreadable: {what}")
    return value


def check(cid, threshold, judge):
    """judge() returns (ok, measured); raises NotRun or fails closed on bad data."""
    try:
        ok, measured = judge()
    except NotRun as reason:
        return {"id": cid, "status": "not_run", "threshold": threshold, "measured": None,
                "reason": str(reason)}
    except (KeyError, TypeError, ValueError, ZeroDivisionError, AttributeError) as err:
        return {"id": cid, "status": "fail", "threshold": threshold, "measured": None,
                "reason": f"{type(err).__name__}: {err}"}
    return {"id": cid, "status": "pass" if ok else "fail", "threshold": threshold,
            "measured": measured}


def verdict(checks):
    statuses = {c["status"] for c in checks}
    if "fail" in statuses:
        return "NO-GO"
    if "not_run" in statuses or not checks:
        return "INCOMPLETE"
    return "GO"


def steps_check(raw):
    def judge():
        steps = need(raw.jsonl("steps.jsonl"), "steps.jsonl")
        bad = [s for s in steps if s.get("rc") != 0]
        return not bad, {"steps": len(steps), "failed": bad}
    return check("harness.steps", "every harness step exits 0", judge)


# --- dimension 1: D6 -----------------------------------------------------------

def score_d6(raw, th, inputs):
    t = th["d6"]
    counts = [int(n) for n in t["branch_counts"]]
    repeats = int(inputs.get("repeats", "1"))
    runs = {n: [raw.json(f"d6_{n}_r{r}.json") for r in range(1, repeats + 1)] for n in counts}

    def all_runs(n):
        return [need(run, f"d6_{n}_r{i + 1}.json") for i, run in enumerate(runs[n])]

    def drills():
        return [r["always_on_d6"]["crash_restart_drill"] for n in counts for r in all_runs(n)]

    def restart():
        return need(raw.json("pg_restart_verify.json"), "pg_restart_verify.json")

    def post_torn_ok(d):
        return (d.get("torn_tail_present_before_commit") is True
                and d.get("torn_tail_healed_on_disk") is True
                and d.get("torn_tail_healed_and_committed") is True
                and d.get("post_torn_commit_reconciled") is True
                and d["journal_entries_after_commit"] == d["journal_entries_before_commit"] + 1
                and d.get("reconcile_post_entries_considered", 0) >= 1
                and d.get("reconcile_converged_entries_considered") == 0
                and d["reconcile_post_last_journal_seq"] > d["reconcile_pre_last_journal_seq"] > 0)

    def zero_loss():
        all_d = drills() + [restart()]
        lost = sum(d["lost_refs"] + d["lost_commits"] for d in all_d)
        verified = all(d.get("verified") is True for d in all_d)
        return lost == 0 and verified, {"lost_refs_plus_commits": lost, "all_verified": verified,
                                        "drills": len(all_d)}

    def zero_corruption():
        all_d = drills() + [restart()]
        corrupt = sum(d["corrupt_objects"] for d in all_d)
        healed = all(post_torn_ok(d) for d in all_d)
        return corrupt == 0 and healed, {"corrupt_objects": corrupt, "journal_healed_and_reconciled": healed}

    def self_heal():
        ds = drills()
        r = restart()
        killed = all(d.get("sigkill_executed") is True and d.get("exit_signal") == 9
                     and d.get("committed_before_kill", 0) >= t["crash_commits_before_kill_min"]
                     and d.get("verifier_pid", 0) > 0 for d in ds)
        restart_ok = r.get("inject_torn_tail") is True and post_torn_ok(r)
        return killed and restart_ok, {
            "sigkill_drills_ok": killed, "pg_restart_ok": restart_ok,
            "recovery_ms": [d.get("recovery_ms") for d in ds],
            "pg_restart_snapshots_verified": r.get("snapshots_verified"),
        }

    checks = [
        check("d6.l1_tmpfs", f"L1 root on {t['l1_fs_types']}",
              lambda: (inputs.get("l1_fs_type") in t["l1_fs_types"],
                       {"l1_fs_type": inputs.get("l1_fs_type")})),
        check("d6.zero_data_loss", "lost refs + lost commits == 0 in every SIGKILL drill and the PG restart",
              zero_loss),
        check("d6.zero_corruption", "corrupt objects == 0; torn journal tail healed, +1 entry, reconciled",
              zero_corruption),
        check("d6.force_kill_self_heal",
              f"SIGKILL (signal 9) after >= {t['crash_commits_before_kill_min']} commits heals; "
              "PG restart + injected torn tail heals", self_heal),
    ]
    for n in counts:
        checks.extend(d6_branch_checks(n, t, all_runs, repeats))
    checks.append(steps_check(raw))
    measured = {}
    for n in counts:
        good = [r for r in runs[n] if r is not None]
        try:
            measured[str(n)] = {
                "repeats_read": len(good),
                "max_bytes_per_landing": max((r["always_on_d6"]["max_bytes_per_landing"] for r in good),
                                             default=None),
                "checkpoint_p95_ms": [r["operations"]["checkpoint_changed"]["p95_ms"] for r in good],
                "merge_p95_ms": [r["operations"]["merge_base"]["p95_ms"] for r in good],
                "land_p95_ms": [r["operations"]["land_main"]["p95_ms"] for r in good],
                "cdc_dedup_ratio": [r["always_on_d6"].get("cdc_dedup_ratio") for r in good],
            }
        except (KeyError, TypeError) as err:
            measured[str(n)] = {"repeats_read": len(good), "error": f"{type(err).__name__}: {err}"}
    return checks, measured


def d6_branch_checks(n, t, all_runs, repeats):
    key = str(n)

    def landings():
        rs = all_runs(n)
        rows = [(r["always_on_d6"].get("expected_landings"), r["always_on_d6"].get("landings_completed"),
                 r["always_on_d6"].get("merged_files_verified")) for r in rs]
        return all(row == (n, n, n) for row in rows), {"expected_completed_verified": rows}

    def bytes_per_landing():
        worst = max(r["always_on_d6"]["max_bytes_per_landing"] for r in all_runs(n))
        return 0 < worst < t["bytes_per_landing_max_exclusive"], {"max_bytes_per_landing": worst}

    def fastcdc():
        rs = [r["always_on_d6"] for r in all_runs(n)]
        ok = all(a.get("slo_cdc_dedup_passed") is True and a.get("cdc_shifted_files") == n
                 and a.get("cdc_shifted_logical_bytes", 0) > 0 and a.get("cdc_unique_stored_bytes", 0) > 0
                 and a["cdc_dedup_ratio"] >= t["cdc_dedup_ratio_min"]
                 and 0.0 < a["cdc_fixed_block_dedup_ratio"] < t["fixed_block_dedup_ratio_max_exclusive"]
                 and a.get("logical_written_bytes", 0) >= a.get("cdc_shifted_logical_bytes", 0) for a in rs)
        return ok, {"cdc": [a.get("cdc_dedup_ratio") for a in rs],
                    "fixed_block": [a.get("cdc_fixed_block_dedup_ratio") for a in rs]}

    def p95(op, limit):
        def judge():
            values = [r["operations"][op]["p95_ms"] for r in all_runs(n)]
            ok = max(values) <= limit
            if op == "land_main":
                ok = ok and all(r["operations"][op]["n"] == n for r in all_runs(n))
            return ok, {"p95_ms": values}
        return judge

    def stable():
        if repeats < 2:
            raise NotRun("needs --repeats >= 2 to compare p95 across runs")
        spreads = {}
        for op in ("checkpoint_changed", "merge_base"):
            values = [r["operations"][op]["p95_ms"] for r in all_runs(n)]
            spreads[op] = round(max(values) / min(values), 3)
        return all(s <= t["p95_spread_max"] for s in spreads.values()), {"max_over_min": spreads}

    return [
        check(f"d6.{n}.landings_verified", f"{n}/{n} landed and merged deliverables verified", landings),
        check(f"d6.{n}.bytes_per_landing", f"0 < max bytes per landing < {t['bytes_per_landing_max_exclusive']}",
              bytes_per_landing),
        check(f"d6.{n}.fastcdc_effective",
              f"cdc dedup >= {t['cdc_dedup_ratio_min']}x, fixed-block < {t['fixed_block_dedup_ratio_max_exclusive']}x, "
              f"{n}/{n} shifted", fastcdc),
        check(f"d6.{n}.checkpoint_p95", f"checkpoint p95 <= {t['checkpoint_p95_ms_max'][key]} ms every run",
              p95("checkpoint_changed", t["checkpoint_p95_ms_max"][key])),
        check(f"d6.{n}.merge_p95", f"merge p95 <= {t['merge_p95_ms_max'][key]} ms every run",
              p95("merge_base", t["merge_p95_ms_max"][key])),
        check(f"d6.{n}.land_p95", f"land p95 <= {t['land_p95_ms_max'][key]} ms and n == {n} every run",
              p95("land_main", t["land_p95_ms_max"][key])),
        check(f"d6.{n}.p95_stable", f"max/min p95 across runs <= {t['p95_spread_max']} (checkpoint, merge)",
              stable),
    ]


# --- dimension 2: control plane ----------------------------------------------------

def swap_ok(facts):
    props = facts.get("systemd_props") or {}
    if facts.get("swap_max_bytes") == 0 or facts.get("host_swap_total_kb") == 0:
        return True
    return facts.get("swap_max_bytes") is None and props.get("MemorySwapMax") == "0"


def score_control_plane(raw, th, inputs):
    t = th["control_plane"]
    cp = raw.json("cp.json")
    samples = raw.jsonl("samples.jsonl")

    def ev():
        return need(cp, "cp.json")["dimension_b_pg16"]["event_log_xid8"]

    def sh():
        return need(cp, "cp.json")["dimension_b_pg16"]["sharded_bridge_claim"]

    def valid_samples():
        rows = need(samples, "samples.jsonl")
        return [s for s in rows if s.get("ok") is True], [s for s in rows if s.get("ok") is not True]

    def envelope():
        f = need(raw.json("cgroup_start.json"), "cgroup_start.json")
        mode = inputs.get("pg_limit")
        cpu, mem = f.get("cpu_quota_cores"), f.get("memory_max_bytes")
        ok = (mode in t["accepted_envelopes"] and f.get("cgroup_version") in (1, 2)
              and cpu is not None and 0 < cpu <= t["cpu_cores_max"]
              and mem is not None and 0 < mem <= t["memory_max_bytes"] and swap_ok(f))
        return ok, {"pg_limit": mode, "cgroup_version": f.get("cgroup_version"), "cpu_quota_cores": cpu,
                    "memory_max_bytes": mem, "swap_max_bytes": f.get("swap_max_bytes"),
                    "host_swap_total_kb": f.get("host_swap_total_kb"), "errors": f.get("errors")}

    def pg_version():
        pg = need(raw.json("pg.json"), "pg.json")
        return int(pg["server_version_num"]) // 10000 == t["pg_major"], {"server_version": pg["server_version"]}

    def max_conn():
        pg = need(raw.json("pg.json"), "pg.json")
        return int(pg["max_connections"]) == t["max_connections"], {"max_connections": int(pg["max_connections"])}

    def monitor():
        good, bad = valid_samples()
        return len(good) >= t["monitor_samples_min"] and not bad, {"samples": len(good), "probe_errors": len(bad)}

    def peak_conn():
        good, _ = valid_samples()
        peak = max(s["conns"] for s in need(good or None, "valid samples"))
        phases = {}
        for s in good:
            phases[s.get("phase", "")] = max(phases.get(s.get("phase", ""), 0), s["conns"])
        return 0 < peak < t["peak_connections_max_exclusive"], {"peak": peak, "per_phase": phases}

    def deadlocks():
        good, _ = valid_samples()
        need(good or None, "valid samples")
        delta = good[-1]["deadlocks"] - good[0]["deadlocks"]
        e, s = ev(), sh()
        return e["deadlocks"] == 0 and s["deadlocks"] == 0 and delta == 0, {
            "event_log": e["deadlocks"], "shard_claim": s["deadlocks"], "pg_stat_database_delta": delta}

    def delivery():
        e = ev()
        ok = (e["events_written"] == e["events_target"] and e["events_target"] >= t["events_min"]
              and e["missing_reads"] == 0 and e["duplicate_reads"] == 0 and e["out_of_order_reads"] == 0
              and e.get("unexpected_reads", 1) == 0 and e["write_errors"] == 0 and e["read_errors"] == 0)
        return ok, {k: e.get(k) for k in ("events_written", "events_target", "missing_reads", "duplicate_reads",
                                          "out_of_order_reads", "unexpected_reads", "write_errors", "read_errors")}

    def watermark():
        e = ev()
        ok = (e.get("deterministic_commit_id_inversions", 0) >= t["xid8_deterministic_inversions_min"]
              and e.get("commit_id_inversions", 0) >= t["xid8_inversions_min"]
              and e.get("xmin_holdbacks_attempted", 0) >= t["xmin_holdbacks_min"]
              and e.get("xmin_holdbacks_verified") == e.get("xmin_holdbacks_attempted")
              and e.get("xmin_premature_leaks", 1) == 0)
        return ok, {k: e.get(k) for k in ("commit_id_inversions", "deterministic_commit_id_inversions",
                                          "xmin_holdbacks_attempted", "xmin_holdbacks_verified",
                                          "xmin_premature_leaks")}

    def claim_integrity():
        s = sh()
        ok = (s["commands_claimed_unique"] == s["commands_target"] and s["duplicate_claims"] == 0
              and s["unclaimed_commands"] == 0 and s["wrong_shard_claims"] == 0 and s["submit_errors"] == 0
              and s["claim_errors"] == 0 and s["finish_errors"] == 0)
        return ok, {k: s.get(k) for k in ("commands_claimed_unique", "commands_target", "duplicate_claims",
                                          "unclaimed_commands", "wrong_shard_claims")}

    def throughput():
        s = sh()
        shards = sum(1 for v in s["per_shard_counts"].values() if v > 0)
        return s["claims_per_sec"] >= t["claims_per_sec_min"] and shards >= 2, {
            "claims_per_sec": s["claims_per_sec"], "active_shards": shards}

    def no_oom():
        end = need(raw.json("cgroup_end.json"), "cgroup_end.json")
        hits = [line for line in need(raw.text("pg_server.log"), "pg_server.log").splitlines()
                if OOM_LOG.search(line)]
        counter = end.get("oom_kill")
        if counter is None and inputs.get("pg_limit") == "systemd":
            raise ValueError("cgroup OOM counter unreadable under a systemd scope")
        ok = end.get("pid_alive") is True and (counter in (None, 0)) and not hits
        return ok, {"postmaster_alive_at_end": end.get("pid_alive"), "oom_kill": counter,
                    "oom_counter_source": end.get("oom_counter_source"), "pg_log_oom_lines": hits[:3],
                    "memory_peak_bytes": end.get("memory_peak_bytes")}

    def serve_burst():
        if inputs.get("serve_test") != "run":
            raise NotRun("serve burst test skipped (--skip-serve-test)")
        log = need(raw.text("serve.log"), "serve.log")
        rc = [s.get("rc") for s in need(raw.jsonl("steps.jsonl"), "steps.jsonl") if s.get("step") == "serve_burst"]
        line = next((ln for ln in log.splitlines() if "[stress:spawn-serve-1000]" in ln), None)
        stats = {}
        for token in (need(line, "the [stress:spawn-serve-1000] line").split("]", 1)[1]).split():
            if "=" in token:
                key, value = token.split("=", 1)
                stats[key] = value.split("/", 1)[0]
        ran = re.search(r"test result: ok\. 1 passed", log) is not None
        ok = (rc == [0] and ran and int(stats["reqs"]) == t["serve_burst_requests"]
              and int(stats["failures"]) == 0 and int(stats["too_many_clients"]) == 0)
        return ok, {"rc": rc, "one_test_passed": ran, **stats}

    checks = [
        check("cp.envelope", f"{t['accepted_envelopes']}: cgroup cpu <= {t['cpu_cores_max']} core, "
              f"memory <= {t['memory_max_bytes']} B, no swap", envelope),
        check("cp.pg_version", f"PostgreSQL {t['pg_major']}", pg_version),
        check("cp.max_connections", f"max_connections == {t['max_connections']}", max_conn),
        check("cp.monitor", f">= {t['monitor_samples_min']} samples, 0 probe errors", monitor),
        check("cp.peak_connections", f"0 < peak client connections < {t['peak_connections_max_exclusive']}",
              peak_conn),
        check("cp.no_deadlocks", "0 deadlocks (event log, shard claim, pg_stat_database)", deadlocks),
        check("cp.event_delivery", f">= {t['events_min']} events, 0 missed / duplicate / out-of-order reads",
              delivery),
        check("cp.xid8_watermark", f"(commit_xid, id) inversions >= {t['xid8_inversions_min']} "
              f"(deterministic >= {t['xid8_deterministic_inversions_min']}), xmin holdbacks >= "
              f"{t['xmin_holdbacks_min']} all verified, 0 leaks", watermark),
        check("cp.shard_claim_integrity", "all claimed once, 0 duplicate / unclaimed / wrong-shard", claim_integrity),
        check("cp.shard_claim_throughput", f">= {t['claims_per_sec_min']} claims/s over >= 2 shards", throughput),
        check("cp.no_oom", "postmaster alive, cgroup oom_kill == 0, no OOM line in the server log", no_oom),
        check("cp.serve_burst_1000", f"{t['serve_burst_requests']} concurrent HTTP requests: 0 failures, "
              "0 'too many clients'", serve_burst),
        steps_check(raw),
    ]
    measured = {}
    if cp:
        e = cp.get("dimension_b_pg16", {}).get("event_log_xid8", {})
        s = cp.get("dimension_b_pg16", {}).get("sharded_bridge_claim", {})
        measured = {"events_per_sec": e.get("events_per_sec"), "append_latency": e.get("append_latency"),
                    "read_global_latency": e.get("read_global_latency"), "claims_per_sec": s.get("claims_per_sec"),
                    "claim_latency": s.get("claim_latency"), "per_shard_counts": s.get("per_shard_counts")}
    if samples:
        good = [x for x in samples if x.get("ok") is True]
        measured["peak_rss_mib"] = round(max((x.get("rss_kb", 0) for x in good), default=0) / 1024, 2)
        measured["peak_cgroup_memory_mib"] = round(
            max((x.get("cg_mem_bytes") or 0 for x in good), default=0) / 1048576, 2)
    return checks, measured


# --- dimension 4: provenance ---------------------------------------------------------

def score_provenance(raw, th, inputs):
    t = th["provenance"]
    cp = raw.json("cp.json")

    def attr():
        return need(cp, "cp.json")["dimension_c_attribution"]

    def field(name):
        return lambda: (attr()["field_gaps"][name] == 0, {"gaps": attr()["field_gaps"][name],
                                                          "source": attr().get("field_sources", {}).get(name)})

    def completeness():
        a = attr()
        ok = (a["tasks_total"] > 0 and a["tasks_fully_attributed"] == a["tasks_total"]
              and a["attribution_gaps"] == 0 and a["completeness_pct"] >= t["completeness_pct_min"])
        return ok, {k: a[k] for k in ("tasks_total", "tasks_fully_attributed", "attribution_gaps", "completeness_pct")}

    def tokens_cost():
        a = attr()
        return a["total_tokens"] > 0 and a["total_cost_usd"] > 0 and a["unpriced_tokens"] == 0, {
            k: a[k] for k in ("total_tokens", "total_cost_usd", "unpriced_tokens")}

    def falsification():
        a = attr()
        total, caught = a.get("negative_cases_total", 0), a.get("negative_cases_caught", -1)
        return total >= t["negative_cases_min"] and caught == total, {"total": total, "caught": caught}

    def commit_v2():
        raise NotRun("the bench lands through the task.landed control record (scorecard_facts), not through a "
                     "D6 CommitV2 into prov_changes; needs a bench change (follow-up)")

    checks = [
        check("prov.bridge_driven", "tasks run through Bridge::work()/poll(), no record_change self-copy",
              lambda: (attr().get("bridge_driven") is True, {"bridge_driven": attr().get("bridge_driven")})),
        check("prov.completeness", f"{t['completeness_pct_min']}% of tasks fully attributed, 0 gaps", completeness),
    ]
    checks += [check(f"prov.field.{name}", "0 tasks missing it", field(name)) for name in t["fields"]]
    checks += [
        check("prov.real_duration", "total work duration > 0 ms from Bridge execution times",
              lambda: (attr()["total_work_duration_ms"] > 0, {"total_work_duration_ms": attr()["total_work_duration_ms"]})),
        check("prov.tokens_and_cost", "tokens > 0, USD > 0, 0 unpriced tokens", tokens_cost),
        check("prov.falsification", f">= {t['negative_cases_min']} mutated observations, all caught", falsification),
        check("prov.commit_v2_chain", "every landing reaches prov_* through a D6 CommitV2", commit_v2),
        steps_check(raw),
    ]
    return checks, {"attribution": {k: v for k, v in (attr_or_empty(cp)).items() if k != "field_sources"}}


def attr_or_empty(cp):
    return (cp or {}).get("dimension_c_attribution") or {}


# --- dimension 3: cross-node -----------------------------------------------------------

def score_cross_node(raw, th, inputs):
    blocked = ", ".join(th["cross_node"]["blocked_on"])

    def r2():
        r = need(raw.json("r2.json"), "r2.json")
        if r.get("requested") is not True:
            raise NotRun("no operator R2 credentials given (--r2-env-file)")
        match = VERIFY_LINE.search(need(raw.text("verify.log"), "verify.log"))
        record_events = int(match.group(1)) if match else None
        ok = (r.get("dump_rc") == 0 and r.get("verify_rc") == 0 and match is not None
              and str(r.get("prefix", "")).startswith("locktest/")
              and record_events >= int(r["seeded_events"]) > 0)
        return ok, {"prefix": r.get("prefix"), "dump_rc": r.get("dump_rc"), "verify_rc": r.get("verify_rc"),
                    "seeded_events": r.get("seeded_events"), "record_events": record_events,
                    "record_max_id": int(match.group(2)) if match else None}

    def blocked_check():
        raise NotRun(f"blocked on {blocked}")

    checks = [
        check("xn.graceful_upgrade_in_flight", "in-flight tasks survive a graceful upgrade, 0 interruptions",
              blocked_check),
        check("xn.watchdog", "the upgrade watchdog detects a bad node and rolls it back", blocked_check),
        check("xn.r2_roundtrip", "encrypted dump to R2 (locktest/ prefix), restored by spawn backup verify, "
              "100% of its record", r2),
        steps_check(raw),
    ]
    return checks, {}


SCORERS = {"d6": score_d6, "control_plane": score_control_plane,
           "provenance": score_provenance, "cross_node": score_cross_node}


# --- documents -------------------------------------------------------------------------

def run_cmd(*argv):
    try:
        out = subprocess.run(argv, capture_output=True, text=True, timeout=30, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return (out.stdout or out.stderr).strip() or None


def sha256_file(path):
    digest = hashlib.sha256()
    try:
        with open(path, "rb") as handle:
            for block in iter(lambda: handle.read(1 << 20), b""):
                digest.update(block)
    except OSError:
        return None
    return digest.hexdigest()


def fingerprint(pg_bin, binaries):
    repo = str(HERE.parent.parent)
    mem_kb = None
    try:
        for line in pathlib.Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal:"):
                mem_kb = int(line.split()[1])
    except OSError:
        pass
    cg = pathlib.Path("/sys/fs/cgroup")
    postgres = os.path.join(pg_bin, "postgres") if pg_bin else shutil.which("postgres")
    return {
        "git": {
            "sha": run_cmd("git", "-C", repo, "rev-parse", "HEAD"),
            "branch": run_cmd("git", "-C", repo, "rev-parse", "--abbrev-ref", "HEAD"),
            "dirty": bool(run_cmd("git", "-C", repo, "status", "--porcelain", "--untracked-files=no")),
        },
        "host": {
            "hostname": socket.gethostname(),
            "os": platform.system(),
            "kernel": platform.release(),
            "arch": platform.machine(),
            "cpu_count": os.cpu_count(),
            "mem_total_kb": mem_kb,
            "cgroup_version": 2 if (cg / "cgroup.controllers").exists() else (1 if (cg / "memory").exists() else None),
        },
        "tools": {
            "python": platform.python_version(),
            "postgres": run_cmd(postgres, "--version") if postgres else None,
            "cargo": run_cmd("cargo", "--version"),
            "rustc": run_cmd("rustc", "--version"),
        },
        "binaries": {name: {"path": path, "sha256": sha256_file(path)} for name, path in binaries.items()},
    }


def load_thresholds(path):
    data = pathlib.Path(path).read_bytes()
    return json.loads(data), hashlib.sha256(data).hexdigest()


def score_dimension(name, raw_dir, inputs, thresholds, thresholds_sha, env):
    checks, measured = SCORERS[name](Raw(raw_dir), thresholds, inputs)
    counts = {s: sum(1 for c in checks if c["status"] == s) for s in ("pass", "fail", "not_run")}
    return {
        "schema_version": SCHEMA_VERSION,
        "dimension": name,
        "title": TITLES[name],
        "verdict": verdict(checks),
        "blocked_on": thresholds["cross_node"]["blocked_on"] if name == "cross_node" else [],
        "generated_at_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "thresholds_version": thresholds["thresholds_version"],
        "thresholds_sha256": thresholds_sha,
        "provisional_thresholds": {k: v for k, v in thresholds.get("provisional", {}).items()
                                   if k.startswith(name + ".")},
        "git": env.get("git"),
        "environment": env,
        "inputs": inputs,
        "counts": counts,
        "checks": checks,
        "measured": measured,
        "raw_dir": str(raw_dir),
    }


def fmt(value):
    text = json.dumps(value, sort_keys=True, separators=(",", ":")) if not isinstance(value, str) else value
    return text.replace("|", "\\|")


def summarize(out_dir):
    out_dir = pathlib.Path(out_dir)
    docs = {}
    for name in ORDER:
        try:
            docs[name] = json.loads((out_dir / f"{name}.json").read_text())
        except (OSError, ValueError):
            docs[name] = None
    verdicts = [d["verdict"] if d else "INCOMPLETE" for d in docs.values()]
    overall = "NO-GO" if "NO-GO" in verdicts else ("INCOMPLETE" if "INCOMPLETE" in verdicts else "GO")
    summary = {
        "schema_version": SCHEMA_VERSION,
        "verdict": overall,
        "generated_at_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "dimensions": {name: (None if d is None else {
            "verdict": d["verdict"], "counts": d["counts"], "blocked_on": d["blocked_on"],
            "git_sha": (d.get("git") or {}).get("sha"), "thresholds_version": d["thresholds_version"],
        }) for name, d in docs.items()},
    }
    lines = [f"# Always-On gates: **{overall}**", "",
             "| Dimension | Verdict | pass / fail / not run | Commit | Blocked on |", "| --- | --- | --- | --- | --- |"]
    for name in ORDER:
        d = docs[name]
        if d is None:
            lines.append(f"| {TITLES[name]} | not run | – | – | – |")
            continue
        c = d["counts"]
        sha = ((d.get("git") or {}).get("sha") or "?")[:12]
        lines.append(f"| {d['title']} | **{d['verdict']}** | {c['pass']} / {c['fail']} / {c['not_run']} "
                     f"| `{sha}` | {', '.join(d['blocked_on']) or '–'} |")
    for name in ORDER:
        d = docs[name]
        if d is None:
            continue
        lines += ["", f"## {d['title']} ({d['verdict']})", "", "| Status | Check | Threshold | Measured / reason |",
                  "| --- | --- | --- | --- |"]
        for c in d["checks"]:
            detail = c.get("reason") if c["status"] != "pass" and c.get("reason") else fmt(c.get("measured"))
            lines.append(f"| {c['status']} | `{c['id']}` | {fmt(c['threshold'])} | {detail} |")
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
    (out_dir / "summary.md").write_text("\n".join(lines) + "\n")
    return overall


def pairs(values):
    out = {}
    for item in values or []:
        key, sep, value = item.partition("=")
        if not sep or not key:
            raise SystemExit(f"score.py: expected KEY=VALUE, got {item!r}")
        out[key] = value
    return out


def main():
    parser = argparse.ArgumentParser(description="Always-On gates scorer")
    sub = parser.add_subparsers(dest="cmd", required=True)
    dim = sub.add_parser("dim")
    dim.add_argument("name", choices=ORDER)
    dim.add_argument("--raw", required=True)
    dim.add_argument("--out", required=True)
    dim.add_argument("--input", action="append")
    dim.add_argument("--binary", action="append")
    dim.add_argument("--pg-bin", default=None)
    dim.add_argument("--thresholds", default=str(HERE / "thresholds.json"))
    summ = sub.add_parser("summary")
    summ.add_argument("--out-dir", required=True)
    args = parser.parse_args()
    if args.cmd == "summary":
        overall = summarize(args.out_dir)
        print(f"always-on gates: {overall} ({args.out_dir}/summary.md)")
        return EXIT_CODES[overall]
    thresholds, sha = load_thresholds(args.thresholds)
    doc = score_dimension(args.name, args.raw, pairs(args.input), thresholds, sha,
                          fingerprint(args.pg_bin, pairs(args.binary)))
    pathlib.Path(args.out).write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n")
    c = doc["counts"]
    print(f"always-on gates: {args.name} {doc['verdict']} (pass {c['pass']}, fail {c['fail']}, "
          f"not run {c['not_run']}) -> {args.out}")
    for item in doc["checks"]:
        if item["status"] != "pass":
            print(f"  {item['status']}: {item['id']}: {item.get('reason') or fmt(item.get('measured'))}")
    return EXIT_CODES[doc["verdict"]]


if __name__ == "__main__":
    sys.exit(main())
