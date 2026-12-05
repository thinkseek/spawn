// Pure Agent Runtime ADT types, wire parsers, ANSI SGR tokenizer,
// fetch-injectable HTTP client, capability evaluators, and state-machine
// reducers (Wave-AR AR-3).
//
// Zero React, DOM, or `window` imports so `node --test` executes this module
// directly via native TypeScript stripping.

// Types
export type { AgentStatus, SessionFileFormat, SessionDiscoveryMethod, DiscoveryConfidence,
  SessionAttachment, SessionDiscoveryStatus, TerminalTelemetrySummary, EventOrigin, EventFidelity,
  ObservabilitySource, ProcessNode, ProcessTreeTelemetry, InFlightTool, UsageTotals, AgentHealth,
  AgentObservabilitySummary, FusedEventKind, FusedAgentEvent, FusedEventsReport, AgentQueueMode,
  AgentQueueStatus, AgentQueueItem, AgentQueueList, AgentQueueDispatchRequest,
  AgentQueueEditRequest, AgentQueueReorderRequest, AgentQueueReorderResult,
  AgentQueuePromoteRequest, AgentQueueDrainRequest, AgentEventsSyncRequest,
  AgentQueueDispatchOutcome, AgentQueueDrainOutcome, AgentLedgerSyncSummary, TerminalOrigin,
  AgentCarrier, AgentControlMode,
  ExitCause, TerminalLiveState, DiscoveredTerminal, AgentsListResponse, ReadMode, CursorPos,
  SnapshotFidelity, TuiChoice, TuiSnapshot, StatusPrecondition, SendPolicy, TuiAction,
  InterruptOutcome, WaitReason, TuiActionOutcome, AgentHttpError, AgentResult, AgentResponseLike,
  AgentFetch, AgentEtagEntry } from "./agent-runtime/types.ts";

// Constants
export { MAX_QUEUE_TEXT_BYTES, MAX_QUEUE_KEY_BYTES, DEFAULT_QUEUE_LIST_LIMIT, MAX_QUEUE_LIST_LIMIT,
  MAX_LEDGER_BATCH_EVENTS, DEFAULT_QUEUE_LEASE_MS, MAX_AFTER_KEY_BYTES, DEFAULT_AGENT_EVENTS_LIMIT,
  MAX_AGENT_EVENTS_LIMIT, MAX_RETAINED_AGENT_EVENTS } from "./agent-runtime/constants.ts";

// Keychord
export { SUPPORTED_NAMED_KEYS, normalizeKeyChord, parseKeyChordList } from "./agent-runtime/keychord.ts";

// Validators
export { validateTerminalAddress, isValidScreenGuard, validateAfterKey, validateQueueItemId,
  validateQueueText, validateQueueKey, generateQueueIdempotencyKey, parseAgentsListResponse,
  terminalCarrier, terminalControlMode, isFullPtyTerminal, supportsLiveAttach,
  supportsInteractiveTtyd, isSafeHttpUrl,
  parseTuiSnapshot, parseTuiActionOutcome, parseFusedEventsReport, parseAgentQueueItem,
  parseAgentQueueList, parseAgentQueueItemEnvelope, parseAgentQueueReorderResult,
  parseAgentQueueDispatchOutcome, parseAgentQueueDrainOutcome, parseAgentLedgerSyncSummary } from "./agent-runtime/validators.ts";

// Urls
export { agentsListUrl, agentSnapshotUrl, agentEventsUrl, agentActionUrl, agentQueueListUrl,
  agentQueueItemUrl, agentQueueReorderUrl, agentQueuePromoteUrl, agentQueueRequeueUrl,
  agentQueueDrainUrl, agentEventsSyncUrl } from "./agent-runtime/urls.ts";

// Http
export { classifyAgentHttpError, fetchAgentsWithFetch, fetchAgentSnapshotWithFetch,
  fetchAgentEventsWithFetch, postAgentActionWithFetch, fetchAgentQueueListWithFetch,
  fetchAgentQueueItemWithFetch, postAgentQueueDispatchWithFetch, patchAgentQueueItemWithFetch,
  deleteAgentQueueItemWithFetch, postAgentQueueReorderWithFetch, postAgentQueuePromoteWithFetch,
  postAgentQueueRequeueWithFetch, postAgentQueueDrainWithFetch, postAgentEventsSyncWithFetch } from "./agent-runtime/http.ts";

// Snapshot
export { reduceDiscovery, reduceSnapshot, reduceAction, visibleAgentsForRole, withStaleGuard,
  evaluateActionCapabilities, snapshotFromState } from "./agent-runtime/snapshot.ts";
export type { AgentDiscoveryState, DiscoveryEvent, SnapshotLoadState, SnapshotEvent,
  ConflictRefreshPhase, ActionSubmissionState, ActionEvent, GuardedDisableReason,
  GuardedCapability, ActionCapabilities, BuildRefusal } from "./agent-runtime/snapshot.ts";

// Events
export { reduceAgentEvents, eventsDataFromState } from "./agent-runtime/events.ts";
export type { AgentEventsViewData, AgentEventsLoadState, AgentEventsAction } from "./agent-runtime/events.ts";

// Format
export { formatRssKib, formatTokenCount, formatDurationCompact, describeAgentHealth,
  describeSessionDiscovery, describeFusedEvent } from "./agent-runtime/format.ts";
export type { ObservabilityBadgeTone } from "./agent-runtime/format.ts";

// Queue
export { isQueueStatusOpen, reduceAgentQueue, queueListFromState, reduceQueueMutation,
  reduceEventsSync, buildQueueGuardFields, queueAnswerTouchedTerminal, queueKeyServes,
  freshQueueKey, queueKeyLeaving, buildQueueDispatchRequest, describeQueueMode,
  describeQueueStatus, describeQueueLease, computeReorderTargetBeforeId, isGuardedPolicyMode,
  defaultSendPolicyMode } from "./agent-runtime/queue.ts";
export type { AgentQueueLoadState, AgentQueueEvent, QueueMutationOp, QueueMutationState,
  QueueMutationEvent, EventsSyncState, EventsSyncEvent, QueueGuardOption, QueueRequestIdentity,
  QueueKeyUse, HeldQueueKey, QueueLeaseView, ReorderDirection, SendPolicyMode } from "./agent-runtime/queue.ts";

// Actions
export { CHOICE_FOOTER_PREFIX, CHOICE_FOOTER_SUFFIX, CHOICE_CANCEL_HINT,
  CHOICE_CANCEL_HINT_MAX_LEN, parseChoiceFooterRange, choiceFooterRange, choiceClickChords,
  pinnedGuardRefusal, buildSendTextAction, buildSendKeysAction, createActionChain,
  dispatchSerializedAction, isStaleSnapshotFetch, snapshotPredatesAction,
  capabilitiesOfLatestSnapshot } from "./agent-runtime/actions.ts";
export type { ChoiceFooterRange, ActionChain, SerializedActionPorts, LatestSnapshot } from "./agent-runtime/actions.ts";

import type { ActionCapabilities, BuildRefusal } from "./agent-runtime/snapshot.ts";
import type { TuiAction } from "./agent-runtime/types.ts";
import { asciiLowerCase, isSupportedSingleKeyChar, normalizeKeyChord } from "./agent-runtime/keychord.ts";
import { buildSendKeysAction, type SerializedActionPorts } from "./agent-runtime/actions.ts";
import { tr, type Locale } from "./i18n.ts";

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
