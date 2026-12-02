import { Clock, Keyboard, SquareTerminal } from "lucide-react";
import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";

import {
  choiceClickChords,
  type ActionCapabilities,
  type DirectKeyboardSupport,
  type DiscoveredTerminal,
  type SnapshotLoadState,
  type StyledSpan,
  type TuiChoice,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import {
  fitScreenFontSize,
  MONO_CHAR_ADVANCE_RATIO,
  nextRadioValue,
  spanClassName,
  type AgentStatusPill,
} from "./agentConsoleHelpers";

/** The two presentation-width modes, in radiogroup arrow order. */
const WIDTH_MODES = ["fit", "one-to-one"] as const;
type WidthMode = (typeof WIDTH_MODES)[number];

export interface AgentScreenPanelProps {
  selectedAddress: string;
  selectedSummary: DiscoveredTerminal | null;
  scopedSnapshotState: SnapshotLoadState;
  activeSnapshot: TuiSnapshot | null;
  parsedStyledLines: StyledSpan[][] | null;
  /** The terminal's one status pill, or null before its first screen. */
  status: AgentStatusPill | null;
  isReadOnly: boolean;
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
  locale,
}: AgentScreenPanelProps) {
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

  // Presentation-only width mode. "fit" scales the monospace font in half-pixel
  // steps inside a readable 9.5–12px band so the snapshot's column count stays
  // on one line (200-column box borders never tear); "1:1" keeps the native
  // 12px and the viewport scrolls horizontally. This never resizes the PTY:
  // herdr-core keeps its own column count and the multi-observer contract.
  const [widthMode, setWidthMode] = useState<WidthMode>("fit");
  const [viewportContentWidthPx, setViewportContentWidthPx] = useState<number | null>(
    null,
  );
  const charAdvanceRatioRef = useRef<number>(MONO_CHAR_ADVANCE_RATIO);
  // Roving-tabindex radio buttons: Arrow keys move the selection and focus.
  const widthRadioRefs = useRef<Record<WidthMode, HTMLButtonElement | null>>({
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
      const clientWidth = typeof node.clientWidth === "number" ? node.clientWidth : 0;
      let paddingX = 28; // the viewport's px-3.5 is 14px per side at 16px root
      if (typeof getComputedStyle === "function") {
        const computed = getComputedStyle(node);
        const paddingLeft = Number.parseFloat(computed.paddingLeft);
        const paddingRight = Number.parseFloat(computed.paddingRight);
        if (Number.isFinite(paddingLeft) && Number.isFinite(paddingRight)) {
          paddingX = paddingLeft + paddingRight;
        }
      }
      if (clientWidth > 0) {
        setViewportContentWidthPx(Math.max(0, clientWidth - paddingX));
      }
      // Refine the cell advance ratio with a real canvas measure when the
      // platform offers one; the 0.6em mono-stack estimate is the fallback.
      try {
        const canvas = document.createElement("canvas");
        const ctx =
          typeof canvas.getContext === "function" ? canvas.getContext("2d") : null;
        if (ctx) {
          ctx.font =
            '12px ui-monospace, "SFMono-Regular", "SF Mono", "JetBrains Mono", Menlo, Consolas, "DejaVu Sans Mono", "Liberation Mono", monospace';
          const measured = ctx.measureText("0".repeat(100)).width / 100 / 12;
          if (Number.isFinite(measured) && measured > 0.3 && measured < 1.2) {
            charAdvanceRatioRef.current = measured;
          }
        }
      } catch {
        // Canvas measurement is an enhancement; the ratio estimate suffices.
      }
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
            {selectedSummary?.origin.kind === "spawn_managed" ? (
              <Badge tone="purple" className="max-w-full shrink-0">
                Spawn · {selectedSummary.origin.terminal_name}
              </Badge>
            ) : selectedSummary?.origin.kind === "external" ? (
              <Badge tone="neutral" className="shrink-0">{tr(locale, "外部", "External")}</Badge>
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
          {directKeyNotice !== null && (
            <span
              role="status"
              aria-live="polite"
              className="basis-full font-mono text-micro text-warning"
            >
              {directKeyNotice}
            </span>
          )}
          <div className="ml-auto flex shrink-0 flex-wrap items-center gap-2">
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

        <div
          ref={attachViewport}
          role="group"
          aria-label={tr(locale, "终端屏幕", "Terminal screen")}
          aria-describedby={
            directKeyboard && !isReadOnly ? directKeyboardHintId : undefined
          }
          tabIndex={directKeyboard && !isReadOnly ? 0 : -1}
          onFocus={() => onViewportFocusChange(true)}
          onBlur={() => onViewportFocusChange(false)}
          onKeyDown={onViewportKeyDown}
          className={cx(
            "min-h-0 flex-1 overflow-auto scroll-smooth px-3.5 py-3 font-mono text-[12px] leading-5 text-terminal-foreground outline-none",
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
                const disabledReason = isReadOnly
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
