import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  cardMoves,
  moveRefusalWords,
  normalizeAgentStatus,
  reachable,
  statusSince,
  statusWords,
  type AgentStatus,
} from "../src/agentStatus.ts";

const T = 1_796_050_000_000;

/** One status of each kind, each way it can be (the server's shapes,
 * crates/spawn-cli/src/serve/agent_status.rs). */
const STATUSES: Record<string, AgentStatus> = {
  working: { kind: "working", since_ms: T - 60_000 },
  idle: { kind: "idle", since_ms: T - 98 * 60_000 },
  permission: { kind: "needs_owner", since_ms: T - 60_000, ask: { what: "permission" } },
  question: { kind: "needs_owner", since_ms: T - 60_000, ask: { what: "question", text: "Deploy ffc9fe7 now?" } },
  question_tool: { kind: "needs_owner", since_ms: T - 60_000, ask: { what: "question", text: null } },
  end_stalled: { kind: "needs_owner", since_ms: T - 60_000, ask: { what: "end_stalled" } },
  exited: { kind: "ended", at_ms: T - 60_000, end: { how: "exited", code: 0 } },
  failed: { kind: "ended", at_ms: T - 60_000, end: { how: "exited", code: 101 } },
  killed: { kind: "ended", at_ms: T - 60_000, end: { how: "killed", signal: 9 } },
  stopped: { kind: "ended", at_ms: T - 60_000, end: { how: "stopped" } },
  lost: {
    kind: "ended",
    at_ms: T - 60_000,
    end: { how: "lost", evidence: "its terminal spawn-exec_1 is gone; its runner wrote no exit status" },
  },
  never_started: { kind: "ended", at_ms: null, end: { how: "never_started" } },
  unreachable: { kind: "unreachable", since_ms: T - 2 * 3_600_000 },
};

test("every status the server sends reads back as itself; anything else is no status", () => {
  for (const [name, status] of Object.entries(STATUSES)) {
    assert.deepEqual(normalizeAgentStatus(JSON.parse(JSON.stringify(status))), status, name);
  }
  for (const bad of [
    null,
    undefined,
    "WAITING",
    { kind: "waiting", since_ms: 1 },
    { kind: "needs_owner", since_ms: 1 },
    { kind: "needs_owner", since_ms: 1, ask: { what: "a nap" } },
    { kind: "ended", at_ms: 1, end: { how: "killed" } },
    { kind: "ended", at_ms: 1 },
  ]) {
    assert.equal(normalizeAgentStatus(bad), null, JSON.stringify(bad));
  }
  assert.deepEqual(normalizeAgentStatus({ kind: "idle", since_ms: "soon" }), { kind: "idle", since_ms: null });
});

test("each status has one label in each language, and only an agent that needs its owner waits for you", () => {
  const zh = Object.fromEntries(Object.entries(STATUSES).map(([name, status]) => [name, statusWords(status, "zh").label]));
  assert.deepEqual(zh, {
    working: "工作中",
    idle: "空闲",
    permission: "等你批准",
    question: "等你回答",
    question_tool: "等你回答",
    end_stalled: "等你处理",
    exited: "已退出",
    failed: "已退出（101）",
    killed: "已终止（信号 9）",
    stopped: "已停止",
    lost: "引擎已消失",
    never_started: "未启动",
    unreachable: "失联",
  });
  for (const [name, status] of Object.entries(STATUSES)) {
    const words = [statusWords(status, "zh"), statusWords(status, "en")]
      .map((entry) => `${entry.label} ${entry.detail ?? ""}`)
      .join(" ");
    const waits = /等你|等待|输入|waiting for your|needs you|needs your|input/i.test(words);
    assert.equal(waits, status.kind === "needs_owner", `${name}: ${words}`);
  }
  // What more there is to say: the question, the Bridge's evidence, why
  // nothing can tell an unreachable agent.
  assert.equal(statusWords(STATUSES.question, "en").detail, "Deploy ffc9fe7 now?");
  assert.match(statusWords(STATUSES.lost, "en").detail ?? "", /terminal spawn-exec_1 is gone/);
  assert.match(statusWords(STATUSES.unreachable, "zh").detail ?? "", /没有 Bridge 在看它/);
  assert.equal(statusWords(STATUSES.idle, "en").detail, null);
  assert.equal(statusWords(null, "zh").label, "状态未知");
});

test("a status says since when, and only a live, watched one is reachable", () => {
  assert.equal(statusSince(STATUSES.idle), T - 98 * 60_000);
  assert.equal(statusSince(STATUSES.exited), T - 60_000);
  assert.equal(statusSince(STATUSES.never_started), null);
  assert.equal(statusSince(null), null);
  const live = Object.entries(STATUSES)
    .filter(([, status]) => reachable(status))
    .map(([name]) => name);
  assert.deepEqual(live, ["working", "idle", "permission", "question", "question_tool", "end_stalled"]);
  assert.equal(reachable(null), false);
});

test("a card offers restart and reassign only with a task in progress and a Bridge to carry them out", () => {
  const open = { id: 600, may_reassign: true };
  for (const [name, status] of Object.entries(STATUSES)) {
    const without = cardMoves(status, null, "zh");
    assert.deepEqual(without.offered, [], `${name} with no task`);
    assert.ok(without.why, `${name} says why`);
    const withTask = cardMoves(status, open, "zh");
    if (status.kind === "unreachable") {
      assert.deepEqual(withTask.offered, [], "nothing carries a move out");
      assert.equal(withTask.why, "失联：没有 Bridge 在看它，重启或改派要等工厂循环恢复");
    } else {
      assert.deepEqual(withTask.offered, ["restart", "reassign"], name);
      assert.equal(withTask.why, null, name);
    }
  }
  // The resident of 2026-11-30: idle, no task in progress.
  assert.equal(cardMoves(STATUSES.idle, null, "zh").why, "空闲：没有进行中的任务");
  assert.equal(cardMoves(STATUSES.idle, null, "en").why, "Idle: no task in progress");
  assert.equal(cardMoves(STATUSES.never_started, null, "zh").why, "未启动：没有进行中的任务");
});

test("a task the store may not reassign offers the restart alone, and says why", () => {
  // PR #352 review: a gated mission closed `done` keeps its delivered task;
  // the restart takes it and the reassign always answers 409. The board
  // says so (`delivered_task.may_reassign`), and the card offers no button
  // the store refuses.
  const kept = { id: 612, may_reassign: false };
  for (const [name, status] of Object.entries(STATUSES)) {
    const moves = cardMoves(status, kept, "en");
    assert.ok(!(moves.offered as readonly string[]).includes("reassign"), `${name}: no reassign`);
    if (status.kind !== "unreachable") {
      assert.deepEqual(moves.offered, ["restart"], name);
      assert.equal(moves.why, "Its mission is closed: it can be restarted, not reassigned to another worker");
    }
  }
  assert.equal(
    cardMoves(STATUSES.working, kept, "zh").why,
    "它的任务所属的任务组已关闭：可以重启，不能改派给别的 Worker",
  );
});

test("a refused move reads in plain words, never the server's raw text", () => {
  const raw = "session_resident_flake holds no delivered task: there is nothing to restart";
  const cases: Array<[number | null, unknown, AgentStatus | null, string, string]> = [
    [
      409,
      { error: raw, refused: "no_task_to_move" },
      STATUSES.idle,
      "空闲：没有进行中的任务，无需重启或改派",
      "Idle: no task in progress, so there is nothing to restart or reassign",
    ],
    [
      409,
      { error: "idempotency key 'k' was already used", refused: "key_used" },
      STATUSES.working,
      "这次请求已被另一次重启或改派用过，请再点一次",
      "That request was already used for another move; press it again",
    ],
    // An older server's 409 without a kind, its raw words only.
    [
      409,
      { error: raw },
      STATUSES.idle,
      "它现在不能重启或改派，请刷新后再看",
      "It cannot be restarted or reassigned now; refresh and look again",
    ],
    [null, null, STATUSES.idle, "连不上服务器，请稍后再试", "Cannot reach the server; try again shortly"],
    [
      401,
      { error: "unauthorized" },
      STATUSES.idle,
      "这个页面只读，不能重启或改派",
      "This page is read-only here: it cannot restart or reassign",
    ],
    [
      503,
      { error: "input unavailable: no spawn_human login" },
      STATUSES.idle,
      "服务器暂时处理不了，请稍后再试",
      "The server cannot do it right now; try again shortly",
    ],
    [
      400,
      { error: "bad request: the reason holds a control character" },
      STATUSES.idle,
      "服务器没有接受这个请求，请刷新后再试",
      "The server did not take this request; refresh and try again",
    ],
  ];
  for (const [status, body, agent, zh, en] of cases) {
    assert.equal(moveRefusalWords(status, body, agent, "zh"), zh, `${status} zh`);
    assert.equal(moveRefusalWords(status, body, agent, "en"), en, `${status} en`);
    const error = (body as { error?: string } | null)?.error;
    if (error) {
      assert.ok(!moveRefusalWords(status, body, agent, "en").includes(error), "no raw text");
    }
  }
});

test("the agent card shows the plain words and offers only what its status allows", () => {
  // AgentDetail's WorkerMoves: the refusal it shows is moveRefusalWords',
  // never the server's `error`, and its buttons are cardMoves'.
  const source = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  const moves = source.slice(source.indexOf("function WorkerMoves("), source.indexOf("// Jev panel"));
  assert.match(moves, /setLast\(\{ ok: false, text: moveRefusalWords\(reply\.status, reply\.body, status, locale\) \}\)/);
  assert.doesNotMatch(moves, /answer\.error/);
  assert.match(moves, /const moves = cardMoves\(status, deliveredTask, locale\);/);
  assert.match(moves, /moves\.offered\.map\(\(move\) =>/);
  assert.match(moves, /moves\.why !== null && <span className="text-faint-foreground">\{moves\.why\}<\/span>/);
  // A form open for a move no longer offered closes, and sends nothing.
  assert.match(moves, /const asking = chosen !== null && \(moves\.offered as readonly Move\[\]\)\.includes\(chosen\) \? chosen : null;/);
});
