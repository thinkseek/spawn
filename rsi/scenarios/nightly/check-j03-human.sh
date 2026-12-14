#!/bin/sh
# Journey j03, the human: folds 015 (1)-(4) (inputs to a busy session wait,
# type once in order across loop restart, fail on stop, alongside dispatcher)
# and 038 (1)-(5) (named keys via CLI and /api/session/<id>/key overtake waits,
# refused when stopped, closed key set).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=j03
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"
jn_init_herdr_world j03 bb_j03_human j03 psql git jq od bash sed grep curl awk
KWORK=$WORK/k k_pid=""
mkdir -p "$KWORK"
cleanup() {
    bb_scenario_kill_pid "$k_pid"
    k_pid=""
    [ ! -s "$KWORK/serve.pid" ] || kill "$(cat "$KWORK/serve.pid")" 2>/dev/null || true
    stop_loop
    herdr_cleanup
    bb_scenario_database_drop
    bb_scenario_remove_work_writable
}
finish() {
    bb_finish_begin
    if [ "$rc" -ne 0 ]; then
        jn_dump_tail "j03: the loop's last lines" "$WORK/loop.log" 15
        jn_dump_tail "j03: echo engine (015)" "$WORK/engine.log" 25
        jn_dump_tail "j03: keys engine (038)" "$KWORK/engine.log" 25
        if [ -n "$database_made" ]; then
            echo "j03: residents' commands:" >&2
            psql -d "$SPAWN_DB_NAME" -tA -c "select id, session_id, principal, idempotency_key, state, succeeded,
                    left(coalesce(error, ''), 160)
                from spawn_commands where session_id in ('session_resident_echo', 'session_resident_keys')
               order by id" >&2 2>/dev/null || true
        fi
    fi
    cleanup
    jn_finish_exit "$rc" j03
}
trap finish EXIT
trap 'exit 130' INT TERM

bb_scenario_database_create
fail() { bb_scenario_assert_database "$@"; asserted=1; echo "blackbox: [015] $*" >&2; exit 1; }
repo=$WORK/repo.git
jn_seed_bares "$WORK/seed" "$repo"

jn_write_engine "$WORK/claude-echo" <<'ENGINE'
log() { printf '%s %s %s\n' "$1" "$(date +%s.%N)" "$2" >>"$BB_WORK/engine.log"; }
partial=
readline() {
  chunk=
  if IFS= read -r -t "$1" chunk; then
    typed=$partial$chunk
    partial=
    return 0
  fi
  partial=$partial$chunk
  return 1
}
tool() { tool_use "$1"; tool_res "$1"; }
calls=0
run_turn() {
  end=$(($(date +%s) + $1))
  next=0
  printf '\n✻ Churning… (esc to interrupt)\n❯ '
  while [ "$(date +%s)" -lt "$end" ]; do
    if [ "$(date +%s)" -ge "$next" ]; then
      calls=$((calls + 1))
      tool "toolu_${SPAWN_EXECUTION_ID}_$2_$calls"
      printf '\n✻ Churning… (esc to interrupt)\n❯ '
      next=$(($(date +%s) + 2))
    fi
    if readline 0.5; then log during "$typed"; fi
  done
  line '"type":"system","subtype":"turn_duration","durationMs":1'
  printf '\n✻ Churned for %ss · done\n❯ ' "$1"
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0 job= turns=0
while :; do
  if readline 1; then
    log got "$typed"
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$typed" in
    *"BB:BUSY "*) [ -n "$job" ] || job="busy ${typed#*BB:BUSY }" ;;
    *"BB:NOTE "*) [ -n "$job" ] || job="note ${typed#*BB:NOTE }" ;;
    esac
  elif [ "$pending" = 1 ] && [ -z "$partial" ]; then
    turns=$((turns + 1))
    # shellcheck disable=SC2086
    set -- ${job:-note other}
    case "$1" in
    busy) log busy-start "$3"; run_turn "$2" "t$turns"; log busy-end "$3" ;;
    note) run_turn 4 "t$turns"; log note-end "$2" ;;
    esac
    job= pending=0
  fi
done
ENGINE

jn_write_engine "$WORK/claude-keys" <<'ENGINE'
log() { printf '%s %s %s\n' "$1" "$(date +%s.%N)" "$2" >>"$BB_WORK/engine.log"; }
stty raw -echo 2>/dev/null
calls=0 turn_end= tag= kind= next_tool=0 drawn=
unspin() { if [ -n "$drawn" ]; then printf '\r\033[2K\033[1A\r\033[2K'; else printf '\r\n'; fi; drawn=; }
spinner() { unspin; printf '✻ Churning… (esc to interrupt)\r\n❯ '; drawn=1; }
end_turn() {
  case "$1" in
  interrupted)
    line '"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}'
    unspin
    printf '  ⎿  Interrupted · What should Claude do instead?\r\n\r\n❯ ' ;;
  *)
    line '"type":"system","subtype":"turn_duration","durationMs":1'
    unspin
    printf '✻ Churned for 4s · done\r\n❯ ' ;;
  esac
  turn_end=
}
state() { if [ -n "$turn_end" ]; then echo busy; else echo idle; fi; }
key() {
  log key "$1 $(state)"
  if [ "$1" = escape ] && [ -n "$turn_end" ]; then
    log interrupted "$tag"
    end_turn interrupted
  fi
}
text() {
  if [ -n "$turn_end" ]; then log during "$1"; return; fi
  log got "$1"
  printf 'you: %s\r\n' "$1"
  line '"type":"user","message":{"role":"user","content":"prompt"}'
  case "$1" in
  *"BB:BUSY "*)
    # shellcheck disable=SC2086
    set -- ${1#*BB:BUSY }
    turn_end=$(($(date +%s) + $1)) tag=$2 kind=busy
    log busy-start "$tag" ;;
  *) turn_end=$(($(date +%s) + 4)) tag=$1 kind=note ;;
  esac
  next_tool=0
  spinner
}
flush() { case "$buf" in y | n) key "$buf"; buf= ;; esac; }
printf 'Welcome to Claude Code\r\n\r\n❯ '
buf= quiet=0
while :; do
  now=$(date +%s)
  if [ -n "$turn_end" ] && [ "$now" -ge "$turn_end" ]; then log "$kind-end" "$tag"; end_turn done; fi
  if [ -n "$turn_end" ] && [ "$now" -ge "$next_tool" ]; then
    calls=$((calls + 1))
    tool_use "toolu_${SPAWN_EXECUTION_ID}_$calls"
    tool_res "toolu_${SPAWN_EXECUTION_ID}_$calls"
    spinner
    next_tool=$((now + 2))
  fi
  c=
  if IFS= read -r -s -n 1 -d '' -t 0.3 c || [ -n "$c" ]; then
    quiet=0
    case "$c" in
    $'\e')
      rest=
      IFS= read -r -s -n 2 -d '' -t 0.05 rest || true
      flush
      case "$rest" in
      '') key escape ;; '[A') key up ;; '[B') key down ;; '[C') key right ;; '[D') key left ;;
      *) key "other-$(printf '%s' "$rest" | od -An -tx1 | tr -d ' ')" ;;
      esac ;;
    $'\r' | $'\n')
      if [ -z "$buf" ]; then key enter; else text "$buf"; buf=; fi ;;
    *) flush; buf=$buf$c ;;
    esac
  else
    quiet=$((quiet + 1))
    [ "$quiet" -lt 3 ] || flush
  fi
done
ENGINE

cat >"$WORK/claude" <<EOF
#!/bin/sh
case "\${SPAWN_SESSION_ID-}" in
session_resident_keys) BB_WORK='$KWORK'; export BB_WORK; exec '$WORK/claude-keys' "\$@" ;;
*) exec '$WORK/claude-echo' "\$@" ;;
esac
EOF
chmod 755 "$WORK/claude"

jn_clear_env
jn_export_loop_env "$repo" "$WORK/claude" 0
: >"$WORK/engine.log"
: >"$KWORK/engine.log"
bb_scenario_init_db

SESSION=session_resident_echo
AGENT=agent_resident_echo
send() {
    jn_submit_ok "$1" "$AGENT" "$SESSION" "$2" "$3"
    id=$(sed -n 's/^command=//p' "$WORK/out.txt")
    [ -n "$id" ] || harness "submit $2 printed no command id: $(out)"
    echo "$id"
}
say() { send "$1" "$2" "{\"type\":\"input\",\"text\":\"$3\"}"; }
state_of() { q "select state || ':' || coalesce(succeeded::text, '-') from spawn_commands where id = $1"; }
error_of() { q "select coalesce(error, '') from spawn_commands where id = $1"; }
finished() { [ "$(q "select state from spawn_commands where id = $1")" = finished ]; }
terminal() { [ "$(q "select state in ('finished', 'failed', 'cancelled') from spawn_commands where id = $1")" = t ]; }
succeeded() { [ "$(state_of "$1")" = finished:true ]; }
steps() {
    q "select count(*) from spawn_events
        where event_name = 'command.step' and source = 'bridge'
          and (kind -> 'detail' ->> 'command_id')::bigint = $1
          and kind -> 'detail' ->> 'step' = '$2'"
}
is_waiting() { [ "$(steps "$1" waiting)" -ge 1 ]; }
read_count() { grep -c "^$1 [0-9.]* .*$2" "$WORK/engine.log" || true; }
read_at() { grep "^$1 [0-9.]* .*$2" "$WORK/engine.log" | head -1 | cut -d' ' -f2; }
line_of() { grep -n "^$1 [0-9.]* .*$2" "$WORK/engine.log" | head -1 | cut -d: -f1; }
logged() { [ "$(read_count "$1" "$2")" -ge 1 ]; }
before() { awk -v a="$1" -v b="$2" 'BEGIN { exit !(a + 0 <= b + 0) }'; }
busy_seen() {
    [ "$(q "select count(*) from spawn_events
            where session_id = '$SESSION' and event_name = 'screen.observed'
              and kind -> 'detail' ->> 'state' = 'busy' and id > $1")" -ge 1 ]
}
last_event() { q "select coalesce(max(id), 0) from spawn_events"; }
judged_waiting() { [ "$(q "select coalesce(observation ->> 'state', '') from spawn_session_state where session_id = '$SESSION'")" = WAITING ]; }
no_typing_into_busy() {
    [ "$(read_count during '')" -eq 0 ] ||
        fail "$1: text was typed into a busy pane: $(grep '^during ' "$WORK/engine.log" | head -3 | tr '\n' ' ')"
}
open_turn() {
    mark=$(last_event)
    turn=$(say human "$1" "BB:BUSY $2 $3")
    wait_until 60 succeeded "$turn" || harness "turn $3 input failed ($(state_of "$turn") $(error_of "$turn"))"
    wait_until 30 logged busy-start "$3\$" || harness "turn $3 never started"
    wait_until 30 busy_seen "$mark" || harness "the Bridge never read the pane as Busy during turn $3"
}

# --- 038 part (parallel subshell): named keys ----------------------------------

keys_part() {
    WORK=$KWORK SESSION=session_resident_keys AGENT=agent_resident_keys
    harness() { : >"$WORK/harness"; echo "j03: [038] harness: $*" >&2; exit 2; }
    fail() { bb_scenario_assert_database "$@"; : >"$WORK/asserted"; echo "blackbox: [038] $*" >&2; exit 1; }
    submit() { capture "$SPAWN_BIN" submit --principal "$1" --agent "$AGENT" --session "$SESSION" --key "$2" --action "$3"; }
    press() {
        submit "$1" "$2" "{\"type\":\"key\",\"key\":\"$3\"}"
        [ "$status" -eq 0 ] || fail "spawn submit refused the key $3: $(err)"
        pressed=$(sed -n 's/^command=//p' "$WORK/out.txt")
        [ -n "$pressed" ] || harness "submit $2 printed no command id: $(out)"
    }
    finished_at() { q "select finished_at_ms from spawn_commands where id = $1"; }
    key_recorded() {
        succeeded "$1" || fail "$2: key command $1 finished $(state_of "$1"): $(error_of "$1")"
        assert_eq "$(q "select action ->> 'type' from spawn_commands where id = $1")" key "$2: action type of $1"
        assert_eq "$(steps "$1" pressing)" 1 "$2: 'pressing' steps of $1"
        assert_eq "$(steps "$1" pressed)" 1 "$2: 'pressed' steps of $1"
        for step in typing typed waiting; do assert_eq "$(steps "$1" "$step")" 0 "$2: '$step' steps of $1"; done
    }

    wait_until 120 judged_waiting || harness "the resident was never judged waiting at its prompt"

    echo "j03: [038 (1)] every named key arrives, once each, in order"
    ids=""
    for name in escape up down left right enter y n; do
        principal=human
        [ "$name" = down ] && principal=spawn_supervisor
        press "$principal" "bb-key-$name" "$name"
        ids="$ids $pressed"
    done
    for id in $ids; do
        wait_until 60 finished "$id" || fail "(1) key command $id did not finish within 60 s ($(state_of "$id"))"
        key_recorded "$id" "(1)"
    done
    wait_until 10 logged key "n " || fail "(1) engine never read n key: $(tr '\n' ' ' <"$WORK/engine.log")"
    sleep 2
    assert_eq "$(grep '^key ' "$WORK/engine.log" | cut -d' ' -f3 | tr '\n' ' ')" \
        "escape up down left right enter y n " "(1) keys read, in order"
    assert_eq "$(read_count got '')" 0 "(1) lines of text the engine read"
    assert_eq "$(q "select principal from spawn_commands where idempotency_key = 'bb-key-down'")" spawn_supervisor "(1) supervisor key principal"
    assert_eq "$(q "select count(*) from spawn_commands where action ->> 'type' = 'key' and principal = 'human'")" 7 "(1) human key commands"

    echo "j03: [038 (2)] a key does not wait, and overtakes a person's input that does"
    open_turn bb-busy 90 T2
    after=$(say human bb-after "BB:NOTE AFTER")
    wait_until 30 is_waiting "$after" || harness "input during turn never recorded waiting ($(state_of "$after"))"
    finished "$after" && harness "input finished before key: $(state_of "$after")"
    press human bb-esc escape
    esc=$pressed
    wait_until 30 finished "$esc" || fail "(2) Esc did not finish within 30 s ($(state_of "$esc"))"
    key_recorded "$esc" "(2)"
    logged key "escape busy" || fail "(2) Esc did not reach pane while busy"
    logged interrupted T2 || fail "(2) long turn was not interrupted by Esc"
    pressed_at=$(q "select max(id) from spawn_events where event_name = 'command.step' and (kind -> 'detail' ->> 'command_id')::bigint = $esc and kind -> 'detail' ->> 'step' = 'pressed'")
    turn_stopped_after() { [ "$(q "select count(*) from spawn_events where session_id = '$SESSION' and event_name = 'turn.stopped' and id > $pressed_at")" -ge 1 ]; }
    wait_until 30 turn_stopped_after || fail "(2) no turn.stopped recorded after Esc"
    wait_until 60 finished "$after" || fail "(2) waiting input did not finish within 60 s of Esc ($(state_of "$after"))"
    succeeded "$after" || fail "(2) waiting input finished $(state_of "$after"): $(error_of "$after")"
    [ "$(finished_at "$esc")" -le "$(finished_at "$after")" ] || fail "(2) Esc finished after waiting input"
    [ "$after" -lt "$esc" ] || harness "input command id is not before Esc"
    wait_until 20 logged got "BB:NOTE AFTER" || fail "(2) engine never read waiting input"
    assert_eq "$(read_count got 'BB:NOTE AFTER')" 1 "(2) times engine read waiting input"
    [ "$(line_of key 'escape busy')" -lt "$(line_of got 'BB:NOTE AFTER')" ] || fail "(2) waiting input reached engine before Esc"
    no_typing_into_busy "(2)"
    wait_until 30 logged note-end "BB:NOTE AFTER" || harness "input's turn never ended"

    echo "j03: [038 (3)] the page's path: POST /api/session/<id>/key"
    bb_make_stub_web "$WORK/web"
    bb_start_serve_web "$WORK/web"
    echo "$serve_pid" >"$WORK/serve.pid"
    post_key() {
        code=$(bb_http "$WORK/key.json" -X POST -H 'Content-Type: application/json' -H "Origin: $base" \
            --data "$3" "$base/api/session/$2/key")
        [ "$code" = "$1" ] || fail "$4 answered $code, not $1: $(head -c 300 "$WORK/key.json")"
    }
    before_keys=$(read_count key '')
    post_key 202 "$SESSION" '{"name":"up","key":"bb-page-up"}' "(3) POST /api/session/$SESSION/key"
    page=$(jq -r '.command_id' "$WORK/key.json")
    [ -n "$page" ] && [ "$page" != null ] || fail "(3) page key answered no command id: $(cat "$WORK/key.json")"
    wait_until 30 finished "$page" || fail "(3) page key did not finish within 30 s ($(state_of "$page"))"
    key_recorded "$page" "(3)"
    assert_eq "$(q "select principal from spawn_commands where id = $page")" human "(3) page key principal"
    post_key 202 "$SESSION" '{"name":"up","key":"bb-page-up"}' "(3) repeated key"
    assert_eq "$(jq -r '.command_id' "$WORK/key.json")" "$page" "(3) repeated key returns same command"
    sleep 2
    assert_eq "$(read_count key '')" "$((before_keys + 1))" "(3) keys read from page"
    post_key 400 "$SESSION" '{"name":"f1","key":"bb-page-f1"}' "(3) invalid key"
    post_key 404 session_nobody '{"name":"up","key":"bb-page-nobody"}' "(3) unknown session"

    echo "j03: [038 (4)] refused when nothing runs"
    stop=$(send human bb-k-stop '{"type":"stop"}')
    wait_until 120 succeeded "$stop" || harness "stop did not succeed ($(state_of "$stop"))"
    [ "$(q "select coalesce(live::text, 'false') from agent_status where session_id = '$SESSION'")" != true ] ||
        harness "session still runs after stop"
    commands_before=$(q "select count(*) from spawn_commands where session_id = '$SESSION'")
    post_key 409 "$SESSION" '{"name":"escape","key":"bb-page-stopped"}' "(4) key to stopped session"
    jq -r '.error' "$WORK/key.json" | grep -q 'runs no execution' || fail "(4) refusal missing 'runs no execution'"
    assert_eq "$(q "select count(*) from spawn_commands where session_id = '$SESSION'")" "$commands_before" "(4) commands after refused key"
    press spawn_supervisor bb-key-stopped escape
    late=$pressed
    wait_until 30 terminal "$late" || fail "(4) supervisor key to stopped session did not finish ($(state_of "$late"))"
    assert_eq "$(state_of "$late")" failed:false "(4) supervisor key to stopped session"
    error_of "$late" | grep -q 'runs no execution' || fail "(4) error missing 'runs no execution': $(error_of "$late")"
    assert_eq "$(steps "$late" pressing)" 0 "(4) pressing steps of key to stopped session"

    echo "j03: [038 (5)] the set is closed: a key outside it is not a command action"
    commands_before=$(q "select count(*) from spawn_commands where session_id = '$SESSION'")
    submit human bb-key-f1 '{"type":"key","key":"f1"}'
    [ "$status" -ne 0 ] || fail "(5) spawn submit took key outside set: $(out)"
    assert_eq "$(q "select count(*) from spawn_commands where session_id = '$SESSION'")" "$commands_before" "(5) commands after refused key"
    echo "j03: [038] named keys hold"
}

keys_poll() {
    if [ -f "$KWORK/asserted" ]; then
        asserted=1
        echo "j03: the 038 part failed an assertion" >&2
        exit 1
    fi
    [ ! -f "$KWORK/harness" ] || harness "the 038 part failed (see above)"
}

mission=$(jn_mission_add "015 inputs wait")
jn_mission_add "038 named keys" >/dev/null
jn_resident_add echo "Owns the 015 inputs." --start
jn_resident_add keys "Owns the 038 keys." --start
start_loop
wait_until 120 judged_waiting || harness "the resident was never judged waiting at its prompt"

echo "j03: [015 (1)] waiting, not refused: two inputs sent while a 30 s turn runs"
open_turn bb-busy-first 30 first
one=$(say human bb-note-one "BB:NOTE one")
sleep 1
two=$(say spawn_supervisor bb-note-two "BB:NOTE two")
sleep 12
logged busy-end "first\$" && harness "the first turn ended before the inputs could be checked"
for id in "$one" "$two"; do
    finished "$id" && fail "(1) input $id finished $(state_of "$id") instead of waiting"
    is_waiting "$id" || fail "(1) input $id waits unrecorded: no command.step 'waiting'"
    assert_eq "$(steps "$id" waiting)" 1 "(1) 'waiting' records of input $id"
done
assert_eq "$(read_count got 'BB:NOTE')" 0 "(1) notes read while turn ran"
no_typing_into_busy "(1)"

echo "j03: [015 (2)] typed when the turn ends, in order, at most once, across a loop restart"
stop_loop
start_loop
( keys_part ) &
k_pid=$!
wait_until 60 logged busy-end "first\$" || harness "the first turn never ended"
both_finished() { finished "$one" && finished "$two"; }
wait_until 180 both_finished || fail "(2) waiting inputs did not finish within 180 s (one: $(state_of "$one"), two: $(state_of "$two"))"
for id in "$one" "$two"; do
    succeeded "$id" || fail "(2) waiting input $id finished $(state_of "$id"): $(error_of "$id")"
    assert_eq "$(steps "$id" typed)" 1 "(2) 'typed' records of input $id"
done
wait_until 30 logged note-end "two\$" || harness "second note's turn never ended"
assert_eq "$(read_count got 'BB:NOTE one')" 1 "(2) times engine read first input"
assert_eq "$(read_count got 'BB:NOTE two')" 1 "(2) times engine read second input"
[ "$(line_of got 'BB:NOTE one')" -lt "$(line_of got 'BB:NOTE two')" ] || fail "(2) second input arrived before first"
before "$(read_at busy-end 'first$')" "$(read_at got 'BB:NOTE one')" || fail "(2) first input arrived before long turn ended"
before "$(read_at note-end 'one$')" "$(read_at got 'BB:NOTE two')" || fail "(2) second input arrived before first turn ended"
no_typing_into_busy "(2)"
keys_poll

echo "j03: [015 (3)] stopped first: an input waiting behind a 120 s turn, then a stop"
wait_until 60 judged_waiting || harness "resident not judged waiting after notes"
open_turn bb-busy-third 120 third
three=$(say human bb-note-three "BB:NOTE three")
echo "j03: [015 (1)] an input sent during turn third is recorded waiting"
wait_until 15 is_waiting "$three" || fail "(1) input $three not recorded waiting ($(state_of "$three"))"
stop=$(send human bb-stop '{"type":"stop"}')
wait_until 60 finished "$stop" || fail "(3) stop not handled within 60 s ($(state_of "$stop"))"
succeeded "$stop" || fail "(3) stop finished $(state_of "$stop"): $(error_of "$stop")"
logged busy-end "third\$" && harness "turn third ended before the stop"
wait_until 30 finished "$three" || fail "(3) input $three still waits after stop ($(state_of "$three"))"
succeeded "$three" && fail "(3) input $three succeeded though stopped before its turn"
error=$(error_of "$three")
printf '%s' "$error" | grep -qi stopped || fail "(3) input $three failed without saying stopped: [$error]"
assert_eq "$(steps "$three" typing)" 0 "(3) 'typing' records of input $three"
assert_eq "$(read_count got 'BB:NOTE three')" 0 "(3) times engine read input three"
no_typing_into_busy "(3)"
keys_poll

send bb-harness bb-resume '{"type":"resume"}' >/dev/null
wait_until 120 judged_waiting || harness "resumed resident never judged waiting"

echo "j03: [015 (4)] the dispatcher's contract holds"
open_turn bb-busy-second 12 second
four=$(say human bb-note-four "BB:NOTE four")
echo "j03: [015 (1)] an input sent during turn second is recorded waiting"
wait_until 15 is_waiting "$four" || fail "(1) input $four not recorded waiting ($(state_of "$four"))"
task=$(jn_task_assign "$mission" resident echo "BB:NOTE task")
logged busy-end "second\$" && harness "turn second ended before task was assigned"
delivered() { [ "$(jn_task_state "$task")" = delivered ]; }
wait_until 60 logged busy-end "second\$" || harness "turn second never ended"
wait_until 240 delivered || fail "(4) task #$task not delivered within 240 s ($(jn_task_state "$task"); four $(state_of "$four"))"
succeeded "$four" || fail "(4) waiting input $four finished $(state_of "$four"): $(error_of "$four")"
wait_until 30 logged note-end "task\$" || harness "task's turn never ended"
assert_eq "$(read_count got 'BB:NOTE four')" 1 "(4) times engine read input four"
assert_eq "$(read_count got 'BB:NOTE task')" 1 "(4) times engine read task"
[ "$(line_of got 'BB:NOTE four')" -lt "$(line_of got 'BB:NOTE task')" ] || fail "(4) task reached engine before input four"
DELIVERIES="from spawn_commands where session_id = '$SESSION' and principal = 'spawn-dispatch'
              and action ->> 'type' = 'input' and idempotency_key like 'deliver-$task-%'"
assert_eq "$(q "select count(*) $DELIVERIES and state = 'finished' and succeeded")" 1 "(4) deliveries succeeded"
refused=$(q "select count(*) $DELIVERIES and state in ('finished', 'failed') and not succeeded
              and coalesce(error, '') not like '%does not accept input%'")
[ "$refused" -eq 0 ] || fail "(4) delivery failed otherwise than immediate refusal"
dispatcher_waiting=$(q "select count(*) from spawn_events e join spawn_commands c
                         on c.id = (e.kind -> 'detail' ->> 'command_id')::bigint
                        where e.event_name = 'command.step' and e.kind -> 'detail' ->> 'step' = 'waiting'
                          and c.principal = 'spawn-dispatch'")
assert_eq "$dispatcher_waiting" 0 "(4) dispatcher inputs recorded waiting"
no_typing_into_busy "(4)"

k_rc=0
wait "$k_pid" || k_rc=$?
k_pid=""
keys_poll
[ "$k_rc" -eq 0 ] || harness "the 038 part exited $k_rc"

echo "j03: owner control paths (015 waiting inputs + 038 named keys) hold"
exit 0
