import { Clock, Keyboard, SquareTerminal } from "lucide-react";
import {
  useCallback,
  useEffect,
  useId,
  useRef,
  type KeyboardEvent,
} from "react";

import {
  type DirectKeyboardSupport,
  type DiscoveredTerminal,
  type SnapshotLoadState,
  type StyledSpan,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import { spanClassName, type AgentStatusPill } from "./agentConsoleHelpers";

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
          {scopedSnapshotState.kind === "ready" && (
            <span className="ml-auto inline-flex items-center gap-1 font-mono text-micro text-faint-foreground">
              <Clock size={11} />
              {relativeTime(scopedSnapshotState.capturedAtMs, locale)}
            </span>
          )}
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
            "min-h-0 flex-1 overflow-auto px-3.5 py-3 font-mono text-[12px] leading-5 text-terminal-foreground outline-none",
            directKeyboard && viewportFocused && "ring-1 ring-inset ring-ring",
          )}
        >
          {activeSnapshot === null ? (
            <div className="grid h-36 place-items-center text-caption text-faint-foreground">
              {tr(locale, "正在获取屏幕…", "Loading screen…")}
            </div>
          ) : parsedStyledLines !== null ? (
            <pre className="whitespace-pre-wrap break-words font-[inherit]">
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
            <pre className="whitespace-pre-wrap break-words font-[inherit]">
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
              {activeSnapshot.choices.map((choice) => (
                <span
                  key={`${choice.line_index}:${choice.label}`}
                  className={cx(
                    "inline-flex items-center gap-1.5 rounded border px-2 py-0.5 font-mono text-micro",
                    choice.selected
                      ? "border-info bg-info-tint font-semibold text-info"
                      : "border-white/15 text-muted-foreground",
                  )}
                >
                  {choice.selected && <span>❯</span>}
                  {choice.index !== null && <span>[{choice.index}]</span>}
                  <span>{choice.label}</span>
                </span>
              ))}
            </div>
          </div>
        )}
      </section>
    </>
  );
}
