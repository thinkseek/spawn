// Home's attention triage (#620): settle, snooze and wake Action Required
// items, a batch at a time (press Settle and drag over the rows; Esc
// cancels), each with a 5-second Undo toast (Cmd/Ctrl+Z). The buckets are
// the server's (`/api/home` items' `attention`); this layer only sends the
// owner's triage (`POST /api/attention/triage`), shows it at once, and
// refreshes Home so the server's answer replaces what it showed.

import { useCallback, useEffect, useMemo, useReducer, useRef, useState, type ButtonHTMLAttributes } from "react";
import { AlarmClock, Bell, Check, ChevronDown, ChevronRight, Loader2, type LucideIcon } from "lucide-react";

import { postAttentionTriage } from "../../api";
import { appStore } from "../../appStore";
import { HOME_URL } from "../../homeApi";
import type { HomeActionItem, HomeAgentSummary } from "../../homeModel";
import {
  DRAG_IDLE,
  dragRange,
  dragReducer,
  isUndoShortcut,
  readUndo,
  returnedFromWorking,
  triageBatch,
  triageSections,
  undoLive,
  undoToken,
  type AttentionBucket,
  type TriageKind,
  type TriageSet,
  type TriageTo,
  type TriageUndoToken,
} from "../../attentionTriage";
import { FOCUS_RING, cx, tr, useLocale } from "../ui";

/** What a sent triage shows until the next read of Home says the server's. */
function shownBucket(to: TriageTo): AttentionBucket {
  if (to.kind === "settled") return { kind: "settled", settled_at_ms: Date.now() };
  if (to.kind === "snoozed") return { kind: "snoozed", wake_at_ms: Date.now() + to.for_ms };
  return { kind: "active" };
}

/** The triage state of one Action Required card. */
export function useAttentionTriage(items: readonly HomeActionItem[], agents: readonly HomeAgentSummary[]) {
  // What the owner just did, shown until the next read of Home says it.
  const [shown, setShown] = useState<ReadonlyMap<string, AttentionBucket>>(() => new Map());
  useEffect(() => setShown(new Map()), [items]);
  const bucketed = useMemo(
    () => (shown.size === 0 ? items : items.map((item) => (shown.has(item.key) ? { ...item, attention: shown.get(item.key)! } : item))),
    [items, shown],
  );
  // Sessions back from Working, kept at the top of Active while they ask.
  const working = useRef<ReadonlySet<string>>(new Set());
  const [returned, setReturned] = useState<ReadonlySet<string>>(() => new Set());
  useEffect(() => {
    // This read's sections as the server sent them: who asks, who works.
    const read = triageSections(items, agents, new Set());
    const asking = new Set(read.active.flatMap((item) => (item.session_id ? [item.session_id] : [])));
    // Read now: the updater runs later, after `working` holds this read's set.
    const wasWorking = working.current;
    setReturned((before) => returnedFromWorking(before, wasWorking, asking));
    working.current = new Set(read.working.map((agent) => agent.session_id));
  }, [items, agents]);
  const sections = useMemo(() => triageSections(bucketed, agents, returned), [bucketed, agents, returned]);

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
      setShown((map) => new Map([...map, ...set.map((entry) => [entry.target, shownBucket(entry.to)] as const)]));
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
    const live = token;
    if (!undoLive(live, Date.now())) return;
    setToken(null);
    await send(live.undo);
  }, [token, send]);

  // The toast lasts UNDO_MS; Cmd/Ctrl+Z undoes while it shows.
  useEffect(() => {
    if (!token) return;
    const timer = window.setTimeout(() => setToken(null), Math.max(0, token.expiresAtMs - Date.now()));
    const onKey = (event: KeyboardEvent) => {
      if (!isUndoShortcut(event)) return;
      const target = event.target as HTMLElement | null;
      if (target?.closest("input, textarea, [contenteditable='true']")) return;
      event.preventDefault();
      void undo();
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener("keydown", onKey);
    };
  }, [token, undo]);

  // Drag-to-settle over `dragKeys`, the rows in their shown order.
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
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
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

const CHIP =
  "inline-flex h-7 select-none items-center gap-1 rounded-control bg-surface px-2.5 text-caption font-medium text-foreground shadow-btn transition-colors hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-50";

/** Each triage's chip: its icon and `[zh, en]` label. */
const CHIP_COPY: Record<TriageKind, { icon: LucideIcon; label: readonly [string, string] }> = {
  settle: { icon: Check, label: ["结案", "Settle"] },
  snooze: { icon: AlarmClock, label: ["延后 1 小时", "Snooze 1h"] },
  wake: { icon: Bell, label: ["唤醒", "Wake"] },
};

/** Each triage's toast once done, `[zh, en]` for `n` items. */
const DONE_COPY: Record<TriageKind, (n: number) => readonly [string, string]> = {
  settle: (n) => [`已结案 ${n} 项`, `Settled ${n}`],
  snooze: (n) => [`已延后 ${n} 项`, `Snoozed ${n}`],
  wake: (n) => [`已唤醒 ${n} 项`, `Woke ${n}`],
};

/** Each folded section's toggle, `[zh, en]` for `n` rows. */
const FOLD_COPY = {
  working: (n: number) => [`工作中 ${n}（无需处理）`, `Working ${n} (nothing to do)`],
  snoozed: (n: number) => [`已延后 ${n}`, `Snoozed ${n}`],
  settled: (n: number) => [`已结案 ${n}`, `Settled ${n}`],
} as const satisfies Record<string, (n: number) => readonly [string, string]>;

/** One item's triage chip, `data-triage-<kind>` naming the item. */
function TriageChip({
  triage,
  kind,
  itemKey,
  ...events
}: { triage: AttentionTriage; kind: TriageKind; itemKey: string } & ButtonHTMLAttributes<HTMLButtonElement>) {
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

/** An active row's Settle (press and drag for a range) and Snooze. */
export function TriageRowActions({ triage, index, itemKey }: { triage: AttentionTriage; index: number; itemKey: string }) {
  const { locale } = useLocale();
  return (
    <>
      <TriageChip
        triage={triage}
        kind="settle"
        itemKey={itemKey}
        title={tr(locale, "按住并拖过多行可批量结案（Esc 取消）", "Press and drag over rows to settle several (Esc cancels)")}
        onPointerDown={(event) => {
          if (event.button !== 0) return;
          event.preventDefault();
          triage.press("settle", index);
        }}
        onKeyDown={(event) => {
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            void triage.apply("settle", [itemKey]);
          }
        }}
      />
      <TriageChip triage={triage} kind="snooze" itemKey={itemKey} onClick={() => void triage.apply("snooze", [itemKey])} />
    </>
  );
}

function Fold({ name, count, children }: { name: keyof typeof FOLD_COPY; count: number; children: React.ReactNode }) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  if (count === 0) return null;
  return (
    <div data-triage-fold={name} className="mt-2 border-t border-surface-border pt-2">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
        className={cx("inline-flex items-center gap-1 rounded-chip text-caption text-faint-foreground hover:text-foreground", FOCUS_RING)}
      >
        {open ? <ChevronDown size={12} aria-hidden="true" /> : <ChevronRight size={12} aria-hidden="true" />}
        {tr(locale, ...FOLD_COPY[name](count))}
      </button>
      {open && <ul className="mt-1.5 space-y-1">{children}</ul>}
    </div>
  );
}

/** The folded Working, Snoozed and Settled sections under the queue. */
export function TriageFolds({
  triage,
  title,
}: {
  triage: AttentionTriage;
  title: (item: HomeActionItem) => string;
}) {
  const { working } = triage.sections;
  return (
    <>
      <Fold name="working" count={working.length}>
        {working.map((agent) => (
          <li key={agent.session_id} data-triage-working={agent.session_id} className="flex min-w-0 items-center gap-2 text-caption text-muted-foreground">
            <Loader2 size={12} className="shrink-0 animate-spin" aria-hidden="true" />
            <span className="min-w-0 truncate">{agent.label ?? agent.session_id}</span>
          </li>
        ))}
      </Fold>
      {(["snoozed", "settled"] as const).map((name) => (
        <Fold key={name} name={name} count={triage.sections[name].length}>
          {triage.sections[name].map((item) => (
            <li key={item.key} data-triage-row={item.key} className="flex min-w-0 items-center gap-2">
              <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground">{title(item)}</span>
              <TriageChip triage={triage} kind="wake" itemKey={item.key} onClick={() => void triage.apply("wake", [item.key])} />
            </li>
          ))}
        </Fold>
      ))}
    </>
  );
}

/** The 5-second Undo toast of the last triage. */
export function UndoToast({ triage }: { triage: AttentionTriage }) {
  const { locale } = useLocale();
  const { token, error } = triage;
  if (!token && !error) return null;
  return (
    <div
      role="status"
      data-undo-toast={token ? token.actionId : "error"}
      className="fixed bottom-4 left-1/2 z-50 flex max-w-[calc(100vw-2rem)] -translate-x-1/2 items-center gap-3 rounded-card bg-surface px-3 py-2 text-caption text-foreground shadow-pop ring-1 ring-surface-border"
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
            {tr(locale, "撤回 (⌘/Ctrl+Z)", "Undo (⌘/Ctrl+Z)")}
          </button>
        </>
      ) : (
        <span className="text-destructive">{tr(locale, `未能提交：${error}`, `Not sent: ${error}`)}</span>
      )}
    </div>
  );
}
