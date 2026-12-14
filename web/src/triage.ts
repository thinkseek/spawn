// Pure keyboard-triage state machine for alert cards (issue #384 Part B).
import { triageKeyIntent, type TriageIntent, type TriagePress } from "./keys.ts";
import type { HomeActionItem } from "./homeModel.ts";

export type TriageVerdict = "right" | "wrong";
export const TRIAGE_CLI_VERDICT: Record<TriageVerdict, "right" | "false"> = {
  right: "right",
  wrong: "false",
};
export const ALERT_JUDGE_VERDICTS = ["right", "false", "stale", "duplicate"] as const;

export interface TriageArm {
  readonly itemKey: string;
  readonly verdict: TriageVerdict;
}

export interface TriageState {
  readonly activeIndex: number;
  readonly expanded: ReadonlySet<string>;
  readonly armed: TriageArm | null;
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
  | {
      readonly type: "reconcile";
      readonly keys: readonly string[];
      readonly judgeableKeys?: readonly string[];
    };

const clampIndex = (index: number, count: number): number =>
  count <= 0 || !Number.isFinite(index) ? 0 : Math.min(count - 1, Math.max(0, Math.floor(index)));

export function triageReducer(state: TriageState, action: TriageAction): TriageState {
  switch (action.type) {
    case "move":
    case "setActive": {
      if (action.type === "move" && action.count <= 0) return state;
      const next =
        action.type === "move"
          ? clampIndex(state.activeIndex + action.delta, action.count)
          : clampIndex(action.index, Number.POSITIVE_INFINITY);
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
      return {
        ...state,
        armed: { itemKey: action.itemKey, verdict: action.verdict },
        copiedKey: null,
      };
    case "disarm":
      return state.armed === null ? state : { ...state, armed: null };
    case "markCopied":
      return { ...state, copiedKey: action.itemKey };
    case "reconcile": {
      const keySet = new Set(action.keys);
      const judgeableSet =
        action.judgeableKeys === undefined ? null : new Set(action.judgeableKeys);
      const activeIndex = clampIndex(state.activeIndex, action.keys.length);
      const expanded = new Set([...state.expanded].filter((k) => keySet.has(k)));
      let armed = state.armed && keySet.has(state.armed.itemKey) ? state.armed : null;
      if (armed && judgeableSet && !judgeableSet.has(armed.itemKey)) armed = null;
      const copiedKey = state.copiedKey && keySet.has(state.copiedKey) ? state.copiedKey : null;
      if (
        activeIndex === state.activeIndex &&
        expanded.size === state.expanded.size &&
        armed === state.armed &&
        copiedKey === state.copiedKey
      )
        return state;
      return { ...state, activeIndex, expanded, armed, copiedKey };
    }
  }
}

export const shellQuoteArg = (arg: string): string =>
  arg !== "" && /^[A-Za-z0-9_:./-]+$/.test(arg) ? arg : `'${arg.replace(/'/g, `'\\''`)}'`;

export const judgeCommand = (alertKey: string, verdict: TriageVerdict): string =>
  `spawn alert judge ${shellQuoteArg(alertKey)} ${TRIAGE_CLI_VERDICT[verdict]}`;

export const triagePressFromEvent = (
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
): TriagePress => ({
  key: event.key,
  ctrlKey: event.ctrlKey,
  altKey: event.altKey,
  metaKey: event.metaKey,
  repeat: event.repeat,
  isComposing: event.isComposing,
  inText: focus.inText,
  modal: focus.modal,
  armed,
});

export function isTriageJudgeable(item: HomeActionItem): boolean {
  if (item.subject.kind !== "alert") return false;
  const v = item.subject.verdict;
  return v === undefined || v === null || v.trim() === "";
}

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

export interface TriageKeyHandlerHost {
  state(): TriageState;
  queue(): readonly HomeActionItem[];
  isJudgeable(item: HomeActionItem): boolean;
  focus(event: TriageKeyEventLike): TriageKeyFocus;
  dispatch(action: TriageAction): void;
  onNavigate?(delta: 1 | -1): void;
  onConfirm?(item: HomeActionItem, verdict: TriageVerdict): void;
}

const INTERACTIVE_ACTIVATE_SELECTOR =
  "button, a, summary, input, textarea, select, [role='button'], [contenteditable='true']";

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

export function createTriageKeyDownHandler(
  host: TriageKeyHandlerHost,
): (event: TriageKeyEventLike) => void {
  return (event) => {
    const current = host.state();
    const queue = host.queue();
    const intent = triageKeyIntent(
      triagePressFromEvent(event, host.focus(event), current.armed !== null),
    );
    if (!intent || isInteractiveActivation(event, intent)) return;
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
      case "togglePreview":
        if (!activeItem) return;
        event.preventDefault();
        host.dispatch({ type: "toggle", itemKey: activeItem.key });
        break;
      case "armRight":
      case "armWrong":
        if (!activeItem || !host.isJudgeable(activeItem)) return;
        event.preventDefault();
        host.dispatch({
          type: "arm",
          itemKey: activeItem.key,
          verdict: intent.kind === "armRight" ? "right" : "wrong",
        });
        break;
      case "cancel":
        if (current.armed === null) return;
        event.preventDefault();
        host.dispatch({ type: "disarm" });
        break;
      case "confirm": {
        const arm = current.armed;
        if (!arm || !activeItem || arm.itemKey !== activeItem.key || !host.isJudgeable(activeItem))
          return;
        event.preventDefault();
        host.onConfirm?.(activeItem, arm.verdict);
        break;
      }
    }
  };
}
