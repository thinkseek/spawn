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
import {
  SIDE_CHAT_CLOSED,
  sideChatContext,
  sideChatStep,
  type SideChatAction,
} from "../../sideChat";
import {
  TOOL_NOISE_MODES,
  noiseRows,
  type ToolNoiseMode,
  type ToolNoiseModeKind,
} from "../../timelineNoise";
import type { KnownCommand, KnownExecution } from "../../trace";
import { useStoredChoice } from "../ViewToggle";
import {
  centeredScrollTop,
  findInStream,
  minimapMarks,
  promptFindKey,
  stepMatch,
} from "../../streamFind.ts";
import { SelectionToolbar } from "./SelectionToolbar";
import { SideChatPanel } from "./SideChatPanel";
import { EmptyState, FOCUS_RING_INSET, cx, tr, useLocale, type Locale } from "../ui";
import { useNowWhile } from "../timeaxis/useTimeWindow";

const MONO_STEP_KINDS = new Set<StreamStepKind>(["file_read", "file_edit", "shell", "tool"]);

const STEP_META: Record<StreamStepKind, { icon: ReactNode; zh: string; en: string; tone: string }> =
  {
    file_edit: {
      icon: <FilePenLine size={13} />,
      zh: "改文件",
      en: "Edit",
      tone: "bg-ok-tint text-success",
    },
    file_read: {
      icon: <FileSearch size={13} />,
      zh: "读/查",
      en: "Read",
      tone: "bg-inset text-muted-foreground",
    },
    shell: {
      icon: <Terminal size={13} />,
      zh: "命令",
      en: "Shell",
      tone: "bg-muted text-foreground",
    },
    thinking: {
      icon: <Brain size={13} />,
      zh: "思考",
      en: "Thinking",
      tone: "bg-wait-tint text-warning",
    },
    assistant: {
      icon: <MessageSquare size={13} />,
      zh: "回复",
      en: "Assistant",
      tone: "bg-muted text-info",
    },
    checkpoint: {
      icon: <GitCommitHorizontal size={13} />,
      zh: "提交点",
      en: "Commit",
      tone: "bg-ok-tint text-success",
    },
    prompt: {
      icon: <Play size={13} />,
      zh: "指令",
      en: "Prompt",
      tone: "bg-muted text-foreground",
    },
    error: {
      icon: <AlertTriangle size={13} />,
      zh: "异常",
      en: "Error",
      tone: "bg-fail-tint text-destructive",
    },
    job: {
      icon: <Clock size={13} />,
      zh: "后台任务",
      en: "Job",
      tone: "bg-inset text-muted-foreground",
    },
    tool: {
      icon: <Wrench size={13} />,
      zh: "工具",
      en: "Tool",
      tone: "bg-inset text-muted-foreground",
    },
    system: {
      icon: <Wrench size={13} />,
      zh: "工具",
      en: "Tool",
      tone: "bg-inset text-muted-foreground",
    },
  };

const NOISE_META: Record<
  ToolNoiseModeKind,
  { zh: string; en: string; zhTitle: string; enTitle: string }
> = {
  show_all: {
    zh: "全部显示",
    en: "Show all",
    zhTitle: "显示全部工具调用",
    enTitle: "Every tool call",
  },
  hide_successful: {
    zh: "隐藏成功",
    en: "Hide successful",
    zhTitle: "成功的工具调用折叠；运行中、失败、审批与升级始终显示",
    enTitle: "Fold successful tool calls; running, failed, approvals and escalations stay",
  },
  hide_all: {
    zh: "隐藏工具",
    en: "Hide tools",
    zhTitle: "隐藏工具过程，保留思考、状态与异常",
    enTitle: "Hide tool steps; keep thinking, status and failures",
  },
  zen: {
    zh: "禅模式",
    en: "Zen",
    zhTitle: "仅保留指令、答复与需要人工的异常",
    enTitle: "Only instructions, answers and what needs a person",
  },
};

const TURN_GAP_PX = 12;

interface NoiseView {
  mode: ToolNoiseMode;
  query: string;
  revealed: ReadonlySet<string>;
}

function StepRow({
  step,
  locale,
  expanded,
  onToggle,
}: {
  step: StreamStep;
  locale: Locale;
  expanded: boolean;
  onToggle: () => void;
}) {
  const vis = STEP_META[step.kind] ?? STEP_META.tool;
  const isMono = MONO_STEP_KINDS.has(step.kind);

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
          {tr(locale, vis.zh, vis.en)}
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
                isMono && "font-mono text-micro",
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
                  ? tr(
                      locale,
                      "交替重复执行相同步骤序列（疑似 A→B→A→B 循环）",
                      "Alternating repeated step sequence (possible A→B→A→B loop)",
                    )
                  : tr(
                      locale,
                      "连续重复执行相同操作（长程循环信号）",
                      "Consecutive identical step (possible loop)",
                    )
              }
            >
              <Repeat size={10} aria-hidden="true" />×{step.repeatedCount}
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
              step.status === "running" ? "font-medium text-info" : "text-muted-foreground",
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
              {(step.status === "failed" || isMono) && (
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
                <div
                  key={ev.event_id}
                  className="rounded border border-surface-border/70 bg-surface px-2.5 py-1.5"
                >
                  <div className="flex flex-wrap items-center gap-2 text-micro">
                    <span className="tnum font-mono text-faint-foreground">#{ev.session_seq}</span>
                    <span className="font-mono font-medium text-foreground">{ev.event_name}</span>
                    <span className="rounded bg-inset px-1 font-mono text-faint-foreground">
                      {ev.source}
                    </span>
                    <span className="tnum ml-auto font-mono text-faint-foreground">
                      {clockTime(ev.recorded_at_ms)}
                    </span>
                  </div>
                  {filteredPairs.length > 0 && (
                    <dl className="mt-1 grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-0.5 font-mono text-micro">
                      {filteredPairs.map(([k, v], idx) => (
                        <div key={`${k}:${idx}`} className="contents">
                          <dt className="text-faint-foreground">
                            {k || tr(locale, "详情", "detail")}
                          </dt>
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

  return (
    <section
      data-turn-id={turn.id}
      className="overflow-hidden rounded-card border border-surface-border bg-surface shadow-card"
    >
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
            title={tr(
              locale,
              "本轮只记录了起止时间，没有逐步事件",
              "Only this turn's start and end were recorded",
            )}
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
                    {tr(
                      locale,
                      `已折叠 ${row.ids.length} 个成功的工具步骤`,
                      `${row.ids.length} successful tool steps folded`,
                    )}
                  </button>
                </li>
              ),
            )}
          </ol>
          {visible.length > STEP_WINDOW_DEFAULT && (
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

function estimateTurnHeight(
  turn: StreamTurn,
  filter: StreamFilter,
  noise: NoiseView,
  showAllSteps: boolean,
): number {
  const visible = noiseRows(
    filterStreamSteps(turn.steps, filter),
    noise.mode,
    noise.query,
    noise.revealed,
  );
  const shown = boundStepWindow(visible, STEP_WINDOW_DEFAULT, showAllSteps).shown;
  return (
    40 +
    (turn.prompt ? 48 : 0) +
    (shown.length === 0 ? 44 : shown.length * 58) +
    (visible.length > STEP_WINDOW_DEFAULT ? 30 : 0)
  );
}

function TurnCardSlot({
  turn,
  top,
  onMeasure,
  findActive,
  ...rest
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
  findActive: boolean;
}) {
  const slotRef = useRef<HTMLDivElement | null>(null);
  useLayoutEffect(() => {
    const el = slotRef.current;
    if (!el) return;
    const report = () => onMeasure(turn.id, el.offsetHeight);
    report();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(report);
    observer.observe(el);
    return () => observer.disconnect();
  }, [turn.id, onMeasure]);

  return (
    <div
      ref={slotRef}
      className={cx("absolute inset-x-0 rounded-card", findActive && "ring-2 ring-warning/30")}
      style={{ top }}
    >
      <TurnSection turn={turn} {...rest} />
    </div>
  );
}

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
  const [noiseKind, setNoiseKind] = useStoredChoice<ToolNoiseModeKind>(
    "spawn.timeline.noise",
    TOOL_NOISE_MODES,
    "show_all",
  );
  const [query, setQuery] = useState("");
  const [revealed, setRevealed] = useState<ReadonlySet<string>>(() => new Set());
  const noise = useMemo<NoiseView>(
    () => ({ mode: { kind: noiseKind }, query, revealed }),
    [noiseKind, query, revealed],
  );
  const reveal = useCallback(
    (ids: readonly string[]) => setRevealed((cur) => new Set([...cur, ...ids])),
    [],
  );
  const [sideChat, setSideChat] = useState(SIDE_CHAT_CLOSED);
  const sideChatDo = useCallback(
    (action: SideChatAction) => setSideChat((s) => sideChatStep(s, action)),
    [],
  );
  const now = useNowWhile(executions.some((e) => e.ended_at_ms === null));
  const model = useMemo(
    () => buildSessionStream(events, now, executions, commands, to),
    [events, now, executions, commands, to],
  );
  const s = model.summary;

  const flipSet = (cur: ReadonlySet<string>, id: string) => {
    const n = new Set(cur);
    if (!n.delete(id)) n.add(id);
    return n;
  };
  const [expandedSteps, setExpandedSteps] = useState<ReadonlySet<string>>(() => new Set());
  const toggleStep = useCallback((id: string) => setExpandedSteps((c) => flipSet(c, id)), []);
  const [showAllTurns, setShowAllTurns] = useState<ReadonlySet<string>>(() => new Set());
  const toggleShowAll = useCallback((id: string) => setShowAllTurns((c) => flipSet(c, id)), []);

  const scrollRef = useRef<HTMLDivElement>(null);
  const keyAnchor = useKeyScrollAnchor<string>();
  const turnKeys = useMemo(() => model.turns.map((t) => t.id), [model.turns]);
  const [cardHeights, setCardHeights] = useState<ReadonlyMap<string, number>>(new Map());
  const measureTurn = useCallback((id: string, height: number) => {
    setCardHeights((cur) => (cur.get(id) === height ? cur : new Map(cur).set(id, height)));
  }, []);
  const turnHeights = useMemo(
    () =>
      model.turns.map(
        (t, i) =>
          (cardHeights.get(t.id) ?? estimateTurnHeight(t, filter, noise, showAllTurns.has(t.id))) +
          (i < model.turns.length - 1 ? TURN_GAP_PX : 0),
      ),
    [model.turns, cardHeights, filter, noise, showAllTurns],
  );
  const layout = useMemo(() => VirtualLayout.variable(turnHeights), [turnHeights]);
  useLayoutEffect(() => {
    keyAnchor.restore(scrollRef.current, turnKeys, layout);
  }, [keyAnchor, turnKeys, layout]);

  const [findOpen, setFindOpen] = useState(false);
  const [findQuery, setFindQuery] = useState("");
  const [findActive, setFindActive] = useState(-1);
  const findInputRef = useRef<HTMLInputElement>(null);
  const priorFocus = useRef<HTMLElement | null>(null);
  const matches = useMemo(
    () => findInStream(model.turns, findQuery, filter),
    [model.turns, findQuery, filter],
  );
  const layoutRef = useRef(layout);
  layoutRef.current = layout;
  const minimap = useMemo(
    () => minimapMarks(model.turns, layout.offsets, layout.totalHeight),
    [model.turns, layout],
  );
  const settleFrame = useRef(0);
  useEffect(() => () => cancelAnimationFrame(settleFrame.current), []);

  const settle = useCallback((turnIndex: number, key: string | null, q = "") => {
    cancelAnimationFrame(settleFrame.current);
    let frames = 0;
    const tick = () => {
      const scroller = scrollRef.current;
      const content = scroller?.firstElementChild;
      if (!scroller || !content) return;
      const base = scroller.getBoundingClientRect().top - scroller.scrollTop;
      const el = key ? scroller.querySelector(`[data-find-key="${CSS.escape(key)}"]`) : null;
      const rect = el?.getBoundingClientRect();
      const top =
        (rect?.top ?? content.getBoundingClientRect().top + layoutRef.current.offsetAt(turnIndex)) -
        base;
      const next = centeredScrollTop(
        top,
        rect?.height ?? scroller.clientHeight,
        scroller.clientHeight,
        scroller.scrollHeight,
      );
      frames += 1;
      if ((Math.abs(next - scroller.scrollTop) >= 1 || (key && !el)) && frames < 15) {
        scroller.scrollTop = next;
        settleFrame.current = requestAnimationFrame(tick);
      } else if (el) paintFind(el, q);
    };
    settleFrame.current = requestAnimationFrame(tick);
  }, []);

  const goToMatch = (index: number) => {
    const m = matches[index];
    setFindActive(index);
    if (!m) return;
    if (m.stepId && !revealed.has(m.stepId)) reveal([m.stepId]);
    if (m.needsShowAll && !showAllTurns.has(m.turnId)) toggleShowAll(m.turnId);
    settle(m.turnIndex, m.key, findQuery);
  };
  const closeFind = () => {
    setFindOpen(false);
    paintFind(null, "");
    priorFocus.current?.focus();
  };

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!(e.ctrlKey || e.metaKey) || e.altKey || e.shiftKey || e.key.toLowerCase() !== "f")
        return;
      const active = document.activeElement;
      const inFind = active !== null && active === findInputRef.current;
      if (!inFind && keyOwnedBy(active)) return;
      e.preventDefault();
      if (!inFind) priorFocus.current = active instanceof HTMLElement ? active : null;
      setFindOpen(true);
      findInputRef.current?.select();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const chipBtn = (active: boolean) =>
    cx(
      "rounded-chip px-2 py-0.5 text-micro font-medium transition-colors",
      FOCUS_RING_INSET,
      active
        ? "bg-surface-selected text-foreground shadow-hairline"
        : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
    );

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
              ["all", "全部步骤", "All"],
              ["key", "关键动作", "Key"],
              ["issues", "异常/慢步骤", "Issues"],
            ] as const
          ).map(([id, zh, en]) => (
            <button
              key={id}
              type="button"
              onClick={() => setFilter(id)}
              aria-pressed={filter === id}
              className={chipBtn(filter === id)}
            >
              {tr(locale, zh, en)}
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
              title={tr(locale, NOISE_META[id].zhTitle, NOISE_META[id].enTitle)}
              className={chipBtn(noiseKind === id)}
            >
              {tr(locale, NOISE_META[id].zh, NOISE_META[id].en)}
            </button>
          ))}
        </div>
        <label className="flex h-6 items-center gap-1 rounded border border-surface-border px-1.5 text-muted-foreground">
          <Search size={12} aria-hidden="true" />
          <input
            type="search"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            aria-label={tr(
              locale,
              "查找步骤（展开被隐藏的匹配项）",
              "Find steps (shows hidden matches)",
            )}
            placeholder={tr(locale, "查找", "Find")}
            className="w-24 bg-transparent text-micro text-foreground outline-none placeholder:text-faint-foreground"
          />
        </label>
        <button
          type="button"
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => {
            const sel = window.getSelection()?.toString().trim() ?? "";
            sideChatDo({ kind: "open", quotedExcerpt: sel || null });
          }}
          aria-pressed={sideChat.kind !== "discarded"}
          title={tr(
            locale,
            "选中文字后点击即可就选中内容提问",
            "Select text first to ask about it",
          )}
          className={cx(
            "inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro font-medium text-info hover:bg-surface-hover",
            FOCUS_RING_INSET,
          )}
        >
          <MessageCircleQuestion size={12} aria-hidden="true" />
          {tr(locale, "侧聊", "Side chat")}
        </button>
      </div>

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
              onChange={(e) => {
                setFindQuery(e.target.value);
                setFindActive(-1);
              }}
              onKeyDown={(e) => {
                if (e.key === "Escape") closeFind();
                if (e.key !== "Enter" || e.nativeEvent.isComposing) return;
                e.preventDefault();
                goToMatch(stepMatch(findActive, matches.length, e.shiftKey ? -1 : 1));
              }}
              aria-label={tr(locale, "在会话流中查找", "Find in stream")}
              placeholder={tr(locale, "查找全部轮次", "Find in all turns")}
              className="w-36 bg-transparent text-caption text-foreground outline-none placeholder:text-faint-foreground"
            />
            <span
              className="tnum min-w-10 text-right font-mono text-micro text-muted-foreground"
              aria-live="polite"
            >{`${findActive + 1}/${matches.length}`}</span>
            <button
              type="button"
              aria-label={tr(locale, "关闭查找", "Close find")}
              onClick={closeFind}
              className={cx(
                "rounded p-0.5 text-muted-foreground hover:bg-surface-hover",
                FOCUS_RING_INSET,
              )}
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
          onScroll={(e) => keyAnchor.handleScroll(e, turnKeys, layout)}
          emptyContent={
            <EmptyState
              title={tr(locale, "暂无步骤", "No steps yet")}
              hint={tr(locale, "可切换到「原始事件」查看", "See them in List")}
            />
          }
          renderRow={(index) => {
            const turn = model.turns[index];
            return turn ? (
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
            ) : null;
          }}
        />
        {minimap.length > 1 && (
          <nav
            aria-label={tr(locale, "轮次缩略图", "Turn minimap")}
            className="relative w-1.5 shrink-0 bg-inset"
          >
            {minimap.map((mark, index) => {
              const turn = model.turns[index];
              const title = [
                tr(
                  locale,
                  `第 ${turn.turnNumber} 轮 · ${turn.steps.length} 步`,
                  `Turn ${turn.turnNumber} · ${turn.steps.length} steps`,
                ),
                mark.failed &&
                  tr(
                    locale,
                    `异常（${mark.failedSteps} 步失败）`,
                    `failed (${mark.failedSteps} failed steps)`,
                  ),
                turn.prompt?.slice(0, 80),
              ]
                .filter(Boolean)
                .join(" · ");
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

function paintFind(element: Element | null, query: string): void {
  if (typeof CSS === "undefined" || !CSS.highlights) return;
  CSS.highlights.delete("multica-find-active");
  const needle = query.trim().toLowerCase();
  if (!element || !needle) return;
  const ranges: StaticRange[] = [];
  const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const text = node.textContent?.toLowerCase() ?? "";
    for (let at = text.indexOf(needle); at >= 0; at = text.indexOf(needle, at + needle.length)) {
      ranges.push(
        new StaticRange({
          startContainer: node,
          startOffset: at,
          endContainer: node,
          endOffset: at + needle.length,
        }),
      );
    }
  }
  CSS.highlights.set("multica-find-active", new Highlight(...ranges));
}
