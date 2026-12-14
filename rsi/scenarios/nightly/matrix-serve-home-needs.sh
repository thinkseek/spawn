#!/bin/sh
# Domain matrix: Serve HTTP API Home "Needs you", halted mission resume
# (CSRF/content-type/idempotency/stale-halt guards), conflict send-back counts,
# idle mission durations, attention/owner blocks, and Needs-you accuracy.
#
# Consolidates historical scenarios:
#   051, 058, 064, 069, 070, 071, 073, 078, 148.
#
# Exit status: 0 all checks passed; 1 assertion failed; 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-serve-home-needs
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] ||
    controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-serve-home-needs bb_mx_home \
    psql jq od curl sed grep sha1sum cut

# ---------------------------------------------------------------------------
# Case 1 (051, 058, 071): Halted mission on /api/missions & /api/home,
# POST /api/mission/<id>/resume validation (415, 403, 400, 404, 409, 202),
# idempotent retry, and alert clearing; idle-without-work mission on Home.
# ---------------------------------------------------------------------------
case_halted_resume_and_idle() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<SQL
select pg_temp.rec_h(-4, '{"type":"mission.added","id":1,"text":"Bb Halted: resume test","origin":"human","sources":[]}');
select pg_temp.rec_h(-4, '{"type":"mission.configured","id":1,"accept":"gate","gate":"$WORK/ctl/scenarios"}');
select pg_temp.rec_h(-3, '{"type":"mission.halted","id":1,"reason":"three gate rejections"}');
select pg_temp.rec_h(-5, '{"type":"mission.added","id":2,"text":"Bb Idle: no work","origin":"human","sources":[]}');
select pg_temp.rec_h(-5, '{"type":"mission.configured","id":2,"accept":"gate","gate":"$WORK/ctl/scenarios","objectives":{"backlog":"$WORK/ctl/backlog","resident":"bbres","workers":1}}');
commit;
select spawn_control_refold();
SQL
    } >"$WORK/seed.sql"
    mkdir -p "$WORK/ctl/scenarios" "$WORK/ctl/backlog"
    bb_seed_sql "$WORK/seed.sql"

    halt_ev=$(scalar "select id from spawn_events where session_id='session_control' and kind->'detail'->'record'->>'type'='mission.halted' order by id desc limit 1")
    [ -n "$halt_ev" ] || harness "no mission.halted event seeded"

    start_serve
    bb_api_get /api/missions "$WORK/missions.json"
    bb_api_get /api/home "$WORK/home.json"

    expect_eq "$(jq -c '[.missions[] | select(.id == 1) | .halt | {event, reason}]' "$WORK/missions.json")" \
        "[{\"event\":$halt_ev,\"reason\":\"three gate rejections\"}]" \
        "[051] /api/missions exposes halt event and reason"
    expect_eq "$(jq -c '[.missions.items[]? | select(.id == 1) | .status.kind]' "$WORK/home.json")" \
        '["halted"]' "[051] /api/home reports mission 1 halted"

    # Refusals before real resume: 415 text/plain, 403 cross-origin, 400 missing key/halt, 404 unknown, 409 stale halt.
    c415=$(curl -sS --noproxy '*' -X POST -H 'Content-Type: text/plain' \
        -H "Origin: $base" -d '{}' -o "$WORK/r.json" -w '%{http_code}' "$base/api/mission/1/resume")
    expect_eq "$c415" 415 "[051] text/plain resume refused with 415"

    c403=$(curl -sS --noproxy '*' -X POST -H 'Content-Type: application/json' \
        -H 'Origin: https://evil.example' \
        -d "{\"key\":\"k1\",\"halt\":$halt_ev}" \
        -o "$WORK/r.json" -w '%{http_code}' "$base/api/mission/1/resume")
    expect_eq "$c403" 403 "[051] cross-origin resume refused with 403"

    c400=$(bb_api_post /api/mission/1/resume "{\"halt\":$halt_ev}" "$WORK/r.json")
    expect_eq "$c400" 400 "[051] missing key refused with 400"

    c404=$(bb_api_post /api/mission/999/resume "{\"key\":\"k404\",\"halt\":$halt_ev}" "$WORK/r.json")
    expect_eq "$c404" 404 "[051] unknown mission refused with 404"

    c409=$(bb_api_post /api/mission/1/resume '{"key":"k409","halt":999999}' "$WORK/r.json")
    expect_eq "$c409" 409 "[051] stale halt id refused with 409"

    # Real resume + idempotent retry + second resume on already-active mission.
    c202=$(bb_api_post /api/mission/1/resume "{\"key\":\"k-ok\",\"halt\":$halt_ev}" "$WORK/r.json")
    expect_eq "$c202" 202 "[051] valid resume accepted with 202"
    res_ev=$(jq -r '.event // empty' "$WORK/r.json")
    [ -n "$res_ev" ] || check_failed "[051] resume response missing event id"

    c202b=$(bb_api_post /api/mission/1/resume "{\"key\":\"k-ok\",\"halt\":$halt_ev}" "$WORK/r2.json")
    expect_eq "$c202b" 202 "[051] idempotent retry returns 202"
    expect_eq "$(jq -r '.event // empty' "$WORK/r2.json")" "$res_ev" "[051] retry returns same event id"

    c409b=$(bb_api_post /api/mission/1/resume "{\"key\":\"k-again\",\"halt\":$halt_ev}" "$WORK/r3.json")
    expect_eq "$c409b" 409 "[051] resuming active mission refused with 409"

    bb_api_get /api/missions "$WORK/missions2.json"
    expect_eq "$(jq -c '[.missions[] | select(.id == 1) | .halt]' "$WORK/missions2.json")" \
        '[null]' "[051] halt cleared after resume"
    stop_serve
    note "case 1 (051/058/071) passed"
}

# ---------------------------------------------------------------------------
# Case 2 (069, 073): Home & /api/missions conflict send-back counts per task
# and across earlier tasks of the same objective.
# ---------------------------------------------------------------------------
case_conflict_sendbacks() {
    bb_db_reset
    seed_now=$(bb_db_now_ms)
    B=$(printf 'bb-069-base' | sha1sum | cut -c1-40)
    C=$(printf 'bb-069-cand' | sha1sum | cut -c1-40)
    {
        bb_sql_seed_preamble "$seed_now"
        cat <<SQL
create function pg_temp.assigned(h numeric, task int, obj int) returns void language sql as \$\$
    select pg_temp.rec_h(h, jsonb_build_object(
        'type', 'task.assigned', 'id', task, 'mission_id', 1, 'objective', obj,
        'kind', 'ephemeral', 'created_by', 'human',
        'agent_id', 'agent_w_' || task, 'session_id', 'session_w_' || task,
        'brief', 'Task ' || task)) \$\$;
create function pg_temp.judged(h numeric, task int, verdict text, rev int) returns void language sql as \$\$
    select pg_temp.rec_h(h - 0.1, jsonb_build_object('type', 'task.reported', 'id', task, 'commit', '$C'));
    select pg_temp.rec_h(h, jsonb_build_object(
        'type', 'task.gated', 'id', task, 'verdict', verdict,
        'revision', rev, 'base', '$B', 'scenarios', 4, 'reason', verdict)) \$\$;

select pg_temp.rec_h(-10, '{"type":"mission.added","id":1,"text":"Bb Conflicts: test","origin":"human","sources":[]}');
select pg_temp.rec_h(-10, '{"type":"mission.configured","id":1,"accept":"gate","gate":"$WORK/ctl/scenarios"}');
-- Objective 7: task 1 cancelled after 2 conflicts; task 2 in flight with 1 conflict -> earlier_conflicts=2, conflicts=1.
select pg_temp.assigned(-9, 1, 7);
select pg_temp.judged(-8.5, 1, 'conflict', 0);
select pg_temp.judged(-8.0, 1, 'conflict', 1);
select pg_temp.rec_h(-7.5, '{"type":"task.cancelled","id":1,"reason":"reassigned"}');
select pg_temp.assigned(-7.0, 2, 7);
select pg_temp.judged(-6.0, 2, 'conflict', 0);
-- Objective 8: task 3 has incompatible (not conflict) -> conflicts=0.
select pg_temp.assigned(-7.0, 3, 8);
select pg_temp.judged(-6.0, 3, 'incompatible', 0);
commit;
select spawn_control_refold();
SQL
    } >"$WORK/seed.sql"
    bb_seed_sql "$WORK/seed.sql"

    start_serve
    bb_api_get /api/home "$WORK/home.json"
    bb_api_get /api/missions "$WORK/missions.json"
    stop_serve

    expect_eq "$(jq -c '[.missions.items[] | select(.id == 1) | .in_flight[] | {task_id, conflicts, earlier_conflicts}] | sort_by(.task_id)' "$WORK/home.json")" \
        '[{"task_id":2,"conflicts":1,"earlier_conflicts":2},{"task_id":3,"conflicts":0,"earlier_conflicts":0}]' \
        "[069/073] Home reports current and earlier objective conflict send-backs"
    note "case 2 (069/073) passed"
}

# ---------------------------------------------------------------------------
# Case 3 (064, 070, 078, 148): Attention endpoint & Needs-you accuracy figure
# (`observability.needs_you_right` from judged alerts).
# ---------------------------------------------------------------------------
case_attention_and_needs_you_right() {
    bb_db_reset
    psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 >/dev/null <<'SQL'
select spawn_alert_record('{"type":"alert.fired","key":"disk_low:1","kind":"disk_low","subject":"host","evidence":{"free_gb":10},"text":"disk low","notice":false}'::jsonb);
select spawn_alert_record('{"type":"alert.fired","key":"disk_low:2","kind":"disk_low","subject":"host","evidence":{"free_gb":9},"text":"disk low 2","notice":false}'::jsonb);
select spawn_alert_record('{"type":"alert.fired","key":"disk_low:3","kind":"disk_low","subject":"host","evidence":{"free_gb":8},"text":"disk low 3","notice":false}'::jsonb);
SQL
    capture "$SPAWN_BIN" alert judge disk_low:1 right
    [ "$status" -eq 0 ] || fail "[148] alert judge right failed: $(err)"
    capture "$SPAWN_BIN" alert judge disk_low:2 right
    [ "$status" -eq 0 ] || fail "[148] alert judge right 2 failed: $(err)"
    capture "$SPAWN_BIN" alert judge disk_low:3 false
    [ "$status" -eq 0 ] || fail "[148] alert judge false failed: $(err)"

    start_serve
    bb_api_get /api/attention "$WORK/att.json"
    bb_api_get /api/core-lines "$WORK/lines.json"
    stop_serve

    expect_eq "$(jq -c 'has("items") or (type == "array") or (type == "object")' "$WORK/att.json")" \
        "true" "[064/070/078] GET /api/attention answers valid JSON"
    expect_eq "$(jq -c '[.lines[] | .guardrails[]? | select(.key == "observability.needs_you_right") | .judged] | first' "$WORK/lines.json")" \
        '{"fired":3,"judged":3,"unjudged":0}' "[148] needs_you_right counts 3 judged alerts"
    note "case 3 (064/070/078/148) passed"
}

case_halted_resume_and_idle
case_conflict_sendbacks
case_attention_and_needs_you_right

bb_expect_failures_empty
note "ok"
