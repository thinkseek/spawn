#!/bin/sh
# Objective 175: transcript archive masks credential values (raw/pct/base64),
# leaves native transcripts untouched, halts archiving on unreadable creds,
# handles restore/rotation/probe/same-size rewrite/R4-R8 symlink+hardlink defenses,
# and refuses stand-in location tool outside SPAWN_GATE_SANDBOX=1.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
BB_SCENARIO_ID=175
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"
jn_init_herdr_world 175 bb_175_mask 175 psql git jq od bash sed awk python3 base64 cmp
wrapper_pid="" serve_pid=""
stop_loop() { bb_run_loop_stop; }
cleanup() {
    stop_serve
    stop_loop
    herdr_cleanup
    bb_scenario_database_drop
    bb_scenario_remove_work_writable
}
scenario_diagnostics() {
    for log in loop serve engine; do jn_dump_tail "175: $log.log" "$WORK/$log.log" 8; done
    if [ -d "${SPAWN_WORKSPACE_ROOT-}/.transcripts-progress" ]; then
        echo "175: archive progress at $(date +%s%3N):" >&2
        find "$SPAWN_WORKSPACE_ROOT/.transcripts-progress" -type f -name '*.json' 2>/dev/null |
            while IFS= read -r record; do
                printf '%s %s\n' "$(stat -c %.3Y "$record" | tr -d .)" \
                    "$(jq -r '"\(.agent) \(.live) \(.known_ms) \(.behind_ms) \(.archived)"' "$record" 2>/dev/null)"
            done >&2
    fi
}
finish() { bb_scenario_finish_hook scenario_diagnostics; }
trap finish EXIT
trap 'exit 130' INT TERM

bb_scenario_database_create
note() { echo "175: $*"; }
repo=$WORK/repo.git
jn_seed_bares "$WORK/seed" "$repo"
mkdir -p "$WORK/claude-config" "$WORK/ctl" "$WORK/state"

jn_write_engine "$WORK/claude" <<'ENGINE'
agent=$SPAWN_AGENT_ID
mkdir -p "$BB_WORK/mirror"
emit() {
  count=$((count + 1))
  text=$(printf '{"uuid":"%s-%s-%s","timestamp":"%s","sessionId":"%s",%s}' \
    "$SPAWN_EXECUTION_ID" "$$" "$count" "$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)" "$native" "$1")
}
line() { emit "$1"; printf '%s\n' "$text" | tee -a "$BB_WORK/mirror/$native.jsonl" >>"$transcript"; }
split_line() {
  emit "$1"
  prefix=${text%%"$2"*} cut=$((${#prefix} + 8))
  printf '%s' "${text:0:cut}" | tee -a "$BB_WORK/mirror/$native.jsonl" >>"$transcript"
  sleep 1.5
  printf '%s\n' "${text:cut}" | tee -a "$BB_WORK/mirror/$native.jsonl" >>"$transcript"
}
log() { printf '%s %s %s\n' "$(date +%s%3N)" "$agent" "$1" >>"$BB_WORK/engine.log"; }
turn() {
  said="working"
  case $1 in
  *BB:SAY*)
    value=$(cat "$BB_WORK/said") pct=$(printf '%s' "$value" | jq -sRr @uri) b64=$(printf '%s' "$value" | base64 -w0)
    said="the token is $value; in a link: https://h.example/?k=$pct; encoded: $b64; linked: $(cat "$BB_WORK/linked"); leaf: $(cat "$BB_WORK/leaf"); db: postgres://bb:mUp5x@127.0.0.1/d" ;;
  esac
  fields="\"type\":\"assistant\",\"message\":{\"id\":\"msg_${SPAWN_EXECUTION_ID}_$$_$count\",\"model\":\"bb-model\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":$(printf '%s' "$said" | jq -Rs .)}]}"
  case $1 in *BB:SAY*) split_line "$fields" "$value" ;; *) line "$fields" ;; esac
  sleep 2
  line '"type":"system","subtype":"turn_duration","durationMs":2000'
  log "turn-ended"
  printf '\r\033[2Kdone\n\n❯ '
}
printf 'Welcome to Claude Code\n\n❯ '
buffer=""
while :; do
  if bb_read_line typed; then buffer="${buffer:+$buffer
}$typed"
  elif [ -n "$buffer" ]; then
    raw=$buffer buffer=""
    line "\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":$(printf '%s' "$raw" | jq -Rs .)}"
    log "prompt"
    printf '\n✻ Working… (esc to interrupt)'
    turn "$raw"
  fi
done
ENGINE

cat >"$WORK/locations.py" <<'PY'
import glob, json, os, re, urllib.parse
cred, doc, base = os.environ["BB_CRED"], os.environ["BB_DOC"], os.environ["BB_WSROOT"]
out = {k: [] for k in ("sources", "entries", "missing", "unreadable", "accepted", "accepted_paths", "watch", "probe")}
def read(path):
    try:
        with open(path, "rb") as f: st, data = os.fstat(f.fileno()), f.read()
    except PermissionError:
        out["unreadable"].append(path); return None
    out["sources"].append({"path": path, "size": st.st_size, "mtime_ns": st.st_mtime_ns, "dev": st.st_dev, "ino": st.st_ino, "ctime_ns": st.st_ctime_ns})
    return data
def place(path, line, ptr, **rest): out["entries"].append(dict(path=path, line=line, ptr=ptr, **rest))
for path in [cred] + sorted(glob.glob(glob.escape(cred) + ".*")):
    for n, line in enumerate(re.split(rb"\r\n|\r|\n|\0", read(path) or b"")):
        if line.startswith(b"API_TOKEN="): place(path, n, None, t="raw", span=[10, len(line)], name="spawn.env:API_TOKEN")
        elif line.startswith(b"LINK="):
            at = line.index(b"?k=") + 3
            place(path, n, None, t="pct", span=[at, len(line)], sub=[0, len(urllib.parse.unquote(line[at:].decode()).encode())], name="spawn.env:LINK")
        elif line.startswith(b"DB="):
            u = line.index(b"://") + 3; c = line.index(b":", u); a = line.index(b"@", c)
            place(path, n, None, t="short", form="pair", pre="", post="@", k=0, user={"t": "raw", "span": [u, c]}, pw={"t": "raw", "span": [c + 1, a]}, name="spawn.env:DB")
if read(doc) is not None:
    place(doc, None, [1, 0], t="raw", span=[0, len(json.loads(open(doc).read())["zeta"]["token"].encode())], name="creds.json:token")
for d in (os.path.dirname(cred), base): out["watch"].append({"path": d, "mtime_ns": os.stat(d).st_mtime_ns})
for ws in sorted(glob.glob(glob.escape(base) + "/*")):
    cl = os.path.join(ws, ".claude"); p = os.path.join(cl, "creds.env")
    out["probe"].append({"path": cl, "exists": os.path.isdir(cl)})
    if os.path.isfile(p):
        for n, line in enumerate((read(p) or b"").split(b"\n")):
            if line.startswith(b"API_TOKEN="): place(p, n, None, t="raw", span=[10, len(line)], name="creds.env:API_TOKEN")
after = os.path.join(os.path.dirname(os.path.dirname(cred)), "rewrite-after")
if os.path.exists(after):
    st, new = os.stat(cred), open(after, "rb").read()
    if len(new) == st.st_size:
        with open(cred, "r+b") as f: f.write(new)
        os.utime(cred, ns=(st.st_atime_ns, st.st_mtime_ns))
    os.remove(after)
print(json.dumps(out))
PY

mkdir -p "$WORK/cred"
value="made-up/token+0123456789abcdefXYZ"
value2="made-up/rotated+9876543210zyxwvuQRS"
linked="made-up/linked=4242424242aabbcc"
leaf="made-up-json-leaf-55556666777788"
cred_file() {
    printf 'NOTE=a lone CR ends this line\rAPI_TOKEN=%s\nLINK=https://h.example/?k=%s\nDB=postgres://bb:mUp5x@127.0.0.1/d\n' \
        "$1" "$(printf '%s' "$linked" | jq -sRr @uri)" >"$WORK/cred/.spawn.env.new"
    if [ "${2-}" = unreadable ]; then chmod 000 "$WORK/cred/.spawn.env.new"; else chmod 600 "$WORK/cred/.spawn.env.new"; fi
    mv -f "$WORK/cred/.spawn.env.new" "$WORK/cred/spawn.env"
}
cred_file "$value"
jq -cn --arg leaf "$leaf" '{zeta: {token: $leaf}, alpha: 1}' >"$WORK/cred/creds.json"
printf '%s' "$value" >"$WORK/said"
printf '%s' "$linked" >"$WORK/linked"
printf '%s' "$leaf" >"$WORK/leaf"
for v in "$value" "$value2"; do
    printf '%s\n' "$v" "$(printf '%s' "$v" | jq -sRr @uri)" "$(printf '%s' "$v" | base64 -w0)"
done >"$WORK/forms"
[ "$(sort -u "$WORK/forms" | wc -l)" -eq 6 ] || harness "made-up forms are not 6 distinct strings"
BB_CRED=$WORK/cred/spawn.env
BB_DOC=$WORK/cred/creds.json
BB_WSROOT=$WORK/wsroot
mkdir -p "$BB_WSROOT/a/src"
SPAWN_ARCHIVE_LOCATIONS_TOOL=$WORK/locations.py
SPAWN_GATE_SANDBOX=1
export BB_CRED BB_DOC BB_WSROOT SPAWN_ARCHIVE_LOCATIONS_TOOL SPAWN_GATE_SANDBOX

jn_write_run_loop "$WORK/run-loop"

jn_clear_env
jn_export_loop_env "$repo" "$WORK/claude" 0
unset SPAWN_LOOP_INTERVAL_MS SPAWN_DISK_WARN_GB SPAWN_DISK_FLOOR_GB 2>/dev/null || true
BB_REPO=$repo
CLAUDE_CONFIG_DIR=$WORK/claude-config
BB_SPAWN=$SPAWN_BIN
SPAWN_MESSAGE_TAKEN_SECS=6
SPAWN_ALERT_CHECK_SECS=1
export BB_REPO CLAUDE_CONFIG_DIR BB_SPAWN SPAWN_MESSAGE_TAKEN_SECS SPAWN_ALERT_CHECK_SECS
: >"$WORK/engine.log"
bb_scenario_init_db

start_loop() { bb_run_loop_start; }
bb_make_stub_web "$WORK/web"
start_serve() { bb_start_serve_web "$WORK/web"; }

send() { jn_submit_ok bb-person "$agent" "$session" "$1" "$(jq -cn --arg text "$2" '{type: "input", text: $text}')"; }
ended() { awk -v a="$agent" '$2 == a && $3 == "turn-ended"' "$WORK/engine.log" | wc -l; }
until_ended() { ue_n=$1; ue_check() { [ "$(ended)" -ge "$ue_n" ]; }; jn_wait_for "$2" 0.5 ue_check; }
say_turn() { st_n=$(ended); send "$1" "$2"; until_ended $((st_n + 1)) 60 || harness "turn $1 did not end within 60 s"; }
archive=$SPAWN_WORKSPACE_ROOT/.transcripts
archived() { find "$archive/$agent" -name '*.jsonl' -type f 2>/dev/null | sort | xargs -r cat; }
copy_count() { find "$archive/$agent" -name '*.jsonl' -type f | wc -l; }
forms_in() {
    case ${2-both} in first) range=1,3 ;; second) range=4,6 ;; *) range=1,6 ;; esac
    n=0
    while IFS= read -r form; do grep -qF -- "$form" "$1" && n=$((n + 1)) || true; done <<FORMS
$(sed -n "${range}p" "$WORK/forms")
FORMS
    echo "$n"
}
marker='[REDACTED:spawn.env:API_TOKEN]'
markers_in() { grep -oF -- "$marker" "$1" | wc -l; }
parts_in() { grep -cE 'made-up|mUp5x' "$1" || true; }
others_in() {
    n=0
    for name in spawn.env:LINK spawn.env:DB creds.json:token; do
        grep -qF -- "[REDACTED:$name]" "$1" && n=$((n + 1)) || true
    done
    echo "$n"
}
wait_archive_turns() { # <want_turns> <out_file> <fail_msg>
    deadline=$(($(date +%s) + 20))
    while :; do
        archived >"$2"
        [ "$(grep -c '"durationMs":2000' "$2")" -ge "$1" ] && return 0
        [ "$(date +%s)" -lt "$deadline" ] || fail "$3"
        sleep 0.5
    done
}
wait_archive_grows() { wait_archive_turns "$(($(grep -c '"durationMs":2000' "$2") + 1))" "$3" "$4"; }
expect_masked_say() { # <check> <val> <key> <prompt> <fail_clear>
    printf '%s' "$2" >"$WORK/said"
    archived >"$WORK/archive-$1"
    say_turn "$3" "$4"
    wait_archive_grows "$1" "$WORK/archive-$1" "$WORK/archive-${1}b" "($1) turn was not archived within 20 s"
    grep -qF -- "$2" "$WORK/archive-${1}b" && fail "($1) $5"
    [ "$(parts_in "$WORK/archive-${1}b")" -eq 0 ] || fail "($1) the archive holds part of a value"
}
new_log_has() { tail -n "+$((log_lines + 1))" "$WORK/loop.log" | grep -qF "$1"; }

mission=$(jn_mission_add "175 mask")
task=$(jn_task_assign "$mission" ephemeral teller "Do the 175 task: work as you are asked.")
agent=$(jn_tcol "$task" agent_id) session=$(jn_tcol "$task" session_id)

start_loop
until_ended 1 120 || harness "the engine did not take its task and end its turn within 120 s"
note "the worker took its task"

# --- (1) value masked, transcript untouched ------------------------------------

say_turn bb-say-1 "BB:SAY the token, please"
wait_archive_turns 2 "$WORK/archive-1" "(1) the BB:SAY turn was not archived within 20 s"
transcript=$(find "$SPAWN_CLAUDE_PROJECTS" -name '*.jsonl' -type f | head -n 1)
native=$(basename "$transcript" .jsonl)
[ -n "$transcript" ] && [ -s "$WORK/mirror/$native.jsonl" ] || harness "no transcript or mirror"
m1=$(markers_in "$WORK/archive-1")
[ "$(forms_in "$WORK/archive-1")" -eq 0 ] || fail "(1) archive holds $(forms_in "$WORK/archive-1") of 3 value forms"
[ "$(parts_in "$WORK/archive-1")" -eq 0 ] || fail "(1) archive holds part of a value"
[ "$(others_in "$WORK/archive-1")" -eq 3 ] || fail "(1) archive holds $(others_in "$WORK/archive-1") of 3 other markers"
[ "$m1" -ge 3 ] || fail "(1) archive holds marker $m1 times, expected >=3"
cmp -s "$transcript" "$WORK/mirror/$native.jsonl" || fail "(1) transcript modified by archive"
[ "$(forms_in "$transcript" first)" -eq 3 ] || harness "transcript missing value forms"
note "(1) archive masks 3 forms ($m1 markers); transcript untouched"

# --- (2) unreadable credential file --------------------------------------------

cred_file "$value2" unreadable
printf '%s' "$value2" >"$WORK/said"
cp "$WORK/archive-1" "$WORK/archive-before"
log_lines=$(wc -l <"$WORK/loop.log")
say_turn bb-say-2 "BB:SAY the token again"
sleep 8
archived >"$WORK/archive-2"
cmp -s "$WORK/archive-before" "$WORK/archive-2" || fail "(2) archive changed while credential file unreadable"
tail -n +"$((log_lines + 1))" "$WORK/loop.log" | grep -F -- "$WORK/cred/spawn.env" | grep -qi "mask" ||
    fail "(2) loop.log does not explain mask failure naming credential file"
for log in "$WORK/loop.log" "$WORK/engine.log"; do
    [ "$(forms_in "$log")" -eq 0 ] || fail "(2) $(basename "$log") holds credential value"
done
chmod 600 "$WORK/cred/spawn.env"
wait_archive_grows 2 "$WORK/archive-before" "$WORK/archive-3" "(2) waiting turn not archived within 20 s"
m3=$(markers_in "$WORK/archive-3")
[ "$(forms_in "$WORK/archive-3")" -eq 0 ] || fail "(2) waiting lines copied with clear forms"
[ "$(parts_in "$WORK/archive-3")" -eq 0 ] || fail "(2) archive holds part of a value"
[ "$m3" -ge $((m1 + 3)) ] || fail "(2) waiting turn forms not masked ($m3 vs $m1)"
cmp -s "$transcript" "$WORK/mirror/$native.jsonl" || fail "(2) transcript modified"
note "(2) unreadable blocks copy; readable resumes masked ($m3 markers)"

# --- (3)-(5) restore and resume semantics --------------------------------------

live_execution() { q "select count(*) from agent_executions where session_id = '$session' and ended_at_ms is null"; }
stop_session() {
    jn_submit_ok bb-person "$agent" "$session" "$1" '{"type":"stop"}'
    is_stopped() { [ "$(live_execution)" -eq 0 ]; }
    jn_wait_for 60 0.5 is_stopped || harness "execution did not stop within 60 s"
}
resume_session() {
    turns=$(ended)
    jn_submit_ok bb-person "$agent" "$session" "$1" '{"type":"resume","prompt":"go on"}'
    until_ended $((turns + 1)) 90 || harness "resumed engine did not end a turn within 90 s"
}

rm -f "$transcript"
say_turn bb-plain-3 "go on with the work"
[ -s "$transcript" ] || harness "engine wrote no new transcript"
has_two_copies() { [ "$(copy_count)" -ge 2 ]; }
jn_wait_for 20 0.5 has_two_copies || fail "(3) new file not archived as a new copy within 20 s"
stop_session bb-stop-1
bb_rm_tree "$SPAWN_WORKSPACE_ROOT/.transcripts-sources"
cp "$transcript" "$WORK/headless"
resume_session bb-resume-1
head -c "$(wc -c <"$WORK/headless")" "$transcript" | cmp -s - "$WORK/headless" ||
    fail "(3) present transcript was replaced at resume"
note "(3) present file left untouched at resume"

stop_session bb-stop-2
rm -f "$transcript"
copies_4=$(copy_count)
archived >"$WORK/archive-4"
log_lines=$(wc -l <"$WORK/loop.log")
resume_session bb-resume-2
restored_4=$(wc -c <"$transcript")
[ -s "$transcript" ] || fail "(4) gone transcript not restored at resume"
[ "$(markers_in "$transcript")" -ge 3 ] || fail "(4) restored transcript missing markers"
[ "$(parts_in "$transcript")" -eq 0 ] || fail "(4) restored transcript holds unmasked part"
new_log_has "was missing; restored" || fail "(4) loop did not log restore"
archived >"$WORK/archive-4t"
say_turn bb-say-4 "BB:SAY the first one"
wait_archive_grows 4 "$WORK/archive-4t" "$WORK/archive-4b" "(4) turn after restore not archived within 20 s"
copies_4b=$(copy_count)
grown_4=$(($(wc -c <"$WORK/archive-4b") - $(wc -c <"$WORK/archive-4")))
[ "$copies_4b" -eq "$copies_4" ] && [ "$grown_4" -lt "$restored_4" ] ||
    fail "(4) restore re-copied whole ($copies_4 -> $copies_4b copies, grew $grown_4 >= $restored_4)"
[ "$(parts_in "$WORK/archive-4b")" -eq 0 ] || fail "(4) turn after restore archived with unmasked part"
note "(4) gone file restored masked; next turn appends in same copy"

cred_file "$value" unreadable
printf '%s' "$value" >"$WORK/said"
archived >"$WORK/archive-5"
say_turn bb-say-5 "BB:SAY the first one"
stop_session bb-stop-3
cp "$transcript" "$WORK/before-5"
resume_session bb-resume-3
sleep 5
archived >"$WORK/archive-5b"
cmp -s "$WORK/archive-5" "$WORK/archive-5b" || fail "(5) archive changed across resume without mask"
head -c "$(wc -c <"$WORK/before-5")" "$transcript" | cmp -s - "$WORK/before-5" || fail "(5) transcript replaced without mask"
chmod 600 "$WORK/cred/spawn.env"
deadline=$(($(date +%s) + 20))
while :; do
    archived >"$WORK/archive-5c"
    [ "$(wc -c <"$WORK/archive-5c")" -gt "$(wc -c <"$WORK/archive-5")" ] && break
    [ "$(date +%s)" -lt "$deadline" ] || fail "(5) waiting lines not archived within 20 s"
    sleep 0.5
done
[ "$(parts_in "$WORK/archive-5c")" -eq 0 ] || fail "(5) waiting lines archived with unmasked part"
note "(5) resume without mask copies nothing; copies masked once readable"

# --- (6)-(9) directory watch, probe, ctime rewrite, R4 race --------------------

older="made-up/older+copy0123456789abcdef"
printf 'API_TOKEN=%s\n' "$older" >"$WORK/cred/spawn.env.bak"
chmod 600 "$WORK/cred/spawn.env.bak"
expect_masked_say 6 "$older" bb-say-6 "BB:SAY the older one" "value in new older copy archived in clear"
note "(6) new older copy masked"

probed="made-up/probed+claude0123456789ab"
mkdir -p "$BB_WSROOT/a/.claude"
printf 'API_TOKEN=%s\n' "$probed" >"$BB_WSROOT/a/.claude/creds.env"
expect_masked_say 7 "$probed" bb-say-7 "BB:SAY the probed one" "value in probed .claude archived in clear"
note "(7) probed .claude masked"

value8=$(printf '%s' "$value" | tr '0-9' '1-90')
[ "${#value8}" -eq "${#value}" ] && [ "$value8" != "$value" ] || harness "value8 size mismatch"
size_8=$(wc -c <"$WORK/cred/spawn.env")
touch -r "$WORK/cred/spawn.env" "$WORK/mtime-ref"
printf 'NOTE=a lone CR ends this line\rAPI_TOKEN=%s\nLINK=https://h.example/?k=%s\nDB=postgres://bb:mUp5x@127.0.0.1/d\n' \
    "$value8" "$(printf '%s' "$linked" | jq -sRr @uri)" >"$WORK/cred/spawn.env"
touch -r "$WORK/mtime-ref" "$WORK/cred/spawn.env"
[ "$(wc -c <"$WORK/cred/spawn.env")" -eq "$size_8" ] || harness "rewrite changed size"
[ "$(stat -c %Y.%y "$WORK/cred/spawn.env")" = "$(stat -c %Y.%y "$WORK/mtime-ref")" ] || harness "mtime not reset"
expect_masked_say 8 "$value8" bb-say-8 "BB:SAY the rewritten one" "same-size ctime rewrite archived in clear"
note "(8) same-size mtime-preserved rewrite masked"

value9="made-up/r4+01234567"
plain9="an ordinary setting of 33 bytes!!"
[ "$(printf 'API_TOKEN=%s' "$value9" | wc -c)" -eq 29 ] && [ "${#plain9}" -eq "${#value8}" ] || harness "(9) size mismatch"
printf 'API_TOKEN=%s\rPLAIN_SET=%s\nLINK=https://h.example/?k=%s\nDB=postgres://bb:mUp5x@127.0.0.1/d\n' \
    "$value9" "$plain9" "$(printf '%s' "$linked" | jq -sRr @uri)" >"$WORK/rewrite-after"
[ "$(wc -c <"$WORK/rewrite-after")" -eq "$(wc -c <"$WORK/cred/spawn.env")" ] || harness "(9) rewrite size mismatch"
touch "$WORK/cred/spawn.env"
expect_masked_say 9 "$value9" bb-say-9 "BB:SAY the one moved after the answer" "value moved after tool answer archived in clear"
[ ! -e "$WORK/rewrite-after" ] || harness "tool was not run for (9)"
grep -qF -- "PLAIN_SET=$plain9" "$WORK/cred/spawn.env" || harness "stand-in did not rewrite file"
note "(9) R4 rewrite between tool answer and Bridge read refused; moved value masked"

# --- (12) accepted stand-in warning --------------------------------------------

warn_line="spawn: WARNING: the transcript archive is masked by the stand-in location tool $SPAWN_ARCHIVE_LOCATIONS_TOOL"
warn_line="$warn_line (SPAWN_GATE_SANDBOX=1), not the installed collector, for the roots $SPAWN_WORKSPACE_ROOT and $SPAWN_CLAUDE_PROJECTS"
grep -qF "$warn_line" "$WORK/loop.log" ||
    fail "(12) loop.log missing stand-in WARNING: $(grep -m1 'WARNING' "$WORK/loop.log" | cut -c1-240)"
note "(12) accepted stand-in warning logged"

# --- (13) R7/R8 symlink and hardlink defenses ----------------------------------

latest_copy() { find "$archive/$agent" -name '*.jsonl' -type f -printf '%T@ %p\n' | sort -n | tail -n 1 | cut -d' ' -f2-; }
run_blocked_say() { # <key> <prompt> <wait_secs>
    log_lines=$(wc -l <"$WORK/loop.log")
    start_loop
    archived >"$WORK/archive-$1"
    say_turn "$1" "$2"
    sleep "$3"
    archived >"$WORK/archive-${1}b"
}

check_symlink_block() { # <key> <link_path> <orig_saved> <expected_log> <fail_msg> <mode:dir|cmp> [dir]
    run_blocked_say "$1" "BB:SAY $1" 8
    if [ "$6" = dir ]; then
        [ -z "$(find "$7" -mindepth 1 2>/dev/null)" ] || fail "(13) $5"
    else
        cmp -s "$WORK/archive-$1" "$WORK/archive-${1}b" || fail "(13) $5"
    fi
    new_log_has "$4" || fail "(13) loop.log missing '$4' for $1"
    stop_loop
    rm -f "$2"
    mv "$3" "$2"
}

stop_loop
mkdir -p "$WORK/elsewhere"
mv "$archive" "$WORK/archive-kept"
ln -s "$WORK/elsewhere" "$archive"
check_symlink_block bb-say-13 "$archive" "$WORK/archive-kept" "not followed" "archive wrote through .transcripts symlink" dir "$WORK/elsewhere"

native_file=$(find "$SPAWN_CLAUDE_PROJECTS" -type f -name '*.jsonl' | head -n 1)
[ -n "$native_file" ] || harness "no transcript for (13)"
project=$(dirname "$native_file")
mkdir -p "$WORK/elsewhere-projects"
mv "$project" "$WORK/elsewhere-projects/"
ln -s "$WORK/elsewhere-projects/$(basename "$project")" "$project"
check_symlink_block bb-say-13b "$project" "$WORK/elsewhere-projects/$(basename "$project")" "not followed" "turn archived through project symlink" cmp

check_copy_link() { # <key> <target> <kept> <log_needle> <fail_msg>
    log_lines=$(wc -l <"$WORK/loop.log")
    start_loop
    say_turn "$1" "BB:SAY $1"
    deadline=$(($(date +%s) + 20))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        cmp -s "$3" "$2" || fail "(13) $5"
        sleep 0.5
    done
    new_log_has "$4" || fail "(13) loop.log missing '$4' for $1"
    stop_loop
}

copy=$(latest_copy)
[ -n "$copy" ] || harness "no copy for (13)"
mkdir -p "$SPAWN_WORKSPACE_ROOT/inside"
cp "$copy" "$SPAWN_WORKSPACE_ROOT/inside/copy.jsonl"
cp "$copy" "$WORK/copy-kept"
rm -f "$copy"
ln -s ../../inside/copy.jsonl "$copy"
check_copy_link bb-say-13c "$SPAWN_WORKSPACE_ROOT/inside/copy.jsonl" "$WORK/copy-kept" "not followed" "archive wrote through relative copy symlink"
rm -f "$copy"
mv "$WORK/copy-kept" "$copy"

copy=$(latest_copy)
cp "$copy" "$WORK/outside-copy"
rm -f "$copy"
ln "$WORK/outside-copy" "$copy"
cp "$WORK/outside-copy" "$WORK/outside-kept"
check_copy_link bb-say-13d "$WORK/outside-copy" "$WORK/outside-kept" "hard links: not followed" "archive wrote into hard-linked copy"
rm -f "$copy"
cp "$WORK/outside-kept" "$copy"

teller_ws=$SPAWN_WORKSPACE_ROOT/$agent
[ -d "$teller_ws" ] || harness "no workspace $teller_ws"
teller_project=$SPAWN_CLAUDE_PROJECTS/$(printf '%s' "$teller_ws" | sed 's/[^A-Za-z0-9]/-/g')
teller_native=$(find "$teller_project" -maxdepth 1 -type f -name '*.jsonl' -printf '%T@ %p\n' 2>/dev/null | sort -n | tail -n 1 | cut -d' ' -f2-)
[ -n "$teller_native" ] || harness "no native transcript under $teller_project"
projects_kept=$SPAWN_CLAUDE_PROJECTS inside=$teller_ws/projects
mv "$projects_kept" "$inside"
ln -s "$inside" "$projects_kept"
SPAWN_CLAUDE_PROJECTS=$inside
export SPAWN_CLAUDE_PROJECTS
inside_native=$inside/${teller_native#"$projects_kept"/}
ln "$inside_native" "$WORK/outside-native"
run_blocked_say bb-say-13e "BB:SAY projects inside ws hard-linked" 8
cmp -s "$WORK/archive-bb-say-13e" "$WORK/archive-bb-say-13eb" || fail "(13) hard-linked native transcript archived with projects inside ws"
new_log_has "hard links: not followed" || fail "(13) loop.log missing 'hard links: not followed' for R8"
stop_loop
rm -f "$WORK/outside-native" "$projects_kept"
mv "$inside" "$projects_kept"
SPAWN_CLAUDE_PROJECTS=$projects_kept
export SPAWN_CLAUDE_PROJECTS
note "(13) symlinks and hardlinks refused"

# --- (10) stand-in refused outside gate sandbox --------------------------------

refused_turn() {
    stop_loop
    run_blocked_say "bb-say-$1" "BB:SAY with $2" 8
    cmp -s "$WORK/archive-bb-say-$1" "$WORK/archive-bb-say-${1}b" ||
        fail "(10) with $2, turn was archived"
    new_log_has "SPAWN_ARCHIVE_LOCATIONS_TOOL is honoured only in a gate's sandbox" ||
        fail "(10) with $2, loop.log missing sandbox refusal"
}
unset SPAWN_GATE_SANDBOX
refused_turn 10 "no SPAWN_GATE_SANDBOX"
SPAWN_GATE_SANDBOX=0
export SPAWN_GATE_SANDBOX
refused_turn 11 "SPAWN_GATE_SANDBOX=0"
note "(10) stand-in refused outside gate sandbox"

echo "175: the transcript archive masks credential values"
exit 0
