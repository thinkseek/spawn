#!/bin/sh
# Journey j09, stall-cancel: folds 013 (2)-(4) (silent worker escalated once per
# activity stall, healthy tasks never), 012 (0)-(5) (cancelled task stopped & told,
# work kept off main and on a ref), and 026 (1)-(3) (over-budget recorded as
# task.over_budget, continued with branch/commit/diff-stat, second overrun escalated).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=j09
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"
jn_init_herdr_world j09 bb_j09_stall j09 psql git jq od bash sed grep stty sha256sum
MEASURE=${BB_026_MEASURE-}
DB026="bb_j09_overrun_$run" s012_pid="" s026_pid=""
cleanup() {
    bb_scenario_kill_pid "$s012_pid"
    bb_scenario_kill_pid "$s026_pid"
    bb_scenario_kill_pid "$loop_pid"
    herdr_cleanup
    bb_scenario_database_drop
    sh "$controller/scripts/blackbox/scenario-db.sh" drop "$DB026" >/dev/null 2>&1 || true
    bb_rm_tree "$WORK"
}
finish() {
    bb_finish_begin
    if [ "$rc" -ne 0 ]; then
        jn_dump_tail "j09: loop.log" "$WORK/loop.log" 15
        jn_dump_supervisor_digests "j09: supervisor digests"
    fi
    cleanup
    jn_finish_exit "$rc" j09
}
trap finish EXIT
trap 'exit 130' INT TERM

# --- Section 026 (parallel subshell): over-budget continuation -----------------

section_026() {
    WORK=$WORK/s026
    mkdir -p "$WORK"
    herdr_setup "$WORK" "j09o"
    SPAWN_DB_NAME=$DB026
    export WORK SPAWN_DB_NAME
    asserted="" database_made="" loop_pid=""
    harness() { echo "j09: [026] harness: $*" >&2; exit 2; }
    s026_finish() {
        bb_finish_begin
        if [ "$rc" -ne 0 ]; then
            jn_dump_tail "j09: [026] loop.log" "$WORK/loop.log" 12
            jn_dump_tail "j09: [026] integrate.log" "$WORK/integrate.log" 12
            if [ -n "$database_made" ]; then
                psql -d "$SPAWN_DB_NAME" -tA -c "select r ->> 'type', r ->> 'id', left(coalesce(r ->> 'reason', r ->> 'agent_id', ''), 120)
                    from spawn_events e, lateral (select e.kind -> 'detail' -> 'record' as r) x
                    where e.session_id = 'session_control' and r ->> 'type' like 'task.%' and r ->> 'type' <> 'task.delivered'
                    order by e.session_seq" >&2 2>/dev/null || true
            fi
        fi
        bb_scenario_kill_pid "$loop_pid"
        herdr_cleanup
        bb_scenario_database_drop
        jn_finish_exit "$rc" "j09: [026]"
    }
    trap s026_finish EXIT
    trap 'exit 130' INT TERM

    bb_scenario_database_create
    failed_any=""
    measured_fail() {
        if [ -n "$MEASURE" ]; then failed_any=1; echo "j09: [026] (measure) would fail: $*"; else fail "$*"; fi
    }

    repo=$WORK/repo.git source=$WORK/source.git
    jn_seed_bares "$WORK/seed" "$repo" "$source"
    gate=$WORK/gate
    jn_make_accept_gate "$gate" "$WORK/fake-gate.sh"

    backlog=$WORK/backlog
    mkdir -p "$backlog"
    printf '{"id": 961, "title": "Write the big file", "prompt": "Write big.txt.\\nBB:BIG\\nNothing else."}\n' >"$backlog/961.json"
    printf '{"id": 962, "title": "Write the small file", "prompt": "Write small.txt.\\nBB:SMALL\\nNothing else."}\n' >"$backlog/962.json"

    jn_write_engine "$WORK/claude" <<'ENGINE'
calls() {
  printf '\n✻ Working… (esc to interrupt)\n\n❯ '
  n=0
  while [ "$n" -lt 3000 ]; do
    n=$((n + 1))
    id="toolu_${SPAWN_EXECUTION_ID}_$n"
    line "\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"$id\",\"name\":\"Bash\",\"input\":{}}],\"stop_reason\":\"tool_use\"}"
    sleep 0.1
    line "\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$id\",\"content\":\"ok\"}]}"
    printf '%s %s\n' "$(date +%s%3N)" "$n" >"$BB_WORK/calls-$SPAWN_SESSION_ID"
    sleep 0.1
  done
  while :; do sleep 3600; done
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0 mode=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in *"BB:BIG"*) mode=big ;; *"BB:SMALL"*) mode=small ;; esac
  elif [ "$pending" = 1 ]; then
    case "$mode" in
    big)
      if [ -f big.txt ]; then found="found $(sha256sum <big.txt | cut -d' ' -f1)"; else found=absent; fi
      printf '%s %s %s\n' "$(date +%s%3N)" "$SPAWN_SESSION_ID" "$found" >>"$BB_WORK/found.log"
      if [ ! -f big.txt ]; then
        i=0
        while [ "$i" -lt 120 ]; do i=$((i + 1)); printf 'the big work, line %s\n' "$i"; done >big.txt
      fi
      calls ;;
    small) printf 'small\n' >small.txt ;;
    esac
    mode=
    line '"type":"system","subtype":"turn_duration","durationMs":1'
    printf '\nidle\n❯ '
    pending=0
  fi
done
ENGINE

    jn_clear_env
    jn_export_loop_env "$repo" "$WORK/claude" 1
    mkdir -p "$WORK/integrator"
    : >"$WORK/found.log"
    bb_scenario_init_db

    integrate_once() { jn_integrate_once "$WORK/fake-gate.sh" "$WORK/integrator" "$WORK/integrate.log"; }
    records() { jn_ctrl_records "$2" id "$1"; }
    record_at() { records "$1" "$2" | head -n 1 | cut -d'|' -f1; }
    record_of() { records "$1" "$2" | head -n 1 | cut -d'|' -f2-; }
    overrun_at() {
        q "select min(e.recorded_at_ms) from spawn_events e where e.session_id = 'session_control'
              and e.kind -> 'detail' -> 'record' ->> 'type' in ('task.over_budget', 'task.aborted')
              and e.kind -> 'detail' -> 'record' ->> 'id' = '$1'"
    }
    objective_tasks() { sql "select id from mission_tasks where mission_id = $mission and objective = $1 order by id"; }
    calls_of() { if [ -f "$WORK/calls-$1" ]; then cut -d' ' -f2 "$WORK/calls-$1"; else echo 0; fi; }
    mission_line() { q "select string_agg(id || ':' || coalesce(objective::text, '-') || ':' || state || ':' || agent_id, ' ' order by id) from mission_tasks where mission_id = $mission"; }
    wait_int() { # <secs> <cmd...>
        wi_lim=$1; shift
        wi_end=$(($(now) + wi_lim))
        while :; do
            integrate_once
            "$@" && return 0
            [ "$(now)" -lt "$wi_end" ] || return 1
            sleep 0.5
        done
    }
    told_both() {
        q "select count(*) from spawn_commands c where c.session_id = 'session_supervisor'
              and c.principal = 'spawn-dispatch' and c.action ->> 'type' = 'input' and c.succeeded
              and c.action ->> 'text' ~ '#$1([^0-9]|\$)' and c.action ->> 'text' ~ '#$2([^0-9]|\$)'"
    }

    jn_resident_add keeper "Holds a task of the 026 mission."
    mission=$(jn_mission_add "026 over budget" --source "$source")
    jn_task_assign "$mission" resident keeper "Hold this task open. BB:HOLD" >/dev/null
    start_loop
    capture "$SPAWN_BIN" mission configure --id "$mission" --gate "$gate" --accept gate \
        --tool-calls 5 --backlog "$backlog" --resident keeper --workers 2
    [ "$status" -eq 0 ] || harness "mission configure failed: $(err)"

    echo "j09: [026] (1)"
    t1="" t1_delivered=""
    has_t1() { t1=$(objective_tasks 961 | head -n 1); [ -n "$t1" ] && t1_delivered=$(record_at "$t1" task.delivered) && [ -n "$t1_delivered" ]; }
    wait_int 90 has_t1 || harness "objective 961 not assigned/delivered within 90 s ($(mission_line))"
    t1_agent=$(jn_tcol "$t1" agent_id) t1_session=$(jn_tcol "$t1" session_id)
    [ "$(jn_tcol "$t1" kind)" = ephemeral ] || harness "task #$t1 went to resident"

    has_over1() { [ -n "$(overrun_at "$t1")" ]; }
    wait_int 45 has_over1 || fail "(1) task #$t1 made $(calls_of "$t1_session") tool calls, no overrun within 45 s"
    t1_over=$(overrun_at "$t1")
    aborted=$(record_of "$t1" task.aborted)
    [ -z "$aborted" ] || measured_fail "(1) overrun recorded as task.aborted ($(printf '%s' "$aborted" | jq -r .reason))"
    over=$(record_of "$t1" task.over_budget)
    if [ -z "$over" ]; then
        measured_fail "(1) task #$t1 has no task.over_budget record"
    else
        jn_jq_is "$over" '(.reason // "") != "" and (.tool_calls // 0) > 5 and .budget == {"tool_calls":5}' ||
            measured_fail "(1) task #$t1 task.over_budget fields mismatch: $over"
    fi
    [ "$(jn_mcol "$mission" gate_aborts)" -eq 0 ] && [ "$(jn_mcol "$mission" gate_rejections)" -eq 0 ] ||
        measured_fail "(1) overrun changed gate_aborts/rejections"

    echo "j09: [026] (2)"
    t2=""
    has_t2() { t2=$(objective_tasks 961 | sed -n 2p); [ -n "$t2" ]; }
    wait_int 60 has_t2 || fail "(2) objective 961 got no continuation within 60 s ($(mission_line))"
    t2_agent=$(jn_tcol "$t2" agent_id) t2_session=$(jn_tcol "$t2" session_id)
    continues=$(record_of "$t2" task.assigned | jq -r '.continues // empty')
    [ "$continues" = "$t1" ] || measured_fail "(2) task #$t2 continues=[$continues], expected $t1"
    t2_delivered=""
    has_t2_del() { t2_delivered=$(record_at "$t2" task.delivered); [ -n "$t2_delivered" ]; }
    wait_int 45 has_t2_del || fail "(2) task #$t2 not delivered within 45 s ($(mission_line))"
    sql "select coalesce(action ->> 'text', action ->> 'prompt', '') from spawn_commands
          where idempotency_key like 'deliver-$t2-%' order by id" >"$WORK/told-$t2.txt"
    branch=spawn/$t1_agent
    git --git-dir="$source" rev-parse -q --verify "refs/heads/$branch" >/dev/null ||
        measured_fail "(2) task #$t1 has no branch $branch"
    grep -qF -- "$branch" "$WORK/told-$t2.txt" || measured_fail "(2) #$t2 prompt missing branch $branch"
    commit=""
    for hex in $(grep -oE '\b[0-9a-f]{7,40}\b' "$WORK/told-$t2.txt" | sort -u); do
        full=$(git --git-dir="$source" rev-parse -q --verify "$hex^{commit}" 2>/dev/null) || continue
        git --git-dir="$source" merge-base --is-ancestor "$full" "refs/heads/$branch" 2>/dev/null || continue
        git --git-dir="$source" cat-file -e "$full:big.txt" 2>/dev/null || continue
        commit=$full; break
    done
    if [ -z "$commit" ]; then
        measured_fail "(2) #$t2 prompt names no commit of $branch holding big.txt"
    else
        stat=$(git --git-dir="$source" diff --shortstat main "$commit" | sed 's/^ *//')
        grep -qF -- "$stat" "$WORK/told-$t2.txt" && grep -qF big.txt "$WORK/told-$t2.txt" ||
            measured_fail "(2) #$t2 prompt missing diff stat ('$stat', big.txt)"
    fi
    found_of_t2() { awk -v s="$t2_session" -v t="$t2_delivered" '$2 == s && $1 >= t { $1 = ""; $2 = ""; sub(/^  /, ""); print; exit }' "$WORK/found.log"; }
    has_found_t2() { [ -n "$(found_of_t2)" ]; }
    wait_int 30 has_found_t2 || fail "(2) task #$t2 engine never started within 30 s"
    found=$(found_of_t2)
    want_sha=$(git --git-dir="$source" show "${commit:-refs/heads/$branch}:big.txt" 2>/dev/null | sha256sum | cut -d' ' -f1)
    [ "$found" = "found $want_sha" ] || measured_fail "(2) #$t2 workspace ($t2_agent) found [$found], wanted sha256 $want_sha"

    echo "j09: [026] (3)"
    has_over2() { [ -n "$(overrun_at "$t2")" ]; }
    wait_int 60 has_over2 || fail "(3) task #$t2 no overrun within 60 s"
    [ -z "$(record_of "$t2" task.aborted)" ] && [ -n "$(record_of "$t2" task.over_budget)" ] ||
        measured_fail "(3) #$t2 overrun not task.over_budget"
    deadline=$(($(now) + 40))
    while :; do
        integrate_once
        [ "$(told_both "$t1" "$t2")" -ge 1 ] && [ -n "$(objective_tasks 962)" ] && break
        [ "$(now)" -ge "$deadline" ] || [ -n "$(jn_halted "$mission")" ] && break
        sleep 0.5
    done
    for _ in 1 2 3 4 5; do integrate_once; sleep 0.3; done
    [ "$(told_both "$t1" "$t2")" -eq 1 ] || measured_fail "(3) supervisor told $(told_both "$t1" "$t2") times, expected 1"
    [ "$(objective_tasks 961 | wc -l)" -eq 2 ] || measured_fail "(3) objective 961 re-issued after second overrun"
    [ -n "$(objective_tasks 962)" ] || measured_fail "(3) objective 962 got no task"
    [ -z "$(jn_halted "$mission")" ] && [ "$(jn_mcol "$mission" gate_aborts)" -eq 0 ] ||
        measured_fail "(3) mission halted or counted gate_aborts after two overruns"
    if [ -n "$failed_any" ]; then asserted=1; exit 1; fi
    exit 0
}

( section_026 ) &
s026_pid=$!

# --- Section L: 013 (2)-(4) foreground + 012 subshell --------------------------

bb_scenario_database_create
repo=$WORK/repo.git
mkdir -p "$WORK/p012"
jn_seed_bares "$WORK/seed" "$repo" "$WORK/p012/source.git"

jn_write_engine "$WORK/engine-013" <<'ENGINE'
tool() { tool_use "$1"; sleep 0.25; tool_res "$1"; }
printf 'Welcome to Claude Code\n\n❯ '
pending=0 work= silent=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in
    *"BB:WORK "*) [ -n "$work" ] || work=${typed#*BB:WORK } ;;
    *"BB:SILENT "*) [ -n "$silent" ] || silent=${typed#*BB:SILENT } ;;
    esac
  elif [ "$pending" = 1 ]; then
    if [ -n "$silent" ]; then
      # shellcheck disable=SC2086
      set -- $silent
      name=$1 wakes=0
      printf 'silent %s %s\n' "$(date +%s)" "$name" >>"$BB_WORK/engine.log"
      while :; do
        if [ -e "$BB_WORK/wake-$name" ]; then
          rm -f "$BB_WORK/wake-$name"
          wakes=$((wakes + 1))
          tool "toolu_${name}_wake_$wakes"
          printf 'woke %s %s %s\n' "$(date +%s)" "$name" "$wakes" >>"$BB_WORK/engine.log"
        fi
        sleep 0.5
      done
    fi
    if [ -n "$work" ]; then
      # shellcheck disable=SC2086
      set -- $work
      file=$1 seconds=$2
      printf 'busy %s %s\n' "$(date +%s)" "$file" >>"$BB_WORK/engine.log"
      end=$(($(date +%s) + seconds)) n=0
      while [ "$(date +%s)" -lt "$end" ]; do
        n=$((n + 1))
        tool "toolu_${file%%.*}_$n"
        printf 'tool %s\n' "$n"
        sleep 0.25
      done
      printf 'done\n' >"$file"
      write_report "$file"
      printf 'wrote %s %s\n' "$(date +%s)" "$file" >>"$BB_WORK/engine.log"
      work=
    fi
    line '"type":"system","subtype":"turn_duration","durationMs":1'
    printf '\nidle\n❯ '
    pending=0
  fi
done
ENGINE

jn_write_engine "$WORK/p012/claude" <<'ENGINE'
entry() {
  count=$((count + 1))
  printf -v entry '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" "$native" "$1"
}
line() { entry "$1"; printf '%s' "$entry" >>"$transcript"; }
tool_result() { entry "\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$1\",\"content\":\"$2\"$3}]}"; }
log() { printf '%s %s %s\n' "$1" "$(date +%s)" "$2" >>"$BB_WORK/engine.log"; }
trap 'log ended "$$"; exit 0' HUP TERM
stty -icanon -echo -isig min 1 2>/dev/null || true
text= held= current= stop=0 sigint=0
trap 'sigint=1' INT
key() {
  key=
  IFS= read -r -s -d '' -n 1 -t "$1" key
  status=$?
  if [ "$sigint" = 1 ]; then sigint=0; key=$'\003'; return 0; fi
  [ "$status" -eq 0 ] && return 0
  [ "$status" -gt 128 ] && return 2
  return 1
}
take() {
  case "$key" in
  $'\e')
    if IFS= read -r -s -d '' -n 1 -t 0.05 next; then
      while IFS= read -r -s -d '' -n 1 -t 0.05 next; do case "$next" in [A-Za-z~]) break ;; esac; done
    else [ "$1" = 1 ] && stop=1
    fi ;;
  $'\003') [ "$1" = 1 ] && stop=1 ;;
  $'\n' | $'\r')
    if [ -n "$current" ]; then
      printf 'you: %s\n' "$current"
      if [ "$1" = 1 ]; then held="$held$current"$'\n'
      else [ -n "$text" ] || line '"type":"user","message":{"role":"user","content":"prompt"}'; text="$text$current"$'\n'; fi
      current=
    fi ;;
  *) current=$current$key ;;
  esac
  return 0
}
poll() {
  until_ms=$(($(date +%s%3N) + $1))
  while [ "$(date +%s%3N)" -lt "$until_ms" ]; do
    key 0.1
    case $? in 0) take 1 ;; 1) log ended "$$"; exit 0 ;; esac
    [ "$stop" = 1 ] && return 0
  done
}
turn_ends() {
  printf '\n%s\n❯ ' "$1"
  sleep 1.5
  tool_result "$2" "$3" "$4"
  res=$entry
  entry "$5"
  printf '%s%s' "$res" "$entry" >>"$transcript"
}
turn() {
  log heard "$(printf '%s' "$text" | tr '\n' ' ')"
  work=
  for word in $(printf '%s' "$text" | sed -n 's/.*BB:WORK \([A-Za-z0-9.]*\) \([0-9]*\).*/\1:\2/p'); do
    grep -qx "${word%%:*}" "$BB_WORK/started.list" 2>/dev/null || { work=$word; break; }
  done
  text= turn_end='"type":"system","subtype":"turn_duration","durationMs":1'
  if [ -z "$work" ]; then
    id="toolu_read_$count"
    tool_use "$id"; printf 'tool read\n'; sleep 0.5
    turn_ends idle "$id" ok "" "$turn_end"
    return 0
  fi
  file=${work%%:*} seconds=${work#*:}
  printf '%s\n' "$file" >>"$BB_WORK/started.list"
  log busy "$file"
  log sees "$file $(ls ./*.txt 2>/dev/null | tr '\n' ' ')"
  printf '%s\n' "${file%.txt}" >"$file"
  log wrote "$file"
  end=$(($(date +%s) + seconds)) n=1 id="toolu_${file%%.*}_1" stop=0
  tool_use "$id"
  while :; do
    printf 'tool %s\n' "$n"; log tool "$file $n"
    poll 400
    [ "$stop" = 1 ] || [ "$(date +%s)" -ge "$end" ] && break
    tool_result "$id" ok ""; printf '%s' "$entry" >>"$transcript"
    n=$((n + 1)) id="toolu_${file%%.*}_$n"
    tool_use "$id"
  done
  if [ "$stop" = 1 ]; then
    stop=0; log interrupted "$file"
    turn_ends 'Interrupted by user' "$id" '[Request interrupted by user for tool use]' ',"is_error":true' \
      '"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}'
    return 0
  fi
  write_report "$file"
  log finished "$file"
  turn_ends idle "$id" ok "" "$turn_end"
}
printf 'Welcome to Claude Code\n\n❯ '
while :; do
  if [ -n "$held" ] && [ -z "$text" ]; then line '"type":"user","message":{"role":"user","content":"prompt"}'; text=$held held=; fi
  key 1
  case $? in 0) take 0 ;; 1) log ended "$$"; exit 0 ;; 2) [ -n "$text" ] && turn ;; esac
done
ENGINE

cat >"$WORK/claude" <<EOF
#!/bin/sh
case "\${SPAWN_SESSION_ID-}" in
session_resident_core) BB_WORK='$WORK/p012'; export BB_WORK; exec '$WORK/p012/claude' "\$@" ;;
esac
exec '$WORK/engine-013' "\$@"
EOF
chmod 755 "$WORK/claude"

jn_clear_env
jn_export_loop_env "$repo" "$WORK/claude" 1
DELIVERY_BOUND=90 BOUND=30 SLACK=30
SPAWN_STALL_DELIVERY_SECS=$DELIVERY_BOUND
SPAWN_STALL_ACTIVITY_SECS=$BOUND
SPAWN_STALL_REVIEW_SECS=600 SPAWN_STALL_GATE_SECS=600 SPAWN_STALL_LANDING_SECS=600
SPAWN_STALL_STOP_SECS=600 SPAWN_STALL_HALTED_SECS=600
export SPAWN_STALL_DELIVERY_SECS SPAWN_STALL_ACTIVITY_SECS SPAWN_STALL_REVIEW_SECS \
    SPAWN_STALL_GATE_SECS SPAWN_STALL_LANDING_SECS SPAWN_STALL_STOP_SECS SPAWN_STALL_HALTED_SECS
mkdir -p "$WORK/p012/integrator"
: >"$WORK/engine.log"
: >"$WORK/p012/engine.log"
: >"$WORK/p012/started.list"
bb_scenario_init_db

wait_for() {
    wf_lim=$1; shift
    wf_end=$(($(now) + wf_lim))
    until "$@"; do
        [ "$(now)" -lt "$wf_end" ] || return 1
        tend
        sleep 0.5
    done
}
stall_digests() { jn_digest_count "$(jn_tcol "$1" session_id) stall-$1-${2:-}%"; }
stall_tags() {
    s=$(jn_tcol "$1" session_id)
    q "select count(distinct d.tag) from ($JN_DIGEST_TAGS) d where d.tag like '$s stall-$1-%'"
}
escalated() { [ "$(stall_digests "$1" "$2")" -ge 1 ]; }
nth_digest() {
    s=$(jn_tcol "$1" session_id)
    q "select d.id from ($JN_DIGEST_TAGS) d where d.tag like '$s stall-$1-%' order by d.id offset $(($2 - 1)) limit 1"
}
digest_at() { q "select created_at_ms from spawn_commands where id = $1"; }
digest_text() { sql "select action ->> 'text' from spawn_commands where id = $1"; }
digest_lines() { digest_text "$1" | grep -F "task #$2" || true; }
digest_tag() {
    s=$(jn_tcol "$2" session_id)
    q "select tag from jsonb_array_elements_text((select action -> 'tags' from spawn_commands where id = $1)) tag
        where tag like '$s stall-$2-%' limit 1"
}
latest_fact_before() {
    q "select recorded_at_ms || ' ' || event_name from spawn_events where session_id = '$1' and source <> 'observer'
          and event_name not in ('artifact.committed', 'merge.conflicted') and recorded_at_ms <= $2
        order by session_seq desc limit 1"
}
judged_before() {
    q "select kind -> 'detail' -> 'observation' ->> 'state' from spawn_events
        where session_id = '$1' and source = 'observer' and event_name = 'observation.recorded'
          and recorded_at_ms <= $2 order by session_seq desc limit 1"
}
pings=0 next_ping=0 healthy=""
tend() {
    [ -z "$healthy" ] || jn_ping_supervisor 013
    for id in $healthy; do
        if [ "$(jn_task_state "$id")" = reported ]; then
            capture "$SPAWN_BIN" task accept --id "$id"
            [ "$status" -eq 0 ] || harness "task accept of #$id failed: $(err)"
        fi
    done
}

mission=$(jn_mission_add "013 stalls")
for name in quiet busy quick; do jn_resident_add "$name" "Owns the 013 $name concern." --start; done
gate012=$WORK/p012/gate
jn_make_accept_gate "$gate012" "$WORK/p012/fake-gate.sh" "$WORK/p012/judged.log"
mission012=$(jn_mission_add "012 cancelled work" --source "$WORK/p012/source.git" --gate "$gate012" --accept gate)
jn_resident_add core "Owns the 012 concern."

start_loop

# --- Part 012 (parallel subshell): cancelled task work -------------------------

part_012() {
    WORK=$WORK/p012
    export WORK
    mission=$mission012 source=$WORK/source.git asserted=""
    harness() { echo "j09: [012] harness: $*" >&2; exit 2; }
    p012_finish() {
        bb_finish_begin
        if [ "$rc" -ne 0 ]; then
            jn_dump_tail "j09: [012] integrate.log" "$WORK/integrate.log" 10
            [ ! -s "$WORK/engine.log" ] || { echo "j09: [012] engine.log:" >&2; grep -v '^tool ' "$WORK/engine.log" | tail -n 15 >&2; }
        fi
        jn_finish_exit "$rc" "j09: [012]"
    }
    trap p012_finish EXIT
    trap 'exit 130' INT TERM

    wait_for() { lim=$1; shift; jn_wait_for "$lim" 0.25 "$@"; }
    integrate_once() { jn_integrate_once "$WORK/fake-gate.sh" "$WORK/integrator" "$WORK/integrate.log"; }
    is_state() { [ "$(jn_task_state "$1")" = "$2" ]; }
    main_has() { git --git-dir="$source" cat-file -e "main:$1" 2>/dev/null; }
    holds() { jn_holds "$1" "$2" "$source" "$WORK"/integrator/.sources/*.git; }
    engine_did() { grep -q "^$1 [0-9]* $2\$" "$WORK/engine.log"; }
    last_tool() { sed -n "s/^tool \([0-9]*\) $1 [0-9]*\$/\1/p" "$WORK/engine.log" | tail -n 1 | grep . || echo 0; }
    told() {
        sed -n 's/^heard \([0-9]*\) \(.*\)$/\1 \2/p' "$WORK/engine.log" | while read -r at text; do
            [ "$at" -ge "$1" ] || continue
            printf '%s\n' "$text" | grep -Eiq "task[^0-9a-z]{0,3}$2([^0-9]|\$)" || continue
            printf '%s\n' "$text" | grep -iq 'cancel' || continue
            echo yes; break
        done | grep -q yes
    }
    land() {
        deadline=$(($(now) + 150))
        until is_state "$1" landed; do
            [ "$(jn_ctrl_count "$1" task.gated rejected)" -eq 0 ] || fail "$2: gate rejected task $1"
            [ "$(now)" -lt "$deadline" ] || fail "$2: task $1 did not land within 150 s ($(jn_task_state "$1"))"
            case "$(jn_task_state "$1")" in reported | accepted | landing) integrate_once ;; esac
            sleep 0.3
        done
    }

    echo "j09: [012] (0)"
    zero=$(jn_task_assign "$mission" resident core "Write the file.
BB:WORK zero.txt 2")
    wait_for 90 engine_did wrote zero.txt || harness "task $zero never reached engine"
    wait_for 60 is_state "$zero" reported || harness "task $zero not reported"
    land "$zero" "(0) first task"
    main_has zero.txt || harness "zero.txt missing on main"

    one=$(jn_task_assign "$mission" resident core "Write the file, then keep checking it for a minute.
BB:WORK one.txt 60")
    wait_for 90 engine_did wrote one.txt || harness "task $one never reached engine"
    sleep 3
    engine_did finished one.txt && harness "task $one ended before cancel"
    is_state "$one" delivered || harness "task $one not delivered before cancel"
    cancelled_at=$(now)
    capture "$SPAWN_BIN" task cancel --id "$one"
    [ "$status" -eq 0 ] || harness "task cancel failed: $(err)"

    echo "j09: [012] (1)"
    sleep 20
    last=$(last_tool one.txt)
    [ "$last" -le $((cancelled_at + 15)) ] || fail "(1) worker still worked $((last - cancelled_at)) s after cancel"
    engine_did finished one.txt && fail "(1) worker finished cancelled task $one"

    echo "j09: [012] (2)"
    wait_for $((cancelled_at + 30 - $(now))) told "$cancelled_at" "$one" || fail "(2) worker not told of cancel within 30 s"

    echo "j09: [012] (4)"
    two=$(jn_task_assign "$mission" resident core "Write the file.
BB:WORK two.txt 2")
    wait_for 90 engine_did wrote two.txt || fail "(4) task $two never reached worker"
    wait_for 60 is_state "$two" reported || fail "(4) task $two not reported"
    land "$two" "(4) next task"

    echo "j09: [012] (3)"
    assert_eq "$(jn_task_state "$one")" cancelled "(3) cancelled task state"
    assert_eq "$(sql "select coalesce(report, '') from mission_tasks where id = $one" | tr -d '\n')" "" "(3) cancelled report"
    assert_eq "$(jn_ctrl_count "$one" task.reported)" 0 "(3) task.reported of cancelled"
    assert_eq "$(jn_ctrl_count "$one" task.gated)" 0 "(3) task.gated of cancelled"
    engine_did finished one.txt && fail "(1) worker finished cancelled task $one after all"

    sees=$(sed -n 's/^sees [0-9]* two\.txt \(.*\)$/\1/p' "$WORK/engine.log" | tail -n 1)
    case " $sees " in *one.txt*) fail "(4) task $two saw cancelled one.txt ($sees)" ;; esac
    case " $sees " in *zero.txt*) ;; *) fail "(4) task $two missing zero.txt ($sees)" ;; esac
    assert_contains "$(sql "select coalesce(report, '') from mission_tasks where id = $two" | tr '\n' ' ')" two.txt "(4) task $two report"
    assert_eq "$(jn_ctrl_count "$two" task.gated rejected)" 0 "(4) task $two rejections"
    judged=$(tail -n 1 "$WORK/judged.log" | cut -d' ' -f2)
    [ -n "$judged" ] || harness "gate judged nothing"
    holds "$judged" two.txt || fail "(4) candidate lacks two.txt"
    holds "$judged" zero.txt || fail "(4) candidate lacks zero.txt"
    holds "$judged" one.txt && fail "(4) candidate holds cancelled one.txt"
    main_has two.txt || fail "(4) main lacks two.txt"
    main_has zero.txt || fail "(4) main lost zero.txt"
    main_has one.txt && fail "(4) cancelled one.txt reached main"
    assert_eq "$(q "select gate_rejections from mission_missions where id = $mission")" 0 "012 gate_rejections"
    assert_eq "$(jn_halted "$mission")" "" "012 halt"

    echo "j09: [012] (5)"
    kept=$(git --git-dir="$source" rev-list --all | while read -r commit; do
        if [ "$(git --git-dir="$source" show "$commit:one.txt" 2>/dev/null)" = one ]; then echo "$commit"; break; fi
    done)
    [ -n "$kept" ] || fail "(5) no reachable commit holds cancelled one.txt"
    exit 0
}

( part_012 ) &
s012_pid=$!

# --- Part 013 (2)-(4) foreground -----------------------------------------------

for name in quiet busy quick; do
    wait_for 120 jn_session_waiting "session_resident_$name" || harness "resident $name never waiting"
done
wait_for 90 jn_session_waiting session_supervisor || harness "supervisor never waiting"

task_quiet=$(jn_task_assign "$mission" resident quiet "BB:SILENT quiet")
task_busy=$(jn_task_assign "$mission" resident busy "BB:WORK busy.txt 60")
task_quick=$(jn_task_assign "$mission" resident quick "BB:WORK quick.txt 2")
healthy="$task_busy $task_quick"

went_silent() { grep -q "^silent [0-9]* quiet\$" "$WORK/engine.log"; }
wait_for 60 went_silent || harness "quiet worker never took task"
is_past_assigned() { [ "$(jn_task_state "$1")" != assigned ]; }
for id in $healthy; do wait_for 60 is_past_assigned "$id" || harness "healthy task #$id never delivered"; done

echo "j09: [013] (2)"
wait_for 120 escalated "$task_quiet" activity || fail "(2) no activity stall escalation for #$task_quiet"
digest=$(nth_digest "$task_quiet" 1)
at=$(digest_at "$digest")
# shellcheck disable=SC2046
set -- $(latest_fact_before session_resident_quiet "$at")
[ "$#" -eq 2 ] || harness "quiet session has no fact before escalation"
fact_at=$1 fact_name=$2
state=$(judged_before session_resident_quiet "$at")
[ $((at - fact_at)) -ge $((BOUND * 1000 - 1000)) ] || fail "(2) escalated before ${BOUND} s bound"
[ $((at - fact_at)) -le $(((BOUND + SLACK) * 1000)) ] || fail "(2) escalated after ${BOUND}+${SLACK} s bound"
lines=$(digest_lines "$digest" "$task_quiet")
[ -n "$lines" ] || fail "(2) escalation missing task #$task_quiet"
for word in activity "$fact_name" "$state"; do
    printf '%s\n' "$lines" | grep -qF -- "$word" || fail "(2) escalation missing '$word': $lines"
done
first_quiet_tag=$(digest_tag "$digest" "$task_quiet")
case "$first_quiet_tag" in "session_resident_quiet stall-$task_quiet-activity-"?*) ;; *) fail "(2) bad tag: $first_quiet_tag" ;; esac

    hold_tend() { ht_end=$(($(now) + $1)); while [ "$(now)" -lt "$ht_end" ]; do tend; sleep 0.5; done; }
    echo "j09: [013] (3)"
    hold_tend 20
    assert_eq "$(stall_digests "$task_quiet")" 1 "(3) escalations before move"
    : >"$WORK/wake-quiet"
    woke() { grep -q "^woke [0-9]* quiet 1\$" "$WORK/engine.log"; }
    wait_for 30 woke || harness "quiet worker did not wake"
    two_tags() { [ "$(stall_tags "$task_quiet")" -ge 2 ]; }
    wait_for $((BOUND + SLACK + 30)) two_tags || fail "(3) second stall not escalated"
    second=$(nth_digest "$task_quiet" 2)
    second_tag=$(digest_tag "$second" "$task_quiet")
    [ "$second_tag" != "$first_quiet_tag" ] || fail "(3) reused first tag ($second_tag)"
    case "$second_tag" in "session_resident_quiet stall-$task_quiet-activity-"?*) ;; *) fail "(3) bad second tag: $second_tag" ;; esac
    woke_at=$(q "select max(recorded_at_ms) from spawn_events where session_id = 'session_resident_quiet' and event_name = 'tool.completed'")
    [ "$(digest_at "$second")" -ge $((woke_at + BOUND * 1000 - 1000)) ] || fail "(3) second stall escalated before bound"

    echo "j09: [013] (3)(4)"
    hold_tend 20
is_accepted() { [ "$(jn_task_state "$1")" = accepted ]; }
for id in $healthy; do wait_for 60 is_accepted "$id" || fail "(4) healthy task #$id not accepted"; done
assert_eq "$(stall_digests "$task_quiet")" 2 "(3) escalations of #$task_quiet"
assert_eq "$(stall_tags "$task_quiet")" 2 "(3) stall tags of #$task_quiet"
for id in $healthy; do assert_eq "$(stall_digests "$id")" 0 "(4) escalations of healthy #$id"; done
others=$(q "select count(*) from ($JN_DIGEST_TAGS) d where d.tag like '% stall-%' and d.tag not like 'session_resident_quiet stall-$task_quiet-%'")
assert_eq "$others" 0 "(4) stall escalations for other tasks"
[ "$(jn_task_state "$task_quiet")" = delivered ] || harness "quiet task left delivered"

jn_wait_subshell "$s012_pid" "j09: [012]"
s012_pid=""
jn_wait_subshell "$s026_pid" "j09: [026]"
s026_pid=""

echo "j09: stalls, cancel isolation, and budget overrun continuation hold"
exit 0
