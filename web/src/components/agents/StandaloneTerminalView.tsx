import { ArrowLeft, MessageSquareText, RefreshCw, Send, Square, SquareTerminal } from "lucide-react";
import { useCallback, useMemo, useRef, useState } from "react";
import {
  diagnoseAttachFailure,
  terminalMachine,
  type AttachConnectionState,
} from "../../agentAttach.ts";
import { parseT3Projection } from "../../agent-runtime/validators.ts";
import {
  validateTerminalAddress,
  visibleAgentsForRole,
  type DiscoveredTerminal,
} from "../../agentRuntime.ts";
import {
  fetchGlobalAgents,
  peekGlobalAgents,
  postAgentInterrupt,
  postAgentRespondRequest,
  postAgentSendText,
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
import { Loading, Skeleton } from "../ui/skeleton";
import {
  DARK_BTN,
  DISCOVERY_POLL_MS,
  MONO_CHAR_ADVANCE_RATIO,
  SNAPSHOT_POLL_LIVE_MS,
  SNAPSHOT_POLL_MS,
  attachModeBadgeLabel,
  fitScreenFontSize,
  formatEngineLabel,
  isObserveOnlyTerminal,
  shouldUseInteractiveAttach,
  stripTerminalMachine,
  terminalSidebarRow,
  terminalStatusPill,
} from "./agentConsoleHelpers";
import { QuickKeyBar } from "./QuickKeyBar";
import { T3PendingRequestsBar, T3TimelineView } from "./T3ThreadPanel";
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

  const activeAddress = useMemo(
    () => (address && validateTerminalAddress(address) ? address : null),
    [address],
  );
  const selectionEpochRef = useRef(0);
  const viewportContainerRef = useRef<HTMLDivElement | null>(null);
  const attachControllerRef = useRef<TerminalInputWriter | null>(null);
  const containerWidthPx = useElementWidth(viewportContainerRef, 28);

  useXtermPreload();

  const snap = useTerminalSnapshot({
    address: activeAddress,
    role,
    serverReadOnlyRefused: false,
    pollMs: attachState.kind === "live" ? SNAPSHOT_POLL_LIVE_MS : SNAPSHOT_POLL_MS,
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
  });

  const prevAddressRef = useRef(activeAddress);
  if (prevAddressRef.current !== activeAddress) {
    prevAddressRef.current = activeAddress;
    selectionEpochRef.current += 1;
    resetAttach();
    snap.selectAddress(activeAddress);
  }

  useVisiblePoll(
    activeAddress !== null,
    DISCOVERY_POLL_MS,
    async (signal) => {
      const res = await fetchGlobalAgents(false, signal);
      if (!signal.aborted && res.ok) {
        setTerminals(visibleAgentsForRole(res.data.agents, role));
      }
    },
    [activeAddress, role, refreshSeq],
  );

  const { activeSnapshot: snapshot, parsedStyledLines: styledLines, capabilities } = snap;
  const selectedSummary = useMemo(
    () => terminals.find((e) => e.address === activeAddress) ?? null,
    [terminals, activeAddress],
  );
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
  const statusPill = selectedSummary ? terminalStatusPill(selectedSummary, locale) : null;
  const isT3Carrier =
    selectedSummary?.labels?.["spawn.carrier"] === "t3_code" || Boolean(snapshot?.t3_json);
  const observeOnlyCarrier =
    isObserveOnlyTerminal(selectedSummary) ||
    (!isT3Carrier && /(^|\/)proc-/.test(activeAddress ?? ""));
  const interactiveCapable = shouldUseInteractiveAttach(!isReadOnly, observeOnlyCarrier);
  const liveStreamAllowed = activeAddress !== null && !observeOnlyCarrier && !capabilities.terminalExited;
  const interactiveLive =
    interactiveCapable &&
    liveStreamAllowed &&
    attachState.kind === "live" &&
    attachState.mode !== "observe";
  const [composerText, setComposerText] = useState("");
  const [composerBusy, setComposerBusy] = useState(false);
  const [composerError, setComposerError] = useState<string | null>(null);
  const [showRawT3, setShowRawT3] = useState(false);
  const t3Projection = useMemo(
    () => (isT3Carrier ? parseT3Projection(snapshot?.t3_json) : null),
    [isT3Carrier, snapshot?.t3_json],
  );
  const showStructuredT3 = isT3Carrier && t3Projection !== null && !showRawT3;
  const effectiveTitle = !selectedSummary && t3Projection?.title ? t3Projection.title : titleLabel;
  const handleT3Respond = useCallback(
    async (payload: {
      request_id: string;
      decision?: string;
      feedback?: string;
      answers?: Record<string, string>;
    }): Promise<string | null> => {
      if (!activeAddress) return t("无效终端地址", "Invalid terminal address");
      const res = await postAgentRespondRequest(activeAddress, payload).catch((err) => ({
        ok: false as const,
        error: { kind: "network" as const, message: err instanceof Error ? err.message : String(err) },
      }));
      if (!res.ok) return res.error.message;
      setRefreshSeq((s) => s + 1);
      return null;
    },
    [activeAddress, t],
  );
  const handleT3Send = useCallback(async () => {
    const text = composerText.trim();
    if (!activeAddress || !text || composerBusy) return;
    setComposerBusy(true);
    setComposerError(null);
    const res = await postAgentSendText(activeAddress, text).catch((err) => ({
      ok: false as const,
      error: { kind: "network" as const, message: err instanceof Error ? err.message : String(err) },
    }));
    setComposerBusy(false);
    if (!res.ok) {
      setComposerError(res.error.message);
      return;
    }
    setComposerText("");
    setRefreshSeq((s) => s + 1);
  }, [activeAddress, composerBusy, composerText]);
  const handleT3Interrupt = useCallback(async () => {
    if (!activeAddress || composerBusy) return;
    setComposerBusy(true);
    setComposerError(null);
    const res = await postAgentInterrupt(activeAddress).catch((err) => ({
      ok: false as const,
      error: { kind: "network" as const, message: err instanceof Error ? err.message : String(err) },
    }));
    setComposerBusy(false);
    if (!res.ok) {
      setComposerError(res.error.message);
      return;
    }
    setRefreshSeq((s) => s + 1);
  }, [activeAddress, composerBusy]);
  const fitFontSize =
    containerWidthPx > 0 && snapshot
      ? fitScreenFontSize(containerWidthPx, snapshot.cols, MONO_CHAR_ADVANCE_RATIO)
      : 12;

  const diagnostic =
    liveStreamAllowed && attachState.kind === "fallback"
      ? diagnoseAttachFailure(attachState, activeAddress, locale)
      : null;
  const snapshotBannerError =
    snap.snapshotState.kind === "error" && snap.snapshotState.address === activeAddress
      ? t(
          "终端快照读取失败，请检查控制面与节点连通性",
          "Snapshot fetch failed; check control-plane & node connectivity",
        )
      : null;
  const [streamZh, streamEn] = capabilities.terminalExited
    ? ["已退出", "Exited"]
    : observeOnlyCarrier
      ? ["只读快照", "Snapshot"]
      : showStructuredT3
        ? ["实时对话", "Live Chat"]
        : STREAM_LABELS[attachState.kind];
  const canRetryFallback =
    liveStreamAllowed && attachState.kind === "fallback" && attachState.canRetry;
  const canReconnect =
    liveStreamAllowed &&
    attachState.kind !== "connecting" &&
    (attachState.kind !== "fallback" || attachState.canRetry);

  return (
    <main
      data-testid="standalone-terminal-screen"
      data-theme="dark"
      className="flex h-dvh w-full flex-col overflow-hidden bg-terminal text-terminal-foreground"
    >
      <header className="flex h-11 shrink-0 items-center gap-2 border-b border-white/10 bg-black/25 px-3 sm:px-4">
        <button
          type="button"
          data-back-to-swarm=""
          data-mobile-back=""
          onClick={onBackToConsole}
          className={cx(DARK_BTN, "shrink-0")}
        >
          <ArrowLeft size={13} aria-hidden="true" />
          <span>{t("返回", "Back")}</span>
        </button>

        {activeAddress ? (
          <div
            className="flex min-w-0 flex-1 items-center gap-1.5 text-caption"
            title={activeAddress}
          >
            <SquareTerminal size={13} aria-hidden="true" className="shrink-0 text-muted-foreground" />
            <span className="shrink-0 font-semibold text-info">{machine}</span>
            <span className="shrink-0 text-faint-foreground">·</span>
            <span className="min-w-0 truncate font-medium text-foreground">{effectiveTitle}</span>
            {engineLabel && engineLabel.toLowerCase() !== effectiveTitle.toLowerCase() && (
              <span className="hidden shrink-0 rounded bg-white/[0.08] px-1.5 py-px text-[10px] font-medium text-muted-foreground ring-1 ring-inset ring-white/10 sm:inline">
                {engineLabel}
              </span>
            )}
          </div>
        ) : (
          <div className="min-w-0 flex-1 text-caption text-muted-foreground">
            {t("独立终端", "Terminal")}
          </div>
        )}

        <div className="ml-auto flex shrink-0 items-center gap-1.5">
          {activeAddress && (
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
          )}
          {statusPill && !capabilities.terminalExited && statusPill.label !== t("未知", "Unknown") && (
            <span className="hidden sm:inline-flex">
              <Badge tone={statusPill.tone} dot live={statusPill.live} size="sm">
                {statusPill.label}
              </Badge>
            </span>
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
              title={showRawT3 ? t("切换到结构化对话视图", "Switch to conversation view") : t("切换到原始终端视图", "Switch to raw terminal view")}
              className={DARK_BTN}
            >
              {showRawT3 ? <MessageSquareText size={12} aria-hidden="true" /> : <SquareTerminal size={12} aria-hidden="true" />}
              <span className="hidden sm:inline">{showRawT3 ? t("对话", "Chat") : t("终端", "Raw")}</span>
            </button>
          )}
          {canReconnect && !showStructuredT3 && (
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
          <button type="button" onClick={onBackToConsole} className={DARK_BTN}>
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
              <T3TimelineView projection={t3Projection} locale={locale} />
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
            />
          )}

          {isT3Carrier && interactiveCapable && activeAddress && !capabilities.terminalExited ? (
            <form
              data-testid="t3-composer"
              onSubmit={(e) => {
                e.preventDefault();
                void handleT3Send();
              }}
              className="shrink-0 border-t border-white/10 bg-black/35 px-3 py-2 sm:px-4"
            >
              {composerError && (
                <p className="mb-1.5 text-micro text-destructive">{composerError}</p>
              )}
              <div className="flex items-end gap-2">
                <textarea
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
                    "向 T3 Code 线程发送指令或回复…（Enter 发送，Shift+Enter 换行）",
                    "Send a message or reply to this T3 Code thread… (Enter to send)",
                  )}
                  aria-label={t("发送给 T3 Code 线程", "Message T3 Code thread")}
                  className={cx(
                    "min-h-10 max-h-32 min-w-0 flex-1 resize-y rounded-md border border-white/15 bg-black/40 px-3 py-2 text-caption text-foreground placeholder:text-faint-foreground",
                    FOCUS_RING,
                  )}
                />
                <button
                  type="button"
                  data-testid="t3-interrupt"
                  disabled={composerBusy}
                  onClick={() => void handleT3Interrupt()}
                  title={t("中断当前运行", "Stop running turn")}
                  aria-label={t("停止", "Stop")}
                  className={cx(
                    "inline-flex h-10 shrink-0 items-center gap-1.5 rounded-md border border-destructive/40 bg-destructive/15 px-3 text-caption font-medium text-destructive hover:bg-destructive/25 disabled:opacity-40",
                    FOCUS_RING,
                  )}
                >
                  <Square size={12} aria-hidden="true" />
                  <span className="hidden sm:inline">{t("停止", "Stop")}</span>
                </button>
                <button
                  type="submit"
                  data-testid="t3-send"
                  disabled={composerBusy || !composerText.trim()}
                  className={cx(
                    "inline-flex h-10 shrink-0 items-center gap-1.5 rounded-md bg-primary px-3.5 text-caption font-medium text-primary-foreground hover:opacity-90 disabled:opacity-40",
                    FOCUS_RING,
                  )}
                >
                  <Send size={13} aria-hidden="true" />
                  <span>{t("发送", "Send")}</span>
                </button>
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
    </main>
  );
}
