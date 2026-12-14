// Pure Agent Runtime entry point: re-exports + Direct Keyboard state machine + ANSI SGR tokenizer.
export type {
  AgentStatus,
  SessionFileFormat,
  SessionDiscoveryMethod,
  DiscoveryConfidence,
  SessionAttachment,
  SessionDiscoveryStatus,
  TerminalTelemetrySummary,
  EventOrigin,
  EventFidelity,
  ObservabilitySource,
  ProcessNode,
  ProcessTreeTelemetry,
  InFlightTool,
  UsageTotals,
  AgentHealth,
  AgentObservabilitySummary,
  FusedEventKind,
  FusedAgentEvent,
  FusedEventsReport,
  AgentQueueMode,
  AgentQueueStatus,
  AgentQueueItem,
  AgentQueueList,
  AgentQueueDispatchRequest,
  AgentQueueEditRequest,
  AgentQueueReorderRequest,
  AgentQueueReorderResult,
  AgentQueuePromoteRequest,
  AgentQueueDrainRequest,
  AgentEventsSyncRequest,
  AgentQueueDispatchOutcome,
  AgentQueueDrainOutcome,
  AgentLedgerSyncSummary,
  TerminalOrigin,
  ExitCause,
  TerminalLiveState,
  DiscoveredTerminal,
  AgentsListResponse,
  ReadMode,
  CursorPos,
  SnapshotFidelity,
  TuiChoice,
  TuiSnapshot,
  StatusPrecondition,
  SendPolicy,
  TuiAction,
  InterruptOutcome,
  WaitReason,
  TuiActionOutcome,
  AgentHttpError,
  AgentResult,
  AgentResponseLike,
  AgentFetch,
  AgentEtagEntry,
} from "./agent-runtime/types.ts";

export {
  MAX_QUEUE_TEXT_BYTES,
  MAX_QUEUE_KEY_BYTES,
  DEFAULT_QUEUE_LIST_LIMIT,
  MAX_QUEUE_LIST_LIMIT,
  MAX_LEDGER_BATCH_EVENTS,
  DEFAULT_QUEUE_LEASE_MS,
  MAX_AFTER_KEY_BYTES,
  DEFAULT_AGENT_EVENTS_LIMIT,
  MAX_AGENT_EVENTS_LIMIT,
  MAX_RETAINED_AGENT_EVENTS,
} from "./agent-runtime/constants.ts";

export {
  SUPPORTED_NAMED_KEYS,
  normalizeKeyChord,
  parseKeyChordList,
} from "./agent-runtime/keychord.ts";

export {
  validateTerminalAddress,
  isValidScreenGuard,
  validateAfterKey,
  validateQueueItemId,
  validateQueueText,
  validateQueueKey,
  generateQueueIdempotencyKey,
  parseAgentsListResponse,
  parseTuiSnapshot,
  parseTuiActionOutcome,
  parseFusedEventsReport,
  parseAgentQueueItem,
  parseAgentQueueList,
  parseAgentQueueItemEnvelope,
  parseAgentQueueReorderResult,
  parseAgentQueueDispatchOutcome,
  parseAgentQueueDrainOutcome,
  parseAgentLedgerSyncSummary,
} from "./agent-runtime/validators.ts";

export {
  agentsListUrl,
  agentSnapshotUrl,
  agentEventsUrl,
  agentActionUrl,
  agentQueueListUrl,
  agentQueueItemUrl,
  agentQueueReorderUrl,
  agentQueuePromoteUrl,
  agentQueueRequeueUrl,
  agentQueueDrainUrl,
  agentEventsSyncUrl,
} from "./agent-runtime/urls.ts";

export {
  classifyAgentHttpError,
  fetchAgentsWithFetch,
  fetchAgentSnapshotWithFetch,
  fetchAgentEventsWithFetch,
  postAgentActionWithFetch,
  fetchAgentQueueListWithFetch,
  fetchAgentQueueItemWithFetch,
  postAgentQueueDispatchWithFetch,
  patchAgentQueueItemWithFetch,
  deleteAgentQueueItemWithFetch,
  postAgentQueueReorderWithFetch,
  postAgentQueuePromoteWithFetch,
  postAgentQueueRequeueWithFetch,
  postAgentQueueDrainWithFetch,
  postAgentEventsSyncWithFetch,
} from "./agent-runtime/http.ts";

export {
  reduceDiscovery,
  reduceSnapshot,
  reduceAction,
  visibleAgentsForRole,
  withStaleGuard,
  evaluateActionCapabilities,
  snapshotFromState,
} from "./agent-runtime/snapshot.ts";
export type {
  AgentDiscoveryState,
  DiscoveryEvent,
  SnapshotLoadState,
  SnapshotEvent,
  ConflictRefreshPhase,
  ActionSubmissionState,
  ActionEvent,
  GuardedDisableReason,
  GuardedCapability,
  ActionCapabilities,
  BuildRefusal,
} from "./agent-runtime/snapshot.ts";

export { reduceAgentEvents, eventsDataFromState } from "./agent-runtime/events.ts";
export type {
  AgentEventsViewData,
  AgentEventsLoadState,
  AgentEventsAction,
} from "./agent-runtime/events.ts";

export {
  formatRssKib,
  formatTokenCount,
  formatDurationCompact,
  describeAgentHealth,
  describeSessionDiscovery,
  describeFusedEvent,
} from "./agent-runtime/format.ts";
export type { ObservabilityBadgeTone } from "./agent-runtime/format.ts";

export {
  isQueueStatusOpen,
  reduceAgentQueue,
  queueListFromState,
  reduceQueueMutation,
  reduceEventsSync,
  buildQueueGuardFields,
  queueAnswerTouchedTerminal,
  queueKeyServes,
  freshQueueKey,
  queueKeyLeaving,
  buildQueueDispatchRequest,
  describeQueueMode,
  describeQueueStatus,
  describeQueueLease,
  computeReorderTargetBeforeId,
  isGuardedPolicyMode,
  defaultSendPolicyMode,
} from "./agent-runtime/queue.ts";
export type {
  AgentQueueLoadState,
  AgentQueueEvent,
  QueueMutationOp,
  QueueMutationState,
  QueueMutationEvent,
  EventsSyncState,
  EventsSyncEvent,
  QueueGuardOption,
  QueueRequestIdentity,
  QueueKeyUse,
  HeldQueueKey,
  QueueLeaseView,
  ReorderDirection,
  SendPolicyMode,
} from "./agent-runtime/queue.ts";

export {
  CHOICE_FOOTER_PREFIX,
  CHOICE_FOOTER_SUFFIX,
  CHOICE_CANCEL_HINT,
  CHOICE_CANCEL_HINT_MAX_LEN,
  parseChoiceFooterRange,
  choiceFooterRange,
  choiceClickChords,
  pinnedGuardRefusal,
  buildSendTextAction,
  buildSendKeysAction,
  createActionChain,
  dispatchSerializedAction,
  isStaleSnapshotFetch,
  snapshotPredatesAction,
  capabilitiesOfLatestSnapshot,
} from "./agent-runtime/actions.ts";
export type {
  ChoiceFooterRange,
  ActionChain,
  SerializedActionPorts,
  LatestSnapshot,
} from "./agent-runtime/actions.ts";

import type { ActionCapabilities, BuildRefusal } from "./agent-runtime/snapshot.ts";
import type { TuiAction } from "./agent-runtime/types.ts";
import {
  asciiLowerCase,
  isSupportedSingleKeyChar,
  normalizeKeyChord,
} from "./agent-runtime/keychord.ts";
import { buildSendKeysAction } from "./agent-runtime/actions.ts";

export interface KeyboardEventLike {
  key: string;
  ctrlKey?: boolean;
  altKey?: boolean;
  metaKey?: boolean;
  shiftKey?: boolean;
  isComposing?: boolean;
}

export type DirectKeyInput = { kind: "send_key"; key: string } | { kind: "interrupt" };
export type DirectKeyDecision =
  | DirectKeyInput
  | { kind: "exit" }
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

export function directKeyFromEvent(
  ev: KeyboardEventLike,
  hasSelection = false,
): DirectKeyDecision | null {
  if (ev.isComposing || ev.metaKey || ev.altKey || MODIFIER_ONLY_KEYS.has(ev.key)) return null;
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
  if (Array.from(ev.key).length !== 1) return null;
  if (UPPERCASE_ASCII_RE.test(ev.key))
    return { kind: "send_key", key: `shift+${ev.key.toLowerCase()}` };
  return isSupportedSingleKeyChar(ev.key)
    ? { kind: "send_key", key: ev.key }
    : { kind: "unsupported", key: ev.key };
}

export type DirectKeyBatch = { kind: "send_keys"; keys: readonly string[] } | { kind: "interrupt" };
export type DirectKeyboardSupport = "keys" | "interrupt_only" | "stale_guard" | "none";

export function directKeyboardSupport(capabilities: ActionCapabilities): DirectKeyboardSupport {
  if (!capabilities.canMutate) return "none";
  if (capabilities.guarded.allowed) return "keys";
  return capabilities.guarded.reason === "stale_after_action" ? "stale_guard" : "interrupt_only";
}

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
  if (batch.kind === "interrupt")
    return { ok: true, action: { action: "interrupt", timeout_ms: 5_000 } };
  return buildSendKeysAction({ keys: [...batch.keys], useGuard: true, capabilities });
}

export const DIRECT_KEY_QUEUE_MAX = 64;

export interface DirectKeyQueue {
  readonly address: string | null;
  readonly generation: number;
  readonly pending: readonly DirectKeyInput[];
}

export const EMPTY_DIRECT_KEY_QUEUE: DirectKeyQueue = { address: null, generation: 0, pending: [] };

export const resetDirectKeyQueue = (queue: DirectKeyQueue): DirectKeyQueue => ({
  address: null,
  generation: queue.generation + 1,
  pending: [],
});

export function enqueueDirectKey(
  queue: DirectKeyQueue,
  address: string,
  input: DirectKeyInput,
): { queue: DirectKeyQueue; accepted: boolean } {
  const base = queue.address === address ? queue : { ...resetDirectKeyQueue(queue), address };
  if (base.pending.length >= DIRECT_KEY_QUEUE_MAX) return { queue: base, accepted: false };
  return { queue: { ...base, pending: [...base.pending, input] }, accepted: true };
}

export function takeDirectKeyBatch(
  queue: DirectKeyQueue,
  target: string | null,
): { queue: DirectKeyQueue; next: { address: string; batch: DirectKeyBatch } | null } {
  if (!queue.pending.length) return { queue, next: null };
  if (queue.address === null || queue.address !== target)
    return { queue: resetDirectKeyQueue(queue), next: null };
  const keys: string[] = [];
  for (const input of queue.pending) {
    if (input.kind !== "send_key") break;
    keys.push(input.key);
  }
  const batch: DirectKeyBatch =
    keys.length > 0 ? { kind: "send_keys", keys } : { kind: "interrupt" };
  return {
    queue: { ...queue, pending: queue.pending.slice(Math.max(keys.length, 1)) },
    next: { address: queue.address, batch },
  };
}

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

type SgrStyle = Omit<StyledSpan, "text">;
const defaultSgrStyle = (): SgrStyle => ({
  bold: false,
  dim: false,
  underline: false,
  inverse: false,
  fg: null,
  bg: null,
});
const SGR_TONES: readonly AnsiColorTone[] = [
  "muted",
  "danger",
  "success",
  "warning",
  "info",
  "purple",
  "accent",
  "bright",
];
const fgToneFromCode = (code: number): AnsiColorTone | null =>
  code >= 30 && code <= 37
    ? SGR_TONES[code - 30]
    : code >= 90 && code <= 97
      ? SGR_TONES[code - 90]
      : null;

function applySgrParams(style: SgrStyle, rawParams: string): SgrStyle {
  let next = { ...style };
  const parts = rawParams === "" ? ["0"] : rawParams.split(";");
  for (let i = 0; i < parts.length; i++) {
    const code = Number.parseInt(parts[i] || "0", 10);
    if (!Number.isFinite(code)) continue;
    if (code === 0) next = defaultSgrStyle();
    else if (code === 1) next.bold = true;
    else if (code === 2) next.dim = true;
    else if (code === 4) next.underline = true;
    else if (code === 7) next.inverse = true;
    else if (code === 22) {
      next.bold = false;
      next.dim = false;
    } else if (code === 24) next.underline = false;
    else if (code === 27) next.inverse = false;
    else if (code === 39) next.fg = null;
    else if (code === 49) next.bg = null;
    else if ((code >= 30 && code <= 37) || (code >= 90 && code <= 97))
      next.fg = fgToneFromCode(code);
    else if ((code >= 40 && code <= 47) || (code >= 100 && code <= 107))
      next.bg = fgToneFromCode(code - 10);
    else if (code === 38 || code === 48 || code === 58) {
      if (parts[i + 1] === "5") i += 2;
      else if (parts[i + 1] === "2") i += 4;
    }
  }
  return next;
}

const ANSI_SEQUENCE_RE = /\u001b\[([0-9;]*)m|\u001b\[[0-9;?]*[@-~]/g;

export function parseStyledLine(line: string): StyledSpan[] {
  const spans: StyledSpan[] = [];
  let style = defaultSgrStyle(),
    lastIndex = 0;
  ANSI_SEQUENCE_RE.lastIndex = 0;
  for (let m = ANSI_SEQUENCE_RE.exec(line); m; m = ANSI_SEQUENCE_RE.exec(line)) {
    if (m.index > lastIndex) spans.push({ text: line.slice(lastIndex, m.index), ...style });
    if (m[1] !== undefined) style = applySgrParams(style, m[1]);
    lastIndex = m.index + m[0].length;
  }
  if (lastIndex < line.length) spans.push({ text: line.slice(lastIndex), ...style });
  return spans;
}
