// Unit tests for the composer ergonomics pure module (#617): busy-route
// shortcuts, IME safety, the 32 KiB paste fold, the Prompt Stash and the
// Alt+Up queue recall pick.
//
// Run: `node --test web/test/composerErgonomics.test.ts` (Node 22 type
// stripping).

import assert from "node:assert/strict";
import { test } from "node:test";

import type { AgentQueueItem } from "../src/agent-runtime/types.ts";
import {
  INITIAL_PRIMARY_TRACK,
  PASTE_FOLD_BYTES,
  PROMPT_STASH_LIMIT,
  STOP_SEND_GUARD_MS,
  agentOutboxStorageKey,
  checkAgentDeliveryTarget,
  classifyPaste,
  classifyPendingAgentError,
  draftBlocks,
  draftIdentityScope,
  draftStorageKey,
  expectedPrincipalTag,
  latestRecallableQueueItem,
  parsePendingAgentEntries,
  parseScopedDraft,
  parseStash,
  promptStashStorageKey,
  pushStash,
  readPendingAgentEntries,
  readScopedDraft,
  releaseSendGuard,
  removeStash,
  resolveComposerKey,
  routeQueueMode,
  sendClickGuarded,
  serializeBlocks,
  splitBlocks,
  terminalProjectScope,
  trackPrimaryAction,
  writePendingAgentEntries,
  writeScopedDraft,
  type DraftScope,
  type KeyChord,
  type PendingAgentEntry,
  type PromptStashEntry,
} from "../src/composerErgonomics.ts";

function chord(partial: Partial<KeyChord> & { key: string }): KeyChord {
  return {
    ctrlKey: false,
    metaKey: false,
    shiftKey: false,
    altKey: false,
    repeat: false,
    composing: false,
    ...partial,
  };
}

const BUSY = { busy: true, draftEmpty: false };
const IDLE = { busy: false, draftEmpty: false };

test("Enter follows the default route; Cmd/Ctrl+Enter steers only while busy", () => {
  const dflt = { kind: "send", route: { kind: "default_auto" } };
  const steer = { kind: "send", route: { kind: "opposite_steer" } };
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter" }), BUSY), dflt);
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", ctrlKey: true }), BUSY), steer);
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", metaKey: true }), BUSY), steer);
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", ctrlKey: true }), IDLE), dflt);
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", shiftKey: true }), BUSY), { kind: "none" });
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", repeat: true }), BUSY), { kind: "swallow" });
});

test("routes map to queue modes; an exited terminal always queues", () => {
  assert.equal(routeQueueMode({ kind: "default_auto" }, false), "auto");
  assert.equal(routeQueueMode({ kind: "opposite_steer" }, false), "steer");
  assert.equal(routeQueueMode({ kind: "default_auto" }, true), "queue");
  assert.equal(routeQueueMode({ kind: "opposite_steer" }, true), "queue");
});

test("no shortcut fires while an IME composition is in flight", () => {
  const empty = { busy: true, draftEmpty: true };
  for (const c of [
    chord({ key: "Enter", composing: true }),
    chord({ key: "Enter", ctrlKey: true, composing: true }),
    chord({ key: "s", metaKey: true, composing: true }),
    chord({ key: "V", ctrlKey: true, shiftKey: true, composing: true }),
    chord({ key: "ArrowUp", altKey: true, composing: true }),
  ]) {
    assert.deepEqual(resolveComposerKey(c, empty), { kind: "none" }, JSON.stringify(c));
    assert.deepEqual(resolveComposerKey(c, BUSY), { kind: "none" }, JSON.stringify(c));
  }
});

test("Cmd/Ctrl+S stashes a draft and restores on an empty one; plain S is typing", () => {
  assert.deepEqual(resolveComposerKey(chord({ key: "s", ctrlKey: true }), IDLE), { kind: "stash_push" });
  assert.deepEqual(
    resolveComposerKey(chord({ key: "s", metaKey: true }), { busy: false, draftEmpty: true }),
    { kind: "stash_restore" },
  );
  assert.deepEqual(resolveComposerKey(chord({ key: "s" }), IDLE), { kind: "none" });
  assert.deepEqual(resolveComposerKey(chord({ key: "S", ctrlKey: true, shiftKey: true }), IDLE), { kind: "none" });
});

test("Alt+Up recalls the queue only from an empty draft", () => {
  assert.deepEqual(
    resolveComposerKey(chord({ key: "ArrowUp", altKey: true }), { busy: true, draftEmpty: true }),
    { kind: "recall_queued" },
  );
  assert.deepEqual(resolveComposerKey(chord({ key: "ArrowUp", altKey: true }), BUSY), { kind: "none" });
  assert.deepEqual(
    resolveComposerKey(chord({ key: "ArrowUp" }), { busy: true, draftEmpty: true }),
    { kind: "none" },
  );
});

test("32 KiB paste fold: 32_767 B inline, 32_768 B folds, Cmd/Ctrl+Shift+V forces inline", () => {
  assert.equal(PASTE_FOLD_BYTES, 32_768);
  const below = "a".repeat(32_767);
  const at = "a".repeat(32_768);
  assert.deepEqual(classifyPaste(below, false, "p1"), { kind: "inline" });
  const folded = classifyPaste(at, false, "p2");
  assert.equal(folded.kind, "fold");
  if (folded.kind !== "fold") return;
  assert.equal(folded.block.byteLength, 32_768);
  assert.equal(folded.block.fullText, at);
  assert.equal(folded.block.id, "p2");
  assert.match(folded.block.label, /32\.0 KiB/);
  assert.ok(folded.block.previewHead.length < at.length);
  // Bytes, not characters: 10_923 three-byte chars = 32_769 B fold.
  assert.equal(classifyPaste("中".repeat(10_923), false, "p3").kind, "fold");
  assert.deepEqual(classifyPaste(at, true, "p4"), { kind: "inline" });
  assert.deepEqual(
    resolveComposerKey(chord({ key: "V", metaKey: true, shiftKey: true }), IDLE),
    { kind: "force_inline_paste" },
  );
});

test("blocks serialize to the full text and split back losslessly", () => {
  const fold = classifyPaste("x\n".repeat(20_000), false, "f");
  assert.equal(fold.kind, "fold");
  if (fold.kind !== "fold") return;
  const blocks = draftBlocks("see the log:", [fold.block]);
  assert.equal(serializeBlocks(blocks), `see the log:\n\n${fold.block.fullText}`);
  assert.equal(serializeBlocks(draftBlocks("  ", [fold.block])), fold.block.fullText);
  assert.deepEqual(splitBlocks(blocks), { text: "see the log:", folds: [fold.block] });
});

function entry(n: number): PromptStashEntry {
  return {
    id: `e${n}`,
    sessionScope: n % 2 === 0 ? "node/t1" : null,
    blocks: [{ kind: "inline_text", text: `draft ${n}` }],
    createdAtMs: n,
  };
}

test("Prompt Stash is LIFO, capped at 50, deletes single entries and survives a reload", () => {
  let stash: PromptStashEntry[] = [];
  for (let n = 1; n <= PROMPT_STASH_LIMIT + 5; n += 1) stash = pushStash(stash, entry(n));
  assert.equal(stash.length, PROMPT_STASH_LIMIT);
  assert.equal(stash[0].id, "e55");
  assert.equal(stash.at(-1)?.id, "e6");
  stash = removeStash(stash, "e54");
  assert.deepEqual(stash.slice(0, 2).map((e) => e.id), ["e55", "e53"]);
  const reloaded = parseStash(JSON.stringify(stash));
  assert.deepEqual(reloaded, stash);
  assert.equal(serializeBlocks(reloaded[0].blocks), "draft 55");
});

test("a malformed persisted stash is dropped, never thrown", () => {
  assert.deepEqual(parseStash(null), []);
  assert.deepEqual(parseStash("{oops"), []);
  assert.deepEqual(parseStash('{"id":1}'), []);
  assert.deepEqual(
    parseStash(JSON.stringify([entry(1), { id: "bad", blocks: [{ kind: "html" }] }])),
    [entry(1)],
  );
});

function item(id: number, status: AgentQueueItem["status"], created: number): AgentQueueItem {
  return {
    id,
    terminal_address: "node/t1",
    agent_id: "a",
    session_id: "s",
    managed_session_id: null,
    idempotency_key: `k${id}`,
    mode: "queue",
    text: `item ${id}`,
    position: id,
    status,
    principal: "p",
    revision: 1,
    error: null,
    created_at_ms: created,
    updated_at_ms: created,
    claimed_at_ms: null,
    lease_ms: 0,
    delivered_at_ms: null,
  };
}

test("Alt+Up recall picks the newest queued item and never replaces an edit in progress", () => {
  const items = [
    item(1, "queued", 100),
    item(2, "delivering", 400),
    item(3, "queued", 300),
    item(4, "delivered", 500),
    item(5, "failed", 600),
  ];
  assert.equal(latestRecallableQueueItem(items, null)?.id, 3);
  assert.equal(latestRecallableQueueItem([item(7, "queued", 1), item(8, "queued", 1)], null)?.id, 8);
  assert.equal(latestRecallableQueueItem(items, 1), null);
  assert.equal(latestRecallableQueueItem([item(2, "delivering", 1)], null), null);
});

test("Send ignores clicks for 500 ms after Stop turns back into Send", () => {
  assert.equal(STOP_SEND_GUARD_MS, 500);
  // A first Send (never Stop before) is not guarded.
  assert.equal(sendClickGuarded(INITIAL_PRIMARY_TRACK, 0), false);
  const stop = trackPrimaryAction(INITIAL_PRIMARY_TRACK, "stop", true, 1_000);
  assert.equal(sendClickGuarded(stop, 1_100), false);
  // Typing a draft while the agent works swaps Stop for Send: no guard.
  assert.equal(sendClickGuarded(trackPrimaryAction(stop, "send", true, 1_500), 1_500), false);
  // The interrupt lands: the agent stops working and Stop turns into Send.
  const send = trackPrimaryAction(stop, "send", false, 2_000);
  assert.equal(sendClickGuarded(send, 2_000), true);
  assert.equal(sendClickGuarded(send, 2_499), true);
  assert.equal(sendClickGuarded(send, 2_500), false);
  // Editing the draft releases it early.
  assert.equal(sendClickGuarded(releaseSendGuard(send), 2_100), false);
  // The same role again keeps the moment it flipped.
  assert.equal(trackPrimaryAction(send, "send", false, 2_400), send);
});

function fakeStorage(options: { failWrite?: boolean } = {}) {
  const map = new Map<string, string>();
  return {
    map,
    store: {
      getItem: (key: string) => map.get(key) ?? null,
      setItem: (key: string, value: string) => {
        if (options.failWrite) throw new Error("QuotaExceededError");
        map.set(key, value);
      },
      removeItem: (key: string) => {
        map.delete(key);
      },
    },
  };
}

test("#739 scoped drafts isolate 2 projects × 2 accounts × 2 sessions including folded pastes and token rotation", () => {
  const { store } = fakeStorage();
  const acctA = draftIdentityScope("tok-account-a", "operator");
  const acctARotated = draftIdentityScope("tok-account-a-rotated", "operator");
  const acctAViewer = draftIdentityScope("tok-account-a", "viewer");
  const acctB = draftIdentityScope("tok-account-b", "operator");
  const cookieDev1 = draftIdentityScope(null, "operator", {
    principal: "device_operator",
    role: "operator",
    device: { id: "dev_1" },
  });
  const cookieDev2 = draftIdentityScope(null, "operator", {
    principal: "device_operator",
    role: "operator",
    device: { id: "dev_2" },
  });
  assert.equal(new Set([acctA, acctARotated, acctAViewer, acctB, cookieDev1, cookieDev2]).size, 6);
  assert.equal(
    expectedPrincipalTag({ principal: "device_operator", role: "operator", device: { id: "dev_1" } }),
    "device_operator:dev_1",
  );
  assert.equal(
    expectedPrincipalTag({ principal: "admin_token", role: "operator", device: null }),
    "admin_token",
  );

  const projA = terminalProjectScope(
    { origin: { kind: "spawn_managed", owner_session: "s1", terminal_name: "t1", workspace: "/proj-a" }, cwd: "/proj-a" },
    "https://spawn.local",
  )!;
  const projB = terminalProjectScope(
    { origin: { kind: "spawn_managed", owner_session: "s2", terminal_name: "t1", workspace: "/proj-b" }, cwd: "/proj-b" },
    "https://spawn.local",
  )!;
  assert.notEqual(projA, projB);
  assert.notEqual(promptStashStorageKey(acctA, projA), promptStashStorageKey(acctB, projA));
  assert.notEqual(promptStashStorageKey(acctA, projA), promptStashStorageKey(acctA, projB));

  const fold = classifyPaste("L\n".repeat(20_000), false, "fold-1");
  assert.equal(fold.kind, "fold");
  if (fold.kind !== "fold") return;

  const scopes: Array<{ scope: DraftScope; text: string; folds: typeof fold.block[] }> = [
    { scope: { identity: acctA, project: projA, session: "t1" }, text: "A/projA/t1", folds: [fold.block] },
    { scope: { identity: acctA, project: projA, session: "t2" }, text: "A/projA/t2", folds: [] },
    { scope: { identity: acctA, project: projB, session: "t1" }, text: "A/projB/t1", folds: [] },
    { scope: { identity: acctB, project: projA, session: "t1" }, text: "B/projA/t1", folds: [] },
  ];
  for (const [idx, row] of scopes.entries()) {
    assert.equal(
      writeScopedDraft(store, row.scope, {
        version: 2,
        id: `k-${idx}`,
        ...row.scope,
        blocks: draftBlocks(row.text, row.folds),
        updatedAtMs: 1_000 + idx,
      }),
      true,
    );
  }
  for (const row of scopes) {
    const got = readScopedDraft(store, row.scope);
    assert.ok(got, `restores ${row.text}`);
    assert.deepEqual(splitBlocks(got.blocks), { text: row.text, folds: row.folds });
  }
  // Rotated token and viewer role never read account A's draft.
  assert.equal(readScopedDraft(store, { identity: acctARotated, project: projA, session: "t1" }), null);
  assert.equal(readScopedDraft(store, { identity: acctAViewer, project: projA, session: "t1" }), null);
  // Scope mismatch inside raw JSON is rejected fail-closed.
  const raw = store.getItem(draftStorageKey(scopes[0].scope));
  assert.equal(parseScopedDraft(raw, scopes[3].scope), null);

  // QuotaExceededError / blocked storage fails gracefully without throwing.
  const full = fakeStorage({ failWrite: true });
  assert.equal(
    writeScopedDraft(full.store, scopes[0].scope, {
      version: 2,
      id: "k-full",
      ...scopes[0].scope,
      blocks: draftBlocks("unsaved", []),
      updatedAtMs: 2_000,
    }),
    false,
  );
  assert.equal(writeScopedDraft(null, scopes[0].scope, null), false);
});

test("#739 pending agent outbox blocks delivery on target or auth change and classifies errors", () => {
  const { store } = fakeStorage();
  const scope: DraftScope = { identity: "tok:aaa:operator", project: "https://spawn.local|/proj-a", session: "t1" };
  const entry: PendingAgentEntry = {
    key: "webq-overnight-1",
    ...scope,
    ownerSession: "sess-1",
    expectedPrincipal: "device_operator:dev_1",
    mode: "auto",
    blocks: draftBlocks("run nightly verification", []),
    text: "run nightly verification",
    createdAtMs: 1_000,
    attempts: 1,
    lastError: "network offline",
    state: { kind: "pending" },
  };
  assert.equal(writePendingAgentEntries(store, scope, [entry]), true);
  assert.equal(readPendingAgentEntries(store, scope).length, 1);
  const raw = store.getItem(agentOutboxStorageKey(scope));
  assert.ok(raw, "pending entry stored under real scope key");
  assert.deepEqual(
    parsePendingAgentEntries(raw, { ...scope, identity: "tok:bbb:operator" }),
    [],
  );

  // Exact match passes.
  assert.deepEqual(checkAgentDeliveryTarget(entry, scope, "sess-1", true), { ok: true });
  // Auth/identity change blocks with blocked_auth.
  const authChanged = checkAgentDeliveryTarget(entry, { ...scope, identity: "tok:bbb:operator" }, "sess-1", true);
  assert.equal(authChanged.ok, false);
  if (!authChanged.ok) assert.equal(authChanged.kind, "blocked_auth");
  // Target project / ownerSession / missing terminal blocks with blocked_target.
  const projChanged = checkAgentDeliveryTarget(entry, { ...scope, project: "https://spawn.local|/proj-b" }, "sess-1", true);
  assert.equal(projChanged.ok, false);
  if (!projChanged.ok) assert.equal(projChanged.kind, "blocked_target");
  const ownerChanged = checkAgentDeliveryTarget(entry, scope, "sess-2", true);
  assert.equal(ownerChanged.ok, false);
  if (!ownerChanged.ok) assert.equal(ownerChanged.kind, "blocked_target");
  const missingTerm = checkAgentDeliveryTarget(entry, scope, "sess-1", false);
  assert.equal(missingTerm.ok, false);
  if (!missingTerm.ok) assert.equal(missingTerm.kind, "blocked_target");

  // Error classification distinguishes retryable vs auth/target blocks vs refused.
  assert.equal(classifyPendingAgentError({ kind: "network", message: "offline" }), "retry");
  assert.equal(classifyPendingAgentError({ kind: "unavailable", message: "503" }), "retry");
  assert.equal(classifyPendingAgentError({ kind: "unauthorized", message: "401" }), "blocked_auth");
  assert.equal(classifyPendingAgentError({ kind: "forbidden_readonly", message: "403" }), "blocked_auth");
  assert.equal(classifyPendingAgentError({ kind: "not_found", message: "404" }), "blocked_target");
  assert.equal(classifyPendingAgentError({ kind: "state_conflict", message: "target_changed: ..." }), "blocked_target");
  assert.equal(classifyPendingAgentError({ kind: "idempotency_conflict", message: "409" }), "refused");
});
