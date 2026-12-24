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
  reasonWords,
  supervisorBadge,
} from "../src/homeModel.ts";
import {
  ageText,
  agentMatches,
  alertTitle,
  conflictText,
  currentToolText,
  escalationTitle,
  humanizeEscalationLine,
  localizeEscalationLabel,
  oneLine,
  shortAgentId,
} from "../src/home.ts";
import { coreLinesView, spanWords, trendView, unitWords } from "../src/coreLines.ts";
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

test("health reasons decode and route each alert to its diagnostic page", () => {
  const groups = {
    "#/settings/subscriptions": ["credential_health", "model_auth"],
    "#/missions": ["source_main_red", "validator_defect", "feature_map_sync_stuck", "frontier_planner_stuck"],
    "#/hardware": ["disk_low", "memory_low", "tmpfs_high", "node_lost", "archive_failed", "backup_stale", "backup_budget", "drill_failed", "graft_unhealthy", "database_size"],
    "#/fleet": ["server_error", "deploy_failed", "unknown"],
  };
  for (const [href, kinds] of Object.entries(groups)) for (const kind of kinds) {
    const reasons = ["ops_alert", "outage_alert"].map((tag) => ({ kind: tag, alerts: [{ key: kind, kind, subject: "test" }] }));
    const home = normalizeHome({ ...answer, system_status: { ...answer.system_status, reasons } });
    assert.deepEqual(home.system_status.reasons.map(reasonTone), ["attention", "degraded"]);
    for (const reason of home.system_status.reasons) assert.equal(reasonWords(reason, "zh").href, href);
  }
});

test("graft_unhealthy alert has localized titles", () => {
  const alert = { key: "graft_unhealthy:graftd:1", kind: "graft_unhealthy", subject: "graftd" };
  assert.match(alertTitle(alert, null, "en"), /Graft sync is unhealthy/);
  assert.match(alertTitle(alert, null, "zh"), /Graft 同步异常/);
});

test("recovering system status decodes ops_handling without marking healthy or attention", () => {
  const recovering = normalizeHome({
    ...answer,
    system_status: {
      ...answer.system_status,
      tone: "recovering",
      reasons: [],
      ops_handling: [
        {
          key: "server_error:serve:abc",
          kind: "server_error",
          subject: "spawn-serve",
          text: "500 on /api/home",
          handler: "supervisor",
          fired_at_ms: 1_700_000_000_000,
        },
        {
          key: "graft_unhealthy:graftd:1",
          kind: "graft_unhealthy",
          subject: "graftd",
          text: "peer lag",
          handler: "ops_resident",
          fired_at_ms: 1_700_000_010_000,
        },
      ],
    },
  });
  assert.equal(recovering.system_status.tone, "recovering");
  assert.equal(recovering.system_status.reasons.length, 0);
  assert.equal(recovering.system_status.ops_handling.length, 2);
  assert.equal(recovering.system_status.ops_handling[0]?.handler, "supervisor");
  assert.equal(recovering.system_status.ops_handling[1]?.handler, "ops_resident");
});

test("attention normalization and needsHuman aggregation", () => {
  assert.equal(lastParagraph("a\n\nb"), "b");
  assert.equal(lastParagraph(""), null);
  const att = normalizeAttention({ pending: [] });
  assert.deepEqual(att.pending, []);
  const nh = needsHuman(att, []);
  assert.equal(nh.count, 0);
});
