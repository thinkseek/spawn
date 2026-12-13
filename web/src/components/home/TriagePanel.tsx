// Keyboard-first `needs_you` triage UI (Wave 5 Track 5B / issue #384
// Part B): the `useTriage` window-keyboard controller over ActionRequired's
// act queue, the inline preview (full alert evidence + CausalChain), and the
// two-step judgment arm bar that hands the owner the exact CLI command
// (there is no HTTP alert-judge route — see triage.ts).

import { useCallback, useEffect, useMemo, useReducer, useRef } from "react";
import type { RefObject } from "react";

import { copyText } from "../../clipboard.ts";
import { useTypingHold } from "../../composerTypingGuard.ts";
import { focusOf } from "../../keys.ts";
import type { HomeActionItem } from "../../homeModel.ts";
import {
  createTriageKeyDownHandler,
  initialTriageState,
  isTriageJudgeable,
  judgeCommand,
  triageReducer,
  type TriageState,
  type TriageVerdict,
} from "../../triage.ts";
import { chainFromAlertAction } from "../../causalTrace.ts";
import { CopyCommand } from "../missions/MissionActions.tsx";
import { CausalChain } from "../causal/CausalChain.tsx";
import { cx, tr, useLocale } from "../ui";

/** Whether an action item carries an alert the owner has not judged yet.
 * Delegates to the shared pure predicate so the keyboard factory, the arm
 * bar and the reconcile judgeable set all apply the same verdict rule. */
export function isAlertJudgeable(item: HomeActionItem): boolean {
  return isTriageJudgeable(item);
}

/** The untruncated human-readable evidence behind an action card, for the
 * expanded preview of non-alert subjects (alerts render the CausalChain). */
export function fullActionText(item: HomeActionItem): string | null {
  const subject = item.subject;
  switch (subject.kind) {
    case "supervisor_question":
      return subject.text;
    case "escalation":
      return [subject.why, subject.line, subject.label].filter(Boolean).join("\n");
    case "mission_halted":
      return [subject.reason, subject.gone.length ? `gone: ${subject.gone.join(", ")}` : null]
        .filter(Boolean)
        .join("\n");
    case "source_held":
      return [subject.reason, subject.waiting != null ? `waiting: ${subject.waiting}` : null]
        .filter(Boolean)
        .join("\n");
    case "alert":
      return `${subject.subject}\n${subject.text}`;
    case "task_stall":
      return [
        `task #${subject.task} (${subject.task_state})`,
        `${subject.reason} [job ${subject.job}: ${subject.job_state}]`,
        subject.node ? `node: ${subject.node}` : null,
      ]
        .filter(Boolean)
        .join("\n");
    case "prompt":
      return [subject.summary, subject.excerpt].filter(Boolean).join("\n");
    case "agent_waiting":
      return [subject.ask, subject.text].filter(Boolean).join("\n");
    case "task_recovery":
      return [
        `task #${subject.task_id} (${subject.mission_name})`,
        `phase: ${subject.phase_kind}`,
        subject.reason,
        subject.bill_count && subject.total_usd
          ? `bills: ${subject.bill_count} ($${subject.total_usd})`
          : null,
      ]
        .filter(Boolean)
        .join("\n");
  }
}

/** The inline preview shown when the active card is toggled open. Alert
 * cards get the full evidence plus the interactive causal explorer; other
 * cards get their complete text. */
export function TriagePreview({ item }: { item: HomeActionItem }) {
  const chain = useMemo(() => chainFromAlertAction(item), [item]);
  if (chain) {
    return (
      <div className="mt-2">
        <CausalChain chain={chain} />
      </div>
    );
  }
  const text = fullActionText(item);
  if (!text) return null;
  return (
    <pre className="mt-2 max-h-72 overflow-auto whitespace-pre-wrap break-words rounded-chip border border-surface-border/70 bg-inset/30 p-2 font-mono text-micro leading-relaxed text-foreground/85">
      {text}
    </pre>
  );
}

/** The two-step arm bar: names the pending verdict and offers the exact
 * CLI command with copy. The browser cannot execute `spawn alert judge`. */
export function TriageArmBar({
  item,
  verdict,
  onCancel,
}: {
  item: HomeActionItem;
  verdict: TriageVerdict;
  onCancel: () => void;
}) {
  const { locale } = useLocale();
  if (!isAlertJudgeable(item) || item.subject.kind !== "alert") return null;
  const command = judgeCommand(item.subject.alert_key, verdict);
  return (
    <div
      data-triage-arm={verdict}
      aria-live="polite"
      className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-1.5 rounded-md border border-warning/30 bg-wait-tint px-2 py-1.5"
    >
      <span className="inline-flex h-5 items-center rounded-md bg-warning/15 px-1.5 text-micro font-bold text-warning ring-1 ring-inset ring-warning/30">
        {verdict === "right"
          ? tr(locale, "判定：属实 · 按 Enter 确认", "Judge: right · Enter to confirm")
          : tr(locale, "判定：误报 · 按 Enter 确认（CLI: false）", "Judge: wrong · Enter to confirm (CLI: false)")}
      </span>
      <CopyCommand command={command} />
      <button
        type="button"
        onClick={onCancel}
        className="inline-flex h-6 items-center rounded-chip px-1.5 text-micro font-medium text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        {tr(locale, "取消 (Esc)", "Cancel (Esc)")}
      </button>
      <span className="basis-full text-micro leading-relaxed text-muted-foreground">
        {tr(
          locale,
          "浏览器无法直接执行判定：复制上面的命令，在本机终端运行即可（键盘确认也会复制命令）。",
          "The browser cannot run the judgment itself: copy the command and run it in a terminal (keyboard confirm copies it too).",
        )}
      </span>
    </div>
  );
}

export interface TriageController {
  readonly state: TriageState;
  /** Clamped active index for rendering the ring. */
  readonly activeIndex: number;
  readonly activeKey: string | null;
  /** Attach to the acts `<ul>` so keyboard scrolling stays inside the list. */
  readonly listRef: RefObject<HTMLUListElement | null>;
  toggle: (itemKey: string) => void;
  setActive: (index: number) => void;
  arm: (itemKey: string, verdict: TriageVerdict) => void;
  disarm: () => void;
}

function scrollActiveIntoView(list: HTMLUListElement | null): void {
  const root = list ?? document;
  const active = root.querySelector<HTMLElement>("[data-triage-active='true']");
  active?.scrollIntoView({ block: "nearest" });
}

/**
 * Owns the triage state machine and the window keydown layer for the
 * ActionRequired act queue. The listener is installed once and reads the
 * latest queue/state through refs; all guards (text fields, modal,
 * modifiers, repeat, composition) are applied by `triageKeyIntent` via
 * `focusOf`.
 */
export function useTriage(acts: readonly HomeActionItem[]): TriageController {
  const [state, dispatch] = useReducer(triageReducer, initialTriageState);
  const listRef = useRef<HTMLUListElement | null>(null);
  const actsRef = useRef(acts);
  actsRef.current = acts;
  const stateRef = useRef(state);
  stateRef.current = state;
  // Items that arrived while the owner was typing take no r/w verdict until
  // the typing goes idle (or the form is submitted).
  const heldKeys = useTypingHold(acts.map((item) => item.key));

  const keysSignature = acts.map((item) => item.key).join("\u0000");
  // Cards whose alert is still unjudged. When a verdict lands on the server
  // the key leaves this signature and the reconcile action disarms any stale
  // r/w arm (R2 P1-3/P1-5).
  const judgeableSignature = acts.filter(isAlertJudgeable).map((item) => item.key).join("\u0000");
  useEffect(() => {
    dispatch({
      type: "reconcile",
      keys: keysSignature === "" ? [] : keysSignature.split("\u0000"),
      judgeableKeys: judgeableSignature === "" ? [] : judgeableSignature.split("\u0000"),
    });
  }, [keysSignature, judgeableSignature]);

  // The window keyboard layer is installed only while the queue is non-empty
  // or an arm is pending; with nothing to triage the page keeps native key
  // behavior (scroll, focused-control activation) instead of a global
  // preventDefault (R2 P1-3). The real guard order lives in the pure
  // createTriageKeyDownHandler so the same handler is unit-tested.
  const enabled = acts.length > 0 || state.armed !== null;
  useEffect(() => {
    // Issue #484 item 3: with an empty queue and no pending arm there is
    // nothing to triage, so do NOT install the window keydown layer at all
    // (the effect re-runs on the `enabled` flip and attaches/detaches the
    // same factory-bound listener). The pure handler itself also passes
    // every key through on an empty queue; this keeps the global listener
    // (and its focus/modal queries) off the page in the empty state.
    if (!enabled) return;
    const onKeyDown = createTriageKeyDownHandler({
      state: () => stateRef.current,
      queue: () => actsRef.current,
      isJudgeable: (item) => !heldKeys().has(item.key) && isAlertJudgeable(item),
      focus: () => focusOf(document.activeElement, document),
      dispatch,
      onNavigate: () => requestAnimationFrame(() => scrollActiveIntoView(listRef.current)),
      onConfirm: (item, verdict) => {
        if (item.subject.kind !== "alert") return;
        const command = judgeCommand(item.subject.alert_key, verdict);
        void copyText(command);
        dispatch({ type: "markCopied", itemKey: item.key });
      },
    });
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [enabled, heldKeys]);

  const toggle = useCallback((itemKey: string) => dispatch({ type: "toggle", itemKey }), []);
  const setActive = useCallback((index: number) => dispatch({ type: "setActive", index }), []);
  const arm = useCallback(
    (itemKey: string, verdict: TriageVerdict) => dispatch({ type: "arm", itemKey, verdict }),
    [],
  );
  const disarm = useCallback(() => dispatch({ type: "disarm" }), []);

  const activeIndex = acts.length === 0 ? 0 : Math.min(state.activeIndex, acts.length - 1);
  const activeKey = acts[activeIndex]?.key ?? null;

  return { state, activeIndex, activeKey, listRef, toggle, setActive, arm, disarm };
}

/** The bilingual key-hint line for the triage queue. */
export function TriageKeyHint({ className }: { className?: string }) {
  const { locale } = useLocale();
  return (
    <p
      className={cx(
        "flex flex-wrap items-center gap-x-2 gap-y-1 text-micro text-faint-foreground",
        className,
      )}
      data-triage-hint
    >
      <Kbd>j</Kbd>/<Kbd>k</Kbd>
      {tr(locale, "或 ↑↓ 移动", "or ↑↓ move")}
      <Kbd>Enter</Kbd>/<Kbd>Space</Kbd>/<Kbd>d</Kbd>
      {tr(locale, "展开预览", "toggle preview")}
      <Kbd>r</Kbd>
      {tr(locale, "属实", "right")}
      <Kbd>w</Kbd>
      {tr(locale, "误报", "wrong")}
    </p>
  );
}

function Kbd({ children }: { children: string }) {
  return (
    <kbd className="inline-flex h-4 min-w-4 items-center justify-center rounded border border-surface-border bg-inset px-1 font-mono text-[10px] font-semibold text-muted-foreground">
      {children}
    </kbd>
  );
}
