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
  buildSendKeysAction,
  buildSendTextAction,
  classifyAgentHttpError,
  computeReorderTargetBeforeId,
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
  DIRECT_KEY_TEXT_MAX_BYTES,
  directKeyFromEvent,
  directKeyToAction,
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
  generateQueueIdempotencyKey,
  isQueueStatusOpen,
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
  takeDirectKey,
  validateAfterKey,
  validateQueueItemId,
  validateQueueKey,
  validateQueueText,
  validateTerminalAddress,
  visibleAgentsForRole,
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
  type DirectKeyDrainStop,
  type DirectKeyInput,
  type DirectKeyQueue,
  type TuiAction,
  type DiscoveredTerminal,
  type EventsSyncState,
  type FusedAgentEvent,
  type FusedEventsReport,
  type QueueMutationState,
  type SessionDiscoveryStatus,
  type SnapshotLoadState,
  type TuiSnapshot,
} from "../src/agentRuntime.ts";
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
  for (const bad of ["", "/", "/t1", "t1/", "n252//t7", "..", "n252/..", "./t1", "a/b/c", "t 1", "t1\n"]) {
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
    { key: "F5" },
    { key: "Dead" },
  ]) {
    assert.equal(directKeyFromEvent(ev), null, JSON.stringify(ev));
  }
});

test("directKeyFromEvent never forwards a shifted named key as its unshifted self", () => {
  // Shift+Tab stays the browser's: it is the way back out of the viewport.
  assert.equal(directKeyFromEvent({ key: "Tab", shiftKey: true }), null);

  const named = [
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
  ] as const;
  for (const [domKey, key] of named) {
    assert.deepEqual(directKeyFromEvent({ key: domKey }), { kind: "send_key", key }, domKey);
    assert.equal(directKeyFromEvent({ key: domKey, shiftKey: true }), null, `Shift+${domKey}`);
    // Every forwarded name is one the chord normalizer and the server accept.
    assert.equal(normalizeKeyChord(key), key, key);
  }

  // Shift on a printable key is already in the character, so nothing is lost.
  assert.deepEqual(directKeyFromEvent({ key: "A", shiftKey: true }), {
    kind: "send_text",
    text: "A",
  });
  assert.deepEqual(directKeyFromEvent({ key: " ", shiftKey: true }), {
    kind: "send_text",
    text: " ",
  });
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
  for (const letter of ["d", "z", "l"]) {
    assert.deepEqual(directKeyFromEvent({ key: letter, ctrlKey: true }), {
      kind: "send_key",
      key: `ctrl+${letter}`,
    });
  }
  assert.equal(directKeyFromEvent({ key: "ArrowUp", ctrlKey: true }), null);
});

test("directKeyFromEvent counts code points, so a non-BMP key is one send_text", () => {
  assert.equal("🚀".length, 2);
  assert.deepEqual(directKeyFromEvent({ key: "🚀" }), { kind: "send_text", text: "🚀" });
  assert.deepEqual(directKeyFromEvent({ key: "字" }), { kind: "send_text", text: "字" });
  assert.deepEqual(directKeyFromEvent({ key: "a" }), { kind: "send_text", text: "a" });
  assert.deepEqual(directKeyFromEvent({ key: " " }), { kind: "send_text", text: " " });
  // Named keys longer than one code point are not text.
  assert.equal(directKeyFromEvent({ key: "Unidentified" }), null);
  assert.equal(directKeyFromEvent({ key: "AudioVolumeUp" }), null);
});

test("directKeyToAction binds inputs to the current guard, or falls back on PlainTextOnly", () => {
  const styled = styledSnapshotFixture("t1", "0xaaaa111122223333");
  const styledCaps = evaluateActionCapabilities(
    { kind: "operator" },
    false,
    { kind: "ready", address: "t1", snapshot: styled, capturedAtMs: 1_000 },
    "t1",
  );

  assert.deepEqual(directKeyToAction({ kind: "interrupt" }, styledCaps), {
    ok: true,
    action: { action: "interrupt", timeout_ms: 5_000 },
  });
  assert.deepEqual(directKeyToAction({ kind: "send_key", key: "enter" }, styledCaps), {
    ok: true,
    action: { action: "send_keys", keys: ["enter"], expected_guard: "0xaaaa111122223333" },
  });
  assert.deepEqual(directKeyToAction({ kind: "send_key", key: "ctrl+d" }, styledCaps), {
    ok: true,
    action: { action: "send_keys", keys: ["ctrl+d"], expected_guard: "0xaaaa111122223333" },
  });
  assert.deepEqual(directKeyToAction({ kind: "send_text", text: "ls 🚀" }, styledCaps), {
    ok: true,
    action: {
      action: "send_text",
      text: "ls 🚀",
      policy: { kind: "only_if", expected_guard: "0xaaaa111122223333" },
    },
  });

  // The same input binds to whichever guard is current when it is sent.
  const later = evaluateActionCapabilities(
    { kind: "operator" },
    false,
    {
      kind: "ready",
      address: "t1",
      snapshot: styledSnapshotFixture("t1", "0xbbbb111122223333"),
      capturedAtMs: 2_000,
    },
    "t1",
  );
  assert.deepEqual(directKeyToAction({ kind: "send_key", key: "enter" }, later), {
    ok: true,
    action: { action: "send_keys", keys: ["enter"], expected_guard: "0xbbbb111122223333" },
  });

  // PlainTextOnly: Enter and text go out as when_unblocked text; other keys fail closed.
  const plainCaps = evaluateActionCapabilities(
    { kind: "operator" },
    false,
    {
      kind: "ready",
      address: "n252/t7",
      snapshot: plainTextSnapshotFixture("n252/t7"),
      capturedAtMs: 1_000,
    },
    "n252/t7",
  );
  assert.deepEqual(directKeyToAction({ kind: "send_key", key: "enter" }, plainCaps), {
    ok: true,
    action: { action: "send_text", text: "\n", policy: { kind: "when_unblocked" } },
  });
  assert.deepEqual(directKeyToAction({ kind: "send_text", text: "x y" }, plainCaps), {
    ok: true,
    action: { action: "send_text", text: "x y", policy: { kind: "when_unblocked" } },
  });
  assert.equal(directKeyToAction({ kind: "send_key", key: "up" }, plainCaps).ok, false);
  assert.equal(directKeyToAction({ kind: "interrupt" }, plainCaps).ok, true);

  // ReadOnlyViewer fails closed for every input kind, with a reason to show.
  const roCaps = evaluateActionCapabilities(
    { kind: "viewer", expiresAtMs: 9_999_999_999_999 },
    false,
    { kind: "ready", address: "t1", snapshot: styled, capturedAtMs: 1_000 },
    "t1",
  );
  for (const input of [
    { kind: "interrupt" },
    { kind: "send_key", key: "enter" },
    { kind: "send_text", text: "a" },
  ] as const) {
    const blocked = directKeyToAction(input, roCaps);
    assert.equal(blocked.ok, false, input.kind);
    if (!blocked.ok) assert.ok(blocked.message.length > 0);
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

/** Drain the queue for `address` one entry at a time, as the view does. */
function drainAll(start: DirectKeyQueue, address: string): DirectKeyInput[] {
  const out: DirectKeyInput[] = [];
  let queue = start;
  for (;;) {
    const taken = takeDirectKey(queue, address);
    queue = taken.queue;
    if (!taken.next) return out;
    assert.equal(taken.next.address, address);
    out.push(taken.next.input);
  }
}

const textKey = (text: string): DirectKeyInput => ({ kind: "send_text", text });
const namedKey = (key: string): DirectKeyInput => ({ kind: "send_key", key });

test("direct key queue drains one entry at a time in strict FIFO order", () => {
  const typed: DirectKeyInput[] = [
    namedKey("up"),
    namedKey("up"),
    { kind: "interrupt" },
    namedKey("enter"),
    { kind: "interrupt" },
    namedKey("tab"),
  ];
  const queue = enqueueAll(EMPTY_DIRECT_KEY_QUEUE, "t1", typed);
  assert.equal(queue.address, "t1");
  assert.equal(queue.pending.length, typed.length);

  const first = takeDirectKey(queue, "t1");
  assert.deepEqual(first.next, { address: "t1", input: namedKey("up") });
  assert.equal(first.queue.pending.length, typed.length - 1);
  assert.equal(first.queue.generation, queue.generation, "taking is not a reset");

  assert.deepEqual(drainAll(queue, "t1"), typed);
  assert.deepEqual(takeDirectKey(EMPTY_DIRECT_KEY_QUEUE, "t1"), {
    queue: EMPTY_DIRECT_KEY_QUEUE,
    next: null,
  });
});

test("direct key queue coalesces adjacent send_text but never across a key or interrupt", () => {
  const queue = enqueueAll(EMPTY_DIRECT_KEY_QUEUE, "t1", [
    textKey("l"),
    textKey("s"),
    textKey(" "),
    textKey("🚀"),
    namedKey("enter"),
    textKey("y"),
    textKey("e"),
    { kind: "interrupt" },
    textKey("s"),
    namedKey("tab"),
    namedKey("tab"),
  ]);
  assert.deepEqual(drainAll(queue, "t1"), [
    textKey("ls 🚀"),
    namedKey("enter"),
    textKey("ye"),
    { kind: "interrupt" },
    textKey("s"),
    namedKey("tab"),
    namedKey("tab"),
  ]);

  // Text typed after an entry was taken starts a new request: what was taken is
  // already on the wire.
  let live = enqueueAll(EMPTY_DIRECT_KEY_QUEUE, "t1", [textKey("a")]);
  const inFlight = takeDirectKey(live, "t1");
  assert.deepEqual(inFlight.next?.input, textKey("a"));
  live = enqueueAll(inFlight.queue, "t1", [textKey("b"), textKey("c")]);
  assert.deepEqual(drainAll(live, "t1"), [textKey("bc")]);
});

test("direct key queue caps one coalesced send_text at the server's text limit", () => {
  assert.equal(DIRECT_KEY_TEXT_MAX_BYTES, 8 * 1024);
  let queue = enqueueAll(EMPTY_DIRECT_KEY_QUEUE, "t1", [
    textKey("a".repeat(DIRECT_KEY_TEXT_MAX_BYTES - 4)),
    textKey("🚀"), // 4 UTF-8 bytes: fits exactly
  ]);
  assert.equal(queue.pending.length, 1);
  queue = enqueueAll(queue, "t1", [textKey("b")]);
  assert.equal(queue.pending.length, 2, "an over-limit merge starts a new entry");
  const drained = drainAll(queue, "t1");
  assert.equal(drained.length, 2);
  for (const input of drained) {
    assert.ok(
      input.kind === "send_text" &&
        new TextEncoder().encode(input.text).length <= DIRECT_KEY_TEXT_MAX_BYTES,
    );
  }
  assert.deepEqual(drained[1], textKey("b"));
});

test("direct key queue holds at most 64 entries and refuses the newest when full", () => {
  assert.equal(DIRECT_KEY_QUEUE_MAX, 64);
  const filled = enqueueAll(
    EMPTY_DIRECT_KEY_QUEUE,
    "t1",
    Array.from({ length: DIRECT_KEY_QUEUE_MAX }, (_, i) => namedKey(i % 2 === 0 ? "up" : "down")),
  );
  assert.equal(filled.pending.length, 64);

  for (const overflow of [namedKey("enter"), { kind: "interrupt" } as const, textKey("x")]) {
    const refused = enqueueDirectKey(filled, "t1", overflow);
    assert.equal(refused.accepted, false, overflow.kind);
    assert.deepEqual(refused.queue, filled, "a full queue keeps exactly what it held");
  }

  // Text still joins a send_text tail: that adds no entry.
  const textTail = enqueueAll(
    EMPTY_DIRECT_KEY_QUEUE,
    "t1",
    [
      ...Array.from({ length: DIRECT_KEY_QUEUE_MAX - 1 }, () => namedKey("up")),
      textKey("a"),
    ],
  );
  assert.equal(textTail.pending.length, 64);
  const merged = enqueueDirectKey(textTail, "t1", textKey("b"));
  assert.equal(merged.accepted, true);
  assert.equal(merged.queue.pending.length, 64);
  assert.deepEqual(merged.queue.pending[63], textKey("ab"));
  assert.equal(enqueueDirectKey(merged.queue, "t1", namedKey("enter")).accepted, false);

  // Draining one entry makes room for exactly one more.
  const taken = takeDirectKey(filled, "t1");
  const refilled = enqueueDirectKey(taken.queue, "t1", namedKey("enter"));
  assert.equal(refilled.accepted, true);
  assert.equal(refilled.queue.pending.length, 64);
  assert.equal(enqueueDirectKey(refilled.queue, "t1", namedKey("enter")).accepted, false);
});

test("direct key queue resets on agent switch and on toggle-off, and says so to a drain in flight", () => {
  const typed = enqueueAll(EMPTY_DIRECT_KEY_QUEUE, "t1", [textKey("deploy"), namedKey("enter")]);

  // Toggle-off / unmount: an explicit reset drops everything and moves the generation.
  const off = resetDirectKeyQueue(typed);
  assert.deepEqual(off.pending, []);
  assert.equal(off.address, null);
  assert.equal(off.generation, typed.generation + 1);
  assert.deepEqual(drainAll(off, "t1"), []);

  // Agent switch seen by the drain: keys typed for t1 are never delivered to t2.
  const switched = takeDirectKey(typed, "t2");
  assert.equal(switched.next, null);
  assert.deepEqual(switched.queue.pending, []);
  assert.equal(switched.queue.generation, typed.generation + 1);
  assert.equal(takeDirectKey(typed, null).next, null);

  // Agent switch seen by the next keydown: the old keys are dropped, not merged.
  const retyped = enqueueDirectKey(typed, "t2", textKey("x"));
  assert.equal(retyped.accepted, true);
  assert.equal(retyped.queue.address, "t2");
  assert.equal(retyped.queue.generation, typed.generation + 1);
  assert.deepEqual(drainAll(retyped.queue, "t2"), [textKey("x")]);
  assert.deepEqual(drainAll(retyped.queue, "t1"), []);

  // A drain awaiting its request compares generations to learn it was reset,
  // even when new keys for the same terminal arrived in the meantime.
  const draining = takeDirectKey(typed, "t1");
  const afterToggle = enqueueAll(resetDirectKeyQueue(draining.queue), "t1", [textKey("y")]);
  assert.notEqual(afterToggle.generation, draining.queue.generation);
  assert.deepEqual(drainAll(afterToggle, "t1"), [textKey("y")]);
});

/** A fake terminal behind `drainDirectKeyQueue`: records every request, moves
 * the guard after each one, and lets a test act while a request is in flight. */
function directKeyHarness(options: {
  selected?: string;
  rendered?: ActionCapabilities;
  onPost?: (call: number, h: ReturnType<typeof directKeyHarness>) => boolean | void;
  onRefresh?: (call: number) => TuiSnapshot | null | undefined;
} = {}) {
  const operatorCaps = (address: string, snapshot: TuiSnapshot) =>
    evaluateActionCapabilities(
      { kind: "operator" },
      false,
      { kind: "ready", address, snapshot, capturedAtMs: 1_000 },
      address,
    );
  const guardAfter = (n: number) => `0x${n.toString(16).padStart(16, "0")}`;
  const h = {
    queue: { current: EMPTY_DIRECT_KEY_QUEUE },
    selected: (options.selected ?? "t1") as string | null,
    rendered:
      options.rendered ?? operatorCaps("t1", styledSnapshotFixture("t1", guardAfter(0))),
    posts: [] as Array<{ address: string; action: TuiAction }>,
    refreshes: [] as string[],
    stops: [] as Array<{ address: string; stop: DirectKeyDrainStop; dropped: number }>,
    inFlight: 0,
    maxInFlight: 0,
    type(address: string, ...inputs: DirectKeyInput[]) {
      h.queue.current = enqueueAll(h.queue.current, address, inputs);
    },
    reset() {
      h.queue.current = resetDirectKeyQueue(h.queue.current);
    },
    drain() {
      return drainDirectKeyQueue({
        queue: h.queue,
        selectedAddress: () => h.selected,
        renderedCapabilities: () => h.rendered,
        capabilitiesOf: operatorCaps,
        async post(address, action) {
          h.inFlight += 1;
          h.maxInFlight = Math.max(h.maxInFlight, h.inFlight);
          h.posts.push({ address, action });
          const call = h.posts.length;
          await new Promise((resolve) => setTimeout(resolve, 0));
          const verdict = options.onPost?.(call, h);
          h.inFlight -= 1;
          return verdict ?? true;
        },
        async refresh(address) {
          h.refreshes.push(address);
          const call = h.refreshes.length;
          await new Promise((resolve) => setTimeout(resolve, 0));
          const custom = options.onRefresh?.(call);
          return custom === undefined ? styledSnapshotFixture(address, guardAfter(call)) : custom;
        },
        stopped(address, stop, dropped) {
          h.stops.push({ address, stop, dropped });
        },
      });
    },
    guardAfter,
  };
  return h;
}

test("drainDirectKeyQueue sends one request at a time, oldest first, each bound to the freshest guard", async () => {
  const h = directKeyHarness({
    onPost(call, self) {
      // Keys pressed while request 1 is in flight wait their turn and coalesce.
      if (call === 1) self.type("t1", textKey("a"), textKey("b"), namedKey("tab"));
    },
  });
  h.type("t1", textKey("l"), textKey("s"), namedKey("enter"), { kind: "interrupt" }, textKey("x"));
  await h.drain();

  assert.equal(h.maxInFlight, 1, "never two requests in flight");
  assert.deepEqual(h.posts, [
    {
      address: "t1",
      action: {
        action: "send_text",
        text: "ls",
        policy: { kind: "only_if", expected_guard: h.guardAfter(0) },
      },
    },
    {
      address: "t1",
      action: { action: "send_keys", keys: ["enter"], expected_guard: h.guardAfter(1) },
    },
    { address: "t1", action: { action: "interrupt", timeout_ms: 5_000 } },
    {
      address: "t1",
      action: {
        action: "send_text",
        text: "xab",
        policy: { kind: "only_if", expected_guard: h.guardAfter(3) },
      },
    },
    {
      address: "t1",
      action: { action: "send_keys", keys: ["tab"], expected_guard: h.guardAfter(4) },
    },
  ]);
  assert.equal(h.refreshes.length, 5, "one snapshot after every action");
  assert.deepEqual(h.stops, []);
  assert.deepEqual(h.queue.current.pending, []);
});

test("drainDirectKeyQueue drops what is queued behind a failed, refused or unverifiable input", async () => {
  // The server refuses request 2: nothing typed after it is sent.
  const failed = directKeyHarness({ onPost: (call) => call !== 2 });
  failed.type("t1", namedKey("up"), namedKey("down"), namedKey("enter"), textKey("y"));
  await failed.drain();
  assert.equal(failed.posts.length, 2);
  assert.deepEqual(failed.stops, [{ address: "t1", stop: { kind: "send_failed" }, dropped: 2 }]);
  assert.deepEqual(failed.queue.current.pending, []);

  // PlainTextOnly cannot take an arrow key: it fails closed with its reason.
  const plainCaps = evaluateActionCapabilities(
    { kind: "operator" },
    false,
    {
      kind: "ready",
      address: "n252/t7",
      snapshot: plainTextSnapshotFixture("n252/t7"),
      capturedAtMs: 1_000,
    },
    "n252/t7",
  );
  const refused = directKeyHarness({ selected: "n252/t7", rendered: plainCaps });
  refused.type("n252/t7", namedKey("up"), textKey("x"));
  await refused.drain();
  assert.equal(refused.posts.length, 0);
  assert.equal(refused.stops.length, 1);
  assert.equal(refused.stops[0].stop.kind, "refused");
  assert.equal(refused.stops[0].dropped, 1);
  if (refused.stops[0].stop.kind === "refused") {
    assert.ok(refused.stops[0].stop.message.length > 0);
  }

  // No snapshot after an action means no guard for the next input.
  const blind = directKeyHarness({ onRefresh: () => null });
  blind.type("t1", namedKey("up"), namedKey("down"));
  await blind.drain();
  assert.equal(blind.posts.length, 1);
  assert.deepEqual(blind.stops, [{ address: "t1", stop: { kind: "refresh_failed" }, dropped: 1 }]);

  // The last input of a burst loses nothing when its refresh fails.
  const blindLast = directKeyHarness({ onRefresh: () => null });
  blindLast.type("t1", namedKey("up"));
  await blindLast.drain();
  assert.deepEqual(blindLast.stops, [
    { address: "t1", stop: { kind: "refresh_failed" }, dropped: 0 },
  ]);
});

test("drainDirectKeyQueue stops delivering after a reset in flight and never crosses agents", async () => {
  // Toggle-off (or unmount) while request 1 is in flight: the rest is gone.
  const toggled = directKeyHarness({
    onPost(call, self) {
      if (call === 1) self.reset();
    },
  });
  toggled.type("t1", namedKey("up"), namedKey("down"), textKey("x"));
  await toggled.drain();
  assert.equal(toggled.posts.length, 1);
  assert.deepEqual(toggled.stops, [], "a reset is not a failure");
  assert.deepEqual(toggled.queue.current.pending, []);

  // Agent switch while request 1 is in flight, before any reset ran: keys typed
  // for t1 are dropped, and keys typed for t2 afterwards go to t2 on the
  // rendered guard, not on t1's post-action snapshot.
  const switched = directKeyHarness({
    onPost(call, self) {
      if (call === 1) {
        self.selected = "t2";
        self.rendered = evaluateActionCapabilities(
          { kind: "operator" },
          false,
          {
            kind: "ready",
            address: "t2",
            snapshot: styledSnapshotFixture("t2", "0x2222222222222222"),
            capturedAtMs: 1_000,
          },
          "t2",
        );
      }
      if (call === 2) throw new Error("a key typed for t1 was sent after the switch");
    },
  });
  switched.type("t1", namedKey("up"), namedKey("enter"), textKey("y"));
  await switched.drain();
  assert.deepEqual(
    switched.posts.map((p) => p.address),
    ["t1"],
  );
  assert.deepEqual(switched.queue.current.pending, []);

  // Reset in flight, then new keys for the new agent: they drain as a new burst.
  const retyped = directKeyHarness({
    onPost(call, self) {
      if (call !== 1) return;
      self.reset();
      self.selected = "t2";
      self.rendered = evaluateActionCapabilities(
        { kind: "operator" },
        false,
        {
          kind: "ready",
          address: "t2",
          snapshot: styledSnapshotFixture("t2", "0x2222222222222222"),
          capturedAtMs: 1_000,
        },
        "t2",
      );
      self.type("t2", namedKey("down"));
    },
  });
  retyped.type("t1", namedKey("up"), namedKey("enter"));
  await retyped.drain();
  assert.deepEqual(retyped.posts, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["up"], expected_guard: retyped.guardAfter(0) },
    },
    {
      address: "t2",
      action: { action: "send_keys", keys: ["down"], expected_guard: "0x2222222222222222" },
    },
  ]);
  assert.deepEqual(retyped.stops, []);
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
  assert.match(handler, /decision\.kind === "exit"\) \{\s*setDirectKeyboard\(false\);/);
  assert.ok(!handler.includes("actionSubmitting"), "a request in flight no longer drops the key");
  assert.ok(handler.includes("enqueueDirectKey("), "keys are queued");

  // Agent switch, toggle-off and unmount all clear what is queued.
  assert.match(
    view,
    /directKeysRef\.current = resetDirectKeyQueue\(directKeysRef\.current\);\s*\},\s*\[selectedAddress, directKeyboard\],/,
  );

  // The viewport names its way out, to sighted and screen-reader users alike.
  assert.ok(panel.includes("Direct Keyboard active. Press Escape or Shift+Tab to leave."));
  assert.ok(panel.includes("id={directKeyboardHintId}"));
  assert.match(panel, /aria-describedby=\{\s*directKeyboard && !isReadOnly \? directKeyboardHintId : undefined\s*\}/);
  assert.ok(panel.includes("directToggleRef.current?.focus()"), "Escape hands focus to the toggle");
});
