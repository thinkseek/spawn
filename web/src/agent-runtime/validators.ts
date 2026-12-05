// Fail-closed validators and wire parsers for Agent Runtime payloads.

import {
  AFTER_KEY_CONTROL_RE,
  ASCII_CONTROL_OR_SPACE_RE,
  DEFAULT_QUEUE_LEASE_MS,
  MAX_AFTER_KEY_BYTES,
  MAX_QUEUE_KEY_BYTES,
  MAX_QUEUE_TEXT_BYTES,
  MAX_TERMINAL_ADDRESS_BYTES,
  SCREEN_GUARD_RE,
  TERMINAL_ADDRESS_FORBIDDEN_RE,
  UTF8_ENCODER,
} from "./constants.ts";
import type {
  AgentCarrier,
  AgentControlMode,
  AgentHealth,
  AgentLedgerSyncSummary,
  AgentObservabilitySummary,
  AgentQueueDispatchOutcome,
  AgentQueueDrainOutcome,
  AgentQueueItem,
  AgentQueueList,
  AgentQueueMode,
  AgentQueueReorderResult,
  AgentQueueStatus,
  AgentStatus,
  AgentsListResponse,
  CursorPos,
  DiscoveredTerminal,
  DiscoveryConfidence,
  EventFidelity,
  EventOrigin,
  ExitCause,
  FusedAgentEvent,
  FusedEventKind,
  FusedEventsReport,
  InFlightTool,
  InterruptOutcome,
  ObservabilitySource,
  ProcessNode,
  ProcessTreeTelemetry,
  ReadMode,
  SessionAttachment,
  SessionDiscoveryMethod,
  SessionDiscoveryStatus,
  SessionFileFormat,
  SnapshotFidelity,
  TerminalLiveState,
  TerminalOrigin,
  TerminalTelemetrySummary,
  TuiActionOutcome,
  TuiChoice,
  TuiSnapshot,
  UsageTotals,
  WaitReason,
} from "./types.ts";

/** Mirrors `TerminalAddress::parse` in `crates/spawn-core/src/tui.rs`
 * (fail-closed grammar: non-empty, <=2 `/`-separated segments, no leading/
 * trailing/double slash, no `.`/`..`, no control/whitespace or `?#%\\`, and
 * <=256 UTF-8 bytes). */
export function validateTerminalAddress(raw: string): boolean {
  if (
    raw.length === 0 ||
    new TextEncoder().encode(raw).length > MAX_TERMINAL_ADDRESS_BYTES ||
    raw.startsWith("/") ||
    raw.endsWith("/") ||
    raw.includes("//") ||
    ASCII_CONTROL_OR_SPACE_RE.test(raw) ||
    TERMINAL_ADDRESS_FORBIDDEN_RE.test(raw)
  ) {
    return false;
  }
  const segments = raw.split("/");
  if (segments.length > 2) return false;
  return segments.every((seg) => seg.length > 0 && seg !== "." && seg !== "..");
}

/** Validate `0x`-prefixed 1..16 hex digit ScreenGuard format. */
export function isValidScreenGuard(raw: string): boolean {
  return SCREEN_GUARD_RE.test(raw);
}
/** Mirrors `parse_agent_after_key_query` in `crates/spawn-cli/src/serve.rs`. */
export function validateAfterKey(raw: string): boolean {
  if (raw.length === 0 || AFTER_KEY_CONTROL_RE.test(raw)) {
    return false;
  }
  return UTF8_ENCODER.encode(raw).length <= MAX_AFTER_KEY_BYTES;
}
export function validateQueueItemId(id: number): boolean {
  return Number.isSafeInteger(id) && id > 0;
}

const QUEUE_TEXT_FORBIDDEN_CONTROL_RE = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/;

/** Mirrors `spawn_core::agent_queue::validate_queue_text`. */
export function validateQueueText(
  text: string,
  allowEmpty: boolean,
): { ok: true } | { ok: false; message: string } {
  if (!allowEmpty && text.trim().length === 0) {
    return { ok: false, message: "消息内容不能为空或纯空白" };
  }
  const byteLen = UTF8_ENCODER.encode(text).length;
  if (byteLen > MAX_QUEUE_TEXT_BYTES) {
    return {
      ok: false,
      message: `消息体不得超过 ${MAX_QUEUE_TEXT_BYTES} 字节（当前 ${byteLen} 字节）`,
    };
  }
  if (QUEUE_TEXT_FORBIDDEN_CONTROL_RE.test(text)) {
    return {
      ok: false,
      message: "消息中不能包含除 Tab/换行之外的控制字符",
    };
  }
  return { ok: true };
}

/** Mirrors `spawn_core::agent_queue::validate_queue_key`. */
export function validateQueueKey(
  key: string,
): { ok: true } | { ok: false; message: string } {
  if (key.length === 0) {
    return { ok: false, message: "幂等键不能为空" };
  }
  const byteLen = UTF8_ENCODER.encode(key).length;
  if (byteLen > MAX_QUEUE_KEY_BYTES) {
    return {
      ok: false,
      message: `幂等键不得超过 ${MAX_QUEUE_KEY_BYTES} 字节（当前 ${byteLen} 字节）`,
    };
  }
  if (AFTER_KEY_CONTROL_RE.test(key)) {
    return { ok: false, message: "幂等键不能包含控制字符" };
  }
  return { ok: true };
}

/** Generate a bounded idempotency key safe for `POST /api/agents/<addr>/queue`. */
export function generateQueueIdempotencyKey(prefix = "webq"): string {
  const safePrefix = prefix.replace(/[^a-zA-Z0-9_-]/g, "").slice(0, 16) || "webq";
  if (
    typeof globalThis.crypto !== "undefined" &&
    typeof globalThis.crypto.randomUUID === "function"
  ) {
    return `${safePrefix}-${globalThis.crypto.randomUUID()}`;
  }
  const ts = Date.now().toString(36);
  const rand = Math.floor(Math.random() * 0xffffffff)
    .toString(16)
    .padStart(8, "0");
  return `${safePrefix}-${ts}-${rand}`;
}
// ---------------------------------------------------------------------------
// Fail-Closed Wire Parsers
// ---------------------------------------------------------------------------

export type JsonObj = Record<string, unknown>;

function requireObject(value: unknown, label: string): JsonObj {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new Error(`expected object for ${label}`);
  }
  return value as JsonObj;
}

function requireString(obj: JsonObj, key: string, label: string): string {
  const val = obj[key];
  if (typeof val !== "string") {
    throw new Error(`expected string ${label}.${key}`);
  }
  return val;
}

function requireNonEmptyString(obj: JsonObj, key: string, label: string): string {
  const val = requireString(obj, key, label);
  if (val.length === 0) {
    throw new Error(`expected non-empty string ${label}.${key}`);
  }
  return val;
}

function requireOptionalString(obj: JsonObj, key: string, label: string): string | null {
  const val = obj[key];
  if (val === undefined || val === null) return null;
  if (typeof val !== "string") {
    throw new Error(`expected string|null ${label}.${key}`);
  }
  return val;
}

function requireNumber(obj: JsonObj, key: string, label: string): number {
  const val = obj[key];
  if (typeof val !== "number" || !Number.isFinite(val)) {
    throw new Error(`expected finite number ${label}.${key}`);
  }
  return val;
}

function requireOptionalNumber(obj: JsonObj, key: string, label: string): number | null {
  const val = obj[key];
  if (val === undefined || val === null) return null;
  if (typeof val !== "number" || !Number.isFinite(val)) {
    throw new Error(`expected number|null ${label}.${key}`);
  }
  return val;
}

function requireBoolean(obj: JsonObj, key: string, label: string): boolean {
  const val = obj[key];
  if (typeof val !== "boolean") {
    throw new Error(`expected boolean ${label}.${key}`);
  }
  return val;
}

function requireStringArray(obj: JsonObj, key: string, label: string): string[] {
  const val = obj[key];
  if (!Array.isArray(val)) {
    throw new Error(`expected array ${label}.${key}`);
  }
  for (let i = 0; i < val.length; i++) {
    if (typeof val[i] !== "string") {
      throw new Error(`expected string at ${label}.${key}[${i}]`);
    }
  }
  return val as string[];
}

function parseAgentStatus(value: unknown, label: string): AgentStatus {
  if (
    value === "idle" ||
    value === "working" ||
    value === "blocked" ||
    value === "unknown"
  ) {
    return value;
  }
  throw new Error(`unexpected AgentStatus at ${label}: ${String(value)}`);
}

function parseTerminalOrigin(value: unknown, label: string): TerminalOrigin {
  const obj = requireObject(value, label);
  const kind = requireString(obj, "kind", label);
  if (kind === "external") return { kind: "external" };
  if (kind === "spawn_managed") {
    return {
      kind: "spawn_managed",
      owner_session: requireString(obj, "owner_session", label),
      terminal_name: requireString(obj, "terminal_name", label),
      workspace: requireOptionalString(obj, "workspace", label),
    };
  }
  throw new Error(`unexpected TerminalOrigin kind at ${label}: ${kind}`);
}

export function parseAgentCarrier(value: unknown, label: string): AgentCarrier {
  const obj = requireObject(value, label);
  const kind = requireString(obj, "kind", label);
  if (kind === "herdr_terminal") {
    return { kind: "herdr_terminal" };
  }
  if (kind === "tmux_pane") {
    return {
      kind: "tmux_pane",
      socket: requireOptionalString(obj, "socket", label),
      pane_id: requireNonEmptyString(obj, "pane_id", label),
      target: requireOptionalString(obj, "target", label),
    };
  }
  if (kind === "t3_thread") {
    return {
      kind: "t3_thread",
      thread_id: requireNonEmptyString(obj, "thread_id", label),
      link: requireOptionalString(obj, "link", label),
    };
  }
  if (kind === "bare_process") {
    return {
      kind: "bare_process",
      start_id: requireOptionalString(obj, "start_id", label),
      entrypoint: requireOptionalString(obj, "entrypoint", label),
    };
  }
  if (kind === "container_process") {
    return {
      kind: "container_process",
      runtime: requireNonEmptyString(obj, "runtime", label),
      container: requireNonEmptyString(obj, "container", label),
    };
  }
  throw new Error(`unexpected AgentCarrier kind at ${label}: ${kind}`);
}

export function parseAgentControlMode(value: unknown, label: string): AgentControlMode {
  const obj = requireObject(value, label);
  const mode = requireString(obj, "mode", label);
  if (mode === "full_pty") {
    return { mode: "full_pty" };
  }
  if (mode === "observe_only") {
    return {
      mode: "observe_only",
      reason: requireOptionalString(obj, "reason", label),
    };
  }
  if (mode === "observe_with_ttyd") {
    return {
      mode: "observe_with_ttyd",
      target_kind: requireNonEmptyString(obj, "target_kind", label),
    };
  }
  throw new Error(`unexpected AgentControlMode at ${label}: ${mode}`);
}

/** Mirrors `validate_carrier_control_pair` in `crates/spawn-core/src/tui.rs`. */
export function validateCarrierControlPair(
  carrier: AgentCarrier,
  controlMode: AgentControlMode,
  label: string,
): void {
  if (carrier.kind === "herdr_terminal" && controlMode.mode === "full_pty") {
    return;
  }
  if (carrier.kind === "tmux_pane") {
    if (controlMode.mode === "observe_only") return;
    if (controlMode.mode === "observe_with_ttyd" && controlMode.target_kind === "tmux_attach") {
      return;
    }
    throw new Error(
      `incompatible AgentControlMode for tmux_pane at ${label}: ${JSON.stringify(controlMode)}`,
    );
  }
  if (
    (carrier.kind === "t3_thread" ||
      carrier.kind === "bare_process" ||
      carrier.kind === "container_process") &&
    controlMode.mode === "observe_only"
  ) {
    return;
  }
  throw new Error(
    `incompatible AgentCarrier (${carrier.kind}) and AgentControlMode (${controlMode.mode}) at ${label}`,
  );
}

export function terminalCarrier(t: Pick<DiscoveredTerminal, "carrier">): AgentCarrier {
  return t.carrier ?? { kind: "herdr_terminal" };
}

export function terminalControlMode(
  t: Pick<DiscoveredTerminal, "control_mode">,
): AgentControlMode {
  return t.control_mode ?? { mode: "full_pty" };
}

export function isFullPtyTerminal(t: Pick<DiscoveredTerminal, "control_mode">): boolean {
  return terminalControlMode(t).mode === "full_pty";
}

export function supportsLiveAttach(t: Pick<DiscoveredTerminal, "carrier">): boolean {
  const kind = terminalCarrier(t).kind;
  return kind === "herdr_terminal" || kind === "tmux_pane";
}

export function supportsInteractiveTtyd(
  t: Pick<DiscoveredTerminal, "control_mode">,
): boolean {
  return terminalControlMode(t).mode === "observe_with_ttyd";
}

export function isSafeHttpUrl(raw: string | null | undefined): raw is string {
  if (typeof raw !== "string" || raw.trim().length === 0) return false;
  try {
    const parsed = new URL(raw);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

function parseExitCause(value: unknown, label: string): ExitCause {
  const obj = requireObject(value, label);
  const kind = requireString(obj, "kind", label);
  if (kind === "code") {
    return { kind: "code", code: requireNumber(obj, "code", label) };
  }
  if (kind === "signal") {
    return { kind: "signal", signal: requireNumber(obj, "signal", label) };
  }
  if (kind === "lost") {
    return { kind: "lost", reason: requireOptionalString(obj, "reason", label) };
  }
  throw new Error(`unexpected ExitCause kind at ${label}: ${kind}`);
}

function parseTerminalLiveState(value: unknown, label: string): TerminalLiveState {
  const obj = requireObject(value, label);
  const st = requireString(obj, "state", label);
  if (st === "live") {
    return { state: "live", pid: requireOptionalNumber(obj, "pid", label) };
  }
  if (st === "exited") {
    return {
      state: "exited",
      cause: parseExitCause(obj.cause, `${label}.cause`),
    };
  }
  throw new Error(`unexpected TerminalLiveState at ${label}: ${st}`);
}

function parseLabels(value: unknown, label: string): Record<string, string> {
  const obj = requireObject(value, label);
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(obj)) {
    if (typeof v !== "string") {
      throw new Error(`expected string label at ${label}.${k}`);
    }
    out[k] = v;
  }
  return out;
}

function parseSessionFileFormat(value: unknown, label: string): SessionFileFormat {
  if (
    value === "claude_jsonl" ||
    value === "codex_rollout_jsonl" ||
    value === "agy_full_jsonl" ||
    value === "opencode_jsonl" ||
    value === "generic_jsonl"
  ) {
    return value;
  }
  throw new Error(`unexpected SessionFileFormat at ${label}: ${String(value)}`);
}

function parseSessionDiscoveryMethod(
  value: unknown,
  label: string,
): SessionDiscoveryMethod {
  if (
    value === "process_open_fd" ||
    value === "process_env_and_cwd" ||
    value === "driver_hint"
  ) {
    return value;
  }
  throw new Error(`unexpected SessionDiscoveryMethod at ${label}: ${String(value)}`);
}

function parseDiscoveryConfidence(value: unknown, label: string): DiscoveryConfidence {
  if (
    value === "exact_fd" ||
    value === "matched_metadata" ||
    value === "heuristic_recent"
  ) {
    return value;
  }
  throw new Error(`unexpected DiscoveryConfidence at ${label}: ${String(value)}`);
}

function parseSessionAttachment(value: unknown, label: string): SessionAttachment {
  const obj = requireObject(value, label);
  return {
    path: requireString(obj, "path", label),
    format: parseSessionFileFormat(obj.format, `${label}.format`),
    method: parseSessionDiscoveryMethod(obj.method, `${label}.method`),
    confidence: parseDiscoveryConfidence(obj.confidence, `${label}.confidence`),
    native_session_id: requireOptionalString(obj, "native_session_id", label),
    cwd: requireOptionalString(obj, "cwd", label),
  };
}

function parseSessionDiscoveryStatus(
  value: unknown,
  label: string,
): SessionDiscoveryStatus {
  const obj = requireObject(value, label);
  const status = requireString(obj, "status", label);
  if (status === "attached") {
    return {
      status: "attached",
      method: parseSessionDiscoveryMethod(obj.method, `${label}.method`),
      confidence: parseDiscoveryConfidence(obj.confidence, `${label}.confidence`),
    };
  }
  if (status === "no_live_pid" || status === "remote_terminal_unscanned") {
    return { status };
  }
  if (status === "no_matching_session_file") {
    return {
      status: "no_matching_session_file",
      scanned_roots: requireNumber(obj, "scanned_roots", label),
    };
  }
  if (status === "read_failed") {
    return {
      status: "read_failed",
      reason: requireString(obj, "reason", label),
    };
  }
  throw new Error(`unexpected SessionDiscoveryStatus at ${label}: ${status}`);
}

function parseTerminalTelemetrySummary(
  value: unknown,
  label: string,
): TerminalTelemetrySummary {
  const obj = requireObject(value, label);
  return {
    process_count: requireNumber(obj, "process_count", label),
    child_count: requireNumber(obj, "child_count", label),
    total_rss_kib: requireNumber(obj, "total_rss_kib", label),
    active_command: requireOptionalString(obj, "active_command", label),
    discovery_status: parseSessionDiscoveryStatus(
      obj.discovery_status,
      `${label}.discovery_status`,
    ),
    session_bytes: requireOptionalNumber(obj, "session_bytes", label),
    session_mtime_ms: requireOptionalNumber(obj, "session_mtime_ms", label),
  };
}

function parseDiscoveredTerminal(value: unknown, label: string): DiscoveredTerminal {
  const obj = requireObject(value, label);
  const address = requireString(obj, "address", label);
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address at ${label}: ${address}`);
  }
  const carrier: AgentCarrier =
    obj.carrier !== undefined && obj.carrier !== null
      ? parseAgentCarrier(obj.carrier, `${label}.carrier`)
      : { kind: "herdr_terminal" };
  const controlMode: AgentControlMode =
    obj.control_mode !== undefined && obj.control_mode !== null
      ? parseAgentControlMode(obj.control_mode, `${label}.control_mode`)
      : { mode: "full_pty" };
  validateCarrierControlPair(carrier, controlMode, label);
  const parsed: DiscoveredTerminal = {
    address,
    machine: requireOptionalString(obj, "machine", label),
    name: requireOptionalString(obj, "name", label),
    origin: parseTerminalOrigin(obj.origin, `${label}.origin`),
    carrier,
    control_mode: controlMode,
    state: parseTerminalLiveState(obj.state, `${label}.state`),
    cwd: requireString(obj, "cwd", label),
    title: requireString(obj, "title", label),
    argv: requireStringArray(obj, "argv", label),
    labels: parseLabels(obj.labels, `${label}.labels`),
    cols: requireNumber(obj, "cols", label),
    rows: requireNumber(obj, "rows", label),
    agent: requireOptionalString(obj, "agent", label),
    agent_status: parseAgentStatus(obj.agent_status, `${label}.agent_status`),
    turn: requireNumber(obj, "turn", label),
    keep: requireBoolean(obj, "keep", label),
  };
  if (obj.session !== undefined && obj.session !== null) {
    parsed.session = parseSessionAttachment(obj.session, `${label}.session`);
  }
  if (obj.telemetry !== undefined && obj.telemetry !== null) {
    parsed.telemetry = parseTerminalTelemetrySummary(
      obj.telemetry,
      `${label}.telemetry`,
    );
  }
  return parsed;
}

/** Parse `{ agents, count }` returned by `GET /api/agents`. */
export function parseAgentsListResponse(raw: unknown): AgentsListResponse {
  const obj = requireObject(raw, "AgentsListResponse");
  if (!Array.isArray(obj.agents)) {
    throw new Error("expected array AgentsListResponse.agents");
  }
  const agents = obj.agents.map((entry, idx) =>
    parseDiscoveredTerminal(entry, `agents[${idx}]`),
  );
  const count = requireNumber(obj, "count", "AgentsListResponse");
  return { agents, count };
}

function parseReadMode(value: unknown, label: string): ReadMode {
  const obj = requireObject(value, label);
  const mode = requireString(obj, "mode", label);
  if (mode === "screen" || mode === "history" || mode === "stitched") {
    return { mode };
  }
  if (mode === "other") {
    return { mode: "other", detail: requireString(obj, "detail", label) };
  }
  throw new Error(`unexpected ReadMode at ${label}: ${mode}`);
}

function parseCursorPos(value: unknown, label: string): CursorPos | null {
  if (value === undefined || value === null) return null;
  const obj = requireObject(value, label);
  return {
    row: requireNumber(obj, "row", label),
    col: requireNumber(obj, "col", label),
  };
}

function parseSnapshotFidelity(value: unknown, label: string): SnapshotFidelity {
  const obj = requireObject(value, label);
  const kind = requireString(obj, "fidelity", label);
  if (kind === "styled_vt") {
    return {
      fidelity: "styled_vt",
      cursor: parseCursorPos(obj.cursor, `${label}.cursor`),
      alt_screen: requireBoolean(obj, "alt_screen", label),
      styled_lines: requireStringArray(obj, "styled_lines", label),
    };
  }
  if (kind === "plain_text_only") {
    return {
      fidelity: "plain_text_only",
      read_mode: parseReadMode(obj.read_mode, `${label}.read_mode`),
      complete: requireBoolean(obj, "complete", label),
      why: requireOptionalString(obj, "why", label),
    };
  }
  throw new Error(`unexpected SnapshotFidelity at ${label}: ${kind}`);
}

function parseTuiChoice(value: unknown, label: string): TuiChoice {
  const obj = requireObject(value, label);
  return {
    index: requireOptionalNumber(obj, "index", label),
    label: requireString(obj, "label", label),
    selected: requireBoolean(obj, "selected", label),
    line_index: requireNumber(obj, "line_index", label),
  };
}

/** Parse `TuiSnapshot` returned by `GET /api/agents/<addr>/snapshot`. */
export function parseTuiSnapshot(raw: unknown): TuiSnapshot {
  const obj = requireObject(raw, "TuiSnapshot");
  const address = requireString(obj, "address", "TuiSnapshot");
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid TuiSnapshot.address: ${address}`);
  }
  const guard = requireString(obj, "guard", "TuiSnapshot");
  if (!isValidScreenGuard(guard)) {
    throw new Error(`invalid TuiSnapshot.guard: ${guard}`);
  }
  if (!Array.isArray(obj.choices)) {
    throw new Error("expected array TuiSnapshot.choices");
  }
  return {
    address,
    cols: requireNumber(obj, "cols", "TuiSnapshot"),
    rows: requireNumber(obj, "rows", "TuiSnapshot"),
    live_state: parseTerminalLiveState(obj.live_state, "TuiSnapshot.live_state"),
    title: requireOptionalString(obj, "title", "TuiSnapshot"),
    fidelity: parseSnapshotFidelity(obj.fidelity, "TuiSnapshot.fidelity"),
    plain_lines: requireStringArray(obj, "plain_lines", "TuiSnapshot"),
    agent: requireOptionalString(obj, "agent", "TuiSnapshot"),
    agent_status: parseAgentStatus(obj.agent_status, "TuiSnapshot.agent_status"),
    rule: requireOptionalString(obj, "rule", "TuiSnapshot"),
    blocker_visible: requireBoolean(obj, "blocker_visible", "TuiSnapshot"),
    choices: obj.choices.map((entry, idx) =>
      parseTuiChoice(entry, `TuiSnapshot.choices[${idx}]`),
    ),
    guard,
  };
}

function parseInterruptOutcome(value: unknown, label: string): InterruptOutcome {
  const obj = requireObject(value, label);
  const outcome = requireString(obj, "outcome", label);
  if (
    outcome === "stopped" ||
    outcome === "exited" ||
    outcome === "still_working" ||
    outcome === "unreported"
  ) {
    return { outcome };
  }
  if (outcome === "other") {
    return { outcome: "other", raw: requireString(obj, "raw", label) };
  }
  throw new Error(`unexpected InterruptOutcome at ${label}: ${outcome}`);
}

function parseWaitReason(value: unknown, label: string): WaitReason {
  const obj = requireObject(value, label);
  const kind = requireString(obj, "kind", label);
  if (
    kind === "status" ||
    kind === "output" ||
    kind === "timeout" ||
    kind === "not_started" ||
    kind === "children"
  ) {
    return { kind };
  }
  if (kind === "exit") {
    return { kind: "exit", cause: parseExitCause(obj.cause, `${label}.cause`) };
  }
  if (kind === "message") {
    return { kind: "message", from: requireOptionalString(obj, "from", label) };
  }
  if (kind === "other") {
    return {
      kind: "other",
      raw: requireString(obj, "raw", label),
      ended: requireBoolean(obj, "ended", label),
    };
  }
  throw new Error(`unexpected WaitReason at ${label}: ${kind}`);
}

/** Parse `TuiActionOutcome` returned by `POST /api/agents/<addr>/action`. */
export function parseTuiActionOutcome(raw: unknown): TuiActionOutcome {
  const obj = requireObject(raw, "TuiActionOutcome");
  const kind = requireString(obj, "outcome_kind", "TuiActionOutcome");
  if (kind === "text_sent") {
    const startedRaw = obj.started;
    if (startedRaw !== undefined && startedRaw !== null && typeof startedRaw !== "boolean") {
      throw new Error("expected boolean|null TuiActionOutcome.started");
    }
    return {
      outcome_kind: "text_sent",
      status: requireOptionalString(obj, "status", "TuiActionOutcome"),
      turn: requireNumber(obj, "turn", "TuiActionOutcome"),
      started: startedRaw ?? null,
    };
  }
  if (kind === "keys_sent") {
    return {
      outcome_kind: "keys_sent",
      status: requireOptionalString(obj, "status", "TuiActionOutcome"),
      turn: requireNumber(obj, "turn", "TuiActionOutcome"),
    };
  }
  if (kind === "interrupted") {
    return {
      outcome_kind: "interrupted",
      outcome: parseInterruptOutcome(obj.outcome, "TuiActionOutcome.outcome"),
      key_sent: requireOptionalString(obj, "key_sent", "TuiActionOutcome"),
    };
  }
  if (kind === "waited") {
    return {
      outcome_kind: "waited",
      terminal: requireString(obj, "terminal", "TuiActionOutcome"),
      reason: parseWaitReason(obj.reason, "TuiActionOutcome.reason"),
      status: requireOptionalString(obj, "status", "TuiActionOutcome"),
      turn: requireNumber(obj, "turn", "TuiActionOutcome"),
    };
  }
  throw new Error(`unexpected TuiActionOutcome kind: ${kind}`);
}

function parseEventOrigin(value: unknown, label: string): EventOrigin {
  if (
    value === "herdr_pty" ||
    value === "native_session" ||
    value === "spawn_control"
  ) {
    return value;
  }
  throw new Error(`unexpected EventOrigin at ${label}: ${String(value)}`);
}

function parseEventFidelity(value: unknown, label: string): EventFidelity {
  if (
    value === "screen_only" ||
    value === "control_only" ||
    value === "session_enriched"
  ) {
    return value;
  }
  throw new Error(`unexpected EventFidelity at ${label}: ${String(value)}`);
}

function parseObservabilitySource(
  value: unknown,
  label: string,
): ObservabilitySource {
  if (
    value === "herdr_pty" ||
    value === "native_session" ||
    value === "spawn_control" ||
    value === "proc_tree" ||
    value === "osc7501"
  ) {
    return value;
  }
  throw new Error(`unexpected ObservabilitySource at ${label}: ${String(value)}`);
}

function parseProcessNode(value: unknown, label: string): ProcessNode {
  const obj = requireObject(value, label);
  return {
    pid: requireNumber(obj, "pid", label),
    ppid: requireNumber(obj, "ppid", label),
    comm: requireString(obj, "comm", label),
    state: requireString(obj, "state", label),
    rss_kib: requireNumber(obj, "rss_kib", label),
    command: requireString(obj, "command", label),
  };
}

function parseProcessTreeTelemetry(
  value: unknown,
  label: string,
): ProcessTreeTelemetry {
  const obj = requireObject(value, label);
  const rawProcesses = obj.processes ?? [];
  if (!Array.isArray(rawProcesses)) {
    throw new Error(`expected array at ${label}.processes`);
  }
  return {
    leader_pid: requireNumber(obj, "leader_pid", label),
    process_count: requireNumber(obj, "process_count", label),
    child_count: requireNumber(obj, "child_count", label),
    total_rss_kib: requireNumber(obj, "total_rss_kib", label),
    active_leaf_command: requireOptionalString(obj, "active_leaf_command", label),
    processes: rawProcesses.map((entry, idx) =>
      parseProcessNode(entry, `${label}.processes[${idx}]`),
    ),
  };
}

function parseInFlightTool(value: unknown, label: string): InFlightTool {
  const obj = requireObject(value, label);
  return {
    tool_call_id: requireOptionalString(obj, "tool_call_id", label),
    tool_name: requireString(obj, "tool_name", label),
    summary: requireString(obj, "summary", label),
    started_at_ms: requireOptionalNumber(obj, "started_at_ms", label),
  };
}

function parseUsageTotals(value: unknown, label: string): UsageTotals {
  const obj = requireObject(value, label);
  return {
    last_model: requireOptionalString(obj, "last_model", label),
    input_tokens: requireNumber(obj, "input_tokens", label),
    output_tokens: requireNumber(obj, "output_tokens", label),
    cache_read_tokens: requireNumber(obj, "cache_read_tokens", label),
    cache_write_tokens: requireNumber(obj, "cache_write_tokens", label),
  };
}

function parseAgentHealth(value: unknown, label: string): AgentHealth {
  const obj = requireObject(value, label);
  const health = requireString(obj, "health", label);
  if (health === "healthy" || health === "busy" || health === "exited") {
    return { health };
  }
  if (health === "blocked") {
    return { health: "blocked", rule: requireString(obj, "rule", label) };
  }
  if (health === "stalled") {
    return { health: "stalled", silent_ms: requireNumber(obj, "silent_ms", label) };
  }
  if (health === "erroring") {
    return {
      health: "erroring",
      error_count: requireNumber(obj, "error_count", label),
    };
  }
  if (health === "degraded") {
    return { health: "degraded", reason: requireString(obj, "reason", label) };
  }
  throw new Error(`unexpected AgentHealth at ${label}: ${health}`);
}

function parseObservabilitySummary(
  value: unknown,
  label: string,
): AgentObservabilitySummary {
  const obj = requireObject(value, label);
  if (!Array.isArray(obj.sources_observed)) {
    throw new Error(`expected array at ${label}.sources_observed`);
  }
  const rawTools = obj.in_flight_tools ?? [];
  if (!Array.isArray(rawTools)) {
    throw new Error(`expected array at ${label}.in_flight_tools`);
  }
  return {
    health: parseAgentHealth(obj.health, `${label}.health`),
    discovery_status: parseSessionDiscoveryStatus(
      obj.discovery_status,
      `${label}.discovery_status`,
    ),
    sources_observed: obj.sources_observed.map((entry, idx) =>
      parseObservabilitySource(entry, `${label}.sources_observed[${idx}]`),
    ),
    turn_count: requireNumber(obj, "turn_count", label),
    tool_call_count: requireNumber(obj, "tool_call_count", label),
    tool_error_count: requireNumber(obj, "tool_error_count", label),
    error_count: requireNumber(obj, "error_count", label),
    blocked_count: requireNumber(obj, "blocked_count", label),
    in_flight_tools: rawTools.map((entry, idx) =>
      parseInFlightTool(entry, `${label}.in_flight_tools[${idx}]`),
    ),
    usage_totals: parseUsageTotals(obj.usage_totals, `${label}.usage_totals`),
    first_event_at_ms: requireOptionalNumber(obj, "first_event_at_ms", label),
    last_event_at_ms: requireOptionalNumber(obj, "last_event_at_ms", label),
    last_tool_name: requireOptionalString(obj, "last_tool_name", label),
    last_error: requireOptionalString(obj, "last_error", label),
  };
}

function parseFusedEventKind(value: unknown, label: string): FusedEventKind {
  const obj = requireObject(value, label);
  const kind = requireString(obj, "kind", label);
  switch (kind) {
    case "session_meta":
      return {
        kind,
        engine: requireOptionalString(obj, "engine", label),
        cli_version: requireOptionalString(obj, "cli_version", label),
        cwd: requireOptionalString(obj, "cwd", label),
        model: requireOptionalString(obj, "model", label),
      };
    case "turn_started":
      return {
        kind,
        turn_id: requireOptionalString(obj, "turn_id", label),
      };
    case "turn_completed":
      return {
        kind,
        turn_id: requireOptionalString(obj, "turn_id", label),
        duration_ms: requireOptionalNumber(obj, "duration_ms", label),
        error: requireOptionalString(obj, "error", label),
      };
    case "user_input":
      return { kind, summary: requireString(obj, "summary", label) };
    case "thinking":
      return {
        kind,
        summary: requireString(obj, "summary", label),
        duration_ms: requireOptionalNumber(obj, "duration_ms", label),
      };
    case "assistant_message":
      return { kind, summary: requireString(obj, "summary", label) };
    case "tool_started":
      return {
        kind,
        tool_call_id: requireOptionalString(obj, "tool_call_id", label),
        tool_name: requireString(obj, "tool_name", label),
        summary: requireString(obj, "summary", label),
      };
    case "tool_completed":
      return {
        kind,
        tool_call_id: requireOptionalString(obj, "tool_call_id", label),
        tool_name: requireString(obj, "tool_name", label),
        ok: requireBoolean(obj, "ok", label),
        duration_ms: requireOptionalNumber(obj, "duration_ms", label),
        summary: requireString(obj, "summary", label),
      };
    case "usage_recorded": {
      const cumRaw = obj.cumulative;
      if (cumRaw !== undefined && typeof cumRaw !== "boolean") {
        throw new Error(`expected boolean at ${label}.cumulative`);
      }
      return {
        kind,
        model: requireOptionalString(obj, "model", label),
        input_tokens: requireNumber(obj, "input_tokens", label),
        output_tokens: requireNumber(obj, "output_tokens", label),
        cache_read_tokens: requireNumber(obj, "cache_read_tokens", label),
        cache_write_tokens: requireNumber(obj, "cache_write_tokens", label),
        cumulative: cumRaw ?? false,
      };
    }
    case "prompt_blocked":
      return {
        kind,
        rule: requireString(obj, "rule", label),
        choices_count: requireNumber(obj, "choices_count", label),
      };
    case "process_state":
      return {
        kind,
        status: requireString(obj, "status", label),
        rule: requireOptionalString(obj, "rule", label),
      };
    case "error_observed":
      return { kind, message: requireString(obj, "message", label) };
    default:
      throw new Error(`unexpected FusedEventKind at ${label}: ${kind}`);
  }
}

function parseFusedAgentEvent(value: unknown, label: string): FusedAgentEvent {
  const obj = requireObject(value, label);
  if (!Array.isArray(obj.origins)) {
    throw new Error(`expected array at ${label}.origins`);
  }
  return {
    canonical_key: requireString(obj, "canonical_key", label),
    timestamp_ms: requireOptionalNumber(obj, "timestamp_ms", label),
    fidelity: parseEventFidelity(obj.fidelity, `${label}.fidelity`),
    origins: obj.origins.map((entry, idx) =>
      parseEventOrigin(entry, `${label}.origins[${idx}]`),
    ),
    kind: parseFusedEventKind(obj.kind, `${label}.kind`),
    session_id: requireOptionalString(obj, "session_id", label),
    terminal_address: requireOptionalString(obj, "terminal_address", label),
  };
}

/** Parse `FusedEventsReport` returned by `GET /api/agents/<addr>/events`. */
export function parseFusedEventsReport(raw: unknown): FusedEventsReport {
  const obj = requireObject(raw, "FusedEventsReport");
  const address = requireString(obj, "address", "FusedEventsReport");
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid FusedEventsReport.address: ${address}`);
  }
  if (!Array.isArray(obj.events)) {
    throw new Error("expected array FusedEventsReport.events");
  }
  const cursorResetRaw = obj.cursor_reset;
  if (cursorResetRaw !== undefined && typeof cursorResetRaw !== "boolean") {
    throw new Error("expected boolean FusedEventsReport.cursor_reset");
  }
  return {
    address,
    engine: requireOptionalString(obj, "engine", "FusedEventsReport"),
    session:
      obj.session === undefined || obj.session === null
        ? null
        : parseSessionAttachment(obj.session, "FusedEventsReport.session"),
    fidelity: parseEventFidelity(obj.fidelity, "FusedEventsReport.fidelity"),
    summary: parseObservabilitySummary(obj.summary, "FusedEventsReport.summary"),
    process_tree:
      obj.process_tree === undefined || obj.process_tree === null
        ? null
        : parseProcessTreeTelemetry(
            obj.process_tree,
            "FusedEventsReport.process_tree",
          ),
    latest_key: requireOptionalString(obj, "latest_key", "FusedEventsReport"),
    cursor_reset: cursorResetRaw ?? false,
    count: requireNumber(obj, "count", "FusedEventsReport"),
    truncated: requireBoolean(obj, "truncated", "FusedEventsReport"),
    events: obj.events.map((entry, idx) =>
      parseFusedAgentEvent(entry, `FusedEventsReport.events[${idx}]`),
    ),
  };
}

function parseAgentQueueMode(value: unknown, label: string): AgentQueueMode {
  if (
    value === "auto" ||
    value === "steer" ||
    value === "queue" ||
    value === "interrupt"
  ) {
    return value;
  }
  throw new Error(`unexpected AgentQueueMode at ${label}: ${String(value)}`);
}

function parseAgentQueueStatus(value: unknown, label: string): AgentQueueStatus {
  if (
    value === "queued" ||
    value === "delivering" ||
    value === "delivered" ||
    value === "cancelled" ||
    value === "failed"
  ) {
    return value;
  }
  throw new Error(`unexpected AgentQueueStatus at ${label}: ${String(value)}`);
}

/** Parse `AgentQueueItem` returned by `/api/agents/<addr>/queue*`. */
export function parseAgentQueueItem(
  raw: unknown,
  label = "AgentQueueItem",
): AgentQueueItem {
  const obj = requireObject(raw, label);
  const terminalAddress = requireString(obj, "terminal_address", label);
  if (!validateTerminalAddress(terminalAddress)) {
    throw new Error(`invalid ${label}.terminal_address: ${terminalAddress}`);
  }
  const leaseRaw = obj.lease_ms;
  let leaseMs = DEFAULT_QUEUE_LEASE_MS;
  if (leaseRaw !== undefined && leaseRaw !== null) {
    if (typeof leaseRaw !== "number" || !Number.isFinite(leaseRaw)) {
      throw new Error(`expected finite number ${label}.lease_ms`);
    }
    leaseMs = leaseRaw;
  }
  return {
    id: requireNumber(obj, "id", label),
    terminal_address: terminalAddress,
    agent_id: requireString(obj, "agent_id", label),
    session_id: requireString(obj, "session_id", label),
    managed_session_id: requireOptionalString(obj, "managed_session_id", label),
    idempotency_key: requireString(obj, "idempotency_key", label),
    mode: parseAgentQueueMode(obj.mode, `${label}.mode`),
    text: requireString(obj, "text", label),
    position: requireNumber(obj, "position", label),
    status: parseAgentQueueStatus(obj.status, `${label}.status`),
    principal: requireString(obj, "principal", label),
    revision: requireNumber(obj, "revision", label),
    error: requireOptionalString(obj, "error", label),
    created_at_ms: requireNumber(obj, "created_at_ms", label),
    updated_at_ms: requireNumber(obj, "updated_at_ms", label),
    claimed_at_ms: requireOptionalNumber(obj, "claimed_at_ms", label),
    lease_ms: leaseMs,
    delivered_at_ms: requireOptionalNumber(obj, "delivered_at_ms", label),
  };
}

/** Parse `AgentQueueList` returned by `GET /api/agents/<addr>/queue`. */
export function parseAgentQueueList(raw: unknown): AgentQueueList {
  const obj = requireObject(raw, "AgentQueueList");
  const address = requireString(obj, "address", "AgentQueueList");
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid AgentQueueList.address: ${address}`);
  }
  if (!Array.isArray(obj.items)) {
    throw new Error("expected array AgentQueueList.items");
  }
  return {
    address,
    count: requireNumber(obj, "count", "AgentQueueList"),
    queued_count: requireNumber(obj, "queued_count", "AgentQueueList"),
    items: obj.items.map((entry, idx) =>
      parseAgentQueueItem(entry, `AgentQueueList.items[${idx}]`),
    ),
  };
}

/** Parse `{ item }` returned by `PATCH`/`DELETE`/`POST .../requeue` on `/api/agents/<addr>/queue/<id>`. */
export function parseAgentQueueItemEnvelope(raw: unknown): AgentQueueItem {
  const obj = requireObject(raw, "AgentQueueItemEnvelope");
  return parseAgentQueueItem(obj.item, "AgentQueueItemEnvelope.item");
}

/** Parse `{ item, items }` returned by `POST /api/agents/<addr>/queue/<id>/reorder`. */
export function parseAgentQueueReorderResult(raw: unknown): AgentQueueReorderResult {
  const obj = requireObject(raw, "AgentQueueReorderResult");
  if (!Array.isArray(obj.items)) {
    throw new Error("expected array AgentQueueReorderResult.items");
  }
  return {
    item: parseAgentQueueItem(obj.item, "AgentQueueReorderResult.item"),
    items: obj.items.map((entry, idx) =>
      parseAgentQueueItem(entry, `AgentQueueReorderResult.items[${idx}]`),
    ),
  };
}

/** Parse `AgentQueueDispatchOutcome` returned by `POST .../queue` or `POST .../promote`. */
export function parseAgentQueueDispatchOutcome(raw: unknown): AgentQueueDispatchOutcome {
  const obj = requireObject(raw, "AgentQueueDispatchOutcome");
  return {
    item: parseAgentQueueItem(obj.item, "AgentQueueDispatchOutcome.item"),
    replayed: requireBoolean(obj, "replayed", "AgentQueueDispatchOutcome"),
    dispatched: requireBoolean(obj, "dispatched", "AgentQueueDispatchOutcome"),
    delivery:
      obj.delivery === undefined || obj.delivery === null
        ? null
        : parseTuiActionOutcome(obj.delivery),
    interrupt:
      obj.interrupt === undefined || obj.interrupt === null
        ? null
        : parseTuiActionOutcome(obj.interrupt),
  };
}

/** Parse `AgentQueueDrainOutcome` returned by `POST /api/agents/<addr>/queue/drain`. */
export function parseAgentQueueDrainOutcome(raw: unknown): AgentQueueDrainOutcome {
  const obj = requireObject(raw, "AgentQueueDrainOutcome");
  return {
    drained: requireBoolean(obj, "drained", "AgentQueueDrainOutcome"),
    reason: requireOptionalString(obj, "reason", "AgentQueueDrainOutcome"),
    item:
      obj.item === undefined || obj.item === null
        ? null
        : parseAgentQueueItem(obj.item, "AgentQueueDrainOutcome.item"),
    delivery:
      obj.delivery === undefined || obj.delivery === null
        ? null
        : parseTuiActionOutcome(obj.delivery),
  };
}

/** Parse `AgentLedgerSyncSummary` returned by `POST /api/agents/<addr>/events/sync`. */
export function parseAgentLedgerSyncSummary(raw: unknown): AgentLedgerSyncSummary {
  const obj = requireObject(raw, "AgentLedgerSyncSummary");
  const address = requireString(obj, "address", "AgentLedgerSyncSummary");
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid AgentLedgerSyncSummary.address: ${address}`);
  }
  return {
    address,
    agent_id: requireString(obj, "agent_id", "AgentLedgerSyncSummary"),
    session_id: requireString(obj, "session_id", "AgentLedgerSyncSummary"),
    fidelity: parseEventFidelity(obj.fidelity, "AgentLedgerSyncSummary.fidelity"),
    received: requireNumber(obj, "received", "AgentLedgerSyncSummary"),
    inserted: requireNumber(obj, "inserted", "AgentLedgerSyncSummary"),
    deduplicated: requireNumber(obj, "deduplicated", "AgentLedgerSyncSummary"),
    latest_key: requireOptionalString(obj, "latest_key", "AgentLedgerSyncSummary"),
    latest_event_id: requireOptionalNumber(obj, "latest_event_id", "AgentLedgerSyncSummary"),
  };
}
