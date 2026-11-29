import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  DIAGNOSTIC_VIEWS,
  NAV_ENTRIES,
  PRIMARY_VIEWS,
  RETIRED_ROUTES,
  SECONDARY_VIEWS,
  hashFor,
  isDiagnosticView,
  retiredRoute,
  routeFromHash,
  shouldExpandDiagnostics,
} from "../src/navigation.ts";
import {
  actionableHomeNeeds,
  alertTitle,
  buildSystemStatusModel,
  countOutageAlerts,
  missionProgressSummary,
  needsSummary,
  needsYou,
  type NeedItem,
} from "../src/home.ts";
import type { Alert } from "../src/api.ts";
import type { FleetAgent } from "../src/fleet.ts";
import { normalizeMissions } from "../src/missions.ts";
import { agentGroupLabel } from "../src/ordering.ts";

test("side-tab taxonomy: four core views, Cost and Hardware, two diagnostics", () => {
  assert.deepEqual(PRIMARY_VIEWS, ["fleet", "missions", "agents", "features"]);
  assert.deepEqual(SECONDARY_VIEWS, ["cost", "hardware"]);
  assert.deepEqual(DIAGNOSTIC_VIEWS, ["scorecard", "grading"]);

  const combined = [...PRIMARY_VIEWS, ...SECONDARY_VIEWS, ...DIAGNOSTIC_VIEWS];
  assert.equal(new Set(combined).size, combined.length, "no duplicate view ids across tiers");
  assert.deepEqual(NAV_ENTRIES.map((entry) => entry.id), combined);
  // Sessions has its own entry; Show is never listed.
  for (const unlisted of ["sessions", "show"] as const) {
    assert.equal(combined.includes(unlisted), false, unlisted);
  }

  assert.equal(isDiagnosticView("fleet"), false);
  assert.equal(isDiagnosticView("cost"), false);
  assert.equal(isDiagnosticView("scorecard"), true);
  assert.equal(isDiagnosticView("grading"), true);

  assert.equal(shouldExpandDiagnostics("closed", "fleet"), false);
  assert.equal(shouldExpandDiagnostics("closed", "missions"), false);
  assert.equal(shouldExpandDiagnostics("closed", "grading"), true);
  assert.equal(shouldExpandDiagnostics("closed", "scorecard"), true);
  assert.equal(shouldExpandDiagnostics("open", "fleet"), true);
  // Explicit user toggle overrides diagnostic-route auto-expand
  assert.equal(shouldExpandDiagnostics("closed", "grading", "closed"), false);
  assert.equal(shouldExpandDiagnostics("open", "grading", "closed"), false);
  assert.equal(shouldExpandDiagnostics("closed", "fleet", "open"), true);
});

test("retired routes land on their successors; live routes round-trip through the hash", () => {
  assert.deepEqual(routeFromHash("#/rsi"), { view: "missions", detail: null });
  assert.deepEqual(routeFromHash("#/coverage"), { view: "features", detail: "coverage" });
  assert.deepEqual(routeFromHash("#/coverage?mission=4"), { view: "features", detail: "coverage" });
  assert.deepEqual(routeFromHash("#/alerts"), { view: "fleet", detail: null });
  assert.deepEqual(routeFromHash("#/storage"), { view: "hardware", detail: null });
  assert.equal(retiredRoute("#/rsix"), null, "only the exact retired path");
  assert.deepEqual(RETIRED_ROUTES.map((entry) => entry.hash), ["#/rsi", "#/coverage", "#/alerts", "#/storage"]);
  // The redirect is written back as the successor's own hash.
  assert.equal(hashFor(routeFromHash("#/coverage")), "#/features/coverage");
  assert.equal(hashFor(routeFromHash("#/rsi")), "#/missions");
  assert.equal(hashFor(routeFromHash("#/storage")), "#/hardware");
  assert.equal(hashFor(routeFromHash("#/alerts")), "#/fleet");

  for (const hash of [
    "#/fleet",
    "#/missions",
    "#/agents",
    "#/features",
    "#/features/coverage",
    "#/cost",
    "#/hardware",
    "#/scorecard",
    "#/grading",
    "#/sessions",
  ]) {
    assert.equal(hashFor(routeFromHash(hash)), hash, hash);
  }
  const agent = routeFromHash("#/fleet/session%2Fa");
  assert.deepEqual(agent, { view: "fleet", detail: "session/a" });
  assert.equal(hashFor(agent), "#/fleet/session%2Fa");
  assert.deepEqual(routeFromHash("#/agents/host%3Aw1"), { view: "agents", detail: "host:w1" });
  // A session link (Grading's episode rows) keeps its session through the hash.
  const session = routeFromHash("#/sessions/sess%2F42");
  assert.deepEqual(session, { view: "sessions", detail: "sess/42" });
  assert.equal(hashFor(session), "#/sessions/sess%2F42");
  // Show keeps its own options and stays reachable unlisted.
  assert.deepEqual(routeFromHash("#/show?present"), { view: "show", detail: null });
  assert.equal(hashFor({ view: "show", detail: null }, "#/show?present"), "#/show?present");
  assert.deepEqual(routeFromHash("#/nowhere"), { view: "fleet", detail: null });
  assert.deepEqual(routeFromHash(""), { view: "fleet", detail: null });
});

test("#/sessions deep links: every detail is URI-encoded on the way out and decoded on the way in", () => {
  assert.deepEqual(routeFromHash("#/sessions"), { view: "sessions", detail: null });
  assert.equal(hashFor({ view: "sessions", detail: null }), "#/sessions");
  for (const id of ["sess_42", "sess/42", "host:w1 #3", "会话-甲", "a?b=c&d", "100%"]) {
    const hash = hashFor({ view: "sessions", detail: id });
    assert.equal(hash, `#/sessions/${encodeURIComponent(id)}`, id);
    assert.deepEqual(routeFromHash(hash), { view: "sessions", detail: id }, id);
  }
  // The same holds for every view with a sub-path.
  assert.deepEqual(routeFromHash(hashFor({ view: "fleet", detail: "s 1/2" })), { view: "fleet", detail: "s 1/2" });
  assert.deepEqual(routeFromHash(hashFor({ view: "agents", detail: "node:w#1" })), { view: "agents", detail: "node:w#1" });
  assert.equal(hashFor({ view: "features", detail: "coverage" }), "#/features/coverage");
  // A sub-path that does not decode is dropped, never thrown.
  assert.deepEqual(routeFromHash("#/sessions/%E0%A4%A"), { view: "sessions", detail: null });
  // The Feature Map names only its own tabs.
  assert.deepEqual(routeFromHash("#/features/nowhere"), { view: "features", detail: null });
  // Views without a sub-path drop one.
  assert.equal(hashFor({ view: "missions", detail: "x" }), "#/missions");
  // A query after the sub-path is not part of it.
  assert.deepEqual(routeFromHash("#/sessions/s1?x=1"), { view: "sessions", detail: "s1" });
});

test("the shell: no session tree, no host/online line, no RSI badge or Diagnostics count; one shared useNow", () => {
  const appSrc = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  const sidebarSrc = readFileSync(new URL("../src/components/Sidebar.tsx", import.meta.url), "utf8");
  const homeSrc = readFileSync(new URL("../src/components/home/Home.tsx", import.meta.url), "utf8");
  const uiSrc = readFileSync(new URL("../src/components/ui.tsx", import.meta.url), "utf8");
  const prefetchSrc = readFileSync(new URL("../src/routePrefetch.ts", import.meta.url), "utf8");

  assert.equal(appSrc.includes("<OpenAlerts"), false, "global OpenAlerts red bar must be removed");
  assert.equal(homeSrc.includes("MissionsTodayCard"), false, "unused MissionsTodayCard dead code must be removed");
  assert.ok(appSrc.includes("actionableHomeNeeds"), "App uses actionable-only Home badge counts");
  // One alerts read: the open alerts Home's "Needs you" folds in.
  assert.equal((appSrc.match(/usePoll\("alerts/g) ?? []).length, 1);
  assert.ok(appSrc.includes('usePoll("alerts:active", fetchActiveAlerts'));
  for (const gone of ["fetchAlerts,", "openAlerts", "actionableAlerts", "AlertsView", "StorageTreeView", "RsiView", "CoveragePage"]) {
    assert.equal(appSrc.includes(gone), false, `App drops ${gone}`);
  }
  // Show is reachable but never warmed or listed.
  assert.equal(/show: loadShowView/.test(appSrc), false);
  assert.equal(prefetchSrc.includes('"show"'), false);

  for (const gone of ["GroupedSessions", "SessionRow", "window.location.host", "rsiPhase", "phaseStyle", "openAlerts", "DIAGNOSTIC_VIEWS.length", "rsi/Phase"]) {
    assert.equal(sidebarSrc.includes(gone), false, `Sidebar drops ${gone}`);
  }
  assert.ok(sidebarSrc.includes('item("sessions")'), "Sessions keeps its own nav entry");
  assert.ok(sidebarSrc.includes("LocaleSwitch"), "Sidebar and MobileNav expose 1-click locale switcher");
  assert.equal(
    sidebarSrc.includes("overflow-x-auto"),
    false,
    "MobileNav must not use a horizontal scrolling tab bar",
  );
  assert.ok(
    sidebarSrc.includes('aria-modal="true"') &&
      sidebarSrc.includes("closeBtnRef") &&
      sidebarSrc.includes("triggerRef"),
    "MobileNav renders an accessible drawer with open/close focus management",
  );
  assert.ok(
    sidebarSrc.includes("compactBadge") &&
      sidebarSrc.includes("<ThemeSwitch compact") &&
      sidebarSrc.includes("iconOnly"),
    "Collapsed rail preserves Home badge, ThemeSwitch, and SignOut controls",
  );
  // The mobile header holds the drawer trigger, the title and Master only;
  // locale, theme and sign-out live at the drawer's foot.
  const mobile = sidebarSrc.slice(sidebarSrc.indexOf("export const MobileNav"), sidebarSrc.indexOf("export function LocaleSwitch"));
  const header = mobile.slice(mobile.indexOf("<header"), mobile.indexOf("</header>"));
  for (const control of ["<LocaleSwitch", "<ThemeSwitch", "<SignOutButton", "<Brand"]) {
    assert.equal(header.includes(control), false, `mobile header drops ${control}`);
  }
  const drawer = mobile.slice(mobile.indexOf("</header>"));
  for (const control of ["<LocaleSwitch", "<ThemeSwitch", "<SignOutButton"]) {
    assert.ok(drawer.includes(control), `mobile drawer holds ${control}`);
  }

  assert.match(uiSrc, /export function useNow\(intervalMs = 1_000\): number/);
  for (const file of ["components/fleet/FleetView.tsx", "components/scorecard/ScorecardView.tsx", "components/missions/MissionsView.tsx"]) {
    const src = readFileSync(new URL(`../src/${file}`, import.meta.url), "utf8");
    assert.match(src, /import \{[^}]*\buseNow\b[^}]*\} from "\.\.\/ui";/, `${file} takes useNow from ../ui`);
    assert.equal(src.includes("rsi/Phase"), false, `${file} has no rsi/Phase import`);
  }
});

test("actionableHomeNeeds retains critical/outage/owner alerts and real halted:<id> keys while silencing noisy alerts", () => {
  const now = 1_794_224_000_000;
  const mkAlert = (
    key: string,
    kind: string,
    subject: string,
    text: string,
    evidence: unknown = null,
    fired_at_ms = now - 60_000,
  ): Alert => ({
    key,
    kind,
    subject,
    severity: "high",
    state: "open",
    text,
    evidence,
    fired_at_ms,
    cleared_at_ms: null,
    cleared_evidence: null,
    scored_at_ms: null,
  });

  const agents: FleetAgent[] = [
    {
      session_id: "s1",
      agent_id: "w1",
      live: true,
      judged_at_ms: now - 10_000,
      judgement: { stuck: 0.9, reason: "looping" },
    } as unknown as FleetAgent,
    {
      session_id: "s_stale",
      agent_id: "w_stale",
      live: true,
      judged_at_ms: now - 5_000,
      judgement: { stuck: null, reason: "judge skipped" },
    } as unknown as FleetAgent,
  ];

  const rawItems = needsYou({
    attention: null,
    missions: normalizeMissions({
      missions: [
        {
          id: 4,
          text: "Mission Four",
          state: "active",
          halted: "scenario failed",
          halt: { event: 99, at_ms: now - 30_000, gone: null },
          tasks: [],
        },
      ],
      residents: [],
      holds: [],
    }),
    alerts: [
      mkAlert("deploy_failed:abc", "deploy_failed", "deploy", "deploy failed on v1"),
      mkAlert("integrator_down", "integrator_down", "integrator", "integrator unreachable"),
      mkAlert("owner_request_waiting:7", "owner_request_waiting", "landing #7", "waiting for verdict", {
        withdraw: "spawn mission push --withdraw 7",
      }),
      mkAlert("agent_stuck:s1", "agent_stuck", "s1", "worker stuck", {
        stuck: 0.9,
        command: "spawn task restart --id 12",
      }, now - 120_000),
      mkAlert("agent_stuck:s_stale", "agent_stuck", "s_stale", "stale stuck alert", {
        stuck: 0.7,
      }, now - 180_000),
      mkAlert("mission_idle:6:40", "mission_idle", "mission #6", "idle"),
      mkAlert("backup_stale:pg", "backup_stale", "pg", "backup stale"),
      mkAlert("admission_wait:w", "admission_wait", "pool", "waiting"),
      mkAlert("validator_defect:1", "validator_defect", "main", "defect"),
      mkAlert("message_not_taken:s1", "message_not_taken", "s1", "unread"),
      mkAlert("source_away:4", "source_away", "mission #4", "away"),
      mkAlert("guardrail_out_of_range:disk", "guardrail_out_of_range", "disk", "range"),
    ],
    agents,
    health: null,
    missingAlwaysOn: 0,
    now,
    locale: "zh",
  });

  const filtered = actionableHomeNeeds(rawItems);
  assert.deepEqual(
    filtered.map((item) => item.key),
    [
      "alert:agent_stuck:s1",
      "alert:deploy_failed:abc",
      "alert:integrator_down",
      "alert:owner_request_waiting:7",
      "halted:4",
    ],
  );
  assert.equal(countOutageAlerts(filtered), 2, "deploy_failed and integrator_down count as outages");
  assert.match(filtered[1].title, /部署失败/);
  assert.equal(agentGroupLabel("always_on", "zh"), "常驻");
  assert.equal(needsSummary(filtered, "zh"), "5 项待处理");
  assert.match(alertTitle({ kind: "integrator_down", subject: "integrator" }, null, "zh"), /集成器离线/);

  const progress = missionProgressSummary(normalizeMissions({ missions: [], residents: [], holds: [] }), now);
  const outageHero = buildSystemStatusModel({
    health: null,
    liveness: { total: 1, up: 1 },
    agents,
    nodes: [{ state: "live" }],
    missionProgress: progress,
    actionCount: filtered.filter((item) => item.tone === "act").length,
    criticalOutageCount: countOutageAlerts(filtered),
    freshnessLevel: "fresh",
  });
  assert.equal(outageHero.tone, "degraded", "critical outage alerts elevate hero to degraded");

  const approvalOnly: NeedItem[] = filtered.filter((item) => item.key === "alert:owner_request_waiting:7");
  const approvalHero = buildSystemStatusModel({
    health: null,
    liveness: { total: 1, up: 1 },
    agents,
    nodes: [{ state: "live" }],
    missionProgress: progress,
    actionCount: approvalOnly.length,
    criticalOutageCount: countOutageAlerts(approvalOnly),
    freshnessLevel: "fresh",
  });
  assert.equal(approvalHero.tone, "attention", "owner-approval alerts elevate hero to attention");
});

test("missionProgressSummary and buildSystemStatusModel compute accurate completion percentages and health tones", () => {
  const now = 1_794_224_000_000;
  const missions = normalizeMissions({
    missions: [
      {
        id: 12,
        text: "Spawn UX Redesign",
        state: "active",
        gate: "rsi/scenarios",
        tasks: [
          { id: 1, state: "landed", updated_at_ms: now - 30_000, stages: [{ stage: "landed", at_ms: now - 30_000 }] },
          { id: 2, state: "landed", updated_at_ms: now - 20_000, stages: [{ stage: "landed", at_ms: now - 20_000 }] },
          { id: 3, state: "delivered", task_title: "Redesign side tabs", updated_at_ms: now - 5_000, stages: [] },
          { id: 4, state: "cancelled", stages: [] },
        ],
      },
      {
        id: 8,
        text: "Old Completed",
        state: "closed",
        tasks: [{ id: 10, state: "landed", stages: [] }],
      },
    ],
    residents: [],
    holds: [],
  });

  const progress = missionProgressSummary(missions, now);
  assert.equal(progress.openMissions, 1);
  assert.equal(progress.closedMissions, 1);
  assert.equal(progress.completedTasks, 2);
  assert.equal(progress.totalTasks, 3);
  assert.equal(progress.overallPct, 67);
  assert.equal(progress.landedToday, 2);
  assert.equal(progress.rows[0].status, "active");
  assert.equal(progress.rows[0].completionPct, 67);

  const healthy = buildSystemStatusModel({
    health: null,
    liveness: { total: 2, up: 2 },
    agents: null,
    nodes: [{ state: "live" }, { state: "live" }],
    missionProgress: progress,
    actionCount: 0,
    freshnessLevel: "fresh",
  });
  assert.equal(healthy.tone, "healthy");
  assert.equal(healthy.nodesOnline, 2);
  assert.equal(healthy.nodesTotal, 2);

  const degraded = buildSystemStatusModel({
    health: null,
    liveness: { total: 2, up: 2 },
    agents: null,
    nodes: [{ state: "live" }, { state: "lost" }],
    missionProgress: progress,
    actionCount: 1,
    freshnessLevel: "fresh",
  });
  assert.equal(degraded.tone, "degraded");
});

test("Overview is one page of answers: no details drawer, one Action Required card, no inline Master, tiles open their pages", () => {
  const read = (path: string) => readFileSync(new URL(`../src/${path}`, import.meta.url), "utf8");
  const fleetView = read("components/fleet/FleetView.tsx");
  const homeView = read("components/home/HomeView.tsx");
  const home = read("components/home/Home.tsx");
  const action = read("components/home/ActionRequired.tsx");
  const drawer = read("components/MasterDrawer.tsx");
  const composer = read("components/fleet/MasterComposer.tsx");
  const sidebar = read("components/Sidebar.tsx");

  for (const gone of ["FleetDetailsSection", "MasterComposer", "actionItems.length", "ApprovalsQueue"]) {
    assert.ok(!fleetView.includes(gone), `FleetView drops ${gone}`);
  }
  assert.ok(!homeView.includes("MasterComposer") && !homeView.includes("NeedsYou"));
  assert.equal((fleetView.match(/<ActionRequired/g) ?? []).length, 1, "one merged Action Required card");
  assert.match(action, /mergeActions\(needs, queue\)/);
  // The sidebar badge counts the very list the card shows.
  const app = read("App.tsx");
  assert.match(app, /count: actionCount\(mergeActions\(homeNeeds, approvals\.data\?\.items \?\? \[\]\)\)/);
  assert.match(action, /const act = actionCount\(merged\)/);
  for (const gone of ["KeyCap", "showJudgeHint", "`presses ", "No prompt on its pane", "the queue is read again"]) {
    assert.ok(!action.includes(gone), `ActionRequired drops ${gone}`);
  }
  // A web Resume replaces its CLI twin.
  assert.match(action, /\{item\.resume \? \([\s\S]*<ResumeButton[\s\S]*\) : \([\s\S]*<CopyCommand/);
  // Hero tiles open the page that answers them.
  assert.match(home, /<a href="#\/hardware" className=\{cx\(TILE/);
  assert.ok(!home.includes("of ${status.nodesTotal} online"), "no subtitle repeating the node count");
  assert.ok(!home.includes('"Feature Map"'), "Mission card has no Feature Map button");
  // One Master entry: the drawer, without its manual, and no mobile-drawer twin.
  for (const gone of ["IndexedDB", "• 消息通过", "Modes: auto", "(Master Control)"]) {
    assert.ok(!drawer.includes(gone), `MasterDrawer drops ${gone}`);
  }
  for (const gone of ["可直达主控", "幂等去重已接收", "#${verdict.command_id}"]) {
    assert.ok(!composer.includes(gone), `MasterComposer drops ${gone}`);
  }
  assert.match(composer, /modeText\(option, locale\)\.label/);
  assert.match(composer, /"已送达", "Delivered"/);
  assert.match(composer, /"离线待发送", "Offline, will send"/);
  assert.equal((sidebar.match(/"发消息给主控", "Message Master"\)\}<\/span>/g) ?? []).length, 1, "only the desktop rail's labelled Master button");
});
