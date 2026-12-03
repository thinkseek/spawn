// Pure keyboard-triage state machine for Wave 5 Track 5B / issue #384
// Part B. `keys.ts` maps raw keydowns to `TriageIntent`; this module owns
// the roving selection, the per-card inline-preview expansion and the
// two-step armed judgment, plus the exact CLI fallback command.
//
// Backend reality (verified read-only in crates/spawn-cli/src/alerts/cli.rs
// and serve.rs): there is NO HTTP alert-judge route — the only alert write
// path is the CLI `spawn alert judge <key>... right|false|stale|duplicate`
// (the verdict is the LAST word; `w` ("wrong") maps to the CLI word
// `false`). The browser therefore cannot submit the judgment itself: the
// armed confirm copies the exact command for the owner to run in a terminal,
// with bilingual labeling in the UI.

import { triageKeyIntent, type TriageIntent, type TriagePress } from "./keys.ts";
import type { HomeActionItem } from "./homeModel.ts";

/** The two one-key judgments the triage layer arms. `wrong` is the brief's
 * word; the CLI's verdict vocabulary uses `false` for a wrong alert. */
export type TriageVerdict = "right" | "wrong";

/** The exact CLI verdict word for each triage verdict. */
export const TRIAGE_CLI_VERDICT: Record<TriageVerdict, "right" | "false"> = {
  right: "right",
  wrong: "false",
};

/** The CLI's full verdict vocabulary, pinned from
 * `crates/spawn-cli/src/alerts/cli.rs` `VERDICTS`. */
export const ALERT_JUDGE_VERDICTS = ["right", "false", "stale", "duplicate"] as const;

export interface TriageArm {
  /** The action item key the arm targets (always the active card). */
  readonly itemKey: string;
  readonly verdict: TriageVerdict;
}

export interface TriageState {
  /** Index into the current `acts` queue; clamped on reconcile/move. */
  readonly activeIndex: number;
  /** Item keys whose inline excerpt + causal preview is expanded. */
  readonly expanded: ReadonlySet<string>;
  /** Pending two-step judgment, or null. */
  readonly armed: TriageArm | null;
  /** Item key whose judge command was last copied by a confirm. */
  readonly copiedKey: string | null;
}

export const initialTriageState: TriageState = {
  activeIndex: 0,
  expanded: new Set<string>(),
  armed: null,
  copiedKey: null,
};

export type TriageAction =
  | { readonly type: "move"; readonly delta: 1 | -1; readonly count: number }
  | { readonly type: "setActive"; readonly index: number }
  | { readonly type: "toggle"; readonly itemKey: string }
  | { readonly type: "arm"; readonly itemKey: string; readonly verdict: TriageVerdict }
  | { readonly type: "disarm" }
  | { readonly type: "markCopied"; readonly itemKey: string }
  /** Reconcile with the rendered queue: clamp the index and drop state for
   *  items that left the queue (answered/hidden after the 12s linger).
   *  `judgeableKeys`, when provided, additionally disarms an arm whose card
   *  is no longer judgeable (e.g. the alert now carries an owner verdict). */
  | {
      readonly type: "reconcile";
      readonly keys: readonly string[];
      readonly judgeableKeys?: readonly string[];
    };

function clampIndex(index: number, count: number): number {
  if (count <= 0) return 0;
  if (!Number.isFinite(index)) return 0;
  return Math.min(count - 1, Math.max(0, Math.floor(index)));
}

/** Pure reducer. Movement clears any pending arm (the arm targets the card
 * that was active when `r`/`w` was pressed); toggling expansion is independent
 * of the selection. */
export function triageReducer(state: TriageState, action: TriageAction): TriageState {
  switch (action.type) {
    case "move": {
      if (action.count <= 0) return state;
      const next = clampIndex(state.activeIndex + action.delta, action.count);
      if (next === state.activeIndex && state.armed === null) return state;
      return {
        ...state,
        activeIndex: next,
        armed: null,
        copiedKey: null,
      };
    }
    case "setActive": {
      const next = clampIndex(action.index, Number.POSITIVE_INFINITY);
      if (next === state.activeIndex && state.armed === null) return state;
      return { ...state, activeIndex: next, armed: null, copiedKey: null };
    }
    case "toggle": {
      const expanded = new Set(state.expanded);
      if (expanded.has(action.itemKey)) expanded.delete(action.itemKey);
      else expanded.add(action.itemKey);
      return { ...state, expanded };
    }
    case "arm":
      return { ...state, armed: { itemKey: action.itemKey, verdict: action.verdict }, copiedKey: null };
    case "disarm":
      return state.armed === null ? state : { ...state, armed: null };
    case "markCopied":
      return { ...state, copiedKey: action.itemKey };
    case "reconcile": {
      const keySet = new Set(action.keys);
      // When the adapter supplies the judgeable set, an arm on a card that
      // became non-judgeable (a verdict landed) is disarmed; omitting the
      // field keeps the legacy key-presence-only behavior.
      const judgeableSet =
        action.judgeableKeys === undefined ? null : new Set(action.judgeableKeys);
      const activeIndex = clampIndex(state.activeIndex, action.keys.length);
      const expanded = new Set([...state.expanded].filter((key) => keySet.has(key)));
      let armed = state.armed && keySet.has(state.armed.itemKey) ? state.armed : null;
      if (armed !== null && judgeableSet !== null && !judgeableSet.has(armed.itemKey)) {
        armed = null;
      }
      const copiedKey = state.copiedKey && keySet.has(state.copiedKey) ? state.copiedKey : null;
      // Return the same state reference when nothing changed so React bails
      // out of the reconcile effect's dispatch.
      if (
        activeIndex === state.activeIndex &&
        expanded.size === state.expanded.size &&
        armed === state.armed &&
        copiedKey === state.copiedKey
      ) {
        return state;
      }
      return { ...state, activeIndex, expanded, armed, copiedKey };
    }
  }
}

/** Shell-quote one argument. Alert keys match `[A-Za-z0-9_:.-]+` (verified
 * against the Rust key shapes), so the common path is unquoted; anything
 * outside that safe set gets single-quoted with the POSIX escape. */
export function shellQuoteArg(arg: string): string {
  if (arg !== "" && /^[A-Za-z0-9_:./-]+$/.test(arg)) return arg;
  return `'${arg.replace(/'/g, `'\\''`)}'`;
}

/** The exact command the owner runs to judge one alert:
 * `spawn alert judge <alert_key> right|false`. */
export function judgeCommand(alertKey: string, verdict: TriageVerdict): string {
  return `spawn alert judge ${shellQuoteArg(alertKey)} ${TRIAGE_CLI_VERDICT[verdict]}`;
}

/** The keyboard intent mapped onto a concrete reducer action for the active
 * item. Returns null when the intent needs no state change (e.g. confirm
 * without an arm, or a movement with an empty queue). The React layer
 * handles side effects (clipboard, scroll) around the confirm action. */
export function triageIntentAction(
  intent: TriageIntent,
  state: TriageState,
  activeItemKey: string | null,
  queueCount: number,
): TriageAction | null {
  if (!intent) return null;
  switch (intent.kind) {
    case "next":
      return { type: "move", delta: 1, count: queueCount };
    case "prev":
      return { type: "move", delta: -1, count: queueCount };
    case "togglePreview":
      return activeItemKey ? { type: "toggle", itemKey: activeItemKey } : null;
    case "armRight":
      return activeItemKey ? { type: "arm", itemKey: activeItemKey, verdict: "right" } : null;
    case "armWrong":
      return activeItemKey ? { type: "arm", itemKey: activeItemKey, verdict: "wrong" } : null;
    case "cancel":
      return { type: "disarm" };
    case "confirm":
      // Confirm is only meaningful with a live arm on the active card; the
      // hook performs the clipboard copy and dispatches markCopied.
      return state.armed && state.armed.itemKey === activeItemKey
        ? { type: "markCopied", itemKey: state.armed.itemKey }
        : null;
  }
}

/** Build the `TriagePress` from a DOM keydown event plus focus facts, kept
 * here so the React hook stays a thin adapter and tests can drive the full
 * mapping from plain event-shaped objects. */
export function triagePressFromEvent(
  event: {
    key: string;
    ctrlKey: boolean;
    altKey: boolean;
    metaKey: boolean;
    repeat: boolean;
    isComposing?: boolean;
  },
  focus: { inText: boolean; modal: boolean },
  armed: boolean,
): TriagePress {
  return {
    key: event.key,
    ctrlKey: event.ctrlKey,
    altKey: event.altKey,
    metaKey: event.metaKey,
    repeat: event.repeat,
    isComposing: event.isComposing,
    inText: focus.inText,
    modal: focus.modal,
    armed,
  };
}

/** Convenience: intent for an event in one call (used by the hook and tests). */
export function triageIntentForEvent(
  event: Parameters<typeof triagePressFromEvent>[0],
  focus: { inText: boolean; modal: boolean },
  armed: boolean,
): TriageIntent {
  return triageKeyIntent(triagePressFromEvent(event, focus, armed));
}

/** Whether a queue item can still receive an owner judgment via `r`/`w`
 * (R2 P1-3/P1-5): only an alert whose server subject carries no non-empty
 * verdict. An already-judged alert (`right`/`false`/`stale`/`duplicate`) is
 * evidence-only — the keyboard layer must not arm a duplicate judgment, and
 * reconcile disarms a stale arm for it. */
export function isTriageJudgeable(item: HomeActionItem): boolean {
  if (item.subject.kind !== "alert") return false;
  const verdict = item.subject.verdict;
  return verdict === undefined || verdict === null || verdict.trim() === "";
}

/** The keydown shape the triage handler reads. A real `KeyboardEvent` is
 * structurally compatible; Node tests pass plain objects with a recording
 * `preventDefault`. */
export interface TriageKeyEventLike {
  readonly key: string;
  readonly ctrlKey: boolean;
  readonly altKey: boolean;
  readonly metaKey: boolean;
  readonly repeat: boolean;
  readonly isComposing?: boolean;
  readonly target?: unknown;
  preventDefault(): void;
}

export interface TriageKeyFocus {
  readonly inText: boolean;
  readonly modal: boolean;
}

/** The DOM/React adapter surface the pure handler needs. The React hook
 * supplies refs-backed state/queue and the real `document.activeElement`
 * focus facts; tests supply plain fixtures. */
export interface TriageKeyHandlerHost {
  /** Latest reducer state (the hook reads a ref). */
  state(): TriageState;
  /** Latest rendered act queue (the hook reads a ref). */
  queue(): readonly HomeActionItem[];
  /** Actionability gate for arm/confirm on an item. */
  isJudgeable(item: HomeActionItem): boolean;
  /** Focus facts for the event (the adapter reads activeElement). */
  focus(event: TriageKeyEventLike): TriageKeyFocus;
  /** Dispatch a reducer action. */
  dispatch(action: TriageAction): void;
  /** A navigation gesture was dispatched; scroll the active card into view. */
  onNavigate?(delta: 1 | -1): void;
  /** A confirm gesture on a judgeable armed alert: the adapter copies the
   *  CLI command and dispatches `markCopied`. The factory does not dispatch
   *  it itself. */
  onConfirm?(item: HomeActionItem, verdict: TriageVerdict): void;
}

const INTERACTIVE_ACTIVATE_SELECTOR =
  "button, a, summary, input, textarea, select, [role='button'], [contenteditable='true']";

/** Native-control activation ownership: Enter/Space on a focused interactive
 * control must activate that control (toggle button, copy, choices) rather
 * than the global triage gesture. Letter keys never match this guard. */
function isInteractiveActivation(
  event: TriageKeyEventLike,
  intent: NonNullable<TriageIntent>,
): boolean {
  if (intent.kind !== "togglePreview" && intent.kind !== "confirm") return false;
  if (event.key !== "Enter" && event.key !== " " && event.key !== "Spacebar") return false;
  const target = event.target as
    | { closest?: (selector: string) => Element | null }
    | null
    | undefined;
  return typeof target?.closest === "function"
    ? target.closest(INTERACTIVE_ACTIVATE_SELECTOR) !== null
    : false;
}

/** Build the window keydown handler for the triage queue. The guard order is
 * the R2 P1-3 contract, shared by the React hook and the Node tests:
 *  1. map the raw event through the strict intent rules (modifiers, IME
 *     composition, text fields, modal, key repeat);
 *  2. let native Enter/Space activation of a focused interactive control
 *     own toggle/confirm — return WITHOUT preventDefault;
 *  3. with an empty queue and no pending arm, return without preventDefault
 *     so the browser keeps scrolling / activating;
 *  4. per-intent actionability gates; `preventDefault` is called only for a
 *     gesture that actually fires (so dead keys on non-judgeable cards and
 *     empty queues never hijack the page). */
export function createTriageKeyDownHandler(
  host: TriageKeyHandlerHost,
): (event: TriageKeyEventLike) => void {
  return (event: TriageKeyEventLike): void => {
    const current = host.state();
    const queue = host.queue();
    const focus = host.focus(event);
    const intent = triageKeyIntent(triagePressFromEvent(event, focus, current.armed !== null));
    if (!intent) return;

    if (isInteractiveActivation(event, intent)) return;

    if (queue.length === 0 && current.armed === null) return;

    const activeItem = queue[current.activeIndex] ?? queue[0] ?? null;

    switch (intent.kind) {
      case "next":
      case "prev": {
        if (queue.length === 0) return;
        event.preventDefault();
        const delta: 1 | -1 = intent.kind === "next" ? 1 : -1;
        host.dispatch({ type: "move", delta, count: queue.length });
        host.onNavigate?.(delta);
        break;
      }
      case "togglePreview": {
        if (!activeItem) return;
        event.preventDefault();
        host.dispatch({ type: "toggle", itemKey: activeItem.key });
        break;
      }
      case "armRight":
      case "armWrong": {
        if (!activeItem || !host.isJudgeable(activeItem)) return;
        event.preventDefault();
        host.dispatch({
          type: "arm",
          itemKey: activeItem.key,
          verdict: intent.kind === "armRight" ? "right" : "wrong",
        });
        break;
      }
      case "cancel": {
        if (current.armed === null) return;
        event.preventDefault();
        host.dispatch({ type: "disarm" });
        break;
      }
      case "confirm": {
        const arm = current.armed;
        if (!arm || !activeItem || arm.itemKey !== activeItem.key) return;
        if (!host.isJudgeable(activeItem)) return;
        event.preventDefault();
        host.onConfirm?.(activeItem, arm.verdict);
        break;
      }
    }
  };
}
