import {
  ArrowLeft,
  CornerDownLeft,
  ExternalLink,
  RefreshCw,
  Send,
  SquareTerminal,
  Zap,
} from "lucide-react";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import {
  ATTACH_MAX_ATTEMPTS,
  diagnoseAttachFailure,
  terminalMachine,
  type AgentAttachController,
  type AttachConnectionState,
} from "../../agentAttach.ts";
import {
  buildSendKeysAction,
  buildSendTextAction,
  capabilitiesOfLatestSnapshot,
  defaultSendPolicyMode,
  evaluateActionCapabilities,
  isStaleSnapshotFetch,
  parseStyledLine,
  pinnedGuardRefusal,
  reduceSnapshot,
  snapshotFromState,
  snapshotPredatesAction,
  validateTerminalAddress,
  visibleAgentsForRole,
  withStaleGuard,
  type ActionCapabilities,
  type AgentHttpError,
  type DiscoveredTerminal,
  type LatestSnapshot,
  type SnapshotLoadState,
  type TuiAction,
} from "../../agentRuntime.ts";
import {
  fetchGlobalAgentSnapshot,
  fetchGlobalAgents,
  peekGlobalAgents,
  postGlobalAgentAction,
} from "../../agentRuntimeApi";
import {
  getAuthEpoch,
  subscribeAuthEpoch,
  subscribeAuthSync,
} from "../../api";
import { hashFor } from "../../navigation.ts";
import type { SessionRole } from "../../token.ts";
import type { Locale } from "../../i18n.ts";
import { pageHidden } from "../../validated";
import { EmptyState, FOCUS_RING, LinkHealthBadge, cx, tr, useLocale } from "../ui";
import { Badge } from "../ui/badge";
import { Loading, Skeleton } from "../ui/skeleton";
import {
  DISCOVERY_POLL_MS,
  MONO_CHAR_ADVANCE_RATIO,
  SNAPSHOT_POLL_LIVE_MS,
  SNAPSHOT_POLL_MS,
  QUICK_INPUT_KEYS,
  attachModeBadgeLabel,
  fitScreenFontSize,
  isObserveOnlyTerminal,
  shouldUseInteractiveAttach,
  spanClassName,
  terminalStatusPill,
  type ObserveWidthMode,
} from "./agentConsoleHelpers";
import { AgentObserveViewport } from "./AgentObserveViewport";

export interface StandaloneTerminalViewProps {
  address: string | null;
  role: SessionRole;
  onSelectAddress: (address: string | null) => void;
  onBackToConsole: (address: string | null) => void;
}

const INITIAL_CONNECTING_STATE: AttachConnectionState = {
  kind: "connecting",
  reason: "connecting",
  canRetry: false,
  attempt: 1,
  maxAttempts: ATTACH_MAX_ATTEMPTS,
};

function classifyAgentErrorText(error: AgentHttpError, locale: "zh" | "en"): string {
  switch (error.kind) {
    case "unauthorized":
      return tr(locale, "会话认证已失效（HTTP 401）", "Session unauthorized (HTTP 401)");
    case "forbidden_readonly":
      return tr(locale, "当前凭据为只读权限，禁止发送操作（HTTP 403）", "Read-only credentials cannot send actions (HTTP 403)");
    case "forbidden_external":
      return tr(locale, "无权查看外部终端（HTTP 403）", "External terminals are hidden for this session (HTTP 403)");
    case "forbidden_origin":
      return tr(locale, "来源校验被拒绝（HTTP 403）", "Origin rejected by server (HTTP 403)");
    case "not_found":
      return tr(locale, "终端不存在或已退出（HTTP 404）", "Terminal not found or exited (HTTP 404)");
    case "guard_mismatch":
      return tr(locale, "屏幕版本已变化，已拦截误操作（HTTP 409）", "Screen guard changed; action blocked cleanly (HTTP 409)");
    case "unobservable_selection":
      return tr(locale, "纯文本快照不支持带选区校验的操作（HTTP 409）", "Plain-text screen cannot verify selection (HTTP 409)");
    case "idempotency_conflict":
    case "state_conflict":
      return tr(locale, "终端状态冲突，请刷新后重试（HTTP 409）", "Terminal state conflict; refresh and retry (HTTP 409)");
    case "bad_request":
      return tr(locale, "请求参数无效（HTTP 400）", "Invalid request parameters (HTTP 400)");
    case "unavailable":
      return tr(locale, "终端服务暂不可用（HTTP 503）", "Terminal service unavailable (HTTP 503)");
    case "network":
      return tr(locale, "网络连接失败，请稍后重试", "Network request failed; retry shortly");
  }
}

/**
 * Full-viewport standalone terminal screen (`#/terminal/<address>`):
 * switches between live `@xterm/xterm` observe WebSocket and non-cancelling
 * snapshot underlay, surfaces sanitized bridge diagnostics, scopes drafts
 * and guarded action state strictly to the active terminal epoch, and lets
 * operators switch across discovered terminals.
 */
export function StandaloneTerminalView({
  address,
  role,
  onSelectAddress,
  onBackToConsole,
}: StandaloneTerminalViewProps) {
  const { locale } = useLocale();
  const [serverReadOnlyRefused, setServerReadOnlyRefused] = useState(false);
  const isReadOnly = role.kind === "viewer" || serverReadOnlyRefused;

  const [terminals, setTerminals] = useState<DiscoveredTerminal[]>(() => {
    const cached = peekGlobalAgents();
    return cached ? visibleAgentsForRole(cached.agents, role) : [];
  });
  const [discoveryLoaded, setDiscoveryLoaded] = useState<boolean>(
    () => peekGlobalAgents() !== null,
  );
  const [discoveryError, setDiscoveryError] = useState<string | null>(null);
  const [refreshSeq, setRefreshSeq] = useState(0);

  const [observeLive, setObserveLive] = useState<boolean>(
    () => typeof WebSocket !== "undefined",
  );
  const [widthMode, setWidthMode] = useState<ObserveWidthMode>("fit");
  const [attachmentId, setAttachmentId] = useState(0);
  const [attachState, setAttachState] = useState<AttachConnectionState>(INITIAL_CONNECTING_STATE);

  const activeAddress = useMemo(
    () => (address && validateTerminalAddress(address) ? address : null),
    [address],
  );

  const [snapshotState, setSnapshotState] = useState<SnapshotLoadState>(() =>
    activeAddress
      ? { kind: "loading", address: activeAddress, previous: null }
      : { kind: "idle" },
  );
  const [draftsByAddress, setDraftsByAddress] = useState<Record<string, string>>({});
  const [actionBusy, setActionBusy] = useState(false);
  const [actionFeedback, setActionFeedback] = useState<{
    address: string;
    ok: boolean;
    text: string;
  } | null>(null);
  const [staleGuardAddress, setStaleGuardAddress] = useState<string | null>(null);

  const mountedRef = useRef(false);
  useLayoutEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const activeRef = useRef<string | null>(activeAddress);
  activeRef.current = activeAddress;
  const roleRef = useRef<SessionRole>(role);
  roleRef.current = role;
  const observeLiveRef = useRef<boolean>(observeLive);
  observeLiveRef.current = observeLive;
  const liveAttachKindRef = useRef<AttachConnectionState["kind"]>(attachState.kind);
  const selectionEpochRef = useRef(0);
  const latestSnapshotRef = useRef<LatestSnapshot | null>(null);
  const snapshotFetchSeqRef = useRef(0);
  const answeredSeqRef = useRef(new Map<string, number>());

  useEffect(() => {
    const resetOnAuthChange = () => {
      selectionEpochRef.current += 1;
      latestSnapshotRef.current = null;
      answeredSeqRef.current.clear();
      liveAttachKindRef.current = "connecting";
      setServerReadOnlyRefused(false);
      setDraftsByAddress({});
      setActionFeedback(null);
      setStaleGuardAddress(null);
      setActionBusy(false);
      setAttachState(INITIAL_CONNECTING_STATE);
      setAttachmentId((id) => id + 1);
      setSnapshotState({ kind: "idle" });
      setTerminals([]);
      setDiscoveryLoaded(false);
      setDiscoveryError(null);
    };
    const unsubEpoch = subscribeAuthEpoch(resetOnAuthChange);
    const unsubSync = subscribeAuthSync(resetOnAuthChange);
    return () => {
      unsubEpoch();
      unsubSync();
    };
  }, []);

  const prevAddressRef = useRef<string | null>(activeAddress);
  if (prevAddressRef.current !== activeAddress) {
    prevAddressRef.current = activeAddress;
    selectionEpochRef.current += 1;
    liveAttachKindRef.current = "connecting";
    setAttachState(INITIAL_CONNECTING_STATE);
    setAttachmentId((id) => id + 1);
    setSnapshotState((curr) =>
      activeAddress
        ? reduceSnapshot(curr, { type: "selected", address: activeAddress })
        : reduceSnapshot(curr, { type: "cleared" }),
    );
    setActionFeedback(null);
    setStaleGuardAddress(null);
    setActionBusy(false);
  }

  const viewportContainerRef = useRef<HTMLDivElement | null>(null);
  const [containerWidthPx, setContainerWidthPx] = useState<number | null>(null);
  // Live attach controller for the mounted viewport; the mobile quick-key bar
  // calls sendInput directly so Ctrl+C/Esc/Tab/Enter go over the interactive
  // WS instead of the guarded HTTP action path.
  const attachControllerRef = useRef<AgentAttachController | null>(null);

  // Non-cancelling discovery poll (`GET /api/agents`): never aborts an
  // active in-flight fetch on tick overlap so slow links still settle.
  useEffect(() => {
    let cancelled = false;
    let inFlight = false;
    let controller: AbortController | null = null;
    const tick = async () => {
      if (pageHidden(document) || inFlight) return;
      inFlight = true;
      controller = new AbortController();
      try {
        const res = await fetchGlobalAgents(false, controller.signal);
        if (cancelled || controller.signal.aborted) return;
        setDiscoveryLoaded(true);
        if (res.ok) {
          setTerminals(visibleAgentsForRole(res.data.agents, role));
          setDiscoveryError(null);
        } else {
          setDiscoveryError(classifyAgentErrorText(res.error, locale));
        }
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") return;
        if (!cancelled) {
          setDiscoveryLoaded(true);
          setDiscoveryError(tr(locale, "无法拉取终端列表，请稍后重试", "Failed to load terminals; retry shortly"));
        }
      } finally {
        inFlight = false;
      }
    };
    const onVisibility = () => {
      if (!pageHidden(document)) void tick();
    };
    void tick();
    const timer = window.setInterval(() => void tick(), DISCOVERY_POLL_MS);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [role, refreshSeq, locale]);

  const effectiveLive = observeLive && attachState.kind === "live";

  const applySnapshotResult = useCallback(
    (
      targetAddress: string,
      epoch: number,
      seq: number,
      signal: AbortSignal,
      res: Awaited<ReturnType<typeof fetchGlobalAgentSnapshot>>,
    ) => {
      if (
        !mountedRef.current ||
        signal.aborted ||
        selectionEpochRef.current !== epoch ||
        activeRef.current !== targetAddress ||
        isStaleSnapshotFetch(latestSnapshotRef.current, targetAddress, seq)
      ) {
        return;
      }
      if (res.ok) {
        latestSnapshotRef.current = { address: targetAddress, snapshot: res.data, seq };
        const held = latestSnapshotRef.current;
        const stale =
          held !== null &&
          held.address === targetAddress &&
          snapshotPredatesAction(held, answeredSeqRef.current.get(targetAddress) ?? 0);
        if (!stale) {
          setStaleGuardAddress((curr) => (curr === targetAddress ? null : curr));
        }
        setSnapshotState((curr) =>
          reduceSnapshot(curr, {
            type: "fetch_succeeded",
            address: targetAddress,
            snapshot: res.data,
            nowMs: Date.now(),
          }),
        );
      } else {
        setSnapshotState((curr) =>
          reduceSnapshot(curr, {
            type: "fetch_failed",
            address: targetAddress,
            error: res.error,
          }),
        );
        const held = latestSnapshotRef.current;
        if (
          held !== null &&
          held.address === targetAddress &&
          snapshotPredatesAction(held, answeredSeqRef.current.get(targetAddress) ?? 0)
        ) {
          setStaleGuardAddress(targetAddress);
        }
      }
    },
    [],
  );

  // Non-cancelling snapshot underlay poll (5s while WS live, 2s in snapshot/fallback).
  useEffect(() => {
    if (!activeAddress) return;
    let cancelled = false;
    let inFlight = false;
    let controller: AbortController | null = null;
    const pollMs = effectiveLive ? SNAPSHOT_POLL_LIVE_MS : SNAPSHOT_POLL_MS;
    const targetAddress = activeAddress;
    const epoch = selectionEpochRef.current;

    const tick = async (bypassEtag: boolean) => {
      if (pageHidden(document) || inFlight) return;
      inFlight = true;
      controller = new AbortController();
      const seq = ++snapshotFetchSeqRef.current;
      try {
        const res = await fetchGlobalAgentSnapshot(targetAddress, controller.signal, bypassEtag);
        if (cancelled) return;
        applySnapshotResult(targetAddress, epoch, seq, controller.signal, res);
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") return;
        if (!cancelled && mountedRef.current && selectionEpochRef.current === epoch) {
          setSnapshotState((curr) =>
            reduceSnapshot(curr, {
              type: "fetch_failed",
              address: targetAddress,
              error: { kind: "network", message: "network" },
            }),
          );
        }
      } finally {
        inFlight = false;
      }
    };
    const onVisibility = () => {
      if (!pageHidden(document)) void tick(false);
    };
    void tick(refreshSeq > 0);
    const timer = window.setInterval(() => void tick(false), pollMs);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [activeAddress, effectiveLive, refreshSeq, applySnapshotResult]);

  useEffect(() => {
    const node = viewportContainerRef.current;
    if (!node) return;
    const measure = () => setContainerWidthPx(Math.max(0, node.clientWidth - 28));
    measure();
    if (typeof ResizeObserver === "function") {
      const obs = new ResizeObserver(measure);
      obs.observe(node);
      return () => obs.disconnect();
    }
    window.addEventListener("resize", measure);
    return () => window.removeEventListener("resize", measure);
  }, []);

  const snapshot = useMemo(
    () => snapshotFromState(snapshotState, activeAddress),
    [snapshotState, activeAddress],
  );
  const capabilities = useMemo<ActionCapabilities>(() => {
    const evaluated = evaluateActionCapabilities(
      role,
      serverReadOnlyRefused,
      snapshotState,
      activeAddress,
    );
    return staleGuardAddress !== null && staleGuardAddress === activeAddress
      ? withStaleGuard(evaluated)
      : evaluated;
  }, [role, serverReadOnlyRefused, snapshotState, activeAddress, staleGuardAddress]);

  const capabilitiesNow = useCallback(
    (targetAddress: string): ActionCapabilities =>
      capabilitiesOfLatestSnapshot(
        role,
        serverReadOnlyRefused,
        latestSnapshotRef.current,
        targetAddress,
        answeredSeqRef.current.get(targetAddress) ?? 0,
      ),
    [role, serverReadOnlyRefused],
  );

  const selectedSummary = useMemo(
    () => terminals.find((entry) => entry.address === activeAddress) ?? null,
    [terminals, activeAddress],
  );
  const machine = activeAddress ? terminalMachine(activeAddress) : null;
  const statusPill = selectedSummary ? terminalStatusPill(selectedSummary, locale) : null;
  // Native ttyd-style interaction is the default for every controllable
  // terminal when the operator has write permission. Viewers (role or a
  // server-side read-only refusal) and explicit observe_only carriers stay
  // on the read-only xterm + guarded snapshot composer.
  const observeOnlyCarrier = isObserveOnlyTerminal(selectedSummary);
  const interactiveCapable = shouldUseInteractiveAttach(!isReadOnly, observeOnlyCarrier);
  const interactiveLive = interactiveCapable && observeLive && attachState.kind === "live";
  // Viewer credentials and explicit observe_only carriers get the clear
  // read-only footer while the live layer is up. The guarded snapshot composer
  // remains one click away via the header's Snapshot toggle.
  const readOnlyLiveFooter = (isReadOnly || observeOnlyCarrier) && observeLive;

  const styledLines = useMemo(() => {
    if (!snapshot || snapshot.fidelity.fidelity !== "styled_vt") return null;
    return snapshot.fidelity.styled_lines.map((line) => parseStyledLine(line));
  }, [snapshot]);

  const fitFontSize =
    widthMode === "fit" && containerWidthPx !== null && snapshot
      ? fitScreenFontSize(containerWidthPx, snapshot.cols, MONO_CHAR_ADVANCE_RATIO)
      : 12;

  const handleAttachStateChange = useCallback((next: AttachConnectionState) => {
    liveAttachKindRef.current = next.kind;
    setAttachState(next);
  }, []);

  const switchToSnapshotMode = useCallback(() => {
    observeLiveRef.current = false;
    liveAttachKindRef.current = "connecting";
    setObserveLive(false);
    setAttachState(INITIAL_CONNECTING_STATE);
  }, []);

  const handleRetryAttach = useCallback(() => {
    observeLiveRef.current = true;
    liveAttachKindRef.current = "connecting";
    setObserveLive(true);
    setAttachState(INITIAL_CONNECTING_STATE);
    setAttachmentId((id) => id + 1);
  }, []);

  const commandText = activeAddress ? (draftsByAddress[activeAddress] ?? "") : "";
  const setCommandTextForActive = (next: string) => {
    if (!activeAddress) return;
    setDraftsByAddress((curr) => ({ ...curr, [activeAddress]: next }));
  };

  const visibleFeedback =
    actionFeedback && actionFeedback.address === activeAddress ? actionFeedback : null;

  const sendAction = async (
    request:
      | { action: "send_text"; text: string }
      | { action: "send_keys"; keys: string[] }
      | { action: "interrupt" },
  ) => {
    if (!activeAddress || isReadOnly || actionBusy) return;
    const targetAddress = activeAddress;
    const epoch = selectionEpochRef.current;
    const requestAuthEpoch = getAuthEpoch();
    const freshCaps = capabilitiesNow(targetAddress);
    const displayedSnapshot =
      snapshot && snapshot.address === targetAddress ? snapshot : null;
    const displayedGuard = displayedSnapshot?.guard ?? null;
    const screenChangedMessage = tr(
      locale,
      "当前画面版本已变化或与后台快照不一致，操作未发送；请切到快照确认后重试。",
      "Displayed screen changed or no longer matches the polled guard; action was not sent.",
    );
    let builtAction: TuiAction | null = null;
    let submittedText: string | null = null;

    const liveCovering =
      effectiveLive || (observeLiveRef.current && liveAttachKindRef.current === "live");
    if (
      (request.action === "send_text" || request.action === "send_keys") &&
      liveCovering
    ) {
      setActionFeedback({
        address: targetAddress,
        ok: false,
        text: tr(
          locale,
          "实时终端流会遮挡快照底层；为防止盲操，请先切到「快照模式」再发送。",
          "Live stream hides the guarded snapshot; switch to Snapshot mode before sending.",
        ),
      });
      return;
    }

    if (request.action === "send_text") {
      submittedText = request.text;
      if (displayedSnapshot === null) {
        setActionFeedback({
          address: targetAddress,
          ok: false,
          text: tr(
            locale,
            "当前终端画面尚未就绪，暂不能发送文本。",
            "Displayed terminal snapshot is not ready yet.",
          ),
        });
        return;
      }
      const mode = defaultSendPolicyMode(displayedSnapshot);
      if (mode === "only_if_guard") {
        const pinRefusal = pinnedGuardRefusal(
          freshCaps,
          displayedGuard,
          screenChangedMessage,
        );
        if (pinRefusal !== null) {
          setActionFeedback({ address: targetAddress, ok: false, text: pinRefusal.message });
          if (pinRefusal.staleGuard) setStaleGuardAddress(targetAddress);
          return;
        }
      }
      const built = buildSendTextAction({
        text: request.text,
        mode,
        capabilities: freshCaps,
      });
      if (!built.ok) {
        setActionFeedback({ address: targetAddress, ok: false, text: built.message });
        if (built.staleGuard) setStaleGuardAddress(targetAddress);
        return;
      }
      builtAction = built.action;
    } else if (request.action === "send_keys") {
      const pinRefusal = pinnedGuardRefusal(
        freshCaps,
        displayedGuard,
        screenChangedMessage,
      );
      if (pinRefusal !== null) {
        setActionFeedback({ address: targetAddress, ok: false, text: pinRefusal.message });
        if (pinRefusal.staleGuard) setStaleGuardAddress(targetAddress);
        return;
      }
      const built = buildSendKeysAction({
        keys: request.keys,
        useGuard: true,
        capabilities: freshCaps,
      });
      if (!built.ok) {
        setActionFeedback({ address: targetAddress, ok: false, text: built.message });
        if (built.staleGuard) setStaleGuardAddress(targetAddress);
        return;
      }
      builtAction = built.action;
    } else {
      if (!freshCaps.canMutate || freshCaps.terminalExited) {
        setActionFeedback({
          address: targetAddress,
          ok: false,
          text:
            freshCaps.readOnlyReason ??
            tr(locale, "终端当前不可中断", "Terminal cannot be interrupted right now"),
        });
        return;
      }
      builtAction = { action: "interrupt" };
    }

    setActionBusy(true);
    setActionFeedback(null);
    try {
      const res = await postGlobalAgentAction(targetAddress, builtAction);
      if (
        !mountedRef.current ||
        getAuthEpoch() !== requestAuthEpoch ||
        roleRef.current.kind === "viewer"
      ) {
        return;
      }
      answeredSeqRef.current.set(targetAddress, snapshotFetchSeqRef.current);
      if (
        selectionEpochRef.current !== epoch ||
        activeRef.current !== targetAddress
      ) {
        return;
      }
      if (res.ok) {
        if (submittedText !== null) {
          setDraftsByAddress((curr) =>
            (curr[targetAddress] ?? "") === submittedText
              ? { ...curr, [targetAddress]: "" }
              : curr,
          );
        }
        setActionFeedback({
          address: targetAddress,
          ok: true,
          text: tr(locale, "指令已发送", "Command sent"),
        });
        setStaleGuardAddress(targetAddress);
        setRefreshSeq((s) => s + 1);
      } else {
        if (res.error.kind === "forbidden_readonly") {
          setServerReadOnlyRefused(true);
        } else if (res.error.kind === "guard_mismatch") {
          setStaleGuardAddress(targetAddress);
          setRefreshSeq((s) => s + 1);
        }
        setActionFeedback({
          address: targetAddress,
          ok: false,
          text: classifyAgentErrorText(res.error, locale),
        });
      }
    } catch {
      if (
        !mountedRef.current ||
        getAuthEpoch() !== requestAuthEpoch ||
        roleRef.current.kind === "viewer" ||
        selectionEpochRef.current !== epoch ||
        activeRef.current !== targetAddress
      ) {
        return;
      }
      setActionFeedback({
        address: targetAddress,
        ok: false,
        text: tr(locale, "发送请求未完成，请重试", "Request failed to complete; retry shortly"),
      });
    } finally {
      if (
        mountedRef.current &&
        getAuthEpoch() === requestAuthEpoch &&
        selectionEpochRef.current === epoch
      ) {
        setActionBusy(false);
      }
    }
  };

  const diagnostic =
    activeAddress && observeLive && attachState.kind !== "live"
      ? diagnoseAttachFailure(attachState, activeAddress, locale)
      : null;

  const snapshotBannerError =
    snapshotState.kind === "error" && snapshotState.address === activeAddress
      ? tr(locale, "终端快照读取失败，请检查控制面与节点连通性", "Snapshot fetch failed; check control-plane & node connectivity")
      : null;

  return (
    <main className="flex h-dvh w-full flex-col overflow-hidden bg-page-canvas text-foreground">
      <header className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-3 py-2 sm:px-4">
        <button
          type="button"
          onClick={() => onBackToConsole(activeAddress)}
          className={cx(
            "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-control bg-inset px-2.5 text-caption font-medium text-muted-foreground shadow-hairline transition-colors hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING,
          )}
        >
          <ArrowLeft size={14} />
          <span>{tr(locale, "返回控制台", "Agents")}</span>
        </button>

        <div className="flex min-w-0 items-center gap-1.5">
          <SquareTerminal size={15} className="shrink-0 text-muted-foreground" />
          <label className="sr-only" htmlFor="standalone-terminal-select">
            {tr(locale, "切换终端", "Switch terminal")}
          </label>
          <select
            id="standalone-terminal-select"
            value={activeAddress ?? ""}
            onChange={(e) => onSelectAddress(e.target.value || null)}
            className={cx(
              "h-8 max-w-[16rem] truncate rounded-control border border-surface-border bg-inset px-2 font-mono text-caption text-foreground sm:max-w-[22rem]",
              FOCUS_RING,
            )}
          >
            {activeAddress === null && (
              <option value="">{tr(locale, "选择终端…", "Choose terminal…")}</option>
            )}
            {activeAddress !== null &&
              !terminals.some((t) => t.address === activeAddress) && (
                <option value={activeAddress}>{activeAddress}</option>
              )}
            {terminals.map((t) => {
              const host = terminalMachine(t.address);
              const label = host ? `[${host}] ${t.address}` : t.address;
              return (
                <option key={t.address} value={t.address}>
                  {label}
                  {t.name ? ` · ${t.name}` : ""}
                </option>
              );
            })}
          </select>
          {activeAddress && (
            <Badge tone={machine ? "info" : "neutral"}>
              {machine ?? tr(locale, "本地", "Local")}
            </Badge>
          )}
          {statusPill && (
            <Badge tone={statusPill.tone} dot live={statusPill.live} title={statusPill.detail ?? undefined}>
              {statusPill.label}
            </Badge>
          )}
          {activeAddress && (
            <Badge
              tone={interactiveCapable ? (attachState.kind === "live" ? "success" : "info") : "neutral"}
              dot={interactiveCapable && attachState.kind === "live"}
              title={
                interactiveCapable
                  ? tr(
                      locale,
                      "原生实时交互：点击终端即可直接键入、粘贴、方向键与 Ctrl+C",
                      "Native live interaction: click the terminal to type, paste, use arrows and Ctrl+C",
                    )
                  : tr(
                      locale,
                      "只读观察：当前凭据或终端载体不允许输入",
                      "Read-only observation: this credential or carrier cannot send input",
                    )
              }
              data-attach-mode={interactiveCapable ? "interactive" : "observe"}
            >
              {attachModeBadgeLabel(interactiveCapable, locale)}
            </Badge>
          )}
        </div>

        <div className="ml-auto flex flex-wrap items-center gap-1.5">
          <LinkHealthBadge compact />
          <div className="inline-flex items-center rounded-control border border-surface-border bg-inset p-0.5 font-mono text-micro">
            <button
              type="button"
              onClick={() => {
                if (!observeLive || attachState.kind === "fallback") {
                  handleRetryAttach();
                } else {
                  observeLiveRef.current = true;
                  setObserveLive(true);
                }
              }}
              aria-pressed={observeLive}
              className={cx(
                "rounded px-2 py-0.5 transition-colors",
                observeLive ? "bg-surface font-semibold text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
            >
              {tr(locale, "实时流", "Live")}
            </button>
            <button
              type="button"
              onClick={switchToSnapshotMode}
              aria-pressed={!observeLive}
              className={cx(
                "rounded px-2 py-0.5 transition-colors",
                !observeLive ? "bg-surface font-semibold text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
            >
              {tr(locale, "快照模式", "Snapshot")}
            </button>
          </div>

          <div className="inline-flex items-center rounded-control border border-surface-border bg-inset p-0.5 font-mono text-micro">
            <button
              type="button"
              onClick={() => setWidthMode("fit")}
              aria-pressed={widthMode === "fit"}
              className={cx(
                "rounded px-1.5 py-0.5 transition-colors",
                widthMode === "fit" ? "bg-surface font-semibold text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
            >
              {tr(locale, "适应", "Fit")}
            </button>
            <button
              type="button"
              onClick={() => setWidthMode("one-to-one")}
              aria-pressed={widthMode === "one-to-one"}
              className={cx(
                "rounded px-1.5 py-0.5 transition-colors",
                widthMode === "one-to-one" ? "bg-surface font-semibold text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
            >
              1:1
            </button>
          </div>

          {activeAddress && (
            <>
              <button
                type="button"
                onClick={handleRetryAttach}
                className={cx(
                  "inline-flex h-7 items-center gap-1 rounded-control border border-surface-border bg-surface px-2 text-caption text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                  FOCUS_RING,
                )}
                title={tr(locale, "重新连接实时终端流", "Reconnect live terminal stream")}
              >
                <RefreshCw
                  size={12}
                  className={attachState.kind === "reconnecting" ? "animate-spin" : undefined}
                />
                <span>{tr(locale, "重连", "Reconnect")}</span>
              </button>
              <a
                href={hashFor({ view: "terminal", detail: activeAddress })}
                target="_blank"
                rel="noopener noreferrer"
                className={cx(
                  "inline-flex h-7 items-center gap-1 rounded-control border border-surface-border bg-surface px-2 text-caption text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                  FOCUS_RING,
                )}
                title={tr(locale, "在新浏览器标签页中打开", "Open in new browser tab")}
              >
                <ExternalLink size={12} />
                <span className="hidden sm:inline">{tr(locale, "新标签", "New tab")}</span>
              </a>
            </>
          )}
        </div>
      </header>

      {!activeAddress ? (
        <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-6">
          <div className="mx-auto max-w-[960px] space-y-4">
            {discoveryError && (
              <div role="alert" className="rounded-card border border-destructive/30 bg-fail-tint px-4 py-2.5 text-caption text-destructive">
                {discoveryError}
              </div>
            )}
            {!discoveryLoaded && terminals.length === 0 ? (
              <Loading label={tr(locale, "正在发现终端…", "Discovering terminals…")} className="space-y-2.5">
                {Array.from({ length: 4 }).map((_, idx) => (
                  <Skeleton key={idx} width="100%" height={68} radius={12} />
                ))}
              </Loading>
            ) : terminals.length === 0 ? (
              <EmptyState
                icon={<SquareTerminal size={22} />}
                title={
                  address
                    ? tr(locale, `终端地址无效：${address}`, `Invalid terminal address: ${address}`)
                    : tr(locale, "当前没有可用终端", "No active terminals available")
                }
                hint={tr(locale, "请先回到控制台确认目标节点和代理运行正常。", "Return to Agents console to check node discovery.")}
              />
            ) : (
              <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                {terminals.map((term) => {
                  const host = terminalMachine(term.address);
                  const pill = terminalStatusPill(term, locale);
                  return (
                    <button
                      key={term.address}
                      type="button"
                      onClick={() => onSelectAddress(term.address)}
                      className={cx(
                        "flex min-w-0 flex-col gap-1.5 rounded-card border border-surface-border bg-surface p-4 text-left shadow-card transition-colors hover:bg-surface-hover",
                        FOCUS_RING,
                      )}
                    >
                      <div className="flex min-w-0 items-center gap-2">
                        <span className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground">
                          {term.address}
                        </span>
                        <Badge tone={host ? "info" : "neutral"}>
                          {host ?? tr(locale, "本地", "Local")}
                        </Badge>
                        <Badge tone={pill.tone} dot live={pill.live}>
                          {pill.label}
                        </Badge>
                      </div>
                      <p className="truncate text-caption text-muted-foreground">
                        {term.name ?? term.agent ?? term.address}
                      </p>
                    </button>
                  );
                })}
              </div>
            )}
          </div>
        </div>
      ) : (
        <div
          data-theme="dark"
          className="flex min-h-0 flex-1 flex-col overflow-hidden bg-terminal text-terminal-foreground"
        >
          {diagnostic && (
            <div
              role={attachState.kind === "fallback" ? "alert" : "status"}
              className="flex shrink-0 flex-wrap items-center gap-2 border-b border-white/10 bg-white/[0.04] px-4 py-2 text-caption"
            >
              <div className="min-w-0 flex-1 space-y-0.5">
                <div className="flex flex-wrap items-center gap-2 font-medium text-foreground">
                  <span>{diagnostic.headline}</span>
                  {diagnostic.rawDetail && (
                    <code className="rounded bg-white/10 px-1.5 py-0.5 font-mono text-micro text-muted-foreground">
                      {diagnostic.rawDetail}
                    </code>
                  )}
                </div>
                <p className="text-micro text-muted-foreground">{diagnostic.hint}</p>
              </div>
              <div className="flex shrink-0 items-center gap-1.5">
                {diagnostic.suggestSnapshot && (
                  <button
                    type="button"
                    onClick={switchToSnapshotMode}
                    className={cx(
                      "rounded border border-white/15 px-2.5 py-1 text-micro text-foreground hover:bg-white/10",
                      FOCUS_RING,
                    )}
                  >
                    {tr(locale, "切到快照模式", "Switch to Snapshot")}
                  </button>
                )}
                <button
                  type="button"
                  onClick={handleRetryAttach}
                  className={cx(
                    "inline-flex items-center gap-1 rounded border border-info/40 bg-info-tint px-2.5 py-1 text-micro font-medium text-info hover:opacity-90",
                    FOCUS_RING,
                  )}
                >
                  <RefreshCw size={11} />
                  {tr(locale, "重试连接", "Retry live")}
                </button>
              </div>
            </div>
          )}

          {snapshotBannerError && (
            <div className="shrink-0 border-b border-destructive/30 bg-fail-tint px-4 py-1.5 text-caption text-destructive">
              {snapshotBannerError}
            </div>
          )}

          <div ref={viewportContainerRef} className="relative min-h-0 flex-1">
            <div
              data-screen-snapshot=""
              className="absolute inset-0 overflow-auto scroll-smooth px-4 py-3 font-mono text-[12px] leading-5 text-terminal-foreground"
            >
              {snapshot === null ? (
                <Loading label={tr(locale, "正在拉取终端快照…", "Fetching terminal snapshot…")} className="space-y-2 py-2">
                  {Array.from({ length: 12 }).map((_, idx) => (
                    <Skeleton
                      key={idx}
                      width={`${60 + ((idx * 17) % 38)}%`}
                      height={14}
                      radius={4}
                    />
                  ))}
                </Loading>
              ) : styledLines !== null ? (
                <pre className="whitespace-pre font-[inherit]" style={{ fontSize: fitFontSize }}>
                  {styledLines.length === 0 ? (
                    <span className="text-faint-foreground">{tr(locale, "（空屏幕）", "(empty screen)")}</span>
                  ) : (
                    styledLines.map((spans, lineIdx) => (
                      <div key={lineIdx} className="min-h-5">
                        {spans.length === 0
                          ? " "
                          : spans.map((span, spanIdx) => (
                              <span key={spanIdx} className={spanClassName(span)}>
                                {span.text}
                              </span>
                            ))}
                      </div>
                    ))
                  )}
                </pre>
              ) : (
                <pre className="whitespace-pre font-[inherit]" style={{ fontSize: fitFontSize }}>
                  {snapshot.plain_lines.length === 0
                    ? " "
                    : snapshot.plain_lines.map((line, lineIdx) => (
                        <div key={lineIdx} className="min-h-5">
                          {line || " "}
                        </div>
                      ))}
                </pre>
              )}
            </div>

            {observeLive &&
              (attachState.kind === "connecting" ||
                attachState.kind === "live" ||
                attachState.kind === "reconnecting") && (
                <div
                  className="agent-observe-layer"
                  data-observe-layer={attachState.kind}
                  data-attach-state={attachState.kind}
                  data-attach-reason={attachState.reason}
                >
                  <AgentObserveViewport
                    key={`${activeAddress}:${attachmentId}`}
                    address={activeAddress}
                    widthMode={widthMode}
                    interactive={interactiveCapable}
                    controllerRef={attachControllerRef}
                    onStateChange={handleAttachStateChange}
                    onTerminalExited={() => setRefreshSeq((s) => s + 1)}
                  />
                </div>
              )}
          </div>

          {readOnlyLiveFooter ? (
            <ReadOnlyTerminalFooter locale={locale} />
          ) : interactiveCapable && observeLive ? (
            <InteractiveQuickKeyBar
              locale={locale}
              live={interactiveLive}
              controllerRef={attachControllerRef}
            />
          ) : (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                if (
                  commandText.trim() &&
                  capabilities.canMutate &&
                  !capabilities.terminalExited
                ) {
                  void sendAction({ action: "send_text", text: commandText });
                }
              }}
              className="flex shrink-0 flex-wrap items-center gap-2 border-t border-white/10 bg-white/[0.03] px-3 py-2 sm:px-4"
            >
              <input
                type="text"
                value={commandText}
                onChange={(e) => setCommandTextForActive(e.target.value)}
                disabled={
                  effectiveLive ||
                  actionBusy ||
                  !capabilities.canMutate ||
                  capabilities.terminalExited
                }
                placeholder={
                  effectiveLive
                    ? tr(locale, "实时查看模式下已锁定盲输；切到「快照模式」发送", "Live view is observe-only; switch to Snapshot to send")
                    : tr(locale, "向当前终端发送指令或回复…", "Send command or reply to this terminal…")
                }
                aria-label={tr(locale, "发送终端指令", "Send terminal command")}
                className={cx(
                  "h-8 min-w-[12rem] flex-1 rounded border border-white/15 bg-black/30 px-2.5 font-mono text-caption text-foreground placeholder:text-faint-foreground disabled:opacity-50",
                  FOCUS_RING,
                )}
              />
              {effectiveLive && (
                <button
                  type="button"
                  onClick={switchToSnapshotMode}
                  className={cx(
                    "inline-flex h-8 items-center rounded border border-info/40 bg-info-tint px-2.5 text-micro font-medium text-info hover:opacity-90",
                    FOCUS_RING,
                  )}
                >
                  {tr(locale, "切到快照输入", "Switch to Snapshot")}
                </button>
              )}
              <button
                type="submit"
                disabled={
                  effectiveLive ||
                  actionBusy ||
                  !commandText.trim() ||
                  !capabilities.canMutate ||
                  capabilities.terminalExited
                }
                className={cx(
                  "inline-flex h-8 items-center gap-1 rounded border border-info/40 bg-info-tint px-3 text-caption font-medium text-info disabled:opacity-50",
                  FOCUS_RING,
                )}
              >
                <Send size={12} />
                <span>{tr(locale, "发送", "Send")}</span>
              </button>
              <button
                type="button"
                disabled={effectiveLive || actionBusy || !capabilities.guarded.allowed}
                title={
                  effectiveLive
                    ? tr(locale, "请先切到「快照模式」以基于可见画面校验发送按键", "Switch to Snapshot mode so Enter binds to the visible screen")
                    : !capabilities.guarded.allowed
                      ? capabilities.guarded.message
                      : undefined
                }
                onClick={() => void sendAction({ action: "send_keys", keys: ["Enter"] })}
                className={cx(
                  "inline-flex h-8 items-center gap-1 rounded border border-white/15 px-2 font-mono text-micro text-muted-foreground hover:text-foreground disabled:opacity-50",
                  FOCUS_RING,
                )}
              >
                <CornerDownLeft size={11} />
                Enter
              </button>
              <button
                type="button"
                disabled={effectiveLive || actionBusy || !capabilities.guarded.allowed}
                title={
                  effectiveLive
                    ? tr(locale, "请先切到「快照模式」以基于可见画面校验发送按键", "Switch to Snapshot mode so Esc binds to the visible screen")
                    : !capabilities.guarded.allowed
                      ? capabilities.guarded.message
                      : undefined
                }
                onClick={() => void sendAction({ action: "send_keys", keys: ["Escape"] })}
                className={cx(
                  "inline-flex h-8 items-center rounded border border-white/15 px-2 font-mono text-micro text-muted-foreground hover:text-foreground disabled:opacity-50",
                  FOCUS_RING,
                )}
              >
                Esc
              </button>
              <button
                type="button"
                disabled={actionBusy || !capabilities.canMutate || capabilities.terminalExited}
                onClick={() => void sendAction({ action: "interrupt" })}
                className={cx(
                  "inline-flex h-8 items-center gap-1 rounded border border-destructive/40 bg-fail-tint px-2 font-mono text-micro text-destructive disabled:opacity-50",
                  FOCUS_RING,
                )}
                title={tr(locale, "发送 Ctrl+C 中断信号", "Send Ctrl+C interrupt")}
              >
                <Zap size={11} />
                Ctrl+C
              </button>
              {visibleFeedback && (
                <span
                  className={cx(
                    "font-mono text-micro",
                    visibleFeedback.ok ? "text-success" : "text-destructive",
                  )}
                >
                  {visibleFeedback.text}
                </span>
              )}
            </form>
          )}
        </div>
      )}
    </main>
  );
}

/** Bilingual tooltip for one mobile quick-key chord. */
function quickKeyTitle(id: string, locale: Locale): string {
  switch (id) {
    case "ctrl-c":
      return tr(
        locale,
        "发送 Ctrl+C：无选区时中断前台进程（SIGINT）；有选区时 Ctrl+C 复制选区",
        "Send Ctrl+C: interrupts the foreground process (SIGINT) without a selection; with a selection it copies",
      );
    case "esc":
      return tr(locale, "发送 Esc", "Send Esc");
    case "tab":
      return tr(locale, "发送 Tab", "Send Tab");
    case "enter":
      return tr(locale, "发送 Enter", "Send Enter");
    default:
      return id;
  }
}

/**
 * Minimal touch/mobile quick-key bar for the native interactive live stream.
 * Every button writes the raw chord bytes through the controller's WS
 * `input` frame — the same path as physical xterm keystrokes — and never
 * routes through the guarded HTTP action composer, so it works in real time
 * without switching to Snapshot mode.
 */
function InteractiveQuickKeyBar({
  locale,
  live,
  controllerRef,
}: {
  locale: Locale;
  live: boolean;
  controllerRef: { current: AgentAttachController | null };
}) {
  return (
    <div
      className="flex shrink-0 items-center gap-1.5 overflow-x-auto border-t border-white/10 bg-white/[0.03] px-3 py-1.5 sm:px-4"
      data-quick-key-bar=""
    >
      <span className="mr-1 hidden shrink-0 text-micro text-muted-foreground md:inline">
        {tr(locale, "点击终端即可直接输入", "Click the terminal to type directly")}
      </span>
      {QUICK_INPUT_KEYS.map((key) => (
        <button
          key={key.id}
          type="button"
          data-quick-key={key.id}
          disabled={!live}
          title={quickKeyTitle(key.id, locale)}
          aria-label={quickKeyTitle(key.id, locale)}
          onClick={() => controllerRef.current?.sendInput(key.data)}
          className={cx(
            "inline-flex h-7 shrink-0 items-center rounded border border-white/15 bg-black/30 px-2.5 font-mono text-micro text-foreground transition-colors hover:border-info/60 hover:text-info",
            FOCUS_RING,
            "disabled:cursor-not-allowed disabled:opacity-40 disabled:hover:border-white/15 disabled:hover:text-foreground",
          )}
        >
          {key.label}
        </button>
      ))}
      <span className="ml-auto hidden shrink-0 items-center gap-1.5 font-mono text-micro text-success sm:inline-flex">
        <span className="inline-block h-1.5 w-1.5 rounded-full bg-success" aria-hidden="true" />
        {tr(locale, "原生交互", "Native interactive")}
      </span>
    </div>
  );
}

/** Slim read-only footer for viewer credentials / non-controllable carriers. */
function ReadOnlyTerminalFooter({ locale }: { locale: Locale }) {
  return (
    <div
      className="flex shrink-0 items-center gap-2 border-t border-white/10 bg-white/[0.03] px-3 py-2 text-micro text-muted-foreground sm:px-4"
      data-readonly-footer=""
    >
      <SquareTerminal size={13} className="shrink-0" aria-hidden="true" />
      <span>
        {tr(
          locale,
          "只读观察模式：当前凭据为 viewer，或该终端（如裸进程）不可控；需要直接输入请使用操作员凭据。",
          "Read-only mode: this credential is a viewer or the terminal (e.g. a bare process) is not controllable; use an operator credential to type.",
        )}
      </span>
    </div>
  );
}
