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
   *  items that left the queue (answered/hidden after the 12s linger). */
  | { readonly type: "reconcile"; readonly keys: readonly string[] };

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
      const activeIndex = clampIndex(state.activeIndex, action.keys.length);
      const expanded = new Set([...state.expanded].filter((key) => keySet.has(key)));
      const armed = state.armed && keySet.has(state.armed.itemKey) ? state.armed : null;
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
