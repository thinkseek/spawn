// Persistent queue and events-ledger state machines, guard/key helpers,
// and queue view-model descriptions.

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
