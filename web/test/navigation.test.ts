import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  ALL_NAV_VIEWS,
  DIAGNOSTIC_VIEWS,
  FIVE_ENTRIES,
  RETIRED_ROUTES,
  hashFor,
  isDiagnosticView,
  missionTargetFromHash,
  primaryEntryOf,
  retiredRoute,
  routeContextFromHash,
  routeFromHash,
  withRouteContext,
} from "../src/navigation.ts";

test("five-entry taxonomy: Home, Projects, Chat, Automation, Settings cover all daily views without duplicating stores", () => {
  assert.deepEqual(
    FIVE_ENTRIES.map((entry) => entry.id),
    ["home", "projects", "chat", "automation", "settings"],
  );
  assert.equal(primaryEntryOf("fleet"), "home");
  assert.equal(primaryEntryOf("missions"), "projects");
  assert.equal(primaryEntryOf("features"), "projects");
  assert.equal(primaryEntryOf("agents"), "chat");
  assert.equal(primaryEntryOf("sessions"), "chat");
  assert.equal(primaryEntryOf("terminal"), "chat");
  assert.equal(primaryEntryOf("automation"), "automation");
  assert.equal(primaryEntryOf("settings"), "settings");
  assert.equal(primaryEntryOf("cost"), "settings");
  assert.equal(primaryEntryOf("hardware"), "settings");
  assert.equal(primaryEntryOf("grading"), "settings");
  assert.equal(primaryEntryOf("scorecard"), "settings");
  assert.equal(primaryEntryOf("show"), null);

  assert.deepEqual(DIAGNOSTIC_VIEWS, ["scorecard", "grading"]);
  assert.equal(isDiagnosticView("fleet"), false);
  assert.equal(isDiagnosticView("automation"), false);
  assert.equal(isDiagnosticView("settings"), false);
  assert.equal(isDiagnosticView("scorecard"), true);
  assert.equal(isDiagnosticView("grading"), true);
  assert.equal(ALL_NAV_VIEWS.includes("show"), false);
  assert.equal(ALL_NAV_VIEWS.includes("terminal"), false);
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
    "#/automation",
    "#/settings",
    "#/settings/subscriptions",
    "#/settings/policies",
    "#/cost",
    "#/hardware",
    "#/scorecard",
    "#/grading",
    "#/sessions",
  ]) {
    assert.equal(hashFor(routeFromHash(hash)), hash, hash);
  }
  // Five-entry semantic aliases resolve cleanly to their backing views.
  assert.deepEqual(routeFromHash("#/home"), { view: "fleet", detail: null });
  assert.deepEqual(routeFromHash("#/projects"), { view: "missions", detail: null });
  assert.deepEqual(routeFromHash("#/projects/features"), { view: "features", detail: null });
  assert.deepEqual(routeFromHash("#/projects/coverage"), { view: "features", detail: "coverage" });
  assert.deepEqual(routeFromHash("#/chat"), { view: "agents", detail: null });
  assert.deepEqual(routeFromHash("#/chat/sessions"), { view: "sessions", detail: null });
  assert.deepEqual(routeFromHash("#/subscriptions"), { view: "settings", detail: "subscriptions" });
  assert.deepEqual(routeFromHash("#/policies"), { view: "settings", detail: "policies" });
  assert.deepEqual(routeFromHash("#/settings/cost"), { view: "cost", detail: null });
  assert.deepEqual(routeFromHash("#/settings/hardware?node=n252"), { view: "hardware", detail: "n252" });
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
  // R2 P1-1 collision teeth: the two deep links whose decoded detail is a
  // bare board name or a URL path must round-trip EXACTLY so App's
  // `session:<detail>` key (plus the hook's `poll:` namespace) can never
  // alias the `overview` poll or the pinned `/api/home` URL resource.
  assert.deepEqual(routeFromHash("#/sessions/overview"), { view: "sessions", detail: "overview" });
  assert.equal(hashFor(routeFromHash("#/sessions/overview")), "#/sessions/overview");
  assert.deepEqual(routeFromHash("#/sessions/%2Fapi%2Fhome"), { view: "sessions", detail: "/api/home" });
  assert.equal(
    hashFor(routeFromHash("#/sessions/%2Fapi%2Fhome")),
    "#/sessions/%2Fapi%2Fhome",
    "the decoded /api/home detail is re-encoded on the way out",
  );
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
  // Home and its badge read one model, the server's (`GET /api/home`).
  // Wave 5 / #472 adopts that read onto the shared ResourceStore singleton:
  // App consumes the `useHomePoll` binding (a URL-spec registration on
  // appStore read through `useResource`, returning the same `PollResult`
  // shape re-exported from storePoll.ts) instead of the deleted ad-hoc
  // api.ts board hook, so there is still exactly one Home read and no
  // alerts/approvals read of their own.
  assert.ok(
    appSrc.includes('useHomePoll(view === "fleet" ? 5_000 : 15_000)'),
    "App reads Home's one model through useHomePoll",
  );
  assert.ok(appSrc.includes('import { useHomePoll } from "./homeResource";'), "App imports the Home ResourceStore binding");
  assert.equal(appSrc.includes('usePoll("home"'), false, "Home no longer uses the deleted ad-hoc home poll call");
  // Wave 6 Slice 2: every remaining board poll is the unified
  // `useStorePoll` custom-loader hook over the same appStore kernel. App
  // owns exactly five call sites (overview, fleet, attention, the
  // missions summary/board key, the session-tail key); the Home URL
  // resource stays on the `useHomePoll` URL-spec binding.
  assert.ok(
    appSrc.includes('import { useStorePoll, type PollResult } from "./storePoll";'),
    "App imports the unified useStorePoll hook and PollResult from storePoll",
  );
  assert.equal(
    (appSrc.match(/\buseStorePoll(?:\s*<[^>]*>)?\s*\(/g) ?? []).length,
    5,
    "App has exactly five useStorePoll call sites (one generic)",
  );
  const appCallPins: Array<[RegExp, string]> = [
    [/useStorePoll\(\s*"overview"/, "overview"],
    [/useStorePoll\("fleet"/, "fleet"],
    [/useStorePoll\("attention"/, "attention"],
    [/useStorePoll<Missions>\(\s*missionsKey/, "missionsKey"],
    [/useStorePoll(?:\s*<[^>]*>)?\(\s*sessionKey/, "sessionKey"],
  ];
  for (const [pattern, key] of appCallPins) {
    assert.match(appSrc, pattern, `App polls the ${key} key through useStorePoll`);
  }
  // R2 P1-1: the session-tail key carries an explicit `session:` namespace
  // (and the hook adds `poll:`), so a decoded detail like `overview` or
  // `/api/home` can never collide with a board poll or the Home URL entry.
  assert.ok(
    appSrc.includes(
      'const sessionKey = view === "sessions" ? (selectedId ? `session:${selectedId}` : "session:none") : "session:hidden";',
    ),
    "App namespaces the session key with session:/session:none/session:hidden",
  );
  assert.equal(
    /useStorePoll(?:\s*<[^>]*>)?\(\s*selectedId\b/.test(appSrc),
    false,
    "App must not pass the raw selectedId as the poll key",
  );
  assert.equal(
    /\busePoll\b/.test(appSrc),
    false,
    "App contains no bare legacy usePoll token (useStorePoll/useHomePoll are distinct identifiers)",
  );
  const homeResourceSrc = readFileSync(new URL("../src/homeResource.ts", import.meta.url), "utf8");
  // Wave 6 Slice 1 decouples `ResourceStore` on `TSignal`/`TTopic`; the Home
  // binding threads the app-shell `LiveSignal`/`LiveTopic` generics explicitly.
  // The ratchet still pins the essential binding: Home through the shared
  // `appStore` singleton at `HOME_URL`.
  assert.match(
    homeResourceSrc,
    /useResource<Home(?:\s*,\s*LiveSignal\s*,\s*LiveTopic)?>\(appStore,\s*HOME_URL\)/,
  );
  const appStoreSrc = readFileSync(new URL("../src/appStore.ts", import.meta.url), "utf8");
  assert.ok(appStoreSrc.includes("url: HOME_URL"), "appStore registers the /api/home resource");
  assert.ok(
    appStoreSrc.includes('topics: ["fleet", "attention", "missions", "nodes", "approvals", "alerts"]'),
    "Home resource is woken by its six SSE topics",
  );
  assert.equal((appSrc.match(/usePoll\("alerts/g) ?? []).length, 0);
  assert.equal((appSrc.match(/usePoll\("approvals"/g) ?? []).length, 0);
  for (const gone of ["needsYou", "actionableHomeNeeds", "mergeActions", "missingAlwaysOn", "fetchAlerts,", "openAlerts", "actionableAlerts", "AlertsView", "StorageTreeView", "RsiView", "CoveragePage"]) {
    assert.equal(appSrc.includes(gone), false, `App drops ${gone}`);
  }
  // Show is reachable but never warmed or listed.
  assert.equal(/show: loadShowView/.test(appSrc), false);
  assert.equal(prefetchSrc.includes('"show"'), false);

  for (const gone of ["GroupedSessions", "SessionRow", "window.location.host", "rsiPhase", "phaseStyle", "openAlerts", "DIAGNOSTIC_VIEWS.length", "rsi/Phase"]) {
    assert.equal(sidebarSrc.includes(gone), false, `Sidebar drops ${gone}`);
  }
  assert.ok(sidebarSrc.includes("FIVE_ENTRIES"), "Sidebar renders the five daily entries");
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
  assert.equal((homeView.match(/<ActionRequired/g) ?? []).length, 1, "one Action Required card");
  assert.ok(!fleetView.includes("<ActionRequired"), "drawn once, by HomeView");
  // The card shows the server's one folded queue, and the sidebar badge is
  // that queue's own count.
  assert.match(homeView, /items=\{home\.action_required\.items\}/);
  assert.match(homeView, /actCount=\{home\.action_required\.act_count\}/);
  const app = read("App.tsx");
  assert.match(app, /count: home\.data\?\.action_required\.act_count \?\? 0/);
  assert.ok(!action.includes("mergeActions"), "nothing is folded in the page");
  for (const gone of ["KeyCap", "showJudgeHint", "`presses ", "No prompt on its pane", "the queue is read again"]) {
    assert.ok(!action.includes(gone), `ActionRequired drops ${gone}`);
  }
  // A web Resume replaces its CLI twin.
  assert.match(action, /capability\.kind === "resume_mission" && \(\s*<ResumeButton/);
  assert.match(action, /capability\.kind === "read_only" && <CopyCommand/);
  // Hero tiles open the page that answers them.
  assert.match(home, /<a href="#\/hardware" className=\{cx\(TILE/);
  assert.ok(!home.includes("nodesTotal"), "the node count is the server's topology");
  assert.ok(!home.includes('"Feature Map"'), "Mission card has no Feature Map button");
  // One Master entry: the drawer, without its manual, and no mobile-drawer twin.
  for (const gone of ["IndexedDB", "• 消息通过", "Modes: auto", "(Master Control)"]) {
    assert.ok(!drawer.includes(gone), `MasterDrawer drops ${gone}`);
  }
  for (const gone of ["可直达主控", "幂等去重已接收", "#${verdict.command_id}", "投递模式", "MASTER_MODES", 'role="radiogroup"']) {
    assert.ok(!composer.includes(gone), `MasterComposer drops ${gone}`);
  }
  assert.match(composer, /box\.add\(newKey\(\),\s*text,\s*"auto"(?:,\s*\{[\s\S]*?\})?\)/);
  assert.match(composer, /"已送达", "Delivered"/);
  assert.match(composer, /"离线待发送", "Offline, will send"/);
  assert.equal((sidebar.match(/"发消息给主控", "Message Master"\)\}<\/span>/g) ?? []).length, 1, "only the desktop rail's labelled Master button");
});

test("#/terminal standalone route and #/hardware?node= deep links round-trip cleanly", () => {
  assert.equal(
    ALL_NAV_VIEWS.includes("terminal"),
    false,
    "standalone terminal stays unlisted outside primary/secondary nav",
  );
  assert.deepEqual(routeFromHash("#/terminal"), { view: "terminal", detail: null });
  assert.equal(hashFor({ view: "terminal", detail: null }), "#/terminal");

  assert.deepEqual(routeFromHash("#/terminal/n252%2Fw1"), { view: "terminal", detail: "n252/w1" });
  assert.deepEqual(routeFromHash("#/terminal/n252/w1"), { view: "terminal", detail: "n252/w1" });
  assert.equal(hashFor({ view: "terminal", detail: "n252/w1" }), "#/terminal/n252%2Fw1");

  assert.deepEqual(routeFromHash("#/hardware"), { view: "hardware", detail: null });
  assert.equal(hashFor({ view: "hardware", detail: null }), "#/hardware");
  assert.deepEqual(routeFromHash("#/hardware?node=n252"), { view: "hardware", detail: "n252" });
  assert.equal(hashFor({ view: "hardware", detail: "n252" }), "#/hardware?node=n252");
});

test("missionTargetFromHash reads mission/task query params without changing routeFromHash", () => {
  assert.deepEqual(missionTargetFromHash("#/missions?mission=4"), { missionId: 4, taskId: null });
  assert.deepEqual(missionTargetFromHash("#/missions?task=22"), { missionId: null, taskId: 22 });
  assert.deepEqual(missionTargetFromHash("#/missions?mission=4&task=22"), { missionId: 4, taskId: 22 });
  assert.deepEqual(missionTargetFromHash("#/missions"), { missionId: null, taskId: null });
  assert.deepEqual(missionTargetFromHash(""), { missionId: null, taskId: null });
  // Malformed/non-positive ids are ignored.
  assert.deepEqual(missionTargetFromHash("#/missions?mission=abc&task=0"), { missionId: null, taskId: null });
  assert.deepEqual(missionTargetFromHash("#/missions?task=-3"), { missionId: null, taskId: null });
  // The route grammar still drops the query (existing contract stays intact).
  assert.deepEqual(routeFromHash("#/missions?task=22"), { view: "missions", detail: null });
  assert.deepEqual(routeFromHash("#/missions?mission=4"), { view: "missions", detail: null });
  // Deep-link context query params survive canonical hashFor on refresh,
  // and external `from` URLs are rejected.
  assert.equal(
    hashFor(routeFromHash("#/missions?mission=4&task=22"), "#/missions?mission=4&task=22"),
    "#/missions?mission=4&task=22",
  );
  assert.equal(
    hashFor(routeFromHash("#/projects?mission=4&task=22"), "#/projects?mission=4&task=22"),
    "#/missions?mission=4&task=22",
  );
  const withBack = withRouteContext("#/sessions/s1", { missionId: 4, taskId: 22, from: "#/missions?mission=4&task=22" });
  assert.deepEqual(routeContextFromHash(withBack), {
    missionId: 4,
    taskId: 22,
    from: "#/missions?mission=4&task=22",
  });
  assert.equal(routeContextFromHash("#/sessions/s1?from=https://evil.example").from, null);
});
