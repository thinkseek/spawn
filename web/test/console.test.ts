// Agents console helpers, agent status, roster, terminal links, and xterm theme contracts.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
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
  planInteractiveReady,
  resolveInteractiveSizeFont,
  interactiveKeyAction,
  shouldUseInteractiveAttach,
  resolveObserveInteractive,
  terminalInputMode,
  isScrolledNearBottom,
  attachModeBadgeLabel,
  quickKeyTitle,
  utf8ByteLength,
  matchesSearch,
  isObserveOnlyTerminal,
  terminalCarrierLabel,
  terminalControlBadge,
  formatEngineLabel,
  SNAPSHOT_POLL_MS,
  SNAPSHOT_POLL_LIVE_MS,
} = await import("../src/components/agents/agentConsoleHelpers.ts");
import { deriveAgentPresence, type AgentPresenceKind } from "../src/components/agents/agentPresence.ts";
import { fetchAgentsWithFetch } from "../src/agent-runtime/http.ts";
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
  SwarmOverview,
  countSwarmBuckets,
  deriveActiveSwarm,
  deriveNodeGuardians,
  effectiveSwarmDensity,
  filterSwarmItems,
  formatSwarmLeaseBadge,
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
  const zero = computeInteractiveGrid({ widthPx: 0, heightPx: 0, viewportWidthPx: 1280 });
  assert.deepEqual([zero.cols, zero.rows, zero.fontSize], [80, 24, 13]);
  const zeroMobile = computeInteractiveGrid({ widthPx: 0, heightPx: 400, viewportWidthPx: 390 });
  assert.deepEqual([zeroMobile.cols, zeroMobile.rows, zeroMobile.fontSize], [80, 24, MOBILE_INTERACTIVE_FONT_PX]);

  assert.equal(interactiveKeyAction({ key: "c", ctrlKey: true } as never, true), "copy-selection");
  assert.equal(interactiveKeyAction({ key: "a" } as never, false), "passthrough");
  assert.equal(shouldUseInteractiveAttach(false, false), false);
  assert.equal(shouldUseInteractiveAttach(true, false), true);
  assert.equal(resolveObserveInteractive(true, false), false);
  assert.equal(resolveObserveInteractive(true, true), false);
  assert.equal(resolveObserveInteractive(false, true), false);
  assert.equal(resolveObserveInteractive(false, false), true);
  assert.equal(terminalInputMode(false, false, false).kind, "fallback");
  assert.equal(isScrolledNearBottom({ scrollTop: 990, clientHeight: 100, scrollHeight: 1090 } as never), true);
  assert.equal(isScrolledNearBottom({ scrollTop: 0, clientHeight: 100, scrollHeight: 1000 } as never), false);
  assert.ok(attachModeBadgeLabel("interactive", "en").length > 0);
  assert.ok(quickKeyTitle("Enter", "Send enter", "en").includes("Enter"));
});

test("mobile interactive onReady preserves server snapshot grid first and restores font onSize", () => {
  // 390x844 mobile viewport hosting a 200x50 remote PTY (e.g. n199/t20).
  const fitted = computeInteractiveGrid({ widthPx: 374, heightPx: 760, viewportWidthPx: 390 });
  assert.equal(fitted.fontSize, MOBILE_INTERACTIVE_FONT_PX);
  assert.ok(fitted.cols < 200);

  const plan = planInteractiveReady({ cols: 200, rows: 50 }, fitted, 374, 0.6);
  assert.equal(plan.initialCols, 200);
  assert.equal(plan.initialRows, 50);
  assert.equal(plan.initialFontSize, FIT_FONT_MIN_PX);
  assert.deepEqual(plan.resizeRequest, { cols: fitted.cols, rows: fitted.rows });

  assert.equal(
    resolveInteractiveSizeFont({ cols: fitted.cols, rows: fitted.rows }, fitted, 374, 0.6, fitted.cols),
    MOBILE_INTERACTIVE_FONT_PX,
  );
  assert.equal(
    resolveInteractiveSizeFont(
      { cols: fitted.cols, rows: fitted.rows },
      { ...fitted, cols: fitted.cols - 2 },
      374,
      0.6,
      fitted.cols,
    ),
    MOBILE_INTERACTIVE_FONT_PX,
  );
  assert.equal(
    resolveInteractiveSizeFont({ cols: 200, rows: 50 }, fitted, 374, 0.6, null),
    FIT_FONT_MIN_PX,
  );

  const exactPlan = planInteractiveReady({ cols: fitted.cols, rows: fitted.rows }, fitted, 374, 0.6);
  assert.equal(exactPlan.initialFontSize, MOBILE_INTERACTIVE_FONT_PX);
  assert.equal(exactPlan.resizeRequest, null);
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

test("validator keeps optional screen_preview as silent wire input", () => {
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

test("deriveAgentPresence classifies all 9 semantic states, scrubs noise, and extracts clean targets", () => {
  const seenKinds = new Set<AgentPresenceKind>();

  // 1. offline: node offline & unstarted guardian
  const offlineNode = deriveAgentPresence(
    { guardianStatus: "offline", nodeOnline: false, liveAddress: null, role: "guardian" },
    "zh",
  );
  assert.equal(offlineNode.kind, "offline");
  assert.equal(offlineNode.verb, "离线");
  seenKinds.add(offlineNode.kind);

  const unstarted = deriveAgentPresence(
    { guardianStatus: "idle", nodeOnline: true, liveAddress: null, summoning: false, role: "guardian" },
    "zh",
  );
  assert.equal(unstarted.kind, "offline");
  assert.equal(unstarted.verb, "未上岗");
  assert.match(unstarted.detail, /唤醒/);

  // 2. attention: summoning, recovering, explicit attention bucket, and approval prompts
  const summoning = deriveAgentPresence(
    { guardianStatus: "idle", nodeOnline: true, liveAddress: null, summoning: true, role: "guardian" },
    "zh",
  );
  assert.equal(summoning.kind, "attention");
  assert.match(summoning.verb, /唤醒/);
  seenKinds.add(summoning.kind);

  const recovering = deriveAgentPresence(
    { guardianStatus: "recovering", nodeOnline: true, liveAddress: "n199/g1", role: "guardian" },
    "zh",
  );
  assert.equal(recovering.kind, "attention");
  assert.equal(recovering.verb, "恢复中");

  const permPrompt = deriveAgentPresence(
    {
      bucket: "working",
      liveAddress: "n252/t1",
      screenPreview: [
        "bypass permissions on (shift+tab to cycle)",
        "Waiting for permission: Allow Bash(deploy)? (y/n)",
      ],
    },
    "zh",
  );
  assert.equal(permPrompt.kind, "attention");
  assert.equal(permPrompt.verb, "等你拍板");
  assert.match(permPrompt.detail, /Allow Bash/);

  // 3. editing
  const editing = deriveAgentPresence(
    {
      bucket: "working",
      liveAddress: "n252/t2",
      screenPreview: ["● Edit(web/src/components/agents/SwarmOverview.tsx)"],
    },
    "zh",
  );
  assert.equal(editing.kind, "editing");
  assert.equal(editing.verb, "正在写代码");
  assert.equal(editing.target, "SwarmOverview.tsx");
  seenKinds.add(editing.kind);

  const editingShortRel = deriveAgentPresence(
    {
      bucket: "working",
      liveAddress: "n252/t2",
      activity: "Write(crates/spawn-cli/src/bridge/claude.rs)",
    },
    "en",
  );
  assert.equal(editingShortRel.kind, "editing");
  assert.equal(editingShortRel.target, "bridge/claude.rs");

  // 4. reading
  const reading = deriveAgentPresence(
    {
      bucket: "working",
      liveAddress: "n252/t3",
      activity: "Read(docs/SPAWN-MANUAL.tree.md)",
    },
    "zh",
  );
  assert.equal(reading.kind, "reading");
  assert.equal(reading.verb, "正在看文件");
  assert.equal(reading.target, "SPAWN-MANUAL.tree.md");
  seenKinds.add(reading.kind);

  const readingCat = deriveAgentPresence(
    {
      bucket: "working",
      screenPreview: ["❯ sed -n '1,40p' docs/api.md"],
    },
    "en",
  );
  assert.equal(readingCat.kind, "reading");
  assert.equal(readingCat.target, "docs/api.md");

  // 5. running (strips absolute /home/.../bin/ prefixes!)
  const running = deriveAgentPresence(
    {
      guardianStatus: "running",
      nodeOnline: true,
      liveAddress: "orb/t3v",
      role: "guardian",
      activity: "Bash · /home/ckl/.local/share/spawn-rsi/bin/spawn verify",
    },
    "zh",
  );
  assert.equal(running.kind, "running");
  assert.equal(running.verb, "正在跑命令");
  assert.equal(running.target, "spawn verify");
  seenKinds.add(running.kind);

  // 6. searching
  const searching = deriveAgentPresence(
    {
      bucket: "working",
      liveAddress: "n252/t4",
      screenPreview: ['● Grep("deriveAgentPresence", web/src)'],
    },
    "zh",
  );
  assert.equal(searching.kind, "searching");
  assert.equal(searching.verb, "正在查资料");
  assert.equal(searching.target, "deriveAgentPresence");
  seenKinds.add(searching.kind);

  // 7. thinking
  const thinking = deriveAgentPresence(
    {
      bucket: "working",
      liveAddress: "n252/t5",
      screenPreview: ["✻ Brewing…", "Thought for 12s"],
    },
    "zh",
  );
  assert.equal(thinking.kind, "thinking");
  assert.equal(thinking.verb, "深度思考中");
  assert.equal(thinking.durationHint, "12s");
  seenKinds.add(thinking.kind);

  // 8. coordinating (active working & queued)
  const coordinating = deriveAgentPresence(
    {
      bucket: "working",
      role: "supervisor",
      liveAddress: "orb/t31",
      activity: "推进 #812 语义状态墙落地",
    },
    "zh",
  );
  assert.equal(coordinating.kind, "coordinating");
  assert.equal(coordinating.verb, "协作推进中");
  assert.equal(coordinating.detail, "推进 #812 语义状态墙落地");
  seenKinds.add(coordinating.kind);

  const queued = deriveAgentPresence(
    { bucket: "queued", role: "worker", activity: "" },
    "zh",
  );
  assert.equal(queued.kind, "coordinating");
  assert.equal(queued.verb, "排队中");

  // 9. idle: scrubs ASCII art, Claude chrome, bypass permissions, liveness probes, and extracts summary + durationHint
  const idleWithSummary = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "orb/t3v",
      role: "guardian",
      activity: "守护终端已就绪，点击直连",
      screenPreview: [
        "▐▛███▜▌   Claude Code v2.1.50",
        "▝▜█████▛▘  Opus 4.6 · API Usage Billing",
        "▘▘ ▝▝    ~/projects/spawn",
        "✻ Brewed for 1m 17s",
        "● 待你处理：spawn verify 核 T#85/T#93",
        "❯ ",
        "──────────────────────────────",
        "  bypass permissions on (shift+tab to cycle) · ? for shortcuts",
      ],
    },
    "zh",
  );
  assert.equal(idleWithSummary.kind, "idle");
  assert.equal(idleWithSummary.verb, "待命休息中");
  assert.equal(idleWithSummary.detail, "待你处理：spawn verify 核 T#85/T#93");
  assert.equal(idleWithSummary.durationHint, "1m 17s");
  assert.equal(idleWithSummary.target, undefined);
  seenKinds.add(idleWithSummary.kind);

  // Idle with ONLY boilerplate / liveness probes falls back to calm honest standby text
  const idleNoisy = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "n252/g1",
      role: "guardian",
      activity: "守护终端已就绪，点击直连",
      screenPreview: [
        "Antigravity CLI v1.0 · Enterprise Gateway",
        "Update installed · restart to apply",
        "Tip: Use /btw for side questions",
        "Liveness check: This is a liveness test",
        "GUARDIAN_N252_OK",
        "[REDACTED]",
        "<defunct>",
        "auto mode on (shift+tab to cycle)",
        "❯",
      ],
    },
    "zh",
  );
  assert.equal(idleNoisy.kind, "idle");
  assert.equal(idleNoisy.detail, "节点守护正常 · 随时可派活");
  assert.equal(idleNoisy.target, undefined);

  assert.equal(seenKinds.size, 9);
});

test("deriveAgentPresence handles directCmd, tool:/claude: prefixes, and Claude/Agy timing footers without crashing", () => {
  // Exact live P0 crash regression: direct shell command + `spawn:` log line while working
  const directCmdWorking = deriveAgentPresence(
    {
      bucket: "working",
      liveAddress: "orb/t31",
      screenPreview: ["spawn: ack of message #1125 (done)", "cargo test --workspace"],
    },
    "zh",
  );
  assert.equal(directCmdWorking.kind, "running");
  assert.equal(directCmdWorking.verb, "正在跑命令");
  assert.equal(directCmdWorking.target, "cargo test --workspace");

  // Output log lines like `spawn: ...` / `git: ...` must NOT misclassify as running commands,
  // and raw internal ack protocol output is productized instead of leaked verbatim.
  const spawnLogOnly = deriveAgentPresence(
    {
      bucket: "working",
      liveAddress: "orb/t31",
      screenPreview: ["spawn: ack of message #1125 (done)"],
    },
    "zh",
  );
  assert.equal(spawnLogOnly.kind, "coordinating");
  assert.equal(spawnLogOnly.target, undefined);
  assert.equal(spawnLogOnly.detail, "已完成本轮巡检，一切正常");

  // `tool: Bash (...)` with absolute binary path and optional `2>&1; ...` tail
  for (const line of [
    "tool: Bash (/home/ckl/.local/share/spawn-rsi/bin/spawn ack 1125 done)",
    "tool: Bash (/home/ckl/.local/share/spawn-rsi/bin/spawn ack 1125 done 2>&1; ...)",
  ]) {
    const toolBash = deriveAgentPresence(
      {
        bucket: "working",
        liveAddress: "orb/t31",
        screenPreview: [line],
      },
      "zh",
    );
    assert.equal(toolBash.kind, "running");
    assert.equal(toolBash.verb, "正在跑命令");
    assert.equal(toolBash.target, "spawn ack 1125 done");
  }

  // `claude:` speaker prefix stripped cleanly in idle summary alongside Cogitated timing footer
  const claudeSummary = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "orb/t3v",
      role: "guardian",
      screenPreview: ["claude: 结论：无变化。", "Cogitated for 1m 25s · done 3:20 PM"],
    },
    "zh",
  );
  assert.equal(claudeSummary.kind, "idle");
  assert.equal(claudeSummary.durationHint, "1m 25s");
  assert.equal(claudeSummary.detail, "结论：无变化。");

  // `@orb` Sautéed timing footer is skipped so clean Chinese summary surfaces
  const orbSauteed = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "orb/t3v",
      role: "guardian",
      screenPreview: [
        "● 待你处理：spawn verify 核 T#85/T#93；M#1 补目标或关闭。",
        "✻ Sautéed for 1m 28s · done 3:19 PM",
        "❯ ",
      ],
    },
    "zh",
  );
  assert.equal(orbSauteed.kind, "idle");
  assert.equal(orbSauteed.durationHint, "1m 28s");
  assert.equal(orbSauteed.detail, "待你处理：spawn verify 核 T#85/T#93；M#1 补目标或关闭。");

  // Timing-only footers (`Cooked`, `Brewed`, `Thought for 8s, 21 tokens`) extract durationHint
  // and never leak raw English timing text into guardian standby detail
  const timingFooters: ReadonlyArray<[string, string]> = [
    ["Cogitated for 1m 25s · done 3:20 PM", "1m 25s"],
    ["Sautéed for 1m 28s · done 3:19 PM", "1m 28s"],
    ["Cooked for 5s · done 1:41 PM", "5s"],
    ["Brewed for 1m 17s · done 2:32 PM", "1m 17s"],
    ["Thought for 8s, 21 tokens", "8s"],
  ];
  for (const [footer, expectedDuration] of timingFooters) {
    const fromPreview = deriveAgentPresence(
      {
        guardianStatus: "idle",
        nodeOnline: true,
        liveAddress: "mac24/g1",
        role: "guardian",
        activity: "守护终端已就绪，点击直连",
        screenPreview: [footer, "❯ "],
      },
      "zh",
    );
    assert.equal(fromPreview.kind, "idle");
    assert.equal(fromPreview.durationHint, expectedDuration);
    assert.equal(fromPreview.detail, "节点守护正常 · 随时可派活");

    const fromActivity = deriveAgentPresence(
      {
        guardianStatus: "idle",
        nodeOnline: true,
        liveAddress: "n199/g1",
        role: "guardian",
        activity: footer,
        screenPreview: [],
      },
      "zh",
    );
    assert.equal(fromActivity.kind, "idle");
    assert.equal(fromActivity.durationHint, expectedDuration);
    assert.equal(fromActivity.detail, "节点守护正常 · 随时可派活");
  }
});

test("swarm overview deduplicates node guardians, propagates screen_preview, and keeps honest counts", () => {
  assert.equal(SWARM_COMPACT_THRESHOLD, 12);
  assert.equal(effectiveSwarmDensity("auto", 12), "cards");
  assert.equal(effectiveSwarmDensity("auto", 13), "compact");
  assert.equal(effectiveSwarmDensity("auto", 25), "matrix");
  assert.equal(effectiveSwarmDensity("matrix", 5), "matrix");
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
  assert.equal(swarm.find((s) => s.role === "supervisor")?.name, "主控");
});

test("deriveAgentPresence scrubs CLI updater/URL/changelog noise and productizes ops protocol lines", () => {
  // Real @mac24 changelog line completely scrubbed -> clean guardian standby fallback
  const mac24Zh = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "mac24/t8",
      role: "guardian",
      screenPreview: ["code.claude.com/docs/en/changelog for details", "❯ "],
    },
    "zh",
  );
  assert.equal(mac24Zh.kind, "idle");
  assert.equal(mac24Zh.detail, "节点守护正常 · 随时可派活");

  const mac24En = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "mac24/t8",
      role: "guardian",
      screenPreview: ["code.claude.com/docs/en/changelog for details"],
    },
    "en",
  );
  assert.equal(mac24En.detail, "Guardian healthy · ready for tasks");

  // CLI updater / doc / URL lines scrubbed completely
  for (const noisy of [
    "See https://docs.anthropic.com/en/docs/claude-code for details",
    "Update available — run claude update",
    "Run npm install -g @anthropic-ai/claude-code",
    "Run brew upgrade claude-code",
    "What's new in v2.2: release notes",
  ]) {
    const res = deriveAgentPresence(
      {
        guardianStatus: "idle",
        nodeOnline: true,
        liveAddress: "mac24/t8",
        role: "guardian",
        screenPreview: [noisy],
      },
      "zh",
    );
    assert.equal(res.detail, "节点守护正常 · 随时可派活", `expected scrubbed fallback for: ${noisy}`);
  }

  // Internal loop/ops protocol lines productized into calm user-facing copy
  for (const opsLine of [
    "已做：ack 1124 done。无 mutation。",
    "ack 1124 done",
    "Ack'd (1673c03ed, v0.1.1577). Mission #1 active; no action.",
    "无 mutation",
    "no mutation",
    "M#1 active halted=no",
  ]) {
    const zh = deriveAgentPresence(
      {
        guardianStatus: "idle",
        nodeOnline: true,
        liveAddress: "orb/t3v",
        role: "guardian",
        screenPreview: [opsLine],
      },
      "zh",
    );
    assert.equal(zh.detail, "已完成本轮巡检，一切正常", `ZH productize failed for: ${opsLine}`);

    const en = deriveAgentPresence(
      {
        guardianStatus: "idle",
        nodeOnline: true,
        liveAddress: "orb/t3v",
        role: "guardian",
        activity: opsLine,
      },
      "en",
    );
    assert.equal(en.detail, "Latest check complete · all healthy", `EN productize failed for: ${opsLine}`);
  }

  // Meaningful human-readable summaries remain intact while stripping raw `(sha, v0.1.xxxx)` and `claude:` noise
  const humanSummary = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "n252/t1",
      role: "guardian",
      screenPreview: ["claude: 已完成冷启动分包优化 (1673c03ed, v0.1.1577)。"],
    },
    "zh",
  );
  assert.equal(humanSummary.detail, "已完成冷启动分包优化。");
});

test("deriveAgentPresence and deriveNodeGuardians catch 429 API errors, CLI modals, and prefer spawn_engine", () => {
  const api429 = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "orb/t3v",
      role: "guardian",
      screenPreview: [":: API Error: Request rejected (429) · upstream account quota usage limit"],
    },
    "zh",
  );
  assert.equal(api429.kind, "attention");
  assert.equal(api429.verb, "API 故障");

  for (const prose of [
    "Issue #1429 documents the upstream account quota usage limit.",
    "Issue #1429 Too many retries when displaying the quota usage limit",
  ]) {
    const quotaProse = deriveAgentPresence(
      {
        guardianStatus: "idle",
        nodeOnline: true,
        liveAddress: "n252/t1g",
        role: "guardian",
        screenPreview: [prose],
      },
      "zh",
    );
    assert.equal(quotaProse.kind, "idle", prose);
  }

  const codexModal = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "mac24/t4",
      role: "guardian",
      screenPreview: ["enter continue · esc skip"],
    },
    "zh",
  );
  assert.equal(codexModal.kind, "attention");
  assert.equal(codexModal.verb, "等待终端确认");

  const claudeTheme = deriveAgentPresence(
    {
      guardianStatus: "idle",
      nodeOnline: true,
      liveAddress: "n252/t1g",
      role: "guardian",
      screenPreview: ["Syntax theme: Monokai Extended (ctrl+t to disable)"],
    },
    "zh",
  );
  assert.equal(claudeTheme.kind, "attention");
  assert.equal(claudeTheme.verb, "等待终端确认");

  const nodes = [
    {
      name: "n199",
      state: "active",
      cores: 64,
      sampled_ms: 1000,
      guardian: {
        enabled: true,
        state: "idle",
        live: true,
        terminal: "n199/t26",
        engine: "agy",
        model: "model_api/seed-serving-dev-test-20261128",
        screen_preview: ["Syntax theme: Monokai Extended (ctrl+t to disable)"],
      },
    },
  ];
  const pane = {
    address: "n199/t26",
    machine: "n199",
    name: "t26",
    title: "guardian",
    origin: { kind: "spawn_managed", owner_session: "session_guardian_n199", terminal_name: "t26", workspace: null },
    state: { state: "live", pid: 42 },
    agent: "antigravity",
    agent_status: "idle",
    labels: { spawn_role: "node_guardian", spawn_engine: "agy", spawn_model: "model_api/seed-serving-dev-test-20261128" },
    cwd: "/home/tiger",
    argv: [],
    current_activity: "",
    screen_preview: ["Syntax theme: Monokai Extended (ctrl+t to disable)"],
    cols: 120,
    rows: 40,
    turn: 0,
    keep: true,
  };
  const cards = deriveNodeGuardians(nodes as never, [], [pane] as never, "zh");
  assert.equal(cards[0].engineHint, "agy");
  assert.equal(cards[0].status, "attention");
  assert.equal(countSwarmBuckets([], cards).attention, 1);
  assert.equal(countSwarmBuckets([], cards).idle, 0);

  // Live idle pane must NOT shadow backend Jev blocked state (clean preview).
  const idleShadowNodes = [
    {
      ...nodes[0],
      guardian: { ...nodes[0].guardian, state: "blocked", screen_preview: ["ready"] },
    },
  ];
  const idleShadowPane = { ...pane, screen_preview: ["ready"] };
  assert.equal(
    deriveNodeGuardians(idleShadowNodes as never, [], [idleShadowPane] as never, "zh")[0].status,
    "attention",
  );

  // Live blocked pane maps to "attention" (not "recovering").
  const liveBlockedNodes = [
    {
      ...nodes[0],
      guardian: { ...nodes[0].guardian, state: "live", screen_preview: ["ready"] },
    },
  ];
  const liveBlockedPane = { ...pane, agent_status: "blocked", screen_preview: ["ready"] };
  assert.equal(
    deriveNodeGuardians(liveBlockedNodes as never, [], [liveBlockedPane] as never, "zh")[0].status,
    "attention",
  );

  // Fallback live guardian pane whose node is not yet in fleet.nodes promotes preview modal to attention and prefers spawn_engine.
  const orphanPane = {
    ...pane,
    address: "n253/t9g",
    machine: "n253",
    name: "t9g",
    agent: "node",
    agent_status: "idle",
    labels: { spawn_role: "node_guardian", spawn_engine: "codex" },
    screen_preview: ["Update available", "enter continue · esc skip"],
  };
  const orphanCards = deriveNodeGuardians([] as never, [], [orphanPane] as never, "zh");
  assert.equal(orphanCards[0].status, "attention");
  assert.equal(orphanCards[0].engineHint, "codex");
  assert.equal(countSwarmBuckets([], orphanCards).attention, 1);
  assert.equal(countSwarmBuckets([], orphanCards).idle, 0);
});

test("formatEngineLabel normalizes product engine names cleanly", () => {
  assert.equal(formatEngineLabel("claude"), "Claude");
  assert.equal(formatEngineLabel("CLAUDE"), "Claude");
  assert.equal(formatEngineLabel("agy"), "Antigravity");
  assert.equal(formatEngineLabel("codex"), "Codex");
  assert.equal(formatEngineLabel("gemini"), "Gemini");
  assert.equal(formatEngineLabel("customEngine"), "CustomEngine");
  assert.equal(formatEngineLabel(null), null);
  assert.equal(formatEngineLabel("   "), null);
});

test("SwarmOverview renders productized headings, engine labels, and hides raw pane IDs from visible text", async () => {
  const ReactNs = await import("react");
  const React = (ReactNs as { default?: typeof ReactNs }).default ?? ReactNs;
  const { renderToStaticMarkup } = await import("react-dom/server");
  const noop = () => {};

  const nodes = [
    {
      name: "orb",
      state: "live",
      cores: 16,
      sampled_ms: 1000,
      guardian: {
        state: "idle",
        live: true,
        terminal: "orb/t3v",
        engine: "claude",
        activity: "已做：ack 1124 done。无 mutation。",
        screen_preview: ["已做：ack 1124 done。无 mutation。"],
        restarts: 0,
        last_error: null,
        updated_at_ms: 1000,
      },
    },
    {
      name: "mac24",
      state: "live",
      cores: 9,
      sampled_ms: 1000,
      guardian: {
        state: "idle",
        live: true,
        terminal: "mac24/t8m",
        engine: "agy",
        activity: "code.claude.com/docs/en/changelog for details",
        screen_preview: ["code.claude.com/docs/en/changelog for details"],
        restarts: 0,
        last_error: null,
        updated_at_ms: 1000,
      },
    },
    { name: "n199", state: "live", cores: 64, sampled_ms: 1000, guardian: null },
  ] as never;

  const roster = {
    agents: [
      {
        agent: {
          agent_id: "agent_supervisor",
          session_id: "session_supervisor",
          role: "supervisor",
          live: true,
          node: "orb",
          engine: "claude",
          terminal: "orb/t31",
          current_activity: "Ack'd (1673c03ed, v0.1.1577). Mission #1 active; no action.",
          screen_preview: ["Ack'd (1673c03ed, v0.1.1577). Mission #1 active; no action."],
          status: { kind: "idle", since_ms: 900 },
          activity: { last_event_at_ms: 950, tool: null },
        },
        terminal: null,
      },
    ],
    terminals: [],
    agentsRead: { kind: "ready" },
    exitedHidden: 0,
  } as never;

  const baseProps = {
    isReadOnly: false,
    nodes,
    roster,
    rawAgents: [],
    terminalsRead: { kind: "ready" as const },
    statusFilter: "all" as const,
    onStatusFilterChange: noop,
    nodeFilter: "all",
    onNodeFilterChange: noop,
    densityMode: "auto" as const,
    onDensityModeChange: noop,
    query: "",
    onQueryChange: noop,
    showExternal: false,
    onShowExternalChange: noop,
    showExited: false,
    onShowExitedChange: noop,
    summoningNode: null,
    summonError: null,
    onDismissSummonError: noop,
    onSummonGuardian: noop,
    onSelectTerminal: noop,
    onOpenAgent: noop,
  };

  const zhHtml = renderToStaticMarkup(React.createElement(SwarmOverview, { ...baseProps, locale: "zh" }));
  const zhVisibleText = zhHtml.replace(/<[^>]+>/g, " ");
  for (const expected of [
    "节点守护",
    "协作代理",
    "Claude",
    "Antigravity",
    "16 核",
    "9 核",
    "64 核",
    "打开终端 ↗",
    "唤醒上岗 ↗",
    "主控",
    "已完成本轮巡检，一切正常",
    "节点守护正常 · 随时可派活",
  ]) {
    assert.ok(zhVisibleText.includes(expected), `ZH visible text missing: ${expected}`);
  }
  assert.ok(!zhVisibleText.includes("其他会话 (0)") && !zhVisibleText.includes("历史记录 (0)"), "zero-count toggles should stay hidden");
  for (const forbidden of [
    "NODE GUARDIANS",
    "ACTIVE SWARM",
    "Supervisor 总管",
    "外部进程",
    "历史已退出",
    "changelog",
    "code.claude.com",
    "ack 1124",
    "mutation",
    "1673c03ed",
    "t3v",
    "t8m",
    "t31",
    "@orb",
    "@mac24",
  ]) {
    assert.ok(!zhVisibleText.includes(forbidden), `ZH visible text leaked raw token: ${forbidden}`);
  }
  // Raw addresses remain available in data attributes and tooltips for power users & tests
  assert.ok(zhHtml.includes('data-agent-row-address="orb/t3v"'));
  assert.ok(zhHtml.includes('data-agent-row-address="mac24/t8m"'));
  assert.ok(zhHtml.includes('data-agent-row-address="orb/t31"'));

  const enHtml = renderToStaticMarkup(React.createElement(SwarmOverview, { ...baseProps, locale: "en" }));
  const enVisibleText = enHtml.replace(/<[^>]+>/g, " ");
  for (const expected of [
    "Node Guardians",
    "Active Agents",
    "16 cores",
    "9 cores",
    "64 cores",
    "Open Terminal ↗",
    "Wake Up ↗",
    "Latest check complete · all healthy",
    "Guardian healthy · ready for tasks",
  ]) {
    assert.ok(enVisibleText.includes(expected), `EN visible text missing: ${expected}`);
  }
  assert.ok(!enVisibleText.includes("Other (0)") && !enVisibleText.includes("History (0)"), "zero-count toggles should stay hidden in EN");
});

test("fetchAgentsWithFetch sends Cache-Control: max-age=1 on reads for server coalescing", async () => {
  const seenHeaders: Array<Record<string, string>> = [];
  const fakeFetch = async (_url: string, init?: RequestInit) => {
    seenHeaders.push((init?.headers ?? {}) as Record<string, string>);
    return new Response(JSON.stringify({ agents: [], count: 0 }), {
      status: 200,
      headers: { ETag: 'W/"a1"' },
    });
  };
  const r1 = await fetchAgentsWithFetch(fakeFetch, {}, false);
  assert.equal(r1.ok, true);
  assert.equal(seenHeaders[0]["Cache-Control"], "max-age=1");
  const r2 = await fetchAgentsWithFetch(fakeFetch, {}, false, { bypassEtag: true });
  assert.equal(r2.ok, true);
  assert.equal(seenHeaders[1]["Cache-Control"], "no-cache");
});

test("host agents share status, search and node filters without counting shells or queued work", () => {
  const host = {
    address: "n252/proc-42", machine: "n252", name: "proc-42", title: "Review build",
    origin: { kind: "external" }, state: { state: "live", pid: 42 },
    agent: "codex", agent_status: "working", labels: { "spawn.control": "observe_only", "spawn.source": "t3_code" },
    cwd: "/work/core", argv: [], current_activity: "cargo test", cols: 80, rows: 24, turn: 0, keep: false,
  };
  const agent = { agent_id: "agent_worker_7", session_id: "session_worker_7", activity: {}, status: { kind: "queued" } };
  const items = deriveActiveSwarm([{ agent, terminal: null }] as never, [
    host, host,
    { ...host, address: "n252/proc-43", agent_status: "unknown" },
    { ...host, address: "n252/proc-44", agent_status: "blocked" },
    { ...host, address: "n252/shell", agent: null, labels: {} },
    { ...host, address: "n252/gone", state: { state: "exited" } },
  ] as never, "zh");
  assert.deepEqual(countSwarmBuckets(items), { all: 4, attention: 1, working: 1, queued: 1, unknown: 1, idle: 0, error: 0 });
  const [running] = filterSwarmItems(items, "working", "n252", "T3 Code");
  assert.equal(running.name, "Review build");
  assert.equal(running.interactive, false);
  assert.equal(running.sessionId, null);
  assert.equal(filterSwarmItems(items, "working", "all", "").length, 1);
  assert.equal(filterSwarmItems(items, "unknown", "n252", "core").length, 1);
  assert.equal(deriveAgentPresence({ bucket: "unknown", activity: "cargo test" }, "zh").verb, "状态未知");
  assert.equal(deriveAgentPresence({ bucket: "queued", activity: "cargo test" }, "zh").verb, "排队中");
  assert.equal(deriveAgentPresence({ bucket: "idle", activity: "tool: Bash (cargo test)" }, "zh").kind, "idle");
  for (const [kind, state, expected] of [["idle", "working", "working"], ["working", "blocked", "attention"], ["needs_owner", "working", "attention"]]) {
    const status = kind === "needs_owner" ? { kind, ask: { what: "permission", summary: "approve deploy" } } : { kind };
    const entry = { agent: { ...agent, status }, terminal: { ...host, agent_status: state } };
    assert.equal(deriveActiveSwarm([entry] as never, [], "zh")[0].bucket, expected);
  }
  const archive = "#/sessions?tab=archive&node=n252&source=t3_code";
  assert.equal(hashFor(routeFromHash(archive), archive), archive);
});

test("t3_code carrier reports interactive T3 Code badge and is not forced observe-only", () => {
  const t3Term = {
    address: "n252/proc-abc123def4567890abcd",
    machine: "n252",
    name: "proc-abc123def4567890abcd",
    title: "T3 · Integrate WS",
    origin: { kind: "external" },
    state: { state: "live", pid: 42 },
    agent: "codex",
    agent_status: "idle",
    labels: {
      "spawn.control": "interactive",
      "spawn.source": "t3_code",
      "spawn.carrier": "t3_code",
    },
    cwd: "/work/spawn",
    argv: [],
    current_activity: "",
    cols: 120,
    rows: 40,
    turn: 0,
    keep: false,
  };
  assert.equal(isObserveOnlyTerminal(t3Term as never), false);
  assert.equal(terminalCarrierLabel(t3Term as never, "zh"), "T3 Code");
  assert.equal(terminalCarrierLabel(t3Term as never, "en"), "T3 Code");
  const badge = terminalControlBadge(t3Term as never, "zh");
  assert.equal(badge.label, "T3 Code");
  assert.equal(badge.tone, "success");
});

test("postAgentSendText and postAgentInterrupt post canonical TuiAction payloads", async () => {
  const { postAgentSendText, postAgentInterrupt } = await import("../src/globalAgents.ts");
  const origFetch = globalThis.fetch;
  const calls: Array<{ url: string; method?: string; body?: unknown }> = [];
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    calls.push({
      url: String(input),
      method: init?.method,
      body: typeof init?.body === "string" ? JSON.parse(init.body) : null,
    });
    return new Response(JSON.stringify({ ok: true, outcome: "stopped" }), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });
  }) as typeof fetch;
  try {
    const r1 = await postAgentSendText("n252/proc-abc123", "继续推进");
    assert.equal(r1.ok, true);
    const r2 = await postAgentInterrupt("n252/proc-abc123");
    assert.equal(r2.ok, true);
    assert.equal(calls.length, 2);
    assert.equal(calls[0].url, "/api/agents/n252%2Fproc-abc123/action");
    assert.equal(calls[0].method, "POST");
    assert.deepEqual(calls[0].body, { action: "send_text", text: "继续推进" });
    assert.equal(calls[1].url, "/api/agents/n252%2Fproc-abc123/action");
    assert.deepEqual(calls[1].body, { action: "interrupt" });
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("parseT3Projection, postAgentRespondRequest, and T3ThreadPanel SSR contracts", async () => {
  const { parseT3Projection } = await import("../src/agent-runtime/validators.ts");
  const { postAgentRespondRequest } = await import("../src/globalAgents.ts");
  const { T3TimelineView, T3PendingRequestsBar } = await import("../src/components/agents/T3ThreadPanel.tsx");
  const { createElement } = await import("react");
  const { renderToStaticMarkup } = await import("react-dom/server");

  assert.equal(parseT3Projection(null), null);
  assert.equal(parseT3Projection("not-json"), null);

  const proj = parseT3Projection(JSON.stringify({
    title: "T3 Phase 2",
    status: "waiting",
    model: "ano/gemini-4-neon",
    messages: [
      { id: "m1", role: "user", text: "请审批并继续" },
      { id: "m2", role: "assistant", text: "等待确认权限", streaming: true },
    ],
    pending_requests: [
      {
        id: "req-1",
        kind: "command",
        prompt: "Allow git push?",
        reason: "Push PR",
        options: [{ decision: "accept", label: "Allow once" }, { decision: "decline", label: "Deny" }],
      },
      {
        id: "req-2",
        kind: "user_input",
        questions: [{
          id: "q1",
          header: "Deploy",
          question: "Roll out now?",
          options: [{ label: "Yes", description: "Immediate" }],
          allow_custom_answer: true,
        }],
      },
    ],
  }));
  assert.ok(proj);
  assert.equal(proj.messages.length, 2);
  assert.equal(proj.pending_requests.length, 2);

  const timelineHtml = renderToStaticMarkup(createElement(T3TimelineView, { projection: proj, locale: "zh" }));
  assert.ok(timelineHtml.includes("t3-thread-timeline"));
  assert.ok(timelineHtml.includes("请审批并继续"));
  assert.ok(timelineHtml.includes("输出中"));

  const reqHtml = renderToStaticMarkup(createElement(T3PendingRequestsBar, {
    requests: proj.pending_requests,
    locale: "zh",
    onRespond: async () => null,
  }));
  assert.ok(reqHtml.includes("Allow git push?"));
  assert.ok(reqHtml.includes("Roll out now?"));
  assert.ok(reqHtml.includes("t3-decision-accept"));
  assert.ok(reqHtml.includes("t3-request-submit"));

  const origFetch = globalThis.fetch;
  const calls: Array<{ url: string; body?: unknown }> = [];
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    calls.push({ url: String(input), body: typeof init?.body === "string" ? JSON.parse(init.body) : null });
    return new Response(JSON.stringify({ ok: true, outcome: "responded" }), { status: 200 });
  }) as typeof fetch;
  try {
    const r = await postAgentRespondRequest("n252/proc-abc123", {
      request_id: "req-1",
      decision: "accept",
      feedback: "ok",
    });
    assert.equal(r.ok, true);
    assert.equal(calls[0].url, "/api/agents/n252%2Fproc-abc123/action");
    assert.deepEqual(calls[0].body, {
      action: "respond_request",
      request_id: "req-1",
      decision: "accept",
      feedback: "ok",
    });
  } finally {
    globalThis.fetch = origFetch;
  }

  // Regression: reduceSnapshot must update state when only t3_json changes (same guard/plain_lines).
  const { reduceSnapshot } = await import("../src/agent-runtime/snapshot.ts");
  const baseSnap = {
    address: "n252/proc-abc123",
    cols: 120,
    rows: 40,
    live_state: { state: "live" as const, pid: 1 },
    title: "T3",
    fidelity: { fidelity: "plain_text_only" as const, read_mode: { mode: "other" as const, detail: "t3_code" }, complete: true },
    plain_lines: ["line1"],
    agent: "agy",
    agent_status: "blocked" as const,
    blocker_visible: true,
    choices: [],
    t3_json: JSON.stringify({ messages: [], pending_requests: [{ id: "req-1", kind: "command" }] }),
    guard: "0x0123456789abcdef",
  };
  const s1 = reduceSnapshot({ kind: "idle" }, { type: "fetch_succeeded", address: baseSnap.address, snapshot: baseSnap as never, nowMs: 1000 });
  const nextSnap = { ...baseSnap, t3_json: JSON.stringify({ messages: [], pending_requests: [] }) };
  const s2 = reduceSnapshot(s1, { type: "fetch_succeeded", address: baseSnap.address, snapshot: nextSnap as never, nowMs: 1500 });
  assert.equal(s2.kind, "ready");
  if (s2.kind === "ready") {
    assert.equal(s2.snapshot.t3_json, nextSnap.t3_json);
  }
});

test("Markdown upgrades: code toolbar, diff coloring, alerts, nested/task lists, pipe-safe tables, inline chips & XSS", async () => {
  const { Markdown } = await import("../src/components/missions/Markdown.tsx");
  const { createElement } = await import("react");
  const { renderToStaticMarkup } = await import("react-dom/server");

  const md = [
    "> [!WARNING]",
    "> Watch **carefully** at `web/src/components/agents/T3ThreadPanel.tsx:42`",
    "",
    "> Nested quote",
    "> - quoted item",
    "",
    "- [x] Done task",
    "  - Nested child",
    "- [ ] Open task with ~~strike~~ and ``code with `tick` ``",
    "",
    "Paragraph before rule",
    "---",
    "",
    "| Expr | Escaped |",
    "| --- | --- |",
    "| `a | b` | left \\| right |",
    "",
    "```diff",
    "@@ -1,2 +1,2 @@",
    "-old line",
    "+new line",
    "```",
    "",
    "[evil](javascript:alert(1)) ![bad](data:text/html,<script>)",
  ].join("\n");

  const html = renderToStaticMarkup(createElement(Markdown, { source: md, wide: true }));
  assert.ok(!html.includes("max-w-[65ch]"), "wide=true removes 65ch cap");
  assert.ok(html.includes('data-md-alert="WARNING"'));
  assert.ok(html.includes("border-l-warning"));
  assert.ok(html.includes("web/src/components/agents/T3ThreadPanel.tsx:42"));
  assert.ok(html.includes("<del"));
  assert.ok(html.includes("code with `tick`"));
  assert.ok(html.includes("Done task") && html.includes("Nested child") && html.includes("Open task"));
  assert.ok(html.includes("<hr"));
  assert.ok(html.includes("a | b") && html.includes("left | right"));
  assert.ok(html.includes("bg-ok-tint/30") && html.includes("bg-fail-tint/30") && html.includes("text-info"));
  assert.ok(html.includes(">diff<"));
  assert.doesNotMatch(html, /(?:href|src)="(?:javascript|data):/);

  const narrowHtml = renderToStaticMarkup(createElement(Markdown, { source: "Plain paragraph" }));
  assert.ok(narrowHtml.includes("max-w-[65ch]"), "default wide=false keeps 65ch cap");
});

test("parseT3Projection V2/V1 compat, T3TimelineView rich SSR, and localized T3PendingRequestsBar", async () => {
  const { parseT3Projection } = await import("../src/agent-runtime/validators.ts");
  const { T3TimelineView, T3PendingRequestsBar } = await import("../src/components/agents/T3ThreadPanel.tsx");
  const { createElement } = await import("react");
  const { renderToStaticMarkup } = await import("react-dom/server");

  const v1 = parseT3Projection(JSON.stringify({ title: "V1", messages: [{ role: "user", text: "hi" }] }));
  assert.ok(v1 && v1.messages.length === 1 && v1.work_items === undefined && v1.plans === undefined);
  const attachOnly = parseT3Projection(JSON.stringify({
    schema_version: 2,
    messages: [{ id: "m-att", role: "user", text: "", attachments: [{ name: "only.md", kind: "file" }] }, { role: "user", text: "  " }],
  }));
  assert.equal(attachOnly?.messages.length, 1);
  assert.equal(attachOnly?.messages[0]?.attachments?.[0]?.name, "only.md");

  const v2 = parseT3Projection(JSON.stringify({
    schema_version: 2, status: "working", model: "claude-opus-4-6", branch: "feat/t3-panel",
    worktree_path: "/data01/wt", runtime_mode: "full-access", interaction_mode: "plan",
    live_activity: "Running checks", active_run_started_at: "2026-12-26T16:00:00Z", omitted_messages: 4,
    messages: [
      { id: "u1", run_id: "r1", role: "user", text: "Upgrade chat", created_at: "2026-12-26T16:00:00Z", attachments: [{ name: "spec.md" }] },
      { id: "a1", run_id: "r1", role: "assistant", text: "## Summary\nUpdated `T3ThreadPanel.tsx:10`.", updated_at: "2026-12-26T16:01:00Z" },
    ],
    work_items: [
      { id: "w1", run_id: "r1", type: "file_change", status: "completed", file_path: "a.tsx", additions: 20, deletions: 4 },
      { id: "w2", run_id: "r1", type: "command_execution", status: "completed", command: "npm test", exit_code: 0, detail: "ok" },
      { id: "w3", run_id: "r2", type: "command_execution", status: "running", title: "Running checks" },
    ],
    plans: [
      { id: "p1", run_id: "r1", kind: "proposed_plan", status: "ready", title: "Rollout Plan", markdown: "1. Build\n2. Ship" },
      { id: "p2", run_id: "r1", kind: "todo_list", title: "Checklist", steps: [{ id: "s1", text: "Parse V2", status: "completed" }, { id: "s2", text: "Ship", status: "in_progress" }] },
    ],
    turn_diffs: [{ run_id: "r1", files_count: 2, additions: 42, deletions: 7, files: [{ path: "Markdown.tsx", additions: 30, deletions: 5 }] }],
    pending_requests: [
      { id: "req-default", kind: "command", prompt: "Run `git status`?" },
      { id: "req-multi", kind: "user_input", questions: [{ id: "q1", question: "Select targets", multi_select: true, allow_custom_answer: true, options: [{ label: "Web" }, { label: "CLI" }] }] },
    ],
  }));
  assert.ok(v2 && v2.schema_version === 2 && v2.branch === "feat/t3-panel" && v2.work_items?.length === 3 && v2.plans?.length === 2 && v2.turn_diffs?.length === 1);
  const html = renderToStaticMarkup(createElement(T3TimelineView, { projection: v2, locale: "zh", optimisticMessage: "Follow-up" }));
  for (const s of ["t3-thread-timeline", "已省略较早的 4 条消息", "feat/t3-panel", "spec.md", "已完成 2 步 · 展开过程", "Running checks", "Rollout Plan", "1/2", "+42", "-7", "Follow-up", "发送中…"]) {
    assert.ok(html.includes(s), `missing timeline token: ${s}`);
  }
  const zhReq = renderToStaticMarkup(createElement(T3PendingRequestsBar, { requests: v2.pending_requests, locale: "zh", onRespond: async () => null }));
  assert.ok(!zhReq.includes("t3-decision-") && zhReq.includes("t3-approval-readonly-notice") && zhReq.includes("git status") && zhReq.includes("Select targets") && zhReq.includes("t3-request-submit"));
  const enReq = renderToStaticMarkup(createElement(T3PendingRequestsBar, { requests: [v2.pending_requests[0]], locale: "en", onRespond: async () => null }));
  assert.ok(!enReq.includes("<button") && !enReq.includes("t3-decision-") && enReq.includes("t3-approval-readonly-notice") && enReq.includes("Read-only"));
});

test("T3PendingRequestsBar honest empty-options read-only, multi-select state isolation, Expand-Contract payload, and 7-state agent_phase", async () => {
  const { AGENT_PHASES, parseDiscoveredTerminal, parseT3Projection, parseTuiSnapshot, supportsMultiSelectAnswers } = await import("../src/agent-runtime/validators.ts");
  const { reduceSnapshot } = await import("../src/agent-runtime/snapshot.ts");
  const { postAgentRespondRequest, sanitizeAgentsListForCache } = await import("../src/globalAgents.ts");
  const { agentPhasePill, terminalStatusPill } = await import("../src/components/agents/agentConsoleHelpers.ts");
  const { T3PendingRequestsBar, T3TimelineView, serializeQuestionAnswers, toggleQuestionOption, updateQuestionCustomText } = await import("../src/components/agents/T3ThreadPanel.tsx");
  const { createElement } = await import("react");
  const { renderToStaticMarkup } = await import("react-dom/server");

  // 1. Empty approval options render ZERO buttons + honest read-only notice; explicit options keep buttons.
  const emptyHtml = renderToStaticMarkup(createElement(T3PendingRequestsBar, {
    requests: [{ id: "req-empty", kind: "command", prompt: "Run `rm -rf`?", options: [], questions: [] }],
    locale: "zh", onRespond: async () => null,
  }));
  assert.ok(emptyHtml.includes("Run ") && emptyHtml.includes("rm -rf") && emptyHtml.includes("t3-approval-readonly-notice"));
  assert.ok(!emptyHtml.includes("<button") && !emptyHtml.includes("t3-decision-") && !emptyHtml.includes("允许一次") && !emptyHtml.includes("Allow once"));

  const explicitHtml = renderToStaticMarkup(createElement(T3PendingRequestsBar, {
    requests: [{ id: "req-explicit", kind: "command", prompt: "Approve deploy?", options: [{ decision: "accept", label: "Ship it" }], questions: [] }],
    locale: "en", onRespond: async () => null,
  }));
  assert.ok(explicitHtml.includes("t3-decision-accept") && explicitHtml.includes("Ship it") && !explicitHtml.includes("t3-approval-readonly-notice"));

  // 2. QuestionBlock multi-select isolates embedded newlines and negotiates string[] vs legacy \n join.
  const questions = [
    { id: "q_multi", question: "Pick targets", multi_select: true, allow_custom_answer: true, options: [{ label: "Web", value: "web\nfrontend" }, { label: "CLI", value: "cli\nbackend" }] },
    { id: "q_single", question: "Environment", multi_select: false, options: [{ label: "Prod", value: "prod" }] },
  ];
  let multiDraft = toggleQuestionOption({ selected: [], customText: "" }, "web\nfrontend", true);
  multiDraft = updateQuestionCustomText(toggleQuestionOption(multiDraft, "cli\nbackend", true), "custom\nnote", true);
  assert.deepEqual(multiDraft, { selected: ["web\nfrontend", "cli\nbackend"], customText: "custom\nnote" });
  assert.deepEqual(toggleQuestionOption(multiDraft, "web\nfrontend", true), { selected: ["cli\nbackend"], customText: "custom\nnote" });

  const drafts = { q_multi: multiDraft, q_single: toggleQuestionOption({ selected: [], customText: "" }, "prod", false) };
  assert.deepEqual(serializeQuestionAnswers(questions, drafts, true), { q_multi: ["web\nfrontend", "cli\nbackend", "custom\nnote"], q_single: "prod" });
  assert.deepEqual(serializeQuestionAnswers(questions, drafts, false), { q_multi: "web\nfrontend\ncli\nbackend\ncustom\nnote", q_single: "prod" });

  const projLegacy = parseT3Projection(JSON.stringify({ messages: [] }));
  assert.equal(supportsMultiSelectAnswers(parseT3Projection(JSON.stringify({ capabilities: ["multi_select_answers"], messages: [] })), null), true);
  assert.equal(supportsMultiSelectAnswers(parseT3Projection(JSON.stringify({ capabilities: { multi_select_answers: true }, messages: [] })), null), true);
  assert.equal(supportsMultiSelectAnswers(projLegacy, null), false);
  assert.equal(supportsMultiSelectAnswers(projLegacy, { labels: { "spawn.capabilities": "agent_phase, multi_select_answers" } }), true);
  assert.equal(supportsMultiSelectAnswers(projLegacy, { labels: { "spawn.capability.multi_select_answers": "true" } }), true);

  const origFetch = globalThis.fetch;
  const sentBodies: unknown[] = [];
  globalThis.fetch = (async (_i: RequestInfo | URL, init?: RequestInit) => {
    sentBodies.push(typeof init?.body === "string" ? JSON.parse(init.body) : null);
    return new Response(JSON.stringify({ ok: true, outcome: "responded" }), { status: 200 });
  }) as typeof fetch;
  try {
    const res = await postAgentRespondRequest("n252/proc-abc", { request_id: "req-multi", answers: { q_multi: ["web\nfrontend", "cli\nbackend"], q_single: "prod" } });
    assert.equal(res.ok, true);
    assert.deepEqual(sentBodies[0], { action: "respond_request", request_id: "req-multi", answers: { q_multi: ["web\nfrontend", "cli\nbackend"], q_single: "prod" } });
  } finally { globalThis.fetch = origFetch; }

  // 3. 7-state agent_phase parsing, distinct badges, cache redaction, timeline badge, and snapshot transitions.
  const baseTerminal = { address: "n252/t1", machine: "n252", name: "t1", origin: { kind: "external" }, state: { state: "live", pid: 7 }, cwd: "/ws", title: "T3", argv: ["t3"], labels: { "spawn.carrier": "t3_code" }, cols: 80, rows: 24, agent: "claude", agent_status: "blocked", turn: 1, keep: false };
  const legacyTerm = parseDiscoveredTerminal(baseTerminal, "legacy");
  assert.equal(legacyTerm.agent_phase, undefined);
  assert.equal(terminalStatusPill(legacyTerm, "en").label, "Needs input");
  for (const phase of AGENT_PHASES) {
    const parsed = parseDiscoveredTerminal({ ...baseTerminal, agent_phase: phase }, `term_${phase}`);
    assert.equal(parsed.agent_phase, phase);
    assert.equal(terminalStatusPill(parsed, "en").label, agentPhasePill(phase, "en").label);
  }
  assert.throws(() => parseDiscoveredTerminal({ ...baseTerminal, agent_phase: "bogus" }, "bad_phase"));
  for (const [phase, status, zhLabel] of [["waiting_approval", "blocked", "等待审批"], ["waiting_input", "blocked", "等待输入"], ["rate_limited", "blocked", "已限流"], ["error", "unknown", "执行异常"]] as const) {
    assert.equal(terminalStatusPill({ state: { state: "live", pid: 1 }, agent_status: status, agent_phase: phase }, "zh").label, zhLabel);
  }
  assert.equal(terminalStatusPill({ state: { state: "live", pid: 1 }, agent_status: "unknown", agent_phase: "error" }, "en").tone, "danger");

  const cached = sanitizeAgentsListForCache({ count: 1, agents: [parseDiscoveredTerminal({ ...baseTerminal, agent_phase: "rate_limited", labels: { "spawn.carrier": "t3_code", "spawn.capabilities": "multi_select_answers" } }, "p")] });
  assert.equal(cached.agents[0]?.agent_phase, "rate_limited");
  assert.equal(cached.agents[0]?.labels["spawn.capabilities"], "multi_select_answers");

  const phaseProj = parseT3Projection(JSON.stringify({ agent_phase: "waiting_approval", status: "blocked", messages: [] }));
  assert.equal(phaseProj?.agent_phase, "waiting_approval");
  const phaseHtml = renderToStaticMarkup(createElement(T3TimelineView, { projection: phaseProj!, locale: "zh" }));
  assert.ok(phaseHtml.includes('data-agent-phase="waiting_approval"') && phaseHtml.includes("等待审批"));

  const baseSnap = { address: "n252/t1", cols: 80, rows: 24, live_state: { state: "live", pid: 1 }, title: "T3", fidelity: { fidelity: "plain_text_only", read_mode: { mode: "screen" }, complete: true }, plain_lines: ["line"], agent: "claude", agent_status: "blocked", blocker_visible: true, choices: [], guard: "0x0123456789abcdef" };
  assert.equal(parseTuiSnapshot(baseSnap).agent_phase, null);
  const snapA = parseTuiSnapshot({ ...baseSnap, agent_phase: "waiting_approval" });
  const snapB = parseTuiSnapshot({ ...baseSnap, agent_phase: "rate_limited" });
  assert.equal(snapA.agent_phase, "waiting_approval");
  assert.throws(() => parseTuiSnapshot({ ...baseSnap, agent_phase: "invalid_phase" }));
  const r2 = reduceSnapshot(reduceSnapshot({ kind: "idle" }, { type: "fetch_succeeded", address: "n252/t1", snapshot: snapA, nowMs: 1000 }), { type: "fetch_succeeded", address: "n252/t1", snapshot: snapB, nowMs: 1500 });
  assert.equal(r2.kind, "ready");
  if (r2.kind === "ready") assert.equal(r2.snapshot.agent_phase, "rate_limited");
});

test("T3 timeline ordering, synthetic system events, live work split, optimistic dedup & unified status", async () => {
  const { buildT3TimelineEntries, deriveT3StatusState, parseT3Projection } = await import("../src/agent-runtime/validators.ts");
  const { T3TimelineView, isOptimisticPending, localizeT3Mode, localizeT3Status } = await import("../src/components/agents/T3ThreadPanel.tsx");
  const { createElement } = await import("react");
  const { renderToStaticMarkup } = await import("react-dom/server");

  // Exact live T3 scrambled pattern: assistant replies returned before user/system prompts!
  const scrambled = parseT3Projection(JSON.stringify({
    schema_version: 2,
    status: "running",
    active_run_id: "r:ordinal:2",
    running_subagent_count: 1,
    pending_background_tasks: 0,
    runtime_mode: "full-access",
    interaction_mode: "default",
    messages: [
      { id: "a1", run_id: "r:ordinal:1", role: "assistant", text: "First reply", created_at: "2026-12-28T06:57:31Z" },
      { id: "a2", run_id: "r:ordinal:2", role: "assistant", text: "Interim reply", created_at: "2026-12-28T06:59:25Z" },
      { id: "u1", run_id: "r:ordinal:1", role: "user", text: "First human prompt", created_at: "2026-12-28T06:53:12Z" },
      { id: "n2", run_id: "r:ordinal:2", role: "system", kind: "delegated_completion", title: "Worker done", text: "Huge dump\nline 2", created_at: "2026-12-28T06:59:03Z" },
      { id: "message:pr-watch:060abf2f-5644-4803-a112-d586e54a537b", run_id: "r:ordinal:2", role: "system", kind: "notification", title: "PR watch", text: "PR updated", created_at: "2026-12-28T06:59:04Z" },
      { id: "message:thread:mcp%3Alaunch%3Aabc:ordinal:9:f1d7", run_id: "r:ordinal:2", role: "system", kind: "delegated_completion", title: "Delegated task node:delegated-task:command%3Amcp%3A182e%3Averify (Tier A Vote (", text: "Delegated task node:delegated-task:command%3Amcp%3A182e%3Averify (Tier A Vote (Seed Dev) for PR #1828 (#1644 nested checkout)) in child thread thread:x [completed]:\nOK", created_at: "2026-12-28T06:59:05Z" },
    ],
    work_items: [
      { id: "n2", run_id: "r:ordinal:2", type: "notification", status: "completed", title: "Duplicate notice", started_at: "2026-12-28T06:59:03Z" },
      { id: "turn-item:message:message%3Apr-watch%3A060abf2f-5644-4803-a112-d586e54a537b", run_id: "r:ordinal:2", type: "notification", status: "completed", title: "Duplicate PR notice", started_at: "2026-12-28T06:59:04Z" },
      { id: "turn-item:message:message%3Athread%3Amcp%253Alaunch%253Aabc%3Aordinal%3A9%3Af1d7", run_id: "r:ordinal:2", type: "notification", status: "completed", title: "Duplicate nested notice", started_at: "2026-12-28T06:59:05Z" },
      { id: "w-pre", run_id: "r:ordinal:2", type: "dynamic_tool", status: "completed", title: "Read file", started_at: "2026-12-28T06:59:07Z" },
      { id: "w-post", run_id: "r:ordinal:2", type: "command_execution", status: "running", title: "Running e2e", started_at: "2026-12-28T06:59:55Z" },
    ],
  }));
  assert.ok(scrambled);
  const entries = buildT3TimelineEntries(scrambled, true);
  assert.deepEqual(
    entries.map((e) => e.kind === "message" ? `msg:${e.message.id}` : e.kind === "work_group" ? `work:${e.items.map((w) => w.id).join(",")}:${e.active}` : e.kind),
    ["msg:u1", "msg:a1", "msg:n2", "msg:message:pr-watch:060abf2f-5644-4803-a112-d586e54a537b", "msg:message:thread:mcp%3Alaunch%3Aabc:ordinal:9:f1d7", "work:w-pre:false", "msg:a2", "work:w-post:true"],
  );

  // Optimistic message dedup: cleared when matching earlier user message OR truncated prefix OR newer assistant reply.
  assert.equal(isOptimisticPending({ text: "First  human\nprompt", sentAtMs: Date.parse("2026-12-28T06:53:10Z") }, scrambled.messages), null);
  assert.equal(isOptimisticPending({ text: "Brand new", sentAtMs: Date.parse("2026-12-28T06:58:00Z") }, scrambled.messages), null);
  assert.equal(isOptimisticPending({ text: "Brand new", sentAtMs: Date.parse("2026-12-28T07:05:00Z") }, scrambled.messages), "Brand new");
  const longText = "x".repeat(250);
  assert.equal(isOptimisticPending(longText, [{ role: "user", text: longText.slice(0, 210) + "…" }]), null);

  // Unified status derivation: projection beats stale summary; subagents/bg tasks keep working.
  assert.equal(deriveT3StatusState({ messages: [], pending_requests: [], status: "idle" }, "working", "working").kind, "idle");
  assert.equal(deriveT3StatusState({ messages: [], pending_requests: [], status: "completed", running_subagent_count: 2 }, "idle", "idle").kind, "working");
  assert.equal(deriveT3StatusState({ messages: [], pending_requests: [], status: "completed", pending_background_tasks: 1 }, "idle", "idle").kind, "working");
  assert.equal(deriveT3StatusState({ messages: [], pending_requests: [], status: "waiting" }, "idle", "idle").kind, "working");
  assert.equal(deriveT3StatusState({ messages: [], pending_requests: [{ id: "r1", kind: "command", options: [], questions: [] }], status: "running" }, "working", "working").kind, "waiting_input");
  assert.equal(deriveT3StatusState({ messages: [], pending_requests: [], status: "failed" }, "idle", "idle").kind, "failed");
  assert.equal(localizeT3Mode("full-access", "zh"), "完全权限");
  assert.equal(localizeT3Status("running", "zh"), "运行中");

  const html = renderToStaticMarkup(createElement(T3TimelineView, {
    projection: scrambled,
    locale: "zh",
    showMetaBar: false,
    optimisticMessage: { text: "First human prompt", sentAtMs: Date.parse("2026-12-28T06:53:10Z") },
  }));
  assert.ok(html.includes("子任务回报") && html.includes("Worker done"));
  assert.ok(html.includes("Tier A Vote (Seed Dev) for PR #1828 (#1644 nested checkout)"), "nested parens must be preserved");
  assert.ok(!html.includes("Duplicate PR notice") && !html.includes("Duplicate nested notice"));
  assert.ok(!html.includes("data-t3-optimistic=\"true\""), "ghost optimistic bubble must be suppressed");
  assert.ok(!html.includes("full-access") && !html.includes("Duplicate notice"));
  assert.ok(html.indexOf("First human prompt") < html.indexOf("First reply"));
  assert.ok(html.indexOf("First reply") < html.indexOf("Interim reply"));
  assert.ok(html.indexOf("Interim reply") < html.indexOf("Running e2e"));
  const { readFileSync } = await import("node:fs");
  const panelSrc = readFileSync(new URL("../src/components/agents/T3ThreadPanel.tsx", import.meta.url), "utf8");
  assert.ok(panelSrc.includes("sp-touch-hit mt-1.5 inline-flex h-6"), "FoldableMarkdown button needs 44px touch hit-slop");
  assert.ok(panelSrc.includes("sp-touch-hit flex min-h-7 w-full min-w-0 items-center gap-2 px-2 py-1 text-left text-caption"), "WorkItemRow button needs 44px touch hit-slop");
});

test("sanitizeAgentsListForCache preserves only T3 carrier/source labels and isT3CodeTerminal detects them", async () => {
  const { isT3CodeTerminal } = await import("../src/components/agents/agentConsoleHelpers.ts");
  const { sanitizeAgentsListForCache } = await import("../src/globalAgents.ts");
  const cached = sanitizeAgentsListForCache({
    count: 2,
    agents: [
      {
        address: "n252/t3-1", machine: "n252", name: "t3-1", origin: { kind: "external" },
        state: { state: "live", pid: 1 }, cwd: "/secret", title: "Secret", argv: ["t3"],
        labels: { "spawn.carrier": "t3_code", "spawn.source": "t3_code", secret_key: "drop" },
        cols: 120, rows: 40, agent: "codex", agent_status: "idle", turn: 1, keep: false,
      },
      {
        address: "n252/pty-1", machine: "n252", name: "pty-1", origin: { kind: "external" },
        state: { state: "live", pid: 2 }, cwd: "/w", title: "Shell", argv: ["bash"],
        labels: { "spawn.carrier": "pty", secret_key: "drop" },
        cols: 120, rows: 40, agent: "claude", agent_status: "idle", turn: 1, keep: false,
      },
    ],
  });
  assert.equal(isT3CodeTerminal(cached.agents[0]), true);
  assert.deepEqual(cached.agents[0].labels, { "spawn.carrier": "t3_code", "spawn.source": "t3_code" });
  assert.equal(cached.agents[0].title, "");
  assert.equal(cached.agents[0].cwd, "");
  assert.equal(isT3CodeTerminal(cached.agents[1]), false);
  assert.equal(isT3CodeTerminal({ labels: { "spawn.source": "t3_code" } }), true);
  assert.equal(isT3CodeTerminal(null), false);
});

test("guardianOf and deriveNodeGuardians preserve standby, degraded live pane, and failover fields", async () => {
  const { guardianOf } = await import("../src/nodes.ts");

  const live = guardianOf({ enabled: true, state: "live", terminal: "n252/g1", engine: "claude", model: "claude-sonnet-4-6" });
  assert.equal(live?.live, true);
  assert.equal(live?.state, "live");
  assert.equal(live?.fallback, false);

  const standby = guardianOf({ enabled: true, state: "standby", mode: "on_demand", pool_size: 2, healthy_candidates: 2 });
  assert.equal(standby?.state, "standby");
  assert.equal(standby?.live, false);
  assert.equal(standby?.mode, "on_demand");

  const degraded = guardianOf({
    enabled: true,
    state: "degraded",
    terminal: "n252/g2",
    engine: "codex",
    model: "gpt-5.4",
    primary_model: "claude-opus-4-6",
    fallback: true,
    fallback_reason: "rate_limited",
    pool_size: 3,
    healthy_candidates: 1,
    candidates: ["claude/claude-opus-4-6", "codex/gpt-5.4"],
  });
  assert.equal(degraded?.state, "degraded");
  assert.equal(degraded?.fallback, true);
  assert.equal(degraded?.fallback_reason, "rate_limited");
  assert.equal(degraded?.pool_size, 3);
  assert.equal(degraded?.healthy_candidates, 1);
  assert.deepEqual(degraded?.candidates, ["claude/claude-opus-4-6", "codex/gpt-5.4"]);

  const degradedPane = {
    address: "n252/g2",
    machine: "n252",
    name: "guardian-n252",
    title: "guardian",
    argv: ["codex"],
    cwd: "/work",
    cols: 200,
    rows: 50,
    turn: 1,
    agent: "codex",
    agent_status: "idle",
    labels: {
      spawn_role: "node_guardian",
      spawn_node: "n252",
      spawn_agent_id: "agent_guardian_n252",
      spawn_model: "gpt-5.4-label",
      spawn_guardian_fallback: "true",
      spawn_guardian_reason: "rate_limited",
    },
    origin: { kind: "spawn_managed", owner_session: "session_guardian_n252", terminal_name: "g2", workspace: null },
    state: { state: "live", pid: 77 },
  } as never;
  const cards = deriveNodeGuardians(
    [{ name: "n252", state: "live", cores: 32, sampled_ms: 1000, guardian: degraded }] as never,
    null,
    [degradedPane],
    "zh",
  );
  const card = cards.find((c) => c.nodeName === "n252");
  assert.equal(card?.status, "recovering");
  assert.equal(card?.fallback, true);
  assert.equal(card?.fallbackReason, "rate_limited");
  assert.equal(card?.modelHint, "gpt-5.4-label");
  assert.equal(card?.poolSize, 3);
  assert.equal(card?.healthyCandidates, 1);

  const lostAfterDegraded = deriveNodeGuardians(
    [{ name: "n199", state: "lost", cores: 16, sampled_ms: 1000, guardian: degraded }] as never,
    null,
    [],
    "zh",
  );
  assert.equal(lostAfterDegraded.find((c) => c.nodeName === "n199")?.status, "offline");
});

test("switching T3 terminal while send is pending drops late failure from previous terminal", async (t) => {
  const { installMiniDom, MiniElement, miniFire, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {} });
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  if (typeof globalThis.ResizeObserver === "undefined") Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: class { observe() {} disconnect() {} } });
  const [{ createElement }, { createRoot }, { StandaloneTerminalView }, { setLocale }] = await Promise.all([
    import("react"), import("react-dom/client"), import("../src/components/agents/StandaloneTerminalView.tsx"), import("../src/i18n.ts"),
  ]);
  setLocale("en");
  const [addrA, addrB] = ["n252/t3-a", "n252/t3-b"];
  const agents = [addrA, addrB].map((address) => ({ address, machine: "n252", name: address.split("/")[1], origin: { kind: "external" }, state: { state: "live" }, cwd: "/home/tiger", title: address, argv: ["t3"], labels: { "spawn.carrier": "t3_code" }, cols: 80, rows: 24, agent: "codex", agent_status: "idle", turn: 1, keep: true }));
  const snap = (address: string) => ({ address, cols: 80, rows: 24, live_state: { state: "live" }, title: address, fidelity: { fidelity: "styled_vt", alt_screen: false, styled_lines: [] }, plain_lines: [], agent: "codex", agent_status: "idle", blocker_visible: false, choices: [], guard: "0".repeat(64), t3_json: JSON.stringify({ title: address, status: "idle", messages: [], pending_requests: [] }) });
  const sent: string[] = [];
  let rejectA: ((err: Error) => void) | null = null;
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (init?.method === "POST" && url.includes("/action")) {
      sent.push(url);
      return url.includes(encodeURIComponent(addrA)) ? new Promise<Response>((_, rej) => { rejectA = rej; }) : Response.json({ ok: true, status: "accepted" }, { status: 202 });
    }
    if (url.includes("/api/agents") && !url.includes("/snapshot") && !url.includes("/screen")) return Response.json({ agents, count: agents.length });
    return Response.json(url.includes(encodeURIComponent(addrA)) ? snap(addrA) : url.includes(encodeURIComponent(addrB)) ? snap(addrB) : {});
  });
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never); t.after(() => root.unmount());
  const ta = () => container.find("composer textarea", (el) => el.tagName === "TEXTAREA") as unknown as { value: string };
  const render = (address: string) => root.render(createElement(StandaloneTerminalView, { address, role: { kind: "owner" }, onBackToConsole: () => {} }));
  render(addrA); await miniSettle();
  const taA = ta(); taA.value = "msg for A"; miniFire(taA as never, "input", { target: taA }); miniFire(taA as never, "change", { target: taA }); await miniSettle();
  miniFire(container.find("composer form", (el) => el.tagName === "FORM"), "submit"); await miniSettle();
  assert.equal(sent.length, 1); assert.ok(rejectA);
  render(addrB); await miniSettle(); rejectA!(new Error("boom-from-A")); await miniSettle();
  assert.equal(ta().value, ""); assert.ok(!container.textContent.includes("boom-from-A"));
  miniFire(container.find("composer form", (el) => el.tagName === "FORM"), "submit"); await miniSettle();
  assert.equal(sent.length, 1);
});

test("snapshot ETag bypass is scoped to refreshSeq increments on the same address", async () => {
  const { snapshotRefreshBypass } = await import("../src/agent-runtime/actions.ts");
  assert.equal(snapshotRefreshBypass({ address: "a", refreshSeq: 0 }, { address: "a", refreshSeq: 1 }), true);
  assert.equal(snapshotRefreshBypass({ address: "a", refreshSeq: 2 }, { address: "b", refreshSeq: 2 }), false);
  assert.equal(snapshotRefreshBypass({ address: "a", refreshSeq: 2 }, { address: "b", refreshSeq: 9 }), false);
  assert.equal(snapshotRefreshBypass({ address: "a", refreshSeq: 2 }, { address: "a", refreshSeq: 2 }), false);
  const src = readFileSync(new URL("../src/components/agents/terminalPrimitives.tsx", import.meta.url), "utf8");
  assert.match(src, /snapshotRefreshBypass/);
  assert.doesNotMatch(src, /bypassNextRef\.current = refreshSeq > 0/);
});

test("deriveAgentPresence redacts URLs and credentials in API-error and CLI-modal details", () => {
  const base = { guardianStatus: "idle", nodeOnline: true, liveAddress: "n252/t1", role: "guardian" } as const;
  const api = deriveAgentPresence({ ...base, screenPreview: ["API Error: Request rejected (429) https://api.example.com/v1?token=spw_secret123"] }, "en");
  assert.equal(api.kind, "attention");
  assert.doesNotMatch(api.detail, /https?:\/\/|spw_secret123|token=/i);
  const modal = deriveAgentPresence({ ...base, screenPreview: ["enter continue · esc skip Authorization: Bearer sd1.dev.secret"] }, "en");
  assert.equal(modal.verb, "Terminal Prompt");
  assert.doesNotMatch(modal.detail, /sd1\.|Bearer/i);
  const urlModal = deriveAgentPresence({ ...base, screenPreview: ["Syntax theme: Monokai https://example.com/?token=abc"] }, "en");
  assert.equal(urlModal.kind, "attention");
  assert.doesNotMatch(urlModal.detail, /https?:\/\/|token=/i);
});

test("deriveAgentPresence redacts URLs and credentials in target chips", () => {
  const bash = deriveAgentPresence(
    { bucket: "working", activity: "Bash(cat sk-abcdef0123456789ABCDEF)" },
    "en",
  );
  assert.equal(bash.kind, "running");
  assert.ok(bash.target, "running target");
  assert.doesNotMatch(bash.target, /sk-[A-Za-z0-9_-]{8,}/);
  const token = deriveAgentPresence(
    { bucket: "working", screenPreview: ["Bash(curl --token=spw_secret123 localhost)"] },
    "en",
  );
  assert.equal(token.kind, "running");
  assert.ok(token.target, "token target");
  assert.doesNotMatch(token.target, /spw_secret123|token=/i);
  const edit = deriveAgentPresence(
    { bucket: "working", screenPreview: ["Edit(secrets/sk-abcdef0123456789ABCDEF.txt)"] },
    "en",
  );
  assert.equal(edit.kind, "editing");
  assert.ok(edit.target, "editing target");
  assert.doesNotMatch(edit.target, /sk-[A-Za-z0-9_-]{8,}/);
});

test("deriveActiveSwarm localizes role label prefixes in zh without dropping activity or search text", () => {
  const mkEntry = (id: string, role: string, label: string) => ({
    agent: {
      session_id: id,
      agent_id: id,
      role,
      label,
      live: true,
      status: { kind: "idle" },
      activity: { last_event_at_ms: 100, tool: null },
    },
    terminal: null,
  });
  const roster = [
    mkEntry("agent_sup", "supervisor", "supervisor · reviewing 1 report (mission 4)"),
    mkEntry("agent_wrk", "worker", "Worker: running cargo test"),
    mkEntry("agent_res", "worker", "Resident - ops"),
    mkEntry("agent_bare", "supervisor", "Supervisor"),
  ] as never;

  const zh = deriveActiveSwarm(roster, [], "zh");
  const en = deriveActiveSwarm(roster, [], "en");

  assert.equal(zh.find((i) => i.fullId === "agent_sup")?.activity, "主控 · reviewing 1 report (mission 4)");
  assert.equal(en.find((i) => i.fullId === "agent_sup")?.activity, "supervisor · reviewing 1 report (mission 4)");
  assert.equal(zh.find((i) => i.fullId === "agent_wrk")?.activity, "代理: running cargo test");
  assert.equal(zh.find((i) => i.fullId === "agent_res")?.activity, "常驻 - ops");
  const bareActivity = zh.find((i) => i.fullId === "agent_bare")?.activity ?? "";
  assert.ok(bareActivity.length > 0 && bareActivity !== "Supervisor" && bareActivity !== "主控");

  assert.equal(filterSwarmItems(zh, "all", "all", "mission 4").length, 1);
  assert.equal(filterSwarmItems(zh, "all", "all", "主控").length, 2);
  assert.equal(filterSwarmItems(zh, "all", "all", "supervisor").length, 2);

  const workerRoster = [mkEntry("agent_worker_7", "worker", "")] as never;
  const zhWorker = deriveActiveSwarm(workerRoster, [], "zh")[0];
  const enWorker = deriveActiveSwarm(workerRoster, [], "en")[0];
  assert.equal(zhWorker.name, "执行代理 #7");
  assert.equal(enWorker.name, "Worker #7");
  assert.equal(zhWorker.fullId, "agent_worker_7");
  assert.equal(filterSwarmItems([zhWorker], "all", "all", "agent_worker_7").length, 1);
});

test("parseDiscoveredTerminal normalizes control_lease and StandaloneTerminalView supports takeover", async (t) => {
  const base = { address: "n252/t3-lease", machine: "n252", name: "t3-lease", origin: { kind: "external" }, state: { state: "live" }, cwd: "/home/tiger", title: "lease", argv: ["t3"], labels: { "spawn.carrier": "t3_code" }, cols: 80, rows: 24, agent: "codex", agent_status: "idle", turn: 1, keep: true };
  const held = { holder: { actor_id: "device:a", label: "Alice", acquired_at_ms: 1000, expires_at_ms: 61000 }, viewers: [{ actor_id: "device:a", label: "Alice", role: "operator", last_seen_ms: 1000 }, { actor_id: "device:b", label: "Bob", role: "operator", last_seen_ms: 1100 }], you: { actor_id: "device:b", label: "Bob", role: "operator", can_control: true, is_holder: false } };
  const taken = { ...held, holder: { actor_id: "device:b", label: "Bob", acquired_at_ms: 2000, expires_at_ms: 62000 }, you: { ...held.you, is_holder: true } };
  assert.equal(parseDiscoveredTerminal({ ...base, control_lease: held }, "item").control_lease?.holder?.label, "Alice");
  assert.equal(parseDiscoveredTerminal({ ...base, control_lease: "bad" }, "item").control_lease, undefined);
  const { installMiniDom, MiniElement, miniFire, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {}, animate: () => ({}) });
  Object.assign(win, { matchMedia: () => ({ matches: true, addEventListener() {}, removeEventListener() {} }) });
  if (typeof globalThis.ResizeObserver === "undefined") Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: class { observe() {} disconnect() {} } });
  const [{ createElement }, { createRoot }, { StandaloneTerminalView }, { setLocale }] = await Promise.all([import("react"), import("react-dom/client"), import("../src/components/agents/StandaloneTerminalView.tsx"), import("../src/i18n.ts")]);
  setLocale("en");
  const calls: string[] = []; let state = held;
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (url.includes("/lease")) { const b = init?.body ? JSON.parse(String(init.body)) : {}; calls.push(String(b.action ?? "")); if (b.action === "takeover") state = taken; return Response.json(state); }
    if (url.includes("/api/agents") && !url.includes("/snapshot")) return Response.json({ agents: [{ ...base, control_lease: state }], count: 1 });
    return Response.json({ address: base.address, cols: 80, rows: 24, live_state: { state: "live" }, title: "lease", fidelity: { fidelity: "styled_vt", alt_screen: false, styled_lines: [] }, plain_lines: [], agent: "codex", agent_status: "idle", blocker_visible: false, choices: [], guard: "0".repeat(64), t3_json: JSON.stringify({ title: "lease", status: "idle", messages: [], pending_requests: [] }) });
  });
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never); t.after(() => root.unmount());
  root.render(createElement(StandaloneTerminalView, { address: base.address, role: { kind: "owner" }, onBackToConsole: () => {} }));
  await miniSettle(); assert.match(container.textContent, /Controlled by Alice.*2 watching/);
  miniFire(container.find("takeover", (el) => el.getAttribute("data-lease-takeover") !== null), "click"); await miniSettle();
  assert.ok(calls.includes("takeover")); assert.match(container.textContent, /In control/);
});

test("lease recent_events validate safely, fleet badges stay quiet when solo, and takeover audit hint renders", async (t) => {
  const base = { address: "n252/t3-audit", machine: "n252", name: "t3-audit", origin: { kind: "external" }, state: { state: "live" }, cwd: "/home/tiger", title: "audit", argv: ["t3"], labels: { "spawn.carrier": "t3_code" }, cols: 80, rows: 24, agent: "codex", agent_status: "idle", turn: 1, keep: true };
  const events = Array.from({ length: 15 }, (_, i) => ({ kind: i === 0 ? "taken_over" : "acquired", actor_id: "device:b", label: "Bob", ...(i === 0 ? { previous_actor_id: "device:a", previous_label: "Alice", reason: "incident" } : {}), ts_ms: 2000 - i }));
  const held = { holder: { actor_id: "device:b", label: "Bob", acquired_at_ms: 2000, expires_at_ms: 62000, last_takeover_reason: "incident" }, viewers: [{ actor_id: "device:a", label: "Alice", role: "operator", last_seen_ms: 1900 }, { actor_id: "device:b", label: "Bob", role: "operator", last_seen_ms: 2000 }], you: { actor_id: "device:b", label: "Bob", role: "operator", can_control: true, is_holder: true }, recent_events: [{ kind: "bogus", actor_id: "x", label: "X", ts_ms: 0 }, ...events] };
  const parsed = parseDiscoveredTerminal({ ...base, control_lease: held }, "item").control_lease!;
  assert.equal(parsed.recent_events?.length, 12);
  assert.equal(parsed.recent_events?.[0].kind, "taken_over");
  assert.equal(parsed.recent_events?.[0].previous_label, "Alice");
  assert.equal(parsed.recent_events?.[0].reason, "incident");
  const soloIdle = { holder: null, viewers: [{ actor_id: "device:a", label: "Alice", role: "operator" as const, last_seen_ms: 1000 }], you: { actor_id: "device:a", label: "Alice", role: "operator" as const, can_control: true, is_holder: false } };
  assert.equal(formatSwarmLeaseBadge(soloIdle, "en"), null);
  assert.equal(formatSwarmLeaseBadge({ ...soloIdle, viewers: [...soloIdle.viewers, { actor_id: "device:b", label: "Bob", role: "viewer", last_seen_ms: 1100 }] }, "en")?.state, "watching");
  assert.equal(formatSwarmLeaseBadge(parsed, "en")?.state, "held_self");
  const swarmItem = deriveActiveSwarm([], [parseDiscoveredTerminal({ ...base, control_lease: parsed }, "item") as never], "en")[0];
  assert.equal(swarmItem.controlLease?.holder?.label, "Bob");

  const { installMiniDom, MiniElement, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {}, animate: () => ({}) });
  Object.assign(win, { matchMedia: () => ({ matches: true, addEventListener() {}, removeEventListener() {} }) });
  if (typeof globalThis.ResizeObserver === "undefined") Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: class { observe() {} disconnect() {} } });
  const [{ createElement }, { createRoot }, { StandaloneTerminalView }, { setLocale }] = await Promise.all([import("react"), import("react-dom/client"), import("../src/components/agents/StandaloneTerminalView.tsx"), import("../src/i18n.ts")]);
  setLocale("en");
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (url.includes("/lease")) return Response.json(parsed);
    if (url.includes("/api/agents") && !url.includes("/snapshot")) return Response.json({ agents: [{ ...base, control_lease: parsed }], count: 1 });
    return Response.json({ address: base.address, cols: 80, rows: 24, live_state: { state: "live" }, title: "audit", fidelity: { fidelity: "styled_vt", alt_screen: false, styled_lines: [] }, plain_lines: [], agent: "codex", agent_status: "idle", blocker_visible: false, choices: [], guard: "0".repeat(64), t3_json: JSON.stringify({ title: "audit", status: "idle", messages: [], pending_requests: [] }) });
  });
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never); t.after(() => root.unmount());
  root.render(createElement(StandaloneTerminalView, { address: base.address, role: { kind: "owner" }, onBackToConsole: () => {} }));
  await miniSettle();
  assert.match(container.textContent, /Bob took over from Alice · incident/);
});
