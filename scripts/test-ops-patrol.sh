#!/usr/bin/env bash
# Tests of scripts/ops-patrol.sh's host load reading: the snapshot names
# the processes that hold a core of this host, and an open `load_high`
# alert (the loop's, the one that says the host is overloaded) wakes the
# ops resident to deal with them, once per change. The patrol runs as it
# does under its timer, against fake spawn and systemctl binaries and a
# made-up /proc (the patrol's PROC_ROOT), in a temporary directory; nothing
# on the host is read or changed.
#
#   bash scripts/test-ops-patrol.sh

set -euo pipefail

patrol=$(cd "$(dirname "$0")" && pwd)/ops-patrol.sh
root=$(mktemp -d "${TMPDIR:-/tmp}/test-ops-patrol.XXXXXX")
trap 'python3 -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$root"' EXIT

pass=0
fail=0
ok() { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -z "${snapshot:-}" ] || sed 's/^/     | /' "$snapshot"; }
# check <what> <command...>: passes when the command succeeds; check_not
# when it fails.
check() { local what=$1; shift; if "$@" >/dev/null 2>&1; then ok "$what"; else bad "$what"; fi; }
check_not() { local what=$1; shift; if "$@" >/dev/null 2>&1; then bad "$what"; else ok "$what"; fi; }
wakes() { grep -c '^submit' "$root/log" || :; }
snapshot_of() { snapshot=$1/ops-health-snapshot.txt; }
cores=$(python3 -c 'import os; print(os.cpu_count())')

# The binaries the patrol calls: each answers with what a quiet host gives,
# and spawn logs every call so a test can count the wakes.
bin=$root/bin
mkdir "$bin"
cat >"$bin/spawn" <<'SH'
#!/usr/bin/env bash
echo "$*" >>"$LOG"
case $* in
  "alerts --once --json") cat "$ALERTS" ;;
  "node list") ;;
  fleet) if [ -n "${FLEET:-}" ]; then cat "$FLEET"; else echo '[{"session_id":"session_resident_ops","live":true,"state":"WAITING"}]'; fi ;;
  tail*) cat "${TAIL:-$NO_TAIL}" ;;
  friction\ analyze*)
    if [ -n "${FAIL_FRICTION:-}" ]; then echo "gh: not authenticated" >&2; exit 1; fi ;;
  # What `spawn submit` prints: the command it queued. The patrol reads it
  # to know which `message.taken` is its wake's (#741).
  submit*)
    if [ -n "${FAIL_TAKEOVER:-}" ] && [[ "$*" == *"ops-patrol-takeover-"* ]]; then
      echo "${FAIL_TAKEOVER_MSG:-takeover submit failed}" >&2; exit 1
    fi
    if [ -n "${FAIL_SUBMIT:-}" ] && [[ "$*" != *"ops-patrol-takeover-"* ]]; then
      echo "${FAIL_SUBMIT_MSG:-submit failed}" >&2; exit 1
    fi
    echo "command=$((1000 + $(grep -c '^submit' "$LOG")))" ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
SH
for tool in systemctl df psql; do printf '#!/usr/bin/env bash\nexit 0\n' >"$bin/$tool"; done
chmod +x "$bin"/*
echo '[]' >"$root/no-alerts.json"
echo '{"events":[]}' >"$root/no-tail.json"

# fake_proc <dir> <load5 as a share of the cores> <pid:parent:seconds alive:cpu %:name>...:
# a /proc with that load and those processes, the first one with a deleted
# working directory.
fake_proc() {
python3 - "$@" <<'PY'
import os, sys
root, share, procs = sys.argv[1], float(sys.argv[2]), sys.argv[3:]
cores, tck, uptime = os.cpu_count(), os.sysconf("SC_CLK_TCK"), 100000.0
os.makedirs(root, exist_ok=True)
load = f"{share * cores:.2f}"
with open(f"{root}/loadavg", "w") as fh: fh.write(f"{load} {load} {load} 1/100 123\n")
with open(f"{root}/uptime", "w") as fh: fh.write(f"{uptime} 400000\n")
with open(f"{root}/meminfo", "w") as fh:
    fh.write("MemTotal: 16000000 kB\nMemAvailable: 12000000 kB\nSwapTotal: 18000000 kB\nSwapFree: 16000000 kB\n")
for n, spec in enumerate(procs):
    pid, ppid, alive, pct, comm = spec.split(":")
    cpu = float(pct) / 100 * int(alive) * tck
    rest = ["0"] * 48  # /proc/<pid>/stat from its 5th field: utime is 9 more on, stime 10, starttime 17
    rest[9], rest[10], rest[17] = str(int(cpu / 2)), str(int(cpu - int(cpu / 2))), str(int((uptime - int(alive)) * tck))
    d = f"{root}/{pid}"
    os.makedirs(d)
    with open(f"{d}/stat", "w") as fh: fh.write(f"{pid} ({comm}) S {ppid} " + " ".join(rest) + "\n")
    with open(f"{d}/comm", "w") as fh: fh.write(comm + "\n")
    if n == 0: os.symlink("/gone/work (deleted)", f"{d}/cwd")
PY
}

# patrol <state dir> <proc dir or -> [<alerts json>] [<env>...]
patrol_run() {
  local state=$1 proc=$2 alerts=${3:-$root/no-alerts.json}
  : >"$root/log"
  if [ "$proc" = - ]; then proc=$root/no-proc; mkdir -p "$proc"; fi
  env -u SPAWN_DATABASE_URL PATH="$bin:$PATH" LOG="$root/log" SPAWN_BIN="$bin/spawn" \
    STATE_DIR="$state" ALERTS="$alerts" PROC_ROOT="$proc" NO_TAIL="$root/no-tail.json" \
    TAIL="${TAIL:-$root/no-tail.json}" "${@:4}" bash "$patrol"
}

cat >"$bin/psql" <<'SH'
#!/usr/bin/env bash
if [[ $* == *spawn_cost_messages* ]]; then echo "new-model|3|1234"; fi
SH
patrol_run "$root/price" - "$root/no-alerts.json" SPAWN_DATABASE_URL=fake
check "an unknown model wakes ops with a stable key" grep -q 'unpriced:new-model' "$root/log"
check "the snapshot lists usage and remediation" grep -q 'calls=3 tokens=1234.*spawn cost price set new-model' "$root/price/ops-health-snapshot.txt"

# The 2026-12-10 host: eight orphaned test engines, each a core for 23
# hours, and the loop's alert on it.
state=$root/state-overloaded
snapshot_of "$state"
echo '[{"state":"open","kind":"load_high","subject":"host","key":"load_high:1700000000000","text":"the 15-minute load is at 1170 per-mille of the host'"'"'s cores, over 900"}]' >"$root/load-high.json"
fake_proc "$root/proc-overloaded" 1.15 3987169:1:82800:97:bash 3983057:1:84600:96:bash 42:9:400:99:rustc
patrol_run "$state" "$root/proc-overloaded" "$root/load-high.json"
check "the snapshot gives the load against the host's cores" \
  grep -q "load5 .* on $cores cores" "$snapshot"
check "the snapshot names a process that has held a core for hours, with its flags" \
  grep -q "97%  for 23h00m  pid 3987169  parent 1  orphan,cwd-deleted  bash" "$snapshot"
check_not "a short-lived full core (a build) is not listed" grep -q rustc "$snapshot"
check "the snapshot gives memory and swap" \
  grep -q "memory available 11.4 GiB; swap used 1.9 of 17.2 GiB" "$snapshot"
check "the alert wakes the ops resident" \
  grep -q '^submit --agent agent_resident_ops --session session_resident_ops .*--key ops-patrol-' "$root/log"
check "the wake names the alert and asks for what is runaway, and only that" \
  grep -q 'The host is overloaded: stop what is runaway .*a build or a task still at work is not. An engine started in the sandbox cannot see the host.s processes: it reports the snapshot.s host load section to the owner instead. Snapshot: ' "$root/log"

patrol_run "$state" "$root/proc-overloaded" "$root/load-high.json"
check "the same open alert wakes the resident once, not at every patrol" test "$(wakes)" = 0

# The wake is enqueued, not consumed: until the resident's transcript shows
# `message.taken` for its command, the same alert is not dispatched again.
check "an unconsumed wake leaves last_wake untouched" \
  python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); assert not s.get("last_wake") and s["wake"]["command"]==1001, s' "$state/ops-patrol.state.json"
check "the snapshot says the wake is not taken, and its deadline" \
  grep -q 'wake command #1001 .*not taken; deadline ' "$snapshot"
# The resident takes it: the next patrol confirms consumption from
# `message.taken` and the alert's cooldown starts from the wake's submit.
echo '{"events":[{"event_name":"message.taken","detail":{"command_id":1001}}]}' >"$root/tail-taken.json"
: >"$root/log"
TAIL="$root/tail-taken.json" patrol_run "$state" "$root/proc-overloaded" "$root/load-high.json"
check "a consumed wake wakes nobody again" test "$(wakes)" = 0
check "a consumed wake confirms the consumption in the snapshot" \
  grep -q 'taken by session_resident_ops' "$snapshot"
: >"$root/log"
patrol_run "$state" "$root/proc-overloaded" "$root/load-high.json" ANOMALY_COOLDOWN_SECS=0
check "an alert that stays open is raised again once the cooldown is over" test "$(wakes)" = 1

# A quiet host, after the resident's last wake (a first patrol on a new state
# is always the periodic one): no alert, no wake.
snapshot_of "$state"
fake_proc "$root/proc-normal" 0.2 3987169:1:82800:3:bash
patrol_run "$state" "$root/proc-normal"
check "a quiet host has no process holding a core" grep -q '(no process holds a core)' "$snapshot"
check "a quiet host with no open alert wakes nobody" test "$(wakes)" = 0

# A high load with no alert is not the patrol's to raise: a build can be
# one, and the alert (the 15-minute load) says when it is not.
snapshot_of "$state"
fake_proc "$root/proc-build" 1.0 42:9:400:99:rustc
patrol_run "$state" "$root/proc-build"
check "a high load the loop has not alerted on wakes nobody" test "$(wakes)" = 0
check "the snapshot still gives the load" grep -q "load1 .* on $cores cores" "$snapshot"

# A host without /proc (the patrol's own tests on another system).
state=$root/state-no-proc
snapshot_of "$state"
patrol_run "$state" -
check "a host without /proc says its load is not read" grep -q 'load not read' "$snapshot"
check "a host without /proc is woken only as any new state is (the periodic wake)" test "$(wakes)" = 1

# The friction analyst (objective 680, slice C): a low-frequency pass that
# runs once per interval and never breaks the patrol's own duties.
friction_runs() { grep -c '^friction analyze' "$root/log" || :; }
state=$root/state-friction
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal"
check "the friction analyst runs on a new state" test "$(friction_runs)" = 1
check "it asks for the labelled repository and wakes the supervisor" \
  grep -q '^friction analyze --apply --wake-supervisor --repo thinkseek/spawn$' "$root/log"
patrol_run "$state" "$root/proc-normal"
check "it does not run again inside its interval" test "$(friction_runs)" = 0
python3 -c 'import sys,time; open(sys.argv[1],"w").write(str(int(time.time())-7200))' \
  "$state/friction-analyst.last_epoch"
patrol_run "$state" "$root/proc-normal"
check "it runs again once the interval has passed" test "$(friction_runs)" = 1

# A friction analyst that fails is a warning: the patrol still writes the
# snapshot and wakes the resident for an open alert.
state=$root/state-friction-fail
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal" "$root/load-high.json" FAIL_FRICTION=1
check "a failing friction analyst does not stop the patrol's alert wake" \
  grep -q '^submit' "$root/log"
check "the snapshot is still written after the analyst's failure" \
  grep -q "load5 .* on $cores cores" "$snapshot"

# A WORKING resident with no event for half an hour whose judgement says it
# is stuck (or `quiet_live`) is wedged, not at work: the patrol interrupts
# the turn (the Bridge's Esc) and then wakes it as usual, instead of
# skipping every pass and leaving it wedged for good.
fleet_row() {
python3 - "$1" "$2" "$3" <<'PY'
import json, sys, time
path, age_ms, wedged = sys.argv[1], int(sys.argv[2]), sys.argv[3]
now = int(time.time()) * 1000
judgement = {"stuck": 0.9, "ambiguity": "quiet_live"} if wedged == "wedged" else {"stuck": 0.1, "ambiguity": "turn_stopped_idle"}
with open(path, "w") as fh:
    json.dump([{"session_id": "session_resident_ops", "live": True, "state": "WORKING",
                "judgement": judgement, "activity": {"last_event_at_ms": now - age_ms}}], fh)
PY
}
state=$root/state-wedged
snapshot_of "$state"
fleet_row "$root/fleet-wedged.json" 2400000 wedged
patrol_run "$state" "$root/proc-normal" "" FLEET="$root/fleet-wedged.json"
check "a wedged WORKING resident whose turn never ends is interrupted (Esc)" \
  grep -q '"key": "escape"' "$root/log"
check "the wedged resident is woken as any periodic patrol wakes it" \
  bash -c '[ "$(grep -c "^submit" "$1")" -ge 2 ]' _ "$root/log"

state=$root/state-working-fresh
snapshot_of "$state"
fleet_row "$root/fleet-fresh.json" 60000 wedged
patrol_run "$state" "$root/proc-normal" "" FLEET="$root/fleet-fresh.json"
check_not "a WORKING resident that wrote a minute ago is at work, not interrupted" \
  grep -q '"key": "escape"' "$root/log"

state=$root/state-working-unwedged
snapshot_of "$state"
fleet_row "$root/fleet-unwedged.json" 2400000 quiet
patrol_run "$state" "$root/proc-normal" "" FLEET="$root/fleet-unwedged.json"
check_not "a stale-looking but healthy judgement is not interrupted" \
  grep -q '"key": "escape"' "$root/log"

# A WAITING supervisor whose turn stopped idle is not waiting for a turn that
# ends: on 2026-12-12 session_supervisor sat that way for 75 min holding two
# unhandled escalations while only WORKING residents were woken. Its own open
# agent_stuck alert nudges it, once per 15 min, even when the ops resident is
# not live -- and never when there is no alert to act on.
supervisor_row() {
python3 - "$1" "$2" "$3" "$4" <<'PY'
import json, sys, time
path, age_ms, stuck, ops = sys.argv[1], int(sys.argv[2]), float(sys.argv[3]), sys.argv[4] == "live"
now = int(time.time()) * 1000
rows = [{"session_id": "session_supervisor", "live": True, "state": "WAITING",
         "stuck": stuck, "ambiguity": "turn_stopped_idle", "last_event_at_ms": now - age_ms}]
if ops:
    rows.append({"session_id": "session_resident_ops", "live": True, "state": "WAITING",
                 "stuck": 0.0, "ambiguity": "turn_stopped_idle", "last_event_at_ms": now - 1000})
with open(path, "w") as fh:
    json.dump(rows, fh)
PY
}
nudges() { grep -c '^submit --agent agent_supervisor --session session_supervisor .*--key ops-patrol-supervisor-nudge-' "$root/log" || :; }
echo '[{"state":"open","kind":"agent_stuck","subject":"session_supervisor","key":"agent_stuck:session_supervisor:77","text":"its turn stopped idle"}]' >"$root/supervisor-stuck.json"

state=$root/state-supervisor
snapshot_of "$state"
supervisor_row "$root/fleet-supervisor.json" 4502000 0.9 no-ops
patrol_run "$state" "$root/proc-normal" "$root/supervisor-stuck.json" FLEET="$root/fleet-supervisor.json"
check "an idle-waiting supervisor with its agent_stuck open is nudged" test "$(nudges)" = 1
check "the nudge is an input naming the escalations to resume" \
  grep -q 'turn stopped idle for 75 min and has open work .*Resume it' "$root/log"
check "the ops resident is not required for the supervisor's nudge" \
  bash -c '[ "$(grep -c "^submit" "$1")" = 1 ]' _ "$root/log"
patrol_run "$state" "$root/proc-normal" "$root/supervisor-stuck.json" FLEET="$root/fleet-supervisor.json"
check "a nudge that already ran is not repeated inside its 15 min" test "$(nudges)" = 0

state=$root/state-supervisor-alertless
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal" "" FLEET="$root/fleet-supervisor.json"
check "without an open agent_stuck alert the idle-waiting supervisor is left alone" test "$(nudges)" = 0

state=$root/state-supervisor-fresh
snapshot_of "$state"
supervisor_row "$root/fleet-supervisor-fresh.json" 60000 0.1 live-ops
patrol_run "$state" "$root/proc-normal" "$root/supervisor-stuck.json" FLEET="$root/fleet-supervisor-fresh.json"
check "a supervisor whose turn just stopped is not nudged" test "$(nudges)" = 0


# #741: a wake that was enqueued but never consumed. The patrol's own state
# carries it (the command `spawn submit` named, its submit time, the open
# alert set); past WAKE_TAKE_DEADLINE_SECS one takeover goes to the
# supervisor, once, and the snapshot says what is blocked and why.
takeovers() { grep -c '^submit .*--key ops-patrol-takeover-' "$root/log" || :; }
resident_submits() { grep -c '^submit --agent agent_resident_ops' "$root/log" || :; }
age_wake() {
  python3 - "$1" <<'PY'
import json, sys, time
path = sys.argv[1]
state = json.load(open(path))
if isinstance(state.get("wake"), dict):
    state["wake"]["submitted_at"] = int(time.time()) - 1000  # 16m40s: past a 900 s deadline
json.dump(state, open(path, "w"), indent=2, sort_keys=True)
PY
}
echo '[{"session_id":"session_resident_ops","agent_id":"agent_resident_ops","live":true,"state":"WAITING"},
      {"session_id":"session_supervisor","agent_id":"agent_supervisor","live":true,"state":"WAITING"}]' \
  >"$root/with-supervisor.json"
echo '[]' >"$root/no-fleet.json"

state=$root/state-takeover
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal" "$root/load-high.json"
check "the wake is enqueued under the submitted alert set" test "$(resident_submits)" = 1
age_wake "$state/ops-patrol.state.json"
: >"$root/log"
patrol_run "$state" "$root/proc-normal" "$root/load-high.json" FLEET="$root/with-supervisor.json"
check "a wake past its consume deadline escalates to the supervisor" test "$(takeovers)" = 1
check "the takeover names the untaken command and the wait" \
  grep -q 'takeover: wake command #1001 sent to session_resident_ops .*was not taken within 0h15m' "$root/log"
check "the snapshot records the takeover" grep -q 'takeover wake:1001: sent to session_supervisor' "$snapshot"
: >"$root/log"
patrol_run "$state" "$root/proc-normal" "$root/load-high.json" FLEET="$root/with-supervisor.json"
check "the takeover is recorded once, not at every patrol" test "$(takeovers)" = 0
check "the same alert is not dispatched again while its wake is unconsumed" test "$(resident_submits)" = 0

# No supervisor live: nothing is sent, the snapshot says which blocker, and
# the attempts are bounded.
state=$root/state-takeover-alone
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal" "$root/load-high.json"
age_wake "$state/ops-patrol.state.json"
: >"$root/log"
patrol_run "$state" "$root/proc-normal" "$root/load-high.json"
check "with no live supervisor no takeover is sent" test "$(resident_submits)" = 0
check "the snapshot names the missing executor" \
  grep -q 'takeover wake:1001: no live supervisor session session_supervisor' "$snapshot"
for _ in 1 2 3; do : >"$root/log"; patrol_run "$state" "$root/proc-normal" "$root/load-high.json"; done
check "the takeover attempts are bounded" \
  python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); assert int(s["escalation"]["attempts"]) <= 3, s["escalation"]' \
  "$state/ops-patrol.state.json"

# No live resident at all: nothing is woken and the snapshot says why.
state=$root/state-no-resident
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal" "$root/load-high.json" FLEET="$root/no-fleet.json"
check "no live resident: nothing is woken" test "$(resident_submits)" = 0
check "no live resident: the snapshot says the blocking reason" \
  grep -q 'not woken: no live resident session session_resident_ops' "$snapshot"

# A message to the resident that no one took is the same blind spot: it is
# named and escalated, never silently suppressed until the periodic tick.
state=$root/state-not-taken
snapshot_of "$state"
echo '[{"state":"open","kind":"message_not_taken","subject":"session_resident_ops",
        "key":"message_not_taken:555","text":"message #555 was not taken within 120 s"}]' >"$root/not-taken.json"
patrol_run "$state" "$root/proc-normal" "$root/not-taken.json" FLEET="$root/with-supervisor.json"
check "an untaken message is escalated, not silently suppressed" test "$(takeovers)" = 1
check "the takeover names the open message_not_taken" \
  grep -q 'still not taken (message_not_taken:555)' "$root/log"
check "an untaken message is not also dispatched as a new wake" test "$(resident_submits)" = 0

# The two inputs the watchdog cares about. A rework task whose last
# execution dead-lettered wakes the resident naming that alert, and the
# patrol never restarts a task itself; a reported task with no gate yet is
# no alert at all, so the WAITING resident is left alone.
state=$root/state-dead-letter
snapshot_of "$state"
echo '[{"state":"open","kind":"remote_agent_dead_letter","subject":"task #31",
        "key":"remote_agent_dead:exec_31","text":"task #31'"'"'s last execution dead-lettered"}]' >"$root/dead-letter.json"
patrol_run "$state" "$root/proc-normal" "$root/dead-letter.json"
check "a dead-lettered rework wakes the resident naming the alert" \
  grep -q 'trigger=anomaly open_alerts=1 (remote_agent_dead:exec_31)' "$root/log"
check "the patrol never restarts a task itself" \
  bash -c '! grep -q "task restart" "$1"' _ "$root/log"
state=$root/state-reported-no-gate
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal" "$root/no-alerts.json"
: >"$root/log"
patrol_run "$state" "$root/proc-normal" "$root/no-alerts.json"
check "a reported task with no gate yet raises no alert and wakes nobody" test "$(resident_submits)" = 0
check "a lone WAITING resident is not read as a failure" grep -q 'resident: live, waiting' "$snapshot"
check_not "a lone WAITING resident triggers no takeover" grep -q 'takeover' "$snapshot"

# #741 controlled-clock tests: revise task whose last execution dead-lettered,
# unconsumed past deadline -> auditable takeover -> recovery past cooldown ->
# consumption confirmed in one patrol cycle with zero duplicate dispatch.
state=$root/state-741-revise-dl
snapshot_of "$state"
cat >"$root/revise-dl.json" <<'JSON'
[
  {"state":"open","kind":"task_revise_stalled","subject":"task #31","key":"task_revise_stalled:31:1700000000000","text":"task #31 has been in `revise` for 2000 s: `spawn task restart --id 31` gives it a fresh execution"},
  {"state":"open","kind":"remote_agent_dead_letter","subject":"task #31","key":"remote_agent_dead:exec_31","text":"task #31's last execution entered dead_letter"}
]
JSON
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000000
check "revise+dead_letter enqueues one wake under controlled clock" test "$(resident_submits)" = 1
check "revise+dead_letter never runs task restart" bash -c '! grep -q "task restart" "$1"' _ "$root/log"
check "revise+dead_letter unconsumed wake leaves last_wake at 0" \
  python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); assert s["last_wake"]==0 and s["wake"]["command"]==1001 and s["wake"]["submitted_at"]==1700000000, s' "$state/ops-patrol.state.json"

patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000300
check "before deadline: no duplicate wake and no premature takeover" \
  bash -c '[ "$1" = 0 ] && [ "$2" = 0 ]' _ "$(resident_submits)" "$(takeovers)"

patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000900
check "at deadline: one takeover sent to supervisor" test "$(takeovers)" = 1
check "at deadline: no duplicate resident wake" test "$(resident_submits)" = 0

patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700001200
check "after takeover: no second takeover and no duplicate wake" \
  bash -c '[ "$1" = 0 ] && [ "$2" = 0 ]' _ "$(resident_submits)" "$(takeovers)"
check "after takeover: auditable takeover record stays in snapshot" \
  grep -q 'takeover wake:1001: recorded at 2023-11-14T22:28:20Z -> session_supervisor' "$snapshot"

echo '{"events":[{"event_name":"message.taken","detail":{"command_id":1001},"recorded_at_ms":1700001450000}]}' >"$root/tail-741-taken.json"
TAIL="$root/tail-741-taken.json" patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700001500
check "recovery past cooldown confirms consumption in one cycle without duplicate dispatch" \
  bash -c '[ "$1" = 0 ] && [ "$2" = 0 ]' _ "$(resident_submits)" "$(takeovers)"
check "recovery snapshot confirms message.taken" grep -q 'wake command #1001 .*taken by session_resident_ops' "$snapshot"
check "cooldown starts from consumption time, not old submit time" \
  python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); assert "wake" not in s and s["last_wake"]==1700001450 and s["escalation"]["resolved_at"]==1700001500, s' "$state/ops-patrol.state.json"

cat >"$root/revise-dl-stale-mnt.json" <<'JSON'
[
  {"state":"open","kind":"task_revise_stalled","subject":"task #31","key":"task_revise_stalled:31:1700000000000","text":"still open"},
  {"state":"open","kind":"remote_agent_dead_letter","subject":"task #31","key":"remote_agent_dead:exec_31","text":"still open"},
  {"state":"open","kind":"message_not_taken","subject":"session_resident_ops","key":"message_not_taken:1001","text":"stale alert for already taken wake"}
]
JSON
patrol_run "$state" "$root/proc-normal" "$root/revise-dl-stale-mnt.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700001560
check "stale message_not_taken for confirmed wake causes neither takeover nor duplicate wake" \
  bash -c '[ "$1" = 0 ] && [ "$2" = 0 ]' _ "$(resident_submits)" "$(takeovers)"

# #741 controlled-clock bounded retries + retry-after compliance (takeover & wake submit).
state=$root/state-741-retry-after
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000000
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000900 \
  FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429 quota exhausted; Retry-After: 300"
check "takeover attempt 1/3 records retry-after and concrete blocker" \
  python3 -c 'import json,sys; e=json.load(open(sys.argv[1]))["escalation"]; assert e["attempts"]==1 and e["retry_after_at"]==1700001200 and "Retry-After: 300" in e["blocker"], e' "$state/ops-patrol.state.json"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700001100 \
  FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429 quota exhausted; Retry-After: 300"
check "before retry-after: takeover does not retry or burn an attempt" \
  bash -c '[ "$1" = 0 ] && python3 -c "import json,sys; assert json.load(open(sys.argv[2]))[\"escalation\"][\"attempts\"]==1" _ "$2"' _ "$(takeovers)" "$state/ops-patrol.state.json"
check "before retry-after: snapshot states waiting retry-after" grep -q 'waiting retry-after until 2023-11-14T22:33:20Z' "$snapshot"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700001200 \
  FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429 quota exhausted; Retry-After: 600"
check "at retry-after: takeover attempt 2/3 runs and updates retry-after" \
  bash -c '[ "$1" = 1 ] && python3 -c "import json,sys; e=json.load(open(sys.argv[2]))[\"escalation\"]; assert e[\"attempts\"]==2 and e[\"retry_after_at\"]==1700001800, e" _ "$2"' _ "$(takeovers)" "$state/ops-patrol.state.json"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700001500 \
  FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429 quota exhausted; Retry-After: 600"
check "inside second retry-after window: no takeover retry" test "$(takeovers)" = 0
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700001800 \
  FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429 quota exhausted; Retry-After: 600"
check "at second retry-after: final attempt 3/3 runs" test "$(takeovers)" = 1
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700003000 \
  FAIL_TAKEOVER=1 FAIL_TAKEOVER_MSG="429 quota exhausted; Retry-After: 600"
check "past max takeover attempts: no 4th attempt and blocker stays in snapshot" \
  bash -c '[ "$1" = 0 ] && grep -q "exhausted 3/3 attempts; blocker:" "$2"' _ "$(takeovers)" "$snapshot"

state=$root/state-741-wake-retry-after
snapshot_of "$state"
rc=0; patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  OPS_PATROL_NOW_EPOCH=1700000000 FAIL_SUBMIT=1 FAIL_SUBMIT_MSG="429 rate limited; Retry-After: 180" 2>/dev/null || rc=$?
check "wake submit failure with Retry-After exits non-zero and leaves last_wake untouched" \
  bash -c '[ "$1" != 0 ] && python3 -c "import json,sys; s=json.load(open(sys.argv[2])); assert s[\"last_wake\"]==0 and \"wake\" not in s and s[\"wake_retry\"][\"retry_after_at\"]==1700000180, s" _ "$2"' _ "$rc" "$state/ops-patrol.state.json"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" OPS_PATROL_NOW_EPOCH=1700000100
check "wake submit honors Retry-After before window elapses" \
  bash -c '[ "$1" = 0 ] && grep -q "wake retry deferred until" "$2"' _ "$(resident_submits)" "$snapshot"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" OPS_PATROL_NOW_EPOCH=1700000180
check "wake submit retries once Retry-After elapses" test "$(resident_submits)" = 1

# #741 input 2: reported task with no gate yet (task_gate_wait_stalled open) —
# tracks wake, takes over if unconsumed, never runs task restart, never treats
# standalone WAITING as failure.
state=$root/state-741-reported-nogate-open
snapshot_of "$state"
echo '[{"state":"open","kind":"task_gate_wait_stalled","subject":"task #42","key":"task_gate_wait_stalled:42:1700000000000","text":"task #42 has been in `reported` for 7900 s: check integrator and live gate state first; only if no gate is actively running, `spawn task restart --id 42` gives it a fresh execution"}]' >"$root/reported-nogate.json"
patrol_run "$state" "$root/proc-normal" "$root/reported-nogate.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000000
check "reported task without gate wakes resident and never runs task restart" \
  bash -c '[ "$1" = 1 ] && ! grep -q "task restart" "$2"' _ "$(resident_submits)" "$root/log"
patrol_run "$state" "$root/proc-normal" "$root/reported-nogate.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000900
check "reported task without gate escalates once past consume deadline, still no task restart" \
  bash -c '[ "$1" = 1 ] && ! grep -q "task restart" "$2"' _ "$(takeovers)" "$root/log"

# #741 control cases: (1) non-zero submit exit preserves next-cycle retry;
# (2) normal consumption before deadline maintains dedup with no takeover.
state=$root/state-741-ctrl-nonzero
snapshot_of "$state"
rc=0; patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  OPS_PATROL_NOW_EPOCH=1700000000 FAIL_SUBMIT=1 FAIL_SUBMIT_MSG="gateway unavailable" 2>/dev/null || rc=$?
check "control: non-zero submit exits non-zero and does not advance last_wake" \
  bash -c '[ "$1" != 0 ] && python3 -c "import json,sys; s=json.load(open(sys.argv[2])); assert s[\"last_wake\"]==0 and \"wake\" not in s and \"wake_retry\" not in s, s" _ "$2"' _ "$rc" "$state/ops-patrol.state.json"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" OPS_PATROL_NOW_EPOCH=1700000060
check "control: next patrol cycle retries immediately after plain non-zero submit" test "$(resident_submits)" = 1

state=$root/state-741-ctrl-normal
snapshot_of "$state"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000000
echo '{"events":[{"event_name":"message.taken","detail":{"command_id":1001},"recorded_at_ms":1700000120000}]}' >"$root/tail-741-ctrl.json"
TAIL="$root/tail-741-ctrl.json" patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000300
check "control: normal consumption confirms with zero takeover and zero duplicate wake" \
  bash -c '[ "$1" = 0 ] && [ "$2" = 0 ]' _ "$(resident_submits)" "$(takeovers)"
patrol_run "$state" "$root/proc-normal" "$root/revise-dl.json" \
  FLEET="$root/with-supervisor.json" OPS_PATROL_NOW_EPOCH=1700000600
check "control: normal consumption maintains dedup inside cooldown" \
  bash -c '[ "$1" = 0 ] && [ "$2" = 0 ]' _ "$(resident_submits)" "$(takeovers)"

printf '%s passed, %s failed\n' "$pass" "$fail"
[ "$fail" = 0 ]
