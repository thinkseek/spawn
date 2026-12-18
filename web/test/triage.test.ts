import assert from "node:assert/strict";
import { test } from "node:test";
import { triageReducer } from "../src/triage.ts";
import { SNOOZE_MS, UNDO_MS, triageBatch, undoLive, undoToken } from "../src/attentionTriage.ts";

test("Inbox navigation clamps at either end of the visible queue", () => {
  for (const key of ["j", "ArrowDown"]) {
    assert.deepEqual(triageReducer(0, 2, key), { kind: "move", index: 1 });
    assert.deepEqual(triageReducer(1, 2, key), { kind: "move", index: 1 });
  }
  for (const key of ["k", "ArrowUp"]) {
    assert.deepEqual(triageReducer(1, 2, key), { kind: "move", index: 0 });
    assert.deepEqual(triageReducer(0, 2, key), { kind: "move", index: 0 });
  }
  assert.equal(triageReducer(0, 0, "j"), null);
});

test("only 1-9 choose, e snoozes, Escape blurs and old judgment keys do nothing", () => {
  for (let n = 1; n <= 9; n++) assert.deepEqual(triageReducer(0, 1, String(n)), { kind: "select", index: n - 1 });
  assert.deepEqual(triageReducer(0, 1, "e"), { kind: "snooze" });
  assert.deepEqual(triageReducer(0, 1, "Escape"), { kind: "blur" });
  for (const key of ["0", "10", "Enter", " ", "d", "r", "w"]) assert.equal(triageReducer(0, 1, key), null);
});

test("snooze lasts one hour and acknowledgment is undoable for five seconds", () => {
  assert.equal(SNOOZE_MS, 3600000);
  assert.deepEqual(triageBatch("snooze", ["a"]), [{ target: "a", to: { kind: "snoozed", for_ms: SNOOZE_MS } }]);
  const token = undoToken("ack", "settle", ["a"], triageBatch("wake", ["a"]), 0);
  assert.equal(UNDO_MS, 5000);
  assert.equal(undoLive(token, 4999), true);
  assert.equal(undoLive(token, 5000), false);
});

test("mission dock posts the halt, idempotent pause and supervisor context, refreshing only on resolution", async (t) => {
  const { installMiniDom, MiniElement, miniFire, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 100 }) });
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  await import("./harness/tsxLoader.ts");
  const { createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { MissionDecisions } = await import("../src/components/missions/MissionActions.tsx");
  const { setLocale } = await import("../src/i18n.ts");
  setLocale("en");
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => root.unmount());
  const posts: Array<{ url: string; body: Record<string, unknown>; key: string | null }> = [];
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => {
    if (init.method !== "POST") return Response.json({});
    posts.push({ url, body: JSON.parse(String(init.body)), key: new Headers(init.headers).get("Idempotency-Key") });
    return Response.json({ command_id: 9, event: 8 }, { status: 202 });
  });
  let refreshed = 0;
  for (const [label, count] of [["Ask supervisor", 0], ["Pause and defer", 1], ["Resume", 2]] as const) {
    root.render(createElement(MissionDecisions, { key: label, resume: { mission: 7, halt: 42 }, refresh: () => refreshed++ }));
    await miniSettle();
    miniFire(container.find(label, (el) => el.tagName === "BUTTON" && el.textContent === label), "click");
    await miniSettle();
    assert.equal(refreshed, count);
  }
  const [ask, pause, resume] = posts;
  assert.equal(ask.url, "/api/master/message");
  assert.equal(ask.body.mode, "auto");
  assert.deepEqual(ask.body.context, { kind: "mission", id: 7 });
  assert.match(String(ask.body.text), /halt #42/);
  assert.equal(pause.url, "/api/missions/7/pause");
  assert.ok(pause.key);
  assert.deepEqual(pause.body, { reason: "Paused from Inbox" });
  assert.equal(resume.url, "/api/missions/7/resume");
  assert.equal(resume.body.halt, 42);
  assert.ok(resume.body.key);
});
