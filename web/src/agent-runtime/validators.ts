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
const QUEUE_MODES = ["auto", "steer", "queue", "interrupt"] as const;
const QUEUE_STATUSES = ["queued", "delivering", "delivered", "cancelled", "failed"] as const;

const parseTerminalOrigin = (v: unknown, label: string) => {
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

const parseSessionAttachment = S.obj({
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
  current_activity?: string | null;
  screen_preview?: string[] | null;
  session?: ReturnType<typeof parseSessionAttachment> | null;
  telemetry?: ReturnType<typeof parseTelemetrySummary> | null;
};

function parseOptScreenPreview(v: unknown, label: string): string[] | null {
  if (v == null) return null;
  if (!Array.isArray(v)) throw new Error(`expected an array at ${label}`);
  const out: string[] = [];
  for (let i = 0; i < v.length; i += 1) {
    if (typeof v[i] !== "string") throw new Error(`expected a string at ${label}[${i}]`);
    out.push(v[i]);
  }
  return out.length > 0 ? out : null;
}

export function parseDiscoveredTerminal(v: unknown, label: string): DiscoveredTerminalParsed {
  const r = R(v, label);
  const currentActivity = r.optStr("current_activity");
  const screenPreview = parseOptScreenPreview(r.o.screen_preview, `${label}.screen_preview`);
  const session = r.opt("session", parseSessionAttachment);
  const telemetry = r.opt("telemetry", parseTelemetrySummary);
  return {
    ...parseTerminalBase(v, label),
    ...(currentActivity ? { current_activity: currentActivity } : {}),
    ...(screenPreview ? { screen_preview: screenPreview } : {}),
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
