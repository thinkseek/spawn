#!/usr/bin/env bash
set -euo pipefail
MODE="patrol"
if [ $# -eq 1 ] && [ "$1" = "--snapshot-only" ]; then MODE="snapshot"
elif [ $# -gt 0 ]; then echo "usage: ops-patrol.sh [--snapshot-only]" >&2; exit 2
fi
python3 - "$MODE" <<'PY'
import datetime, json, os, subprocess, sys, tempfile, time

env, mode = os.environ.get, sys.argv[1]
spawn_bin = env("SPAWN_BIN") or os.path.expanduser("~/.local/share/spawn-rsi/bin/spawn")
ops_agent = env("OPS_AGENT") or env("SPAWN_OPS_AGENT") or "agent_resident_ops"
ops_session = env("OPS_SESSION") or env("SPAWN_OPS_SESSION") or "session_resident_ops"
state_dir = env("STATE_DIR") or env("SPAWN_OPS_STATE_DIR") or os.path.expanduser("~/.local/state/spawn")
cooldown = int(env("ANOMALY_COOLDOWN_SECS") or env("SPAWN_OPS_ANOMALY_COOLDOWN_SECS") or "1200")
periodic = int(env("PERIODIC_INTERVAL_SECS") or env("SPAWN_OPS_PERIODIC_INTERVAL_SECS") or "1800")
# A process that has held a core (90% of a CPU, over a life of half an hour
# or more) is listed as doing so. Whether the host is overloaded is the
# loop's `load_high` alert's to say: that alert, open, is what wakes the
# resident, as any open alert does.
RUNAWAY_PCT, RUNAWAY_SECS = 90, 1800
SQL = (
    "select j.job_id, j.kind, j.state, j.attempts, j.lease_epoch, coalesce(n.name, left(j.node_id, 12), '-'),"
    " coalesce(j.result->>'failure_code', j.result->>'error', '-'),"
    " to_char(to_timestamp(coalesce(j.finished_at_ms, j.leased_at_ms, j.enqueued_at_ms)/1000.0) at time zone 'UTC', 'YYYY-MM-DD HH24:MI:SS')"
    " from spawn_remote_jobs j left join spawn_node_state n on n.node_id = j.node_id"
    " where j.state not in ('completed', 'succeeded', 'cancelled', 'failed', 'fallback_local')"
    " or coalesce(j.finished_at_ms, j.leased_at_ms, j.enqueued_at_ms) > (extract(epoch from now())*1000 - 3600000)::bigint"
    " order by coalesce(j.finished_at_ms, j.leased_at_ms, j.enqueued_at_ms) desc limit 15;"
)

def run(cmd, timeout=15, err_stderr=True):
    try:
        cp = subprocess.run(cmd, check=False, capture_output=True, text=True, timeout=timeout)
        return cp.returncode, cp.stdout.strip(), (cp.stderr.strip() if err_stderr else "")
    except (OSError, subprocess.SubprocessError) as exc:
        return None, "", f"err: {type(exc).__name__}"

def host_load(proc):
    # This host's load against its cores, and the processes that hold a core
    # (at or over RUNAWAY_PCT of a CPU over a life of RUNAWAY_SECS or more):
    # what the ops resident needs to find what overloads the host: on
    # 2026-12-10 eight orphaned test engines each held a core of this host
    # for 23 hours, and a snapshot of services, disk and alerts could not
    # say which they were. `proc` is this host's /proc; a host
    # without one reads no load (and a test gives a made-up one).
    try:
        with open(f"{proc}/loadavg") as fh: load = [float(v) for v in fh.read().split()[:3]]
        with open(f"{proc}/uptime") as fh: uptime = float(fh.read().split()[0])
    except (OSError, ValueError, IndexError):
        return None
    cores = os.cpu_count() or 0
    try: tck = os.sysconf("SC_CLK_TCK")
    except (ValueError, OSError, AttributeError): tck = 100
    mem = {}
    try:
        with open(f"{proc}/meminfo") as fh:
            for line in fh:
                k, _, v = line.partition(":")
                if k in ("MemAvailable", "SwapTotal", "SwapFree"): mem[k] = int(v.split()[0]) / 1048576
    except (OSError, ValueError, IndexError): pass
    suspects = []
    for pid in [p for p in os.listdir(proc) if p.isdigit()]:
        try:
            with open(f"{proc}/{pid}/stat") as fh: fields = fh.read().rpartition(")")[2].split()
            with open(f"{proc}/{pid}/comm") as fh: comm = fh.read().strip()
            alive = uptime - int(fields[19]) / tck
            pct = 100 * (int(fields[11]) + int(fields[12])) / tck / alive
        except (OSError, ValueError, IndexError, ZeroDivisionError):
            continue  # a process that left, or one this user may not read
        if pct < RUNAWAY_PCT or alive < RUNAWAY_SECS: continue
        try: gone = os.readlink(f"{proc}/{pid}/cwd").endswith(" (deleted)")
        except OSError: gone = False
        flags = ",".join(f for f, on in (("orphan", int(fields[1]) == 1), ("cwd-deleted", gone)) if on)
        suspects.append((pct, alive, int(pid), int(fields[1]), flags, comm))
    suspects.sort(reverse=True)
    return {"load": load, "cores": cores, "mem": mem, "suspects": suspects[:8]}

def duration(secs):
    mins = int(secs) // 60
    return f"{mins // 60}h{mins % 60:02d}m" if mins < 24 * 60 else f"{mins // 1440}d{mins % 1440 // 60:02d}h"

def atomic_write(path, text, mode=0o644):
    tmp = None
    try:
        with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=os.path.dirname(path) or ".", delete=False) as fh:
            tmp = fh.name; fh.write(text)
        os.chmod(tmp, mode); os.replace(tmp, path); tmp = None
    finally:
        if tmp and os.path.exists(tmp): os.unlink(tmp)

os.makedirs(state_dir, exist_ok=True)
now_utc = datetime.datetime.now(datetime.timezone.utc)
now_sh = now_utc.astimezone(datetime.timezone(datetime.timedelta(hours=8)))
now_s = int(time.time())
units = ("spawn-loop", "spawn-integrate", "spawn-node", "spawn-model-relay", "spawn-jev-relay", "spawn-hc")
rc, u_out, u_err = run(["systemctl", "--user", "is-active", *units], timeout=10)
units_text = u_out or u_err or f"rc={rc}"
rc, df_out, df_err = run(["df", "-h", "/", "/tmp"], timeout=10)
disk_text = df_out or df_err or f"df rc={rc}"
rc, n_out, n_err = run([spawn_bin, "node", "list"])
node_text = n_out or n_err or (f"spawn node list rc={rc}" if rc != 0 else "(none)")
db_url = (env("SPAWN_DATABASE_URL") or "").strip()
rc, j_out, j_err = run(["psql", db_url, "-At", "-F", "|", "-c", SQL], err_stderr=False) if db_url else (0, "", "")
jobs_text = "(SPAWN_DATABASE_URL unset; remote jobs skipped)" if not db_url else (
    j_out if rc == 0 and j_out else (f"psql {j_err}" if rc is None else f"psql error (exit {rc})" if rc != 0 else "(no active or recent remote jobs)"))
open_keys, alert_lines, self_not_taken, open_alerts = [], [], False, []
rc, al_out, al_err = run([spawn_bin, "alerts", "--once", "--json"])
if rc == 0 and al_out:
    try:
        data = json.loads(al_out)
        for item in (data if isinstance(data, list) else ()):
            if isinstance(item, dict) and item.get("state") == "open":
                kind = str(item.get("kind") or "alert")
                subj = str(item.get("subject") or "")
                key = str(item.get("key") or f"{kind}:{subj}")
                text = " ".join(str(item.get("text") or "").split())
                alert_lines.append(f"[{kind}] {key} | {subj or '-'} | {text}")
                open_alerts.append((kind, subj))
                if kind == "message_not_taken" and subj in (ops_session, ops_agent): self_not_taken = True
                else: open_keys.append(key)
        if not isinstance(data, list): alert_lines.append("alerts json: expected list")
    except (ValueError, TypeError) as exc:
        alert_lines.append(f"alerts json parse err: {type(exc).__name__}")
elif rc != 0:
    alert_lines.append(f"spawn alerts {al_err}" if rc is None else f"spawn alerts rc={rc}" + (f": {al_err}" if al_err else ""))

if db_url:
    usage = "select model, input_tokens::numeric + output_tokens + cache_write_tokens + cache_read_tokens tokens from {} where usd is null and at_ms >= spawn_now_ms() - 86400000"
    union = " union all ".join(usage.format(t) for t in ("spawn_cost_messages", "spawn_cost_session_messages"))
    query = f"select regexp_replace(left(model,128), '[^a-zA-Z0-9._:/-]', '_', 'g'), count(*), sum(tokens) from ({union}) u group by model order by 2 desc"
    rc, gaps, _ = run(["psql", db_url, "-XAt", "-F", "|", "-c", query], err_stderr=False)
    if rc != 0:
        alert_lines.append("unpriced model query failed")
    else:
        for row in gaps.splitlines():
            model, calls, tokens = row.split("|")
            open_keys.append(f"unpriced:{model}")
            alert_lines.append(f"[unpriced] {model} calls={calls} tokens={tokens} (24h) — spawn cost price set {model} --price <input,output,cache_write,cache_read>")

load = host_load(env("PROC_ROOT") or "/proc")
holding = load["suspects"] if load else []
if load is None: load_text = "load not read (no /proc on this host)"
else:
    l1, l5, l15 = load["load"]
    mem = load["mem"]
    load_text = "\n".join([
        f"load1 {l1:.2f}  load5 {l5:.2f}  load15 {l15:.2f}  on {load['cores']} cores",
        f"memory available {mem.get('MemAvailable', 0):.1f} GiB; swap used "
        f"{mem.get('SwapTotal', 0) - mem.get('SwapFree', 0):.1f} of {mem.get('SwapTotal', 0):.1f} GiB",
        f"processes holding a core (at or over {RUNAWAY_PCT}% CPU for at least {duration(RUNAWAY_SECS)}):",
    ] + ([f"{pct:.0f}%  for {duration(alive)}  pid {pid}  parent {ppid}  {flags or '-'}  {comm}"
          for pct, alive, pid, ppid, flags, comm in holding] or ["(no process holds a core)"]))

snap_path = os.path.join(state_dir, "ops-health-snapshot.txt")
atomic_write(snap_path, "\n\n".join([
    f"timestamp_utc: {now_utc.strftime('%Y-%m-%dT%H:%M:%SZ')}\ntimestamp_shanghai: {now_sh.strftime('%Y-%m-%dT%H:%M:%S%z')}",
    f"== host load ==\n{load_text}",
    f"== systemd --user is-active ({' '.join(units)}) ==\n{units_text}",
    f"== disk (df -h / /tmp) ==\n{disk_text}",
    f"== nodes (spawn node list) ==\n{node_text}",
    f"== remote jobs (last 1h or active) ==\n{jobs_text}",
    "== open alerts ==\n" + "\n".join(alert_lines or ["(no open alerts)"]),
]) + "\n")
if mode == "snapshot": sys.exit(0)

# The friction analyst (objective 680, slice C) runs here at most once per
# FRICTION_ANALYST_INTERVAL_SECS (default 3600; 0 disables it), and never
# breaks the patrol's own alerting and recovery: a failure is a warning and
# the timestamp is still stamped, so a broken `gh` is not retried every pass.
interval = int(env("FRICTION_ANALYST_INTERVAL_SECS") or "3600")
friction_repo = (env("FRICTION_ANALYST_REPO") or "thinkseek/spawn").strip()
stamp = os.path.join(state_dir, "friction-analyst.last_epoch")
try:
    with open(stamp, encoding="utf-8") as fh: friction_last = int(fh.read().strip() or 0)
except (OSError, ValueError): friction_last = 0
if interval > 0 and friction_repo and now_s - friction_last >= interval:
    atomic_write(stamp, f"{now_s}\n")
    rc, out, err = run([spawn_bin, "friction", "analyze", "--apply", "--wake-supervisor", "--repo", friction_repo], timeout=180)
    if rc != 0:
        print(("ops-patrol: friction analyst skipped (rc=%s): %s" % (rc, err or out))[:400], file=sys.stderr)

rc, fl_out, _ = run([spawn_bin, "fleet"])
try: rows = json.loads(fl_out) if rc == 0 and fl_out else []
except (ValueError, TypeError): sys.exit(0)

def row_signals(row):
    # `spawn fleet`'s row carries `stuck`, `ambiguity` and `last_event_at_ms`
    # at its top level (the FLEET projection); a nested judgement/activity
    # shape is read too, as this patrol's own tests give it.
    judgement = row.get("judgement") if isinstance(row.get("judgement"), dict) else {}
    activity = row.get("activity") if isinstance(row.get("activity"), dict) else {}
    stuck = judgement.get("stuck", row.get("stuck"))
    stuck = float(stuck) if isinstance(stuck, (int, float)) else 0.0
    ambiguity = judgement.get("ambiguity", row.get("ambiguity"))
    last_ms = activity.get("last_event_at_ms", row.get("last_event_at_ms"))
    return stuck, ambiguity, last_ms if isinstance(last_ms, (int, float)) else None

rows = rows if isinstance(rows, list) else []

# The supervisor holds the fleet's judgement and its escalations, and a turn
# that stopped idle ends nothing it was told to escalate: the 2026-12-12
# patrol found session_supervisor WAITING (turn_stopped_idle, no progress for
# 4502 s) with two unhandled escalations while only WORKING residents were
# woken. Nudge it, at most once per SUPERVISOR_NUDGE_SECS, when its own
# `agent_stuck` alert is open; best-effort, never failing the patrol.
supervisor_session = env("SUPERVISOR_SESSION") or "session_supervisor"
supervisor_agent = env("SUPERVISOR_AGENT") or "agent_supervisor"
SUPERVISOR_NUDGE_SECS, SUPERVISOR_STALE_MS = 900, 900_000
supervisor = next((r for r in rows if isinstance(r, dict) and r.get("session_id") == supervisor_session), None)
if supervisor and supervisor.get("live") and supervisor.get("state") == "WAITING":
    sup_stuck, sup_ambiguity, sup_last_ms = row_signals(supervisor)
    sup_idle_ms = now_s * 1000 - sup_last_ms if sup_last_ms is not None else None
    sup_wedged = sup_stuck >= 0.70 or (sup_ambiguity == "turn_stopped_idle"
                                       and sup_idle_ms is not None and sup_idle_ms >= SUPERVISOR_STALE_MS)
    sup_stuck_alert = any(kind == "agent_stuck" and subj == supervisor_session
                          for kind, subj in open_alerts)
    if sup_wedged and sup_stuck_alert:
        nudge_path = os.path.join(state_dir, "supervisor-nudge.state.json")
        try:
            with open(nudge_path, encoding="utf-8") as fh: last_nudge = int((json.load(fh) or {}).get("last_nudge") or 0)
        except (OSError, ValueError, TypeError, AttributeError): last_nudge = 0
        if now_s - last_nudge >= SUPERVISOR_NUDGE_SECS:
            waited = f" for {int(sup_idle_ms // 60_000)} min" if sup_idle_ms is not None else ""
            wake = (f"[ops-patrol] {supervisor_session} is WAITING with its turn stopped idle{waited}"
                    f" and has open work ({len(open_keys)} open alert(s))."
                    " Resume it: handle the unhandled escalations and the missions they name.")
            rc, _, sup_err = run([spawn_bin, "submit", "--agent", supervisor_agent, "--session", supervisor_session,
                                  "--principal", "spawn-ops-patrol",
                                  "--key", f"ops-patrol-supervisor-nudge-{now_s}",
                                  "--action", json.dumps({"type": "input", "text": wake})])
            if rc == 0:
                atomic_write(nudge_path, json.dumps({"last_nudge": now_s}, indent=2, sort_keys=True) + "\n")
                print(f"ops-patrol: {supervisor_session} was idle-waiting with its agent_stuck open: nudged it",
                      file=sys.stderr)
            else:
                print(f"ops-patrol: nudging {supervisor_session} failed (rc={rc}): {sup_err}", file=sys.stderr)

ops_row = next((r for r in rows if isinstance(r, dict) and r.get("session_id") == ops_session), None)
if not ops_row or not ops_row.get("live"): sys.exit(0)

# A WORKING resident whose turn is wedged -- JEV says it is stuck, or the
# engine is quiet while it is live -- and that has written nothing for
# STALE_MS is not at work: skipping it left this timer waking nobody and
# the resident wedged for good (the 2026-12-12 patrol: WORKING since a turn
# whose engine had gone quiet, no event for hours). Esc is the Bridge's own
# interrupt, sent at once in any pane state; the wake below then reaches
# the resident as the turn ends.
STALE_MS = 1_800_000
stuck, ambiguity, last_event_at_ms = row_signals(ops_row)
if ops_row.get("state") == "WORKING":
    stale = last_event_at_ms is not None and now_s * 1000 - last_event_at_ms >= STALE_MS
    wedged = stuck >= 0.75 or ambiguity == "quiet_live"
    if not (stale and wedged): sys.exit(0)
    idle_min = int((now_s * 1000 - last_event_at_ms) // 60_000)
    print(f"ops-patrol: {ops_session} is WORKING with no event for {idle_min} min "
          f"(stuck {stuck:.2f}, ambiguity {ambiguity or '-'}): "
          f"interrupting the wedged turn", file=sys.stderr)
    rc, _, key_err = run([spawn_bin, "submit", "--agent", ops_agent, "--session", ops_session,
                          "--principal", "spawn-ops-patrol", "--key", f"ops-patrol-escape-{now_s}",
                          "--action", json.dumps({"type": "key", "key": "escape"})])
    if rc != 0:
        print(f"ops-patrol: interrupting {ops_session} failed (rc={rc}): {key_err}", file=sys.stderr)
        sys.exit(1)

keys = sorted(set(open_keys))
fp, state_path = json.dumps(keys), os.path.join(state_dir, "ops-patrol.state.json")
last_wake, last_fp = 0, ""
if os.path.isfile(state_path):
    try:
        with open(state_path, encoding="utf-8") as fh: prev = json.load(fh)
        if isinstance(prev, dict):
            last_wake = int(prev.get("last_wake") or prev.get("last_wake_epoch") or 0)
            last_fp = str(prev.get("last_fp") or prev.get("last_fingerprint") or "")
    except (OSError, ValueError, TypeError): last_wake, last_fp = 0, ""
if self_not_taken and now_s - last_wake < periodic: sys.exit(0)
if keys and (fp != last_fp or now_s - last_wake >= cooldown): reason = "anomaly"
elif now_s - last_wake >= periodic: reason = "periodic"
else: sys.exit(0)
preview = ", ".join(keys[:3]) + (f" (+{len(keys) - 3} more)" if len(keys) > 3 else "") if keys else "none"
wake_text = f"[ops-patrol] trigger={reason} open_alerts={len(keys)} ({preview})."
if any(key.startswith("load_high:") for key in keys):
    wake_text += (" The host is overloaded: stop what is runaway (its work is over: its parent is gone,"
                  " its directory deleted, its task cancelled); a build or a task still at work is not."
                  " An engine started in the sandbox cannot see the host's processes: it reports"
                  " the snapshot's host load section to the owner instead.")
wake_text += f" Snapshot: {snap_path}"

rc, _, sub_err = run([spawn_bin, "submit", "--agent", ops_agent, "--session", ops_session, "--principal", "spawn-ops-patrol", "--key", f"ops-patrol-{now_s}", "--action", json.dumps({"type": "input", "text": wake_text})])
if rc != 0: print(f"ops-patrol: submit failed (rc={rc}): {sub_err}", file=sys.stderr); sys.exit(1)
atomic_write(state_path, json.dumps({"last_wake": now_s, "last_fp": fp, "last_reason": reason}, indent=2, sort_keys=True) + "\n")
PY
