import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  agentActionUrl,
  agentEventsSyncUrl,
  agentEventsUrl,
  agentQueueDrainUrl,
  agentQueueItemUrl,
  agentQueueListUrl,
  agentQueuePromoteUrl,
  agentQueueReorderUrl,
  agentQueueRequeueUrl,
  agentSnapshotUrl,
  agentsListUrl,
  buildQueueDispatchRequest,
  buildQueueGuardFields,
  buildSendKeysAction,
  buildSendTextAction,
  capabilitiesOfLatestSnapshot,
  classifyAgentHttpError,
  choiceClickChords,
  choiceFooterRange,
  computeReorderTargetBeforeId,
  createActionChain,
  DEFAULT_QUEUE_LEASE_MS,
  defaultSendPolicyMode,
  deleteAgentQueueItemWithFetch,
  describeAgentHealth,
  describeFusedEvent,
  describeQueueLease,
  describeQueueMode,
  describeQueueStatus,
  describeSessionDiscovery,
  DIRECT_KEY_QUEUE_MAX,
  describeDirectKeyNotice,
  directKeyboardSupport,
  directKeyFromEvent,
  directKeyToAction,
  dispatchSerializedAction,
  drainDirectKeyQueue,
  EMPTY_DIRECT_KEY_QUEUE,
  enqueueDirectKey,
  evaluateActionCapabilities,
  eventsDataFromState,
  fetchAgentEventsWithFetch,
  fetchAgentQueueItemWithFetch,
  fetchAgentQueueListWithFetch,
  fetchAgentSnapshotWithFetch,
  fetchAgentsWithFetch,
  formatDurationCompact,
  formatRssKib,
  formatTokenCount,
  freshQueueKey,
  generateQueueIdempotencyKey,
  isFullPtyTerminal,
  isQueueStatusOpen,
  isSafeHttpUrl,
  isStaleSnapshotFetch,
  isValidScreenGuard,
  MAX_QUEUE_KEY_BYTES,
  MAX_QUEUE_TEXT_BYTES,
  normalizeKeyChord,
  parseAgentLedgerSyncSummary,
  parseAgentQueueDispatchOutcome,
  parseAgentQueueDrainOutcome,
  parseAgentQueueItem,
  parseAgentQueueItemEnvelope,
  parseAgentQueueList,
  parseAgentQueueReorderResult,
  parseAgentsListResponse,
  parseChoiceFooterRange,
  parseFusedEventsReport,
  parseKeyChordList,
  parseStyledLine,
  parseTuiActionOutcome,
  parseTuiSnapshot,
  patchAgentQueueItemWithFetch,
  postAgentActionWithFetch,
  postAgentEventsSyncWithFetch,
  postAgentQueueDispatchWithFetch,
  postAgentQueueDrainWithFetch,
  postAgentQueuePromoteWithFetch,
  postAgentQueueReorderWithFetch,
  postAgentQueueRequeueWithFetch,
  pinnedGuardRefusal,
  queueAnswerTouchedTerminal,
  queueKeyLeaving,
  queueKeyServes,
  queueListFromState,
  reduceAction,
  reduceAgentEvents,
  reduceAgentQueue,
  reduceDiscovery,
  reduceEventsSync,
  reduceQueueMutation,
  reduceSnapshot,
  resetDirectKeyQueue,
  snapshotFromState,
  snapshotPredatesAction,
  supportsInteractiveTtyd,
  supportsLiveAttach,
  SUPPORTED_NAMED_KEYS,
  takeDirectKeyBatch,
  terminalCarrier,
  terminalControlMode,
  validateAfterKey,
  validateQueueItemId,
  validateQueueKey,
  validateQueueText,
  validateTerminalAddress,
  visibleAgentsForRole,
  withStaleGuard,
  type AgentDiscoveryState,
  type AgentEtagEntry,
  type AgentEventsLoadState,
  type AgentFetch,
  type AgentHealth,
  type AgentQueueItem,
  type AgentQueueList,
  type AgentQueueLoadState,
  type AgentResponseLike,
  type AgentsListResponse,
  type ActionCapabilities,
  type DirectKeyBatch,
  type DirectKeyDrainStop,
  type DirectKeyInput,
  type DirectKeyNotice,
  type DirectKeyQueue,
  type LatestSnapshot,
  type TuiAction,
  type TuiActionOutcome,
  type TuiChoice,
  type DiscoveredTerminal,
  type EventsSyncState,
  type FusedAgentEvent,
  type FusedEventsReport,
  type HeldQueueKey,
  type QueueKeyUse,
  type QueueMutationState,
  type SessionDiscoveryStatus,
  type SnapshotLoadState,
  type TuiSnapshot,
} from "../src/agentRuntime.ts";
import {
  AttachTicketHttpError,
} from "../src/agentAttach.ts";
import {
  fetchGlobalAgents,
  peekGlobalAgents,
  postGlobalAgentAttachTicket,
  sanitizeAgentsListForCache,
} from "../src/agentRuntimeApi.ts";
import { reportUnauthorizedStatus, setServeToken, subscribeAuthSync } from "../src/api.ts";
import {
  getLinkHealth,
  recordReadCancel,
  recordReadStart,
  resetLinkHealthForTests,
} from "../src/linkHealth.ts";
import { SNAPSHOT_PREFIX, tokenScope } from "../src/snapshotCache.ts";
import { classifyTokenRole, type SessionRole } from "../src/token.ts";

function fakeResponse(
  status: number,
  body: unknown,
  headersMap: Record<string, string> = {},
): AgentResponseLike {
  const normalized = new Map<string, string>(
    Object.entries(headersMap).map(([k, v]) => [k.toLowerCase(), v]),
  );
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: {
      get(name: string) {
        return normalized.get(name.toLowerCase()) ?? null;
      },
    },
    async json() {
      return body;
    },
    async arrayBuffer() {
      return new ArrayBuffer(0);
    },
  };
}

function sampleDiscoveredTerminals(): DiscoveredTerminal[] {
  return [
    {
      address: "t1",
      machine: null,
      name: "spawn-worker-1",
      origin: {
        kind: "spawn_managed",
        owner_session: "sess-1",
        terminal_name: "spawn-exec_1",
        workspace: "/repo",
      },
      state: { state: "live", pid: 101 },
      cwd: "/repo",
      title: "claude",
      argv: ["claude"],
      labels: { spawn_owner: "sess-1", spawn_terminal: "spawn-exec_1" },
      cols: 200,
      rows: 50,
      agent: "claude",
      agent_status: "working",
      turn: 3,
      keep: false,
    },
    {
      address: "n252/t7",
      machine: "n252",
      name: null,
      origin: { kind: "external" },
      state: { state: "live", pid: 777 },
      cwd: "/work",
      title: "menu",
      argv: ["python3", "menu.py"],
      labels: {},
      cols: 120,
      rows: 40,
      agent: null,
      agent_status: "blocked",
      turn: 0,
      keep: true,
    },
    {
      address: "t9",
      machine: null,
      name: "done-job",
      origin: {
        kind: "spawn_managed",
        owner_session: "sess-9",
        terminal_name: "spawn-exec_9",
        workspace: null,
      },
      state: { state: "exited", cause: { kind: "code", code: 0 } },
      cwd: "/repo",
      title: "bash",
      argv: ["bash"],
      labels: { spawn_owner: "sess-9", spawn_terminal: "spawn-exec_9" },
      cols: 80,
      rows: 24,
      agent: "codex",
      agent_status: "idle",
      turn: 7,
      keep: false,
    },
  ];
}

function styledSnapshotFixture(address = "t1", guard = "0x1122334455667788"): TuiSnapshot {
  return {
    address,
    cols: 120,
    rows: 40,
    live_state: { state: "live", pid: 202 },
    title: "menu",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 3, col: 4 },
      alt_screen: true,
      styled_lines: [
        "Choose backend:",
        "\u001b[7m❯ 1. First option\u001b[27m",
        "  2. Second option",
      ],
    },
    plain_lines: ["Choose backend:", "❯ 1. First option", "  2. Second option"],
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices: [
      { index: 1, label: "First option", selected: true, line_index: 1 },
      { index: 2, label: "Second option", selected: false, line_index: 2 },
    ],
    guard,
  };
}

function plainTextSnapshotFixture(address = "n252/t7"): TuiSnapshot {
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 777 },
    title: null,
    fidelity: {
      fidelity: "plain_text_only",
      read_mode: { mode: "stitched" },
      complete: false,
      why: "blocked",
    },
    plain_lines: ["Select option:", "1. One", "2. Two"],
    agent: null,
    agent_status: "unknown",
    rule: null,
    blocker_visible: false,
    choices: [],
    guard: "0xaabbccddeeff0011",
  };
}

test("classifyTokenRole identifies sv1 viewer tokens vs operator credentials", () => {
  const sig = "a".repeat(43);
  const viewerTok = `sv1.1800000000.${sig}`;
  assert.deepEqual(classifyTokenRole(viewerTok), {
    kind: "viewer",
    expiresAtMs: 1_800_000_000_000,
  });

  for (const opTok of [
    null,
    "admin-master-secret",
    "sv1.0123." + sig,
    "sv1.1800000000.short",
    "sv2.1800000000." + sig,
  ]) {
    assert.deepEqual(classifyTokenRole(opTok), { kind: "operator" });
  }
});

test("terminal address, key chord validators, and URL encoders fail closed", () => {
  assert.equal(validateTerminalAddress("t1"), true);
  assert.equal(validateTerminalAddress("n252/t7"), true);
  for (const bad of [
    "",
    "/",
    "/t1",
    "t1/",
    "n252//t7",
    "..",
    "n252/..",
    "./t1",
    "a/b/c",
    "t 1",
    "t1\n",
    // R2 P2-1: Rust TerminalAddress grammar (tui.rs
    // has_valid_terminal_segment) forbids ? # % \ in every segment.
    "t?1",
    "t#1",
    "t%1",
    "t\\1",
    "n252/t?7",
    // C0/C1 controls and other whitespace.
    "t\x001",
    "t\x071",
    "t\x7f1",
    "t\u009f1",
    "t\t1",
    " t1",
  ]) {
    assert.equal(validateTerminalAddress(bad), false, bad);
    assert.throws(() => agentSnapshotUrl(bad));
    assert.throws(() => agentActionUrl(bad));
  }

  assert.equal(agentsListUrl(false), "/api/agents");
  assert.equal(agentsListUrl(true), "/api/agents?all=true");
  assert.equal(agentSnapshotUrl("n252/t7"), "/api/agents/n252%2Ft7/snapshot");
  assert.equal(agentActionUrl("n252/t7"), "/api/agents/n252%2Ft7/action");

  assert.equal(normalizeKeyChord("Control+Shift+Tab"), "ctrl+shift+tab");
  assert.equal(normalizeKeyChord("digit3"), "3");
  assert.equal(normalizeKeyChord("backslash"), "\\");
  assert.equal(normalizeKeyChord("bad+bad+a"), null);
  assert.equal(normalizeKeyChord("ctrl+ctrl+c"), null);

  assert.deepEqual(parseKeyChordList("down, enter"), {
    ok: true,
    keys: ["down", "enter"],
  });
  assert.equal(parseKeyChordList("   ").ok, false);
  assert.equal(parseKeyChordList("down invalid_key").ok, false);
  assert.equal(isValidScreenGuard("0x0123abcd"), true);
  assert.equal(isValidScreenGuard("not-a-guard"), false);
});

test("validateTerminalAddress enforces the Rust 256 UTF-8-byte cap, not code units", () => {
  // ASCII boundary: exactly 256 bytes accepted, 257 rejected.
  assert.equal(validateTerminalAddress("a".repeat(256)), true);
  assert.equal(validateTerminalAddress("a".repeat(257)), false);
  // CJK boundary: 中 is 3 UTF-8 bytes. 85 * 3 = 255 accepted;
  // 86 * 3 = 258 rejected (a UTF-16 code-unit count would wrongly allow 256).
  assert.equal(validateTerminalAddress("中".repeat(85)), true);
  assert.equal(validateTerminalAddress("中".repeat(86)), false);
  // A two-segment address counts total encoded bytes.
  assert.equal(validateTerminalAddress(`n252/${"a".repeat(251)}`), true); // 5 + 251 = 256
  assert.equal(validateTerminalAddress(`n252/${"a".repeat(252)}`), false); // 257
  // The known green host/terminal pair stays valid.
  assert.equal(validateTerminalAddress("n252/t7"), true);
});

test("wire parsers decode StyledVt, PlainTextOnly, and flattened TuiActionOutcome contracts", () => {
  const listRaw = { agents: sampleDiscoveredTerminals(), count: 3 };
  const listParsed = parseAgentsListResponse(listRaw);
  assert.equal(listParsed.count, 3);
  assert.equal(listParsed.agents[0].origin.kind, "spawn_managed");
  assert.equal(listParsed.agents[1].origin.kind, "external");

  const styled = parseTuiSnapshot({
    ...styledSnapshotFixture("t1", "0xffffffffffffffff"),
    snapshot_hash: 18446744073709551615,
  });
  assert.equal(styled.fidelity.fidelity, "styled_vt");
  assert.deepEqual(styled.fidelity.cursor, { row: 3, col: 4 });
  assert.equal(styled.guard, "0xffffffffffffffff");
  assert.equal("snapshot_hash" in styled, false);

  const plain = parseTuiSnapshot(plainTextSnapshotFixture());
  assert.equal(plain.fidelity.fidelity, "plain_text_only");
  assert.equal(plain.fidelity.read_mode.mode, "stitched");
  assert.equal(plain.fidelity.why, "blocked");

  assert.throws(() => parseTuiSnapshot({ ...styledSnapshotFixture(), guard: "bad" }));
  assert.throws(() =>
    parseTuiSnapshot({
      ...styledSnapshotFixture(),
      fidelity: { fidelity: "unknown_mode" },
    }),
  );

  const interrupted = parseTuiActionOutcome({
    outcome_kind: "interrupted",
    outcome: { outcome: "stopped" },
    key_sent: "esc",
  });
  assert.equal(interrupted.outcome_kind, "interrupted");
  assert.equal(interrupted.key_sent, "esc");

  const waited = parseTuiActionOutcome({
    outcome_kind: "waited",
    terminal: "t1",
    reason: { kind: "exit", cause: { kind: "signal", signal: 15 } },
    status: null,
    turn: 9,
  });
  assert.equal(waited.outcome_kind, "waited");
  assert.equal(waited.reason.kind, "exit");
});

test("parseStyledLine extracts inverse highlights and strips non-SGR escapes safely", () => {
  const spans = parseStyledLine("\u001b[1;7mSelected\u001b[27m \u001b[32mOK\u001b[0m\u001b[?25h");
  assert.deepEqual(
    spans.map((s) => ({
      text: s.text,
      bold: s.bold,
      inverse: s.inverse,
      fg: s.fg,
    })),
    [
      { text: "Selected", bold: true, inverse: true, fg: null },
      { text: " ", bold: true, inverse: false, fg: null },
      { text: "OK", bold: true, inverse: false, fg: "success" },
    ],
  );
});

test("fetch helpers handle ?all=true, 304 ETag reuse, 401 vs 403 separation, and 409 conflicts", async () => {
  const etagCache = new Map<string, AgentEtagEntry<AgentsListResponse>>();
  const seenUrls: string[] = [];
  let seenIfNoneMatch: string | null = null;
  let calls = 0;

  const listFetcher: AgentFetch = async (url, init) => {
    seenUrls.push(url);
    const hdrs = init.headers as Record<string, string>;
    seenIfNoneMatch = hdrs["If-None-Match"] ?? null;
    calls++;
    if (calls === 1) {
      return fakeResponse(
        200,
        { agents: sampleDiscoveredTerminals(), count: 3 },
        { ETag: '"etag-1"' },
      );
    }
    return fakeResponse(304, null);
  };

  const r1 = await fetchAgentsWithFetch(listFetcher, { Authorization: "Bearer op" }, true, {
    etagCache,
  });
  assert.equal(r1.ok, true);
  const r2 = await fetchAgentsWithFetch(listFetcher, { Authorization: "Bearer op" }, true, {
    etagCache,
  });
  assert.equal(r2.ok, true);
  if (r1.ok && r2.ok) {
    assert.strictEqual(r1.data, r2.data);
  }
  assert.equal(seenUrls[0], "/api/agents?all=true");
  assert.equal(seenIfNoneMatch, '"etag-1"');

  // 403 external snapshot NEVER invokes onUnauthorized
  let unauthCalls = 0;
  const externalForbiddenFetcher: AgentFetch = async () =>
    fakeResponse(403, {
      error: "forbidden: read-only viewer cannot snapshot external terminal n252/t7",
    });
  const snap403 = await fetchAgentSnapshotWithFetch(
    externalForbiddenFetcher,
    { Authorization: "Bearer sv1.x.y" },
    "n252/t7",
    { onUnauthorized: () => unauthCalls++ },
  );
  assert.equal(snap403.ok, false);
  if (!snap403.ok) {
    assert.equal(snap403.error.kind, "forbidden_external");
  }
  assert.equal(unauthCalls, 0);

  // 403 viewer action NEVER invokes onUnauthorized
  const write403Fetcher: AgentFetch = async () =>
    fakeResponse(403, { error: "read-only viewer token cannot mutate state" });
  const write403 = await postAgentActionWithFetch(
    write403Fetcher,
    { Authorization: "Bearer sv1.x.y" },
    "t1",
    { action: "interrupt" },
    { onUnauthorized: () => unauthCalls++ },
  );
  assert.equal(write403.ok, false);
  if (!write403.ok) {
    assert.equal(write403.error.kind, "forbidden_readonly");
  }
  assert.equal(unauthCalls, 0);

  // 401 DOES invoke onUnauthorized
  const unauthFetcher: AgentFetch = async () => fakeResponse(401, { error: "unauthorized" });
  const write401 = await postAgentActionWithFetch(
    unauthFetcher,
    {},
    "t1",
    { action: "interrupt" },
    { onUnauthorized: () => unauthCalls++ },
  );
  assert.equal(write401.ok, false);
  if (!write401.ok) {
    assert.equal(write401.error.kind, "unauthorized");
  }
  assert.equal(unauthCalls, 1);

  // 409 guard_mismatch parses expected + actual guards cleanly
  const mismatch = classifyAgentHttpError(
    409,
    "guard_mismatch: terminal t1 screen changed (expected 0x1111111111111111, got 0x2222222222222222)",
    "write",
  );
  assert.deepEqual(mismatch, {
    kind: "guard_mismatch",
    message:
      "guard_mismatch: terminal t1 screen changed (expected 0x1111111111111111, got 0x2222222222222222)",
    expectedGuard: "0x1111111111111111",
    actualGuard: "0x2222222222222222",
  });
});

test("ReadOnlyViewer RBAC allows ?all=true Spawn discovery, hides External, and blocks mutations fail-closed", async () => {
  const viewerRole: SessionRole = { kind: "viewer", expiresAtMs: 1_900_000_000_000 };
  const requestedUrls: string[] = [];
  const viewerListFetcher: AgentFetch = async (url) => {
    requestedUrls.push(url);
    // Server returns both live (t1) and exited (t9) Spawn-managed terminals under ?all=true.
    const spawnOnly = sampleDiscoveredTerminals().filter(
      (agent) => agent.origin.kind === "spawn_managed",
    );
    return fakeResponse(200, { agents: spawnOnly, count: spawnOnly.length });
  };
  const listedAll = await fetchAgentsWithFetch(
    viewerListFetcher,
    { Authorization: "Bearer sv1.x.y" },
    true,
  );
  assert.equal(requestedUrls[0], "/api/agents?all=true");
  assert.equal(listedAll.ok, true);
  if (listedAll.ok) {
    const visible = visibleAgentsForRole(listedAll.data.agents, viewerRole);
    assert.deepEqual(
      visible.map((a) => a.address),
      ["t1", "t9"],
    );
  }

  // Defense-in-depth client filter still drops External even if present in payload.
  const filtered = visibleAgentsForRole(sampleDiscoveredTerminals(), viewerRole);
  assert.deepEqual(
    filtered.map((a) => a.address),
    ["t1", "t9"],
  );

  const styledState: SnapshotLoadState = {
    kind: "ready",
    address: "t1",
    snapshot: styledSnapshotFixture(),
    capturedAtMs: 1_000,
  };
  const caps = evaluateActionCapabilities(viewerRole, false, styledState, "t1");
  assert.equal(caps.canMutate, false);
  assert.equal(caps.guarded.allowed, false);
  assert.equal(
    buildSendTextAction({ text: "hello", mode: "when_unblocked", capabilities: caps }).ok,
    false,
  );
  assert.equal(
    buildSendKeysAction({ keys: ["enter"], useGuard: true, capabilities: caps }).ok,
    false,
  );
});

test("snapshotFromState and evaluateActionCapabilities reject address mismatches on frame 0", () => {
  const operatorRole: SessionRole = { kind: "operator" };
  const t1Snap = styledSnapshotFixture("t1", "0x1122334455667788");
  const readyT1: SnapshotLoadState = {
    kind: "ready",
    address: "t1",
    snapshot: t1Snap,
    capturedAtMs: 1_000,
  };

  assert.strictEqual(snapshotFromState(readyT1, "t1"), t1Snap);
  assert.equal(snapshotFromState(readyT1, "t2"), null);
  assert.equal(snapshotFromState(readyT1, null), null);

  const staleFrame0Caps = evaluateActionCapabilities(operatorRole, false, readyT1, "t2");
  assert.equal(staleFrame0Caps.canMutate, false);
  assert.equal(staleFrame0Caps.guarded.allowed, false);
  if (!staleFrame0Caps.guarded.allowed) {
    assert.equal(staleFrame0Caps.guarded.reason, "no_snapshot");
  }

  const mismatchedPayload: SnapshotLoadState = {
    kind: "ready",
    address: "t2",
    snapshot: t1Snap,
    capturedAtMs: 1_000,
  };
  assert.equal(snapshotFromState(mismatchedPayload, "t2"), null);

  const loadingWithT1Prev: SnapshotLoadState = {
    kind: "loading",
    address: "t1",
    previous: t1Snap,
  };
  assert.strictEqual(snapshotFromState(loadingWithT1Prev, "t1"), t1Snap);
  assert.equal(snapshotFromState(loadingWithT1Prev, "t2"), null);
});

test("PlainTextOnly fidelity blocks guarded SendKeys and only_if policies while allowing unguarded text", () => {
  const operatorRole: SessionRole = { kind: "operator" };
  const plain = plainTextSnapshotFixture("n252/t7");
  assert.equal(defaultSendPolicyMode(plain), "when_unblocked");

  const plainState: SnapshotLoadState = {
    kind: "ready",
    address: "n252/t7",
    snapshot: plain,
    capturedAtMs: 2_000,
  };
  const caps = evaluateActionCapabilities(operatorRole, false, plainState, "n252/t7");
  assert.equal(caps.canMutate, true);
  assert.equal(caps.selectionObservable, false);
  assert.equal(caps.guarded.allowed, false);
  if (!caps.guarded.allowed) {
    assert.equal(caps.guarded.reason, "plain_text_only");
  }

  for (const mode of ["only_if_guard", "only_if_guard_idle", "only_if_guard_working"] as const) {
    const blocked = buildSendTextAction({ text: "ls", mode, capabilities: caps });
    assert.equal(blocked.ok, false, mode);
  }
  const allowedText = buildSendTextAction({
    text: "ls",
    mode: "when_unblocked",
    capabilities: caps,
  });
  assert.deepEqual(allowedText, {
    ok: true,
    action: {
      action: "send_text",
      text: "ls",
      policy: { kind: "when_unblocked" },
    },
  });

  const blockedKeys = buildSendKeysAction({
    keys: ["down", "enter"],
    useGuard: true,
    capabilities: caps,
  });
  assert.equal(blockedKeys.ok, false);
});

test("defaultSendPolicyMode binds every styled_vt screen; only plain-text stays ungated (R2)", () => {
  assert.equal(defaultSendPolicyMode(null), "when_unblocked");
  assert.equal(defaultSendPolicyMode(plainTextSnapshotFixture()), "when_unblocked");

  const blockedMenu = styledSnapshotFixture();
  assert.equal(blockedMenu.agent_status, "blocked");
  assert.ok(blockedMenu.choices.length > 0);
  assert.equal(defaultSendPolicyMode(blockedMenu), "only_if_guard");

  // R2 reversal: a live, unblocked styled screen (idle or spinner working,
  // with or without a menu) still takes the guard-bound direct policy. The
  // click-time pin in the view handles guard rotation; the default 自动 queue
  // intent is the ungated chat path.
  const liveIdle: TuiSnapshot = { ...blockedMenu, agent_status: "idle", choices: [] };
  assert.equal(defaultSendPolicyMode(liveIdle), "only_if_guard");
  const liveWorking: TuiSnapshot = { ...blockedMenu, agent_status: "working", choices: [] };
  assert.equal(defaultSendPolicyMode(liveWorking), "only_if_guard");
  const workingWithChoices: TuiSnapshot = { ...blockedMenu, agent_status: "working" };
  assert.equal(defaultSendPolicyMode(workingWithChoices), "only_if_guard");
  const blockedNoChoices: TuiSnapshot = { ...blockedMenu, choices: [] };
  assert.equal(defaultSendPolicyMode(blockedNoChoices), "only_if_guard");
});

const FOOTER_LINE =
  "Select with numbers [1-3]. Then Enter to submit or Escape to cancel:";

/** Build a choice snapshot with explicit plain lines/choices for the R2
 * resolver tests; defaults mirror a blocked Claude-Code question menu. */
function choiceSnapshot(overrides: {
  choices: TuiChoice[];
  plainLines: string[];
  agentStatus?: TuiSnapshot["agent_status"];
  blockerVisible?: boolean;
  guard?: string;
}): TuiSnapshot {
  const base = styledSnapshotFixture("t1", overrides.guard ?? "0x0000000000000001");
  return {
    ...base,
    plain_lines: overrides.plainLines,
    choices: overrides.choices,
    agent_status: overrides.agentStatus ?? "blocked",
    blocker_visible: overrides.blockerVisible ?? true,
  };
}

test("parseChoiceFooterRange and choiceFooterRange mirror the Rust footer grammar", () => {
  assert.deepEqual(parseChoiceFooterRange(FOOTER_LINE), { lo: 1, hi: 3 });
  assert.deepEqual(parseChoiceFooterRange(`  ${FOOTER_LINE}  `), { lo: 1, hi: 3 });
  assert.deepEqual(parseChoiceFooterRange("Select with numbers [1-9]. Then Enter to submit or Escape to cancel:"), {
    lo: 1,
    hi: 9,
  });
  // A same-line trailing cancel hint is accepted by the Rust grammar.
  assert.deepEqual(
    parseChoiceFooterRange(`${FOOTER_LINE} Esc to cancel`),
    { lo: 1, hi: 3 },
  );
  // Not a footer: wrong prefix/suffix, empty range, or garbage range.
  assert.equal(parseChoiceFooterRange("Select numbers [1-3] to choose"), null);
  assert.equal(
    parseChoiceFooterRange("Select with numbers []. Then Enter to submit or Escape to cancel:"),
    null,
  );
  assert.equal(
    parseChoiceFooterRange("Select with numbers [a-b]. Then Enter to submit or Escape to cancel:"),
    null,
  );

  // One-line footer as the last non-empty row.
  assert.deepEqual(choiceFooterRange(["box line", FOOTER_LINE, ""]), { lo: 1, hi: 3 });
  // Two-line form: a short cancel-hint line below the footer.
  assert.deepEqual(
    choiceFooterRange(["question", FOOTER_LINE, "Esc to cancel"]),
    { lo: 1, hi: 3 },
  );
  // A long hint line (>80 chars) is not the Rust two-line hint; the footer
  // itself is not last, so no range.
  const longHint = `Esc to cancel ${"x".repeat(90)}`;
  assert.equal(choiceFooterRange(["question", FOOTER_LINE, longHint]), null);
  // The same words in transcript history with lines below are not the footer.
  assert.equal(choiceFooterRange([FOOTER_LINE, "later status line"]), null);
  assert.equal(choiceFooterRange([]), null);
});

test("choiceClickChords Case A: a footer digit range returns digit then Enter (R2)", () => {
  const choices: TuiChoice[] = [
    { index: 1, label: "unit tests", selected: true, line_index: 1 },
    { index: 2, label: "integration tests", selected: false, line_index: 2 },
    { index: 3, label: "all tests", selected: false, line_index: 3 },
  ];
  const snapshot = choiceSnapshot({
    choices,
    plainLines: ["? Which suite?", "❯ 1. unit tests", "  2. integration tests", "  3. all tests", "", FOOTER_LINE],
  });
  // The digit alone only highlights on these prompts; Enter submits.
  assert.deepEqual(choiceClickChords(snapshot, choices[0]), ["1", "enter"]);
  assert.deepEqual(choiceClickChords(snapshot, choices[1]), ["2", "enter"]);
  assert.deepEqual(choiceClickChords(snapshot, choices[2]), ["3", "enter"]);

  // The two-line hint form yields the same Case A chords.
  const twoLine = choiceSnapshot({
    choices,
    plainLines: ["? Which suite?", FOOTER_LINE, "Esc to cancel"],
  });
  assert.deepEqual(choiceClickChords(twoLine, choices[2]), ["3", "enter"]);

  // A target inside the footer range but whose choice object is the exact
  // identity triple still resolves; a duplicated index is ambiguous.
  const dup: TuiChoice[] = [
    { index: 1, label: "first", selected: true, line_index: 1 },
    { index: 1, label: "duplicate", selected: false, line_index: 5 },
  ];
  const dupSnap = choiceSnapshot({
    choices: dup,
    plainLines: [FOOTER_LINE],
  });
  assert.equal(choiceClickChords(dupSnap, dup[1]), null);
});

test("choiceClickChords Case B: a contiguous numbered menu walks from the unique anchor (R2)", () => {
  // No footer: the classic arrow-navigated numbered menu 1..=3.
  const menu: TuiChoice[] = [
    { index: 1, label: "First", selected: true, line_index: 1 },
    { index: 2, label: "Second", selected: false, line_index: 2 },
    { index: 3, label: "Third", selected: false, line_index: 3 },
  ];
  const snapshot = choiceSnapshot({
    choices: menu,
    plainLines: ["Choose backend:", "❯ 1. First option", "  2. Second option", "  3. Third option"],
  });
  assert.deepEqual(choiceClickChords(snapshot, menu[0]), ["enter"]);
  assert.deepEqual(choiceClickChords(snapshot, menu[1]), ["down", "enter"]);
  assert.deepEqual(choiceClickChords(snapshot, menu[2]), ["down", "down", "enter"]);

  // Anchor in the middle: walking Up.
  const anchored: TuiChoice[] = [
    { index: 1, label: "A", selected: false, line_index: 1 },
    { index: 2, label: "B", selected: true, line_index: 2 },
    { index: 3, label: "C", selected: false, line_index: 3 },
  ];
  const anchoredSnap = choiceSnapshot({
    choices: anchored,
    plainLines: ["menu", "1. A", "❯ 2. B", "3. C"],
  });
  assert.deepEqual(choiceClickChords(anchoredSnap, anchored[0]), ["up", "enter"]);
  assert.deepEqual(choiceClickChords(anchoredSnap, anchored[2]), ["down", "enter"]);

  // The fixture-shaped blocked menu from styledSnapshotFixture (1..=2,
  // anchor on 1) maps the second choice to one Down + Enter.
  const fixtureSnap = styledSnapshotFixture();
  assert.deepEqual(
    choiceClickChords(fixtureSnap, fixtureSnap.choices[1]),
    ["down", "enter"],
  );
  assert.deepEqual(
    choiceClickChords(fixtureSnap, fixtureSnap.choices[0]),
    ["enter"],
  );
});

test("choiceClickChords returns null for every unsound or stale target (R2)", () => {
  const footerChoices: TuiChoice[] = [
    { index: 1, label: "First", selected: true, line_index: 1 },
    { index: 2, label: "Second", selected: false, line_index: 2 },
  ];
  const footerSnap = choiceSnapshot({ choices: footerChoices, plainLines: [FOOTER_LINE] });

  // No active prompt: even a perfect footer menu is not click-answerable.
  const notPrompt = choiceSnapshot({
    choices: footerChoices,
    plainLines: [FOOTER_LINE],
    agentStatus: "idle",
    blockerVisible: false,
  });
  assert.equal(choiceClickChords(notPrompt, footerChoices[0]), null);
  const workingNoBlocker = choiceSnapshot({
    choices: footerChoices,
    plainLines: [FOOTER_LINE],
    agentStatus: "working",
    blockerVisible: false,
  });
  assert.equal(choiceClickChords(workingNoBlocker, footerChoices[0]), null);

  // Unnumbered glyph-only rows (Rust emits index:null with a selection glyph)
  // are rejected: arrow-walking them by number is unsound.
  const glyphRow: TuiChoice = { index: null, label: "glyph row", selected: true, line_index: 4 };
  const glyphSnap = choiceSnapshot({
    choices: [...footerChoices, glyphRow],
    plainLines: ["menu", "❯ glyph row"],
  });
  assert.equal(choiceClickChords(glyphSnap, glyphRow), null);

  // Index outside 1..=9 is not an emitted hotkey and the block is not 1..=N.
  const ten: TuiChoice = { index: 10, label: "Ten", selected: true, line_index: 1 };
  const tenSnap = choiceSnapshot({ choices: [ten], plainLines: ["10. Ten"] });
  assert.equal(choiceClickChords(tenSnap, ten), null);

  // Exact-identity resolution: a ghost object not in the snapshot, or a
  // same-label/different-line target, matches zero triples.
  const ghost: TuiChoice = { index: 1, label: "Ghost", selected: false, line_index: 9 };
  assert.equal(choiceClickChords(footerSnap, ghost), null);
  const wrongLine: TuiChoice = { index: 1, label: "First", selected: false, line_index: 7 };
  assert.equal(choiceClickChords(footerSnap, wrongLine), null);

  // Contiguous block but no selected anchor → no walk origin.
  const noAnchor: TuiChoice[] = [
    { index: 1, label: "A", selected: false, line_index: 1 },
    { index: 2, label: "B", selected: false, line_index: 2 },
  ];
  const noAnchorSnap = choiceSnapshot({ choices: noAnchor, plainLines: ["1. A", "2. B"] });
  assert.equal(choiceClickChords(noAnchorSnap, noAnchor[1]), null);

  // Contiguous block with two selected anchors is ambiguous.
  const twoAnchors: TuiChoice[] = [
    { index: 1, label: "A", selected: true, line_index: 1 },
    { index: 2, label: "B", selected: true, line_index: 2 },
  ];
  const twoAnchorSnap = choiceSnapshot({ choices: twoAnchors, plainLines: ["1. A", "2. B"] });
  assert.equal(choiceClickChords(twoAnchorSnap, twoAnchors[1]), null);

  // Gapped indices are not a contiguous 1..=N block and there is no footer.
  const gapped: TuiChoice[] = [
    { index: 1, label: "A", selected: true, line_index: 1 },
    { index: 3, label: "C", selected: false, line_index: 3 },
  ];
  const gappedSnap = choiceSnapshot({ choices: gapped, plainLines: ["1. A", "3. C"] });
  assert.equal(choiceClickChords(gappedSnap, gapped[1]), null);
});

test("R3 choiceClickChords: a live footer is authoritative (no Case B fallthrough); Case B needs one clean line-ordered 1..=N block", () => {
  // R3 P1-1a: a stray transcript `3. Run diagnostics` above a live [1-2]
  // footer. The footer governs the whole pane: in-range digits answer, the
  // out-of-range stray fails closed instead of falling through to the walk.
  const stray: TuiChoice[] = [
    { index: 3, label: "Run diagnostics", selected: false, line_index: 0 },
    { index: 1, label: "Option 1", selected: true, line_index: 2 },
    { index: 2, label: "Option 2", selected: false, line_index: 3 },
  ];
  const straySnap = choiceSnapshot({
    choices: stray,
    plainLines: [
      "3. Run diagnostics",
      "Which action do you want?",
      "❯ 1. Option 1",
      "  2. Option 2",
      "",
      "Select with numbers [1-2]. Then Enter to submit or Escape to cancel:",
    ],
  });
  assert.deepEqual(choiceClickChords(straySnap, stray[1]), ["1", "enter"]);
  assert.deepEqual(choiceClickChords(straySnap, stray[2]), ["2", "enter"]);
  assert.equal(
    choiceClickChords(straySnap, stray[0]),
    null,
    "the stray index 3 is outside the live [1-2] footer and must not fall through to Case B",
  );

  // R3 P1-1b: pane-wide numbering [3,1,2] in screen/line order is not a
  // 1..=N block, even though the index set is exactly {1,2,3}.
  const paneWide: TuiChoice[] = [
    { index: 3, label: "Three", selected: true, line_index: 1 },
    { index: 1, label: "One", selected: false, line_index: 2 },
    { index: 2, label: "Two", selected: false, line_index: 3 },
  ];
  const paneWideSnap = choiceSnapshot({
    choices: paneWide,
    plainLines: ["menu", "3. Three", "1. One", "2. Two"],
  });
  for (const choice of paneWide) {
    assert.equal(
      choiceClickChords(paneWideSnap, choice),
      null,
      `pane-wide [3,1,2] numbering rejects ${choice.label}`,
    );
  }

  // R3 P1-1c: indices 1..=2 but the rows are a transcript line and a menu
  // row separated by a large vertical gap: not one contiguous menu block.
  const farApart: TuiChoice[] = [
    { index: 1, label: "Transcript one", selected: true, line_index: 1 },
    { index: 2, label: "Menu two", selected: false, line_index: 12 },
  ];
  const gapSnap = choiceSnapshot({
    choices: farApart,
    plainLines: [
      "old transcript",
      "1. Transcript one",
      ...Array.from({ length: 9 }, (_, i) => `history line ${i}`),
      "menu header",
      "2. Menu two",
    ],
  });
  assert.equal(
    choiceClickChords(gapSnap, farApart[1]),
    null,
    "a line gap greater than 3 rows rejects the arrow walk",
  );

  // R3 P1-1d: a mixed unnumbered glyph-only row means the numbered rows are
  // not the whole menu; even a numbered target fails closed in Case B.
  const mixed: TuiChoice[] = [
    { index: 1, label: "Alpha", selected: true, line_index: 1 },
    { index: 2, label: "Beta", selected: false, line_index: 2 },
    { index: null, label: "glyph row", selected: false, line_index: 3 },
  ];
  const mixedSnap = choiceSnapshot({
    choices: mixed,
    plainLines: ["menu", "❯ 1. Alpha", "  2. Beta", "  ◆ glyph"],
  });
  assert.equal(
    choiceClickChords(mixedSnap, mixed[1]),
    null,
    "a mixed glyph row disables Case B for numbered targets too",
  );

  // The adjacent-row gap allowance (<= 3 line rows) keeps menus whose items
  // wrap a description line or two walkable.
  const wrapped: TuiChoice[] = [
    { index: 1, label: "Alpha", selected: true, line_index: 1 },
    { index: 2, label: "Beta", selected: false, line_index: 4 },
  ];
  const wrappedSnap = choiceSnapshot({
    choices: wrapped,
    plainLines: ["menu", "❯ 1. Alpha", "wrap line a", "wrap line b", "  2. Beta"],
  });
  assert.deepEqual(
    choiceClickChords(wrappedSnap, wrapped[1]),
    ["down", "enter"],
    "a 3-row gap from wrapped description lines still walks",
  );
});

test("R3 choiceFooterRange counts the cancel hint in UTF-8 bytes, matching Rust screen.rs", () => {
  // 30 CJK chars: 44 UTF-16 code units (the old JS .length check accepted
  // it) but 104 UTF-8 bytes, over Rust's 80-byte `hint.len()` limit.
  const multibyteHint = `Esc to cancel ${"取".repeat(30)}`;
  assert.equal(multibyteHint.length, 44, "the fixture is short in JS string length");
  assert.equal(new TextEncoder().encode(multibyteHint).length, 104, "but over the 80-byte Rust limit");
  assert.equal(choiceFooterRange(["question", FOOTER_LINE, multibyteHint]), null);

  // 20 CJK chars: 74 UTF-8 bytes total — still inside the byte budget.
  const fitHint = `Esc to cancel ${"取".repeat(20)}`;
  assert.equal(new TextEncoder().encode(fitHint).length, 74);
  assert.deepEqual(choiceFooterRange(["question", FOOTER_LINE, fitHint]), { lo: 1, hi: 3 });
});

test("pinnedGuardRefusal accepts the clicked guard and refuses every moved/withheld guard (R2)", () => {
  const clicked = "0x000000000000000a";
  const current = capsFor(styledSnapshotFixture("t1", clicked));
  // Same live guard: no refusal.
  assert.equal(pinnedGuardRefusal(current, clicked, "changed"), null);
  // Click captured no guard (defensive): refuse.
  const noGuardClick = pinnedGuardRefusal(current, null, "changed");
  assert.equal(noGuardClick?.ok, false);
  if (noGuardClick && !noGuardClick.ok) assert.equal(noGuardClick.staleGuard, undefined);

  // A later screen with a different live guard: plain changed refusal (no
  // stale marker), so the view shows the failed-action banner.
  const moved = capsFor(styledSnapshotFixture("t1", "0x000000000000000b"));
  const movedRefusal = pinnedGuardRefusal(moved, clicked, "screen changed");
  assert.deepEqual(movedRefusal, { ok: false, message: "screen changed" });

  // The newest snapshot predates the answered action: the guard is withheld
  // as stale_after_action and the refusal keeps its staleGuard marker.
  const staleCaps = withStaleGuard(current);
  const staleRefusal = pinnedGuardRefusal(staleCaps, clicked, "screen changed");
  assert.equal(staleRefusal?.ok, false);
  if (staleRefusal && !staleRefusal.ok) {
    assert.equal(staleRefusal.staleGuard, true);
    assert.match(staleRefusal.message, /上一个动作之后的屏幕快照尚未刷新成功/);
  }

  // Plain-text fidelity withholds the guard for another reason: plain
  // changed refusal rather than a stale banner.
  const plainCaps = capsFor(plainTextSnapshotFixture("t1"));
  const plainRefusal = pinnedGuardRefusal(plainCaps, clicked, "screen changed");
  assert.deepEqual(plainRefusal, { ok: false, message: "screen changed" });
});

test("state machine reducers handle 409 guard_mismatch auto-refresh without retry, 403, and 401", () => {
  let disc: AgentDiscoveryState = { kind: "loading", includeAll: false };
  disc = reduceDiscovery(disc, {
    type: "fetch_succeeded",
    includeAll: false,
    agents: sampleDiscoveredTerminals(),
    nowMs: 1_000,
  });
  assert.equal(disc.kind, "ready");
  disc = reduceDiscovery(disc, {
    type: "fetch_failed",
    includeAll: false,
    error: classifyAgentHttpError(401, "unauthorized", "read"),
  });
  assert.equal(disc.kind, "unauthorized");

  let snap: SnapshotLoadState = { kind: "idle" };
  snap = reduceSnapshot(snap, { type: "selected", address: "n252/t7" });
  assert.equal(snap.kind, "loading");
  snap = reduceSnapshot(snap, {
    type: "fetch_failed",
    address: "n252/t7",
    error: classifyAgentHttpError(
      403,
      "forbidden: read-only viewer cannot snapshot external terminal n252/t7",
      "read",
    ),
  });
  assert.equal(snap.kind, "forbidden_external");

  const styled = styledSnapshotFixture("t1", "0x1111111111111111");
  const caps = evaluateActionCapabilities(
    { kind: "operator" },
    false,
    { kind: "ready", address: "t1", snapshot: styled, capturedAtMs: 5_000 },
    "t1",
  );
  const built = buildSendKeysAction({
    keys: ["enter"],
    useGuard: true,
    capabilities: caps,
  });
  assert.equal(built.ok, true);
  if (!built.ok) return;

  let act = reduceAction(
    { kind: "idle" },
    { type: "submit_started", address: "t1", action: built.action },
  );
  assert.equal(act.kind, "submitting");

  act = reduceAction(act, {
    type: "submit_failed",
    address: "t1",
    action: built.action,
    error: classifyAgentHttpError(
      409,
      "guard_mismatch: terminal t1 screen changed (expected 0x1111111111111111, got 0x2222222222222222)",
      "write",
    ),
  });
  assert.equal(act.kind, "conflict_guard_mismatch");
  if (act.kind === "conflict_guard_mismatch") {
    assert.equal(act.refreshPhase, "refreshing");
    assert.equal(act.staleGuard, "0x1111111111111111");
    assert.equal(act.reportedGuard, "0x2222222222222222");
  }

  act = reduceAction(act, {
    type: "conflict_snapshot_refreshed",
    address: "t1",
    freshGuard: "0x3333333333333333",
  });
  assert.equal(act.kind, "conflict_guard_mismatch");
  if (act.kind === "conflict_guard_mismatch") {
    assert.equal(act.refreshPhase, "refreshed");
    assert.equal(act.freshGuard, "0x3333333333333333");
  }

  // Passive 403 on write maps cleanly to forbidden_readonly
  act = reduceAction(act, {
    type: "submit_failed",
    address: "t1",
    action: built.action,
    error: classifyAgentHttpError(403, "read-only viewer token cannot mutate state", "write"),
  });
  assert.equal(act.kind, "forbidden_readonly");
});

test("reduceSnapshot preserves snapshot identity across unchanged polls", () => {
  const first = styledSnapshotFixture("t1", "0xaaaa111122223333");
  const duplicate = styledSnapshotFixture("t1", "0xaaaa111122223333");
  let state = reduceSnapshot(
    { kind: "idle" },
    { type: "fetch_succeeded", address: "t1", snapshot: first, nowMs: 10_000 },
  );
  assert.equal(state.kind, "ready");
  const unchangedWithinWindow = reduceSnapshot(state, {
    type: "fetch_succeeded",
    address: "t1",
    snapshot: duplicate,
    nowMs: 12_000,
  });
  assert.equal(unchangedWithinWindow, state);

  const unchangedAfterWindow = reduceSnapshot(state, {
    type: "fetch_succeeded",
    address: "t1",
    snapshot: duplicate,
    nowMs: 30_000,
  });
  assert.equal(unchangedAfterWindow.kind, "ready");
  if (unchangedAfterWindow.kind === "ready") {
    assert.equal(unchangedAfterWindow.snapshot, first);
    assert.equal(unchangedAfterWindow.capturedAtMs, 30_000);
  }
});

// ---------------------------------------------------------------------------
// Wave-AR AR-4A Observability Stream, Incremental Cursor & Telemetry Tests
// ---------------------------------------------------------------------------

function makeSampleEventsReport(
  overrides: Partial<FusedEventsReport> = {},
): FusedEventsReport {
  return {
    address: "t1",
    engine: "claude",
    session: {
      path: "/home/tiger/.claude/projects/repo/sess-1.jsonl",
      format: "claude_jsonl",
      method: "process_open_fd",
      confidence: "exact_fd",
      native_session_id: "sess-1",
      cwd: "/repo",
    },
    fidelity: "session_enriched",
    summary: {
      health: { health: "busy" },
      discovery_status: {
        status: "attached",
        method: "process_open_fd",
        confidence: "exact_fd",
      },
      sources_observed: ["herdr_pty", "native_session", "proc_tree"],
      turn_count: 2,
      tool_call_count: 3,
      tool_error_count: 0,
      error_count: 0,
      blocked_count: 0,
      in_flight_tools: [
        {
          tool_call_id: "toolu_1",
          tool_name: "Bash",
          summary: "cargo test -p spawn-core",
          started_at_ms: 1_700_000_001_000,
        },
      ],
      usage_totals: {
        last_model: "claude-opus-4-6",
        input_tokens: 12_400,
        output_tokens: 1_850,
        cache_read_tokens: 8_200,
        cache_write_tokens: 400,
      },
      first_event_at_ms: 1_700_000_000_000,
      last_event_at_ms: 1_700_000_002_000,
      last_tool_name: "Bash",
      last_error: null,
    },
    process_tree: {
      leader_pid: 101,
      process_count: 3,
      child_count: 2,
      total_rss_kib: 150 * 1024,
      active_leaf_command: "cargo test -p spawn-core",
      processes: [
        {
          pid: 101,
          ppid: 100,
          comm: "claude",
          state: "S",
          rss_kib: 100 * 1024,
          command: "claude --resume sess-1",
        },
        {
          pid: 102,
          ppid: 101,
          comm: "cargo",
          state: "R",
          rss_kib: 50 * 1024,
          command: "cargo test -p spawn-core",
        },
      ],
    },
    latest_key: "native:ev-2",
    cursor_reset: false,
    count: 2,
    truncated: false,
    events: [
      {
        canonical_key: "native:ev-1",
        timestamp_ms: 1_700_000_000_000,
        fidelity: "session_enriched",
        origins: ["native_session"],
        kind: { kind: "user_input", summary: "run tests" },
        session_id: "sess-1",
        terminal_address: "t1",
      },
      {
        canonical_key: "native:ev-2",
        timestamp_ms: 1_700_000_001_000,
        fidelity: "session_enriched",
        origins: ["native_session"],
        kind: {
          kind: "tool_started",
          tool_call_id: "toolu_1",
          tool_name: "Bash",
          summary: "cargo test -p spawn-core",
        },
        session_id: "sess-1",
        terminal_address: "t1",
      },
    ],
    ...overrides,
  };
}

test("parseAgentsListResponse parses optional AR-4A session and telemetry fields cleanly", () => {
  const payload = {
    agents: [
      {
        ...sampleDiscoveredTerminals()[0],
        session: {
          path: "/home/tiger/.claude/projects/repo/sess-1.jsonl",
          format: "claude_jsonl",
          method: "process_open_fd",
          confidence: "exact_fd",
          native_session_id: "sess-1",
          cwd: "/repo",
        },
        telemetry: {
          process_count: 3,
          child_count: 2,
          total_rss_kib: 153600,
          active_command: "cargo test",
          discovery_status: {
            status: "attached",
            method: "process_open_fd",
            confidence: "exact_fd",
          },
          session_bytes: 4096,
          session_mtime_ms: 1_700_000_002_000,
        },
      },
    ],
    count: 1,
  };
  const parsed = parseAgentsListResponse(payload);
  assert.equal(parsed.count, 1);
  assert.equal(parsed.agents[0].session?.format, "claude_jsonl");
  assert.equal(parsed.agents[0].telemetry?.child_count, 2);
  assert.equal(parsed.agents[0].telemetry?.total_rss_kib, 153600);
  assert.equal(parsed.agents[0].telemetry?.active_command, "cargo test");
});

test("agentEventsUrl, validateAfterKey, and fetchAgentEventsWithFetch enforce AR-4A contracts and ETags", async () => {
  assert.equal(agentEventsUrl("t1"), "/api/agents/t1/events");
  assert.equal(
    agentEventsUrl("n252/t7", { limit: 100, afterKey: "native:ev-2" }),
    "/api/agents/n252%2Ft7/events?limit=100&after_key=native%3Aev-2",
  );
  assert.equal(validateAfterKey("native:ev-1"), true);
  assert.equal(validateAfterKey(""), false);
  assert.equal(validateAfterKey("bad\nkey"), false);
  assert.equal(validateAfterKey("a".repeat(257)), false);

  assert.throws(() => agentEventsUrl("t1", { limit: 0 }));
  assert.throws(() => agentEventsUrl("t1", { limit: 1001 }));
  assert.throws(() => agentEventsUrl("t1", { afterKey: "" }));
  assert.throws(() => agentEventsUrl("../bad", {}));

  const seenUrls: string[] = [];
  const cache = new Map<string, AgentEtagEntry<FusedEventsReport>>();
  let unauthorizedCount = 0;
  const report = makeSampleEventsReport();

  // Invalid afterKey fails closed before network call
  const invalidClientRes = await fetchAgentEventsWithFetch(
    async () => {
      throw new Error("should not reach network");
    },
    {},
    "t1",
    { afterKey: "bad\u0007key" },
  );
  assert.equal(invalidClientRes.ok, false);
  if (!invalidClientRes.ok) {
    assert.equal(invalidClientRes.error.kind, "bad_request");
  }

  let step = 0;
  const fetcher: AgentFetch = async (url, init) => {
    seenUrls.push(url);
    const headers = init.headers as Record<string, string>;
    step += 1;
    if (step === 1) {
      return fakeResponse(200, report, { ETag: '"ev-1"' });
    }
    if (step === 2) {
      assert.equal(headers["If-None-Match"], '"ev-1"');
      return fakeResponse(304, null);
    }
    if (step === 3) {
      return fakeResponse(403, { error: "external terminal forbidden for ReadOnlyViewer" });
    }
    return fakeResponse(401, { error: "expired token" });
  };

  const first = await fetchAgentEventsWithFetch(fetcher, { Authorization: "Bearer tok" }, "t1", {
    limit: 50,
    afterKey: "native:ev-0",
    etagCache: cache,
    onUnauthorized: () => {
      unauthorizedCount += 1;
    },
  });
  assert.equal(first.ok, true);
  assert.equal(
    seenUrls[0],
    "/api/agents/t1/events?limit=50&after_key=native%3Aev-0",
  );

  const cached304 = await fetchAgentEventsWithFetch(fetcher, {}, "t1", {
    limit: 50,
    afterKey: "native:ev-0",
    etagCache: cache,
  });
  assert.equal(cached304.ok, true);
  if (cached304.ok) {
    assert.equal(cached304.data.latest_key, "native:ev-2");
    assert.equal(cached304.data.events.length, 2);
  }

  const forbidden = await fetchAgentEventsWithFetch(fetcher, {}, "n252/t7", {});
  assert.equal(forbidden.ok, false);
  if (!forbidden.ok) {
    assert.equal(forbidden.error.kind, "forbidden_external");
  }

  const unauth = await fetchAgentEventsWithFetch(fetcher, {}, "t1", {
    onUnauthorized: () => {
      unauthorizedCount += 1;
    },
  });
  assert.equal(unauth.ok, false);
  assert.equal(unauthorizedCount, 1);

  // Verify omitted cursor_reset and cumulative defaults work cleanly
  const minimalUsageReport = parseFusedEventsReport({
    ...report,
    cursor_reset: undefined,
    events: [
      {
        canonical_key: "claude:cost-state",
        timestamp_ms: null,
        fidelity: "session_enriched",
        origins: ["native_session"],
        kind: {
          kind: "usage_recorded",
          model: "claude-opus-4-6",
          input_tokens: 100,
          output_tokens: 50,
          cache_read_tokens: 0,
          cache_write_tokens: 0,
        },
        session_id: "sess-1",
        terminal_address: "t1",
      },
    ],
  });
  assert.equal(minimalUsageReport.cursor_reset, false);
  assert.equal(minimalUsageReport.events[0].kind.kind, "usage_recorded");
  if (minimalUsageReport.events[0].kind.kind === "usage_recorded") {
    assert.equal(minimalUsageReport.events[0].kind.cumulative, false);
  }
});

test("reduceAgentEvents handles incremental after_key appends, in-place updates, cursor_reset, and screen_only replacement", () => {
  let state: AgentEventsLoadState = { kind: "idle" };
  state = reduceAgentEvents(state, { type: "selected", address: "t1" });
  assert.equal(state.kind, "loading");

  // 1. Initial full fetch (requestedAfterKey = null)
  const initialReport = makeSampleEventsReport();
  state = reduceAgentEvents(state, {
    type: "fetch_succeeded",
    address: "t1",
    requestedAfterKey: null,
    report: initialReport,
    nowMs: 10_000,
  });
  assert.equal(state.kind, "ready");
  let data = eventsDataFromState(state, "t1");
  assert.ok(data);
  assert.equal(data.events.length, 2);
  assert.equal(data.latest_key, "native:ev-2");
  assert.equal(data.cursorResetCount, 0);

  // Guard against cross-address leaks on frame 0
  assert.equal(eventsDataFromState(state, "t2"), null);

  // 2. Quiet incremental poll (no new events, same summary) keeps object identity within 15s
  const quietIncremental = makeSampleEventsReport({
    latest_key: "native:ev-2",
    count: 0,
    events: [],
  });
  const afterQuiet = reduceAgentEvents(state, {
    type: "fetch_succeeded",
    address: "t1",
    requestedAfterKey: "native:ev-2",
    report: quietIncremental,
    nowMs: 12_000,
  });
  assert.strictEqual(afterQuiet, state);

  // 3. Delta poll appends new event + updates in-place duplicate without duplication
  const deltaEvent: FusedAgentEvent = {
    canonical_key: "native:ev-3",
    timestamp_ms: 1_700_000_003_000,
    fidelity: "session_enriched",
    origins: ["native_session"],
    kind: {
      kind: "tool_completed",
      tool_call_id: "toolu_1",
      tool_name: "Bash",
      ok: true,
      duration_ms: 1200,
      summary: "ok",
    },
    session_id: "sess-1",
    terminal_address: "t1",
  };
  const updatedEv2: FusedAgentEvent = {
    ...initialReport.events[1],
    origins: ["herdr_pty", "native_session"],
  };
  state = reduceAgentEvents(afterQuiet, {
    type: "fetch_succeeded",
    address: "t1",
    requestedAfterKey: "native:ev-2",
    report: makeSampleEventsReport({
      latest_key: "native:ev-3",
      count: 2,
      events: [updatedEv2, deltaEvent],
    }),
    nowMs: 14_000,
  });
  data = eventsDataFromState(state, "t1");
  assert.ok(data);
  assert.deepEqual(
    data.events.map((e) => e.canonical_key),
    ["native:ev-1", "native:ev-2", "native:ev-3"],
  );
  assert.deepEqual(data.events[1].origins, ["herdr_pty", "native_session"]);
  assert.equal(data.latest_key, "native:ev-3");

  // 4. cursor_reset = true wipes stale events and replaces cleanly + increments cursorResetCount
  const resetEvent: FusedAgentEvent = {
    canonical_key: "native:fresh-1",
    timestamp_ms: 1_700_000_010_000,
    fidelity: "session_enriched",
    origins: ["native_session"],
    kind: { kind: "turn_started", turn_id: "turn-9" },
    session_id: "sess-2",
    terminal_address: "t1",
  };
  state = reduceAgentEvents(state, {
    type: "fetch_succeeded",
    address: "t1",
    requestedAfterKey: "native:ev-3",
    report: makeSampleEventsReport({
      latest_key: "native:fresh-1",
      cursor_reset: true,
      count: 1,
      events: [resetEvent],
    }),
    nowMs: 20_000,
  });
  data = eventsDataFromState(state, "t1");
  assert.ok(data);
  assert.deepEqual(
    data.events.map((e) => e.canonical_key),
    ["native:fresh-1"],
  );
  assert.equal(data.latest_key, "native:fresh-1");
  assert.equal(data.cursorResetCount, 1);
  assert.equal(data.lastCursorResetAtMs, 20_000);

  // 5. Full window screen_only refresh (requestedAfterKey = null, latest_key = null) replaces window
  const screenOnlyEvent: FusedAgentEvent = {
    canonical_key: "screen:0011223344556677:working",
    timestamp_ms: 1_700_000_020_000,
    fidelity: "screen_only",
    origins: ["herdr_pty"],
    kind: { kind: "process_state", status: "working", rule: "spinner" },
    session_id: null,
    terminal_address: "t1",
  };
  state = reduceAgentEvents(state, {
    type: "fetch_succeeded",
    address: "t1",
    requestedAfterKey: null,
    report: makeSampleEventsReport({
      fidelity: "screen_only",
      session: null,
      latest_key: null,
      cursor_reset: false,
      count: 1,
      events: [screenOnlyEvent],
    }),
    nowMs: 25_000,
  });
  data = eventsDataFromState(state, "t1");
  assert.ok(data);
  assert.deepEqual(
    data.events.map((e) => e.canonical_key),
    ["screen:0011223344556677:working"],
  );
  assert.equal(data.latest_key, null);

  // 6. Transient failure retains previous data on error
  state = reduceAgentEvents(state, {
    type: "fetch_failed",
    address: "t1",
    error: classifyAgentHttpError(503, "busy", "read"),
  });
  assert.equal(state.kind, "error");
  assert.equal(eventsDataFromState(state, "t1")?.events.length, 1);
});

test("observability formatters describe all AgentHealth, SessionDiscoveryStatus, Usage, and RSS variants cleanly in zh & en", () => {
  assert.equal(formatRssKib(512), "512 KiB");
  assert.equal(formatRssKib(150 * 1024), "150 MiB");
  assert.equal(formatRssKib(2 * 1024 * 1024), "2.00 GiB");
  assert.equal(formatTokenCount(950), "950");
  assert.equal(formatTokenCount(12_400), "12.4k");
  assert.equal(formatTokenCount(2_500_000), "2.50M");
  assert.equal(formatDurationCompact(450), "450ms");
  assert.equal(formatDurationCompact(320_000), "5m 20s");

  const healthCases: AgentHealth[] = [
    { health: "healthy" },
    { health: "busy" },
    { health: "blocked", rule: "question_menu" },
    { health: "stalled", silent_ms: 360_000 },
    { health: "erroring", error_count: 3 },
    { health: "degraded", reason: "session read failed" },
    { health: "exited" },
  ];
  for (const h of healthCases) {
    const zh = describeAgentHealth(h, "zh");
    const en = describeAgentHealth(h, "en");
    assert.ok(zh.label.length > 0);
    assert.ok(en.label.length > 0);
    assert.equal(zh.tone, en.tone);
  }
  assert.equal(describeAgentHealth({ health: "busy" }, "zh").live, true);
  assert.equal(describeAgentHealth({ health: "erroring", error_count: 2 }, "en").tone, "danger");

  const discoveryCases: SessionDiscoveryStatus[] = [
    { status: "attached", method: "process_open_fd", confidence: "exact_fd" },
    { status: "no_live_pid" },
    { status: "remote_terminal_unscanned" },
    { status: "no_matching_session_file", scanned_roots: 4 },
    { status: "read_failed", reason: "permission denied" },
  ];
  for (const d of discoveryCases) {
    assert.ok(describeSessionDiscovery(d, "zh").label.length > 0);
    assert.ok(describeSessionDiscovery(d, "en").label.length > 0);
  }

  const report = makeSampleEventsReport();
  const formattedTool = describeFusedEvent(report.events[1], "zh");
  assert.equal(formattedTool.tone, "info");
  assert.match(formattedTool.badge, /Bash/);
  assert.equal(formattedTool.text, "cargo test -p spawn-core");
});

function makeSampleQueueItem(overrides: Partial<AgentQueueItem> = {}): AgentQueueItem {
  return {
    id: 101,
    terminal_address: "t1",
    agent_id: "codex-agent-1",
    session_id: "sess-1",
    managed_session_id: "spawn-sess-1",
    idempotency_key: "webq-sample-1",
    mode: "queue",
    text: "run cargo test",
    position: 10,
    status: "queued",
    principal: "admin",
    revision: 1,
    error: null,
    created_at_ms: 1_700_000_000_000,
    updated_at_ms: 1_700_000_000_000,
    claimed_at_ms: null,
    lease_ms: 60_000,
    delivered_at_ms: null,
    ...overrides,
  };
}

test("AR-4C queue validators and URL builders enforce strict contracts", () => {
  assert.equal(validateQueueItemId(1), true);
  assert.equal(validateQueueItemId(0), false);
  assert.equal(validateQueueItemId(-5), false);
  assert.equal(validateQueueItemId(1.5), false);

  assert.equal(validateQueueText("hello", false).ok, true);
  assert.equal(validateQueueText("", false).ok, false);
  assert.equal(validateQueueText("", true).ok, true);
  assert.equal(validateQueueText("a".repeat(MAX_QUEUE_TEXT_BYTES + 1), false).ok, false);

  assert.equal(validateQueueKey("valid-key_1").ok, true);
  assert.equal(validateQueueKey("invalid key\n").ok, false);
  assert.equal(validateQueueKey("k".repeat(MAX_QUEUE_KEY_BYTES + 1)).ok, false);
  const generatedKey = generateQueueIdempotencyKey("ar4c");
  assert.ok(generatedKey.startsWith("ar4c-"));
  assert.equal(validateQueueKey(generatedKey).ok, true);

  assert.equal(agentQueueListUrl("t1"), "/api/agents/t1/queue");
  assert.equal(agentQueueListUrl("m1:t1", { all: true, limit: 25 }), "/api/agents/m1%3At1/queue?all=true&limit=25");
  assert.equal(agentQueueItemUrl("t1", 42), "/api/agents/t1/queue/42");
  assert.equal(agentQueueReorderUrl("t1", 42), "/api/agents/t1/queue/42/reorder");
  assert.equal(agentQueuePromoteUrl("t1", 42), "/api/agents/t1/queue/42/promote");
  assert.equal(agentQueueRequeueUrl("t1", 42), "/api/agents/t1/queue/42/requeue");
  assert.equal(agentQueueDrainUrl("t1"), "/api/agents/t1/queue/drain");
  assert.equal(agentEventsSyncUrl("t1"), "/api/agents/t1/events/sync");

  assert.throws(() => agentQueueListUrl("../bad"));
  assert.throws(() => agentQueueListUrl("t1", { limit: 201 }));
  assert.throws(() => agentQueueItemUrl("t1", 0));
  assert.throws(() => agentQueueReorderUrl("t1", -1));
});

test("AR-4C wire parsers decode queue items, outcomes, reorder results, and events sync fail-closed", () => {
  const withoutLease = makeSampleQueueItem();
  delete (withoutLease as unknown as Record<string, unknown>).lease_ms;
  const parsedItem = parseAgentQueueItem(withoutLease);
  assert.equal(parsedItem.lease_ms, DEFAULT_QUEUE_LEASE_MS);

  const list = parseAgentQueueList({
    address: "t1",
    count: 1,
    queued_count: 1,
    items: [makeSampleQueueItem()],
  });
  assert.equal(list.items.length, 1);

  const envelope = parseAgentQueueItemEnvelope({ item: makeSampleQueueItem({ id: 7 }) });
  assert.equal(envelope.id, 7);

  const reorder = parseAgentQueueReorderResult({
    item: makeSampleQueueItem({ id: 7, position: 1 }),
    items: [makeSampleQueueItem({ id: 7, position: 1 }), makeSampleQueueItem({ id: 8, position: 2 })],
  });
  assert.equal(reorder.items.length, 2);

  const dispatchOut = parseAgentQueueDispatchOutcome({
    item: makeSampleQueueItem({ status: "delivered", mode: "auto" }),
    replayed: true,
    dispatched: true,
    delivery: null,
    interrupt: null,
  });
  assert.equal(dispatchOut.replayed, true);
  assert.equal(dispatchOut.dispatched, true);

  const drainOut = parseAgentQueueDrainOutcome({
    drained: false,
    reason: "agent_busy",
    item: makeSampleQueueItem(),
    delivery: null,
  });
  assert.equal(drainOut.drained, false);
  assert.equal(drainOut.reason, "agent_busy");

  const syncSummary = parseAgentLedgerSyncSummary({
    address: "t1",
    agent_id: "a1",
    session_id: "s1",
    fidelity: "session_enriched",
    received: 5,
    inserted: 3,
    deduplicated: 2,
    latest_key: "k-5",
    latest_event_id: 55,
  });
  assert.equal(syncSummary.inserted, 3);
  assert.equal(syncSummary.latest_event_id, 55);

  assert.throws(() => parseAgentQueueItem({ id: 0 }));
  assert.throws(() => parseAgentQueueList({ address: "t1", items: "bad" }));
  assert.throws(() => parseAgentLedgerSyncSummary({ address: "t1", fidelity: "bogus" }));
});

test("buildQueueDispatchRequest honors mode rules, PlainTextOnly, exited terminals, and ReadOnlyViewer", () => {
  const styledSnap = styledSnapshotFixture();
  const plainSnap = plainTextSnapshotFixture("t1");
  const exitedSnap: TuiSnapshot = {
    ...styledSnap,
    live_state: { state: "exited", cause: { kind: "code", code: 0 } },
  };
  const styledCaps = evaluateActionCapabilities(
    { kind: "operator" },
    false,
    { kind: "ready", address: "t1", snapshot: styledSnap, fetchedAtMs: 1 },
    "t1",
  );
  const plainCaps = evaluateActionCapabilities(
    { kind: "operator" },
    false,
    { kind: "ready", address: "t1", snapshot: plainSnap, fetchedAtMs: 1 },
    "t1",
  );
  const exitedCaps = evaluateActionCapabilities(
    { kind: "operator" },
    false,
    { kind: "ready", address: "t1", snapshot: exitedSnap, fetchedAtMs: 1 },
    "t1",
  );
  const viewerCaps = evaluateActionCapabilities(
    { kind: "viewer", expMs: null, rawToken: "sv1.a.b" },
    false,
    { kind: "ready", address: "t1", snapshot: styledSnap, fetchedAtMs: 1 },
    "t1",
  );

  // Viewer is always blocked fail-closed
  assert.equal(
    buildQueueDispatchRequest({
      mode: "queue",
      text: "hi",
      key: "k1",
      guardOption: "none",
      capabilities: viewerCaps,
    }).ok,
    false,
  );

  // queue rejects expected_guard & force, succeeds even on exited terminals
  assert.equal(
    buildQueueDispatchRequest({
      mode: "queue",
      text: "later",
      key: "k2",
      guardOption: "expected_guard",
      capabilities: styledCaps,
    }).ok,
    false,
  );
  assert.equal(
    buildQueueDispatchRequest({
      mode: "queue",
      text: "later",
      key: "k2",
      guardOption: "force",
      capabilities: styledCaps,
    }).ok,
    false,
  );
  const exitedQueueReq = buildQueueDispatchRequest({
    mode: "queue",
    text: "later",
    key: "k3",
    guardOption: "none",
    capabilities: exitedCaps,
  });
  assert.equal(exitedQueueReq.ok, true);
  if (exitedQueueReq.ok) {
    assert.deepEqual(exitedQueueReq.request, { mode: "queue", key: "k3", text: "later" });
  }
  assert.equal(
    buildQueueDispatchRequest({
      mode: "auto",
      text: "now",
      key: "k4",
      guardOption: "none",
      capabilities: exitedCaps,
    }).ok,
    false,
  );

  // PlainTextOnly rejects expected_guard, allows none/force
  assert.equal(
    buildQueueDispatchRequest({
      mode: "auto",
      text: "hello",
      key: "k5",
      guardOption: "expected_guard",
      capabilities: plainCaps,
    }).ok,
    false,
  );
  const forceReq = buildQueueDispatchRequest({
    mode: "steer",
    text: "steer!",
    key: "k6",
    guardOption: "force",
    capabilities: plainCaps,
  });
  assert.equal(forceReq.ok, true);
  if (forceReq.ok) {
    assert.deepEqual(forceReq.request, { mode: "steer", key: "k6", text: "steer!", force: true });
  }

  // interrupt allows empty text and omits text field
  const pureInterrupt = buildQueueDispatchRequest({
    mode: "interrupt",
    text: "",
    key: "k7",
    guardOption: "expected_guard",
    capabilities: styledCaps,
  });
  assert.equal(pureInterrupt.ok, true);
  if (pureInterrupt.ok) {
    assert.deepEqual(pureInterrupt.request, {
      mode: "interrupt",
      key: "k7",
      expected_guard: styledSnap.guard,
    });
    assert.equal("text" in pureInterrupt.request, false);
  }
});

test("AR-4C mock fetch helpers handle DELETE bodyless, reorder URL, ETag 304, 409 conflicts, 403 RBAC, and events/sync", async () => {
  const queueCache = new Map<string, AgentEtagEntry<AgentQueueList>>();
  const sampleItem = makeSampleQueueItem({ id: 12 });
  const sampleList: AgentQueueList = { address: "t1", count: 1, queued_count: 1, items: [sampleItem] };

  // 1. GET /queue with 200 -> 304 ETag reuse -> 403 forbidden_external
  let callIdx = 0;
  const listFetch: AgentFetch = async (url, init) => {
    callIdx += 1;
    assert.equal(url, "/api/agents/t1/queue?all=true&limit=50");
    if (callIdx === 1) {
      return fakeResponse(200, sampleList, { ETag: '"q-v1"' });
    }
    if (callIdx === 2) {
      assert.equal(init?.headers["If-None-Match"], '"q-v1"');
      return fakeResponse(304, "");
    }
    return fakeResponse(403, { error: "external terminal cannot be viewed by ReadOnlyViewer" });
  };
  const r1 = await fetchAgentQueueListWithFetch(listFetch, { Authorization: "Bearer tok" }, "t1", {
    all: true,
    limit: 50,
    etagCache: queueCache,
  });
  assert.equal(r1.ok, true);
  const r2 = await fetchAgentQueueListWithFetch(listFetch, { Authorization: "Bearer tok" }, "t1", {
    all: true,
    limit: 50,
    etagCache: queueCache,
  });
  assert.equal(r2.ok && r1.ok && r2.data === r1.data, true);
  const r3 = await fetchAgentQueueListWithFetch(listFetch, { Authorization: "Bearer tok" }, "t1", {
    all: true,
    limit: 50,
    etagCache: queueCache,
  });
  assert.equal(!r3.ok && r3.error.kind === "forbidden_external", true);

  // 2. GET /queue/<id>
  const itemRes = await fetchAgentQueueItemWithFetch(
    async (url) => {
      assert.equal(url, "/api/agents/t1/queue/12");
      return fakeResponse(200, sampleItem);
    },
    {},
    "t1",
    12,
  );
  assert.equal(itemRes.ok && itemRes.data.id === 12, true);

  // 3. POST /queue: 202 queued + 409 idempotency_conflict + 409 screen guard mismatch + 409 styled VT + 403 readonly
  const dispatch202 = await postAgentQueueDispatchWithFetch(
    async (url, init) => {
      assert.equal(url, "/api/agents/t1/queue");
      assert.equal(init?.method, "POST");
      assert.equal(init?.headers["Idempotency-Key"], "key-1");
      assert.equal(init?.headers["Content-Type"], "application/json");
      return fakeResponse(202, {
        item: sampleItem,
        replayed: false,
        dispatched: false,
        delivery: null,
        interrupt: null,
      });
    },
    {},
    "t1",
    { mode: "queue", key: "key-1", text: "hi" },
  );
  assert.equal(dispatch202.ok && !dispatch202.data.dispatched, true);

  const conflictIdem = await postAgentQueueDispatchWithFetch(
    async () =>
      fakeResponse(409, { error: "idempotency key 'key-1' reused with different request parameters" }),
    {},
    "t1",
    { mode: "queue", key: "key-1", text: "different" },
  );
  assert.equal(!conflictIdem.ok && conflictIdem.error.kind === "idempotency_conflict", true);

  const conflictGuard = await postAgentQueueDispatchWithFetch(
    async () =>
      fakeResponse(409, {
        error: "screen guard mismatch: expected 0xaaaabbbbccccdddd, got 0x1111222233334444",
      }),
    {},
    "t1",
    { mode: "auto", key: "k2", text: "hi", expected_guard: "0xaaaabbbbccccdddd" },
  );
  assert.equal(
    !conflictGuard.ok &&
      conflictGuard.error.kind === "guard_mismatch" &&
      conflictGuard.error.expectedGuard === "0xaaaabbbbccccdddd" &&
      conflictGuard.error.actualGuard === "0x1111222233334444",
    true,
  );

  const conflictVt = await postAgentQueueDispatchWithFetch(
    async () =>
      fakeResponse(409, {
        error: "guard requires styled VT fidelity (PlainTextOnly cannot enforce expected_guard)",
      }),
    {},
    "t1",
    { mode: "auto", key: "k3", text: "hi", expected_guard: "0x1111" },
  );
  assert.equal(!conflictVt.ok && conflictVt.error.kind === "unobservable_selection", true);

  // 4. PATCH /queue/<id> sends only { text }
  const patched = await patchAgentQueueItemWithFetch(
    async (url, init) => {
      assert.equal(url, "/api/agents/t1/queue/12");
      assert.equal(init?.method, "PATCH");
      assert.deepEqual(JSON.parse(init?.body ?? ""), { text: "edited" });
      return fakeResponse(200, { item: makeSampleQueueItem({ id: 12, text: "edited", revision: 2 }) });
    },
    {},
    "t1",
    12,
    "edited",
  );
  assert.equal(patched.ok && patched.data.revision === 2, true);

  // 5. DELETE /queue/<id> sends canonical DELETE with NO body and NO Content-Type header
  const deleted = await deleteAgentQueueItemWithFetch(
    async (url, init) => {
      assert.equal(url, "/api/agents/t1/queue/12");
      assert.equal(init?.method, "DELETE");
      assert.equal(init?.body, undefined);
      assert.equal(init?.headers["Content-Type"], undefined);
      return fakeResponse(200, { item: makeSampleQueueItem({ id: 12, status: "cancelled" }) });
    },
    {},
    "t1",
    12,
  );
  assert.equal(deleted.ok && deleted.data.status === "cancelled", true);

  // 6. POST /queue/<id>/reorder & self-reorder rejection
  const selfReorder = await postAgentQueueReorderWithFetch(async () => {
    throw new Error("should not call fetch");
  }, {}, "t1", 12, 12);
  assert.equal(!selfReorder.ok && selfReorder.error.kind === "bad_request", true);

  const reordered = await postAgentQueueReorderWithFetch(
    async (url, init) => {
      assert.equal(url, "/api/agents/t1/queue/12/reorder");
      assert.equal(init?.method, "POST");
      assert.deepEqual(JSON.parse(init?.body ?? ""), { before_id: null });
      return fakeResponse(200, { item: sampleItem, items: [sampleItem] });
    },
    {},
    "t1",
    12,
    null,
  );
  assert.equal(reordered.ok && reordered.data.items.length === 1, true);

  // 7. Promote, Requeue (bodyless POST + 409), Drain
  const promoted = await postAgentQueuePromoteWithFetch(
    async (url, init) => {
      assert.equal(url, "/api/agents/t1/queue/12/promote");
      assert.deepEqual(JSON.parse(init?.body ?? ""), { force: true });
      return fakeResponse(200, {
        item: makeSampleQueueItem({ id: 12, status: "delivered" }),
        replayed: false,
        dispatched: true,
        delivery: null,
        interrupt: null,
      });
    },
    {},
    "t1",
    12,
    { force: true },
  );
  assert.equal(promoted.ok && promoted.data.dispatched, true);

  const requeued = await postAgentQueueRequeueWithFetch(
    async (url, init) => {
      assert.equal(url, "/api/agents/t1/queue/12/requeue");
      assert.equal(init?.method, "POST");
      assert.equal(init?.body, undefined);
      assert.equal(init?.headers["Content-Type"], undefined);
      return fakeResponse(200, { item: makeSampleQueueItem({ id: 12, status: "queued" }) });
    },
    {},
    "t1",
    12,
  );
  assert.equal(requeued.ok && requeued.data.status === "queued", true);

  const drainedBusy = await postAgentQueueDrainWithFetch(
    async (url) => {
      assert.equal(url, "/api/agents/t1/queue/drain");
      return fakeResponse(200, { drained: false, reason: "agent_busy", item: sampleItem, delivery: null });
    },
    {},
    "t1",
    {},
  );
  assert.equal(drainedBusy.ok && !drainedBusy.data.drained && drainedBusy.data.reason === "agent_busy", true);

  // 8. POST /events/sync (200 summary, limit > 200 rejected client-side, 403 readonly)
  const syncBadLimit = await postAgentEventsSyncWithFetch(
    async () => {
      throw new Error("should not call fetch");
    },
    {},
    "t1",
    { limit: 201 },
  );
  assert.equal(!syncBadLimit.ok && syncBadLimit.error.kind === "bad_request", true);

  const syncOk = await postAgentEventsSyncWithFetch(
    async (url, init) => {
      assert.equal(url, "/api/agents/t1/events/sync");
      assert.equal(init?.method, "POST");
      assert.deepEqual(JSON.parse(init?.body ?? ""), {});
      return fakeResponse(200, {
        address: "t1",
        agent_id: "a1",
        session_id: "s1",
        fidelity: "session_enriched",
        received: 4,
        inserted: 1,
        deduplicated: 3,
        latest_key: "k-4",
        latest_event_id: 99,
      });
    },
    {},
    "t1",
    {},
  );
  assert.equal(syncOk.ok && syncOk.data.latest_event_id === 99, true);

  const syncForbidden = await postAgentEventsSyncWithFetch(
    async () => fakeResponse(403, { error: "ReadOnlyViewer cannot sync events" }),
    {},
    "t1",
    {},
  );
  assert.equal(!syncForbidden.ok && syncForbidden.error.kind === "forbidden_readonly", true);
});

test("AR-4C state reducers, lease countdown, reorder math, and zh/en labels stay consistent", () => {
  const item1 = makeSampleQueueItem({ id: 1, position: 1, status: "queued" });
  const item2 = makeSampleQueueItem({ id: 2, position: 2, status: "queued" });
  const item3 = makeSampleQueueItem({ id: 3, position: 3, status: "queued" });
  const deliveredItem = makeSampleQueueItem({ id: 4, position: 4, status: "delivered" });
  const allItems = [deliveredItem, item1, item2, item3];

  // Reorder target computation skips non-queued items and respects boundaries
  assert.deepEqual(computeReorderTargetBeforeId(allItems, 1, "top"), { ok: false });
  assert.deepEqual(computeReorderTargetBeforeId(allItems, 1, "up"), { ok: false });
  assert.deepEqual(computeReorderTargetBeforeId(allItems, 3, "top"), { ok: true, beforeId: 1 });
  assert.deepEqual(computeReorderTargetBeforeId(allItems, 3, "up"), { ok: true, beforeId: 2 });
  assert.deepEqual(computeReorderTargetBeforeId(allItems, 1, "down"), { ok: true, beforeId: 3 });
  assert.deepEqual(computeReorderTargetBeforeId(allItems, 2, "down"), { ok: true, beforeId: null });
  assert.deepEqual(computeReorderTargetBeforeId(allItems, 3, "down"), { ok: false });
  assert.deepEqual(computeReorderTargetBeforeId(allItems, 3, "bottom"), { ok: false });

  // Lease countdown: active vs expired
  assert.equal(describeQueueLease(item1, 10_000, "en"), null);
  const activeDelivering = makeSampleQueueItem({
    id: 9,
    status: "delivering",
    claimed_at_ms: 100_000,
    lease_ms: 60_000,
  });
  const activeLease = describeQueueLease(activeDelivering, 115_000, "en");
  assert.ok(activeLease && !activeLease.expired && activeLease.remainingMs === 45_000);
  const expiredLease = describeQueueLease(activeDelivering, 165_000, "zh");
  assert.ok(expiredLease && expiredLease.expired && expiredLease.remainingMs === 0);

  // Queue load reducer isolation + upsert + 403
  assert.equal(isQueueStatusOpen("queued"), true);
  assert.equal(isQueueStatusOpen("delivering"), true);
  assert.equal(isQueueStatusOpen("delivered"), false);

  let qState: AgentQueueLoadState = { kind: "idle" };
  qState = reduceAgentQueue(qState, { type: "selected", address: "t1", includeClosed: false });
  assert.equal(qState.kind, "loading");
  qState = reduceAgentQueue(qState, {
    type: "fetch_succeeded",
    address: "t1",
    includeClosed: false,
    list: { address: "t1", count: 2, queued_count: 2, items: [item1, item2] },
    nowMs: 1_000,
  });
  assert.equal(queueListFromState(qState, "t1")?.items.length, 2);
  assert.equal(queueListFromState(qState, "t2"), null);

  // Upserting a closed item when includeClosed=false removes it cleanly
  qState = reduceAgentQueue(qState, {
    type: "item_upserted",
    address: "t1",
    item: { ...item2, status: "cancelled" },
    nowMs: 2_000,
  });
  assert.equal(queueListFromState(qState, "t1")?.items.length, 1);

  // Mutation reducer handles 409 idempotency, 409 guard_mismatch, 403, and 401
  let mState: QueueMutationState = { kind: "idle" };
  mState = reduceQueueMutation(mState, {
    type: "failed",
    address: "t1",
    op: "dispatch",
    error: classifyAgentHttpError(409, "idempotency key conflict", "queue_dispatch"),
  });
  assert.equal(mState.kind, "conflict_idempotency");
  mState = reduceQueueMutation(mState, {
    type: "failed",
    address: "t1",
    op: "promote",
    error: classifyAgentHttpError(
      409,
      "screen guard mismatch: expected 0x1234, got 0x5678",
      "queue_promote",
    ),
  });
  assert.equal(
    mState.kind === "conflict_guard_mismatch" &&
      mState.expectedGuard === "0x1234" &&
      mState.actualGuard === "0x5678",
    true,
  );

  // Events sync reducer
  let sState: EventsSyncState = { kind: "idle" };
  sState = reduceEventsSync(sState, { type: "started", address: "t1" });
  assert.equal(sState.kind, "syncing");
  sState = reduceEventsSync(sState, {
    type: "failed",
    address: "t1",
    error: classifyAgentHttpError(403, "ReadOnlyViewer forbidden", "events_sync"),
  });
  assert.equal(sState.kind, "forbidden_readonly");

  // Modes & statuses format cleanly in zh and en
  for (const mode of ["auto", "steer", "queue", "interrupt"] as const) {
    assert.ok(describeQueueMode(mode, "zh").hint.length > 0);
    assert.ok(describeQueueMode(mode, "en").hint.length > 0);
  }
  for (const status of ["queued", "delivering", "delivered", "cancelled", "failed"] as const) {
    assert.ok(describeQueueStatus(status, "zh").label.length > 0);
    assert.ok(describeQueueStatus(status, "en").label.length > 0);
  }
});

test("directKeyFromEvent leaves IME, Alt/Meta and modifier-only events to the browser", () => {
  for (const ev of [
    { key: "a", isComposing: true },
    { key: "Escape", isComposing: true },
    { key: "k", metaKey: true },
    { key: "x", altKey: true },
    { key: "Shift" },
    { key: "Control" },
    { key: "CapsLock" },
    { key: "Dead" },
    { key: "Process" },
    { key: "Unidentified" },
    { key: "AudioVolumeUp" },
    { key: "F13" },
  ]) {
    assert.equal(directKeyFromEvent(ev), null, JSON.stringify(ev));
  }
});

test("directKeyFromEvent never forwards a shifted named key as its unshifted self", () => {
  // Shift+Tab stays the browser's: it is the way back out of the viewport.
  assert.equal(directKeyFromEvent({ key: "Tab", shiftKey: true }), null);

  const named: Array<[string, string]> = [
    ["Enter", "enter"],
    ["Tab", "tab"],
    ["Backspace", "backspace"],
    ["Delete", "delete"],
    ["Insert", "insert"],
    ["Home", "home"],
    ["End", "end"],
    ["PageUp", "pageup"],
    ["PageDown", "pagedown"],
    ["ArrowUp", "up"],
    ["ArrowDown", "down"],
    ["ArrowLeft", "left"],
    ["ArrowRight", "right"],
    [" ", "space"],
    ...Array.from({ length: 12 }, (_, i): [string, string] => [`F${i + 1}`, `f${i + 1}`]),
  ];
  assert.equal(named.length, 26);
  for (const [domKey, key] of named) {
    assert.deepEqual(directKeyFromEvent({ key: domKey }), { kind: "send_key", key }, domKey);
    assert.equal(directKeyFromEvent({ key: domKey, shiftKey: true }), null, `Shift+${domKey}`);
    // Every forwarded name is one the chord normalizer and the server accept.
    assert.equal(normalizeKeyChord(key), key, key);
  }

  // A name that is no key at all is not looked up on Object.prototype.
  assert.equal(directKeyFromEvent({ key: "constructor" }), null);
  assert.equal(directKeyFromEvent({ key: "toString" }), null);
});

test("directKeyFromEvent: Escape leaves Direct Keyboard instead of reaching the agent", () => {
  assert.deepEqual(directKeyFromEvent({ key: "Escape" }), { kind: "exit" });
  assert.equal(directKeyFromEvent({ key: "Escape", shiftKey: true }), null);
});

test("directKeyFromEvent keeps browser copy, paste and Ctrl+Shift shortcuts intact", () => {
  // Ctrl+Shift+<anything> is never captured, so Ctrl+Shift+C cannot interrupt.
  for (const key of ["c", "C", "v", "V", "i", "I", "j", "Tab", "Enter", "ArrowUp"]) {
    for (const hasSelection of [false, true]) {
      assert.equal(
        directKeyFromEvent({ key, ctrlKey: true, shiftKey: true }, hasSelection),
        null,
        `Ctrl+Shift+${key}`,
      );
    }
  }

  // Ctrl+V pastes.
  assert.equal(directKeyFromEvent({ key: "v", ctrlKey: true }), null);
  assert.equal(directKeyFromEvent({ key: "V", ctrlKey: true }), null);
  assert.equal(directKeyFromEvent({ key: "v", ctrlKey: true }, true), null);

  // Ctrl+C copies a selection, and interrupts only when there is none.
  assert.equal(directKeyFromEvent({ key: "c", ctrlKey: true }, true), null);
  assert.deepEqual(directKeyFromEvent({ key: "c", ctrlKey: true }, false), { kind: "interrupt" });
  assert.deepEqual(directKeyFromEvent({ key: "c", ctrlKey: true }), { kind: "interrupt" });
  assert.deepEqual(directKeyFromEvent({ key: "C", ctrlKey: true }), { kind: "interrupt" });

  // Alt or Meta beside Ctrl+C / Ctrl+V is a system shortcut, not ours.
  assert.equal(directKeyFromEvent({ key: "c", ctrlKey: true, altKey: true }), null);
  assert.equal(directKeyFromEvent({ key: "c", ctrlKey: true, metaKey: true }), null);
  assert.equal(directKeyFromEvent({ key: "v", ctrlKey: true, metaKey: true }), null);

  // Other Ctrl chords still reach the terminal; unsupported ones are left alone.
  for (const key of ["d", "z", "l", "[", "\\", "7"]) {
    const chord = `ctrl+${key}`;
    assert.deepEqual(directKeyFromEvent({ key, ctrlKey: true }), { kind: "send_key", key: chord });
    assert.equal(normalizeKeyChord(chord), chord);
  }
  for (const key of ["ArrowUp", " ", "+", "!", "字"]) {
    assert.equal(directKeyFromEvent({ key, ctrlKey: true }), null, `Ctrl+${key}`);
  }
});

/** Every printable ASCII character, U+0020 to U+007E. */
const PRINTABLE_ASCII = Array.from({ length: 0x7f - 0x20 }, (_, i) => String.fromCodePoint(0x20 + i));

test("directKeyFromEvent turns printable keys into key chords and never into text", () => {
  const punctuation = ["`", "\\", "[", "]", ",", "=", "-", ".", "'", ";", "/"];
  const sent: string[] = [];
  const unsupported: string[] = [];
  for (const ch of PRINTABLE_ASCII) {
    const decision = directKeyFromEvent({ key: ch });
    assert.ok(decision !== null, JSON.stringify(ch));
    assert.ok(
      decision.kind === "send_key" || decision.kind === "unsupported",
      `${JSON.stringify(ch)} is a key chord or nothing, never text`,
    );
    if (decision.kind === "unsupported") {
      assert.equal(decision.key, ch);
      unsupported.push(ch);
      continue;
    }
    if (decision.kind !== "send_key") continue;
    sent.push(ch);
    // Every chord is one `normalizeKeyChord` and `KeyChord::parse` take as is.
    assert.equal(normalizeKeyChord(decision.key), decision.key, JSON.stringify(ch));
    if (ch === " ") assert.equal(decision.key, "space");
    else if (/^[A-Z]$/.test(ch)) assert.equal(decision.key, `shift+${ch.toLowerCase()}`);
    else assert.equal(decision.key, ch);
  }
  assert.equal(sent.length, 1 + 26 + 26 + 10 + punctuation.length);
  for (const ch of punctuation) assert.ok(sent.includes(ch), JSON.stringify(ch));
  assert.deepEqual(unsupported.sort(), Array.from("!\"#$%&()*+:<>?@^_{|}~").sort());

  // A backslash is one spelling end to end: the key itself, which the server's
  // `KeyCode::from_token` reads as the same key as `backslash`.
  assert.deepEqual(directKeyFromEvent({ key: "\\" }), { kind: "send_key", key: "\\" });
  assert.equal(normalizeKeyChord("backslash"), "\\");
  assert.equal(normalizeKeyChord("\\"), "\\");

  // The character decides, because it already carries Shift and CapsLock.
  assert.deepEqual(directKeyFromEvent({ key: "A", shiftKey: true }), {
    kind: "send_key",
    key: "shift+a",
  });
  assert.deepEqual(directKeyFromEvent({ key: "A" }), { kind: "send_key", key: "shift+a" });
  assert.deepEqual(directKeyFromEvent({ key: "a", shiftKey: true }), { kind: "send_key", key: "a" });
  assert.deepEqual(directKeyFromEvent({ key: "1", shiftKey: true }), { kind: "send_key", key: "1" });

  // Shifted punctuation and anything outside ASCII has no VT chord: captured,
  // reported, and never sent as text (send_text would press Enter after it).
  for (const ch of Array.from("!@#$%^&*()_+{}|:\"<>?~")) {
    assert.deepEqual(
      directKeyFromEvent({ key: ch, shiftKey: true }),
      { kind: "unsupported", key: ch },
      ch,
    );
  }
  assert.equal("🚀".length, 2, "one code point, two UTF-16 units");
  for (const ch of ["🚀", "字", "é", "ß", "Ω", "¥"]) {
    assert.deepEqual(directKeyFromEvent({ key: ch }), { kind: "unsupported", key: ch }, ch);
  }
});

// ---------------------------------------------------------------------------
// Drift against spawn-core: the web's key chords are the ones `KeyChord::parse`
// (crates/spawn-core/src/tui.rs) accepts. The Rust side is read out of its
// source text: the match arms and character tests themselves, not a search for
// a token somewhere in the file. Each function on the parse path is read
// whole: every statement around its arms is one the readers below name, so an
// early `return` or a guard put in front of the arms is an error, like any
// line of a shape they do not know, never a silent pass.
// ---------------------------------------------------------------------------

const oneSpaced = (text: string) =>
  text.replace(/\s+/g, " ").replace(/\( /g, "(").replace(/ \)/g, ")").trim();

/** One stretch of Rust source: `opaque` for a comment, a string or a char
 * literal, whose text is not code, and code otherwise (an identifier, a
 * number or a lifetime whole, anything else one character). */
interface RustToken {
  at: number;
  /** The index behind the token. */
  end: number;
  opaque: boolean;
}

const RUST_IDENT_START = /[A-Za-z_]/;
const RUST_IDENT_REST = /[A-Za-z0-9_]/y;

/** The index behind the run of identifier characters that starts at `at`. */
function rustIdentEnd(source: string, at: number): number {
  let end = at;
  for (RUST_IDENT_REST.lastIndex = end; RUST_IDENT_REST.test(source); RUST_IDENT_REST.lastIndex = end) end += 1;
  return end;
}

/** `source` from `from` on, which is a place in code, as Rust's lexer divides
 * it into code and what is not code:
 *
 * - `//` comments, to the end of the line;
 * - `/* ... *\/` comments, which nest;
 * - strings `"..."`, `b"..."`, `c"..."`, where `\` escapes the next character;
 * - raw strings `r"..."`, `r#"..."#`, `br##"..."##`, `cr#"..."#`: closed only
 *   by a `"` with as many `#` behind it as stand in front of the opening one,
 *   and with no escapes;
 * - char literals `'x'`, `'\n'`, `'\u{7d}'`, `b'x'`. A `'` that opens no
 *   literal is a lifetime or a label (`'a`, `'static`, `'_`): code.
 *
 * `r#name` is a raw identifier: code. Anything that never ends, and any other
 * identifier that runs into a quote (Rust reserves those prefixes), throws. */
function* rustTokens(source: string, from: number): Generator<RustToken> {
  const fail = (what: string, at: number) =>
    new Error(`tui.rs: ${what} at offset ${at}: ${JSON.stringify(source.slice(at, at + 32))}`);
  /** The index behind the string whose opening `"` is at `quote`. */
  const stringEnd = (start: number, quote: number): number => {
    for (let at = quote + 1; at < source.length; at += 1) {
      if (source[at] === "\\") at += 1;
      else if (source[at] === '"') return at + 1;
    }
    throw fail("unterminated string", start);
  };
  /** The same for a raw string with `hashes` `#` in front of its `"`. */
  const rawStringEnd = (start: number, quote: number, hashes: number): number => {
    const closer = `"${"#".repeat(hashes)}`;
    const close = source.indexOf(closer, quote + 1);
    if (close < 0) throw fail("unterminated raw string", start);
    return close + closer.length;
  };
  /** The index behind the char literal whose `'` is at `quote`, or -1 when
   * that `'` opens none. */
  const charEnd = (start: number, quote: number): number => {
    const first = source.codePointAt(quote + 1);
    if (first === undefined || first === 0x0a) throw fail("unterminated char literal", start);
    if (first === 0x5c) {
      // An escape: the escaped character, then all up to the closing quote.
      const close = source.indexOf("'", quote + 3);
      const line = source.indexOf("\n", quote);
      if (close < 0 || (line >= 0 && line < close)) throw fail("unterminated char literal", start);
      return close + 1;
    }
    if (first === 0x27) throw fail("empty char literal", start);
    const behind = quote + 1 + String.fromCodePoint(first).length;
    return source[behind] === "'" ? behind + 1 : -1;
  };

  for (let at = from; at < source.length; ) {
    let end: number;
    let opaque = true;
    if (source.startsWith("//", at)) {
      const line = source.indexOf("\n", at);
      end = line < 0 ? source.length : line;
    } else if (source.startsWith("/*", at)) {
      let depth = 0;
      end = at;
      do {
        if (source.startsWith("/*", end)) {
          depth += 1;
          end += 2;
        } else if (source.startsWith("*/", end)) {
          depth -= 1;
          end += 2;
        } else {
          end += 1;
        }
        if (end > source.length) throw fail("unterminated block comment", at);
      } while (depth > 0);
    } else if (source[at] === '"') {
      end = stringEnd(at, at);
    } else if (source[at] === "'") {
      end = charEnd(at, at);
      if (end < 0) {
        if (!RUST_IDENT_START.test(source[at + 1])) throw fail("unreadable quote", at);
        end = rustIdentEnd(source, at + 1);
        opaque = false;
      }
    } else if (RUST_IDENT_START.test(source[at])) {
      const word = source.slice(at, rustIdentEnd(source, at));
      const behind = at + word.length;
      const hashes = /^#*/.exec(source.slice(behind))![0].length;
      const raw = word === "r" || word === "br" || word === "cr";
      if (raw && source[behind + hashes] === '"') {
        end = rawStringEnd(at, behind + hashes, hashes);
      } else if (source[behind] === '"') {
        if (word !== "b" && word !== "c") throw fail(`unknown string prefix ${word}`, at);
        end = stringEnd(at, behind);
      } else if (source[behind] === "'") {
        if (word !== "b") throw fail(`unknown literal prefix ${word}`, at);
        end = charEnd(at, behind);
        if (end < 0) throw fail("unreadable byte literal", at);
      } else {
        end = behind;
        opaque = false;
      }
    } else if (/[0-9]/.test(source[at])) {
      // A number with its suffix (`0x1b`, `1u8`): never a string prefix.
      end = rustIdentEnd(source, at);
      opaque = false;
    } else {
      end = at + 1;
      opaque = false;
    }
    yield { at, end, opaque };
    at = end;
  }
}

/** Where the block that opens with the `{` at `open` closes: the index of its
 * `}`, found by depth, or -1. Only a brace that is code opens or closes
 * anything: one inside a comment, a string or a char literal, in any of the
 * forms `rustTokens` names, does not. */
function rustBlockEnd(source: string, open: number): number {
  let depth = 0;
  for (const token of rustTokens(source, open)) {
    if (token.opaque) continue;
    if (source[token.at] === "{") {
      depth += 1;
    } else if (source[token.at] === "}") {
      depth -= 1;
      if (depth === 0) return token.at;
    }
  }
  return -1;
}

/** Every place from `from` (a place in code) to `until` where `text` stands
 * in `source` as code: an occurrence inside a comment or a string is not one. */
function rustCodeOccurrences(source: string, text: string, from: number, until: number): number[] {
  const opaque = [...rustTokens(source, from)].filter((token) => token.opaque);
  const found: number[] = [];
  for (let at = source.indexOf(text, from); at >= 0 && at < until; at = source.indexOf(text, at + 1)) {
    if (!opaque.some((token) => token.at <= at && at < token.end)) found.push(at);
  }
  return found;
}

/** The body of the `fn` whose signature is `signature`, inside the block of
 * `owner` (an `impl X {` line; "" for a free function): everything between
 * the `{` that follows the signature and the `}` that closes it, the rest of
 * the opening line included. `owner` stands in the file's code once and
 * `signature` in its block once: a second one, or one that is only the text
 * of a comment or a string, is never the function read. */
function rustFnBody(source: string, owner: string, signature: string): string {
  let from = 0;
  let until = source.length;
  if (owner !== "") {
    const owners = rustCodeOccurrences(source, owner, 0, source.length);
    assert.ok(owners.length === 1, `tui.rs: ${owner} stands ${owners.length} times, not once`);
    assert.ok(owner.endsWith("{"));
    from = owners[0] + owner.length - 1;
    until = rustBlockEnd(source, from);
    assert.ok(until > from, `tui.rs: ${owner} is not closed`);
  }
  const signatures = rustCodeOccurrences(source, signature, from, until);
  assert.ok(
    signatures.length === 1,
    `tui.rs: ${signature} stands ${signatures.length} times in ${owner || "the file"}, not once`,
  );
  const open = signatures[0] + signature.length + 1;
  assert.ok(source.startsWith(" {", open - 1), `tui.rs: ${signature} has no body`);
  const close = rustBlockEnd(source, open);
  assert.ok(close > open, `tui.rs: ${signature} is not closed`);
  return source.slice(open + 1, close);
}

interface RustMatch {
  /** The arms: pattern and value, each arm from its first line to the line
   * before the next arm. */
  arms: Array<{ pattern: string; value: string }>;
  /** The code of `body` in front of the `match`, and behind its closing brace. */
  before: string;
  after: string;
}

/** The `match` of `body` that starts with `head` (which ends in the `{` that
 * opens it), and the rest of `body`. The block is read from that `{` to the
 * `}` that closes it by depth: what stands behind the `{` on its own line is
 * an arm like any other, never skipped. */
function rustMatch(body: string, head: string): RustMatch {
  const at = body.indexOf(head);
  assert.ok(at >= 0 && head.endsWith("{"), `tui.rs: ${head} not found`);
  const open = at + head.length - 1;
  const close = rustBlockEnd(body, open);
  assert.ok(close > open, `tui.rs: ${head} is not closed`);
  const indent = /^ */.exec(body.slice(body.lastIndexOf("\n", at) + 1))![0];
  const armIndent = `${indent}    `;
  const arms: RustMatch["arms"] = [];
  body
    .slice(open + 1, close)
    .split("\n")
    .forEach((line, index) => {
      if (line.trim() === "") return;
      const first =
        index === 0 || (line.startsWith(armIndent) && !/^[ }]/.test(line.slice(armIndent.length)));
      if (first) {
        const arrow = line.indexOf(" => ");
        assert.ok(arrow >= 0, `tui.rs: unreadable match arm: ${line.trim()}`);
        arms.push({ pattern: line.slice(0, arrow).trim(), value: line.slice(arrow + 4).trim() });
      } else {
        assert.ok(arms.length > 0, `tui.rs: unreadable match line: ${line.trim()}`);
        arms[arms.length - 1].value += ` ${line.trim()}`;
      }
    });
  return { arms, before: body.slice(0, at), after: body.slice(close + 1) };
}

/** A `format!("...")`: an error message, whatever it says. */
const RUST_MESSAGE = String.raw`format!\("(?:[^"\\]|\\.)*"\)`;

/** `code` is exactly `shape`, token for token; each `<MSG>` in `shape` stands
 * for one `format!("...")`. Whitespace and where a method chain breaks do not
 * count. A statement `shape` does not name fails here: that is how an early
 * `return` or a new guard in a parser function is caught. */
function readsExactly(what: string, code: string, shape: string): void {
  const spaced = (text: string) => oneSpaced(text).replace(/ \./g, ".");
  const pattern = spaced(shape)
    .split("<MSG>")
    .map((literal) => literal.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"))
    .join(RUST_MESSAGE);
  assert.ok(
    new RegExp(`^${pattern}$`).test(spaced(code)),
    `tui.rs: ${what} is not the code this test reads: ${spaced(code)}`,
  );
}

/** The tokens `arms` name, each with what its arm builds: `read` gives the
 * `[token, built]` pairs of one arm. `rest` is the catch-all arm: it comes
 * last and names no token. A token named twice is an error: Rust takes the
 * first arm, a table would keep the last. */
function rustTokenArms(
  what: string,
  arms: RustMatch["arms"],
  rest: { pattern: string; value: string },
  read: (pattern: string, value: string) => ReadonlyArray<readonly [token: string, built: string]>,
): Map<string, string> {
  const last = arms[arms.length - 1];
  assert.ok(last !== undefined && last.pattern === rest.pattern, `tui.rs: ${what} does not end with \`${rest.pattern} =>\``);
  readsExactly(`${what}'s \`${rest.pattern}\` arm`, last.value, rest.value);
  const table = new Map<string, string>();
  for (const { pattern, value } of arms.slice(0, -1)) {
    for (const [token, built] of read(pattern, value)) {
      assert.ok(!table.has(token), `tui.rs: ${what} names ${JSON.stringify(token)} twice`);
      table.set(token, built);
    }
  }
  return table;
}

/** `"a" | "b"` as the string literals it names; anything else is unreadable. */
function rustStringPatterns(pattern: string): string[] {
  assert.match(pattern, /^"[^"\\]+"(?: \| "[^"\\]+")*$/, `tui.rs: unreadable pattern: ${pattern}`);
  return pattern.split(" | ").map((literal) => literal.slice(1, -1));
}

/** A char literal: one character, or `\` and what it escapes. Which escapes
 * there are is `rustChar`'s to say. Every pattern built from this carries the
 * `u` flag: "one character" is one code point, as a Rust `char` is, and not
 * one UTF-16 unit, of which a character above U+FFFF has two. */
const RUST_CHAR = String.raw`'(?:\\(?:'|[^'\n]+)|[^'\\\n])'`;

/** True for a UTF-16 surrogate code point: no Unicode scalar value, and so no
 * Rust `char`. */
const isSurrogate = (codePoint: number) => codePoint >= 0xd800 && codePoint <= 0xdfff;

/** The Unicode scalar value `text` is, or null when it is not exactly one:
 * the empty string, several characters, a lone surrogate. Read by code point:
 * `length` and `charCodeAt` count and read UTF-16 units, and say 2 and 0xD800
 * of U+10000. */
function scalarIn(text: string): number | null {
  const scalar = text.codePointAt(0);
  return scalar === undefined || String.fromCodePoint(scalar) !== text || isSurrogate(scalar) ? null : scalar;
}

const scalarName = (scalar: number) => `U+${scalar.toString(16).toUpperCase().padStart(4, "0")}`;

const LAST_ASCII = 0x7f;

/** A set of Rust `char`s, kept as the inclusive ranges of scalar values it is
 * written with and never spelled out whole: one range can hold every scalar
 * there is. */
class RustCharSet {
  readonly #ranges: Array<readonly [first: number, last: number]> = [];

  /** Add `first..=last`, or the one char `first`. Throws for an end that is
   * not one char, and for a range that runs backwards, which rustc rejects
   * too (E0030): read as empty it would hide whatever it was meant to add. */
  add(first: string, last = first): void {
    const from = scalarIn(first);
    const to = scalarIn(last);
    if (from === null || to === null) {
      throw new Error(`tui.rs: not one char: ${JSON.stringify(from === null ? first : last)}`);
    }
    if (to < from) {
      throw new Error(`tui.rs: char range runs backwards: ${scalarName(from)}..=${scalarName(to)}`);
    }
    this.#ranges.push([from, to]);
  }

  /** True when `text` is one char, and one of the set. */
  has(text: string): boolean {
    const scalar = scalarIn(text);
    return scalar !== null && this.#ranges.some(([first, last]) => scalar >= first && scalar <= last);
  }

  /** The ASCII chars of the set, each once, in code point order. */
  ascii(): string[] {
    return Array.from({ length: LAST_ASCII + 1 }, (_, scalar) => String.fromCodePoint(scalar)).filter((char) =>
      this.has(char),
    );
  }

  /** What the set holds above ASCII: of every range that reaches there, the
   * part above U+007F. */
  beyondAscii(): Array<readonly [first: number, last: number]> {
    return this.#ranges
      .filter(([, last]) => last > LAST_ASCII)
      .map(([first, last]) => [Math.max(first, LAST_ASCII + 1), last] as const);
  }
}

const RUST_SIMPLE_ESCAPES = new Map([
  ["0", "\u0000"],
  ["n", "\n"],
  ["r", "\r"],
  ["t", "\t"],
  ["\\", "\\"],
  ["'", "'"],
  ['"', '"'],
]);

/** The character a Rust char literal names, as rustc reads it: the character
 * itself, `\0 \n \r \t \\ \' \"`, `\x` with two hex digits up to 7f, or
 * `\u{...}` with one to six hex digits that name a Unicode scalar value. Any
 * other escape throws: none is ever read as the character behind the `\`. */
function rustChar(literal: string): string {
  const unreadable = () => new Error(`tui.rs: unreadable char literal: ${literal}`);
  if (!new RegExp(`^${RUST_CHAR}$`, "u").test(literal)) throw unreadable();
  const body = literal.slice(1, -1);
  if (!body.startsWith("\\")) {
    // One code point by the pattern above; a lone surrogate is no char.
    if (scalarIn(body) === null) throw unreadable();
    return body;
  }
  const escape = body.slice(1);
  const simple = RUST_SIMPLE_ESCAPES.get(escape);
  if (simple !== undefined) return simple;
  const byte = /^x([0-7][0-9a-fA-F])$/.exec(escape);
  if (byte) return String.fromCodePoint(Number.parseInt(byte[1], 16));
  const unicode = /^u\{([0-9a-fA-F]{1,6})\}$/.exec(escape);
  if (unicode) {
    const scalar = Number.parseInt(unicode[1], 16);
    if (scalar <= 0x10ffff && !isSurrogate(scalar)) return String.fromCodePoint(scalar);
  }
  throw unreadable();
}

/** The characters a Rust `bool` expression over `ch` holds for: `||` between
 * `ch.is_ascii_lowercase()`, `ch.is_ascii_digit()` and `matches!(ch, ...)`
 * over char literals and inclusive ranges. */
function rustCharSet(expression: string): RustCharSet {
  const chars = new RustCharSet();
  let rest = oneSpaced(expression);
  for (;;) {
    const matches = new RegExp(
      String.raw`^matches!\(ch, ((?:${RUST_CHAR}(?:\.\.=${RUST_CHAR})?(?: \| )?)+)\)`,
      "u",
    ).exec(rest);
    let read: string;
    if (rest.startsWith("ch.is_ascii_lowercase()")) {
      read = "ch.is_ascii_lowercase()";
      chars.add("a", "z");
    } else if (rest.startsWith("ch.is_ascii_digit()")) {
      read = "ch.is_ascii_digit()";
      chars.add("0", "9");
    } else if (matches) {
      read = matches[0];
      for (const item of matches[1].split(" | ")) {
        const ends = item.split("..=");
        if (ends.length > 2) throw new Error(`tui.rs: unreadable char range: ${item}`);
        chars.add(rustChar(ends[0]), ends[1] === undefined ? undefined : rustChar(ends[1]));
      }
    } else {
      assert.fail(`tui.rs: unreadable key char test: ${rest}`);
    }
    rest = rest.slice(read.length);
    if (rest === "") return chars;
    assert.ok(rest.startsWith(" || "), `tui.rs: unreadable key char test: ${rest}`);
    rest = rest.slice(4);
  }
}

interface RustKeyGrammar {
  /** `is_supported_key_char`: the single characters that are keys. */
  keyChars: RustCharSet;
  /** `FunctionKey::from_lower_token`: token to variant. */
  functionKeys: Map<string, string>;
  /** `KeyCode::from_token`'s named arms: token to the key it builds. */
  named: Map<string, string>;
  /** `KeyChord::parse`'s modifier arms: token to the modifier it sets. */
  modifiers: Map<string, string>;
}

const DIGIT_ARM_PATTERN = 'd if d.starts_with("digit") && d.len() == 6';
const DIGIT_ARM_VALUE =
  "{ let ch = d.as_bytes()[5] as char; if ch.is_ascii_digit() { Ok(Self::Char(KeyChar(ch))) } else { " +
  'Err(format!("unsupported digit key {token:?}")) } }';

function readRustKeyGrammar(tui: string): RustKeyGrammar {
  // One expression over `ch`, read to its end: nothing stands in front of it.
  const keyChars = rustCharSet(rustFnBody(tui, "", "fn is_supported_key_char(ch: char) -> bool"));
  readsExactly(
    "KeyChar::new",
    rustFnBody(tui, "impl KeyChar {", "pub fn new(ch: char) -> Result<Self, String>"),
    "if is_supported_key_char(ch) { Ok(Self(ch)) } else { Err(<MSG>) }",
  );

  // from_lower_token is its `match` and nothing else.
  const functionMatch = rustMatch(
    rustFnBody(tui, "impl FunctionKey {", "fn from_lower_token(lower: &str) -> Option<Self>"),
    "match lower {",
  );
  readsExactly("FunctionKey::from_lower_token before its match", functionMatch.before, "");
  readsExactly("FunctionKey::from_lower_token after its match", functionMatch.after, "");
  const functionKeys = rustTokenArms(
    "FunctionKey::from_lower_token",
    functionMatch.arms,
    { pattern: "_", value: "None," },
    (pattern, value) => {
      const built = /^Some\(Self::(F\d+)\),$/.exec(value);
      assert.ok(built, `tui.rs: unreadable function key arm: ${pattern} => ${value}`);
      return rustStringPatterns(pattern).map((token) => [token, `Function(${built[1]})`]);
    },
  );

  // from_token's order: one supported character, a function key, a named arm.
  // Those two `return`s are the only ones in front of the arms.
  const tokenMatch = rustMatch(
    rustFnBody(tui, "impl KeyCode {", "fn from_token(token: &str) -> Result<Self, String>"),
    "match lower.as_str() {",
  );
  readsExactly(
    "KeyCode::from_token before its match",
    tokenMatch.before,
    "let lower = token.to_ascii_lowercase(); " +
      "let single_char = { let mut chars = lower.chars(); " +
      "match (chars.next(), chars.next()) { (Some(ch), None) => Some(ch), _ => None, } }; " +
      "if let Some(ch) = single_char && let Ok(key_char) = KeyChar::new(ch) { return Ok(Self::Char(key_char)); } " +
      "if let Some(fkey) = FunctionKey::from_lower_token(&lower) { return Ok(Self::Function(fkey)); }",
  );
  readsExactly("KeyCode::from_token after its match", tokenMatch.after, "");
  const named = rustTokenArms(
    "KeyCode::from_token",
    tokenMatch.arms,
    { pattern: "_", value: "Err(<MSG>)," },
    (pattern, value) => {
      if (pattern === DIGIT_ARM_PATTERN) {
        assert.equal(oneSpaced(value), DIGIT_ARM_VALUE, "tui.rs: the digitN arm changed");
        return Array.from("0123456789", (digit) => [`digit${digit}`, `Char(${digit})`]);
      }
      const variant = /^Ok\(Self::([A-Za-z]+)\),$/.exec(value);
      const char = new RegExp(String.raw`^Ok\(Self::Char\(KeyChar\((${RUST_CHAR})\)\)\),$`).exec(value);
      assert.ok(variant || char, `tui.rs: unreadable key arm: ${pattern} => ${value}`);
      const built = variant ? variant[1] : `Char(${rustChar(char![1])})`;
      return rustStringPatterns(pattern).map((token) => [token, built]);
    },
  );

  // parse: two checks of the whole chord, the modifier arms, then the key.
  const parseMatch = rustMatch(
    rustFnBody(tui, "impl KeyChord {", "pub fn parse(raw: &str) -> Result<Self, String>"),
    "match token.to_ascii_lowercase().as_str() {",
  );
  readsExactly(
    "KeyChord::parse before its match",
    parseMatch.before,
    "if raw.is_empty() || raw.chars().any(char::is_whitespace) { return Err(<MSG>); } " +
      "let parts: Vec<&str> = raw.split('+').collect(); " +
      "if parts.iter().any(|part| part.is_empty()) { return Err(<MSG>); } " +
      "let (&key_token, modifier_tokens) = parts.split_last().ok_or_else(|| <MSG>)?; " +
      "let mut modifiers = KeyModifiers::none(); " +
      "for token in modifier_tokens {",
  );
  readsExactly(
    "KeyChord::parse after its match",
    parseMatch.after,
    "} let code = KeyCode::from_token(key_token)?; Ok(Self { modifiers, code })",
  );
  const modifiers = rustTokenArms(
    "KeyChord::parse",
    parseMatch.arms,
    { pattern: "other", value: "return Err(<MSG>)," },
    (pattern, value) => {
      const sets = /^\{ if modifiers\.(ctrl|alt|shift) \{/.exec(value);
      assert.ok(sets, `tui.rs: unreadable modifier arm: ${pattern} => ${value}`);
      readsExactly(
        `KeyChord::parse's ${pattern} arm`,
        value,
        `{ if modifiers.${sets[1]} { return Err(<MSG>); } modifiers.${sets[1]} = true; }`,
      );
      return rustStringPatterns(pattern).map((token) => [token, sets[1]]);
    },
  );
  return { keyChars, functionKeys, named, modifiers };
}

/** Rust's `str::to_ascii_lowercase`: `A`..`Z` in lower case, and every other
 * character as it is. `toLowerCase` is Unicode's, and turns the Kelvin sign
 * (U+212A) into `k`. */
const rustAsciiLowercase = (text: string) => text.replace(/[A-Z]/g, (letter) => letter.toLowerCase());
/** Rust's `char::is_whitespace`: the Unicode property White_Space. `\s` is
 * not that: it takes U+FEFF and leaves U+0085. */
const RUST_WHITESPACE = /\p{White_Space}/u;

/** What `KeyChord::parse` makes of `raw` under `grammar`: its modifiers and
 * key, or null where it returns `Err`. */
function rustKeyChord(grammar: RustKeyGrammar, raw: string): string | null {
  if (raw === "" || RUST_WHITESPACE.test(raw)) return null;
  const parts = raw.split("+");
  if (parts.some((part) => part === "")) return null;
  const held = new Set<string>();
  for (const token of parts.slice(0, -1)) {
    const modifier = grammar.modifiers.get(rustAsciiLowercase(token));
    if (modifier === undefined || held.has(modifier)) return null;
    held.add(modifier);
  }
  const lower = rustAsciiLowercase(parts[parts.length - 1]);
  // `chars.next()` once and no more: one scalar value, of whatever length.
  const key =
    grammar.keyChars.has(lower)
      ? `Char(${lower})`
      : (grammar.functionKeys.get(lower) ?? grammar.named.get(lower));
  if (key === undefined) return null;
  return [...["ctrl", "alt", "shift"].filter((modifier) => held.has(modifier)), key].join("+");
}

const DOM_NAMED_KEYS = [
  "Enter",
  "Tab",
  "Backspace",
  "Delete",
  "Insert",
  "Home",
  "End",
  "PageUp",
  "PageDown",
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
  " ",
  ...Array.from({ length: 12 }, (_, i) => `F${i + 1}`),
];

/** Every way the web's key chords and spawn-core's differ, given tui.rs's
 * source; empty when they agree. An unreadable tui.rs throws. */
function keyChordDrift(tui: string): string[] {
  const grammar = readRustKeyGrammar(tui);
  const drift: string[] = [];
  const compare = (raw: string) => {
    const web = normalizeKeyChord(raw);
    const core = rustKeyChord(grammar, raw);
    if ((web === null) !== (core === null)) {
      drift.push(`${JSON.stringify(raw)}: web ${web === null ? "rejects" : "accepts"}, spawn-core ${core === null ? "rejects" : "accepts"}`);
    } else if (web !== null && rustKeyChord(grammar, web) !== core) {
      drift.push(`${JSON.stringify(raw)}: web sends ${JSON.stringify(web)}, a different key to spawn-core`);
    }
  };

  // Every key token either side knows, and the near misses around them.
  const keyTokens = new Set([
    ...PRINTABLE_ASCII,
    ...grammar.keyChars.ascii(),
    ...SUPPORTED_NAMED_KEYS.keys(),
    ...grammar.named.keys(),
    ...grammar.functionKeys.keys(),
    ...Array.from({ length: 15 }, (_, i) => `f${i}`),
    ...Array.from({ length: 11 }, (_, i) => `digit${i}`),
    ...["digit", "digita", "TAB", "Enter", "F5", "bs", "ins", "pgdown", "menu", "ab", "é", "字"],
    // Lower case by Unicode's rules and not by ASCII's: the Kelvin sign for
    // `k`. Above U+FFFF: one character of two UTF-16 units.
    ...["\u212a", "bac\u212aspace", "\u{10000}", "\u{1f600}"],
  ]);
  for (const token of keyTokens) compare(token);
  // A character spawn-core takes as a key is one the web sends as that key.
  // Said of the character itself, whatever `KeyChord::parse` makes of it: a
  // key char that is whitespace is one it refuses, and still a key char.
  const takenByCoreOnly = (char: string, where = "") =>
    drift.push(`${JSON.stringify(char)}: spawn-core's is_supported_key_char takes it, the web has no such key${where}`);
  for (const char of grammar.keyChars.ascii()) {
    if (normalizeKeyChord(char) !== char) takenByCoreOnly(char);
  }
  // Above ASCII a range is walked one scalar at a time, allocating nothing
  // ahead, and only as far as the web keeps up: its first char the web has no
  // key for is the drift, and the walk ends there. The web's keys are all
  // ASCII, so `'\u{80}'..='\u{10ffff}'` costs one step, not a million.
  for (const [first, last] of grammar.keyChars.beyondAscii()) {
    for (let scalar = first; scalar <= last; scalar += 1) {
      if (isSurrogate(scalar)) continue;
      const char = String.fromCodePoint(scalar);
      if (normalizeKeyChord(char) === char) continue;
      compare(char);
      takenByCoreOnly(
        char,
        first === last ? "" : ` (${scalarName(scalar)}, the first such of ${scalarName(first)}..=${scalarName(last)})`,
      );
      break;
    }
  }

  // Every modifier token either side knows, alone, doubled and combined.
  const modifierTokens = new Set([
    ...grammar.modifiers.keys(),
    ...["ctrl", "control", "alt", "meta", "opt", "shift", "cmd", "super", "ctl", "Ctrl", "SHIFT"],
  ]);
  for (const key of ["c", "9", "tab", "f12", "\\", "!"]) {
    for (const first of modifierTokens) {
      compare(`${first}+${key}`);
      for (const second of modifierTokens) compare(`${first}+${second}+${key}`);
    }
    compare(`ctrl+alt+shift+${key}`);
    compare(`shift+alt+ctrl+${key}`);
  }
  for (const raw of ["", " ", "+", "a b", "ctrl+", "+c", "ctrl++c", "ctrl+ c", "c\n"]) compare(raw);

  // What Direct Keyboard emits is a chord spawn-core takes; a printable key it
  // refuses is one spawn-core has no chord for.
  for (const key of [...PRINTABLE_ASCII, ...DOM_NAMED_KEYS]) {
    for (const ctrlKey of [false, true]) {
      const decision = directKeyFromEvent({ key, ctrlKey });
      const label = `${ctrlKey ? "Ctrl+" : ""}${JSON.stringify(key)}`;
      if (decision?.kind === "send_key" && rustKeyChord(grammar, decision.key) === null) {
        drift.push(`Direct Keyboard sends ${JSON.stringify(decision.key)} for ${label}; spawn-core rejects it`);
      }
      if (decision?.kind === "unsupported" && rustKeyChord(grammar, key) !== null) {
        drift.push(`Direct Keyboard refuses ${label}; spawn-core accepts it`);
      }
    }
  }
  return drift;
}

test("the web's key chords are exactly the ones spawn-core's KeyChord::parse accepts", () => {
  const tui = readFileSync(new URL("../../crates/spawn-core/src/tui.rs", import.meta.url), "utf8");

  // SendText pastes and submits; that is why Direct Keyboard has no text input.
  assert.match(tui, /\/\/\/ Submit pasted text \+ Enter, governed strictly by \[`SendPolicy`\]\.\s+SendText \{/);

  assert.deepEqual(keyChordDrift(tui), []);

  // What was read is what the parser holds today, not an empty table.
  const grammar = readRustKeyGrammar(tui);
  assert.deepEqual(grammar.keyChars.ascii(), [..."abcdefghijklmnopqrstuvwxyz0123456789`\\[],=-.';/"].sort());
  assert.deepEqual(grammar.keyChars.beyondAscii(), [], "no key char above ASCII");
  assert.deepEqual([...grammar.functionKeys.keys()], Array.from({ length: 12 }, (_, i) => `f${i + 1}`));
  assert.equal(grammar.named.get("tab"), "Tab");
  assert.equal(grammar.named.get("pgdn"), "PageDown");
  assert.equal(grammar.named.get("backslash"), "Char(\\)");
  assert.equal(grammar.named.get("digit9"), "Char(9)");
  assert.deepEqual([...grammar.modifiers], [
    ["ctrl", "ctrl"],
    ["control", "ctrl"],
    ["alt", "alt"],
    ["meta", "alt"],
    ["opt", "alt"],
    ["shift", "shift"],
  ]);
});

/** tui.rs, and what the drift check makes of an edit to it. */
function tuiUnderEdit() {
  const tui = readFileSync(new URL("../../crates/spawn-core/src/tui.rs", import.meta.url), "utf8");
  /** `source` (tui.rs unless given) with one edit, as a parser change would leave it. */
  const edited = (from: string, to: string, source = tui) => {
    assert.equal(source.split(from).length, 2, `tui.rs holds ${JSON.stringify(from)} exactly once`);
    return source.replace(from, to);
  };
  /** tui.rs with `code` put in front of the line `anchor`. */
  const inFrontOf = (anchor: string, code: string) => edited(anchor, `${code}${anchor}`);
  /** The drift lines of an edited tui.rs, or the reader's refusal to read it. */
  const driftOf = (source: string): string[] => {
    try {
      return keyChordDrift(source);
    } catch (cause) {
      return [`unreadable: ${(cause as Error).message}`];
    }
  };
  /** The reader refuses `source`, and says `why`. */
  const refuses = (source: string, why: RegExp) => {
    const drift = driftOf(source);
    assert.equal(drift.length, 1, drift.join("\n"));
    assert.match(drift[0], why);
  };
  return { tui, edited, inFrontOf, driftOf, refuses };
}

test("the key chord drift check fails when spawn-core's parser moves", () => {
  const { tui, edited, inFrontOf, driftOf, refuses } = tuiUnderEdit();
  const TAB_ARM = '            "tab" => Ok(Self::Tab),\n';
  const DIGIT_TEST = "        || ch.is_ascii_digit()\n";

  // The parser loses `tab`, by removal or by a renamed token. The word still
  // stands elsewhere in the file (`push_herdr_name`); only the arm counts.
  for (const source of [edited(TAB_ARM, ""), edited(TAB_ARM, '            "tabulator" => Ok(Self::Tab),\n')]) {
    assert.ok(source.includes('"tab"'), "the token is still somewhere in the file");
    const drift = driftOf(source);
    assert.ok(drift.includes('"tab": web accepts, spawn-core rejects'), drift.join("\n"));
    assert.ok(drift.includes('Direct Keyboard sends "tab" for "Tab"; spawn-core rejects it'), drift.join("\n"));
  }

  // The parser stops taking `9`: by a narrower range, or by a test of a shape
  // the reader does not know (refused, not waved through).
  const narrowed = driftOf(edited(DIGIT_TEST, "        || matches!(ch, '0'..='8')\n"));
  assert.ok(narrowed.includes('"9": web accepts, spawn-core rejects'), narrowed.join("\n"));
  assert.ok(narrowed.includes('Direct Keyboard sends "9" for "9"; spawn-core rejects it'), narrowed.join("\n"));
  assert.ok(!narrowed.some((line) => line.startsWith('"8"')), "and 8 is still a key");
  assert.match(
    driftOf(edited(DIGIT_TEST, "        || (ch.is_ascii_digit() && ch != '9')\n")).join("\n"),
    /^unreadable: tui\.rs: unreadable key char test/,
  );

  // The same for a letter range, a function key, an alias and a modifier.
  assert.ok(
    driftOf(edited("    ch.is_ascii_lowercase()\n", "    matches!(ch, 'a'..='y')\n")).includes(
      '"z": web accepts, spawn-core rejects',
    ),
  );
  assert.ok(
    driftOf(edited('            "f12" => Some(Self::F12),\n', "")).includes(
      '"f12": web accepts, spawn-core rejects',
    ),
  );
  assert.ok(
    driftOf(edited('"pagedown" | "pgdn" => Ok(Self::PageDown),', '"pagedown" => Ok(Self::PageDown),')).includes(
      '"pgdn": web accepts, spawn-core rejects',
    ),
  );
  assert.ok(
    driftOf(edited('"alt" | "meta" | "opt" => {', '"alt" | "meta" => {')).includes(
      '"opt+c": web accepts, spawn-core rejects',
    ),
  );
  // A key spawn-core gains is drift too: the web would refuse a key that works.
  assert.ok(
    driftOf(edited(TAB_ARM, `${TAB_ARM}            "menu" => Ok(Self::Menu),\n`)).includes(
      '"menu": web rejects, spawn-core accepts',
    ),
  );
  // An alias that starts naming another key.
  assert.ok(
    driftOf(edited('"delete" | "del" => Ok(Self::Delete),', '"delete" => Ok(Self::Delete),\n            "del" => Ok(Self::Insert),')).includes(
      '"del": web sends "delete", a different key to spawn-core',
    ),
  );

  // A key rejected before the arms are reached: the arms still name it, so
  // only reading each function whole can tell. The reader refuses the edit.
  const FROM_TOKEN = "    fn from_token(token: &str) -> Result<Self, String> {\n";
  const FROM_TOKEN_MATCH = "        match lower.as_str() {\n";
  const NOT_FROM_TOKEN = /^unreadable: tui\.rs: KeyCode::from_token before its match is not the code this test reads/;
  for (const guard of [
    'if token == "9" { return None; }',
    'if token.eq_ignore_ascii_case("tab") { return None; }',
    'if token == "9" {\n            return Err(format!("unsupported VT key {token:?}"));\n        }',
    'if lower == "tab" {\n            return Err(format!("unsupported VT key {token:?}"));\n        }',
  ]) {
    // As the function's first statement, and as the last one before its arms.
    for (const anchor of [FROM_TOKEN, FROM_TOKEN_MATCH]) {
      const source =
        anchor === FROM_TOKEN ? edited(anchor, `${anchor}        ${guard}\n`) : inFrontOf(anchor, `        ${guard}\n`);
      refuses(source, NOT_FROM_TOKEN);
    }
  }
  // Without the edit the same two keys are read as keys: the refusals above
  // are the edit's doing.
  assert.deepEqual(driftOf(tui), []);

  // The same in the other functions a key token passes through.
  refuses(
    inFrontOf("        match lower {\n", '        if lower == "f12" {\n            return None;\n        }\n'),
    /^unreadable: tui\.rs: FunctionKey::from_lower_token before its match is not the code this test reads/,
  );
  refuses(
    inFrontOf("    ch.is_ascii_lowercase()\n", "    if ch == '9' {\n        return false;\n    }\n"),
    /^unreadable: tui\.rs: unreadable key char test: if ch == '9' \{ return false; \}/,
  );
  refuses(
    inFrontOf(
      "        if is_supported_key_char(ch) {\n",
      "        if ch == '9' {\n            return Err(format!(\"unsupported VT key char {ch:?}\"));\n        }\n",
    ),
    /^unreadable: tui\.rs: KeyChar::new is not the code this test reads/,
  );
  const PARSE_GUARD = '        if raw.eq_ignore_ascii_case("tab") {\n            return Err(format!("invalid key chord {raw:?}"));\n        }\n';
  refuses(
    inFrontOf("        let parts: Vec<&str> = raw.split('+').collect();\n", PARSE_GUARD),
    /^unreadable: tui\.rs: KeyChord::parse before its match is not the code this test reads/,
  );
  refuses(
    inFrontOf("        let code = KeyCode::from_token(key_token)?;\n", PARSE_GUARD),
    /^unreadable: tui\.rs: KeyChord::parse after its match is not the code this test reads/,
  );
  // A guard inside an arm, on an arm, or an arm that shadows a later one.
  refuses(
    inFrontOf(
      "                    modifiers.shift = true;\n",
      '                    if key_token == "tab" {\n                        return Err(format!("no shift+tab in {raw:?}"));\n                    }\n',
    ),
    /^unreadable: tui\.rs: KeyChord::parse's "shift" arm is not the code this test reads/,
  );
  refuses(
    edited(TAB_ARM, '            "tab" => {\n                if token != "tab" {\n                    return Err(format!("unsupported VT key {token:?}"));\n                }\n                Ok(Self::Tab)\n            }\n'),
    /^unreadable: tui\.rs: unreadable key arm: "tab" =>/,
  );
  refuses(
    edited(TAB_ARM, '            "tab" if token == "tab" => Ok(Self::Tab),\n'),
    /^unreadable: tui\.rs: unreadable pattern: "tab" if token == "tab"/,
  );
  refuses(
    inFrontOf(TAB_ARM, '            "enter" | "tab" => Ok(Self::Enter),\n'),
    /^unreadable: tui\.rs: KeyCode::from_token names "enter" twice/,
  );
  refuses(
    inFrontOf(TAB_ARM, '            _ if token == "9" => Err(format!("unsupported VT key {token:?}")),\n'),
    /^unreadable: tui\.rs: unreadable key arm: _ if token == "9" =>/,
  );
});

test("the key chord drift check reads the line that opens a match or a function: an arm or a guard there is not skipped", () => {
  const { tui, edited, driftOf, refuses } = tuiUnderEdit();
  /** tui.rs with `code` behind the `{` that ends the line `opening`, on that
   * same line: where Rust reads it first, and a reader that starts at the
   * next line never looks. */
  const onOpeningLineOf = (opening: string, code: string, source = tui) => {
    assert.ok(opening.endsWith("{\n"));
    return edited(opening, `${opening.slice(0, -1)} ${code}\n`, source);
  };
  const PARSE_MATCH = "            match token.to_ascii_lowercase().as_str() {\n";
  const FROM_TOKEN_MATCH = "        match lower.as_str() {\n";
  const FUNCTION_MATCH = "        match lower {\n";

  // A guarded arm in front of the modifier arms: Rust now rejects `CTRL+a`,
  // and every arm on the lines below still stands as it was (review R5).
  refuses(
    onOpeningLineOf(PARSE_MATCH, '"ctrl" if *token == "CTRL" => return Err("disabled".into()),'),
    /^unreadable: tui\.rs: unreadable modifier arm: "ctrl" if \*token == "CTRL" => return Err\("disabled"\.into\(\)\),$/,
  );
  // The same arm without its guard, and one of a shape the arms below have:
  // it shadows the arm that names the token later.
  refuses(
    onOpeningLineOf(PARSE_MATCH, '"ctrl" => return Err("disabled".into()),'),
    /^unreadable: tui\.rs: unreadable modifier arm: "ctrl" => return Err/,
  );
  refuses(
    onOpeningLineOf(
      PARSE_MATCH,
      '"ctrl" => { if modifiers.alt { return Err(format!("duplicate alt modifier in {raw:?}")); } modifiers.alt = true; }',
    ),
    /^unreadable: tui\.rs: KeyChord::parse names "ctrl" twice$/,
  );

  // The named keys and the function keys are read the same way.
  refuses(
    onOpeningLineOf(FROM_TOKEN_MATCH, '"tab" if token != "tab" => return Err(format!("unsupported VT key {token:?}")),'),
    /^unreadable: tui\.rs: unreadable key arm: "tab" if token != "tab" => return Err/,
  );
  refuses(
    onOpeningLineOf(FROM_TOKEN_MATCH, '"tab" => Ok(Self::Escape),'),
    /^unreadable: tui\.rs: KeyCode::from_token names "tab" twice$/,
  );
  refuses(
    onOpeningLineOf(FUNCTION_MATCH, '"f12" if lower.len() == 4 => None,'),
    /^unreadable: tui\.rs: unreadable function key arm: "f12" if lower\.len\(\) == 4 => None,$/,
  );
  // An arm there is an arm: a key spawn-core gains on that line is drift.
  const gained = driftOf(onOpeningLineOf(FROM_TOKEN_MATCH, '"menu" => Ok(Self::Menu),'));
  assert.deepEqual(gained, ['"menu": web rejects, spawn-core accepts']);
  // A comment there is no arm, and is not waved through either.
  refuses(
    onOpeningLineOf(FROM_TOKEN_MATCH, "// named keys"),
    /^unreadable: tui\.rs: unreadable match arm: \/\/ named keys$/,
  );

  // The line that opens a function is read too. Rust takes each of these: an
  // early return, then the old body as a block of its own.
  const fnWrapped = (opening: string, guard: string, lastLines: string, closing: string) =>
    edited(lastLines, `${lastLines}${closing}`, onOpeningLineOf(opening, guard));
  refuses(
    fnWrapped(
      "fn is_supported_key_char(ch: char) -> bool {\n",
      "if ch == '9' { return false; } true && {",
      "            '`' | '\\\\' | '[' | ']' | ',' | '=' | '-' | '.' | '\\'' | ';' | '/'\n        )\n}\n",
      "}\n",
    ),
    /^unreadable: tui\.rs: unreadable key char test: if ch == '9' \{ return false; \} true && \{/,
  );
  refuses(
    fnWrapped(
      "    fn from_token(token: &str) -> Result<Self, String> {\n",
      'if token == "9" { return Err(format!("unsupported VT key {token:?}")); } {',
      '            _ => Err(format!("unsupported VT key {token:?}")),\n        }\n    }\n',
      "    }\n",
    ),
    /^unreadable: tui\.rs: KeyCode::from_token before its match is not the code this test reads/,
  );
  refuses(
    fnWrapped(
      "    fn from_lower_token(lower: &str) -> Option<Self> {\n",
      'if lower == "f12" { return None; } {',
      '            "f12" => Some(Self::F12),\n            _ => None,\n        }\n    }\n',
      "    }\n",
    ),
    /^unreadable: tui\.rs: FunctionKey::from_lower_token before its match is not the code this test reads/,
  );

  // A brace inside a string or a comment closes nothing: the block ends where
  // Rust ends it, and the arms behind such a line are still read as arms.
  const TAB_ARM = '            "tab" => Ok(Self::Tab),\n';
  const braceInString = driftOf(edited(TAB_ARM, '            "}" => Ok(Self::Escape),\n            "tabulator" => Ok(Self::Tab),\n'));
  assert.ok(braceInString.includes('"tab": web accepts, spawn-core rejects'), braceInString.join("\n"));
  assert.ok(!braceInString.some((line) => line.startsWith("unreadable")), braceInString.join("\n"));
  refuses(
    edited(TAB_ARM, `            // } an arm that is gone\n${TAB_ARM}`),
    /^unreadable: tui\.rs: unreadable match arm: \/\/ \} an arm that is gone$/,
  );

  // Unedited, all of it reads clean: the refusals above are the edits' doing.
  assert.deepEqual(driftOf(tui), []);
});

test("the Rust reader tells code from comments, strings and char literals the way rustc does", () => {
  /** The block that opens `source` closes with its last character. */
  const closesAtItsEnd = (source: string) => {
    assert.ok(source.startsWith("{") && source.endsWith("}"), source);
    assert.equal(rustBlockEnd(source, 0), source.length - 1, source);
  };
  // A brace that is not code opens and closes nothing.
  for (const notCode of [
    "// } to the end of the line\n",
    "/* } */",
    "/* outer /* } */ } */",
    "/* /* /* } */ } */ } */",
    "/** } a doc comment */",
    '"}"',
    '"\\"}"',
    '"\\\\" /* } */',
    'b"}"',
    'c"}"',
    'r"}"',
    'r"\\" /* } */',
    'r#" " } "#',
    'r#"}"#',
    'r##" "# } "##',
    'br#" " } "#',
    'cr#" " } "#',
    'let _ = r#" " } "#;',
    "'}'",
    "b'}'",
    "'\\u{7d}'",
    "'\\''; '}'",
    "'\\\\'; '}'",
    "'\"'; /* } */ '\"'",
  ]) {
    closesAtItsEnd(`{ ${notCode} }`);
    closesAtItsEnd(`{ { ${notCode} } ${notCode} }`);
    // The same text opens nothing either.
    closesAtItsEnd(`{ ${notCode.replaceAll("}", "{")} }`);
  }
  // A lifetime or a label is code, not the start of a char literal: the brace
  // behind it counts, and so does the one a quote further on.
  closesAtItsEnd("{ fn first<'a>(x: &'a str) -> &'a str { x } }");
  closesAtItsEnd("{ let x: &'static str = y; { } let z: Cow<'_, str> = w; }");
  closesAtItsEnd("{ 'outer: loop { break 'outer; } }");
  closesAtItsEnd("{ let a = ['{', '}']; if c == 'a' { } }");
  assert.equal(rustBlockEnd("{ let x: &'a str = y; } '}'", 0), 22);
  // A raw identifier and a number are code; neither is a string prefix.
  closesAtItsEnd("{ let r#match = 0x1b; { } }");
  closesAtItsEnd('{ let r = "}"; let br = r; { } }');
  // A block that is closed ends there; one that is not has no end.
  assert.equal(rustBlockEnd("{ { } } }", 0), 6);
  assert.equal(rustBlockEnd("{ { }", 0), -1);

  // What never ends is an error, never read to wherever a brace turns up.
  for (const [source, why] of [
    ["{ /* } }", /unterminated block comment/],
    ["{ /* outer /* inner */ } }", /unterminated block comment/],
    ['{ " } }', /unterminated string/],
    ['{ r#" " } }', /unterminated raw string/],
    ['{ r##" "# } }', /unterminated raw string/],
    ["{ '\\u{7d} }\n}", /unterminated char literal/],
    ["{ '' }", /empty char literal/],
    ["{ ' ; }", /unreadable quote/],
    ['{ f"}" }', /unknown string prefix f/],
    ["{ x'}' }", /unknown literal prefix x/],
    ["{ b'ab }", /unreadable byte literal/],
  ] as const) {
    assert.throws(() => rustBlockEnd(source, 0), why, source);
  }

  // Text that stands in a comment or a string is not found as code.
  const twice = 'impl A {\n    /* fn f() { } */\n    const S: &str = "fn f() { }";\n    fn f() { }\n}\n';
  assert.deepEqual(rustCodeOccurrences(twice, "fn f()", 0, twice.length), [twice.lastIndexOf("fn f()")]);
  assert.equal(rustFnBody(twice, "impl A {", "fn f()"), " ");

  // All of tui.rs reads to its end, and its braces are balanced.
  const tui = readFileSync(new URL("../../crates/spawn-core/src/tui.rs", import.meta.url), "utf8");
  let depth = 0;
  let opaque = 0;
  for (const token of rustTokens(tui, 0)) {
    if (token.opaque) opaque += 1;
    else if (tui[token.at] === "{") depth += 1;
    else if (tui[token.at] === "}") depth -= 1;
    assert.ok(depth >= 0, `tui.rs: a block closes at offset ${token.at} that was never opened`);
  }
  assert.equal(depth, 0);
  assert.ok(opaque > 1_000, "its comments and strings were seen as such");
});

test("a Rust char literal is read as the character rustc reads, and an unknown escape is an error", () => {
  for (const [literal, char] of [
    ["'a'", "a"],
    ["'0'", "0"],
    ["' '", " "],
    ["'\"'", '"'],
    ["'\\0'", "\u0000"],
    ["'\\n'", "\n"],
    ["'\\r'", "\r"],
    ["'\\t'", "\t"],
    ["'\\\\'", "\\"],
    ["'\\''", "'"],
    ["'\\\"'", '"'],
    ["'\\x00'", "\u0000"],
    ["'\\x1b'", "\u001b"],
    ["'\\x1B'", "\u001b"],
    ["'\\x41'", "A"],
    ["'\\x7f'", "\u007f"],
    ["'\\u{0}'", "\u0000"],
    ["'\\u{0000}'", "\u0000"],
    ["'\\u{41}'", "A"],
    ["'\\u{e9}'", "é"],
    ["'\\u{FEFF}'", "\ufeff"],
    ["'\\u{1F680}'", "🚀"],
    ["'\\u{10ffff}'", "\u{10ffff}"],
    ["'\\u{00d7ff}'", "\ud7ff"],
  ] as const) {
    assert.equal(rustChar(literal), char, literal);
  }
  // `\0` is NUL and nothing else: never the digit behind the backslash.
  assert.notEqual(rustChar("'\\0'"), "0");
  for (const literal of [
    "'\\q'",
    "'\\a'",
    "'\\e'",
    "'\\1'",
    "'\\01'",
    "'\\00'",
    "'\\N'",
    "'\\x'",
    "'\\x1'",
    "'\\x1g'",
    "'\\x80'",
    "'\\xff'",
    "'\\x001'",
    "'\\u'",
    "'\\u0041'",
    "'\\u{}'",
    "'\\u{g}'",
    "'\\u{1234567}'",
    "'\\u{110000}'",
    "'\\u{d800}'",
    "'\\u{DFFF}'",
    "'\\u{1_F680}'",
    "'\\u{41'",
    "'\\'",
    "''",
    "'ab'",
    "a",
  ]) {
    assert.throws(() => rustChar(literal), /^Error: tui\.rs: unreadable char literal: /, literal);
  }
});

test("the key chord drift check fails for a key char spawn-core gains by an escape, whatever the escape", () => {
  const { tui, edited, driftOf, refuses } = tuiUnderEdit();
  const LAST_KEY_CHARS = "'\\'' | ';' | '/'\n";
  /** tui.rs with one more char literal in `is_supported_key_char`. */
  const withKeyChar = (literal: string) => edited(LAST_KEY_CHARS, `'\\'' | ';' | '/' | ${literal}\n`);
  assert.ok(withKeyChar("'\\0'").includes("| '/' | '\\0'\n        )\n}"), "the edit is in the function");

  // NUL, by each of its spellings: spawn-core would take it, the web does not.
  // Read as the digit behind the backslash it is `0`, a key both sides have,
  // and nothing is reported (review R6).
  for (const nul of ["'\\0'", "'\\x00'", "'\\u{0}'", "'\\u{0000}'"]) {
    const drift = driftOf(withKeyChar(nul));
    assert.ok(drift.includes('"\\u0000": web rejects, spawn-core accepts'), `${nul}: ${drift.join("\n")}`);
    assert.ok(
      drift.includes('"\\u0000": spawn-core\'s is_supported_key_char takes it, the web has no such key'),
      `${nul}: ${drift.join("\n")}`,
    );
  }
  // Escape, by both of its spellings.
  for (const esc of ["'\\x1b'", "'\\u{1b}'"]) {
    const drift = driftOf(withKeyChar(esc));
    assert.ok(drift.includes('"\\u001b": web rejects, spawn-core accepts'), `${esc}: ${drift.join("\n")}`);
  }
  // A printable key the web refuses, spelled as an escape.
  assert.ok(driftOf(withKeyChar("'\\x21'")).includes('"!": web rejects, spawn-core accepts'));
  assert.ok(driftOf(withKeyChar("'\\u{21}'")).includes('"!": web rejects, spawn-core accepts'));
  assert.ok(driftOf(withKeyChar("'\\\"'")).includes('"\\"": web rejects, spawn-core accepts'));
  // A character `KeyChord::parse` refuses as whitespace, by Rust's test or by
  // this file's: it is a key char all the same, and the web has none.
  for (const [literal, char] of [
    ["'\\n'", "\\n"],
    ["'\\t'", "\\t"],
    ["'\\u{feff}'", "\ufeff"],
    ["'\\u{85}'", "\u0085"],
  ]) {
    const drift = driftOf(withKeyChar(literal));
    assert.ok(
      drift.includes(`"${char}": spawn-core's is_supported_key_char takes it, the web has no such key`),
      `${literal}: ${drift.join("\n")}`,
    );
  }
  // A range that ends in an escape is read to its end.
  assert.ok(
    driftOf(withKeyChar("'\\x21'..='\\x23'")).includes('"#": web rejects, spawn-core accepts'),
  );

  // An escape that is none, or one out of range: refused, not read as the
  // character behind the backslash (`q`, `a` and `1` are keys both sides have).
  for (const literal of ["'\\q'", "'\\a'", "'\\1'", "'\\x80'", "'\\x1'", "'\\u{110000}'", "'\\u{d800}'", "'\\u{}'"]) {
    refuses(withKeyChar(literal), /^unreadable: tui\.rs: unreadable char literal: '\\/);
  }
  // The same in the arm that builds a key from an escape.
  const BACKSLASH_ARM = "\"backslash\" => Ok(Self::Char(KeyChar('\\\\'))),";
  assert.deepEqual(
    driftOf(edited(BACKSLASH_ARM, "\"backslash\" => Ok(Self::Char(KeyChar('\\x5c'))),")),
    [],
    "the same key by another spelling is no drift",
  );
  assert.ok(
    driftOf(edited(BACKSLASH_ARM, "\"backslash\" => Ok(Self::Char(KeyChar('\\0'))),")).includes(
      '"backslash": web sends "\\\\", a different key to spawn-core',
    ),
  );
  refuses(
    edited(BACKSLASH_ARM, "\"backslash\" => Ok(Self::Char(KeyChar('\\q'))),"),
    /^unreadable: tui\.rs: unreadable char literal: '\\q'$/,
  );

  // Unedited, all of it reads clean: what is reported above is the edits' doing.
  assert.deepEqual(driftOf(tui), []);
});

test("a Rust char set counts Unicode scalar values, not UTF-16 units", () => {
  // One char above U+FFFF is two UTF-16 units: `length` says 2 of it, and
  // `charCodeAt(0)` its high surrogate, 0xD800.
  assert.equal("\u{10000}".length, 2);
  assert.equal(scalarIn("\u{10000}"), 0x10000);
  assert.equal(scalarIn("\u{10ffff}"), 0x10ffff);
  assert.equal(scalarIn("a"), 0x61);
  for (const none of ["", "ab", "\u{10000}\u{10000}", "a\u{10000}", "\ud800", "\udfff", "\ud800a"]) {
    assert.equal(scalarIn(none), null, JSON.stringify(none));
  }

  // From the last char of the BMP to the first above it: two chars.
  const acrossBmp = new RustCharSet();
  acrossBmp.add("\u{ffff}", "\u{10000}");
  assert.deepEqual(
    ["\u{fffe}", "\u{ffff}", "\u{10000}", "\u{10001}"].map((char) => acrossBmp.has(char)),
    [false, true, true, false],
  );
  assert.equal(acrossBmp.has("\ud800"), false, "half of U+10000 is no char");
  assert.equal(acrossBmp.has("\u{10000}\u{10000}"), false, "two chars are not one");
  assert.deepEqual(acrossBmp.ascii(), []);
  assert.deepEqual(acrossBmp.beyondAscii(), [[0xffff, 0x10000]]);

  // A range across the surrogates holds the scalars on both sides of them.
  const acrossSurrogates = new RustCharSet();
  acrossSurrogates.add("\u{d7ff}", "\u{e000}");
  assert.ok(acrossSurrogates.has("\u{d7ff}") && acrossSurrogates.has("\u{e000}"));
  assert.equal(acrossSurrogates.has("\udbff"), false);

  // A range that starts in ASCII and ends above it is told apart at U+007F.
  const fromAscii = new RustCharSet();
  fromAscii.add("~", "\u{a0}");
  fromAscii.add("a");
  assert.deepEqual(fromAscii.ascii(), ["a", "~", "\u007f"]);
  assert.deepEqual(fromAscii.beyondAscii(), [[0x80, 0xa0]]);

  // Every scalar there is: held as one range, and nothing is spelled out.
  const all = new RustCharSet();
  all.add("\u{0}", "\u{10ffff}");
  assert.equal(all.ascii().length, 128);
  assert.deepEqual(all.beyondAscii(), [[0x80, 0x10ffff]]);
  assert.ok(all.has("\u{1f600}"));

  const set = new RustCharSet();
  assert.throws(() => set.add("b", "a"), /^Error: tui\.rs: char range runs backwards: U\+0062\.\.=U\+0061$/);
  assert.throws(
    () => set.add("\u{10000}", "\u{ffff}"),
    /^Error: tui\.rs: char range runs backwards: U\+10000\.\.=U\+FFFF$/,
  );
  for (const [first, last] of [["ab", "c"], ["a", "bc"], ["", "a"], ["\ud800", "\udfff"], ["a", "\udc00"]]) {
    assert.throws(() => set.add(first, last), /^Error: tui\.rs: not one char: /, JSON.stringify([first, last]));
  }
  assert.deepEqual(set.beyondAscii(), [], "a refused range adds nothing");
  assert.deepEqual(set.ascii(), []);
});

test("the key chord drift check fails for a key char above U+FFFF, alone or in a range, and for a range of any size", () => {
  const { tui, edited, driftOf, refuses } = tuiUnderEdit();
  const LAST_KEY_CHARS = "'\\'' | ';' | '/'\n";
  /** tui.rs with one more item in `is_supported_key_char`'s `matches!`. */
  const withKeyChars = (item: string) => edited(LAST_KEY_CHARS, `'\\'' | ';' | '/' | ${item}\n`);
  const accepted = (char: string) => `${JSON.stringify(char)}: web rejects, spawn-core accepts`;
  const coreOnly = (char: string, where = "") =>
    `${JSON.stringify(char)}: spawn-core's is_supported_key_char takes it, the web has no such key${where}`;
  /** The drift of tui.rs with `item` added holds every line of `lines`. */
  const drifts = (item: string, ...lines: string[]) => {
    const drift = driftOf(withKeyChars(item));
    for (const line of lines) assert.ok(drift.includes(line), `${item}: ${line} is not in\n${drift.join("\n")}`);
  };

  // U+FFFF to U+10000: two chars. Counted in UTF-16 units the range ran from
  // 0xFFFF down to 0xD800, was read as empty, and the check stayed green
  // (review R7).
  drifts(
    "'\\u{ffff}'..='\\u{10000}'",
    accepted("\u{ffff}"),
    coreOnly("\u{ffff}", " (U+FFFF, the first such of U+FFFF..=U+10000)"),
  );
  // One char above the BMP is one char: a key token `KeyChord::parse` takes.
  drifts("'\\u{10000}'", accepted("\u{10000}"), coreOnly("\u{10000}"));
  drifts(
    "'\\u{1f600}'..='\\u{1f601}'",
    accepted("\u{1f600}"),
    coreOnly("\u{1f600}", " (U+1F600, the first such of U+1F600..=U+1F601)"),
  );
  // The same chars written out instead of escaped.
  drifts("'\u{1f600}'", accepted("\u{1f600}"), coreOnly("\u{1f600}"));
  drifts(
    "'\u{1f600}'..='\u{1f601}'",
    coreOnly("\u{1f600}", " (U+1F600, the first such of U+1F600..=U+1F601)"),
  );
  // The last scalar there is, and a range that ends on it.
  drifts("'\\u{10ffff}'", accepted("\u{10ffff}"), coreOnly("\u{10ffff}"));
  drifts(
    "'\\u{10fffe}'..='\\u{10ffff}'",
    coreOnly("\u{10fffe}", " (U+10FFFE, the first such of U+10FFFE..=U+10FFFF)"),
  );

  // A range from inside ASCII to above it: its ASCII chars one by one, and
  // the rest by its first char.
  drifts(
    "'\\x7e'..='\\u{a0}'",
    accepted("~"),
    accepted("\u007f"),
    coreOnly("~"),
    coreOnly("\u007f"),
    coreOnly("\u0080", " (U+0080, the first such of U+0080..=U+00A0)"),
  );
  // A range across the surrogates is one rustc takes: both sides are chars.
  drifts(
    "'\\u{d7ff}'..='\\u{e000}'",
    accepted("\u{d7ff}"),
    coreOnly("\u{d7ff}", " (U+D7FF, the first such of U+D7FF..=U+E000)"),
  );

  // Every scalar above ASCII, and every scalar: over a million chars. The
  // check says so at the first of them above ASCII and spells none of the
  // others out: one line for the range, not one per char.
  drifts(
    "'\\u{80}'..='\\u{10ffff}'",
    accepted("\u0080"),
    coreOnly("\u0080", " (U+0080, the first such of U+0080..=U+10FFFF)"),
  );
  const aboveAscii = driftOf(withKeyChars("'\\u{80}'..='\\u{10ffff}'"));
  assert.equal(
    aboveAscii.filter((line) => line.includes("the web has no such key")).length,
    1,
    "one line for the range",
  );
  assert.ok(aboveAscii.length < 16, "and besides it only the tokens every run compares");
  drifts(
    "'\\0'..='\\u{10ffff}'",
    accepted("!"),
    coreOnly("\u0000"),
    coreOnly("\u0080", " (U+0080, the first such of U+0080..=U+10FFFF)"),
  );
  const everyScalar = driftOf(withKeyChars("'\\0'..='\\u{10ffff}'"));
  assert.equal(
    everyScalar.filter((line) => line.includes("the web has no such key")).length,
    128 - 47 + 1,
    "the ASCII chars the web has no key for, one by one, and one line for all above",
  );

  // A range that runs backwards is an error to rustc, and to this reader:
  // never an empty range that adds nothing.
  refuses(
    withKeyChars("'\\u{10000}'..='\\u{ffff}'"),
    /^unreadable: tui\.rs: char range runs backwards: U\+10000\.\.=U\+FFFF$/,
  );
  refuses(withKeyChars("'b'..='a'"), /^unreadable: tui\.rs: char range runs backwards: U\+0062\.\.=U\+0061$/);
  refuses(withKeyChars("'\u{1f601}'..='\u{1f600}'"), /^unreadable: tui\.rs: char range runs backwards: U\+1F601\.\.=U\+1F600$/);
  // A surrogate is no char, as an end of a range or written out alone (which
  // only a string in memory can hold: a file read as UTF-8 has none).
  refuses(withKeyChars("'\\u{d800}'..='\\u{dfff}'"), /^unreadable: tui\.rs: unreadable char literal: '\\u\{d800\}'$/);
  refuses(withKeyChars("'a'..='\\u{dfff}'"), /^unreadable: tui\.rs: unreadable char literal: '\\u\{dfff\}'$/);
  refuses(withKeyChars("'\ud800'"), /^unreadable: tui\.rs: unreadable char literal: /);
  // Two chars between the quotes are no char literal, above U+FFFF either.
  refuses(withKeyChars("'\u{1f600}\u{1f601}'"), /^unreadable: /);
  // A range has two ends.
  refuses(withKeyChars("'a'..='b'..='c'"), /^unreadable: /);

  // A range inside the keys both sides have is no drift, by any spelling.
  assert.deepEqual(driftOf(withKeyChars("'a'..='c'")), []);
  assert.deepEqual(driftOf(withKeyChars("'\\x61'..='\\u{63}'")), []);
  assert.deepEqual(driftOf(tui), []);
});

test("key chord tokens are lower-cased as spawn-core does it: ASCII letters only", () => {
  assert.equal(normalizeKeyChord("K"), "k");
  assert.equal(normalizeKeyChord("CTRL+K"), "ctrl+k");
  assert.equal(normalizeKeyChord("BackSpace"), "backspace");
  // The Kelvin sign is `k` in Unicode's lower case, and no key to
  // `to_ascii_lowercase`: spawn-core rejects the token, and so does the web.
  assert.equal("\u212a".toLowerCase(), "k");
  for (const raw of ["\u212a", "ctrl+\u212a", "bac\u212aspace", "bac\u212aslash", "shift+\u212a"]) {
    assert.equal(normalizeKeyChord(raw), null, JSON.stringify(raw));
  }
  assert.equal(directKeyFromEvent({ key: "\u212a", ctrlKey: true }), null);
  assert.deepEqual(directKeyFromEvent({ key: "\u212a" }), { kind: "unsupported", key: "\u212a" });
});

test("the key chord drift check reads a function to the brace Rust ends it at, past a brace in a comment or a raw string", () => {
  const { tui, edited, inFrontOf, driftOf, refuses } = tuiUnderEdit();
  const TAB_ARM = '            "tab" => Ok(Self::Tab),\n';
  const MENU_ARM = '            "menu" => Ok(Self::Menu),\n';
  const FROM_TOKEN = "    fn from_token(token: &str) -> Result<Self, String> {\n";
  const FROM_TOKEN_MATCH = "        match lower.as_str() {\n";
  const KEY_CHARS_END = "'\\'' | ';' | '/'\n        )\n";
  const INJECTED = ["/* } */", "/* outer /* } */ } */", 'let _ = r#" " } "#;'];
  const literally = (text: string) => text.replace(/[.*+?^${}()|[\]\\/]/g, "\\$&");

  for (const injected of INJECTED) {
    // In the impl, in front of the function: Rust reads on, and so does the
    // reader. The function is read whole, and a key it gains behind the brace
    // is reported as that key.
    const item = injected.startsWith("let") ? `fn probe() { ${injected} }` : injected;
    const inImpl = inFrontOf(FROM_TOKEN, `    ${item}\n`);
    assert.deepEqual(driftOf(inImpl), [], injected);
    assert.deepEqual(
      driftOf(edited(TAB_ARM, `${TAB_ARM}${MENU_ARM}`, inImpl)),
      ['"menu": web rejects, spawn-core accepts'],
      injected,
    );

    // In the function, in front of a key it gains. A reader that took the
    // brace for code would end the function there and never see the key. It
    // is read to its real end: the refusal names the injected line whole,
    // because a statement or a comment there is not code this test knows.
    if (injected.startsWith("let")) {
      const source = edited(TAB_ARM, `${TAB_ARM}${MENU_ARM}`, inFrontOf(FROM_TOKEN_MATCH, `        ${injected}\n`));
      refuses(
        source,
        new RegExp(
          `^unreadable: tui\\.rs: KeyCode::from_token before its match is not the code this test reads: .*${literally(injected)}$`,
        ),
      );
    } else {
      const source = edited(TAB_ARM, `${TAB_ARM}            ${injected}\n${MENU_ARM}`);
      refuses(source, new RegExp(`^unreadable: tui\\.rs: unreadable match arm: ${literally(injected)}$`));
    }
    // The same in the one-expression function, in front of a key char it gains.
    refuses(
      edited(KEY_CHARS_END, `${KEY_CHARS_END}        ${injected.startsWith("let") ? '/* r#" " } "# */' : injected}\n        || matches!(ch, '!')\n`),
      new RegExp(
        `^unreadable: tui\\.rs: unreadable key char test: +${literally(injected.startsWith("let") ? '/* r#" " } "# */' : injected)} \\|\\| matches!\\(ch, '!'\\)$`,
      ),
    );
  }

  // A raw string in an arm, where the old reader saw a string end at the
  // first quote: the arm is not one this test knows, and is named whole.
  refuses(
    edited(TAB_ARM, `            "tab" => { let _ = r#" " } "#; Ok(Self::Tab) }\n${MENU_ARM}`),
    /^unreadable: tui\.rs: unreadable key arm: "tab" => \{ let _ = r#" " \} "#; Ok\(Self::Tab\) \}$/,
  );

  // A copy of a function in a comment or a string is not the function: the
  // one rustc compiles is read, and what it gains is reported.
  const FROM_TOKEN_END = '            _ => Err(format!("unsupported VT key {token:?}")),\n        }\n    }\n';
  const realFn = tui.slice(tui.indexOf(FROM_TOKEN), tui.indexOf(FROM_TOKEN_END) + FROM_TOKEN_END.length);
  assert.ok(realFn.startsWith(FROM_TOKEN) && realFn.includes(TAB_ARM) && realFn.endsWith(FROM_TOKEN_END));
  const gained = tui.replace(TAB_ARM, `${TAB_ARM}${MENU_ARM}`);
  for (const decoy of [`    /*\n${realFn}    */\n`, `    const DECOY: &str = r#"\n${realFn}"#;\n`]) {
    const source = gained.replace(FROM_TOKEN, `${decoy}${FROM_TOKEN}`);
    assert.equal(source.split(FROM_TOKEN).length, 3, "the signature stands twice in the text");
    assert.deepEqual(driftOf(source), ['"menu": web rejects, spawn-core accepts']);
  }
  // A second one in code is refused: which of the two Rust calls is not
  // something a reader of the text can tell.
  refuses(
    gained.replace(FROM_TOKEN, `    #[cfg(any())]\n${realFn}${FROM_TOKEN}`),
    /^unreadable: tui\.rs: fn from_token\(token: &str\) -> Result<Self, String> stands 2 times in impl KeyCode \{, not once$/,
  );
  refuses(
    `${tui}\n#[cfg(any())]\nimpl KeyCode {\n${realFn}}\n`,
    /^unreadable: tui\.rs: impl KeyCode \{ stands 2 times, not once$/,
  );

  // Unedited, all of it reads clean: the refusals above are the edits' doing.
  assert.deepEqual(driftOf(tui), []);
});

function capsFor(snapshot: TuiSnapshot, role: SessionRole = { kind: "operator" }): ActionCapabilities {
  return evaluateActionCapabilities(
    role,
    false,
    { kind: "ready", address: snapshot.address, snapshot, capturedAtMs: 1_000 },
    snapshot.address,
  );
}

const keys = (...chords: string[]): DirectKeyBatch => ({ kind: "send_keys", keys: chords });
const namedKey = (key: string): DirectKeyInput => ({ kind: "send_key", key });
const INTERRUPT = { kind: "interrupt" } as const;

test("directKeyToAction sends guarded send_keys or an interrupt, and fails closed on PlainTextOnly", () => {
  const styledCaps = capsFor(styledSnapshotFixture("t1", "0xaaaa111122223333"));
  assert.equal(directKeyboardSupport(styledCaps), "keys");

  assert.deepEqual(directKeyToAction(INTERRUPT, styledCaps), {
    ok: true,
    action: { action: "interrupt", timeout_ms: 5_000 },
  });
  assert.deepEqual(directKeyToAction(keys("enter"), styledCaps), {
    ok: true,
    action: { action: "send_keys", keys: ["enter"], expected_guard: "0xaaaa111122223333" },
  });
  // Keys typed in a row are one request against one guard.
  assert.deepEqual(directKeyToAction(keys("l", "s", "space", "shift+a", "ctrl+d", "enter"), styledCaps), {
    ok: true,
    action: {
      action: "send_keys",
      keys: ["l", "s", "space", "shift+a", "ctrl+d", "enter"],
      expected_guard: "0xaaaa111122223333",
    },
  });
  // A chord the server would reject never leaves the browser.
  assert.equal(directKeyToAction(keys("a", "!"), styledCaps).ok, false);

  // The same batch binds to whichever guard is current when it is sent.
  const later = capsFor(styledSnapshotFixture("t1", "0xbbbb111122223333"));
  assert.deepEqual(directKeyToAction(keys("enter"), later), {
    ok: true,
    action: { action: "send_keys", keys: ["enter"], expected_guard: "0xbbbb111122223333" },
  });

  // PlainTextOnly: every key fails closed, Enter included. Nothing is turned
  // into send_text and nothing goes out unguarded; only the interrupt works.
  const plainCaps = capsFor(plainTextSnapshotFixture("n252/t7"));
  assert.equal(directKeyboardSupport(plainCaps), "interrupt_only");
  for (const batch of [keys("enter"), keys("up"), keys("a"), keys("space"), keys("a", "enter")]) {
    const refused = directKeyToAction(batch, plainCaps);
    assert.equal(refused.ok, false, JSON.stringify(batch));
    if (!refused.ok) assert.ok(refused.message.includes("PlainTextOnly"));
  }
  assert.deepEqual(directKeyToAction(INTERRUPT, plainCaps), {
    ok: true,
    action: { action: "interrupt", timeout_ms: 5_000 },
  });

  // ReadOnlyViewer and an exited terminal fail closed for every kind, with a reason.
  const exited = styledSnapshotFixture("t1");
  exited.live_state = { state: "exited" } as TuiSnapshot["live_state"];
  for (const caps of [
    capsFor(styledSnapshotFixture("t1"), { kind: "viewer", expiresAtMs: 9_999_999_999_999 }),
    capsFor(exited),
  ]) {
    assert.equal(directKeyboardSupport(caps), "none");
    for (const batch of [INTERRUPT, keys("enter")]) {
      const blocked = directKeyToAction(batch, caps);
      assert.equal(blocked.ok, false, batch.kind);
      if (!blocked.ok) assert.ok(blocked.message.length > 0);
    }
  }

  // Whatever the screen, a Direct Keyboard action is never send_text.
  for (const caps of [styledCaps, later, plainCaps]) {
    for (const batch of [INTERRUPT, keys("enter"), keys("a", "b")]) {
      const built = directKeyToAction(batch, caps);
      if (built.ok) assert.ok(["send_keys", "interrupt"].includes(built.action.action));
    }
  }
});

/** Enqueue each input for `address`, asserting every one is accepted. */
function enqueueAll(
  start: DirectKeyQueue,
  address: string,
  inputs: readonly DirectKeyInput[],
): DirectKeyQueue {
  let queue = start;
  for (const input of inputs) {
    const res = enqueueDirectKey(queue, address, input);
    assert.equal(res.accepted, true);
    queue = res.queue;
  }
  return queue;
}

/** Drain the queue for `address` one batch at a time, as the view does. */
function drainAll(start: DirectKeyQueue, address: string): DirectKeyBatch[] {
  const out: DirectKeyBatch[] = [];
  let queue = start;
  for (;;) {
    const taken = takeDirectKeyBatch(queue, address);
    queue = taken.queue;
    if (!taken.next) return out;
    assert.equal(taken.next.address, address);
    out.push(taken.next.batch);
  }
}

test("direct key queue leaves in FIFO batches: keys in a row together, an interrupt alone", () => {
  const typed: DirectKeyInput[] = [
    namedKey("up"),
    namedKey("up"),
    INTERRUPT,
    namedKey("enter"),
    INTERRUPT,
    INTERRUPT,
    namedKey("tab"),
    namedKey("shift+a"),
    namedKey("space"),
  ];
  const queue = enqueueAll(EMPTY_DIRECT_KEY_QUEUE, "t1", typed);
  assert.equal(queue.address, "t1");
  assert.deepEqual(queue.pending, typed, "the queue holds keystrokes, one entry each");

  const first = takeDirectKeyBatch(queue, "t1");
  assert.deepEqual(first.next, { address: "t1", batch: keys("up", "up") });
  assert.equal(first.queue.pending.length, typed.length - 2);
  assert.equal(first.queue.generation, queue.generation, "taking is not a reset");

  assert.deepEqual(drainAll(queue, "t1"), [
    keys("up", "up"),
    INTERRUPT,
    keys("enter"),
    INTERRUPT,
    INTERRUPT,
    keys("tab", "shift+a", "space"),
  ]);
  assert.deepEqual(takeDirectKeyBatch(EMPTY_DIRECT_KEY_QUEUE, "t1"), {
    queue: EMPTY_DIRECT_KEY_QUEUE,
    next: null,
  });

  // A key typed after a batch was taken starts the next request: what was
  // taken is already on the wire.
  let live = enqueueAll(EMPTY_DIRECT_KEY_QUEUE, "t1", [namedKey("a")]);
  const inFlight = takeDirectKeyBatch(live, "t1");
  assert.deepEqual(inFlight.next?.batch, keys("a"));
  live = enqueueAll(inFlight.queue, "t1", [namedKey("b"), namedKey("c")]);
  assert.deepEqual(drainAll(live, "t1"), [keys("b", "c")]);
});

test("direct key queue holds at most 64 keystrokes and refuses the newest when full", () => {
  assert.equal(DIRECT_KEY_QUEUE_MAX, 64);
  const filled = enqueueAll(
    EMPTY_DIRECT_KEY_QUEUE,
    "t1",
    Array.from({ length: DIRECT_KEY_QUEUE_MAX }, (_, i) => namedKey(i % 2 === 0 ? "up" : "down")),
  );
  assert.equal(filled.pending.length, 64);

  for (const overflow of [namedKey("enter"), INTERRUPT]) {
    const refused = enqueueDirectKey(filled, "t1", overflow);
    assert.equal(refused.accepted, false, overflow.kind);
    assert.deepEqual(refused.queue, filled, "a full queue keeps exactly what it held");
  }

  // A full queue of keys is one batch of 64 chords. Even with the longest
  // chord there is, the request stays far under the server's 16 KiB body limit
  // (`MAX_INPUT_BODY` in crates/spawn-cli/src/serve.rs).
  const widest = enqueueAll(
    EMPTY_DIRECT_KEY_QUEUE,
    "t1",
    Array.from({ length: DIRECT_KEY_QUEUE_MAX }, () => namedKey("ctrl+backspace")),
  );
  const batch = takeDirectKeyBatch(widest, "t1");
  assert.equal(batch.queue.pending.length, 0);
  assert.ok(batch.next);
  const built = directKeyToAction(batch.next.batch, capsFor(styledSnapshotFixture("t1")));
  assert.ok(built.ok && built.action.action === "send_keys");
  if (built.ok && built.action.action === "send_keys") {
    assert.equal(built.action.keys.length, 64);
    assert.ok(new TextEncoder().encode(JSON.stringify(built.action)).length < 2 * 1024);
  }

  // Taking a batch makes room again.
  const refilled = enqueueDirectKey(batch.queue, "t1", namedKey("enter"));
  assert.equal(refilled.accepted, true);
  assert.equal(refilled.queue.pending.length, 1);
});

test("direct key queue resets on agent switch and on toggle-off, and says so to a drain in flight", () => {
  const typed = enqueueAll(EMPTY_DIRECT_KEY_QUEUE, "t1", [namedKey("d"), namedKey("enter")]);

  // Toggle-off / unmount: an explicit reset drops everything and moves the generation.
  const off = resetDirectKeyQueue(typed);
  assert.deepEqual(off.pending, []);
  assert.equal(off.address, null);
  assert.equal(off.generation, typed.generation + 1);
  assert.deepEqual(drainAll(off, "t1"), []);

  // Agent switch seen by the drain: keys typed for t1 are never delivered to t2.
  const switched = takeDirectKeyBatch(typed, "t2");
  assert.equal(switched.next, null);
  assert.deepEqual(switched.queue.pending, []);
  assert.equal(switched.queue.generation, typed.generation + 1);
  // Capture is off (or the view is gone): the target is null.
  const gone = takeDirectKeyBatch(typed, null);
  assert.equal(gone.next, null);
  assert.deepEqual(gone.queue.pending, []);

  // Agent switch seen by the next keydown: the old keys are dropped, not merged.
  const retyped = enqueueDirectKey(typed, "t2", namedKey("x"));
  assert.equal(retyped.accepted, true);
  assert.equal(retyped.queue.address, "t2");
  assert.equal(retyped.queue.generation, typed.generation + 1);
  assert.deepEqual(drainAll(retyped.queue, "t2"), [keys("x")]);
  assert.deepEqual(drainAll(retyped.queue, "t1"), []);

  // A drain awaiting its request compares generations to learn it was reset,
  // even when new keys for the same terminal arrived in the meantime.
  const draining = takeDirectKeyBatch(typed, "t1");
  const afterToggle = enqueueAll(resetDirectKeyQueue(draining.queue), "t1", [namedKey("y")]);
  assert.notEqual(afterToggle.generation, draining.queue.generation);
  assert.deepEqual(drainAll(afterToggle, "t1"), [keys("y")]);
});

const tick = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

function deferred(): { promise: Promise<void>; release: () => void } {
  let release!: () => void;
  const promise = new Promise<void>((resolve) => {
    release = resolve;
  });
  return { promise, release };
}

/** A fake terminal host wired exactly as the view wires the real one: one
 * shared action chain, composer actions through `dispatchSerializedAction`,
 * Direct Keyboard through `drainDirectKeyQueue`, and one latest-snapshot cell
 * that every reload writes and every key batch binds to.
 *
 * Each terminal has a guard that moves with every action it takes; a guarded
 * action carrying any other guard is refused, as the server's 409 does. */
function directKeyHarness(
  options: {
    selected?: string;
    plainText?: readonly string[];
    /** Runs while request `call` is in flight. `false` makes the server refuse
     * it; throwing makes the request reject with no answer. */
    onPost?: (call: number, h: ReturnType<typeof directKeyHarness>) => boolean | void | Promise<boolean | void>;
    /** `false` makes reload `call` fail. */
    onRefresh?: (call: number) => boolean | void;
  } = {},
) {
  const turns = new Map<string, number>();
  const guardAfter = (n: number) => `0x${n.toString(16).padStart(16, "0")}`;
  const guardOf = (address: string) => guardAfter(turns.get(address) ?? 0);
  const snapshotOf = (address: string): TuiSnapshot =>
    options.plainText?.includes(address)
      ? plainTextSnapshotFixture(address)
      : styledSnapshotFixture(address, guardOf(address));
  let fetchSeq = 0;
  // As the view keeps it: per terminal, the newest fetch that had started when
  // the newest action aimed at it got its answer.
  const answered = new Map<string, number>();
  const land = (address: string, seq: number, snapshot: TuiSnapshot) => {
    if (h.selected !== address || isStaleSnapshotFetch(h.latest, address, seq)) return;
    h.latest = { address, snapshot, seq };
  };
  const ports = {
    serialized: createActionChain(),
    async post(address: string, action: TuiAction): Promise<boolean> {
      h.inFlight += 1;
      h.maxInFlight = Math.max(h.maxInFlight, h.inFlight);
      h.posts.push({ address, action });
      h.log.push(`post ${address} ${action.action}`);
      const call = h.posts.length;
      try {
        await tick();
        const verdict = await options.onPost?.(call, h);
        answered.set(address, fetchSeq);
        if (verdict === false) return false;
        const expected =
          action.action === "send_keys"
            ? action.expected_guard
            : action.action === "send_text" && action.policy.kind === "only_if"
              ? action.policy.expected_guard
              : undefined;
        if (expected !== undefined && expected !== guardOf(address)) {
          h.conflicts += 1;
          return false;
        }
        turns.set(address, (turns.get(address) ?? 0) + 1);
        return true;
      } finally {
        h.inFlight -= 1;
      }
    },
    async refresh(address: string): Promise<boolean> {
      h.refreshes.push(address);
      h.log.push(`refresh ${address}`);
      const call = h.refreshes.length;
      const seq = (fetchSeq += 1);
      await tick();
      if (options.onRefresh?.(call) === false) return false;
      land(address, seq, snapshotOf(address));
      return true;
    },
  };
  const h = {
    queue: { current: EMPTY_DIRECT_KEY_QUEUE },
    selected: (options.selected ?? "t1") as string | null,
    capturing: true,
    latest: null as LatestSnapshot | null,
    posts: [] as Array<{ address: string; action: TuiAction }>,
    refreshes: [] as string[],
    log: [] as string[],
    stops: [] as Array<{ address: string; stop: DirectKeyDrainStop; dropped: number }>,
    conflicts: 0,
    inFlight: 0,
    maxInFlight: 0,
    guardAfter,
    guardOf,
    /** What an action sent to `address` right now would be bound to. */
    capabilities: (address: string): ActionCapabilities =>
      capabilitiesOfLatestSnapshot({ kind: "operator" }, false, h.latest, address, answered.get(address) ?? 0),
    /** Select `address` and show its screen, as a poll that just landed does. */
    select(address: string) {
      h.selected = address;
      land(address, (fetchSeq += 1), snapshotOf(address));
    },
    /** A poll: reads the screen now, and lands whenever the test says. */
    poll(address: string): () => void {
      const seq = (fetchSeq += 1);
      const seen = snapshotOf(address);
      return () => land(address, seq, seen);
    },
    /** The terminal moves on its own (the agent printed something). */
    advance(address: string) {
      turns.set(address, (turns.get(address) ?? 0) + 1);
    },
    type(address: string, ...inputs: DirectKeyInput[]) {
      h.queue.current = enqueueAll(h.queue.current, address, inputs);
    },
    reset() {
      h.queue.current = resetDirectKeyQueue(h.queue.current);
    },
    /** Block the shared chain, as a slow action ahead in the line does. */
    hold(): () => void {
      const gate = deferred();
      void ports.serialized(() => gate.promise);
      return gate.release;
    },
    /** A composer action that was built at the click. */
    composer(address: string, action: TuiAction): Promise<boolean> {
      return dispatchSerializedAction(ports, address, () => action);
    },
    /** A composer action as the view sends it: bound at its turn. */
    dispatch(address: string, bind: () => TuiAction | null, taken?: () => void): Promise<boolean> {
      return dispatchSerializedAction(ports, address, bind, taken);
    },
    drain(): Promise<void> {
      return drainDirectKeyQueue({
        ...ports,
        queue: h.queue,
        captureTarget: () => (h.capturing ? h.selected : null),
        capabilities: h.capabilities,
        stopped(address, stop, dropped) {
          h.stops.push({ address, stop, dropped });
        },
      });
    },
  };
  h.select(options.selected ?? "t1");
  return h;
}

test("drainDirectKeyQueue sends one batch at a time, oldest first, each bound to the freshest guard", async () => {
  const h = directKeyHarness({
    onPost(call, self) {
      // Keys pressed while request 1 is in flight wait their turn, then leave together.
      if (call === 1) self.type("t1", namedKey("a"), namedKey("b"), namedKey("tab"));
    },
  });
  h.type("t1", namedKey("up"), namedKey("up"), INTERRUPT, namedKey("enter"));
  await h.drain();

  assert.equal(h.maxInFlight, 1, "never two requests in flight");
  assert.deepEqual(h.posts, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["up", "up"], expected_guard: h.guardAfter(0) },
    },
    { address: "t1", action: { action: "interrupt", timeout_ms: 5_000 } },
    {
      address: "t1",
      action: {
        action: "send_keys",
        keys: ["enter", "a", "b", "tab"],
        expected_guard: h.guardAfter(2),
      },
    },
  ]);
  assert.ok(
    h.posts.every((p) => p.action.action !== "send_text"),
    "Direct Keyboard never sends text",
  );
  assert.deepEqual(h.log, [
    "post t1 send_keys",
    "refresh t1",
    "post t1 interrupt",
    "refresh t1",
    "post t1 send_keys",
    "refresh t1",
  ]);
  assert.equal(h.conflicts, 0);
  assert.deepEqual(h.stops, []);
  assert.deepEqual(h.queue.current.pending, []);
});

test("drainDirectKeyQueue drops what is queued behind a failed, refused or unverifiable batch", async () => {
  // The server refuses request 2: nothing typed after it is sent.
  const failed = directKeyHarness({ onPost: (call) => call !== 2 });
  failed.type("t1", namedKey("up"), INTERRUPT, namedKey("enter"), namedKey("y"));
  await failed.drain();
  assert.equal(failed.posts.length, 2);
  assert.deepEqual(failed.stops, [{ address: "t1", stop: { kind: "send_failed" }, dropped: 2 }]);
  assert.deepEqual(failed.queue.current.pending, []);

  // The screen moved under the operator: the server answers 409, the batch and
  // what was typed behind it are dropped, and the reload inside the same link
  // means the next burst binds to the screen as it is now.
  const moved = directKeyHarness({
    onPost(call, self) {
      if (call === 1) self.type("t1", namedKey("y"));
    },
  });
  moved.advance("t1");
  moved.type("t1", namedKey("down"), namedKey("enter"));
  await moved.drain();
  assert.equal(moved.conflicts, 1);
  assert.deepEqual(moved.stops, [{ address: "t1", stop: { kind: "send_failed" }, dropped: 1 }]);
  assert.deepEqual(moved.log, ["post t1 send_keys", "refresh t1"]);
  moved.type("t1", namedKey("enter"));
  await moved.drain();
  assert.equal(moved.conflicts, 1, "the retyped key carries the reloaded guard");
  assert.deepEqual(moved.posts[1], {
    address: "t1",
    action: { action: "send_keys", keys: ["enter"], expected_guard: moved.guardAfter(1) },
  });

  // PlainTextOnly takes no key, Enter included: zero requests, with a reason.
  const refused = directKeyHarness({ selected: "n252/t7", plainText: ["n252/t7"] });
  refused.type("n252/t7", namedKey("up"), namedKey("enter"), INTERRUPT);
  await refused.drain();
  assert.equal(refused.posts.length, 0);
  assert.equal(refused.stops.length, 1);
  assert.equal(refused.stops[0].stop.kind, "refused");
  assert.equal(refused.stops[0].dropped, 1);
  if (refused.stops[0].stop.kind === "refused") {
    assert.ok(refused.stops[0].stop.message.includes("PlainTextOnly"));
  }
  // The interrupt alone still goes through there.
  refused.type("n252/t7", INTERRUPT);
  await refused.drain();
  assert.deepEqual(refused.posts, [
    { address: "n252/t7", action: { action: "interrupt", timeout_ms: 5_000 } },
  ]);

  // No snapshot after an action means no guard for the next batch.
  const blind = directKeyHarness({
    onPost(call, self) {
      if (call === 1) self.type("t1", namedKey("down"));
    },
    onRefresh: () => false,
  });
  blind.type("t1", namedKey("up"));
  await blind.drain();
  assert.equal(blind.posts.length, 1);
  assert.deepEqual(blind.stops, [{ address: "t1", stop: { kind: "stale_guard" }, dropped: 1 }]);

  // The last batch of a burst loses nothing when its reload fails.
  const blindLast = directKeyHarness({ onRefresh: () => false });
  blindLast.type("t1", namedKey("up"));
  await blindLast.drain();
  assert.deepEqual(blindLast.stops, [
    { address: "t1", stop: { kind: "stale_guard" }, dropped: 0 },
  ]);
});

test("drainDirectKeyQueue stops delivering after a reset in flight and never crosses agents", async () => {
  // Toggle-off (or unmount) while request 1 is in flight: the rest is gone.
  const toggled = directKeyHarness({
    onPost(call, self) {
      if (call !== 1) return;
      self.type("t1", namedKey("down"), namedKey("x"));
      self.reset();
    },
  });
  toggled.type("t1", namedKey("up"));
  await toggled.drain();
  assert.equal(toggled.posts.length, 1);
  assert.deepEqual(toggled.stops, [], "a reset is not a failure");
  assert.deepEqual(toggled.queue.current.pending, []);

  // Agent switch while request 1 is in flight, before any reset ran: keys typed
  // for t1 are dropped, not delivered to t1 and not delivered to t2.
  const switched = directKeyHarness({
    onPost(call, self) {
      if (call !== 1) return;
      self.type("t1", namedKey("enter"), namedKey("y"));
      self.select("t2");
    },
  });
  switched.type("t1", namedKey("up"));
  await switched.drain();
  assert.deepEqual(
    switched.posts.map((p) => p.address),
    ["t1"],
  );
  assert.deepEqual(switched.stops, []);
  assert.deepEqual(switched.queue.current.pending, []);

  // Reset in flight, then new keys for the new agent: they drain as a new
  // burst, bound to the new agent's own screen.
  const retyped = directKeyHarness({
    onPost(call, self) {
      if (call !== 1) return;
      self.type("t1", namedKey("enter"));
      self.reset();
      self.select("t2");
      self.type("t2", namedKey("down"));
    },
  });
  retyped.advance("t2");
  retyped.type("t1", namedKey("up"));
  await retyped.drain();
  assert.deepEqual(retyped.posts, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["up"], expected_guard: retyped.guardAfter(0) },
    },
    {
      address: "t2",
      action: { action: "send_keys", keys: ["down"], expected_guard: retyped.guardAfter(1) },
    },
  ]);
  assert.equal(retyped.conflicts, 0);
  assert.deepEqual(retyped.stops, []);
});

test("a key that waited behind the shared chain is revalidated right before its POST: superseded means zero requests", async () => {
  // The reviewer's case: the chain is busy, Ctrl+C is queued for t1, the
  // operator resets and switches to t2, and only then does the chain free up.
  const h = directKeyHarness();
  const release = h.hold();
  h.type("t1", INTERRUPT);
  const drain = h.drain();
  await tick();
  assert.equal(h.posts.length, 0, "nothing is sent while the chain is held");
  h.reset();
  h.select("t2");
  release();
  await drain;
  assert.deepEqual(h.posts, [], "zero requests to t1 (or anywhere)");
  assert.deepEqual(h.stops, [], "being superseded is not a failure");
  assert.deepEqual(h.queue.current.pending, []);

  // The same, when only the selection moved and no reset has run yet.
  const unswept = directKeyHarness();
  const releaseUnswept = unswept.hold();
  unswept.type("t1", INTERRUPT, namedKey("enter"));
  const drainUnswept = unswept.drain();
  await tick();
  unswept.select("t2");
  releaseUnswept();
  await drainUnswept;
  assert.deepEqual(unswept.posts, []);
  assert.deepEqual(unswept.queue.current.pending, [], "the stale queue is swept, not kept");

  // Direct Keyboard turned off (or the view unmounted) while the key waited.
  const off = directKeyHarness();
  const releaseOff = off.hold();
  off.type("t1", namedKey("enter"));
  const drainOff = off.drain();
  await tick();
  off.capturing = false;
  releaseOff();
  await drainOff;
  assert.deepEqual(off.posts, []);
  assert.deepEqual(off.queue.current.pending, []);

  // Reset, switch and retype while waiting: only t2 hears anything, and only
  // what was typed for t2.
  const retyped = directKeyHarness();
  const releaseRetyped = retyped.hold();
  retyped.type("t1", INTERRUPT);
  const drainRetyped = retyped.drain();
  await tick();
  retyped.reset();
  retyped.select("t2");
  retyped.type("t2", namedKey("down"));
  releaseRetyped();
  await drainRetyped;
  assert.deepEqual(retyped.posts, [
    {
      address: "t2",
      action: { action: "send_keys", keys: ["down"], expected_guard: retyped.guardAfter(0) },
    },
  ]);
});

test("keys queued behind a composer action bind to the guard that action left, inside the shared chain", async () => {
  const gate = deferred();
  const h = directKeyHarness({
    async onPost(call) {
      if (call === 1) await gate.promise;
    },
  });
  const seenWhenTyped = h.guardOf("t1");

  // The composer action is in flight and holds the chain.
  const composer = h.composer("t1", {
    action: "send_text",
    text: "run the tests",
    policy: { kind: "only_if", expected_guard: seenWhenTyped },
  });
  await tick();
  assert.equal(h.posts.length, 1);

  // Up and Enter are typed against the screen from before that action.
  h.type("t1", namedKey("up"), namedKey("enter"));
  const drain = h.drain();
  await tick();
  await tick();
  assert.equal(h.posts.length, 1, "the keys wait their turn");

  // The composer action lands and moves the terminal's guard.
  gate.release();
  assert.equal(await composer, true);
  await drain;

  const afterComposer = h.guardAfter(1);
  assert.notEqual(afterComposer, seenWhenTyped);
  assert.deepEqual(h.log, [
    "post t1 send_text",
    "refresh t1",
    "post t1 send_keys",
    "refresh t1",
  ]);
  assert.deepEqual(h.posts[1], {
    address: "t1",
    action: { action: "send_keys", keys: ["up", "enter"], expected_guard: afterComposer },
  });
  assert.equal(h.conflicts, 0, "no 409: the keys carried the reloaded guard");
  assert.deepEqual(h.stops, []);

  // A composer action the server refuses for a moved screen reloads too, so
  // keys behind it are not doomed to the same 409.
  const stale = directKeyHarness();
  const staleGuard = stale.guardOf("t1");
  stale.advance("t1");
  const refused = stale.composer("t1", {
    action: "send_keys",
    keys: ["down"],
    expected_guard: staleGuard,
  });
  stale.type("t1", namedKey("enter"));
  const staleDrain = stale.drain();
  assert.equal(await refused, false);
  await staleDrain;
  assert.equal(stale.conflicts, 1, "only the composer action conflicted");
  assert.deepEqual(stale.posts[1], {
    address: "t1",
    action: { action: "send_keys", keys: ["enter"], expected_guard: stale.guardAfter(1) },
  });

  // A slow poll that began before the composer action must not put the old
  // guard back after the action's own reload.
  const polled = directKeyHarness();
  const landSlowPoll = polled.poll("t1");
  assert.equal(await polled.composer("t1", { action: "interrupt", timeout_ms: 5_000 }), true);
  landSlowPoll();
  polled.type("t1", namedKey("enter"));
  await polled.drain();
  assert.equal(polled.conflicts, 0);
  assert.equal(polled.latest?.snapshot.guard, polled.guardAfter(2));
});

test("a composer action is bound when its turn on the chain comes, and releases its draft when it is taken", async () => {
  // The reviewer's case: a Direct Keyboard key has moved the guard and its
  // reload is still out when the composer's chord is clicked.
  let reloads = 0;
  const h = directKeyHarness({
    onRefresh() {
      reloads += 1;
    },
  });
  const guardAtClick = h.guardOf("t1");
  const boundAt: string[] = [];
  const bindToLatest = (keys: string[]) => () => {
    const built = buildSendKeysAction({
      keys,
      useGuard: true,
      capabilities: h.capabilities("t1"),
    });
    assert.ok(built.ok);
    boundAt.push(h.log.join(" | "));
    return built.action;
  };
  h.type("t1", namedKey("up"));
  const drain = h.drain();
  const release = h.hold();
  const chord = h.dispatch("t1", bindToLatest(["down"]));
  await tick();
  await tick();
  assert.deepEqual(boundAt, [], "not bound at the click");
  release();
  assert.equal(await chord, true);
  await drain;
  assert.deepEqual(boundAt, ["post t1 send_keys | refresh t1"], "bound after the key and its reload");
  assert.deepEqual(h.posts.map((sent) => sent.action), [
    { action: "send_keys", keys: ["up"], expected_guard: guardAtClick },
    { action: "send_keys", keys: ["down"], expected_guard: h.guardAfter(1) },
  ]);
  assert.equal(h.conflicts, 0, "no 409");
  assert.equal(reloads, 2);

  // An action that is no longer wanted when its turn comes: nothing is sent,
  // nothing is reloaded, and the next link is not held up.
  const dropped = directKeyHarness();
  const releaseDropped = dropped.hold();
  const unwanted = dropped.dispatch("t1", () => null);
  const next = dropped.composer("t1", { action: "interrupt", timeout_ms: 5_000 });
  releaseDropped();
  assert.equal(await unwanted, false);
  assert.equal(await next, true);
  assert.deepEqual(dropped.log, ["post t1 interrupt", "refresh t1"]);

  // `taken` runs once the terminal has taken the action, before its reload,
  // and never for an action the terminal refused or that was not sent.
  const order = directKeyHarness();
  const events: string[] = [];
  const taken = (name: string) => () => events.push(`${name} taken after: ${order.log.join(" | ")}`);
  assert.equal(
    await order.dispatch("t1", () => ({ action: "wait_settled", timeout_ms: 5_000 }), taken("first")),
    true,
  );
  assert.deepEqual(events, ["first taken after: post t1 wait_settled"]);
  assert.deepEqual(order.log, ["post t1 wait_settled", "refresh t1"]);
  const stale = { action: "send_keys", keys: ["down"], expected_guard: order.guardAfter(7) } as const;
  assert.equal(await order.dispatch("t1", () => stale, taken("refused")), false);
  assert.equal(await order.dispatch("t1", () => null, taken("unsent")), false);
  assert.equal(events.length, 1);
});

test("isStaleSnapshotFetch orders snapshot answers by when their fetch started", () => {
  const held: LatestSnapshot = { address: "t1", snapshot: styledSnapshotFixture("t1"), seq: 5 };
  assert.equal(isStaleSnapshotFetch(null, "t1", 1), false);
  assert.equal(isStaleSnapshotFetch(held, "t1", 4), true, "started earlier, landed later");
  assert.equal(isStaleSnapshotFetch(held, "t1", 6), false);
  assert.equal(isStaleSnapshotFetch(held, "t2", 1), false, "another terminal replaces it");

  // Capabilities come from the held snapshot of the asked terminal only.
  assert.equal(capabilitiesOfLatestSnapshot({ kind: "operator" }, false, held, "t1", 0).canMutate, true);
  assert.equal(capabilitiesOfLatestSnapshot({ kind: "operator" }, false, held, "t2", 0).canMutate, false);
  assert.equal(capabilitiesOfLatestSnapshot({ kind: "operator" }, false, null, "t1", 0).canMutate, false);
  assert.equal(capabilitiesOfLatestSnapshot({ kind: "operator" }, true, held, "t1", 0).canMutate, false);

  // A snapshot predates an action answered once its fetch had started.
  assert.equal(snapshotPredatesAction(held, 0), false, "no action yet");
  assert.equal(snapshotPredatesAction(held, 4), false, "fetched after the answer");
  assert.equal(snapshotPredatesAction(held, 5), true, "its own fetch was out when the answer came");
  assert.equal(snapshotPredatesAction(held, 6), true);
  for (const [answeredSeq, guarded] of [
    [4, { allowed: true, guard: held.snapshot.guard }],
    [5, { allowed: false, reason: "stale_after_action" }],
  ] as const) {
    const capabilities = capabilitiesOfLatestSnapshot({ kind: "operator" }, false, held, "t1", answeredSeq);
    assert.equal(capabilities.canMutate, true, "the terminal is still there to act on");
    assert.equal(capabilities.selectionObservable, true);
    assert.deepEqual({ ...capabilities.guarded, message: undefined }, { ...guarded, message: undefined });
  }
  // A reason that already withholds the guard is kept: it says more.
  for (const [role, refused, snapshot, reason] of [
    [{ kind: "viewer", expiresAtMs: 9_999_999_999_999 }, false, held.snapshot, "viewer_readonly"],
    [{ kind: "operator" }, true, held.snapshot, "viewer_readonly"],
    [{ kind: "operator" }, false, plainTextSnapshotFixture("t1"), "plain_text_only"],
  ] as const) {
    const { guarded } = capabilitiesOfLatestSnapshot(role, refused, { ...held, snapshot }, "t1", 9);
    assert.ok(!guarded.allowed);
    assert.equal(guarded.reason, reason);
  }
});

test("an idempotency key serves the request it was sent as and no other, and none once the server took it", () => {
  const request = { address: "t1", mode: "auto", text: "first prompt" } as const;
  assert.equal(queueKeyServes(undefined, request), true, "a key never sent");
  // Sent as this request, with no answer that says it was taken: the retry.
  assert.equal(queueKeyServes({ kind: "sent", request: { ...request } }, request), true);
  // Sent as any other request: the server would answer 409 for it.
  for (const other of [
    { ...request, text: "second prompt" },
    { ...request, text: "" },
    { ...request, mode: "steer" as const },
    { ...request, address: "t2" },
  ]) {
    assert.equal(queueKeyServes({ kind: "sent", request: other }, request), false, JSON.stringify(other));
    assert.equal(queueKeyServes({ kind: "sent", request }, other), false, JSON.stringify(other));
  }
  // Taken: spent, for the same request too. Sent again it would be a replay
  // that delivers nothing, where the operator dispatches anew.
  assert.equal(queueKeyServes({ kind: "taken" }, request), false);
});

test("a key the operator typed leaves as typed whatever was sent under it; the view's own key leaves only with the request it serves", () => {
  const request = { address: "t1", mode: "auto", text: "first prompt" } as const;
  const other = { ...request, text: "second prompt" };
  const histories: Array<[string, QueueKeyUse | undefined]> = [
    ["never sent", undefined],
    ["sent as this request", { kind: "sent", request }],
    ["sent as another request", { kind: "sent", request: other }],
    ["taken", { kind: "taken" }],
  ];
  for (const [history, use] of histories) {
    const uses = new Map<string, QueueKeyUse>(use ? [["k-1", use]] : []);

    const typed: HeldQueueKey = { origin: "manual", key: "k-1" };
    assert.equal(queueKeyLeaving(typed, uses, request), typed, `typed, ${history}`);
    // The blanks around a typed key are no part of it.
    assert.deepEqual(
      queueKeyLeaving({ origin: "manual", key: "  k-1\t" }, uses, request),
      { origin: "manual", key: "k-1" },
      `typed with blanks, ${history}`,
    );

    const own: HeldQueueKey = { origin: "auto", key: "k-1" };
    const leaving = queueKeyLeaving(own, uses, request);
    if (queueKeyServes(use, request)) {
      assert.equal(leaving, own, `the view's own, ${history}`);
    } else {
      assert.equal(leaving.origin, "auto", history);
      assert.notEqual(leaving.key, "k-1", `the view's own, ${history}`);
      assert.equal(validateQueueKey(leaving.key).ok, true);
    }
  }
  // Only blanks typed: no key at all, and the request is refused for it.
  const blank = queueKeyLeaving({ origin: "manual", key: "   " }, new Map(), request);
  assert.deepEqual(blank, { origin: "manual", key: "" });
  assert.equal(validateQueueKey(blank.key).ok, false);

  const fresh = freshQueueKey();
  assert.equal(fresh.origin, "auto");
  assert.notEqual(fresh.key, freshQueueKey().key);
});

test("a queue answer outdates the guard exactly when its request may have reached the terminal", () => {
  const item = parseAgentQueueItem({
    id: 7,
    terminal_address: "t1",
    agent_id: "claude",
    session_id: "sess-1",
    managed_session_id: null,
    idempotency_key: "k7",
    mode: "auto",
    text: "go",
    position: 1,
    status: "queued",
    principal: "operator",
    revision: 1,
    error: null,
    created_at_ms: 1,
    updated_at_ms: 1,
    claimed_at_ms: null,
    lease_ms: 30_000,
    delivered_at_ms: null,
  });
  const sent: TuiActionOutcome = parseTuiActionOutcome({ outcome_kind: "text_sent", status: "working", turn: 3 });
  const waiting = { item, replayed: false, dispatched: false, delivery: null, interrupt: null };
  // It merely waits in the queue: the screen is as it was.
  assert.equal(queueAnswerTouchedTerminal({ ok: true, data: waiting }), false);
  assert.equal(queueAnswerTouchedTerminal({ ok: true, data: { ...waiting, replayed: true } }), false);
  assert.equal(
    queueAnswerTouchedTerminal({ ok: true, data: { drained: false, reason: "busy", item, delivery: null } }),
    false,
  );
  // Delivered, or interrupted on the way to a delivery that did not happen.
  assert.equal(queueAnswerTouchedTerminal({ ok: true, data: { ...waiting, dispatched: true } }), true);
  assert.equal(queueAnswerTouchedTerminal({ ok: true, data: { ...waiting, delivery: sent } }), true);
  assert.equal(queueAnswerTouchedTerminal({ ok: true, data: { ...waiting, interrupt: sent } }), true);
  assert.equal(
    queueAnswerTouchedTerminal({ ok: true, data: { drained: true, reason: null, item, delivery: null } }),
    true,
  );
  assert.equal(
    queueAnswerTouchedTerminal({ ok: true, data: { drained: false, reason: "failed", item, delivery: sent } }),
    true,
  );
  // A failure says nothing either way: a mismatch means the screen moved, a
  // steer may have interrupted first. The guard is withheld until a reload.
  for (const error of [
    { kind: "guard_mismatch", message: "guard_mismatch", expectedGuard: null, actualGuard: null },
    { kind: "state_conflict", message: "busy" },
    { kind: "unavailable", message: "503" },
    { kind: "network", message: "Failed to fetch" },
  ] as const) {
    assert.equal(queueAnswerTouchedTerminal({ ok: false, error }), true, error.kind);
  }
});

test("withStaleGuard withholds a guard that is there and keeps every other reason", () => {
  const styled = capsFor(styledSnapshotFixture("t1", "0xaaaa111122223333"));
  const stale = withStaleGuard(styled);
  assert.deepEqual(
    { ...stale, guarded: { ...stale.guarded, message: undefined } },
    { ...styled, guarded: { allowed: false, reason: "stale_after_action", message: undefined } },
    "only the guard changes: the terminal can still be acted on",
  );
  for (const withheld of [
    capsFor(plainTextSnapshotFixture("n252/t7")),
    capsFor(styledSnapshotFixture("t1"), { kind: "viewer", expiresAtMs: 9_999_999_999_999 }),
  ]) {
    assert.equal(withStaleGuard(withheld), withheld);
  }
});

test("a reload that fails after an answered action leaves no guard to bind: guarded actions fail closed until a later fetch lands", async () => {
  // The first reload fails; a poll that started before the action is still out.
  const h = directKeyHarness({ onRefresh: (call) => call !== 1 });
  const guardBefore = h.guardOf("t1");
  const startedBefore = h.poll("t1");
  h.type("t1", namedKey("a"));
  await h.drain();
  assert.deepEqual(h.log, ["post t1 send_keys", "refresh t1"]);
  assert.equal(h.guardOf("t1"), h.guardAfter(1), "the key moved the guard");
  assert.equal(h.latest?.snapshot.guard, guardBefore, "and the console still holds the one from before");

  const refusesGuard = (when: string) => {
    const capabilities = h.capabilities("t1");
    assert.equal(capabilities.canMutate, true, when);
    assert.ok(!capabilities.guarded.allowed, when);
    assert.equal(capabilities.guarded.reason, "stale_after_action", when);
    for (const built of [
      buildSendKeysAction({ keys: ["down"], useGuard: true, capabilities }),
      buildSendTextAction({ text: "go", mode: "only_if_guard", capabilities }),
      directKeyToAction({ kind: "send_keys", keys: ["b"] }, capabilities),
    ]) {
      assert.ok(!built.ok, when);
      assert.match(built.message, /屏幕快照尚未刷新成功/, when);
      assert.equal(built.staleGuard, true, "the refusal a fresh snapshot lifts");
    }
    // A queue request that delivers under the guard is refused the same way,
    // and is never sent unguarded in its place.
    const queued = buildQueueGuardFields("expected_guard", capabilities);
    assert.deepEqual({ ok: queued.ok, staleGuard: !queued.ok && queued.staleGuard }, { ok: false, staleGuard: true }, when);
    const dispatched = buildQueueDispatchRequest({
      mode: "auto",
      text: "go",
      key: "k1",
      guardOption: "expected_guard",
      capabilities,
    });
    assert.deepEqual({ ok: dispatched.ok, staleGuard: !dispatched.ok && dispatched.staleGuard }, { ok: false, staleGuard: true }, when);
    assert.deepEqual(buildQueueGuardFields("none", capabilities), { ok: true, fields: {} });
    assert.deepEqual(buildQueueGuardFields("force", capabilities), { ok: true, fields: { force: true } });
    assert.equal(directKeyboardSupport(capabilities), "stale_guard", when);
    // What reads no screen goes out as before.
    assert.deepEqual(buildSendKeysAction({ keys: ["down"], useGuard: false, capabilities }), {
      ok: true,
      action: { action: "send_keys", keys: ["down"] },
    });
    assert.ok(buildSendTextAction({ text: "go", mode: "when_unblocked", capabilities }).ok, when);
    assert.ok(directKeyToAction({ kind: "interrupt" }, capabilities).ok, when);
  };
  refusesGuard("after the failed reload");

  // The composer's guarded chord, waiting behind that reload: nothing is sent.
  const chord = await h.dispatch("t1", () => {
    const built = buildSendKeysAction({ keys: ["down"], useGuard: true, capabilities: h.capabilities("t1") });
    return built.ok ? built.action : null;
  });
  assert.equal(chord, false);
  // Keys typed after it stop at once and are not sent either: the batch that
  // found the guard withheld counts among the dropped, with what waited
  // behind it.
  h.type("t1", namedKey("b"), namedKey("enter"), INTERRUPT);
  await h.drain();
  assert.equal(h.posts.length, 1, "no stale-guard POST");
  assert.equal(h.conflicts, 0, "so no 409");
  assert.deepEqual(h.stops.at(-1), { address: "t1", stop: { kind: "stale_guard" }, dropped: 3 });
  assert.deepEqual(h.queue.current.pending, [], "nothing is left to go out later");

  // The poll that started before the answer lands late: the screen it read may
  // be the one from before the action, so it restores nothing.
  startedBefore();
  refusesGuard("after a poll that started before the action's answer");

  // A fetch that started after the answer brings the guard the action left.
  h.poll("t1")();
  const fresh = h.capabilities("t1");
  assert.deepEqual(fresh.guarded, { allowed: true, guard: h.guardAfter(1) });
  h.type("t1", namedKey("b"));
  await h.drain();
  assert.deepEqual(h.posts.at(-1), {
    address: "t1",
    action: { action: "send_keys", keys: ["b"], expected_guard: h.guardAfter(1) },
  });
  assert.equal(h.conflicts, 0);
});

test("a rejected POST fails fast: the queue is cleared, the stop is reported, nothing escapes", async () => {
  for (const cause of [
    new DOMException("The operation was aborted.", "AbortError"),
    new TypeError("Failed to fetch"),
  ]) {
    const h = directKeyHarness({
      onPost(call, self) {
        if (call !== 1) return;
        self.type("t1", namedKey("down"), namedKey("enter"));
        throw cause;
      },
    });
    h.type("t1", namedKey("up"));
    // The drain resolves; a rejection here would be the unhandled one.
    await h.drain();
    assert.equal(h.posts.length, 1, "what was typed behind the lost request is not sent");
    assert.deepEqual(h.stops, [
      { address: "t1", stop: { kind: "send_rejected", message: cause.message }, dropped: 2 },
    ]);
    assert.deepEqual(h.queue.current.pending, []);
    assert.deepEqual(h.refreshes, [], "no reload after a request that got no answer");

    // The chain is not poisoned: the next burst goes through.
    h.type("t1", namedKey("enter"));
    await h.drain();
    assert.equal(h.posts.length, 2);
    assert.equal(h.stops.length, 1);
  }

  // A rejection for a generation that was reset meanwhile is nobody's failure.
  const superseded = directKeyHarness({
    onPost(call, self) {
      if (call !== 1) return;
      self.reset();
      self.select("t2");
      self.type("t2", namedKey("down"));
      throw new DOMException("The operation was aborted.", "AbortError");
    },
  });
  superseded.type("t1", namedKey("up"));
  await superseded.drain();
  assert.deepEqual(superseded.stops, []);
  assert.deepEqual(
    superseded.posts.map((p) => p.address),
    ["t1", "t2"],
    "the new burst for t2 is untouched by t1's lost request",
  );

  // A reload that throws is a failed reload, not a crash.
  let throwRefresh = true;
  const reloadThrows = directKeyHarness({
    onPost(call, self) {
      if (call === 1) self.type("t1", namedKey("down"));
    },
    onRefresh() {
      if (throwRefresh) throw new TypeError("Failed to fetch");
    },
  });
  reloadThrows.type("t1", namedKey("up"));
  await reloadThrows.drain();
  assert.deepEqual(reloadThrows.stops, [
    { address: "t1", stop: { kind: "stale_guard" }, dropped: 1 },
  ]);
  throwRefresh = false;

  // A composer action whose request rejects tells its caller, and the chain
  // carries on with whatever is behind it.
  const composer = directKeyHarness({
    onPost(call) {
      if (call === 1) throw new TypeError("Failed to fetch");
    },
  });
  const lost = composer.composer("t1", { action: "interrupt", timeout_ms: 5_000 });
  composer.type("t1", namedKey("enter"));
  const drain = composer.drain();
  await assert.rejects(lost, /Failed to fetch/);
  await drain;
  assert.deepEqual(composer.posts[1], {
    address: "t1",
    action: { action: "send_keys", keys: ["enter"], expected_guard: composer.guardAfter(0) },
  });
});

test("createActionChain runs tasks strictly one after another, through rejections", async () => {
  const chain = createActionChain();
  const order: string[] = [];
  const gate = deferred();
  const first = chain(async () => {
    order.push("first starts");
    await gate.promise;
    order.push("first ends");
    return 1;
  });
  const second = chain(async () => {
    order.push("second starts");
    throw new Error("second fails");
  });
  const third = chain(async () => {
    order.push("third starts");
    return 3;
  });
  await tick();
  assert.deepEqual(order, ["first starts"]);
  gate.release();
  assert.equal(await first, 1);
  await assert.rejects(second, /second fails/);
  assert.equal(await third, 3);
  assert.deepEqual(order, ["first starts", "first ends", "second starts", "third starts"]);
});

test("describeDirectKeyNotice words every notice in zh and en", () => {
  const notices: DirectKeyNotice[] = [
    { kind: "unsupported_key", key: "!" },
    { kind: "queue_full" },
    { kind: "stopped", stop: { kind: "refused", message: "PlainTextOnly 不能发送按键" }, dropped: 0 },
    { kind: "stopped", stop: { kind: "send_failed" }, dropped: 3 },
    { kind: "stopped", stop: { kind: "send_rejected", message: "Failed to fetch" }, dropped: 1 },
    { kind: "stopped", stop: { kind: "stale_guard" }, dropped: 2 },
  ];
  for (const notice of notices) {
    const zh = describeDirectKeyNotice(notice, "zh");
    const en = describeDirectKeyNotice(notice, "en");
    assert.ok(zh.length > 0 && en.length > 0, notice.kind);
    if (notice.kind === "stopped" && notice.dropped > 0) {
      assert.ok(zh.includes(`${notice.dropped}`) && en.includes(`${notice.dropped}`));
      assert.ok(en.includes(notice.stop.kind === "stale_guard" ? "not sent" : "dropped"));
    }
  }
  // A stale guard says what was lost, why, and both ways back.
  assert.equal(
    describeDirectKeyNotice(notices[5], "en"),
    "The screen snapshot after the last action has not been refreshed, so the guard held is from before that action: " +
      "2 key(s) were not sent. Wait for the next snapshot refresh or click Refresh, then type them again.",
  );
  assert.match(
    describeDirectKeyNotice(notices[5], "zh"),
    /屏幕快照尚未刷新成功.*Guard 属于动作之前的屏幕：2 个按键未发送。请等待下一次快照刷新，或点击「刷新」后重新输入。$/,
  );
  assert.ok(describeDirectKeyNotice(notices[0], "en").includes('"!"'));
  assert.ok(describeDirectKeyNotice(notices[1], "en").includes("64"));
  assert.ok(describeDirectKeyNotice(notices[2], "en").startsWith("PlainTextOnly 不能发送按键"));
  assert.ok(!describeDirectKeyNotice(notices[2], "en").includes("dropped"));
  assert.ok(describeDirectKeyNotice(notices[4], "en").includes("Failed to fetch"));
});

test("Direct Keyboard is opt-in and its viewport is never a keyboard trap", () => {
  const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
  const view = read("../src/components/agents/AgentsConsoleView.tsx");
  const panel = read("../src/components/agents/AgentScreenPanel.tsx");

  // Off until the operator turns it on: nothing is captured on page load.
  assert.match(view, /\[directKeyboard, setDirectKeyboard\] = useState\(false\)/);

  // The handler asks the pure mapper first and returns before preventDefault
  // for every key the mapper leaves alone (Shift+Tab among them), so the
  // browser still moves focus; Escape turns Direct Keyboard off.
  const handler = view.slice(
    view.indexOf("const handleViewportKeyDown ="),
    view.indexOf("const handleSendText ="),
  );
  const asked = handler.indexOf("directKeyFromEvent(");
  const leftAlone = handler.indexOf("if (!decision) return;");
  const prevented = handler.indexOf("ev.preventDefault()");
  assert.ok(asked >= 0 && leftAlone > asked && prevented > leftAlone, "mapper, then bail, then capture");
  assert.equal(handler.split("preventDefault").length - 1, 1, "one capture point, after the bail");
  assert.ok(handler.includes("Boolean(window.getSelection()?.toString())"), "selection decides Ctrl+C");
  assert.match(handler, /decision\.kind === "exit"\) \{\s*switchDirectKeyboard\(false\);/);
  assert.ok(!handler.includes("actionSubmitting"), "a request in flight does not drop the key");
  assert.ok(handler.includes("enqueueDirectKey("), "keys are queued");

  // Agent switch, toggle-off and unmount all clear what is queued; toggle-off
  // also clears it at once, without waiting for the effect.
  assert.match(
    view,
    /directKeysRef\.current = resetDirectKeyQueue\(directKeysRef\.current\);\s*\},\s*\[selectedAddress, directKeyboard\],/,
  );
  const toggle = view.slice(
    view.indexOf("const switchDirectKeyboard ="),
    view.indexOf("const drainDirectKeys ="),
  );
  assert.match(
    toggle,
    /if \(!on\) \{\s*directKeysRef\.current = resetDirectKeyQueue\(directKeysRef\.current\);/,
  );

  // The viewport names its way out, to sighted and screen-reader users alike.
  assert.ok(panel.includes("Direct Keyboard active. Press Escape or Shift+Tab to leave."));
  assert.ok(panel.includes("id={directKeyboardHintId}"));
  assert.match(panel, /aria-describedby=\{\s*directKeyboard && !isReadOnly \? directKeyboardHintId : undefined\s*\}/);
  assert.ok(panel.includes("directToggleRef.current?.focus()"), "Escape hands focus to the toggle");
});

test("Direct Keyboard never builds send_text, shares the composer's chain, and keeps its notices to itself", () => {
  const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
  const runtime = read("../src/agentRuntime.ts");
  const view = read("../src/components/agents/AgentsConsoleView.tsx");
  const panel = read("../src/components/agents/AgentScreenPanel.tsx");

  // No path from a keystroke to SendText: neither the pure mapper and drain
  // nor the view's Direct Keyboard code can build one.
  const directKeyRuntime = runtime.slice(
    runtime.indexOf("// Direct Keyboard: keydown"),
    runtime.indexOf("// Styled-VT ANSI SGR Tokenizer"),
  );
  assert.ok(directKeyRuntime.length > 2_000);
  for (const forbidden of ["buildSendTextAction", 'action: "send_text"', 'kind: "send_text"', '"\\n"']) {
    assert.ok(!directKeyRuntime.includes(forbidden), `runtime: ${forbidden}`);
  }
  const directKeyView = view.slice(
    view.indexOf("// Direct Keyboard type-ahead."),
    view.indexOf("const handleSendText ="),
  );
  assert.ok(directKeyView.includes("const handleViewportKeyDown ="));
  for (const forbidden of ["buildSendTextAction", "send_text", "setActionState"]) {
    assert.ok(!directKeyView.includes(forbidden), `view: ${forbidden}`);
  }

  // One chain for the view; composer actions and key batches are links of it,
  // each with its reload inside the link.
  assert.equal(view.split("createActionChain").length - 1, 2, "imported once, created once");
  assert.match(view, /const \[serialized\] = useState\(createActionChain\);/);
  assert.match(
    view,
    /\(\) => \(\{ serialized, post: postAction, refresh: refreshAfterAction \}\)/,
  );
  assert.match(view, /dispatchSerializedAction\(\s*actionPorts,\s*targetAddress,\s*\(\) => \{/);
  assert.match(view, /drainDirectKeyQueue\(\{\s*\.\.\.actionPorts,/);
  assert.ok(!view.includes("actionTailRef"), "no second, private chain");

  // A batch is wanted only while the view is committed, Direct Keyboard is
  // on, the terminal screen is in the document and its terminal is still the
  // selected one.
  assert.match(
    view,
    /captureTarget: \(\) =>\s*mountedRef\.current &&\s*directKeyboardRef\.current &&\s*viewportRef\.current\?\.isConnected\s*\? selectedRef\.current\s*: null,/,
  );
  // Each of those is taken back in the commit that ends it, never in a passive
  // cleanup after it: the mounted flag and the queue in layout cleanups, the
  // screen element by its ref (test/agentsConsoleRendered.test.ts runs it).
  assert.match(
    view,
    /useLayoutEffect\(\(\) => \{\s*mountedRef\.current = true;\s*return \(\) => \{\s*mountedRef\.current = false;\s*\};\s*\}, \[\]\);/,
  );
  assert.match(
    view,
    /useLayoutEffect\(\s*\(\) => \(\) => \{\s*directKeysRef\.current = resetDirectKeyQueue\(directKeysRef\.current\);\s*\},\s*\[selectedAddress, directKeyboard\],\s*\);/,
  );
  assert.match(
    view,
    /const attachViewport = useCallback\(\(node: HTMLDivElement \| null\) => \{\s*viewportRef\.current = node;\s*if \(node === null\) \{\s*directKeysRef\.current = resetDirectKeyQueue\(directKeysRef\.current\);/,
  );
  assert.match(view, /viewportRef=\{attachViewport\}/);
  // R2 P1-1/P1-2: the callback ref now owns the guarded SNAPSHOT group,
  // which is the active screen in Direct Keyboard mode (the xterm layer is
  // unmounted then). The group carries the R2 observability hook and gets
  // tabIndex 0 exactly in direct-kbd mode.
  assert.match(
    panel,
    /ref=\{attachViewport\}\s+data-screen-snapshot=""\s+role="group"/,
  );
  assert.match(panel, /tabIndex=\{directKeyboard && !isReadOnly \? 0 : -1\}/);
  assert.match(panel, /data-direct-kbd-snapshot-hint=""[\s\S]*?直接键盘使用校验快照[\s\S]*?Direct kbd uses guarded snapshot/);
  // The R2 hint is the exact bilingual contract the E2E J-UI-09 asserts.
  assert.ok(panel.includes("直接键盘使用校验快照"));
  assert.ok(panel.includes("Direct kbd uses guarded snapshot"));
  // A selection ends in the commit that changes it: a layout cleanup counts it.
  assert.match(
    view,
    /useLayoutEffect\(\s*\(\) => \(\) => \{\s*selectionEpochRef\.current \+= 1;\s*latestSnapshotRef\.current = null;\s*\},\s*\[selectedAddress\],\s*\);/,
  );
  assert.match(view, /selectionEpochRef\.current !== clickedInEpoch \|\|/);
  // It binds to the newest snapshot, written the moment a reload lands.
  assert.match(view, /latestSnapshotRef\.current = \{ address, snapshot: res\.data, seq \};/);
  assert.match(view, /capabilitiesOfLatestSnapshot\(\s*liveContextRef\.current\.role,/);

  // A request with no answer leaves `submitting` and is rethrown to the caller.
  const post = view.slice(view.indexOf("const postAction ="), view.indexOf("const refreshAfterAction ="));
  assert.match(post, /\} catch \(cause\) \{[\s\S]*throw cause;\s*\}/);
  // An answered action marks the held snapshot as older than itself, in
  // whichever selection its answer arrives. The answer is shown only in the
  // selection the action was sent in: the epoch read before the request, not
  // the address, which is the same again after t1 -> t2 -> t1.
  assert.match(post, /const epoch = selectionEpochRef\.current;[\s\S]*await postGlobalAgentAction\(targetAddress, action\);/);
  assert.match(post, /markAnswered\(targetAddress\);\s*if \(selectionEpochRef\.current !== epoch\) \{\s*settleUnshown\(\{ kind: "idle" \}\);\s*return res\.ok;/);
  assert.match(
    view,
    /const markAnswered = useCallback\(\(address: string\) => \{\s*answeredSeqRef\.current\.set\(address, snapshotFetchSeqRef\.current\);/,
  );
  // So does every queue request that can deliver at once, and each binds its
  // guard the way an action does: when it leaves, not at the last render.
  // A dispatch the server took has spent its idempotency key, and that too is
  // true in whichever selection the answer arrives: it is said first.
  for (const [handler, request, first] of [
    ["handleQueueDispatch", "postGlobalAgentQueueDispatch(targetAddress, built.request)", "if (res.ok) retireQueueKey(leaving);"],
    ["handleQueueDrain", "postGlobalAgentQueueDrain(targetAddress, req)", ""],
    ["handleQueuePromote", "postGlobalAgentQueuePromote(targetAddress, id, req)", ""],
  ]) {
    const body = view.slice(view.indexOf(`const ${handler} =`));
    const sent = body.indexOf(`await ${request};`);
    assert.ok(sent > 0, handler);
    const answered = body.slice(sent + `await ${request};`.length).trimStart();
    assert.ok(answered.startsWith(first), handler);
    assert.match(
      answered.slice(first.length),
      /^\s*if \(!deliveryAnswerIsShown\(targetAddress, epoch, res\)\) return;/,
      handler,
    );
    assert.match(body.slice(0, sent), /const epoch = selectionEpochRef\.current;\s*const res = $/, handler);
    assert.match(body.slice(0, sent), /capabilitiesNow\((?:selectedAddress|targetAddress)\)/, handler);
    assert.ok(!/[^a-zA-Z]capabilities\.guarded/.test(body.slice(0, sent)), `${handler} reads no rendered guard`);
  }

  // The mark comes first, whatever the selection; only then the question
  // whether the selection that sent the request is still the one on show.
  assert.match(
    view,
    /const touched = queueAnswerTouchedTerminal\(res\);\s*if \(touched\) markAnswered\(targetAddress\);\s*if \(selectionEpochRef\.current === epoch\) return true;/,
  );

  // No answer for a selected terminal is shown by its address alone. A screen,
  // a queue or an event list lands in the selection that fetched it; every
  // other request reads the epoch right before it is sent, and asks for it
  // right after its answer.
  for (const loader of ["refreshSnapshotOnce", "refreshEventsOnce", "refreshQueueOnce"]) {
    const body = view.slice(view.indexOf(`const ${loader} = useCallback(`));
    assert.match(
      body.slice(0, body.indexOf("if (res.ok)")),
      /const epoch = selectionEpochRef\.current;\s*const res = await fetchGlobalAgent[A-Za-z]+\([\s\S]*?\);\s*(?:\/\/[^\n]*\s*)*if \(\s*signal\.aborted \|\|\s*selectionEpochRef\.current !== epoch \|\|\s*selectedRef\.current !== address/,
      loader,
    );
  }
  const handlersEnd = view.indexOf("const statusPill = useMemo(");
  assert.ok(handlersEnd > 0, "the handlers end where the render values begin");
  const handlers = view.slice(view.indexOf("const handleQueueDispatch ="), handlersEnd);
  const answered = [...handlers.matchAll(/const epoch = selectionEpochRef\.current;\s*const res = await [^;]+;\s*(?:if \(res\.ok\) retireQueueKey\(leaving\);\s*)?if \((?:selectionEpochRef\.current !== epoch|!deliveryAnswerIsShown\(targetAddress, epoch, res\))\) return;/g)];
  // Wave 3 retired the raw item inspector and the manual ledger sync; the
  // seven queue requests left are each checked here.
  assert.equal(answered.length, 7, "dispatch, drain, edit, cancel, reorder, promote, requeue");
  assert.equal(handlers.split("await ").length - 1, 7, "and those are all the requests the handlers make");
  assert.ok(!/selectedRef\.current !== targetAddress\) return;/.test(view), "none asks for the address alone");

  // Notices have their own state, shown as a polite live region.
  assert.match(view, /\[directKeyNotice, setDirectKeyNotice\] = useState</);
  assert.ok(directKeyView.includes('notice: { kind: "queue_full" }'));
  assert.ok(directKeyView.includes('notice: { kind: "unsupported_key", key: decision.key }'));
  assert.ok(directKeyView.includes('notice: { kind: "stopped", stop, dropped }'));
  assert.match(panel, /directKeyNotice !== null && \(\s*<span\s*role="status"\s*aria-live="polite"/);
  assert.ok(panel.includes('directKeyboardSupport === "interrupt_only"'));
  assert.ok(panel.includes('directKeyboardSupport === "stale_guard"'));
  assert.ok(panel.includes("only Ctrl+C (interrupt) works"));
});

// ===========================================================================
// Independent Seed QA — PR #454 Round 3 acceptance suite (qa454-r3-seed).
// These probes are independently constructed boundary/ambiguity cases for the
// R3 contract; they only exercise the exported pure resolvers.
// ===========================================================================

/** QA454 local snapshot builder (independent construction over the shared
 * styled fixture; same shape the rendered harness uses). */
function qa454Snap(choices: TuiChoice[], plainLines: string[]): TuiSnapshot {
  const base = styledSnapshotFixture("qa454", "0x000000000000454a");
  return {
    ...base,
    plain_lines: plainLines,
    choices,
    agent_status: "blocked",
    blocker_visible: true,
  };
}

test("QA454-R3-seed-pure-1: a non-1-based authoritative footer [2-3] admits only 2/3 and refuses 1; a stray transcript 3 under [1-2] never falls through", () => {
  const footer23 =
    "Select with numbers [2-3]. Then Enter to submit or Escape to cancel:";
  assert.deepEqual(parseChoiceFooterRange(footer23), { lo: 2, hi: 3 });
  assert.deepEqual(choiceFooterRange(["Which action?", footer23]), { lo: 2, hi: 3 });

  // Three rendered rows carry hotkeys 1..=3, but the authoritative footer only
  // grants digits 2 and 3. The out-of-range row must resolve to null (the DOM
  // then disables the button) instead of being arrow-walked.
  const bounded: TuiChoice[] = [
    { index: 1, label: "First", selected: true, line_index: 1 },
    { index: 2, label: "Second", selected: false, line_index: 2 },
    { index: 3, label: "Third", selected: false, line_index: 3 },
  ];
  const boundedSnap = qa454Snap(bounded, [
    "Which action?",
    "❯ 1. First",
    "  2. Second",
    "  3. Third",
    "",
    footer23,
  ]);
  assert.equal(
    choiceClickChords(boundedSnap, bounded[0]),
    null,
    "digit 1 is below the non-1-based footer lo=2 -> disabled/refused",
  );
  assert.deepEqual(choiceClickChords(boundedSnap, bounded[1]), ["2", "enter"]);
  assert.deepEqual(choiceClickChords(boundedSnap, bounded[2]), ["3", "enter"]);

  // The exact matrix shape: a stray transcript `3.` above a live [1-2] footer.
  const stray: TuiChoice[] = [
    { index: 3, label: "Run diagnostics", selected: false, line_index: 0 },
    { index: 1, label: "Option 1", selected: true, line_index: 2 },
    { index: 2, label: "Option 2", selected: false, line_index: 3 },
  ];
  const straySnap = qa454Snap(stray, [
    "3. Run diagnostics",
    "Which action do you want?",
    "❯ 1. Option 1",
    "  2. Option 2",
    "",
    "Select with numbers [1-2]. Then Enter to submit or Escape to cancel:",
  ]);
  assert.equal(choiceClickChords(straySnap, stray[0]), null, "stray 3 outside [1-2] -> null");
  assert.deepEqual(choiceClickChords(straySnap, stray[1]), ["1", "enter"]);
  assert.deepEqual(choiceClickChords(straySnap, stray[2]), ["2", "enter"]);

  // Sharp no-fallthrough control: the SAME clean 1..=3 block is a valid
  // Case B arrow walk without a footer (target 3 = two Downs + Enter), but a
  // live [1-2] footer short-circuits and refuses that target outright.
  const cleanBlock: TuiChoice[] = [
    { index: 1, label: "One", selected: true, line_index: 1 },
    { index: 2, label: "Two", selected: false, line_index: 2 },
    { index: 3, label: "Three", selected: false, line_index: 3 },
  ];
  const foot12 =
    "Select with numbers [1-2]. Then Enter to submit or Escape to cancel:";
  const withFooter = qa454Snap(cleanBlock, [
    "menu",
    "❯ 1. One",
    "  2. Two",
    "  3. Three",
    foot12,
  ]);
  assert.equal(
    choiceClickChords(withFooter, cleanBlock[2]),
    null,
    "authoritative [1-2] footer blocks the index-3 row; no Case B fallthrough",
  );
  const withoutFooter = qa454Snap(cleanBlock, [
    "menu",
    "❯ 1. One",
    "  2. Two",
    "  3. Three",
  ]);
  assert.deepEqual(
    choiceClickChords(withoutFooter, cleanBlock[2]),
    ["down", "down", "enter"],
    "control: the identical block without a footer walks cleanly",
  );
});

test("QA454-R3-seed-pure-2: the cancel-hint cap is an exact UTF-8 byte boundary at 80 accepted / 81 rejected, for ASCII and CJK", () => {
  const footer =
    "Select with numbers [1-2]. Then Enter to submit or Escape to cancel:";
  const encoder = new TextEncoder();

  // ASCII padding around the fixed 13-byte "Esc to cancel" prefix.
  const hint80 = `Esc to cancel${"x".repeat(67)}`;
  const hint81 = `Esc to cancel${"x".repeat(68)}`;
  assert.equal(encoder.encode(hint80).length, 80);
  assert.equal(encoder.encode(hint81).length, 81);
  assert.deepEqual(choiceFooterRange(["question", footer, hint80]), { lo: 1, hi: 2 });
  assert.equal(
    choiceFooterRange(["question", footer, hint81]),
    null,
    "81 UTF-8 bytes exceeds Rust hint.len() <= 80 -> the two-line footer is not recognized",
  );

  // Multibyte boundary: 14 ASCII bytes ("Esc to cancel " incl. separator) plus
  // 22 CJK ideographs at 3 bytes each = exactly 80 bytes while JS .length is
  // only 36. One more ideograph makes 83 bytes / JS length 37 and must fail.
  const cjk80 = `Esc to cancel ${"取".repeat(22)}`;
  const cjk83 = `Esc to cancel ${"取".repeat(23)}`;
  assert.equal(cjk80.length, 36);
  assert.equal(encoder.encode(cjk80).length, 80);
  assert.equal(cjk83.length, 37);
  assert.equal(encoder.encode(cjk83).length, 83);
  assert.deepEqual(choiceFooterRange(["question", footer, cjk80]), { lo: 1, hi: 2 });
  assert.equal(choiceFooterRange(["question", footer, cjk83]), null);

  // A hint that omits the required cancel phrase is never a footer hint even
  // when short enough (mirrors the Rust `contains("Esc to cancel")` guard).
  assert.equal(choiceFooterRange(["question", footer, "press any key"]), null);
});

test("QA454-R3-seed-pure-3: strict Case B contiguity boundaries, reversal, duplicate identity, middle-anchor wrapped walk, glyph anchor", () => {
  // Adjacent-row allowance is inclusive at a 3-line gap: diff === 3 walks.
  const gap3: TuiChoice[] = [
    { index: 1, label: "Transcript one", selected: true, line_index: 1 },
    { index: 2, label: "Menu two", selected: false, line_index: 4 },
  ];
  const gap3Snap = qa454Snap(gap3, [
    "1. Transcript one",
    "wrap line a",
    "wrap line b",
    "2. Menu two",
  ]);
  assert.deepEqual(choiceClickChords(gap3Snap, gap3[1]), ["down", "enter"]);

  // The matrix's ">3" boundary: diff === 4 is one row too far and fails closed.
  const gap4: TuiChoice[] = [
    { index: 1, label: "Transcript one", selected: true, line_index: 1 },
    { index: 2, label: "Menu two", selected: false, line_index: 5 },
  ];
  const gap4Snap = qa454Snap(gap4, [
    "1. Transcript one",
    "history 1",
    "history 2",
    "history 3",
    "2. Menu two",
  ]);
  assert.equal(
    choiceClickChords(gap4Snap, gap4[1]),
    null,
    "a line_index gap of 4 (>3) rejects the block",
  );

  // Minimal pane-wide reversal [2,1] in screen/line order is not 1..=N.
  const reversed: TuiChoice[] = [
    { index: 2, label: "Two shown first", selected: true, line_index: 1 },
    { index: 1, label: "One shown second", selected: false, line_index: 2 },
  ];
  const reversedSnap = qa454Snap(reversed, ["2. Two shown first", "1. One shown second"]);
  for (const choice of reversed) {
    assert.equal(
      choiceClickChords(reversedSnap, choice),
      null,
      `reversed [2,1] numbering rejects ${choice.label}`,
    );
  }

  // An exact duplicate (line_index, index, label) triple matches two snapshot
  // rows: identity resolution must refuse rather than pick one.
  const twin: TuiChoice = { index: 1, label: "Twin", selected: true, line_index: 7 };
  const twins: TuiChoice[] = [twin, { ...twin }];
  const twinSnap = qa454Snap(twins, ["7. Twin", "7. Twin"]);
  assert.equal(choiceClickChords(twinSnap, twins[0]), null, "duplicate triple #1 ambiguous");
  assert.equal(choiceClickChords(twinSnap, twins[1]), null, "duplicate triple #2 ambiguous");

  // A wrapped three-item menu with the single anchor in the MIDDLE: each
  // target gets the correct positional arrow walk (Up/Enter, Enter, Down/Enter).
  const wrappedMiddle: TuiChoice[] = [
    { index: 1, label: "Alpha", selected: false, line_index: 1 },
    { index: 2, label: "Beta", selected: true, line_index: 3 },
    { index: 3, label: "Gamma", selected: false, line_index: 5 },
  ];
  const wrappedSnap = qa454Snap(wrappedMiddle, [
    "Pick a backend:",
    "  1. Alpha",
    "    alpha description wraps one line",
    "❯ 2. Beta",
    "    beta description wraps one line",
    "  3. Gamma",
    "    gamma description wraps one line",
  ]);
  assert.deepEqual(choiceClickChords(wrappedSnap, wrappedMiddle[0]), ["up", "enter"]);
  assert.deepEqual(choiceClickChords(wrappedSnap, wrappedMiddle[1]), ["enter"]);
  assert.deepEqual(choiceClickChords(wrappedSnap, wrappedMiddle[2]), ["down", "enter"]);

  // A mixed unnumbered glyph row that itself carries the only selected anchor
  // poisons the whole block; numbered targets and the glyph target both fail.
  const glyphAnchor: TuiChoice[] = [
    { index: 1, label: "Alpha", selected: false, line_index: 1 },
    { index: 2, label: "Beta", selected: false, line_index: 2 },
    { index: null, label: "Glyph only", selected: true, line_index: 3 },
  ];
  const glyphSnap = qa454Snap(glyphAnchor, [
    "menu",
    "1. Alpha",
    "2. Beta",
    "❯ ◆ Glyph only",
  ]);
  assert.equal(choiceClickChords(glyphSnap, glyphAnchor[0]), null);
  assert.equal(choiceClickChords(glyphSnap, glyphAnchor[1]), null);
  assert.equal(choiceClickChords(glyphSnap, glyphAnchor[2]), null);

  // Zero anchors (no selected row) is not a walkable menu even when numbering
  // and contiguity are otherwise perfect.
  const noAnchor: TuiChoice[] = [
    { index: 1, label: "One", selected: false, line_index: 1 },
    { index: 2, label: "Two", selected: false, line_index: 2 },
  ];
  const noAnchorSnap = qa454Snap(noAnchor, ["1. One", "2. Two"]);
  assert.equal(choiceClickChords(noAnchorSnap, noAnchor[1]), null, "no selected anchor -> null");
});

test("R3 R2-3: an abort landing while a deferred 401 body is read wins over onUnauthorized (read+write); a live signal still fires once per path", async () => {
  // A 401 response whose json() body stays deferred until the test resolves
  // it, so the abort can land strictly inside `readErrorDetail`.
  function deferred401(): {
    response: AgentResponseLike;
    resolveBody: (body: unknown) => void;
  } {
    let resolveBody!: (body: unknown) => void;
    const body = new Promise<unknown>((resolve) => {
      resolveBody = resolve;
    });
    const response: AgentResponseLike = {
      ok: false,
      status: 401,
      headers: { get: () => null },
      json: () => body,
      arrayBuffer: async () => new ArrayBuffer(0),
    };
    return { response, resolveBody };
  }
  const flushTicks = async (): Promise<void> => {
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    await new Promise<void>((resolve) => setImmediate(resolve));
  };
  const isAbortErrorPred = (error: unknown): boolean =>
    error instanceof DOMException && error.name === "AbortError";

  // Case A: the GET agents path aborts while the 401 body is deferred ->
  // AbortError propagates and the unauthorized callback never runs.
  {
    const d = deferred401();
    const fetcher: AgentFetch = async () => d.response;
    let unauthCalls = 0;
    const ac = new AbortController();
    const p = fetchAgentsWithFetch(fetcher, {}, false, {
      signal: ac.signal,
      onUnauthorized: () => {
        unauthCalls += 1;
      },
    });
    await flushTicks(); // parked inside readErrorDetail's response.json()
    ac.abort();
    d.resolveBody({ error: "unauthorized" });
    await assert.rejects(p, isAbortErrorPred);
    await flushTicks();
    assert.equal(unauthCalls, 0, "an aborted 401 read must not invoke onUnauthorized");
  }

  // Case B: the POST action path has the same precedence.
  {
    const d = deferred401();
    const fetcher: AgentFetch = async () => d.response;
    let unauthCalls = 0;
    const ac = new AbortController();
    const p = postAgentActionWithFetch(
      fetcher,
      {},
      "t1",
      { action: "interrupt" },
      {
        signal: ac.signal,
        onUnauthorized: () => {
          unauthCalls += 1;
        },
      },
    );
    await flushTicks();
    ac.abort();
    d.resolveBody({ error: "unauthorized" });
    await assert.rejects(p, isAbortErrorPred);
    await flushTicks();
    assert.equal(unauthCalls, 0, "an aborted 401 write must not invoke onUnauthorized");
  }

  // Case C (live control): a live signal lets the 401 body settle into the
  // classified unauthorized result and fires the callback exactly once on
  // each path — the new guard must not suppress the real side effect.
  {
    const dRead = deferred401();
    let readCalls = 0;
    const readResultP = fetchAgentsWithFetch(async () => dRead.response, {}, false, {
      onUnauthorized: () => {
        readCalls += 1;
      },
    });
    await flushTicks();
    dRead.resolveBody({ error: "unauthorized" });
    const readResult = await readResultP;
    assert.equal(readResult.ok, false);
    if (!readResult.ok) assert.equal(readResult.error.kind, "unauthorized");
    assert.equal(readCalls, 1, "a live 401 read fires onUnauthorized exactly once");

    const dWrite = deferred401();
    let writeCalls = 0;
    const writeResultP = postAgentActionWithFetch(
      async () => dWrite.response,
      {},
      "t1",
      { action: "interrupt" },
      {
        onUnauthorized: () => {
          writeCalls += 1;
        },
      },
    );
    await flushTicks();
    dWrite.resolveBody({ error: "unauthorized" });
    const writeResult = await writeResultP;
    assert.equal(writeResult.ok, false);
    if (!writeResult.ok) assert.equal(writeResult.error.kind, "unauthorized");
    assert.equal(writeCalls, 1, "a live 401 write fires onUnauthorized exactly once");
  }
});

test("PR #513 CR R2: epoch cutoff blocks stale ETags/401s and cache strips secrets & evicts malformed payloads", async () => {
  // 1. fetchAgentsWithFetch rejects stale auth epochs BEFORE writing etagCache or invoking onUnauthorized.
  {
    const etags = new Map<string, AgentEtagEntry<AgentsListResponse>>();
    let current = true;
    let unauthCalls = 0;

    let release200: (() => void) | null = null;
    const delayed200: AgentFetch = async () => {
      await new Promise<void>((r) => {
        release200 = r;
      });
      return fakeResponse(200, { agents: [], count: 0 }, { ETag: 'W/"stale-200"' });
    };
    const p200 = fetchAgentsWithFetch(delayed200, {}, false, {
      etagCache: etags,
      isCurrent: () => current,
    });
    await new Promise((r) => setImmediate(r));
    current = false;
    release200?.();
    await assert.rejects(p200, (err: unknown) => err instanceof Error && err.name === "AbortError");
    assert.equal(etags.size, 0, "stale epoch 200 must never write ETag cache");

    current = true;
    let release401: (() => void) | null = null;
    const delayed401: AgentFetch = async () => {
      await new Promise<void>((r) => {
        release401 = r;
      });
      return fakeResponse(401, { error: "expired" });
    };
    const p401 = fetchAgentsWithFetch(delayed401, {}, false, {
      isCurrent: () => current,
      onUnauthorized: () => {
        unauthCalls += 1;
      },
    });
    await new Promise((r) => setImmediate(r));
    current = false;
    release401?.();
    await assert.rejects(p401, (err: unknown) => err instanceof Error && err.name === "AbortError");
    assert.equal(unauthCalls, 0, "stale epoch 401 must never invoke onUnauthorized");
  }

  // 2. sanitizeAgentsListForCache scrubs argv/labels/cwd/title/session/telemetry while keeping parseAgentsListResponse valid.
  {
    const rawWithSecrets = {
      agents: [
        {
          address: "n252/w1",
          machine: "n252",
          name: "worker-one",
          origin: {
            kind: "spawn_managed" as const,
            owner_session: "sess-1",
            terminal_name: "w1",
            workspace: "/secret/workspace",
          },
          state: { state: "live" as const },
          cwd: "/home/secret/project",
          title: "SECRET_TITLE_TOKEN",
          argv: ["claude", "--token=super-secret"],
          labels: { api_key: "sk-secret" },
          cols: 120,
          rows: 40,
          agent: "claude",
          agent_status: "working" as const,
          session: { format: "claude_jsonl", path: "/secret/session.jsonl", resolved_at_ms: 1 },
          telemetry: {
            process_count: 1,
            child_count: 0,
            total_rss_kib: 1024,
            active_command: "curl -H 'Authorization: Bearer secret'",
            discovery_status: { status: "matched" as const },
            session_bytes: 10,
            session_mtime_ms: 1,
          },
          turn: 3,
          keep: true,
        },
      ],
      count: 1,
    } satisfies AgentsListResponse;

    const clean = sanitizeAgentsListForCache(rawWithSecrets);
    const parsed = parseAgentsListResponse(clean);
    assert.equal(parsed.agents.length, 1);
    assert.equal(parsed.agents[0].address, "n252/w1");
    assert.equal(
      parsed.agents[0].origin.kind === "spawn_managed" ? parsed.agents[0].origin.workspace : "bad",
      null,
    );
    assert.equal(parsed.agents[0].cwd, "");
    assert.equal(parsed.agents[0].title, "");
    assert.deepEqual(parsed.agents[0].argv, []);
    assert.deepEqual(parsed.agents[0].labels, {});
    assert.equal(parsed.agents[0].session, undefined);
    assert.equal(parsed.agents[0].telemetry, undefined);
  }

  // 3. Browser wrapper: malformed sessionStorage snapshot with null item is discarded fail-closed,
  // and stale token A response never writes cache or telemetry after switching to token B.
  {
    const storageMap = new Map<string, string>();
    const prevWindow = (globalThis as { window?: unknown }).window;
    const prevFetch = globalThis.fetch;
    try {
      setServeToken("token-alpha");
      const mockStorage = {
        get length() {
          return storageMap.size;
        },
        key: (idx: number) => [...storageMap.keys()][idx] ?? null,
        getItem: (k: string) => storageMap.get(k) ?? null,
        setItem: (k: string, v: string) => void storageMap.set(k, v),
        removeItem: (k: string) => void storageMap.delete(k),
      };
      Object.defineProperty(globalThis, "window", {
        configurable: true,
        writable: true,
        value: { sessionStorage: mockStorage },
      });

      const malformedKey = `${SNAPSHOT_PREFIX}${tokenScope("token-alpha")}:/api/agents`;
      storageMap.set(
        malformedKey,
        JSON.stringify({
          url: "/api/agents",
          etag: 'W/"bad"',
          raw: { agents: [null], count: 1 },
          savedAtMs: Date.now(),
        }),
      );
      assert.equal(peekGlobalAgents(), null, "malformed cached entry fails closed");
      assert.equal(storageMap.has(malformedKey), false, "malformed cached entry is evicted from storage");

      resetLinkHealthForTests(true);
      let releaseDelayed: (() => void) | null = null;
      globalThis.fetch = (async () => {
        await new Promise<void>((r) => {
          releaseDelayed = r;
        });
        return new Response(JSON.stringify({ agents: [], count: 0 }), {
          status: 200,
          headers: { "Content-Type": "application/json", ETag: 'W/"from-alpha"' },
        });
      }) as typeof fetch;

      const ac = new AbortController();
      const pendingAlpha = fetchGlobalAgents(false, ac.signal);
      await new Promise((r) => setImmediate(r));
      setServeToken("token-beta");
      releaseDelayed?.();
      await assert.rejects(pendingAlpha, (err: unknown) => err instanceof Error && err.name === "AbortError");
      assert.equal(
        storageMap.has(`${SNAPSHOT_PREFIX}${tokenScope("token-beta")}:/api/agents`),
        false,
        "delayed alpha response never writes into beta storage scope",
      );
      assert.equal(getLinkHealth().inFlight, 0);

      // 4. Same-epoch 401 unauthorized clears cacheGeneration and invalidates in-flight reads.
      let releaseAfter401: (() => void) | null = null;
      globalThis.fetch = (async () => {
        await new Promise<void>((r) => {
          releaseAfter401 = r;
        });
        return new Response(
          JSON.stringify({
            agents: [],
            count: 0,
          }),
          {
            status: 200,
            headers: { "Content-Type": "application/json", ETag: 'W/"late-200"' },
          },
        );
      }) as typeof fetch;

      const ac401 = new AbortController();
      const pendingBefore401 = fetchGlobalAgents(false, ac401.signal);
      await new Promise((r) => setImmediate(r));
      reportUnauthorizedStatus(401);
      releaseAfter401?.();
      await assert.rejects(
        pendingBefore401,
        (err: unknown) => err instanceof Error && err.name === "AbortError",
      );
      assert.equal(peekGlobalAgents(), null, "late 200 after 401 never repopulates memory cache");
      assert.equal(
        storageMap.has(`${SNAPSHOT_PREFIX}${tokenScope("token-beta")}:/api/agents`),
        false,
        "late 200 after 401 never writes sessionStorage",
      );
      assert.equal(getLinkHealth().inFlight, 0);

      // 5. 401 clears persisted /api/agents from sessionStorage so peekGlobalAgents() is immediately null.
      globalThis.fetch = (async () =>
        new Response(JSON.stringify({ agents: [], count: 0 }), {
          status: 200,
          headers: { "Content-Type": "application/json", ETag: 'W/"populated"' },
        })) as typeof fetch;
      const populated = await fetchGlobalAgents(false, new AbortController().signal);
      assert.equal(populated.ok, true);
      assert.notEqual(peekGlobalAgents(), null);
      assert.equal(
        storageMap.has(`${SNAPSHOT_PREFIX}${tokenScope("token-beta")}:/api/agents`),
        true,
      );
      reportUnauthorizedStatus(401);
      assert.equal(
        storageMap.has(`${SNAPSHOT_PREFIX}${tokenScope("token-beta")}:/api/agents`),
        false,
        "401 removes /api/agents from sessionStorage",
      );
      assert.equal(peekGlobalAgents(), null, "peekGlobalAgents returns null immediately after 401");
      assert.equal(getLinkHealth().inFlight, 0);

      // 6. Reset landing between getAgentJson returning and fetchGlobalAgents resuming decrements inFlight once.
      resetLinkHealthForTests(true);
      recordReadStart();
      assert.equal(getLinkHealth().inFlight, 1);
      globalThis.fetch = (async () =>
        ({
          ok: true,
          status: 200,
          headers: new Headers({ ETag: 'W/"race-200"' }),
          async json() {
            queueMicrotask(() => {
              queueMicrotask(() => {
                reportUnauthorizedStatus(401);
              });
            });
            return { agents: [], count: 0 };
          },
          async arrayBuffer() {
            return new ArrayBuffer(0);
          },
        }) as unknown as Response) as typeof fetch;

      await assert.rejects(
        fetchGlobalAgents(false, new AbortController().signal),
        (err: unknown) => err instanceof Error && err.name === "AbortError",
      );
      assert.equal(
        getLinkHealth().inFlight,
        1,
        "reset race during fetchGlobalAgents settlement must decrement inFlight only once",
      );
      recordReadCancel();
      assert.equal(getLinkHealth().inFlight, 0);

      // 7. postGlobalAgentAttachTicket own 401 surfaces AttachTicketHttpError(401) and notifies unauthorized;
      // stale 401 after token swap aborts without notifying unauthorized.
      const unauthEvents: string[] = [];
      const unsub = subscribeAuthSync((ev) => unauthEvents.push(ev.kind));
      try {
        globalThis.fetch = (async () =>
          new Response(JSON.stringify({ error: "token expired" }), {
            status: 401,
            headers: { "Content-Type": "application/json" },
          })) as typeof fetch;
        await assert.rejects(
          postGlobalAgentAttachTicket("t1"),
          (err: unknown) =>
            err instanceof AttachTicketHttpError && err.status === 401,
        );
        assert.deepEqual(unauthEvents, ["unauthorized"]);

        unauthEvents.length = 0;
        let releaseStaleAttach: (() => void) | null = null;
        globalThis.fetch = (async () => {
          await new Promise<void>((r) => {
            releaseStaleAttach = r;
          });
          return new Response(JSON.stringify({ error: "stale 401" }), {
            status: 401,
            headers: { "Content-Type": "application/json" },
          });
        }) as typeof fetch;
        const staleAttach = postGlobalAgentAttachTicket("t1");
        await new Promise((r) => setImmediate(r));
        setServeToken("token-gamma");
        releaseStaleAttach?.();
        await assert.rejects(
          staleAttach,
          (err: unknown) => err instanceof Error && err.name === "AbortError",
        );
        assert.deepEqual(unauthEvents, [], "stale attach-ticket 401 must not emit unauthorized");
      } finally {
        unsub();
      }
    } finally {
      setServeToken(null);
      resetLinkHealthForTests(true);
      if (prevWindow === undefined) {
        delete (globalThis as { window?: unknown }).window;
      } else {
        Object.defineProperty(globalThis, "window", {
          configurable: true,
          writable: true,
          value: prevWindow,
        });
      }
      globalThis.fetch = prevFetch;
    }
  }
});

test("parseAgentsListResponse validates carrier/control_mode variants, defaults, and rejects invalid pairs", () => {
  const baseTerminal = (address: string, extra: Record<string, unknown> = {}) => ({
    address,
    machine: "mac24",
    name: address,
    origin: { kind: "external" },
    state: { state: "live", pid: 1234 },
    cwd: "/tmp",
    title: address,
    argv: ["agent"],
    labels: {},
    cols: 80,
    rows: 24,
    agent: "claude",
    agent_status: "idle",
    turn: 1,
    keep: false,
    ...extra,
  });

  const parsed = parseAgentsListResponse({
    count: 5,
    agents: [
      baseTerminal("mac24/herdr-default"),
      baseTerminal("mac24/tmux-1", {
        carrier: { kind: "tmux_pane", pane_id: "%4", target: "work:1.0" },
        control_mode: { mode: "observe_with_ttyd", target_kind: "tmux_attach" },
      }),
      baseTerminal("mac24/t3-1", {
        carrier: { kind: "t3_thread", thread_id: "thr-1", link: "https://t3.local/threads/thr-1" },
        control_mode: { mode: "observe_only", reason: "read-only MCP observe" },
      }),
      baseTerminal("mac24/proc-1", {
        carrier: { kind: "bare_process", start_id: "boot-123", entrypoint: "cli" },
        control_mode: { mode: "observe_only" },
      }),
      baseTerminal("mac24/ctr-1", {
        carrier: { kind: "container_process", runtime: "docker", container: "claude-box" },
        control_mode: { mode: "observe_only" },
      }),
    ],
  });

  assert.equal(parsed.agents.length, 5);
  assert.deepEqual(terminalCarrier(parsed.agents[0]), { kind: "herdr_terminal" });
  assert.deepEqual(terminalControlMode(parsed.agents[0]), { mode: "full_pty" });
  assert.equal(isFullPtyTerminal(parsed.agents[0]), true);
  assert.equal(supportsLiveAttach(parsed.agents[0]), true);
  assert.equal(supportsInteractiveTtyd(parsed.agents[0]), false);

  assert.equal(isFullPtyTerminal(parsed.agents[1]), false);
  assert.equal(supportsLiveAttach(parsed.agents[1]), true);
  assert.equal(supportsInteractiveTtyd(parsed.agents[1]), true);

  assert.equal(isFullPtyTerminal(parsed.agents[2]), false);
  assert.equal(supportsLiveAttach(parsed.agents[2]), false);
  assert.equal(supportsInteractiveTtyd(parsed.agents[2]), false);

  assert.equal(isFullPtyTerminal(parsed.agents[3]), false);
  assert.equal(supportsLiveAttach(parsed.agents[3]), false);
  assert.equal(isFullPtyTerminal(parsed.agents[4]), false);
  assert.equal(supportsLiveAttach(parsed.agents[4]), false);

  assert.equal(isSafeHttpUrl("https://t3.local/threads/1"), true);
  assert.equal(isSafeHttpUrl("http://127.0.0.1:3333/t/1"), true);
  assert.equal(isSafeHttpUrl("javascript:alert(1)"), false);
  assert.equal(isSafeHttpUrl(null), false);

  assert.throws(() =>
    parseAgentsListResponse({
      count: 1,
      agents: [
        baseTerminal("mac24/bad-1", {
          carrier: { kind: "bare_process" },
          control_mode: { mode: "full_pty" },
        }),
      ],
    }),
  );
  assert.throws(() =>
    parseAgentsListResponse({
      count: 1,
      agents: [
        baseTerminal("mac24/bad-2", {
          carrier: { kind: "t3_thread", thread_id: "thr-1" },
          control_mode: { mode: "observe_with_ttyd", target_kind: "tmux_attach" },
        }),
      ],
    }),
  );
  assert.throws(() =>
    parseAgentsListResponse({
      count: 1,
      agents: [
        baseTerminal("mac24/bad-3", {
          carrier: { kind: "tmux_pane", pane_id: "%4" },
          control_mode: { mode: "observe_with_ttyd", target_kind: "ssh" },
        }),
      ],
    }),
  );
});

test("parseFusedEventsReport, describeFusedEvent, and reduceAgentEvents support remote multi-turn events with null timestamps", () => {
  const remoteBase = {
    address: "n252/t3-abc",
    engine: "gemini",
    session: null,
    fidelity: "session_enriched" as const,
    summary: {
      health: { health: "healthy" as const },
      discovery_status: { status: "remote_terminal_unscanned" as const },
      sources_observed: ["herdr_pty", "native_session"] as const,
      turn_count: 1,
      tool_call_count: 0,
      tool_error_count: 0,
      error_count: 0,
      blocked_count: 0,
      in_flight_tools: [],
      usage_totals: {
        last_model: null,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
      },
      first_event_at_ms: null,
      last_event_at_ms: null,
      last_tool_name: null,
      last_error: null,
    },
    process_tree: null,
  };

  const initialReport = parseFusedEventsReport({
    ...remoteBase,
    latest_key: "native:remote:t3_mcp:0:bbb222",
    cursor_reset: false,
    count: 3,
    truncated: false,
    events: [
      {
        canonical_key: "native:remote:t3_mcp:0:aaa111",
        timestamp_ms: null,
        fidelity: "session_enriched",
        origins: ["native_session"],
        kind: { kind: "user_input", summary: "Inspect repo" },
        session_id: null,
        terminal_address: "n252/t3-abc",
      },
      {
        canonical_key: "native:remote:t3_mcp:0:bbb222",
        timestamp_ms: null,
        fidelity: "session_enriched",
        origins: ["native_session"],
        kind: { kind: "assistant_message", summary: "All 4 tests pass." },
        session_id: null,
        terminal_address: "n252/t3-abc",
      },
      {
        canonical_key: "herdr:12345:state:idle",
        timestamp_ms: null,
        fidelity: "screen_only",
        origins: ["herdr_pty"],
        kind: { kind: "process_state", status: "idle", rule: null },
        session_id: null,
        terminal_address: "n252/t3-abc",
      },
    ],
  });

  assert.equal(initialReport.summary.discovery_status.status, "remote_terminal_unscanned");
  assert.equal(initialReport.count, 3);
  assert.deepEqual(describeFusedEvent(initialReport.events[0], "zh"), {
    badge: "输入",
    tone: "neutral",
    text: "Inspect repo",
    detail: null,
  });
  assert.deepEqual(describeFusedEvent(initialReport.events[0], "en"), {
    badge: "input",
    tone: "neutral",
    text: "Inspect repo",
    detail: null,
  });
  assert.deepEqual(describeFusedEvent(initialReport.events[1], "zh"), {
    badge: "回复",
    tone: "info",
    text: "All 4 tests pass.",
    detail: null,
  });
  assert.deepEqual(describeFusedEvent(initialReport.events[1], "en"), {
    badge: "reply",
    tone: "info",
    text: "All 4 tests pass.",
    detail: null,
  });
  assert.deepEqual(describeFusedEvent(initialReport.events[2], "en"), {
    badge: "proc",
    tone: "info",
    text: "idle",
    detail: null,
  });

  let state: AgentEventsLoadState = { kind: "idle" };
  state = reduceAgentEvents(state, { type: "selected", address: "n252/t3-abc" });
  state = reduceAgentEvents(state, {
    type: "fetch_succeeded",
    address: "n252/t3-abc",
    requestedAfterKey: null,
    report: initialReport,
    nowMs: 10_000,
  });
  let data = eventsDataFromState(state, "n252/t3-abc");
  assert.ok(data);
  assert.equal(data.events.length, 3);
  assert.equal(data.latest_key, "native:remote:t3_mcp:0:bbb222");

  const quietPoll = parseFusedEventsReport({
    ...remoteBase,
    latest_key: "native:remote:t3_mcp:0:bbb222",
    cursor_reset: false,
    count: 0,
    truncated: false,
    events: [],
  });
  const afterQuiet = reduceAgentEvents(state, {
    type: "fetch_succeeded",
    address: "n252/t3-abc",
    requestedAfterKey: "native:remote:t3_mcp:0:bbb222",
    report: quietPoll,
    nowMs: 12_000,
  });
  assert.strictEqual(afterQuiet, state);

  const deltaPoll = parseFusedEventsReport({
    ...remoteBase,
    summary: { ...remoteBase.summary, turn_count: 2 },
    latest_key: "native:remote:t3_mcp:0:ccc333",
    cursor_reset: false,
    count: 1,
    truncated: false,
    events: [
      {
        canonical_key: "native:remote:t3_mcp:0:ccc333",
        timestamp_ms: null,
        fidelity: "session_enriched",
        origins: ["native_session"],
        kind: { kind: "user_input", summary: "Next step" },
        session_id: null,
        terminal_address: "n252/t3-abc",
      },
    ],
  });
  state = reduceAgentEvents(afterQuiet, {
    type: "fetch_succeeded",
    address: "n252/t3-abc",
    requestedAfterKey: "native:remote:t3_mcp:0:bbb222",
    report: deltaPoll,
    nowMs: 13_000,
  });
  data = eventsDataFromState(state, "n252/t3-abc");
  assert.ok(data);
  assert.equal(data.events.length, 4);
  assert.equal(data.latest_key, "native:remote:t3_mcp:0:ccc333");
  assert.equal(data.cursorResetCount, 0);
});
