// Persistent queue & events-ledger state machines, guard/key helpers, and queue view models.
import { tr, type Locale } from "../i18n.ts";
import { sameJsonValue } from "./events.ts";
import { formatDurationCompact, type ObservabilityBadgeTone } from "./format.ts";
import {
  guardRefusal,
  isForbiddenErrorKind,
  pickAddressData,
  terminalFetchFailure,
  type ActionCapabilities,
  type BuildRefusal,
  type TerminalAccessErrorState,
} from "./snapshot.ts";
import type {
  AgentHttpError,
  AgentQueueDispatchOutcome,
  AgentQueueDispatchRequest,
  AgentQueueDrainOutcome,
  AgentQueueItem,
  AgentQueueList,
  AgentQueueMode,
  AgentQueueStatus,
  AgentResult,
  TuiSnapshot,
} from "./types.ts";
import { generateQueueIdempotencyKey, validateQueueKey, validateQueueText } from "./validators.ts";

export const isQueueStatusOpen = (status: AgentQueueStatus): boolean =>
  status === "queued" || status === "delivering";

export type AgentQueueLoadState =
  | { kind: "idle" }
  | { kind: "loading"; address: string; includeClosed: boolean; previous: AgentQueueList | null }
  | {
      kind: "ready";
      address: string;
      includeClosed: boolean;
      list: AgentQueueList;
      fetchedAtMs: number;
    }
  | TerminalAccessErrorState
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
  | { type: "item_upserted"; address: string; item: AgentQueueItem; nowMs: number }
  | { type: "items_replaced"; address: string; items: AgentQueueItem[]; nowMs: number }
  | { type: "fetch_failed"; address: string; includeClosed: boolean; error: AgentHttpError };

function previousQueueForAddress(
  state: AgentQueueLoadState,
  address: string,
): AgentQueueList | null {
  if (state.kind === "ready" && state.address === address) return state.list;
  if (
    (state.kind === "loading" || state.kind === "error") &&
    state.address === address &&
    state.previous?.address === address
  )
    return state.previous;
  return null;
}

const readyQueue = (
  address: string,
  includeClosed: boolean,
  items: AgentQueueItem[],
  fetchedAtMs: number,
): AgentQueueLoadState => ({
  kind: "ready",
  address,
  includeClosed,
  fetchedAtMs,
  list: {
    address,
    count: items.length,
    queued_count: items.filter((i) => i.status === "queued").length,
    items,
  },
});

export function reduceAgentQueue(
  state: AgentQueueLoadState,
  event: AgentQueueEvent,
): AgentQueueLoadState {
  switch (event.type) {
    case "cleared":
      return { kind: "idle" };
    case "selected":
      if (
        state.kind === "ready" &&
        state.address === event.address &&
        state.includeClosed === event.includeClosed
      )
        return state;
      return {
        kind: "loading",
        address: event.address,
        includeClosed: event.includeClosed,
        previous: previousQueueForAddress(state, event.address),
      };
    case "fetch_succeeded":
      if (event.list.address !== event.address) return state;
      if (
        state.kind === "ready" &&
        state.address === event.address &&
        state.includeClosed === event.includeClosed &&
        event.nowMs - state.fetchedAtMs < 15_000 &&
        sameJsonValue(state.list, event.list)
      )
        return state;
      return {
        kind: "ready",
        address: event.address,
        includeClosed: event.includeClosed,
        list: event.list,
        fetchedAtMs: event.nowMs,
      };
    case "item_upserted": {
      if (event.item.terminal_address !== event.address) return state;
      const prev = previousQueueForAddress(state, event.address);
      const includeClosed = "includeClosed" in state ? state.includeClosed : false;
      if (!prev) {
        return !includeClosed && !isQueueStatusOpen(event.item.status)
          ? state
          : readyQueue(event.address, includeClosed, [event.item], event.nowMs);
      }
      const idx = prev.items.findIndex((i) => i.id === event.item.id);
      const next =
        !includeClosed && !isQueueStatusOpen(event.item.status)
          ? prev.items.filter((i) => i.id !== event.item.id)
          : idx >= 0
            ? prev.items.map((it, i) => (i === idx ? event.item : it))
            : [...prev.items, event.item];
      return readyQueue(event.address, includeClosed, next, event.nowMs);
    }
    case "items_replaced": {
      const includeClosed = "includeClosed" in state ? state.includeClosed : false;
      const filtered = includeClosed
        ? [...event.items]
        : event.items.filter((i) => isQueueStatusOpen(i.status));
      return readyQueue(event.address, includeClosed, filtered, event.nowMs);
    }
    case "fetch_failed":
      return (
        terminalFetchFailure(event.address, event.error) ?? {
          kind: "error",
          address: event.address,
          includeClosed: event.includeClosed,
          message: event.error.message,
          previous: previousQueueForAddress(state, event.address),
        }
      );
  }
}

export const queueListFromState = (
  state: AgentQueueLoadState,
  selectedAddress: string | null,
): AgentQueueList | null =>
  pickAddressData(state, selectedAddress, (s) => (s.kind === "ready" ? s.list : null));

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
  | { kind: "succeeded"; address: string; op: QueueMutationOp; message: string; atMs: number }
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
  | { type: "succeeded"; address: string; op: QueueMutationOp; message: string; nowMs: number }
  | { type: "failed"; address: string; op: QueueMutationOp; error: AgentHttpError };

export function reduceQueueMutation(
  _state: QueueMutationState,
  event: QueueMutationEvent,
): QueueMutationState {
  if (event.type === "reset") return { kind: "idle" };
  if (event.type === "started") return { kind: "submitting", address: event.address, op: event.op };
  if (event.type === "succeeded") {
    return {
      kind: "succeeded",
      address: event.address,
      op: event.op,
      message: event.message,
      atMs: event.nowMs,
    };
  }
  const { error: err, address, op } = event;
  if (err.kind === "idempotency_conflict")
    return { kind: "conflict_idempotency", address, op, message: err.message };
  if (err.kind === "guard_mismatch") {
    return {
      kind: "conflict_guard_mismatch",
      address,
      op,
      expectedGuard: err.expectedGuard,
      actualGuard: err.actualGuard,
      message: err.message,
    };
  }
  if (err.kind === "state_conflict" || err.kind === "unobservable_selection")
    return { kind: "conflict_state", address, op, message: err.message };
  if (isForbiddenErrorKind(err.kind))
    return { kind: "forbidden_readonly", address, message: err.message };
  if (err.kind === "unauthorized") return { kind: "unauthorized", address, message: err.message };
  return { kind: "failed", address, op, message: err.message };
}

export type QueueGuardOption = "none" | "expected_guard" | "force";

export function buildQueueGuardFields(
  guardOption: QueueGuardOption,
  capabilities: ActionCapabilities,
): { ok: true; fields: { expected_guard?: string; force?: boolean } } | BuildRefusal {
  if (guardOption === "none") return { ok: true, fields: {} };
  if (guardOption === "force") return { ok: true, fields: { force: true } };
  return capabilities.guarded.allowed
    ? { ok: true, fields: { expected_guard: capabilities.guarded.guard } }
    : guardRefusal(capabilities.guarded);
}

export function queueAnswerTouchedTerminal(
  res: AgentResult<AgentQueueDispatchOutcome | AgentQueueDrainOutcome>,
): boolean {
  if (!res.ok) return true;
  const o = res.data;
  if (o.delivery !== null) return true;
  return "drained" in o ? o.drained : o.dispatched || o.interrupt !== null;
}

export interface QueueRequestIdentity {
  address: string;
  mode: AgentQueueMode;
  text: string;
}
export type QueueKeyUse = { kind: "sent"; request: QueueRequestIdentity } | { kind: "taken" };

export const queueKeyServes = (
  use: QueueKeyUse | undefined,
  request: QueueRequestIdentity,
): boolean =>
  use === undefined ||
  (use.kind === "sent" &&
    use.request.address === request.address &&
    use.request.mode === request.mode &&
    use.request.text === request.text);

export interface HeldQueueKey {
  origin: "auto" | "manual";
  key: string;
}
export const freshQueueKey = (): HeldQueueKey => ({
  origin: "auto",
  key: generateQueueIdempotencyKey(),
});

export function queueKeyLeaving(
  held: HeldQueueKey,
  uses: ReadonlyMap<string, QueueKeyUse>,
  request: QueueRequestIdentity,
): HeldQueueKey {
  if (held.origin === "manual") {
    const key = held.key.trim();
    return key === held.key ? held : { origin: "manual", key };
  }
  return queueKeyServes(uses.get(held.key), request) ? held : freshQueueKey();
}

export function buildQueueDispatchRequest(params: {
  mode: AgentQueueMode;
  text: string;
  key: string;
  guardOption: QueueGuardOption;
  capabilities: ActionCapabilities;
}): { ok: true; request: AgentQueueDispatchRequest } | BuildRefusal {
  if (params.capabilities.readOnlyReason !== null)
    return { ok: false, message: params.capabilities.readOnlyReason };
  if (params.mode !== "queue" && !params.capabilities.canMutate) {
    return {
      ok: false,
      message: params.capabilities.terminalExited
        ? `终端已退出，不能以 ${params.mode} 模式即时投递（可改用 queue 持久化入队）`
        : "终端快照尚未就绪",
    };
  }
  if (params.mode === "queue" && params.guardOption !== "none") {
    return {
      ok: false,
      message: "queue 模式不接受 ScreenGuard (expected_guard) 或强制发送 (force)",
    };
  }
  const keyCheck = validateQueueKey(params.key);
  if (!keyCheck.ok) return keyCheck;
  const allowEmpty = params.mode === "interrupt";
  if (!(allowEmpty && params.text.length === 0)) {
    const textCheck = validateQueueText(params.text, allowEmpty);
    if (!textCheck.ok) return textCheck;
  }
  const guard = buildQueueGuardFields(params.guardOption, params.capabilities);
  if (!guard.ok) return guard;
  return {
    ok: true,
    request: {
      mode: params.mode,
      key: params.key,
      ...(params.text.length > 0 || !allowEmpty ? { text: params.text } : {}),
      ...guard.fields,
    },
  };
}

const QUEUE_MODE_META: Record<AgentQueueMode, [string, string, ObservabilityBadgeTone]> = {
  auto: [
    "终端空闲且队列为空时立即发送，否则持久入队",
    "Deliver now if idle and queue empty; otherwise enqueue persistently",
    "info",
  ],
  steer: [
    "如代理忙碌则先中断再立即插队发送",
    "Interrupt active turn if busy and deliver immediately",
    "purple",
  ],
  queue: [
    "不打扰当前回合，持久化追加到队尾",
    "Append persistently to tail without disturbing current turn",
    "neutral",
  ],
  interrupt: [
    "发送终端中断信号（可选附带后续指令文本）",
    "Send terminal interrupt (optional follow-up text)",
    "warning",
  ],
};

export function describeQueueMode(
  mode: AgentQueueMode,
  locale: Locale,
): { label: string; hint: string; tone: ObservabilityBadgeTone } {
  const [zh, en, tone] = QUEUE_MODE_META[mode];
  return { label: mode, hint: tr(locale, zh, en), tone };
}

const QUEUE_STATUS_META: Record<AgentQueueStatus, [string, string, ObservabilityBadgeTone, boolean]> = {
  queued: ["排队中", "queued", "info", false],
  delivering: ["投递中", "delivering", "warning", true],
  delivered: ["已送达", "delivered", "success", false],
  cancelled: ["已取消", "cancelled", "neutral", false],
  failed: ["失败", "failed", "danger", false],
};

export function describeQueueStatus(
  status: AgentQueueStatus,
  locale: Locale,
): { label: string; tone: ObservabilityBadgeTone; live: boolean } {
  const [zh, en, tone, live] = QUEUE_STATUS_META[status];
  return { label: tr(locale, zh, en), tone, live };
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
  if (item.status !== "delivering" || item.claimed_at_ms === null) return null;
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

export function computeReorderTargetBeforeId(
  items: readonly AgentQueueItem[],
  itemId: number,
  direction: ReorderDirection,
): { ok: true; beforeId: number | null } | { ok: false } {
  const queued = items.filter((item) => item.status === "queued");
  const idx = queued.findIndex((item) => item.id === itemId);
  if (idx < 0 || queued.length < 2) return { ok: false };
  if (direction === "top") return idx === 0 ? { ok: false } : { ok: true, beforeId: queued[0].id };
  if (direction === "up")
    return idx === 0 ? { ok: false } : { ok: true, beforeId: queued[idx - 1].id };
  if (direction === "down") {
    if (idx === queued.length - 1) return { ok: false };
    return { ok: true, beforeId: idx + 2 < queued.length ? queued[idx + 2].id : null };
  }
  return idx === queued.length - 1 ? { ok: false } : { ok: true, beforeId: null };
}

export type SendPolicyMode =
  | "only_if_guard"
  | "only_if_guard_idle"
  | "only_if_guard_working"
  | "when_unblocked"
  | "force_even_if_blocked"
  | "only_if_idle"
  | "only_if_working";

export const defaultSendPolicyMode = (snapshot: TuiSnapshot | null): SendPolicyMode =>
  snapshot !== null && snapshot.fidelity.fidelity === "styled_vt"
    ? "only_if_guard"
    : "when_unblocked";
