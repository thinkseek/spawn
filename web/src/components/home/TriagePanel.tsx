import { useCallback, useEffect, useMemo, useReducer, useRef, type RefObject } from "react";

import { copyText } from "../../clipboard.ts";
import { useTypingHold } from "../../composerTypingGuard.ts";
import { focusOf } from "../../keys.ts";
import { escalationTitle, humanizeEscalationLine, localizeEscalationLabel, localizeHaltReason } from "../../home.ts";
import type { HomeActionItem } from "../../homeModel.ts";
import type { Locale } from "../../i18n.ts";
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
import { FOCUS_RING, cx, useLocale } from "../ui";

export const isAlertJudgeable = (item: HomeActionItem): boolean => isTriageJudgeable(item);

export function fullActionText(item: HomeActionItem, locale: Locale = "en"): string | null {
  const s = item.subject;
  const join = (...parts: Array<string | null | undefined | false>) =>
    parts.filter(Boolean).join("\n");
  switch (s.kind) {
    case "supervisor_question":
      return s.text;
    case "escalation":
      return join(
        escalationTitle(s.why, locale),
        humanizeEscalationLine(s.line, locale),
        s.label ? localizeEscalationLabel(s.label, locale) : null,
      );
    case "mission_halted":
      return join(localizeHaltReason(s.reason, locale), s.gone.length > 0 && `gone: ${s.gone.join(", ")}`);
    case "source_held":
      return join(s.reason, s.waiting != null && `waiting: ${s.waiting}`);
    case "alert":
      return `${s.subject}\n${s.text}`;
    case "task_stall":
      return join(
        `task #${s.task} (${s.task_state})`,
        `${s.reason} [job ${s.job}: ${s.job_state}]`,
        s.node && `node: ${s.node}`,
      );
    case "prompt":
      return join(s.summary, s.excerpt);
    case "agent_waiting":
      return join(s.ask, s.text);
    case "task_recovery":
      return join(
        `task #${s.task_id} (${s.mission_name})`,
        `phase: ${s.phase_kind}`,
        s.reason,
        s.bill_count && s.total_usd ? `bills: ${s.bill_count} ($${s.total_usd})` : null,
      );
  }
}

export function TriagePreview({ item }: { item: HomeActionItem }) {
  const { locale } = useLocale();
  const chain = useMemo(() => chainFromAlertAction(item), [item]);
  if (chain) {
    return (
      <div className="mt-2">
        <CausalChain chain={chain} />
      </div>
    );
  }
  const text = fullActionText(item, locale);
  if (!text) return null;
  return (
    <pre className="mt-2 max-h-72 overflow-auto whitespace-pre-wrap break-words rounded-chip border border-surface-border/70 bg-inset/30 p-2 font-mono text-micro leading-relaxed text-foreground/85">
      {text}
    </pre>
  );
}

export function TriageArmBar(p: {
  item: HomeActionItem;
  verdict: TriageVerdict;
  onCancel: () => void;
}) {
  const { item, verdict, onCancel } = p;
  const { t } = useLocale();
  if (!isAlertJudgeable(item) || item.subject.kind !== "alert") return null;
  return (
    <div
      data-triage-arm={verdict}
      aria-live="polite"
      className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-1.5 rounded-md border border-warning/30 bg-wait-tint px-2 py-1.5"
    >
      <span className="inline-flex h-5 items-center rounded-md bg-warning/15 px-1.5 text-micro font-bold text-warning ring-1 ring-inset ring-warning/30">
        {verdict === "right"
          ? t("判定：属实 · 按 Enter 确认", "Judge: right · Enter to confirm")
          : t("判定：误报 · 按 Enter 确认（CLI: false）", "Judge: wrong · Enter to confirm (CLI: false)")}
      </span>
      <CopyCommand command={judgeCommand(item.subject.alert_key, verdict)} />
      <button
        type="button"
        onClick={onCancel}
        className={cx(
          "inline-flex h-6 items-center rounded-chip px-1.5 text-micro font-medium text-muted-foreground",
          "transition-colors hover:bg-surface-hover hover:text-foreground",
          FOCUS_RING,
        )}
      >
        {t("取消 (Esc)", "Cancel (Esc)")}
      </button>
      <span className="basis-full text-micro leading-relaxed text-muted-foreground">
        {t(
          "浏览器无法直接执行判定：复制上面的命令，在本机终端运行即可（键盘确认也会复制命令）。",
          "The browser cannot run the judgment itself: copy the command and run it in a terminal (keyboard confirm copies it too).",
        )}
      </span>
    </div>
  );
}

export interface TriageController {
  readonly state: TriageState;
  readonly activeIndex: number;
  readonly activeKey: string | null;
  readonly listRef: RefObject<HTMLUListElement | null>;
  toggle: (itemKey: string) => void;
  setActive: (index: number) => void;
  arm: (itemKey: string, verdict: TriageVerdict) => void;
  disarm: () => void;
}

export function useTriage(acts: readonly HomeActionItem[]): TriageController {
  const [state, dispatch] = useReducer(triageReducer, initialTriageState);
  const listRef = useRef<HTMLUListElement | null>(null);
  const actsRef = useRef(acts);
  actsRef.current = acts;
  const stateRef = useRef(state);
  stateRef.current = state;
  const heldKeys = useTypingHold(acts.map((i) => i.key));

  const keysSignature = acts.map((i) => i.key).join("\u0000");
  const judgeableSignature = acts.filter(isAlertJudgeable).map((i) => i.key).join("\u0000");
  useEffect(() => {
    dispatch({
      type: "reconcile",
      keys: keysSignature === "" ? [] : keysSignature.split("\u0000"),
      judgeableKeys: judgeableSignature === "" ? [] : judgeableSignature.split("\u0000"),
    });
  }, [keysSignature, judgeableSignature]);

  const enabled = acts.length > 0 || state.armed !== null;
  useEffect(() => {
    if (!enabled) return;
    const onKeyDown = createTriageKeyDownHandler({
      state: () => stateRef.current,
      queue: () => actsRef.current,
      isJudgeable: (item) => !heldKeys().has(item.key) && isAlertJudgeable(item),
      focus: () => focusOf(document.activeElement, document),
      dispatch,
      onNavigate: () =>
        requestAnimationFrame(() =>
          (listRef.current ?? document)
            .querySelector<HTMLElement>("[data-triage-active='true']")
            ?.scrollIntoView({ block: "nearest" }),
        ),
      onConfirm: (item, verdict) => {
        if (item.subject.kind !== "alert") return;
        void copyText(judgeCommand(item.subject.alert_key, verdict));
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
  return {
    state,
    activeIndex,
    activeKey: acts[activeIndex]?.key ?? null,
    listRef,
    toggle,
    setActive,
    arm,
    disarm,
  };
}

const KBD =
  "inline-flex h-4 min-w-4 items-center justify-center rounded border border-surface-border bg-inset px-1 font-mono text-[10px] font-semibold text-muted-foreground";

export function TriageKeyHint({ className }: { className?: string }) {
  const { t } = useLocale();
  return (
    <p
      className={cx(
        "flex flex-wrap items-center gap-x-2 gap-y-1 text-micro text-faint-foreground",
        className,
      )}
      data-triage-hint
    >
      <kbd className={KBD}>j</kbd>/<kbd className={KBD}>k</kbd>
      {t("或 ↑↓ 移动", "or ↑↓ move")}
      <kbd className={KBD}>Enter</kbd>/<kbd className={KBD}>Space</kbd>/<kbd className={KBD}>d</kbd>
      {t("展开预览", "toggle preview")}
      <kbd className={KBD}>r</kbd>
      {t("属实", "right")}
      <kbd className={KBD}>w</kbd>
      {t("误报", "wrong")}
    </p>
  );
}
