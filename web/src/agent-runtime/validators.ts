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

export function validateTerminalAddress(raw: string): boolean {
  if (
    !raw ||
    UTF8_ENCODER.encode(raw).length > MAX_TERMINAL_ADDRESS_BYTES ||
    raw.startsWith("/") ||
    raw.endsWith("/") ||
    raw.includes("//") ||
    ASCII_CONTROL_OR_SPACE_RE.test(raw) ||
    TERMINAL_ADDRESS_FORBIDDEN_RE.test(raw)
  )
    return false;
  const segs = raw.split("/");
  return segs.length <= 2 && segs.every((s) => s.length > 0 && s !== "." && s !== "..");
}

export const isValidScreenGuard = (raw: string): boolean => SCREEN_GUARD_RE.test(raw);
export const validateAfterKey = (raw: string): boolean =>
  raw.length > 0 &&
  !AFTER_KEY_CONTROL_RE.test(raw) &&
  UTF8_ENCODER.encode(raw).length <= MAX_AFTER_KEY_BYTES;
export const validateQueueItemId = (id: number): boolean => Number.isSafeInteger(id) && id > 0;

const QUEUE_TEXT_FORBIDDEN_CONTROL_RE = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/;

export function validateQueueText(
  text: string,
  allowEmpty: boolean,
): { ok: true } | { ok: false; message: string } {
  if (!allowEmpty && text.trim().length === 0)
    return { ok: false, message: "消息内容不能为空或纯空白" };
  const byteLen = UTF8_ENCODER.encode(text).length;
  if (byteLen > MAX_QUEUE_TEXT_BYTES) {
    return {
      ok: false,
      message: `消息体不得超过 ${MAX_QUEUE_TEXT_BYTES} 字节（当前 ${byteLen} 字节）`,
    };
  }
  if (QUEUE_TEXT_FORBIDDEN_CONTROL_RE.test(text)) {
    return { ok: false, message: "消息中不能包含除 Tab/换行之外的控制字符" };
  }
  return { ok: true };
}

export function validateQueueKey(key: string): { ok: true } | { ok: false; message: string } {
  if (key.length === 0) return { ok: false, message: "幂等键不能为空" };
  const byteLen = UTF8_ENCODER.encode(key).length;
  if (byteLen > MAX_QUEUE_KEY_BYTES) {
    return {
      ok: false,
      message: `幂等键不得超过 ${MAX_QUEUE_KEY_BYTES} 字节（当前 ${byteLen} 字节）`,
    };
  }
  if (AFTER_KEY_CONTROL_RE.test(key)) return { ok: false, message: "幂等键不能包含控制字符" };
  return { ok: true };
}

export function generateQueueIdempotencyKey(prefix = "webq"): string {
  const safe = prefix.replace(/[^a-zA-Z0-9_-]/g, "").slice(0, 16) || "webq";
  if (typeof globalThis.crypto?.randomUUID === "function")
    return `${safe}-${globalThis.crypto.randomUUID()}`;
  return `${safe}-${Date.now().toString(36)}-${Math.floor(Math.random() * 0xffffffff)
    .toString(16)
    .padStart(8, "0")}`;
}

export type JsonObj = Record<string, unknown>;

function reqObj(v: unknown, label: string): JsonObj {
  if (v === null || typeof v !== "object" || Array.isArray(v))
    throw new Error(`expected object for ${label}`);
  return v as JsonObj;
}

const oneOf =
  <const T extends readonly string[]>(name: string, vals: T) =>
  (v: unknown, label: string): T[number] => {
    if (typeof v === "string" && (vals as readonly string[]).includes(v)) return v as T[number];
    throw new Error(`unexpected ${name} at ${label}: ${String(v)}`);
  };

function R(v: unknown, label: string) {
  const o = reqObj(v, label);
  const str = (k: string): string => {
    if (typeof o[k] !== "string") throw new Error(`expected string ${label}.${k}`);
    return o[k] as string;
  };
  const optStr = (k: string): string | null => {
    const val = o[k];
    if (val === undefined || val === null) return null;
    if (typeof val !== "string") throw new Error(`expected string|null ${label}.${k}`);
    return val;
  };
  const num = (k: string): number => {
    const val = o[k];
    if (typeof val !== "number" || !Number.isFinite(val))
      throw new Error(`expected finite number ${label}.${k}`);
    return val;
  };
  const optNum = (k: string): number | null => {
    const val = o[k];
    if (val === undefined || val === null) return null;
    if (typeof val !== "number" || !Number.isFinite(val))
      throw new Error(`expected number|null ${label}.${k}`);
    return val;
  };
  const bool = (k: string): boolean => {
    if (typeof o[k] !== "boolean") throw new Error(`expected boolean ${label}.${k}`);
    return o[k] as boolean;
  };
  const strArr = (k: string): string[] => {
    const val = o[k];
    if (!Array.isArray(val)) throw new Error(`expected array ${label}.${k}`);
    for (let i = 0; i < val.length; i++)
      if (typeof val[i] !== "string") throw new Error(`expected string at ${label}.${k}[${i}]`);
    return val as string[];
  };
  const arr = <T>(k: string, parse: (e: unknown, l: string) => T, fallback?: unknown[]): T[] => {
    const val = fallback !== undefined && o[k] === undefined ? fallback : o[k];
    if (!Array.isArray(val)) throw new Error(`expected array ${label}.${k}`);
    return val.map((e, i) => parse(e, `${label}.${k}[${i}]`));
  };
  const opt = <T>(k: string, parse: (e: unknown, l: string) => T): T | null =>
    o[k] === undefined || o[k] === null ? null : parse(o[k], `${label}.${k}`);
  const addr = (k = "address"): string => {
    const a = str(k);
    if (!validateTerminalAddress(a)) throw new Error(`invalid ${label}.${k}: ${a}`);
    return a;
  };
  return { o, str, optStr, num, optNum, bool, strArr, arr, opt, addr };
}

const parseAgentStatus = oneOf<readonly AgentStatus[]>("AgentStatus", [
  "idle",
  "working",
  "blocked",
  "unknown",
]);
const parseSessionFileFormat = oneOf<readonly SessionFileFormat[]>("SessionFileFormat", [
  "claude_jsonl",
  "codex_rollout_jsonl",
  "agy_full_jsonl",
  "opencode_jsonl",
  "generic_jsonl",
]);
const parseDiscoveryMethod = oneOf<readonly SessionDiscoveryMethod[]>("SessionDiscoveryMethod", [
  "process_open_fd",
  "process_env_and_cwd",
  "driver_hint",
]);
const parseDiscoveryConfidence = oneOf<readonly DiscoveryConfidence[]>("DiscoveryConfidence", [
  "exact_fd",
  "matched_metadata",
  "heuristic_recent",
]);
const parseEventOrigin = oneOf<readonly EventOrigin[]>("EventOrigin", [
  "herdr_pty",
  "native_session",
  "spawn_control",
]);
const parseEventFidelity = oneOf<readonly EventFidelity[]>("EventFidelity", [
  "screen_only",
  "control_only",
  "session_enriched",
]);
const parseObsSource = oneOf<readonly ObservabilitySource[]>("ObservabilitySource", [
  "herdr_pty",
  "native_session",
  "spawn_control",
  "proc_tree",
  "osc7501",
]);
const parseQueueMode = oneOf<readonly AgentQueueMode[]>("AgentQueueMode", [
  "auto",
  "steer",
  "queue",
  "interrupt",
]);
const parseQueueStatus = oneOf<readonly AgentQueueStatus[]>("AgentQueueStatus", [
  "queued",
  "delivering",
  "delivered",
  "cancelled",
  "failed",
]);

function parseTerminalOrigin(v: unknown, label: string): TerminalOrigin {
  const r = R(v, label),
    kind = r.str("kind");
  if (kind === "external") return { kind };
  if (kind === "spawn_managed") {
    return {
      kind,
      owner_session: r.str("owner_session"),
      terminal_name: r.str("terminal_name"),
      workspace: r.optStr("workspace"),
    };
  }
  throw new Error(`unexpected TerminalOrigin kind at ${label}: ${kind}`);
}

function parseExitCause(v: unknown, label: string): ExitCause {
  const r = R(v, label),
    kind = r.str("kind");
  if (kind === "code") return { kind, code: r.num("code") };
  if (kind === "signal") return { kind, signal: r.num("signal") };
  if (kind === "lost") return { kind, reason: r.optStr("reason") };
  throw new Error(`unexpected ExitCause kind at ${label}: ${kind}`);
}

function parseLiveState(v: unknown, label: string): TerminalLiveState {
  const r = R(v, label),
    state = r.str("state");
  if (state === "live") return { state, pid: r.optNum("pid") };
  if (state === "exited") return { state, cause: parseExitCause(r.o.cause, `${label}.cause`) };
  throw new Error(`unexpected TerminalLiveState at ${label}: ${state}`);
}

function parseLabels(v: unknown, label: string): Record<string, string> {
  const obj = reqObj(v, label),
    out: Record<string, string> = {};
  for (const [k, val] of Object.entries(obj)) {
    if (typeof val !== "string") throw new Error(`expected string label at ${label}.${k}`);
    out[k] = val;
  }
  return out;
}

function parseSessionAttachment(v: unknown, label: string): SessionAttachment {
  const r = R(v, label);
  return {
    path: r.str("path"),
    format: parseSessionFileFormat(r.o.format, `${label}.format`),
    method: parseDiscoveryMethod(r.o.method, `${label}.method`),
    confidence: parseDiscoveryConfidence(r.o.confidence, `${label}.confidence`),
    native_session_id: r.optStr("native_session_id"),
    cwd: r.optStr("cwd"),
  };
}

function parseDiscoveryStatus(v: unknown, label: string): SessionDiscoveryStatus {
  const r = R(v, label),
    status = r.str("status");
  if (status === "attached") {
    return {
      status,
      method: parseDiscoveryMethod(r.o.method, `${label}.method`),
      confidence: parseDiscoveryConfidence(r.o.confidence, `${label}.confidence`),
    };
  }
  if (status === "no_live_pid" || status === "remote_terminal_unscanned") return { status };
  if (status === "no_matching_session_file")
    return { status, scanned_roots: r.num("scanned_roots") };
  if (status === "read_failed") return { status, reason: r.str("reason") };
  throw new Error(`unexpected SessionDiscoveryStatus at ${label}: ${status}`);
}

function parseTelemetrySummary(v: unknown, label: string): TerminalTelemetrySummary {
  const r = R(v, label);
  return {
    process_count: r.num("process_count"),
    child_count: r.num("child_count"),
    total_rss_kib: r.num("total_rss_kib"),
    active_command: r.optStr("active_command"),
    discovery_status: parseDiscoveryStatus(r.o.discovery_status, `${label}.discovery_status`),
    session_bytes: r.optNum("session_bytes"),
    session_mtime_ms: r.optNum("session_mtime_ms"),
  };
}

function parseDiscoveredTerminal(v: unknown, label: string): DiscoveredTerminal {
  const r = R(v, label);
  const parsed: DiscoveredTerminal = {
    address: r.addr(),
    machine: r.optStr("machine"),
    name: r.optStr("name"),
    origin: parseTerminalOrigin(r.o.origin, `${label}.origin`),
    state: parseLiveState(r.o.state, `${label}.state`),
    cwd: r.str("cwd"),
    title: r.str("title"),
    argv: r.strArr("argv"),
    labels: parseLabels(r.o.labels, `${label}.labels`),
    cols: r.num("cols"),
    rows: r.num("rows"),
    agent: r.optStr("agent"),
    agent_status: parseAgentStatus(r.o.agent_status, `${label}.agent_status`),
    turn: r.num("turn"),
    keep: r.bool("keep"),
  };
  const session = r.opt("session", parseSessionAttachment);
  if (session) parsed.session = session;
  const telemetry = r.opt("telemetry", parseTelemetrySummary);
  if (telemetry) parsed.telemetry = telemetry;
  return parsed;
}

export function parseAgentsListResponse(raw: unknown): AgentsListResponse {
  const r = R(raw, "AgentsListResponse");
  return { agents: r.arr("agents", parseDiscoveredTerminal), count: r.num("count") };
}

function parseReadMode(v: unknown, label: string): ReadMode {
  const r = R(v, label),
    mode = r.str("mode");
  if (mode === "screen" || mode === "history" || mode === "stitched") return { mode };
  if (mode === "other") return { mode, detail: r.str("detail") };
  throw new Error(`unexpected ReadMode at ${label}: ${mode}`);
}

function parseCursorPos(v: unknown, label: string): CursorPos {
  const r = R(v, label);
  return { row: r.num("row"), col: r.num("col") };
}

function parseSnapshotFidelity(v: unknown, label: string): SnapshotFidelity {
  const r = R(v, label),
    fidelity = r.str("fidelity");
  if (fidelity === "styled_vt") {
    return {
      fidelity,
      cursor: r.opt("cursor", parseCursorPos),
      alt_screen: r.bool("alt_screen"),
      styled_lines: r.strArr("styled_lines"),
    };
  }
  if (fidelity === "plain_text_only") {
    return {
      fidelity,
      read_mode: parseReadMode(r.o.read_mode, `${label}.read_mode`),
      complete: r.bool("complete"),
      why: r.optStr("why"),
    };
  }
  throw new Error(`unexpected SnapshotFidelity at ${label}: ${fidelity}`);
}

function parseTuiChoice(v: unknown, label: string): TuiChoice {
  const r = R(v, label);
  return {
    index: r.optNum("index"),
    label: r.str("label"),
    selected: r.bool("selected"),
    line_index: r.num("line_index"),
  };
}

export function parseTuiSnapshot(raw: unknown): TuiSnapshot {
  const r = R(raw, "TuiSnapshot");
  const address = r.addr();
  const guard = r.str("guard");
  if (!isValidScreenGuard(guard)) throw new Error(`invalid TuiSnapshot.guard: ${guard}`);
  return {
    address,
    cols: r.num("cols"),
    rows: r.num("rows"),
    live_state: parseLiveState(r.o.live_state, "TuiSnapshot.live_state"),
    title: r.optStr("title"),
    fidelity: parseSnapshotFidelity(r.o.fidelity, "TuiSnapshot.fidelity"),
    plain_lines: r.strArr("plain_lines"),
    agent: r.optStr("agent"),
    agent_status: parseAgentStatus(r.o.agent_status, "TuiSnapshot.agent_status"),
    rule: r.optStr("rule"),
    blocker_visible: r.bool("blocker_visible"),
    choices: r.arr("choices", parseTuiChoice),
    guard,
  };
}

function parseInterruptOutcome(v: unknown, label: string): InterruptOutcome {
  const r = R(v, label),
    outcome = r.str("outcome");
  if (
    outcome === "stopped" ||
    outcome === "exited" ||
    outcome === "still_working" ||
    outcome === "unreported"
  )
    return { outcome };
  if (outcome === "other") return { outcome, raw: r.str("raw") };
  throw new Error(`unexpected InterruptOutcome at ${label}: ${outcome}`);
}

function parseWaitReason(v: unknown, label: string): WaitReason {
  const r = R(v, label),
    kind = r.str("kind");
  if (
    kind === "status" ||
    kind === "output" ||
    kind === "timeout" ||
    kind === "not_started" ||
    kind === "children"
  )
    return { kind };
  if (kind === "exit") return { kind, cause: parseExitCause(r.o.cause, `${label}.cause`) };
  if (kind === "message") return { kind, from: r.optStr("from") };
  if (kind === "other") return { kind, raw: r.str("raw"), ended: r.bool("ended") };
  throw new Error(`unexpected WaitReason at ${label}: ${kind}`);
}

export function parseTuiActionOutcome(raw: unknown): TuiActionOutcome {
  const r = R(raw, "TuiActionOutcome"),
    kind = r.str("outcome_kind");
  if (kind === "text_sent") {
    const s = r.o.started;
    if (s !== undefined && s !== null && typeof s !== "boolean")
      throw new Error("expected boolean|null TuiActionOutcome.started");
    return {
      outcome_kind: kind,
      status: r.optStr("status"),
      turn: r.num("turn"),
      started: s ?? null,
    };
  }
  if (kind === "keys_sent")
    return { outcome_kind: kind, status: r.optStr("status"), turn: r.num("turn") };
  if (kind === "interrupted")
    return {
      outcome_kind: kind,
      outcome: parseInterruptOutcome(r.o.outcome, "TuiActionOutcome.outcome"),
      key_sent: r.optStr("key_sent"),
    };
  if (kind === "waited") {
    return {
      outcome_kind: kind,
      terminal: r.str("terminal"),
      reason: parseWaitReason(r.o.reason, "TuiActionOutcome.reason"),
      status: r.optStr("status"),
      turn: r.num("turn"),
    };
  }
  throw new Error(`unexpected TuiActionOutcome kind: ${kind}`);
}

function parseProcessNode(v: unknown, label: string): ProcessNode {
  const r = R(v, label);
  return {
    pid: r.num("pid"),
    ppid: r.num("ppid"),
    comm: r.str("comm"),
    state: r.str("state"),
    rss_kib: r.num("rss_kib"),
    command: r.str("command"),
  };
}

function parseProcessTree(v: unknown, label: string): ProcessTreeTelemetry {
  const r = R(v, label);
  return {
    leader_pid: r.num("leader_pid"),
    process_count: r.num("process_count"),
    child_count: r.num("child_count"),
    total_rss_kib: r.num("total_rss_kib"),
    active_leaf_command: r.optStr("active_leaf_command"),
    processes: r.arr("processes", parseProcessNode, []),
  };
}

function parseInFlightTool(v: unknown, label: string): InFlightTool {
  const r = R(v, label);
  return {
    tool_call_id: r.optStr("tool_call_id"),
    tool_name: r.str("tool_name"),
    summary: r.str("summary"),
    started_at_ms: r.optNum("started_at_ms"),
  };
}

function parseUsageTotals(v: unknown, label: string): UsageTotals {
  const r = R(v, label);
  return {
    last_model: r.optStr("last_model"),
    input_tokens: r.num("input_tokens"),
    output_tokens: r.num("output_tokens"),
    cache_read_tokens: r.num("cache_read_tokens"),
    cache_write_tokens: r.num("cache_write_tokens"),
  };
}

function parseAgentHealth(v: unknown, label: string): AgentHealth {
  const r = R(v, label),
    health = r.str("health");
  if (health === "healthy" || health === "busy" || health === "exited") return { health };
  if (health === "blocked") return { health, rule: r.str("rule") };
  if (health === "stalled") return { health, silent_ms: r.num("silent_ms") };
  if (health === "erroring") return { health, error_count: r.num("error_count") };
  if (health === "degraded") return { health, reason: r.str("reason") };
  throw new Error(`unexpected AgentHealth at ${label}: ${health}`);
}

function parseObservabilitySummary(v: unknown, label: string): AgentObservabilitySummary {
  const r = R(v, label);
  return {
    health: parseAgentHealth(r.o.health, `${label}.health`),
    discovery_status: parseDiscoveryStatus(r.o.discovery_status, `${label}.discovery_status`),
    sources_observed: r.arr("sources_observed", parseObsSource),
    turn_count: r.num("turn_count"),
    tool_call_count: r.num("tool_call_count"),
    tool_error_count: r.num("tool_error_count"),
    error_count: r.num("error_count"),
    blocked_count: r.num("blocked_count"),
    in_flight_tools: r.arr("in_flight_tools", parseInFlightTool, []),
    usage_totals: parseUsageTotals(r.o.usage_totals, `${label}.usage_totals`),
    first_event_at_ms: r.optNum("first_event_at_ms"),
    last_event_at_ms: r.optNum("last_event_at_ms"),
    last_tool_name: r.optStr("last_tool_name"),
    last_error: r.optStr("last_error"),
  };
}

function parseFusedEventKind(v: unknown, label: string): FusedEventKind {
  const r = R(v, label),
    kind = r.str("kind");
  switch (kind) {
    case "session_meta":
      return {
        kind,
        engine: r.optStr("engine"),
        cli_version: r.optStr("cli_version"),
        cwd: r.optStr("cwd"),
        model: r.optStr("model"),
      };
    case "turn_started":
      return { kind, turn_id: r.optStr("turn_id") };
    case "turn_completed":
      return {
        kind,
        turn_id: r.optStr("turn_id"),
        duration_ms: r.optNum("duration_ms"),
        error: r.optStr("error"),
      };
    case "user_input":
      return { kind, summary: r.str("summary") };
    case "thinking":
      return { kind, summary: r.str("summary"), duration_ms: r.optNum("duration_ms") };
    case "assistant_message":
      return { kind, summary: r.str("summary") };
    case "tool_started":
      return {
        kind,
        tool_call_id: r.optStr("tool_call_id"),
        tool_name: r.str("tool_name"),
        summary: r.str("summary"),
      };
    case "tool_completed":
      return {
        kind,
        tool_call_id: r.optStr("tool_call_id"),
        tool_name: r.str("tool_name"),
        ok: r.bool("ok"),
        duration_ms: r.optNum("duration_ms"),
        summary: r.str("summary"),
      };
    case "usage_recorded": {
      if (r.o.cumulative !== undefined && typeof r.o.cumulative !== "boolean")
        throw new Error(`expected boolean at ${label}.cumulative`);
      return {
        kind,
        model: r.optStr("model"),
        input_tokens: r.num("input_tokens"),
        output_tokens: r.num("output_tokens"),
        cache_read_tokens: r.num("cache_read_tokens"),
        cache_write_tokens: r.num("cache_write_tokens"),
        cumulative: (r.o.cumulative as boolean | undefined) ?? false,
      };
    }
    case "prompt_blocked":
      return { kind, rule: r.str("rule"), choices_count: r.num("choices_count") };
    case "process_state":
      return { kind, status: r.str("status"), rule: r.optStr("rule") };
    case "error_observed":
      return { kind, message: r.str("message") };
    default:
      throw new Error(`unexpected FusedEventKind at ${label}: ${kind}`);
  }
}

function parseFusedAgentEvent(v: unknown, label: string): FusedAgentEvent {
  const r = R(v, label);
  return {
    canonical_key: r.str("canonical_key"),
    timestamp_ms: r.optNum("timestamp_ms"),
    fidelity: parseEventFidelity(r.o.fidelity, `${label}.fidelity`),
    origins: r.arr("origins", parseEventOrigin),
    kind: parseFusedEventKind(r.o.kind, `${label}.kind`),
    session_id: r.optStr("session_id"),
    terminal_address: r.optStr("terminal_address"),
  };
}

export function parseFusedEventsReport(raw: unknown): FusedEventsReport {
  const r = R(raw, "FusedEventsReport");
  if (r.o.cursor_reset !== undefined && typeof r.o.cursor_reset !== "boolean")
    throw new Error("expected boolean FusedEventsReport.cursor_reset");
  return {
    address: r.addr(),
    engine: r.optStr("engine"),
    session: r.opt("session", parseSessionAttachment),
    fidelity: parseEventFidelity(r.o.fidelity, "FusedEventsReport.fidelity"),
    summary: parseObservabilitySummary(r.o.summary, "FusedEventsReport.summary"),
    process_tree: r.opt("process_tree", parseProcessTree),
    latest_key: r.optStr("latest_key"),
    cursor_reset: (r.o.cursor_reset as boolean | undefined) ?? false,
    count: r.num("count"),
    truncated: r.bool("truncated"),
    events: r.arr("events", parseFusedAgentEvent),
  };
}

export function parseAgentQueueItem(raw: unknown, label = "AgentQueueItem"): AgentQueueItem {
  const r = R(raw, label);
  return {
    id: r.num("id"),
    terminal_address: r.addr("terminal_address"),
    agent_id: r.str("agent_id"),
    session_id: r.str("session_id"),
    managed_session_id: r.optStr("managed_session_id"),
    idempotency_key: r.str("idempotency_key"),
    mode: parseQueueMode(r.o.mode, `${label}.mode`),
    text: r.str("text"),
    position: r.num("position"),
    status: parseQueueStatus(r.o.status, `${label}.status`),
    principal: r.str("principal"),
    revision: r.num("revision"),
    error: r.optStr("error"),
    created_at_ms: r.num("created_at_ms"),
    updated_at_ms: r.num("updated_at_ms"),
    claimed_at_ms: r.optNum("claimed_at_ms"),
    lease_ms: r.optNum("lease_ms") ?? DEFAULT_QUEUE_LEASE_MS,
    delivered_at_ms: r.optNum("delivered_at_ms"),
  };
}

export function parseAgentQueueList(raw: unknown): AgentQueueList {
  const r = R(raw, "AgentQueueList");
  return {
    address: r.addr(),
    count: r.num("count"),
    queued_count: r.num("queued_count"),
    items: r.arr("items", parseAgentQueueItem),
  };
}

export function parseAgentQueueItemEnvelope(raw: unknown): AgentQueueItem {
  return parseAgentQueueItem(
    R(raw, "AgentQueueItemEnvelope").o.item,
    "AgentQueueItemEnvelope.item",
  );
}

export function parseAgentQueueReorderResult(raw: unknown): AgentQueueReorderResult {
  const r = R(raw, "AgentQueueReorderResult");
  return {
    item: parseAgentQueueItem(r.o.item, "AgentQueueReorderResult.item"),
    items: r.arr("items", parseAgentQueueItem),
  };
}

export function parseAgentQueueDispatchOutcome(raw: unknown): AgentQueueDispatchOutcome {
  const r = R(raw, "AgentQueueDispatchOutcome");
  return {
    item: parseAgentQueueItem(r.o.item, "AgentQueueDispatchOutcome.item"),
    replayed: r.bool("replayed"),
    dispatched: r.bool("dispatched"),
    delivery: r.opt("delivery", (v) => parseTuiActionOutcome(v)),
    interrupt: r.opt("interrupt", (v) => parseTuiActionOutcome(v)),
  };
}

export function parseAgentQueueDrainOutcome(raw: unknown): AgentQueueDrainOutcome {
  const r = R(raw, "AgentQueueDrainOutcome");
  return {
    drained: r.bool("drained"),
    reason: r.optStr("reason"),
    item: r.opt("item", parseAgentQueueItem),
    delivery: r.opt("delivery", (v) => parseTuiActionOutcome(v)),
  };
}

export function parseAgentLedgerSyncSummary(raw: unknown): AgentLedgerSyncSummary {
  const r = R(raw, "AgentLedgerSyncSummary");
  return {
    address: r.addr(),
    agent_id: r.str("agent_id"),
    session_id: r.str("session_id"),
    fidelity: parseEventFidelity(r.o.fidelity, "AgentLedgerSyncSummary.fidelity"),
    received: r.num("received"),
    inserted: r.num("inserted"),
    deduplicated: r.num("deduplicated"),
    latest_key: r.optStr("latest_key"),
    latest_event_id: r.optNum("latest_event_id"),
  };
}
