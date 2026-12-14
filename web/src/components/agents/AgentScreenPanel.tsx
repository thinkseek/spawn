import { Clock, ExternalLink, RefreshCw, SquareTerminal } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  choiceClickChords,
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
  diagnoseAttachFailure,
  effectiveAttachState,
  sanitizeAttachDetail,
  terminalMachine,
  type AttachConnectionState,
} from "../../agentAttach.ts";
import { useElementWidth } from "../../hooks/useCommon";
import type { TerminalInputWriter } from "../../terminalInput.ts";
import { hashFor } from "../../navigation.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, cx, tr, trKey } from "../ui";
import { Badge } from "../ui/badge";
import {
  DARK_BTN,
  DARK_TOOLBAR_HEIGHT,
  MONO_CHAR_ADVANCE_RATIO,
  fitScreenFontSize,
  isObserveOnlyTerminal,
  isScrolledNearBottom,
  isSnapshotVisuallyBlank,
  measureCharAdvanceRatio,
  shouldUseInteractiveAttach,
  terminalInputMode,
  terminalSizeLabel,
  type AgentStatusPill,
  type TerminalInputMode,
} from "./agentConsoleHelpers";
import { QuickKeyBar } from "./QuickKeyBar";
import {
  FusedEventsList,
  INITIAL_CONNECTING_STATE,
  AgentObserveViewportLayer,
  SnapshotScreenPre,
} from "./terminalPrimitives";

const ATTACH_LABELS: Record<Exclude<AttachConnectionState["kind"], "reconnecting">, [string, string]> = {
  idle: ["未连接", "Idle"],
  connecting: ["连接中", "Connecting"],
  live: ["实时", "Live"],
  fallback: ["实时不可用", "Live unavailable"],
};

const attachBadgeLabel = (state: AttachConnectionState, locale: Locale): string =>
  state.kind === "reconnecting"
    ? tr(locale, `重连 ${state.attempt}/${state.maxAttempts}`, `Reconnect ${state.attempt}/${state.maxAttempts}`)
    : trKey(locale, ATTACH_LABELS, state.kind);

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

export function AgentScreenPanel(p: AgentScreenPanelProps) {
  const { selectedAddress, selectedSummary, scopedSnapshotState, activeSnapshot, parsedStyledLines, capabilities, locale } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const machine = terminalMachine(selectedAddress);
  const standaloneHref = hashFor({ view: "terminal", detail: selectedAddress });
  const viewportNodeRef = useRef<HTMLDivElement | null>(null);
  const attachControllerRef = useRef<TerminalInputWriter | null>(null);

  const [attachScope, setAttachScope] = useState({ address: selectedAddress, generation: 0 });
  const [attachState, setAttachState] = useState<AttachConnectionState>(INITIAL_CONNECTING_STATE);
  const [preferRawPty, setPreferRawPty] = useState(false);

  const resetAttach = useCallback((addr = selectedAddress) => {
    setAttachState(INITIAL_CONNECTING_STATE);
    setAttachScope((s) => ({ address: addr, generation: s.generation + 1 }));
  }, [selectedAddress]);

  const prevAddressRef = useRef(selectedAddress);
  if (prevAddressRef.current !== selectedAddress) {
    prevAddressRef.current = selectedAddress;
    if (preferRawPty) setPreferRawPty(false);
    resetAttach(selectedAddress);
  }

  const blankPty = isSnapshotVisuallyBlank(activeSnapshot);
  const hasStructuredActivity =
    (p.eventsData?.events.length ?? 0) > 0 || Boolean(selectedSummary?.labels?.["spawn_job_id"]);
  const showActivityView = blankPty && hasStructuredActivity && !preferRawPty;
  const xtermGateOpen = !capabilities.terminalExited && p.observeVisible && !showActivityView;

  const prevGateRef = useRef(xtermGateOpen);
  if (prevGateRef.current !== xtermGateOpen) {
    prevGateRef.current = xtermGateOpen;
    resetAttach(selectedAddress);
  }

  const effectiveAttach = effectiveAttachState({
    scopeAddress: attachScope.address,
    selectedAddress,
    observeVisible: p.observeVisible,
    state: attachState,
  });
  const effectiveLive = xtermGateOpen && effectiveAttach.kind === "live";
  useEffect(() => {
    p.onAttachLiveChange?.(effectiveLive);
  }, [effectiveLive, p.onAttachLiveChange]);

  const interactiveAttach =
    !capabilities.terminalExited &&
    shouldUseInteractiveAttach(!p.isReadOnly, isObserveOnlyTerminal(selectedSummary));
  // The live stream's grid, once the stream is up.
  const liveGrid =
    effectiveLive &&
    effectiveAttach.kind === "live" &&
    typeof effectiveAttach.cols === "number" &&
    typeof effectiveAttach.rows === "number"
      ? { cols: effectiveAttach.cols, rows: effectiveAttach.rows }
      : null;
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
    p.onInputModeChange?.(inputMode);
  }, [inputMode.kind, p.onInputModeChange]);

  const charRatioRef = useRef(MONO_CHAR_ADVANCE_RATIO);
  const pinnedToBottomRef = useRef(true);
  const stickToBottom = useCallback(() => {
    const node = viewportNodeRef.current;
    if (node && pinnedToBottomRef.current) node.scrollTop = node.scrollHeight;
  }, []);

  const viewportWidthPx = useElementWidth(viewportNodeRef, 28, () => {
    charRatioRef.current = measureCharAdvanceRatio();
    stickToBottom();
  });

  const fitFontSize =
    viewportWidthPx > 0 && activeSnapshot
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
            {machine && <Badge tone="info" className="shrink-0">{machine}</Badge>}
            {selectedSummary?.origin.kind === "spawn_managed" ? (
              <Badge tone="purple" className="max-w-full shrink-0">
                Spawn · {selectedSummary.origin.terminal_name}
              </Badge>
            ) : selectedSummary?.origin.kind === "external" ? (
              <Badge tone="neutral" className="shrink-0">{t("外部", "External")}</Badge>
            ) : null}
            {p.status && (
              <Badge
                tone={p.status.tone}
                size="md"
                dot
                live={p.status.live}
                title={p.status.detail ?? undefined}
                className="shrink-0"
              >
                {p.status.label}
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
              <span data-terminal-size={liveGrid ? "live" : "snapshot"}>
                {terminalSizeLabel(liveGrid, activeSnapshot)}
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
            <span className="text-caption text-muted-foreground">{t("加载中…", "Loading…")}</span>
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
        aria-label={t("终端实时屏幕", "Live terminal screen")}
        data-input-mode={inputMode.kind}
        className={cx(
          "flex flex-1 flex-col overflow-hidden rounded-card border border-surface-border bg-terminal shadow-card",
          inputMode.kind === "fallback" ? "min-h-[260px] md:min-h-[320px]" : "min-h-[max(320px,60dvh)]",
        )}
      >
        <header className="flex shrink-0 flex-wrap items-center justify-between gap-x-3 gap-y-2 border-b border-white/[0.08] bg-white/[0.02] px-3 py-2 text-[11px]">
          <div className="flex min-w-0 flex-wrap items-center gap-1.5 sm:gap-2">
            <span className={cx("inline-flex items-center text-xs font-medium text-foreground", DARK_TOOLBAR_HEIGHT)}>
              {t("屏幕", "Screen")}
            </span>
            {showActivityView ? (
              <span className="agent-observe-badge" data-activity-live-badge="">
                <span className="agent-observe-dot" data-attach-dot="live" aria-hidden="true" />
                {t("活动实时", "Live activity")}
              </span>
            ) : xtermGateOpen ? (
              <span
                className="agent-observe-badge"
                data-attach-state={effectiveAttach.kind}
                data-attach-reason={effectiveAttach.reason}
                title={safeDetail ?? undefined}
              >
                <span className="agent-observe-dot" data-attach-dot={effectiveAttach.kind} aria-hidden="true" />
                {attachBadgeLabel(effectiveAttach, locale)}
              </span>
            ) : null}
            {activeSnapshot?.fidelity.fidelity === "plain_text_only" && (
              <span
                className={cx(
                  "inline-flex items-center rounded-md border border-warning/40 bg-wait-tint/40",
                  "px-2 font-mono text-[11px] leading-none whitespace-nowrap text-warning",
                  DARK_TOOLBAR_HEIGHT,
                )}
                title={t(
                  "此终端只提供纯文本画面，看不到当前选中项：需要画面校验的按键已停用。",
                  "This terminal only gives a plain-text screen, so the selection is not visible: keys that need a screen check are off.",
                )}
              >
                {t("纯文本画面", "Plain-text screen")}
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
                className={DARK_BTN}
              >
                {showActivityView ? t("原始 PTY", "Raw PTY") : t("活动流", "Activity")}
              </button>
            )}
            {xtermGateOpen && effectiveAttach.kind === "fallback" && effectiveAttach.canRetry && (
              <button
                type="button"
                data-attach-retry
                onClick={() => resetAttach()}
                title={t("重新连接实时屏幕（使用新票据）", "Reconnect the live screen with a fresh ticket")}
                className={DARK_BTN}
              >
                <RefreshCw size={12} aria-hidden="true" />
                {t("重连", "Retry")}
              </button>
            )}
            <div
              data-standalone-split=""
              className={cx(
                "inline-flex items-stretch overflow-hidden rounded-md border border-white/15",
                "divide-x divide-white/15 bg-white/[0.06] font-mono text-[11px]",
                DARK_TOOLBAR_HEIGHT,
              )}
            >
              <a
                href={standaloneHref}
                data-open-standalone-terminal=""
                title={t("全屏独立界面打开终端", "Open full-viewport standalone terminal")}
                className={cx(
                  "inline-flex items-center gap-1.5 px-2 leading-none whitespace-nowrap",
                  "text-foreground/90 transition-colors hover:bg-white/[0.1] hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                <SquareTerminal size={12} aria-hidden="true" />
                <span>{t("独立界面", "Standalone")}</span>
              </a>
              <a
                href={standaloneHref}
                target="_blank"
                rel="noopener noreferrer"
                data-open-terminal-tab=""
                aria-label={t("在新浏览器标签页打开终端", "Open terminal in a new tab")}
                title={t("在新浏览器标签页打开终端", "Open terminal in a new tab")}
                className={cx(
                  "inline-flex items-center justify-center px-1.5 leading-none whitespace-nowrap",
                  "text-muted-foreground transition-colors hover:bg-white/[0.1] hover:text-foreground",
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
                    "inline-flex items-center gap-1 px-1 font-mono text-[11px] leading-none",
                    "whitespace-nowrap text-faint-foreground",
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
            <span className="agent-observe-notice-dot" data-attach-dot={effectiveAttach.kind} aria-hidden="true" />
            <span className="agent-observe-notice-text">
              <span>
                {effectiveAttach.kind === "connecting"
                  ? t("正在连接实时屏幕…", "Connecting to live screen…")
                  : effectiveAttach.kind === "reconnecting"
                    ? t(
                        `实时连接中断，正在重连（第 ${effectiveAttach.attempt} 次）…`,
                        `Live connection dropped; reconnecting (attempt ${effectiveAttach.attempt})…`,
                      )
                    : (diagnostic?.headline ?? t("实时屏幕不可用", "The live screen is unavailable"))}
              </span>
              {safeDetail && (
                <span className="agent-observe-notice-detail" title={safeDetail}>
                  {safeDetail}
                </span>
              )}
              {diagnostic && (
                <span className="mt-0.5 block text-[11px] text-muted-foreground">{diagnostic.hint}</span>
              )}
            </span>
            {(effectiveAttach.kind === "fallback" || effectiveAttach.kind === "reconnecting") &&
              effectiveAttach.canRetry && (
                <button
                  type="button"
                  data-attach-fallback-retry
                  onClick={() => resetAttach()}
                  className={cx("agent-observe-notice-retry", FOCUS_RING)}
                >
                  <RefreshCw size={12} />
                  {t("重连", "Retry")}
                </button>
              )}
          </div>
        )}

        <div className="relative min-h-[200px] flex-1 md:min-h-[240px]">
          <div
            ref={viewportNodeRef}
            data-screen-snapshot=""
            role="group"
            aria-label={t("终端屏幕", "Terminal screen")}
            onScroll={(e) => {
              pinnedToBottomRef.current = isScrolledNearBottom(e.currentTarget);
            }}
            className="absolute inset-0 overflow-auto px-3.5 py-3 font-mono text-[12px] leading-5 text-terminal-foreground outline-none"
          >
            {showActivityView ? (
              <StructuredActivityScreen
                selectedSummary={selectedSummary}
                activeSnapshot={activeSnapshot}
                eventsData={p.eventsData ?? null}
                locale={locale}
              />
            ) : activeSnapshot === null ? (
              <div className="grid h-36 place-items-center text-caption text-faint-foreground">
                {t("正在获取屏幕…", "Loading screen…")}
              </div>
            ) : (
              <SnapshotScreenPre
                snapshot={activeSnapshot}
                styledLines={parsedStyledLines}
                fontSize={fitFontSize}
                locale={locale}
              />
            )}
          </div>

          {xtermGateOpen && (
            <AgentObserveViewportLayer
              attachKey={`${attachScope.address}:${attachScope.generation}`}
              address={attachScope.address}
              attachState={effectiveAttach}
              interactive={interactiveAttach}
              controllerRef={attachControllerRef}
              onStateChange={setAttachState}
              onTerminalExited={p.onAttachTerminalExited}
              paneSize={activeSnapshot ? { cols: activeSnapshot.cols, rows: activeSnapshot.rows } : null}
            />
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
            <div className="mb-1 text-micro font-medium text-muted-foreground">{t("可选项", "Choices")}</div>
            <div className="flex flex-wrap gap-1.5">
              {activeSnapshot.choices.map((choice) => {
                const chords = choiceClickChords(activeSnapshot, choice);
                const disabledReason = p.isReadOnly
                  ? t("只读会话不能发送按键", "Keys cannot be sent in a read-only session")
                  : p.actionSubmitting
                    ? t("上一个动作仍在送达，请稍候", "The previous action is still being delivered")
                    : !capabilities.guarded.allowed
                      ? capabilities.guarded.message
                      : chords === null
                        ? t(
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
                    onClick={() => p.onChoiceClick(choice)}
                    className={cx(
                      "inline-flex items-center gap-1.5 rounded border px-2 py-0.5 font-mono text-micro",
                      "transition-colors disabled:cursor-not-allowed disabled:opacity-50",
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

function StructuredActivityScreen(p: {
  selectedSummary: DiscoveredTerminal | null;
  activeSnapshot: TuiSnapshot | null;
  eventsData: AgentEventsViewData | null;
  locale: Locale;
}) {
  const t = (zh: string, en: string) => tr(p.locale, zh, en);
  const jobId = p.selectedSummary?.labels?.["spawn_job_id"] ?? null;
  const agentName = p.activeSnapshot?.agent ?? p.selectedSummary?.agent ?? null;
  const tree = p.eventsData?.process_tree ?? null;
  const rssKib = tree?.total_rss_kib ?? p.selectedSummary?.telemetry?.total_rss_kib ?? null;
  const summary = p.eventsData?.summary ?? null;
  const inFlight = summary?.in_flight_tools ?? [];
  const leaf = tree?.active_leaf_command ?? p.selectedSummary?.telemetry?.active_command ?? null;
  const events = p.eventsData?.events ?? [];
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
            T{summary.turn_count} · {t("工具", "tools")} {summary.tool_call_count}
          </span>
        )}
        {rssKib !== null && <span className="tnum">RSS {formatRssKib(rssKib)}</span>}
        {p.selectedSummary?.cwd && (
          <span className="min-w-0 truncate text-faint-foreground" title={p.selectedSummary.cwd}>
            {p.selectedSummary.cwd}
          </span>
        )}
      </div>
      {events.length === 0 ? (
        <div className="rounded-md border border-white/[0.08] bg-white/[0.02] px-3 py-4 text-center text-caption text-muted-foreground">
          {t(
            "PTY 当前无画面输出，正在等待实时活动事件…",
            "PTY has no visible output yet; waiting for live activity events…",
          )}
        </div>
      ) : (
        <FusedEventsList events={events} locale={p.locale} dark />
      )}
    </div>
  );
}
