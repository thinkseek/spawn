#!/bin/sh
# Journey j07, recover (b): folds 028 (6)-(10) (person stop, 30 s DB outage,
# host restart, full disk ENOSPC, branch integrity).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=j07
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"
jn_rec_init j07 bb_j07_recover forward_pid
real_df=$(command -v df) || harness "df is not installed"

pg_url_parse "$SPAWN_TEST_DATABASE_URL"
case "$pg_url_host" in
/*) upstream="$pg_url_host/.s.PGSQL.$pg_url_port" ;;
"") upstream="/run/postgresql/.s.PGSQL.$pg_url_port" ;;
*) upstream="$pg_url_host:$pg_url_port" ;;
esac
forward_dir=$WORK/db
loop_url="$pg_url_scheme://${pg_url_userinfo:+$pg_url_userinfo@}$(pg_url_encode_host "$forward_dir"):$pg_url_port/$SPAWN_DB_NAME"
[ -z "$pg_url_options" ] || loop_url="$loop_url?$pg_url_options"
mkdir -p "$WORK/bin" "$forward_dir"

cat >"$WORK/forward.py" <<'EOF'
import os, socket, sys, threading, time
listen, upstream, cut = sys.argv[1:4]
lock, pairs = threading.Lock(), []
def connect():
    if upstream.startswith("/"):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(upstream)
        return s
    host, port = upstream.rsplit(":", 1)
    return socket.create_connection((host, int(port)))
def close(s):
    for fn in (lambda: s.shutdown(socket.SHUT_RDWR), s.close):
        try: fn()
        except OSError: pass
def pump(a, b):
    try:
        while data := a.recv(65536): b.sendall(data)
    except OSError: pass
    close(a); close(b)
def watch():
    while True:
        if os.path.exists(cut):
            with lock: live, pairs[:] = list(pairs), []
            for a, b in live: close(a); close(b)
        time.sleep(0.1)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(listen); srv.listen(128)
threading.Thread(target=watch, daemon=True).start()
while True:
    c, _ = srv.accept()
    if os.path.exists(cut): close(c); continue
    try: up = connect()
    except OSError: close(c); continue
    with lock: pairs.append((c, up))
    for x, y in ((c, up), (up, c)): threading.Thread(target=pump, args=(x, y), daemon=True).start()
EOF

cat >"$WORK/bin/df" <<EOF
#!/bin/sh
if [ -f "\$BB_WORK/df.low" ]; then
    last=
    for word in "\$@"; do last=\$word; done
    free=\$(cat "\$BB_WORK/df.low")
    printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
    printf 'bbfs 10485760 %s %s 99%% %s\n' "\$((10485760 - free))" "\$free" "\$last"
    exit 0
fi
exec '$real_df' "\$@"
EOF
chmod 755 "$WORK/bin/df"

python3 -I "$WORK/relay.py" "$WORK" >"$WORK/relay.out" 2>&1 &
relay_pid=$!
python3 -I "$WORK/forward.py" "$forward_dir/.s.PGSQL.$pg_url_port" "$upstream" "$WORK/db.cut" >"$WORK/forward.out" 2>&1 &
forward_pid=$!
both_ready() { [ -s "$WORK/relay.port" ] && [ -S "$forward_dir/.s.PGSQL.$pg_url_port" ]; }
jn_wait_for 10 0.1 both_ready || harness "the fake relay or forwarder did not start: $(cat "$WORK/relay.out" "$WORK/forward.out")"
relay_port=$(cat "$WORK/relay.port")
jn_recover_credentials "bb-token-1-$run" "$(($(date +%s) * 1000 + 3600000))"

jn_recover_export_env "$loop_url" "$relay_port"
PATH=$WORK/bin:$PATH
export PATH
bb_scenario_init_db

# --- the agents ----------------------------------------------------------------

mission=$(jn_mission_add "028 recovery")
labels="w1 w2 w3 w4 w5 stop keeper"
jn_rec_assign_labels "$mission" "$labels"

jn_start_run_loop
jn_rec_wait_working "$labels"
note "every agent works: $(for l in $labels; do printf '%s=%s ' "$l" "$(jn_rec_branch_lines "$(jn_rec_get "$l" agent)")"; done)"

working_subjects() {
    subjects=""
    for label in w1 w2 w3 w4 w5 keeper; do
        jn_rec_working "$(jn_rec_get "$label" agent)" && subjects="$subjects $label" || true
    done
    [ -n "$subjects" ] || harness "no agent works before $1"
    for label in $subjects; do jn_rec_snapshot "$label"; done
}

# --- (6) a person stops a worker -----------------------------------------------

echo "j07: [028 (6)] a person stops a worker"
jn_rec_snapshot stop
t0=$(jn_now_ms)
jn_submit_ok bb-person "$(jn_rec_get stop agent)" "$(jn_rec_get stop session)" "bb-stop-$(jn_rec_get stop task)" '{"type":"stop"}'
jn_rec_put stop stop_command "$(q "select id from spawn_commands where idempotency_key = 'bb-stop-$(jn_rec_get stop task)'")"
until { [ -n "$(jn_rec_ended_at "$(jn_rec_get stop session)" "$(jn_rec_get stop exec)")" ] &&
    [ -n "$(jn_rec_interrupted "$(jn_rec_get stop exec)" "$(jn_rec_get stop fault)")" ]; } ||
    [ "$(jn_now_ms)" -ge $((t0 + 15000)) ]; do sleep 0.5; done

# --- (7) database unavailable for 30 s -----------------------------------------

working_subjects "the database outage"
cut=$(jn_now_ms)
: >"$WORK/db.cut"
while [ "$(jn_now_ms)" -lt $((cut + 30000)) ]; do sleep 0.5; done
for label in $subjects; do jn_rec_put "$label" written "$(jn_rec_last_line "$(jn_rec_get "$label" agent)" | cut -d' ' -f2)"; done
uncut=$(jn_now_ms)
rm -f "$WORK/db.cut"
deadline=$((uncut + 30000))
for label in $subjects; do
    agent=$(jn_rec_get "$label" agent)
    until [ "$(jn_rec_branch_lines "$agent")" -ge "$(jn_rec_get "$label" written)" ] || [ "$(jn_now_ms)" -ge "$deadline" ]; do sleep 0.5; done
    jn_rec_put "$label" caught "$(jn_now_ms)"
done
echo "j07: [028 (7)] database cut 30 s: the loop does not exit, no engine ends, interrupted database_unavailable, wait, cleared, the outage's work on each branch within 15 s"
exits=$(jn_rec_loop_exits_since "$cut")
exited_at=$(awk -v t="$cut" '$2 == "exit" && $1 >= t { print $1; exit }' "$WORK/loop-runs.log")
[ "$exits" -eq 0 ] ||
    measured_fail "(7) the loop exited $(jn_secs $((exited_at - cut))) s into a 30 s outage of its database ($(grep -c . "$WORK/loop-runs.log") starts and exits)"
for label in $subjects; do
    agent=$(jn_rec_get "$label" agent) exec=$(jn_rec_get "$label" exec) caught=$(jn_rec_get "$label" caught)
    [ "$(jn_rec_branch_lines "$agent")" -ge "$(jn_rec_get "$label" written)" ] && [ "$((caught - uncut))" -le 15000 ] ||
        measured_fail "(7) $agent's work reached its branch $(jn_secs $((caught - uncut))) s after recovery ($(jn_rec_branch_lines "$agent") of $(jn_rec_get "$label" written) lines); within 15 s"
    [ -z "$(jn_rec_ended_at "$(jn_rec_get "$label" session)" "$exec")" ] ||
        measured_fail "(7) $agent's execution $exec ended in the database outage ($(jn_rec_end_of "$(jn_rec_get "$label" session)" "$exec"))"
    if jn_rec_check_int 7 "$exec" "$cut" \
        ".cause == \"database_unavailable\" and .path == \"wait\" and .evidence.from_ms >= ($cut - 2000) and .evidence.to_ms <= ($uncut + 15000) and .evidence.failed_passes >= 2" \
        "$agent ran through a 30 s database outage and no execution.interrupted names it (database_unavailable)" \
        "$agent's interruption is not database_unavailable, path wait, with outage window and failed passes"; then
        jn_rec_check_cleared 7 "$exec" "$cut" "$cut" 0 "$agent's database wait"
    fi
    note "(7) $agent: the outage's work on its branch $(jn_secs $((caught - uncut))) s after it ended"
done
note "(7) the loop exited $exits times in and after the outage${exited_at:+, first $(jn_secs $((exited_at - cut))) s into it}"

# --- (6) judged >= 45 s after stop ---------------------------------------------

while [ "$(jn_now_ms)" -lt $((t0 + 45000)) ]; do sleep 0.5; done
echo "j07: [028 (6)] stop: interrupted stopped (the Stop's command id), final, no revival, the branch holds every line"
label=stop
agent=$(jn_rec_get $label agent) session=$(jn_rec_get $label session) exec=$(jn_rec_get $label exec)
written=$(jn_rec_last_line "$agent" | cut -d' ' -f2)
jn_rec_check_int 6 "$exec" "$(jn_rec_get $label fault)" \
    ".cause == \"stopped\" and .path == \"final\" and (.evidence.command_id | tostring) == \"$(jn_rec_get $label stop_command)\"" \
    "$agent was stopped by a person (command $(jn_rec_get $label stop_command)) and no execution.interrupted names it ($(jn_rec_end_of "$session" "$exec"))" \
    "$agent's interruption is not stopped, path final, naming the stop command" || true
[ -z "$(jn_rec_commands_after "$session" "$(jn_rec_get $label command)")" ] && [ -z "$(jn_rec_turn_after "$agent" "$t0")" ] ||
    measured_fail "(6) $agent was revived after a person stopped it: $(jn_rec_describe $label "$t0" "$(jn_rec_get $label command)")"
[ "$(jn_rec_branch_lines "$agent")" -ge "$written" ] && [ "$(jn_rec_branch_valid "$agent")" = valid ] ||
    measured_fail "(6) $agent's branch holds $(jn_rec_branch_lines "$agent") lines ($(jn_rec_branch_valid "$agent")) after its stop; it wrote $written"
note "(6) stop: $(jn_rec_describe $label "$t0" "$(jn_rec_get $label command)"); branch holds $(jn_rec_branch_lines "$agent") of $written lines"

# --- (8) host restart ----------------------------------------------------------

sleep 3
working_subjects "the host restart"
restart=$(jn_now_ms)
stop_loop
herdr_kill_server
sleep 2
for label in $subjects; do jn_rec_put "$label" written "$(jn_rec_last_line "$(jn_rec_get "$label" agent)" | cut -d' ' -f2)"; done
started=$(jn_now_ms)
jn_start_run_loop
deadline=$((started + 40000))
for label in $subjects; do
    agent=$(jn_rec_get "$label" agent)
    until [ -n "$(jn_rec_turn_after "$agent" "$started")" ] || [ "$(jn_now_ms)" -ge "$deadline" ]; do sleep 0.5; done
done
echo "j07: [028 (8)] host restart: interrupted host_restart (terminal server gone), resume by key, works again in its native session within 20 s with every line"
for label in $subjects; do
    agent=$(jn_rec_get "$label" agent) session=$(jn_rec_get "$label" session) exec=$(jn_rec_get "$label" exec)
    if jn_rec_check_int 8 "$exec" "$restart" \
        '.cause == "host_restart" and .path == "resume" and .evidence.terminal_server == "gone"' \
        "$agent died with the host and no execution.interrupted names it ($(jn_rec_end_of "$session" "$exec")): $(jn_rec_describe "$label" "$restart" "$(jn_rec_get "$label" command)")" \
        "$agent's interruption is not host_restart, path resume, terminal server gone"; then
        attempt=$(jn_rec_attempt_of "$rec_json")
        [ "$(jn_rec_revival_key "$session" "$exec" "$attempt" | cut -d'|' -f2)" = resume ] ||
            measured_fail "(8) no resume recover-$exec-$attempt for $agent after the host restart"
    fi
    jn_rec_check_worked 8 "$label" "$started" resume 20000
    note "(8) $agent: $(jn_rec_describe "$label" "$restart" "$(jn_rec_get "$label" command)") (loop started $(jn_secs $((started - restart))) s after restart)"
done

# --- (9) disk full -------------------------------------------------------------

sleep 2
label=""
for candidate in w2 w1 keeper w4 w5; do
    if jn_rec_working "$(jn_rec_get "$candidate" agent)"; then label=$candidate && break; fi
done
[ -n "$label" ] || harness "no agent works before the disk-full episode"
agent=$(jn_rec_get "$label" agent) session=$(jn_rec_get "$label" session)
jn_rec_snapshot "$label"
exec=$(jn_rec_get "$label" exec) full=$(jn_now_ms)
printf '102400\n' >"$WORK/df.low"
: >"$WORK/ctl/$agent.enospc"
until [ -n "$(jn_rec_ended_at "$session" "$exec")" ] || [ "$(jn_now_ms)" -ge $((full + 15000)) ]; do sleep 0.5; done
jn_rec_put "$label" written "$(jn_rec_last_line "$agent" | cut -d' ' -f2)"
while [ "$(jn_now_ms)" -lt $((full + 15000)) ]; do sleep 0.5; done
early=$(jn_rec_commands_after "$session" "$(jn_rec_get "$label" command)")
freed=$(jn_now_ms)
rm -f "$WORK/df.low" "$WORK/ctl/$agent.enospc"
until [ -n "$(jn_rec_turn_after "$agent" "$full")" ] || [ "$(jn_now_ms)" -ge $((freed + 25000)) ]; do sleep 0.5; done
echo "j07: [028 (9)] disk full: interrupted disk_full (free under the 1 GiB floor), wait, no revival while full, cleared within 6 s, the same native session within 15 s"
if jn_rec_check_int 9 "$exec" "$full" \
    '.cause == "disk_full" and .path == "wait" and .evidence.free_bytes < .evidence.floor_bytes and .evidence.floor_bytes == 1073741824' \
    "$agent failed on a full disk (ENOSPC) and no execution.interrupted names it ($(jn_rec_end_of "$session" "$exec")): $(jn_rec_describe "$label" "$full" "$(jn_rec_get "$label" command)")" \
    "$agent's interruption is not disk_full, path wait, with free space under 1 GiB floor"; then
    [ -z "$early" ] || measured_fail "(9) $agent was revived while the disk was still full: $early"
    jn_rec_check_cleared 9 "$exec" "$full" "$freed" 6000 "$agent's disk wait"
fi
jn_rec_check_worked 9 "$label" "$freed" resume 15000
note "(9) disk full for 15 s ($agent): ended $(jn_rec_end_of "$session" "$exec"); $(jn_rec_describe "$label" "$full" "$(jn_rec_get "$label" command)")"

# --- (10) no work lost ---------------------------------------------------------

sleep 3
echo "j07: [028 (10)] no work lost: every branch of this half holds work 1..n"
jn_rec_check_branches "$labels"
note "every end recorded with its cause and path, every agent revived with its work (no line lost)"
exit 0
