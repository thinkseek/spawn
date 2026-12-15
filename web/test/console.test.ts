// Agents console helpers, agent status, roster, terminal links, and xterm theme contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import "./harness/tsxLoader.ts";

const {
  FIT_FONT_MIN_PX,
  FIT_FONT_MAX_PX,
  INTERACTIVE_FONT_SIZE_PX,
  MOBILE_INTERACTIVE_FONT_PX,
  fitScreenFontSize,
  estimateTextCols,
  observePassiveKey,
  computeInteractiveGrid,
  interactiveKeyAction,
  shouldUseInteractiveAttach,
  terminalInputMode,
  isScrolledNearBottom,
  attachModeBadgeLabel,
  quickKeyTitle,
  utf8ByteLength,
  matchesSearch,
  isObserveOnlyTerminal,
  preferredDefaultTerminal,
  terminalSizeLabel,
  SNAPSHOT_POLL_MS,
  SNAPSHOT_POLL_LIVE_MS,
} = await import("../src/components/agents/agentConsoleHelpers.ts");
const { classifyPreviewLine } = await import("../src/components/agents/MiniMonitor.tsx");
import { parseDiscoveredTerminal } from "../src/agent-runtime/validators.ts";
import { forHowLong } from "../src/agentPage.ts";
import {
  MOVES,
  askWords,
  cardMoves,
  closedReason,
  normalizeAgentStatus,
  paneIntervalMs,
  statusSince,
  statusWords,
} from "../src/agentStatus.ts";
import { agentRoster, compareTerminalListOrder, matchAgentTerminal } from "../src/agentRoster.ts";
import { hashFor, routeFromHash } from "../src/navigation.ts";
import { findTerminalLinks } from "../src/terminalLinks.ts";
import { buildXtermTheme, normalizeThemeColor, parseColorToRgba, rgbaToCss } from "../src/components/agents/xtermTheme.ts";
const {
  SWARM_COMPACT_THRESHOLD,
  countSwarmBuckets,
  deriveActiveSwarm,
  deriveNodeGuardians,
  effectiveSwarmDensity,
  filterSwarmItems,
} = await import("../src/components/agents/SwarmOverview.tsx");

test("font fit clamps into [9.5,12] and estimates columns", () => {
  assert.equal(FIT_FONT_MIN_PX, 9.5);
  assert.equal(FIT_FONT_MAX_PX, 12);
  assert.ok(fitScreenFontSize({ cols: 80, widthPx: 800 } as never) >= FIT_FONT_MIN_PX);
  assert.ok(fitScreenFontSize({ cols: 500, widthPx: 10 } as never) <= FIT_FONT_MAX_PX);
  assert.ok(estimateTextCols("hello") >= 5);
  assert.equal(utf8ByteLength("hé"), 3);
  assert.equal(SNAPSHOT_POLL_MS, 2000);
  assert.equal(SNAPSHOT_POLL_LIVE_MS, 5000);
});

test("the screen header's size is the live stream's grid while live, and the snapshot's otherwise", () => {
  // A resize reaches the terminal at once; the polled snapshot of 80×24 is up
  // to one poll behind it.
  assert.equal(terminalSizeLabel({ cols: 133, rows: 35 }, { cols: 80, rows: 24 }), "133×35");
  assert.equal(terminalSizeLabel(null, { cols: 80, rows: 24 }), "80×24");
});

test("observe passive key only forwards copy chords with selection", () => {
  assert.equal(observePassiveKey({ key: "c", ctrlKey: true } as never, true), true);
  assert.equal(observePassiveKey({ key: "c", ctrlKey: true } as never, false), false);
  assert.equal(observePassiveKey({ key: "x", ctrlKey: true } as never, true), false);
  assert.equal(observePassiveKey({ key: "Escape" } as never, false), false);
});

test("interactive grid clamps, uses 11px on mobile (<640px) vs desktop 13px, and gates key/attach mode", () => {
  const grid = computeInteractiveGrid({ cols: 10000, rows: 9999, widthPx: 2000, heightPx: 2000 } as never);
  assert.ok(grid.cols <= 500 && grid.rows <= 200);
  assert.equal(grid.fontSize, INTERACTIVE_FONT_SIZE_PX);

  const mobile = computeInteractiveGrid({ widthPx: 374, heightPx: 760, viewportWidthPx: 390 });
  assert.equal(mobile.fontSize, MOBILE_INTERACTIVE_FONT_PX);
  assert.ok(mobile.cols >= 40 && mobile.cols * mobile.cellWidthPx <= 374);
  const desktop = computeInteractiveGrid({ widthPx: 1252, heightPx: 740, viewportWidthPx: 1280 });
  assert.equal(desktop.fontSize, 13);
  assert.ok(desktop.cols * desktop.cellWidthPx <= 1252);

  assert.equal(interactiveKeyAction({ key: "c", ctrlKey: true } as never, true), "copy-selection");
  assert.equal(interactiveKeyAction({ key: "a" } as never, false), "passthrough");
  assert.equal(shouldUseInteractiveAttach(false, false), false);
  assert.equal(shouldUseInteractiveAttach(true, false), true);
  assert.equal(terminalInputMode(false, false, false).kind, "fallback");
  assert.equal(isScrolledNearBottom({ scrollTop: 990, clientHeight: 100, scrollHeight: 1090 } as never), true);
  assert.equal(isScrolledNearBottom({ scrollTop: 0, clientHeight: 100, scrollHeight: 1000 } as never), false);
  assert.ok(attachModeBadgeLabel("interactive", "en").length > 0);
  assert.ok(quickKeyTitle("Enter", "Send enter", "en").includes("Enter"));
});

test("search and observe-terminal predicates", () => {
  const term = {
    address: "n252/t1",
    name: "worker-1",
    title: "Build",
    machine: "n252",
    agent: "codex",
    cwd: "/work",
    origin: { kind: "spawn_managed", owner_session: "s1" },
    state: { state: "live" },
  } as never;
  assert.equal(matchesSearch(term, "worker"), true);
  assert.equal(matchesSearch(term, "nomatch"), false);
  assert.equal(isObserveOnlyTerminal(term), false);
  assert.equal(preferredDefaultTerminal([term])?.address, "n252/t1");
  assert.equal(preferredDefaultTerminal([]), null);
});

test("agent page duration formatting", () => {
  assert.equal(forHowLong(null, 10_000, "en"), null);
  assert.match(forHowLong(1_000, 61_000, "en") ?? "", /1/);
});

test("agent status normalization, words, moves and poll cadence", () => {
  assert.equal(normalizeAgentStatus(null), null);
  assert.equal(statusSince(null), null);
  assert.ok(askWords({ what: "permission", summary: "run" } as never, "en").label.length > 0);
  assert.ok(statusWords(null, "en").label.length > 0);
  assert.equal(closedReason(true, null, "en"), null);
  assert.deepEqual([...MOVES], ["restart", "reassign"]);
  assert.deepEqual(cardMoves(null, null, "en").offered, []);
  assert.equal(paneIntervalMs(null, false), 30_000);
  assert.equal(paneIntervalMs({ live: true } as never, true), 3_000);
});

test("roster matching and ordering", () => {
  const a = { address: "a", state: { state: "live" }, origin: { kind: "spawn_managed", owner_session: "s1" } } as never;
  const b = { address: "b", state: { state: "exited" }, origin: { kind: "spawn_managed", owner_session: "s2" } } as never;
  assert.ok(compareTerminalListOrder(a, b) < 0);
  assert.equal(matchAgentTerminal([], { agent_id: "x", session_id: "s" } as never), null);
  const roster = agentRoster({ agents: [], error: null, checkedAt: 1 } as never, [], false, "en");
  assert.deepEqual(roster.agents, []);
});

test("terminal link finder is total on empty rows", () => {
  assert.deepEqual(findTerminalLinks([], 0), []);
});

test("xterm color parsing and theme normalization round-trip", () => {
  const white = parseColorToRgba("#ffffff");
  assert.deepEqual(white, { r: 255, g: 255, b: 255, a: 1 });
  assert.match(rgbaToCss({ r: 1, g: 2, b: 3, a: 1 }), /^#010203/);
  assert.equal(parseColorToRgba("not-a-color"), null);
  assert.equal(normalizeThemeColor("#ffffff", () => null), "#ffffff");
  assert.equal(normalizeThemeColor("", () => null), "#000000");
  const theme = buildXtermTheme((name) => (name === "--bg" ? "#111111" : null), () => null);
  assert.ok(theme.background && theme.background.startsWith("#"));
});

test("agents route uses #/agents?terminal= and preserves legacy #/agents/<addr>", () => {
  assert.equal(hashFor({ view: "agents", detail: null }), "#/agents");
  assert.equal(hashFor({ view: "agents", detail: "n252/t7" }), "#/agents?terminal=n252%2Ft7");
  assert.deepEqual(routeFromHash("#/agents"), { view: "agents", detail: null });
  assert.deepEqual(routeFromHash("#/agents?terminal=n252%2Ft7"), { view: "agents", detail: "n252/t7" });
  assert.deepEqual(routeFromHash("#/agents/n252%2Ft7"), { view: "agents", detail: "n252/t7" });
});

test("MiniMonitor classifies semantic lines and validator handles optional screen_preview", () => {
  assert.equal(classifyPreviewLine("❯ cargo test -p spawn-core"), "prompt");
  assert.equal(classifyPreviewLine("  $ git status"), "prompt");
  assert.equal(classifyPreviewLine("▸ Bash(cargo clippy)"), "tool");
  assert.equal(classifyPreviewLine("Running checks..."), "tool");
  assert.equal(classifyPreviewLine("+  pub screen_preview: Option<Vec<String>>,"), "diff_add");
  assert.equal(classifyPreviewLine("-  \"--ax-screen-reader\".to_string(),"), "diff_del");
  assert.equal(classifyPreviewLine("error: assertion failed"), "error");
  assert.equal(classifyPreviewLine("all checks passed"), "default");

  const base = {
    address: "n252/t1",
    machine: "n252",
    name: "t1",
    origin: { kind: "external" },
    state: { state: "live", pid: 42 },
    cwd: "/ws",
    title: "Claude",
    argv: ["claude"],
    labels: {},
    cols: 120,
    rows: 40,
    agent: "claude",
    agent_status: "working",
    turn: 1,
    keep: true,
  };
  assert.equal(parseDiscoveredTerminal(base, "legacy").screen_preview, undefined);
  assert.deepEqual(
    parseDiscoveredTerminal({ ...base, screen_preview: ["❯ ls", "README.md"] }, "v31").screen_preview,
    ["❯ ls", "README.md"],
  );
});

test("swarm overview deduplicates node guardians, propagates screen_preview, and keeps honest counts", () => {
  assert.equal(SWARM_COMPACT_THRESHOLD, 12);
  assert.equal(effectiveSwarmDensity("auto", 12), "cards");
  assert.equal(effectiveSwarmDensity("auto", 13), "compact");
  assert.equal(effectiveSwarmDensity("cards", 30), "cards");
  assert.equal(effectiveSwarmDensity("compact", 3), "compact");

  const nodes = [
    {
      name: "n252",
      state: "live",
      cores: 32,
      sampled_ms: 1000,
      guardian: {
        state: "working",
        live: true,
        terminal: "n252/g1",
        engine: "codex",
        activity: "watching build",
        screen_preview: ["❯ cargo clippy", "● checking spawn-cli"],
        restarts: 0,
        last_error: null,
        updated_at_ms: 1000,
      },
    },
    { name: "n199", state: "live", cores: 16, sampled_ms: 1000, guardian: null },
  ] as never;
  const guardianPane = {
    address: "n252/g1",
    machine: "n252",
    name: "guardian-n252",
    title: "guardian",
    argv: ["codex"],
    cwd: "/work",
    cols: 120,
    rows: 40,
    turn: 1,
    agent: "codex",
    agent_status: "working",
    current_activity: "running cargo clippy",
    screen_preview: ["❯ cargo clippy --workspace", "● 0 warnings"],
    labels: { spawn_role: "node_guardian", spawn_node: "n252", spawn_agent_id: "agent_guardian_n252" },
    origin: { kind: "spawn_managed", owner_session: "session_guardian_n252", terminal_name: "g1", workspace: null },
    state: { state: "live", pid: 42 },
  } as never;
  const opsRoster = [
    {
      agent: {
        agent_id: "agent_resident_ops",
        session_id: "session_resident_ops",
        role: "rsi",
        live: true,
        node: "orb",
        terminal: "orb/t3v",
        current_activity: "checking fleet health",
        screen_preview: ["❯ spawn fleet status", "● 5/5 nodes live"],
        status: { kind: "working", since_ms: 500 },
        activity: { last_event_at_ms: 900, tool: null },
      },
      terminal: null,
    },
    {
      agent: {
        agent_id: "agent_supervisor",
        session_id: "session_supervisor",
        role: "supervisor",
        live: true,
        node: "orb",
        terminal: "orb/t31",
        current_activity: "coordinating wave",
        screen_preview: ["❯ dispatch wave #811"],
        status: { kind: "working", since_ms: 600 },
        activity: { last_event_at_ms: 950, tool: null },
      },
      terminal: null,
    },
    {
      agent: {
        agent_id: "agent_worker_1",
        session_id: "session_worker_1",
        role: "worker",
        live: true,
        node: "n252",
        status: { kind: "needs_owner", since_ms: 400, ask: { what: "permission", summary: "approve deploy" } },
        activity: { last_event_at_ms: 800, tool: null },
      },
      terminal: null,
    },
    {
      agent: {
        agent_id: "agent_done",
        session_id: "session_done",
        role: "worker",
        live: false,
        status: { kind: "ended" },
        activity: { last_event_at_ms: 100, tool: null },
      },
      terminal: null,
    },
  ] as never;

  const guardians = deriveNodeGuardians(nodes, opsRoster, [guardianPane], "zh");
  assert.deepEqual(guardians.map((g) => g.nodeName), ["orb", "n199", "n252"]);
  assert.equal(guardians.find((g) => g.nodeName === "n252")?.activity, "running cargo clippy");
  assert.deepEqual(guardians.find((g) => g.nodeName === "n252")?.screenPreview, ["❯ cargo clippy --workspace", "● 0 warnings"]);
  assert.equal(guardians.find((g) => g.nodeName === "n199")?.liveAddress, null);
  assert.equal(guardians.find((g) => g.nodeName === "orb")?.liveAddress, "orb/t3v");
  assert.deepEqual(guardians.find((g) => g.nodeName === "orb")?.screenPreview, ["❯ spawn fleet status", "● 5/5 nodes live"]);

  // Active Swarm excludes orb/t3v (agent_resident_ops) and n252/g1 (guardian-n252); keeps Supervisor + worker.
  const swarm = deriveActiveSwarm(opsRoster, [guardianPane], "zh", guardians);
  assert.equal(swarm.length, 2);
  assert.deepEqual(swarm.map((s) => s.fullId), ["agent_worker_1", "agent_supervisor"]);
  assert.equal(swarm[0].bucket, "attention");
  assert.equal(swarm[1].bucket, "working");
  assert.deepEqual(swarm[1].screenPreview, ["❯ dispatch wave #811"]);

  // Honest top counter pills count unique monitors across both sections (3 guardians + 2 swarm = 5).
  const counts = countSwarmBuckets(swarm, guardians);
  assert.equal(counts.all, 5);
  assert.equal(counts.attention, 1);
  assert.equal(counts.working, 3);
  assert.equal(counts.idle, 1);
  assert.equal(filterSwarmItems(swarm, "all", "n252", "").length, 1);
});
