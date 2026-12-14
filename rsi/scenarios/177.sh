#!/bin/sh
# Black box 177: integrator reads pre-rewrite agent checkpoints through commit
# map (`spawn commit-map load`), marks unknown checkpoints stale, and refuses
# push-again of dropped pre-rewrite commits with a rewrite_refused alert.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_scenario_bootstrap 177 bb_177_agent_commits psql jq od git sed grep curl cut
SPAWN_CLAUDE_PROJECTS=$WORK/home/projects
mkdir -p "$SPAWN_CLAUDE_PROJECTS"
export SPAWN_CLAUDE_PROJECTS

: >"$WORK/pids"
cleanup() {
    while read -r pid; do kill -KILL "$pid" 2>/dev/null || true; done <"$WORK/pids"
    bb_scenario_database_drop
    bb_rm_tree "$WORK"
}
diag_177() {
    echo "177: the integrator's last lines:" >&2
    grep -v '^| ' "$WORK/integrate.log" 2>/dev/null | tail -n 20 >&2 || true
}
finish() { bb_scenario_finish_hook diag_177; }
trap finish EXIT
trap 'exit 130' INT TERM

bb_scenario_database_create
# shellcheck source=scripts/blackbox/assertions.sh
. "$controller/scripts/blackbox/assertions.sh"
: >"$WORK/failures"

bb_clear_spawn_env
for name in SPAWN_GATE_MIN_FREE_GB SPAWN_GATE_JOBS SPAWN_GATE_WORKER_CORES \
    SPAWN_GATE_MIN_FREE_MEMORY_MB SPAWN_INTEGRATE_GATES SPAWN_TEST_DATABASE_LOG \
    SPAWN_INTEGRATE_DRAIN_SECS SPAWN_GATE_ENV_FILE SPAWN_INTEGRATE_SHADOW SPAWN_GATE_RUNNER; do
    unset "$name" 2>/dev/null || true
done
SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
SPAWN_WORKSPACE_ROOT=$WORK/ws
export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT
mkdir -p "$SPAWN_WORKSPACE_ROOT" "$WORK/integrator"

tries=0
while :; do
    capture env -u SPAWN_TEST_DATABASE_URL "$SPAWN_BIN" init-db
    [ "$status" -eq 0 ] && break
    tries=$((tries + 1))
    [ "$tries" -lt 5 ] || harness "init-db failed $tries times: $(err)"
    sleep 1
done

bb_scenario_git_config
seed=$WORK/seed
mkdir -p "$seed/rsi/scenarios"
git init -q --initial-branch=main "$seed"
printf '#!/bin/sh\nexit 0\n' >"$seed/rsi/scenarios/check-ok.sh"
printf '# nothing protected\n' >"$seed/rsi/scenarios/protected"
: >"$seed/rsi/scenarios/no-test-database"
printf 'm0\n' >"$seed/file"
git -C "$seed" add -A
git -C "$seed" commit -qm m0
m0=$(git -C "$seed" rev-parse HEAD)
src=$WORK/source.git
git clone -q --bare "$seed" "$src"
git clone -q "$src" "$WORK/ctl"
cat >"$WORK/fake-gate.sh" <<'GATEEOF'
#!/bin/sh
printf '{"verdict":"accepted"}\n' >"$SPAWN_GATE_VERDICT"
echo '{"verdict":"accepted"}'
exit 0
GATEEOF
chmod 755 "$WORK/fake-gate.sh"

capture "$SPAWN_BIN" mission add --text "177 rewrite" --source "$src" --gate "$WORK/ctl/rsi/scenarios" --accept gate
[ "$status" -eq 0 ] || harness "mission add failed: $(err)"
mission=$(q "select max(id) from mission_missions")
git clone -q "$src" "$WORK/owner"

push() {
    capture sh -c 'cd "$1" && shift && exec "$@"' sh "$WORK/owner" "$SPAWN_BIN" mission push --source "$src" --commit "$1" --reason "$2"
    [ "$status" -eq 0 ] || harness "mission push ($2) failed: $(err)"
    request=$(jq -r '.request // empty' "$WORK/out.txt")
    [ -n "$request" ] || harness "mission push ($2) printed no request"
}
commit() {
    if [ "${2-}" = --allow-empty ]; then
        git -C "$WORK/owner" commit -q --allow-empty -m "$1"
    else
        printf '%s\n' "$1" >>"$WORK/owner/file"
        git -C "$WORK/owner" add -A
        git -C "$WORK/owner" commit -qm "$1"
    fi
    git -C "$WORK/owner" rev-parse HEAD
}
integrate() {
    capture env -u DBUS_SESSION_BUS_ADDRESS -u SPAWN_TEST_DATABASE_URL SPAWN_GATE="$WORK/fake-gate.sh" \
        XDG_CACHE_HOME="$WORK/cache" SPAWN_GATE_MIN_FREE_GB=0 SPAWN_GATE_MIN_FREE_MEMORY_MB=1 \
        SPAWN_GATE_JOBS=1 SPAWN_GATE_WORKER_CORES=0 SPAWN_INTEGRATE_WARM=0 \
        "$SPAWN_BIN" integrate --root "$WORK/integrator" --once
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/integrate.log"
    [ "$status" -eq 0 ] || harness "integrate --once exited $status: $(err | tail -n 3 | tr '\n' ' ')"
}
main_now() { git --git-dir="$src" rev-parse refs/heads/main; }
gated_of() {
    q "select kind -> 'detail' -> 'record' from spawn_events
        where kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
          and kind -> 'detail' -> 'record' ->> 'id' = '$1' order by id desc limit 1"
}
task_for() {
    capture "$SPAWN_BIN" task assign --mission "$mission" --kind ephemeral --worker "$1" --brief "work of $1"
    [ "$status" -eq 0 ] || harness "task assign for $1 failed: $(err)"
    task=$(q "select max(id) from mission_tasks where mission_id = $mission")
    agent=$(q "select agent_id from mission_tasks where id = $task")
    [ -n "$agent" ] || harness "task $task has no agent"
}
work_of() {
    bb_rm_tree "$WORK/agent-$1"
    git clone -q "$src" "$WORK/agent-$1"
    printf 'work\n' >"$WORK/agent-$1/$1"
    git -C "$WORK/agent-$1" add -A
    git -C "$WORK/agent-$1" commit -qm "work $1"
    git -C "$WORK/agent-$1" push -q origin "HEAD:refs/heads/spawn/$agent"
    git -C "$WORK/agent-$1" rev-parse HEAD
}
checkpoint() {
    session=$(q "select session_id from mission_tasks where id = $1")
    q "select out_id from spawn_append_trusted('$2', '$session', null, 'bridge', 'commit:$3',
       '{\"name\":\"artifact.committed\",\"detail\":{\"reason\":\"turn_stopped\",\"artifact\":{\"project\":\"missions\",\"branch\":\"$2\",\"commit\":\"$3\"},\"files\":[]}}'::jsonb)" >/dev/null ||
        harness "checkpoint $3 of $2 was not appended"
}
reported() {
    q "select spawn_task_delivered($1, 1)" >/dev/null
    [ "$(q "select spawn_task_reported($1, 'done', '$2')")" = t ] || harness "task $1 report not taken"
}

m1=$(commit m1)
push "$m1" "m1, before the rewrite"
integrate
[ "$(main_now)" = "$m1" ] || harness "owner's m1 did not land before rewrite: $(main_now)"
task_for w1
task_w=$task
agent_w=$agent
w=$(work_of w.txt)
checkpoint "$task_w" "$agent_w" "$w"
reported "$task_w" "$w"

task_for w3
task_d=$task
agent_d=$agent
d=$(work_of d.txt)
mirror=""
for candidate in "$WORK/integrator/.sources/"*.git; do
    [ "$candidate" = "$WORK/integrator/.sources/scratch.git" ] || mirror=$candidate
done
[ -n "$mirror" ] && [ -d "$mirror" ] || harness "integrator has no mirror of source"
git --git-dir="$mirror" fetch -q "$src" "+refs/heads/spawn/$agent_d:refs/heads/$agent_d" ||
    harness "D not fetched into mirror"

# Rewrite history as filter-repo would
tree_of() { git --git-dir="$src" rev-parse "$1^{tree}"; }
rewrite() {
    GIT_COMMITTER_DATE="2026-11-14T12:00:00Z" GIT_AUTHOR_DATE="2026-11-14T12:00:00Z" \
        git --git-dir="$src" commit-tree "$(tree_of "$1")" -p "$2" -m "$(git --git-dir="$src" log -1 --format=%s "$1") (rewritten)"
}
m1n=$(rewrite "$m1" "$m0")
wn=$(rewrite "$w" "$m1n")
git --git-dir="$src" update-ref refs/heads/main "$m1n" "$m1"
git --git-dir="$src" update-ref "refs/heads/spawn/$agent_w" "$wn" "$w"
git --git-dir="$src" update-ref "refs/heads/spawn/$agent_d" "$m1n" "$d"
git --git-dir="$src" for-each-ref --format='%(refname) %(objectname)' | while read -r name id; do
    [ "$id" = "$m1" ] || continue
    git --git-dir="$src" update-ref "$name" "$m1n" "$m1" || exit 1
done || harness "refs on m1 not moved to m1'"
printf 'old                                      new\n%s %s\n%s %s\n%s %s\n%s %s\n' \
    "$m0" "$m0" "$m1" "$m1n" "$w" "$wn" "$d" 0000000000000000000000000000000000000000 >"$WORK/commit-map"
git --git-dir="$src" cat-file -e "$w^{commit}" || harness "old W not kept in source"
capture "$SPAWN_BIN" commit-map load "$WORK/commit-map" --source "$src"
[ "$status" -eq 0 ] || harness "spawn commit-map load exited $status: $(err | head -c 300)"

# (1) task reported before rewrite lands via commit map
passes=0
while [ "$passes" -lt 3 ]; do
    integrate
    passes=$((passes + 1))
    [ "$(q "select state from mission_tasks where id = $task_w")" = landed ] && break
done
last=$(gated_of "$task_w")
expect_eq "$(q "select state from mission_tasks where id = $task_w")" landed \
    "(1) task reported before rewrite after $passes pass(es) ($(printf '%s' "$last" | jq -c '{verdict, reason}'))"
git --git-dir="$src" cat-file -e "$(main_now):w.txt" 2>/dev/null || check_failed "(1) main lacks w.txt"
expect_eq "$(git --git-dir="$src" rev-list "$(main_now)" | grep -cxF -e "$m1" -e "$w" || true)" 0 "(1) old commits in main"
expect_eq "$(q "select count(*) from spawn_events where kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
    and kind -> 'detail' -> 'record' ->> 'id' = '$task_w' and kind -> 'detail' -> 'record' ->> 'verdict' = 'stale'")" \
    0 "(1) stale verdicts of pre-rewrite task"
note "(1) done"

# (2) report naming unknown commit
task_for w2
work_of u.txt >/dev/null
unknown=1111111111111111111111111111111111111111
reported "$task" "$unknown"
integrate
last=$(gated_of "$task")
expect_eq "$(printf '%s' "$last" | jq -r '.verdict // ""')" stale "(2) verdict for unknown commit"
printf '%s' "$last" | jq -r '.reason // ""' |
    grep -qF "the report's checkpoint $unknown is an unknown commit (in neither the commit map nor the source)" ||
    check_failed "(2) stale verdict does not name unknown commit: $(printf '%s' "$last" | jq -r '.reason // ""' | head -c 300)"
note "(2) done"

# (3) dropped pre-rewrite checkpoint refused on push-again
checkpoint "$task_d" "$agent_d" "$d"
reported "$task_d" "$d"
integrate
expect_eq "$(q "select count(*) from spawn_alerts where kind = 'rewrite_refused' and key = 'rewrite_refused:push-again:$task_d:$d'")" \
    1 "(3) rewrite_refused alerts for push-again task $task_d"
expect_eq "$(q "select coalesce(evidence ->> 'commit', '') || ' ' || coalesce(evidence ->> 'writer', '')
    from spawn_alerts where key = 'rewrite_refused:push-again:$task_d:$d'")" "$d push-again" "(3) refusal evidence"
expect_eq "$(git --git-dir="$src" rev-list --all | grep -cxF -e "$d" -e "$m1" || true)" 0 "(3) pre-rewrite commits reachable"
expect_eq "$(git --git-dir="$src" rev-parse "refs/heads/spawn/$agent_d")" "$m1n" "(3) dropped work spawn/<agent>"
expect_eq "$(q "select state from mission_tasks where id = $task_d")" reported "(3) dropped task state"
expect_eq "$(gated_of "$task_d" | jq -r '.verdict // ""')" stale "(3) dropped task verdict"
expect_eq "$(git --git-dir="$src" rev-list "$(main_now)" | grep -cxF -e "$m1" -e "$w" -e "$d" || true)" 0 "(3) pre-rewrite commits in main"
note "(3) done"

bb_expect_failures_empty
echo "177: the integrator reads the agents' commits recorded before the rewrite through the commit map"
exit 0
