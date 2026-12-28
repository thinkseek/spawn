// S2C folded pure-logic contract suite: theme/label/time/format/commands/keys/
// storage/clipboard/token units/locale. One dense table per invariant family.
import assert from "node:assert/strict";
import { test } from "node:test";

import { labels } from "../src/label.ts";
import { THEME_CHOICES, resolveTheme } from "../src/theme.ts";
import {
  MIN_WINDOW_MS, clampDomain, fitDomain, panDomain, tickPattern, zoomDomain,
} from "../src/timeWindow.ts";
import { LINEAR, breakLabel, foldIdle } from "../src/timeFold.ts";
import { compactCount, localDateTime, relativeTime, sinceText, absoluteTitle } from "../src/format.ts";
import { tokenReachNote, tokenReachOf } from "../src/tokenReach.ts";
import { copyText } from "../src/clipboard.ts";
import { browserStorage, readStoredJson, readStoredText, writeStoredJson, writeStoredText, type KeyValueStore } from "../src/browserStorage.ts";
import { commandGist, commandSummary, commandWords, foldCommands, inputAt, inputLeads, INPUT_FRESH_MS } from "../src/commands.ts";
import { KEY_NAMES, armHint, clickArms, keyHint, keyLabel, keyName, panelKey, slashFocusesSearch } from "../src/keys.ts";
import type { KeyPress } from "../src/keys.ts";
import { billingTierBadgeLabel, compactCount as costCompact, costView, dashboard, sortNodeUsageModels, unpricedNote, unpricedNoteTitle } from "../src/cost.ts";
import { modelCostTitle } from "../src/scorecardFormat.ts";
import { snapshotFreshness, effectiveSnapshotFreshness, taskTitle, missionName } from "../src/ordering.ts";
import { spanCounts } from "../src/traceWindow.ts";
import { FRICTION_BUCKETS, frictionBucketLabel, normalizeSystemFriction } from "../src/systemFriction.ts";

const M = 60_000, H = 60 * M;

test("theme choices and resolution", () => {
  assert.deepEqual(THEME_CHOICES, ["system", "light", "dark"]);
  assert.equal(resolveTheme("light", true), "light");
  assert.equal(resolveTheme("dark", false), "dark");
  assert.equal(resolveTheme("system", true), "dark");
  assert.equal(resolveTheme("system", false), "light");
});

test("server label fields are folded onto one line; legacy nulls", () => {
  assert.deepEqual(labels({
    label: "Supply PA owner work · task 156 · Write the slice 12\n owner contract · cancelled",
    task_title: "Write the slice 12 owner contract", mission_name: "Supply PA owner work", agent_id: "a",
  }), { label: "Supply PA owner work · task 156 · Write the slice 12 owner contract · cancelled", task_title: "Write the slice 12 owner contract", mission_name: "Supply PA owner work" });
  const none = labels({ agent_id: "agent_x" });
  assert.deepEqual(none, { label: null, task_title: null, mission_name: null });
  assert.deepEqual(labels(null), none);
  assert.deepEqual(labels({ label: "  ", task_title: 3 }), none);
});

test("taskTitle/missionName prefer server text then derive from brief", () => {
  const brief = "Owner work on Supply PA: write the slice 12 owner contract the same way slice 11 was written.";
  assert.equal(taskTitle({ brief, task_title: "Write the slice 12 owner contract the same way slice 11 was written" }),
    "Write the slice 12 owner contract the same way slice 11 was written");
  assert.equal(taskTitle({ brief }), "Write the slice 12 owner contract the same way slice 11 was written.");
  const text = "Owner work on Supply PA: changes the owner reviews before merging.";
  assert.equal(missionName({ id: 8, text, mission_name: "Supply PA owner work" }), "Supply PA owner work");
  assert.equal(missionName({ id: 8, text }), "Owner work on Supply PA");
});

test("timeWindow zoom/pan/clamp/tick grammar", () => {
  const extent = fitDomain({ start: 0, end: 100_000 });
  assert.deepEqual(extent, { from: -2000, to: 102_000 });
  const half = zoomDomain(extent, 0.5, 50_000, extent);
  assert.deepEqual(half, { from: 24_000, to: 76_000 });
  assert.equal(zoomDomain(extent, 0.5, 102_000, extent).to, 102_000);
  assert.deepEqual(panDomain(half, 1e9, extent), { from: 50_000, to: 102_000 });
  assert.deepEqual(panDomain(half, -1e9, extent), { from: -2000, to: 50_000 });
  assert.deepEqual(zoomDomain(half, 10, 50_000, extent), extent);
  const tight = zoomDomain(half, 1e-9, 30_000, extent);
  assert.equal(tight.to - tight.from, MIN_WINDOW_MS);
  assert.equal(clampDomain({ from: 5, to: 5 }, extent).to - 5, MIN_WINDOW_MS);
  assert.deepEqual([tickPattern(500), tickPattern(5_000), tickPattern(300_000)], ["%H:%M:%S.%L", "%H:%M:%S", "%H:%M"]);
});

test("timeFold gaps squeeze and invert", () => {
  assert.equal(foldIdle([[0, 10 * M], [5 * M, 20 * M]]).breaks.length, 0);
  const near = foldIdle([[0, 10 * M], [30 * M, 40 * M]]);
  assert.equal(near.breaks.length, 0);
  assert.deepEqual(near.blocks, [{ from: 0, to: 40 * M }]);
  assert.equal(foldIdle([]), LINEAR);
  const fold = foldIdle([[0, H], [6 * H, 7 * H]], { keep: 10 * M });
  assert.equal(fold.breaks.length, 1);
  assert.deepEqual(fold.breaks[0], { at: H, from: H, to: 6 * H });
  assert.equal(fold.fold(30 * M), 30 * M);
  assert.equal(fold.fold(6 * H), H + 10 * M);
  assert.equal(fold.fold(3.5 * H), H + 5 * M);
  assert.equal(fold.fold(8 * H), 8 * H - (5 * H - 10 * M));
  const inv = foldIdle([[0, H], [5 * H, 5.5 * H], [30 * H, 31 * H]], { keep: 6 * M });
  let prev = -Infinity;
  for (let t = -H; t <= 33 * H; t += 7 * M) {
    const f = inv.fold(t);
    assert.ok(f >= prev); prev = f;
    assert.ok(Math.abs(inv.unfold(f) - t) < 1e-6);
  }
  assert.equal(inv.breaks.length, 2);
  assert.equal(inv.breaks[1].at, inv.fold(5.5 * H));
  assert.deepEqual([foldIdle([[0, 10 * M], [10 * H, 10 * H + 10 * M]]).keep,
    foldIdle([[0, 10 * H], [30 * H, 40 * H]]).keep,
    foldIdle([[0, 5 * H], [20 * H, 25 * H]]).keep], [2 * M, 30 * M, 18 * M]);
  assert.deepEqual([breakLabel({ at: 0, from: 0, to: 45 * M }), breakLabel({ at: 0, from: 0, to: 5 * H + 12 * M }),
    breakLabel({ at: 0, from: 0, to: 26 * H }), breakLabel({ at: 0, from: 0, to: 72 * H })],
    ["45m idle", "5h 12m idle", "26h idle", "3d idle"]);
  assert.equal(breakLabel({ at: 0, from: 0, to: 45 * M }, "zh"), "空闲 45m");
});

test("compactCount decimal units and cost re-export identity", () => {
  assert.equal(costCompact, compactCount);
  for (const [n, want] of [[0, "0"], [999, "999"], [1e3, "1.0K"], [12_345, "12K"], [999_499, "999K"],
    [999_600, "1.0M"], [4_512_331, "4.5M"], [1_463_163_060, "1.5B"]] as [number, string][]) {
    assert.equal(compactCount(n), want, String(n));
  }
});

test("locale time labels zh/en", () => {
  const NOW = 1_794_224_000_000;
  assert.equal(relativeTime(NOW, "en", NOW), "just now");
  assert.equal(relativeTime(NOW, "zh", NOW), "刚刚");
  assert.equal(relativeTime(NOW - 12_000, "zh", NOW), "12秒前");
  assert.equal(relativeTime(NOW - 2 * M, "zh", NOW), "2分钟前");
  assert.equal(relativeTime(NOW - 2 * M, "en", NOW), "2m ago");
  assert.equal(relativeTime(NOW - 3 * 60 * M, "zh", NOW), "3小时前");
  assert.equal(relativeTime(NOW - 50 * 60 * M, "zh", NOW), "2天前");
  assert.equal(relativeTime(NOW + 12_000, "zh", NOW), "12秒后");
  assert.equal(relativeTime(NOW + 12_000, "en", NOW), "in 12s");
  assert.equal(relativeTime(NOW + 5 * M, "zh", NOW), "5分钟后");
  assert.equal(relativeTime(NOW + 5 * M, "en", NOW), "in 5m");
  assert.equal(relativeTime(NOW + 4 * H, "zh", NOW), "4小时后");
  assert.equal(relativeTime(NOW + 4 * H, "en", NOW), "in 4h");
  assert.equal(relativeTime(NOW + 50 * H, "zh", NOW), "2天后");
  assert.equal(relativeTime(NOW + 50 * H, "en", NOW), "in 2d");
  assert.equal(relativeTime(null, "zh"), "—");
  assert.match(sinceText(Date.now() - 5 * M, "zh"), /^5分钟$/);
  assert.match(absoluteTitle(NOW, "zh") ?? "", / 本地 · .* UTC$/);
  assert.equal(snapshotFreshness(NOW - M, NOW).label, "实时心跳");
  assert.equal(snapshotFreshness(NOW - M, NOW, null, "en").label, "Live");
  assert.equal(snapshotFreshness(NOW - 4 * M, NOW, null, "en").label, "Stale snapshot");
  assert.equal(snapshotFreshness(NOW - 11 * M, NOW, null, "en").label, "Frozen snapshot");
  assert.equal(snapshotFreshness(NOW - 11 * M, NOW, null, "zh").label, "快照冻结");
  assert.equal(effectiveSnapshotFreshness(NOW, NOW, NOW, null, null, null, "en").label, "Live");
  assert.equal(spanCounts({ spans: [{ end: null }, { end: 1 }, { end: 2 }] } as never), "1 running · 2 done");
  assert.equal(spanCounts({ spans: [{ end: null }, { end: 1 }, { end: 2 }] } as never, "zh"), "1 运行中 · 2 已完成");
});

const FROM = Date.UTC(2026, 10, 5, 15, 30);
test("token reach notes and strict field reads", () => {
  assert.equal(tokenReachNote({ tokens_short: null, tokens_from_ms: null }), null);
  assert.equal(tokenReachNote({ tokens_short: "window", tokens_from_ms: FROM }),
    `Tokens counted from ${localDateTime(FROM)} only: the transcript archive begins there, after this window's start.`);
  assert.equal(tokenReachNote({ tokens_short: "window", tokens_from_ms: null }),
    "Tokens not counted: the transcript archive holds no model call.");
  assert.equal(tokenReachNote({ tokens_short: "previous", tokens_from_ms: FROM }),
    `Previous window's tokens counted from ${localDateTime(FROM)} only: the transcript archive begins there, after that window's start.`);
  assert.deepEqual(tokenReachOf({ tokens_short: "window", tokens_from_ms: FROM }), { tokens_short: "window", tokens_from_ms: FROM });
  for (const odd of [{}, { tokens_short: "yes" }, { tokens_short: true }, { tokens_short: null, tokens_from_ms: FROM }])
    assert.equal(tokenReachOf(odd).tokens_short, null);
  for (const odd of [{}, { tokens_from_ms: "1" }, { tokens_from_ms: NaN }, { tokens_from_ms: null }])
    assert.equal(tokenReachOf({ tokens_short: "window", ...odd }).tokens_from_ms, null);
});

function memoryStore(): KeyValueStore & { map: Map<string, string> } {
  const map = new Map<string, string>();
  return { map, getItem: (k) => map.get(k) ?? null, setItem: (k, v) => void map.set(k, v) };
}
const throwingStore: KeyValueStore = { getItem: () => { throw new Error("b"); }, setItem: () => { throw new Error("q"); } };

test("browser storage round-trip and fail-closed fallbacks", () => {
  assert.equal(browserStorage(), null);
  const s = memoryStore();
  assert.equal(writeStoredText(s, "a", "x"), true);
  assert.equal(readStoredText(s, "a"), "x");
  assert.equal(writeStoredJson(s, "b", [1, { two: 2 }]), true);
  assert.deepEqual(readStoredJson(s, "b"), [1, { two: 2 }]);
  assert.equal(readStoredText(s, "missing"), null);
  assert.deepEqual(readStoredJson(s, "missing", []), []);
  s.map.set("bad", "{not json");
  assert.equal(readStoredJson(s, "bad"), null);
  assert.deepEqual(readStoredJson(s, "bad", []), []);
  assert.equal(readStoredText(throwingStore, "a"), null);
  assert.deepEqual(readStoredJson(throwingStore, "a", []), []);
  assert.deepEqual(readStoredJson(null, "a", []), []);
  assert.equal(writeStoredText(throwingStore, "a", "x"), false);
  assert.equal(writeStoredJson(throwingStore, "a", [1]), false);
  assert.equal(writeStoredText(null, "a", "x"), false);
  const cyc: Record<string, unknown> = {}; cyc.self = cyc;
  const m2 = memoryStore();
  assert.equal(writeStoredJson(m2, "c", cyc), false);
  assert.equal(m2.map.has("c"), false);
});

type Area = { value: string; removed: boolean };
function fakePage(exec: boolean | "throw") {
  const areas: Area[] = []; const focused: string[] = [];
  const document = {
    activeElement: { focus: () => focused.push("terminal") },
    body: { appendChild: (a: Area) => areas.push(a) },
    createElement: () => {
      const a: Area & Record<string, unknown> = { value: "", removed: false, style: {} };
      a.setAttribute = () => {}; a.select = () => {}; a.remove = () => { a.removed = true; };
      return a;
    },
    execCommand: (cmd: string) => { assert.equal(cmd, "copy"); if (exec === "throw") throw new Error("d"); return exec; },
  };
  return { document, areas, focused };
}
function installNavDoc(navigator: unknown, document: unknown) {
  Object.defineProperty(globalThis, "navigator", { value: navigator, configurable: true });
  Object.defineProperty(globalThis, "document", { value: document, configurable: true });
}
test("copyText prefers clipboard API then execCommand fallback", async () => {
  const written: string[] = [];
  const p1 = fakePage(false);
  installNavDoc({ clipboard: { writeText: async (t: string) => void written.push(t) } }, p1.document);
  assert.equal(await copyText("spawn ok"), true);
  assert.deepEqual(written, ["spawn ok"]);
  assert.equal(p1.areas.length, 0);
  const p2 = fakePage(true);
  installNavDoc({}, p2.document);
  assert.equal(await copyText("spawn judge"), true);
  assert.equal(p2.areas[0].value, "spawn judge");
  assert.equal(p2.areas[0].removed, true);
  assert.deepEqual(p2.focused, ["terminal"]);
  const p3 = fakePage("throw");
  installNavDoc({ clipboard: { writeText: async () => Promise.reject(new Error("no focus")) } }, p3.document);
  assert.equal(await copyText("x"), false);
  assert.equal(p3.areas[0].removed, true);
});

const DIGEST = [
  "Spawn dispatcher: 1 update for you. Check a worker with `/x/spawn tail --session <session>` before acting.",
  "- session_resident_supply — stalled: task #221 (mission #6) has not moved",
  "",
].join("\n");
test("command gist/words/folding", () => {
  assert.equal(commandGist(DIGEST), "session_resident_supply — stalled: task #221 (mission #6) has not moved");
  assert.equal(commandGist("Spawn dispatcher: 2 updates for you. Check.\n- a — one\n- b — two\n"), "a — one (+1 more)");
  assert.equal(commandGist("\n  keep the branch, rebase it\nmore"), "keep the branch, rebase it");
  assert.equal(commandGist(""), null);
  assert.equal(commandGist(null), null);
  assert.equal(commandGist("Spawn dispatcher: 1 update for you."), "Spawn dispatcher: 1 update for you.");
  assert.equal(commandWords("human", "input", "keep the branch"), "You → input · keep the branch");
  assert.equal(commandWords("spawn-dispatch", "input", DIGEST), "Dispatcher → input · session_resident_supply — stalled: task #221 (mission #6) has not moved");
  assert.equal(commandWords("spawn-liveness", "resume", null), "Liveness → resume");
  assert.equal(commandWords("someone-new", "stop", null), "someone-new → stop");
  const rec = (principal: string, action: string, text: string) => ({ principal, action, text });
  const runs = foldCommands([rec("spawn-dispatch", "input", "a"), rec("spawn-dispatch", "input", "b"), rec("spawn-dispatch", "input", "c"),
    rec("spawn-liveness", "resume", "r"), rec("spawn-dispatch", "input", "d"), rec("human", "input", "e")]);
  assert.deepEqual(runs.map((r) => [r.first.principal, r.items.map((i) => i.text).join("")]),
    [["spawn-dispatch", "abc"], ["spawn-liveness", "r"], ["spawn-dispatch", "d"], ["human", "e"]]);
  const now = 1_794_200_000_000;
  const records = [{ text: "newest digest", created_at_ms: now - 60_000 }, { text: "Owner note: act on it now", created_at_ms: now - 2 * 86_400_000 }];
  const at = inputAt("Owner note: act on it now", records);
  assert.equal(at, now - 2 * 86_400_000);
  assert.equal(inputLeads("supervisor", at, now), false);
  assert.equal(inputLeads("supervisor", now - INPUT_FRESH_MS, now), true);
  assert.equal(inputLeads("rsi", inputAt("not in the list", records), now), false);
  assert.equal(inputLeads("worker", at, now), true);
  const long = "x".repeat(900);
  assert.equal(inputAt(long.slice(0, 600), [{ text: long, created_at_ms: 5 }]), 5);
});

const press = (key: string, over: Partial<KeyPress> = {}): KeyPress => ({ key, ctrlKey: false, altKey: false, metaKey: false, repeat: false, onPanel: true, armed: true, ...over });
test("key grammar names/modifiers/arming/hints", () => {
  assert.deepEqual(["Escape", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Enter", "y", "n"].map((k) => keyName(press(k))), KEY_NAMES);
  assert.equal(keyName(press("Y")), "y");
  assert.equal(keyName(press("N")), "n");
  for (const k of ["a", "Tab", " ", "Backspace", "F1", "Home", "1", "Delete"]) assert.equal(keyName(press(k)), null, k);
  assert.equal(keyName(press("Escape", { onPanel: false })), null);
  assert.equal(keyName(press("ArrowDown", { repeat: true })), null);
  assert.equal(keyName(press("y", { ctrlKey: true })), null);
  assert.equal(keyName(press("n", { metaKey: true })), null);
  assert.equal(keyName(press("ArrowLeft", { altKey: true })), null);
  assert.equal(keyName(press("Enter", { isComposing: true })), null);
  for (const k of ["Escape", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "y", "n"]) {
    assert.equal(panelKey(press(k, { armed: false })), null);
    assert.equal(keyName(press(k, { armed: false })), null);
  }
  assert.deepEqual(panelKey(press("Enter", { armed: false })), { arm: true });
  assert.equal(keyName(press("Enter", { armed: false })), null);
  assert.deepEqual(panelKey(press("Enter")), { send: "enter" });
  assert.deepEqual(panelKey(press("Escape")), { send: "escape" });
  assert.equal(panelKey(press("a")), null);
  assert.equal(panelKey(press("Enter", { armed: false, onPanel: false })), null);
  assert.equal(panelKey(press("Enter", { armed: false, repeat: true })), null);
  assert.equal(panelKey(press("Enter", { armed: false, ctrlKey: true })), null);
  assert.equal(panelKey(press("Enter", { armed: false, isComposing: true })), null);
  assert.deepEqual(KEY_NAMES.map(keyLabel), ["Esc", "↑", "↓", "←", "→", "Enter", "Y", "N"]);
  assert.equal(keyHint("agent_worker_a"), "Keys go to agent_worker_a: Esc ↑ ↓ ← → Enter Y N");
  assert.equal(armHint("agent_worker_a"), "Click the screen or press Enter to send keys to agent_worker_a");
  assert.equal(commandSummary("key", "escape"), "Esc");
  assert.equal(commandSummary("key", "f9"), "f9");
  assert.equal(commandSummary("input", "escape"), "escape");
  assert.equal(commandWords("human", "key", "enter"), "You → key · Enter");
  assert.equal(commandWords("spawn_supervisor", "key", "y"), "Supervisor → key · Y");
  const slash = { key: "/", ctrlKey: false, altKey: false, metaKey: false, inText: false, armed: false, modal: false };
  assert.equal(slashFocusesSearch(slash), true);
  assert.equal(slashFocusesSearch({ ...slash, inText: true }), false);
  assert.equal(slashFocusesSearch({ ...slash, armed: true }), false);
  assert.equal(slashFocusesSearch({ ...slash, modal: true }), false);
  assert.equal(slashFocusesSearch({ ...slash, ctrlKey: true }), false);
  assert.equal(slashFocusesSearch({ ...slash, metaKey: true }), false);
  assert.equal(slashFocusesSearch({ ...slash, altKey: true }), false);
  assert.equal(slashFocusesSearch({ ...slash, key: "?" }), false);
  const click = { button: 0, modified: false, selected: false, inside: true };
  assert.equal(clickArms(click), true);
  assert.equal(clickArms({ ...click, selected: true }), false);
  assert.equal(clickArms({ ...click, inside: false }), false);
  assert.equal(clickArms({ ...click, button: 1 }), false);
  assert.equal(clickArms({ ...click, button: 2 }), false);
  assert.equal(clickArms({ ...click, modified: true }), false);
});

const COST_ANSWER = {
  total: { tokens: { input: 100_000, output: 85_000, cache_write: 0, cache_read: 200_000 }, unpriced_tokens: 275_000 },
  models: [
    { model: "bb-model-z", tokens: { input: 75_000, output: 0, cache_write: 0, cache_read: 0 }, usd: null, unpriced_tokens: 75_000 },
    { model: "bb-model-y", tokens: { input: 200_000, output: 0, cache_write: 0, cache_read: 0 }, usd: null, unpriced_tokens: 200_000 },
  ],
} as never;
test("cost unpriced notes full/compact and titles", () => {
  const exact = unpricedNote(COST_ANSWER) ?? "";
  const compact = unpricedNote(COST_ANSWER, compactCount) ?? "";
  assert.match(compact, /^275K of 385K tokens \(71%\) ran on models with no price \(bb-model-y 200K, bb-model-z 75K\)/);
  assert.match(exact, /^275,000 of 385,000 tokens \(71%\) ran on models with no price \(bb-model-y 200,000, bb-model-z 75,000\)/);
  assert.equal(unpricedNote({ total: { tokens: {}, unpriced_tokens: 0 } } as never), null);
  const view = costView(COST_ANSWER);
  assert.match(view.unpriced_note ?? "", /^275,000 of 385,000 tokens \(71%\)/);
  assert.match(view.unpriced_note_compact ?? "", /^275K of 385K tokens \(71%\)/);
  const title = unpricedNoteTitle(view);
  assert.equal(title.split("\n\n")[0], view.unpriced_note);
  assert.match(title, /\n\nSPAWN_MODEL_PRICES is a JSON object/);
  assert.match(unpricedNoteTitle({ unpriced_note: null }), /^SPAWN_MODEL_PRICES is a JSON object/);
  assert.equal(modelCostTitle("m", 1_463_163_060, 209_023_294), "m: 1,463,163,060 tokens, 209,023,294 per landing");
  assert.equal(modelCostTitle("m", 6_100, 2_033.333), "m: 6,100 tokens, 2,033.333 per landing");
  assert.equal(modelCostTitle("m", 6_100, null), "m: 6,100 tokens");
});

test("node usage sorting and unified fleet dashboard", () => {
  const tok = (n: number) => ({ input: n, output: 0, cache_write: 0, cache_read: 0 });
  const sorted = sortNodeUsageModels([
    { source: "t3", model: "ark/kuka-t", tier: "internal_free", messages: 1, tokens: tok(100), usd: 0, unpriced_tokens: 0 },
    { source: "claude", model: "coze-2-2-turbo", tier: "payg_api", messages: 1, tokens: tok(50), usd: null, unpriced_tokens: 50 },
    { source: "t3", model: "model_api/seed", tier: "internal_free", messages: 1, tokens: tok(500), usd: 0, unpriced_tokens: 0 },
    { source: "agy", model: "gemini-4-neon-high", tier: "fixed_subscription", messages: 1, tokens: tok(10), usd: 12.5, unpriced_tokens: 0 },
  ]);
  assert.deepEqual(
    sorted.map((r) => r.model),
    ["gemini-4-neon-high", "model_api/seed", "ark/kuka-t", "coze-2-2-turbo"],
  );

  const fleetAnswer = {
    window: "24h",
    since_ms: 0,
    until_ms: 86_400_000,
    total: { usd: 41.27, tokens: tok(1_000), unpriced_tokens: 0 },
    models: [{ model: "claude-opus-5-5", usd: 41.27, tokens: tok(1_000), unpriced_tokens: 0 }],
    node_usage: {
      total: { usd: 38.65, messages: 5, tokens: tok(500), unpriced_tokens: 0 },
      by_node: [],
      by_model: [
        { source: "claude", model: "claude-opus-5-5", tier: "fixed_subscription" as const, messages: 2, tokens: tok(200), usd: 8.65, unpriced_tokens: 0 },
        { source: "agy", model: "gemini-4-neon-high", tier: "fixed_subscription" as const, messages: 3, tokens: tok(300), usd: 30.0, unpriced_tokens: 0 },
        { source: "astergate_ext", model: "external-only-model", tier: "external_key" as const, messages: 1, tokens: tok(999), usd: 15.0, unpriced_tokens: 0 },
      ],
    },
    billing_tiers: {
      fixed_subscription: { tokens: tok(1_500), messages: 5, retail_equiv_usd: 75.07 },
      internal_free: { tokens: tok(0), messages: 0, usd: 0 },
      payg_api: { tokens: tok(0), messages: 0, estimated_usd: 4.85 },
      external_key: { tokens: tok(0), messages: 0, retail_equiv_usd: 0 },
      owner_cash_estimated_usd: 4.85,
    },
  };
  const fleetDash = dashboard(fleetAnswer, "en");
  assert.equal(fleetDash.spend.value, "$79.92");
  assert.equal(fleetDash.spend.detail, "cash $4.85 · sub equiv $75.07");
  assert.equal(fleetDash.models[0]?.key, "claude-opus-5-5");
  assert.equal(fleetDash.models[0]?.usd, "$49.92");
  assert.equal(fleetDash.models[1]?.key, "gemini-4-neon-high");
  assert.equal(fleetDash.models.some((m) => m.key === "external-only-model"), false);
  assert.equal(billingTierBadgeLabel("external_key", "zh"), "外部 Key");
  assert.equal(billingTierBadgeLabel("external_key", "en"), "Ext");

  const scopedDash = dashboard({ ...fleetAnswer, mission: 4 }, "en");
  assert.equal(scopedDash.spend.value, "$41.27");
  assert.equal(scopedDash.models.length, 1);
});

test("systemFriction exposes 5 live buckets including drift_and_stall and drops retired dead buckets", () => {
  assert.deepEqual(FRICTION_BUCKETS, ["handoff_schema_reject", "lease_or_patch_cap", "prompt_safety_trip", "controller_host_fault", "drift_and_stall"]);
  assert.deepEqual([frictionBucketLabel("drift_and_stall", "en"), frictionBucketLabel("drift_and_stall", "zh")], ["Base drift or stall", "基线漂移或任务停滞"]);
  const n = normalizeSystemFriction({
    incidents: 3, affected_tasks: 2, judged_affected_tasks: 2, wasted_secs: 15, judged_tasks: 4, tax: 0.5,
    top: ["drift_and_stall", "data_affinity_miss", "infra_retry_jitter"].map((bucket) => ({ bucket, incidents: 1, affected_tasks: 1, wasted_secs: 5 })),
  });
  assert.deepEqual(n.top.map((t) => t.bucket), ["drift_and_stall", "unknown", "unknown"]);
  assert.equal(n.incidents_24h, null);
  assert.equal(n.top[0]?.latest_sample, null);
  const timed = normalizeSystemFriction({
    incidents: 3, affected_tasks: 2, judged_affected_tasks: 2, wasted_secs: 15, judged_tasks: 4, tax: 0.5,
    incidents_24h: 0, incidents_7d: 3, affected_tasks_24h: 0, wasted_secs_24h: 0, last_incident_at_ms: 1798200000000,
    top: [{ bucket: "controller_host_fault", incidents: 3, affected_tasks: 2, wasted_secs: 15, incidents_24h: 0, last_incident_at_ms: 1798200000000, latest_sample: "node gave no verdict" }],
  });
  assert.equal(timed.incidents_24h, 0);
  assert.equal(timed.last_incident_at_ms, 1798200000000);
  assert.equal(timed.top[0]?.latest_sample, "node gave no verdict");
});
