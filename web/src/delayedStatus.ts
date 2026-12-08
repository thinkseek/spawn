import { useEffect, useState } from "react";

/** Hysteresis for transient status hints (issue #619): a hint appears only
 * after its value has held for `showDelayMs`, and once shown it stays for at
 * least `minVisibleMs`, so a fast answer never flashes a hint on and off. */
export type DelayedStatusState<A> =
  | { readonly phase: "idle"; readonly key: string }
  | { readonly phase: "pending"; readonly key: string; readonly showAt: number }
  | { readonly phase: "shown"; readonly key: string; readonly value: A; readonly holdUntil: number };

export interface DelayedStatusInput<A> {
  readonly key: string;
  readonly value: A | null;
  /** The caller's timer for `delayedStatusDeadline` has fired. */
  readonly deadlinePassed: boolean;
  readonly showDelayMs?: number;
  readonly minVisibleMs?: number;
}

export const SHOW_DELAY_MS = 400;
export const MIN_VISIBLE_MS = 400;

/** One step of the machine; returns `state` itself when nothing changes. */
export function stepDelayedStatus<A>(
  state: DelayedStatusState<A> | null,
  input: DelayedStatusInput<A>,
  now: () => number,
): DelayedStatusState<A> {
  const { key, value } = input;
  const reached = (deadline: number) => input.deadlinePassed || now() >= deadline;
  if (state === null || state.key !== key) {
    return value === null ? { phase: "idle", key } : { phase: "pending", key, showAt: now() + (input.showDelayMs ?? SHOW_DELAY_MS) };
  }
  switch (state.phase) {
    case "idle":
      return value === null ? state : { phase: "pending", key, showAt: now() + (input.showDelayMs ?? SHOW_DELAY_MS) };
    case "pending":
      if (value === null) return { phase: "idle", key };
      return reached(state.showAt)
        ? { phase: "shown", key, value, holdUntil: now() + (input.minVisibleMs ?? MIN_VISIBLE_MS) }
        : state;
    case "shown":
      if (value === null) return reached(state.holdUntil) ? { phase: "idle", key } : state;
      return Object.is(value, state.value) ? state : { ...state, value };
  }
}

/** When the state next changes on its own, if ever. */
export function delayedStatusDeadline<A>(state: DelayedStatusState<A>): number | null {
  return state.phase === "pending" ? state.showAt : state.phase === "shown" ? state.holdUntil : null;
}

/** The value to render for `key`, or null while hidden. */
export function shownDelayedStatus<A>(state: DelayedStatusState<A>, key: string): A | null {
  return state.phase === "shown" && state.key === key ? state.value : null;
}

/** React wrapper: the value to show for `key`, with the hysteresis above. */
export function useDelayedStatus<A>(
  key: string,
  value: A | null,
  options?: { readonly showDelayMs?: number; readonly minVisibleMs?: number },
): A | null {
  const [state, setState] = useState<DelayedStatusState<A> | null>(null);
  const [firedAt, setFiredAt] = useState<number | null>(null);
  const deadline = state === null ? null : delayedStatusDeadline(state);
  const next = stepDelayedStatus(state, { key, value, deadlinePassed: deadline !== null && firedAt === deadline, ...options }, Date.now);
  if (next !== state) setState(next);
  const nextDeadline = delayedStatusDeadline(next);
  useEffect(() => {
    if (nextDeadline === null) return;
    const timer = window.setTimeout(() => setFiredAt(nextDeadline), Math.max(0, nextDeadline - Date.now()));
    return () => window.clearTimeout(timer);
  }, [nextDeadline]);
  return shownDelayedStatus(next, key);
}
