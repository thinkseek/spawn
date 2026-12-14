import { ArrowLeft, ExternalLink, RefreshCw, SquareTerminal } from "lucide-react";
import { useCallback, useMemo, useRef, useState } from "react";
import {
  diagnoseAttachFailure,
  terminalMachine,
  type AttachConnectionState,
} from "../../agentAttach.ts";
import type { TerminalInputWriter } from "../../terminalInput.ts";
import {
  buildSendTextAction, defaultSendPolicyMode, pinnedGuardRefusal, validateTerminalAddress,
  visibleAgentsForRole, type DiscoveredTerminal, type TuiAction,
} from "../../agentRuntime.ts";
import { fetchGlobalAgents, peekGlobalAgents, postGlobalAgentAction } from "../../agentRuntimeApi";
import { getAuthEpoch } from "../../api";
import {
  useAuthReset, useElementWidth, useLatestRef, useMountedRef, useVisiblePoll,
} from "../../hooks/useCommon";
import { hashFor } from "../../navigation.ts";
import type { SessionRole } from "../../token.ts";
import { BTN_SUBTLE, EmptyState, FOCUS_RING, LinkHealthBadge, NoticeBanner, cx, useLocale } from "../ui";
import { Badge } from "../ui/badge";
import { Loading, Skeleton } from "../ui/skeleton";
import {
  DISCOVERY_POLL_MS, MONO_CHAR_ADVANCE_RATIO, SNAPSHOT_POLL_LIVE_MS, SNAPSHOT_POLL_MS,
  attachModeBadgeLabel, fitScreenFontSize, isObserveOnlyTerminal, shouldUseInteractiveAttach,
  terminalStatusPill,
} from "./agentConsoleHelpers";
import { QuickKeyBar } from "./QuickKeyBar";
import {
  INITIAL_CONNECTING_STATE, AgentObserveViewportLayer, SendOrStopControl, SnapshotScreenPre,
  classifyAgentErrorText, useTerminalSnapshot, useXtermPreload,
} from "./terminalPrimitives";

export interface StandaloneTerminalViewProps {
  address: string | null;
  role: SessionRole;
  onSelectAddress: (address: string | null) => void;
  onBackToConsole: (address: string | null) => void;
}

const DOT_TITLES: Record<AttachConnectionState["kind"], [string, string]> = {
  idle: ["实时流已断开", "Live stream unavailable"],
  connecting: ["正在连接实时流", "Connecting live stream"],
  reconnecting: ["正在重连实时流", "Reconnecting live stream"],
  live: ["实时流已连接", "Live stream connected"],
  fallback: ["实时流已断开", "Live stream unavailable"],
};

export function StandaloneTerminalView(p: StandaloneTerminalViewProps) {
  const { address, role, onSelectAddress, onBackToConsole } = p;
  const { locale, t } = useLocale();
  const [serverReadOnlyRefused, setServerReadOnlyRefused] = useState(false);
  const isReadOnly = role.kind === "viewer" || serverReadOnlyRefused;

  const [terminals, setTerminals] = useState<DiscoveredTerminal[]>(() => {
    const cached = peekGlobalAgents();
    return cached ? visibleAgentsForRole(cached.agents, role) : [];
  });
  const [discoveryLoaded, setDiscoveryLoaded] = useState(() => peekGlobalAgents() !== null);
  const [discoveryError, setDiscoveryError] = useState<string | null>(null);
  const [refreshSeq, setRefreshSeq] = useState(0);
  const [attachmentId, setAttachmentId] = useState(0);
  const [attachState, setAttachState] = useState<AttachConnectionState>(INITIAL_CONNECTING_STATE);
  const [draftsByAddress, setDraftsByAddress] = useState<Record<string, string>>({});
  const [actionBusy, setActionBusy] = useState(false);
  const [actionFeedback, setActionFeedback] = useState<{
    address: string;
    ok: boolean;
    text: string;
  } | null>(null);

  const activeAddress = useMemo(
    () => (address && validateTerminalAddress(address) ? address : null),
    [address],
  );
  const mountedRef = useMountedRef();
  const activeRef = useLatestRef(activeAddress);
  const roleRef = useLatestRef(role);
  const selectionEpochRef = useRef(0);
  const viewportContainerRef = useRef<HTMLDivElement | null>(null);
  const attachControllerRef = useRef<TerminalInputWriter | null>(null);
  const containerWidthPx = useElementWidth(viewportContainerRef, 28);

  useXtermPreload();

  const snap = useTerminalSnapshot({
    address: activeAddress,
    role,
    serverReadOnlyRefused,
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
    setServerReadOnlyRefused(false);
    setDraftsByAddress({});
    setActionFeedback(null);
    setActionBusy(false);
    resetAttach();
    snap.resetAll();
    setTerminals([]);
    setDiscoveryLoaded(false);
    setDiscoveryError(null);
  });

  const prevAddressRef = useRef(activeAddress);
  if (prevAddressRef.current !== activeAddress) {
    prevAddressRef.current = activeAddress;
    selectionEpochRef.current += 1;
    resetAttach();
    snap.selectAddress(activeAddress);
    setActionFeedback(null);
    setActionBusy(false);
  }

  useVisiblePoll(
    true,
    DISCOVERY_POLL_MS,
    async (signal) => {
      const res = await fetchGlobalAgents(false, signal);
      if (signal.aborted) return;
      setDiscoveryLoaded(true);
      if (res.ok) {
        setTerminals(visibleAgentsForRole(res.data.agents, role));
        setDiscoveryError(null);
      } else {
        setDiscoveryError(classifyAgentErrorText(res.error, locale));
      }
    },
    [role, refreshSeq, locale],
  );

  const { activeSnapshot: snapshot, parsedStyledLines: styledLines, capabilities } = snap;
  const selectedSummary = useMemo(
    () => terminals.find((e) => e.address === activeAddress) ?? null,
    [terminals, activeAddress],
  );
  const machine = activeAddress ? terminalMachine(activeAddress) : null;
  const statusPill = selectedSummary ? terminalStatusPill(selectedSummary, locale) : null;
  const observeOnlyCarrier = isObserveOnlyTerminal(selectedSummary);
  const interactiveCapable = shouldUseInteractiveAttach(!isReadOnly, observeOnlyCarrier);
  const liveStreamAllowed = activeAddress !== null && !capabilities.terminalExited;
  const interactiveLive =
    interactiveCapable &&
    liveStreamAllowed &&
    attachState.kind === "live" &&
    attachState.mode !== "observe";
  const fitFontSize =
    containerWidthPx > 0 && snapshot
      ? fitScreenFontSize(containerWidthPx, snapshot.cols, MONO_CHAR_ADVANCE_RATIO)
      : 12;

  const commandText = activeAddress ? (draftsByAddress[activeAddress] ?? "") : "";
  const setCommandText = (next: string) => {
    if (activeAddress) setDraftsByAddress((c) => ({ ...c, [activeAddress]: next }));
  };
  const visibleFeedback = actionFeedback?.address === activeAddress ? actionFeedback : null;
  const isWorking =
    !capabilities.terminalExited &&
    (snapshot?.agent_status ?? selectedSummary?.agent_status) === "working";
  const emptyCommand = commandText.trim().length === 0;

  const sendAction = async (
    request: { action: "send_text"; text: string } | { action: "interrupt" },
  ) => {
    if (!activeAddress || isReadOnly || actionBusy) return;
    const target = activeAddress;
    const epoch = selectionEpochRef.current;
    const reqAuthEpoch = getAuthEpoch();
    const freshCaps = snap.capabilitiesNow(target);
    const displayed = snapshot?.address === target ? snapshot : null;
    const fail = (text: string, staleGuard = false) => {
      setActionFeedback({ address: target, ok: false, text });
      if (staleGuard) snap.setStaleGuardAddress(target);
    };

    let builtAction: TuiAction;
    let submittedText: string | null = null;
    if (request.action === "send_text") {
      submittedText = request.text;
      if (!displayed) {
        return fail(t("当前终端画面尚未就绪，暂不能发送文本。", "Displayed terminal snapshot is not ready yet."));
      }
      const mode = defaultSendPolicyMode(displayed);
      if (mode === "only_if_guard") {
        const pin = pinnedGuardRefusal(
          freshCaps,
          displayed.guard,
          t(
            "当前画面版本已变化或与后台快照不一致，操作未发送；请刷新后重试。",
            "Displayed screen changed or no longer matches the polled guard; action was not sent.",
          ),
        );
        if (pin) return fail(pin.message, pin.staleGuard);
      }
      const built = buildSendTextAction({ text: request.text, mode, capabilities: freshCaps });
      if (!built.ok) return fail(built.message, built.staleGuard);
      builtAction = built.action;
    } else {
      if (!freshCaps.canMutate || freshCaps.terminalExited) {
        return fail(freshCaps.readOnlyReason ?? t("终端当前不可中断", "Terminal cannot be interrupted right now"));
      }
      builtAction = { action: "interrupt" };
    }

    setActionBusy(true);
    setActionFeedback(null);
    const sameAuth = () =>
      mountedRef.current && getAuthEpoch() === reqAuthEpoch && roleRef.current.kind !== "viewer";
    try {
      const res = await postGlobalAgentAction(target, builtAction);
      if (!sameAuth()) return;
      snap.markAnswered(target);
      if (selectionEpochRef.current !== epoch || activeRef.current !== target) return;
      if (res.ok) {
        if (submittedText !== null) {
          setDraftsByAddress((c) => ((c[target] ?? "") === submittedText ? { ...c, [target]: "" } : c));
        }
        setActionFeedback({ address: target, ok: true, text: t("指令已发送", "Command sent") });
        snap.setStaleGuardAddress(target);
        setRefreshSeq((s) => s + 1);
      } else {
        if (res.error.kind === "forbidden_readonly") setServerReadOnlyRefused(true);
        else if (res.error.kind === "guard_mismatch") {
          snap.setStaleGuardAddress(target);
          setRefreshSeq((s) => s + 1);
        }
        fail(classifyAgentErrorText(res.error, locale));
      }
    } catch {
      if (sameAuth() && selectionEpochRef.current === epoch && activeRef.current === target) {
        fail(t("发送请求未完成，请重试", "Request failed to complete; retry shortly"));
      }
    } finally {
      if (mountedRef.current && getAuthEpoch() === reqAuthEpoch && selectionEpochRef.current === epoch) {
        setActionBusy(false);
      }
    }
  };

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
  const [dotZh, dotEn] = DOT_TITLES[attachState.kind];
  const canRetryFallback = liveStreamAllowed && attachState.kind === "fallback" && attachState.canRetry;

  return (
    <main className="flex h-dvh w-full flex-col overflow-hidden bg-page-canvas text-foreground">
      <header className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-3 py-2 sm:px-4">
        <button
          type="button"
          onClick={() => onBackToConsole(activeAddress)}
          className={cx(BTN_SUBTLE, "h-8 bg-inset", FOCUS_RING)}
        >
          <ArrowLeft size={14} />
          <span>{t("返回控制台", "Agents")}</span>
        </button>
        <div className="flex min-w-0 items-center gap-1.5">
          <SquareTerminal size={15} className="shrink-0 text-muted-foreground" />
          <label className="sr-only" htmlFor="standalone-terminal-select">
            {t("切换终端", "Switch terminal")}
          </label>
          <select
            id="standalone-terminal-select"
            value={activeAddress ?? ""}
            onChange={(e) => onSelectAddress(e.target.value || null)}
            className={cx(
              "h-8 max-w-[16rem] truncate rounded-control border border-surface-border bg-inset",
              "px-2 font-mono text-caption text-foreground sm:max-w-[22rem]",
              FOCUS_RING,
            )}
          >
            {activeAddress === null && <option value="">{t("选择终端…", "Choose terminal…")}</option>}
            {activeAddress !== null && !terminals.some((item) => item.address === activeAddress) && (
              <option value={activeAddress}>{activeAddress}</option>
            )}
            {terminals.map((item) => {
              const host = terminalMachine(item.address);
              return (
                <option key={item.address} value={item.address}>
                  {host ? `[${host}] ${item.address}` : item.address}
                  {item.name ? ` · ${item.name}` : ""}
                </option>
              );
            })}
          </select>
          {activeAddress && !capabilities.terminalExited && (
            <span
              className="agent-observe-dot"
              data-attach-dot={attachState.kind}
              title={t(dotZh, dotEn)}
              aria-hidden="true"
            />
          )}
          {activeAddress && <Badge tone={machine ? "info" : "neutral"}>{machine ?? t("本地", "Local")}</Badge>}
          {statusPill && (
            <Badge tone={statusPill.tone} dot live={statusPill.live} title={statusPill.detail ?? undefined}>
              {statusPill.label}
            </Badge>
          )}
          {activeAddress && !interactiveCapable && (
            <Badge
              tone="neutral"
              data-attach-mode="observe"
              title={t(
                "只读观察：当前凭据或终端载体不允许输入",
                "Read-only observation: this credential or carrier cannot send input",
              )}
            >
              {attachModeBadgeLabel(false, locale)}
            </Badge>
          )}
        </div>
        <div className="ml-auto flex flex-wrap items-center gap-1.5">
          <LinkHealthBadge compact />
          {canRetryFallback && (
            <button
              type="button"
              data-attach-retry
              onClick={resetAttach}
              className={cx(BTN_SUBTLE, FOCUS_RING)}
              title={t("重新连接实时终端流", "Reconnect live terminal stream")}
            >
              <RefreshCw size={12} />
              <span>{t("重连", "Reconnect")}</span>
            </button>
          )}
          {activeAddress && (
            <a
              href={hashFor({ view: "terminal", detail: activeAddress })}
              target="_blank"
              rel="noopener noreferrer"
              className={cx(BTN_SUBTLE, FOCUS_RING)}
              title={t("在新浏览器标签页中打开", "Open in new browser tab")}
            >
              <ExternalLink size={12} />
              <span className="hidden sm:inline">{t("新标签", "New tab")}</span>
            </a>
          )}
        </div>
      </header>

      {!activeAddress ? (
        <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-6">
          <div className="mx-auto max-w-[960px] space-y-4">
            {discoveryError && (
              <NoticeBanner role="alert" tone="fail">
                {discoveryError}
              </NoticeBanner>
            )}
            {!discoveryLoaded && terminals.length === 0 ? (
              <Loading label={t("正在发现终端…", "Discovering terminals…")} className="space-y-2.5">
                {[0, 1, 2, 3].map((i) => (
                  <Skeleton key={i} width="100%" height={68} radius={12} />
                ))}
              </Loading>
            ) : terminals.length === 0 ? (
              <EmptyState
                icon={<SquareTerminal size={22} />}
                title={
                  address
                    ? t(`终端地址无效：${address}`, `Invalid terminal address: ${address}`)
                    : t("当前没有可用终端", "No active terminals available")
                }
                hint={t(
                  "请先回到控制台确认目标节点和代理运行正常。",
                  "Return to Agents console to check node discovery.",
                )}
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
                        "flex min-w-0 flex-col gap-1.5 rounded-card border border-surface-border",
                        "bg-surface p-4 text-left shadow-card transition-colors hover:bg-surface-hover",
                        FOCUS_RING,
                      )}
                    >
                      <div className="flex min-w-0 items-center gap-2">
                        <span className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground">
                          {term.address}
                        </span>
                        <Badge tone={host ? "info" : "neutral"}>{host ?? t("本地", "Local")}</Badge>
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
              role="alert"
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
              {canRetryFallback && (
                <button
                  type="button"
                  data-attach-fallback-retry
                  onClick={resetAttach}
                  className={cx(
                    "inline-flex shrink-0 items-center gap-1 rounded border border-info/40",
                    "bg-info-tint px-2.5 py-1 text-micro font-medium text-info hover:opacity-90",
                    FOCUS_RING,
                  )}
                >
                  <RefreshCw size={11} />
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

          <div ref={viewportContainerRef} className="relative min-h-0 flex-1">
            <div
              data-screen-snapshot=""
              className="absolute inset-0 overflow-auto scroll-smooth px-4 py-3 font-mono text-[12px] leading-5 text-terminal-foreground"
            >
              {snapshot === null ? (
                <Loading label={t("正在拉取终端快照…", "Fetching terminal snapshot…")} className="space-y-2 py-2">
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
          </div>

          {isReadOnly || observeOnlyCarrier ? (
            <div
              className="flex shrink-0 items-center gap-2 border-t border-white/10 bg-white/[0.03] px-3 py-2 text-micro text-muted-foreground sm:px-4"
              data-readonly-footer=""
            >
              <SquareTerminal size={13} className="shrink-0" aria-hidden="true" />
              <span>
                {t(
                  "只读观察模式：当前凭据为 viewer，或该终端（如裸进程）不可控；需要直接输入请使用操作员凭据。",
                  "Read-only mode: this credential is a viewer or the terminal (e.g. a bare process) is not controllable; use an operator credential to type.",
                )}
              </span>
            </div>
          ) : liveStreamAllowed && attachState.kind !== "fallback" ? (
            <QuickKeyBar locale={locale} live={interactiveLive} controllerRef={attachControllerRef} />
          ) : (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                if (!emptyCommand && !actionBusy && capabilities.canMutate && !capabilities.terminalExited) {
                  void sendAction({ action: "send_text", text: commandText });
                }
              }}
              className="flex shrink-0 flex-wrap items-center gap-2 border-t border-white/10 bg-white/[0.03] px-3 py-2 sm:px-4"
            >
              <input
                type="text"
                value={commandText}
                onChange={(e) => setCommandText(e.target.value)}
                disabled={actionBusy || !capabilities.canMutate || capabilities.terminalExited}
                placeholder={
                  capabilities.terminalExited
                    ? t("终端已退出，当前画面已保留", "Terminal exited; preserved screen shown")
                    : t("向当前终端发送指令或回复…", "Send command or reply to this terminal…")
                }
                aria-label={t("发送终端指令", "Send terminal command")}
                className={cx(
                  "h-8 min-w-[12rem] flex-1 rounded border border-white/15 bg-black/30 px-2.5",
                  "font-mono text-caption text-foreground placeholder:text-faint-foreground disabled:opacity-50",
                  FOCUS_RING,
                )}
              />
              <SendOrStopControl
                locale={locale}
                size="sm"
                showPrimaryStop={isWorking && emptyCommand && capabilities.canMutate}
                showCompactStop={isWorking && !emptyCommand && capabilities.canMutate}
                stopBusy={actionBusy}
                onStop={() => void sendAction({ action: "interrupt" })}
                sendType="submit"
                sendBusy={actionBusy}
                sendDisabled={
                  actionBusy || emptyCommand || !capabilities.canMutate || capabilities.terminalExited
                }
                sendClassName={cx(
                  "inline-flex h-8 items-center gap-1 rounded border border-info/40 bg-info-tint",
                  "px-3 text-caption font-medium text-info disabled:opacity-50",
                  FOCUS_RING,
                )}
              />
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
