#!/bin/sh
# Journey j11, push-drain: folds 021 (owner push applied by running integrator
# without stopping another source's gate; same-source push waits and merges on
# landing; nothing halts).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=j11
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"
jn_init_herdr_world j11 bb_j11_push j11p psql git jq od bash sed grep
integrate_pid="" section=021
cleanup() {
    : >"$WORK/release-alpha" 2>/dev/null || true
    : >"$WORK/release-beta2" 2>/dev/null || true
    for held in "$WORK"/gate-alpha.pid "$WORK"/gate-beta2.pid; do
        [ -s "$held" ] || continue
        held_pid=$(cat "$held")
        tr '\0' ' ' <"/proc/$held_pid/cmdline" 2>/dev/null | grep -qF "$WORK/fake-gate.sh" && kill "$held_pid" 2>/dev/null || true
    done
    bb_scenario_kill_pid "$integrate_pid"
    bb_scenario_kill_pid "$loop_pid"
    herdr_cleanup
    bb_scenario_database_drop
    bb_rm_tree "$WORK"
}
finish() {
    bb_finish_begin
    if [ "$rc" -ne 0 ]; then
        echo "j11: ended in section $section" >&2
        jn_dump_tail "j11: [021] the loop's last lines" "$WORK/loop.log" 10
        jn_dump_tail "j11: [021] the integrator's last lines" "$WORK/integrate.log" 15
        [ ! -s "$WORK/judged.log" ] || { echo "j11: [021] judged.log:" >&2; cat "$WORK/judged.log" >&2; }
        if [ -n "$database_made" ]; then
            echo "j11: [021] control records:" >&2
            psql -d "$SPAWN_DB_NAME" -tA -c "select e.id, r ->> 'type', coalesce(r ->> 'id', ''),
                       coalesce(r ->> 'verdict', ''), left(coalesce(r ->> 'reason', ''), 120)
                from spawn_events e, lateral (select e.kind -> 'detail' -> 'record' as r) x
                where e.session_id = 'session_control'
                  and r ->> 'type' in ('task.gated', 'task.landed', 'mission.halted',
                                       'source.moved', 'source.push_requested', 'source.push_refused')
                order by e.session_seq" >&2 2>/dev/null || true
        fi
    fi
    cleanup
    jn_finish_exit "$rc" j11
}
trap finish EXIT
trap 'exit 130' INT TERM

journey_started=$(date +%s)
bb_scenario_database_create
repo=$WORK/repo.git sa=$WORK/sa.git sb=$WORK/sb.git
jn_seed_bares "$WORK/seed" "$repo" "$sa" "$sb"

gate=$WORK/gate
jn_make_stub_gate "$gate"
: >"$WORK/judged.log"

cat >"$WORK/fake-gate.sh" <<EOF
#!/bin/sh
name=other
for held in beta2 alpha; do
    git --git-dir="\$1" cat-file -e "\$3:\$held.txt" 2>/dev/null && { name=\$held; break; }
done
[ "\$name" = other ] || { echo \$\$ >'$WORK/gate-'\$name.pid.\$\$ && mv -f '$WORK/gate-'\$name.pid.\$\$ '$WORK/gate-'\$name.pid; }
printf '%s start %s %s %s\n' "\$(date +%s)" "\$name" "\$2" "\$3" >>'$WORK/judged.log'
echo "== candidate: build"
if [ "\$name" != other ]; then
    waited=0
    until [ -e '$WORK/release-'\$name ] || [ "\$waited" -ge 1200 ]; do sleep 0.5; waited=\$((waited + 1)); done
    rm -f '$WORK/gate-'\$name.pid
fi
echo "| build: ok"
printf '%s end %s %s %s\n' "\$(date +%s)" "\$name" "\$2" "\$3" >>'$WORK/judged.log'
printf '{"verdict":"accepted"}\n' >"\$SPAWN_GATE_VERDICT"
echo '{"verdict":"accepted"}'
EOF
chmod 755 "$WORK/fake-gate.sh"

jn_write_engine "$WORK/claude" <<'ENGINE'
name=${SPAWN_SESSION_ID#session_resident_} agent=agent_resident_$name
printf 'Welcome to Claude Code\n\n❯ '
pending=0 file=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in *"BB:WRITE "*) [ -n "$file" ] || file=${typed#*BB:WRITE }; file=${file%% *} ;; esac
  elif [ "$pending" = 1 ]; then
    if [ -n "$file" ]; then
      printf '%s was here\n' "$name" >"$file"
      turn_ends "wrote $file"
      wait_pushed "$BB_SOURCE" "$agent" "$file" 30
      line '"type":"user","message":{"role":"user","content":"report"}'
      sleep 2
      write_report "$file"
      file=
    fi
    turn_ends idle
    pending=0
  fi
done
ENGINE

cat >"$WORK/claude-wrapper" <<EOF
#!/bin/sh
case "\$SPAWN_SESSION_ID" in *alpha) BB_SOURCE='$sa' ;; *) BB_SOURCE='$sb' ;; esac
export BB_SOURCE
exec '$WORK/claude' "\$@"
EOF
chmod 755 "$WORK/claude-wrapper"

jn_clear_env
jn_export_loop_env "$repo" "$WORK/claude-wrapper" 0
mkdir -p "$WORK/integrator"
: >"$WORK/integrate.log"
jn_init_db_retry

log_tail() { tail -n 6 "$WORK/integrate.log" 2>/dev/null | tr '\n' ' '; }
main_of() { git --git-dir="$1" rev-parse main; }
integrator_alive() { [ -n "$integrate_pid" ] && kill -0 "$integrate_pid" 2>/dev/null; }
applied() {
    q "select coalesce(min(id), 0) from spawn_events where session_id = 'session_control'
          and kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'
          and kind -> 'detail' -> 'record' ->> 'request' = '$1'"
}
no_halt() {
    for m in "$mission_a" "$mission_b"; do
        [ -z "$(jn_halted "$m")" ] || fail "$1: mission $m halted: $(jn_halted "$m")"
    done
}
wait_state() {
    deadline=$(($(now) + $3))
    until [ "$(jn_task_state "$1")" = "$2" ]; do
        [ "$(now)" -lt "$deadline" ] || harness "$4: task #$1 did not reach $2 within $3 s (tasks: $(jn_tasks_line); integrate: $(log_tail))"
        integrator_alive || fail "$4: the integrator exited: $(log_tail)"
        sleep 1
    done
}
wait_gate() {
    jn_wait_for 180 0.5 grep -q " start $1 " "$WORK/judged.log" ||
        harness "$2: $1's gate did not start within 180 s (tasks: $(jn_tasks_line); integrate: $(log_tail))"
}
owner_push() {
    git -C "$WORK/owner" fetch -q origin main
    git -C "$WORK/owner" merge -q --ff-only origin/main
    printf '%s\n' "$1" >>"$WORK/owner/CONTRACT.md"
    git -C "$WORK/owner" add -A
    git -C "$WORK/owner" commit -qm "owner: $1"
    commit=$(git -C "$WORK/owner" rev-parse HEAD)
    status=0
    (cd "$WORK/owner" && "$SPAWN_BIN" mission push --source "$sb" --commit "$commit") >"$WORK/out.txt" 2>"$WORK/err.txt" || status=$?
    [ "$status" -eq 0 ] || fail "$2 \`spawn mission push --source <SB> --commit $commit\` exited $status: $(err | head -c 300)"
    request=$(jq -r '.request // empty' "$WORK/out.txt" 2>/dev/null || true)
    [ -n "$request" ] || fail "$2 \`spawn mission push\` printed no request: $(out | head -c 300)"
    assert_eq "$(jn_control_field "$request" type)" source.push_requested "$2 the record of request $request"
}
owner_pushes() {
    capture "$SPAWN_BIN" mission pushes --source "$sb" --commit "$commit"
    [ "$status" -eq 0 ] || fail "$1 \`spawn mission pushes --source <SB> --commit $commit\` exited $status: $(err | head -c 300)"
    pushed=$(jq -r --argjson r "$request" \
        'if length == 1 and .[0].request == $r then .[0].state else "rows \(map(.request))" end' \
        "$WORK/out.txt" 2>/dev/null) || fail "$1 \`spawn mission pushes\` printed no list: $(out | head -c 300)"
    pushed_outcome=$(jq -r '.[0].outcome.event_id // empty' "$WORK/out.txt")
}
wait_applied() { # <label> <fail_suffix>
    deadline=$(($(now) + 30))
    until [ "$(applied "$request")" -gt 0 ]; do
        [ "$(now)" -lt "$deadline" ] || fail "$1 the owner's push (request $request) was not applied within 30 s$2: SB's main is $(main_of "$sb") (integrate: $(log_tail))"
        no_halt "$1 while the owner's push waited"
        sleep 0.5
    done
}

for name in alpha beta; do jn_resident_add "$name" "Owns the 021 $name change."; done
mission_a=$(jn_mission_add_gated "021 A" "$sa" "$gate")
mission_b=$(jn_mission_add_gated "021 B" "$sb" "$gate")
assign() { jn_task_assign "$1" resident "$2" "Write $3. BB:WRITE $3"; }

start_loop
env -u SPAWN_TEST_DATABASE_URL SPAWN_GATE="$WORK/fake-gate.sh" SPAWN_GATE_MIN_FREE_GB=0 SPAWN_GATE_MIN_FREE_MEMORY_MB=1 \
    "$SPAWN_BIN" integrate --root "$WORK/integrator" >>"$WORK/integrate.log" 2>&1 &
integrate_pid=$!

echo "j11: [021 setup] beta's first task lands on SB; mission B has a baseline"
t_beta1=$(assign "$mission_b" beta beta1.txt)
wait_state "$t_beta1" landed 240 "setup"
[ "$(jn_baseline "$mission_b")" = "$(main_of "$sb")" ] || harness "mission B's baseline $(jn_baseline "$mission_b") is not SB's main $(main_of "$sb") after beta1 landed"
git clone -q "$sb" "$WORK/owner"

echo "j11: [021 (1)] another source's gate survives an owner push to SB"
t_alpha=$(assign "$mission_a" alpha alpha.txt)
wait_gate alpha "(1)"
alpha_pid=$(cat "$WORK/gate-alpha.pid") sb_before=$(main_of "$sb")
owner_push "the supply contract" "(1)"
wait_applied "(1)" ""
moved=$(applied "$request")
assert_eq "$(main_of "$sb")" "$commit" "(1) SB's main after the owner's landing"
jn_expect_fields "$moved" "(1) source.moved" source="$sb" from="$sb_before" to="$commit"
assert_eq "$(jn_baseline "$mission_b")" "$commit" "(1) mission B's baseline after the owner's landing"
kill -0 "$alpha_pid" 2>/dev/null || fail "(1) alpha's gate on SA (pid $alpha_pid) did not survive the owner's push to SB"
assert_eq "$(jn_gate_verdicts "$t_alpha")" "" "(1) alpha's gate records while its gate runs"
integrator_alive || fail "(1) the integrator is not running after the owner's push: $(log_tail)"
sleep 12
no_halt "(1) after the owner's landing"
kill -0 "$alpha_pid" 2>/dev/null || fail "(1) alpha's gate died after the owner's push to SB"
: >"$WORK/release-alpha"
wait_state "$t_alpha" landed 60 "(1)"
assert_eq "$(jn_gate_verdicts "$t_alpha")" accepted "(1) alpha's gate records"
assert_eq "$(grep -c " start alpha " "$WORK/judged.log" || true)" 1 "(1) alpha's gate runs"
no_halt "(1) after alpha landed"

echo "j11: [021 (2)] the same source (D1): the owner's push waits for beta2's gate, then lands on its landing"
t_beta2=$(assign "$mission_b" beta beta2.txt)
wait_gate beta2 "(2)"
first_base=$(grep " start beta2 " "$WORK/judged.log" | head -n 1 | cut -d' ' -f4)
owner_push "the supply contract, amended" "(2)"
waits="(request $request) waits for the judging in flight on its source"
deadline=$(($(now) + 300))
until grep -qF "$waits" "$WORK/integrate.log"; do
    [ "$(applied "$request")" -eq 0 ] || fail "(2) owner's push ($request) applied while beta2's gate ran on SB: SB's main is $(main_of "$sb"), judged $first_base"
    [ "$(now)" -lt "$deadline" ] || harness "(2) no pass said the owner's push ($request) waits within 300 s (integrate: $(log_tail))"
    integrator_alive || fail "(2) the integrator exited: $(log_tail)"
    no_halt "(2) while the owner's push waited"
    sleep 0.5
done
assert_eq "$(applied "$request")" 0 "(2) a source.moved for the owner's push while beta2's gate runs"
owner_pushes "(2) while beta2's gate runs"
assert_eq "$pushed" pending "(2) the owner's push in \`spawn mission pushes\` while it waits"
assert_eq "$pushed_outcome" "" "(2) the waiting push's outcome in \`spawn mission pushes\`"
assert_eq "$(main_of "$sb")" "$first_base" "(2) SB's main while beta2's gate runs (the main it judged)"
assert_eq "$(jn_gate_verdicts "$t_beta2")" "" "(2) beta2's gate records while its gate runs"
no_halt "(2) while beta2's gate runs"
integrator_alive || fail "(2) the integrator is not running after the owner's push: $(log_tail)"
: >"$WORK/release-beta2"
wait_state "$t_beta2" landed 120 "(2)"
assert_eq "$(jn_gate_verdicts "$t_beta2")" accepted "(2) beta2's gate records (never stale)"
assert_eq "$(grep -c " start beta2 " "$WORK/judged.log" || true)" 1 "(2) beta2's gate runs"
landing=$(jn_ctrl_field "$t_beta2" task.landed to)
[ -n "$landing" ] || fail "(2) beta2 is landed but no task.landed names it"
assert_eq "$(jn_ctrl_field "$t_beta2" task.landed from)" "$first_base" "(2) beta2 landed on the main its gate judged"
wait_applied "(2)" " of beta2's landing"
moved2=$(applied "$request")
owner_pushes "(2) after the owner's landing"
assert_eq "$pushed" applied "(2) the owner's push in \`spawn mission pushes\` once landed"
assert_eq "$pushed_outcome" "$moved2" "(2) the landed push's outcome in \`spawn mission pushes\` (its source.moved)"
jn_expect_fields "$moved2" "(2) source.moved" from="$landing" to="$(main_of "$sb")"
assert_eq "$(git --git-dir="$sb" rev-parse main^1)" "$landing" "(2) first parent of SB's main (beta2's landing)"
assert_eq "$(git --git-dir="$sb" rev-parse main^2)" "$commit" "(2) second parent of SB's main (owner's second commit)"
git --git-dir="$sb" cat-file -e main:beta2.txt || fail "(2) SB's main does not hold beta2.txt"
assert_eq "$(jn_baseline "$mission_b")" "$(main_of "$sb")" "(2) mission B's baseline after the owner's landing"
assert_eq "$(grep -cF "$waits" "$WORK/integrate.log" || true)" 1 "(2) the owner's push said to wait"
sleep 12
no_halt "(2) after the owner's landing"
integrator_alive || fail "(2) the integrator is not running at the end: $(log_tail)"

echo "j11: [021] owner pushes applied by running integrator ($(($(date +%s) - journey_started)) s)"
echo "j11: the journey took $(($(now) - journey_started)) s"
exit 0
