// Home attention-item triage sections, drag-to-settle range, and 5s undo (#620).
import type { AgentLiveBucket } from "./homeModel.ts";
import { readObjectOrNull as obj } from "./wire.ts";

export type AttentionBucket =
  | { readonly kind: "active" }
  | { readonly kind: "snoozed"; readonly wake_at_ms: number }
  | { readonly kind: "settled"; readonly settled_at_ms: number };

export type TriageTo =
  | { readonly kind: "active" }
  | { readonly kind: "settled" }
  | { readonly kind: "snoozed"; readonly for_ms: number };

export interface TriageSet {
  readonly target: string;
  readonly to: TriageTo;
}
export type TriageKind = "settle" | "snooze" | "wake";

export const SNOOZE_MS = 60 * 60 * 1000;
export const UNDO_MS = 5_000;

const TRIAGE_TO: Readonly<Record<TriageKind, TriageTo>> = {
  settle: { kind: "settled" },
  snooze: { kind: "snoozed", for_ms: SNOOZE_MS },
  wake: { kind: "active" },
};

export function triageBatch(kind: TriageKind, targets: readonly string[]): TriageSet[] {
  const to = TRIAGE_TO[kind];
  return [...new Set(targets)].map((target) => ({ target, to }));
}

export interface TriageItem {
  readonly key: string;
  readonly session_id: string | null;
  readonly attention: AttentionBucket;
}
export interface TriageAgent {
  readonly session_id: string;
  readonly bucket: AgentLiveBucket;
}
export interface TriageSections<I extends TriageItem, A extends TriageAgent> {
  readonly active: I[];
  readonly working: A[];
  readonly snoozed: I[];
  readonly settled: I[];
}

export function triageSections<I extends TriageItem, A extends TriageAgent>(
  items: readonly I[],
  agents: readonly A[],
  returned: ReadonlySet<string>,
): TriageSections<I, A> {
  const of = (kind: AttentionBucket["kind"]) => items.filter((i) => i.attention.kind === kind);
  const active = of("active");
  const back = (i: I) => (i.session_id !== null && returned.has(i.session_id) ? 0 : 1);
  const ordered = active
    .map((item, idx) => ({ item, idx }))
    .sort((a, b) => back(a.item) - back(b.item) || a.idx - b.idx)
    .map(({ item }) => item);
  const asking = new Set(active.flatMap((i) => (i.session_id ? [i.session_id] : [])));
  return {
    active: ordered,
    working: agents.filter((a) => a.bucket === "running" && !asking.has(a.session_id)),
    snoozed: of("snoozed"),
    settled: of("settled"),
  };
}

export const returnedFromWorking = (
  returned: ReadonlySet<string>,
  wasWorking: ReadonlySet<string>,
  activeSessions: ReadonlySet<string>,
): Set<string> => new Set([...returned, ...wasWorking].filter((s) => activeSessions.has(s)));

export type DragState =
  | { readonly phase: "idle" }
  | {
      readonly phase: "dragging";
      readonly kind: TriageKind;
      readonly anchor: number;
      readonly current: number;
    };

export type DragEvent =
  | { readonly type: "press"; readonly kind: TriageKind; readonly index: number }
  | { readonly type: "enter"; readonly index: number }
  | { readonly type: "cancel" }
  | { readonly type: "release" };

export const DRAG_IDLE: DragState = { phase: "idle" };

export function dragReducer(state: DragState, event: DragEvent): DragState {
  if (event.type === "press")
    return { phase: "dragging", kind: event.kind, anchor: event.index, current: event.index };
  if (event.type === "enter")
    return state.phase === "dragging" ? { ...state, current: event.index } : state;
  return DRAG_IDLE;
}

export function dragRange(state: DragState, keys: readonly string[]): string[] {
  if (state.phase !== "dragging") return [];
  const from = Math.max(0, Math.min(state.anchor, state.current));
  const to = Math.min(keys.length - 1, Math.max(state.anchor, state.current));
  return keys.slice(from, to + 1);
}

export interface TriageUndoToken {
  readonly actionId: string;
  readonly kind: TriageKind;
  readonly targetIds: readonly string[];
  readonly expiresAtMs: number;
  readonly undo: readonly TriageSet[];
}

export const undoToken = (
  actionId: string,
  kind: TriageKind,
  targets: readonly string[],
  undo: readonly TriageSet[],
  nowMs: number,
): TriageUndoToken => ({
  actionId,
  kind,
  targetIds: [...targets],
  expiresAtMs: nowMs + UNDO_MS,
  undo: [...undo],
});

export const undoLive = (token: TriageUndoToken | null, nowMs: number): token is TriageUndoToken =>
  token !== null && nowMs < token.expiresAtMs && token.undo.length > 0;

export const isUndoShortcut = (e: {
  key: string;
  metaKey: boolean;
  ctrlKey: boolean;
  shiftKey: boolean;
  altKey: boolean;
}): boolean => e.key.toLowerCase() === "z" && (e.metaKey || e.ctrlKey) && !e.shiftKey && !e.altKey;

function readTo(value: unknown): TriageTo | null {
  const raw = obj(value);
  if (!raw) return null;
  if (raw.kind === "active" || raw.kind === "settled") return { kind: raw.kind };
  if (raw.kind === "snoozed" && typeof raw.for_ms === "number" && raw.for_ms > 0)
    return { kind: "snoozed", for_ms: raw.for_ms };
  return null;
}

export function readUndo(body: unknown): TriageSet[] | null {
  const undo = obj(body)?.undo;
  if (!Array.isArray(undo)) return null;
  const sets: TriageSet[] = [];
  for (const entry of undo) {
    const raw = obj(entry);
    const to = raw ? readTo(raw.to) : null;
    if (!raw || typeof raw.target !== "string" || !to) return null;
    sets.push({ target: raw.target, to });
  }
  return sets;
}
