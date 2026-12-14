import { Clock, ExternalLink, RefreshCw, SquareTerminal } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  choiceClickChords,
  describeFusedEvent,
  formatRssKib,
  type ActionCapabilities,
  type AgentEventsViewData,
  type DiscoveredTerminal,
  type SnapshotLoadState,
  type StyledSpan,
  type TuiChoice,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import {
  ATTACH_MAX_ATTEMPTS,
  diagnoseAttachFailure,
  effectiveAttachState,
  sanitizeAttachDetail,
  terminalMachine,
  type AttachConnectionState,
  type AttachReason,
} from "../../agentAttach.ts";
import type { TerminalInputWriter } from "../../terminalInput.ts";
import { hashFor } from "../../navigation.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import {
  DARK_TOOLBAR_BUTTON,
  DARK_TOOLBAR_HEIGHT,
  MONO_CHAR_ADVANCE_RATIO,
  fitScreenFontSize,
  isObserveOnlyTerminal,
  isScrolledNearBottom,
  isSnapshotVisuallyBlank,
  measureCharAdvanceRatio,
  measureContentWidthPx,
  shouldUseInteractiveAttach,
  spanClassName,
  terminalInputMode,
  type AgentStatusPill,
  type TerminalInputMode,
} from "./agentConsoleHelpers";
import { AgentObserveViewport } from "./AgentObserveViewport";
import { QuickKeyBar } from "./QuickKeyBar";

const CONNECTING_STATE: AttachConnectionState = {
  kind: "connecting",
  reason: "connecting",
  canRetry: false,
  attempt: 1,
  maxAttempts: ATTACH_MAX_ATTEMPTS,
};

function attachBadgeLabel(state: AttachConnectionState, locale: Locale): string {
  if (state.kind === "idle") return tr(locale, "未连接", "Idle");
  if (state.kind === "connecting") return tr(locale, "连接中", "Connecting");
  if (state.kind === "live") return tr(locale, "实时", "Live");
  if (state.kind === "reconnecting")
    return tr(
      locale,
      `重连 ${state.attempt}/${state.maxAttempts}`,
      `Reconnect ${state.attempt}/${state.maxAttempts}`,
    );
  return tr(locale, "实时不可用", "Live unavailable");
}

const FALLBACK_TITLES: Partial<Record<AttachReason, [string, string]>> = {
  terminal_exited: [
    "终端进程已退出，已保留快照画面",
    "The terminal process exited; the snapshot is kept",
  ],
  policy_closed: ["实时连接被策略关闭", "The live connection was closed by policy"],
  protocol_error: ["实时协议校验失败", "Live protocol verification failed"],
  ticket_unauthorized: [
    "登录已失效，请重新登录后再看实时屏幕",
    "Session expired — sign in again to watch the live screen",
  ],
  ticket_forbidden: [
    "无权查看此终端的实时屏幕（403）",
    "Not allowed to watch this terminal's live screen (403)",
  ],
  ticket_not_found: [
    "终端不存在或已移除（404）",
    "The terminal does not exist or was removed (404)",
  ],
  ticket_rate_limited: [
    "连接过于频繁，请稍后重试（429）",
    "Too many connections — please retry shortly (429)",
  ],
  ticket_unavailable: [
    "实时服务暂不可用（503）",
    "The live service is temporarily unavailable (503)",
  ],
  ticket_server_error: ["实时服务出错（5xx）", "The live service returned an error (5xx)"],
  ticket_bad_request: ["终端地址无效（400）", "Invalid terminal address (400)"],
  retries_exhausted: ["多次自动重连均失败", "Automatic reconnect failed after several attempts"],
  network_error: ["网络连接失败", "Network connection failed"],
  drain: ["实时连接中断", "The live connection was interrupted"],
  service_restart: ["实时连接中断", "The live connection was interrupted"],
  bad_gateway: ["实时连接中断", "The live connection was interrupted"],
  internal_error: ["实时连接中断", "The live connection was interrupted"],
  going_away: ["实时连接中断", "The live connection was interrupted"],
  abnormal_closure: ["实时连接中断", "The live connection was interrupted"],
};

const attachFallbackTitle = (reason: AttachReason, locale: Locale): string => {
  const pair = FALLBACK_TITLES[reason];
  return pair
    ? tr(locale, pair[0], pair[1])
    : tr(locale, "实时屏幕不可用", "The live screen is unavailable");
};

export interface AgentScreenPanelProps {
  selectedAddress: string;
  selectedSummary: DiscoveredTerminal | null;
  scopedSnapshotState: SnapshotLoadState;
  activeSnapshot: TuiSnapshot | null;
  parsedStyledLines: StyledSpan[][] | null;
  status: AgentStatusPill | null;
  isReadOnly: boolean;
  capabilities: ActionCapabilities;
  actionSubmitting: boolean;
  onChoiceClick: (choice: TuiChoice) => void;
  observeVisible: boolean;
  onAttachLiveChange?: (live: boolean) => void;
  onAttachTerminalExited?: () => void;
  onInputModeChange?: (mode: TerminalInputMode) => void;
  eventsData?: AgentEventsViewData | null;
  locale: Locale;
}

export function AgentScreenPanel({
  selectedAddress,
  selectedSummary,
  scopedSnapshotState,
  activeSnapshot,
  parsedStyledLines,
  status,
  isReadOnly,
  capabilities,
  actionSubmitting,
  onChoiceClick,
  observeVisible,
  onAttachLiveChange,
  onAttachTerminalExited,
  onInputModeChange,
  eventsData = null,
  locale,
}: AgentScreenPanelProps) {
  const machine = terminalMachine(selectedAddress);
  const standaloneHref = hashFor({ view: "terminal", detail: selectedAddress });
  const viewportNodeRef = useRef<HTMLDivElement | null>(null);
  const attachControllerRef = useRef<TerminalInputWriter | null>(null);

  const [attachScope, setAttachScope] = useState({ address: selectedAddress, generation: 0 });
  const [attachState, setAttachState] = useState<AttachConnectionState>(CONNECTING_STATE);
  const [preferRawPty, setPreferRawPty] = useState(false);

  const prevAddressRef = useRef(selectedAddress);
  if (prevAddressRef.current !== selectedAddress) {
    prevAddressRef.current = selectedAddress;
    if (preferRawPty) setPreferRawPty(false);
    setAttachScope((s) => ({ address: selectedAddress, generation: s.generation + 1 }));
    setAttachState(CONNECTING_STATE);
  }

  const blankPty = isSnapshotVisuallyBlank(activeSnapshot);
  const hasStructuredActivity =
    (eventsData?.events.length ?? 0) > 0 || Boolean(selectedSummary?.labels?.["spawn_job_id"]);
  const showActivityView = blankPty && hasStructuredActivity && !preferRawPty;
  const xtermGateOpen = !capabilities.terminalExited && observeVisible && !showActivityView;
  const prevGateRef = useRef(xtermGateOpen);
  if (prevGateRef.current !== xtermGateOpen) {
    prevGateRef.current = xtermGateOpen;
    setAttachState(CONNECTING_STATE);
    setAttachScope((s) => ({ address: selectedAddress, generation: s.generation + 1 }));
  }
  const handleAttachRetry = useCallback(() => {
    setAttachState(CONNECTING_STATE);
    setAttachScope((s) => ({ ...s, generation: s.generation + 1 }));
  }, []);

  const effectiveAttach = effectiveAttachState({
    scopeAddress: attachScope.address,
    selectedAddress,
    observeVisible,
    state: attachState,
  });
  const effectiveLive = xtermGateOpen && effectiveAttach.kind === "live";
  useEffect(() => {
    onAttachLiveChange?.(effectiveLive);
  }, [effectiveLive, onAttachLiveChange]);

  const interactiveAttach =
    !capabilities.terminalExited &&
    shouldUseInteractiveAttach(!isReadOnly, isObserveOnlyTerminal(selectedSummary));
  const inputMode = terminalInputMode({
    closed: capabilities.terminalExited,
    liveAddress: xtermGateOpen ? selectedAddress : null,
    interactiveAttach,
    attachState:
      effectiveAttach.kind === "live" && effectiveAttach.mode === "observe"
        ? "fallback"
        : effectiveAttach.kind,
  });
  useLayoutEffect(() => {
    onInputModeChange?.(inputMode);
  }, [inputMode.kind, onInputModeChange]);

  const [viewportWidthPx, setViewportWidthPx] = useState<number | null>(null);
  const charRatioRef = useRef(MONO_CHAR_ADVANCE_RATIO);
  const pinnedToBottomRef = useRef(true);
  const stickToBottom = useCallback(() => {
    const node = viewportNodeRef.current;
    if (node && pinnedToBottomRef.current) node.scrollTop = node.scrollHeight;
  }, []);

  useEffect(() => {
    const node = viewportNodeRef.current;
    if (!node) return;
    const measure = () => {
      const w = measureContentWidthPx(node, 28);
      if (w !== null) setViewportWidthPx(w);
      charRatioRef.current = measureCharAdvanceRatio();
      stickToBottom();
    };
    measure();
    if (typeof ResizeObserver !== "undefined") {
      const obs = new ResizeObserver(measure);
      obs.observe(node);
      return () => obs.disconnect();
    }
    window.addEventListener("resize", measure);
    return () => window.removeEventListener("resize", measure);
  }, [stickToBottom]);

  const fitFontSize =
    viewportWidthPx !== null && activeSnapshot
      ? fitScreenFontSize(viewportWidthPx, activeSnapshot.cols, charRatioRef.current)
      : 12;
  useLayoutEffect(() => {
    pinnedToBottomRef.current = true;
  }, [selectedAddress]);
  useLayoutEffect(stickToBottom, [
    stickToBottom,
    selectedAddress,
    activeSnapshot,
    parsedStyledLines,
    fitFontSize,
  ]);

  const safeDetail = sanitizeAttachDetail(effectiveAttach.reason, effectiveAttach.detail);
  const diagnostic =
    xtermGateOpen && effectiveAttach.kind === "fallback"
      ? diagnoseAttachFailure(effectiveAttach, selectedAddress, locale)
      : null;

  return (
    <>
      <Card>
        <header className="flex min-h-10 flex-wrap items-center justify-between gap-x-3 gap-y-1.5 px-3.5 py-2">
          <div className="flex min-w-0 max-w-full flex-wrap items-center gap-2">
            <SquareTerminal size={14} className="shrink-0 text-faint-foreground" />
            <h2 className="min-w-0 truncate font-mono text-label font-semibold text-foreground">
              {selectedAddress}
            </h2>
            {machine && (
              <Badge tone="info" className="shrink-0">
                {machine}
              </Badge>
            )}
            {selectedSummary?.origin.kind === "spawn_managed" ? (
              <Badge tone="purple" className="max-w-full shrink-0">
                Spawn · {selectedSummary.origin.terminal_name}
              </Badge>
            ) : selectedSummary?.origin.kind === "external" ? (
              <Badge tone="neutral" className="shrink-0">
                {tr(locale, "外部", "External")}
              </Badge>
            ) : null}
            {status && (
              <Badge
                tone={status.tone}
                size="md"
                dot
                live={status.live}
                title={status.detail ?? undefined}
                className="shrink-0"
              >
                {status.label}
              </Badge>
            )}
          </div>
          {activeSnapshot ? (
            <div className="tnum flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5 font-mono text-micro text-muted-foreground">
              {activeSnapshot.agent && (
                <>
                  <span>{activeSnapshot.agent}</span>
                  <span aria-hidden="true" className="text-faint-foreground">
                    ·
                  </span>
                </>
              )}
              <span>
                {activeSnapshot.cols}×{activeSnapshot.rows}
              </span>
              {selectedSummary && (
                <>
                  <span aria-hidden="true" className="text-faint-foreground">
                    ·
                  </span>
                  <span>T{selectedSummary.turn}</span>
                </>
              )}
            </div>
          ) : (
            <span className="text-caption text-muted-foreground">
              {tr(locale, "加载中…", "Loading…")}
            </span>
          )}
        </header>
        {scopedSnapshotState.kind === "error" && (
          <div className="border-t border-surface-border bg-fail-tint px-4 py-2 text-caption text-destructive">
            {scopedSnapshotState.message}
          </div>
        )}
      </Card>

      <section
        data-theme="dark"
        aria-label={tr(locale, "终端实时屏幕", "Live terminal screen")}
        data-input-mode={inputMode.kind}
        className={cx(
          "flex flex-1 flex-col overflow-hidden rounded-card border border-surface-border bg-terminal shadow-card",
          inputMode.kind === "fallback"
            ? "min-h-[260px] md:min-h-[320px]"
            : "min-h-[max(320px,60dvh)]",
        )}
      >
        <header className="flex shrink-0 flex-wrap items-center justify-between gap-x-3 gap-y-2 border-b border-white/[0.08] bg-white/[0.02] px-3 py-2 text-[11px]">
          <div className="flex min-w-0 flex-wrap items-center gap-1.5 sm:gap-2">
            <span
              className={cx(
                "inline-flex items-center text-xs font-medium text-foreground",
                DARK_TOOLBAR_HEIGHT,
              )}
            >
              {tr(locale, "屏幕", "Screen")}
            </span>
            {showActivityView ? (
              <span className="agent-observe-badge" data-activity-live-badge="">
                <span className="agent-observe-dot" data-attach-dot="live" aria-hidden="true" />
                {tr(locale, "活动实时", "Live activity")}
              </span>
            ) : xtermGateOpen ? (
              <span
                className="agent-observe-badge"
                data-attach-state={effectiveAttach.kind}
                data-attach-reason={effectiveAttach.reason}
                title={safeDetail ?? undefined}
              >
                <span
                  className="agent-observe-dot"
                  data-attach-dot={effectiveAttach.kind}
                  aria-hidden="true"
                />
                {attachBadgeLabel(effectiveAttach, locale)}
              </span>
            ) : null}
            {activeSnapshot?.fidelity.fidelity === "plain_text_only" && (
              <span
                className={cx(
                  "inline-flex items-center rounded-md border border-warning/40 bg-wait-tint/40 px-2 font-mono text-[11px] leading-none whitespace-nowrap text-warning",
                  DARK_TOOLBAR_HEIGHT,
                )}
                title={tr(
                  locale,
                  "此终端只提供纯文本画面，看不到当前选中项：需要画面校验的按键已停用。",
                  "This terminal only gives a plain-text screen, so the selection is not visible: keys that need a screen check are off.",
                )}
              >
                {tr(locale, "纯文本画面", "Plain-text screen")}
              </span>
            )}
          </div>
          <div
            data-screen-toolbar-actions=""
            className="flex min-w-0 max-w-full flex-wrap items-center gap-1.5 sm:gap-2"
          >
            {blankPty && hasStructuredActivity && (
              <button
                type="button"
                data-toggle-raw-pty=""
                onClick={() => setPreferRawPty((v) => !v)}
                className={cx(
                  DARK_TOOLBAR_BUTTON,
                  "border-white/[0.14] bg-white/[0.05] text-foreground hover:bg-white/[0.1]",
                  FOCUS_RING,
                )}
              >
                {showActivityView
                  ? tr(locale, "原始 PTY", "Raw PTY")
                  : tr(locale, "活动流", "Activity")}
              </button>
            )}
            {xtermGateOpen && effectiveAttach.kind === "fallback" && effectiveAttach.canRetry && (
              <button
                type="button"
                data-attach-retry
                onClick={handleAttachRetry}
                title={tr(
                  locale,
                  "重新连接实时屏幕（使用新票据）",
                  "Reconnect the live screen with a fresh ticket",
                )}
                className={cx(
                  DARK_TOOLBAR_BUTTON,
                  "border-white/[0.14] bg-white/[0.05] text-foreground hover:bg-white/[0.1]",
                  FOCUS_RING,
                )}
              >
                <RefreshCw size={12} aria-hidden="true" />
                {tr(locale, "重连", "Retry")}
              </button>
            )}
            <div
              data-standalone-split=""
              className={cx(
                "inline-flex items-stretch overflow-hidden rounded-md border border-white/15 bg-white/[0.06] divide-x divide-white/15 font-mono text-[11px]",
                DARK_TOOLBAR_HEIGHT,
              )}
            >
              <a
                href={standaloneHref}
                data-open-standalone-terminal=""
                title={tr(locale, "全屏独立界面打开终端", "Open full-viewport standalone terminal")}
                className={cx(
                  "inline-flex items-center gap-1.5 px-2 leading-none whitespace-nowrap text-foreground/90 transition-colors hover:bg-white/[0.1] hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                <SquareTerminal size={12} aria-hidden="true" />
                <span>{tr(locale, "独立界面", "Standalone")}</span>
              </a>
              <a
                href={standaloneHref}
                target="_blank"
                rel="noopener noreferrer"
                data-open-terminal-tab=""
                aria-label={tr(locale, "在新浏览器标签页打开终端", "Open terminal in a new tab")}
                title={tr(locale, "在新浏览器标签页打开终端", "Open terminal in a new tab")}
                className={cx(
                  "inline-flex items-center justify-center px-1.5 leading-none whitespace-nowrap text-muted-foreground transition-colors hover:bg-white/[0.1] hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                <ExternalLink size={12} aria-hidden="true" />
              </a>
            </div>
            {(!xtermGateOpen || effectiveAttach.kind === "fallback") &&
              scopedSnapshotState.kind === "ready" && (
                <span
                  data-snapshot-age=""
                  className={cx(
                    "inline-flex items-center gap-1 px-1 font-mono text-[11px] leading-none whitespace-nowrap text-faint-foreground",
                    DARK_TOOLBAR_HEIGHT,
                  )}
                >
                  <Clock size={11} aria-hidden="true" />
                  {relativeTime(scopedSnapshotState.capturedAtMs, locale)}
                </span>
              )}
          </div>
        </header>

        {xtermGateOpen && effectiveAttach.kind !== "live" && (
          <div
            className="agent-observe-notice"
            data-attach-fallback=""
            data-attach-notice={effectiveAttach.kind}
            data-attach-state={effectiveAttach.kind}
            data-attach-reason={effectiveAttach.reason}
            role={effectiveAttach.kind === "fallback" ? "alert" : undefined}
            aria-live={effectiveAttach.kind === "fallback" ? undefined : "polite"}
          >
            <span
              className="agent-observe-notice-dot"
              data-attach-dot={effectiveAttach.kind}
              aria-hidden="true"
            />
            <span className="agent-observe-notice-text">
              <span>
                {effectiveAttach.kind === "connecting"
                  ? tr(locale, "正在连接实时屏幕…", "Connecting to live screen…")
                  : effectiveAttach.kind === "reconnecting"
                    ? tr(
                        locale,
                        `实时连接中断，正在重连（第 ${effectiveAttach.attempt} 次）…`,
                        `Live connection dropped; reconnecting (attempt ${effectiveAttach.attempt})…`,
                      )
                    : attachFallbackTitle(effectiveAttach.reason, locale)}
              </span>
              {safeDetail && (
                <span className="agent-observe-notice-detail" title={safeDetail}>
                  {safeDetail}
                </span>
              )}
              {diagnostic && (
                <span className="mt-0.5 block text-[11px] text-muted-foreground">
                  {diagnostic.hint}
                </span>
              )}
            </span>
            {(effectiveAttach.kind === "fallback" || effectiveAttach.kind === "reconnecting") &&
              effectiveAttach.canRetry && (
                <button
                  type="button"
                  data-attach-fallback-retry
                  onClick={handleAttachRetry}
                  className={cx("agent-observe-notice-retry", FOCUS_RING)}
                >
                  <RefreshCw size={12} />
                  {tr(locale, "重连", "Retry")}
                </button>
              )}
          </div>
        )}

        <div className="relative min-h-[200px] flex-1 md:min-h-[240px]">
          <div
            ref={viewportNodeRef}
            data-screen-snapshot=""
            role="group"
            aria-label={tr(locale, "终端屏幕", "Terminal screen")}
            onScroll={(e) => {
              pinnedToBottomRef.current = isScrolledNearBottom(e.currentTarget);
            }}
            className="absolute inset-0 overflow-auto px-3.5 py-3 font-mono text-[12px] leading-5 text-terminal-foreground outline-none"
          >
            {showActivityView ? (
              (() => {
                const jobId = selectedSummary?.labels?.["spawn_job_id"] ?? null;
                const agentName = activeSnapshot?.agent ?? selectedSummary?.agent ?? null;
                const tree = eventsData?.process_tree ?? null;
                const rssKib =
                  tree?.total_rss_kib ?? selectedSummary?.telemetry?.total_rss_kib ?? null;
                const summary = eventsData?.summary ?? null;
                const inFlight = summary?.in_flight_tools ?? [];
                const leaf =
                  tree?.active_leaf_command ?? selectedSummary?.telemetry?.active_command ?? null;
                const events = eventsData?.events ?? [];
                return (
                  <div data-activity-screen="" className="flex flex-col gap-2.5">
                    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 rounded-md border border-white/[0.08] bg-white/[0.03] px-3 py-2 text-[11px] text-muted-foreground">
                      {jobId && <span className="font-semibold text-foreground">{jobId}</span>}
                      {agentName && <span className="text-info">{agentName}</span>}
                      {inFlight.length > 0 ? (
                        <span className="truncate text-success">
                          {inFlight[0].tool_name}
                          {inFlight.length > 1 ? ` +${inFlight.length - 1}` : ""}
                        </span>
                      ) : leaf ? (
                        <span className="truncate text-foreground">{leaf}</span>
                      ) : null}
                      {summary && (
                        <span className="tnum">
                          T{summary.turn_count} · {tr(locale, "工具", "tools")}{" "}
                          {summary.tool_call_count}
                        </span>
                      )}
                      {rssKib !== null && <span className="tnum">RSS {formatRssKib(rssKib)}</span>}
                      {selectedSummary?.cwd && (
                        <span
                          className="min-w-0 truncate text-faint-foreground"
                          title={selectedSummary.cwd}
                        >
                          {selectedSummary.cwd}
                        </span>
                      )}
                    </div>
                    {events.length === 0 ? (
                      <div className="rounded-md border border-white/[0.08] bg-white/[0.02] px-3 py-4 text-center text-caption text-muted-foreground">
                        {tr(
                          locale,
                          "PTY 当前无画面输出，正在等待实时活动事件…",
                          "PTY has no visible output yet; waiting for live activity events…",
                        )}
                      </div>
                    ) : (
                      <ul className="space-y-1.5">
                        {[...events].reverse().map((ev) => {
                          const v = describeFusedEvent(ev, locale);
                          return (
                            <li
                              key={ev.canonical_key}
                              className="flex min-w-0 items-start gap-2 rounded-md border border-white/[0.06] bg-white/[0.03] px-2.5 py-1.5"
                            >
                              <Badge tone={v.tone} className="shrink-0">
                                {v.badge}
                              </Badge>
                              <div className="min-w-0 flex-1 space-y-0.5">
                                <div className="break-words text-terminal-foreground">{v.text}</div>
                                {v.detail && (
                                  <div className="truncate text-[11px] text-faint-foreground">
                                    {v.detail}
                                  </div>
                                )}
                              </div>
                              {ev.timestamp_ms !== null && (
                                <span className="shrink-0 text-[11px] text-faint-foreground">
                                  {relativeTime(ev.timestamp_ms, locale)}
                                </span>
                              )}
                            </li>
                          );
                        })}
                      </ul>
                    )}
                  </div>
                );
              })()
            ) : activeSnapshot === null ? (
              <div className="grid h-36 place-items-center text-caption text-faint-foreground">
                {tr(locale, "正在获取屏幕…", "Loading screen…")}
              </div>
            ) : parsedStyledLines !== null ? (
              <pre className="whitespace-pre font-[inherit]" style={{ fontSize: fitFontSize }}>
                {parsedStyledLines.length === 0 ? (
                  <span className="text-faint-foreground">
                    {tr(locale, "（空屏幕）", "(empty screen)")}
                  </span>
                ) : (
                  parsedStyledLines.map((spans, i) => (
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
                )}
              </pre>
            ) : (
              <pre className="whitespace-pre font-[inherit]" style={{ fontSize: fitFontSize }}>
                {activeSnapshot.plain_lines.length === 0
                  ? " "
                  : activeSnapshot.plain_lines.map((l, i) => (
                      <div key={i} className="min-h-5">
                        {l || " "}
                      </div>
                    ))}
              </pre>
            )}
          </div>

          {xtermGateOpen &&
            (effectiveAttach.kind === "connecting" ||
              effectiveAttach.kind === "live" ||
              effectiveAttach.kind === "reconnecting") && (
              <div
                className="agent-observe-layer"
                data-observe-layer={effectiveAttach.kind}
                data-attach-state={effectiveAttach.kind}
                data-attach-reason={effectiveAttach.reason}
              >
                <AgentObserveViewport
                  key={`${attachScope.address}:${attachScope.generation}`}
                  address={attachScope.address}
                  interactive={interactiveAttach}
                  controllerRef={attachControllerRef}
                  onStateChange={setAttachState}
                  onTerminalExited={onAttachTerminalExited}
                />
              </div>
            )}
        </div>

        {xtermGateOpen &&
          interactiveAttach &&
          effectiveAttach.kind !== "fallback" &&
          (effectiveAttach.kind !== "live" || effectiveAttach.mode !== "observe") && (
            <QuickKeyBar
              locale={locale}
              live={effectiveAttach.kind === "live" && effectiveAttach.mode === "interactive"}
              controllerRef={attachControllerRef}
            />
          )}

        {activeSnapshot && activeSnapshot.choices.length > 0 && (
          <div className="shrink-0 border-t border-white/[0.08] bg-white/[0.03] px-3.5 py-2">
            <div className="mb-1 text-micro font-medium text-muted-foreground">
              {tr(locale, "可选项", "Choices")}
            </div>
            <div className="flex flex-wrap gap-1.5">
              {activeSnapshot.choices.map((choice) => {
                const chords = choiceClickChords(activeSnapshot, choice);
                const disabledReason = isReadOnly
                  ? tr(locale, "只读会话不能发送按键", "Keys cannot be sent in a read-only session")
                  : actionSubmitting
                    ? tr(
                        locale,
                        "上一个动作仍在送达，请稍候",
                        "The previous action is still being delivered",
                      )
                    : !capabilities.guarded.allowed
                      ? capabilities.guarded.message
                      : chords === null
                        ? tr(
                            locale,
                            "无法从当前选中项推算方向键序列，请直接在终端内操作",
                            "Cannot derive arrow chords from the current selection; interact directly in the terminal",
                          )
                        : null;
                return (
                  <button
                    key={`${choice.line_index}:${choice.label}`}
                    type="button"
                    data-choice-index={choice.index ?? ""}
                    aria-label={choice.label}
                    disabled={disabledReason !== null}
                    title={disabledReason ?? undefined}
                    onClick={() => onChoiceClick(choice)}
                    className={cx(
                      "inline-flex items-center gap-1.5 rounded border px-2 py-0.5 font-mono text-micro transition-colors disabled:cursor-not-allowed disabled:opacity-50",
                      choice.selected
                        ? "border-info bg-info-tint font-semibold text-info"
                        : "border-white/15 text-muted-foreground hover:border-info/60 hover:text-foreground",
                      FOCUS_RING,
                    )}
                  >
                    {choice.selected && <span aria-hidden="true">❯</span>}
                    {choice.index !== null && <span aria-hidden="true">[{choice.index}]</span>}
                    <span>{choice.label}</span>
                  </button>
                );
              })}
            </div>
          </div>
        )}
      </section>
    </>
  );
}
