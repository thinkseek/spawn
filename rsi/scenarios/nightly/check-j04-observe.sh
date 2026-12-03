#!/bin/sh
PHASE=j04
PHASE_DB=observe
. "$(cd "$(dirname "$0")/../.."&&pwd)/scripts/blackbox/phase.sh"
cat >"$WORK/gitconfig" <<'EOF'
[user]
	name = bb
	email = bb@localhost
[init]
	defaultBranch = main
[commit]
	gpgsign = false
EOF
GIT_CONFIG_GLOBAL=$WORK/gitconfig
export GIT_CONFIG_GLOBAL
repo=$WORK/repo.git
git init -q --bare --initial-branch=main "$repo"
git init -q --initial-branch=main "$WORK/seed"
printf 'base\n' >"$WORK/seed/README.md"
git -C "$WORK/seed" add -A
git -C "$WORK/seed" commit -qm base
git -C "$WORK/seed" push -q "$repo" main:main
bb_engine >"$WORK/claude" <<'ENGINE'
#!/usr/bin/env bash
native=
while [ $# -gt 0 ]; do
  case "$1" in --resume | --session-id) native=$2 ;; esac
  shift
done
dir=$BB_PROJECTS/$(printf '%s' "$PWD" | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$dir"
transcript=$dir/$native.jsonl
count=0
line() {
  count=$((count + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" "$native" "$1" \
    >>"$transcript"
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0
work=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    if [ "$pending" = 0 ]; then
      line '"type":"user","message":{"role":"user","content":"prompt"}'
    fi
    pending=1
    case "$typed" in
    *"BB:WORK "*) [ -n "$work" ] || work=${typed#*BB:WORK } ;;
    esac
  elif [ "$pending" = 1 ]; then
    held=
    if [ -n "$work" ]; then
      set -- $work
      file=$1
      printf 'busy %s %s\n' "$(date +%s)" "$file" >>"$BB_WORK/engine.log"
      for n in $(seq 1 20); do
        id="toolu_${file%%.*}_$n"
        line "\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"$id\",\"name\":\"Bash\",\"input\":{}}]}"
        printf 'tool %s\n' "$n"
        sleep 0.2
        line "\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$id\",\"content\":\"ok\"}]}"
        sleep 0.2
      done
      printf 'done\n' >"$file"
      mkdir -p .spawn
      printf '## Outcome\ndone\n## What changed\n%s\n## Open issues\nnone\n' "$file" >.spawn/report.md
      printf 'wrote %s %s\n' "$(date +%s)" "$file" >>"$BB_WORK/engine.log"
      held=$file
      work=
    fi
    line '"type":"system","subtype":"turn_duration","durationMs":1'
    if [ -n "$held" ]; then
      deadline=$((SECONDS + 120))
      until [ -e "$BB_WORK/settle.$held" ] || [ "$SECONDS" -ge "$deadline" ]; do
        sleep 0.1
      done
    fi
    printf '\nidle\n❯ '
    if [ -n "$held" ]; then
      if [ -e "$BB_WORK/settle.$held" ]; then settled=settled; else settled=unsettled; fi
      printf '%s %s %s\n' "$settled" "$(date +%s)" "$held" >>"$BB_WORK/engine.log"
    fi
    pending=0
  fi
done
ENGINE
chmod 755 "$WORK/claude"
for name in SPAWN_PROGRAM SPAWN_JUDGE_URL SPAWN_JUDGE_MODEL SPAWN_MODEL_RELAY SPAWN_GATE \
SPAWN_DISPATCH SPAWN_SUPERVISOR CLAUDE_CONFIG_DIR;do
unset "$name" 2>/dev/null||true
done
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_GIT_REPO=$repo
SPAWN_WORKSPACE_ROOT=$WORK/ws
SPAWN_CLAUDE_PROGRAM=$WORK/claude
SPAWN_CLAUDE_PROJECTS=$WORK/projects
BB_PROJECTS=$SPAWN_CLAUDE_PROJECTS
BB_WORK=$WORK
SPAWN_WORKER=worker-bb
SPAWN_LOOP_INTERVAL_MS=300
SPAWN_DISK_WARN_GB=0
SPAWN_DISK_FLOOR_GB=0
export SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_WORKSPACE_ROOT SPAWN_CLAUDE_PROGRAM \
SPAWN_CLAUDE_PROJECTS BB_PROJECTS BB_WORK SPAWN_WORKER \
SPAWN_LOOP_INTERVAL_MS SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB
mkdir -p "$SPAWN_WORKSPACE_ROOT"
: >"$WORK/engine.log"
tries=0
while :;do
capture "$SPAWN_BIN" init-db
[ "$status" -eq 0 ]&&break
tries=$((tries+1))
[ "$tries" -lt 5 ]||harness "init-db failed $tries times: $(err)"
sleep 1
done
now(){ date +%s;}
q(){ scalar "$1";}
session=session_resident_core
agent=agent_resident_core
wait_for(){
limit=$1
shift
deadline=$(($(now)+limit))
until "$@";do
[ "$(now)" -lt "$deadline" ]||return 1
sleep 0.25
done
}
latest_fact(){
q "select coalesce(max(session_seq), 0) from spawn_events
        where session_id = '$session' and source <> 'observer'"
}
latest_observation(){
q "select session_seq || ' ' || coalesce(kind -> 'detail' -> 'observation' ->> 'based_on_seq', '-1')
              || ' ' || coalesce(kind -> 'detail' -> 'observation' ->> 'state', '-')
         from spawn_events
        where session_id = '$session' and source = 'observer'
          and event_name = 'observation.recorded'
        order by session_seq desc limit 1"
}
observations(){
q "select count(*) from spawn_events
        where session_id = '$session' and source = 'observer'
          and event_name = 'observation.recorded'"
}
covered(){
set -- "$1" $(latest_observation)
[ "$#" -eq 4 ]&&[ "$3" -ge "$(latest_fact)" ]&&[ "$4" = "$1" ]
}
task_state(){ q "select state from mission_tasks where id = $1";}
is_state(){ [ "$(task_state "$1")" = "$2" ];}
engine_wrote(){ grep -q "^wrote [0-9]* $1\$" "$WORK/engine.log";}
turn_ended_after_busy(){
[ "$(q "select count(*) from spawn_events
             where session_id = '$session' and event_name = 'turn.stopped'
               and session_seq > (select coalesce(max(session_seq), 0) from spawn_events
                                   where session_id = '$session' and event_name = 'tool.completed')")" -ge 1 ]
}
explain(){
printf 'latest fact %s (%s); latest observation (seq based_on state) %s' \
"$(latest_fact)" \
"$(q "select event_name from spawn_events where session_id = '$session'
               and source <> 'observer' order by session_seq desc limit 1")" \
"$(latest_observation)"
}
capture "$SPAWN_BIN" mission add --text "011 covered judgements"
[ "$status" -eq 0 ]||harness "mission add failed: $(err)"
mission=$(jq -r .mission "$WORK/out.txt")
[ -n "$mission" ]&&[ "$mission" != null ]||harness "mission add printed no id: $(out)"
capture "$SPAWN_BIN" resident propose --name core --charter "Owns the 011 concern."
[ "$status" -eq 0 ]||harness "resident propose failed: $(err)"
capture "$SPAWN_BIN" resident approve --name core
[ "$status" -eq 0 ]||harness "resident approve failed: $(err)"
assign(){
capture "$SPAWN_BIN" task assign --mission "$mission" --kind resident --worker core \
--brief "$1"
[ "$status" -eq 0 ]||harness "task assign failed: $(err)"
jq -r .task "$WORK/out.txt"
}
task1=$(assign "BB:WORK one.txt")
[ -n "$task1" ]&&[ "$task1" != null ]||harness "task assign printed no id"
capture "$SPAWN_BIN" submit --principal bb-harness --agent "$agent" --session "$session" \
--key bb-start-core --action '{"type":"start","engine":"claude","prompt":""}'
[ "$status" -eq 0 ]||harness "submit of the resident's start failed: $(err)"
"$SPAWN_BIN" loop --repo "$repo" --root "$SPAWN_WORKSPACE_ROOT" >>"$WORK/loop.log" 2>&1&
loop_pid=$!
wait_for 90 engine_wrote one.txt||harness "task $task1 never reached the engine (state $(task_state "$task1"); $(explain))"
wait_for 30 turn_ended_after_busy||harness "the busy turn of task $task1 never ended"
echo "j04: [011 (4)] at most 5 observations during one busy turn of about 40 tool facts"
first_tool=$(q "select min(session_seq) from spawn_events
                 where session_id = '$session' and event_name = 'tool.started'")
last_tool=$(q "select max(session_seq) from spawn_events
                where session_id = '$session' and event_name = 'tool.completed'")
tools=$(q "select count(*) from spawn_events where session_id = '$session'
            and event_name in ('tool.started', 'tool.completed')")
[ "$tools" -ge 30 ]||harness "the busy turn recorded $tools tool facts, not about 40"
busy_observations=$(q "select count(*) from spawn_events
    where session_id = '$session' and source = 'observer' and event_name = 'observation.recorded'
      and (kind -> 'detail' -> 'observation' ->> 'based_on_seq')::bigint between $first_tool and $last_tool")
[ "$busy_observations" -le 5 ]||fail "(4) $busy_observations observations during one busy turn of $tools tool facts (at most 5)"
waiting_after_stop(){
[ "$(q "select count(*) from spawn_events
             where session_id = '$session' and source = 'observer'
               and event_name = 'observation.recorded' and session_seq > $stopped
               and kind -> 'detail' -> 'observation' ->> 'state' = 'WAITING'")" -ge 1 ]
}
screen_after(){
[ "$(q "select count(*) from spawn_events
             where session_id = '$session' and event_name = 'screen.observed'
               and session_seq > $first_waiting")" -ge 1 ]
}
engine_settled(){ grep -q "^settled [0-9]* $1\$" "$WORK/engine.log";}
settle_after_waiting(){
stopped=$(q "select max(session_seq) from spawn_events
                  where session_id = '$session' and event_name = 'turn.stopped'")
wait_for 45 waiting_after_stop||harness "premise: the worker was never judged WAITING after the turn that wrote $1 ended, so its screen could not settle after that judgement ($(explain))"
first_waiting=$(q "select min(session_seq) from spawn_events
                        where session_id = '$session' and source = 'observer'
                          and event_name = 'observation.recorded' and session_seq > $stopped
                          and kind -> 'detail' -> 'observation' ->> 'state' = 'WAITING'")
touch "$WORK/settle.$1"||harness "cannot tell the engine to settle its screen"
wait_for 30 engine_settled "$1"||harness "premise: the engine did not settle its screen within 30 s of being told (turn that wrote $1; engine log: $(tail -n 3 "$WORK/engine.log"|tr '\n' ' '))"
wait_for 30 screen_after||fail "no screen reading recorded after the WAITING judgement that followed the turn's end: the screen settling at the prompt is a fact and is recorded ($(explain))"
}
echo "j04: [011 premise] a screen reading after the WAITING judgement that followed the first turn's end"
settle_after_waiting one.txt
echo "j04: [011 (1)] within 10 s of the screen reading, the latest judgement covers the latest fact and is WAITING"
wait_for 10 covered WAITING||fail "(1) 10 s after the screen reading, the latest judgement does not cover the latest fact, or is not WAITING ($(explain))"
echo "j04: [011 (2)] the report collected and the next task delivered within 30 s, with no input from anyone else"
wait_for 30 is_state "$task1" reported||fail "(2) the idle worker's report was not collected within 30 s (task $task1: $(task_state "$task1"); $(explain))"
capture "$SPAWN_BIN" task accept --id "$task1"
[ "$status" -eq 0 ]||harness "task accept failed: $(err)"
task2=$(assign "BB:WORK two.txt")
wait_for 30 engine_wrote two.txt||fail "(2) the next task was not delivered to the idle worker within 30 s (task $task2: $(task_state "$task2"); $(explain))"
others=$(q "select count(*) from spawn_commands where session_id = '$session'
             and principal not in ('spawn-dispatch', 'bb-harness')")
assert_eq "$others" 0 "(2) commands to the worker from anyone but the dispatcher"
assert_eq "$(q "select count(*) from spawn_commands where session_id = '$session'
                 and principal = 'bb-harness'")" 1 "(2) the harness's commands to the worker (its start)"
wait_for 30 turn_ended_after_busy||harness "the busy turn of task $task2 never ended"
echo "j04: [011 premise] a screen reading after the WAITING judgement that followed the second turn's end; [011 (2)] the second report collected within 30 s"
settle_after_waiting two.txt
wait_for 30 is_state "$task2" reported||fail "(2) the second report was not collected within 30 s ($(explain))"
echo "j04: [011 (1)] after the second task, the latest judgement covers the latest fact within 15 s"
idle_window_starts(){
covered WAITING||return 1
facts_before=$(latest_fact)
seen_before=$(observations)
covered WAITING&&[ "$(latest_fact)" = "$facts_before" ]&&[ "$(observations)" = "$seen_before" ]
}
wait_for 15 idle_window_starts||fail "(1) after the second task, the latest judgement does not cover the latest fact ($(explain))"
echo "j04: [011 (3)] no new observation in 20 s without a new fact; [011 (1)] a later fact is covered within 10 s"
sleep 20
if [ "$(latest_fact)" = "$facts_before" ];then
assert_eq "$(observations)" "$seen_before" \
"(3) observations written in 20 s without a new fact"
else
wait_for 10 covered WAITING||fail "(1) a later fact is not covered ($(explain))"
fi
echo "j04: an unchanged judgement covers the facts after it; the idle worker got its next task unaided; no churn"
exit 0
