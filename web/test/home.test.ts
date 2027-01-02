// Home, core-lines, triage, and attention contracts.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  MISSION_BADGE,
  bucketWords,
  clusterSlotTotals,
  clusterWords,
  diagnosticHref,
  formatNodeSlots,
  gib,
  groupOpsAlerts,
  homeAgentName,
  normalizeHome,
  reasonTone,
  reasonWords,
  subjectWords,
  summarizeActiveAgents,
  supervisorBadge,
  supervisorLine,
} from "../src/homeModel.ts";
import { handlerDisplay } from "../src/taskRecovery.ts";
import {
  CRITIC_BRIEF_PATH,
  ageText,
  agentMatches,
  alertActionHint,
  alertTitle,
  conflictText,
  currentToolText,
  escalationTitle,
  humanizeEscalationLine,
  isCriticNeededAlert,
  localizeEscalationLabel,
  oneLine,
  shortAgentId,
  taskLabelText,
} from "../src/home.ts";
import { coreLinesView, spanWords, trendView, unitWords } from "../src/coreLines.ts";
import { navLabel, trKey } from "../src/i18n.ts";
import { lastParagraph, needsHuman, normalizeAttention } from "../src/attention.ts";
import { normalizeGraftMonitor } from "../src/graftMonitor.ts";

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
  assert.equal(taskLabelText("accepted", "zh"), "已验收");
  for (const key of ["constructor", "toString", "__proto__", "hasOwnProperty"]) {
    assert.equal(taskLabelText(key, "en"), key);
    assert.equal(taskLabelText(key, "zh"), key);
    assert.equal(localizeEscalationLabel(key, "zh"), key); assert.equal(escalationTitle(key, "zh"), key); assert.equal(navLabel(key, "en"), key);
    assert.equal(alertTitle({ kind: key, subject: "s" }, null, "en"), `${key.replaceAll("_", " ")} · s`); assert.equal(trKey("en", { a: ["甲", "A"] } as Record<string, readonly [string, string]>, key), key);
  }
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
    "#/graft": ["graft_watchdog_stale", "graft_host_alert"],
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
  assert.match(alertTitle({ key: "graft_watchdog_stale:n252", kind: "graft_watchdog_stale", subject: "n252" }, null, "zh"), /巡检上报中断/);
  assert.match(alertTitle({ key: "graft_host_alert:desktop", kind: "graft_host_alert", subject: "desktop" }, null, "zh"), /节点巡检告警/);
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

test("graftMonitor normalizes Wave 1 staged peers, ground-truth obs, and pr-verify fields", () => {
  const gm = normalizeGraftMonitor({
    generated_at_ms: 1798100000000,
    window: "24h",
    summary: { status: "healthy", hosts_total: 1, hosts_healthy: 1 },
    live_primary: {
      configured: true, healthy: true, commit: "abc123", version: "0.1.0", uptime_secs: 60,
      totals: { lands_ok: 4, train_executes: 3, changes_queued: 5, quarantine_rejected: 1 },
      staged_peers: [{ repo: "thinkseek/spawn", branch: "main", staged_oid: "deadbeef1234", staged_at: "2026-12-24T01:00:00Z", staged_age_secs: 45 }],
      repos: [{ repo: "thinkseek/spawn", mode: "primary", open_changes: 1, peer_state: "pending_push", relation: "local_ahead", failures: 0, last_synced_oid: "11112222", staged_oid: "deadbeef1234", staged_at: "2026-12-24T01:00:00Z", last_error: "" }],
    },
    hosts: [{
      host: "n252", stale: false, age_ms: 1000,
      latest: { ts: "2026-12-24T01:00:00Z", at_ms: 1798100000000, commit: "abc", active: true, health_ok: true, rss_mib: 32, metrics_ms: 1.2, dp_repos_mib: 512.5, obs_checked: 9, obs_drift_count: 0, pr_verify_ok: true, pr_verify_age_s: 30, pr_verify_outbox: 0 },
      stats: { samples: 1 }, series: [], recent_events: [],
    }],
    guardians: [], alerts: [],
  });
  assert.equal(gm.live_primary.staged_peers[0]?.staged_oid, "deadbeef1234");
  assert.equal(gm.live_primary.repos[0]?.staged_oid, "deadbeef1234");
  assert.equal(gm.live_primary.totals.train_executes, 3);
  assert.equal(gm.live_primary.totals.changes_queued, 5);
  assert.equal(gm.hosts[0]?.latest.obs_checked, 9);
  assert.equal(gm.hosts[0]?.latest.obs_drift_count, 0);
  assert.equal(gm.hosts[0]?.latest.pr_verify_ok, true);
  assert.equal(gm.hosts[0]?.latest.dp_repos_mib, 512.5);
});

test("shared home-recovery-blocked fixture aligns blocked, handler ADTs, and upgrade across clients", () => {
  const raw = JSON.parse(readFileSync(new URL("./fixtures/home-recovery-blocked.json", import.meta.url), "utf8"));
  const home = normalizeHome(raw);
  assert.equal(home.supervisor.state.kind, "needs_human");
  assert.equal(home.supervisor.state.reason_code, "blocked");
  assert.equal(supervisorLine(home.supervisor.state, "zh", home.generated_at_ms), "API 429 on primary pool");
  assert.equal(home.agents.queued, 1);
  assert.equal(home.always_on.residents.length, 1);
  assert.equal(home.missions.items[0]?.in_flight[0]?.handler?.kind, "worker");
  assert.equal(home.missions.items[0]?.in_flight[1]?.handler?.kind, "supervisor");
  const retry = home.action_required.items[1];
  assert.equal(retry.subject.kind, "task_recovery");
  assert.equal(handlerDisplay(retry.subject.handler, "zh", home.generated_at_ms).label.startsWith("自动续办 (1/3)"), true);
  const reauth = home.action_required.items[2];
  assert.equal(reauth.subject.kind, "task_recovery");
  assert.equal(handlerDisplay(reauth.subject.handler, "zh", home.generated_at_ms).label, "需重新认证 · pool-a");
  const blocked = home.action_required.items[3];
  assert.equal(subjectWords(blocked, "zh", home.generated_at_ms).detail, "API 429 on primary pool");
  assert.equal(home.upgrade?.last?.kind, "trial_prepared");
});

test("diagnosticHref and reasonWords map every route and locale cleanly", () => {
  assert.equal(diagnosticHref("cost_budget"), "#/cost");
  assert.equal(diagnosticHref("unverified_landings"), "#/features");
  assert.equal(diagnosticHref("gate_degradation"), "#/hardware");
  assert.equal(diagnosticHref("gate_toolchain_unhealthy"), "#/hardware");
  assert.equal(diagnosticHref("load_high"), "#/hardware");
  assert.equal(diagnosticHref("unrecognized_alert"), "#/fleet");
  for (const proto of ["constructor", "toString", "__proto__"]) {
    assert.equal(diagnosticHref(proto), "#/fleet");
  }

  assert.equal(reasonWords({ kind: "node_offline", nodes: ["n1", "n2"] }, "zh").text, "节点离线：n1、n2");
  assert.equal(reasonWords({ kind: "node_offline", nodes: ["n1", "n2"] }, "en").text, "Node offline: n1, n2");
  assert.equal(reasonWords({ kind: "freshness_stale", sources: ["nodes", "missions"] }, "zh").text, "部分数据未读到：节点、任务");
  assert.equal(reasonWords({ kind: "freshness_stale", sources: ["nodes", "missions"] }, "en").text, "Not read now: nodes, missions");
  assert.match(reasonWords({ kind: "low_disk", label: "/data01", free_bytes: 2 * 1024 ** 3, warn_bytes: 10 * 1024 ** 3 }, "en").text, /2\.0 GiB free/);
});

test("node slot formatting, critic_needed alert copy, and active-agent breakdown", () => {
  assert.equal(formatNodeSlots(null), null);
  assert.equal(formatNodeSlots({ agent_used: 0, agent_total: 0, gate_used: 0, gate_total: 0 }), null);
  assert.equal(formatNodeSlots({ agent_used: 6, agent_total: 80, gate_used: 4, gate_total: 24 }), "Agent 6/80 · Gate 4/24");
  assert.equal(formatNodeSlots({ agent_used: 2, agent_total: 4, gate_used: 0, gate_total: 0 }), "Agent 2/4");
  assert.deepEqual(
    clusterSlotTotals([
      { state: "live", slots: { agent_used: 6, agent_total: 80, gate_used: 4, gate_total: 24 } },
      { state: "live", slots: { agent_used: 4, agent_total: 48, gate_used: 2, gate_total: 12 } },
      { state: "lost", slots: { agent_used: 2, agent_total: 4, gate_used: 1, gate_total: 2 } },
    ]),
    { agent_used: 10, agent_total: 128, gate_used: 6, gate_total: 36 },
  );

  const criticAlert = { key: "frontier_planner:7:critic_needed", kind: "frontier_planner_stuck", subject: "mission #7" };
  const stuckAlert = { key: "frontier_planner:7:deadbeef", kind: "frontier_planner_stuck", subject: "mission #7" };
  assert.equal(isCriticNeededAlert(criticAlert), true);
  assert.equal(isCriticNeededAlert(stuckAlert), false);
  assert.equal(alertTitle(criticAlert, null, "zh"), "连续自治熔断 · 等待外部产品验收简报 · mission #7");
  assert.equal(alertTitle(criticAlert, null, "en"), "Anti-churn pause · awaiting external critic brief · mission #7");
  assert.equal(alertTitle(stuckAlert, null, "zh"), "任务线前沿规划器受阻 · mission #7");
  assert.ok(alertActionHint(criticAlert, "zh")?.includes(CRITIC_BRIEF_PATH));
  assert.ok(alertActionHint(criticAlert, "en")?.includes(CRITIC_BRIEF_PATH));
  assert.equal(alertActionHint(stuckAlert, "en"), null);
  const grouped = groupOpsAlerts([{ kind: "ops_alert", alerts: [criticAlert, stuckAlert] }]);
  assert.equal(grouped.length, 2);
  assert.match(alertTitle(grouped[0]!, null, "en"), /Anti-churn pause/);
  const sw = subjectWords(
    {
      tone: "know",
      agent_id: null,
      session_id: null,
      subject: { kind: "alert", alert_key: criticAlert.key, alert_kind: criticAlert.kind, subject: criticAlert.subject, text: "paused" },
    },
    "en",
    0,
  );
  assert.match(sw.title, /Anti-churn pause/);
  assert.ok(sw.detail?.includes(CRITIC_BRIEF_PATH));

  const breakdown = summarizeActiveAgents([
    { remote: { job_id: "1", node: "n252", engine: "claude", model: null, task_id: null, mission_id: null, resident_name: null, since_ms: null, state: "leased" } },
    { remote: { job_id: "2", node: "n252", engine: "agy", model: null, task_id: null, mission_id: null, resident_name: null, since_ms: null, state: "leased" } },
    { remote: { job_id: "3", node: "n199", engine: "claude", model: null, task_id: null, mission_id: null, resident_name: null, since_ms: null, state: "leased" } },
    { remote: null },
  ]);
  assert.deepEqual(breakdown.nodes, [{ label: "n252", count: 2 }, { label: "n199", count: 1 }]);
  assert.deepEqual(breakdown.engines, [{ label: "claude", count: 2 }, { label: "agy", count: 1 }]);
});
