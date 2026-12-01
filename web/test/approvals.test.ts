import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  actBody,
  actUrl,
  actVerdict,
  actionCount,
  kindText,
  mergeActions,
  normalizeApprovals,
  probeWritable,
  resumeVerdict,
  attentionText,
  textActBody,
} from "../src/approvals.ts";
import { REPLY_FOCUS_MS, requestReplyFocus, takeReplyFocus } from "../src/replyFocus.ts";

/** `/api/approvals` as the server answers it (serve/approvals.rs `items`). */
const ANSWER = {
  generated_at_ms: 1_000,
  items: [
    {
      id: "session_worker_a:3f2c00000000beef",
      kind: "choice",
      session_id: "session_worker_a",
      agent_id: "agent_worker_a",
      backend: "herdr",
      label: "Do you want to run this command?",
      summary: "rm -rf target",
      excerpt: "❯ 1. Yes\n  2. Yes, and don't ask again\n  3. No",
      options: [
        { id: "1", label: "Yes", keys: ["digit1"], text: null, danger: false, action: "allow" },
        { id: "2", label: "Yes, and don't ask again", keys: ["digit2"], text: null, danger: false, action: "allow_always" },
        { id: "3", label: "No", keys: ["digit3"], text: null, danger: false, action: "deny" },
        { id: "4", label: "Something else", keys: ["digit4"], text: null, danger: true, action: "keys" },
        { id: "bad", label: "?", keys: [], action: "explode" },
      ],
      judgement: { state: "BLOCKED", needs_human: 0.9, attention: true, reason: "asks" },
      detected_at_ms: 990,
    },
    {
      id: "session_worker_b:00000000000000aa",
      kind: "attention",
      session_id: "session_worker_b",
      agent_id: "agent_worker_b",
      backend: "herdr",
      label: "waits for the owner",
      summary: "waits for the owner",
      excerpt: "",
      options: [],
      judgement: null,
      detected_at_ms: 980,
    },
    {
      id: "mission:7:4412",
      kind: "mission_halted",
      session_id: null,
      agent_id: null,
      backend: null,
      label: "mission 7 is halted",
      summary: "gate failed twice",
      excerpt: "gate failed twice",
      options: [{ id: "resume", label: "Resume the mission", keys: [], text: null, danger: false, action: "resume" }],
      resume: { endpoint: "/api/missions/7/resume", halt: 4412 },
      judgement: null,
      detected_at_ms: 970,
    },
    { id: "x", kind: "mystery" },
    { kind: "choice" },
  ],
  warnings: ["approvals: a pane: gone", 3],
};

test("the queue reads each known item, its options and its resume", () => {
  const read = normalizeApprovals(ANSWER);
  assert.equal(read.items.length, 3);
  const [choice, attention, mission] = read.items;
  assert.equal(choice.id, "session_worker_a:3f2c00000000beef");
  assert.equal(choice.backend, "herdr");
  assert.deepEqual(
    choice.options.map((option) => [option.id, option.action, option.keys]),
    [
      ["1", "allow", ["digit1"]],
      ["2", "allow_always", ["digit2"]],
      ["3", "deny", ["digit3"]],
      ["4", "keys", ["digit4"]],
    ],
  );
  assert.deepEqual(choice.judgement, { state: "BLOCKED", needs_human: 0.9, reason: "asks" });
  assert.equal(attention.backend, "herdr");
  assert.equal(attention.options.length, 0);
  assert.equal(attention.resume, null);
  assert.equal(mission.backend, null);
  assert.deepEqual(mission.resume, { mission: 7, halt: 4412 });
  assert.deepEqual(read.warnings, ["approvals: a pane: gone"]);
  assert.equal(kindText("yes_no"), "yes / no");
  assert.equal(kindText("mission_halted", "zh"), "任务已阻断");
});

test("active approval items carry the herdr backend while legacy backend strings remain defensively readable", () => {
  const read = normalizeApprovals({
    generated_at_ms: 2_000,
    items: [
      {
        id: "session_live:1",
        kind: "confirm",
        session_id: "session_live",
        agent_id: "agent_live",
        backend: "herdr",
        label: "Continue?",
      },
      {
        id: "session_legacy:2",
        kind: "attention",
        session_id: "session_legacy",
        agent_id: "agent_legacy",
        backend: "tmux",
        label: "historical approval record",
      },
      {
        id: "session_missing:3",
        kind: "attention",
        session_id: "session_missing",
        agent_id: "agent_missing",
        label: "missing backend",
      },
      {
        id: "session_non_string:4",
        kind: "attention",
        session_id: "session_non_string",
        agent_id: "agent_non_string",
        backend: 42,
        label: "malformed backend",
      },
    ],
  });
  assert.deepEqual(
    read.items.map((item) => [item.id, item.backend]),
    [
      ["session_live:1", "herdr"],
      ["session_legacy:2", "tmux"],
      ["session_missing:3", null],
      ["session_non_string:4", null],
    ],
  );
});

test("an answer that is not a queue is a failed read", () => {
  for (const raw of [null, [], { items: "no" }, "<html>"]) {
    assert.throws(() => normalizeApprovals(raw), /not a list of approvals/);
  }
});

test("every option's act names its approval and its option (choice_id), a keys answer its keys", () => {
  const [choice, attention, mission] = normalizeApprovals(ANSWER).items;
  for (const option of choice.options.filter((entry) => entry.action !== "keys")) {
    assert.deepEqual(actBody(choice, option, "k1"), {
      action: option.action,
      approval_id: choice.id,
      choice_id: option.id,
      key: "k1",
    });
  }
  assert.deepEqual(actBody(choice, choice.options[3], "k2"), {
    action: "keys",
    approval_id: choice.id,
    choice_id: "4",
    key: "k2",
    keys: ["digit4"],
  });
  assert.equal(actBody(choice, { ...choice.options[3], keys: [] }, "k4"), null);
  assert.equal(actBody(mission, mission.options[0], "k5"), null, "a resume is no act");
  assert.equal(actBody({ ...attention, session_id: null }, choice.options[0], "k6"), null);
  assert.equal(actUrl("session a/b"), "/api/approvals/session%20a%2Fb/act");
});

/** Review B2: three answers that are all "Yes" share one action; the
 * button for the third names the third, never the first. */
test("of three Yes answers, the third's act names the third", () => {
  const three = normalizeApprovals({
    items: [
      {
        id: "s:three",
        kind: "choice",
        session_id: "s",
        label: "Proceed?",
        options: ["1", "2", "3"].map((digit) => ({
          id: `choice${digit}`,
          label: "Yes",
          keys: [`digit${digit}`],
          text: null,
          danger: false,
          action: "allow",
        })),
      },
    ],
  }).items[0];
  assert.deepEqual(actBody(three, three.options[2], "k"), {
    action: "allow",
    approval_id: "s:three",
    choice_id: "choice3",
    key: "k",
  });
});

test("an act's answer: taken only as 202 with command ids, a changed prompt, refused, or worth a retry", () => {
  assert.deepEqual(actVerdict(202, { command_ids: [4, 5], session_id: "s" }), { ok: true, command_ids: [4, 5] });
  assert.deepEqual(actVerdict(null, null), {
    ok: false,
    error: "Cannot reach the server.",
    retry: true,
    stale: false,
    refused: false,
  });
  // A bare 200, or a 202 naming no command, is not an answer taken.
  for (const [status, body] of [
    [200, { command_ids: [4] }],
    [200, null],
    [202, {}],
    [202, { command_ids: [] }],
    [202, { command_ids: ["4"] }],
  ] as const) {
    assert.equal(actVerdict(status, body).ok, false, `${status} ${JSON.stringify(body)}`);
  }
  const stale = actVerdict(409, { error: "the prompt on s is not approval x any more" });
  assert.ok(!stale.ok && stale.stale && !stale.retry);
  const refused = actVerdict(403, { error: "no" });
  assert.ok(!refused.ok && refused.refused);
  const failed = actVerdict(500, "oops");
  assert.ok(!failed.ok && failed.retry && failed.error === "HTTP 500");
});

test("a resume is taken only as 202 with its event", () => {
  assert.deepEqual(resumeVerdict(202, { event: { id: 9 }, mission: 7 }), { ok: true, command_ids: [] });
  assert.equal(resumeVerdict(200, { event: { id: 9 } }).ok, false);
  assert.equal(resumeVerdict(202, {}).ok, false);
  const stale = resumeVerdict(409, { error: "not halted" });
  assert.ok(!stale.ok && stale.stale);
  assert.ok(!resumeVerdict(null, null).ok);
});

test("the probe says whether this page may answer", () => {
  assert.deepEqual(probeWritable(200, { writable: true }), { writable: true, reason: null });
  assert.deepEqual(probeWritable(403, { error: "a write needs the token" }), {
    writable: false,
    reason: "a write needs the token",
  });
  assert.deepEqual(probeWritable(null, null), { writable: false, reason: "Cannot reach the server." });
  assert.equal(probeWritable(200, { writable: false }).writable, false);
});

test("Action Required says each thing once: a halted mission and a waiting session are the need's, a prompt is the queue's", () => {
  const read = normalizeApprovals(ANSWER);
  const needs = [
    // The halted mission 7, with its reason and Resume.
    { key: "halted:7", session: null, resume: { mission: 7, halt: 4412 } },
    // The judge's "waits for a person" session b.
    { key: "question:b", session: "session_worker_b", resume: null },
    // An alert about session a, which shows a prompt to answer.
    { key: "alert:a", session: "session_worker_a", resume: null },
    // A need about nothing the queue holds.
    { key: "disk", session: null, resume: null },
  ];
  const merged = mergeActions(needs, read.items);
  assert.deepEqual(merged.approvals.map((item) => item.id), ["session_worker_a:3f2c00000000beef"]);
  assert.deepEqual(merged.needs.map((need) => need.key), ["halted:7", "question:b", "disk"]);
  // The badge and the card count the same: every kept approval, and needs to act on.
  const toned = needs.map((need) => ({ ...need, tone: need.key === "disk" ? "know" : "act" }));
  assert.equal(actionCount(mergeActions(toned, read.items)), 1 + 2);
  // With no needs, the queue is shown whole.
  assert.equal(mergeActions([], read.items).approvals.length, read.items.length);
});

test("an attention item carries what its agent waits on and reads in words, never as a reason code", () => {
  const raw = (extra: Record<string, unknown>) => ({
    items: [{ id: "session_supervisor:1", kind: "attention", session_id: "session_supervisor", agent_id: "agent_supervisor",
      backend: "herdr", label: "WAITING_FOR_USER_INPUT", summary: "WAITING_FOR_USER_INPUT", excerpt: "", options: [],
      judgement: { state: "WAITING", needs_human: 0.74, reason: "WAITING_FOR_USER_INPUT" }, detected_at_ms: 1, ...extra }],
  });
  const old = normalizeApprovals(raw({})).items[0];
  assert.equal(old.ask, null);
  assert.equal(attentionText(old, "zh"), "等待你回复");
  assert.equal(attentionText(old, "en"), "Waiting for your reply");
  assert.equal(attentionText({ ...old, label: "SOME_NEW_CODE" }, "en"), "It waits for you");
  assert.equal(attentionText({ ...old, label: "asks which branch to use" }, "en"), "asks which branch to use");

  const asked = normalizeApprovals(raw({ label: "Which branch?", ask: { what: "question", text: "Which branch?" } })).items[0];
  assert.deepEqual(asked.ask, { what: "question", text: "Which branch?" });
  assert.equal(attentionText(asked, "en"), "Which branch?");
  const permission = normalizeApprovals(raw({ ask: { what: "permission" } })).items[0];
  assert.equal(attentionText(permission, "zh"), "它的屏幕上开着一个权限确认");
  // Only an attention item has an ask.
  assert.equal(normalizeApprovals(raw({ kind: "choice", ask: { what: "permission" } })).items[0].ask, null);
});

test("textActBody types a reply to a session under one key, and nothing empty", () => {
  assert.deepEqual(textActBody("session_supervisor", "use main", "k1"), { action: "text", text: "use main", key: "k1" });
  assert.equal(textActBody("session_supervisor", "   ", "k1"), null);
  assert.equal(textActBody(null, "hi", "k1"), null);
});

test("Home replies to an attention item in place, and its Open agent puts the reply box in focus", () => {
  const card = readFileSync(new URL("../src/components/home/ActionRequired.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(card, /请打开 Agent 回复|open the agent to reply/, "no dead end");
  assert.match(card, /<QuickReply\s+to=\{item\.agent_id \?\? item\.session_id\}/);
  assert.match(card, /<QuickReply\s+to=\{item\.title\}/, "a need that asks the owner to act on a session is answered in place too");
  assert.match(card, /textActBody\(session, text, key\)/);
  assert.match(card, /reply=\{item\.kind === "attention"\}/);
  assert.match(card, /if \(reply\) requestReplyFocus\(session\);/);
  assert.match(card, /attentionText\(item, locale\)/);

  const detail = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  const reply = detail.indexOf('data-agent-reply="true"');
  assert.ok(reply > detail.indexOf("<AgentSummary"), "the reply bar follows the summary");
  assert.ok(reply < detail.indexOf("<RecentTools"), "and comes before the tools and the screen");
  assert.ok(reply < detail.indexOf("<AgentScreen"));
  assert.equal((detail.match(/<InputBox/g) ?? []).length, 1, "one input box");
  assert.match(detail, /useState\(\(\) => takeReplyFocus\(sessionId\)\)/);
  assert.match(detail, /autoFocus=\{focusReply\}/);
});

test("replyFocus: a request is taken once, by its own session, within its time", () => {
  requestReplyFocus("session_a", 1_000);
  assert.equal(takeReplyFocus("session_b", 1_001), false, "another session's drawer does not take it");
  assert.equal(takeReplyFocus("session_a", 1_002), true);
  assert.equal(takeReplyFocus("session_a", 1_003), false, "taken once");
  requestReplyFocus("session_a", 0);
  assert.equal(takeReplyFocus("session_a", REPLY_FOCUS_MS + 1), false, "a stale request is dropped");
});
