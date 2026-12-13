import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  cardMoves,
  closedReason,
  moveRefusalWords,
  normalizeAgentStatus,
  statusSince,
  statusWords,
  type AgentStatus,
} from "../src/agentStatus.ts";

const T = 1_796_050_000_000;

/** One status of each kind, each way it can be (the server's shapes,
 * crates/spawn-cli/src/serve/agent_status.rs). */
const STATUSES: Record<string, AgentStatus> = {
  working: { kind: "working", since_ms: T - 60_000 },
  queued: { kind: "queued", since_ms: T - 30_000 },
  idle: { kind: "idle", since_ms: T - 98 * 60_000 },
  permission: { kind: "needs_owner", since_ms: T - 60_000, ask: { what: "permission" } },
  question: { kind: "needs_owner", since_ms: T - 60_000, ask: { what: "question", text: "Deploy ffc9fe7 now?" } },
  question_tool: { kind: "needs_owner", since_ms: T - 60_000, ask: { what: "question", text: null } },
  end_stalled: { kind: "needs_owner", since_ms: T - 60_000, ask: { what: "end_stalled" } },
  exited: { kind: "ended", at_ms: T - 60_000, end: { how: "exited", code: 0 } },
  failed: { kind: "ended", at_ms: T - 60_000, end: { how: "exited", code: 101 } },
  killed: { kind: "ended", at_ms: T - 60_000, end: { how: "killed", signal: 9 } },
  stopped: { kind: "ended", at_ms: T - 60_000, end: { how: "stopped" } },
  lost: { kind: "ended", at_ms: T - 60_000, end: { how: "lost" } },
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

test("a page shows the closed states, each with one plain reason and one next action", () => {
  // Round 3 of #352: Working, Idle, Needs you, Offline; #748 adds Queued.
  const zh = Object.fromEntries(Object.entries(STATUSES).map(([name, status]) => [name, statusWords(status, "zh").label]));
  assert.deepEqual(zh, {
    working: "工作中",
    queued: "排队中",
    idle: "空闲",
    permission: "等你处理",
    question: "等你处理",
    question_tool: "等你处理",
    end_stalled: "等你处理",
    exited: "离线",
    failed: "离线",
    killed: "离线",
    stopped: "离线",
    lost: "离线",
    never_started: "离线",
    unreachable: "离线",
  });
  for (const locale of ["zh", "en"] as const) {
    const labels = new Set([...Object.values(STATUSES), null].map((status) => statusWords(status, locale).label));
    assert.equal(labels.size, 5, `${locale}: ${[...labels].join(", ")}`);
  }
  for (const [name, status] of [...Object.entries(STATUSES), ["none", null] as const]) {
    for (const locale of ["zh", "en"] as const) {
      const words = statusWords(status, locale);
      assert.ok(words.reason.trim() !== "" && !words.reason.includes("\n"), `${name} ${locale}: one reason line`);
      assert.ok(words.action.trim() !== "", `${name} ${locale}: one action`);
    }
    const en = statusWords(status, "en");
    const waits = /needs you|answer|approve/i.test(`${en.label} ${en.action}`);
    assert.equal(waits, status?.kind === "needs_owner", `${name}: only an agent that needs its owner asks for you`);
  }
  // The reason tells each apart; the action suits the state.
  assert.equal(statusWords(STATUSES.question, "en").reason, "Deploy ffc9fe7 now?");
  assert.equal(statusWords(STATUSES.question, "en").action, "Answer it");
  assert.equal(statusWords(STATUSES.permission, "en").action, "Approve or deny it");
  assert.equal(statusWords(STATUSES.end_stalled, "en").action, "Settle its work");
  assert.equal(statusWords(STATUSES.failed, "en").reason, "Its engine exited with status 101");
  assert.equal(statusWords(STATUSES.lost, "en").reason, "Its engine disappeared without an exit status");
  assert.equal(statusWords(STATUSES.lost, "en").action, "See what it did");
  assert.match(statusWords(STATUSES.unreachable, "en").reason, /No Bridge has seen its engine run/);
  assert.equal(statusWords(STATUSES.unreachable, "en").action, "Check the factory loop");
  assert.equal(statusWords(STATUSES.idle, "en").action, "Give it work");
  assert.equal(statusWords(STATUSES.working, "en").action, "Watch it work");
  assert.equal(statusWords(null, "en").reason, "The server sent no status for it");
});

test("a status says since when", () => {
  assert.equal(statusSince(STATUSES.idle), T - 98 * 60_000);
  assert.equal(statusSince(STATUSES.exited), T - 60_000);
  assert.equal(statusSince(STATUSES.never_started), null);
  assert.equal(statusSince(null), null);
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
      assert.equal(withTask.why, "离线：没有 Bridge 在看它，重启或改派要等工厂循环恢复");
    } else {
      assert.deepEqual(withTask.offered, ["restart", "reassign"], name);
      assert.equal(withTask.why, null, name);
    }
  }
  // The resident of 2026-11-30: idle, no task in progress.
  assert.equal(cardMoves(STATUSES.idle, null, "zh").why, "空闲：没有进行中的任务");
  assert.equal(cardMoves(STATUSES.idle, null, "en").why, "Idle: no task in progress");
  assert.equal(cardMoves(STATUSES.never_started, null, "zh").why, "离线：没有进行中的任务");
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
  const cases: Array<[number | null, unknown, string, string]> = [
    [
      409,
      { error: raw, refused: "not_movable" },
      "现在不能重启或改派：它没有进行中的任务，或它的任务、任务组刚变了；请刷新后再看",
      "It cannot be restarted or reassigned now: it holds no task in progress, or its task or mission just changed; refresh and look again",
    ],
    [
      409,
      { error: "idempotency key 'k' was already used", refused: "key_used" },
      "这次请求已被另一次重启或改派用过，请再点一次",
      "That request was already used for another move; press it again",
    ],
    // An older server's 409 without a kind, its raw words only.
    [
      409,
      { error: raw },
      "它现在不能重启或改派，请刷新后再看",
      "It cannot be restarted or reassigned now; refresh and look again",
    ],
    [null, null, "连不上服务器，请稍后再试", "Cannot reach the server; try again shortly"],
    [
      401,
      { error: "unauthorized" },
      "这个页面只读，不能重启或改派",
      "This page is read-only here: it cannot restart or reassign",
    ],
    [
      503,
      { error: "input unavailable: no spawn_human login" },
      "服务器暂时处理不了，请稍后再试",
      "The server cannot do it right now; try again shortly",
    ],
    [
      400,
      { error: "bad request: the reason holds a control character" },
      "服务器没有接受这个请求，请刷新后再试",
      "The server did not take this request; refresh and try again",
    ],
  ];
  for (const [status, body, zh, en] of cases) {
    assert.equal(moveRefusalWords(status, body, "zh"), zh, `${status} zh`);
    assert.equal(moveRefusalWords(status, body, "en"), en, `${status} en`);
    const error = (body as { error?: string } | null)?.error;
    if (error) {
      assert.ok(!moveRefusalWords(status, body, "en").includes(error), "no raw text");
    }
  }
});

test("the agent card shows the plain words and offers only what its status allows", () => {
  // AgentDetail's WorkerMoves: the refusal it shows is moveRefusalWords',
  // never the server's `error`, and its buttons are cardMoves'.
  const source = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  const moves = source.slice(source.indexOf("function WorkerMoves("), source.indexOf("// Jev panel"));
  assert.match(moves, /setLast\(\{ ok: false, text: moveRefusalWords\(reply\.status, reply\.body, locale\) \}\)/);
  assert.doesNotMatch(moves, /answer\.error/);
  assert.match(moves, /const moves = cardMoves\(status, deliveredTask, locale\);/);
  assert.match(moves, /moves\.offered\.map\(\(move\) =>/);
  assert.match(moves, /moves\.why !== null && <span className="text-faint-foreground">\{moves\.why\}<\/span>/);
  // A form open for a move no longer offered closes, and sends nothing.
  assert.match(moves, /const asking = chosen !== null && \(moves\.offered as readonly Move\[\]\)\.includes\(chosen\) \? chosen : null;/);
});

test("nothing typed reaches an agent no Bridge watches, whatever its status says", () => {
  // Round 3 of #352: a stalled end is live in the record and was counted
  // live with its input open; only the server's `watched` opens it.
  for (const [name, status] of Object.entries(STATUSES)) {
    assert.equal(closedReason(true, status, "en"), null, `${name} watched`);
    assert.equal(closedReason(false, status, "en"), statusWords(status, "en").reason, `${name} not watched`);
  }
  assert.equal(
    closedReason(false, STATUSES.end_stalled, "en"),
    "Its engine stopped but its end keeps failing; its work stays mounted",
  );
  const source = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  assert.match(source, /const closed = closedReason\(agent\.watched, agent\.status, locale\);/);
  assert.match(source, /keysTo=\{closed === null \? shownName : null\}/);
  assert.match(source, /<InputBox[^>]*closed=\{closed\}/s);
  assert.doesNotMatch(source, /agent\.live \? shownName|stopped=\{/);
  const box = readFileSync(new URL("../src/components/fleet/InputBox.tsx", import.meta.url), "utf8");
  assert.match(box, /closed !== null \? \{ state: "no", reason: closed \}/);
  assert.match(box, /const ready = state\.state === "yes";/);
});

test("the drawer never calls a waiting remote screen Ended, eliminates the dead wall, and shows no server text", () => {
  const source = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  const screen = source.slice(source.indexOf("function AgentScreen("), source.indexOf("// History and commands"));
  assert.doesNotMatch(screen, /它在另一台主机上运行，这里读不到它的屏幕|Its screen is not readable on this host/);
  assert.match(screen, /"Waiting for output"/);
  assert.match(screen, /"Remote compute node connected; waiting for output"/);
  assert.match(screen, /<LiveBadge[\s\S]*?label=\{/);
  assert.doesNotMatch(source, /\$\{pane\.error\}|\$\{error\}/, "no raw server text");
  assert.doesNotMatch(source, /agentLiveness|silenceMs/, "one status, no browser working grades");
});
