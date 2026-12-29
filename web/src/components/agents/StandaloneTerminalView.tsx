import {
  ArrowLeft,
  ArrowUp,
  GitBranch,
  MessageSquare,
  MessageSquareText,
  RefreshCw,
  Square,
  SquareTerminal,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  diagnoseAttachFailure,
  terminalMachine,
  type AttachConnectionState,
} from "../../agentAttach.ts";
import {
  deriveT3StatusState,
  parseT3Projection,
  supportsMultiSelectAnswers,
  type T3RespondAnswerValue,
} from "../../agent-runtime/validators.ts";
import {
  validateTerminalAddress,
  visibleAgentsForRole,
  type DiscoveredTerminal,
} from "../../agentRuntime.ts";
import {
  fetchGlobalAgents,
  peekGlobalAgents,
  postAgentInterrupt,
  postAgentLease,
  postAgentRespondRequest,
  postAgentSendText,
  type AgentControlLease,
} from "../../globalAgents";
import {
  useAuthReset,
  useElementWidth,
  useVisiblePoll,
} from "../../hooks/useCommon";
import { shortAgentId } from "../../home.ts";
import type { TerminalInputWriter } from "../../terminalInput.ts";
import type { SessionRole } from "../../token.ts";
import { EmptyState, FOCUS_RING, NoticeBanner, cx, useLocale } from "../ui";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { Loading, Skeleton } from "../ui/skeleton";
import {
  DARK_BTN,
  DISCOVERY_POLL_MS,
  MONO_CHAR_ADVANCE_RATIO,
  SNAPSHOT_POLL_LIVE_MS,
  SNAPSHOT_POLL_MS,
  agentPhasePill,
  attachModeBadgeLabel,
  fitScreenFontSize,
  formatEngineLabel,
  isObserveOnlyTerminal,
  isT3CodeTerminal,
  shouldUseInteractiveAttach,
  stripTerminalMachine,
  terminalSidebarRow,
  terminalStatusPill,
} from "./agentConsoleHelpers";
import { QuickKeyBar } from "./QuickKeyBar";
import { T3PendingRequestsBar, T3TimelineView, isOptimisticPending, localizeT3Mode } from "./T3ThreadPanel";
import {
  AgentObserveViewportLayer,
  INITIAL_CONNECTING_STATE,
  SnapshotScreenPre,
  useTerminalSnapshot,
  useXtermPreload,
} from "./terminalPrimitives";

export interface StandaloneTerminalViewProps {
  address: string | null;
  role: SessionRole;
  onBackToConsole: () => void;
}

const STREAM_LABELS: Record<AttachConnectionState["kind"], [string, string]> = {
  idle: ["已断开", "Disconnected"],
  connecting: ["连接中", "Connecting"],
  reconnecting: ["重连中", "Reconnecting"],
  live: ["实时", "Live"],
  fallback: ["已断开", "Disconnected"],
};

const CHAT_BTN = cx(
  "inline-flex h-7 items-center gap-1.5 rounded-md border border-surface-border bg-surface px-2",
  "text-caption leading-none whitespace-nowrap text-foreground transition-colors hover:bg-surface-hover max-sm:h-11 max-sm:min-w-[44px] max-sm:justify-center pointer-coarse:h-11",
  FOCUS_RING,
);

export function StandaloneTerminalView(p: StandaloneTerminalViewProps) {
  const { address, role, onBackToConsole } = p;
  const { locale, t } = useLocale();
  const isReadOnly = role.kind === "viewer";

  const [terminals, setTerminals] = useState<DiscoveredTerminal[]>(() => {
    const cached = peekGlobalAgents();
    return cached ? visibleAgentsForRole(cached.agents, role) : [];
  });
  const [refreshSeq, setRefreshSeq] = useState(0);
  const [attachmentId, setAttachmentId] = useState(0);
  const [attachState, setAttachState] = useState<AttachConnectionState>(INITIAL_CONNECTING_STATE);
  const [composerText, setComposerText] = useState("");
  const [composerBusy, setComposerBusy] = useState(false);
  const [composerError, setComposerError] = useState<string | null>(null);
  const [optimisticMessage, setOptimisticMessage] = useState<{ text: string; sentAtMs: number } | null>(null);
  const [showRawT3, setShowRawT3] = useState(false);
  const [liveLease, setLiveLease] = useState<AgentControlLease | null>(null);
  const [leaseBusy, setLeaseBusy] = useState(false);

  const activeAddress = useMemo(
    () => (address && validateTerminalAddress(address) ? address : null),
    [address],
  );
  const selectionEpochRef = useRef(0);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const viewportContainerRef = useRef<HTMLDivElement | null>(null);
  const attachControllerRef = useRef<TerminalInputWriter | null>(null);
  const composerRef = useRef<HTMLTextAreaElement | null>(null);
  const containerWidthPx = useElementWidth(viewportContainerRef, 28, undefined, activeAddress);

  const selectedSummary = useMemo(
    () => terminals.find((e) => e.address === activeAddress) ?? null,
    [terminals, activeAddress],
  );
  const isT3Summary = isT3CodeTerminal(selectedSummary);
  const [t3PollMs, setT3PollMs] = useState(SNAPSHOT_POLL_MS);

  const snap = useTerminalSnapshot({
    address: activeAddress,
    role,
    serverReadOnlyRefused: false,
    pollMs: isT3Summary && !showRawT3 ? t3PollMs : attachState.kind === "live" ? SNAPSHOT_POLL_LIVE_MS : SNAPSHOT_POLL_MS,
    refreshSeq,
    selectionEpochRef,
  });

  const resetAttach = useCallback(() => {
    setAttachState(INITIAL_CONNECTING_STATE);
    setAttachmentId((id) => id + 1);
  }, []);

  useAuthReset(() => {
    selectionEpochRef.current += 1;
    resetAttach();
    snap.resetAll();
    setTerminals([]);
    setOptimisticMessage(null);
    setComposerText("");
    setComposerBusy(false);
    setComposerError(null);
    setLiveLease(null);
    setLeaseBusy(false);
  });

  const prevAddressRef = useRef(activeAddress);
  if (prevAddressRef.current !== activeAddress) {
    prevAddressRef.current = activeAddress;
    selectionEpochRef.current += 1;
    resetAttach();
    snap.selectAddress(activeAddress);
    setOptimisticMessage(null);
    setComposerText("");
    setComposerBusy(false);
    setComposerError(null);
    setLiveLease(null);
    setLeaseBusy(false);
  }

  useVisiblePoll(activeAddress !== null, DISCOVERY_POLL_MS, async (signal) => {
    const res = await fetchGlobalAgents(false, signal);
    if (!signal.aborted && res.ok) setTerminals(visibleAgentsForRole(res.data.agents, role));
  }, [activeAddress, role, refreshSeq]);
  useVisiblePoll(activeAddress !== null && !isReadOnly, 20_000, async (signal) => {
    if (!activeAddress || isReadOnly) return;
    const res = await postAgentLease(activeAddress, "heartbeat", undefined, signal).catch(() => null);
    if (!signal.aborted && res?.ok) setLiveLease(res.data);
  }, [activeAddress, isReadOnly, role, refreshSeq]);

  const { activeSnapshot: snapshot, parsedStyledLines: styledLines, capabilities } = snap;
  const machine = activeAddress
    ? (selectedSummary?.machine?.trim() || terminalMachine(activeAddress) || "orb")
    : null;
  const engineLabel = useMemo(
    () => formatEngineLabel(selectedSummary?.agent),
    [selectedSummary?.agent],
  );
  const titleLabel = useMemo(() => {
    if (!activeAddress) return "";
    if (selectedSummary) {
      if (selectedSummary.labels?.["spawn_role"] === "node_guardian") {
        return t("节点守护", "Node Guardian");
      }
      const labelAgentId = selectedSummary.labels?.["spawn_agent_id"];
      const labelSessionId = selectedSummary.labels?.["spawn_session_id"];
      if (labelAgentId === "agent_supervisor" || labelSessionId === "session_supervisor") {
        return t("主控", "Supervisor");
      }
      if (labelAgentId) {
        return shortAgentId(labelAgentId);
      }
      const row = terminalSidebarRow(selectedSummary, locale);
      return row.title;
    }
    return stripTerminalMachine(activeAddress, machine);
  }, [activeAddress, selectedSummary, machine, locale, t]);
  const isT3Carrier = isT3Summary || Boolean(snapshot?.t3_json);
  const observeOnlyCarrier =
    isObserveOnlyTerminal(selectedSummary) ||
    (!isT3Carrier && /(^|\/)proc-/.test(activeAddress ?? ""));
  const interactiveCapable = shouldUseInteractiveAttach(!isReadOnly, observeOnlyCarrier);
  const t3Projection = useMemo(
    () => (isT3Carrier ? parseT3Projection(snapshot?.t3_json) : null),
    [isT3Carrier, snapshot?.t3_json],
  );
  const t3State = useMemo(
    () => (isT3Carrier ? deriveT3StatusState(t3Projection, selectedSummary?.agent_status, snapshot?.agent_status) : null),
    [isT3Carrier, t3Projection, selectedSummary?.agent_status, snapshot?.agent_status],
  );
  const explicitPhase =
    t3Projection?.agent_phase ?? snapshot?.agent_phase ?? selectedSummary?.agent_phase ?? null;
  const multiSelectAnswersSupported = useMemo(
    () => supportsMultiSelectAnswers(t3Projection, selectedSummary),
    [t3Projection, selectedSummary],
  );
  const statusPill = useMemo(() => {
    if (isT3Carrier && !capabilities.terminalExited) {
      if (explicitPhase) {
        return agentPhasePill(explicitPhase, locale);
      }
      if (t3State) {
        if (t3State.kind === "waiting_input") {
          return { label: t("等待输入", "Needs input"), tone: "warning" as const, live: false, detail: null };
        }
        if (t3State.kind === "working") {
          return { label: t("运行中", "Working"), tone: "info" as const, live: true, detail: null };
        }
        if (t3State.kind === "failed") {
          return { label: t("执行失败", "Failed"), tone: "danger" as const, live: false, detail: null };
        }
        return { label: t("空闲", "Idle"), tone: "success" as const, live: false, detail: null };
      }
    }
    return selectedSummary ? terminalStatusPill(selectedSummary, locale) : null;
  }, [isT3Carrier, explicitPhase, t3State, capabilities.terminalExited, selectedSummary, locale, t]);
  const showStructuredT3 = isT3Carrier && t3Projection !== null && !showRawT3;
  const t3ChatMode =
    isT3Carrier &&
    !showRawT3 &&
    (!observeOnlyCarrier || t3Projection !== null) &&
    (snapshot === null || t3Projection !== null);

  useXtermPreload(!t3ChatMode);

  const t3Running = explicitPhase ? explicitPhase === "working" : t3State?.kind === "working";

  useEffect(() => {
    const nextPoll = t3Running ? 1_200 : 3_000;
    setT3PollMs((prev) => (prev === nextPoll ? prev : nextPoll));
  }, [t3Running]);

  useEffect(() => {
    if (!optimisticMessage || !t3Projection) return;
    if (isOptimisticPending(optimisticMessage, t3Projection.messages) === null) {
      setOptimisticMessage(null);
    }
  }, [optimisticMessage, t3Projection]);

  useEffect(() => {
    const el = composerRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(el.scrollHeight, 160)}px`;
  }, [composerText]);

  const liveStreamAllowed =
    activeAddress !== null &&
    !observeOnlyCarrier &&
    !capabilities.terminalExited &&
    (!isT3Carrier || showRawT3);
  const interactiveLive =
    interactiveCapable &&
    liveStreamAllowed &&
    attachState.kind === "live" &&
    attachState.mode !== "observe";
  const effectiveTitle = t3Projection?.title || titleLabel;
  const showStopButton = t3Running && !composerText.trim();
  const lease = liveLease ?? selectedSummary?.control_lease ?? null;
  const canControl = !isReadOnly && (lease?.you.can_control ?? true);
  const latestLeaseEvent = lease?.recent_events?.[0];
  const takeoverAuditText =
    latestLeaseEvent?.kind === "taken_over"
      ? [
          latestLeaseEvent.previous_label
            ? t(`${latestLeaseEvent.label} 接管自 ${latestLeaseEvent.previous_label}`, `${latestLeaseEvent.label} took over from ${latestLeaseEvent.previous_label}`)
            : t(`${latestLeaseEvent.label} 接管`, `${latestLeaseEvent.label} took over`),
          latestLeaseEvent.reason ?? lease?.holder?.last_takeover_reason,
        ].filter(Boolean).join(" · ")
      : lease?.holder?.last_takeover_reason
        ? `${t(`${lease.holder.label} 接管`, `${lease.holder.label} took over`)} · ${lease.holder.last_takeover_reason}`
        : null;
  const syncLease = useCallback((target: string, epoch: number) => {
    void postAgentLease(target, "heartbeat").then((r) => { if (r.ok && mountedRef.current && selectionEpochRef.current === epoch) setLiveLease(r.data); }).catch(() => undefined);
  }, []);
  const handleLease = useCallback(async (action: "takeover" | "release") => {
    if (!activeAddress || leaseBusy) return;
    const epoch = selectionEpochRef.current; setLeaseBusy(true);
    const res = await postAgentLease(activeAddress, action).catch(() => null);
    if (!mountedRef.current || selectionEpochRef.current !== epoch) return;
    setLeaseBusy(false);
    if (res?.ok) { setLiveLease(res.data); if (action === "takeover") { setComposerError(null); setRefreshSeq((s) => s + 1); } }
  }, [activeAddress, leaseBusy]);

  const handleT3Respond = useCallback(
    async (payload: {
      request_id: string;
      decision?: string;
      feedback?: string;
      answers?: Record<string, T3RespondAnswerValue>;
    }): Promise<string | null> => {
      if (!activeAddress) return t("无效终端地址", "Invalid terminal address");
      const epoch = selectionEpochRef.current;
      const targetAddress = activeAddress;
      const res = await postAgentRespondRequest(targetAddress, payload).catch((err) => ({
        ok: false as const,
        error: { kind: "network" as const, message: err instanceof Error ? err.message : String(err) },
      }));
      if (!mountedRef.current || selectionEpochRef.current !== epoch) return null;
      if (!res.ok) {
        if (res.error.kind === "state_conflict") syncLease(targetAddress, epoch);
        return res.error.message;
      }
      setRefreshSeq((s) => s + 1);
      return null;
    },
    [activeAddress, syncLease, t],
  );
  const handleT3Send = useCallback(async () => {
    const text = composerText.trim();
    if (!activeAddress || !text || composerBusy) return;
    const epoch = selectionEpochRef.current;
    const targetAddress = activeAddress;
    setComposerBusy(true);
    setComposerError(null);
    setOptimisticMessage({ text, sentAtMs: Date.now() });
    setComposerText("");
    const res = await postAgentSendText(targetAddress, text).catch((err) => ({
      ok: false as const,
      error: { kind: "network" as const, message: err instanceof Error ? err.message : String(err) },
    }));
    if (!mountedRef.current || selectionEpochRef.current !== epoch) return;
    setComposerBusy(false);
    if (!res.ok) {
      setOptimisticMessage(null);
      setComposerText(text);
      setComposerError(res.error.message);
      if (res.error.kind === "state_conflict") syncLease(targetAddress, epoch);
      return;
    }
    setRefreshSeq((s) => s + 1);
  }, [activeAddress, composerBusy, composerText, syncLease]);
  const handleT3Interrupt = useCallback(async () => {
    if (!activeAddress || composerBusy) return;
    const epoch = selectionEpochRef.current;
    const targetAddress = activeAddress;
    setComposerBusy(true);
    setComposerError(null);
    const res = await postAgentInterrupt(targetAddress).catch((err) => ({
      ok: false as const,
      error: { kind: "network" as const, message: err instanceof Error ? err.message : String(err) },
    }));
    if (!mountedRef.current || selectionEpochRef.current !== epoch) return;
    setComposerBusy(false);
    if (!res.ok) {
      setComposerError(res.error.message);
      if (res.error.kind === "state_conflict") syncLease(targetAddress, epoch);
      return;
    }
    setRefreshSeq((s) => s + 1);
  }, [activeAddress, composerBusy, syncLease]);
  const fitFontSize =
    containerWidthPx > 0 && snapshot
      ? fitScreenFontSize(containerWidthPx, snapshot.cols, MONO_CHAR_ADVANCE_RATIO)
      : 12;

  const diagnostic =
    !t3ChatMode && liveStreamAllowed && attachState.kind === "fallback"
      ? diagnoseAttachFailure(attachState, activeAddress, locale)
      : null;
  const snapshotBannerError =
    snap.snapshotState.kind === "error" && snap.snapshotState.address === activeAddress
      ? t(
          t3ChatMode
            ? "对话状态读取失败，请检查控制面与节点连通性"
            : "终端快照读取失败，请检查控制面与节点连通性",
          t3ChatMode
            ? "Thread fetch failed; check control-plane & node connectivity"
            : "Snapshot fetch failed; check control-plane & node connectivity",
        )
      : null;
  const [streamZh, streamEn] = capabilities.terminalExited
    ? ["已退出", "Exited"]
    : observeOnlyCarrier
      ? ["只读快照", "Snapshot"]
      : showStructuredT3 || t3ChatMode
        ? ["实时对话", "Live Chat"]
        : STREAM_LABELS[attachState.kind];
  const canRetryFallback =
    liveStreamAllowed && attachState.kind === "fallback" && attachState.canRetry;
  const canReconnect =
    liveStreamAllowed &&
    attachState.kind !== "connecting" &&
    (attachState.kind !== "fallback" || attachState.canRetry);

  const headerBtnClass = t3ChatMode ? CHAT_BTN : DARK_BTN;
  const modeChip = localizeT3Mode(t3Projection?.interaction_mode || t3Projection?.runtime_mode, locale);

  const content = (
    <>
      <header
        className={cx(
          "flex min-h-11 shrink-0 items-center gap-2 border-b px-3 sm:px-4",
          t3ChatMode ? "border-surface-border bg-surface/90" : "border-white/10 bg-black/25",
        )}
      >
        <button
          type="button"
          data-back-to-swarm=""
          data-mobile-back=""
          onClick={onBackToConsole}
          className={cx(headerBtnClass, "shrink-0")}
        >
          <ArrowLeft size={13} aria-hidden="true" />
          <span>{t("返回", "Back")}</span>
        </button>

        {activeAddress ? (
          <div
            className="flex min-w-0 flex-1 items-center gap-1.5 text-caption"
            title={activeAddress}
          >
            {t3ChatMode ? (
              <MessageSquare size={14} aria-hidden="true" className="shrink-0 text-info" />
            ) : (
              <SquareTerminal size={13} aria-hidden="true" className="shrink-0 text-muted-foreground" />
            )}
            <span className="shrink-0 font-semibold text-info">{machine}</span>
            <span className="shrink-0 text-faint-foreground">·</span>
            <span className="min-w-0 truncate font-medium text-foreground">{effectiveTitle}</span>
            {(t3Projection?.model || (engineLabel && engineLabel.toLowerCase() !== effectiveTitle.toLowerCase())) && (
              <span
                className={cx(
                  "hidden shrink-0 rounded px-1.5 py-px font-mono text-[10px] font-medium sm:inline",
                  t3ChatMode
                    ? "border border-surface-border bg-inset text-muted-foreground"
                    : "bg-white/[0.08] text-muted-foreground ring-1 ring-inset ring-white/10",
                )}
              >
                {t3Projection?.model || engineLabel}
              </span>
            )}
            {t3ChatMode && t3Projection?.branch && (
              <span className="hidden shrink-0 items-center gap-1 rounded border border-surface-border bg-inset px-1.5 py-px font-mono text-[10px] text-muted-foreground md:inline-flex">
                <GitBranch size={10} aria-hidden="true" />
                <span className="max-w-28 truncate">{t3Projection.branch}</span>
              </span>
            )}
            {t3ChatMode && modeChip && (
              <span className="hidden shrink-0 rounded border border-surface-border bg-inset px-1.5 py-px text-[10px] text-muted-foreground lg:inline">
                {modeChip}
              </span>
            )}
          </div>
        ) : (
          <div className="min-w-0 flex-1 text-caption text-muted-foreground">
            {t("独立终端", "Terminal")}
          </div>
        )}

        <div className="ml-auto flex shrink-0 items-center gap-1.5">
          {activeAddress &&
            (t3ChatMode ? (
              <span
                data-attach-state={capabilities.terminalExited ? "exited" : "live"}
                title={activeAddress}
                className="inline-flex h-7 items-center gap-1.5 rounded-md border border-surface-border bg-inset px-2 text-micro text-muted-foreground"
              >
                <span
                  className={cx(
                    "size-2 rounded-full",
                    capabilities.terminalExited ? "bg-destructive" : "bg-success",
                  )}
                  aria-hidden="true"
                />
                <span>{t(streamZh, streamEn)}</span>
              </span>
            ) : (
              <span
                className="agent-observe-badge"
                data-attach-state={
                  capabilities.terminalExited
                    ? "exited"
                    : observeOnlyCarrier
                      ? "snapshot"
                      : showStructuredT3
                        ? "live"
                        : attachState.kind
                }
                title={activeAddress}
              >
                <span
                  className="agent-observe-dot"
                  data-attach-dot={
                    capabilities.terminalExited
                      ? "fallback"
                      : showStructuredT3
                        ? "live"
                        : attachState.kind
                  }
                  aria-hidden="true"
                />
                <span>{t(streamZh, streamEn)}</span>
              </span>
            ))}
          {statusPill && !capabilities.terminalExited && statusPill.label !== t("未知", "Unknown") && (
            <span className="hidden sm:inline-flex">
              <Badge
                tone={statusPill.tone}
                dot
                live={statusPill.live}
                size="sm"
                data-agent-phase={explicitPhase ?? undefined}
              >
                {statusPill.label}
              </Badge>
            </span>
          )}
          {activeAddress && lease && (
            <>
              {lease.holder && !lease.you.is_holder && (
                <>
                  <Badge tone="warning" dot size="sm" data-lease-state="held_other">{t(`由 ${lease.holder.label} 控制中`, `Controlled by ${lease.holder.label}`)}</Badge>
                  {canControl && <Button variant="secondary" size="sm" loading={leaseBusy} data-lease-takeover="" onClick={() => void handleLease("takeover")}>{t("接管控制权", "Take over")}</Button>}
                </>
              )}
              {lease.holder && lease.you.is_holder && (
                <>
                  <Badge tone="success" dot size="sm" data-lease-state="held_self">{t("控制中", "In control")}</Badge>
                  {canControl && <Button variant="ghost" size="sm" loading={leaseBusy} data-lease-release="" onClick={() => void handleLease("release")}>{t("释放", "Release")}</Button>}
                </>
              )}
              {lease.viewers.length > 0 && <Badge tone="neutral" size="sm" className="hidden sm:inline-flex" data-lease-viewers={lease.viewers.length}>{t(`${lease.viewers.length} 人观看`, `${lease.viewers.length} watching`)}</Badge>}
              {takeoverAuditText && (
                <span data-lease-audit="" title={takeoverAuditText} className="hidden max-w-[220px] truncate text-[11px] text-muted-foreground md:inline">
                  {takeoverAuditText}
                </span>
              )}
            </>
          )}
          {activeAddress && !interactiveCapable && (
            <span className="hidden sm:inline-flex">
              <Badge tone="neutral" size="sm" data-attach-mode="observe">
                {attachModeBadgeLabel(false, locale)}
              </Badge>
            </span>
          )}
          {isT3Carrier && t3Projection && (
            <button
              type="button"
              data-testid="t3-view-toggle"
              onClick={() => setShowRawT3((v) => !v)}
              title={
                showRawT3
                  ? t("切换到对话视图", "Switch to conversation view")
                  : t("切换到原始视图", "Switch to raw view")
              }
              className={headerBtnClass}
            >
              {showRawT3 ? (
                <MessageSquareText size={12} aria-hidden="true" />
              ) : (
                <SquareTerminal size={12} aria-hidden="true" />
              )}
              <span className="hidden sm:inline">{showRawT3 ? t("对话", "Chat") : t("原始视图", "Raw")}</span>
            </button>
          )}
          {canReconnect && !showStructuredT3 && !t3ChatMode && (
            <button
              type="button"
              data-attach-retry=""
              onClick={resetAttach}
              title={t("重新连接实时终端流", "Reconnect live terminal stream")}
              aria-label={t("重连", "Reconnect")}
              className={cx(
                DARK_BTN,
                attachState.kind === "fallback" && "border-info/50 bg-info-tint text-info",
              )}
            >
              <RefreshCw size={12} aria-hidden="true" />
              <span className="hidden sm:inline">{t("重连", "Reconnect")}</span>
            </button>
          )}
        </div>
      </header>

      {!activeAddress ? (
        <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-3 p-6">
          <EmptyState
            icon={<SquareTerminal size={22} />}
            title={
              address
                ? t(`终端地址无效：${address}`, `Invalid terminal address: ${address}`)
                : t("未指定终端", "No terminal selected")
            }
            hint={t("返回总览选择任意节点或代理打开终端。", "Return to overview to open a terminal.")}
          />
          <button type="button" onClick={onBackToConsole} className={headerBtnClass}>
            <ArrowLeft size={12} aria-hidden="true" />
            {t("返回总览", "Back to Overview")}
          </button>
        </div>
      ) : (
        <div className="flex min-h-0 min-w-0 w-full flex-1 flex-col overflow-hidden">
          {diagnostic && (
            <div
              role="alert"
              data-attach-fallback=""
              data-attach-notice="fallback"
              data-attach-state="fallback"
              data-attach-reason={attachState.reason}
              className="agent-observe-notice shrink-0"
            >
              <span className="agent-observe-notice-dot" data-attach-dot="fallback" aria-hidden="true" />
              <span className="agent-observe-notice-text">
                {diagnostic.headline}
                {diagnostic.rawDetail ? (
                  <code className="agent-observe-notice-detail"> {diagnostic.rawDetail}</code>
                ) : null}
                {diagnostic.hint ? ` · ${diagnostic.hint}` : ""}
              </span>
              {canRetryFallback && (
                <button
                  type="button"
                  data-attach-fallback-retry=""
                  onClick={resetAttach}
                  className={cx("agent-observe-notice-retry", FOCUS_RING)}
                >
                  <RefreshCw size={11} aria-hidden="true" />
                  {t("重连", "Retry")}
                </button>
              )}
            </div>
          )}
          {snapshotBannerError && (
            <NoticeBanner tone="fail" className="shrink-0 rounded-none border-x-0 border-t-0">
              {snapshotBannerError}
            </NoticeBanner>
          )}

          <div ref={viewportContainerRef} className="relative min-h-0 min-w-0 w-full flex-1 overflow-hidden">
            {showStructuredT3 && t3Projection ? (
              <T3TimelineView
                projection={t3Projection}
                locale={locale}
                optimisticMessage={optimisticMessage}
                showMetaBar={false}
              />
            ) : t3ChatMode && snapshot === null ? (
              <div className="absolute inset-0 overflow-y-auto px-3 py-6 sm:px-6">
                <div className="mx-auto max-w-3xl">
                  <Loading label={t("正在加载对话…", "Loading conversation…")} className="space-y-3 py-2">
                    <Skeleton width="42%" height={36} radius={16} className="ml-auto" />
                    <Skeleton width="88%" height={16} radius={6} />
                    <Skeleton width="76%" height={16} radius={6} />
                    <Skeleton width="64%" height={16} radius={6} />
                  </Loading>
                </div>
              </div>
            ) : (
              <>
                <div
                  data-screen-snapshot=""
                  className="absolute inset-0 min-w-0 w-full overflow-auto scroll-smooth px-2.5 py-2.5 sm:px-4 sm:py-3 font-mono text-[11px] sm:text-[12px] leading-5 text-terminal-foreground"
                >
                  {snapshot === null ? (
                    <Loading label={t("正在连接终端…", "Connecting terminal…")} className="space-y-2 py-2">
                      {Array.from({ length: 12 }, (_, idx) => (
                        <Skeleton key={idx} width={`${60 + ((idx * 17) % 38)}%`} height={14} radius={4} />
                      ))}
                    </Loading>
                  ) : (
                    <SnapshotScreenPre
                      snapshot={snapshot}
                      styledLines={styledLines}
                      fontSize={fitFontSize}
                      locale={locale}
                    />
                  )}
                </div>
                {liveStreamAllowed && (
                  <AgentObserveViewportLayer
                    attachKey={`${activeAddress}:${attachmentId}`}
                    address={activeAddress}
                    attachState={attachState}
                    interactive={interactiveCapable}
                    readOnly={isReadOnly}
                    controllerRef={attachControllerRef}
                    onStateChange={setAttachState}
                    onTerminalExited={() => setRefreshSeq((s) => s + 1)}
                    paneSize={snapshot ? { cols: snapshot.cols, rows: snapshot.rows } : null}
                  />
                )}
              </>
            )}
          </div>

          {isT3Carrier && interactiveCapable && activeAddress && !capabilities.terminalExited && t3Projection && t3Projection.pending_requests.length > 0 && (
            <T3PendingRequestsBar
              requests={t3Projection.pending_requests}
              locale={locale}
              onRespond={handleT3Respond}
              supportsMultiSelectAnswers={multiSelectAnswersSupported}
            />
          )}

          {isT3Carrier && interactiveCapable && activeAddress && !capabilities.terminalExited ? (
            <form
              data-testid="t3-composer"
              onSubmit={(e) => {
                e.preventDefault();
                void handleT3Send();
              }}
              className="shrink-0 px-3 pt-2 pb-[max(0.75rem,env(safe-area-inset-bottom))] sm:px-6"
            >
              <div className="mx-auto w-full max-w-3xl">
                {composerError && (
                  <p className="mb-1.5 px-1 text-micro text-destructive">{composerError}</p>
                )}
                <div className="flex items-end gap-2 rounded-2xl border border-surface-border bg-surface px-3 py-2 shadow-card">
                  <textarea
                    ref={composerRef}
                    value={composerText}
                    onChange={(e) => setComposerText(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                        e.preventDefault();
                        void handleT3Send();
                      }
                    }}
                    rows={1}
                    disabled={composerBusy}
                    placeholder={t(
                      "向 T3 Code 发送消息…",
                      "Message T3 Code…",
                    )}
                    aria-label={t("发送给 T3 Code 线程", "Message T3 Code thread")}
                    className={cx(
                      "max-h-40 min-h-9 min-w-0 flex-1 resize-none overflow-y-auto bg-transparent py-1.5 text-label leading-6 text-foreground placeholder:truncate placeholder:text-faint-foreground focus:outline-none",
                    )}
                  />
                  {showStopButton ? (
                    <button
                      type="button"
                      data-testid="t3-interrupt"
                      disabled={composerBusy}
                      onClick={() => void handleT3Interrupt()}
                      title={t("停止当前运行", "Stop running turn")}
                      aria-label={t("停止", "Stop")}
                      className={cx(
                        "inline-flex size-8 shrink-0 items-center justify-center rounded-full border border-destructive/40 bg-fail-tint text-destructive transition-opacity hover:opacity-90 disabled:opacity-40 max-sm:size-11 pointer-coarse:size-11",
                        FOCUS_RING,
                      )}
                    >
                      <Square size={12} fill="currentColor" aria-hidden="true" />
                    </button>
                  ) : (
                    <button
                      type="submit"
                      data-testid="t3-send"
                      disabled={composerBusy || !composerText.trim()}
                      title={t("发送消息", "Send message")}
                      aria-label={t("发送", "Send")}
                      className={cx(
                        "inline-flex size-8 shrink-0 items-center justify-center rounded-full bg-primary text-primary-foreground transition-opacity hover:opacity-90 disabled:opacity-35 max-sm:size-11 pointer-coarse:size-11",
                        FOCUS_RING,
                      )}
                    >
                      <ArrowUp size={15} strokeWidth={2.25} aria-hidden="true" />
                    </button>
                  )}
                </div>
              </div>
            </form>
          ) : (
            interactiveCapable && liveStreamAllowed && attachState.kind !== "fallback" && (
              <QuickKeyBar
                locale={locale}
                live={interactiveLive}
                controllerRef={attachControllerRef}
                className="hidden pointer-coarse:flex"
              />
            )
          )}
        </div>
      )}
    </>
  );

  if (t3ChatMode) {
    return (
      <main
        data-testid="standalone-terminal-screen"
        className="flex h-dvh w-full flex-col overflow-hidden bg-background text-foreground"
      >
        {content}
      </main>
    );
  }

  return (
    <main
      data-testid="standalone-terminal-screen"
      data-theme="dark"
      className="flex h-dvh w-full flex-col overflow-hidden bg-terminal text-terminal-foreground"
    >
      {content}
    </main>
  );
}
