#!/usr/bin/env bash
# Contract suite for scripts/ops-patrol.sh (fake spawn/systemctl/psql + /proc).
# shellcheck disable=SC1091,SC2016
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
patrol="$here/ops-patrol.sh"
# shellcheck source=deploy/test-common.sh
. "$here/../deploy/test-common.sh"

root=$(mktemp -d "${TMPDIR:-/tmp}/test-ops-patrol.XXXXXX")
trap 'rm_tree "$root"' EXIT

wakes() { grep -c '^submit' "$root/log" || :; }
nudges() { grep -c '^submit --agent agent_supervisor --session session_supervisor .*--key ops-patrol-supervisor-nudge-' "$root/log" || :; }
takeovers() { grep -c '^submit .*--key ops-patrol-takeover-' "$root/log" || :; }
res_submits() { grep -c '^submit --agent agent_resident_ops' "$root/log" || :; }
friction_runs() { grep -c '^friction analyze' "$root/log" || :; }
cores=$(python3 -I -c 'import os; print(os.cpu_count())')

bin=$root/bin; mkdir -p "$bin"
mk_exec "$bin/spawn" <<'SH'
#!/usr/bin/env bash
echo "$*" >>"$LOG"
case $* in
  "alerts --once --json") cat "$ALERTS" ;;
  "node list") ;;
  fleet) [ -n "${FLEET:-}" ] && cat "$FLEET" || echo '[{"session_id":"session_resident_ops","live":true,"state":"WAITING"}]' ;;
  tail*) cat "${TAIL:-$NO_TAIL}" ;;
  friction\ analyze*) [ -n "${FAIL_FRICTION:-}" ] && { echo "gh: not authenticated" >&2; exit 1; } || true ;;
  submit*)
    if [ -n "${FAIL_TAKEOVER:-}" ] && [[ "$*" == *"ops-patrol-takeover-"* ]]; then echo "${FAIL_TAKEOVER_MSG:-takeover failed}" >&2; exit 1; fi
    if [ -n "${FAIL_SUBMIT:-}" ] && [[ "$*" != *"ops-patrol-takeover-"* ]]; then echo "${FAIL_SUBMIT_MSG:-submit failed}" >&2; exit 1; fi
    echo "command=$((1000 + $(grep -c '^submit' "$LOG")))" ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
SH
for t in systemctl df psql; do mk_exec "$bin/$t" <<<$'#!/usr/bin/env bash\nexit 0'; done
echo '[]' >"$root/no-alerts.json"
echo '{"events":[]}' >"$root/no-tail.json"
echo '[{"session_id":"session_resident_ops","agent_id":"agent_resident_ops","live":true,"state":"WAITING"},{"session_id":"session_supervisor","agent_id":"agent_supervisor","live":true,"state":"WAITING"}]' >"$root/with-sup.json"
echo '[]' >"$root/no-fleet.json"

fake_proc() {
  python3 -I - "$@" <<'PY'
import os, sys
root, share, procs = sys.argv[1], float(sys.argv[2]), sys.argv[3:]
cores, tck, up = os.cpu_count(), os.sysconf("SC_CLK_TCK"), 100000.0
os.makedirs(root, exist_ok=True); load = f"{share * cores:.2f}"
open(f"{root}/loadavg", "w").write(f"{load} {load} {load} 1/100 123\n")
open(f"{root}/uptime", "w").write(f"{up} 400000\n")
open(f"{root}/meminfo", "w").write("MemTotal: 16000000 kB\nMemAvailable: 12000000 kB\nSwapTotal: 18000000 kB\nSwapFree: 16000000 kB\n")
for i, spec in enumerate(procs):
    pid, ppid, alive, pct, comm = spec.split(":")
    cpu = float(pct) / 100 * int(alive) * tck; r = ["0"] * 48
    r[9], r[10], r[17] = str(int(cpu / 2)), str(int(cpu - int(cpu / 2))), str(int((up - int(alive)) * tck))
    d = f"{root}/{pid}"; os.makedirs(d)
    open(f"{d}/stat", "w").write(f"{pid} ({comm}) S {ppid} " + " ".join(r) + "\n")
    open(f"{d}/comm", "w").write(comm + "\n")
    if i == 0: os.symlink("/gone/work (deleted)", f"{d}/cwd")
PY
}

patrol_run() {
  local st=$1 pr=$2 al=${3:-$root/no-alerts.json}; : >"$root/log"
  [ "$pr" = - ] && { pr=$root/no-proc; mkdir -p "$pr"; }
  env -u SPAWN_DATABASE_URL PATH="$bin:$PATH" LOG="$root/log" SPAWN_BIN="$bin/spawn" \
    STATE_DIR="$st" ALERTS="$al" PROC_ROOT="$pr" NO_TAIL="$root/no-tail.json" \
    TAIL="${TAIL:-$root/no-tail.json}" "${@:4}" bash "$patrol"
}

fleet_json() {
  python3 -I - "$@" <<'PY'
import json, sys, time
kind, path = sys.argv[1], sys.argv[2]; now = int(time.time()) * 1000
if kind == "ops":
    age, w = int(sys.argv[3]), sys.argv[4] == "wedged"
    j = {"stuck": 0.9, "ambiguity": "quiet_live"} if w else {"stuck": 0.1, "ambiguity": "turn_stopped_idle"}
    rows = [{"session_id": "session_resident_ops", "live": True, "state": "WORKING", "judgement": j, "activity": {"last_event_at_ms": now - age}}]
else:
    age, st, ops = int(sys.argv[3]), float(sys.argv[4]), sys.argv[5] == "live"
    rows = [{"session_id": "session_supervisor", "live": True, "state": "WAITING", "stuck": st, "ambiguity": "turn_stopped_idle", "last_event_at_ms": now - age}]
    if ops: rows.append({"session_id": "session_resident_ops", "live": True, "state": "WAITING", "stuck": 0.0, "ambiguity": "turn_stopped_idle", "last_event_at_ms": now - 1000})
json.dump(rows, open(path, "w"))
PY
}

# 1. Unpriced model + overloaded host + unconsumed/consumed wake + quiet/build/no-proc
mk_exec "$bin/psql" <<<$'#!/usr/bin/env bash\n[[ $* == *spawn_cost_messages* ]] && echo "new-model|3|1234" || true'
patrol_run "$root/price" - "$root/no-alerts.json" SPAWN_DATABASE_URL=fake
check "unpriced model wakes ops & lists remediation" bash -c 'grep -q "unpriced:new-model" "$1" && grep -q "calls=3 tokens=1234.*spawn cost price set new-model" "$2"' _ "$root/log" "$root/price/ops-health-snapshot.txt"

echo '[{"state":"open","kind":"load_high","subject":"host","key":"load_high:1700000000000","text":"over 900"}]' >"$root/load-high.json"
fake_proc "$root/proc-over" 1.15 3987169:1:82800:97:bash 3983057:1:84600:96:bash 42:9:400:99:rustc
st=$root/st-over; snap=$st/ops-health-snapshot.txt
patrol_run "$st" "$root/proc-over" "$root/load-high.json"
check "overloaded snapshot shows load, long orphan, mem/swap & hides short rustc" bash -c '
  grep -q "load5 .* on $2 cores" "$1" && grep -q "97%  for 23h00m  pid 3987169  parent 1  orphan,cwd-deleted  bash" "$1" \
  && ! grep -q rustc "$1" && grep -q "memory available 11.4 GiB; swap used 1.9 of 17.2 GiB" "$1"
' _ "$snap" "$cores"
check "load_high wakes resident with runaway prompt" bash -c 'grep -q "^submit --agent agent_resident_ops --session session_resident_ops .*--key ops-patrol-" "$1" && grep -q "The host is overloaded: stop what is runaway " "$1"' _ "$root/log"

patrol_run "$st" "$root/proc-over" "$root/load-high.json"
check "same open alert deduped while unconsumed; last_wake=0" bash -c '[ "$1" = 0 ] && jq -e "(.last_wake // 0) == 0 and .wake.command == 1001" "$2" >/dev/null && grep -q "wake command #1001 .*not taken; deadline " "$3"' _ "$(wakes)" "$st/ops-patrol.state.json" "$snap"

echo '{"events":[{"event_name":"message.taken","detail":{"command_id":1001}}]}' >"$root/tail-taken.json"
TAIL="$root/tail-taken.json" patrol_run "$st" "$root/proc-over" "$root/load-high.json"
check "consumed wake confirmed without re-wake" bash -c '[ "$1" = 0 ] && grep -q "taken by session_resident_ops" "$2"' _ "$(wakes)" "$snap"
patrol_run "$st" "$root/proc-over" "$root/load-high.json" ANOMALY_COOLDOWN_SECS=0
check "open alert re-raises after cooldown" test "$(wakes)" = 1

fake_proc "$root/proc-norm" 0.2 3987169:1:82800:3:bash
fake_proc "$root/proc-build" 1.0 42:9:400:99:rustc
patrol_run "$st" "$root/proc-norm"
check "quiet host no process & no wake" bash -c '[ "$1" = 0 ] && grep -q "(no process holds a core)" "$2"' _ "$(wakes)" "$snap"
patrol_run "$st" "$root/proc-build"
check "unalerted high load wakes nobody" bash -c '[ "$1" = 0 ] && grep -q "load1 .* on $3 cores" "$2"' _ "$(wakes)" "$snap" "$cores"
patrol_run "$root/st-noproc" -
check "host without /proc reports load not read & periodic wake" bash -c '[ "$1" = 1 ] && grep -q "load not read" "$2"' _ "$(wakes)" "$root/st-noproc/ops-health-snapshot.txt"

# 2. Friction analyst cadence & failure resilience
patrol_run "$root/st-fric" "$root/proc-norm"
check "friction analyst runs once with expected args" bash -c '[ "$1" = 1 ] && grep -q "^friction analyze --apply --wake-supervisor --repo thinkseek/spawn$" "$2"' _ "$(friction_runs)" "$root/log"
patrol_run "$root/st-fric" "$root/proc-norm"
check "friction skipped inside interval" test "$(friction_runs)" = 0
python3 -I -c 'import sys,time; open(sys.argv[1],"w").write(str(int(time.time())-7200))' "$root/st-fric/friction-analyst.last_epoch"
patrol_run "$root/st-fric" "$root/proc-norm"
check "friction runs again after interval" test "$(friction_runs)" = 1
patrol_run "$root/st-ffail" "$root/proc-norm" "$root/load-high.json" FAIL_FRICTION=1
check "failing friction never blocks alert wake or snapshot" bash -c 'grep -q "^submit" "$1" && grep -q "load5 .* on $3 cores" "$2"' _ "$root/log" "$root/st-ffail/ops-health-snapshot.txt" "$cores"

# 3. Wedged WORKING resident (Esc) + idle-WAITING supervisor nudge
fleet_json ops "$root/f-wedged.json" 2400000 wedged
fleet_json ops "$root/f-fresh.json" 60000 wedged
fleet_json ops "$root/f-quiet.json" 2400000 quiet
patrol_run "$root/st-w1" "$root/proc-norm" "" FLEET="$root/f-wedged.json"
check "wedged WORKING resident gets Esc + wake" bash -c 'grep -q "\"key\": \"escape\"" "$1" && [ "$(grep -c "^submit" "$1")" -ge 2 ]' _ "$root/log"
patrol_run "$root/st-w2" "$root/proc-norm" "" FLEET="$root/f-fresh.json"
check "fresh WORKING resident not interrupted" bash -c '! grep -q "\"key\": \"escape\"" "$1"' _ "$root/log"
patrol_run "$root/st-w3" "$root/proc-norm" "" FLEET="$root/f-quiet.json"
check "healthy stale-looking resident not interrupted" bash -c '! grep -q "\"key\": \"escape\"" "$1"' _ "$root/log"

cat >"$root/sup-stuck.json" <<'JSON'
[{"state":"open","kind":"agent_stuck","subject":"session_supervisor","key":"agent_stuck:session_supervisor:77","text":"idle"},
 {"state":"open","kind":"command_failed","subject":"session_worker_1","key":"command_failed:88","text":"worker command failed"}]
JSON
cat >"$root/sup-owner-only.json" <<'JSON'
[{"state":"open","kind":"agent_stuck","subject":"session_supervisor","key":"agent_stuck:session_supervisor:77","text":"idle"},
 {"state":"open","kind":"mission_halted","subject":"mission #1","key":"mission_halted:1:900","text":"3 gate aborts in a row"},
 {"state":"open","kind":"unverified_landings","subject":"mission #1","key":"unverified_landings:1","text":"needs owner verify"}]
JSON
fleet_json sup "$root/f-sup.json" 4502000 0.9 no-ops
fleet_json sup "$root/f-sup-fresh.json" 60000 0.1 live
patrol_run "$root/st-s0" "$root/proc-norm" "$root/sup-owner-only.json" FLEET="$root/f-sup.json" 2>"$root/sup-owner-only.err"
check "owner-only alerts + self agent_stuck skips supervisor nudge" bash -c '[ "$1" = 0 ] && grep -q "skipping supervisor nudge" "$2"' _ "$(nudges)" "$root/sup-owner-only.err"
patrol_run "$root/st-s1" "$root/proc-norm" "$root/sup-stuck.json" FLEET="$root/f-sup.json"
check "idle supervisor with agent_stuck + actionable alert nudged without ops" bash -c '[ "$1" = 1 ] && [ "$(grep -c "^submit" "$2")" = 1 ] && grep -q "turn stopped idle for 75 min and has open work .*Resume it" "$2"' _ "$(nudges)" "$root/log"
patrol_run "$root/st-s1" "$root/proc-norm" "$root/sup-stuck.json" FLEET="$root/f-sup.json"
check "supervisor nudge deduped inside 15 min" test "$(nudges)" = 0
patrol_run "$root/st-s2" "$root/proc-norm" "" FLEET="$root/f-sup.json"
check "no agent_stuck -> no supervisor nudge" test "$(nudges)" = 0
patrol_run "$root/st-s3" "$root/proc-norm" "$root/sup-stuck.json" FLEET="$root/f-sup-fresh.json"
check "fresh supervisor not nudged" test "$(nudges)" = 0

# 4. #741 takeover, no-supervisor bound, no-resident, message_not_taken, dead-letter & controlled clock
age_wake() { python3 -I -c 'import json,sys,time; s=json.load(open(sys.argv[1])); s["wake"]["submitted_at"]=int(time.time())-1000; json.dump(s,open(sys.argv[1],"w"))' "$1"; }
patrol_run "$root/st-to" "$root/proc-norm" "$root/load-high.json"; age_wake "$root/st-to/ops-patrol.state.json"
patrol_run "$root/st-to" "$root/proc-norm" "$root/load-high.json" FLEET="$root/with-sup.json"
check "overdue wake escalates once to supervisor" bash -c '[ "$1" = 1 ] && grep -q "takeover: wake command #1001 sent to session_resident_ops .*was not taken within 0h15m" "$2" && grep -q "takeover wake:1001: sent to session_supervisor" "$3"' _ "$(takeovers)" "$root/log" "$root/st-to/ops-health-snapshot.txt"
patrol_run "$root/st-to" "$root/proc-norm" "$root/load-high.json" FLEET="$root/with-sup.json"
check "takeover deduped and no re-wake" test "$(takeovers)" = 0 -a "$(res_submits)" = 0

patrol_run "$root/st-alone" "$root/proc-norm" "$root/load-high.json"; age_wake "$root/st-alone/ops-patrol.state.json"
for _ in 1 2 3 4; do patrol_run "$root/st-alone" "$root/proc-norm" "$root/load-high.json"; done
check "no live supervisor: bounded attempts & snapshot blocker" bash -c 'grep -q "no live supervisor session session_supervisor" "$1" && jq -e ".escalation.attempts <= 3" "$2" >/dev/null' _ "$root/st-alone/ops-health-snapshot.txt" "$root/st-alone/ops-patrol.state.json"

patrol_run "$root/st-nores" "$root/proc-norm" "$root/load-high.json" FLEET="$root/no-fleet.json"
check "no live resident: zero wakes & blocker noted" bash -c '[ "$1" = 0 ] && grep -q "not woken: no live resident session session_resident_ops" "$2"' _ "$(res_submits)" "$root/st-nores/ops-health-snapshot.txt"

echo '[{"state":"open","kind":"message_not_taken","subject":"session_resident_ops","key":"message_not_taken:555","text":"not taken"}]' >"$root/mnt.json"
patrol_run "$root/st-mnt" "$root/proc-norm" "$root/mnt.json" FLEET="$root/with-sup.json"
check "message_not_taken escalates without new wake" bash -c '[ "$1" = 1 ] && [ "$2" = 0 ] && grep -q "still not taken (message_not_taken:555)" "$3"' _ "$(takeovers)" "$(res_submits)" "$root/log"

cat >"$root/revise-dl.json" <<'JSON'
[{"state":"open","kind":"task_revise_stalled","subject":"task #31","key":"task_revise_stalled:31:1700000000000","text":"revise stalled"},
 {"state":"open","kind":"remote_agent_dead_letter","subject":"task #31","key":"remote_agent_dead:exec_31","text":"dead_letter"}]
JSON
st=$root/st-741; snap=$st/ops-health-snapshot.txt
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700000000
check "741: revise+dead_letter wakes once, never runs task restart" bash -c '[ "$1" = 1 ] && ! grep -q "task restart" "$2" && jq -e ".last_wake==0 and .wake.command==1001 and .wake.submitted_at==1700000000" "$3" >/dev/null' _ "$(res_submits)" "$root/log" "$st/ops-patrol.state.json"
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700000300
check "741: before deadline silent" test "$(res_submits)" = 0 -a "$(takeovers)" = 0
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700000900
check "741: at deadline takeover once" test "$(takeovers)" = 1 -a "$(res_submits)" = 0
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700001200
check "741: after takeover auditable record, no dup" bash -c '[ "$1" = 0 ] && [ "$2" = 0 ] && grep -q "takeover wake:1001: recorded at 2023-11-14T22:28:20Z -> session_supervisor" "$3"' _ "$(res_submits)" "$(takeovers)" "$snap"
echo '{"events":[{"event_name":"message.taken","detail":{"command_id":1001},"recorded_at_ms":1700001450000}]}' >"$root/t741.json"
TAIL="$root/t741.json" patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700001500
check "741: recovery confirms consumption & resets cooldown from taken time" bash -c '[ "$1" = 0 ] && [ "$2" = 0 ] && jq -e "(has(\"wake\")|not) and .last_wake==1700001450 and .escalation.resolved_at==1700001500" "$3" >/dev/null' _ "$(res_submits)" "$(takeovers)" "$st/ops-patrol.state.json"

# 5. Retry-After compliance (takeover 3/3 cap + wake submit retry-after + plain submit error)
st=$root/st-ra
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700000000
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700000900 FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429; Retry-After: 300"
check "takeover 1/3 records Retry-After=300" jq -e '.escalation.attempts==1 and .escalation.retry_after_at==1700001200' "$st/ops-patrol.state.json" >/dev/null
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700001100 FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429; Retry-After: 300"
check "inside Retry-After no attempt burned" bash -c '[ "$1" = 0 ] && grep -q "waiting retry-after until 2023-11-14T22:33:20Z" "$2"' _ "$(takeovers)" "$st/ops-health-snapshot.txt"
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700001200 FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429; Retry-After: 600"
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700001800 FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429; Retry-After: 600"
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" FLEET="$root/with-sup.json" OPS_PATROL_NOW_EPOCH=1700003000 FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429; Retry-After: 600"
check "exhausted 3/3 takeover attempts stops retrying" bash -c '[ "$1" = 0 ] && grep -q "exhausted 3/3 attempts; blocker:" "$2"' _ "$(takeovers)" "$st/ops-health-snapshot.txt"

st=$root/st-wra; rc=0
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" OPS_PATROL_NOW_EPOCH=1700000000 FAIL_SUBMIT=1 FAIL_SUBMIT_MSG="429; Retry-After: 180" 2>/dev/null || rc=$?
check "wake submit 429 defers until Retry-After" bash -c '[ "$1" != 0 ] && jq -e ".last_wake==0 and .wake_retry.retry_after_at==1700000180" "$2" >/dev/null' _ "$rc" "$st/ops-patrol.state.json"
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" OPS_PATROL_NOW_EPOCH=1700000100
check "wake submit deferred before Retry-After" bash -c '[ "$1" = 0 ] && grep -q "wake retry deferred until" "$2"' _ "$(res_submits)" "$st/ops-health-snapshot.txt"
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" OPS_PATROL_NOW_EPOCH=1700000180
check "wake submit retries once Retry-After elapses" test "$(res_submits)" = 1

st=$root/st-plain; rc=0
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" OPS_PATROL_NOW_EPOCH=1700000000 FAIL_SUBMIT=1 FAIL_SUBMIT_MSG="gateway down" 2>/dev/null || rc=$?
patrol_run "$st" "$root/proc-norm" "$root/revise-dl.json" OPS_PATROL_NOW_EPOCH=1700000060
check "plain submit error retries next cycle" test "$rc" -ne 0 -a "$(res_submits)" = 1

finish_suite "test-ops-patrol"
