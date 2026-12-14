// Fail-closed validators and strict schema parsers for Agent Runtime payloads.
import { isRecord, strictSchema, type JsonObject } from "../wire.ts";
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
  if (QUEUE_TEXT_FORBIDDEN_CONTROL_RE.test(text))
    return { ok: false, message: "消息中不能包含除 Tab/换行之外的控制字符" };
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

export type JsonObj = JsonObject;

const S = strictSchema();
const R = S.reader;
const sAddr = (v: unknown, p: string): string => {
  if (typeof v !== "string" || !validateTerminalAddress(v))
    throw new Error(`invalid ${p}: ${String(v)}`);
  return v;
};
const sGuard = (v: unknown, p: string): string => {
  if (typeof v !== "string" || !isValidScreenGuard(v))
    throw new Error(`invalid ${p}: ${String(v)}`);
  return v;
};
const sOptBoolDefault =
  (fallback: boolean) =>
  (v: unknown, p: string): boolean => {
    if (v == null) return fallback;
    if (typeof v !== "boolean") throw new Error(`expected a boolean at ${p}`);
    return v;
  };

const AGENT_STATUSES = ["idle", "working", "blocked", "unknown"] as const;
const FILE_FORMATS = [
  "claude_jsonl",
  "codex_rollout_jsonl",
  "agy_full_jsonl",
  "opencode_jsonl",
  "generic_jsonl",
] as const;
const DISCOVERY_METHODS = ["process_open_fd", "process_env_and_cwd", "driver_hint"] as const;
const DISCOVERY_CONFIDENCES = ["exact_fd", "matched_metadata", "heuristic_recent"] as const;
const EVENT_FIDELITIES = ["screen_only", "control_only", "session_enriched"] as const;
const EVENT_ORIGINS = ["herdr_pty", "native_session", "spawn_control"] as const;
const OBS_SOURCES = [
  "herdr_pty",
  "native_session",
  "spawn_control",
  "proc_tree",
  "osc7501",
] as const;
const QUEUE_MODES = ["auto", "steer", "queue", "interrupt"] as const;
const QUEUE_STATUSES = ["queued", "delivering", "delivered", "cancelled", "failed"] as const;

export const parseTerminalOrigin = (v: unknown, label: string) => {
  const r = R(v, label);
  const kind = r.oneOf("kind", ["external", "spawn_managed"] as const);
  if (kind === "external") return { kind };
  return { kind, ...r.fields({ owner_session: "s", terminal_name: "s", workspace: "s?" }) };
};

export const parseExitCause = (v: unknown, label: string) => {
  const r = R(v, label);
  const kind = r.oneOf("kind", ["code", "signal", "lost"] as const);
  if (kind === "code") return { kind, code: r.num("code") };
  if (kind === "signal") return { kind, signal: r.num("signal") };
  return { kind, reason: r.optStr("reason") };
};

export const parseLiveState = (v: unknown, label: string) => {
  const r = R(v, label);
  const state = r.oneOf("state", ["live", "exited"] as const);
  if (state === "live") return { state, pid: r.optNum("pid") };
  return { state, cause: parseExitCause(r.o.cause, `${label}.cause`) };
};

function parseLabels(v: unknown, label: string): Record<string, string> {
  if (!isRecord(v)) throw new Error(`expected object for ${label}`);
  const out: Record<string, string> = {};
  for (const [k, val] of Object.entries(v)) {
    if (typeof val !== "string") throw new Error(`expected string label at ${label}.${k}`);
    out[k] = val;
  }
  return out;
}

export const parseSessionAttachment = S.obj({
  path: "s",
  format: S.oneOf(FILE_FORMATS),
  method: S.oneOf(DISCOVERY_METHODS),
  confidence: S.oneOf(DISCOVERY_CONFIDENCES),
  native_session_id: "s?",
  cwd: "s?",
});

export const parseDiscoveryStatus = (v: unknown, label: string) => {
  const r = R(v, label);
  const status = r.oneOf("status", [
    "attached",
    "no_live_pid",
    "remote_terminal_unscanned",
    "no_matching_session_file",
    "read_failed",
  ] as const);
  if (status === "attached") {
    return {
      status,
      method: r.oneOf("method", DISCOVERY_METHODS),
      confidence: r.oneOf("confidence", DISCOVERY_CONFIDENCES),
    };
  }
  if (status === "no_live_pid") return { status };
  if (status === "remote_terminal_unscanned") return { status };
  if (status === "no_matching_session_file") return { status, scanned_roots: r.num("scanned_roots") };
  return { status, reason: r.str("reason") };
};

export const parseTelemetrySummary = S.obj({
  process_count: "n",
  child_count: "n",
  total_rss_kib: "n",
  active_command: "s?",
  discovery_status: parseDiscoveryStatus,
  session_bytes: "n?",
  session_mtime_ms: "n?",
});

const parseTerminalBase = S.obj({
  address: sAddr,
  machine: "s?",
  name: "s?",
  origin: parseTerminalOrigin,
  state: parseLiveState,
  cwd: "s",
  title: "s",
  argv: "s[]",
  labels: parseLabels,
  cols: "n",
  rows: "n",
  agent: "s?",
  agent_status: S.oneOf(AGENT_STATUSES),
  turn: "n",
  keep: "b",
});

type DiscoveredTerminalParsed = ReturnType<typeof parseTerminalBase> & {
  session?: ReturnType<typeof parseSessionAttachment> | null;
  telemetry?: ReturnType<typeof parseTelemetrySummary> | null;
};

export function parseDiscoveredTerminal(v: unknown, label: string): DiscoveredTerminalParsed {
  const r = R(v, label);
  const session = r.opt("session", parseSessionAttachment);
  const telemetry = r.opt("telemetry", parseTelemetrySummary);
  return {
    ...parseTerminalBase(v, label),
    ...(session ? { session } : {}),
    ...(telemetry ? { telemetry } : {}),
  };
}

const parseAgentsList = S.obj({ agents: S.arr(parseDiscoveredTerminal), count: "n" });
export const parseAgentsListResponse = (raw: unknown) => parseAgentsList(raw, "AgentsListResponse");

export const parseReadMode = (v: unknown, label: string) => {
  const r = R(v, label);
  const mode = r.oneOf("mode", ["screen", "history", "stitched", "other"] as const);
  if (mode === "screen") return { mode };
  if (mode === "history") return { mode };
  if (mode === "stitched") return { mode };
  return { mode, detail: r.str("detail") };
};

const parseCursorPos = S.obj({ row: "n", col: "n" });

export const parseSnapshotFidelity = (v: unknown, label: string) => {
  const r = R(v, label);
  const fidelity = r.oneOf("fidelity", ["styled_vt", "plain_text_only"] as const);
  if (fidelity === "styled_vt") {
    return {
      fidelity,
      ...r.fields({ cursor: S.opt(parseCursorPos), alt_screen: "b", styled_lines: "s[]" }),
    };
  }
  return {
    fidelity,
    ...r.fields({ read_mode: parseReadMode, complete: "b", why: "s?" }),
  };
};

const parseTuiChoice = S.obj({ index: "n?", label: "s", selected: "b", line_index: "n" });
const parseSnapshotSchema = S.obj({
  address: sAddr,
  cols: "n",
  rows: "n",
  live_state: parseLiveState,
  title: "s?",
  fidelity: parseSnapshotFidelity,
  plain_lines: "s[]",
  agent: "s?",
  agent_status: S.oneOf(AGENT_STATUSES),
  rule: "s?",
  blocker_visible: "b",
  choices: S.arr(parseTuiChoice),
  guard: sGuard,
});
export const parseTuiSnapshot = (raw: unknown) => parseSnapshotSchema(raw, "TuiSnapshot");

export const parseInterruptOutcome = (v: unknown, label: string) => {
  const r = R(v, label);
  const outcome = r.oneOf("outcome", ["stopped", "exited", "still_working", "unreported", "other"] as const);
  if (outcome === "stopped") return { outcome };
  if (outcome === "exited") return { outcome };
  if (outcome === "still_working") return { outcome };
  if (outcome === "unreported") return { outcome };
  return { outcome, raw: r.str("raw") };
};

export const parseWaitReason = (v: unknown, label: string) => {
  const r = R(v, label);
  const kind = r.oneOf("kind", [
    "status",
    "output",
    "timeout",
    "not_started",
    "children",
    "exit",
    "message",
    "other",
  ] as const);
  if (kind === "status") return { kind };
  if (kind === "output") return { kind };
  if (kind === "timeout") return { kind };
  if (kind === "not_started") return { kind };
  if (kind === "children") return { kind };
  if (kind === "exit") return { kind, cause: parseExitCause(r.o.cause, `${label}.cause`) };
  if (kind === "message") return { kind, from: r.optStr("from") };
  return { kind, ...r.fields({ raw: "s", ended: "b" }) };
};

export function parseTuiActionOutcome(raw: unknown) {
  const r = R(raw, "TuiActionOutcome");
  const kind = r.oneOf("outcome_kind", ["text_sent", "keys_sent", "interrupted", "waited"] as const);
  if (kind === "text_sent")
    return { outcome_kind: kind, ...r.fields({ status: "s?", turn: "n", started: "b?" }) };
  if (kind === "keys_sent")
    return { outcome_kind: kind, ...r.fields({ status: "s?", turn: "n" }) };
  if (kind === "interrupted") {
    return {
      outcome_kind: kind,
      outcome: parseInterruptOutcome(r.o.outcome, "TuiActionOutcome.outcome"),
      key_sent: r.optStr("key_sent"),
    };
  }
  return {
    outcome_kind: kind,
    ...r.fields({ terminal: "s", status: "s?", turn: "n" }),
    reason: parseWaitReason(r.o.reason, "TuiActionOutcome.reason"),
  };
}

const parseProcessNode = S.obj({
  pid: "n",
  ppid: "n",
  comm: "s",
  state: "s",
  rss_kib: "n",
  command: "s",
});

export const parseProcessTree = (v: unknown, label: string) => {
  const r = R(v, label);
  return {
    ...r.fields({
      leader_pid: "n",
      process_count: "n",
      child_count: "n",
      total_rss_kib: "n",
      active_leaf_command: "s?",
    }),
    processes: r.arr("processes", parseProcessNode, []),
  };
};

export const parseAgentHealth = (v: unknown, label: string) => {
  const r = R(v, label);
  const health = r.oneOf("health", [
    "healthy",
    "busy",
    "exited",
    "blocked",
    "stalled",
    "erroring",
    "degraded",
  ] as const);
  if (health === "healthy") return { health };
  if (health === "busy") return { health };
  if (health === "exited") return { health };
  if (health === "blocked") return { health, rule: r.str("rule") };
  if (health === "stalled") return { health, silent_ms: r.num("silent_ms") };
  if (health === "erroring") return { health, error_count: r.num("error_count") };
  return { health, reason: r.str("reason") };
};

const parseInFlightTool = S.obj({
  tool_call_id: "s?",
  tool_name: "s",
  summary: "s",
  started_at_ms: "n?",
});

const parseUsageTotals = S.obj({
  last_model: "s?",
  input_tokens: "n",
  output_tokens: "n",
  cache_read_tokens: "n",
  cache_write_tokens: "n",
});

export const parseObservabilitySummary = (v: unknown, label: string) => {
  const r = R(v, label);
  return {
    ...r.fields({
      health: parseAgentHealth,
      discovery_status: parseDiscoveryStatus,
      sources_observed: S.arr(S.oneOf(OBS_SOURCES)),
      turn_count: "n",
      tool_call_count: "n",
      tool_error_count: "n",
      error_count: "n",
      blocked_count: "n",
      usage_totals: parseUsageTotals,
      first_event_at_ms: "n?",
      last_event_at_ms: "n?",
      last_tool_name: "s?",
      last_error: "s?",
    }),
    in_flight_tools: r.arr("in_flight_tools", parseInFlightTool, []),
  };
};

export function parseFusedEventKind(v: unknown, label: string) {
  const r = R(v, label);
  const kind = r.oneOf("kind", [
    "session_meta",
    "turn_started",
    "turn_completed",
    "user_input",
    "assistant_message",
    "thinking",
    "tool_started",
    "tool_completed",
    "usage_recorded",
    "prompt_blocked",
    "process_state",
    "error_observed",
  ] as const);
  switch (kind) {
    case "session_meta":
      return { kind, ...r.fields({ engine: "s?", cli_version: "s?", cwd: "s?", model: "s?" }) };
    case "turn_started":
      return { kind, turn_id: r.optStr("turn_id") };
    case "turn_completed":
      return { kind, ...r.fields({ turn_id: "s?", duration_ms: "n?", error: "s?" }) };
    case "user_input":
      return { kind, summary: r.str("summary") };
    case "assistant_message":
      return { kind, summary: r.str("summary") };
    case "thinking":
      return { kind, ...r.fields({ summary: "s", duration_ms: "n?" }) };
    case "tool_started":
      return { kind, ...r.fields({ tool_call_id: "s?", tool_name: "s", summary: "s" }) };
    case "tool_completed":
      return {
        kind,
        ...r.fields({ tool_call_id: "s?", tool_name: "s", ok: "b", duration_ms: "n?", summary: "s" }),
      };
    case "usage_recorded":
      return {
        kind,
        ...r.fields({
          model: "s?",
          input_tokens: "n",
          output_tokens: "n",
          cache_read_tokens: "n",
          cache_write_tokens: "n",
          cumulative: sOptBoolDefault(false),
        }),
      };
    case "prompt_blocked":
      return { kind, ...r.fields({ rule: "s", choices_count: "n" }) };
    case "process_state":
      return { kind, ...r.fields({ status: "s", rule: "s?" }) };
    case "error_observed":
      return { kind, message: r.str("message") };
  }
}

const parseFusedEvent = S.obj({
  canonical_key: "s",
  timestamp_ms: "n?",
  fidelity: S.oneOf(EVENT_FIDELITIES),
  origins: S.arr(S.oneOf(EVENT_ORIGINS)),
  kind: parseFusedEventKind,
  session_id: "s?",
  terminal_address: "s?",
});

const parseFusedReportSchema = S.obj({
  address: sAddr,
  engine: "s?",
  session: S.opt(parseSessionAttachment),
  fidelity: S.oneOf(EVENT_FIDELITIES),
  summary: parseObservabilitySummary,
  process_tree: S.opt(parseProcessTree),
  latest_key: "s?",
  cursor_reset: sOptBoolDefault(false),
  count: "n",
  truncated: "b",
  events: S.arr(parseFusedEvent),
});
export const parseFusedEventsReport = (raw: unknown) =>
  parseFusedReportSchema(raw, "FusedEventsReport");

const parseQueueItemSchema = S.obj({
  id: "n",
  terminal_address: sAddr,
  agent_id: "s",
  session_id: "s",
  managed_session_id: "s?",
  idempotency_key: "s",
  mode: S.oneOf(QUEUE_MODES),
  text: "s",
  position: "n",
  status: S.oneOf(QUEUE_STATUSES),
  principal: "s",
  revision: "n",
  error: "s?",
  created_at_ms: "n",
  updated_at_ms: "n",
  claimed_at_ms: "n?",
  lease_ms: (v: unknown, p: string): number => {
    if (v == null) return DEFAULT_QUEUE_LEASE_MS;
    if (typeof v !== "number" || !Number.isFinite(v)) throw new Error(`expected a number at ${p}`);
    return v;
  },
  delivered_at_ms: "n?",
});
export const parseAgentQueueItem = (raw: unknown, label = "AgentQueueItem") =>
  parseQueueItemSchema(raw, label);

const parseQueueListSchema = S.obj({
  address: sAddr,
  count: "n",
  queued_count: "n",
  items: S.arr(parseAgentQueueItem),
});
export const parseAgentQueueList = (raw: unknown) => parseQueueListSchema(raw, "AgentQueueList");

export const parseAgentQueueItemEnvelope = (raw: unknown) =>
  parseAgentQueueItem(R(raw, "AgentQueueItemEnvelope").o.item, "AgentQueueItemEnvelope.item");

const parseQueueReorderSchema = S.obj({
  item: parseAgentQueueItem,
  items: S.arr(parseAgentQueueItem),
});
export const parseAgentQueueReorderResult = (raw: unknown) =>
  parseQueueReorderSchema(raw, "AgentQueueReorderResult");

const parseQueueDispatchSchema = S.obj({
  item: parseAgentQueueItem,
  replayed: "b",
  dispatched: "b",
  delivery: S.opt((v) => parseTuiActionOutcome(v)),
  interrupt: S.opt((v) => parseTuiActionOutcome(v)),
});
export const parseAgentQueueDispatchOutcome = (raw: unknown) =>
  parseQueueDispatchSchema(raw, "AgentQueueDispatchOutcome");

const parseQueueDrainSchema = S.obj({
  drained: "b",
  reason: "s?",
  item: S.opt(parseAgentQueueItem),
  delivery: S.opt((v) => parseTuiActionOutcome(v)),
});
export const parseAgentQueueDrainOutcome = (raw: unknown) =>
  parseQueueDrainSchema(raw, "AgentQueueDrainOutcome");
