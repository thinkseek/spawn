#!/bin/sh
# Objective 238 [recoverability]: one outage never skips later hourly dumps.
# Tests deploy/systemd/spawn-backup.service start-limit & restart settings under
# a transient systemd user timer/service (scaled 10s timer / 2s RestartSec):
# (1) runs recover after StartLimitBurst+1 failures, (2) RestartSec retries hold,
# (3) exits 3 and 4 are never retried.
# rsi: task-only
# Exit: 0 pass, 1 assertion failure, 2 harness failure, 6 no systemd user manager.
set -eu

BB_SCENARIO_ID=238
controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

cannot_judge() {
    echo "238: cannot be judged here: $*. Judged on the host." >&2
    exit 6
}
failures=0
check_failed() {
    echo "238: FAILED: $*" >&2
    failures=$((failures + 1))
}

unit_file=$PWD/deploy/systemd/spawn-backup.service
[ -f "$unit_file" ] || harness "no $unit_file (run from the tree under test)"
bb_scenario_require_tools systemctl systemd-run awk sed grep od tr date sleep cat
[ -n "$(systemctl --user show -p Version --value 2>/dev/null || true)" ] ||
    cannot_judge "no systemd user manager is reachable"

stem="guarded-bb238-$$-$(od -An -N2 -tu2 /dev/urandom | tr -d ' ')"
case $stem in guarded-bb238-[0-9]*-[0-9]*) ;; *) harness "invalid unit stem: [$stem]" ;; esac
WORK=""
cleanup() {
    set +e
    for unit in "$stem.timer" "$stem.service" "$stem-x3.service" "$stem-x4.service"; do
        systemctl --user stop "$unit" >/dev/null 2>&1 || true
        systemctl --user reset-failed "$unit" >/dev/null 2>&1 || true
    done
    [ -z "$WORK" ] || bb_rm_tree "$WORK"
}
trap cleanup EXIT
trap 'exit 2' HUP INT TERM
WORK=$(mktemp -d) || harness "mktemp failed"

prop() {
    awk -v sec="$1" -v key="$2" '
        /^[ \t]*\[/ { cur = $0; gsub(/^[ \t]*\[|\][ \t]*$/, "", cur); next }
        cur == sec && match($0, "^[ \t]*" key "[ \t]*=") {
            val = substr($0, RLENGTH + 1); gsub(/^[ \t]+|[ \t]+$/, "", val); found = 1
        }
        END { if (found) print val }' "$unit_file"
}
set --
for pair in Unit:StartLimitIntervalSec Unit:StartLimitBurst Service:Restart Service:RestartPreventExitStatus; do
    value=$(prop "${pair%%:*}" "${pair#*:}")
    [ -z "$value" ] || set -- "$@" -p "${pair#*:}=$value"
done
echo "238: unit settings: $*" >&2
burst=$(prop Unit StartLimitBurst)
burst=${burst:-5}
case $burst in '' | *[!0-9]*) harness "StartLimitBurst [$burst] is not numeric" ;; esac
[ "$burst" -le 100 ] || harness "StartLimitBurst $burst > 100"
fails=$((burst + 1)) wait_s=$((30 + 3 * fails))

cat >"$WORK/dump.sh" <<'SH'
dir=$1
n=$(($(wc -l <"$dir/starts" 2>/dev/null || echo 0) + 1))
echo "$n $(($(date +%s%N) / 1000000))" >>"$dir/starts"
[ -z "${2-}" ] || exit "$2"
[ "$n" -gt 1 ] || exit 0
[ "$n" -gt $(($(cat "$dir/fails") + 1)) ] || exit 1
: >"$dir/ran-after"
SH
mkdir -p "$WORK/out" "$WORK/x3" "$WORK/x4"
echo "$fails" >"$WORK/out/fails"

# (1)-(2) outage recovery + RestartSec retry timing
systemd-run --user --quiet --unit "$stem" --on-calendar='*:*:0/10' \
    --timer-property=AccuracySec=100ms -p Type=oneshot "$@" -p RestartSec=2s \
    -- sh "$WORK/dump.sh" "$WORK/out" >"$WORK/run.err" 2>&1 ||
    harness "systemd-run failed: $(head -c 300 "$WORK/run.err")"
i=0
while [ "$i" -lt "$wait_s" ] && [ ! -e "$WORK/out/ran-after" ]; do
    i=$((i + 1))
    sleep 1
done
runs=$(wc -l <"$WORK/out/starts" 2>/dev/null || echo 0)
[ "$runs" -ge 3 ] || harness "timer started stand-in $runs time(s) in $wait_s s"
[ -e "$WORK/out/ran-after" ] ||
    check_failed "(1) no run after $fails failures in $wait_s s (Result=$(systemctl --user show -p Result --value "$stem.service" 2>/dev/null))"
t2=$(sed -n 's/^2 //p' "$WORK/out/starts")
t3=$(sed -n 's/^3 //p' "$WORK/out/starts")
gap=$((t3 - t2))
[ "$gap" -ge 1500 ] && [ "$gap" -le 5000 ] || check_failed "(2) retry gap ${gap} ms (want 1500-5000 ms)"
systemctl --user stop "$stem.timer" "$stem.service" >/dev/null 2>&1 || true

# (3) exit 3 and 4 are never retried
for code in 3 4; do
    systemd-run --user --quiet --unit "$stem-x$code" -p Type=oneshot "$@" -p RestartSec=2s \
        -- sh "$WORK/dump.sh" "$WORK/x$code" "$code" >"$WORK/run$code.err" 2>&1 || true
done
sleep 7
for code in 3 4; do
    got=$(wc -l <"$WORK/x$code/starts" 2>/dev/null || echo 0)
    [ "$got" -eq 1 ] || check_failed "(3) exit $code ran $got time(s) in 7 s (want 1)"
done

if [ "$failures" -gt 0 ]; then
    echo "238: $failures check(s) failed" >&2
    exit 1
fi
echo "238: backup timer outage recovery and RestartPreventExitStatus passed"
