#!/bin/sh
# Black box 059: /api/cost?window=24h models unpriced_tokens, costView unpriced_note
# and per-row unpriced_tokens, and task row labels matching /api/missions.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

diag_059() {
    [ ! -s "$WORK/loop.log" ] || { echo "059: the loop's last lines:" >&2; tail -n 15 "$WORK/loop.log" >&2; }
    [ ! -s "$WORK/serve.log" ] || { echo "059: serve's last lines:" >&2; tail -n 5 "$WORK/serve.log" >&2; }
    [ ! -s "$WORK/turns.log" ] || { echo "059: the engines' turns:" >&2; cat "$WORK/turns.log" >&2; }
    [ ! -s "$WORK/cost-7d.json" ] || { echo "059: the last 7 d answer:" >&2; head -c 1500 "$WORK/cost-7d.json" >&2; echo >&2; }
    if [ -n "$database_made" ]; then
        psql -d "$SPAWN_DB_NAME" -tA -c "select id, mission_id, state, agent_id from mission_tasks order by id" >&2 2>/dev/null || true
    fi
}
bb_init_loop_world 059 bb_059_cost bb-059 diag_059 psql git jq od bash sed grep awk curl node
bb_require_web_tree

bb_engine >"$WORK/claude" <<'ENGINE'
#!/usr/bin/env bash
[ -n "${BB_PATH-}" ] && PATH=$BB_PATH && export PATH
native=
while [ $# -gt 0 ]; do
  case "$1" in --resume | --session-id) native=${2-}; shift ;; esac
  shift
done
agent=$SPAWN_AGENT_ID
dir=$BB_PROJECTS/$(printf '%s' "$PWD" | sed 's/[^A-Za-z0-9]/-/g')
mkdir -p "$dir"
transcript=$dir/$native.jsonl
count=0
stamp() { date -u -d "@$(( $(date +%s) - $1 ))" +%Y-%m-%dT%H:%M:%S.000Z; }
line() {
  count=$((count + 1))
  printf '{"uuid":"%s-%s","timestamp":"%s","sessionId":"%s",%s}\n' \
    "$SPAWN_EXECUTION_ID" "$count" "$1" "$native" "$2" >>"$transcript"
}
message() {
  id="msg_${SPAWN_EXECUTION_ID}_$count"
  at=$(stamp "$6")
  usage="\"usage\":{\"input_tokens\":$2,\"cache_creation_input_tokens\":$4,\"cache_read_input_tokens\":$5,\"output_tokens\":$3}"
  for block in first second; do
    line "$at" "\"type\":\"assistant\",\"message\":{\"id\":\"$id\",\"model\":\"$1\",\"role\":\"assistant\",\"type\":\"message\",\"content\":[{\"type\":\"text\",\"text\":\"$block block\"}],$usage}"
  done
}
turn() {
  name=$(printf '%s' "$typed_all" | sed -n 's/.*BB:PLAN:\([a-z0-9]*\).*/\1/p' | head -n 1)
  typed_all=
  plan=$BB_WORK/ctl/$name.plan
  if [ -z "$name" ] || [ ! -f "$plan" ]; then
    line "$(stamp 0)" '"type":"system","subtype":"turn_duration","durationMs":1'
    printf '\nidle\n❯ '
    return
  fi
  while read -r model in out cw cr age; do
    [ -n "$model" ] || continue
    message "$model" "$in" "$out" "$cw" "$cr" "$age"
  done <"$plan"
  id="toolu_${SPAWN_EXECUTION_ID}_$count"
  line "$(stamp 0)" "\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"$id\",\"name\":\"Bash\",\"input\":{}}],\"stop_reason\":\"tool_use\"}"
  printf 'done\n' >result.txt
  sleep 0.3
  line "$(stamp 0)" "\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"$id\",\"content\":\"ok\"}]}"
  mkdir -p .spawn
  printf '## Outcome\ndone\n## What changed\nresult.txt\n## Open issues\nnone\n' >.spawn/report.md
  line "$(stamp 0)" '"type":"system","subtype":"turn_duration","durationMs":1'
  printf '%s %s %s %s\n' "$(date +%s%3N)" "$agent" "$SPAWN_EXECUTION_ID" "$name" >>"$BB_WORK/turns.log"
  printf '\nidle\n❯ '
}
printf 'Welcome to Claude Code\n\n❯ '
pending=0
typed_all=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    typed_all="$typed_all $typed"
    if [ "$pending" = 0 ]; then line "$(stamp 0)" '"type":"user","message":{"role":"user","content":"prompt"}'; fi
    pending=1
  elif [ "$pending" = 1 ]; then
    pending=0
    turn
  fi
done
ENGINE
chmod 755 "$WORK/claude"

SPAWN_MODEL_PRICES='{"bb-model-x":{"input":3,"output":15,"cache_write":3.75,"cache_read":0.3},"bb-model-y":{"input":1,"output":5,"cache_write":1.25,"cache_read":0.1}}'
export SPAWN_MODEL_PRICES
: >"$WORK/turns.log"
bb_scenario_init_db

reported() { [ "$(q "select state from mission_tasks where id = $1")" = reported ]; }
add_mission() {
    capture "$SPAWN_BIN" mission add --text "059 cost mission $1"
    [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
    id=$(jq -r .mission "$WORK/out.txt")
    [ -n "$id" ] && [ "$id" != null ] || harness "mission add printed no id: $(out)"
    printf '%s\n' "$id"
}
assign() {
    printf '%s\n' "$3" >"$WORK/ctl/$1.plan"
    capture "$SPAWN_BIN" task assign --mission "$2" --kind ephemeral --worker "$1" \
        --brief "BB:PLAN:$1 Do the 059 task and report."
    [ "$status" -eq 0 ] || harness "task assign ($1) failed: $(err)"
    task=$(q "select max(id) from mission_tasks where mission_id = $2")
    agent=$(q "select agent_id from mission_tasks where id = $task")
    [ -n "$task" ] && [ -n "$agent" ] || harness "task assign ($1) made no task with an agent"
    printf '%s\n' "$task"
}

mission_A=$(add_mission A)
mission_B=$(add_mission B)
start_loop
start_serve
bb_api_get /api/missions "$WORK/missions.json"

task_c1=$(assign c1 "$mission_A" "bb-model-x 100000 10000 0 0 0
bb-model-z 200000 20000 0 0 0")
task_c2=$(assign c2 "$mission_B" "bb-model-z 50000 5000 0 0 0")
for pair in "c1:$task_c1" "c2:$task_c2"; do
    label=${pair%%:*}
    task=${pair#*:}
    wait_until 150 reported "$task" ||
        harness "the task of worker $label was not reported within 150 s ($(q "select state from mission_tasks where id = $task"))"
done
counted() {
    code=$(bb_http "$WORK/cost-24h.json" --noproxy '*' "$base/api/cost?window=24h")
    [ "$code" = 200 ] && [ "$(jq '.total.tokens | .input + .output + .cache_write + .cache_read' "$WORK/cost-24h.json" 2>/dev/null)" = 385000 ]
}
wait_until 60 counted ||
    harness "the 24 h cost answer does not hold 385000 tokens within 60 s: $(head -c 400 "$WORK/cost-24h.json")"
bb_api_get /api/missions "$WORK/missions.json"
label_c1=$(jq -r --argjson t "$task_c1" '[.missions[].tasks[]? | select(.id == $t) | .label][0] // empty' "$WORK/missions.json")
[ -n "$label_c1" ] || harness "GET /api/missions gives task $task_c1 no label"
jq -e '.total.unpriced_tokens == 275000 and (.total.usd * 100 | round) == 45' "$WORK/cost-24h.json" >/dev/null ||
    harness "24 h total is not \$0.45 with 275000 unpriced tokens: $(jq -c .total "$WORK/cost-24h.json")"

# (1) models rows
expect_eq "$(jq -c '[.models[] | {model, unpriced_tokens}] | sort_by(.model)' "$WORK/cost-24h.json")" \
    '[{"model":"bb-model-x","unpriced_tokens":0},{"model":"bb-model-z","unpriced_tokens":275000}]' \
    "(1) the 24 h answer's models rows, each with its unpriced tokens"
note "(1) checked: the models rows"

# (4) API task label
expect_eq "$(jq -r --argjson t "$task_c1" '[.tasks[] | select(.task == $t) | .label][0] // "none"' "$WORK/cost-24h.json")" "$label_c1" \
    "(4) the 24 h answer's row of task $task_c1: its label, as /api/missions gives it"
note "(4) checked: the API's task label"

# (2)-(4) web/src/cost.ts
cat >"$WORK/cost.test.mjs" <<'TEST'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const env = process.env;
const { costView } = await import(pathToFileURL(`${env.BB_TREE}/web/src/cost.ts`).href);
const answer = JSON.parse(readFileSync(`${env.BB_WORK}/cost-24h.json`, "utf8"));

test("(2) the window's unpriced note: how many tokens, on which models, how to price them", () => {
  const note = costView(answer).unpriced_note;
  assert.equal(typeof note, "string", `unpriced_note: ${note}`);
  assert.match(note, /275,000/, `the count: ${note}`);
  assert.match(note, /bb-model-z/, `the model: ${note}`);
  assert.doesNotMatch(note, /bb-model-x/, `a priced model: ${note}`);
  assert.match(note, /SPAWN_MODEL_PRICES/, `how to price them: ${note}`);
});
test("(2) no note when every token is priced", () => {
  const priced = {
    ...answer,
    total: { ...answer.total, unpriced_tokens: 0 },
    models: answer.models.filter((m) => m.model === "bb-model-x").map((m) => ({ ...m, unpriced_tokens: 0 })),
    missions: answer.missions.map((r) => ({ ...r, unpriced_tokens: 0 })),
    tasks: answer.tasks.map((r) => ({ ...r, unpriced_tokens: 0 })),
    agents: answer.agents.map((r) => ({ ...r, unpriced_tokens: 0 })),
  };
  assert.equal(costView(priced).unpriced_note, null);
});
test("(3) a row with unpriced use carries its count", () => {
  const counts = costView(answer).missions.map((r) => r.unpriced_tokens).sort((a, b) => a - b);
  assert.deepEqual(counts, [55000, 220000]);
});
test("(4) a task row shows the task's label", () => {
  const row = costView(answer).tasks.find((e) => e.key === `T${env.BB_TASK}`);
  assert.ok(row, `no row T${env.BB_TASK}`);
  assert.equal(row.label, env.BB_LABEL);
});
TEST
bb_run_node_test "(2)-(4) web/src/cost.ts costView over the 24 h answer" "$WORK/cost.test.mjs" "$WORK/cost.out" \
    BB_TREE="$tree" BB_WORK="$WORK" BB_TASK="$task_c1" BB_LABEL="$label_c1"
note "(2)-(4) checked: the page's words"

bb_expect_failures_empty
echo "059: the cost answer and page name each task and say, once, how many tokens no price counts, on which models, and how to price them"
exit 0
