// Home, core-lines, triage, and attention contracts.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  MISSION_BADGE,
  bucketWords,
  clusterWords,
  gib,
  homeAgentName,
  normalizeHome,
  reasonTone,
  supervisorBadge,
} from "../src/homeModel.ts";
import {
  ageText,
  agentMatches,
  conflictText,
  currentToolText,
  escalationTitle,
  humanizeEscalationLine,
  localizeEscalationLabel,
  oneLine,
  shortAgentId,
} from "../src/home.ts";
import { coreLinesView, spanWords, trendView, unitWords } from "../src/coreLines.ts";
import {
  ALERT_JUDGE_VERDICTS,
  TRIAGE_CLI_VERDICT,
  initialTriageState,
  isTriageJudgeable,
  judgeCommand,
  shellQuoteArg,
  triageReducer,
} from "../src/triage.ts";
import { lastParagraph, needsHuman, normalizeAttention } from "../src/attention.ts";

const answer = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));

test("locked home answer normalizes through the strict reader", () => {
  const home = normalizeHome(answer);
  assert.ok(home.system_status);
  assert.ok(home.cluster);
  assert.ok(Array.isArray(home.agents.items));
  assert.throws(
    () => normalizeHome({ ...answer, upgrade: { server_build_sha: null, nodes: [], last: { kind: "nope" } } }),
    /upgrade\.last\.kind|kind/,
  );
});

test("home age/conflict/id/line formatters", () => {
  assert.equal(ageText(60_000, "en"), "1 min");
  assert.equal(ageText(3_600_000, "en"), "1 h");
  assert.ok(ageText(0, "zh").includes("分钟"));
  assert.match(conflictText(3, 0, "en") ?? "", /3/);
  assert.equal(conflictText(1, 0, "en"), null);
  assert.equal(shortAgentId("agent_worker_slice12_156"), "worker slice12 156");
  assert.equal(agentMatches("abc", ["ABC"]), true);
  assert.equal(agentMatches("abc", ["xyz"]), false);
  assert.equal(oneLine("plain note", "en"), "plain note");
  assert.equal(escalationTitle("human message", "zh"), "消息投递通知");
  assert.equal(escalationTitle("nudge did not help", "zh"), "投递重试记录");
  assert.equal(escalationTitle("delivery failed", "zh"), "投递重试记录");
  assert.equal(escalationTitle("resume failed", "zh"), "投递重试记录");
  assert.equal(escalationTitle("attention", "zh"), "需要你关注");
  assert.equal(
    humanizeEscalationLine(
      "a human's message could not be delivered (waiting input expired before pane became ready (attempt 16, state Drafted)): hi",
      "zh",
    ),
    "上次发送给该代理的消息因终端未就绪未能送达：hi",
  );
  assert.equal(humanizeEscalationLine("a human told it: deploy now", "zh"), "已向该代理发送消息：deploy now");
  assert.equal(localizeEscalationLabel("resident ops · idle", "zh"), "常驻 ops · 空闲");
  assert.equal(localizeEscalationLabel("worker x · stuck", "zh"), "worker x · 停滞");
  assert.equal(currentToolText({ current_tool: null } as never), null);
  assert.match(currentToolText({ current_tool: "cargo test" } as never) ?? "", /cargo test/);
});

test("homeModel locale/tone/cluster formatters are total", () => {
  assert.equal(gib(1024 * 1024 * 1024), "1.0 GiB");
  assert.equal(reasonTone({ kind: "freshness_stale", sources: [] } as never), "attention");
  assert.ok(clusterWords({ kind: "single_host" } as never, "en").figure.length >= 0);
  for (const kind of ["active", "idle", "needs_human"] as const) {
    const b = supervisorBadge({ kind } as never, "en");
    assert.ok(b.label.length > 0);
  }
  assert.ok(bucketWords("running", "en").length > 0);
  assert.ok(bucketWords("running", "zh").length > 0);
  assert.ok(homeAgentName({ role: { kind: "supervisor" }, task: null, agent_id: "supervisor", session_id: "s1" }, "en").length > 0);
  assert.ok(Object.keys(MISSION_BADGE).length > 0);
});

test("coreLines word helpers and views", () => {
  assert.equal(spanWords(60_000), "1 min");
  assert.equal(spanWords(3_600_000), "1 h");
  assert.equal(unitWords("minutes", 2), "2");
  assert.deepEqual(coreLinesView(null).rows, []);
  assert.deepEqual(trendView(null), { points: [], change: null });
});

test("triage CLI grammar and reducer", () => {
  assert.equal(TRIAGE_CLI_VERDICT.right, "right");
  assert.deepEqual([...ALERT_JUDGE_VERDICTS], ["right", "false", "stale", "duplicate"]);
  assert.equal(shellQuoteArg("a b"), "'a b'");
  assert.equal(judgeCommand("alert:1", "right"), "spawn alert judge alert:1 right");
  const next = triageReducer(initialTriageState, { type: "select", key: "a" } as never);
  assert.ok(next !== null);
  assert.equal(isTriageJudgeable({ subject: { kind: "mission", id: 1 } } as never), false);
  assert.equal(isTriageJudgeable({ subject: { kind: "alert", id: "alert:1" }, state: "open" } as never), true);
});

test("attention normalization and needsHuman aggregation", () => {
  assert.equal(lastParagraph("a\n\nb"), "b");
  assert.equal(lastParagraph(""), null);
  const att = normalizeAttention({ pending: [] });
  assert.deepEqual(att.pending, []);
  const nh = needsHuman(att, []);
  assert.equal(nh.count, 0);
});
