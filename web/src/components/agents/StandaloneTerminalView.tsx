import {
  ArrowLeft,
  CornerDownLeft,
  ExternalLink,
  RefreshCw,
  Send,
  SquareTerminal,
  Zap,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  ATTACH_MAX_ATTEMPTS,
  diagnoseAttachFailure,
  terminalMachine,
  type AttachConnectionState,
} from "../../agentAttach.ts";
import {
  parseStyledLine,
  validateTerminalAddress,
  visibleAgentsForRole,
  type DiscoveredTerminal,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import {
  fetchGlobalAgentSnapshot,
  fetchGlobalAgents,
  peekGlobalAgents,
  postGlobalAgentAction,
} from "../../agentRuntimeApi";
import { hashFor } from "../../navigation.ts";
import type { SessionRole } from "../../token.ts";
import { pageHidden } from "../../validated";
import { EmptyState, FOCUS_RING, LinkHealthBadge, cx, tr, useLocale } from "../ui";
import { Badge } from "../ui/badge";
import { Loading, Skeleton } from "../ui/skeleton";
import {
  DISCOVERY_POLL_MS,
  MONO_CHAR_ADVANCE_RATIO,
  SNAPSHOT_POLL_LIVE_MS,
  SNAPSHOT_POLL_MS,
  fitScreenFontSize,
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

/**
 * Full-viewport standalone terminal screen (`#/terminal/<address>`):
 * switches between live `@xterm/xterm` observe WebSocket and 2s snapshot
 * underlay, surfaces rich bridge/attach diagnostics, lets operators switch
 * across discovered terminals, and offers a compact quick-command bar.
 */
export function StandaloneTerminalView({
  address,
  role,
  onSelectAddress,
  onBackToConsole,
}: StandaloneTerminalViewProps) {
  const { locale } = useLocale();
  const isReadOnly = role.kind === "viewer";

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

  const [snapshot, setSnapshot] = useState<TuiSnapshot | null>(null);
  const [snapshotError, setSnapshotError] = useState<string | null>(null);
  const [commandText, setCommandText] = useState("");
  const [actionBusy, setActionBusy] = useState(false);
  const [actionFeedback, setActionFeedback] = useState<{ ok: boolean; text: string } | null>(null);

  const viewportContainerRef = useRef<HTMLDivElement | null>(null);
  const [containerWidthPx, setContainerWidthPx] = useState<number | null>(null);

  const activeAddress = useMemo(
    () => (address && validateTerminalAddress(address) ? address : null),
    [address],
  );
  const prevAddressRef = useRef<string | null>(activeAddress);
  if (prevAddressRef.current !== activeAddress) {
    prevAddressRef.current = activeAddress;
    setAttachState(INITIAL_CONNECTING_STATE);
    setAttachmentId((id) => id + 1);
    setSnapshot(null);
    setSnapshotError(null);
    setActionFeedback(null);
  }

  // Poll `/api/agents` for terminal switcher and bridge state.
  useEffect(() => {
    let cancelled = false;
    let controller: AbortController | null = null;
    const tick = async () => {
      if (pageHidden(document)) return;
      controller?.abort();
      controller = new AbortController();
      try {
        const res = await fetchGlobalAgents(false, controller.signal);
        if (cancelled) return;
        setDiscoveryLoaded(true);
        if (res.ok) {
          setTerminals(visibleAgentsForRole(res.data.agents, role));
          setDiscoveryError(null);
        } else {
          setDiscoveryError(res.error.message);
        }
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") return;
        if (!cancelled) {
          setDiscoveryLoaded(true);
          setDiscoveryError(cause instanceof Error ? cause.message : String(cause));
        }
      }
    };
    void tick();
    const timer = window.setInterval(() => void tick(), DISCOVERY_POLL_MS);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
    };
  }, [role, refreshSeq]);

  const effectiveLive = observeLive && attachState.kind === "live";

  // Snapshot underlay poll (5s while WS live, 2s in snapshot/fallback).
  useEffect(() => {
    if (!activeAddress) return;
    let cancelled = false;
    let controller: AbortController | null = null;
    const pollMs = effectiveLive ? SNAPSHOT_POLL_LIVE_MS : SNAPSHOT_POLL_MS;
    const tick = async (bypassEtag: boolean) => {
      if (pageHidden(document)) return;
      controller?.abort();
      controller = new AbortController();
      try {
        const res = await fetchGlobalAgentSnapshot(activeAddress, controller.signal, bypassEtag);
        if (cancelled) return;
        if (res.ok) {
          setSnapshot(res.data);
          setSnapshotError(null);
        } else {
          setSnapshotError(res.error.message);
        }
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") return;
        if (!cancelled) {
          setSnapshotError(cause instanceof Error ? cause.message : String(cause));
        }
      }
    };
    void tick(refreshSeq > 0);
    const timer = window.setInterval(() => void tick(false), pollMs);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
    };
  }, [activeAddress, effectiveLive, refreshSeq]);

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

  const selectedSummary = useMemo(
    () => terminals.find((entry) => entry.address === activeAddress) ?? null,
    [terminals, activeAddress],
  );
  const machine = activeAddress ? terminalMachine(activeAddress) : null;
  const statusPill = selectedSummary ? terminalStatusPill(selectedSummary, locale) : null;

  const styledLines = useMemo(() => {
    if (!snapshot || snapshot.fidelity.fidelity !== "styled_vt") return null;
    return snapshot.fidelity.styled_lines.map((line) => parseStyledLine(line));
  }, [snapshot]);

  const fitFontSize =
    widthMode === "fit" && containerWidthPx !== null && snapshot
      ? fitScreenFontSize(containerWidthPx, snapshot.cols, MONO_CHAR_ADVANCE_RATIO)
      : 12;

  const handleRetryAttach = useCallback(() => {
    setObserveLive(true);
    setAttachState(INITIAL_CONNECTING_STATE);
    setAttachmentId((id) => id + 1);
  }, []);

  const sendAction = async (
    action:
      | { action: "send_text"; text: string }
      | { action: "send_keys"; keys: string[] }
      | { action: "interrupt" },
  ) => {
    if (!activeAddress || isReadOnly || actionBusy) return;
    setActionBusy(true);
    setActionFeedback(null);
    try {
      const res =
        action.action === "send_text"
          ? await postGlobalAgentAction(activeAddress, {
              action: "send_text",
              text: action.text,
              policy: { kind: "when_unblocked" },
            })
          : action.action === "send_keys"
            ? await postGlobalAgentAction(activeAddress, {
                action: "send_keys",
                keys: action.keys,
              })
            : await postGlobalAgentAction(activeAddress, {
                action: "interrupt",
              });
      if (res.ok) {
        if (action.action === "send_text") setCommandText("");
        setActionFeedback({
          ok: true,
          text: tr(locale, "指令已发送", "Command sent"),
        });
        setRefreshSeq((s) => s + 1);
      } else {
        setActionFeedback({ ok: false, text: res.error.message });
      }
    } catch (cause) {
      setActionFeedback({
        ok: false,
        text: cause instanceof Error ? cause.message : String(cause),
      });
    } finally {
      setActionBusy(false);
    }
  };

  const diagnostic =
    activeAddress && observeLive && attachState.kind !== "live"
      ? diagnoseAttachFailure(attachState, activeAddress, locale)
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
        </div>

        <div className="ml-auto flex flex-wrap items-center gap-1.5">
          <LinkHealthBadge compact />
          <div className="inline-flex items-center rounded-control border border-surface-border bg-inset p-0.5 font-mono text-micro">
            <button
              type="button"
              onClick={() => {
                setObserveLive(true);
                if (attachState.kind === "fallback") handleRetryAttach();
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
              onClick={() => setObserveLive(false)}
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
                        {term.name ?? (term.title || term.cwd)}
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
                    onClick={() => setObserveLive(false)}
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

          {snapshotError && (
            <div className="shrink-0 border-b border-destructive/30 bg-fail-tint px-4 py-1.5 text-caption text-destructive">
              {snapshotError}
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
                    onStateChange={setAttachState}
                    onTerminalExited={() => setRefreshSeq((s) => s + 1)}
                  />
                </div>
              )}
          </div>

          {!isReadOnly && (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                if (commandText.trim()) {
                  void sendAction({ action: "send_text", text: commandText });
                }
              }}
              className="flex shrink-0 flex-wrap items-center gap-2 border-t border-white/10 bg-white/[0.03] px-3 py-2 sm:px-4"
            >
              <input
                type="text"
                value={commandText}
                onChange={(e) => setCommandText(e.target.value)}
                disabled={actionBusy}
                placeholder={tr(locale, "向当前终端发送指令或回复…", "Send command or reply to this terminal…")}
                aria-label={tr(locale, "发送终端指令", "Send terminal command")}
                className={cx(
                  "h-8 min-w-[12rem] flex-1 rounded border border-white/15 bg-black/30 px-2.5 font-mono text-caption text-foreground placeholder:text-faint-foreground",
                  FOCUS_RING,
                )}
              />
              <button
                type="submit"
                disabled={actionBusy || !commandText.trim()}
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
                disabled={actionBusy}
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
                disabled={actionBusy}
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
                disabled={actionBusy}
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
              {actionFeedback && (
                <span
                  className={cx(
                    "font-mono text-micro",
                    actionFeedback.ok ? "text-success" : "text-destructive",
                  )}
                >
                  {actionFeedback.text}
                </span>
              )}
            </form>
          )}
        </div>
      )}
    </main>
  );
}
