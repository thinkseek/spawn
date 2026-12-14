#!/bin/sh
# Journey j02, lands: folds 009 (N=3 parallel + N=1 serial workers), 010 (report
# vs slow checkpoint), 014 (first-parent landing messages, trees, reachable checkpoints),
# and 004 (remote pushed branches, stale lagging push, re-push, ignoring unpushed mount).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=j02
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"
jn_init_herdr_world j02 bb_j02_lands j02 psql git jq od bash sed
DB004="bb_j02_pushed_$run"
s004_pid=""
cleanup() {
    bb_scenario_kill_pid "$loop_pid"
    bb_scenario_kill_pid "$s004_pid"
    herdr_cleanup
    bb_scenario_database_drop
    [ -z "$s004_pid" ] || sh "$controller/scripts/blackbox/scenario-db.sh" drop "$DB004" >/dev/null 2>&1 || true
    bb_rm_tree "$WORK"
}
finish() {
    bb_finish_begin
    if [ "$rc" -ne 0 ]; then
        jn_dump_tail "j02: loop.log" "$WORK/loop.log" 15
        jn_dump_tail "j02: integrate.log" "$WORK/integrate.log" 15
        jn_dump_gate_records "j02: gate verdicts"
    fi
    cleanup
    jn_finish_exit "$rc" j02
}
trap finish EXIT
trap 'exit 130' INT TERM

# --- Section 004 (parallel subshell): remote pushed branches -------------------

section_004() {
    WORK=$WORK/s004
    mkdir -p "$WORK"
    herdr_setup "$WORK" "j02p"
    SPAWN_DB_NAME=$DB004
    export WORK SPAWN_DB_NAME
    asserted="" database_made=""
    harness() { echo "j02: [004] harness: $*" >&2; exit 2; }
    s004_finish() {
        bb_finish_begin
        [ "$rc" -eq 0 ] || jn_dump_tail "j02: [004] integrate.log" "$WORK/integrate.log" 15
        herdr_cleanup
        jn_finish_exit "$rc" "j02: [004]"
    }
    trap s004_finish EXIT
    trap 'exit 130' INT TERM

    bb_scenario_database_create
    source=$WORK/source.git default=$WORK/default.git
    jn_seed_bares "$WORK/seed" "$source" "$default"
    jn_make_accept_gate "$WORK/gate" "$WORK/fake-gate.sh" "$WORK/judged.log"
    jn_write_put_engine "$WORK/claude" "$WORK/engine.log"

    jn_clear_env
    SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
    SPAWN_GIT_REPO=$default SPAWN_CLAUDE_PROGRAM=$WORK/claude SPAWN_CLAUDE_PROJECTS=$WORK/projects SPAWN_WORKER=worker-bb
    export SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_CLAUDE_PROGRAM SPAWN_CLAUDE_PROJECTS SPAWN_WORKER

    host_c=$WORK/host-c host_a=$WORK/host-a fresh=$WORK/integrator
    mkdir -p "$host_c" "$host_a" "$fresh"
    bb_scenario_init_db

    tick_on() {
        capture env SPAWN_WORKSPACE_ROOT="$1" "$SPAWN_BIN" tick
        [ "$status" -eq 0 ] || fail "tick on $1 exited $status: $(err)"
        [ -s "$WORK/err.txt" ] && cat "$WORK/err.txt" >>"$WORK/ticks.log"
        return 0
    }
    run_exec() {
        jn_submit_raw "$2" "$3" "$4" "$5"
        tick_on "$1"
        jn_cmd_ok "$4" "$4"
        deadline=$(($(now) + 180))
        while :; do
            tick_on "$1"
            [ "$(jn_exec_ended "$3")" -ge "$6" ] && return 0
            [ "$(now)" -lt "$deadline" ] || harness "execution $6 of $3 did not end within 180 s"
            sleep 0.25
        done
    }
    engine_wrote() { grep -qx "$1" "$WORK/engine.log" 2>/dev/null; }
    report() {
        cmd=$(q "select id from spawn_commands where idempotency_key = '$2'")
        [ "$(q "select spawn_task_delivered($1, $cmd)")" = t ] || harness "task $1 not delivered"
        [ "$(q "select spawn_task_reported($1, 'done')")" = t ] || harness "task $1 not reported"
    }
    integrate_on() { jn_integrate_once "$WORK/fake-gate.sh" "$1" "$WORK/integrate.log"; }
    src_ref() { git --git-dir="$source" rev-parse --verify --quiet "$1" || echo none; }
    tree_of() { git --git-dir="$source" rev-parse --verify --quiet "$1^{tree}" || echo none; }
    main_file() { git --git-dir="$source" show "main:$1" 2>/dev/null || echo missing; }
    latest_checkpoint() { q "select kind -> 'detail' -> 'artifact' ->> 'commit' from spawn_events where agent_id = '$1' and event_name = 'artifact.committed' order by id desc limit 1"; }
    host_mirror() {
        for mirror in "$host_a"/.sources/*.git; do
            [ "$(basename "$mirror")" = scratch.git ] && continue
            git --git-dir="$mirror" rev-parse --verify --quiet "refs/heads/$1" >/dev/null && { echo "$mirror"; return 0; }
        done
        [ "${2-}" = req ] && harness "host A holds no branch of $1" || return 1
    }
    host_branch() { m=$(host_mirror "$1") && git --git-dir="$m" rev-parse --verify --quiet "refs/heads/$1" || echo none; }
    judged_tree() {
        cand=$(tail -n 1 "$WORK/judged.log" 2>/dev/null | cut -d' ' -f2)
        [ -n "$cand" ] || { echo none; return 0; }
        for d in "$source" "$fresh"/.sources/*.git "$host_a"/.sources/*.git; do
            git --git-dir="$d" rev-parse --verify --quiet "$cand^{tree}" 2>/dev/null && return 0
        done
    }

    mission=$(jn_mission_add "004 pushed branches" --source "$source" --gate "$WORK/gate" --accept gate)
    main0=$(src_ref refs/heads/main)

    echo "j02: [004 (1)] work done on another host lands from spawn/<agent>"
    task_x=$(jn_task_assign "$mission" ephemeral x "work of x")
    agent_x=$(jn_tcol "$task_x" agent_id) session_x=$(jn_tcol "$task_x" session_id)
    run_exec "$host_c" "$agent_x" "$session_x" kx1 '{"type":"start","engine":"claude","prompt":"put X.txt from-x exit"}' 1
    engine_wrote "X.txt from-x" || harness "engine did not write X.txt"
    pushed_x=$(src_ref "refs/heads/spawn/$agent_x")
    checkpoint_x=$(latest_checkpoint "$agent_x")
    [ -n "$checkpoint_x" ] || fail "(1) Bridge recorded no checkpoint of $agent_x"
    assert_eq "$pushed_x" "$checkpoint_x" "(1) pusher published X's last checkpoint as spawn/$agent_x"
    bb_rm_tree "$host_c"

    report "$task_x" kx1
    integrate_on "$fresh"
    assert_eq "$(jn_task_state "$task_x")" landed "(1) task X landed on fresh root"
    assert_eq "$(main_file X.txt)" from-x "(1) X.txt on main"
    assert_eq "$(tree_of refs/heads/main)" "$(tree_of "$pushed_x")" "(1) main has pushed tree"
    assert_eq "$(judged_tree)" "$(tree_of "$pushed_x")" "(1) gate judged pushed tree"
    main1=$(src_ref refs/heads/main)
    [ "$main1" != "$main0" ] || fail "(1) main did not move"

    echo "j02: [004 (2)] a pushed branch that lags the recorded checkpoint is stale"
    task_y=$(jn_task_assign "$mission" ephemeral y "work of y")
    agent_y=$(jn_tcol "$task_y" agent_id) session_y=$(jn_tcol "$task_y" session_id)
    run_exec "$host_a" "$agent_y" "$session_y" ky1 '{"type":"start","engine":"claude","prompt":"put Y.txt one exit"}' 1
    c1=$(latest_checkpoint "$agent_y")
    run_exec "$host_a" "$agent_y" "$session_y" ky2 '{"type":"resume","prompt":"put Y.txt two exit"}' 2
    engine_wrote "Y.txt two" || harness "engine did not rewrite Y.txt"
    c2=$(latest_checkpoint "$agent_y")
    [ -n "$c1" ] && [ -n "$c2" ] && [ "$c1" != "$c2" ] || fail "(2) Y did not make two checkpoints ($c1, $c2)"
    assert_eq "$(src_ref "refs/heads/spawn/$agent_y")" "$c2" "(2) pusher published C2"
    assert_eq "$(host_branch "$agent_y")" "$c2" "(2) host A branch at C2"

    jn_submit_raw "$agent_y" "$session_y" ky3 '{"type":"resume","prompt":"put UNPUSHED.txt local stay"}'
    tick_on "$host_a"
    jn_cmd_ok ky3 "third execution of Y"
    jn_wait_for 60 0.25 engine_wrote "UNPUSHED.txt local" || harness "engine never wrote UNPUSHED.txt"
    [ -f "$host_a/$agent_y/UNPUSHED.txt" ] || harness "UNPUSHED.txt missing in mount"
    assert_eq "$(latest_checkpoint "$agent_y")" "$c2" "(2) no checkpoint since C2"

    git --git-dir="$source" update-ref "refs/heads/spawn/$agent_y" "$c1" "$c2"
    mirror_a=$(host_mirror "$agent_y" req)
    c3=$(git --git-dir="$mirror_a" commit-tree "$c2^{tree}" -p "$c2" -m "no record") || harness "commit-tree failed"
    git --git-dir="$mirror_a" update-ref "refs/heads/$agent_y" "$c3" "$c2" || harness "update-ref failed"

    report "$task_y" ky1
    judged_before=$(wc -l <"$WORK/judged.log" | tr -d ' ')
    for r in "$fresh" "$host_a"; do
        integrate_on "$r"
        assert_eq "$(src_ref refs/heads/main)" "$main1" "(2) main unchanged on $r"
        assert_eq "$(jn_task_state "$task_y")" reported "(2) lagging push stays reported ($r)"
    done
    assert_eq "$(src_ref "refs/heads/spawn/$agent_y")" "$c1" "(2) unrecorded branch head not pushed"
    assert_eq "$(host_branch "$agent_y")" "$c3" "(2) host A branch left alone"
    assert_eq "$(jn_tcol "$task_y" revisions)" 0 "(2) stale not rejected"

    echo "j02: [004 (3)] lost push of recorded checkpoint re-pushed; mounted workspace ignored"
    git --git-dir="$mirror_a" update-ref "refs/heads/$agent_y" "$c2" "$c3" || harness "revert host A branch failed"
    integrate_on "$host_a"
    assert_eq "$(src_ref "refs/heads/spawn/$agent_y")" "$c2" "(3) C2 re-pushed from host A"
    assert_eq "$(jn_task_state "$task_y")" landed "(3) task Y landed"
    assert_eq "$(main_file Y.txt)" two "(3) Y.txt on main"
    assert_eq "$(main_file UNPUSHED.txt)" missing "(3) UNPUSHED.txt never lands"
    assert_eq "$(main_file X.txt)" from-x "(3) X.txt still on main"
    assert_eq "$(judged_tree)" "$(tree_of "$c2")" "(3) gate judged C2"
    [ "$(wc -l <"$WORK/judged.log" | tr -d ' ')" -gt "$judged_before" ] || fail "(3) gate never ran for Y"
    exit 0
}

( section_004 ) &
s004_pid=$!

# --- Section L: 009, 010, 014 --------------------------------------------------

bb_scenario_database_create
repo=$WORK/repo.git src3=$WORK/src3.git src1=$WORK/src1.git src14=$WORK/src14.git src10=$WORK/src10slow.git
jn_seed_bares "$WORK/seed" "$repo" "$src3" "$src1" "$src14" "$src10"
base=$(git --git-dir="$src14" rev-parse main)

real_git=$(command -v git)
mkdir -p "$WORK/bin" "$WORK/backlog3" "$WORK/backlog1" "$WORK/backlog14" "$WORK/integrator"
: >"$WORK/slow.log"
cat >"$WORK/bin/git" <<EOF
#!/bin/sh
slow="" mirror=""
for argument in "\$@"; do
  case "\$argument" in --git-dir=*/src10slow-*) mirror=1 ;; "spawn checkpoint "*) slow=1 ;; esac
done
if [ -n "\$slow" ] && [ -n "\$mirror" ]; then date +%s >>'$WORK/slow.log'; sleep 4; fi
exec '$real_git' "\$@"
EOF
chmod 755 "$WORK/bin/git"
PATH=$WORK/bin:$PATH
export PATH

gate=$WORK/gate
jn_make_accept_gate "$gate" "$WORK/fake-gate.sh" "$WORK/judged.log"

objective() { printf '{"id": %s, "title": "%s", "prompt": "Write the file %s.\\nBB:%s %s %s\\nNothing else."}\n' "$2" "$3" "$5" "$4" "$5" "$6" >"$1/$2.json"; }
for spec in "901:ALPHA.txt:alpha" "902:BRAVO.txt:bravo" "903:CHARLIE.txt:charlie" "904:DELTA.txt:delta"; do
    id=${spec%%:*} rest=${spec#*:} f=${rest%%:*} w=${rest#*:}
    objective "$WORK/backlog3" "$id" "Write $f" TASK "$f" "$w"
    [ "$id" = 904 ] || objective "$WORK/backlog1" "$id" "Write $f" TASK "$f" "$w"
done
objective "$WORK/backlog14" 931 "Greet the harbour with a kestrel" SUM HARBOUR.txt kestrel
objective "$WORK/backlog14" 932 "Mark the lighthouse with an osprey" SUM LIGHT.txt osprey

jn_write_engine "$WORK/claude" <<'ENGINE'
pushed() {
  for src in "$BB_WORK"/src*.git; do
    git --git-dir="$src" cat-file -e "refs/heads/spawn/$1:$2" 2>/dev/null && return 0
  done
  return 1
}
until_pushed() {
  agent=agent_${SPAWN_SESSION_ID#session_} start=$(date +%s)
  until pushed "$agent" "$1"; do [ $(($(date +%s) - start)) -ge "$2" ] && break; sleep 0.2; done
}
report_turn() { line '"type":"user","message":{"role":"user","content":"report"}'; sleep 2; }
report() {
  write_report "$1"
  printf 'reported %s %s %s\n' "$(date +%s)" "$SPAWN_SESSION_ID" "$2" >>"$BB_WORK/engine.log"
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0 task=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in
    *"BB:TASK "*) [ -n "$task" ] || task="task ${typed#*BB:TASK }" ;;
    *"BB:SUM "*) [ -n "$task" ] || task="sum ${typed#*BB:SUM }" ;;
    *"BB:ONE "*) [ -n "$task" ] || task="one ${typed#*BB:ONE }" ;;
    *"BB:TWO "*) [ -n "$task" ] || task="two ${typed#*BB:TWO }" ;;
    esac
  elif [ "$pending" = 1 ]; then
    if [ -n "$task" ]; then
      # shellcheck disable=SC2086
      set -- $task
      mode=$1 file=$2 word=$3
      case "$mode" in
      task)
        mkdir -p "$BB_WORK/arrived"
        : >"$BB_WORK/arrived/$SPAWN_SESSION_ID-$file"
        printf 'arrived %s %s %s\n' "$(date +%s)" "$SPAWN_SESSION_ID" "$file" >>"$BB_WORK/engine.log"
        start=$(date +%s)
        while :; do
          arrived=$(find "$BB_WORK/arrived" -maxdepth 1 -type f | wc -l)
          [ "$arrived" -ge "$(cat "$BB_WORK/barrier")" ] && break
          [ $(($(date +%s) - start)) -ge "$(cat "$BB_WORK/hold")" ] && break
          sleep 0.2
        done
        printf '%s\n' "$word" >"$file"
        turn_ends "wrote $file"; until_pushed "$file" 30; report_turn; report "$file" "$file" ;;
      sum)
        printf '%s\n' "$word" >"$file"
        printf 'wrote %s %s %s\n' "$(date +%s)" "$SPAWN_SESSION_ID" "$file" >>"$BB_WORK/engine.log"
        turn_ends "wrote $file"; until_pushed "$file" 30; report_turn; report "summary: $file now holds $word" "$file" ;;
      one | two)
        printf '%s\n' "$word" >"$file"
        printf 'wrote %s %s %s\n' "$(date +%s)" "$SPAWN_SESSION_ID" "$file" >>"$BB_WORK/engine.log"
        if [ "$mode" = two ]; then turn_ends "wrote $file"; until_pushed "$file" 60; report_turn; fi
        report "$file" "$file" ;;
      esac
      task=
    fi
    turn_ends idle
    pending=0
  fi
done
ENGINE

jn_clear_env
jn_export_loop_env "$repo" "$WORK/claude" 0
bb_scenario_init_db

barrier() {
    bb_rm_tree "$WORK/arrived"
    mkdir -p "$WORK/arrived"
    printf '%s\n' "$1" >"$WORK/barrier.tmp" && mv "$WORK/barrier.tmp" "$WORK/barrier"
    printf '%s\n' "$2" >"$WORK/hold.tmp" && mv "$WORK/hold.tmp" "$WORK/hold"
}
integrate_once() { jn_integrate_once "$WORK/fake-gate.sh" "$WORK/integrator" "$WORK/integrate.log"; }
tasks_of() { sql "select id from mission_tasks where mission_id = $1 and objective is not null order by id"; }
open_tasks() { q "select count(*) from mission_tasks where mission_id = $1 and state not in ('landed', 'cancelled')"; }
doubled() { q "select count(*) from (select objective from mission_tasks where mission_id = $1 and objective is not null and state not in ('landed', 'cancelled') group by objective having count(*) > 1) d"; }
delivered_ever() {
    q "select count(distinct kind -> 'detail' -> 'record' ->> 'id') from spawn_events
        where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
          and (kind -> 'detail' -> 'record' ->> 'id')::bigint in (select id from mission_tasks where mission_id = $1)"
}
landed() { q "select count(*) from mission_tasks where mission_id = $1 and state = 'landed'"; }
main_file() { git --git-dir="$1" show "main:$2" 2>/dev/null || echo missing; }
log_tail() { tail -n 6 "$WORK/integrate.log" 2>/dev/null | tr '\n' ' '; }
mission_line() { q "select string_agg(id || ':' || state || ':' || agent_id, ' ' order by id) from mission_tasks where mission_id = $1"; }
watch() {
    open=$(open_tasks "$1")
    [ "$open" -le "$2" ] || fail "$open tasks of mission $1 open (max $2): $(mission_line "$1")"
    [ "$(doubled "$1")" -eq 0 ] || fail "two open tasks for one objective in mission $1: $(mission_line "$1")"
    [ "$open" -gt "$peak" ] && peak=$open || true
}
record_id() {
    q "select min(id) from spawn_events where session_id = 'session_control'
        and kind -> 'detail' -> 'record' ->> 'type' = '$2' and kind -> 'detail' -> 'record' ->> 'id' = '$1'"
}
reported_commit() { jn_ctrl_field "$1" task.reported commit; }
checkpoint_id() {
    q "select min(id) from spawn_events where agent_id = '$1' and event_name = 'artifact.committed'
        and kind -> 'detail' -> 'artifact' ->> 'commit' = '$2'"
}
checkpoints() { sql "select kind -> 'detail' -> 'artifact' ->> 'commit' from spawn_events where agent_id = '$1' and event_name = 'artifact.committed' order by id"; }
holds() { jn_holds "$1" "$2" "$src10" "$WORK"/integrator/.sources/*.git; }
work_poll() {
    [ "$(jn_ctrl_count "$1" task.gated rejected)" -eq 0 ] || fail "$3: gate rejected task $1"
    [ "$(jn_task_state "$1")" = landed ] && return 0
    [ "$(now)" -lt "$2" ] || fail "$3: task $1 did not land within 150 s ($(jn_task_state "$1"); $(log_tail))"
    return 1
}
work_checks() {
    assert_eq "$(jn_ctrl_count "$1" task.gated rejected)" 0 "$4: rejections of task $1"
    assert_eq "$(main_file "$src10" "$2")" "$3" "$4: $2 on main"
    agent=$(jn_tcol "$1" agent_id) commit=$(reported_commit "$1")
    [ -n "$commit" ] || fail "$4: task $1 report names no commit"
    at=$(checkpoint_id "$agent" "$commit")
    [ -n "$at" ] || fail "$4: task $1 reported unknown commit $commit"
    [ "$at" -lt "$(record_id "$1" task.reported)" ] || fail "$4: checkpoint recorded after report"
    holds "$commit" "$2" || fail "$4: reported checkpoint $commit missing $2"
}
tree_of() {
    for d in "$src14" "$WORK"/integrator/.sources/*.git; do
        git --git-dir="$d" rev-parse --verify -q "$1^{tree}" 2>/dev/null && return 0
    done
    echo "missing:$1"
}
names() { printf '%s\n' "$1" | grep -Eiq "$2[^0-9a-z]{0,3}0*$3([^0-9]|\$)"; }

m3=$(jn_mission_add "009 three at once" --source "$src3")
jn_resident_add wide "Pursues the 009 objectives."
mission14=$(jn_mission_add "014 landing messages" --source "$src14")
jn_resident_add scribe "Pursues the 014 objectives."
mission10=$(jn_mission_add "010 reports and checkpoints" --source "$src10" --gate "$gate" --accept gate)

barrier 3 120
start_loop

echo "j02: [009 (1)] N=3 + [014] + [010]"
capture "$SPAWN_BIN" mission configure --id "$m3" --gate "$gate" --accept gate --backlog "$WORK/backlog3" --resident wide --workers 3
[ "$status" -eq 0 ] || fail "(1) mission configure --workers 3 exited $status: $(err)"
capture "$SPAWN_BIN" mission configure --id "$mission14" --gate "$gate" --accept gate --backlog "$WORK/backlog14" --resident scribe
[ "$status" -eq 0 ] || harness "mission configure 14 exited $status: $(err)"
one=$(jn_task_assign "$mission10" ephemeral one "Write the file.
BB:ONE ONE.txt one")
two=$(jn_task_assign "$mission10" ephemeral two "Write the file, then report.
BB:TWO TWO.txt two")

peak=0 phase009=deliver done14="" done_one="" done_two=""
deadline=$(($(now) + 90)) deadline14=$(($(now) + 240))
deadline_one=$(($(now) + 150)) deadline_two=$(($(now) + 150))
while :; do
    if [ "$phase009" = deliver ]; then
        if [ "$(delivered_ever "$m3")" -ge 3 ]; then phase009=land; deadline=$(($(now) + 180))
        elif [ "$(now)" -ge "$deadline" ]; then fail "(1) three tasks not delivered within 90 s (peak $peak; $(mission_line "$m3"))"; fi
    fi
    if [ "$phase009" = land ]; then
        if [ "$(landed "$m3")" -ge 4 ]; then phase009=finished
        elif [ "$(now)" -ge "$deadline" ]; then fail "(1) 4 objectives did not land within 180 s ($(mission_line "$m3"); $(log_tail))"; fi
    fi
    if [ -z "$done14" ]; then
        if [ "$(landed "$mission14")" -ge 2 ]; then done14=1
        elif [ "$(now)" -ge "$deadline14" ]; then harness "2 objectives of 014 did not land within 240 s"; fi
    fi
    [ -n "$done_one" ] || { work_poll "$one" "$deadline_one" "(1) one turn" && done_one=1 || true; }
    [ -n "$done_two" ] || { work_poll "$two" "$deadline_two" "(2) report turn" && done_two=1 || true; }
    [ "$phase009" = finished ] && [ -n "$done14" ] && [ -n "$done_one" ] && [ -n "$done_two" ] && break
    integrate_once
    watch "$m3" 3
    sleep 0.3
done
for _ in 1 2 3; do integrate_once; done

# --- 009 (1), 010, and 014 checks ----------------------------------------------

tasks=$(tasks_of "$m3" | tr '\n' ' ')
# shellcheck disable=SC2086
set -- $tasks
assert_eq "$#" 4 "(1) objective tasks of mission $m3"
assert_eq "$(q "select count(distinct objective) from mission_tasks where mission_id = $m3")" 4 "(1) distinct objectives"
first3="$1, $2, $3"
assert_eq "$(q "select count(distinct agent_id) from mission_tasks where id in ($first3)")" 3 "(1) distinct agents of first three"
assert_eq "$(q "select count(*) from mission_tasks where id in ($first3) and agent_id = 'agent_resident_wide'")" 1 "(1) one resident in first three"
latest_delivery=0 first_report=""
for task in $1 $2 $3; do
    del=$(jn_ctrl_at "$task" task.delivered) rep=$(jn_ctrl_at "$task" task.reported)
    [ -n "$del" ] && [ -n "$rep" ] || fail "(1) task $task missing delivered/reported"
    [ "$del" -gt "$latest_delivery" ] && latest_delivery=$del || true
    if [ -z "$first_report" ] || [ "$rep" -lt "$first_report" ]; then first_report=$rep; fi
done
[ "$latest_delivery" -lt "$first_report" ] || fail "(1) first three intervals do not overlap ($latest_delivery >= $first_report)"
fourth_at=$(jn_ctrl_at "$4" task.assigned)
first_landing=$(q "select min(recorded_at_ms) from spawn_events where session_id = 'session_control'
    and kind -> 'detail' -> 'record' ->> 'type' = 'task.landed' and kind -> 'detail' -> 'record' ->> 'id' in ('$1', '$2', '$3')")
[ -n "$fourth_at" ] && [ -n "$first_landing" ] && [ "$fourth_at" -ge "$first_landing" ] || fail "(1) fourth assigned before free slot"
for pair in "ALPHA.txt:alpha" "BRAVO.txt:bravo" "CHARLIE.txt:charlie" "DELTA.txt:delta"; do
    assert_eq "$(main_file "$src3" "${pair%%:*}")" "${pair#*:}" "(1) ${pair%%:*} on main"
done
landed_m3=$(q "select count(*) from spawn_events where session_id = 'session_control'
    and kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'
    and (kind -> 'detail' -> 'record' ->> 'id')::bigint in (select id from mission_tasks where mission_id = $m3)")
assert_eq "$landed_m3" 4 "(1) landings of $m3"

[ -s "$WORK/slow.log" ] || harness "no checkpoint of 010 was slowed"
work_checks "$one" ONE.txt one "(1) one turn"
work_checks "$two" TWO.txt two "(2) a report turn that changes nothing"
agent_two=$(jn_tcol "$two" agent_id)
first=$(checkpoints "$agent_two" | while read -r commit; do
    if holds "$commit" TWO.txt; then echo "$commit"; break; fi
done)
assert_eq "$(reported_commit "$two")" "$first" "(2) report names first turn checkpoint"
assert_eq "$(jn_mcol "$mission10" gate_rejections)" 0 "010 gate_rejections"
assert_eq "$(jn_halted "$mission10")" "" "010 halt"
assert_eq "$(main_file "$src10" ONE.txt)" one "ONE.txt still on main"

tasks=$(q "select string_agg(id::text, ' ' order by id) from mission_tasks where mission_id = $mission14 and state = 'landed'")
# shellcheck disable=SC2086
set -- $tasks
[ "$#" -eq 2 ] || harness "expected 2 landed tasks for 014"
first_task=$1 second_task=$2
[ "$(jn_tcol "$first_task" objective)" = 931 ] && [ "$(jn_tcol "$second_task" objective)" = 932 ] || harness "014 objectives order mismatch"
main14=$(git --git-dir="$src14" rev-parse main)
line=$(git --git-dir="$src14" rev-list --first-parent "$base..$main14" | tr '\n' ' ')
# shellcheck disable=SC2086
set -- $line
[ "$#" -eq 2 ] || fail "(1) main first-parent has $# commits, not 2"
second_landing=$1 first_landing=$2
assert_eq "$(git --git-dir="$src14" rev-parse "$first_landing^1")" "$base" "(1) first landing parent"

check14() {
    msg=$(git --git-dir="$src14" show -s --format=%B "$1")
    subj=$(printf '%s\n' "$msg" | head -1)
    body=$(printf '%s\n' "$msg" | tail -n +2)
    case "$subj" in "spawn checkpoint"*) fail "(2) landing reads like checkpoint: [$subj]" ;; esac
    assert_contains "$subj" "$4" "(2) subject of task $2"
    names "$msg" task "$2" || fail "(2) landing of $2 does not name task $2"
    names "$msg" objective "$3" || fail "(2) landing of $2 does not name objective $3"
    assert_contains "$body" "$5" "(2) body of task $2"
    assert_not_contains "$msg" "$7" "(2) landing of $2 mentions other summary"
    names "$msg" task "$6" && fail "(2) landing of $2 mentions task $6" || true
    cand=$(jn_ctrl_field "$2" task.gated candidate accepted)
    [ -n "$cand" ] || fail "(3) task $2 has no accepted candidate"
    assert_eq "$(tree_of "$1")" "$(tree_of "$cand")" "(3) landing tree matches gated candidate"
    assert_eq "$(jn_ctrl_field "$2" task.landed to '')" "$1" "(4) task.landed to"
}
check14 "$first_landing" "$first_task" 931 "Greet the harbour with a kestrel" "summary: HARBOUR.txt now holds kestrel" "$second_task" "summary: LIGHT.txt now holds osprey"
check14 "$second_landing" "$second_task" 932 "Mark the lighthouse with an osprey" "summary: LIGHT.txt now holds osprey" "$first_task" "summary: HARBOUR.txt now holds kestrel"
assert_eq "$(main_file "$src14" HARBOUR.txt)" kestrel "HARBOUR.txt on main"
assert_eq "$(main_file "$src14" LIGHT.txt)" osprey "LIGHT.txt on main"

gated_at=$(q "select min(id) from spawn_events where session_id = 'session_control'
    and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
    and kind -> 'detail' -> 'record' ->> 'verdict' = 'accepted' and kind -> 'detail' -> 'record' ->> 'id' = '$second_task'")
cps=$(sql "select kind -> 'detail' -> 'artifact' ->> 'commit' from spawn_events where agent_id = 'agent_resident_scribe' and event_name = 'artifact.committed' and id < $gated_at order by id")
[ -n "$cps" ] || harness "scribe recorded no checkpoint"
for commit in $cps; do
    git --git-dir="$src14" merge-base --is-ancestor "$commit" "$main14" 2>/dev/null || fail "(5) checkpoint $commit unreachable from main"
done

# --- Phase 2: 009 (2) N=1 serial -----------------------------------------------

echo "j02: [009 (2)] N=1 serial"
m1=$(jn_mission_add "009 one at a time" --source "$src1")
jn_resident_add narrow "Pursues the 009 objectives."
barrier 1000 3
capture "$SPAWN_BIN" mission configure --id "$m1" --gate "$gate" --accept gate --backlog "$WORK/backlog1" --resident narrow
[ "$status" -eq 0 ] || fail "(2) mission configure without --workers exited $status: $(err)"
peak=0 deadline=$(($(now) + 240))
until [ "$(landed "$m1")" -ge 3 ]; do
    [ "$(now)" -lt "$deadline" ] || fail "(2) 3 objectives did not land within 240 s ($(mission_line "$m1"); $(log_tail))"
    integrate_once
    watch "$m1" 1
    sleep 0.5
done
for _ in 1 2 3; do integrate_once; done

tasks=$(tasks_of "$m1" | tr '\n' ' ')
# shellcheck disable=SC2086
set -- $tasks
assert_eq "$#" 3 "(2) objective tasks of mission $m1"
prev_landed="" prev_reported=""
for task in "$@"; do
    ass=$(jn_ctrl_at "$task" task.assigned) del=$(jn_ctrl_at "$task" task.delivered) rep=$(jn_ctrl_at "$task" task.reported)
    [ -n "$del" ] && [ -n "$rep" ] || fail "(2) task $task missing delivered/reported"
    if [ -n "$prev_landed" ]; then
        [ "$ass" -ge "$prev_landed" ] || fail "(2) task $task assigned before previous landed"
        [ "$del" -ge "$prev_reported" ] || fail "(2) task $task delivered while previous in flight"
    fi
    prev_landed=$(jn_ctrl_at "$task" task.landed) prev_reported=$rep
done
assert_eq "$(q "select count(distinct agent_id) from mission_tasks where mission_id = $m1")" 1 "(2) resident only"
for pair in "ALPHA.txt:alpha" "BRAVO.txt:bravo" "CHARLIE.txt:charlie"; do
    assert_eq "$(main_file "$src1" "${pair%%:*}")" "${pair#*:}" "(2) ${pair%%:*} on main"
done

# --- Section 004 verdict -------------------------------------------------------

jn_wait_subshell "$s004_pid" "j02: [004]"
bb_scenario_stop_loop
s004_pid=""
sh "$controller/scripts/blackbox/scenario-db.sh" drop "$DB004" >/dev/null 2>&1 || true

echo "j02: N=3/N=1, slow-checkpoint reports, landing messages/trees, and pushed branches hold"
exit 0
