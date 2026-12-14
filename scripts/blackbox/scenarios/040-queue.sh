#!/bin/sh
# Queue ordering, idempotency, per-session head claiming, and finish fencing.
worker=$SPAWN_WORKER
qeq() { assert_eq "$(scalar "$1")" "$2" "$3"; }
submit_stop() { # <agent> <session> <key> <label>
    capture "$SPAWN_BIN" submit --principal spawn --agent "$1" --session "$2" --key "$3" --action '{"type":"stop"}'
    assert_eq "$status" 0 "$4"
    line=$(out)
    case "$line" in command=?*) value=${line#command=} ;; *) fail "submit printed [$line], expected command=<id>" ;; esac
    case "$value" in '' | *[!0-9]*) fail "submit printed a non-numeric command id: [$value]" ;; esac
    cmd_id=$value
}

capture "$SPAWN_BIN" init-db
assert_eq "$status" 0 "init-db exit"
assert_contains "$(out)" "schema installed" "init-db output"

# --- repeated idempotency key queues nothing ---
submit_stop agent_q1 session_q1 key_a1 "first submit exit"; cmd1=$cmd_id
qeq "select state from spawn_commands where id = $cmd1" pending "fresh command pending"
qeq "select lease_attempt from spawn_commands where id = $cmd1" 0 "fresh lease_attempt 0"
qeq "select coalesce(lease_worker, 'null') from spawn_commands where id = $cmd1" null "fresh no lease_worker"

submit_stop agent_q1 session_q1 key_a1 "repeated submit exit"
assert_eq "$cmd_id" "$cmd1" "repeated key returns stored command id"
qeq "select count(*) from spawn_commands where principal = 'spawn' and idempotency_key = 'key_a1'" 1 "one row per key"
qeq "select count(*) from spawn_events where event_name = 'command.accepted' and kind->'detail'->>'command_id' = '$cmd1'" 1 "no second accepted event"

submit_stop agent_q2 session_q2 key_a1 "repeat with another session exit"
assert_eq "$cmd_id" "$cmd1" "stored key wins over new session"
qeq "select count(*) from spawn_commands where session_id = 'session_q2'" 0 "rejected repeat queues nothing"

# --- one claim takes one head, per session ---
submit_stop agent_q1 session_q1 key_a2 "second command of session_q1 exit"; cmd2=$cmd_id
[ "$cmd2" != "$cmd1" ] || fail "second submit reused first command id"
submit_stop agent_q2 session_q2 key_b1 "command of session_q2 exit"; cmd3=$cmd_id

assert_eq "$(sql "select out_id, out_attempt from spawn_claim('$worker', 3600000)")" "$cmd1|1" "first claim takes session_q1 head"
qeq "select lease_worker from spawn_commands where id = $cmd1" "$worker" "claim records lease_worker"
qeq "select lease_attempt from spawn_commands where id = $cmd1" 1 "claim increments lease_attempt"
qeq "select state from spawn_commands where id = $cmd1" pending "claim leaves pending"
qeq "select lease_until_ms > spawn_now_ms() from spawn_commands where id = $cmd1" t "claim writes live lease_until_ms"

qeq "select state from spawn_commands where id = $cmd2" pending "second command stays pending"
qeq "select lease_attempt from spawn_commands where id = $cmd2" 0 "second command lease_attempt 0"
qeq "select coalesce(lease_worker, 'null') from spawn_commands where id = $cmd2" null "second command no lease_worker"

assert_eq "$(sql "select out_id, out_attempt from spawn_claim('$worker', 3600000)")" "$cmd3|1" "next claim takes other session"
qeq "select count(*) from spawn_claim('$worker', 3600000)" 0 "live leases leave nothing claimable"

# --- one tick hands each open session to worker ---
submit_stop agent_q3 session_q3 key_c1 "command of session_q3 exit"; cmd4=$cmd_id
submit_stop agent_q4 session_q4 key_c2 "command of session_q4 exit"; cmd5=$cmd_id

capture "$SPAWN_BIN" tick
assert_eq "$status" 0 "tick exit"
assert_contains "$(out)" "commands=2 observations=" "tick handles unleased sessions"
for cmd in "$cmd4" "$cmd5"; do
    qeq "select state from spawn_commands where id = $cmd" finished "tick finishes $cmd"
    qeq "select lease_worker from spawn_commands where id = $cmd" "$worker" "tick leases $cmd"
    qeq "select lease_attempt from spawn_commands where id = $cmd" 1 "tick claims $cmd once"
    qeq "select succeeded from spawn_commands where id = $cmd" t "stop succeeds $cmd"
done
qeq "select state from spawn_commands where id = $cmd1" pending "tick leaves held head pending"
qeq "select lease_attempt from spawn_commands where id = $cmd2" 0 "tick leaves blocked command unclaimed"

# --- finish fencing and release of session head ---
qeq "select spawn_finish($cmd1, 0, true, null)" stale "stale attempt rejected"
qeq "select state from spawn_commands where id = $cmd1" pending "rejected finish leaves open"
qeq "select spawn_finish($cmd1, 1, true, null)" done "current attempt accepted"
qeq "select state from spawn_commands where id = $cmd1" finished "accepted finish closes command"
qeq "select succeeded from spawn_commands where id = $cmd1" t "accepted finish records outcome"
qeq "select finished_at_ms is not null from spawn_commands where id = $cmd1" t "accepted finish records finished_at_ms"
assert_eq "$(sql "select out_id, out_attempt from spawn_claim('$worker', 3600000)")" "$cmd2|1" "finishing head releases next command"
