#!/bin/sh
set -eu
harness(){
echo "238: harness: $*" >&2
exit 2
}
cannot_judge(){
echo "238: cannot be judged here: $*. The start limit is the user manager's; this objective is judged on the host." >&2
exit 6
}
failures=0
check_failed(){
echo "238: FAILED: $*" >&2
failures=$((failures+1))
}
tree=$PWD
unit_file=$tree/deploy/systemd/spawn-backup.service
[ -f "$unit_file" ]||harness "no $unit_file (run from the tree under test)"
for tool in systemctl systemd-run awk sed grep od tr date sleep cat;do
command -v "$tool" >/dev/null 2>&1||harness "$tool is not installed"
done
[ -n "$(systemctl --user show -p Version --value 2>/dev/null||true)" ]||cannot_judge "no systemd user manager is reachable"
stem="guarded-bb238-$$-$(od -An -N2 -tu2 /dev/urandom|tr -d ' ')"
case $stem in guarded-bb238-[0-9]*-[0-9]*);;*)harness "a unit name of this run's own: [$stem]";esac
WORK=""
cleanup(){
set +e
for unit in "$stem.timer" "$stem.service" "$stem-x3.service" "$stem-x4.service";do
systemctl --user stop "$unit" >/dev/null 2>&1||true
systemctl --user reset-failed "$unit" >/dev/null 2>&1||true
done
[ -z "$WORK" ]||rm -rf "$WORK"
}
trap cleanup EXIT
WORK=$(mktemp -d)||harness "mktemp failed"
[ -n "$WORK" ]&&[ -d "$WORK" ]||harness "mktemp gave no directory"
trap 'exit 2' HUP INT TERM
prop(){
awk -v sec="$1" -v key="$2" '
        /^[ \t]*\[/ { cur = $0; gsub(/^[ \t]*\[|\][ \t]*$/, "", cur); next }
        cur == sec && match($0, "^[ \t]*" key "[ \t]*=") {
            val = substr($0, RLENGTH + 1); gsub(/^[ \t]+|[ \t]+$/, "", val); found = 1
        }
        END { if (found) print val }' "$unit_file"
}
set --
for pair in Unit:StartLimitIntervalSec Unit:StartLimitBurst Service:Restart Service:RestartPreventExitStatus;do
value=$(prop "${pair%%:*}" "${pair#*:}")
[ -z "$value" ]||set -- "$@" -p "${pair#*:}=$value"
done
echo "238: the unit's settings: $*" >&2
burst=$(prop Unit StartLimitBurst)
burst=${burst:-5}
case $burst in ''|*[!0-9]*)harness "StartLimitBurst [$burst] is no whole number";esac
[ "$burst" -le 100 ]||harness "StartLimitBurst $burst is over 100: the outage would not fit a bounded run"
fails=$((burst+1))
wait_s=$((30+3*fails))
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
systemd-run --user --quiet --unit "$stem" --on-calendar='*:*:0/10' \
--timer-property=AccuracySec=100ms -p Type=oneshot "$@" -p RestartSec=2s \
-- sh "$WORK/dump.sh" "$WORK/out" >"$WORK/run.err" 2>&1||harness "systemd-run of the timer and service failed: $(head -c 300 "$WORK/run.err")"
i=0
while [ "$i" -lt "$wait_s" ]&&[ ! -e "$WORK/out/ran-after" ];do
i=$((i+1))
sleep 1
done
runs=$(wc -l <"$WORK/out/starts" 2>/dev/null||echo 0)
[ "$runs" -ge 3 ]||harness "the timer started the stand-in $runs time(s) in $wait_s s (want the success and two failures at least)"
[ -e "$WORK/out/ran-after" ]||check_failed "(1) after a run and $fails failures (StartLimitBurst $burst plus one), no later start ran the dump in $wait_s s: runs [$(tr '\n' ' ' <"$WORK/out/starts")], the service's Result [$(systemctl --user show -p Result --value "$stem.service" 2>/dev/null)]"
t2=$(sed -n 's/^2 //p' "$WORK/out/starts")
t3=$(sed -n 's/^3 //p' "$WORK/out/starts")
gap=$((t3-t2))
[ "$gap" -ge 1500 ]&&[ "$gap" -le 5000 ]||check_failed "(2) the third run came $gap ms after the second (want 2-5 s: a retry, not the next tick)"
systemctl --user stop "$stem.timer" "$stem.service" >/dev/null 2>&1||true
for code in 3 4;do
systemd-run --user --quiet --unit "$stem-x$code" -p Type=oneshot "$@" -p RestartSec=2s \
-- sh "$WORK/dump.sh" "$WORK/x$code" "$code" >"$WORK/run$code.err" 2>&1||true
done
sleep 7
for code in 3 4;do
got=$(wc -l <"$WORK/x$code/starts" 2>/dev/null||echo 0)
[ "$got" -eq 1 ]||check_failed "(3) a run that exits $code ran $got time(s) in 7 s (want 1: never retried)"
done
if [ "$failures" -gt 0 ];then
echo "238: $failures check(s) failed" >&2
exit 1
fi
echo "238: one outage never skips later hourly dumps: a start after $fails failures runs, the retry stays, exit 3 and 4 are not retried"
