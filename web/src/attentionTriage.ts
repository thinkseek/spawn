// The owner's triage of Home's attention items (#620): the server's bucket
// of each `action_required` item (`attention`), the page's sections over it
// (Active, Working, Snoozed, Settled), the drag-to-settle range, and the
// 5-second undo of each triage.
//
// The server is the one truth of what is settled or snoozed and when an
// item wakes (crates/spawn-cli/src/serve/home/actions.rs `bucket`); nothing
// here reads a clock to decide a bucket. The Working section is the agents
// Home already counts as running, folded; an item of an agent that was
// folded there goes to the top of Active when it comes back.
//
// Pure: `node --test` loads it as it is.

import type { AgentLiveBucket } from "./homeModel.ts";

/** An item's bucket, as `/api/home` says it. */
export type AttentionBucket =
  | { readonly kind: "active" }
  | { readonly kind: "snoozed"; readonly wake_at_ms: number }
  | { readonly kind: "settled"; readonly settled_at_ms: number };

/** What a triage makes of one item (`POST /api/attention/triage`). */
export type TriageTo =
  | { readonly kind: "active" }
  | { readonly kind: "settled" }
  | { readonly kind: "snoozed"; readonly for_ms: number };

export interface TriageSet {
  readonly target: string;
  readonly to: TriageTo;
}

/** The three triages the page offers. */
export type TriageKind = "settle" | "snooze" | "wake";

/** How long a snooze from Home lasts. */
export const SNOOZE_MS = 60 * 60 * 1000;

/** How long a triage can be undone. */
export const UNDO_MS = 5_000;

export function triageTo(kind: TriageKind): TriageTo {
  switch (kind) {
    case "settle":
      return { kind: "settled" };
    case "snooze":
      return { kind: "snoozed", for_ms: SNOOZE_MS };
    case "wake":
      return { kind: "active" };
  }
}

/** One batch: every target to the same bucket. */
export function triageBatch(kind: TriageKind, targets: readonly string[]): TriageSet[] {
  const to = triageTo(kind);
  return [...new Set(targets)].map((target) => ({ target, to }));
}

/** The minimal shape of an item the sections read. */
export interface TriageItem {
  readonly key: string;
  readonly session_id: string | null;
  readonly attention: AttentionBucket;
}

/** The minimal shape of an agent the Working section reads. */
export interface TriageAgent {
  readonly session_id: string;
  readonly bucket: AgentLiveBucket;
}

export interface TriageSections<I extends TriageItem, A extends TriageAgent> {
  /** Items back from Working first, then the server's order. */
  readonly active: I[];
  /** Running agents with no active item: working, folded. */
  readonly working: A[];
  readonly snoozed: I[];
  readonly settled: I[];
}

/** The sections of `items` and `agents`; `returned` the sessions whose
 * items came back from Working ([`returnedFromWorking`]). */
export function triageSections<I extends TriageItem, A extends TriageAgent>(
  items: readonly I[],
  agents: readonly A[],
  returned: ReadonlySet<string>,
): TriageSections<I, A> {
  const of = (kind: AttentionBucket["kind"]) => items.filter((item) => item.attention.kind === kind);
  const active = of("active");
  const back = (item: I) => (item.session_id !== null && returned.has(item.session_id) ? 0 : 1);
  // A stable sort: the server's order within each part.
  const ordered = active.map((item, index) => ({ item, index })).sort((a, b) => back(a.item) - back(b.item) || a.index - b.index);
  const asking = new Set(active.flatMap((item) => (item.session_id ? [item.session_id] : [])));
  return {
    active: ordered.map(({ item }) => item),
    working: agents.filter((agent) => agent.bucket === "running" && !asking.has(agent.session_id)),
    snoozed: of("snoozed"),
    settled: of("settled"),
  };
}

/** The sessions shown at the top of Active because they came back from
 * Working: those `returned` before that still have an active item, and
 * those folded in Working at the last read (`wasWorking`) that now have one
 * (it finished, failed or asks for approval). */
export function returnedFromWorking(
  returned: ReadonlySet<string>,
  wasWorking: ReadonlySet<string>,
  activeSessions: ReadonlySet<string>,
): Set<string> {
  return new Set([...returned, ...wasWorking].filter((session) => activeSessions.has(session)));
}

// ---------------------------------------------------------------------------
// Drag-to-settle: press a row's Settle (or Wake) and drag over the rows; the
// contiguous range from the pressed row to the row under the pointer is
// triaged in one batch on release. Esc cancels with nothing sent.

export type DragState =
  | { readonly phase: "idle" }
  | { readonly phase: "dragging"; readonly kind: TriageKind; readonly anchor: number; readonly current: number };

export type DragEvent =
  | { readonly type: "press"; readonly kind: TriageKind; readonly index: number }
  | { readonly type: "enter"; readonly index: number }
  | { readonly type: "cancel" }
  | { readonly type: "release" };

export const DRAG_IDLE: DragState = { phase: "idle" };

export function dragReducer(state: DragState, event: DragEvent): DragState {
  switch (event.type) {
    case "press":
      return { phase: "dragging", kind: event.kind, anchor: event.index, current: event.index };
    case "enter":
      return state.phase === "dragging" ? { ...state, current: event.index } : state;
    case "cancel":
    case "release":
      return DRAG_IDLE;
  }
}

/** The keys of the range `state` covers in `keys` (none while idle). */
export function dragRange(state: DragState, keys: readonly string[]): string[] {
  if (state.phase !== "dragging") return [];
  const from = Math.max(0, Math.min(state.anchor, state.current));
  const to = Math.min(keys.length - 1, Math.max(state.anchor, state.current));
  return keys.slice(from, to + 1);
}

// ---------------------------------------------------------------------------
// Undo: each triage the server applied answers the batch that undoes it;
// the toast offers it for UNDO_MS (or Cmd/Ctrl+Z), once.

export interface TriageUndoToken {
  readonly actionId: string;
  readonly kind: TriageKind;
  readonly targetIds: readonly string[];
  /** On the page's clock: only how long the toast shows. */
  readonly expiresAtMs: number;
  /** The server's batch that puts every target back. */
  readonly undo: readonly TriageSet[];
}

export function undoToken(
  actionId: string,
  kind: TriageKind,
  targets: readonly string[],
  undo: readonly TriageSet[],
  nowMs: number,
): TriageUndoToken {
  return { actionId, kind, targetIds: [...targets], expiresAtMs: nowMs + UNDO_MS, undo: [...undo] };
}

export function undoLive(token: TriageUndoToken | null, nowMs: number): token is TriageUndoToken {
  return token !== null && nowMs < token.expiresAtMs && token.undo.length > 0;
}

/** Cmd+Z (macOS) or Ctrl+Z, without Shift or Alt (those redo or type). */
export function isUndoShortcut(event: {
  key: string;
  metaKey: boolean;
  ctrlKey: boolean;
  shiftKey: boolean;
  altKey: boolean;
}): boolean {
  return event.key.toLowerCase() === "z" && (event.metaKey || event.ctrlKey) && !event.shiftKey && !event.altKey;
}

function readTo(value: unknown): TriageTo | null {
  if (typeof value !== "object" || value === null) return null;
  const raw = value as Record<string, unknown>;
  if (raw.kind === "active" || raw.kind === "settled") return { kind: raw.kind };
  if (raw.kind === "snoozed" && typeof raw.for_ms === "number" && raw.for_ms > 0) {
    return { kind: "snoozed", for_ms: raw.for_ms };
  }
  return null;
}

/** The `undo` batch of a triage's answer; null when the answer is not one. */
export function readUndo(body: unknown): TriageSet[] | null {
  if (typeof body !== "object" || body === null) return null;
  const undo = (body as Record<string, unknown>).undo;
  if (!Array.isArray(undo)) return null;
  const sets: TriageSet[] = [];
  for (const entry of undo) {
    const raw = typeof entry === "object" && entry !== null ? (entry as Record<string, unknown>) : null;
    const to = raw ? readTo(raw.to) : null;
    if (!raw || typeof raw.target !== "string" || !to) return null;
    sets.push({ target: raw.target, to });
  }
  return sets;
}
