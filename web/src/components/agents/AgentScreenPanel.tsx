import {
  AlertTriangle,
  Clock,
  Cpu,
  Keyboard,
  SquareTerminal,
  Wrench,
} from "lucide-react";
import {
  useCallback,
  useEffect,
  useId,
  useRef,
  type KeyboardEvent,
} from "react";

import {
  agentSnapshotUrl,
  formatRssKib,
  formatTokenCount,
  type AgentEventsLoadState,
  type AgentEventsViewData,
  type AgentHealth,
  type DirectKeyboardSupport,
  type DiscoveredTerminal,
  type SessionDiscoveryStatus,
  type SnapshotLoadState,
  type StyledSpan,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, CardHeader, FOCUS_RING, cx, tr } from "../ui";
import { Badge, type BadgeTone } from "../ui/badge";
import {
  agentStatusBadge,
  liveStateLabel,
  readModeText,
  spanClassName,
} from "./agentConsoleHelpers";

export interface HealthBadgeMeta {
  label: string;
  detail: string | null;
  tone: BadgeTone;
  live: boolean;
  health?: AgentHealth;
}

export interface DiscoveryStatusBadgeMeta {
  label: string;
  detail: string | null;
  tone: BadgeTone;
  status?: SessionDiscoveryStatus;
}

export interface AgentScreenPanelProps {
  selectedAddress: string;
  selectedSummary: DiscoveredTerminal | null;
  scopedSnapshotState: SnapshotLoadState;
  activeSnapshot: TuiSnapshot | null;
  parsedStyledLines: StyledSpan[][] | null;
  eventsState: AgentEventsLoadState;
  eventsData: AgentEventsViewData | null;
  healthMeta: HealthBadgeMeta | null;
  discoveryStatusMeta: DiscoveryStatusBadgeMeta | null;
  selectedRssKib: number | null;
  selectedChildCount: number | null;
  selectedProcessCount: number | null;
  selectedLeafCommand: string | null;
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
  eventsState,
  eventsData,
  healthMeta,
  discoveryStatusMeta,
  selectedRssKib,
  selectedChildCount,
  selectedProcessCount,
  selectedLeafCommand,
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
      {/* Snapshot Metadata Card */}
      <Card>
        <CardHeader
          icon={<SquareTerminal size={14} />}
          title={
            <span className="flex flex-wrap items-center gap-2">
              <span className="font-mono font-semibold">{selectedAddress}</span>
              {selectedSummary?.origin.kind === "spawn_managed" ? (
                <Badge tone="purple">
                  Spawn · {selectedSummary.origin.terminal_name}
                </Badge>
              ) : selectedSummary?.origin.kind === "external" ? (
                <Badge tone="neutral">External</Badge>
              ) : null}
              {activeSnapshot && (
                <>
                  <Badge
                    tone={agentStatusBadge(activeSnapshot.agent_status).tone}
                    dot
                    live={activeSnapshot.agent_status === "working"}
                  >
                    {agentStatusBadge(activeSnapshot.agent_status).label}
                  </Badge>
                  <Badge tone={liveStateLabel(activeSnapshot.live_state).tone}>
                    {liveStateLabel(activeSnapshot.live_state).label}
                  </Badge>
                </>
              )}
            </span>
          }
          meta={
            activeSnapshot ? (
              <span className="tnum flex flex-wrap items-center gap-2 font-mono text-micro">
                <span>
                  {activeSnapshot.cols}×{activeSnapshot.rows}
                </span>
                {selectedSummary && <span>T{selectedSummary.turn}</span>}
                <span
                  className="rounded bg-inset px-1.5 py-px text-foreground select-all"
                  title={`Endpoint: ${agentSnapshotUrl(selectedAddress)} | guard=${activeSnapshot.guard}`}
                >
                  guard {activeSnapshot.guard}
                </span>
              </span>
            ) : (
              <span>加载中…</span>
            )
          }
        />

        {activeSnapshot && (
          <div className="flex flex-wrap items-center gap-2 px-4 py-2.5 text-caption">
            {activeSnapshot.fidelity.fidelity === "styled_vt" ? (
              <>
                <Badge tone="success" size="md" dot>
                  StyledVt
                </Badge>
                <span className="font-mono text-muted-foreground">
                  cursor{" "}
                  {activeSnapshot.fidelity.cursor
                    ? `(${activeSnapshot.fidelity.cursor.row}, ${activeSnapshot.fidelity.cursor.col})`
                    : "—"}
                </span>
                <span className="text-faint-foreground">·</span>
                <span className="font-mono text-muted-foreground">
                  alt-screen: {activeSnapshot.fidelity.alt_screen ? "on" : "off"}
                </span>
                <span className="text-faint-foreground">·</span>
                <span className="text-success">选区可观测</span>
              </>
            ) : (
              <>
                <Badge tone="warning" size="md" dot>
                  PlainTextOnly
                </Badge>
                <span className="font-mono text-muted-foreground">
                  read_mode={readModeText(activeSnapshot.fidelity)}
                </span>
                <span className="text-faint-foreground">·</span>
                <span className="text-muted-foreground">
                  {activeSnapshot.fidelity.complete
                    ? "complete=true"
                    : "truncated"}
                </span>
                {activeSnapshot.fidelity.why && (
                  <>
                    <span className="text-faint-foreground">·</span>
                    <span className="font-mono text-warning">
                      why={activeSnapshot.fidelity.why}
                    </span>
                  </>
                )}
              </>
            )}

            {activeSnapshot.agent && (
              <Badge tone="neutral">{activeSnapshot.agent}</Badge>
            )}
            {activeSnapshot.rule && (
              <Badge tone="info">rule: {activeSnapshot.rule}</Badge>
            )}
            {activeSnapshot.blocker_visible && (
              <Badge tone="warning" icon={<AlertTriangle size={11} />}>
                blocker_visible
              </Badge>
            )}
            {activeSnapshot.title && (
              <span className="ml-auto max-w-full truncate text-micro text-faint-foreground">
                {activeSnapshot.title}
              </span>
            )}
          </div>
        )}

        {scopedSnapshotState.kind === "error" && (
          <div className="border-t border-surface-border bg-fail-tint px-4 py-2 text-caption text-destructive">
            {scopedSnapshotState.message}
          </div>
        )}

        {(eventsData ||
          selectedSummary?.telemetry ||
          eventsState.kind === "error") && (
          <div className="space-y-1.5 border-t border-surface-border bg-inset/60 px-4 py-2.5 text-caption">
            <div className="flex flex-wrap items-center gap-2">
              {healthMeta && (
                <Badge
                  tone={healthMeta.tone}
                  size="md"
                  dot
                  live={healthMeta.live}
                  title={healthMeta.detail ?? undefined}
                >
                  {healthMeta.label}
                  {healthMeta.detail ? ` · ${healthMeta.detail}` : ""}
                </Badge>
              )}
              {discoveryStatusMeta && (
                <Badge
                  tone={discoveryStatusMeta.tone}
                  title={discoveryStatusMeta.detail ?? undefined}
                >
                  {discoveryStatusMeta.label}
                  {eventsData?.session
                    ? ` (${eventsData.session.format.replace(/_(rollout_)?jsonl$/, "")})`
                    : discoveryStatusMeta.detail
                      ? ` (${discoveryStatusMeta.detail})`
                      : ""}
                </Badge>
              )}
              {selectedRssKib !== null && (
                <span className="inline-flex items-center gap-1 font-mono text-micro text-muted-foreground">
                  <Cpu size={11} className="text-faint-foreground" />
                  VmRSS {formatRssKib(selectedRssKib)}
                  {selectedChildCount !== null && (
                    <span>
                      · {tr(locale, "子进程", "children")} {selectedChildCount}
                      {selectedProcessCount !== null
                        ? `/${selectedProcessCount}`
                        : ""}
                    </span>
                  )}
                </span>
              )}
              {eventsData && (
                <span className="ml-auto tnum font-mono text-micro text-muted-foreground">
                  {eventsData.summary.usage_totals.last_model
                    ? `${eventsData.summary.usage_totals.last_model} · `
                    : ""}
                  T{eventsData.summary.turn_count} · tools{" "}
                  {eventsData.summary.tool_call_count}
                  {eventsData.summary.tool_error_count > 0 && (
                    <span className="text-destructive">
                      {" "}
                      ({eventsData.summary.tool_error_count} err)
                    </span>
                  )}
                  {" · "}
                  {formatTokenCount(
                    eventsData.summary.usage_totals.input_tokens,
                  )}
                  /
                  {formatTokenCount(
                    eventsData.summary.usage_totals.output_tokens,
                  )}{" "}
                  tok
                  {eventsData.summary.usage_totals.cache_read_tokens > 0
                    ? ` (${formatTokenCount(eventsData.summary.usage_totals.cache_read_tokens)} cached)`
                    : ""}
                </span>
              )}
            </div>

            {(selectedLeafCommand ||
              (eventsData &&
                eventsData.summary.in_flight_tools.length > 0)) && (
              <div className="flex flex-wrap items-center gap-1.5">
                {eventsData?.summary.in_flight_tools.map((tool, idx) => (
                  <Badge
                    key={tool.tool_call_id ?? `${tool.tool_name}-${idx}`}
                    tone="info"
                    dot
                    live
                    icon={<Wrench size={10} />}
                    title={tool.summary}
                  >
                    {tool.tool_name}
                    {tool.summary ? `: ${tool.summary.slice(0, 48)}` : ""}
                  </Badge>
                ))}
                {selectedLeafCommand && (
                  <span className="max-w-full truncate rounded bg-surface px-2 py-0.5 font-mono text-micro text-muted-foreground shadow-hairline">
                    {tr(locale, "叶进程", "leaf")}: {selectedLeafCommand}
                  </span>
                )}
              </div>
            )}

            {eventsData?.summary.last_error && (
              <div className="truncate font-mono text-micro text-destructive">
                {tr(locale, "最近错误", "Last error")}:{" "}
                {eventsData.summary.last_error}
              </div>
            )}
            {eventsState.kind === "error" && (
              <div className="truncate font-mono text-micro text-warning">
                {tr(locale, "事件流轮询提示", "Events stream notice")}:{" "}
                {eventsState.message}
              </div>
            )}
          </div>
        )}
      </Card>

      {/* Terminal Screen Viewport (`data-theme="dark"` required alongside `bg-terminal` per contrast.mjs) */}
      <section
        data-theme="dark"
        aria-label="Live terminal screen snapshot"
        className="flex min-h-[200px] flex-1 flex-col overflow-hidden rounded-card border border-surface-border bg-terminal shadow-card"
      >
        <header className="flex min-h-9 shrink-0 flex-wrap items-center gap-2 border-b border-white/[0.08] px-3.5 py-1.5 text-caption">
          <span className="font-mono font-medium text-foreground">
            Screen Capture
          </span>
          {activeSnapshot && (
            <span className="font-mono text-micro text-muted-foreground">
              {activeSnapshot.fidelity.fidelity === "styled_vt"
                ? `${activeSnapshot.fidelity.styled_lines.length} styled lines`
                : `${activeSnapshot.plain_lines.length} plain lines`}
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
                    "PlainTextOnly 快照无法显示当前选择：按键（含 Enter）一律不发送，仅 Ctrl+C（中断）可用。",
                    "PlainTextOnly snapshot cannot show the selection: no key is sent, Enter included; only Ctrl+C (interrupt) works.",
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
              {relativeTime(scopedSnapshotState.capturedAtMs)}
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
              正在获取屏幕快照…
            </div>
          ) : parsedStyledLines !== null ? (
            <pre className="whitespace-pre-wrap break-words font-[inherit]">
              {parsedStyledLines.length === 0 ? (
                <span className="text-faint-foreground">(empty screen)</span>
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
              检测到的交互选项（choices）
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
