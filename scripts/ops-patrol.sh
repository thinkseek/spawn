#!/usr/bin/env bash
set -euo pipefail
MODE="patrol"
if [ $# -eq 1 ] && [ "$1" = "--snapshot-only" ]; then MODE="snapshot"
elif [ $# -gt 0 ]; then echo "usage: ops-patrol.sh [--snapshot-only]" >&2; exit 2
fi
python3 - "$MODE" <<'PY'
import datetime, json, os, re, subprocess, sys, tempfile, time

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
now_override = env("OPS_PATROL_NOW_EPOCH") or env("SPAWN_OPS_NOW_EPOCH")
now_s = int(now_override) if now_override else int(time.time())
now_utc = datetime.datetime.fromtimestamp(now_s, datetime.timezone.utc)
now_sh = now_utc.astimezone(datetime.timezone(datetime.timedelta(hours=8)))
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
open_keys, alert_lines, self_not_taken, open_alerts, self_not_taken_keys = [], [], False, [], []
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
                if kind == "message_not_taken" and subj in (ops_session, ops_agent):
                    self_not_taken = True; self_not_taken_keys.append(key)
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

# The wake ledger (#741): a submit that returned 0 is an enqueued message,
# not a consumed one. `last_wake` moves only once the resident's own
# transcript records `message.taken` for the command `spawn submit` named;
# until then the wake is pending, the same alert is not dispatched again,
# and past `WAKE_TAKE_DEADLINE_SECS` one takeover goes to the supervisor
# (bounded to MAX_TAKEOVER_ATTEMPTS, nothing sent when no supervisor is
# live: the snapshot says why). A pending wake is reported in the snapshot's
# `ops wake` section whatever the resident is doing, so a stalled wake is
# visible even when nothing is consumed.
state_path = os.path.join(state_dir, "ops-patrol.state.json")
snap_path = os.path.join(state_dir, "ops-health-snapshot.txt")
keys = sorted(set(open_keys))
fp = json.dumps(keys)
take_deadline = int(env("WAKE_TAKE_DEADLINE_SECS") or "900")
max_takeovers = int(env("MAX_TAKEOVER_ATTEMPTS") or "3")
takeover_retry_after = int(env("TAKEOVER_RETRY_AFTER_SECS") or env("SPAWN_OPS_TAKEOVER_RETRY_AFTER_SECS") or "300")
sup_agent = env("SUPERVISOR_AGENT") or "agent_supervisor"
sup_session = env("SUPERVISOR_SESSION") or "session_supervisor"
state = {}
if os.path.isfile(state_path):
    try:
        with open(state_path, encoding="utf-8") as fh: prev = json.load(fh)
        if isinstance(prev, dict): state = prev
    except (OSError, ValueError, TypeError): state = {}
last_wake = int(state.get("last_wake") or state.get("last_wake_epoch") or 0)
last_fp = str(state.get("last_fp") or state.get("last_fingerprint") or "")
wake = state.get("wake") if isinstance(state.get("wake"), dict) else None
if wake is not None and int(wake.get("command") or 0) <= 0: wake = None
last_taken_cmd = int(state.get("last_taken_command") or 0)
if last_taken_cmd > 0:
    self_not_taken_keys = [k for k in self_not_taken_keys if k != f"message_not_taken:{last_taken_cmd}"]
    self_not_taken = bool(self_not_taken_keys)

RETRY_AFTER_RE = re.compile(r"retry[-_\s]?after(?:_s)?\s*[:=\s]\s*(\d+)\s*s?\b", re.IGNORECASE)

def parse_retry_after(text):
    m = RETRY_AFTER_RE.search(text or "")
    return int(m.group(1)) if m else None

def iso(ts):
    return datetime.datetime.fromtimestamp(int(ts), datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

def tail_taken(command):
    """Return (True, taken_at_s) when the resident's transcript recorded
    `message.taken` for `command`, (False, None) when read and absent, or
    (None, None) when unreadable (never read as taken)."""
    rc, out, _ = run([spawn_bin, "tail", "--session", ops_session, "--events", "200"], timeout=20)
    if rc != 0 or not out: return None, None
    try: events = json.loads(out).get("events") or []
    except (ValueError, TypeError, AttributeError): return None, None
    for event in events if isinstance(events, list) else []:
        if not isinstance(event, dict) or event.get("event_name") != "message.taken": continue
        detail = event.get("detail") if isinstance(event.get("detail"), dict) else {}
        try: named = int(detail.get("command_id") or 0)
        except (TypeError, ValueError): named = 0
        if named == command:
            raw_ms = event.get("recorded_at_ms")
            taken_at = int(raw_ms) // 1000 if isinstance(raw_ms, (int, float)) and raw_ms > 0 else now_s
            return True, taken_at
    return False, None

def submit(agent, session, text, key):
    return run([spawn_bin, "submit", "--agent", agent, "--session", session,
                "--principal", "spawn-ops-patrol", "--key", key,
                "--action", json.dumps({"type": "input", "text": text})])

def command_id(out):
    for token in out.split():
        if token.startswith("command="):
            try: return int(token.split("=", 1)[1])
            except ValueError: return 0
    return 0

rc, fl_out, _ = run([spawn_bin, "fleet"])
try: rows = json.loads(fl_out) if rc == 0 and fl_out else []
except (ValueError, TypeError): rows = []
rows = rows if isinstance(rows, list) else []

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

def format_escalation(esc):
    key = esc.get("key") or "unknown"
    attempts = int(esc.get("attempts") or 0)
    if esc.get("at"):
        cmd = f" (command #{esc['command']})" if esc.get("command") else ""
        return f"takeover {key}: recorded at {iso(esc['at'])} -> {esc.get('target') or sup_session}{cmd} (attempt {attempts}/{max_takeovers})"
    blocker = esc.get("blocker") or "unknown"
    if attempts >= max_takeovers:
        return f"takeover {key}: exhausted {attempts}/{max_takeovers} attempts; blocker: {blocker}"
    retry_at = int(esc.get("retry_after_at") or 0)
    if retry_at > now_s:
        return f"takeover {key}: waiting retry-after until {iso(retry_at)} (attempt {attempts}/{max_takeovers}; blocker: {blocker})"
    return None

def escalate(key, why):
    """One takeover per key, bounded to MAX_TAKEOVER_ATTEMPTS and honoring
    retry-after: sent to a live supervisor, else the blocker is persisted
    in state and reported in the snapshot."""
    esc = state.get("escalation") if isinstance(state.get("escalation"), dict) else {}
    if esc.get("key") != key: esc = {"key": key, "attempts": 0}
    if esc.get("at") or int(esc.get("attempts") or 0) >= max_takeovers or int(esc.get("retry_after_at") or 0) > now_s:
        state["escalation"] = esc
        return format_escalation(esc)
    esc["attempts"] = int(esc.get("attempts") or 0) + 1
    esc["last_attempt_at"] = now_s
    state["escalation"] = esc
    if not sup_row:
        blocker = f"no live supervisor session {sup_session}"
        esc["blocker"] = blocker
        if esc["attempts"] < max_takeovers and takeover_retry_after > 0:
            esc["retry_after_at"] = now_s + takeover_retry_after
        else:
            esc.pop("retry_after_at", None)
        return f"takeover {key}: {blocker} (attempt {esc['attempts']}/{max_takeovers})"
    target_session = str(sup_row.get("session_id") or sup_session)
    target_agent = str(sup_row.get("agent_id") or sup_agent)
    text = f"[ops-patrol] takeover: {why} The snapshot is {snap_path}."
    rc, out, err = submit(target_agent, target_session, text, f"ops-patrol-takeover-{now_s}-{esc['attempts']}")
    if rc != 0:
        blocker = f"submit failed (rc={rc}): {(err or out)[:200]}"
        esc["blocker"] = blocker
        wait_s = parse_retry_after(err or out)
        if wait_s is None: wait_s = takeover_retry_after
        if esc["attempts"] < max_takeovers and wait_s > 0:
            esc["retry_after_at"] = now_s + wait_s
        else:
            esc.pop("retry_after_at", None)
        return f"takeover {key}: {blocker} (attempt {esc['attempts']}/{max_takeovers})"
    esc["at"] = now_s; esc["target"] = target_session; esc["reason"] = why
    cmd = command_id(out)
    if cmd > 0: esc["command"] = cmd
    esc.pop("blocker", None); esc.pop("retry_after_at", None)
    state["escalation"] = esc
    return f"takeover {key}: sent to {target_session} after {esc['attempts']} attempt(s)"

ops_row = next((r for r in rows if isinstance(r, dict) and r.get("session_id") == ops_session), None)
sup_row = (next((r for r in rows if isinstance(r, dict) and r.get("session_id") == sup_session and r.get("live")), None)
           or next((r for r in rows if isinstance(r, dict) and r.get("agent_id") == sup_agent and r.get("live")), None))
supervisor = next((r for r in rows if isinstance(r, dict) and r.get("session_id") == sup_session), None)
resident_live = bool(ops_row and ops_row.get("live"))
resident_state = ops_row.get("state") if resident_live else None

# The supervisor holds the fleet's judgement and its escalations, and a turn
# that stopped idle ends nothing it was told to escalate: the 2026-12-12
# patrol found session_supervisor WAITING (turn_stopped_idle, no progress for
# 4502 s) with two unhandled escalations while only WORKING residents were
# woken. Nudge it, at most once per SUPERVISOR_NUDGE_SECS, when its own
# `agent_stuck` alert is open; best-effort, never failing the patrol.
SUPERVISOR_NUDGE_SECS, SUPERVISOR_STALE_MS = 900, 900_000
if mode == "patrol" and supervisor and supervisor.get("live") and supervisor.get("state") == "WAITING":
    sup_stuck, sup_ambiguity, sup_last_ms = row_signals(supervisor)
    sup_idle_ms = now_s * 1000 - sup_last_ms if sup_last_ms is not None else None
    sup_wedged = sup_stuck >= 0.70 or (sup_ambiguity == "turn_stopped_idle"
                                       and sup_idle_ms is not None and sup_idle_ms >= SUPERVISOR_STALE_MS)
    sup_stuck_alert = any(kind == "agent_stuck" and subj == sup_session
                          for kind, subj in open_alerts)
    if sup_wedged and sup_stuck_alert:
        nudge_path = os.path.join(state_dir, "supervisor-nudge.state.json")
        try:
            with open(nudge_path, encoding="utf-8") as fh: last_nudge = int((json.load(fh) or {}).get("last_nudge") or 0)
        except (OSError, ValueError, TypeError, AttributeError): last_nudge = 0
        if now_s - last_nudge >= SUPERVISOR_NUDGE_SECS:
            waited = f" for {int(sup_idle_ms // 60_000)} min" if sup_idle_ms is not None else ""
            nudge_text = (f"[ops-patrol] {sup_session} is WAITING with its turn stopped idle{waited}"
                          f" and has open work ({len(open_keys)} open alert(s))."
                          " Resume it: handle the unhandled escalations and the missions they name.")
            rc, _, sup_err = submit(sup_agent, sup_session, nudge_text, f"ops-patrol-supervisor-nudge-{now_s}")
            if rc == 0:
                atomic_write(nudge_path, json.dumps({"last_nudge": now_s}, indent=2, sort_keys=True) + "\n")
                print(f"ops-patrol: {sup_session} was idle-waiting with its agent_stuck open: nudged it",
                      file=sys.stderr)
            else:
                print(f"ops-patrol: nudging {sup_session} failed (rc={rc}): {sup_err}", file=sys.stderr)

# A WORKING resident whose turn is wedged -- JEV says it is stuck, or the
# engine is quiet while it is live -- and that has written nothing for
# STALE_MS is not at work: skipping it left this timer waking nobody and
# the resident wedged for good (the 2026-12-12 patrol: WORKING since a turn
# whose engine had gone quiet, no event for hours). Esc is the Bridge's own
# interrupt, sent at once in any pane state; the wake below then reaches
# the resident as the turn ends.
STALE_MS = 1_800_000
failed, interrupted = False, False
if mode == "patrol" and resident_state == "WORKING":
    stuck, ambiguity, last_event_at_ms = row_signals(ops_row)
    stale = last_event_at_ms is not None and now_s * 1000 - last_event_at_ms >= STALE_MS
    wedged = stuck >= 0.75 or ambiguity == "quiet_live"
    if stale and wedged:
        idle_min = int((now_s * 1000 - last_event_at_ms) // 60_000)
        print(f"ops-patrol: {ops_session} is WORKING with no event for {idle_min} min "
              f"(stuck {stuck:.2f}, ambiguity {ambiguity or '-'}): "
              f"interrupting the wedged turn", file=sys.stderr)
        rc, _, key_err = run([spawn_bin, "submit", "--agent", ops_agent, "--session", ops_session,
                              "--principal", "spawn-ops-patrol", "--key", f"ops-patrol-escape-{now_s}",
                              "--action", json.dumps({"type": "key", "key": "escape"})])
        if rc != 0:
            print(f"ops-patrol: interrupting {ops_session} failed (rc={rc}): {key_err}", file=sys.stderr)
            failed = True
        interrupted = True
resident_busy = resident_state == "WORKING" and not interrupted

wake_lines, confirmed_this_pass = [], False
if wake:
    command = int(wake.get("command") or 0)
    submitted = int(wake.get("submitted_at") or 0)
    taken_now, taken_at = tail_taken(command) if command > 0 else (None, None)
    if taken_now:
        if mode == "patrol":
            # Consumption confirmed: cooldown counts from consumption, not submit.
            last_wake = max(submitted, min(now_s, int(taken_at or now_s)))
            last_fp = str(wake.get("fp") or "")
            state["last_taken_command"] = command
            state.pop("wake", None)
            state.pop("wake_retry", None)
            if isinstance(state.get("escalation"), dict) and state["escalation"].get("key") == f"wake:{command}":
                state["escalation"]["resolved_at"] = now_s
            wake = None
            confirmed_this_pass = True
        wake_lines.append(f"wake command #{command} submitted {iso(submitted)} "
                          f"({duration(max(0, now_s - submitted))} ago): taken by {ops_session}")
    else:
        age = max(0, now_s - submitted)
        seen = "not confirmed taken (the transcript could not be read)" if taken_now is None else "not taken"
        wake_lines.append(f"wake command #{command} submitted {iso(submitted)} ({duration(age)} ago): {seen}"
                          f"; deadline {iso(submitted + take_deadline)}")
        wake_lines.append(f"  resident: {'working' if resident_busy else 'live, waiting' if resident_live else 'not live'}")
        if mode == "patrol" and age >= take_deadline:
            line = escalate(f"wake:{command}",
                            f"wake command #{command} sent to {ops_session} at {iso(submitted)} was not taken "
                            f"within {duration(take_deadline)}"
                            + (f"; open message_not_taken: {', '.join(self_not_taken_keys)}" if self_not_taken_keys else "")
                            + (f"; resident {ops_session} is not live" if not resident_live else ""))
            if line: wake_lines.append("  " + line)
        elif mode == "snapshot" and isinstance(state.get("escalation"), dict) and state["escalation"].get("key") == f"wake:{command}":
            line = format_escalation(state["escalation"])
            if line: wake_lines.append("  " + line)
elif mode == "patrol" and self_not_taken:
    # No wake of this patrol's is tracked, yet an earlier message to the
    # resident is still untaken: the one record that says nobody consumed it.
    line = escalate("message:" + ",".join(self_not_taken_keys),
                    f"an earlier message to {ops_session} is still not taken "
                    f"({', '.join(self_not_taken_keys)})")
    if line: wake_lines.append(line)

wake_retry = state.get("wake_retry") if isinstance(state.get("wake_retry"), dict) else None
if wake_retry and wake_retry.get("fp") != fp:
    state.pop("wake_retry", None)
    wake_retry = None

wake_reason = None
if mode == "patrol" and wake is None and not self_not_taken:
    if not resident_live:
        wake_lines.append(f"not woken: no live resident session {ops_session}")
    elif resident_busy:
        wake_lines.append(f"not woken: {ops_session} is working")
    elif wake_retry and int(wake_retry.get("retry_after_at") or 0) > now_s:
        wake_lines.append(f"wake retry deferred until {iso(wake_retry['retry_after_at'])} "
                          f"(retry-after; blocker: {wake_retry.get('blocker') or 'submit failed'})")
    elif keys and (fp != last_fp or (not confirmed_this_pass and now_s - last_wake >= cooldown)): wake_reason = "anomaly"
    elif not confirmed_this_pass and now_s - last_wake >= periodic: wake_reason = "periodic"
    if wake_reason:
        preview = ", ".join(keys[:3]) + (f" (+{len(keys) - 3} more)" if len(keys) > 3 else "") if keys else "none"
        wake_text = f"[ops-patrol] trigger={wake_reason} open_alerts={len(keys)} ({preview})."
        if any(key.startswith("load_high:") for key in keys):
            wake_text += (" The host is overloaded: stop what is runaway (its work is over: its parent is gone,"
                          " its directory deleted, its task cancelled); a build or a task still at work is not."
                          " An engine started in the sandbox cannot see the host's processes: it reports"
                          " the snapshot's host load section to the owner instead.")
        wake_text += f" Snapshot: {snap_path}"
        rc, out, sub_err = submit(ops_agent, ops_session, wake_text, f"ops-patrol-{now_s}")
        if rc != 0:
            print(f"ops-patrol: submit failed (rc={rc}): {sub_err}", file=sys.stderr)
            detail = (sub_err or out)[:200]
            wait_s = parse_retry_after(sub_err or out)
            if wait_s is not None and wait_s > 0:
                attempts = int((wake_retry or {}).get("attempts") or 0) + 1
                state["wake_retry"] = {"fp": fp, "attempts": attempts, "retry_after_at": now_s + wait_s,
                                       "blocker": f"submit failed (rc={rc}): {detail}"}
                wake_lines.append(f"wake NOT sent: submit failed (rc={rc}): {detail}; retry-after until {iso(now_s + wait_s)}")
            else:
                state.pop("wake_retry", None)
                wake_lines.append(f"wake NOT sent: submit failed (rc={rc}): {detail}")
            failed = True
        else:
            state.pop("wake_retry", None)
            command = command_id(out)
            if command <= 0:
                print("ops-patrol: submit printed no command id; the wake cannot be tracked", file=sys.stderr)
                wake_lines.append("wake submitted but no command id was read: it cannot be tracked")
                failed = True
            else:
                wake = {"command": command, "fp": fp, "reason": wake_reason,
                        "submitted_at": now_s, "text": wake_text}
                state["wake"] = wake
                wake_lines.append(f"woke {ops_session}: command #{command} at {iso(now_s)} "
                                  f"({wake_reason}, {len(keys)} open alerts); awaiting message.taken")

atomic_write(snap_path, "\n\n".join([
    f"timestamp_utc: {now_utc.strftime('%Y-%m-%dT%H:%M:%SZ')}\ntimestamp_shanghai: {now_sh.strftime('%Y-%m-%dT%H:%M:%S%z')}",
    f"== host load ==\n{load_text}",
    f"== systemd --user is-active ({' '.join(units)}) ==\n{units_text}",
    f"== disk (df -h / /tmp) ==\n{disk_text}",
    f"== nodes (spawn node list) ==\n{node_text}",
    f"== remote jobs (last 1h or active) ==\n{jobs_text}",
    "== open alerts ==\n" + "\n".join(alert_lines or ["(no open alerts)"]),
    "== ops wake ==\n" + "\n".join(wake_lines or ["(no wake in flight)"]),
]) + "\n")
if mode == "snapshot": sys.exit(0)
state["last_wake"] = last_wake
state["last_fp"] = last_fp
if wake is not None: state["wake"] = wake
atomic_write(state_path, json.dumps(state, indent=2, sort_keys=True) + "\n")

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

sys.exit(1 if failed else 0)
PY
