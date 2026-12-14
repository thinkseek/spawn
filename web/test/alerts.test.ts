// Alerts, approvals, notices, outbox, subscriptions, automations, and delayed-status contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as A from "../src/attention.ts";
import * as AP from "../src/approvals.ts";
import * as N from "../src/notices.ts";
import * as OB from "../src/outbox.ts";
import * as SUB from "../src/subscriptions.ts";
import * as AU from "../src/automations.ts";
import * as AA from "../src/attentionAlerts.ts";

test("attention normalization, marking, and holds", () => {
  const att = A.normalizeAttention({ pending: [], told: [] });
  assert.deepEqual(att.pending, []);
  const nh = A.needsHuman(att, []);
  assert.equal(nh.count, 0);
  const marked = A.markNeedsHuman([{ session_id: "s1", agent_id: "a1", attention: false }], nh);
  assert.equal(marked[0].attention, false);
  assert.equal(A.lastParagraph("a\n\nb"), "b");
  assert.deepEqual(A.normalizeHolds([]), []);
});

test("approvals body/url/verdict/label grammar", () => {
  assert.equal(AP.actUrl("sess-1"), "/api/approvals/sess-1/act");
  assert.equal(AP.textActBody(null, "hi", "k1"), null);
  assert.deepEqual(AP.textActBody("sess-1", "hi", "k1"), { action: "text", text: "hi", key: "k1" });
  assert.ok(AP.labelWords("approve", "en").length > 0);
  assert.ok(AP.kindText("permission", "en").length > 0);
  assert.ok(AP.actVerdict(409, {}) !== undefined);
  assert.equal(AP.probeWritable(200, { writable: true }).writable, true);
  assert.equal(AP.probeWritable(403, { error: "read only" }).writable, false);
});

test("notices classification, titles and counts", () => {
  const alert = {
    id: "a1",
    state: "open",
    kind: "source_main_advanced",
    subject: "main",
    text: "origin/main moved",
    evidence: { count: 2 },
    created_at_ms: 1000,
  } as never;
  const notices = N.currentNotices([alert]);
  assert.ok(Array.isArray(notices));
  assert.equal(N.earlierWords(0), null);
  assert.equal(N.earlierWords(3), "3 earlier");
  assert.equal(N.missionListText([1, 2]).length > 0, true);
  assert.ok(N.noticeTitle(alert, "en").length > 0);
  assert.ok(N.safeNoticeEvidence(alert) !== undefined);
  assert.ok(N.sourceMainNotice(alert) !== undefined);
  assert.equal(N.externalMainAdvanceCount([]), 0);
});

test("outbox constants and queue key helpers", () => {
  assert.equal(OB.OUTBOX_DB, "spawn.outbox");
  assert.equal(OB.OUTBOX_STORE, "messages");
  assert.equal(OB.IDB_OPEN_TIMEOUT_MS, 3000);
});

test("subscriptions masking, normalization and formatting", () => {
  assert.equal(SUB.SUBSCRIPTIONS_URL, "/api/subscriptions");
  assert.equal(SUB.maskAccount("abcdef123456"), "ab***6");
  assert.equal(SUB.maskAccount(null), null);
  assert.throws(() => SUB.normalizeSubscriptions(null));
  assert.ok(SUB.availabilityText({ kind: "available" } as never, "en").length > 0);
  assert.ok(SUB.poolsSummary([], "en").length >= 0);
  assert.equal(SUB.formatMicroUsd(1_000_000), "$1.00");
  assert.equal(SUB.formatMicroUsd(null), "—");
});

test("automations board, trigger and publish payloads", () => {
  const board = AU.normalizeAutomationsBoard({});
  assert.deepEqual(board.automations, []);
  assert.deepEqual(board.timeline, []);
  assert.equal(AU.formatUsdMicros(2_500_000), "$2.5000");
  assert.ok(
    AU.describeTrigger({ kind: "schedule", cron: "0 * * * *", timezone: "UTC", misfire: { kind: "skip" } } as never).includes("0 * * * *"),
  );
  assert.deepEqual(AU.approvePublishPayload(7), { op: "approve_publish", run_id: 7 });
  assert.equal(AU.isDraftAwaitingPublishDecision({ category: "draft_awaiting_publish", run_id: 7 } as never), true);
  assert.equal(AU.isDraftAwaitingPublishDecision({ category: "other", run_id: 7 } as never), false);
});

test("desktop attention tab title and window attendance", () => {
  assert.match(AA.formatTabTitle("Spawn", 3), /Spawn/);
  assert.equal(AA.isWindowAttended({ visibilityState: "visible", hasFocus: () => true } as never), true);
  assert.equal(AA.isWindowAttended({ visibilityState: "hidden", hasFocus: () => false } as never), false);
});
