#!/usr/bin/env bash
# Contract suite for deploy/on-landing.sh (#54) against a fake live directory
# and real spawn binary on a throwaway PG database (preserves >= 87 ok lines
# and final 'on-landing: all cases pass' for rsi/scenarios/check-on-landing.sh).
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
PROG=test-on-landing
# shellcheck source=deploy/backup/lib.sh
. "$repo/deploy/backup/lib.sh"
# shellcheck source=deploy/test-common.sh
. "$repo/deploy/test-common.sh"

spawn_bin=${SPAWN_BIN:-${CARGO_TARGET_DIR:-$repo/target}/debug/spawn}
[ -x "$spawn_bin" ] || die "no spawn build at $spawn_bin"
test_url_file=${SPAWN_DEPLOY_TEST_URL_FILE:-$HOME/.config/spawn/test-database.url}
[ -f "$test_url_file" ] || die "no $test_url_file"
test_url=$(cat "$test_url_file")
case $test_url in *:15433/*) die "test URL names live port 15433" ;; esac
db=spawn_on_landing_test_$$_$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')
live_url=${test_url%/*}/$db

scratch=$(mktemp -d "${TMPDIR:-/tmp}/spawn-on-landing-test.XXXXXX")
real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
fake_home=$scratch/home; live=$scratch/live; mkdir -p "$fake_home"
export HOME=$fake_home XDG_CACHE_HOME=$fake_home/.cache XDG_CONFIG_HOME=$fake_home/.config XDG_DATA_HOME=$fake_home/.local/share
guard_home() { guard_scratch_home "$scratch" "$real_home" HOME live XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME; }
guard_home

cleanup() {
  with_db "$test_url" psql -XAtq -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null 2>&1 || true
  rm_tree "$scratch"
}
trap cleanup EXIT
with_db "$test_url" psql -XAtq -v ON_ERROR_STOP=1 -c "CREATE DATABASE $db" >/dev/null

missions=$live/missions/spawn.git
mkdir -p "$live/bin" "$live/controllers" "$scratch/ws/nightly" "$scratch/scenarios"
printf 'SPAWN_DATABASE_URL=%q\nSPAWN_WORKSPACE_ROOT=%q\n' "$live_url" "$scratch/ws" >"$live/spawn.env"
chmod 600 "$live/spawn.env"
ln -s "$spawn_bin" "$live/bin/spawn"
spawn_live() { (set -a && . "$live/spawn.env" && set +a && "$live/bin/spawn" "$@"); }
spawn_live init-db >/dev/null
sql() { with_db "$live_url" psql -XAtq -v ON_ERROR_STOP=1 -c "$1"; }

work=$scratch/work; git init -q -b main "$work"; mkdir -p "$work/deploy"
cat >"$work/deploy/deploy.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
live=$SPAWN_LIVE; head=$(git rev-parse HEAD)
spawn() { "$live/bin/spawn" "$@"; }
hold=$(spawn mission landing --source "$live/missions/spawn.git" | jq -c '.hold')
echo "deploy $* at $head in $PWD, hold $hold" >>"$FAKE_LOG"
case ${FAKE_DEPLOY-} in
  kill) kill -KILL "$PPID"; kill -KILL $$ ;;
  fail) spawn mission deployed --head "$head" --ok false --by landing --reason "the stand-in failed" >/dev/null
        spawn mission release --source "$live/missions/spawn.git" >/dev/null; exit 1 ;;
esac
ln -sfn "spawn-$head" "$live/controllers/spawn"
spawn mission deployed --head "$head" --ok true --by landing --reason "" >/dev/null
spawn mission release --source "$live/missions/spawn.git" >/dev/null
EOF
commit_work() { echo "$1" >"$work/value"; git -C "$work" add -A; git -C "$work" -c user.name=t -c user.email=t@l commit -qm "$1"; git -C "$work" push -q "$missions" HEAD:refs/heads/main; git -C "$work" rev-parse HEAD; }
owner_commit() { local m; m=$(git -C "$work" -c user.name=t -c user.email=t@l commit-tree -p HEAD -m "$1" "HEAD^{tree}"); git -C "$work" push -q "$missions" "$m:refs/spawn-owner/$m"; printf '%s\n' "$m"; }

git init -q --bare -b main "$missions"
c0=$(commit_work "live commit"); ln -s "spawn-$c0" "$live/controllers/spawn"
mission=$(spawn_live mission add --text "test-on-landing" --source "$missions" | jq -r '.mission')
spawn_live mission configure --id "$mission" --accept gate --gate "$scratch/scenarios" >/dev/null
land() { local t; t=$(spawn_live task assign --mission "$mission" --kind ephemeral --worker w --brief "landed $1" | jq -r '.task'); sql "select spawn_control_record(jsonb_build_object('type','task.landed','id',$t,'from','$c0','to','$1'))" >/dev/null; }
sql "select spawn_control_record(jsonb_build_object('type','source.moved','source','$missions','from','$c0','to','$c0'))" >/dev/null
judged() { local t; t=$(spawn_live task assign --mission "$mission" --kind ephemeral --worker w --brief judged | jq -r '.task'); sql "update mission_tasks set state='$1' where id=$t" >/dev/null; printf '%s\n' "$t"; }
unjudge() { sql "update mission_tasks set state='landed' where id=$1" >/dev/null; }
judging() { spawn_live mission landing --source "$missions" | jq -r '.judging'; }

export FAKE_LOG=$scratch/deploys.log; : >"$FAKE_LOG"
unset SPAWN_DEPLOY_QUIET_SECS SPAWN_DEPLOY_MAX_WAIT_SECS SPAWN_DEPLOY_RETRY_SECS SPAWN_DEPLOY_HOLD_SECS SPAWN_SOURCE_HOLD_SECS
tick() { guard_home; out=$scratch/tick.out; status=0; env SPAWN_LIVE="$live" "$@" bash "$repo/deploy/on-landing.sh" >"$out" 2>&1 || status=$?; }
deploys() { wc -l <"$FAKE_LOG"; }
live_commit() { readlink "$live/controllers/spawn"; }
holds() { spawn_live mission landing --source "$missions" | jq -c '.hold'; }
requests_pending() { spawn_live mission landing --source "$missions" | jq -c '[.owner_requests[].request]'; }
finished() { sql "select r->>'ok'||' '||(r->>'by')||' '||(r->>'head')||' '||(r->>'reason') from (select kind->'detail'->'record' as r, session_seq from spawn_events where session_id='session_control' and kind->'detail'->'record'->>'type'='deploy.finished') d order by session_seq"; }
take_lock() { flock -o "$1" sleep "${2:-30}" & holder=$!; for _ in $(seq 10); do flock -n "$1" true || return 0; sleep 0.2; done; exit 2; }
drop_lock() { kill "$holder" 2>/dev/null || true; wait "$holder" 2>/dev/null || true; }

# 1. Live at main & unlanded main
tick; assert_eq "live rc=0" "$status" "0"; assert_eq "live deploys=0" "$(deploys)" "0"; assert_grep "says live" "live at main $c0" "$out"
tick; check "said once" [ ! -s "$out" ]
c1=$(commit_work "unlanded"); tick; assert_eq "unlanded deploys=0" "$(deploys)" "0"; assert_grep "says no landing" "main $c1 has no gate-accepted landing in the store" "$out"

# 2. Debounce & default 60s quiet spell
land "$c1"; landed_s=$(date +%s); pending=$(judged reported)
assert_eq "judging=1" "$(judging)" "1"
tick SPAWN_DEPLOY_QUIET_SECS=600
assert_eq "quiet waits" "$(deploys)" "0"
assert_grep "waits landed" "main $c1 waits: landed" "$out"
assert_grep "names judging" "and 1 task(s) of the source are judged or landing" "$out"
assert_grep "names 600s bound" "deployed after 600 s without a landing (SPAWN_DEPLOY_QUIET_SECS), at the latest 1800 s" "$out"
tick SPAWN_DEPLOY_QUIET_SECS=600; check "quiet said once" [ ! -s "$out" ]
tick; assert_eq "default quiet waits" "$(deploys)" "0"; assert_grep "default 60s" "deployed after 60 s without a landing (SPAWN_DEPLOY_QUIET_SECS), at the latest 1800 s" "$out"

# 3. Held source, owner landing requests (S23), pending deploy, red nightly
spawn_live mission hold --source "$missions" --reason "owner gate $c1" >/dev/null
tick SPAWN_DEPLOY_QUIET_SECS=1; assert_eq "held waits" "$(deploys)" "0"; assert_grep "names holder" "main $c1 waits: the source is held (owner gate $c1)" "$out"
spawn_live mission release --source "$missions" >/dev/null

held=$(sql "select spawn_source_push_request('$missions','$c1','refs/spawn-owner/$c1')")
o1=$(owner_commit "o1"); o2=$(owner_commit "o2")
first=$(sql "select spawn_source_push_request('$missions','$o1','refs/spawn-owner/$o1')")
second=$(sql "select spawn_source_push_request('$missions','$o2','refs/spawn-owner/$o2')")
sleep 2; tick SPAWN_DEPLOY_QUIET_SECS=1
assert_eq "S23 waits" "$(deploys)" "0"
assert_grep "S23 names oldest request" "main $c1 waits: the owner's landing request $first ($o1)" "$out"
assert_not_grep "S23 skips held commit request" "landing request $held " "$out"
tick SPAWN_DEPLOY_QUIET_SECS=1; check "S23 said once" [ ! -s "$out" ]
sql "select spawn_integrator_record(jsonb_build_object('type','source.push_refused','request',$first,'reason','refused'))" >/dev/null
tick SPAWN_DEPLOY_QUIET_SECS=1; assert_grep "S23 next request" "main $c1 waits: the owner's landing request $second ($o2)" "$out"; assert_eq "S23 still 0" "$(deploys)" "0"
sql "select spawn_integrator_record(jsonb_build_object('type','source.push_refused','request',$second,'reason','refused'))" >/dev/null
assert_eq "S23 held still pending" "$(requests_pending)" "[$held]"
echo "s23 $c1" >"$live/deploy.pending"; tick SPAWN_DEPLOY_QUIET_SECS=1; assert_grep "S23 past held to pending" "main $c1 waits: a deploy is pending" "$out"; rm "$live/deploy.pending"
sql "select spawn_integrator_record(jsonb_build_object('type','source.moved','source','$missions','from','$c0','to','$c1','request',$held,'by','human'))" >/dev/null
assert_eq "S23 no requests left" "$(requests_pending)" "[]"

echo "$c0 $c1" >"$live/deploy.pending"; tick SPAWN_DEPLOY_QUIET_SECS=1; assert_eq "pending deploys=0" "$(deploys)" "0"; assert_grep "says pending" "main $c1 waits: a deploy is pending ($c0 $c1)" "$out"; rm "$live/deploy.pending"

for row in \
  "red|{\"v\":1,\"state\":\"red\",\"failed\":[\"023\"],\"red_since\":\"$c0\"}|main $c1 waits: the nightly is red since $c0 (failed: 023)" \
  "skipped-red|{\"v\":1,\"state\":\"skipped\",\"failed\":[\"023\"],\"red_since\":\"$c0\"}|" \
  "bad-json|not json|does not read as JSON" \
  "array-json|[]|"; do
  IFS='|' read -r lbl body want <<<"$row"
  printf '%s\n' "$body" >"$scratch/ws/nightly/spawn.json"
  tick SPAWN_DEPLOY_QUIET_SECS=1
  assert_eq "nightly $lbl blocks" "$(deploys)" "0"
  [ -z "$want" ] || assert_grep "nightly $lbl msg" "$want" "$out"
done
printf '{"v":1,"state":"green","failed":[],"red_since":null}\n' >"$scratch/ws/nightly/spawn.json"

# 4. Past default 60s quiet spell, off switch, deploy.lock, on-landing.lock, bad bound
assert_eq "still judging=1" "$(judging)" "1"
while [ $(($(date +%s) - landed_s)) -lt 62 ]; do sleep 1; done
take_lock "$live/deploy.lock" 60; tick; drop_lock
assert_eq "past quiet hits lock" "$(deploys)" "0"; assert_grep "lock msg" "main $c1 waits: another deploy holds $live/deploy.lock" "$out"

tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_ON_LANDING=0
assert_eq "off switch blocks" "$(deploys)" "0"; assert_grep "paused msg" "paused: SPAWN_DEPLOY_ON_LANDING=0" "$out"
tick SPAWN_DEPLOY_QUIET_SECS=x; check "bad bound refused" [ "$status" -ne 0 ]; assert_grep "bad bound msg" "must be a whole number of seconds" "$out"

take_lock "$live/on-landing.lock" 30; tick SPAWN_DEPLOY_QUIET_SECS=1; lrc=$status; lout=$(cat "$out"); drop_lock
assert_eq "on-landing.lock rc=0" "$lrc" "0"; assert_eq "on-landing.lock deploys=0" "$(deploys)" "0"; check "on-landing.lock silent" [ -z "$lout" ]; assert_eq "on-landing.lock no hold" "$(holds)" "null"

# 5. Deploy c1, max-wait burst c2/c3, retry bound c4, killed tick c5
tick SPAWN_DEPLOY_QUIET_SECS=1
assert_eq "c1 deployed rc=0" "$status" "0"; assert_grep "default 3600s hold" ", at most 3600 s)" "$out"; assert_eq "deploys=1" "$(deploys)" "1"
assert_grep "deploy --main logged" "deploy --main at $c1 in $live/deploy-checkout, hold {" "$FAKE_LOG"
assert_grep "hold reason" "\"reason\":\"deploy-on-landing $c1\"" "$FAKE_LOG"
assert_eq "live at c1" "$(live_commit)" "spawn-$c1"; assert_eq "hold released" "$(holds)" "null"
tick SPAWN_DEPLOY_QUIET_SECS=1; assert_eq "next tick no-op" "$(deploys)" "1"

c2=$(commit_work "burst1"); land "$c2"; sleep 2; c3=$(commit_work "burst2"); land "$c3"
tick SPAWN_DEPLOY_QUIET_SECS=600; assert_eq "inside max wait" "$(deploys)" "1"
tick SPAWN_DEPLOY_QUIET_SECS=600 SPAWN_DEPLOY_MAX_WAIT_SECS=2 SPAWN_DEPLOY_HOLD_SECS=120
assert_eq "past max wait deploys" "$(deploys)" "2"; assert_grep "custom 120s hold" ", at most 120 s)" "$out"; assert_eq "live at c3" "$(live_commit)" "spawn-$c3"

c4=$(commit_work "fail"); land "$c4"; sleep 1.2
tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1 FAKE_DEPLOY=fail
check "failed deploy nonzero" [ "$status" -ne 0 ]; assert_eq "deploys=3" "$(deploys)" "3"
assert_eq "failure recorded" "$(finished | tail -n 1)" "false landing $c4 the stand-in failed"
tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1
assert_eq "waits inside retry bound" "$(deploys)" "3"; assert_grep "default 1800s retry" "tried again 1800 s after it (SPAWN_DEPLOY_RETRY_SECS)" "$out"
tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1 SPAWN_DEPLOY_RETRY_SECS=1234
assert_grep "custom retry bound" "tried again 1234 s after it (SPAWN_DEPLOY_RETRY_SECS)" "$out"
fev=$(spawn_live mission landing --source "$missions" | jq -er '.last_deploy.event')
sql "update spawn_events set recorded_at_ms=(extract(epoch from clock_timestamp())*1000)::bigint - 1790*1000 where id=$fev" >/dev/null
tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1; assert_eq "1790s still waits" "$(deploys)" "3"
sql "update spawn_events set recorded_at_ms=(extract(epoch from clock_timestamp())*1000)::bigint - 1810*1000 where id=$fev" >/dev/null
tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1; assert_eq "1810s retries" "$(deploys)" "4"; assert_eq "live at c4" "$(live_commit)" "spawn-$c4"

c5=$(commit_work "killed"); land "$c5"; sleep 1.2
tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1 FAKE_DEPLOY=kill
assert_eq "killed 137" "$status" "137"; assert_eq "stale hold left" "$(holds | jq -r .reason)" "deploy-on-landing $c5"
assert_eq "hold bound 3600000ms" "$(sql "select expires_ms - held_at_ms from mission_source_holds")" "3600000"
assert_eq "still at c4" "$(live_commit)" "spawn-$c4"
tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1
assert_grep "releases stale hold" "its tick or deploy was killed before it could" "$out"; assert_eq "live at c5" "$(live_commit)" "spawn-$c5"; assert_eq "hold gone" "$(holds)" "null"
spawn_live mission hold --source "$missions" --reason "owner gate $c5" >/dev/null; tick
assert_eq "owner hold kept" "$(holds | jq -r .reason)" "owner gate $c5"
spawn_live mission release --source "$missions" >/dev/null

# 6. Nothing judged deploys at once (160), no-judging fallback, pre-deploy failure & non-clone checkout
unjudge "$pending"; assert_eq "judging=0" "$(judging)" "0"
c8=$(commit_work "zero-judging"); land "$c8"; before=$(deploys)
tick SPAWN_DEPLOY_QUIET_SECS=600
assert_eq "deploys at once rc=0" "$status" "0"; assert_eq "deploys++" "$(deploys)" "$((before + 1))"; assert_eq "live c8" "$(live_commit)" "spawn-$c8"; assert_grep "0 judged msg" "; 0 judged or landing" "$out"
for st in accepted landing; do
  p=$(judged "$st"); c9=$(commit_work "s-$st"); land "$c9"; tick SPAWN_DEPLOY_QUIET_SECS=600
  assert_grep "$st keeps quiet" "main $c9 waits: landed" "$out"
  unjudge "$p"; tick SPAWN_DEPLOY_QUIET_SECS=600; assert_eq "$st unjudged deploys" "$(live_commit)" "spawn-$c9"
done

nojudg=$scratch/spawn-nj
mk_exec "$nojudg" "#!/usr/bin/env bash
if [ \"\${1-}\" = mission ] && [ \"\${2-}\" = landing ]; then \"$spawn_bin\" \"\$@\" | jq -c 'del(.judging)'; exit \"\${PIPESTATUS[0]}\"; fi
exec \"$spawn_bin\" \"\$@\""
ln -sfn "$nojudg" "$live/bin/spawn"
c10=$(commit_work "nojudging"); land "$c10"; tick SPAWN_DEPLOY_QUIET_SECS=600
assert_grep "missing judging waits" "main $c10 waits: landed" "$out"; assert_grep "missing judging reads 1" "and 1 task(s) of the source are judged or landing" "$out"
ln -sfn "$spawn_bin" "$live/bin/spawn"; tick SPAWN_DEPLOY_QUIET_SECS=600; assert_eq "restored judging deploys" "$(live_commit)" "spawn-$c10"

mkdir -p "$work/web"; echo "lockfileVersion: '9.0'" >"$work/web/pnpm-lock.yaml"
c6=$(commit_work "lockfile"); land "$c6"; sleep 1.2
nopnpm=$scratch/nopnpm; mkdir -p "$nopnpm"
for t in bash git jq flock true cat sed head tr mv rm cmp readlink basename dirname env mkdir wc sleep grep cut ls; do ln -sf "$(type -P "$t")" "$nopnpm/$t"; done
before=$(deploys); tick PATH="$nopnpm" SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1
check "missing pnpm fails" [ "$status" -ne 0 ]; assert_eq "deploy.sh not run" "$(deploys)" "$before"
assert_eq "pnpm fail recorded" "$(finished | tail -n 1)" "false landing $c6 pnpm is not on PATH: the UI's dependencies for $c6 cannot be installed"
assert_eq "pnpm fail released hold" "$(holds)" "null"

c7=$(commit_work "nonclone"); land "$c7"; sleep 1.2
mv "$live/deploy-checkout" "$scratch/co-aside"; mkdir "$live/deploy-checkout"; echo mine >"$live/deploy-checkout/owners-file"
before=$(deploys); tick SPAWN_DEPLOY_QUIET_SECS=1 SPAWN_DEPLOY_MAX_WAIT_SECS=1
check "non-clone fails" [ "$status" -ne 0 ]; assert_eq "owners-file intact" "$(cat "$live/deploy-checkout/owners-file")" "mine"
assert_eq "non-clone deploys unchanged" "$(deploys)" "$before"
assert_grep "non-clone recorded" "false landing $c7 $live/deploy-checkout is there but is no clone" <(finished | tail -n 1)

# 7. Home guard & SPAWN_LIVE required
for lbl in "real HOME" "real live" "empty HOME"; do
  rc=0
  (
    case "$lbl" in
      "real HOME") HOME=$real_home ;;
      "real live") live=$real_home/.local/share/spawn-rsi ;;
      "empty HOME") HOME="" ;;
    esac
    guard_home
  ) 2>/dev/null || rc=$?
  assert_eq "guard refuses $lbl" "$rc" "2"
done
rc=0; env -u SPAWN_LIVE bash "$repo/deploy/on-landing.sh" >"$scratch/nolive.out" 2>&1 || rc=$?
assert_eq "unset SPAWN_LIVE rc=2" "$rc" "2"; assert_grep "unset SPAWN_LIVE msg" "SPAWN_LIVE is not set" "$scratch/nolive.out"

echo
if [ "$failures" -eq 0 ]; then
  echo "on-landing: all cases pass"
else
  echo "on-landing: $failures case(s) failed"
  exit 1
fi
