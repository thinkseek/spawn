// Pure Agent Runtime ADT types, wire parsers, ANSI SGR tokenizer,
// fetch-injectable HTTP client, capability evaluators, and state-machine
// reducers (Wave-AR AR-3).
//
// Zero React, DOM, or `window` imports so `node --test` executes this module
// directly via native TypeScript stripping.

import {
  FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
  isAbortError,
  type SessionRole,
} from "./token.ts";
import { tr, type Locale } from "./i18n.ts";

// ---------------------------------------------------------------------------
// Wire Domain Types (mirroring crates/spawn-core/src/tui.rs & agent_events.rs)
// ---------------------------------------------------------------------------

export type AgentStatus = "idle" | "working" | "blocked" | "unknown";

export type SessionFileFormat =
  | "claude_jsonl"
  | "codex_rollout_jsonl"
  | "agy_full_jsonl"
  | "opencode_jsonl"
  | "generic_jsonl";

export type SessionDiscoveryMethod =
  | "process_open_fd"
  | "process_env_and_cwd"
  | "driver_hint";

export type DiscoveryConfidence =
  | "exact_fd"
  | "matched_metadata"
  | "heuristic_recent";

export interface SessionAttachment {
  path: string;
  format: SessionFileFormat;
  method: SessionDiscoveryMethod;
  confidence: DiscoveryConfidence;
  native_session_id: string | null;
  cwd: string | null;
}

export type SessionDiscoveryStatus =
  | {
      status: "attached";
      method: SessionDiscoveryMethod;
      confidence: DiscoveryConfidence;
    }
  | { status: "no_live_pid" }
  | { status: "remote_terminal_unscanned" }
  | { status: "no_matching_session_file"; scanned_roots: number }
  | { status: "read_failed"; reason: string };

export interface TerminalTelemetrySummary {
  process_count: number;
  child_count: number;
  total_rss_kib: number;
  active_command: string | null;
  discovery_status: SessionDiscoveryStatus;
  session_bytes: number | null;
  session_mtime_ms: number | null;
}

export type EventOrigin = "herdr_pty" | "native_session" | "spawn_control";

export type EventFidelity = "screen_only" | "control_only" | "session_enriched";

export type ObservabilitySource =
  | "herdr_pty"
  | "native_session"
  | "spawn_control"
  | "proc_tree"
  | "osc7501";

export interface ProcessNode {
  pid: number;
  ppid: number;
  comm: string;
  state: string;
  rss_kib: number;
  command: string;
}

export interface ProcessTreeTelemetry {
  leader_pid: number;
  process_count: number;
  child_count: number;
  total_rss_kib: number;
  active_leaf_command: string | null;
  processes: ProcessNode[];
}

export interface InFlightTool {
  tool_call_id: string | null;
  tool_name: string;
  summary: string;
  started_at_ms: number | null;
}

export interface UsageTotals {
  last_model: string | null;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
}

export type AgentHealth =
  | { health: "healthy" }
  | { health: "busy" }
  | { health: "blocked"; rule: string }
  | { health: "stalled"; silent_ms: number }
  | { health: "erroring"; error_count: number }
  | { health: "degraded"; reason: string }
  | { health: "exited" };

export interface AgentObservabilitySummary {
  health: AgentHealth;
  discovery_status: SessionDiscoveryStatus;
  sources_observed: ObservabilitySource[];
  turn_count: number;
  tool_call_count: number;
  tool_error_count: number;
  error_count: number;
  blocked_count: number;
  in_flight_tools: InFlightTool[];
  usage_totals: UsageTotals;
  first_event_at_ms: number | null;
  last_event_at_ms: number | null;
  last_tool_name: string | null;
  last_error: string | null;
}

export type FusedEventKind =
  | {
      kind: "session_meta";
      engine: string | null;
      cli_version: string | null;
      cwd: string | null;
      model: string | null;
    }
  | { kind: "turn_started"; turn_id: string | null }
  | {
      kind: "turn_completed";
      turn_id: string | null;
      duration_ms: number | null;
      error: string | null;
    }
  | { kind: "user_input"; summary: string }
  | { kind: "thinking"; summary: string; duration_ms: number | null }
  | { kind: "assistant_message"; summary: string }
  | {
      kind: "tool_started";
      tool_call_id: string | null;
      tool_name: string;
      summary: string;
    }
  | {
      kind: "tool_completed";
      tool_call_id: string | null;
      tool_name: string;
      ok: boolean;
      duration_ms: number | null;
      summary: string;
    }
  | {
      kind: "usage_recorded";
      model: string | null;
      input_tokens: number;
      output_tokens: number;
      cache_read_tokens: number;
      cache_write_tokens: number;
      cumulative: boolean;
    }
  | { kind: "prompt_blocked"; rule: string; choices_count: number }
  | { kind: "process_state"; status: string; rule: string | null }
  | { kind: "error_observed"; message: string };

export interface FusedAgentEvent {
  canonical_key: string;
  timestamp_ms: number | null;
  fidelity: EventFidelity;
  origins: EventOrigin[];
  kind: FusedEventKind;
  session_id: string | null;
  terminal_address: string | null;
}

export interface FusedEventsReport {
  address: string;
  engine: string | null;
  session: SessionAttachment | null;
  fidelity: EventFidelity;
  summary: AgentObservabilitySummary;
  process_tree: ProcessTreeTelemetry | null;
  latest_key: string | null;
  cursor_reset: boolean;
  count: number;
  truncated: boolean;
  events: FusedAgentEvent[];
}

// ---------------------------------------------------------------------------
// AR-4C Persistent Agent Queue & Observation Ledger Wire Types
// (mirroring crates/spawn-core/src/agent_queue.rs)
// ---------------------------------------------------------------------------

export const MAX_QUEUE_TEXT_BYTES = 8192;
export const MAX_QUEUE_KEY_BYTES = 240;
export const DEFAULT_QUEUE_LIST_LIMIT = 50;
export const MAX_QUEUE_LIST_LIMIT = 200;
export const MAX_LEDGER_BATCH_EVENTS = 200;
export const DEFAULT_QUEUE_LEASE_MS = 60_000;

export type AgentQueueMode = "auto" | "steer" | "queue" | "interrupt";

export type AgentQueueStatus =
  | "queued"
  | "delivering"
  | "delivered"
  | "cancelled"
  | "failed";

export interface AgentQueueItem {
  id: number;
  terminal_address: string;
  agent_id: string;
  session_id: string;
  managed_session_id: string | null;
  idempotency_key: string;
  mode: AgentQueueMode;
  text: string;
  position: number;
  status: AgentQueueStatus;
  principal: string;
  revision: number;
  error: string | null;
  created_at_ms: number;
  updated_at_ms: number;
  claimed_at_ms: number | null;
  lease_ms: number;
  delivered_at_ms: number | null;
}

export interface AgentQueueList {
  address: string;
  count: number;
  queued_count: number;
  items: AgentQueueItem[];
}

export interface AgentQueueDispatchRequest {
  mode: AgentQueueMode;
  text?: string;
  key?: string;
  expected_guard?: string;
  force?: boolean;
}

export interface AgentQueueEditRequest {
  text: string;
}

export interface AgentQueueReorderRequest {
  before_id: number | null;
}

export interface AgentQueueReorderResult {
  item: AgentQueueItem;
  items: AgentQueueItem[];
}

export interface AgentQueuePromoteRequest {
  expected_guard?: string;
  force?: boolean;
}

export interface AgentQueueDrainRequest {
  expected_guard?: string;
  force?: boolean;
}

export interface AgentEventsSyncRequest {
  limit?: number;
  after_key?: string;
}

export interface AgentQueueDispatchOutcome {
  item: AgentQueueItem;
  replayed: boolean;
  dispatched: boolean;
  delivery: TuiActionOutcome | null;
  interrupt: TuiActionOutcome | null;
}

export interface AgentQueueDrainOutcome {
  drained: boolean;
  reason: string | null;
  item: AgentQueueItem | null;
  delivery: TuiActionOutcome | null;
}

export interface AgentLedgerSyncSummary {
  address: string;
  agent_id: string;
  session_id: string;
  fidelity: EventFidelity;
  received: number;
  inserted: number;
  deduplicated: number;
  latest_key: string | null;
  latest_event_id: number | null;
}

export type TerminalOrigin =
  | {
      kind: "spawn_managed";
      owner_session: string;
      terminal_name: string;
      workspace: string | null;
    }
  | { kind: "external" };

export type ExitCause =
  | { kind: "code"; code: number }
  | { kind: "signal"; signal: number }
  | { kind: "lost"; reason: string | null };

export type TerminalLiveState =
  | { state: "live"; pid: number | null }
  | { state: "exited"; cause: ExitCause };

export interface DiscoveredTerminal {
  address: string;
  machine: string | null;
  name: string | null;
  origin: TerminalOrigin;
  state: TerminalLiveState;
  cwd: string;
  title: string;
  argv: string[];
  labels: Record<string, string>;
  cols: number;
  rows: number;
  agent: string | null;
  agent_status: AgentStatus;
  session?: SessionAttachment | null;
  telemetry?: TerminalTelemetrySummary | null;
  turn: number;
  keep: boolean;
}

export interface AgentsListResponse {
  agents: DiscoveredTerminal[];
  count: number;
}

export type ReadMode =
  | { mode: "screen" }
  | { mode: "history" }
  | { mode: "stitched" }
  | { mode: "other"; detail: string };

export interface CursorPos {
  row: number;
  col: number;
}

export type SnapshotFidelity =
  | {
      fidelity: "styled_vt";
      cursor: CursorPos | null;
      alt_screen: boolean;
      styled_lines: string[];
    }
  | {
      fidelity: "plain_text_only";
      read_mode: ReadMode;
      complete: boolean;
      why: string | null;
    };

export interface TuiChoice {
  index: number | null;
  label: string;
  selected: boolean;
  line_index: number;
}

export interface TuiSnapshot {
  address: string;
  cols: number;
  rows: number;
  live_state: TerminalLiveState;
  title: string | null;
  fidelity: SnapshotFidelity;
  plain_lines: string[];
  agent: string | null;
  agent_status: AgentStatus;
  rule: string | null;
  blocker_visible: boolean;
  choices: TuiChoice[];
  guard: string;
}

export type StatusPrecondition = "idle" | "working";

export type SendPolicy =
  | { kind: "when_unblocked" }
  | { kind: "force_even_if_blocked" }
  | { kind: "only_if"; expected_guard: string; status?: StatusPrecondition }
  | { kind: "only_if_idle" }
  | { kind: "only_if_working" };

export type TuiAction =
  | {
      action: "send_text";
      text: string;
      policy: SendPolicy;
      wait_timeout_ms?: number;
    }
  | {
      action: "send_keys";
      keys: string[];
      expected_guard?: string;
    }
  | {
      action: "interrupt";
      timeout_ms?: number;
    }
  | {
      action: "wait_settled";
      after_turn?: number;
      output_contains?: string;
      timeout_ms: number;
    };

export type InterruptOutcome =
  | { outcome: "stopped" }
  | { outcome: "exited" }
  | { outcome: "still_working" }
  | { outcome: "unreported" }
  | { outcome: "other"; raw: string };

export type WaitReason =
  | { kind: "status" }
  | { kind: "exit"; cause: ExitCause }
  | { kind: "output" }
  | { kind: "timeout" }
  | { kind: "not_started" }
  | { kind: "children" }
  | { kind: "message"; from: string | null }
  | { kind: "other"; raw: string; ended: boolean };

export type TuiActionOutcome =
  | {
      outcome_kind: "text_sent";
      status: string | null;
      turn: number;
      started: boolean | null;
    }
  | {
      outcome_kind: "keys_sent";
      status: string | null;
      turn: number;
    }
  | {
      outcome_kind: "interrupted";
      outcome: InterruptOutcome;
      key_sent: string | null;
    }
  | {
      outcome_kind: "waited";
      terminal: string;
      reason: WaitReason;
      status: string | null;
      turn: number;
    };

// ---------------------------------------------------------------------------
// Address, KeyChord & ScreenGuard Validators + Endpoint URLs
// ---------------------------------------------------------------------------

const SCREEN_GUARD_RE = /^0[xX][0-9a-fA-F]{1,16}$/;
const ASCII_CONTROL_OR_SPACE_RE = /[\u0000-\u0020\u007f-\u009f\s]/;

// `TerminalAddress::parse` -> `has_valid_terminal_segment` in
// crates/spawn-core/src/tui.rs additionally forbids `? # % \` in every
// segment (they break query/fragment/percent/backslash grammar).
const TERMINAL_ADDRESS_FORBIDDEN_RE = /[?#%\\]/;
// Rust `MAX_TERMINAL_ADDRESS_BYTES`; Rust counts UTF-8 bytes (`str::len`),
// not UTF-16 code units.
const MAX_TERMINAL_ADDRESS_BYTES = 256;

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

/** Named key tokens and the chord each is sent as: the named arms of
 * `KeyCode::from_token` (crates/spawn-core/src/tui.rs). */
export const SUPPORTED_NAMED_KEYS: ReadonlyMap<string, string> = new Map([
  ["esc", "esc"],
  ["escape", "esc"],
  ["enter", "enter"],
  ["return", "enter"],
  ["tab", "tab"],
  ["backspace", "backspace"],
  ["space", "space"],
  ["delete", "delete"],
  ["del", "delete"],
  ["insert", "insert"],
  ["home", "home"],
  ["end", "end"],
  ["pageup", "pageup"],
  ["pgup", "pageup"],
  ["pagedown", "pagedown"],
  ["pgdn", "pagedown"],
  ["up", "up"],
  ["down", "down"],
  ["left", "left"],
  ["right", "right"],
  ["backslash", "\\"],
]);

const SINGLE_KEY_CHARS = new Set([
  "`",
  "\\",
  "[",
  "]",
  ",",
  "=",
  "-",
  ".",
  "'",
  ";",
  "/",
]);

function isSupportedSingleKeyChar(ch: string): boolean {
  if (ch.length !== 1) return false;
  return (
    (ch >= "a" && ch <= "z") ||
    (ch >= "0" && ch <= "9") ||
    SINGLE_KEY_CHARS.has(ch)
  );
}

/** `token` with `A`..`Z` in lower case and every other character as it is:
 * spawn-core's `to_ascii_lowercase`. `toLowerCase` is not that: it turns the
 * Kelvin sign (U+212A) into `k`, a key spawn-core does not read it as. */
function asciiLowerCase(token: string): string {
  return token.replace(/[A-Z]/g, (letter) => letter.toLowerCase());
}

function normalizePrimaryKey(token: string): string | null {
  const lower = asciiLowerCase(token);
  if (isSupportedSingleKeyChar(lower)) return lower;
  const fMatch = /^f([1-9]|1[0-2])$/.exec(lower);
  if (fMatch) return `f${fMatch[1]}`;
  const named = SUPPORTED_NAMED_KEYS.get(lower);
  if (named) return named;
  const digitMatch = /^digit([0-9])$/.exec(lower);
  if (digitMatch) return digitMatch[1];
  return null;
}

/** Normalize one VT key chord (`"ctrl+c"`, `"Control+Shift+Tab"`, `"down"`), or null fail-closed. */
export function normalizeKeyChord(raw: string): string | null {
  if (raw.length === 0 || /\s/.test(raw)) return null;
  const parts = raw.split("+");
  if (parts.some((p) => p.length === 0)) return null;
  const keyToken = parts[parts.length - 1];
  const modTokens = parts.slice(0, -1);
  let ctrl = false;
  let alt = false;
  let shift = false;
  for (const mod of modTokens) {
    const lower = asciiLowerCase(mod);
    if (lower === "ctrl" || lower === "control") {
      if (ctrl) return null;
      ctrl = true;
    } else if (lower === "alt" || lower === "meta" || lower === "opt") {
      if (alt) return null;
      alt = true;
    } else if (lower === "shift") {
      if (shift) return null;
      shift = true;
    } else {
      return null;
    }
  }
  const key = normalizePrimaryKey(keyToken);
  if (!key) return null;
  const prefix = `${ctrl ? "ctrl+" : ""}${alt ? "alt+" : ""}${shift ? "shift+" : ""}`;
  return `${prefix}${key}`;
}

/** Parse space/comma-separated VT key chords fail-closed. */
export function parseKeyChordList(
  raw: string,
): { ok: true; keys: string[] } | { ok: false; message: string } {
  const tokens = raw
    .split(/[\s,]+/)
    .map((part) => part.trim())
    .filter((part) => part.length > 0);
  if (tokens.length === 0) {
    return { ok: false, message: "请输入至少一个按键规范（例如 down、enter、ctrl+c）" };
  }
  const normalized: string[] = [];
  for (const token of tokens) {
    const chord = normalizeKeyChord(token);
    if (!chord) {
      return { ok: false, message: `不支持的按键规范：${token}` };
    }
    normalized.push(chord);
  }
  return { ok: true, keys: normalized };
}

export const MAX_AFTER_KEY_BYTES = 256;
export const DEFAULT_AGENT_EVENTS_LIMIT = 100;
export const MAX_AGENT_EVENTS_LIMIT = 1000;
export const MAX_RETAINED_AGENT_EVENTS = 250;

const AFTER_KEY_CONTROL_RE = /[\u0000-\u001f\u007f-\u009f]/;
const UTF8_ENCODER = new TextEncoder();

/** Mirrors `parse_agent_after_key_query` in `crates/spawn-cli/src/serve.rs`. */
export function validateAfterKey(raw: string): boolean {
  if (raw.length === 0 || AFTER_KEY_CONTROL_RE.test(raw)) {
    return false;
  }
  return UTF8_ENCODER.encode(raw).length <= MAX_AFTER_KEY_BYTES;
}

export function agentsListUrl(includeAll: boolean): string {
  return includeAll ? "/api/agents?all=true" : "/api/agents";
}

export function agentSnapshotUrl(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/snapshot`;
}

export function agentEventsUrl(
  address: string,
  options: { limit?: number; afterKey?: string | null } = {},
): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  const params = new URLSearchParams();
  if (options.limit !== undefined) {
    if (
      !Number.isInteger(options.limit) ||
      options.limit < 1 ||
      options.limit > MAX_AGENT_EVENTS_LIMIT
    ) {
      throw new Error(
        `limit must be an integer between 1 and ${MAX_AGENT_EVENTS_LIMIT}`,
      );
    }
    params.set("limit", String(options.limit));
  }
  if (options.afterKey !== undefined && options.afterKey !== null) {
    if (!validateAfterKey(options.afterKey)) {
      throw new Error(`invalid after_key cursor: ${options.afterKey}`);
    }
    params.set("after_key", options.afterKey);
  }
  const query = params.toString();
  const base = `/api/agents/${encodeURIComponent(address)}/events`;
  return query.length > 0 ? `${base}?${query}` : base;
}

export function agentActionUrl(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/action`;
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

export function agentQueueListUrl(
  address: string,
  options: { all?: boolean; limit?: number } = {},
): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  const params = new URLSearchParams();
  if (options.all) {
    params.set("all", "true");
  }
  if (options.limit !== undefined) {
    if (
      !Number.isInteger(options.limit) ||
      options.limit < 1 ||
      options.limit > MAX_QUEUE_LIST_LIMIT
    ) {
      throw new Error(
        `limit must be an integer between 1 and ${MAX_QUEUE_LIST_LIMIT}`,
      );
    }
    params.set("limit", String(options.limit));
  }
  const base = `/api/agents/${encodeURIComponent(address)}/queue`;
  const query = params.toString();
  return query.length > 0 ? `${base}?${query}` : base;
}

export function agentQueueItemUrl(address: string, id: number): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  if (!validateQueueItemId(id)) {
    throw new Error(`invalid queue item id: ${id}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/queue/${id}`;
}

export function agentQueueReorderUrl(address: string, id: number): string {
  return `${agentQueueItemUrl(address, id)}/reorder`;
}

export function agentQueuePromoteUrl(address: string, id: number): string {
  return `${agentQueueItemUrl(address, id)}/promote`;
}

export function agentQueueRequeueUrl(address: string, id: number): string {
  return `${agentQueueItemUrl(address, id)}/requeue`;
}

export function agentQueueDrainUrl(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/queue/drain`;
}

export function agentEventsSyncUrl(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/events/sync`;
}

// ---------------------------------------------------------------------------
// Fail-Closed Wire Parsers
// ---------------------------------------------------------------------------

type JsonObj = Record<string, unknown>;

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
  const parsed: DiscoveredTerminal = {
    address,
    machine: requireOptionalString(obj, "machine", label),
    name: requireOptionalString(obj, "name", label),
    origin: parseTerminalOrigin(obj.origin, `${label}.origin`),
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

// ---------------------------------------------------------------------------
// Closed HTTP Error Classification & Fetch-Injectable Client
// ---------------------------------------------------------------------------

export type AgentHttpError =
  | { kind: "unauthorized"; message: string }
  | { kind: "forbidden_readonly"; message: string }
  | { kind: "forbidden_external"; message: string }
  | { kind: "forbidden_origin"; message: string }
  | { kind: "not_found"; message: string }
  | {
      kind: "guard_mismatch";
      message: string;
      expectedGuard: string | null;
      actualGuard: string | null;
    }
  | { kind: "unobservable_selection"; message: string }
  | { kind: "idempotency_conflict"; message: string }
  | { kind: "state_conflict"; message: string }
  | { kind: "bad_request"; message: string }
  | { kind: "unavailable"; message: string }
  | { kind: "network"; message: string };

export type AgentResult<T> =
  | { ok: true; data: T }
  | { ok: false; error: AgentHttpError };

export interface AgentResponseLike {
  ok: boolean;
  status: number;
  headers: { get(name: string): string | null };
  json(): Promise<unknown>;
  arrayBuffer(): Promise<ArrayBuffer>;
}

export type AgentFetch = (
  url: string,
  init: RequestInit,
) => Promise<AgentResponseLike>;

export interface AgentEtagEntry<T> {
  etag: string;
  data: T;
}

const GUARD_MISMATCH_RE = /expected\s+(0x[0-9a-fA-F]{1,16}),\s*got\s+(0x[0-9a-fA-F]{1,16})/i;

/** Map an HTTP status + server `error` message into a closed `AgentHttpError` variant. */
export function classifyAgentHttpError(
  status: number | null,
  detail: string,
  access: "read" | "write",
): AgentHttpError {
  if (status === null) {
    return { kind: "network", message: detail || "无法连接到服务端" };
  }
  if (status === 401) {
    return {
      kind: "unauthorized",
      message: detail || "认证已失效（HTTP 401），请重新提供 Token",
    };
  }
  if (status === 403) {
    if (/external/i.test(detail)) {
      return {
        kind: "forbidden_external",
        message: detail || "只读权限禁止访问非 Spawn 托管的外部终端（HTTP 403）",
      };
    }
    if (access === "write" || /read-only viewer/i.test(detail)) {
      return {
        kind: "forbidden_readonly",
        message: detail || "只读权限受限（HTTP 403）：ReadOnlyViewer 禁止执行变更动作",
      };
    }
    return {
      kind: "forbidden_origin",
      message: detail || FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
    };
  }
  if (status === 404) {
    return { kind: "not_found", message: detail || "目标终端不存在或已退出（HTTP 404）" };
  }
  if (status === 409) {
    if (/guard[_ ]mismatch/i.test(detail)) {
      const m = GUARD_MISMATCH_RE.exec(detail);
      return {
        kind: "guard_mismatch",
        message: detail,
        expectedGuard: m ? m[1] : null,
        actualGuard: m ? m[2] : null,
      };
    }
    if (/unobservable_selection|requires styled vt fidelity/i.test(detail)) {
      return { kind: "unobservable_selection", message: detail };
    }
    if (/idempotency key/i.test(detail)) {
      return { kind: "idempotency_conflict", message: detail };
    }
    return { kind: "state_conflict", message: detail || "终端状态冲突（HTTP 409）" };
  }
  if (status === 400 || status === 413 || status === 415) {
    return { kind: "bad_request", message: detail || `请求参数无效（HTTP ${status}）` };
  }
  return {
    kind: "unavailable",
    message: detail || `服务暂不可用（HTTP ${status}）`,
  };
}

async function readErrorDetail(response: AgentResponseLike): Promise<string> {
  try {
    const body = await response.json();
    if (
      body !== null &&
      typeof body === "object" &&
      !Array.isArray(body) &&
      typeof (body as JsonObj).error === "string"
    ) {
      return (body as JsonObj).error as string;
    }
  } catch {
    // Non-JSON error body: fallback to HTTP status message.
  }
  return "";
}

async function getAgentJson<T>(
  fetcher: AgentFetch,
  baseHeaders: Record<string, string>,
  url: string,
  parse: (raw: unknown) => T,
  options: {
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<T>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<T>> {
  const cached = !options.bypassEtag ? options.etagCache?.get(url) : undefined;
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...baseHeaders,
    "Cache-Control": options.bypassEtag ? "no-cache" : "max-age=1",
  };
  if (cached) {
    headers["If-None-Match"] = cached.etag;
  }
  let response: AgentResponseLike;
  try {
    response = await fetcher(url, {
      method: "GET",
      signal: options.signal,
      cache: "no-store",
      headers,
    });
  } catch (cause) {
    if (isAbortError(cause)) throw cause;
    return {
      ok: false,
      error: classifyAgentHttpError(
        null,
        cause instanceof Error ? cause.message : "网络请求失败",
        "read",
      ),
    };
  }
  if (response.status === 304 && cached) {
    await response.arrayBuffer().catch(() => undefined);
    return { ok: true, data: cached.data };
  }
  if (response.status === 401) {
    const detail = await readErrorDetail(response);
    options.onUnauthorized?.();
    return { ok: false, error: classifyAgentHttpError(401, detail, "read") };
  }
  if (!response.ok) {
    const detail = await readErrorDetail(response);
    return {
      ok: false,
      error: classifyAgentHttpError(response.status, detail, "read"),
    };
  }
  let raw: unknown;
  try {
    raw = await response.json();
  } catch {
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: "服务端返回了无法解析的 JSON 响应",
      },
    };
  }
  try {
    const parsed = parse(raw);
    const etag = response.headers.get("ETag");
    if (etag && options.etagCache) {
      options.etagCache.set(url, { etag, data: parsed });
    } else if (options.etagCache) {
      options.etagCache.delete(url);
    }
    return { ok: true, data: parsed };
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: err instanceof Error ? err.message : "响应数据格式校验失败",
      },
    };
  }
}

export async function fetchAgentsWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  includeAll: boolean,
  options: {
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<AgentsListResponse>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentsListResponse>> {
  return getAgentJson(
    fetcher,
    headers,
    agentsListUrl(includeAll),
    parseAgentsListResponse,
    options,
  );
}

export async function fetchAgentSnapshotWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: {
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<TuiSnapshot>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<TuiSnapshot>> {
  if (!validateTerminalAddress(address)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: `非法终端地址：${address}` },
    };
  }
  return getAgentJson(
    fetcher,
    headers,
    agentSnapshotUrl(address),
    parseTuiSnapshot,
    options,
  );
}

export async function fetchAgentEventsWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: {
    limit?: number;
    afterKey?: string | null;
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<FusedEventsReport>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<FusedEventsReport>> {
  if (!validateTerminalAddress(address)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: `非法终端地址：${address}` },
    };
  }
  let url: string;
  try {
    url = agentEventsUrl(address, {
      limit: options.limit,
      afterKey: options.afterKey,
    });
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : "非法事件流查询参数",
      },
    };
  }
  return getAgentJson(fetcher, headers, url, parseFusedEventsReport, {
    signal: options.signal,
    etagCache: options.etagCache,
    bypassEtag: options.bypassEtag,
    onUnauthorized: options.onUnauthorized,
  });
}

async function mutateAgentJson<T>(
  fetcher: AgentFetch,
  baseHeaders: Record<string, string>,
  url: string,
  method: "POST" | "PATCH" | "DELETE",
  parse: (raw: unknown) => T,
  options: {
    body?: unknown;
    idempotencyKey?: string;
    signal?: AbortSignal;
    onUnauthorized?: () => void;
    invalidJsonMessage?: string;
    parseErrorMessage?: string;
  } = {},
): Promise<AgentResult<T>> {
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...baseHeaders,
  };
  const init: RequestInit = {
    method,
    signal: options.signal,
    cache: "no-store",
    headers,
  };
  if (options.idempotencyKey !== undefined) {
    headers["Idempotency-Key"] = options.idempotencyKey;
  }
  if (options.body !== undefined) {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(options.body);
  }
  let response: AgentResponseLike;
  try {
    response = await fetcher(url, init);
  } catch (cause) {
    if (isAbortError(cause)) throw cause;
    return {
      ok: false,
      error: classifyAgentHttpError(
        null,
        cause instanceof Error ? cause.message : "网络请求失败",
        "write",
      ),
    };
  }
  if (response.status === 401) {
    const detail = await readErrorDetail(response);
    options.onUnauthorized?.();
    return { ok: false, error: classifyAgentHttpError(401, detail, "write") };
  }
  if (!response.ok) {
    const detail = await readErrorDetail(response);
    return {
      ok: false,
      error: classifyAgentHttpError(response.status, detail, "write"),
    };
  }
  let raw: unknown;
  try {
    raw = await response.json();
  } catch {
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: options.invalidJsonMessage ?? "服务端返回了无法解析的 JSON 响应",
      },
    };
  }
  try {
    return { ok: true, data: parse(raw) };
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message:
          err instanceof Error
            ? err.message
            : (options.parseErrorMessage ?? "操作结果校验失败"),
      },
    };
  }
}

export async function postAgentActionWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  action: TuiAction,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<TuiActionOutcome>> {
  if (!validateTerminalAddress(address)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: `非法终端地址：${address}` },
    };
  }
  return mutateAgentJson(
    fetcher,
    headers,
    agentActionUrl(address),
    "POST",
    parseTuiActionOutcome,
    {
      body: action,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
      invalidJsonMessage: "服务端返回了无法解析的操作结果",
    },
  );
}

export async function fetchAgentQueueListWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: {
    all?: boolean;
    limit?: number;
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<AgentQueueList>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueList>> {
  if (!validateTerminalAddress(address)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: `非法终端地址：${address}` },
    };
  }
  let url: string;
  try {
    url = agentQueueListUrl(address, {
      all: options.all,
      limit: options.limit,
    });
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : "非法队列查询参数",
      },
    };
  }
  return getAgentJson(fetcher, headers, url, parseAgentQueueList, {
    signal: options.signal,
    etagCache: options.etagCache,
    bypassEtag: options.bypassEtag,
    onUnauthorized: options.onUnauthorized,
  });
}

export async function fetchAgentQueueItemWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: {
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<AgentQueueItem>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueItem>> {
  let url: string;
  try {
    url = agentQueueItemUrl(address, id);
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : "非法队列项参数",
      },
    };
  }
  return getAgentJson(
    fetcher,
    headers,
    url,
    (raw) => parseAgentQueueItem(raw),
    {
      signal: options.signal,
      etagCache: options.etagCache,
      bypassEtag: options.bypassEtag,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueueDispatchWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentQueueDispatchRequest,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  if (!validateTerminalAddress(address)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: `非法终端地址：${address}` },
    };
  }
  if (request.expected_guard !== undefined && request.force) {
    return {
      ok: false,
      error: { kind: "bad_request", message: "expected_guard 与 force=true 不能同时使用" },
    };
  }
  if (
    request.mode === "queue" &&
    (request.expected_guard !== undefined || request.force)
  ) {
    return {
      ok: false,
      error: { kind: "bad_request", message: "queue 模式不接受 expected_guard 或 force" },
    };
  }
  const key = request.key ?? generateQueueIdempotencyKey("webq");
  const keyCheck = validateQueueKey(key);
  if (!keyCheck.ok) {
    return { ok: false, error: { kind: "bad_request", message: keyCheck.message } };
  }
  const allowEmpty = request.mode === "interrupt";
  const rawText = request.text ?? "";
  if (!(allowEmpty && rawText.length === 0)) {
    const textCheck = validateQueueText(rawText, allowEmpty);
    if (!textCheck.ok) {
      return { ok: false, error: { kind: "bad_request", message: textCheck.message } };
    }
  }
  const payload: AgentQueueDispatchRequest = {
    mode: request.mode,
    key,
  };
  if (request.text !== undefined) {
    payload.text = request.text;
  }
  if (request.expected_guard !== undefined) {
    payload.expected_guard = request.expected_guard;
  }
  if (request.force) {
    payload.force = true;
  }
  return mutateAgentJson(
    fetcher,
    headers,
    agentQueueListUrl(address),
    "POST",
    parseAgentQueueDispatchOutcome,
    {
      body: payload,
      idempotencyKey: key,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function patchAgentQueueItemWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  text: string,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueItem>> {
  let url: string;
  try {
    url = agentQueueItemUrl(address, id);
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : "非法队列项参数",
      },
    };
  }
  const textCheck = validateQueueText(text, false);
  if (!textCheck.ok) {
    return { ok: false, error: { kind: "bad_request", message: textCheck.message } };
  }
  const payload: AgentQueueEditRequest = { text };
  return mutateAgentJson(
    fetcher,
    headers,
    url,
    "PATCH",
    parseAgentQueueItemEnvelope,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function deleteAgentQueueItemWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueItem>> {
  let url: string;
  try {
    url = agentQueueItemUrl(address, id);
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : "非法队列项参数",
      },
    };
  }
  return mutateAgentJson(
    fetcher,
    headers,
    url,
    "DELETE",
    parseAgentQueueItemEnvelope,
    {
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueueReorderWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  beforeId: number | null,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueReorderResult>> {
  let url: string;
  try {
    url = agentQueueReorderUrl(address, id);
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : "非法重排参数",
      },
    };
  }
  if (beforeId !== null) {
    if (!validateQueueItemId(beforeId) || beforeId === id) {
      return {
        ok: false,
        error: {
          kind: "bad_request",
          message:
            beforeId === id ? "不能将队列项移动到自身之前" : `无效的 before_id: ${beforeId}`,
        },
      };
    }
  }
  const payload: AgentQueueReorderRequest = { before_id: beforeId };
  return mutateAgentJson(
    fetcher,
    headers,
    url,
    "POST",
    parseAgentQueueReorderResult,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueuePromoteWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  request: AgentQueuePromoteRequest = {},
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  let url: string;
  try {
    url = agentQueuePromoteUrl(address, id);
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : "非法置顶插队参数",
      },
    };
  }
  if (request.expected_guard !== undefined && request.force) {
    return {
      ok: false,
      error: { kind: "bad_request", message: "expected_guard 与 force=true 不能同时使用" },
    };
  }
  const payload: AgentQueuePromoteRequest = {};
  if (request.expected_guard !== undefined) payload.expected_guard = request.expected_guard;
  if (request.force) payload.force = true;
  return mutateAgentJson(
    fetcher,
    headers,
    url,
    "POST",
    parseAgentQueueDispatchOutcome,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueueRequeueWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueItem>> {
  let url: string;
  try {
    url = agentQueueRequeueUrl(address, id);
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : "非法重入队参数",
      },
    };
  }
  return mutateAgentJson(
    fetcher,
    headers,
    url,
    "POST",
    parseAgentQueueItemEnvelope,
    {
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueueDrainWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentQueueDrainRequest = {},
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueDrainOutcome>> {
  if (!validateTerminalAddress(address)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: `非法终端地址：${address}` },
    };
  }
  if (request.expected_guard !== undefined && request.force) {
    return {
      ok: false,
      error: { kind: "bad_request", message: "expected_guard 与 force=true 不能同时使用" },
    };
  }
  const payload: AgentQueueDrainRequest = {};
  if (request.expected_guard !== undefined) payload.expected_guard = request.expected_guard;
  if (request.force) payload.force = true;
  return mutateAgentJson(
    fetcher,
    headers,
    agentQueueDrainUrl(address),
    "POST",
    parseAgentQueueDrainOutcome,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentEventsSyncWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentEventsSyncRequest = {},
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentLedgerSyncSummary>> {
  if (!validateTerminalAddress(address)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: `非法终端地址：${address}` },
    };
  }
  if (
    request.limit !== undefined &&
    (!Number.isInteger(request.limit) ||
      request.limit < 1 ||
      request.limit > MAX_LEDGER_BATCH_EVENTS)
  ) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: `sync limit 须在 1..=${MAX_LEDGER_BATCH_EVENTS} 之间`,
      },
    };
  }
  if (request.after_key !== undefined && !validateAfterKey(request.after_key)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: "无效的 after_key 游标" },
    };
  }
  const payload: AgentEventsSyncRequest = {};
  if (request.limit !== undefined) payload.limit = request.limit;
  if (request.after_key !== undefined) payload.after_key = request.after_key;
  return mutateAgentJson(
    fetcher,
    headers,
    agentEventsSyncUrl(address),
    "POST",
    parseAgentLedgerSyncSummary,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

// ---------------------------------------------------------------------------
// Closed Discriminated Union State Machines (Zero Boolean Combinatorial Bloat)
// ---------------------------------------------------------------------------

export type AgentDiscoveryState =
  | { kind: "loading"; includeAll: boolean }
  | {
      kind: "ready";
      includeAll: boolean;
      agents: DiscoveredTerminal[];
      refreshedAtMs: number;
    }
  /** Refused (401, or any 403): no earlier list is shown, and when it was
   * last read is kept (null when never). */
  | { kind: "unauthorized"; includeAll: boolean; lastReadAtMs: number | null }
  | { kind: "forbidden"; includeAll: boolean; lastReadAtMs: number | null }
  | {
      kind: "error";
      includeAll: boolean;
      /** The failure's kind: what the page words it by, never the server's
       * text. */
      cause: AgentHttpError["kind"];
      previous: DiscoveredTerminal[] | null;
      /** When `previous` was read; null when nothing was. */
      lastReadAtMs: number | null;
    };

export type DiscoveryEvent =
  | { type: "fetch_started"; includeAll: boolean }
  | {
      type: "fetch_succeeded";
      includeAll: boolean;
      agents: DiscoveredTerminal[];
      nowMs: number;
    }
  | { type: "fetch_failed"; includeAll: boolean; error: AgentHttpError };

export function reduceDiscovery(
  state: AgentDiscoveryState,
  event: DiscoveryEvent,
): AgentDiscoveryState {
  const previous =
    state.kind === "ready"
      ? state.agents
      : state.kind === "error"
        ? state.previous
        : null;
  const lastReadAtMs =
    state.kind === "ready" ? state.refreshedAtMs : state.kind === "loading" ? null : state.lastReadAtMs;
  switch (event.type) {
    case "fetch_started":
      // A read again of the same list keeps what is known of it: its last
      // answer, or its failure and when it was last read.
      if (state.includeAll === event.includeAll) {
        return state;
      }
      return { kind: "loading", includeAll: event.includeAll };
    case "fetch_succeeded":
      return {
        kind: "ready",
        includeAll: event.includeAll,
        agents: event.agents,
        refreshedAtMs: event.nowMs,
      };
    case "fetch_failed":
      if (event.error.kind === "unauthorized") {
        return { kind: "unauthorized", includeAll: event.includeAll, lastReadAtMs };
      }
      if (
        event.error.kind === "forbidden_origin" ||
        event.error.kind === "forbidden_readonly" ||
        event.error.kind === "forbidden_external"
      ) {
        return { kind: "forbidden", includeAll: event.includeAll, lastReadAtMs };
      }
      return {
        kind: "error",
        includeAll: event.includeAll,
        cause: event.error.kind,
        previous,
        lastReadAtMs,
      };
  }
}

export type SnapshotLoadState =
  | { kind: "idle" }
  | { kind: "loading"; address: string; previous: TuiSnapshot | null }
  | {
      kind: "ready";
      address: string;
      snapshot: TuiSnapshot;
      capturedAtMs: number;
    }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "forbidden_external"; address: string; message: string }
  | { kind: "not_found"; address: string; message: string }
  | {
      kind: "error";
      address: string;
      message: string;
      previous: TuiSnapshot | null;
    };

export type SnapshotEvent =
  | { type: "cleared" }
  | { type: "selected"; address: string }
  | {
      type: "fetch_succeeded";
      address: string;
      snapshot: TuiSnapshot;
      nowMs: number;
    }
  | { type: "fetch_failed"; address: string; error: AgentHttpError };

function stringArrayEqual(a: readonly string[], b: readonly string[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

function snapshotsEquivalent(a: TuiSnapshot, b: TuiSnapshot): boolean {
  if (a === b) return true;
  if (
    a.guard !== b.guard ||
    a.agent_status !== b.agent_status ||
    a.live_state.state !== b.live_state.state ||
    a.cols !== b.cols ||
    a.rows !== b.rows ||
    a.title !== b.title ||
    a.blocker_visible !== b.blocker_visible ||
    a.choices.length !== b.choices.length ||
    a.fidelity.fidelity !== b.fidelity.fidelity ||
    !stringArrayEqual(a.plain_lines, b.plain_lines)
  ) {
    return false;
  }
  if (a.fidelity.fidelity === "styled_vt" && b.fidelity.fidelity === "styled_vt") {
    return stringArrayEqual(a.fidelity.styled_lines, b.fidelity.styled_lines);
  }
  return true;
}

export function reduceSnapshot(
  state: SnapshotLoadState,
  event: SnapshotEvent,
): SnapshotLoadState {
  switch (event.type) {
    case "cleared":
      return { kind: "idle" };
    case "selected": {
      const sameTarget =
        (state.kind === "ready" || state.kind === "loading" || state.kind === "error") &&
        state.address === event.address;
      const previous = sameTarget
        ? state.kind === "ready"
          ? state.snapshot
          : state.previous
        : null;
      if (state.kind === "ready" && state.address === event.address) {
        return state;
      }
      return { kind: "loading", address: event.address, previous };
    }
    case "fetch_succeeded": {
      if (
        state.kind === "ready" &&
        state.address === event.address &&
        snapshotsEquivalent(state.snapshot, event.snapshot)
      ) {
        if (event.nowMs === state.capturedAtMs || event.nowMs - state.capturedAtMs < 15_000) {
          return state;
        }
        return {
          kind: "ready",
          address: event.address,
          snapshot: state.snapshot,
          capturedAtMs: event.nowMs,
        };
      }
      return {
        kind: "ready",
        address: event.address,
        snapshot: event.snapshot,
        capturedAtMs: event.nowMs,
      };
    }
    case "fetch_failed": {
      if (event.error.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: event.address,
          message: event.error.message,
        };
      }
      if (event.error.kind === "forbidden_external" || event.error.kind === "forbidden_origin") {
        return {
          kind: "forbidden_external",
          address: event.address,
          message: event.error.message,
        };
      }
      if (event.error.kind === "not_found") {
        return {
          kind: "not_found",
          address: event.address,
          message: event.error.message,
        };
      }
      const samePrevious =
        (state.kind === "ready" || state.kind === "loading" || state.kind === "error") &&
        state.address === event.address
          ? state.kind === "ready"
            ? state.snapshot
            : state.previous
          : null;
      return {
        kind: "error",
        address: event.address,
        message: event.error.message,
        previous: samePrevious,
      };
    }
  }
}

export type ConflictRefreshPhase = "refreshing" | "refreshed" | "refresh_failed";

export type ActionSubmissionState =
  | { kind: "idle" }
  | { kind: "submitting"; address: string; action: TuiAction }
  | {
      kind: "succeeded";
      address: string;
      action: TuiAction;
      outcome: TuiActionOutcome;
      completedAtMs: number;
    }
  | {
      kind: "conflict_guard_mismatch";
      address: string;
      attemptedAction: TuiAction;
      staleGuard: string | null;
      reportedGuard: string | null;
      message: string;
      refreshPhase: ConflictRefreshPhase;
      freshGuard: string | null;
    }
  | { kind: "blocked_unobservable_selection"; address: string; message: string }
  | { kind: "forbidden_readonly"; address: string; message: string }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "failed"; address: string; message: string };

export type ActionEvent =
  | { type: "reset" }
  | { type: "submit_started"; address: string; action: TuiAction }
  | {
      type: "submit_succeeded";
      address: string;
      action: TuiAction;
      outcome: TuiActionOutcome;
      nowMs: number;
    }
  | {
      type: "submit_failed";
      address: string;
      action: TuiAction;
      error: AgentHttpError;
    }
  | { type: "conflict_snapshot_refreshed"; address: string; freshGuard: string }
  | { type: "conflict_snapshot_refresh_failed"; address: string };

function guardFromAction(action: TuiAction): string | null {
  if (action.action === "send_text" && action.policy.kind === "only_if") {
    return action.policy.expected_guard;
  }
  if (action.action === "send_keys") {
    return action.expected_guard ?? null;
  }
  return null;
}

export function reduceAction(
  state: ActionSubmissionState,
  event: ActionEvent,
): ActionSubmissionState {
  switch (event.type) {
    case "reset":
      return { kind: "idle" };
    case "submit_started":
      return {
        kind: "submitting",
        address: event.address,
        action: event.action,
      };
    case "submit_succeeded":
      return {
        kind: "succeeded",
        address: event.address,
        action: event.action,
        outcome: event.outcome,
        completedAtMs: event.nowMs,
      };
    case "submit_failed": {
      const err = event.error;
      if (err.kind === "guard_mismatch") {
        return {
          kind: "conflict_guard_mismatch",
          address: event.address,
          attemptedAction: event.action,
          staleGuard: err.expectedGuard ?? guardFromAction(event.action),
          reportedGuard: err.actualGuard,
          message: err.message,
          refreshPhase: "refreshing",
          freshGuard: err.actualGuard,
        };
      }
      if (err.kind === "unobservable_selection") {
        return {
          kind: "blocked_unobservable_selection",
          address: event.address,
          message: err.message,
        };
      }
      if (err.kind === "forbidden_readonly" || err.kind === "forbidden_external" || err.kind === "forbidden_origin") {
        return {
          kind: "forbidden_readonly",
          address: event.address,
          message: err.message,
        };
      }
      if (err.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: event.address,
          message: err.message,
        };
      }
      return {
        kind: "failed",
        address: event.address,
        message: err.message,
      };
    }
    case "conflict_snapshot_refreshed":
      if (
        state.kind === "conflict_guard_mismatch" &&
        state.address === event.address
      ) {
        return {
          ...state,
          refreshPhase: "refreshed",
          freshGuard: event.freshGuard,
        };
      }
      return state;
    case "conflict_snapshot_refresh_failed":
      if (
        state.kind === "conflict_guard_mismatch" &&
        state.address === event.address
      ) {
        return {
          ...state,
          refreshPhase: "refresh_failed",
        };
      }
      return state;
  }
}

// ---------------------------------------------------------------------------
// RBAC Visibility & Fail-Closed Action Capability Evaluators
// ---------------------------------------------------------------------------

/** Client-side defense-in-depth mirror of `DiscoveryScope::SpawnManagedOnly`.
 * Note: `?all=true` controls `include_exited` on the server while External
 * visibility is strictly governed by the caller's RBAC principal. */
export function visibleAgentsForRole(
  agents: readonly DiscoveredTerminal[],
  role: SessionRole,
): DiscoveredTerminal[] {
  if (role.kind === "viewer") {
    return agents.filter((agent) => agent.origin.kind === "spawn_managed");
  }
  return [...agents];
}

export type GuardedDisableReason =
  | "none"
  | "viewer_readonly"
  | "no_snapshot"
  | "terminal_exited"
  | "plain_text_only"
  | "stale_after_action";

export type GuardedCapability =
  | { allowed: true; guard: string }
  | { allowed: false; reason: Exclude<GuardedDisableReason, "none">; message: string };

export interface ActionCapabilities {
  canMutate: boolean;
  readOnlyReason: string | null;
  terminalExited: boolean;
  selectionObservable: boolean;
  guarded: GuardedCapability;
}

const VIEWER_READONLY_MSG =
  "当前为 ReadOnlyViewer 只读会话：仅支持观察 Spawn 受管终端，所有变更操作已禁用。";
const PLAIN_TEXT_GUARDED_MSG =
  "PlainTextOnly 快照缺少 SGR 反显与光标保真度，依赖当前选择/画面的 guarded 动作（only_if / SendKeys）已在 UI 与服务端同时禁止。";
const STALE_AFTER_ACTION_MSG =
  "上一个动作之后的屏幕快照尚未刷新成功，现有 Guard 属于动作之前的屏幕：带 Guard 的动作未发送。请等待下一次快照刷新，或点击「刷新」后重试。";

/** `capabilities` with its guard withheld as stale: the snapshot still says
 * what the terminal is, so what reads no screen goes out as before, and
 * nothing guarded is bound to a guard from before an answered action. */
export function withStaleGuard(capabilities: ActionCapabilities): ActionCapabilities {
  if (!capabilities.guarded.allowed) return capabilities;
  return {
    ...capabilities,
    guarded: { allowed: false, reason: "stale_after_action", message: STALE_AFTER_ACTION_MSG },
  };
}

/** Why a builder made no request. `staleGuard` marks the one refusal a fresh
 * snapshot lifts by itself: the request needs the screen guard, and the guard
 * held is from before an answered action (`stale_after_action`). */
export type BuildRefusal = { ok: false; message: string; staleGuard?: true };

/** The refusal of a request that needs the guard `guarded` withholds. */
function guardRefusal(guarded: Extract<GuardedCapability, { allowed: false }>): BuildRefusal {
  return guarded.reason === "stale_after_action"
    ? { ok: false, message: guarded.message, staleGuard: true }
    : { ok: false, message: guarded.message };
}

/** Compute exact action permissions for the currently selected snapshot & role. */
export function evaluateActionCapabilities(
  role: SessionRole,
  serverReadOnlyRefused: boolean,
  snapshotState: SnapshotLoadState,
  selectedAddress: string | null,
): ActionCapabilities {
  const snapshot = snapshotFromState(snapshotState, selectedAddress);
  const terminalExited = snapshot !== null && snapshot.live_state.state === "exited";
  const selectionObservable =
    snapshot !== null && snapshot.fidelity.fidelity === "styled_vt";

  if (role.kind === "viewer" || serverReadOnlyRefused) {
    return {
      canMutate: false,
      readOnlyReason: VIEWER_READONLY_MSG,
      terminalExited,
      selectionObservable,
      guarded: {
        allowed: false,
        reason: "viewer_readonly",
        message: VIEWER_READONLY_MSG,
      },
    };
  }

  if (!snapshot) {
    return {
      canMutate: false,
      readOnlyReason: null,
      terminalExited: false,
      selectionObservable: false,
      guarded: {
        allowed: false,
        reason: "no_snapshot",
        message: "正在等待终端实时快照加载完成后才能操作。",
      },
    };
  }

  if (terminalExited) {
    return {
      canMutate: false,
      readOnlyReason: null,
      terminalExited: true,
      selectionObservable,
      guarded: {
        allowed: false,
        reason: "terminal_exited",
        message: "目标终端进程已退出，无法发送输入或按键。",
      },
    };
  }

  if (snapshot.fidelity.fidelity !== "styled_vt") {
    return {
      canMutate: true,
      readOnlyReason: null,
      terminalExited: false,
      selectionObservable: false,
      guarded: {
        allowed: false,
        reason: "plain_text_only",
        message: PLAIN_TEXT_GUARDED_MSG,
      },
    };
  }

  return {
    canMutate: true,
    readOnlyReason: null,
    terminalExited: false,
    selectionObservable: true,
    guarded: {
      allowed: true,
      guard: snapshot.guard,
    },
  };
}

export function snapshotFromState(
  state: SnapshotLoadState,
  selectedAddress: string | null,
): TuiSnapshot | null {
  if (selectedAddress === null) return null;
  if (state.kind === "ready") {
    return state.address === selectedAddress &&
      state.snapshot.address === selectedAddress
      ? state.snapshot
      : null;
  }
  if (state.kind === "loading" || state.kind === "error") {
    return state.address === selectedAddress &&
      state.previous !== null &&
      state.previous.address === selectedAddress
      ? state.previous
      : null;
  }
  return null;
}

export interface AgentEventsViewData {
  address: string;
  engine: string | null;
  session: SessionAttachment | null;
  fidelity: EventFidelity;
  summary: AgentObservabilitySummary;
  process_tree: ProcessTreeTelemetry | null;
  latest_key: string | null;
  events: FusedAgentEvent[];
  truncated: boolean;
  cursorResetCount: number;
  lastCursorResetAtMs: number | null;
  refreshedAtMs: number;
}

export type AgentEventsLoadState =
  | { kind: "idle" }
  | { kind: "loading"; address: string; previous: AgentEventsViewData | null }
  | { kind: "ready"; address: string; data: AgentEventsViewData }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "forbidden_external"; address: string; message: string }
  | { kind: "not_found"; address: string; message: string }
  | {
      kind: "error";
      address: string;
      message: string;
      previous: AgentEventsViewData | null;
    };

export type AgentEventsAction =
  | { type: "cleared" }
  | { type: "selected"; address: string }
  | {
      type: "fetch_succeeded";
      address: string;
      requestedAfterKey: string | null;
      report: FusedEventsReport;
      nowMs: number;
      maxEvents?: number;
    }
  | { type: "fetch_failed"; address: string; error: AgentHttpError };

function mergeFusedEvents(
  previous: readonly FusedAgentEvent[],
  incoming: readonly FusedAgentEvent[],
  maxEvents: number,
): FusedAgentEvent[] {
  const cap = Math.max(1, maxEvents);
  const merged = [...previous];
  const indexByKey = new Map<string, number>();
  for (let i = 0; i < merged.length; i += 1) {
    indexByKey.set(merged[i].canonical_key, i);
  }
  for (const ev of incoming) {
    const existingIdx = indexByKey.get(ev.canonical_key);
    if (existingIdx !== undefined) {
      merged[existingIdx] = ev;
    } else {
      indexByKey.set(ev.canonical_key, merged.length);
      merged.push(ev);
    }
  }
  if (merged.length <= cap) return merged;
  return merged.slice(merged.length - cap);
}

function sameJsonValue(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  return JSON.stringify(a) === JSON.stringify(b);
}

export function reduceAgentEvents(
  state: AgentEventsLoadState,
  action: AgentEventsAction,
): AgentEventsLoadState {
  switch (action.type) {
    case "cleared":
      return { kind: "idle" };
    case "selected": {
      if (state.kind === "ready" && state.address === action.address) {
        return state;
      }
      const sameTarget =
        (state.kind === "loading" || state.kind === "error") &&
        state.address === action.address;
      const previous = sameTarget ? state.previous : null;
      return { kind: "loading", address: action.address, previous };
    }
    case "fetch_succeeded": {
      if (action.report.address !== action.address) {
        return state;
      }
      const prevData =
        (state.kind === "ready" ||
          state.kind === "loading" ||
          state.kind === "error") &&
        state.address === action.address
          ? state.kind === "ready"
            ? state.data
            : state.previous
          : null;
      const maxEvents = action.maxEvents ?? MAX_RETAINED_AGENT_EVENTS;
      const replaceWindow =
        action.requestedAfterKey === null ||
        action.report.cursor_reset ||
        prevData === null;
      const nextEvents = mergeFusedEvents(
        replaceWindow ? [] : prevData.events,
        action.report.events,
        maxEvents,
      );
      const nextLatestKey =
        action.report.latest_key !== null
          ? action.report.latest_key
          : replaceWindow
            ? null
            : (prevData?.latest_key ?? null);
      const cursorResetCount =
        (prevData?.cursorResetCount ?? 0) + (action.report.cursor_reset ? 1 : 0);
      const lastCursorResetAtMs = action.report.cursor_reset
        ? action.nowMs
        : (prevData?.lastCursorResetAtMs ?? null);

      if (
        state.kind === "ready" &&
        prevData !== null &&
        !action.report.cursor_reset &&
        action.report.events.length === 0 &&
        nextLatestKey === prevData.latest_key &&
        action.report.fidelity === prevData.fidelity &&
        action.report.engine === prevData.engine &&
        action.report.truncated === prevData.truncated &&
        action.nowMs - prevData.refreshedAtMs < 15_000 &&
        sameJsonValue(prevData.summary, action.report.summary) &&
        sameJsonValue(prevData.process_tree, action.report.process_tree) &&
        sameJsonValue(prevData.session, action.report.session)
      ) {
        return state;
      }

      return {
        kind: "ready",
        address: action.address,
        data: {
          address: action.address,
          engine: action.report.engine,
          session: action.report.session,
          fidelity: action.report.fidelity,
          summary: action.report.summary,
          process_tree: action.report.process_tree,
          latest_key: nextLatestKey,
          events: nextEvents,
          truncated: action.report.truncated,
          cursorResetCount,
          lastCursorResetAtMs,
          refreshedAtMs: action.nowMs,
        },
      };
    }
    case "fetch_failed": {
      if (action.error.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: action.address,
          message: action.error.message,
        };
      }
      if (
        action.error.kind === "forbidden_external" ||
        action.error.kind === "forbidden_origin"
      ) {
        return {
          kind: "forbidden_external",
          address: action.address,
          message: action.error.message,
        };
      }
      if (action.error.kind === "not_found") {
        return {
          kind: "not_found",
          address: action.address,
          message: action.error.message,
        };
      }
      const samePrevious =
        (state.kind === "ready" ||
          state.kind === "loading" ||
          state.kind === "error") &&
        state.address === action.address
          ? state.kind === "ready"
            ? state.data
            : state.previous
          : null;
      return {
        kind: "error",
        address: action.address,
        message: action.error.message,
        previous: samePrevious,
      };
    }
  }
}

export function eventsDataFromState(
  state: AgentEventsLoadState,
  selectedAddress: string | null,
): AgentEventsViewData | null {
  if (selectedAddress === null) return null;
  if (state.kind === "ready") {
    return state.address === selectedAddress &&
      state.data.address === selectedAddress
      ? state.data
      : null;
  }
  if (state.kind === "loading" || state.kind === "error") {
    return state.address === selectedAddress &&
      state.previous !== null &&
      state.previous.address === selectedAddress
      ? state.previous
      : null;
  }
  return null;
}

// ---------------------------------------------------------------------------
// Observability Formatting & View-Model Helpers (ZH / EN)
// ---------------------------------------------------------------------------

export type ObservabilityBadgeTone =
  | "neutral"
  | "info"
  | "success"
  | "warning"
  | "danger"
  | "purple";

export function formatRssKib(kib: number): string {
  const safe = Math.max(0, Math.round(kib));
  if (safe < 1024) return `${safe} KiB`;
  const mib = safe / 1024;
  if (mib < 1024) {
    return mib >= 100 ? `${Math.round(mib)} MiB` : `${mib.toFixed(1)} MiB`;
  }
  return `${(mib / 1024).toFixed(2)} GiB`;
}

export function formatTokenCount(tokens: number): string {
  const safe = Math.max(0, Math.round(tokens));
  if (safe < 1_000) return String(safe);
  if (safe < 1_000_000) return `${(safe / 1_000).toFixed(1)}k`;
  return `${(safe / 1_000_000).toFixed(2)}M`;
}

export function formatDurationCompact(ms: number): string {
  const safe = Math.max(0, Math.round(ms));
  if (safe < 1_000) return `${safe}ms`;
  if (safe < 60_000) return `${(safe / 1_000).toFixed(1)}s`;
  const mins = Math.floor(safe / 60_000);
  const secs = Math.floor((safe % 60_000) / 1_000);
  if (safe < 3_600_000) return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
  const hrs = Math.floor(safe / 3_600_000);
  const remMins = Math.floor((safe % 3_600_000) / 60_000);
  return remMins > 0 ? `${hrs}h ${remMins}m` : `${hrs}h`;
}

export function describeAgentHealth(
  health: AgentHealth,
  locale: Locale,
): {
  label: string;
  detail: string | null;
  tone: ObservabilityBadgeTone;
  live: boolean;
} {
  switch (health.health) {
    case "healthy":
      return {
        label: tr(locale, "健康在线", "Healthy"),
        detail: null,
        tone: "success",
        live: false,
      };
    case "busy":
      return {
        label: tr(locale, "运行中", "Busy"),
        detail: null,
        tone: "info",
        live: true,
      };
    case "blocked":
      return {
        label: tr(locale, "等待确认", "Blocked"),
        detail: health.rule,
        tone: "warning",
        live: false,
      };
    case "stalled":
      return {
        label: tr(locale, "疑似停滞", "Stalled"),
        detail: tr(
          locale,
          `静默 ${formatDurationCompact(health.silent_ms)}`,
          `silent ${formatDurationCompact(health.silent_ms)}`,
        ),
        tone: "warning",
        live: false,
      };
    case "erroring":
      return {
        label: tr(locale, "异常出错", "Erroring"),
        detail: tr(
          locale,
          `${health.error_count} 项错误`,
          `${health.error_count} errors`,
        ),
        tone: "danger",
        live: false,
      };
    case "degraded":
      return {
        label: tr(locale, "观测降级", "Degraded"),
        detail: health.reason,
        tone: "warning",
        live: false,
      };
    case "exited":
      return {
        label: tr(locale, "已退出", "Exited"),
        detail: null,
        tone: "neutral",
        live: false,
      };
  }
}

export function describeSessionDiscovery(
  status: SessionDiscoveryStatus,
  locale: Locale,
): {
  label: string;
  detail: string | null;
  tone: ObservabilityBadgeTone;
} {
  switch (status.status) {
    case "attached":
      return {
        label: tr(locale, "已挂载会话", "Session Attached"),
        detail: `${status.method} · ${status.confidence}`,
        tone: "success",
      };
    case "no_live_pid":
      return {
        label: tr(locale, "无活跃 PID", "No Live PID"),
        detail: null,
        tone: "neutral",
      };
    case "remote_terminal_unscanned":
      return {
        label: tr(locale, "远端未扫描", "Remote Unscanned"),
        detail: null,
        tone: "info",
      };
    case "no_matching_session_file":
      return {
        label: tr(locale, "未匹配会话日志", "No Session File"),
        detail: tr(
          locale,
          `已扫描 ${status.scanned_roots} 个目录`,
          `scanned ${status.scanned_roots} roots`,
        ),
        tone: "neutral",
      };
    case "read_failed":
      return {
        label: tr(locale, "读取失败", "Read Failed"),
        detail: status.reason,
        tone: "warning",
      };
  }
}

export function describeFusedEvent(
  event: FusedAgentEvent,
  locale: Locale,
): {
  badge: string;
  tone: ObservabilityBadgeTone;
  text: string;
  detail: string | null;
} {
  const k = event.kind;
  switch (k.kind) {
    case "session_meta":
      return {
        badge: "meta",
        tone: "purple",
        text: [k.engine, k.model, k.cli_version].filter(Boolean).join(" · ") || tr(locale, "会话元数据", "Session metadata"),
        detail: k.cwd,
      };
    case "turn_started":
      return {
        badge: "turn+",
        tone: "info",
        text: tr(locale, "回合开始", "Turn started"),
        detail: k.turn_id,
      };
    case "turn_completed":
      return {
        badge: k.error ? "turn!" : "turn✓",
        tone: k.error ? "danger" : "success",
        text: k.error
          ? tr(locale, `回合失败：${k.error}`, `Turn failed: ${k.error}`)
          : tr(locale, "回合完成", "Turn completed"),
        detail: k.duration_ms !== null ? formatDurationCompact(k.duration_ms) : k.turn_id,
      };
    case "user_input":
      return {
        badge: tr(locale, "输入", "input"),
        tone: "neutral",
        text: k.summary,
        detail: null,
      };
    case "thinking":
      return {
        badge: tr(locale, "思考", "think"),
        tone: "purple",
        text: k.summary,
        detail: k.duration_ms !== null ? formatDurationCompact(k.duration_ms) : null,
      };
    case "assistant_message":
      return {
        badge: tr(locale, "回复", "reply"),
        tone: "info",
        text: k.summary,
        detail: null,
      };
    case "tool_started":
      return {
        badge: `⚙ ${k.tool_name}`,
        tone: "info",
        text: k.summary || k.tool_name,
        detail: k.tool_call_id,
      };
    case "tool_completed":
      return {
        badge: `${k.ok ? "✓" : "✕"} ${k.tool_name}`,
        tone: k.ok ? "success" : "danger",
        text: k.summary || k.tool_name,
        detail: k.duration_ms !== null ? formatDurationCompact(k.duration_ms) : k.tool_call_id,
      };
    case "usage_recorded": {
      const total = `${formatTokenCount(k.input_tokens)}/${formatTokenCount(k.output_tokens)}`;
      return {
        badge: k.cumulative ? "usage∑" : "usage",
        tone: "neutral",
        text: tr(
          locale,
          `输入/输出 ${total}${k.cache_read_tokens > 0 ? ` · 缓存读 ${formatTokenCount(k.cache_read_tokens)}` : ""}`,
          `in/out ${total}${k.cache_read_tokens > 0 ? ` · cache ${formatTokenCount(k.cache_read_tokens)}` : ""}`,
        ),
        detail: k.model,
      };
    }
    case "prompt_blocked":
      return {
        badge: tr(locale, "阻塞", "blocked"),
        tone: "warning",
        text: `${k.rule} (${k.choices_count})`,
        detail: null,
      };
    case "process_state":
      return {
        badge: "proc",
        tone: k.status === "exited" ? "neutral" : "info",
        text: k.rule ? `${k.status} (${k.rule})` : k.status,
        detail: null,
      };
    case "error_observed":
      return {
        badge: tr(locale, "错误", "error"),
        tone: "danger",
        text: k.message,
        detail: null,
      };
  }
}

// ---------------------------------------------------------------------------
// AR-4C Persistent Queue & Events Ledger State Machines + Helpers
// ---------------------------------------------------------------------------

export function isQueueStatusOpen(status: AgentQueueStatus): boolean {
  return status === "queued" || status === "delivering";
}

export type AgentQueueLoadState =
  | { kind: "idle" }
  | {
      kind: "loading";
      address: string;
      includeClosed: boolean;
      previous: AgentQueueList | null;
    }
  | {
      kind: "ready";
      address: string;
      includeClosed: boolean;
      list: AgentQueueList;
      fetchedAtMs: number;
    }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "forbidden_external"; address: string; message: string }
  | { kind: "not_found"; address: string; message: string }
  | {
      kind: "error";
      address: string;
      includeClosed: boolean;
      message: string;
      previous: AgentQueueList | null;
    };

export type AgentQueueEvent =
  | { type: "cleared" }
  | { type: "selected"; address: string; includeClosed: boolean }
  | {
      type: "fetch_succeeded";
      address: string;
      includeClosed: boolean;
      list: AgentQueueList;
      nowMs: number;
    }
  | {
      type: "item_upserted";
      address: string;
      item: AgentQueueItem;
      nowMs: number;
    }
  | {
      type: "items_replaced";
      address: string;
      items: AgentQueueItem[];
      nowMs: number;
    }
  | {
      type: "fetch_failed";
      address: string;
      includeClosed: boolean;
      error: AgentHttpError;
    };

function previousQueueForAddress(
  state: AgentQueueLoadState,
  address: string,
): AgentQueueList | null {
  if (state.kind === "ready" && state.address === address) {
    return state.list;
  }
  if (
    (state.kind === "loading" || state.kind === "error") &&
    state.address === address &&
    state.previous !== null &&
    state.previous.address === address
  ) {
    return state.previous;
  }
  return null;
}

export function reduceAgentQueue(
  state: AgentQueueLoadState,
  event: AgentQueueEvent,
): AgentQueueLoadState {
  switch (event.type) {
    case "cleared":
      return { kind: "idle" };
    case "selected": {
      if (
        state.kind === "ready" &&
        state.address === event.address &&
        state.includeClosed === event.includeClosed
      ) {
        return state;
      }
      return {
        kind: "loading",
        address: event.address,
        includeClosed: event.includeClosed,
        previous: previousQueueForAddress(state, event.address),
      };
    }
    case "fetch_succeeded": {
      if (event.list.address !== event.address) {
        return state;
      }
      if (
        state.kind === "ready" &&
        state.address === event.address &&
        state.includeClosed === event.includeClosed &&
        event.nowMs - state.fetchedAtMs < 15_000 &&
        sameJsonValue(state.list, event.list)
      ) {
        return state;
      }
      return {
        kind: "ready",
        address: event.address,
        includeClosed: event.includeClosed,
        list: event.list,
        fetchedAtMs: event.nowMs,
      };
    }
    case "item_upserted": {
      if (event.item.terminal_address !== event.address) {
        return state;
      }
      const prev = previousQueueForAddress(state, event.address);
      const includeClosed =
        "includeClosed" in state ? state.includeClosed : false;
      if (!prev) {
        if (!includeClosed && !isQueueStatusOpen(event.item.status)) {
          return state;
        }
        return {
          kind: "ready",
          address: event.address,
          includeClosed,
          list: {
            address: event.address,
            count: 1,
            queued_count: event.item.status === "queued" ? 1 : 0,
            items: [event.item],
          },
          fetchedAtMs: event.nowMs,
        };
      }
      const existsIdx = prev.items.findIndex((i) => i.id === event.item.id);
      let nextItems: AgentQueueItem[];
      if (!includeClosed && !isQueueStatusOpen(event.item.status)) {
        nextItems = prev.items.filter((i) => i.id !== event.item.id);
      } else if (existsIdx >= 0) {
        nextItems = [...prev.items];
        nextItems[existsIdx] = event.item;
      } else {
        nextItems = [...prev.items, event.item];
      }
      return {
        kind: "ready",
        address: event.address,
        includeClosed,
        list: {
          address: event.address,
          count: nextItems.length,
          queued_count: nextItems.filter((i) => i.status === "queued").length,
          items: nextItems,
        },
        fetchedAtMs: event.nowMs,
      };
    }
    case "items_replaced": {
      const includeClosed =
        "includeClosed" in state ? state.includeClosed : false;
      const filtered = includeClosed
        ? [...event.items]
        : event.items.filter((i) => isQueueStatusOpen(i.status));
      return {
        kind: "ready",
        address: event.address,
        includeClosed,
        list: {
          address: event.address,
          count: filtered.length,
          queued_count: filtered.filter((i) => i.status === "queued").length,
          items: filtered,
        },
        fetchedAtMs: event.nowMs,
      };
    }
    case "fetch_failed": {
      if (event.error.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: event.address,
          message: event.error.message,
        };
      }
      if (
        event.error.kind === "forbidden_external" ||
        event.error.kind === "forbidden_origin"
      ) {
        return {
          kind: "forbidden_external",
          address: event.address,
          message: event.error.message,
        };
      }
      if (event.error.kind === "not_found") {
        return {
          kind: "not_found",
          address: event.address,
          message: event.error.message,
        };
      }
      return {
        kind: "error",
        address: event.address,
        includeClosed: event.includeClosed,
        message: event.error.message,
        previous: previousQueueForAddress(state, event.address),
      };
    }
  }
}

export function queueListFromState(
  state: AgentQueueLoadState,
  selectedAddress: string | null,
): AgentQueueList | null {
  if (selectedAddress === null) return null;
  if (state.kind === "ready") {
    return state.address === selectedAddress &&
      state.list.address === selectedAddress
      ? state.list
      : null;
  }
  if (state.kind === "loading" || state.kind === "error") {
    return state.address === selectedAddress &&
      state.previous !== null &&
      state.previous.address === selectedAddress
      ? state.previous
      : null;
  }
  return null;
}

export type QueueMutationOp =
  | "dispatch"
  | "edit"
  | "cancel"
  | "reorder"
  | "promote"
  | "requeue"
  | "drain";

export type QueueMutationState =
  | { kind: "idle" }
  | { kind: "submitting"; address: string; op: QueueMutationOp }
  | {
      kind: "succeeded";
      address: string;
      op: QueueMutationOp;
      message: string;
      atMs: number;
    }
  | { kind: "conflict_idempotency"; address: string; op: QueueMutationOp; message: string }
  | {
      kind: "conflict_guard_mismatch";
      address: string;
      op: QueueMutationOp;
      expectedGuard: string | null;
      actualGuard: string | null;
      message: string;
    }
  | { kind: "conflict_state"; address: string; op: QueueMutationOp; message: string }
  | { kind: "forbidden_readonly"; address: string; message: string }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "failed"; address: string; op: QueueMutationOp; message: string };

export type QueueMutationEvent =
  | { type: "reset" }
  | { type: "started"; address: string; op: QueueMutationOp }
  | {
      type: "succeeded";
      address: string;
      op: QueueMutationOp;
      message: string;
      nowMs: number;
    }
  | {
      type: "failed";
      address: string;
      op: QueueMutationOp;
      error: AgentHttpError;
    };

export function reduceQueueMutation(
  _state: QueueMutationState,
  event: QueueMutationEvent,
): QueueMutationState {
  switch (event.type) {
    case "reset":
      return { kind: "idle" };
    case "started":
      return { kind: "submitting", address: event.address, op: event.op };
    case "succeeded":
      return {
        kind: "succeeded",
        address: event.address,
        op: event.op,
        message: event.message,
        atMs: event.nowMs,
      };
    case "failed": {
      const err = event.error;
      if (err.kind === "idempotency_conflict") {
        return {
          kind: "conflict_idempotency",
          address: event.address,
          op: event.op,
          message: err.message,
        };
      }
      if (err.kind === "guard_mismatch") {
        return {
          kind: "conflict_guard_mismatch",
          address: event.address,
          op: event.op,
          expectedGuard: err.expectedGuard,
          actualGuard: err.actualGuard,
          message: err.message,
        };
      }
      if (
        err.kind === "state_conflict" ||
        err.kind === "unobservable_selection"
      ) {
        return {
          kind: "conflict_state",
          address: event.address,
          op: event.op,
          message: err.message,
        };
      }
      if (
        err.kind === "forbidden_readonly" ||
        err.kind === "forbidden_external" ||
        err.kind === "forbidden_origin"
      ) {
        return {
          kind: "forbidden_readonly",
          address: event.address,
          message: err.message,
        };
      }
      if (err.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: event.address,
          message: err.message,
        };
      }
      return {
        kind: "failed",
        address: event.address,
        op: event.op,
        message: err.message,
      };
    }
  }
}

export type EventsSyncState =
  | { kind: "idle" }
  | { kind: "syncing"; address: string }
  | {
      kind: "succeeded";
      address: string;
      summary: AgentLedgerSyncSummary;
      syncedAtMs: number;
    }
  | { kind: "forbidden_readonly"; address: string; message: string }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "failed"; address: string; message: string };

export type EventsSyncEvent =
  | { type: "reset" }
  | { type: "started"; address: string }
  | {
      type: "succeeded";
      address: string;
      summary: AgentLedgerSyncSummary;
      nowMs: number;
    }
  | { type: "failed"; address: string; error: AgentHttpError };

export function reduceEventsSync(
  _state: EventsSyncState,
  event: EventsSyncEvent,
): EventsSyncState {
  switch (event.type) {
    case "reset":
      return { kind: "idle" };
    case "started":
      return { kind: "syncing", address: event.address };
    case "succeeded":
      return {
        kind: "succeeded",
        address: event.address,
        summary: event.summary,
        syncedAtMs: event.nowMs,
      };
    case "failed":
      if (
        event.error.kind === "forbidden_readonly" ||
        event.error.kind === "forbidden_external" ||
        event.error.kind === "forbidden_origin"
      ) {
        return {
          kind: "forbidden_readonly",
          address: event.address,
          message: event.error.message,
        };
      }
      if (event.error.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: event.address,
          message: event.error.message,
        };
      }
      return {
        kind: "failed",
        address: event.address,
        message: event.error.message,
      };
  }
}

export type QueueGuardOption = "none" | "expected_guard" | "force";

/** The guard fields of a queue request that delivers to the terminal now
 * (dispatch, drain, promote). `expected_guard` fails closed where
 * `capabilities` withholds the guard: the request is never sent unguarded in
 * its place, and never on a guard from before an answered action. */
export function buildQueueGuardFields(
  guardOption: QueueGuardOption,
  capabilities: ActionCapabilities,
): { ok: true; fields: { expected_guard?: string; force?: boolean } } | BuildRefusal {
  switch (guardOption) {
    case "none":
      return { ok: true, fields: {} };
    case "force":
      return { ok: true, fields: { force: true } };
    case "expected_guard":
      return capabilities.guarded.allowed
        ? { ok: true, fields: { expected_guard: capabilities.guarded.guard } }
        : guardRefusal(capabilities.guarded);
  }
}

/** True when an answered queue request that can deliver (dispatch, drain,
 * promote) may have reached its terminal: it delivered or interrupted, or it
 * failed and nothing says it did not. Only an answer that says the item merely
 * waits in the queue leaves the screen, and so the guard held, as it was. */
export function queueAnswerTouchedTerminal(
  res: AgentResult<AgentQueueDispatchOutcome | AgentQueueDrainOutcome>,
): boolean {
  if (!res.ok) return true;
  const outcome = res.data;
  if (outcome.delivery !== null) return true;
  return "drained" in outcome ? outcome.drained : outcome.dispatched || outcome.interrupt !== null;
}

/** What makes a queue dispatch the request it is, as the server keeps it under
 * the request's idempotency key: the terminal, the mode and the text. The same
 * key with any other of the three is the server's 409. The guard is no part of
 * it: it says when the request may be delivered, and the same request sent
 * again under another guard is still a replay. */
export interface QueueRequestIdentity {
  address: string;
  mode: AgentQueueMode;
  text: string;
}

/** What a view knows of an idempotency key it has sent a dispatch with. */
export type QueueKeyUse =
  /** It left with `request`, and no answer says the server took it: the
   * request may have been lost, refused, or kept. Sending `request` again
   * under this key is the retry the key exists for. */
  | { kind: "sent"; request: QueueRequestIdentity }
  /** The server took the request: the key is spent. */
  | { kind: "taken" };

/** True when a dispatch of `request` may leave with a key of this history
 * (`undefined`: a key this view never sent). A key sent as one request serves
 * no other one, and a key the server took serves none. */
export function queueKeyServes(
  use: QueueKeyUse | undefined,
  request: QueueRequestIdentity,
): boolean {
  if (use === undefined) return true;
  switch (use.kind) {
    case "sent":
      return (
        use.request.address === request.address &&
        use.request.mode === request.mode &&
        use.request.text === request.text
      );
    case "taken":
      return false;
  }
}

/** The idempotency key a composer holds for its next dispatch, and who put it
 * there. Each entry is its own value: an answer retires the entry its dispatch
 * left with, never one put there since, even one of the same key. */
export interface HeldQueueKey {
  /** `auto`: the view generated it, and the view replaces it when it no longer
   * serves the request leaving. `manual`: the operator typed it, and it leaves
   * as typed, whatever this view has sent it with before: sending a request
   * again under its own key is the replay the operator asked for, and a key
   * that does not fit the request is the server's 409 to say, not the view's
   * to hide behind another key. */
  origin: "auto" | "manual";
  key: string;
}

/** A key of the view's own making, for a request not sent yet. */
export function freshQueueKey(): HeldQueueKey {
  return { origin: "auto", key: generateQueueIdempotencyKey() };
}

/** The key a dispatch of `request` leaves with, given the key held and what
 * this view has sent under each key so far. The operator's key is the key
 * typed, without the blanks around it (the `Idempotency-Key` header cannot
 * carry them, and the server refuses a header that differs from the body). The
 * view's own key leaves only if it serves the request; a fresh one replaces it
 * otherwise. */
export function queueKeyLeaving(
  held: HeldQueueKey,
  uses: ReadonlyMap<string, QueueKeyUse>,
  request: QueueRequestIdentity,
): HeldQueueKey {
  switch (held.origin) {
    case "manual": {
      const key = held.key.trim();
      return key === held.key ? held : { origin: "manual", key };
    }
    case "auto":
      return queueKeyServes(uses.get(held.key), request) ? held : freshQueueKey();
  }
}

/** Build fail-closed `POST /api/agents/<addr>/queue` payload honoring RBAC and mode rules. */
export function buildQueueDispatchRequest(params: {
  mode: AgentQueueMode;
  text: string;
  key: string;
  guardOption: QueueGuardOption;
  capabilities: ActionCapabilities;
}): { ok: true; request: AgentQueueDispatchRequest } | BuildRefusal {
  if (params.capabilities.readOnlyReason !== null) {
    return { ok: false, message: params.capabilities.readOnlyReason };
  }
  if (params.mode !== "queue") {
    if (!params.capabilities.canMutate) {
      return {
        ok: false,
        message: params.capabilities.terminalExited
          ? `终端已退出，不能以 ${params.mode} 模式即时投递（可改用 queue 持久化入队）`
          : "终端快照尚未就绪",
      };
    }
  }
  if (params.mode === "queue" && params.guardOption !== "none") {
    return {
      ok: false,
      message: "queue 模式不接受 ScreenGuard (expected_guard) 或强制发送 (force)",
    };
  }
  const keyCheck = validateQueueKey(params.key);
  if (!keyCheck.ok) {
    return keyCheck;
  }
  const allowEmpty = params.mode === "interrupt";
  if (!(allowEmpty && params.text.length === 0)) {
    const textCheck = validateQueueText(params.text, allowEmpty);
    if (!textCheck.ok) {
      return textCheck;
    }
  }
  const request: AgentQueueDispatchRequest = {
    mode: params.mode,
    key: params.key,
  };
  if (params.text.length > 0 || !allowEmpty) {
    request.text = params.text;
  }
  const guard = buildQueueGuardFields(params.guardOption, params.capabilities);
  if (!guard.ok) return guard;
  return { ok: true, request: { ...request, ...guard.fields } };
}

export function describeQueueMode(
  mode: AgentQueueMode,
  locale: Locale,
): { label: string; hint: string; tone: ObservabilityBadgeTone } {
  switch (mode) {
    case "auto":
      return {
        label: "auto",
        hint: tr(
          locale,
          "终端空闲且队列为空时立即发送，否则持久入队",
          "Deliver now if idle and queue empty; otherwise enqueue persistently",
        ),
        tone: "info",
      };
    case "steer":
      return {
        label: "steer",
        hint: tr(
          locale,
          "如代理忙碌则先中断再立即插队发送",
          "Interrupt active turn if busy and deliver immediately",
        ),
        tone: "purple",
      };
    case "queue":
      return {
        label: "queue",
        hint: tr(
          locale,
          "不打扰当前回合，持久化追加到队尾",
          "Append persistently to tail without disturbing current turn",
        ),
        tone: "neutral",
      };
    case "interrupt":
      return {
        label: "interrupt",
        hint: tr(
          locale,
          "发送终端中断信号（可选附带后续指令文本）",
          "Send terminal interrupt (optional follow-up text)",
        ),
        tone: "warning",
      };
  }
}

export function describeQueueStatus(
  status: AgentQueueStatus,
  locale: Locale,
): { label: string; tone: ObservabilityBadgeTone; live: boolean } {
  switch (status) {
    case "queued":
      return { label: tr(locale, "排队中", "queued"), tone: "info", live: false };
    case "delivering":
      return { label: tr(locale, "投递中", "delivering"), tone: "warning", live: true };
    case "delivered":
      return { label: tr(locale, "已送达", "delivered"), tone: "success", live: false };
    case "cancelled":
      return { label: tr(locale, "已取消", "cancelled"), tone: "neutral", live: false };
    case "failed":
      return { label: tr(locale, "失败", "failed"), tone: "danger", live: false };
  }
}

export interface QueueLeaseView {
  claimedAtMs: number;
  leaseMs: number;
  expiresAtMs: number;
  elapsedMs: number;
  remainingMs: number;
  expired: boolean;
  label: string;
}

export function describeQueueLease(
  item: AgentQueueItem,
  nowMs: number,
  locale: Locale,
): QueueLeaseView | null {
  if (item.status !== "delivering" || item.claimed_at_ms === null) {
    return null;
  }
  const leaseMs = Math.max(1_000, item.lease_ms);
  const elapsedMs = Math.max(0, nowMs - item.claimed_at_ms);
  const expiresAtMs = item.claimed_at_ms + leaseMs;
  const remainingMs = Math.max(0, expiresAtMs - nowMs);
  const expired = remainingMs === 0;
  return {
    claimedAtMs: item.claimed_at_ms,
    leaseMs,
    expiresAtMs,
    elapsedMs,
    remainingMs,
    expired,
    label: expired
      ? tr(
          locale,
          `租约已超时 (${formatDurationCompact(elapsedMs)})`,
          `Lease expired (${formatDurationCompact(elapsedMs)})`,
        )
      : tr(
          locale,
          `租约生效中 · 剩余 ${formatDurationCompact(remainingMs)}`,
          `Lease active · ${formatDurationCompact(remainingMs)} left`,
        ),
  };
}

export type ReorderDirection = "up" | "down" | "top" | "bottom";

/** Compute `before_id` (`number | null`) for `POST .../queue/<id>/reorder` over open `queued` items. */
export function computeReorderTargetBeforeId(
  items: readonly AgentQueueItem[],
  itemId: number,
  direction: ReorderDirection,
): { ok: true; beforeId: number | null } | { ok: false } {
  const queued = items.filter((item) => item.status === "queued");
  const idx = queued.findIndex((item) => item.id === itemId);
  if (idx < 0 || queued.length < 2) {
    return { ok: false };
  }
  switch (direction) {
    case "top":
      return idx === 0 ? { ok: false } : { ok: true, beforeId: queued[0].id };
    case "up":
      return idx === 0 ? { ok: false } : { ok: true, beforeId: queued[idx - 1].id };
    case "down":
      if (idx === queued.length - 1) return { ok: false };
      return idx + 2 < queued.length
        ? { ok: true, beforeId: queued[idx + 2].id }
        : { ok: true, beforeId: null };
    case "bottom":
      return idx === queued.length - 1 ? { ok: false } : { ok: true, beforeId: null };
  }
}

export type SendPolicyMode =
  | "only_if_guard"
  | "only_if_guard_idle"
  | "only_if_guard_working"
  | "when_unblocked"
  | "force_even_if_blocked"
  | "only_if_idle"
  | "only_if_working";

export function isGuardedPolicyMode(mode: SendPolicyMode): boolean {
  return (
    mode === "only_if_guard" ||
    mode === "only_if_guard_idle" ||
    mode === "only_if_guard_working"
  );
}

/**
 * Default delivery policy for ordinary freeform composer text on the explicit
 * `直发`/direct path (and the policy the displayed-screen preflight uses).
 *
 * Every snapshot rendered through the styled terminal path (`styled_vt`)
 * carries a screen guard, so direct text is bound to the screen on show with
 * `only_if_guard`. The view pins the guard captured at click time and refuses
 * inside the serialized action chain if the screen moved before the action's
 * turn; the guard rotation of live spinner ticks is therefore handled by the
 * default `自动`/auto queue intent (which sends no guard unless the switch is
 * on), not by weakening the direct path. Plain-text-only snapshots cannot
 * carry a guard at all, so they take the ungated `when_unblocked` policy.
 */
export function defaultSendPolicyMode(snapshot: TuiSnapshot | null): SendPolicyMode {
  if (snapshot !== null && snapshot.fidelity.fidelity === "styled_vt") {
    return "only_if_guard";
  }
  return "when_unblocked";
}

// ---------------------------------------------------------------------------
// One-click TUI choices: the chord sequence that activates a rendered choice
// ---------------------------------------------------------------------------

/**
 * The choice footer grammar emitted by `crates/spawn-core/src/screen.rs`
 * (`choice_footer`):
 *   `Select with numbers [<lo>-<hi>]. Then Enter to submit or Escape to cancel:`
 * optionally followed by a short (`<= 80` chars) line containing
 * `Esc to cancel`. The web parser mirrors the Rust grammar exactly so the
 * click chords match what the TUI actually expects.
 */
export const CHOICE_FOOTER_PREFIX = "Select with numbers [";
export const CHOICE_FOOTER_SUFFIX = "]. Then Enter to submit or Escape to cancel:";
export const CHOICE_CANCEL_HINT = "Esc to cancel";
export const CHOICE_CANCEL_HINT_MAX_LEN = 80;

export interface ChoiceFooterRange {
  lo: number;
  hi: number;
}

/** Parse the numeric range out of one footer line. Returns null unless the
 * line matches the fixed footer grammar with a valid `lo-hi` range and no
 * trailing text other than an optional cancel hint. */
export function parseChoiceFooterRange(line: string): ChoiceFooterRange | null {
  const trimmed = line.trim();
  if (!trimmed.startsWith(CHOICE_FOOTER_PREFIX)) return null;
  const rest = trimmed.slice(CHOICE_FOOTER_PREFIX.length);
  const end = rest.indexOf(CHOICE_FOOTER_SUFFIX);
  if (end < 0) return null;
  const rangeText = rest.slice(0, end).trim();
  const after = rest.slice(end + CHOICE_FOOTER_SUFFIX.length).trim();
  if (after.length > 0 && !after.includes(CHOICE_CANCEL_HINT)) return null;
  const match = /^(\d+)\s*-\s*(\d+)$/.exec(rangeText);
  if (match === null) return null;
  const lo = Number(match[1]);
  const hi = Number(match[2]);
  if (!Number.isInteger(lo) || !Number.isInteger(hi) || lo < 1 || hi < lo) {
    return null;
  }
  return { lo, hi };
}

/** Find the active choice footer range in the snapshot's trailing non-empty
 * plain lines, including the two-line form where a short `Esc to cancel`
 * hint sits below the footer. Mirrors `choice_footer` in screen.rs. */
export function choiceFooterRange(lines: readonly string[]): ChoiceFooterRange | null {
  const nonEmpty = lines.map((line) => line.trim()).filter((line) => line.length > 0);
  if (nonEmpty.length === 0) return null;
  const last = nonEmpty[nonEmpty.length - 1];
  const direct = parseChoiceFooterRange(last);
  if (direct !== null) return direct;
  if (nonEmpty.length >= 2) {
    const hint = last;
    // Rust's `choice_footer` checks `hint.len() <= 80`, and `str::len` is
    // UTF-8 BYTE length; JS `string.length` counts UTF-16 units and would
    // admit a multibyte hint far over the byte budget.
    if (
      hint.includes(CHOICE_CANCEL_HINT) &&
      UTF8_ENCODER.encode(hint).length <= CHOICE_CANCEL_HINT_MAX_LEN
    ) {
      const above = parseChoiceFooterRange(nonEmpty[nonEmpty.length - 2]);
      if (above !== null) return above;
    }
  }
  return null;
}

/**
 * The guarded key chord sequence that activates one rendered TUI choice when
 * the operator clicks it, resolved against the exact snapshot on show.
 *
 * The result is `null` whenever a click-derived sequence would be unsound;
 * the caller then disables the choice or surfaces guidance to the Keys /
 * Take over drawer. The rules, in order:
 *
 * 1. An active prompt is required (`agent_status === "blocked"` or
 *    `blocker_visible`); a menu-shaped snapshot that is not a prompt must not
 *    be answered by a click.
 * 2. The target must resolve to exactly one snapshot choice by the exact
 *    `(line_index, index, label)` identity triple — zero or several matches
 *    means the click belongs to a stale or ambiguous menu.
 * 3. The target's numeric index must be an integer in `1..=9` (the only
 *    numeric hotkeys the Rust parser emits) and unique among the snapshot's
 *    choices. Unnumbered rows are glyph-only selection rows the parser emits
 *    without a number; arrow-walking them by index is unsound, so they are
 *    rejected.
 * 4. Case A — an explicit digit+Enter footer with a `[<lo>-<hi>]` range is
 *    authoritative for the whole pane: a target inside it returns
 *    `[String(index), "enter"]`; a target outside it (for example a stray
 *    `3.` transcript row above a live `[1-2]` footer) returns `null` at once
 *    and never falls through to the arrow heuristic.
 * 5. Case B — otherwise, when the choices are ONE clean contiguous menu in
 *    line (parse) order: every choice is numbered (no mixed glyph-only
 *    rows), the indices are exactly `1..=N` in ascending `line_index` order
 *    (pane-wide numbering such as `[3,1,2]` fails closed), adjacent rows
 *    are within three line rows of each other (wrapped description lines
 *    allowed; a transcript/menu gap rejected), and exactly one
 *    `selected` anchor exists. Walk Up/Down by the positional delta in
 *    that line order and confirm with Enter.
 * 6. Otherwise `null` (a disabled/unavailable choice; the tooltip guides the
 *    operator to the Keys / Take over drawer).
 */
export function choiceClickChords(
  snapshot: TuiSnapshot,
  target: TuiChoice,
): string[] | null {
  if (snapshot.agent_status !== "blocked" && !snapshot.blocker_visible) {
    return null;
  }

  const matches = snapshot.choices.filter(
    (choice) =>
      choice.line_index === target.line_index &&
      choice.index === target.index &&
      choice.label === target.label,
  );
  if (matches.length !== 1) return null;
  const resolved = matches[0];

  const targetIndex = resolved.index;
  if (
    targetIndex === null ||
    !Number.isInteger(targetIndex) ||
    targetIndex < 1 ||
    targetIndex > 9
  ) {
    return null;
  }
  // A duplicated hotkey number makes the digit ambiguous; never guess.
  if (snapshot.choices.filter((choice) => choice.index === targetIndex).length !== 1) {
    return null;
  }

  // Case A: the footer's explicit range governs the pane. A non-null footer
  // is a complete answer grammar, so an out-of-range target fails closed
  // instead of being re-interpreted by the arrow-walk heuristic.
  const footer = choiceFooterRange(snapshot.plain_lines);
  if (footer !== null) {
    return targetIndex >= footer.lo && targetIndex <= footer.hi
      ? [String(targetIndex), "enter"]
      : null;
  }

  // Case B: a single clean contiguous numbered menu in line order.
  const numbered = snapshot.choices.filter(
    (choice): choice is TuiChoice & { index: number } =>
      typeof choice.index === "number" &&
      Number.isInteger(choice.index) &&
      choice.index >= 1 &&
      choice.index <= 9,
  );
  if (numbered.length < 2 || numbered.length !== snapshot.choices.length) {
    // Fewer than two hotkeys, or unnumbered glyph-only rows mixed in: the
    // row walk would cross rows the numbering does not describe.
    return null;
  }
  // Order by the snapshot's parse order (line_index), never by the numeric
  // index: pane-wide numbering can arrive as [3, 1, 2] in screen order.
  const ordered = [...numbered].sort((a, b) => a.line_index - b.line_index);
  const oneToNInLineOrder = ordered.every((choice, pos) => choice.index === pos + 1);
  const contiguousLineBlock = ordered.every(
    (choice, pos) =>
      pos === 0 ||
      (choice.line_index > ordered[pos - 1].line_index &&
        choice.line_index - ordered[pos - 1].line_index <= 3),
  );
  if (!oneToNInLineOrder || !contiguousLineBlock) {
    return null;
  }
  const anchors = ordered.filter((choice) => choice.selected);
  if (anchors.length !== 1) {
    return null;
  }
  const anchor = anchors[0];
  // Identity findIndex: `resolved`/`anchor` are the exact objects from the
  // filtered arrays, and avoids the `index: number | null` vs `number`
  // mismatch that `Array.indexOf`'s parameter type would reject.
  const resolvedPos = ordered.findIndex((choice) => choice === resolved);
  const anchorPos = ordered.findIndex((choice) => choice === anchor);
  const delta = resolvedPos - anchorPos;
  if (delta === 0) return ["enter"];
  const stepKey = delta > 0 ? "down" : "up";
  return [...Array.from({ length: Math.abs(delta) }, () => stepKey), "enter"];
}

/**
 * Click-time guard pin for a screen-bound action. The handler captures the
 * guard of the snapshot on show (`clickedGuard`) before the serialized action
 * chain reaches its turn; the builder calls this with the capabilities bound
 * to the newest snapshot at link time. Returns a {@link BuildRefusal} when the
 * action must not leave (guard missing, withheld as stale, or changed to a
 * later screen), or `null` when the pinned guard is still the live one. The
 * stale-after-action refusal keeps its `staleGuard` marker so the view shows
 * the standard stale-guard banner; every other mismatch is a plain failed
 * action with the caller's "screen changed" message — never a downgrade to an
 * ungated send.
 */
export function pinnedGuardRefusal(
  capabilities: ActionCapabilities,
  clickedGuard: string | null,
  changedMessage: string,
): BuildRefusal | null {
  if (
    clickedGuard !== null &&
    capabilities.guarded.allowed &&
    capabilities.guarded.guard === clickedGuard
  ) {
    return null;
  }
  if (!capabilities.guarded.allowed && capabilities.guarded.reason === "stale_after_action") {
    return guardRefusal(capabilities.guarded);
  }
  return { ok: false, message: changedMessage };
}

export function buildSendTextAction(params: {
  text: string;
  mode: SendPolicyMode;
  waitTimeoutMs?: number;
  capabilities: ActionCapabilities;
}): { ok: true; action: TuiAction } | BuildRefusal {
  if (!params.capabilities.canMutate) {
    return {
      ok: false,
      message:
        params.capabilities.readOnlyReason ??
        (params.capabilities.terminalExited
          ? "终端已退出，不能发送文本"
          : "终端尚未就绪"),
    };
  }
  if (params.text.length === 0) {
    return { ok: false, message: "输入内容不能为空" };
  }
  if (
    params.waitTimeoutMs !== undefined &&
    (!Number.isInteger(params.waitTimeoutMs) ||
      params.waitTimeoutMs < 1 ||
      params.waitTimeoutMs > 120_000)
  ) {
    return { ok: false, message: "等待超时需在 1..=120000 ms 之间" };
  }

  let policy: SendPolicy;
  if (isGuardedPolicyMode(params.mode)) {
    if (!params.capabilities.guarded.allowed) {
      return guardRefusal(params.capabilities.guarded);
    }
    const guard = params.capabilities.guarded.guard;
    if (params.mode === "only_if_guard") {
      policy = { kind: "only_if", expected_guard: guard };
    } else if (params.mode === "only_if_guard_idle") {
      policy = { kind: "only_if", expected_guard: guard, status: "idle" };
    } else {
      policy = { kind: "only_if", expected_guard: guard, status: "working" };
    }
  } else if (params.mode === "when_unblocked") {
    policy = { kind: "when_unblocked" };
  } else if (params.mode === "force_even_if_blocked") {
    policy = { kind: "force_even_if_blocked" };
  } else if (params.mode === "only_if_idle") {
    policy = { kind: "only_if_idle" };
  } else {
    policy = { kind: "only_if_working" };
  }

  const action: TuiAction =
    params.waitTimeoutMs !== undefined
      ? {
          action: "send_text",
          text: params.text,
          policy,
          wait_timeout_ms: params.waitTimeoutMs,
        }
      : {
          action: "send_text",
          text: params.text,
          policy,
        };
  return { ok: true, action };
}

export function buildSendKeysAction(params: {
  keys: string[];
  useGuard: boolean;
  capabilities: ActionCapabilities;
}): { ok: true; action: TuiAction } | BuildRefusal {
  if (!params.capabilities.canMutate) {
    return {
      ok: false,
      message:
        params.capabilities.readOnlyReason ??
        (params.capabilities.terminalExited
          ? "终端已退出，不能发送按键"
          : "终端尚未就绪"),
    };
  }
  if (params.keys.length === 0) {
    return { ok: false, message: "至少需要一个按键规范" };
  }
  const normalized: string[] = [];
  for (const rawKey of params.keys) {
    const chord = normalizeKeyChord(rawKey);
    if (!chord) {
      return { ok: false, message: `无效的按键规范：${rawKey}` };
    }
    normalized.push(chord);
  }
  if (params.useGuard) {
    if (!params.capabilities.guarded.allowed) {
      return guardRefusal(params.capabilities.guarded);
    }
    return {
      ok: true,
      action: {
        action: "send_keys",
        keys: normalized,
        expected_guard: params.capabilities.guarded.guard,
      },
    };
  }
  if (!params.capabilities.selectionObservable) {
    return { ok: false, message: PLAIN_TEXT_GUARDED_MSG };
  }
  return {
    ok: true,
    action: {
      action: "send_keys",
      keys: normalized,
    },
  };
}

// ---------------------------------------------------------------------------
// Serialized actions: every TuiAction of one console view waits in one line
// ---------------------------------------------------------------------------

/** Runs tasks one at a time, in the order they were handed over. A task starts
 * only when the one before it has settled, whether it resolved or rejected. */
export type ActionChain = <T>(task: () => Promise<T>) => Promise<T>;

export function createActionChain(): ActionChain {
  let tail: Promise<unknown> = Promise.resolve();
  return (task) => {
    const run = tail.then(task);
    tail = run.then(
      () => undefined,
      () => undefined,
    );
    return run;
  };
}

export interface SerializedActionPorts {
  serialized: ActionChain;
  /** Send one action; true when the terminal took it. Rejects when the request
   * got no answer at all (an abort, a thrown network error). */
  post(address: string, action: TuiAction): Promise<boolean>;
  /** Reload the screen an answered action left behind; true when a snapshot
   * arrived. What it stores is what the next action binds its guard to. */
  refresh(address: string): Promise<boolean>;
}

/** A composer action: bound, sent, then its screen reloaded, as one link of
 * the chain. Resolves true when the terminal took it.
 *
 * `bind` runs when the link's turn comes, in the same synchronous run that
 * starts the request, and only once every action queued earlier has settled
 * with its reload: a guarded action carries the guard of the screen those
 * actions left, not the one on show at the click. `bind` returns null for an
 * action that is no longer wanted or cannot be built; nothing is sent then.
 *
 * `taken` runs the moment the terminal has taken the action, before the
 * reload: what the action consumed (a draft) is released then, not after a
 * reload of unknown length.
 *
 * Whatever waits behind this link (a Direct Keyboard batch above all) starts
 * only after the reload, so it binds to the guard this action left behind. */
export function dispatchSerializedAction(
  ports: SerializedActionPorts,
  address: string,
  bind: () => TuiAction | null,
  taken: () => void = () => undefined,
): Promise<boolean> {
  return ports.serialized(async () => {
    const action = bind();
    if (action === null) return false;
    const sent = await ports.post(address, action);
    if (sent) taken();
    await ports.refresh(address).catch(() => false);
    return sent;
  });
}

/** The newest snapshot a view holds for one terminal. `seq` numbers the
 * fetches in the order they started. */
export interface LatestSnapshot {
  address: string;
  snapshot: TuiSnapshot;
  seq: number;
}

/** True when the answer of fetch number `seq` must not replace `held`: a fetch
 * that started later has already landed, so this answer shows an older screen.
 * Without this, a slow poll that began before an action could put the guard
 * from before that action back after the action's own reload. */
export function isStaleSnapshotFetch(
  held: LatestSnapshot | null,
  address: string,
  seq: number,
): boolean {
  return held !== null && held.address === address && held.seq > seq;
}

/** True when `held` may show the screen from before an action: `answeredSeq`
 * numbers the newest fetch that had started when the newest action aimed at
 * the terminal got its answer (0: no action yet), and `held` came from that
 * fetch or an earlier one. Only a fetch that started after the answer shows
 * the screen the action left; a reload that failed leaves `held` as it was. */
export function snapshotPredatesAction(held: LatestSnapshot, answeredSeq: number): boolean {
  return held.seq <= answeredSeq;
}

/** Capabilities of the newest snapshot held for `address`: what an action sent
 * right now would be bound to.
 *
 * A snapshot that predates the newest answered action (`answeredSeq`, see
 * `snapshotPredatesAction`) still says what the terminal is, so an action
 * that reads no screen (an interrupt, an unguarded send) goes out as before.
 * Its guard is the one from before the action: nothing guarded is bound to
 * it, and the guarded builders fail closed with the reason. */
export function capabilitiesOfLatestSnapshot(
  role: SessionRole,
  serverReadOnlyRefused: boolean,
  latest: LatestSnapshot | null,
  address: string,
  answeredSeq: number,
): ActionCapabilities {
  const held = latest !== null && latest.address === address ? latest : null;
  const capabilities = evaluateActionCapabilities(
    role,
    serverReadOnlyRefused,
    held !== null
      ? { kind: "ready", address, snapshot: held.snapshot, capturedAtMs: 0 }
      : { kind: "idle" },
    address,
  );
  return held !== null && snapshotPredatesAction(held, answeredSeq)
    ? withStaleGuard(capabilities)
    : capabilities;
}

// ---------------------------------------------------------------------------
// Direct Keyboard: keydown -> key chord -> bounded FIFO -> guarded send_keys
// ---------------------------------------------------------------------------

export interface KeyboardEventLike {
  key: string;
  ctrlKey?: boolean;
  altKey?: boolean;
  metaKey?: boolean;
  shiftKey?: boolean;
  isComposing?: boolean;
}

/** One captured keystroke, not yet bound to a screen guard.
 *
 * There is no text input here on purpose. `TuiAction::SendText` pastes its text
 * and then presses Enter (`crates/spawn-core/src/tui.rs`), so one typed
 * character sent that way would submit the line. Direct Keyboard presses keys
 * (`send_keys`) or interrupts, and nothing else. */
export type DirectKeyInput =
  | { kind: "send_key"; key: string }
  | { kind: "interrupt" };

/** What one keydown inside the Direct Keyboard viewport means. */
export type DirectKeyDecision =
  | DirectKeyInput
  /** Escape: leave Direct Keyboard instead of reaching the agent. */
  | { kind: "exit" }
  /** A printable key the VT key encoder has no chord for (shifted punctuation,
   * non-ASCII): captured so the browser does nothing with it, and never sent. */
  | { kind: "unsupported"; key: string };

const DIRECT_NAMED_KEYS = new Map<string, string>([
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
]);

const MODIFIER_ONLY_KEYS = new Set([
  "Shift",
  "Control",
  "Alt",
  "Meta",
  "CapsLock",
  "NumLock",
  "ScrollLock",
]);

const UPPERCASE_ASCII_RE = /^[A-Z]$/;

/** Decide what one keydown inside the Direct Keyboard viewport means.
 *
 * `null` leaves the event to the browser, untouched: IME composition, Alt and
 * Meta shortcuts, every Ctrl+Shift chord (DevTools, terminal-style copy and
 * paste), Ctrl+V, Ctrl+C over a text selection, and Shift with any named key.
 * A shifted named key is never forwarded as its unshifted self; Shift+Tab in
 * particular stays the browser's so focus can always move back out.
 *
 * Every forwarded key is a chord `KeyChord::parse` accepts. A printable key is
 * judged by the character it produced, which already carries Shift and
 * CapsLock: `a`..`z`, `0`..`9` and `` ` \ [ ] , = - . ' ; / `` are sent as
 * themselves, `A`..`Z` as `shift+<letter>` (encoded as the capital, with no
 * Enter). Any other single character is `unsupported`. */
export function directKeyFromEvent(
  ev: KeyboardEventLike,
  hasSelection = false,
): DirectKeyDecision | null {
  if (ev.isComposing || ev.metaKey || ev.altKey || MODIFIER_ONLY_KEYS.has(ev.key)) {
    return null;
  }
  if (ev.ctrlKey) {
    if (ev.shiftKey) return null;
    const lower = asciiLowerCase(ev.key);
    if (lower === "v") return null;
    if (lower === "c") return hasSelection ? null : { kind: "interrupt" };
    const chord = normalizeKeyChord(`ctrl+${lower}`);
    return chord ? { kind: "send_key", key: chord } : null;
  }
  if (ev.key === "Escape") return ev.shiftKey ? null : { kind: "exit" };
  const named = DIRECT_NAMED_KEYS.get(ev.key);
  if (named) return ev.shiftKey ? null : { kind: "send_key", key: named };
  // One code point, not one UTF-16 unit: "🚀" is a single key of length 2.
  // Longer names ("Dead", "Unidentified", "AudioVolumeUp") are not characters.
  if (Array.from(ev.key).length !== 1) return null;
  if (UPPERCASE_ASCII_RE.test(ev.key)) {
    return { kind: "send_key", key: `shift+${ev.key.toLowerCase()}` };
  }
  if (isSupportedSingleKeyChar(ev.key)) return { kind: "send_key", key: ev.key };
  return { kind: "unsupported", key: ev.key };
}

/** What one request carries: a run of keys typed in a row, or one interrupt. */
export type DirectKeyBatch =
  | { kind: "send_keys"; keys: readonly string[] }
  | { kind: "interrupt" };

/** What Direct Keyboard can deliver to the screen `capabilities` describes.
 *
 * `keys`: StyledVt, every forwarded key goes out as a guarded `send_keys`.
 * `interrupt_only`: PlainTextOnly. Keys depend on a selection the snapshot
 * cannot show, so every key fails closed, Enter included; only Ctrl+C
 * (`interrupt`, which reads no screen) is delivered.
 * `stale_guard`: the guard held is from before an answered action. Keys fail
 * closed until a snapshot fetched after that action lands; Ctrl+C is
 * delivered meanwhile.
 * `none`: read-only session, exited terminal, or no snapshot yet. */
export type DirectKeyboardSupport = "keys" | "interrupt_only" | "stale_guard" | "none";

export function directKeyboardSupport(capabilities: ActionCapabilities): DirectKeyboardSupport {
  if (!capabilities.canMutate) return "none";
  if (capabilities.guarded.allowed) return "keys";
  return capabilities.guarded.reason === "stale_after_action" ? "stale_guard" : "interrupt_only";
}

/** Bind one Direct Keyboard batch to the current screen. Keys always carry the
 * screen guard; where there is no guard to carry they fail closed instead of
 * going out unguarded or as text. An interrupt needs no guard. */
export function directKeyToAction(
  batch: DirectKeyBatch,
  capabilities: ActionCapabilities,
): { ok: true; action: TuiAction } | BuildRefusal {
  if (!capabilities.canMutate) {
    return {
      ok: false,
      message:
        capabilities.readOnlyReason ??
        (capabilities.terminalExited ? "终端已退出，不能发送按键" : "终端尚未就绪"),
    };
  }
  if (batch.kind === "interrupt") {
    return { ok: true, action: { action: "interrupt", timeout_ms: 5_000 } };
  }
  return buildSendKeysAction({ keys: [...batch.keys], useGuard: true, capabilities });
}

/** Most keystrokes that may wait behind the request in flight. A batch is at
 * most this many chords, about 1.2 KiB of JSON: the server sets no limit on
 * the number of chords, and its 16 KiB body limit is far above that. */
export const DIRECT_KEY_QUEUE_MAX = 64;

/** Typed-ahead keystrokes for one terminal, oldest first. */
export interface DirectKeyQueue {
  /** The terminal `pending` was typed for; no other terminal ever receives it. */
  readonly address: string | null;
  /** Bumped by every reset, so a drain that was awaiting a request can tell
   * that what it was draining is gone. */
  readonly generation: number;
  readonly pending: readonly DirectKeyInput[];
}

export const EMPTY_DIRECT_KEY_QUEUE: DirectKeyQueue = {
  address: null,
  generation: 0,
  pending: [],
};

/** Drop every pending input: the agent changed, Direct Keyboard went off, the
 * view unmounted, or an input failed and what was typed after it is void. */
export function resetDirectKeyQueue(queue: DirectKeyQueue): DirectKeyQueue {
  return { address: null, generation: queue.generation + 1, pending: [] };
}

/** Append one keystroke typed for `address`. A full queue refuses the newest
 * keystroke and keeps what it already holds. */
export function enqueueDirectKey(
  queue: DirectKeyQueue,
  address: string,
  input: DirectKeyInput,
): { queue: DirectKeyQueue; accepted: boolean } {
  const base = queue.address === address ? queue : { ...resetDirectKeyQueue(queue), address };
  if (base.pending.length >= DIRECT_KEY_QUEUE_MAX) return { queue: base, accepted: false };
  return { queue: { ...base, pending: [...base.pending, input] }, accepted: true };
}

/** Take the oldest batch, if the queue still belongs to `target`, the terminal
 * Direct Keyboard is capturing for now; a queue typed for another terminal is
 * reset instead of delivered. Keys typed in a row leave as one `send_keys`
 * batch; an interrupt leaves alone, so the order between the two is exact. */
export function takeDirectKeyBatch(
  queue: DirectKeyQueue,
  target: string | null,
): { queue: DirectKeyQueue; next: { address: string; batch: DirectKeyBatch } | null } {
  if (queue.pending.length === 0) return { queue, next: null };
  if (queue.address === null || queue.address !== target) {
    return { queue: resetDirectKeyQueue(queue), next: null };
  }
  const keys: string[] = [];
  for (const input of queue.pending) {
    if (input.kind !== "send_key") break;
    keys.push(input.key);
  }
  const batch: DirectKeyBatch = keys.length > 0 ? { kind: "send_keys", keys } : { kind: "interrupt" };
  const taken = Math.max(keys.length, 1);
  return {
    queue: { ...queue, pending: queue.pending.slice(taken) },
    next: { address: queue.address, batch },
  };
}

/** Why a drain gave up on what was still queued. */
export type DirectKeyDrainStop =
  /** The batch cannot be sent to this screen (for example a key on PlainTextOnly). */
  | { kind: "refused"; message: string }
  /** The server refused or failed the action; `post` has already shown why. */
  | { kind: "send_failed" }
  /** The request got no answer: it was aborted or the network call threw. */
  | { kind: "send_rejected"; message: string }
  /** The guard held is from before an answered action: the reload behind the
   * batch just sent failed, or a batch found the guard already withheld when
   * its turn came. `dropped` then counts every keystroke that was not sent,
   * that batch's own included. A fresh snapshot ends this state by itself. */
  | { kind: "stale_guard" };

export interface DirectKeyDrainPorts extends SerializedActionPorts {
  /** The live queue. Keydown handlers and resets replace `current` while the drain awaits. */
  queue: { current: DirectKeyQueue };
  /** The terminal Direct Keyboard is capturing for right now, or null when it
   * is off, the view is unmounted, or nothing is selected. */
  captureTarget(): string | null;
  /** Capabilities of the newest snapshot of `address`, read at the moment a
   * batch is bound: whatever the last `refresh` (of any action) stored. */
  capabilities(address: string): ActionCapabilities;
  /** The drain stopped early and dropped `dropped` keystrokes that were still waiting. */
  stopped(address: string, stop: DirectKeyDrainStop, dropped: number): void;
}

/** One link of the chain: send the oldest batch. False when nothing waited.
 *
 * Taking the batch, checking that it is still wanted, binding the guard and
 * starting the request happen in one synchronous run, and only once every
 * action queued earlier has settled with its reload. A reset or an agent
 * switch while this link waited its turn therefore sends nothing. */
async function sendNextDirectKeyBatch(ports: DirectKeyDrainPorts): Promise<boolean> {
  const taken = takeDirectKeyBatch(ports.queue.current, ports.captureTarget());
  ports.queue.current = taken.queue;
  if (!taken.next) return false;
  const { address, batch } = taken.next;
  const { generation } = taken.queue;
  const current = () =>
    ports.queue.current.generation === generation && ports.captureTarget() === address;
  const stop = (why: DirectKeyDrainStop, unsent = 0) => {
    const dropped = unsent + ports.queue.current.pending.length;
    ports.queue.current = resetDirectKeyQueue(ports.queue.current);
    ports.stopped(address, why, dropped);
  };

  const built = directKeyToAction(batch, ports.capabilities(address));
  if (!built.ok) {
    if (built.staleGuard && batch.kind === "send_keys") {
      stop({ kind: "stale_guard" }, batch.keys.length);
    } else {
      stop({ kind: "refused", message: built.message });
    }
    return true;
  }
  let sent: boolean;
  try {
    sent = await ports.post(address, built.action);
  } catch (cause) {
    if (current()) {
      stop({
        kind: "send_rejected",
        message: cause instanceof Error && cause.message ? cause.message : String(cause),
      });
    }
    return true;
  }
  if (!sent && current()) stop({ kind: "send_failed" });
  const refreshed = await ports.refresh(address).catch(() => false);
  if (sent && !refreshed && current()) stop({ kind: "stale_guard" });
  return true;
}

/** Send the queue oldest first, one batch per link of the shared chain, until
 * it is empty. Never rejects.
 *
 * Each batch binds to the newest snapshot at the moment it is sent: the one
 * the action before it (a key batch or a composer action) reloaded. Any
 * failure drops the rest: keys typed after a key that did not land were typed
 * for a screen that never came. A reset during a request (agent switch,
 * toggle-off, unmount) is seen as a generation change and is not a failure;
 * whatever the queue holds afterwards is a new burst. Run at most one drain
 * per queue. */
export async function drainDirectKeyQueue(ports: DirectKeyDrainPorts): Promise<void> {
  while (await ports.serialized(() => sendNextDirectKeyBatch(ports))) {
    // The next batch waits its turn behind whatever was queued meanwhile.
  }
}

/** Something Direct Keyboard has to tell the operator. It has its own state in
 * the view, so the result of an action in flight never overwrites it. */
export type DirectKeyNotice =
  /** A key with no VT chord was pressed; nothing was sent. */
  | { kind: "unsupported_key"; key: string }
  /** The queue was full; the newest keystroke was not queued. */
  | { kind: "queue_full" }
  /** A batch did not go through; `dropped` keystrokes behind it were discarded. */
  | { kind: "stopped"; stop: DirectKeyDrainStop; dropped: number };

export function describeDirectKeyNotice(notice: DirectKeyNotice, locale: Locale): string {
  switch (notice.kind) {
    case "unsupported_key":
      return tr(
        locale,
        `直接键盘无法发送按键「${notice.key}」，未发送任何内容；带 Shift 的符号与非 ASCII 字符请用文本输入框发送`,
        `Direct Keyboard cannot send the key "${notice.key}"; nothing was sent. Use the text composer for shifted symbols and non-ASCII characters`,
      );
    case "queue_full":
      return tr(
        locale,
        `按键队列已满（${DIRECT_KEY_QUEUE_MAX} 项），此按键未发送`,
        `Key queue is full (${DIRECT_KEY_QUEUE_MAX} entries); this key was not sent`,
      );
    case "stopped": {
      const dropped =
        notice.dropped > 0
          ? tr(
              locale,
              `，已丢弃 ${notice.dropped} 个排队按键`,
              `; ${notice.dropped} queued key(s) were dropped`,
            )
          : "";
      switch (notice.stop.kind) {
        case "refused":
          return `${notice.stop.message}${dropped}`;
        case "send_failed":
          return `${tr(locale, "按键未送达终端", "The key did not reach the terminal")}${dropped}`;
        case "send_rejected":
          return `${tr(locale, "按键请求未完成", "The key request did not complete")}: ${notice.stop.message}${dropped}`;
        case "stale_guard":
          return tr(
            locale,
            `上一个动作之后的屏幕快照尚未刷新成功，现有 Guard 属于动作之前的屏幕：${notice.dropped} 个按键未发送。请等待下一次快照刷新，或点击「刷新」后重新输入。`,
            `The screen snapshot after the last action has not been refreshed, so the guard held is from before that action: ${notice.dropped} key(s) were not sent. Wait for the next snapshot refresh or click Refresh, then type them again.`,
          );
      }
    }
  }
}

// ---------------------------------------------------------------------------
// Styled-VT ANSI SGR Tokenizer (pure, XSS-safe span output)
// ---------------------------------------------------------------------------

export type AnsiColorTone =
  | "muted"
  | "danger"
  | "success"
  | "warning"
  | "info"
  | "purple"
  | "accent"
  | "bright";

export interface StyledSpan {
  text: string;
  bold: boolean;
  dim: boolean;
  underline: boolean;
  inverse: boolean;
  fg: AnsiColorTone | null;
  bg: AnsiColorTone | null;
}

interface SgrStyle {
  bold: boolean;
  dim: boolean;
  underline: boolean;
  inverse: boolean;
  fg: AnsiColorTone | null;
  bg: AnsiColorTone | null;
}

function defaultSgrStyle(): SgrStyle {
  return {
    bold: false,
    dim: false,
    underline: false,
    inverse: false,
    fg: null,
    bg: null,
  };
}

function fgToneFromCode(code: number): AnsiColorTone | null {
  switch (code) {
    case 30:
    case 90:
      return "muted";
    case 31:
    case 91:
      return "danger";
    case 32:
    case 92:
      return "success";
    case 33:
    case 93:
      return "warning";
    case 34:
    case 94:
      return "info";
    case 35:
    case 95:
      return "purple";
    case 36:
    case 96:
      return "accent";
    case 37:
    case 97:
      return "bright";
    default:
      return null;
  }
}

function applySgrParams(style: SgrStyle, rawParams: string): SgrStyle {
  let next = { ...style };
  const parts = rawParams === "" ? ["0"] : rawParams.split(";");
  for (let i = 0; i < parts.length; i++) {
    const code = Number.parseInt(parts[i] || "0", 10);
    if (!Number.isFinite(code)) continue;
    if (code === 0) {
      next = defaultSgrStyle();
    } else if (code === 1) {
      next.bold = true;
    } else if (code === 2) {
      next.dim = true;
    } else if (code === 4) {
      next.underline = true;
    } else if (code === 7) {
      next.inverse = true;
    } else if (code === 22) {
      next.bold = false;
      next.dim = false;
    } else if (code === 24) {
      next.underline = false;
    } else if (code === 27) {
      next.inverse = false;
    } else if (code === 39) {
      next.fg = null;
    } else if (code === 49) {
      next.bg = null;
    } else if ((code >= 30 && code <= 37) || (code >= 90 && code <= 97)) {
      next.fg = fgToneFromCode(code);
    } else if ((code >= 40 && code <= 47) || (code >= 100 && code <= 107)) {
      next.bg = fgToneFromCode(code - 10);
    } else if (code === 38 || code === 48 || code === 58) {
      const mode = parts[i + 1];
      if (mode === "5") {
        i += 2;
      } else if (mode === "2") {
        i += 4;
      }
    }
  }
  return next;
}

const ANSI_SEQUENCE_RE = /\u001b\[([0-9;]*)m|\u001b\[[0-9;?]*[@-~]/g;

/** Split a canonicalized `styled_lines` entry into React-safe SGR spans. */
export function parseStyledLine(line: string): StyledSpan[] {
  const spans: StyledSpan[] = [];
  let style = defaultSgrStyle();
  let lastIndex = 0;
  ANSI_SEQUENCE_RE.lastIndex = 0;
  for (;;) {
    const match = ANSI_SEQUENCE_RE.exec(line);
    if (!match) break;
    if (match.index > lastIndex) {
      const chunk = line.slice(lastIndex, match.index);
      if (chunk.length > 0) {
        spans.push({ text: chunk, ...style });
      }
    }
    if (match[1] !== undefined) {
      style = applySgrParams(style, match[1]);
    }
    lastIndex = match.index + match[0].length;
  }
  if (lastIndex < line.length) {
    spans.push({ text: line.slice(lastIndex), ...style });
  }
  return spans;
}
