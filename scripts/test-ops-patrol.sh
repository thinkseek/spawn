#!/usr/bin/env bash
# Tests of scripts/ops-patrol.sh's host load reading: the snapshot says
# whether the host is overloaded and which processes hold a core, and an
# overloaded host wakes the ops resident with both, once per change. The
# patrol runs as it does under its timer, against fake spawn and systemctl
# binaries and a made-up /proc (the patrol's PROC_ROOT), in a temporary
# directory; nothing on the host is read or changed.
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
  fleet) echo '[{"session_id":"session_resident_ops","live":true,"state":"WAITING"}]' ;;
  submit*) ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
SH
for tool in systemctl df psql; do printf '#!/usr/bin/env bash\nexit 0\n' >"$bin/$tool"; done
chmod +x "$bin"/*
echo '[]' >"$root/no-alerts.json"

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
    STATE_DIR="$state" ALERTS="$alerts" PROC_ROOT="$proc" "${@:4}" bash "$patrol"
}

# The 2026-12-10 host: eight orphaned test engines, each a core for 23 hours.
state=$root/state-overloaded
snapshot_of "$state"
fake_proc "$root/proc-overloaded" 1.15 3987169:1:82800:97:bash 3983057:1:84600:96:bash 42:9:400:99:rustc
patrol_run "$state" "$root/proc-overloaded"
check "the snapshot says the host is overloaded, against its cores" \
  grep -q "load5 .* on $cores cores .*OVERLOADED" "$snapshot"
check "the snapshot names a process that has held a core for hours, with its flags" \
  grep -q "97%  for 23h00m  pid 3987169  parent 1  orphan,cwd-deleted  bash" "$snapshot"
check_not "a short-lived full core (a build) is not listed" grep -q rustc "$snapshot"
check "the snapshot gives memory and swap" \
  grep -q "memory available 11.4 GiB; swap used 1.9 of 17.2 GiB" "$snapshot"
check "an overloaded host with no open alert wakes the ops resident" \
  grep -q '^submit --agent agent_resident_ops --session session_resident_ops .*--key ops-patrol-' "$root/log"
check "the wake says what is overloaded and by what" \
  grep -q 'trigger=anomaly open_alerts=0 (none). This host is OVERLOADED: load5 .* Holding a core: bash at 97% for 23h00m (orphan,cwd-deleted), bash at 96% for 23h30m (orphan).' "$root/log"
check "the wake asks for what is runaway, and only that" \
  grep -q 'stop what is runaway .*a build or a task still at work is not.' "$root/log"

patrol_run "$state" "$root/proc-overloaded"
check "the same overload wakes the resident once, not at every patrol" test "$(wakes)" = 0

: >"$root/log"
patrol_run "$state" "$root/proc-overloaded" "$root/no-alerts.json" ANOMALY_COOLDOWN_SECS=0
check "an overload that stays is raised again once the cooldown is over" test "$(wakes)" = 1

# A quiet host, after the resident's last wake (a first patrol on a new state
# is always the periodic one).
snapshot_of "$state"
fake_proc "$root/proc-normal" 0.2 3987169:1:82800:3:bash
patrol_run "$state" "$root/proc-normal"
check "a quiet host reads normal" grep -q '): normal' "$snapshot"
check "a quiet host has no process holding a core" grep -q '(no process holds a core)' "$snapshot"
check "a quiet host with no open alert wakes nobody" test "$(wakes)" = 0

# Overloaded by many small processes: the wake says no one process holds a core.
state=$root/state-spread
snapshot_of "$state"
fake_proc "$root/proc-spread" 1.0 7:1:82800:40:python3
patrol_run "$state" "$root/proc-spread"
check "an overload with no single process holding a core says so" grep -q 'No one process holds a core.' "$root/log"

# A host without /proc (the patrol's own tests on another system).
state=$root/state-overloaded
snapshot_of "$state"
patrol_run "$state" -
check "a host without /proc says its load is not read" grep -q 'load not read' "$snapshot"
check "a host without /proc wakes nobody for its load" test "$(wakes)" = 0

printf '%s passed, %s failed\n' "$pass" "$fail"
[ "$fail" = 0 ]
