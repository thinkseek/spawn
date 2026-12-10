import {
  AlertTriangle,
  Brain,
  ChevronDown,
  ChevronRight,
  Clock,
  FilePenLine,
  FileSearch,
  GitCommitHorizontal,
  Info,
  MessageCircleQuestion,
  MessageSquare,
  Play,
  Repeat,
  Search,
  Terminal,
  Wrench,
  X,
} from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";

import { VirtualViewport } from "../../framework/VirtualViewport.tsx";
import { VirtualLayout } from "../../framework/virtualList.ts";
import { useKeyScrollAnchor } from "../../framework/useKeyScrollAnchor.ts";
import { keyOwnedBy } from "../../hooks/usePasteToFocusComposer.ts";
import type { TimelineEvent } from "../../api";
import { pairs } from "../../eventFormat";
import { clockTime, formatDuration } from "../../format";
import { boundStepWindow, STEP_WINDOW_DEFAULT } from "../../sessionSteps.ts";
import {
  buildSessionStream,
  filterStreamSteps,
  type StreamFilter,
  type StreamStep,
  type StreamStepKind,
  type StreamTurn,
} from "../../sessionStream";
import { SIDE_CHAT_CLOSED, sideChatContext, sideChatStep, type SideChatAction } from "../../sideChat";
import { TOOL_NOISE_MODES, noiseRows, type ToolNoiseMode, type ToolNoiseModeKind } from "../../timelineNoise";
import type { KnownCommand, KnownExecution } from "../../trace";
import { useStoredChoice } from "../ViewToggle";
import { centeredScrollTop, findInStream, minimapMarks, promptFindKey, stepMatch } from "../../streamFind.ts";
import { SelectionToolbar } from "./SelectionToolbar";
import { SideChatPanel } from "./SideChatPanel";
import { EmptyState, FOCUS_RING_INSET, cx, tr, useLocale, type Locale } from "../ui";
import { useNowWhile } from "../timeaxis/useTimeWindow";

function stepVisual(kind: StreamStepKind, locale: Locale): {
  icon: ReactNode;
  label: string;
  tone: string;
} {
  switch (kind) {
    case "file_edit":
      return {
        icon: <FilePenLine size={13} />,
        label: tr(locale, "改文件", "Edit"),
        tone: "bg-ok-tint text-success",
      };
    case "file_read":
      return {
        icon: <FileSearch size={13} />,
        label: tr(locale, "读/查", "Read"),
        tone: "bg-inset text-muted-foreground",
      };
    case "shell":
      return {
        icon: <Terminal size={13} />,
        label: tr(locale, "命令", "Shell"),
        tone: "bg-muted text-foreground",
      };
    case "thinking":
      return {
        icon: <Brain size={13} />,
        label: tr(locale, "思考", "Thinking"),
        tone: "bg-wait-tint text-warning",
      };
    case "assistant":
      return {
        icon: <MessageSquare size={13} />,
        label: tr(locale, "回复", "Assistant"),
        tone: "bg-muted text-info",
      };
    case "checkpoint":
      return {
        icon: <GitCommitHorizontal size={13} />,
        label: tr(locale, "提交点", "Commit"),
        tone: "bg-ok-tint text-success",
      };
    case "prompt":
      return {
        icon: <Play size={13} />,
        label: tr(locale, "指令", "Prompt"),
        tone: "bg-muted text-foreground",
      };
    case "error":
      return {
        icon: <AlertTriangle size={13} />,
        label: tr(locale, "异常", "Error"),
        tone: "bg-fail-tint text-destructive",
      };
    case "job":
      return {
        icon: <Clock size={13} />,
        label: tr(locale, "后台任务", "Job"),
        tone: "bg-inset text-muted-foreground",
      };
    default:
      return {
        icon: <Wrench size={13} />,
        label: tr(locale, "工具", "Tool"),
        tone: "bg-inset text-muted-foreground",
      };
  }
}

function StepRow({
  step,
  locale,
  expanded,
  onToggle,
}: {
  step: StreamStep;
  locale: Locale;
  /** Expansion is owned by the feed so it survives virtual unmount/remount. */
  expanded: boolean;
  onToggle: () => void;
}) {
  const vis = stepVisual(step.kind, locale);

  return (
    <li data-find-key={step.id} className="group border-b border-surface-border/70 last:border-b-0">
      <button
        type="button"
        onClick={onToggle}
        aria-expanded={expanded}
        className={cx(
          "flex w-full min-w-0 items-start gap-2.5 px-3 py-2 text-left transition-colors hover:bg-surface-hover sm:px-4",
          FOCUS_RING_INSET,
        )}
      >
        <span className="tnum mt-0.5 w-7 shrink-0 font-mono text-micro text-faint-foreground">
          #{step.index}
        </span>

        <span
          className={cx(
            "mt-0.5 inline-flex shrink-0 items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium",
            step.status === "failed" ? "bg-fail-tint text-destructive" : vis.tone,
          )}
        >
          {vis.icon}
          {vis.label}
        </span>

        <div className="min-w-0 flex-1">
          <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5">
            <span className="font-mono text-caption font-semibold text-foreground">
              {step.title}
            </span>
            {step.summary && (
              <span
                className="min-w-0 truncate font-mono text-caption text-muted-foreground"
                title={step.summary}
              >
                {step.summary}
              </span>
            )}
          </div>
          {step.body && !expanded && (
            <p
              className={cx(
                "mt-0.5 line-clamp-2 break-words text-caption text-faint-foreground",
                (step.kind === "file_read" ||
                  step.kind === "file_edit" ||
                  step.kind === "shell" ||
                  step.kind === "tool") &&
                  "font-mono text-micro",
              )}
            >
              {step.body}
            </p>
          )}
        </div>

        <div className="ml-auto flex shrink-0 items-center gap-1.5">
          {step.repeatedCount >= 2 && (
            <span
              className="tnum inline-flex items-center gap-0.5 rounded-chip bg-wait-tint px-1.5 py-px text-micro font-medium text-warning"
              title={
                step.repeatPattern === "alternating"
                  ? tr(locale, "交替重复执行相同步骤序列（疑似 A→B→A→B 循环）", "Alternating repeated step sequence (possible A→B→A→B loop)")
                  : tr(locale, "连续重复执行相同操作（长程循环信号）", "Consecutive identical step (possible loop)")
              }
            >
              <Repeat size={10} aria-hidden="true" />
              ×{step.repeatedCount}
            </span>
          )}
          {step.slow && (
            <span
              className="inline-flex items-center gap-0.5 rounded-chip bg-wait-tint px-1.5 py-px text-micro font-medium text-warning"
              title={tr(locale, "耗时 ≥ 30s，属于慢步骤", "Duration >= 30s (slow step)")}
            >
              <Clock size={10} aria-hidden="true" />
              {tr(locale, "慢", "Slow")}
            </span>
          )}
          {step.status === "failed" && step.outcome && (
            <span className="max-w-28 truncate rounded-chip bg-fail-tint px-1.5 py-px font-mono text-micro font-medium text-destructive">
              {step.outcome}
            </span>
          )}
          <span
            className={cx(
              "tnum min-w-12 text-right font-mono text-micro",
              step.status === "running" ? "text-info font-medium" : "text-muted-foreground",
            )}
          >
            {step.status === "running"
              ? tr(locale, "进行中", "running")
              : step.durationMs !== null
                ? formatDuration(step.durationMs)
                : clockTime(step.startMs)}
          </span>
          <span className="text-faint-foreground">
            {expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
          </span>
        </div>
      </button>

      {expanded && (
        <div className="border-t border-surface-border/60 bg-inset/60 px-3 py-2.5 text-caption sm:px-4">
          {step.body && (
            <div className="mb-2">
              {(step.status === "failed" ||
                step.kind === "file_read" ||
                step.kind === "file_edit" ||
                step.kind === "shell" ||
                step.kind === "tool") && (
                <div className="mb-1 text-micro font-medium text-faint-foreground">
                  {step.status === "failed"
                    ? tr(locale, "错误详情", "Error")
                    : tr(locale, "输出预览", "Output preview")}
                </div>
              )}
              <pre className="max-h-60 overflow-auto whitespace-pre-wrap break-words rounded border border-surface-border bg-surface p-2 font-mono text-micro text-foreground">
                {step.body}
              </pre>
            </div>
          )}
          <div className="space-y-1.5">
            {step.events.map((ev) => {
              const filteredPairs = pairs(ev.detail).filter(
                ([k, v]) => !(k === "output_preview" && step.body !== null && v === step.body),
              );
              return (
                <div key={ev.event_id} className="rounded border border-surface-border/70 bg-surface px-2.5 py-1.5">
                  <div className="flex flex-wrap items-center gap-2 text-micro">
                    <span className="tnum font-mono text-faint-foreground">#{ev.session_seq}</span>
                    <span className="font-mono font-medium text-foreground">{ev.event_name}</span>
                    <span className="rounded bg-inset px-1 font-mono text-faint-foreground">{ev.source}</span>
                    <span className="tnum ml-auto font-mono text-faint-foreground">{clockTime(ev.recorded_at_ms)}</span>
                  </div>
                  {filteredPairs.length > 0 && (
                    <dl className="mt-1 grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-0.5 font-mono text-micro">
                      {filteredPairs.map(([k, v], idx) => (
                        <div key={`${k}:${idx}`} className="contents">
                          <dt className="text-faint-foreground">{k || tr(locale, "详情", "detail")}</dt>
                          <dd className="break-words text-muted-foreground">{v}</dd>
                        </div>
                      ))}
                    </dl>
                  )}
                </div>
              );
            })}
          </div>
        </div>
      )}
    </li>
  );
}

/** The stream's noise filter as the turns read it (timelineNoise.ts). */
interface NoiseView {
  mode: ToolNoiseMode;
  query: string;
  revealed: ReadonlySet<string>;
}

function TurnSection({
  turn,
  filter,
  noise,
  onReveal,
  locale,
  expandedSteps,
  onToggleStep,
  showAllSteps,
  onToggleShowAll,
}: {
  turn: StreamTurn;
  filter: StreamFilter;
  noise: NoiseView;
  onReveal: (ids: readonly string[]) => void;
  locale: Locale;
  expandedSteps: ReadonlySet<string>;
  onToggleStep: (id: string) => void;
  /** The reader explicitly expanded this turn's capped step window (#472). */
  showAllSteps: boolean;
  onToggleShowAll: (turnId: string) => void;
}) {
  const visible = useMemo(
    () => noiseRows(filterStreamSteps(turn.steps, filter), noise.mode, noise.query, noise.revealed),
    [turn.steps, filter, noise],
  );
  const stepWindow = useMemo(
    () => boundStepWindow(visible, STEP_WINDOW_DEFAULT, showAllSteps),
    [visible, showAllSteps],
  );
  const hasMore = visible.length > STEP_WINDOW_DEFAULT;

  return (
    <section data-turn-id={turn.id} className="overflow-hidden rounded-card border border-surface-border bg-surface shadow-card">
      <header className="flex flex-wrap items-center gap-2 border-b border-surface-border bg-inset/40 px-3 py-2 sm:px-4">
        <span className="tnum rounded-chip bg-surface px-2 py-px text-micro font-semibold text-foreground shadow-hairline">
          {tr(locale, `第 ${turn.turnNumber} 轮`, `Turn ${turn.turnNumber}`)}
        </span>
        <span className="tnum font-mono text-micro text-faint-foreground">
          {clockTime(turn.startMs)}
        </span>
        {turn.executionId && (
          <span className="hidden rounded bg-inset px-1.5 py-px font-mono text-micro text-faint-foreground sm:inline">
            {turn.executionId}
          </span>
        )}
        <span
          className={cx(
            "rounded-chip px-1.5 py-px text-micro font-medium",
            turn.status === "failed"
              ? "bg-fail-tint text-destructive"
              : turn.status === "running"
                ? "bg-muted text-info"
                : "bg-ok-tint text-success",
          )}
        >
          {turn.status === "failed"
            ? tr(locale, "异常结束", "Failed")
            : turn.status === "running"
              ? tr(locale, "执行中", "Running")
              : tr(locale, "完成", "Done")}
        </span>
        {turn.coarseOnly && (
          <span
            className="inline-flex items-center gap-1 rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground"
            title={tr(locale, "本轮只记录了起止时间，没有逐步事件", "Only this turn's start and end were recorded")}
          >
            <Info size={11} aria-hidden="true" />
            {tr(locale, "仅轮次耗时", "Timing only")}
          </span>
        )}

        <div className="ml-auto flex flex-wrap items-center gap-3 text-micro text-muted-foreground">
          <span className="tnum">
            {tr(locale, `${turn.steps.length} 步`, `${turn.steps.length} steps`)}
          </span>
          {(turn.inputTokens > 0 || turn.outputTokens > 0) && (
            <span className="tnum font-mono">
              {tr(
                locale,
                `入 ${turn.inputTokens.toLocaleString()} / 出 ${turn.outputTokens.toLocaleString()}`,
                `${turn.inputTokens.toLocaleString()} in / ${turn.outputTokens.toLocaleString()} out`,
              )}
            </span>
          )}
          <span className="tnum font-mono font-semibold text-foreground">
            {turn.durationMs !== null ? formatDuration(turn.durationMs) : "—"}
          </span>
        </div>
      </header>

      {turn.prompt && (
        <div
          data-find-key={promptFindKey(turn.id)}
          className="border-b border-surface-border/70 bg-inset/25 px-3 py-2 text-caption text-muted-foreground sm:px-4"
        >
          <span className="mr-1.5 font-medium text-foreground">
            {tr(locale, "输入指令：", "Prompt:")}
          </span>
          <span className="break-words">{turn.prompt}</span>
        </div>
      )}

      {visible.length === 0 ? (
        turn.coarseOnly ? null : (
          <p className="px-4 py-2.5 text-caption text-faint-foreground">
            {tr(locale, "无匹配步骤", "No matching steps")}
          </p>
        )
      ) : (
        <>
          <ol>
            {stepWindow.shown.map((row) =>
              row.kind === "step" ? (
                <StepRow
                  key={row.step.id}
                  step={row.step}
                  locale={locale}
                  expanded={expandedSteps.has(row.step.id)}
                  onToggle={() => onToggleStep(row.step.id)}
                />
              ) : (
                <li key={row.id} className="border-b border-surface-border/70 last:border-b-0">
                  <button
                    type="button"
                    data-testid="noise-fold"
                    onClick={() => onReveal(row.ids)}
                    className={cx(
                      "w-full px-3 py-1 text-left text-micro text-faint-foreground hover:bg-surface-hover sm:px-4",
                      FOCUS_RING_INSET,
                    )}
                  >
                    {tr(locale, `已折叠 ${row.ids.length} 个成功的工具步骤`, `${row.ids.length} successful tool steps folded`)}
                  </button>
                </li>
              ),
            )}
          </ol>
          {hasMore && (
            <div className="border-t border-surface-border/70 bg-inset/25 px-3 py-1.5 text-center sm:px-4">
              <button
                type="button"
                onClick={() => onToggleShowAll(turn.id)}
                aria-expanded={showAllSteps}
                className={cx(
                  "inline-flex items-center gap-1 rounded-chip px-2 py-1 text-micro font-medium text-info transition-colors hover:bg-surface-hover",
                  FOCUS_RING_INSET,
                )}
              >
                <ChevronDown
                  size={12}
                  aria-hidden="true"
                  className={cx("transition-transform", showAllSteps && "rotate-180")}
                />
                {showAllSteps
                  ? tr(locale, "收起步骤", "Show fewer steps")
                  : tr(
                      locale,
                      `显示其余 ${stepWindow.hiddenCount} 步`,
                      `Show ${stepWindow.hiddenCount} more steps`,
                    )}
              </button>
            </div>
          )}
        </>
      )}
    </section>
  );
}

/** Vertical gap between turn cards (the original `gap-3`). */
const TURN_GAP_PX = 12;
/** Rough first-paint card heights; ResizeObserver replaces these with the
 * measured border-box height as soon as each slot mounts. */
const TURN_HEADER_ESTIMATE = 40;
const TURN_PROMPT_ESTIMATE = 48;
const STEP_ROW_ESTIMATE = 58;
const TURN_EMPTY_ESTIMATE = 44;

function estimateTurnHeight(turn: StreamTurn, filter: StreamFilter, noise: NoiseView, showAllSteps: boolean): number {
  const visible = noiseRows(filterStreamSteps(turn.steps, filter), noise.mode, noise.query, noise.revealed);
  const shown = boundStepWindow(visible, STEP_WINDOW_DEFAULT, showAllSteps).shown;
  let height = TURN_HEADER_ESTIMATE;
  if (turn.prompt) height += TURN_PROMPT_ESTIMATE;
  height += shown.length === 0 ? TURN_EMPTY_ESTIMATE : shown.length * STEP_ROW_ESTIMATE;
  // The cap footer ("Show N more") occupies one compact row when active.
  if (visible.length > STEP_WINDOW_DEFAULT) height += 30;
  return height;
}

/** One absolutely-positioned turn card. A ResizeObserver reports the real
 * card height (including inline-expanded step details) to the feed, which
 * feeds the variable-height layout. */
function TurnCardSlot({
  turn,
  top,
  filter,
  noise,
  onReveal,
  locale,
  expandedSteps,
  onToggleStep,
  showAllSteps,
  onToggleShowAll,
  onMeasure,
  findActive,
}: {
  turn: StreamTurn;
  top: number;
  filter: StreamFilter;
  noise: NoiseView;
  onReveal: (ids: readonly string[]) => void;
  locale: Locale;
  expandedSteps: ReadonlySet<string>;
  onToggleStep: (id: string) => void;
  showAllSteps: boolean;
  onToggleShowAll: (turnId: string) => void;
  onMeasure: (id: string, height: number) => void;
  /** The active find match is in this turn. */
  findActive: boolean;
}) {
  const slotRef = useRef<HTMLDivElement | null>(null);
  useLayoutEffect(() => {
    const element = slotRef.current;
    if (!element) return;
    const report = () => onMeasure(turn.id, element.offsetHeight);
    report();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(report);
    observer.observe(element);
    return () => observer.disconnect();
  }, [turn.id, onMeasure]);

  return (
    <div ref={slotRef} className={cx("absolute inset-x-0 rounded-card", findActive && "ring-2 ring-warning/30")} style={{ top }}>
      <TurnSection
        turn={turn}
        filter={filter}
        noise={noise}
        onReveal={onReveal}
        locale={locale}
        expandedSteps={expandedSteps}
        onToggleStep={onToggleStep}
        showAllSteps={showAllSteps}
        onToggleShowAll={onToggleShowAll}
      />
    </div>
  );
}

/**
 * Sequential step-by-step evaluation feed for an Agent Session:
 * renders every captured turn and action in chronological order with exact
 * durations, category badges, slow/loop flags, and expandable raw details.
 */
export function SessionStreamView({
  sessionId,
  events,
  executions,
  commands,
  to = null,
  header,
}: {
  sessionId: string;
  events: TimelineEvent[];
  executions: readonly KnownExecution[];
  commands: ReadonlyMap<string, KnownCommand>;
  to?: string | null;
  header: ReactNode;
}) {
  const { locale } = useLocale();
  const [filter, setFilter] = useState<StreamFilter>("all");
  // The noise mode is kept per device; the search and revealed folds are
  // this view's own, so clearing the search restores the mode's view.
  const [noiseKind, setNoiseKind] = useStoredChoice<ToolNoiseModeKind>("spawn.timeline.noise", TOOL_NOISE_MODES, "show_all");
  const [query, setQuery] = useState("");
  const [revealed, setRevealed] = useState<ReadonlySet<string>>(() => new Set());
  const noise = useMemo<NoiseView>(() => ({ mode: { kind: noiseKind }, query, revealed }), [noiseKind, query, revealed]);
  const reveal = useCallback((ids: readonly string[]) => {
    setRevealed((current) => new Set([...current, ...ids]));
  }, []);
  const [sideChat, setSideChat] = useState(SIDE_CHAT_CLOSED);
  const sideChatDo = useCallback((action: SideChatAction) => setSideChat((s) => sideChatStep(s, action)), []);
  const hasRunning = executions.some((e) => e.ended_at_ms === null);
  const now = useNowWhile(hasRunning);

  const model = useMemo(
    () => buildSessionStream(events, now, executions, commands, to),
    [events, now, executions, commands, to],
  );
  const s = model.summary;

  // Expanded step details are owned here (keyed by globally unique event
  // ids) so expanding a step survives the card being virtualized out and
  // back.
  const [expandedSteps, setExpandedSteps] = useState<ReadonlySet<string>>(() => new Set());
  const toggleStep = useCallback((id: string) => {
    setExpandedSteps((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  // Per-turn "show all steps" opt-in for the bounded step window (#472);
  // owned by the feed for the same virtual-unmount survival reason.
  const [showAllTurns, setShowAllTurns] = useState<ReadonlySet<string>>(() => new Set());
  const toggleShowAll = useCallback((turnId: string) => {
    setShowAllTurns((current) => {
      const next = new Set(current);
      if (next.has(turnId)) next.delete(turnId);
      else next.add(turnId);
      return next;
    });
  }, []);

  // Stable-key scroll anchor across filter changes, step/turn expansion and
  // measured-height corrections (#472). The restore effect itself is declared
  // after `layout` below (its dependency array reads the layout binding).
  const scrollRef = useRef<HTMLDivElement>(null);
  const keyAnchor = useKeyScrollAnchor<string>();
  const turnKeys = useMemo(() => model.turns.map((turn) => turn.id), [model.turns]);

  // Measured turn-card heights by turn id; unmeasured turns use the
  // deterministic estimate. The layout stride adds the original 12 px gap
  // between cards (not after the last one).
  const [cardHeights, setCardHeights] = useState<ReadonlyMap<string, number>>(new Map());
  const measureTurn = useCallback((id: string, height: number) => {
    setCardHeights((current) => {
      if (current.get(id) === height) return current;
      const next = new Map(current);
      next.set(id, height);
      return next;
    });
  }, []);
  const turnHeights = useMemo(
    () =>
      model.turns.map((turn, index) => {
        const cardHeight =
          cardHeights.get(turn.id) ??
          estimateTurnHeight(turn, filter, noise, showAllTurns.has(turn.id));
        return cardHeight + (index < model.turns.length - 1 ? TURN_GAP_PX : 0);
      }),
    [model.turns, cardHeights, filter, noise, showAllTurns],
  );
  const layout = useMemo(() => VirtualLayout.variable(turnHeights), [turnHeights]);

  useLayoutEffect(() => {
    keyAnchor.restore(scrollRef.current, turnKeys, layout);
  }, [keyAnchor, turnKeys, layout]);

  // In-stream find (Cmd/Ctrl+F): matches span every turn, mounted or not.
  const [findOpen, setFindOpen] = useState(false);
  const [findQuery, setFindQuery] = useState("");
  const [findActive, setFindActive] = useState(-1);
  const findInputRef = useRef<HTMLInputElement>(null);
  const priorFocus = useRef<HTMLElement | null>(null);
  const matches = useMemo(() => findInStream(model.turns, findQuery, filter), [model.turns, findQuery, filter]);
  const layoutRef = useRef(layout);
  layoutRef.current = layout;
  const minimap = useMemo(() => minimapMarks(model.turns, layout.offsets, layout.totalHeight), [model.turns, layout]);
  const settleFrame = useRef(0);
  useEffect(() => () => cancelAnimationFrame(settleFrame.current), []);

  // Scroll a turn (or one element in it) into view, re-reading the measured
  // layout each frame until the position holds, for at most 15 frames.
  // Without a key the turn's top is aligned to the viewport's top.
  const settle = useCallback((turnIndex: number, key: string | null, query = "") => {
    cancelAnimationFrame(settleFrame.current);
    let frames = 0;
    const tick = () => {
      const scroller = scrollRef.current;
      const content = scroller?.firstElementChild;
      if (!scroller || !content) return;
      // Tops in scroll-content coordinates; an unmounted turn uses the layout.
      const base = scroller.getBoundingClientRect().top - scroller.scrollTop;
      const element = key ? scroller.querySelector(`[data-find-key="${CSS.escape(key)}"]`) : null;
      const rect = element?.getBoundingClientRect();
      const top = (rect?.top ?? content.getBoundingClientRect().top + layoutRef.current.offsetAt(turnIndex)) - base;
      const next = centeredScrollTop(top, rect?.height ?? scroller.clientHeight, scroller.clientHeight, scroller.scrollHeight);
      frames += 1;
      if ((Math.abs(next - scroller.scrollTop) >= 1 || (key && !element)) && frames < 15) {
        scroller.scrollTop = next;
        settleFrame.current = requestAnimationFrame(tick);
      } else if (element) {
        paintFind(element, query);
      }
    };
    settleFrame.current = requestAnimationFrame(tick);
  }, []);

  const goToMatch = (index: number) => {
    const match = matches[index];
    setFindActive(index);
    if (!match) return;
    if (match.stepId && !revealed.has(match.stepId)) reveal([match.stepId]);
    if (match.needsShowAll && !showAllTurns.has(match.turnId)) toggleShowAll(match.turnId);
    settle(match.turnIndex, match.key, findQuery);
  };
  const closeFind = () => {
    setFindOpen(false);
    paintFind(null, "");
    // Back to where focus was before Cmd/Ctrl+F (a detached node ignores it).
    priorFocus.current?.focus();
  };

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!(event.ctrlKey || event.metaKey) || event.altKey || event.shiftKey || event.key.toLowerCase() !== "f") return;
      const active = document.activeElement;
      const inFind = active !== null && active === findInputRef.current;
      if (!inFind && keyOwnedBy(active)) return;
      event.preventDefault();
      // Remember where focus was BEFORE the bar takes it; Escape returns it.
      if (!inFind) priorFocus.current = active instanceof HTMLElement ? active : null;
      setFindOpen(true);
      findInputRef.current?.select();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex min-h-11 shrink-0 flex-wrap items-center gap-2 border-b border-surface-border px-4 py-1.5 sm:px-5">
        {header}
        <div
          role="group"
          aria-label={tr(locale, "步骤筛选", "Step filter")}
          className="ml-auto flex items-center gap-1"
        >
          {(
            [
              ["all", tr(locale, "全部步骤", "All")],
              ["key", tr(locale, "关键动作", "Key")],
              ["issues", tr(locale, "异常/慢步骤", "Issues")],
            ] as const
          ).map(([id, label]) => (
            <button
              key={id}
              type="button"
              onClick={() => setFilter(id)}
              aria-pressed={filter === id}
              className={cx(
                "rounded-chip px-2 py-0.5 text-micro font-medium transition-colors",
                FOCUS_RING_INSET,
                filter === id
                  ? "bg-surface-selected text-foreground shadow-hairline"
                  : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              )}
            >
              {label}
            </button>
          ))}
        </div>
        <div
          role="group"
          aria-label={tr(locale, "工具降噪", "Tool noise")}
          className="flex items-center gap-1"
        >
          {TOOL_NOISE_MODES.map((id) => (
            <button
              key={id}
              type="button"
              onClick={() => {
                setNoiseKind(id);
                setRevealed(new Set());
              }}
              aria-pressed={noiseKind === id}
              title={noiseTitle(id, locale)}
              className={cx(
                "rounded-chip px-2 py-0.5 text-micro font-medium transition-colors",
                FOCUS_RING_INSET,
                noiseKind === id
                  ? "bg-surface-selected text-foreground shadow-hairline"
                  : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              )}
            >
              {noiseLabel(id, locale)}
            </button>
          ))}
        </div>
        <label className="flex h-6 items-center gap-1 rounded border border-surface-border px-1.5 text-muted-foreground">
          <Search size={12} aria-hidden="true" />
          <input
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            aria-label={tr(locale, "查找步骤（展开被隐藏的匹配项）", "Find steps (shows hidden matches)")}
            placeholder={tr(locale, "查找", "Find")}
            className="w-24 bg-transparent text-micro text-foreground outline-none placeholder:text-faint-foreground"
          />
        </label>
        <button
          type="button"
          // Keep the page's text selection: it seeds the side question.
          onMouseDown={(event) => event.preventDefault()}
          onClick={() => {
            const selected = window.getSelection()?.toString().trim() ?? "";
            sideChatDo({ kind: "open", quotedExcerpt: selected === "" ? null : selected });
          }}
          aria-pressed={sideChat.kind !== "discarded"}
          title={tr(locale, "选中文字后点击即可就选中内容提问", "Select text first to ask about it")}
          className={cx(
            "inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro font-medium text-info hover:bg-surface-hover",
            FOCUS_RING_INSET,
          )}
        >
          <MessageCircleQuestion size={12} aria-hidden="true" />
          {tr(locale, "侧聊", "Side chat")}
        </button>
      </div>

      {/* One line of counts for the whole session. */}
      <div className="flex shrink-0 flex-wrap items-center gap-x-4 gap-y-1.5 border-b border-surface-border bg-inset/40 px-4 py-2 text-micro sm:px-5">
        <span className="tnum text-muted-foreground">
          <strong className="font-semibold text-foreground">{s.totalTurns}</strong>{" "}
          {tr(locale, "轮次", "turns")}
        </span>
        <span className="tnum text-muted-foreground">
          <strong className="font-semibold text-foreground">{s.totalSteps}</strong>{" "}
          {tr(locale, "步骤", "steps")}
        </span>
        <span className="tnum text-muted-foreground">
          <strong className="font-semibold text-success">{s.fileEdits}</strong>{" "}
          {tr(locale, "改文件", "edits")}
        </span>
        {s.fileReads > 0 && (
          <span className="tnum text-muted-foreground">
            <strong className="font-semibold text-foreground">{s.fileReads}</strong>{" "}
            {tr(locale, "读/查", "reads")}
          </span>
        )}
        <span className="tnum text-muted-foreground">
          <strong className="font-semibold text-foreground">{s.shellRuns}</strong>{" "}
          {tr(locale, "命令", "shell")}
        </span>
        {s.failedSteps > 0 && (
          <span className="tnum rounded-chip bg-fail-tint px-1.5 py-px font-medium text-destructive">
            {tr(locale, `${s.failedSteps} 失败`, `${s.failedSteps} failed`)}
          </span>
        )}
        {s.slowSteps > 0 && (
          <span className="tnum rounded-chip bg-wait-tint px-1.5 py-px font-medium text-warning">
            {tr(locale, `${s.slowSteps} 慢步骤`, `${s.slowSteps} slow`)}
          </span>
        )}
        {s.repeatedSteps > 0 && (
          <span className="tnum rounded-chip bg-wait-tint px-1.5 py-px font-medium text-warning">
            {tr(locale, `${s.repeatedSteps} 疑似循环`, `${s.repeatedSteps} repeated`)}
          </span>
        )}
      </div>

      <div className="relative flex min-h-0 flex-1">
      {findOpen && (
        <div
          role="search"
          data-stream-find=""
          className="absolute right-5 top-2 z-30 flex items-center gap-1 rounded-control border border-surface-border bg-surface px-1.5 py-1 shadow-card"
        >
          <Search size={12} aria-hidden="true" className="text-muted-foreground" />
          <input
            ref={findInputRef}
            autoFocus
            value={findQuery}
            onChange={(event) => {
              setFindQuery(event.target.value);
              setFindActive(-1);
            }}
            onKeyDown={(event) => {
              if (event.key === "Escape") closeFind();
              if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
              event.preventDefault();
              goToMatch(stepMatch(findActive, matches.length, event.shiftKey ? -1 : 1));
            }}
            aria-label={tr(locale, "在会话流中查找", "Find in stream")}
            placeholder={tr(locale, "查找全部轮次", "Find in all turns")}
            className="w-36 bg-transparent text-caption text-foreground outline-none placeholder:text-faint-foreground"
          />
          {/* "3/12"; "0/12" before the first Enter. */}
          <span className="tnum min-w-10 text-right font-mono text-micro text-muted-foreground" aria-live="polite">
            {`${findActive + 1}/${matches.length}`}
          </span>
          <button
            type="button"
            aria-label={tr(locale, "关闭查找", "Close find")}
            onClick={closeFind}
            className={cx("rounded p-0.5 text-muted-foreground hover:bg-surface-hover", FOCUS_RING_INSET)}
          >
            <X size={13} />
          </button>
        </div>
      )}
      <VirtualViewport
        layout={layout}
        scrollRef={scrollRef}
        scrollClassName="min-h-0 flex-1 overflow-y-auto p-3 sm:p-4"
        contentClassName="mx-auto max-w-[1000px]"
        onScroll={(event) => keyAnchor.handleScroll(event, turnKeys, layout)}
        emptyContent={
          <EmptyState
            title={tr(locale, "暂无步骤", "No steps yet")}
            hint={tr(locale, "可切换到「原始事件」查看", "See them in List")}
          />
        }
        renderRow={(index) => {
          const turn = model.turns[index];
          if (!turn) return null;
          return (
            <TurnCardSlot
              key={turn.id}
              turn={turn}
              top={layout.offsetAt(index)}
              filter={filter}
              noise={noise}
              onReveal={reveal}
              locale={locale}
              expandedSteps={expandedSteps}
              onToggleStep={toggleStep}
              showAllSteps={showAllTurns.has(turn.id)}
              onToggleShowAll={toggleShowAll}
              onMeasure={measureTurn}
              findActive={findOpen && matches[findActive]?.turnId === turn.id}
            />
          );
        }}
      />
      {/* A 6px strip of turns sized by their layout height; failed ones red. */}
      {minimap.length > 1 && (
        <nav aria-label={tr(locale, "轮次缩略图", "Turn minimap")} className="relative w-1.5 shrink-0 bg-inset">
          {minimap.map((mark, index) => {
            const turn = model.turns[index];
            const title = [
              tr(locale, `第 ${turn.turnNumber} 轮 · ${turn.steps.length} 步`, `Turn ${turn.turnNumber} · ${turn.steps.length} steps`),
              mark.failed && tr(locale, `异常（${mark.failedSteps} 步失败）`, `failed (${mark.failedSteps} failed steps)`),
              turn.prompt?.slice(0, 80),
            ].filter(Boolean).join(" · ");
            return (
              <button
                key={turn.id}
                type="button"
                title={title}
                aria-label={title}
                data-minimap-failed={mark.failed || undefined}
                onClick={() => settle(index, null)}
                className={cx(
                  "absolute inset-x-0 border-b border-surface",
                  mark.failed ? "bg-destructive" : "bg-surface-border hover:bg-info",
                  FOCUS_RING_INSET,
                )}
                style={{ top: `${mark.topPct}%`, height: `max(2px, ${mark.heightPct}%)` }}
              />
            );
          })}
        </nav>
      )}
      <SelectionToolbar
        scope={scrollRef}
        sessionId={sessionId}
        onAsk={(excerpt) => sideChatDo({ kind: "open", quotedExcerpt: excerpt })}
      />
      {sideChat.kind !== "discarded" && (
        <SideChatPanel
          sessionId={sessionId}
          state={sideChat}
          context={() => sideChatContext(model.turns)}
          onAnswered={(turn) => sideChatDo({ kind: "answered", turn })}
          onClose={() => sideChatDo({ kind: "close" })}
        />
      )}
      </div>
    </div>
  );
}

/** Paint `query`'s occurrences inside the active match (CSS Custom
 * Highlight API: ranges only, no DOM change); null clears. */
function paintFind(element: Element | null, query: string): void {
  if (typeof CSS === "undefined" || !CSS.highlights) return;
  CSS.highlights.delete("multica-find-active");
  const needle = query.trim().toLowerCase();
  if (!element || needle === "") return;
  const ranges: StaticRange[] = [];
  const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const text = node.textContent?.toLowerCase() ?? "";
    for (let at = text.indexOf(needle); at >= 0; at = text.indexOf(needle, at + needle.length)) {
      ranges.push(new StaticRange({ startContainer: node, startOffset: at, endContainer: node, endOffset: at + needle.length }));
    }
  }
  CSS.highlights.set("multica-find-active", new Highlight(...ranges));
}

function noiseLabel(kind: ToolNoiseModeKind, locale: Locale): string {
  switch (kind) {
    case "show_all":
      return tr(locale, "全部显示", "Show all");
    case "hide_successful":
      return tr(locale, "隐藏成功", "Hide successful");
    case "hide_all":
      return tr(locale, "隐藏工具", "Hide tools");
    case "zen":
      return tr(locale, "禅模式", "Zen");
  }
}

function noiseTitle(kind: ToolNoiseModeKind, locale: Locale): string {
  switch (kind) {
    case "show_all":
      return tr(locale, "显示全部工具调用", "Every tool call");
    case "hide_successful":
      return tr(locale, "成功的工具调用折叠；运行中、失败、审批与升级始终显示", "Fold successful tool calls; running, failed, approvals and escalations stay");
    case "hide_all":
      return tr(locale, "隐藏工具过程，保留思考、状态与异常", "Hide tool steps; keep thinking, status and failures");
    case "zen":
      return tr(locale, "仅保留指令、答复与需要人工的异常", "Only instructions, answers and what needs a person");
  }
}
