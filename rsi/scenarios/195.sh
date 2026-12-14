#!/bin/sh
# Black box 195: out-of-order queue headings across midnight dated by
# neighbours, /api/interventions (24h, 7d, past, appended, unconfigured),
# /api/core-lines parity, and hostile heading sanitization.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_require_web_tree
bb_init_serve_world 195 bb_195_queue psql jq od curl sed grep cut date

seed_now=$(bb_db_now_ms)
{
    bb_sql_seed_preamble "$seed_now"
    cat <<'SQL'
create function pg_temp.bridge(h numeric, name text, detail jsonb) returns void language sql as $$
    insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                              kind, session_seq, recorded_at_ms)
    values ('agent_worker_w_1', 'session_worker_w_1', 'exec_bb_195_w', 'bridge', null,
            jsonb_build_object('name', name, 'detail', detail), nextval('seed_seq'), pg_temp.ms(h)) $$;
select pg_temp.bridge(-10, 'execution.started', '{"engine":"claude","workspace":"/w/a"}');
select pg_temp.bridge(-2, 'execution.ended', '{"cause":"exited","exit_code":0}');
select pg_temp.rec_h(-5, '{"type":"mission.resumed","id":1}');
commit;
SQL
} >"$WORK/seed.sql"
bb_seed_sql "$WORK/seed.sql"

now_s=$(date +%s)
offset=$(( (3 * 60 + 10 - now_s / 60 % 1440 + 2880) % 1440 ))
[ "$offset" -le 720 ] || offset=$((offset - 1440))
[ "$(date -u -d "@$((now_s + offset * 60))" +%H:%M)" = "03:10" ] || harness "queue clock is not at 03:10"
clock() { date -u -d "@$((now_s - $1 * 3600 + offset * 60))" +%H:%M; }
clockm() { date -u -d "@$((now_s - $1 * 60 + offset * 60))" +%H:%M; }
queue=$WORK/sync/queue.md
mkdir -p "$WORK/sync"
long=$(printf 'y%.0s' $(seq 1 200))
esc=$(printf '\033')
{
    printf '# The queue\n\nA line that is no heading.\n\n'
    printf '## lead-mac %s — OWNER DECISIONS: older than the day\n\nbody\n\n' "$(clock 30)"
    printf '## lead %s — owner gate PENDING fd0e3296\n\n' "$(clock 29)"
    printf '## lead-mac %s — [recoverability] Leak check done\n\n' "$(clock 20)"
    printf '## rev-b %s — a reviewer'\''s post\n\n' "$(clock 12)"
    printf '## lead %s — Owner question: an ask, not counted\n\n' "$(clock 6)"
    printf '## lead-mac %s — OWNER DECISIONS (by the owner): no second host\n\n' "$(clock 5)"
    printf '## lead %s — Owner decision: relayed, not counted\n\n' "$(clock 4)"
    printf '## lead-mac %s — F4 PASSES\n\n- 00:10 a list line, no heading\n\n' "$(clock 3)"
    printf '## lead %s — stamped 20 minutes before the post above\n\n' "$(clockm 200)"
    printf '## lead-mac %s — x%s[31m <b>Decisions</b> & "the owner" %s\n' "$(clock 1)" "$esc" "$long"
} >"$queue"
cat >"$SPAWN_WORKSPACE_ROOT/core-lines.json" <<JSON
{"ranges": {"observability.interventions_per_agent_hour": {"max": 0.05}},
 "observability": {"queue_file": "$queue", "queue_utc_offset_minutes": $offset}}
JSON

start_serve
answer() {
    bb_api_get "/api/interventions?window=$1" "$2"
    cp "$2" "$WORK/api.json"
}
kinds() { jq -r '.by_kind | to_entries | sort_by(.key) | map("\(.key)=\(.value)") | join(",")' "$1"; }

# (1) 24h window
answer 24h "$WORK/day.json"
expect_eq "$(jq -c '{total, per_agent_hour}' "$WORK/day.json")" '{"total":5,"per_agent_hour":0.625}' "(1) 24h total and rate"
expect_eq "$(kinds "$WORK/day.json")" "cancel_reassign=0,command=0,owner_decision=2,owner_task=0,resume=1,steering=2" "(1) 24h by_kind"
hostile_line="$(printf 'x[31m <b>Decisions</b> & "the owner" %s' "$long" | cut -c1-120)…"
want=$(printf '%s\n' \
    "owner_decision|lead-mac|$hostile_line" \
    "steering|lead-mac|F4 PASSES" \
    "owner_decision|lead-mac|OWNER DECISIONS (by the owner): no second host" \
    "steering|lead-mac|[recoverability] Leak check done")
got=$(jq -r '.items[] | select(.source == "queue") | "\(.kind)|\(.principal)|\(.line)"' "$WORK/day.json")
[ "$got" = "$want" ] || check_failed "(1) 24h queue items mismatch: expected [$(echo "$want" | tr '\n' ';')], got [$(echo "$got" | tr '\n' ';')]"
expect_eq "$(jq -c '[.items[].at_ms] | . == (sort | reverse)' "$WORK/day.json")" true "(1) 24h items newest first"
note "(1) done"

# (2) 7d and past windows
answer 7d "$WORK/week.json"
expect_eq "$(jq -c '{total, owner_decision: .by_kind.owner_decision, steering: .by_kind.steering}' "$WORK/week.json")" \
    '{"total":6,"owner_decision":3,"steering":2}' "(2) 7d interventions"
past=$(date -u -d "@$((now_s - 2 * 86400))" +%Y-%m-%dT%H:%M:%SZ)
answer "24h&until=$past" "$WORK/past.json"
expect_eq "$(jq -r '.total' "$WORK/past.json")" 0 "(2) past window total"
expect_eq "$(kinds "$WORK/past.json")" "cancel_reassign=0,command=0,owner_decision=0,owner_task=0,resume=0,steering=0" "(2) past by_kind"
note "(2) done"

# (3) Core lines
code=$(bb_http "$WORK/api.json" --noproxy '*' "$base/api/core-lines")
if [ "$code" != 200 ]; then
    check_failed "(3) GET /api/core-lines answered $code: $(head -c 200 "$WORK/api.json")"
else
    got=$(jq -c '.lines[] | ((.north_star // empty), (.guardrails // [])[]) | select(.key == "observability.interventions_per_agent_hour") | {value, state}' "$WORK/api.json")
    expect_eq "$got" '{"value":0.625,"state":"out"}' "(3) Core lines interventions per agent-hour"
    note "(3) done"
fi

# (4) hostile heading sanitization
got=$(jq -r '[.items[] | select(.source == "queue")][0].line // ""' "$WORK/day.json")
expect_eq "$got" "$hostile_line" "(4) hostile heading sanitized"
expect_eq "$(jq -r '[.items[] | select(.source == "queue")][0].line // "" | length' "$WORK/day.json")" 121 "(4) hostile heading length"
note "(4) done"

# (5) appended post
printf '\n## lead-mac %s — A post added since\n' "$(clock 0)" >>"$queue"
answer 24h "$WORK/again.json"
expect_eq "$(jq -r '.by_kind.steering' "$WORK/again.json")" 3 "(5) appended post counted"
note "(5) done"

# (6) no queue configured
cat >"$SPAWN_WORKSPACE_ROOT/core-lines.json" <<'JSON'
{"ranges": {"observability.interventions_per_agent_hour": {"max": 0.05}}}
JSON
answer 24h "$WORK/none.json"
expect_eq "$(jq -c '{total, per_agent_hour}' "$WORK/none.json")" '{"total":1,"per_agent_hour":0.125}' "(6) no queue total/rate"
expect_eq "$(kinds "$WORK/none.json")" "cancel_reassign=0,command=0,owner_task=0,resume=1" "(6) no queue by_kind"
note "(6) done"

bb_expect_failures_empty
echo "195: lead-mac's posts in the queue count as the owner's interventions, by kind, in the figure and Core lines"
exit 0
