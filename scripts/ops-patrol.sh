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
open_keys, alert_lines, self_not_taken = [], [], False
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
                if kind == "message_not_taken" and subj in (ops_session, ops_agent): self_not_taken = True
                else: open_keys.append(key)
        if not isinstance(data, list): alert_lines.append("alerts json: expected list")
    except (ValueError, TypeError) as exc:
        alert_lines.append(f"alerts json parse err: {type(exc).__name__}")
elif rc != 0:
    alert_lines.append(f"spawn alerts {al_err}" if rc is None else f"spawn alerts rc={rc}" + (f": {al_err}" if al_err else ""))

snap_path = os.path.join(state_dir, "ops-health-snapshot.txt")
atomic_write(snap_path, "\n\n".join([
    f"timestamp_utc: {now_utc.strftime('%Y-%m-%dT%H:%M:%SZ')}\ntimestamp_shanghai: {now_sh.strftime('%Y-%m-%dT%H:%M:%S%z')}",
    f"== systemd --user is-active ({' '.join(units)}) ==\n{units_text}",
    f"== disk (df -h / /tmp) ==\n{disk_text}",
    f"== nodes (spawn node list) ==\n{node_text}",
    f"== remote jobs (last 1h or active) ==\n{jobs_text}",
    "== open alerts ==\n" + "\n".join(alert_lines or ["(no open alerts)"]),
]) + "\n")
if mode == "snapshot": sys.exit(0)

rc, fl_out, _ = run([spawn_bin, "fleet"])
try: rows = json.loads(fl_out) if rc == 0 and fl_out else []
except (ValueError, TypeError): sys.exit(0)
ops_row = next((r for r in rows if isinstance(r, dict) and r.get("session_id") == ops_session), None) if isinstance(rows, list) else None
if not ops_row or not ops_row.get("live") or ops_row.get("state") == "WORKING": sys.exit(0)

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
wake_text = f"[ops-patrol] trigger={reason} open_alerts={len(keys)} ({preview}). Snapshot: {snap_path}"
rc, _, sub_err = run([spawn_bin, "submit", "--agent", ops_agent, "--session", ops_session, "--principal", "spawn-ops-patrol", "--key", f"ops-patrol-{now_s}", "--action", json.dumps({"type": "input", "text": wake_text})])
if rc != 0: print(f"ops-patrol: submit failed (rc={rc}): {sub_err}", file=sys.stderr); sys.exit(1)
atomic_write(state_path, json.dumps({"last_wake": now_s, "last_fp": fp, "last_reason": reason}, indent=2, sort_keys=True) + "\n")
PY
