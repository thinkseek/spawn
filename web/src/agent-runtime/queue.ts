// Persistent queue & events-ledger state machines, guard/key helpers, and queue view models.
import { tr, type Locale } from "../i18n.ts";
import { sameJsonValue } from "./events.ts";
import { formatDurationCompact, type ObservabilityBadgeTone } from "./format.ts";
import { guardRefusal, type ActionCapabilities, type BuildRefusal } from "./snapshot.ts";
import type {
  AgentHttpError,
  AgentLedgerSyncSummary,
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
  | {
      kind: "unauthorized";
      address: string;
      message: string;
    }
  | {
      kind: "forbidden_external";
      address: string;
      message: string;
    }
  | {
      kind: "not_found";
      address: string;
      message: string;
    }
  | {
      kind: "error";
      address: string;
      includeClosed: boolean;
      message: string;
      previous: AgentQueueList | null;
    };

export type AgentQueueEvent =
  | { type: "cleared" }
  | {
      type: "selected";
      address: string;
      includeClosed: boolean;
    }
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
  if (state.kind === "ready" && state.address === address) return state.list;
  if (
    (state.kind === "loading" || state.kind === "error") &&
    state.address === address &&
    state.previous?.address === address
  ) {
    return state.previous;
  }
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
    case "fetch_failed": {
      const { kind, message } = event.error;
      if (kind === "unauthorized") return { kind: "unauthorized", address: event.address, message };
      if (kind === "forbidden_external" || kind === "forbidden_origin")
        return { kind: "forbidden_external", address: event.address, message };
      if (kind === "not_found") return { kind: "not_found", address: event.address, message };
      return {
        kind: "error",
        address: event.address,
        includeClosed: event.includeClosed,
        message,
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
  if (state.kind === "ready")
    return state.address === selectedAddress && state.list.address === selectedAddress
      ? state.list
      : null;
  if (state.kind === "loading" || state.kind === "error") {
    return state.address === selectedAddress && state.previous?.address === selectedAddress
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
  | {
      kind: "submitting";
      address: string;
      op: QueueMutationOp;
    }
  | {
      kind: "succeeded";
      address: string;
      op: QueueMutationOp;
      message: string;
      atMs: number;
    }
  | {
      kind: "conflict_idempotency";
      address: string;
      op: QueueMutationOp;
      message: string;
    }
  | {
      kind: "conflict_guard_mismatch";
      address: string;
      op: QueueMutationOp;
      expectedGuard: string | null;
      actualGuard: string | null;
      message: string;
    }
  | {
      kind: "conflict_state";
      address: string;
      op: QueueMutationOp;
      message: string;
    }
  | {
      kind: "forbidden_readonly";
      address: string;
      message: string;
    }
  | {
      kind: "unauthorized";
      address: string;
      message: string;
    }
  | {
      kind: "failed";
      address: string;
      op: QueueMutationOp;
      message: string;
    };

export type QueueMutationEvent =
  | { type: "reset" }
  | {
      type: "started";
      address: string;
      op: QueueMutationOp;
    }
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

const isForbiddenKind = (k: AgentHttpError["kind"]) =>
  k === "forbidden_readonly" || k === "forbidden_external" || k === "forbidden_origin";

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
      if (isForbiddenKind(err.kind))
        return { kind: "forbidden_readonly", address, message: err.message };
      if (err.kind === "unauthorized")
        return { kind: "unauthorized", address, message: err.message };
      return { kind: "failed", address, op, message: err.message };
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
  | {
      kind: "forbidden_readonly";
      address: string;
      message: string;
    }
  | {
      kind: "unauthorized";
      address: string;
      message: string;
    }
  | {
      kind: "failed";
      address: string;
      message: string;
    };

export type EventsSyncEvent =
  | { type: "reset" }
  | { type: "started"; address: string }
  | {
      type: "succeeded";
      address: string;
      summary: AgentLedgerSyncSummary;
      nowMs: number;
    }
  | {
      type: "failed";
      address: string;
      error: AgentHttpError;
    };

export function reduceEventsSync(_state: EventsSyncState, event: EventsSyncEvent): EventsSyncState {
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
      if (isForbiddenKind(event.error.kind))
        return { kind: "forbidden_readonly", address: event.address, message: event.error.message };
      if (event.error.kind === "unauthorized")
        return { kind: "unauthorized", address: event.address, message: event.error.message };
      return { kind: "failed", address: event.address, message: event.error.message };
  }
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

export function queueKeyServes(
  use: QueueKeyUse | undefined,
  request: QueueRequestIdentity,
): boolean {
  if (use === undefined) return true;
  return (
    use.kind === "sent" &&
    use.request.address === request.address &&
    use.request.mode === request.mode &&
    use.request.text === request.text
  );
}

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
  const request: AgentQueueDispatchRequest = {
    mode: params.mode,
    key: params.key,
    ...(params.text.length > 0 || !allowEmpty ? { text: params.text } : {}),
    ...guard.fields,
  };
  return { ok: true, request };
}

const QUEUE_MODE_META: Record<
  AgentQueueMode,
  { zh: string; en: string; tone: ObservabilityBadgeTone }
> = {
  auto: {
    zh: "终端空闲且队列为空时立即发送，否则持久入队",
    en: "Deliver now if idle and queue empty; otherwise enqueue persistently",
    tone: "info",
  },
  steer: {
    zh: "如代理忙碌则先中断再立即插队发送",
    en: "Interrupt active turn if busy and deliver immediately",
    tone: "purple",
  },
  queue: {
    zh: "不打扰当前回合，持久化追加到队尾",
    en: "Append persistently to tail without disturbing current turn",
    tone: "neutral",
  },
  interrupt: {
    zh: "发送终端中断信号（可选附带后续指令文本）",
    en: "Send terminal interrupt (optional follow-up text)",
    tone: "warning",
  },
};

export function describeQueueMode(
  mode: AgentQueueMode,
  locale: Locale,
): { label: string; hint: string; tone: ObservabilityBadgeTone } {
  const m = QUEUE_MODE_META[mode];
  return { label: mode, hint: tr(locale, m.zh, m.en), tone: m.tone };
}

const QUEUE_STATUS_META: Record<
  AgentQueueStatus,
  { zh: string; en: string; tone: ObservabilityBadgeTone; live: boolean }
> = {
  queued: { zh: "排队中", en: "queued", tone: "info", live: false },
  delivering: { zh: "投递中", en: "delivering", tone: "warning", live: true },
  delivered: { zh: "已送达", en: "delivered", tone: "success", live: false },
  cancelled: { zh: "已取消", en: "cancelled", tone: "neutral", live: false },
  failed: { zh: "失败", en: "failed", tone: "danger", live: false },
};

export function describeQueueStatus(
  status: AgentQueueStatus,
  locale: Locale,
): { label: string; tone: ObservabilityBadgeTone; live: boolean } {
  const s = QUEUE_STATUS_META[status];
  return { label: tr(locale, s.zh, s.en), tone: s.tone, live: s.live };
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

export const isGuardedPolicyMode = (mode: SendPolicyMode): boolean =>
  mode === "only_if_guard" || mode === "only_if_guard_idle" || mode === "only_if_guard_working";

export const defaultSendPolicyMode = (snapshot: TuiSnapshot | null): SendPolicyMode =>
  snapshot !== null && snapshot.fidelity.fidelity === "styled_vt"
    ? "only_if_guard"
    : "when_unblocked";
