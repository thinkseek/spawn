import { AlertTriangle, Clock, CloudOff, RotateCcw, ShieldAlert, Trash2 } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type RefObject } from "react";
import { ATTACH_MAX_ATTEMPTS, type AttachConnectionState } from "../../agentAttach.ts";
import {
  capabilitiesOfLatestSnapshot,
  evaluateActionCapabilities,
  isForbiddenErrorKind,
  isStaleSnapshotFetch,
  parseStyledLine,
  reduceSnapshot,
  snapshotFromState,
  snapshotPredatesAction,
  withStaleGuard,
  type ActionCapabilities,
  type LatestSnapshot,
  type SnapshotLoadState,
  type StyledSpan,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import { snapshotRefreshBypass } from "../../agent-runtime/actions.ts";
import { fetchGlobalAgentSnapshot } from "../../agentRuntimeApi.ts";
import { fetchGlobalAgents, peekGlobalAgents } from "../../globalAgents.ts";
import { getServeToken, live, type AuthSessionInfo } from "../../api.ts";
import {
  draftIdentityScope,
  draftStorageKey,
  expectedPrincipalTag,
  parseScopedDraft,
  type DraftScope,
} from "../../composerErgonomics.ts";
import { useAuthReset, useLatestRef, useMountedRef, useVisiblePoll } from "../../hooks/useCommon.ts";
import { useStableCallback } from "../../hooks/useStableCallback.ts";
import type { Locale } from "../../i18n.ts";
import type { TerminalInputWriter } from "../../terminalInput.ts";
import type { SessionRole } from "../../token.ts";
import { useStorePoll } from "../../storePoll.ts";
import { pageHidden } from "../../validated.ts";
import { CopyTextButton, FOCUS_RING, TONE_CHIP, cx, tr } from "../ui";
import { spanClassName } from "./agentConsoleHelpers";
import { AgentObserveViewport, loadXterm } from "./AgentObserveViewport";

export const INITIAL_CONNECTING_STATE: AttachConnectionState = {
  kind: "connecting",
  reason: "connecting",
  canRetry: false,
  attempt: 1,
  maxAttempts: ATTACH_MAX_ATTEMPTS,
};

export function useXtermPreload(enabled = true): void {
  useEffect(() => {
    if (!enabled) return;
    if (
      typeof window !== "undefined" &&
      typeof WebSocket !== "undefined" &&
      typeof ResizeObserver !== "undefined"
    ) {
      void loadXterm().catch(() => undefined);
    }
  }, [enabled]);
}

export function useLiveReconnect(onReconnect: () => void): void {
  const retry = useStableCallback(onReconnect);
  useEffect(() => {
    if (typeof window === "undefined") return;
    const onVisible = () => {
      if (!pageHidden(document)) retry();
    };
    window.addEventListener("online", retry);
    document.addEventListener("visibilitychange", onVisible);
    const unsubLive = live.subscribe((s) => {
      if (s.kind === "ready") retry();
    });
    return () => {
      window.removeEventListener("online", retry);
      document.removeEventListener("visibilitychange", onVisible);
      unsubLive();
    };
  }, [retry]);
}

export function SnapshotScreenPre({
  snapshot,
  styledLines,
  fontSize,
  locale,
}: {
  snapshot: TuiSnapshot;
  styledLines: StyledSpan[][] | null;
  fontSize: number;
  locale: Locale;
}) {
  const isPlain = styledLines === null;
  return (
    <pre
      className={cx(
        "font-[inherit]",
        isPlain ? "whitespace-pre-wrap break-words" : "whitespace-pre",
      )}
      style={{ fontSize: isPlain ? 12 : fontSize }}
    >
      {styledLines !== null ? (
        styledLines.length === 0 ? (
          <span className="text-faint-foreground">
            {tr(locale, "（空屏幕）", "(empty screen)")}
          </span>
        ) : (
          styledLines.map((spans, i) => (
            <div key={i} className="min-h-5">
              {spans.length === 0
                ? " "
                : spans.map((s, j) => (
                    <span key={j} className={spanClassName(s)}>
                      {s.text}
                    </span>
                  ))}
            </div>
          ))
        )
      ) : snapshot.plain_lines.length === 0 ? (
        " "
      ) : (
        snapshot.plain_lines.map((line, i) => (
          <div key={i} className="min-h-5">
            {line || " "}
          </div>
        ))
      )}
    </pre>
  );
}

export function useAuthIdentityScope(
  roleKind: "operator" | "viewer",
  authSession: AuthSessionInfo | null,
) {
  const [authVersion, setAuthVersion] = useState(0);
  useAuthReset(() => setAuthVersion((n) => n + 1));
  const activeToken = getServeToken();
  const identityScope = useMemo(
    () => draftIdentityScope(activeToken, roleKind, authSession),
    [activeToken, roleKind, authSession, authVersion],
  );
  const expectedPrincipal = useMemo(() => expectedPrincipalTag(authSession), [authSession]);
  const pageOrigin =
    typeof window !== "undefined" && window.location?.origin ? window.location.origin : "local";
  return { activeToken, identityScope, expectedPrincipal, pageOrigin };
}

export function useScopedDraftStorage(
  scope: DraftScope | null,
  enabled: boolean,
  lastLocalEditAtRef: { current: number },
  onIncoming: (draft: ReturnType<typeof parseScopedDraft>) => void,
  extra?: { key: string; onChange: (raw: string | null) => void },
): void {
  const onIncomingRef = useLatestRef(onIncoming);
  const extraOnChangeRef = useLatestRef(extra?.onChange);
  const draftKey = scope ? draftStorageKey(scope) : null;
  const extraKey = extra?.key ?? null;
  useEffect(() => {
    if (!scope || !enabled || !draftKey || typeof window === "undefined") return;
    const onStorage = (e: StorageEvent) => {
      if (e.key === draftKey) {
        const incoming = parseScopedDraft(e.newValue, scope);
        if (!incoming || incoming.updatedAtMs > lastLocalEditAtRef.current) {
          onIncomingRef.current(incoming);
        }
      } else if (extraKey && e.key === extraKey) {
        extraOnChangeRef.current?.(e.newValue);
      }
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [scope, enabled, draftKey, extraKey, lastLocalEditAtRef, onIncomingRef, extraOnChangeRef]);
}

export function StorageUnavailableWarning(p: {
  locale: Locale;
  message: string;
  copyText?: string;
  dataAttr?: string;
  copyDataAttr?: string;
  className?: string;
}) {
  return (
    <div
      role="alert"
      {...(p.dataAttr ? { [p.dataAttr]: "" } : {})}
      className={cx(
        "flex flex-wrap items-center gap-2 rounded-control px-2.5 py-1.5 text-caption",
        TONE_CHIP.warn,
        p.className,
      )}
    >
      <AlertTriangle size={13} className="shrink-0" aria-hidden="true" />
      <span className="min-w-0 flex-1">{p.message}</span>
      {p.copyText && p.copyText.trim().length > 0 && (
        <CopyTextButton
          locale={p.locale}
          text={p.copyText}
          label={tr(p.locale, "复制草稿", "Copy draft")}
          dataAttr={p.copyDataAttr}
        />
      )}
    </div>
  );
}

const OUTBOX_ACTION_BTN = cx(
  "inline-flex items-center gap-0.5 rounded-control bg-surface px-1.5 py-0.5 text-micro",
  "font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:opacity-50",
  FOCUS_RING,
);

export function OutboxItemRow(p: {
  locale: Locale;
  kind: "pending" | "blocked" | "held";
  statusLabel: string;
  text: string;
  detail?: string | null;
  detailTitle?: string;
  textTone?: string;
  rowClassName?: string;
  primaryAction?: { label: string; onClick: () => void; disabled?: boolean; title?: string; dataAttr?: string };
  onRecover?: () => void;
  recoverLabel?: string;
  onDiscard?: () => void;
  discardTitle?: string;
  entryKey?: string;
  dataState?: string;
  copyDataAttr?: string;
}) {
  const Icon = p.kind === "blocked" ? ShieldAlert : p.kind === "held" ? Clock : CloudOff;
  return (
    <li
      data-pending-entry={p.entryKey}
      data-pending-state={p.dataState}
      className={cx(
        "flex min-w-0 flex-wrap items-center gap-2 rounded-control px-2.5 py-1.5 shadow-hairline",
        p.rowClassName ?? TONE_CHIP[p.kind === "pending" ? "warn" : "fail"],
      )}
    >
      <Icon size={12} className="shrink-0" aria-hidden="true" />
      <span className="shrink-0 font-semibold">{p.statusLabel}</span>
      <span className={cx("min-w-0 flex-1 truncate", p.textTone ?? "text-foreground")} title={p.text}>
        {p.text.replace(/\s+/g, " ")}
      </span>
      {p.detail && (
        <span
          className="basis-full truncate text-micro text-muted-foreground sm:basis-auto"
          title={p.detailTitle ?? p.detail}
        >
          {p.detail}
        </span>
      )}
      <span className="ml-auto flex shrink-0 items-center gap-1">
        {p.primaryAction && (
          <button
            type="button"
            disabled={p.primaryAction.disabled}
            title={p.primaryAction.title}
            {...(p.primaryAction.dataAttr && p.entryKey ? { [p.primaryAction.dataAttr]: p.entryKey } : {})}
            onClick={p.primaryAction.onClick}
            className={OUTBOX_ACTION_BTN}
          >
            {p.primaryAction.label}
          </button>
        )}
        {p.onRecover && (
          <button
            type="button"
            data-pending-recover={p.entryKey}
            onClick={p.onRecover}
            className={OUTBOX_ACTION_BTN}
          >
            <RotateCcw size={11} aria-hidden="true" />
            {p.recoverLabel ?? tr(p.locale, "找回原文", "Recover")}
          </button>
        )}
        <CopyTextButton
          locale={p.locale}
          text={p.text}
          label={tr(p.locale, "复制", "Copy")}
          dataAttr={p.copyDataAttr}
        />
        {p.onDiscard && (
          <button
            type="button"
            data-pending-discard={p.entryKey}
            onClick={p.onDiscard}
            title={p.discardTitle}
            aria-label={tr(p.locale, "丢弃", "Discard")}
            className={cx(
              "inline-flex items-center gap-0.5 rounded-control px-1.5 py-0.5 text-micro",
              "font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <Trash2 size={11} aria-hidden="true" />
            {tr(p.locale, "丢弃", "Discard")}
          </button>
        )}
      </span>
    </li>
  );
}

export function AgentObserveViewportLayer(p: {
  attachKey: string;
  address: string;
  attachState: AttachConnectionState;
  interactive: boolean;
  readOnly?: boolean;
  controllerRef: { current: TerminalInputWriter | null };
  onStateChange: (state: AttachConnectionState) => void;
  onTerminalExited?: () => void;
  paneSize?: { cols: number; rows: number } | null;
  layerRef?: RefObject<HTMLDivElement | null>;
  dataInteractive?: boolean;
  allowIdle?: boolean;
}) {
  const k = p.attachState.kind;
  if (k !== "connecting" && k !== "live" && k !== "reconnecting" && (!p.allowIdle || k !== "idle")) {
    return null;
  }
  return (
    <div
      ref={p.layerRef}
      className="agent-observe-layer"
      data-observe-layer={k}
      data-attach-state={k}
      data-attach-reason={p.attachState.reason}
      data-interactive={p.dataInteractive !== undefined ? String(p.dataInteractive) : undefined}
    >
      <AgentObserveViewport
        key={p.attachKey}
        address={p.address}
        interactive={p.interactive}
        readOnly={p.readOnly}
        controllerRef={p.controllerRef}
        onStateChange={p.onStateChange}
        onTerminalExited={p.onTerminalExited}
        paneSize={p.paneSize}
      />
    </div>
  );
}

export interface UseTerminalSnapshotOptions {
  address: string | null;
  role: SessionRole;
  serverReadOnlyRefused: boolean;
  pollMs: number;
  refreshSeq: number;
  selectionEpochRef: { current: number };
  onRefreshed?: (address: string, guard: string) => void;
  onRefreshFailed?: (address: string) => void;
}

export function useTerminalSnapshot({
  address,
  role,
  serverReadOnlyRefused,
  pollMs,
  refreshSeq,
  selectionEpochRef,
  onRefreshed,
  onRefreshFailed,
}: UseTerminalSnapshotOptions) {
  const mountedRef = useMountedRef();
  const [snapshotState, setSnapshotState] = useState<SnapshotLoadState>(() =>
    address ? { kind: "loading", address, previous: null } : { kind: "idle" },
  );
  const [staleGuardAddress, setStaleGuardAddress] = useState<string | null>(null);
  const activeRef = useLatestRef(address);
  const latestRef = useRef<LatestSnapshot | null>(null);
  const fetchSeqRef = useRef(0);
  const answeredSeqRef = useRef(new Map<string, number>());
  const roleRef = useLatestRef({ role, serverReadOnlyRefused });
  const onRefreshedCb = useStableCallback(onRefreshed ?? (() => undefined));
  const onRefreshFailedCb = useStableCallback(onRefreshFailed ?? (() => undefined));

  const markAnswered = useCallback((target: string) => {
    answeredSeqRef.current.set(target, fetchSeqRef.current);
  }, []);

  const guardIsStale = useCallback((target: string): boolean => {
    const held = latestRef.current;
    return (
      held !== null &&
      held.address === target &&
      snapshotPredatesAction(held, answeredSeqRef.current.get(target) ?? 0)
    );
  }, []);

  const showStaleGuard = useCallback(
    (target: string) => {
      if (guardIsStale(target)) setStaleGuardAddress(target);
    },
    [guardIsStale],
  );

  const resetAll = useCallback(() => {
    latestRef.current = null;
    answeredSeqRef.current.clear();
    setStaleGuardAddress(null);
    setSnapshotState({ kind: "idle" });
  }, []);

  const selectAddress = useCallback((next: string | null) => {
    latestRef.current = null;
    setStaleGuardAddress((c) => (c === next ? c : null));
    setSnapshotState((c) =>
      next === null ? { kind: "idle" } : reduceSnapshot(c, { type: "selected", address: next }),
    );
  }, []);

  const refreshSnapshotOnce = useCallback(
    async (target: string, bypassEtag: boolean, signal: AbortSignal) => {
      const seq = ++fetchSeqRef.current;
      const epoch = selectionEpochRef.current;
      const res = await fetchGlobalAgentSnapshot(target, signal, bypassEtag);
      if (
        !mountedRef.current ||
        signal.aborted ||
        selectionEpochRef.current !== epoch ||
        activeRef.current !== target ||
        isStaleSnapshotFetch(latestRef.current, target, seq)
      ) {
        return res;
      }
      if (res.ok) {
        latestRef.current = { address: target, snapshot: res.data, seq };
        if (!guardIsStale(target)) setStaleGuardAddress((c) => (c === target ? null : c));
        setSnapshotState((c) =>
          reduceSnapshot(c, {
            type: "fetch_succeeded",
            address: target,
            snapshot: res.data,
            nowMs: Date.now(),
          }),
        );
        onRefreshedCb(target, res.data.guard);
      } else {
        setSnapshotState((c) =>
          reduceSnapshot(c, { type: "fetch_failed", address: target, error: res.error }),
        );
        onRefreshFailedCb(target);
        showStaleGuard(target);
      }
      return res;
    },
    [guardIsStale, mountedRef, onRefreshedCb, onRefreshFailedCb, selectionEpochRef, showStaleGuard],
  );

  const bypassNextRef = useRef(false);
  const bypassScopeRef = useRef<{ address: string | null; refreshSeq: number }>({
    address: null,
    refreshSeq: -1,
  });
  useEffect(() => {
    const next = { address, refreshSeq };
    bypassNextRef.current = snapshotRefreshBypass(bypassScopeRef.current, next);
    bypassScopeRef.current = next;
  }, [address, refreshSeq]);

  useVisiblePoll(
    Boolean(address),
    pollMs,
    async (signal) => {
      if (!address) return;
      const bypass = bypassNextRef.current;
      bypassNextRef.current = false;
      await refreshSnapshotOnce(address, bypass, signal);
    },
    [address, refreshSeq, refreshSnapshotOnce],
  );

  const scopedSnapshotState: SnapshotLoadState = useMemo(
    () =>
      address === null
        ? { kind: "idle" }
        : snapshotState.kind !== "idle" && snapshotState.address === address
          ? snapshotState
          : { kind: "loading", address, previous: null },
    [snapshotState, address],
  );
  const activeSnapshot = useMemo(
    () => snapshotFromState(snapshotState, address),
    [snapshotState, address],
  );
  const parsedStyledLines = useMemo(
    () =>
      activeSnapshot?.fidelity.fidelity === "styled_vt"
        ? activeSnapshot.fidelity.styled_lines.map(parseStyledLine)
        : null,
    [activeSnapshot],
  );
  const capabilities: ActionCapabilities = useMemo(() => {
    const evaluated = evaluateActionCapabilities(
      role,
      serverReadOnlyRefused,
      snapshotState,
      address,
    );
    return staleGuardAddress !== null && staleGuardAddress === address
      ? withStaleGuard(evaluated)
      : evaluated;
  }, [role, serverReadOnlyRefused, snapshotState, address, staleGuardAddress]);

  const capabilitiesNow = useCallback(
    (target: string): ActionCapabilities =>
      capabilitiesOfLatestSnapshot(
        roleRef.current.role,
        roleRef.current.serverReadOnlyRefused,
        latestRef.current,
        target,
        answeredSeqRef.current.get(target) ?? 0,
      ),
    [],
  );

  return {
    snapshotState,
    scopedSnapshotState,
    activeSnapshot,
    parsedStyledLines,
    capabilities,
    capabilitiesNow,
    markAnswered,
    showStaleGuard,
    setStaleGuardAddress,
    refreshSnapshotOnce,
    selectAddress,
    resetAll,
  };
}

export function useGlobalAgentsPoll(key: string, ignoreUnauthorized = false) {
  return useStorePoll(
    key,
    async (signal) => {
      const res = await fetchGlobalAgents(false, signal);
      if (res.ok) return res.data.agents;
      if (
        isForbiddenErrorKind(res.error.kind) ||
        (ignoreUnauthorized && res.error.kind === "unauthorized")
      )
        return [];
      throw new Error(res.error.message);
    },
    10_000,
    { initial: () => peekGlobalAgents()?.agents ?? null, live: ["fleet"] },
  );
}
