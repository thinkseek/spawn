#!/usr/bin/env bash
# Contract tests for scripts/rsi/nightly.sh against a stub gate and real DB:
# green, red/alert dedup, busy skip, harness vs regression, flaky clear, main
# host-fault, noroom, stale alert (--stale & consecutive skips), signal stop,
# lock contention, secret non-leakage, gate.sh phrasing sync, read-only
# controller cleanup, and `# rsi: task-only` handling.
set -uo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
: "${SPAWN_TEST_DATABASE_URL:?test-nightly needs SPAWN_TEST_DATABASE_URL}"
: "${SPAWN_BIN:?test-nightly needs SPAWN_BIN}"
spawn_bin=$(readlink -f "$SPAWN_BIN")
fails=0; oks=0
check() { local w=$1; shift; if "$@"; then echo "ok   $w"; oks=$((oks + 1)); else echo "FAIL $w"; fails=$((fails + 1)); fi; }

scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-nightly.XXXXXX")
real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
export HOME=$scratch/home
case $HOME/ in "${real_home:-/nonexistent}"/*) echo "test-nightly: refused: HOME in real home" >&2; rmdir "$scratch"; exit 2 ;; esac
mkdir -p "$HOME"

# shellcheck source=scripts/pg-url.sh
. "$here/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL" || { echo "invalid SPAWN_TEST_DATABASE_URL" >&2; exit 2; }
db="nightly_test_$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
made=""
cleanup() {
  [ -z "$made" ] || sh "$here/scripts/blackbox/scenario-db.sh" drop "$db" >/dev/null 2>&1 || true
  chmod -R u+w -- "$scratch" 2>/dev/null || true
  python3 -I -c 'import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$scratch" 2>/dev/null || true
}
trap cleanup EXIT
psql -X -q -d postgres -c "create database $db" >/dev/null || exit 2
made=1
url="$(pg_url_server "$SPAWN_TEST_DATABASE_URL")/$db"
SPAWN_DATABASE_URL="$url" "$spawn_bin" init-db >"$scratch/init-db.log" 2>&1 || { cat "$scratch/init-db.log" >&2; exit 2; }

live=$scratch/live; ctl=$live/controllers/spawn-abc
mkdir -p "$ctl/rsi/scenarios/nightly" "$ctl/deploy" "$scratch/ws" "$scratch/bin" "$scratch/behave"
ln -s spawn-abc "$live/controllers/spawn"
cp -a "$here/scripts" "$ctl/scripts"; cp "$here/deploy/gate-env.sh" "$ctl/deploy/"
printf 'crates/\n' >"$ctl/rsi/scenarios/protected"
printf '#!/bin/sh\ntrue\n' >"$ctl/rsi/scenarios/build"
printf '011.sh\n023.sh\n' >"$ctl/rsi/scenarios/serial"
printf '#!/bin/sh\necho gate-only\n' >"$ctl/rsi/scenarios/011.sh"
for n in 023 025; do printf '#!/bin/sh\n# nightly %s\nexit 0\n' "$n" >"$ctl/rsi/scenarios/nightly/$n.sh"; done

cat >"$ctl/scripts/rsi/gate.sh" <<'EOF'
#!/bin/sh
S=$(dirname "$HOME"); calls=$S/calls; dir=$4
name=$(cd "$dir" && ls ./*.sh | sed 's|^\./||' | tr '\n' ' ')
scenario=$(cd "$dir" && ls check-nightly-*.sh 2>/dev/null | head -n 1)
plain=${scenario#check-nightly-}; plain=${plain%-run.sh}.sh
{
  echo "call repo=$1 base=$2 candidate=$3 scripts=$name serial=$(tr '\n' ' ' <"$dir/serial")"
  echo "env jobs=${SPAWN_GATE_JOBS-} host=${SPAWN_GATE_HOST_JOBS-} unit=${NIGHTLY_UNIT_ONLY-} db=${SPAWN_DATABASE_URL:+set} pghost=${PGHOST:+set} pgpassword=${PGPASSWORD:+set}"
  case $dir/ in "$(dirname "$SPAWN_GATE_VERDICT")"/*) echo "verdict beside" ;; *) echo "verdict apart" ;; esac
  for i in 1 2 3; do flock -n "$HOME/.cache/spawn/gate-slots/slot.$i" true 2>/dev/null && echo "slot.$i free" || echo "slot.$i held"; done
} >>"$calls"
echo "gate (stub): $scenario on $3"
case $(cat "$S/behave/$plain" 2>/dev/null || echo pass) in
pass) printf '{"verdict":"accepted"}\n' >"$SPAWN_GATE_VERDICT" ;;
flaky) printf '{"verdict":"accepted","flakes":["%s"]}\n' "$scenario" >"$SPAWN_GATE_VERDICT" ;;
sleep) sleep 30; printf '{"verdict":"accepted"}\n' >"$SPAWN_GATE_VERDICT" ;;
fail) printf '{"verdict":"rejected","reason":"regression: %s must still pass"}\n' "$scenario" >"$SPAWN_GATE_VERDICT" ;;
main) printf '{"host_fault":true,"on":"main","scenario":"%s","reason":"main is red"}\n' "$scenario" >"$SPAWN_GATE_VERDICT"; exit 6 ;;
asserts | harness)
  e=2; [ "$(cat "$S/behave/$plain")" = asserts ] && e=1
  printf '{"v":1,"host_fault":true,"scenario":"%s","on":"candidate and base","runs":"%s, then %s on the candidate; %s, then %s on the base","reason":"failed twice"}\n' "$scenario" "$e" "$e" "$e" "$e" >"$SPAWN_GATE_VERDICT"; exit 6 ;;
noroom) printf '{"no_room":true,"check":"host scenario slot","reason":"no slot"}\n' >"$SPAWN_GATE_VERDICT"; exit 5 ;;
esac
EOF

repo=$live/missions/spawn.git; seed=$scratch/seed
git init -q --bare --initial-branch=main "$repo"
git init -q --initial-branch=main "$seed"
commit() { echo "$1" >>"$seed/log.txt"; git -C "$seed" add log.txt; git -C "$seed" -c user.name=t -c user.email=t@t commit -qm "$1"; git -C "$seed" push -q "$repo" HEAD:main; git -C "$seed" rev-parse HEAD; }

printf 'SPAWN_INTEGRATE_PID=1\0SPAWN_GATE_HOST_JOBS=3\0PATH=%s\0HOME=%s\0' "$scratch/bin:$PATH" "$scratch/home" >"$scratch/gate-env"
cat >"$scratch/bin/systemctl" <<'EOF'
#!/bin/sh
case "$*" in
*LastTriggerUSec*) [ -e "$NIGHTLY_TEST_SCRATCH/fired" ] && echo "Tue 2026-11-10 02:31:04 CST" ;;
*list-units*) [ -e "$NIGHTLY_TEST_SCRATCH/busy" ] && echo "spawn-gate-1-abc-0.service loaded active running spawn gate" ;;
esac
EOF
printf '#!/bin/sh\nexit 1\n' >"$scratch/bin/pgrep"
chmod +x "$scratch/bin/systemctl" "$scratch/bin/pgrep"

slots=$scratch/home/.cache/spawn/gate-slots; holder=""
busy_on() { mkdir -p "$slots" && chmod 700 "$slots"; : >>"$slots/slot.2"; touch "$scratch/busy"; flock "$slots/slot.2" sleep "${1:-600}" & holder=$!; sleep 0.3; }
busy_off() { [ -z "$holder" ] || { kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null; }; pkill -f "^sleep ${1:-600}\$" 2>/dev/null || true; holder=""; rm -f "$scratch/busy"; }

fact=$scratch/ws/nightly/spawn.json
nightly() {
  : >"$scratch/calls"
  HOME="$scratch/home" PATH="$scratch/bin:$PATH" SPAWN_LIVE="$live" SPAWN_WORKSPACE_ROOT="$scratch/ws" \
    SPAWN_GATE_ENV_FILE="$scratch/gate-env" NIGHTLY_TEST_SCRATCH="$scratch" NIGHTLY_UNIT_ONLY=1 SPAWN_DATABASE_URL="$url" \
    SPAWN_NIGHTLY_WAIT_SECS="${WAIT:-60}" SPAWN_NIGHTLY_POLL_SECS=1 SPAWN_NIGHTLY_SAMPLE_SECS=1 \
    SPAWN_NIGHTLY_LOCK_WAIT_SECS="${LOCKWAIT:-120}" \
    bash "$ctl/scripts/rsi/nightly.sh" spawn "$@" >"$scratch/out" 2>&1
}
stale_cmd() {
  HOME="$scratch/home" PATH="$scratch/bin:$PATH" SPAWN_LIVE="$live" SPAWN_WORKSPACE_ROOT="$scratch/ws" \
    NIGHTLY_TEST_SCRATCH="$scratch" SPAWN_DATABASE_URL="$url" bash "$ctl/scripts/rsi/nightly.sh" --stale spawn "$@"
}
field() { jq -r "$1" "$fact"; }
store() { psql -X -At -q -d "$db" -c "$1"; }
alerts_fired() { store "select count(*) from spawn_alerts where kind = 'nightly_red'"; }
stale_keys() { store "select coalesce(string_agg(key, ' '), '') from spawn_alerts where kind = 'nightly_stale' and state = 'open'"; }
open_key() { store "select coalesce(string_agg(key, ' '), '') from spawn_alerts where kind = 'nightly_red' and state = 'open'"; }

# 1. Green baseline & gate environment/slot invariants
m1=$(commit "one"); nightly
check "green exit 0 & state" [ $? -eq 0 ] && [ "$(field .state) $(field .main) $(field .last_green) $(field '.failed|length')" = "green $m1 $m1 0" ]
check "2 gates, serial, clean env, slots 2&3 held, verdict apart" bash -c '
  [ "$(grep -c "^call" "$1")" = 2 ] &&
  grep -qx "call repo=$2 base=$3 candidate=$3 scripts=check-nightly-023-run.sh  serial=check-nightly-023-run.sh " "$1" &&
  grep -qx "env jobs=1 host=3 unit= db= pghost= pgpassword=" "$1" &&
  [ "$(grep -c "^slot\.1 free" "$1") $(grep -c "^slot\.[23] held" "$1")" = "2 4" ] &&
  [ "$(grep -c "^verdict apart" "$1")" = 2 ]' _ "$scratch/calls" "$repo" "$m1"
check "no alert on green" [ "$(alerts_fired)" = 0 ]

# 2. Red -> busy skip -> repeat red -> harness skip -> flaky clear -> main red -> noroom -> green
m2=$(commit "two: breaks 023"); echo asserts >"$scratch/behave/023.sh"; nightly
check "red state, alert keyed on m2, log kept" bash -c '[ "$1" = "red 023.sh $2 $3" ] && [ "$4" = "nightly_red:spawn:$2" ] && grep -q "check-nightly-023-run.sh on $2" "$5"' \
  _ "$(field .state) $(field '.failed|join(",")') $(field .red_since) $(field .last_green)" "$m2" "$m1" "$(open_key)" "$scratch/ws/nightly/spawn.023.sh.log"

busy_on; WAIT=1 nightly; busy_off
check "busy skip preserves red & single alert" [ "$(field .state) $(field .red_since) $(open_key) $(alerts_fired)" = "skipped $m2 nightly_red:spawn:$m2 1" ]

m3=$(commit "three"); echo fail >"$scratch/behave/023.sh"; nightly
check "same red keeps red_since & no second alert" [ "$(field .state) $(field .red_since) $(alerts_fired)" = "red $m2 1" ]

echo harness >"$scratch/behave/025.sh"; nightly
check "harness skipped beside red" [ "$(field .state) $(field '.failed|join(",")') $(field '.skipped|join(",")')" = "red 023.sh 025.sh" ]
rm -f "$scratch/behave/025.sh"

echo flaky >"$scratch/behave/023.sh"; nightly
check "flaky clears alert & advances last_green" [ "$(field .state) $(field '.flaky|join(",")') $(field .last_green) $(open_key)" = "flaky 023.sh $m3 " ]

m4=$(commit "four"); echo main >"$scratch/behave/025.sh"; echo pass >"$scratch/behave/023.sh"; nightly
check "main host fault opens new red alert" [ "$(field .state) $(field '.failed|join(",")') $(open_key)" = "red 025.sh nightly_red:spawn:$m4" ]

echo noroom >"$scratch/behave/025.sh"; nightly
check "noroom skips & keeps alert open" bash -c '[ "$1" = "skipped 025.sh" ] && grep -q "exited 5" <<<"$2" && [ "$3" = "nightly_red:spawn:$4" ]' _ "$(field .state) $(field '.skipped|join(",")')" "$(field .reason)" "$(open_key)" "$m4"

rm -f "$scratch/behave/025.sh"; nightly
check "green again clears alert & red_since" [ "$(field .state) $(field .red_since) $(alerts_fired) $(open_key)" = "green null 2 " ]

# 3. Busy host, consecutive stale alert, drain, --stale, signal stop, lock contention
busy_on; WAIT=2 nightly
check "1st busy skip: no stale alert" [ "$(field .state) $(field .skipped_runs) $(stale_keys)" = "skipped 1 " ]
judged=$(field .judged_at); WAIT=1 nightly; busy_off
check "2nd busy skip fires nightly_stale" [ "$(field .skipped_runs) $(stale_keys)" = "2 nightly_stale:spawn:$judged" ]

busy_on 3; WAIT=30 nightly; busy_off 3
check "host drain clears stale & resets skipped_runs" [ "$(field .state) $(field .skipped_runs) $(stale_keys)" = "green 0 " ]

jq '.at = (.at - 100000000)' "$fact" >"$fact.old" && mv "$fact.old" "$fact"
stale_cmd >"$scratch/out" 2>&1
check "--stale fires alert on old fact" [ "$(stale_keys)" = "nightly_stale:spawn:$(field .judged_at)" ]
exec 7>>"$scratch/ws/nightly/.spawn.lock"; flock 7
stale_cmd >"$scratch/out.locked" 2>&1
exec 7>&-
check "--stale skips when lock held" grep -q 'another nightly of spawn runs' "$scratch/out.locked"
nightly; check "judging run clears --stale" [ "$(stale_keys)" = "" ]

mv "$fact" "$fact.kept"; touch "$scratch/fired"
stale_cmd >"$scratch/out" 2>&1
check "--stale with no fact uses :never" [ "$(stale_keys)" = "nightly_stale:spawn:never" ]
rm -f "$scratch/fired"; mv "$fact.kept" "$fact"; nightly

echo sleep >"$scratch/behave/023.sh"; : >"$scratch/calls"
HOME="$scratch/home" PATH="$scratch/bin:$PATH" SPAWN_LIVE="$live" SPAWN_WORKSPACE_ROOT="$scratch/ws" \
  SPAWN_GATE_ENV_FILE="$scratch/gate-env" NIGHTLY_TEST_SCRATCH="$scratch" SPAWN_DATABASE_URL="$url" \
  SPAWN_NIGHTLY_SAMPLE_SECS=1 setsid bash "$ctl/scripts/rsi/nightly.sh" spawn >"$scratch/out" 2>&1 &
stopped=$!
for _ in $(seq 1 100); do grep -q '^call' "$scratch/calls" && break; sleep 0.1; done
kill -TERM -- "-$stopped" 2>/dev/null; wait "$stopped" 2>/dev/null
check "SIGTERM records stopped & cleans workdir" bash -c '[ "$(jq -r .state "$1")" = skipped ] && jq -r .reason "$1" | grep -q "stopped by a signal" && ! ls -d "$2"/.run-spawn.* 2>/dev/null | grep -q .' _ "$fact" "$scratch/ws/nightly"
rm -f "$scratch/behave/023.sh"; nightly

exec 7>>"$scratch/ws/nightly/.spawn.lock"; flock 7; before=$(field .at); LOCKWAIT=1 nightly; exec 7>&-
check "lock held skips run & leaves fact untouched" bash -c 'grep -q "another nightly of spawn runs" "$1" && [ "$2" = "$3" ]' _ "$scratch/out" "$(field .at)" "$before"

# 4. No secret leakage, gate.sh wording parity, read-only controller, task-only scenarios
pg_url_parse "$SPAWN_TEST_DATABASE_URL"
check "no password or URL in logs/facts" bash -c '! grep -rqF -- "$1" "$2" "$3" && ! grep -rq "postgres://" "$2" "$3"' _ "${pg_url_password:-no-pw}" "$scratch/out" "$scratch/ws/nightly"

said=$(grep -F '>"$job/runs"' "$here/scripts/rsi/gate.sh" | grep -F '$on_base2' | sed -n 's/^ *printf .%s\\n. "\(.*\)" >"$job\/runs"$/\1/p' | sed 's/\$run_status/1/; s/\$again/1/; s/\$on_base2/1/; s/\$on_base/1/')
read_words=$(grep -o '\[ "$runs" = "[^"]*" \]' "$here/scripts/rsi/nightly.sh" | sed 's/^\[ "$runs" = "//; s/" \]$//')
check "gate.sh & nightly.sh runs wording match" test -n "$said" -a "$said" = "$read_words"

mkdir -p "$ctl/deploy/ro"; printf 'x\n' >"$ctl/deploy/ro/file"; chmod -R a-w "$ctl/deploy"
nightly
check "read-only controller cleans workdir" bash -c '[ $? -eq 0 ] && ! grep -q "cannot remove" "$1" && ! ls -d "$2"/.run-spawn.* 2>/dev/null | grep -q .' _ "$scratch/out" "$scratch/ws/nightly"
chmod -R u+w "$ctl/deploy"

printf '#!/bin/sh\n# rsi: task-only\nexit 1\n' >"$ctl/rsi/scenarios/nightly/029.sh"
nightly
check "task-only skipped without calling gate; night still green" bash -c \
  'jq -e ".skipped | index(\"029.sh\") != null" "$1" >/dev/null && [ "$(jq -r .state "$1")" = green ] && [ "$(grep -c "^call" "$2")" = 2 ]' _ "$fact" "$scratch/calls"
mv "$ctl/rsi/scenarios/nightly/023.sh" "$scratch/023.bak"; mv "$ctl/rsi/scenarios/nightly/025.sh" "$scratch/025.bak"
nightly
check "all-task-only night is skipped (not fake-green)" [ "$(field .state) $(field .skipped_runs)" = "skipped 1" ] && [ ! -s "$scratch/calls" ]

echo "test-nightly: $oks ok, $fails FAIL"
[ "$fails" -eq 0 ]
