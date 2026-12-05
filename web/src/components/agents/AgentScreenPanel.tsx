import { Clock, ExternalLink, Keyboard, RefreshCw, SquareTerminal } from "lucide-react";
import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type FocusEvent as ReactFocusEvent,
  type KeyboardEvent,
} from "react";

import {
  choiceClickChords,
  isFullPtyTerminal,
  isSafeHttpUrl,
  supportsInteractiveTtyd,
  supportsLiveAttach,
  terminalCarrier,
  terminalControlMode,
  type ActionCapabilities,
  type DirectKeyboardSupport,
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
import { hashFor } from "../../navigation.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import {
  carrierBadgeLabel,
  controlModeBadge,
  fitScreenFontSize,
  measureCharAdvanceRatio,
  measureContentWidthPx,
  MONO_CHAR_ADVANCE_RATIO,
  nextRadioValue,
  spanClassName,
  WIDTH_MODES,
  type AgentStatusPill,
  type ObserveWidthMode,
} from "./agentConsoleHelpers";
import { AgentObserveViewport } from "./AgentObserveViewport";

/** Short toolbar badge label for the attach state ADT (Track 2B). */
function attachBadgeLabel(
  state: AttachConnectionState,
  locale: Locale,
  interactiveTtyd: boolean,
): string {
  switch (state.kind) {
    case "idle":
      return tr(locale, "未连接", "Idle");
    case "connecting":
      return tr(locale, "连接中", "Connecting");
    case "live": {
      const prefix = interactiveTtyd
        ? tr(locale, "临时 ttyd", "Temp ttyd")
        : tr(locale, "实时", "Live");
      return state.cols && state.rows
        ? `${prefix} ${state.cols}×${state.rows}`
        : prefix;
    }
    case "reconnecting":
      return tr(
        locale,
        `重连 ${state.attempt}/${state.maxAttempts}`,
        `Reconnect ${state.attempt}/${state.maxAttempts}`,
      );
    case "fallback":
      return tr(locale, "实时不可用", "Live unavailable");
  }
}

/** Headline for the centered fallback panel; the structured reason drives
 *  the exact bilingual explanation (401/403/404/429/5xx/close codes). */
function attachFallbackTitle(reason: AttachReason, locale: Locale): string {
  switch (reason) {
    case "terminal_exited":
      return tr(locale, "终端进程已退出，已保留快照画面", "The terminal process exited; the snapshot is kept");
    case "policy_closed":
      return tr(locale, "实时连接被策略关闭", "The live connection was closed by policy");
    case "protocol_error":
      return tr(locale, "实时协议校验失败", "Live protocol verification failed");
    case "ticket_unauthorized":
      return tr(locale, "登录已失效，请重新登录后再看实时屏幕", "Session expired — sign in again to watch the live screen");
    case "ticket_forbidden":
      return tr(locale, "无权查看此终端的实时屏幕（403）", "Not allowed to watch this terminal's live screen (403)");
    case "ticket_not_found":
      return tr(locale, "终端不存在或已移除（404）", "The terminal does not exist or was removed (404)");
    case "ticket_rate_limited":
      return tr(locale, "连接过于频繁，请稍后重试（429）", "Too many connections — please retry shortly (429)");
    case "ticket_unavailable":
      return tr(locale, "实时服务暂不可用（503）", "The live service is temporarily unavailable (503)");
    case "ticket_server_error":
      return tr(locale, "实时服务出错（5xx）", "The live service returned an error (5xx)");
    case "ticket_bad_request":
      return tr(locale, "终端地址无效（400）", "Invalid terminal address (400)");
    case "retries_exhausted":
      return tr(locale, "多次自动重连均失败", "Automatic reconnect failed after several attempts");
    case "network_error":
      return tr(locale, "网络连接失败", "Network connection failed");
    case "drain":
    case "service_restart":
    case "bad_gateway":
    case "internal_error":
    case "going_away":
    case "abnormal_closure":
      return tr(locale, "实时连接中断", "The live connection was interrupted");
    case "idle":
    case "connecting":
    case "ready":
    case "canceled":
      return tr(locale, "实时屏幕不可用", "The live screen is unavailable");
  }
}

export interface AgentScreenPanelProps {
  selectedAddress: string;
  selectedSummary: DiscoveredTerminal | null;
  scopedSnapshotState: SnapshotLoadState;
  activeSnapshot: TuiSnapshot | null;
  parsedStyledLines: StyledSpan[][] | null;
  /** The terminal's one status pill, or null before its first screen. */
  status: AgentStatusPill | null;
  isReadOnly: boolean;
  /** Override whether Owner can open ephemeral interactive ttyd (independent of composer read-only). */
  canOpenTtyd?: boolean;
  directKeyboard: boolean;
  /** What the screen on show can take from Direct Keyboard. */
  directKeyboardSupport: DirectKeyboardSupport;
  /** What Direct Keyboard has to say right now, or null. Independent of the
   * composer's action result, which never replaces it. */
  directKeyNotice: string | null;
  viewportFocused: boolean;
  onToggleDirectKeyboard: () => void;
  /** Told the terminal screen element when it enters the document, and null
   * in the commit that takes it out. Must keep its identity across renders. */
  viewportRef: (node: HTMLDivElement | null) => void;
  onViewportFocusChange: (focused: boolean) => void;
  onViewportKeyDown: (ev: KeyboardEvent<HTMLDivElement>) => void;
  /** Capabilities of the selected terminal; choice clicks inherit the same
   * guarded-key gating as the composer's chord pills. */
  capabilities: ActionCapabilities;
  /** A guarded action (choice/chord/text) is already in flight. */
  actionSubmitting: boolean;
  /** Activate one rendered TUI choice through its guarded chord sequence. */
  onChoiceClick: (choice: TuiChoice) => void;
  /** Track 2B: true = the @xterm live observe layer is mounted (default);
   *  false = the classic snapshot `<pre>` is the sole screen. */
  observeLive: boolean;
  /** Switch between the Live xterm viewport and the Snapshot-only screen. */
  onObserveModeChange: (live: boolean) => void;
  /** R2 P1-8 responsive visibility gate from the console: true on a wide
   *  desktop viewport or when the mobile detail pane is open with a
   *  selection. False unmounts the observe layer entirely (mobile list with
   *  no detail -> zero WebSocket). */
  observeVisible: boolean;
  /** R2 P1-3/P1-7: reports the EFFECTIVE live gate (scope matches selection,
   *  Live mode, visible, Direct Keyboard off) so the parent can choose the
   *  5000 ms live poll vs the 2000 ms snapshot cadence. */
  onAttachLiveChange?: (live: boolean) => void;
  /** The WS reported a 1000 terminal-exited close: refresh the snapshot. */
  onAttachTerminalExited?: () => void;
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
  canOpenTtyd,
  directKeyboard,
  directKeyboardSupport,
  directKeyNotice,
  viewportFocused,
  onToggleDirectKeyboard,
  viewportRef,
  onViewportFocusChange,
  onViewportKeyDown,
  capabilities,
  actionSubmitting,
  onChoiceClick,
  observeLive,
  onObserveModeChange,
  observeVisible,
  onAttachLiveChange,
  onAttachTerminalExited,
  locale,
}: AgentScreenPanelProps) {
  const machine = terminalMachine(selectedAddress);
  const standaloneHref = hashFor({ view: "terminal", detail: selectedAddress });
  const carrier = selectedSummary ? terminalCarrier(selectedSummary) : null;
  const controlMode = selectedSummary ? terminalControlMode(selectedSummary) : null;
  const isFullPty = selectedSummary === null || isFullPtyTerminal(selectedSummary);
  const canToggleTtyd =
    canOpenTtyd ??
    (!isReadOnly && selectedSummary !== null && supportsInteractiveTtyd(selectedSummary));
  const supportsLive = selectedSummary === null || supportsLiveAttach(selectedSummary);
  const carrierBadge = carrier ? carrierBadgeLabel(carrier) : null;
  const modeBadge = controlMode ? controlModeBadge(controlMode, locale) : null;
  const t3DeepLink =
    carrier?.kind === "t3_thread" && isSafeHttpUrl(carrier.link) ? carrier.link : null;
  const directKeyboardHintId = useId();
  const directToggleRef = useRef<HTMLButtonElement>(null);
  const viewportNodeRef = useRef<HTMLDivElement | null>(null);
  const attachViewport = useCallback(
    (node: HTMLDivElement | null) => {
      viewportNodeRef.current = node;
      viewportRef(node);
    },
    [viewportRef],
  );

  // Track 2B R2 P1-3: attach state is SCOPED to {address, generation}. The
  // keyed viewport (`${attachScope.address}:${attachScope.generation}`) owns
  // the controller; the panel owns the ADT for the toolbar badge and the
  // compact notice strip. A selection change resets the scope during render
  // (React's adjusted-state-on-prop-change pattern) and bumps generation so
  // the old controller is unmounted/closed before the new address attaches;
  // manual Retry bumps generation with a fresh ticket for the same address.
  const [attachScope, setAttachScope] = useState<{ address: string; generation: number }>({
    address: selectedAddress,
    generation: 0,
  });
  const [interactiveTtyd, setInteractiveTtyd] = useState(false);
  const [attachState, setAttachState] = useState<AttachConnectionState>({
    kind: "connecting",
    reason: "connecting",
    canRetry: false,
    attempt: 1,
    maxAttempts: ATTACH_MAX_ATTEMPTS,
  });
  const prevSelectedAddressRef = useRef(selectedAddress);
  if (prevSelectedAddressRef.current !== selectedAddress) {
    prevSelectedAddressRef.current = selectedAddress;
    if (interactiveTtyd) {
      setInteractiveTtyd(false);
    }
    setAttachScope((scope) => ({ address: selectedAddress, generation: scope.generation + 1 }));
    setAttachState({
      kind: "connecting",
      reason: "connecting",
      canRetry: false,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    });
  }
  const effectiveInteractiveTtyd = canToggleTtyd && interactiveTtyd;
  if (interactiveTtyd && !canToggleTtyd) {
    setInteractiveTtyd(false);
  }
  const effectiveObserveLive = observeLive && supportsLive;
  // R3 P2-1: the toolbar badge / Retry / notice / layer all read the
  // EFFECTIVE state, and the effective live gate is exactly this prop-level
  // predicate (scope match is folded into effectiveAttachState below).
  const attachGateOpen = effectiveObserveLive && observeVisible && !directKeyboard;
  // Clear/bump the scoped attach on EVERY gate edge (Live<->Snapshot, the
  // responsive visibility gate, Direct Keyboard arm/disarm, or ttyd toggle).
  const prevAttachGateOpenRef = useRef(attachGateOpen);
  const prevInteractiveTtydRef = useRef(effectiveInteractiveTtyd);
  if (
    prevAttachGateOpenRef.current !== attachGateOpen ||
    prevInteractiveTtydRef.current !== effectiveInteractiveTtyd
  ) {
    prevAttachGateOpenRef.current = attachGateOpen;
    prevInteractiveTtydRef.current = effectiveInteractiveTtyd;
    setAttachState({
      kind: "connecting",
      reason: "connecting",
      canRetry: false,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    });
    setAttachScope((scope) => ({ address: selectedAddress, generation: scope.generation + 1 }));
  }
  const handleAttachRetry = useCallback(() => {
    setAttachState({
      kind: "connecting",
      reason: "connecting",
      canRetry: false,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    });
    setAttachScope((scope) => ({ ...scope, generation: scope.generation + 1 }));
  }, []);

  // The EFFECTIVE state is idle whenever the scoped viewport is not the
  // visible live surface: address mismatch (scope reset in flight), Snapshot
  // mode, the responsive visibility gate (mobile list / closed detail), or
  // Direct Keyboard owning the guarded snapshot. The strip and the parent's
  // poll cadence both read this derivation.
  const effectiveAttach = effectiveAttachState({
    scopeAddress: attachScope.address,
    selectedAddress,
    viewMode: effectiveObserveLive ? "live" : "snapshot",
    observeVisible,
    directKeyboard,
    state: attachState,
  });
  const effectiveLive = effectiveAttach.kind === "live";
  useEffect(() => {
    onAttachLiveChange?.(effectiveLive);
  }, [effectiveLive, onAttachLiveChange]);

  // Keep focus state true while focus moves inside the screen group (e.g.
  // into xterm's helper textarea); only a related target outside the group
  // ends the Direct Keyboard focus window. The parentNode walk is the
  // MiniDom-compatible containment check (no reliance on Element.contains).
  const handleViewportBlur = (event: ReactFocusEvent<HTMLDivElement>) => {
    const next = event.relatedTarget as Node | null | undefined;
    if (next) {
      let node: Node | null = next;
      while (node) {
        if (node === viewportNodeRef.current) return;
        node = node.parentNode;
      }
    }
    onViewportFocusChange(false);
  };

  // Presentation-only width mode. "fit" scales the monospace font in half-pixel
  // steps inside a readable 9.5–12px band so the snapshot's column count stays
  // on one line (200-column box borders never tear); "1:1" keeps the native
  // 12px and the viewport scrolls horizontally. This never resizes the PTY:
  // herdr-core keeps its own column count and the multi-observer contract.
  const [widthMode, setWidthMode] = useState<ObserveWidthMode>("fit");
  const [viewportContentWidthPx, setViewportContentWidthPx] = useState<number | null>(
    null,
  );
  const charAdvanceRatioRef = useRef<number>(MONO_CHAR_ADVANCE_RATIO);
  // Roving-tabindex radio buttons: Arrow keys move the selection and focus.
  const widthRadioRefs = useRef<Record<ObserveWidthMode, HTMLButtonElement | null>>({
    fit: null,
    "one-to-one": null,
  });

  const handleWidthRadioKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const next = nextRadioValue(WIDTH_MODES, widthMode, event.key);
    if (next === null) return;
    event.preventDefault();
    setWidthMode(next);
    widthRadioRefs.current[next]?.focus();
  };

  useEffect(() => {
    const node = viewportNodeRef.current;
    if (!node) return;
    const measure = () => {
      const nextWidth = measureContentWidthPx(node, 28);
      if (nextWidth !== null) {
        setViewportContentWidthPx(nextWidth);
      }
      charAdvanceRatioRef.current = measureCharAdvanceRatio();
    };
    measure();
    if (typeof ResizeObserver !== "undefined") {
      const observer = new ResizeObserver(measure);
      observer.observe(node);
      return () => observer.disconnect();
    }
    window.addEventListener("resize", measure);
    return () => window.removeEventListener("resize", measure);
  }, []);

  const fitFontSize =
    widthMode === "fit" && viewportContentWidthPx !== null && activeSnapshot
      ? fitScreenFontSize(
          viewportContentWidthPx,
          activeSnapshot.cols,
          charAdvanceRatioRef.current,
        )
      : 12;

  // Escape turns Direct Keyboard off from inside the viewport, which then stops
  // being a tab stop; hand focus to the toggle so it stays on a real control.
  useEffect(() => {
    if (!directKeyboard && document.activeElement === viewportNodeRef.current) {
      directToggleRef.current?.focus();
    }
  }, [directKeyboard]);

  return (
    <>
      <Card>
        {/* Name and status lead and never give way; the screen's facts wrap
            below them on a narrow screen. */}
        <header className="flex min-h-10 flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2">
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
              <Badge tone="neutral" className="shrink-0">{tr(locale, "外部", "External")}</Badge>
            ) : null}
            {carrierBadge && (
              <Badge tone="info" className="shrink-0">
                {carrierBadge}
              </Badge>
            )}
            {modeBadge && (
              <Badge tone={modeBadge.tone} className="shrink-0">
                {modeBadge.label}
              </Badge>
            )}
            {t3DeepLink && (
              <a
                href={t3DeepLink}
                target="_blank"
                rel="noopener noreferrer"
                className={cx(
                  "inline-flex items-center gap-1 rounded border border-surface-border bg-surface px-2 py-0.5 font-mono text-micro text-info transition-colors hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <ExternalLink size={11} aria-hidden="true" />
                <span>{tr(locale, "打开 T3 线程", "Open in T3")}</span>
              </a>
            )}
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
            <div className="tnum ml-auto flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-micro text-muted-foreground">
              {activeSnapshot.agent && <span>{activeSnapshot.agent}</span>}
              <span>
                {activeSnapshot.cols}×{activeSnapshot.rows}
              </span>
              {selectedSummary && <span>T{selectedSummary.turn}</span>}
              <span
                className="min-w-0 truncate text-faint-foreground select-all"
                title={tr(
                  locale,
                  "屏幕版本：带校验的按键只在画面仍是这一版时生效",
                  "Screen version: checked keys only land while the screen is still this one",
                )}
              >
                guard {activeSnapshot.guard}
              </span>
            </div>
          ) : (
            <span className="ml-auto text-caption text-muted-foreground">{tr(locale, "加载中…", "Loading…")}</span>
          )}
        </header>

        {scopedSnapshotState.kind === "error" && (
          <div className="border-t border-surface-border bg-fail-tint px-4 py-2 text-caption text-destructive">
            {scopedSnapshotState.message}
          </div>
        )}
      </Card>

      {/* Terminal Screen Viewport (`data-theme="dark"` required alongside `bg-terminal` per contrast.mjs) */}
      <section
        data-theme="dark"
        aria-label={tr(locale, "终端实时屏幕", "Live terminal screen")}
        className="flex min-h-[260px] flex-1 flex-col overflow-hidden rounded-card md:min-h-[320px] border border-surface-border bg-terminal shadow-card"
      >
        <header className="flex min-h-9 shrink-0 flex-wrap items-center gap-2 border-b border-white/[0.08] px-3.5 py-1.5 text-caption">
          <span className="font-medium text-foreground">
            {tr(locale, "屏幕", "Screen")}
          </span>
          {activeSnapshot?.fidelity.fidelity === "plain_text_only" && (
            <span
              className="rounded border border-warning/40 px-1.5 py-px text-micro text-warning"
              title={tr(
                locale,
                "此终端只提供纯文本画面，看不到当前选中项：需要画面校验的按键已停用。",
                "This terminal only gives a plain-text screen, so the selection is not visible: keys that need a screen check are off.",
              )}
            >
              {tr(locale, "纯文本画面", "Plain-text screen")}
            </span>
          )}
          {!isReadOnly && (
            <button
              ref={directToggleRef}
              type="button"
              data-direct-kbd-toggle=""
              onClick={onToggleDirectKeyboard}
              aria-pressed={directKeyboard}
              className={cx(
                "inline-flex items-center gap-1 rounded border px-2 py-0.5 font-mono text-micro transition-colors pointer-coarse:h-9",
                directKeyboard
                  ? viewportFocused
                    ? "border-success bg-ok-tint text-success"
                    : "border-info/50 bg-info-tint text-info"
                  : "border-white/15 text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
              title={tr(
                locale,
                "开启此开关并聚焦下方终端屏幕，可把按键（字母、数字、Enter/Tab/方向键、Ctrl 组合键）逐键透传给 Herdr 终端，绝不提交文本；带 Shift 的符号与非 ASCII 字符请用文本输入框。按 Esc 或 Shift+Tab 离开",
                "Turn this on and focus the terminal screen below to forward keys (letters, digits, Enter/Tab/arrows, Ctrl chords) to the Herdr terminal one key at a time; it never submits text. Use the text composer for shifted symbols and non-ASCII characters. Escape or Shift+Tab leaves",
              )}
            >
              <Keyboard size={11} />
              {directKeyboard
                ? viewportFocused
                  ? tr(locale, "直接键盘已聚焦", "Direct kbd focused")
                  : tr(locale, "直接键盘就绪", "Direct kbd ready")
                : tr(locale, "直接键盘已关闭", "Direct kbd off")}
            </button>
          )}
          {!isReadOnly && directKeyboard && (
            <span
              data-direct-kbd-snapshot-hint=""
              className="inline-flex items-center rounded border border-info/40 bg-info-tint px-1.5 py-0.5 font-mono text-micro text-info"
            >
              {tr(
                locale,
                "直接键盘使用校验快照",
                "Direct kbd uses guarded snapshot",
              )}
            </span>
          )}
          {!isReadOnly && directKeyboard && (
            <span
              id={directKeyboardHintId}
              className="font-mono text-micro text-muted-foreground"
            >
              {tr(
                locale,
                "直接键盘已开启。按 Esc 或 Shift+Tab 离开。",
                "Direct Keyboard active. Press Escape or Shift+Tab to leave.",
              )}
              {directKeyboardSupport === "interrupt_only" && (
                <span className="text-warning">
                  {" "}
                  {tr(
                    locale,
                    "纯文本画面看不到当前选中项：按键（含 Enter）一律不发送，仅 Ctrl+C（中断）可用。",
                    "A plain-text screen cannot show the selection: no key is sent, Enter included; only Ctrl+C (interrupt) works.",
                  )}
                </span>
              )}
              {directKeyboardSupport === "stale_guard" && (
                <span className="text-warning">
                  {" "}
                  {tr(
                    locale,
                    "上一个动作之后的屏幕快照尚未刷新成功：按键暂不发送，仅 Ctrl+C（中断）可用。请等待下一次快照刷新，或点击「刷新」。",
                    "The screen snapshot after the last action has not been refreshed: no key is sent for now, only Ctrl+C (interrupt) works. Wait for the next snapshot refresh or click Refresh.",
                  )}
                </span>
              )}
              {directKeyboardSupport === "none" && (
                <span className="text-warning">
                  {" "}
                  {tr(
                    locale,
                    "此终端当前不能接收按键。",
                    "This terminal cannot take keys right now.",
                  )}
                </span>
              )}
            </span>
          )}
          {canToggleTtyd && (
            <button
              type="button"
              data-ttyd-toggle=""
              aria-pressed={effectiveInteractiveTtyd}
              onClick={() => {
                const next = !effectiveInteractiveTtyd;
                setInteractiveTtyd(next);
                if (next && !observeLive) {
                  onObserveModeChange(true);
                }
              }}
              className={cx(
                "inline-flex items-center gap-1 rounded border px-2 py-0.5 font-mono text-micro transition-colors pointer-coarse:h-9",
                effectiveInteractiveTtyd
                  ? "border-warning bg-wait-tint text-warning"
                  : "border-white/15 text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
              title={tr(
                locale,
                "按需为该 tmux 面板拉起临时 ttyd 交互终端（关闭即销毁）",
                "Launch an ephemeral on-demand ttyd PTY for this tmux pane (destroyed on close)",
              )}
            >
              <SquareTerminal size={11} aria-hidden="true" />
              {effectiveInteractiveTtyd
                ? tr(locale, "关闭临时 ttyd", "Close ttyd")
                : tr(locale, "开启临时 ttyd", "Temp ttyd")}
            </button>
          )}
          {directKeyNotice !== null && (
            <span
              role="status"
              aria-live="polite"
              className="basis-full font-mono text-micro text-warning"
            >
              {directKeyNotice}
            </span>
          )}
          <div
            data-screen-toolbar-actions=""
            className="ml-auto flex min-w-0 max-w-full flex-wrap items-center gap-2"
          >
            {/* Track 2B: Live @xterm observe stream vs the classic snapshot.
                Default is Live when a WebSocket exists (AgentsConsoleView).
                A plain segmented pair (aria-pressed) keeps the screen group
                as the only role="group" in this panel for the rendered harness. */}
            {supportsLive ? (
              <div className="inline-flex items-center rounded border border-white/15 p-px font-mono text-micro">
                <button
                  type="button"
                  data-observe-mode="live"
                  aria-pressed={observeLive}
                  onClick={() => onObserveModeChange(true)}
                  title={tr(
                    locale,
                    "实时：通过只读 WebSocket 观看终端画面，浏览器只回传 ack；按键仍走下方直接键盘/指令框",
                    "Live: watch the terminal over a read-only WebSocket; the browser only sends acks. Keys still go through Direct Keyboard / the composer below",
                  )}
                  className={cx(
                    "rounded px-1.5 py-0.5 transition-colors pointer-coarse:min-h-8",
                    observeLive
                      ? "bg-info-tint font-semibold text-info"
                      : "text-muted-foreground hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  {tr(locale, "实时", "Live")}
                </button>
                <button
                  type="button"
                  data-observe-mode="snapshot"
                  aria-pressed={!observeLive}
                  onClick={() => {
                    setInteractiveTtyd(false);
                    onObserveModeChange(false);
                  }}
                  title={tr(
                    locale,
                    "快照：只显示轮询得到的终端画面文本（2 秒刷新），不建立实时连接",
                    "Snapshot: show polled terminal screen text only (2s refresh) with no live connection",
                  )}
                  className={cx(
                    "rounded px-1.5 py-0.5 transition-colors pointer-coarse:min-h-8",
                    !observeLive
                      ? "bg-info-tint font-semibold text-info"
                      : "text-muted-foreground hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  {tr(locale, "快照", "Snapshot")}
                </button>
              </div>
            ) : (
              <span
                data-observe-mode="snapshot"
                className="inline-flex items-center rounded border border-white/15 px-1.5 py-0.5 font-mono text-micro text-muted-foreground"
              >
                {tr(locale, "快照观测", "Snapshot observe")}
              </span>
            )}
            {attachGateOpen && (() => {
              const safeDetail = sanitizeAttachDetail(effectiveAttach.reason, effectiveAttach.detail);
              return (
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
                  {attachBadgeLabel(effectiveAttach, locale, effectiveInteractiveTtyd)}
                </span>
              );
            })()}
            {attachGateOpen && (
              <button
                type="button"
                data-attach-retry
                onClick={handleAttachRetry}
                disabled={effectiveAttach.kind !== "fallback" || !effectiveAttach.canRetry}
                title={tr(locale, "重新连接实时屏幕（使用新票据）", "Reconnect the live screen with a fresh ticket")}
                className={cx(
                  "inline-flex items-center gap-1 rounded border border-white/15 px-2 py-0.5 font-mono text-micro text-muted-foreground transition-colors hover:text-foreground pointer-coarse:h-9",
                  "disabled:cursor-not-allowed disabled:opacity-50",
                  FOCUS_RING,
                )}
              >
                <RefreshCw
                  size={11}
                  className={effectiveAttach.kind === "reconnecting" ? "animate-spin" : undefined}
                />
                {tr(locale, "重连", "Retry")}
              </button>
            )}
            <a
              href={standaloneHref}
              data-open-standalone-terminal=""
              title={tr(locale, "全屏独立界面打开终端", "Open full-viewport standalone terminal")}
              className={cx(
                "inline-flex items-center gap-1 rounded border border-white/15 px-2 py-0.5 font-mono text-micro text-muted-foreground transition-colors hover:text-foreground pointer-coarse:h-9",
                FOCUS_RING,
              )}
            >
              <SquareTerminal size={11} aria-hidden="true" />
              <span>{tr(locale, "独立界面", "Standalone")}</span>
            </a>
            <a
              href={standaloneHref}
              target="_blank"
              rel="noopener noreferrer"
              data-open-terminal-tab=""
              title={tr(locale, "在新浏览器标签页打开终端", "Open terminal in a new tab")}
              className={cx(
                "inline-flex items-center gap-1 rounded border border-white/15 px-1.5 py-0.5 font-mono text-micro text-muted-foreground transition-colors hover:text-foreground pointer-coarse:h-9",
                FOCUS_RING,
              )}
            >
              <ExternalLink size={11} aria-hidden="true" />
              <span className="hidden xl:inline">{tr(locale, "新标签", "Tab")}</span>
            </a>
            <div
              role="radiogroup"
              aria-label={tr(locale, "屏幕宽度模式", "Screen width mode")}
              onKeyDown={handleWidthRadioKeyDown}
              className="inline-flex items-center rounded border border-white/15 p-px font-mono text-micro"
            >
              <button
                ref={(node) => {
                  widthRadioRefs.current.fit = node;
                }}
                type="button"
                role="radio"
                data-radio-value="fit"
                aria-checked={widthMode === "fit"}
                tabIndex={widthMode === "fit" ? 0 : -1}
                onClick={() => setWidthMode("fit")}
                title={tr(
                  locale,
                  "适应宽度：在 9.5–12px 间自动选择字号，让最宽的一行完整显示；仍放不下时可横向滚动",
                  "Fit width: choose a font size between 9.5–12px so the widest line stays intact; scroll horizontally if it still does not fit",
                )}
                className={cx(
                  "rounded px-1.5 py-0.5 transition-colors pointer-coarse:min-h-8",
                  widthMode === "fit"
                    ? "bg-info-tint font-semibold text-info"
                    : "text-muted-foreground hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                {tr(locale, "适应", "Fit")}
              </button>
              <button
                ref={(node) => {
                  widthRadioRefs.current["one-to-one"] = node;
                }}
                type="button"
                role="radio"
                data-radio-value="one-to-one"
                aria-checked={widthMode === "one-to-one"}
                tabIndex={widthMode === "one-to-one" ? 0 : -1}
                onClick={() => setWidthMode("one-to-one")}
                title={tr(
                  locale,
                  "1:1：固定 12px 原始字号，按终端列数横向滚动查看",
                  "1:1: fixed 12px native size; scroll horizontally across the terminal columns",
                )}
                className={cx(
                  "rounded px-1.5 py-0.5 transition-colors pointer-coarse:min-h-8",
                  widthMode === "one-to-one"
                    ? "bg-info-tint font-semibold text-info"
                    : "text-muted-foreground hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                1:1
              </button>
            </div>
            {scopedSnapshotState.kind === "ready" && (
              <span className="inline-flex items-center gap-1 font-mono text-micro text-faint-foreground">
                <Clock size={11} />
                {relativeTime(scopedSnapshotState.capturedAtMs, locale)}
              </span>
            )}
          </div>
        </header>

        {/* R2 P1-7: compact inline attach notice strip. The opaque fallback
            overlay is deleted: the guarded snapshot stays mounted, visible
            and scrollable underneath; this strip states the EFFECTIVE attach
            state and offers Retry exactly when the reason is retryable. The
            derivation already folds in scope match, Live mode, the responsive
            visibility gate and Direct Keyboard. R3 P2-1: the strip (like
            the badge/Retry/layer) is gated on the same attachGateOpen and
            reads ONLY effectiveAttach — never the raw scoped ADT. */}
        {attachGateOpen && effectiveAttach.kind !== "live" && (() => {
          const diagnostic =
            effectiveAttach.kind === "fallback"
              ? diagnoseAttachFailure(effectiveAttach, selectedAddress, locale)
              : null;
          const safeDetail = sanitizeAttachDetail(effectiveAttach.reason, effectiveAttach.detail);
          return (
            <div
              className="agent-observe-notice"
              data-attach-fallback=""
              data-attach-notice={effectiveAttach.kind}
              data-attach-state={effectiveAttach.kind}
              data-attach-reason={effectiveAttach.reason}
              // Only a terminal failure is assertively announced. Connecting /
              // reconnecting are transient visual status (R1's status pills had
              // no ARIA role); a role="alert" on the initial connecting render
              // would also hijack the console's global alert collections.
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
                {safeDetail ? (
                  <span className="agent-observe-notice-detail" title={safeDetail}>
                    {safeDetail}
                  </span>
                ) : null}
                {diagnostic && (
                  <span className="mt-0.5 block text-[11px] text-muted-foreground">
                    {diagnostic.hint}
                  </span>
                )}
              </span>
              {diagnostic?.suggestSnapshot && (
                <button
                  type="button"
                  data-attach-fallback-snapshot=""
                  onClick={() => onObserveModeChange(false)}
                  className={cx("agent-observe-notice-retry", FOCUS_RING)}
                >
                  {tr(locale, "切到快照", "Use snapshot")}
                </button>
              )}
              <a
                href={standaloneHref}
                data-attach-fallback-standalone=""
                className={cx("agent-observe-notice-retry", FOCUS_RING)}
              >
                <ExternalLink size={11} aria-hidden="true" />
                {tr(locale, "独立界面打开", "Pop out")}
              </a>
              {effectiveAttach.canRetry && (
                <button
                  type="button"
                  data-attach-fallback-retry
                  onClick={handleAttachRetry}
                  className={cx("agent-observe-notice-retry", FOCUS_RING)}
                >
                  <RefreshCw size={12} />
                  {tr(locale, "重试", "Retry")}
                </button>
              )}
            </div>
          );
        })()}

        <div className="relative min-h-0 flex-1">
          {/* Snapshot underlay — and the active Direct Keyboard surface
              (R2 P1-1/P1-2): while Direct Keyboard is on the xterm layer is
              unmounted and this guarded snapshot group is the sole screen and
              the tab/key target. It is always mounted so the snapshot remains
              visible, uncovered and scrollable whenever the effective live
              state is not `live`. */}
          <div
            ref={attachViewport}
            data-screen-snapshot=""
            role="group"
            aria-label={tr(locale, "终端屏幕", "Terminal screen")}
            aria-describedby={
              directKeyboard && !isReadOnly ? directKeyboardHintId : undefined
            }
            tabIndex={directKeyboard && !isReadOnly ? 0 : -1}
            onFocus={() => onViewportFocusChange(true)}
            onBlur={handleViewportBlur}
            onKeyDown={onViewportKeyDown}
            className={cx(
              "absolute inset-0 overflow-auto scroll-smooth px-3.5 py-3 font-mono text-[12px] leading-5 text-terminal-foreground outline-none",
              directKeyboard && viewportFocused && "ring-1 ring-inset ring-ring",
            )}
          >
            {activeSnapshot === null ? (
              <div className="grid h-36 place-items-center text-caption text-faint-foreground">
                {tr(locale, "正在获取屏幕…", "Loading screen…")}
              </div>
            ) : parsedStyledLines !== null ? (
              <pre
                className="whitespace-pre font-[inherit]"
                style={{ fontSize: fitFontSize }}
              >
                {parsedStyledLines.length === 0 ? (
                  <span className="text-faint-foreground">
                    {tr(locale, "（空屏幕）", "(empty screen)")}
                  </span>
                ) : (
                  parsedStyledLines.map((spans, lineIdx) => (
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
              <pre
                className="whitespace-pre font-[inherit]"
                style={{ fontSize: fitFontSize }}
              >
                {activeSnapshot.plain_lines.length === 0
                  ? " "
                  : activeSnapshot.plain_lines.map((line, lineIdx) => (
                      <div key={lineIdx} className="min-h-5">
                        {line || " "}
                      </div>
                    ))}
              </pre>
            )}
          </div>

          {/* Strictly passive live layer (R2 P1-2/P1-4/P1-7; R3 P1). Mounted
              only for the effective open gate AND while the controller is in
              a phase that owns a live/recovering xterm surface: connecting,
              live or reconnecting. On fallback — including a post-ready 1000
              terminal_exited or retries_exhausted — the viewport UNMOUNTS
              even after a prior ready, so no frozen opaque xterm host can
              linger with data-xterm-live="1"; the compact notice + Retry
              own recovery and the snapshot underlay is the sole screen.
              The keyed session remounts on address/generation change so
              every reconnect-ready disposes the old Terminal, replaces host
              children and creates a fresh Terminal at the new dims. The host
              stays hidden (visibility + pointer-events) until the state
              funnel marks data-xterm-live="1". The layer itself is
              pointer-transparent; only the live xterm host accepts
              pointer/selection events. */}
          {attachGateOpen &&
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
                key={`${attachScope.address}:${attachScope.generation}:${effectiveInteractiveTtyd ? "ttyd" : "observe"}`}
                address={attachScope.address}
                widthMode={widthMode}
                interactive={effectiveInteractiveTtyd}
                onStateChange={setAttachState}
                onTerminalExited={onAttachTerminalExited}
              />
            </div>
          )}
        </div>

        {activeSnapshot && activeSnapshot.choices.length > 0 && (
          <div className="shrink-0 border-t border-white/[0.08] bg-white/[0.03] px-3.5 py-2">
            <div className="mb-1 text-micro font-medium text-muted-foreground">
              {tr(locale, "可选项", "Choices")}
            </div>
            <div className="flex flex-wrap gap-1.5">
              {activeSnapshot.choices.map((choice) => {
                // The chord sequence is pure and deterministic against this
                // exact snapshot; a null result means the click must not send
                // a blind navigation sequence.
                const chords = choiceClickChords(activeSnapshot, choice);
                const guardReason = capabilities.guarded.allowed
                  ? null
                  : capabilities.guarded.message;
                const disabledReason = !isFullPty
                  ? tr(
                      locale,
                      "外部观测终端不支持审批/按键注入",
                      "External observed agents do not support approvals or key injection",
                    )
                  : isReadOnly
                    ? tr(locale, "只读会话不能发送按键", "Keys cannot be sent in a read-only session")
                    : actionSubmitting
                    ? tr(locale, "上一个动作仍在送达，请稍候", "The previous action is still being delivered")
                    : guardReason
                      ? guardReason
                      : chords === null
                        ? tr(
                            locale,
                            "无法从当前选中项推算方向键序列，请在下方「终端按键 / 接管」抽屉中手动发送",
                            "Cannot derive arrow chords from the current selection; use the Keys drawer below",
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
                      "inline-flex items-center gap-1.5 rounded border px-2 py-0.5 font-mono text-micro transition-colors",
                      choice.selected
                        ? "border-info bg-info-tint font-semibold text-info"
                        : "border-white/15 text-muted-foreground hover:border-info/60 hover:text-foreground",
                      "disabled:cursor-not-allowed disabled:opacity-50",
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
