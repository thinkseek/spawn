import { useCallback, useEffect, useMemo, useReducer, useRef, useState, type ButtonHTMLAttributes } from "react";
import { AlarmClock, Bell, Check, ChevronDown, ChevronRight, Loader2, type LucideIcon } from "lucide-react";

import { postAttentionTriage } from "../../api";
import { appStore } from "../../appStore";
import { HOME_URL } from "../../homeApi";
import type { HomeActionItem, HomeAgentSummary } from "../../homeModel";
import {
  DRAG_IDLE, dragRange, dragReducer, isUndoShortcut, readUndo, returnedFromWorking,
  triageBatch, triageSections, undoLive, undoToken,
  type AttentionBucket, type TriageKind, type TriageSet, type TriageTo, type TriageUndoToken,
} from "../../attentionTriage";
import { BTN_SUBTLE, FOCUS_RING, cx, tr, useLocale } from "../ui";

function shownBucket(to: TriageTo): AttentionBucket {
  if (to.kind === "settled") return { kind: "settled", settled_at_ms: Date.now() };
  if (to.kind === "snoozed") return { kind: "snoozed", wake_at_ms: Date.now() + to.for_ms };
  return { kind: "active" };
}

export function useAttentionTriage(
  items: readonly HomeActionItem[],
  agents: readonly HomeAgentSummary[],
) {
  const [shown, setShown] = useState<ReadonlyMap<string, AttentionBucket>>(() => new Map());
  useEffect(() => setShown(new Map()), [items]);
  const bucketed = useMemo(
    () =>
      shown.size === 0
        ? items
        : items.map((item) => (shown.has(item.key) ? { ...item, attention: shown.get(item.key)! } : item)),
    [items, shown],
  );
  const working = useRef<ReadonlySet<string>>(new Set());
  const [returned, setReturned] = useState<ReadonlySet<string>>(() => new Set());
  useEffect(() => {
    const read = triageSections(items, agents, new Set());
    const asking = new Set(read.active.flatMap((i) => (i.session_id ? [i.session_id] : [])));
    const wasWorking = working.current;
    setReturned((before) => returnedFromWorking(before, wasWorking, asking));
    working.current = new Set(read.working.map((a) => a.session_id));
  }, [items, agents]);
  const sections = useMemo(
    () => triageSections(bucketed, agents, returned),
    [bucketed, agents, returned],
  );

  const [token, setToken] = useState<TriageUndoToken | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const seq = useRef(0);

  const send = useCallback(async (set: readonly TriageSet[]): Promise<TriageSet[] | null> => {
    setBusy(true);
    setError(null);
    try {
      const reply = await postAttentionTriage(set);
      const undo = reply.status === 200 ? readUndo(reply.body) : null;
      if (!undo) {
        const why = (reply.body as { error?: unknown } | null)?.error;
        setError(typeof why === "string" ? why : `HTTP ${reply.status ?? "unreachable"}`);
        return null;
      }
      setShown((m) => new Map([...m, ...set.map((e) => [e.target, shownBucket(e.to)] as const)]));
      void appStore.refresh(HOME_URL, { fresh: true }).catch(() => undefined);
      return undo;
    } finally {
      setBusy(false);
    }
  }, []);

  const apply = useCallback(
    async (kind: TriageKind, targets: readonly string[]) => {
      if (targets.length === 0) return;
      const undo = await send(triageBatch(kind, targets));
      if (undo) setToken(undoToken(`triage-${++seq.current}`, kind, targets, undo, Date.now()));
    },
    [send],
  );

  const undo = useCallback(async () => {
    if (!undoLive(token, Date.now())) return;
    setToken(null);
    await send(token.undo);
  }, [token, send]);

  useEffect(() => {
    if (!token) return;
    const timer = window.setTimeout(() => setToken(null), Math.max(0, token.expiresAtMs - Date.now()));
    const onKey = (e: KeyboardEvent) => {
      if (!isUndoShortcut(e)) return;
      if ((e.target as HTMLElement | null)?.closest("input, textarea, [contenteditable='true']")) return;
      e.preventDefault();
      void undo();
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener("keydown", onKey);
    };
  }, [token, undo]);

  const [drag, dispatch] = useReducer(dragReducer, DRAG_IDLE);
  const dragKeys = useRef<readonly string[]>([]);
  const range = useMemo(() => new Set(dragRange(drag, dragKeys.current)), [drag]);
  useEffect(() => {
    if (drag.phase !== "dragging") return;
    const release = () => {
      const targets = dragRange(drag, dragKeys.current);
      dispatch({ type: "release" });
      void apply(drag.kind, targets);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      dispatch({ type: "cancel" });
    };
    window.addEventListener("pointerup", release);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("pointerup", release);
      window.removeEventListener("keydown", onKey);
    };
  }, [drag, apply]);

  return {
    sections,
    busy,
    error,
    token,
    undo,
    apply,
    range,
    dragging: drag.phase === "dragging",
    setDragKeys: (keys: readonly string[]) => {
      dragKeys.current = keys;
    },
    press: (kind: TriageKind, index: number) => dispatch({ type: "press", kind, index }),
    enter: (index: number) => dispatch({ type: "enter", index }),
  };
}

export type AttentionTriage = ReturnType<typeof useAttentionTriage>;

const CHIP = cx(
  BTN_SUBTLE,
  "select-none text-foreground shadow-btn disabled:cursor-not-allowed disabled:opacity-50",
);

const CHIP_COPY: Record<TriageKind, { icon: LucideIcon; label: readonly [string, string] }> = {
  settle: { icon: Check, label: ["结案", "Settle"] },
  snooze: { icon: AlarmClock, label: ["延后 1 小时", "Snooze 1h"] },
  wake: { icon: Bell, label: ["唤醒", "Wake"] },
};
const DONE_COPY: Record<TriageKind, (n: number) => readonly [string, string]> = {
  settle: (n) => [`已结案 ${n} 项`, `Settled ${n}`],
  snooze: (n) => [`已延后 ${n} 项`, `Snoozed ${n}`],
  wake: (n) => [`已唤醒 ${n} 项`, `Woke ${n}`],
};
const FOLD_COPY = {
  working: (n: number) => [`工作中 ${n}（无需处理）`, `Working ${n} (nothing to do)`],
  snoozed: (n: number) => [`已延后 ${n}`, `Snoozed ${n}`],
  settled: (n: number) => [`已结案 ${n}`, `Settled ${n}`],
} as const satisfies Record<string, (n: number) => readonly [string, string]>;

function TriageChip(
  p: { triage: AttentionTriage; kind: TriageKind; itemKey: string } & ButtonHTMLAttributes<HTMLButtonElement>,
) {
  const { triage, kind, itemKey, ...events } = p;
  const { locale } = useLocale();
  const { icon: Icon, label } = CHIP_COPY[kind];
  return (
    <button
      type="button"
      {...{ [`data-triage-${kind}`]: itemKey }}
      disabled={triage.busy}
      className={cx(CHIP, FOCUS_RING)}
      {...events}
    >
      <Icon size={12} aria-hidden="true" />
      {tr(locale, ...label)}
    </button>
  );
}

export function TriageRowActions(p: { triage: AttentionTriage; index: number; itemKey: string }) {
  const { t } = useLocale();
  return (
    <>
      <TriageChip
        triage={p.triage}
        kind="settle"
        itemKey={p.itemKey}
        title={t(
          "按住并拖过多行可批量结案（Esc 取消）",
          "Press and drag over rows to settle several (Esc cancels)",
        )}
        onPointerDown={(e) => {
          if (e.button !== 0) return;
          e.preventDefault();
          p.triage.press("settle", p.index);
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            void p.triage.apply("settle", [p.itemKey]);
          }
        }}
      />
      <TriageChip
        triage={p.triage}
        kind="snooze"
        itemKey={p.itemKey}
        onClick={() => void p.triage.apply("snooze", [p.itemKey])}
      />
    </>
  );
}

function Fold(p: { name: keyof typeof FOLD_COPY; count: number; children: React.ReactNode }) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  if (p.count === 0) return null;
  return (
    <div data-triage-fold={p.name} className="mt-2 border-t border-surface-border pt-2">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
        className={cx(
          "inline-flex items-center gap-1 rounded-chip text-caption text-faint-foreground hover:text-foreground",
          FOCUS_RING,
        )}
      >
        {open ? <ChevronDown size={12} aria-hidden="true" /> : <ChevronRight size={12} aria-hidden="true" />}
        {tr(locale, ...FOLD_COPY[p.name](p.count))}
      </button>
      {open && <ul className="mt-1.5 space-y-1">{p.children}</ul>}
    </div>
  );
}

export function TriageFolds(p: { triage: AttentionTriage; title: (item: HomeActionItem) => string }) {
  const { working } = p.triage.sections;
  return (
    <>
      <Fold name="working" count={working.length}>
        {working.map((agent) => (
          <li
            key={agent.session_id}
            data-triage-working={agent.session_id}
            className="flex min-w-0 items-center gap-2 text-caption text-muted-foreground"
          >
            <Loader2 size={12} className="shrink-0 animate-spin" aria-hidden="true" />
            <span className="min-w-0 truncate">{agent.label ?? agent.session_id}</span>
          </li>
        ))}
      </Fold>
      {(["snoozed", "settled"] as const).map((name) => (
        <Fold key={name} name={name} count={p.triage.sections[name].length}>
          {p.triage.sections[name].map((item) => (
            <li key={item.key} data-triage-row={item.key} className="flex min-w-0 items-center gap-2">
              <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground">
                {p.title(item)}
              </span>
              <TriageChip
                triage={p.triage}
                kind="wake"
                itemKey={item.key}
                onClick={() => void p.triage.apply("wake", [item.key])}
              />
            </li>
          ))}
        </Fold>
      ))}
    </>
  );
}

export function UndoToast({ triage }: { triage: AttentionTriage }) {
  const { locale, t } = useLocale();
  const { token, error } = triage;
  if (!token && !error) return null;
  return (
    <div
      role="status"
      data-undo-toast={token ? token.actionId : "error"}
      className={cx(
        "fixed bottom-4 left-1/2 z-50 flex max-w-[calc(100vw-2rem)] -translate-x-1/2",
        "items-center gap-3 rounded-card bg-surface px-3 py-2 text-caption text-foreground shadow-overlay ring-1 ring-surface-border",
      )}
    >
      {token ? (
        <>
          <span className="min-w-0 truncate">{tr(locale, ...DONE_COPY[token.kind](token.targetIds.length))}</span>
          <button
            type="button"
            data-undo-action={token.actionId}
            onClick={() => void triage.undo()}
            className={cx("shrink-0 rounded-chip font-medium text-info hover:underline", FOCUS_RING)}
          >
            {t("撤回 (⌘/Ctrl+Z)", "Undo (⌘/Ctrl+Z)")}
          </button>
        </>
      ) : (
        <span className="text-destructive">{t(`未能提交：${error}`, `Not sent: ${error}`)}</span>
      )}
    </div>
  );
}
