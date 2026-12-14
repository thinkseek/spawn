#!/bin/sh
# Objective 029: resource envelopes (systemd user scopes in SPAWN_SLICE):
# (1) execution/slice limits & host.envelope, (2) isolated OOM kill, (3) memory_limit
# resume & scope cleanup, (4) admission wait/admit, (5)-(6) gate scope & host_fault backoff.
# rsi: task-only
# Exit: 0 pass, 1 assertion failure, 6 cannot judge (no systemd cgroup v2 memory delegation), 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=029
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"

cannot_judge() {
    asserted=1
    echo "029: cannot be judged here: $*. Resource envelopes are systemd user scopes; judged outside the gate's sandbox." >&2
    exit 6
}

[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is required"
MEASURE=${BB_029_MEASURE-}

bb_scenario_require_assertions
bb_scenario_require_tools psql git jq od bash sed awk sha256sum python3 systemctl

[ "$(stat -f -c %T /sys/fs/cgroup 2>/dev/null || true)" = cgroup2fs ] ||
    cannot_judge "/sys/fs/cgroup is not a cgroup v2 tree"
manager_version=$(systemctl --user show -p Version --value 2>/dev/null || true)
[ -n "$manager_version" ] ||
    cannot_judge "no systemd user manager is reachable ($(systemctl --user show -p Version --value 2>&1 | head -n 1))"
manager_cg=$(systemctl --user show -p ControlGroup --value 2>/dev/null || true)
[ -n "$manager_cg" ] && [ -d "/sys/fs/cgroup$manager_cg" ] ||
    cannot_judge "the user manager's cgroup is not visible ([$manager_cg])"
grep -qw memory "/sys/fs/cgroup$manager_cg/cgroup.subtree_control" 2>/dev/null ||
    cannot_judge "the user manager does not delegate the memory controller ($(cat "/sys/fs/cgroup$manager_cg/cgroup.subtree_control" 2>/dev/null))"

jn_init_herdr_world 029 bb_029_envelope 029 psql git jq od bash sed awk sha256sum python3 systemctl
stem="bb029_$run" slice="$stem.slice" slice_dir="/sys/fs/cgroup$manager_cg/$slice"
cleanup() {
    bb_scenario_kill_pid "$loop_pid"
    herdr_cleanup
    systemctl --user stop "$slice" >/dev/null 2>&1 || true
    systemctl --user reset-failed "$stem-*" >/dev/null 2>&1 || true
    if [ -n "${real_runtime-}" ] && [ -d "$real_runtime/systemd/user.control/$slice.d" ]; then
        bb_rm_tree "$real_runtime/systemd/user.control/$slice.d"
    fi
    bb_scenario_database_drop
    bb_scenario_remove_work_writable
}
scenario_diagnostics() {
    jn_dump_tail "029: loop.log" "$WORK/loop.log" 12
    jn_dump_tail "029: engines.log" "$WORK/engines.log" 20
    jn_dump_tail "029: gate.log" "$WORK/gate.log" 10
    if [ -n "$database_made" ]; then
        echo "029: executions and envelope records:" >&2
        psql -d "$SPAWN_DB_NAME" -tA -c "select session_id, execution_id, coalesce(cause, 'live'), coalesce(exit_code::text, '-')
            from agent_executions order by started_at_ms" >&2 2>/dev/null || true
        psql -d "$SPAWN_DB_NAME" -tA -c "select left((e.kind -> 'detail' -> 'record')::text, 300)
            from spawn_events e where e.session_id = 'session_control'
              and e.kind -> 'detail' -> 'record' ->> 'type' similar to '(execution|admission|host|task\.gated)%'
            order by e.session_seq" >&2 2>/dev/null || true
    fi
}
finish() { bb_scenario_finish_hook scenario_diagnostics; }
trap finish EXIT
trap 'exit 130' INT TERM

bb_scenario_database_create
failed_any=""
measured_fail() {
    if [ -n "$MEASURE" ]; then failed_any=1; echo "029: (measure) would fail: $*"; else fail "$*"; fi
}

MIB=1048576
EXEC_HIGH=$((92 * MIB)) EXEC_MAX=$((96 * MIB)) EXEC_SWAP=$((16 * MIB))
GATE_HIGH=$((30 * MIB)) GATE_MAX=$((32 * MIB)) GATE_SWAP=$((8 * MIB))
BACKOFF_SECS=3
SLICE_HIGH=$((128 * MIB)) SLICE_MAX=$((144 * MIB)) SLICE_WEIGHT=50
THRESHOLD=$((SLICE_MAX - EXEC_MAX))

repo=$WORK/repo.git source=$WORK/source.git
jn_seed_bares "$WORK/seed" "$repo" "$source"

gate=$WORK/gate
jn_make_stub_gate "$gate"
cat >"$WORK/fake-gate.sh" <<EOF
#!/bin/sh
n=\$(( \$(cat '$WORK/gate-runs' 2>/dev/null || echo 0) + 1 ))
echo "\$n" >'$WORK/gate-runs'
cg=\$(sed -n 's/^0:://p' /proc/self/cgroup | head -n 1)
printf '%s|%s|%s|%s|%s|%s\n' "\$(date +%s%3N)" "\$cg" \
    "\$(cat "/sys/fs/cgroup\$cg/memory.max" 2>/dev/null || echo none)" \
    "\$(cat "/sys/fs/cgroup\$cg/memory.swap.max" 2>/dev/null || echo none)" \
    "\$(cat "/sys/fs/cgroup\$cg/memory.high" 2>/dev/null || echo none)" "\$n" >>'$WORK/gate.log'
if [ "\$n" = 1 ]; then
    rc=0
    out=\$(python3 -I '$WORK/alloc.py' '$WORK' gate 2>&1) || rc=\$?
    printf '%s|gate|%s|%s\n' "\$(date +%s%3N)" "\$rc" "\$out" >>'$WORK/gate-alloc.log'
    echo "gate: the tool ended with \$rc: \$out"
    if [ "\$rc" = 3 ] && [ -n '$MEASURE' ]; then kill -9 \$\$; fi
    exit 3
fi
printf '{"verdict":"accepted"}\n' >"\$SPAWN_GATE_VERDICT"
echo '{"verdict":"accepted"}'
EOF
chmod 755 "$WORK/fake-gate.sh"

cat >"$WORK/alloc.py" <<'EOF'
import sys, time
work, tag = sys.argv[1], (sys.argv[2] if len(sys.argv) > 2 else "hog")
cgroup = next((l[3:].strip() for l in open("/proc/self/cgroup") if l.startswith("0::")), "")
try:
    limit = open("/sys/fs/cgroup" + cgroup + "/memory.max").read().strip()
except OSError:
    limit = "none"
cap = 256 << 20
if not limit.isdigit() or int(limit) > cap:
    print("no cap: memory.max " + limit + ", nothing allocated")
    sys.exit(3)
open(work + "/alloc-start-" + tag, "w").write("%d\n" % int(time.time() * 1000))
chunks = []
while len(chunks) * (8 << 20) < cap:
    chunks.append(b"\x01" * (8 << 20))
    time.sleep(0.01)
print("survived: %d MiB allocated under memory.max %s" % (len(chunks) * 8, limit))
EOF

cat >"$WORK/hold.py" <<'EOF'
import os, sys, time
work = sys.argv[1]
held = b"\x02" * (56 << 20)
open(work + "/holding-calm.part", "w").write("%d %d\n" % (os.getpid(), len(held)))
os.rename(work + "/holding-calm.part", work + "/holding-calm")
start = time.time()
while not os.path.exists(work + "/release-calm") and time.time() - start < 300:
    time.sleep(0.2)
EOF

jn_write_engine "$WORK/claude" <<'ENGINE'
start=new
for a in "$@"; do [ "$a" = --resume ] && start=resume; done
name=${SPAWN_SESSION_ID#session_resident_} agent=agent_resident_$name
tool() { id="toolu_${SPAWN_EXECUTION_ID}_$1"; shift; tool_use "$id"; "$@"; tool_res "$id"; }
cgroup=$(sed -n 's/^0:://p' /proc/self/cgroup | head -n 1)
child=$(sh -c "sed -n 's/^0:://p' /proc/self/cgroup | head -n 1")
work=absent
[ -f work.txt ] && work="found $(sha256sum <work.txt | cut -d' ' -f1)"
printf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s\n' "$(date +%s%3N)" "$name" "$SPAWN_EXECUTION_ID" "$start" "$$" \
  "$cgroup" "$(cat "/sys/fs/cgroup$cgroup/memory.max" 2>/dev/null || echo none)" \
  "$(cat "/sys/fs/cgroup$cgroup/memory.swap.max" 2>/dev/null || echo none)" "$child" "$work" \
  "$(cat "/sys/fs/cgroup$cgroup/memory.high" 2>/dev/null || echo none)" >>"$BB_WORK/engines.log"
write_work() { printf "hog's work, written by %s\n" "$SPAWN_EXECUTION_ID" >work.txt; }
allocate() {
  rc=0
  out=$(python3 -I "$BB_WORK/alloc.py" "$BB_WORK" 2>&1) || rc=$?
  printf '%s|%s|%s|%s\n' "$(date +%s%3N)" "$SPAWN_EXECUTION_ID" "$rc" "$out" >>"$BB_WORK/alloc.log"
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0 job= holder=
while :; do
  if [ "$name" = hog ] && [ -e "$BB_WORK/go-hog" ] && [ ! -e "$BB_WORK/hogged" ]; then : >"$BB_WORK/hogged"; tool alloc allocate; fi
  if [ "$name" = calm ] && [ -z "$holder" ] && [ -e "$BB_WORK/hold-calm" ]; then python3 -I "$BB_WORK/hold.py" "$BB_WORK" & holder=$!; fi
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in *"BB:WRITE"*) job=write ;; esac
  elif [ "$pending" = 1 ]; then
    [ "$name" = hog ] && [ ! -f work.txt ] && tool work write_work
    if [ -n "$job" ]; then
      file=$name.txt
      printf '%s was here\n' "$name" >"$file"
      turn_ends "wrote $file"
      wait_pushed "$BB_WORK/source.git" "$agent" "$file" 30
      line '"type":"user","message":{"role":"user","content":"report"}'
      sleep 2
      write_report "$file"
      job=
    fi
    turn_ends idle
    pending=0
  fi
done
ENGINE

jn_clear_env
for v in SPAWN_SLICE_MEMORY_HIGH SPAWN_SLICE_MEMORY_MAX SPAWN_SLICE_CPU_WEIGHT \
    SPAWN_EXECUTION_MEMORY_HIGH SPAWN_EXECUTION_MEMORY_MAX SPAWN_EXECUTION_MEMORY_SWAP_MAX \
    SPAWN_GATE_MEMORY_HIGH SPAWN_GATE_MEMORY_MAX SPAWN_GATE_MEMORY_SWAP_MAX SPAWN_RECOVER_BACKOFF_SECS; do
    unset "$v" 2>/dev/null || true
done
jn_export_loop_env "$repo" "$WORK/claude" 0
SPAWN_ENVELOPE=systemd SPAWN_SLICE=$slice SPAWN_SLICE_MEMORY_HIGH=128M SPAWN_SLICE_MEMORY_MAX=144M
SPAWN_EXECUTION_MEMORY_HIGH=92M SPAWN_EXECUTION_MEMORY_MAX=96M SPAWN_EXECUTION_MEMORY_SWAP_MAX=16M
SPAWN_GATE_MEMORY_HIGH=30M SPAWN_GATE_MEMORY_MAX=32M SPAWN_GATE_MEMORY_SWAP_MAX=8M SPAWN_RECOVER_BACKOFF_SECS=1
export SPAWN_ENVELOPE SPAWN_SLICE SPAWN_SLICE_MEMORY_HIGH SPAWN_SLICE_MEMORY_MAX \
    SPAWN_EXECUTION_MEMORY_HIGH SPAWN_EXECUTION_MEMORY_MAX SPAWN_EXECUTION_MEMORY_SWAP_MAX \
    SPAWN_GATE_MEMORY_HIGH SPAWN_GATE_MEMORY_MAX SPAWN_GATE_MEMORY_SWAP_MAX SPAWN_RECOVER_BACKOFF_SECS
mkdir -p "$WORK/integrator"
: >"$WORK/engines.log"
: >"$WORK/alloc.log"
: >"$WORK/gate.log"
: >"$WORK/gate-alloc.log"

jn_init_db_retry

mib() { awk -v b="$1" 'BEGIN { if (b ~ /^[0-9]+$/) printf "%.1f MiB", b / 1048576; else print b }'; }
engine_line() { awk -F'|' -v n="$1" '$2 == n' "$WORK/engines.log" | tail -n 1; }
engines_of() { awk -F'|' -v n="$1" '$2 == n' "$WORK/engines.log" | wc -l | tr -d ' '; }
field() { printf '%s' "$1" | cut -d'|' -f"$2"; }
alive() { [ -n "$1" ] && kill -0 "$1" 2>/dev/null; }
events_count() {
    if [ -r "/sys/fs/cgroup$1/memory.events" ]; then
        awk -v k="$2" '$1 == k { print $2; found = 1 } END { if (!found) print "none" }' "/sys/fs/cgroup$1/memory.events"
    else
        echo none
    fi
}
records() { jn_ctrl_records "$1" "$2" "$3"; }
record_of() { records "$@" | head -n 1 | cut -d'|' -f2-; }
record_at() { records "$@" | head -n 1 | cut -d'|' -f1; }
live_execution() {
    q "select execution_id from agent_executions where session_id = 'session_resident_$1'
        and ended_at_ms is null order by started_at_ms desc limit 1"
}
ended_at() { q "select ended_at_ms from agent_executions where execution_id = '$1'"; }
integrate_once() {
    jn_integrate_once "$WORK/fake-gate.sh" "$WORK/integrator" "$WORK/integrate.log" \
        "SPAWN_GATE_HOST_FAULT_BACKOFF_SECS=$BACKOFF_SECS"
}
slice_active() { [ "$(systemctl --user show -p ActiveState --value "$slice" 2>/dev/null)" = active ]; }
slice_file() { cat "$slice_dir/$1" 2>/dev/null || echo none; }
slice_held() {
    if [ -r "$slice_dir/memory.stat" ]; then
        awk '$1 == "anon" || $1 == "shmem" { sum += $2; found = 1 } END { if (found) print sum; else print "none" }' "$slice_dir/memory.stat"
    else
        echo none
    fi
}
check_envelope() {
    exec_id=$(field "$2" 3) cg=$(field "$2" 6)
    want="$manager_cg/$slice/$stem-$exec_id.scope"
    [ "$cg" = "$want" ] ||
        measured_fail "(1) $1's engine ($exec_id) runs in $cg, not $want"
    [ "$(field "$2" 9)" = "$cg" ] ||
        measured_fail "(1) child of $1's engine runs in $(field "$2" 9), not $cg"
    [ "$(field "$2" 11)" = "$EXEC_HIGH" ] && [ "$(field "$2" 7)" = "$EXEC_MAX" ] && [ "$(field "$2" 8)" = "$EXEC_SWAP" ] ||
        measured_fail "(1) $1 ($exec_id) limits $(field "$2" 11)/$(field "$2" 7)/$(field "$2" 8), wanted $EXEC_HIGH/$EXEC_MAX/$EXEC_SWAP"
}

# --- (1) execution scopes and slice --------------------------------------------

for name in hog calm late; do jn_resident_add "$name" "Owns the 029 $name work."; done
mission=$(jn_mission_add_gated "029 envelopes" "$source" "$gate")
t0=$(jn_now_ms)
start_loop
hog_task=$(jn_task_assign "$mission" resident hog "Write your work and keep at it. BB:HOG")
task=$(jn_task_assign "$mission" resident calm "Write your file. BB:WRITE")
: "$hog_task"

both_up() { [ -n "$(engine_line hog)" ] && [ -n "$(engine_line calm)" ]; }
jn_wait_for 60 0.3 both_up || harness "residents did not start within 60 s ($(tr '\n' ' ' <"$WORK/engines.log"))"
hog1=$(engine_line hog) calm1=$(engine_line calm)
hog_exec=$(field "$hog1" 3) hog_pid=$(field "$hog1" 5)
calm_exec=$(field "$calm1" 3) calm_pid=$(field "$calm1" 5)
echo "029: engines up $(($(field "$hog1" 1) - t0)) ms (hog) and $(($(field "$calm1" 1) - t0)) ms (calm)"
check_envelope hog "$hog1"
check_envelope calm "$calm1"
if slice_active; then
    [ "$(slice_file memory.high)" = "$SLICE_HIGH" ] && [ "$(slice_file memory.max)" = "$SLICE_MAX" ] &&
        [ "$(slice_file cpu.weight)" = "$SLICE_WEIGHT" ] ||
        measured_fail "(1) $slice limits $(slice_file memory.high)/$(slice_file memory.max)/$(slice_file cpu.weight); wanted $SLICE_HIGH/$SLICE_MAX/$SLICE_WEIGHT"
else
    measured_fail "(1) slice $slice is not active ($(systemctl --user show -p ActiveState --value "$slice" 2>&1))"
fi
envelope=$(record_of host.envelope state systemd)
want_envelope="{\"slice\":\"$slice\",\"memory_high\":$SLICE_HIGH,\"memory_max\":$SLICE_MAX,\"cpu_weight\":$SLICE_WEIGHT,"
want_envelope="${want_envelope}\"execution_memory_high\":$EXEC_HIGH,\"execution_memory_max\":$EXEC_MAX,\"execution_memory_swap_max\":$EXEC_SWAP,"
want_envelope="${want_envelope}\"gate_memory_high\":$GATE_HIGH,\"gate_memory_max\":$GATE_MAX,\"gate_memory_swap_max\":$GATE_SWAP}"
if [ -z "$envelope" ]; then
    measured_fail "(1) loop recorded no host.envelope with state systemd"
else
    jq_env='{slice, memory_high, memory_max, cpu_weight, execution_memory_high, execution_memory_max,'
    jq_env="$jq_env execution_memory_swap_max, gate_memory_high, gate_memory_max, gate_memory_swap_max}"
    got_envelope=$(printf '%s' "$envelope" | jq -c "$jq_env")
    [ "$got_envelope" = "$want_envelope" ] || measured_fail "(1) host.envelope $got_envelope != $want_envelope"
fi

# --- (2) isolated memory-limit kill --------------------------------------------

hog_work_pushed() { [ -n "$(git --git-dir="$source" show "refs/heads/spawn/agent_resident_hog:work.txt" 2>/dev/null)" ]; }
jn_wait_for 30 0.3 hog_work_pushed || harness "hog's work.txt did not reach spawn/agent_resident_hog within 30 s"
want_sha=$(git --git-dir="$source" show "refs/heads/spawn/agent_resident_hog:work.txt" | sha256sum | cut -d' ' -f1)
oom_before=$(events_count "$manager_cg/$slice" oom_kill)
calm_cg=$(field "$calm1" 6)
t_go=$(jn_now_ms)
: >"$WORK/go-hog"
hog_react() { [ -s "$WORK/alloc.log" ] || ! alive "$hog_pid" || [ -n "$(ended_at "$hog_exec")" ]; }
jn_wait_for 30 0.3 hog_react || harness "hog's tool neither finished nor ended within 30 s"
sleep 1
allocated=$(cat "$WORK/alloc.log")
killed_by=envelope
case "$(field "$allocated" 4)" in
"no cap"*) measured_fail "(2) hog found no memory cap ($(field "$allocated" 4))"; killed_by="" ;;
survived*) measured_fail "(2) hog allocated past envelope without kill ($(field "$allocated" 4))"; killed_by="" ;;
esac
if [ -z "$killed_by" ] && [ -n "$MEASURE" ] && alive "$hog_pid"; then
    case "$(tr '\0' ' ' <"/proc/$hog_pid/cmdline" 2>/dev/null)" in
    *"$WORK/claude"*) kill -9 "$hog_pid"; killed_by=measure ;;
    esac
fi
[ -n "$killed_by" ] || fail "(2) hog's execution was not killed; nothing more to judge"
hog_ended() { ! alive "$hog_pid" && [ -n "$(ended_at "$hog_exec")" ]; }
jn_wait_for 20 0.3 hog_ended || measured_fail "(2) hog $hog_exec did not end within 20 s of OOM kill"
hog_end=$(ended_at "$hog_exec")
[ -n "$hog_end" ] || hog_end=$(jn_now_ms)
echo "029: hog $hog_exec ended $((hog_end - t_go)) ms after go"
if [ "$killed_by" = envelope ]; then
    oom_after=$(events_count "$manager_cg/$slice" oom_kill)
    [ "$oom_before" != none ] || oom_before=0
    [ "$oom_after" != none ] && [ "$oom_after" -gt "$oom_before" ] ||
        measured_fail "(2) slice oom_kill did not rise ($oom_before -> $oom_after)"
fi
alive "$calm_pid" || measured_fail "(2) calm (pid $calm_pid) died with hog"
[ "$(live_execution calm)" = "$calm_exec" ] || measured_fail "(2) calm execution changed ($(live_execution calm) != $calm_exec)"
if [ "$killed_by" = envelope ]; then
    calm_ooms=$(events_count "$calm_cg" oom_kill)
    [ "$calm_ooms" = 0 ] || measured_fail "(2) calm's scope counts oom_kill [$calm_ooms], not 0"
fi

# --- (3) recorded memory_limit and resumed -------------------------------------

interrupted=""
has_interrupted() { interrupted=$(record_of execution.interrupted execution_id "$hog_exec"); [ -n "$interrupted" ]; }
jn_wait_for 20 0.3 has_interrupted || true
if [ -z "$interrupted" ]; then
    measured_fail "(3) no execution.interrupted for hog $hog_exec within 20 s"
else
    jn_jq_is "$interrupted" '.cause == "memory_limit" and .path == "resume"' ||
        measured_fail "(3) hog interruption not memory_limit/resume: $interrupted"
    jn_jq_is "$interrupted" ".evidence.scope == \"$stem-$hog_exec.scope\" and (.evidence.memory_max | tostring) == \"$EXEC_MAX\" and (.evidence.oom_kills // 0) > 0" ||
        measured_fail "(3) hog interruption evidence mismatch: $(printf '%s' "$interrupted" | jq -c '.evidence')"
fi
hog_resumed() { [ "$(engines_of hog)" -ge 2 ]; }
jn_wait_for 30 0.3 hog_resumed || measured_fail "(3) hog not resumed within 30 s"
if [ "$(engines_of hog)" -ge 2 ]; then
    hog2=$(engine_line hog)
    hog2_exec=$(field "$hog2" 3)
    [ "$(field "$hog2" 4)" = resume ] || measured_fail "(3) hog after kill ($hog2_exec) is not resume"
    [ "$(field "$hog2" 10)" = "found $want_sha" ] || measured_fail "(3) hog resumed workspace work.txt [$(field "$hog2" 10)] != found $want_sha"
    [ "$(field "$hog2" 6)" = "$manager_cg/$slice/$stem-$hog2_exec.scope" ] || measured_fail "(3) hog resumed in wrong cgroup $(field "$hog2" 6)"
fi
if slice_active; then
    scope_gone() { [ "$(systemctl --user show -p LoadState --value "$stem-$hog_exec.scope" 2>/dev/null)" = not-found ]; }
    jn_wait_for 30 0.3 scope_gone || measured_fail "(3) killed scope $stem-$hog_exec.scope still loaded"
fi

# --- (4) admission wait & admit ------------------------------------------------

: >"$WORK/hold-calm"
jn_wait_for 45 0.3 test -s "$WORK/holding-calm" || harness "calm's holder did not start within 45 s"
sleep 1
if slice_active; then
    held=$(slice_held)
    [ "$held" != none ] && [ "$held" -gt "$THRESHOLD" ] ||
        harness "slice holds $(mib "$held") while calm holds 56 MiB; need > $(mib "$THRESHOLD")"
fi
t_assign=$(jn_now_ms)
late_task=$(jn_task_assign "$mission" resident late "Wait for room. BB:LATE")
: "$late_task"
waiting=""
late_or_wait() { waiting=$(record_of admission.waiting agent_id agent_resident_late); [ -n "$waiting" ] || [ -n "$(engine_line late)" ]; }
jn_wait_for 20 0.3 late_or_wait || true
if [ -n "$(engine_line late)" ] && [ -z "$waiting" ]; then
    measured_fail "(4) late started without admission.waiting while calm held 56 MiB"
elif [ -z "$waiting" ]; then
    measured_fail "(4) late neither started nor recorded admission.waiting within 20 s"
else
    jn_jq_is "$waiting" ".kind == \"execution\" and .measure == \"slice\" and (.envelope_bytes | tostring) == \"$EXEC_MAX\" and (.threshold_bytes | tostring) == \"$THRESHOLD\" and .measured_bytes > .threshold_bytes" ||
        measured_fail "(4) late admission.waiting mismatch: $waiting"
    sleep 3
    [ -z "$(engine_line late)" ] || measured_fail "(4) late started while calm still held memory"
fi
t_release=$(jn_now_ms)
: >"$WORK/release-calm"
late_started() { [ -n "$(engine_line late)" ]; }
jn_wait_for 30 0.3 late_started || measured_fail "(4) late did not start within 30 s of release"
if [ -n "$(engine_line late)" ]; then
    late1=$(engine_line late)
    late_exec=$(field "$late1" 3)
    [ "$(field "$late1" 6)" = "$manager_cg/$slice/$stem-$late_exec.scope" ] ||
        measured_fail "(4) late ($late_exec) runs in $(field "$late1" 6), not its scope"
    if [ -n "$waiting" ]; then
        admitted=$(record_of admission.admitted agent_id agent_resident_late)
        [ -n "$admitted" ] &&
            [ "$(printf '%s' "$admitted" | jq -r --argjson w $((t_release - $(record_at admission.waiting agent_id agent_resident_late))) '(.waited_ms // -1) >= $w')" = true ] ||
            measured_fail "(4) late missing admission.admitted covering wait: [$admitted]"
    fi
fi

# --- (5)-(6) gate scope & OOM host_fault backoff -------------------------------

gated_after() {
    sql "select e.id || '|' || e.recorded_at_ms || '|' || (e.kind -> 'detail' -> 'record')::text from spawn_events e
          where e.session_id = 'session_control' and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
            and e.kind -> 'detail' -> 'record' ->> 'id' = '$1'
            and coalesce(e.kind -> 'detail' -> 'record' ->> 'verdict', '') <> 'stale'
            and e.id > $2 order by e.id limit 1"
}
gate_scope_n() {
    case "$1" in
    "$manager_cg/$slice/$stem-gate-$task-"*.scope)
        n=${1#*"$stem-gate-$task-"}
        n=${n%%.scope*}
        case "$n" in '' | *[!0-9]*) ;; *) echo "$n" ;; esac ;;
    esac
}
wait_int() {
    wi_lim=$1; shift
    wi_end=$(($(now) + wi_lim))
    while :; do
        integrate_once
        "$@" && return 0
        [ "$(now)" -lt "$wi_end" ] || return 1
        sleep 0.5
    done
}
calm_reported() { [ "$(jn_task_state "$task")" = reported ]; }
jn_wait_for 60 0.3 calm_reported || harness "calm's task #$task not reported within 60 s ($(jn_task_state "$task"))"
before_gate=$(jn_last_event)
aborts_before=$(jn_mcol "$mission" gate_aborts)
rejections_before=$(jn_mcol "$mission" gate_rejections)
revisions_before=$(jn_tcol "$task" revisions)
wait_int 90 test -s "$WORK/gate.log" || harness "task #$task not gated within 90 s ($(jn_task_state "$task"))"
judged=$(head -n 1 "$WORK/gate.log")
scope1=$(basename "$(field "$judged" 2)")
n1=$(gate_scope_n "$(field "$judged" 2)")
[ -n "$n1" ] || measured_fail "(5) gate runs in $(field "$judged" 2), not $stem-gate-$task-<n>.scope in $slice"
[ "$(field "$judged" 5)" = "$GATE_HIGH" ] && [ "$(field "$judged" 3)" = "$GATE_MAX" ] && [ "$(field "$judged" 4)" = "$GATE_SWAP" ] ||
    measured_fail "(5) gate limits $(field "$judged" 5)/$(field "$judged" 3)/$(field "$judged" 4) != $GATE_HIGH/$GATE_MAX/$GATE_SWAP"

gated=""
has_gated1() { gated=$(gated_after "$task" "$before_gate"); [ -n "$gated" ]; }
wait_int 30 has_gated1 || fail "(6) task #$task first gate recorded no verdict within 30 s"
g1_id=$(printf '%s' "$gated" | cut -d'|' -f1)
g1_at=$(printf '%s' "$gated" | cut -d'|' -f2)
g1=$(printf '%s' "$gated" | cut -d'|' -f3-)
g1_verdict=$(printf '%s' "$g1" | jq -r '.verdict // empty')
if [ "$g1_verdict" != host_fault ]; then
    measured_fail "(6) gate OOM gated '$g1_verdict', not 'host_fault'"
else
    jn_jq_is "$g1" ".evidence == \"memory_limit\" and .scope == \"$scope1\" and (.memory_max | tostring) == \"$GATE_MAX\" and (.oom_kills // 0) > 0" ||
        measured_fail "(6) host_fault evidence mismatch: $(printf '%s' "$g1" | jq -c '{evidence, scope, memory_max, oom_kills}')"
    jn_jq_is "$g1" "(.backoff_ms | tostring) == \"$((BACKOFF_SECS * 1000))\" and (.due_ms | tostring) == \"$((g1_at + BACKOFF_SECS * 1000))\"" ||
        measured_fail "(6) host_fault backoff_ms/due_ms mismatch"
fi
[ "$(jn_mcol "$mission" gate_aborts)" = "$aborts_before" ] && [ "$(jn_mcol "$mission" gate_rejections)" = "$rejections_before" ] ||
    measured_fail "(6) gate_aborts/rejections changed after gate OOM"
[ "$(jn_task_state "$task")" = reported ] && [ "$(jn_tcol "$task" revisions)" = "$revisions_before" ] ||
    measured_fail "(6) task #$task state/revisions changed after gate OOM"
[ -z "$(jn_mcol "$mission" halted)" ] || measured_fail "(6) mission halted after gate OOM"
due=$(printf '%s' "$g1" | jq -r '.due_ms // empty')
gate_twice() { [ "$(wc -l <"$WORK/gate.log" | tr -d ' ')" -ge 2 ]; }
wait_int 60 gate_twice || harness "task #$task gate did not run again within 60 s"
judged2=$(sed -n 2p "$WORK/gate.log")
ran2=$(field "$judged2" 1)
n2=$(gate_scope_n "$(field "$judged2" 2)")
jn_check_due "$ran2" "$due" "(6) second gate"
if [ -n "$n1" ]; then
    [ -n "$n2" ] && [ "$n2" -gt "$n1" ] || measured_fail "(6) second gate scope n [$n2] <= first [$n1]"
fi
gated2=""
has_gated2() { gated2=$(gated_after "$task" "$g1_id"); [ -n "$gated2" ]; }
jn_wait_for 30 0.3 has_gated2 || true
[ "$(printf '%s' "$gated2" | cut -d'|' -f3- | jq -r '.verdict // empty' 2>/dev/null)" = accepted ] ||
    measured_fail "(6) task #$task second gate not accepted"

if [ -n "$failed_any" ]; then
    asserted=1
    exit 1
fi
echo "029: execution/gate scopes, isolated OOM resume, admission, and gate host_fault hold"
exit 0
