import {
  Ban,
  CalendarClock,
  Check,
  ChevronRight,
  CircleHelp,
  FoldHorizontal,
  Lock,
  OctagonAlert,
  RotateCcw,
} from "lucide-react";
import { AnimatePresence, useReducedMotion } from "motion/react";
import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type MouseEvent,
  type PointerEvent,
  type ReactNode,
} from "react";

import { VirtualViewport } from "../../framework/VirtualViewport.tsx";
import { VirtualLayout, scrollTopForIndex, type VirtualRange } from "../../framework/virtualList.ts";
import { useKeyScrollAnchor } from "../../framework/useKeyScrollAnchor.ts";
import { retainTreeFocus } from "../../framework/treeFocus.ts";
import { activityLine } from "../../taskActivity";
import { clockTime, formatDuration } from "../../format";
import { localizeHaltReason } from "../../ordering";
import {
  PHASE_LABEL,
  STATE_FILTERS,
  deriveMissionTimeline,
  earlierLabel,
  filterLanes,
  PHASE_COLOR,
  PHASE_LEGEND,
  hasBars,
  headerLane,
  holdText,
  holdTitle,
  isLive,
  laneLifetimeText,
  laneToday,
  laneTodayText,
  phaseAt,
  splitEarlier,
  taskAgent,
  titleReason,
  verdictColor,
  type Lane,
  type Segment,
  type StateFilter,
  type TaskBar,
  type VerdictMark,
} from "../../missionTimeline";
import type { SourceHold } from "../../attention";
import { formatTaskGrading, isReviewable, type Mission } from "../../missions";
import { SECTION_LABEL, groupTasks, missionClass, taskTitle, type TaskSection } from "../../ordering";
import { TODAY_MS } from "../../home";
import { LINEAR, foldIdleSteady } from "../../timeFold";
import { fitDomain, todayWindow } from "../../timeWindow";
import type { OverviewLine } from "../timeaxis/Overview";
import {
  AxisRow,
  FloatingTip,
  IconButton,
  LiveTail,
  MarkerDots,
  OverviewStrip,
  PlotSvg,
  TailGradient,
  ZoomControls,
  rangeIndices,
  useBreaks,
  useTicks,
  type BreakMark,
  type Tick,
} from "../timeaxis/TimeAxis";
import {
  handleAxisZoomKey,
  nearestPoint,
  toggleSet,
  useAxisPointer,
  useNowWhile,
  useTimelineAxis,
  useWidth,
} from "../timeaxis/useTimeWindow";
import { EmptyState, FOCUS_RING, FOCUS_RING_INSET, FilterChips, chip, cx, tr, useLocale, useNow, verdictLabel, type Locale } from "../ui";
import { useStoredChoice } from "../ViewToggle";
import { TaskPanel } from "./TaskPanel";
import type { HaltGuards } from "./TaskGate";

const LANE_H = 40;
const SECTION_H = 28;
const ROW_H = 34;
const ATTEMPT_H = 28;
const EDGE_SETTLE_MS = 150;
const BAR_H = 14;
const RADIUS = 4;
const GAP = 2;

type Row =
  | { kind: "lane"; key: string; lane: Lane; y: number; h: number; folded: boolean }
  | { kind: "section"; key: string; lane: Lane; section: TaskSection; count: number; y: number; h: number; folded: boolean }
  | { kind: "task"; key: string; lane: Lane; bar: TaskBar; y: number; h: number; depth: 0 | 1; title: string | null; outcome: string | null; retries: number; dim: boolean }
  | { kind: "earlier"; key: string; lane: Lane; count: number; label: string; y: number; h: number; shown: boolean };

interface Hover {
  key: string;
  verdict: VerdictMark | null;
  time: number;
  x: number;
  y: number;
}
interface PlotCtx {
  ids: string;
  plotW: number;
  px: (time: number) => number;
  now: number;
}

const SECTION_SHORT: Record<TaskSection, string> = {
  in_flight: "In flight",
  landed: "Landed",
  sent_back: "Sent back",
  cancelled: "Cancelled",
};
const SECTION_ZH: Record<TaskSection, string> = {
  in_flight: "进行中",
  landed: "已合入或通过",
  sent_back: "已退回",
  cancelled: "已取消",
};
const STATE_FILTER_ZH: Record<(typeof STATE_FILTERS)[number]["id"], string> = {
  all: "全部",
  open: "进行中",
  review: "待验收",
  landed: "已合入",
  "sent-back": "已退回",
  cancelled: "已取消",
};
const LANE_STATE: Record<Lane["state"], [string, string, string, string]> = {
  active: ["active", "进行中", "bg-success", "text-muted-foreground"],
  paused: ["paused", "已暂停", "bg-faint-foreground", "text-muted-foreground"],
  halted: ["halted", "已中止", "bg-warning", "text-warning"],
  done: ["done", "已完成", "bg-faint-foreground", "text-muted-foreground"],
  closed: ["closed", "已关闭", "bg-faint-foreground", "text-muted-foreground"],
};
const ATTEMPT_OUTCOME_ZH: Record<string, string> = {
  "aborted at budget": "超预算中止",
  "waiting for its worker": "等待执行代理",
  "in work": "执行中",
  "in review": "评审中",
  gating: "门禁中",
  accepted: "已通过",
  landed: "已落地",
  "sent back": "已退回",
  cancelled: "已取消",
  rejected: "被拒",
  conflict: "冲突",
  incompatible: "基线冲突",
  unknown: "未知",
};
function localizeAttemptOutcome(outcome: string | null, locale: Locale): string | null {
  if (!outcome || locale !== "zh") return outcome;
  const trimmed = outcome.trim();
  if (trimmed.endsWith(", then cancelled")) {
    const head = trimmed.slice(0, -", then cancelled".length);
    return `${ATTEMPT_OUTCOME_ZH[head] ?? verdictLabel(head, locale)}后取消`;
  }
  return ATTEMPT_OUTCOME_ZH[trimmed] ?? verdictLabel(trimmed, locale);
}
function localizeObjectiveTitle(title: string | null, locale: Locale): string | null {
  if (!title || locale !== "zh") return title;
  const m = /^objective\s+#?(\d+)$/i.exec(title.trim());
  return m ? `目标 #${m[1]}` : title;
}
function localizeMissionName(name: string, locale: Locale): string {
  if (locale !== "zh") return name;
  const m = /^Mission(?:\s+#?(\d+))?$/i.exec(name.trim());
  return m ? (m[1] ? `项目 #${m[1]}` : "项目") : name;
}
function outcomeIcon(outcome: TaskBar["outcome"], locale: Locale): ReactNode {
  switch (outcome) {
    case "landed":
      return <Check size={12} className="text-success" aria-label={tr(locale, "已落地", "landed")} />;
    case "accepted":
      return <Check size={12} className="text-success" aria-label={tr(locale, "已通过", "accepted")} />;
    case "cancelled":
      return <Ban size={11} className="text-faint-foreground" aria-label={tr(locale, "已取消", "cancelled")} />;
    case "aborted":
      return <OctagonAlert size={12} className="text-destructive" aria-label={tr(locale, "已中止", "aborted")} />;
    case "open":
      return null;
  }
}
const LEGEND_DOTS = [
  { color: "var(--success)", zh: "通过", en: "accepted" },
  { color: "var(--destructive)", zh: "拒绝", en: "rejected" },
  { color: "var(--warning)", zh: "冲突 · 不兼容", en: "conflict · incompatible" },
  { color: "var(--info)", zh: "主机故障", en: "host fault" },
] as const;

export function MissionTimeline(p: {
  missions: readonly Mission[];
  holds?: readonly SourceHold[];
  missionFilter: number | null;
  onMissionFilter: (mission: number | null) => void;
  guards: ReadonlyMap<number, HaltGuards>;
  highlightTaskId?: number | null;
  readOnly?: boolean;
  resolveTakeoverHash?: (sessionId: string, missionId: number | null, taskId: number | null, from: string) => string;
  onNavigateHash?: (hash: string) => void;
}) {
  const { missions, holds = [], missionFilter, onMissionFilter, guards, highlightTaskId = null, readOnly = false } = p;
  const { locale, t } = useLocale();
  const reduceMotion = useReducedMotion() ?? false;
  const ids = useId();
  const all = useMemo(() => deriveMissionTimeline(missions, Date.now()), [missions]);
  const live = isLive(all);
  const now = useNowWhile(live);
  const clock = useNow(60_000);
  const timeline = all;

  const [stateFilter, pickState] = useState<StateFilter>("all");
  const [folds, setFolds] = useState<ReadonlyMap<string, boolean>>(() => new Map());
  const [moreMissions, setMoreMissions] = useState(false);
  const setMissionFilter = (next: number | null) => {
    onMissionFilter(next);
    setFolds(new Map());
  };
  const setStateFilter = (next: StateFilter) => {
    pickState(next);
    setFolds(new Map());
  };
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const [hover, setHover] = useState<Hover | null>(null);
  const [legendOpen, setLegendOpen] = useState(false);
  const [edge, setEdge] = useState<number | null>(null);
  const [earlierShown, setEarlierShown] = useState<ReadonlySet<string>>(() => new Set());

  const lanes = useMemo(() => filterLanes(timeline.lanes, missionFilter, stateFilter), [timeline, missionFilter, stateFilter]);
  const holdsSelection = useCallback((bars: readonly TaskBar[]) => bars.some((b) => b.key === selectedKey), [selectedKey]);
  const folded = useCallback(
    (key: string, byDefault: boolean, bars: readonly TaskBar[]) =>
      folds.get(key) ?? (byDefault && missionFilter === null && stateFilter === "all" && !holdsSelection(bars)),
    [folds, missionFilter, stateFilter, holdsSelection],
  );

  const coarse = typeof window !== "undefined" && Boolean(window.matchMedia?.("(pointer: coarse)").matches);
  const laneH = coarse ? 44 : LANE_H;
  const sectionH = coarse ? 44 : SECTION_H;
  const rowH = coarse ? 44 : ROW_H;
  const attemptH = coarse ? 44 : ATTEMPT_H;
  const rows = useMemo(() => {
    const list: Row[] = [];
    let y = 0;
    const push = (row: Row) => {
      list.push(row);
      y += row.h;
    };
    for (const lane of lanes) {
      const laneFolded = folded(lane.key, missionClass(lane.mission) === "closed", lane.bars);
      push({ kind: "lane", key: lane.key, lane, y, h: laneH, folded: laneFolded });
      if (laneFolded) continue;
      for (const { section, groups } of groupTasks(lane.bars, (b) => b.task, lane.mission)) {
        const sectionKey = `${lane.key}:${section}`;
        const sectionBars = groups.flatMap((g) => [g.item, ...g.earlier.map((a) => a.item)]);
        const sectionFolded = folded(sectionKey, section === "cancelled", sectionBars);
        push({ kind: "section", key: sectionKey, lane, section, count: groups.length, y, h: sectionH, folded: sectionFolded });
        if (sectionFolded) continue;
        const earlierKey = `${sectionKey}:earlier`;
        const opened = earlierShown.has(earlierKey);
        const split = splitEarlier(groups, edge, (g) => !opened && holdsSelection([g.item, ...g.earlier.map((a) => a.item)]));
        const pushGroups = (from: typeof groups, dim: boolean) => {
          for (const g of from) {
            push({
              kind: "task",
              key: g.item.key,
              lane,
              bar: g.item,
              y,
              h: rowH,
              depth: 0,
              title: taskTitle(g.task, { missionName: lane.name }),
              outcome: null,
              retries: g.earlier.length + 1,
              dim,
            });
            for (const a of g.earlier) {
              push({
                kind: "task",
                key: a.item.key,
                lane,
                bar: a.item,
                y,
                h: attemptH,
                depth: 1,
                title: null,
                outcome: a.outcome,
                retries: 1,
                dim,
              });
            }
          }
        };
        pushGroups(split.current, false);
        if (split.earlier.length > 0 && edge !== null) {
          push({
            kind: "earlier",
            key: earlierKey,
            lane,
            count: split.earlier.length,
            label: earlierLabel(split.earlier.length, edge, Date.now(), locale),
            y,
            h: attemptH,
            shown: opened,
          });
          if (opened) pushGroups(split.earlier, true);
        }
      }
    }
    return { list, height: y };
  }, [lanes, folded, edge, earlierShown, holdsSelection, locale, laneH, sectionH, rowH, attemptH]);

  const shown = useMemo(() => {
    const bars = lanes.flatMap((l) => l.bars);
    if (bars.length === 0) return { bars, start: timeline.start, end: timeline.end };
    let start = Infinity;
    let end = -Infinity;
    for (const b of bars) {
      start = Math.min(start, b.start);
      end = Math.max(end, b.end ?? timeline.end);
    }
    return { bars, start, end };
  }, [lanes, timeline]);

  const [folding, setFolding] = useStoredChoice("spawn.missions.fold", ["on", "off"] as const, "on");
  const fold = useMemo(
    () => (folding === "off" ? LINEAR : foldIdleSteady(shown.bars.map((b) => [b.start, b.end ?? shown.end] as const))),
    [folding, shown],
  );
  const extent = useMemo(() => fitDomain({ start: fold.fold(shown.start), end: fold.fold(shown.end) }), [fold, shown]);
  const rootRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const rowsRef = useRef<HTMLDivElement>(null);
  const width = useWidth(scrollRef);
  const layout = useMemo(() => VirtualLayout.fromHeights(rows.list.length, (i) => rows.list[i].h), [rows]);
  const rowIndexByKey = useMemo(() => new Map(rows.list.map((r, i) => [r.key, i])), [rows]);
  const keyAnchor = useKeyScrollAnchor<string>();
  const rowKeys = useMemo(() => rows.list.map((r) => r.key), [rows]);
  useLayoutEffect(() => {
    keyAnchor.restore(scrollRef.current, rowKeys, layout);
  }, [keyAnchor, rowKeys, layout]);

  const revealRow = useCallback(
    (row: Row) => {
      const el = scrollRef.current;
      const index = rowIndexByKey.get(row.key);
      if (!el || index === undefined) return;
      const target = scrollTopForIndex(layout, index, el.scrollTop, el.clientHeight);
      if (target !== null) el.scrollTop = target;
      keyAnchor.capture(el, rowKeys, layout);
    },
    [layout, rowIndexByKey, keyAnchor, rowKeys],
  );

  const highlightHandledRef = useRef<number | null>(null);
  useEffect(() => {
    if (highlightTaskId === null || highlightHandledRef.current === highlightTaskId) return;
    const target = rows.list.find(
      (r): r is Extract<Row, { kind: "task" }> => r.kind === "task" && r.bar.task.id === highlightTaskId,
    );
    if (!target) return;
    highlightHandledRef.current = highlightTaskId;
    setSelectedKey((cur) => (cur === target.key ? cur : target.key));
    revealRow(target);
    const timer = window.setTimeout(() => {
      scrollRef.current
        ?.querySelector<HTMLElement>(`[data-task-id="${highlightTaskId}"]`)
        ?.scrollIntoView({ block: "center", behavior: "smooth" });
    }, 150);
    return () => window.clearTimeout(timer);
  }, [highlightTaskId, rows, revealRow]);

  const labelW = width < 640 ? 132 : width >= 1200 ? 330 : 236;
  const plotW = Math.max(0, width - labelW - 20);
  const { view, px, pan } = useTimelineAxis(extent, fold, scrollRef, labelW, plotW, reduceMotion);
  const { domain, since } = view;

  const leftEdge = fold.unfold(domain.from);
  const edgeTarget = leftEdge > shown.start ? leftEdge : null;
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout>;
    const settle = () => {
      if (pan.dragging) timer = setTimeout(settle, EDGE_SETTLE_MS);
      else setEdge(edgeTarget);
    };
    timer = setTimeout(settle, EDGE_SETTLE_MS);
    return () => clearTimeout(timer);
  }, [edgeTarget, pan]);

  const ticks = useTicks(domain, plotW, fold);
  const breaks = useBreaks(domain, plotW, fold);

  const today = useCallback(() => {
    const win = todayWindow(fold.fold, shown, Date.now(), TODAY_MS);
    if (win.mode === "since") since(win.from);
    else view.fit();
  }, [fold, shown, since, view]);
  const opened = useRef(false);
  useLayoutEffect(() => {
    if (opened.current || plotW <= 0 || shown.bars.length === 0) return;
    opened.current = true;
    const win = todayWindow(fold.fold, shown, Date.now(), TODAY_MS);
    if (win.mode === "since") since(win.from);
  }, [plotW, shown, fold, since]);

  const overviewLines = useMemo<OverviewLine[]>(() => {
    const count = Math.max(shown.bars.length - 1, 1);
    return shown.bars.flatMap((bar, i) =>
      bar.segments.map((seg, at) => ({
        id: `${bar.key}:${at}`,
        from: fold.fold(seg.start),
        to: fold.fold(seg.end ?? shown.end),
        y: shown.bars.length === 1 ? 0.5 : i / count,
        color: PHASE_COLOR[seg.phase],
      })),
    );
  }, [shown, fold]);

  const selected = rows.list.find((r) => r.key === selectedKey) ?? null;
  const selectedRow = selected?.kind === "task" ? selected : null;
  const zoomToBar = (bar: TaskBar) => view.zoomTo(fold.fold(bar.start), fold.fold(bar.end ?? clock));
  const toggleFold = (key: string, wasFolded: boolean) => setFolds((cur) => new Map(cur).set(key, !wasFolded));
  const toggleEarlier = (key: string) => setEarlierShown((cur) => toggleSet(cur, key));
  const choose = (row: Row) => {
    if (row.kind === "earlier") toggleEarlier(row.key);
    else if (row.kind !== "task") toggleFold(row.key, row.folded);
    else setSelectedKey((cur) => (cur === row.key ? null : row.key));
  };

  const locate = (event: PointerEvent | MouseEvent) => {
    const rect = rowsRef.current!.getBoundingClientRect();
    const y = event.clientY - rect.top;
    const x = event.clientX - rect.left - labelW;
    const row = y >= 0 && y < layout.totalHeight ? (rows.list[layout.indexAtY(y)] ?? null) : null;
    const verdict = row?.kind === "task" && x >= 0 ? nearestPoint(row.bar.verdicts, x, px) : null;
    return { row, x, verdict, time: fold.unfold(domain.from + x * view.scale) };
  };

  const pointerHandlers = useAxisPointer({
    pan,
    rootRef,
    locate,
    onHover: (loc, rx, ry) => {
      if (!loc?.row) setHover(null);
      else if (loc.row.kind === "task" || loc.x < 0)
        setHover({ key: loc.row.key, verdict: loc.verdict, time: loc.time, x: rx, y: ry });
      else setHover({ key: loc.row.key, verdict: null, time: loc.time, x: -1, y: -1 });
    },
    onClick: ({ row, x }) => {
      if (row && x >= 0) choose(row);
    },
    onDoubleClick: ({ row, x }) => {
      if (row?.kind === "task" && x >= 0) zoomToBar(row.bar);
    },
  });

  const taskRows = rows.list.filter((r): r is Extract<Row, { kind: "task" }> => r.kind === "task");
  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (handleAxisZoomKey(e.key, view)) return;
    const index = selected ? taskRows.findIndex((r) => r.key === selected.key) : -1;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      retainTreeFocus(e.currentTarget, document.activeElement);
      e.preventDefault();
      const next = taskRows[Math.min(taskRows.length - 1, Math.max(0, index + (e.key === "ArrowDown" ? 1 : -1)))];
      if (next) {
        choose(next);
        revealRow(next);
      }
    } else if (e.key === "Enter" && selectedRow) zoomToBar(selectedRow.bar);
    else if (e.key === "Escape") setSelectedKey(null);
    else if (e.key === "t") today();
  };

  const hoveredRow = hover ? rows.list.find((r) => r.key === hover.key) : undefined;
  const nowX = live ? px(now) : null;
  const totalTasks = timeline.lanes.reduce((sum, l) => sum + l.bars.length, 0);
  const plotCtx: PlotCtx = { ids, plotW, px, now };

  return (
    <div ref={rootRef} className="relative flex min-h-0 flex-1 flex-col">
      {!hasBars(timeline) ? (
        <EmptyState
          className="flex-1"
          title={t("暂无任务", "No tasks yet")}
          hint={t("分配任务后会出现在这里", "Tasks appear here once one is assigned")}
        />
      ) : (
        <>
          <div className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2 px-4 py-2 sm:px-5">
            {timeline.lanes.length > 1 && (
              <MissionChips
                lanes={timeline.lanes}
                value={missionFilter}
                onChange={setMissionFilter}
                more={moreMissions}
                onMore={() => setMoreMissions(!moreMissions)}
              />
            )}
            <FilterChips
              label={t("任务状态", "Task state")}
              value={stateFilter}
              onChange={setStateFilter}
              className="max-sm:w-full max-sm:flex-nowrap max-sm:overflow-x-auto max-sm:pr-6 max-sm:[mask-image:linear-gradient(to_right,#000_calc(100%-24px),transparent)] max-sm:[scrollbar-width:none] max-sm:[&::-webkit-scrollbar]:hidden"
              itemClassName="max-w-56 shrink-0 whitespace-nowrap truncate pointer-coarse:min-h-11 max-sm:min-h-11"
              options={STATE_FILTERS.map((e) => {
                const base = locale === "zh" ? STATE_FILTER_ZH[e.id] : e.label;
                if (e.id !== "review") return { id: e.id, label: base };
                const reviewCount = timeline.lanes
                  .filter((l) => missionFilter === null || l.mission.id === missionFilter)
                  .reduce((n, l) => n + l.bars.filter((b) => isReviewable(b.task)).length, 0);
                return {
                  id: e.id,
                  label: reviewCount > 0 ? `${base} ${reviewCount}` : base,
                };
              })}
            />
            <div className="ml-auto flex items-center gap-1">
              <IconButton
                label={t("颜色含义", "What the colours mean")}
                active={legendOpen}
                pressed={legendOpen}
                onClick={() => setLegendOpen((o) => !o)}
              >
                <CircleHelp size={14} />
              </IconButton>
              {(fold !== LINEAR || folding === "off") && (
                <button
                  type="button"
                  aria-pressed={folding === "on"}
                  onClick={() => setFolding(folding === "on" ? "off" : "on")}
                  title={
                    folding === "on"
                      ? t("已折叠 ≥30 分钟的空闲时段；点击切换线性时间轴", "Idle stretches (≥30 min) folded; click for a linear axis")
                      : t("线性时间轴；点击折叠空闲时段", "Linear axis; click to fold idle stretches")
                  }
                  className={cx(
                    "inline-flex h-7 items-center gap-1.5 rounded-md px-2 text-caption transition-colors hover:bg-surface-hover pointer-coarse:h-11",
                    folding === "on" ? "text-foreground" : "text-muted-foreground",
                    FOCUS_RING,
                  )}
                >
                  <FoldHorizontal size={13} />
                  {folding === "on" ? t("折叠空闲", "Idle folded") : t("线性", "Linear")}
                </button>
              )}
              <ZoomControls view={view} fitLabel={t("适配全部任务", "Fit every task")}>
                <IconButton
                  label={t("今天：最近 24 小时 (t)", "Today: the last 24 h (t)")}
                  onClick={today}
                  active={view.follow.mode === "since"}
                >
                  <CalendarClock size={13} />
                </IconButton>
              </ZoomControls>
            </div>
          </div>
          {legendOpen && (
            <div className="shrink-0 px-4 pb-2 sm:px-5">
              <ul className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1" aria-label={t("阶段", "Phases")}>
                {PHASE_LEGEND.map((e) => (
                  <li key={e.label} className="flex items-center gap-1.5 text-caption text-muted-foreground">
                    <span
                      aria-hidden="true"
                      className="h-1.5 w-3 rounded-full"
                      style={{
                        background: e.hatch
                          ? `repeating-linear-gradient(45deg, ${e.color} 0 2px, transparent 2px 4px)`
                          : e.color,
                      }}
                    />
                    {locale === "zh" ? e.zh : e.label}
                  </li>
                ))}
                {LEGEND_DOTS.map((d) => (
                  <li key={d.en} className="flex items-center gap-1.5 text-caption text-muted-foreground">
                    <span aria-hidden="true" className="size-2 rounded-full" style={{ background: d.color }} />
                    {t(d.zh, d.en)}
                  </li>
                ))}
              </ul>
            </div>
          )}

          <OverviewStrip
            labelW={labelW}
            plotW={plotW}
            duration={formatDuration(timeline.end - timeline.start)}
            subtitle={
              <>
                {t(`${totalTasks} 个任务`, `${totalTasks} task${totalTasks === 1 ? "" : "s"}`)}
                {timeline.openCount > 0 && t(` · ${timeline.openCount} 在途`, ` · ${timeline.openCount} open`)}
              </>
            }
            lines={overviewLines}
            extent={extent}
            domain={domain}
            view={view}
          />

          <div className="relative flex min-h-0 flex-1">
            <div className="flex min-w-0 flex-1 flex-col">
              <AxisRow ticks={ticks} breaks={breaks} labelW={labelW} plotW={plotW} caption={t("任务 · 子任务", "Mission · task")} />
              <VirtualViewport
                layout={layout}
                scrollRef={scrollRef}
                contentRef={rowsRef}
                scrollClassName="min-h-0 flex-1 overflow-x-hidden overflow-y-auto pb-6"
                onScroll={(e) => keyAnchor.handleScroll(e, rowKeys, layout)}
                emptyContent={
                  <p className="px-5 py-10 text-center text-caption text-faint-foreground">
                    {t("没有符合筛选条件的任务", "No task matches these filters")}
                  </p>
                }
                contentClassName={cx("relative select-none", FOCUS_RING_INSET, pan.dragging ? "cursor-grabbing" : "cursor-default")}
                contentProps={{
                  role: "tree",
                  "aria-label": t("任务时间线", "Missions timeline"),
                  tabIndex: 0,
                  onKeyDown,
                  ...pointerHandlers,
                }}
                renderRow={(index) => {
                  const row = rows.list[index];
                  if (!row || row.kind === "lane") return null;
                  if (row.kind === "earlier") {
                    return (
                      <EarlierRowLabel
                        key={row.key}
                        row={row}
                        labelW={labelW}
                        short={labelW < 200}
                        onToggle={() => toggleEarlier(row.key)}
                      />
                    );
                  }
                  if (row.kind === "section") {
                    return (
                      <SectionRowLabel
                        key={row.key}
                        row={row}
                        short={labelW < 200}
                        onToggle={() => toggleFold(row.key, row.folded)}
                      />
                    );
                  }
                  return (
                    <TaskLabel
                      key={row.key}
                      row={row}
                      labelW={labelW}
                      titled={labelW >= 200}
                      hovered={hover?.key === row.key}
                      selected={selected?.key === row.key}
                      highlighted={highlightTaskId !== null && row.bar.task.id === highlightTaskId}
                      onSelect={() => choose(row)}
                    />
                  );
                }}
                renderOverlay={(range) => (
                  <MissionPlot
                    range={range}
                    rows={rows.list}
                    ctx={plotCtx}
                    height={rows.height}
                    labelW={labelW}
                    breaks={breaks}
                    ticks={ticks}
                    nowX={nowX}
                    hover={hover}
                  />
                )}
                renderTop={(range) =>
                  rangeIndices(range).map((index) => {
                    const row = rows.list[index];
                    if (!row || row.kind !== "lane") return null;
                    return (
                      <LaneLabel
                        key={row.key}
                        row={row}
                        whole={headerLane(timeline.lanes, row.lane)}
                        now={clock}
                        hold={holds.find((h) => h.hold === row.lane.mission.hold) ?? null}
                        onToggle={() => toggleFold(row.key, row.folded)}
                      />
                    );
                  })
                }
              />
            </div>

            <AnimatePresence>
              {selectedRow && (
                <TaskPanel
                  key={selectedRow.key}
                  bar={selectedRow.bar}
                  lane={selectedRow.lane}
                  now={clock}
                  guards={selectedRow.lane.mission.id !== null ? (guards.get(selectedRow.lane.mission.id) ?? null) : null}
                  reduceMotion={reduceMotion}
                  readOnly={readOnly}
                  resolveTakeoverHash={p.resolveTakeoverHash}
                  onNavigateHash={p.onNavigateHash}
                  onClose={() => setSelectedKey(null)}
                  onZoom={() => zoomToBar(selectedRow.bar)}
                />
              )}
            </AnimatePresence>
          </div>
        </>
      )}

      {hover && hover.x >= 0 && !pan.dragging && hoveredRow?.kind === "task" && (
        <FloatingTip x={hover.x} y={hover.y} flip={hover.x > (rootRef.current?.clientWidth ?? 0) - 320}>
          <TaskTip
            bar={hoveredRow.bar}
            title={hoveredRow.title ?? taskTitle(hoveredRow.bar.task, { missionName: hoveredRow.lane.name })}
            verdict={hover.verdict}
            time={hover.time}
            now={clock}
          />
        </FloatingTip>
      )}
    </div>
  );
}

function MissionPlot(p: {
  range: VirtualRange;
  rows: Row[];
  ctx: PlotCtx;
  height: number;
  labelW: number;
  breaks: BreakMark[];
  ticks: Tick[];
  nowX: number | null;
  hover: Hover | null;
}) {
  const { ids, plotW, px, now } = p.ctx;
  return (
    <PlotSvg
      clipId={`${ids}-plot`}
      plotW={plotW}
      height={p.height}
      labelW={p.labelW}
      breaks={p.breaks}
      ticks={p.ticks}
      nowX={p.nowX}
      defs={
        <>
          {(Object.keys(PHASE_COLOR) as Array<keyof typeof PHASE_COLOR>).map((k) => (
            <TailGradient key={k} id={`${ids}-tail-${k}`} color={PHASE_COLOR[k]} />
          ))}
          <pattern id={`${ids}-hatch`} width={5} height={5} patternUnits="userSpaceOnUse" patternTransform="rotate(45)">
            <rect width={5} height={5} fill="var(--warning)" opacity={0.14} />
            <line x1={0} y1={0} x2={0} y2={5} stroke="var(--warning)" strokeWidth={2} opacity={0.75} />
          </pattern>
        </>
      }
    >
      {rangeIndices(p.range).map((index) => {
        const row = p.rows[index];
        if (!row || row.kind === "section" || row.kind === "earlier") return null;
        if (row.kind === "lane") {
          if (row.lane.bars.length === 0) return null;
          const y = row.y + row.h - 1;
          return (
            <g key={row.key} opacity={0.35}>
              {row.lane.bars.map((b) => (
                <line
                  key={b.key}
                  x1={px(b.start)}
                  x2={Math.max(px(b.end ?? now), px(b.start) + 2)}
                  y1={y}
                  y2={y}
                  stroke="var(--muted-foreground)"
                  strokeWidth={2}
                  strokeLinecap="round"
                />
              ))}
            </g>
          );
        }
        return (
          <g key={row.key} opacity={row.dim ? 0.45 : undefined}>
            <Bar
              bar={row.bar}
              cy={row.y + row.h / 2 + (row.depth === 0 ? 3 : 1)}
              ctx={p.ctx}
              hovered={p.hover?.key === row.key ? p.hover.verdict : null}
            />
          </g>
        );
      })}
    </PlotSvg>
  );
}

function MissionChips(p: {
  lanes: readonly Lane[];
  value: number | null;
  onChange: (next: number | null) => void;
  more: boolean;
  onMore: () => void;
}) {
  const { t } = useLocale();
  const closed = p.lanes.filter((l) => missionClass(l.mission) === "closed");
  const shown = p.lanes.filter((l) => missionClass(l.mission) !== "closed");
  const picked = closed.find((l) => l.mission.id === p.value);
  const extra = p.more ? closed : picked ? [picked] : [];
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1">
      <FilterChips
        label={t("任务", "Mission")}
        value={p.value}
        onChange={p.onChange}
        itemClassName="max-w-56 truncate"
        options={[
          { id: null, label: t("全部任务", "All missions") },
          ...[...shown, ...extra].map((l) => ({ id: l.mission.id, label: l.name })),
        ]}
      />
      {closed.length > 0 && (
        <button
          type="button"
          aria-expanded={p.more}
          onClick={p.onMore}
          title={p.more ? t("隐藏已关闭任务", "Hide the closed missions") : t("显示已关闭任务", "Show the closed missions")}
          className={cx(chip(false), FOCUS_RING)}
        >
          {p.more ? t("收起", "Fewer") : t(`更多 · ${closed.length} 个已关闭`, `More · ${closed.length} closed`)}
          <ChevronRight
            size={12}
            aria-hidden="true"
            className={cx("transition-transform motion-reduce:transition-none", p.more && "rotate-180")}
          />
        </button>
      )}
    </div>
  );
}

function TreeFoldRow(p: {
  level: number;
  y: number;
  h: number;
  expanded: boolean;
  divExpanded?: boolean;
  chevronSize?: number;
  rowClass: string;
  buttonClass: string;
  buttonStyle?: CSSProperties;
  ariaLabel?: string;
  title?: string;
  onToggle: () => void;
  children: ReactNode;
}) {
  const chev = p.chevronSize ?? 11;
  return (
    <div
      role="treeitem"
      aria-level={p.level}
      aria-expanded={p.divExpanded ? p.expanded : undefined}
      className={cx("pointer-events-none absolute inset-x-0 flex", p.rowClass)}
      style={{ top: p.y, height: p.h }}
      onPointerDown={(e) => e.stopPropagation()}
    >
      <button
        type="button"
        aria-expanded={p.divExpanded ? undefined : p.expanded}
        aria-label={p.ariaLabel}
        title={p.title}
        onClick={p.onToggle}
        className={cx("pointer-events-auto bg-page-canvas pointer-coarse:min-h-full", p.buttonClass, FOCUS_RING)}
        style={p.buttonStyle}
      >
        <ChevronRight
          size={chev}
          aria-hidden="true"
          className={cx(
            "shrink-0 transition-transform duration-150 motion-reduce:transition-none",
            chev > 11 && "text-faint-foreground",
            p.expanded && "rotate-90",
          )}
        />
        {p.children}
      </button>
    </div>
  );
}

function EarlierRowLabel(p: {
  row: Extract<Row, { kind: "earlier" }>;
  labelW: number;
  short: boolean;
  onToggle: () => void;
}) {
  const { t } = useLocale();
  const { row } = p;
  return (
    <TreeFoldRow
      level={3}
      y={row.y}
      h={row.h}
      expanded={row.shown}
      divExpanded
      rowClass="items-center pl-9"
      buttonClass="inline-flex h-full min-w-0 items-center gap-1.5 rounded px-1 text-micro text-faint-foreground hover:text-foreground"
      buttonStyle={{ maxWidth: Math.max(0, p.labelW - 44) }}
      ariaLabel={row.label}
      title={`${row.label}: ${row.shown ? t("再次折叠", "fold them again") : t("展开显示（淡色）", "show them, dimmed")}`}
      onToggle={p.onToggle}
    >
      <span className="tnum truncate">{p.short ? t(`${row.count} 个更早`, `${row.count} earlier`) : row.label}</span>
    </TreeFoldRow>
  );
}

function SectionRowLabel(p: { row: Extract<Row, { kind: "section" }>; short: boolean; onToggle: () => void }) {
  const { locale } = useLocale();
  const { row } = p;
  return (
    <TreeFoldRow
      level={2}
      y={row.y}
      h={row.h}
      expanded={!row.folded}
      rowClass="items-center pl-7"
      buttonClass="inline-flex h-full items-center gap-1.5 rounded px-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground hover:text-foreground"
      onToggle={p.onToggle}
    >
      {locale === "zh" ? SECTION_ZH[row.section] : (p.short ? SECTION_SHORT : SECTION_LABEL)[row.section]}
      <span className="tnum font-normal tracking-normal text-muted-foreground">{row.count}</span>
    </TreeFoldRow>
  );
}

function LaneLabel(p: {
  row: Extract<Row, { kind: "lane" }>;
  whole: Lane;
  now: number;
  hold: SourceHold | null;
  onToggle: () => void;
}) {
  const { row, whole, now, hold } = p;
  const { lane } = row;
  const { locale, t } = useLocale();
  const [enState, zhState, dotCls, textCls] = LANE_STATE[lane.state];
  const stateWord = locale === "zh" ? zhState : enState;
  const day = laneToday(whole, now);
  const rawToday = laneTodayText(day, now, locale);
  const today =
    locale === "zh" && day.lastBack
      ? rawToday.replace(` ${day.lastBack.verdict}（`, ` ${verdictLabel(day.lastBack.verdict, locale)}（`)
      : rawToday;
  const lifetime =
    locale === "zh"
      ? [
          `共 ${lane.counts.total} 个任务`,
          lane.counts.landed > 0 ? `${lane.counts.landed} 已落地` : null,
          lane.counts.open > 0 ? `${lane.counts.open} 在途` : null,
          lane.counts.sentBack > 0 ? `${lane.counts.sentBack} 退回` : null,
          lane.counts.cancelled > 0 ? `${lane.counts.cancelled} 取消` : null,
        ]
          .filter(Boolean)
          .join(" · ")
      : laneLifetimeText(lane.counts);
  const resident = lane.mission.objectives?.resident?.trim();
  const acceptBy = lane.mission.gate
    ? lane.mission.accept === "gate"
      ? t("仅门禁", "the gate")
      : t("评审后门禁", "review, then the gate")
    : t("评审", "review");
  return (
    <TreeFoldRow
      level={1}
      y={row.y}
      h={row.h}
      expanded={!row.folded}
      chevronSize={13}
      rowClass="items-center px-3"
      buttonClass="flex h-full min-w-0 max-w-full items-center gap-2 overflow-hidden rounded-md py-0.5 pr-2 text-left"
      onToggle={p.onToggle}
    >
      <span className="tnum shrink-0 font-mono text-caption text-faint-foreground">#{lane.mission.id ?? "?"}</span>
      <span className="min-w-[4rem] max-w-[24rem] truncate text-label font-semibold text-foreground">{localizeMissionName(lane.name, locale)}</span>
      {resident ? (
        <span className="max-w-36 truncate text-caption text-muted-foreground" title={resident}>
          {t("常驻", "Resident")} · {resident}
        </span>
      ) : lane.mission.objectives ? (
        <span className="truncate text-caption text-warning">{t("未指定常驻", "No resident assigned")}</span>
      ) : null}
      {lane.state === "active" && !lane.halted ? (
        <span role="img" aria-label={stateWord} title={stateWord} className={cx("size-1.5 shrink-0 rounded-full", dotCls)} />
      ) : (
        <span className={cx("flex shrink-0 items-center gap-1.5 whitespace-nowrap text-caption", textCls)}>
          <span aria-hidden="true" className={cx("size-1.5 shrink-0 rounded-full", dotCls)} />
          {stateWord}
        </span>
      )}
      {lane.halted && (
        <span
          className="min-w-0 truncate text-caption text-warning/90"
          title={localizeHaltReason(lane.halted, locale)}
        >
          · {localizeHaltReason(lane.halted, locale)}
        </span>
      )}
      <span
        className="tnum hidden min-w-0 flex-1 truncate text-caption text-muted-foreground sm:inline"
        title={`${today}${day.lastBack?.reason ? `\n\n${titleReason(day.lastBack.reason)}\n` : ""}\n${lifetime}\n${t(`验收方式：${acceptBy}`, `accepted by ${acceptBy}`)}`}
      >
        {today}
      </span>
      {hold && (
        <span className="flex shrink-0 items-center gap-1 text-caption text-warning" title={holdTitle(hold, now)}>
          <Lock size={11} aria-hidden="true" />
          {holdText(hold, now, locale)}
        </span>
      )}
    </TreeFoldRow>
  );
}

function TaskLabel(p: {
  row: Extract<Row, { kind: "task" }>;
  labelW: number;
  titled: boolean;
  hovered: boolean;
  selected: boolean;
  highlighted: boolean;
  onSelect: () => void;
}) {
  const { row, labelW, titled, hovered, selected, highlighted, onSelect } = p;
  const { bar } = row;
  const { locale, t } = useLocale();
  const { task } = bar;
  const output = task.state === "delivered" ? task.activity?.at_ms : null;
  const agent = taskAgent(task, locale);
  const evidence = output == null ? "" : t(` · 最近输出 ${clockTime(output)}`, ` · Last output ${clockTime(output)}`);
  const nested = row.depth === 1;
  const localizedOutcome = localizeAttemptOutcome(row.outcome, locale);
  const localizedTitle = localizeObjectiveTitle(row.title, locale);
  const fallbackObjective =
    task.objective !== null ? t(`目标 #${task.objective}`, `objective ${task.objective}`) : "";
  const labelText = localizedTitle
    ? `${bar.label} · ${localizedTitle}`
    : localizedOutcome
      ? `${bar.label} · ${localizedOutcome}`
      : fallbackObjective
        ? `${bar.label} · ${fallbackObjective}`
        : bar.label;
  const retried = nested ? 0 : row.retries - 1;
  const sentBack = bar.attempts - 1;
  const again = retried + sentBack;
  const againTitle = [
    retried > 0
      ? t(
          `目标 #${task.objective ?? "?"} 第 ${row.retries} 次尝试`,
          `attempt ${row.retries} at objective ${task.objective ?? "?"}`,
        )
      : null,
    sentBack > 0
      ? t(`退回 ${sentBack} 次`, `sent back ${sentBack} time${sentBack === 1 ? "" : "s"}`)
      : null,
  ]
    .filter(Boolean)
    .join(locale === "zh" ? "；" : "; ");

  return (
    <div
      role="treeitem"
      aria-level={nested ? 4 : 3}
      aria-selected={selected}
      data-task-id={task.id ?? undefined}
      data-task-highlight={highlighted ? "true" : undefined}
      className={cx(
        "absolute inset-x-0 flex items-center transition-colors duration-150 motion-reduce:transition-none",
        selected
          ? "bg-surface-selected"
          : highlighted
            ? "bg-info-tint/60 ring-1 ring-inset ring-info/60"
            : hovered
              ? "bg-surface-hover"
              : "",
        row.dim && "opacity-55",
      )}
      style={{ top: row.y, height: row.h }}
    >
      <button
        type="button"
        tabIndex={-1}
        onClick={onSelect}
        onPointerDown={(e) => e.stopPropagation()}
        title={`${labelText} · ${agent}${evidence}`}
        className={cx("flex h-full shrink-0 items-center gap-2 pr-3 text-left outline-none", nested ? "pl-12" : "pl-9")}
        style={{ width: labelW }}
      >
        <span className="flex min-w-0 flex-1 flex-col leading-none">
          <span className="flex min-w-0 items-center gap-1">
            {nested && <span aria-hidden="true" className="h-3 w-2 shrink-0 border-b border-l border-border-strong" />}
            <span
              className={cx(
                "tnum shrink-0 font-mono",
                nested ? "text-micro text-muted-foreground" : titled ? "text-micro text-faint-foreground" : "text-caption text-foreground/90",
              )}
            >
              {bar.label}
            </span>
            {titled && (
              <span
                className={cx(
                  "min-w-0 truncate",
                  nested
                    ? cx("text-micro", row.outcome?.startsWith("aborted") ? "text-destructive" : "text-muted-foreground")
                    : "flex-1 text-caption text-foreground",
                )}
              >
                {nested ? localizedOutcome : (localizedTitle ?? fallbackObjective)}
              </span>
            )}
          </span>
          <span className="truncate text-micro leading-3 text-muted-foreground">
            {agent}
            {evidence}
          </span>
        </span>
        {again > 0 && (
          <span className="tnum flex shrink-0 items-center gap-0.5 text-micro text-warning" title={againTitle} aria-label={againTitle}>
            <RotateCcw size={10} aria-hidden="true" />
            {again}
          </span>
        )}
        <span className={cx("flex shrink-0 items-center", !nested && "ml-auto")}>{outcomeIcon(bar.outcome, locale)}</span>
      </button>
    </div>
  );
}

function segmentPath(x0: number, x1: number, top: number, h: number, left: boolean, right: boolean) {
  const w = Math.max(x1 - x0, 1);
  const rl = left ? Math.min(RADIUS, w / 2, h / 2) : 0;
  const rr = right ? Math.min(RADIUS, w / 2, h / 2) : 0;
  const bottom = top + h;
  return (
    `M${x0 + rl} ${top}H${x1 - rr}` +
    (rr ? `Q${x1} ${top} ${x1} ${top + rr}V${bottom - rr}Q${x1} ${bottom} ${x1 - rr} ${bottom}` : `V${bottom}`) +
    `H${x0 + rl}` +
    (rl ? `Q${x0} ${bottom} ${x0} ${bottom - rl}V${top + rl}Q${x0} ${top} ${x0 + rl} ${top}` : `V${top}`) +
    "Z"
  );
}

function Bar({ bar, cy, ctx, hovered }: { bar: TaskBar; cy: number; ctx: PlotCtx; hovered: VerdictMark | null }) {
  const { px, plotW, now } = ctx;
  const start = px(bar.start);
  const end = px(bar.end ?? Math.max(now, bar.start));
  if (end < -40 || start > plotW + 40) return null;
  const top = cy - BAR_H / 2;
  const faded = bar.outcome === "cancelled" || bar.outcome === "aborted";
  const last = bar.segments.length - 1;
  const totalLabel = formatDuration((bar.end ?? now) - bar.start);
  const capRoom = bar.outcome === "open" ? 0 : 12;

  return (
    <g opacity={faded ? 0.5 : 1}>
      {bar.segments.map((seg, i) => (
        <SegmentMark key={i} segment={seg} first={i === 0} last={i === last} top={top} ctx={ctx} stalled={bar.stalled} />
      ))}
      {bar.returns.map((back, i) => {
        const from = px(back.from);
        const to = px(back.to);
        const lift = top - 2;
        const peak = top - 10;
        return (
          <g key={i} fill="none" stroke="var(--warning)" strokeWidth={1.25} strokeLinecap="round" opacity={0.85}>
            <path d={`M${from} ${lift}C${from} ${peak} ${to} ${peak} ${to} ${lift}`} />
            <path d={`M${to - 3} ${lift - 4}L${to} ${lift}L${to + 3.5} ${lift - 3}`} />
          </g>
        );
      })}
      <MarkerDots
        items={bar.verdicts}
        cy={cy}
        plotW={plotW}
        px={px}
        keyOf={(_, i) => i}
        atOf={(v) => v.at}
        colorOf={(v) => verdictColor(v.verdict)}
        hovered={hovered}
      />
      <EndCap bar={bar} x={end} cy={cy} />
      {end + capRoom + 6 + totalLabel.length * 6.2 <= plotW && (
        <text x={end + capRoom + 6} y={cy} dy="0.35em" fontSize={11} className="tnum" fill="var(--muted-foreground)">
          {totalLabel}
        </text>
      )}
    </g>
  );
}

function SegmentMark(p: {
  segment: Segment;
  first: boolean;
  last: boolean;
  top: number;
  ctx: PlotCtx;
  stalled: boolean;
}) {
  const { segment, first, last, top, ctx, stalled } = p;
  const { locale } = useLocale();
  const { px, plotW, now, ids } = ctx;
  const a = px(segment.start);
  const b = px(segment.end ?? Math.max(now, segment.start));
  if (b < -8 || a > plotW + 8) return null;
  const x0 = Math.max(a, -8);
  const x1 = Math.min(Math.max(b - (last ? 0 : GAP), a + 1), plotW + 8);
  const color = PHASE_COLOR[segment.phase];
  const revise = segment.phase === "revise";
  const fill = revise ? `url(#${ids}-hatch)` : color;
  const durationText = formatDuration((segment.end ?? now) - segment.start);
  const phase = PHASE_LABEL[segment.phase][locale];
  const width = x1 - x0;
  const phaseW = phase.length * (locale === "zh" ? 10 : 6);
  const label =
    width >= phaseW + durationText.length * 6 + 22
      ? `${phase} · ${durationText}`
      : width >= phaseW + 10
        ? phase
        : durationText;
  const cy = top + BAR_H / 2;

  return (
    <g>
      {segment.end === null ? (
        <>
          <path d={segmentPath(x0, Math.max(x1 - 28, x0 + 1), top, BAR_H, first, false)} fill={fill} />
          <LiveTail x0={x0} x1={x1} cy={cy} h={BAR_H} color={color} gradient={`${ids}-tail-${segment.phase}`} stalled={stalled} />
        </>
      ) : (
        <path d={segmentPath(x0, x1, top, BAR_H, first, last)} fill={fill} />
      )}
      {!revise && width >= label.length * 5.8 + 10 && (
        <text x={(x0 + x1) / 2} y={cy} dy="0.35em" textAnchor="middle" fontSize={10} fontWeight={500} className="tnum" fill="var(--bar-label)">
          {label}
        </text>
      )}
    </g>
  );
}

function EndCap({ bar, x, cy }: { bar: TaskBar; x: number; cy: number }) {
  if (bar.outcome === "landed" || bar.outcome === "accepted") {
    return (
      <g transform={`translate(${x + 6} ${cy})`}>
        <circle r={5} fill="var(--success)" stroke="var(--page-canvas)" strokeWidth={2} />
        <path
          d="M-2.2 0.1L-0.6 1.7L2.3 -1.6"
          fill="none"
          stroke="var(--page-canvas)"
          strokeWidth={1.5}
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      </g>
    );
  }
  if (bar.outcome === "cancelled" || bar.outcome === "aborted") {
    return (
      <path
        d={`M${x + 3} ${cy - 3.5}l7 7M${x + 10} ${cy - 3.5}l-7 7`}
        stroke={bar.outcome === "aborted" ? "var(--destructive)" : "var(--muted-foreground)"}
        strokeWidth={1.75}
        strokeLinecap="round"
      />
    );
  }
  return null;
}

function TaskTip(p: {
  bar: TaskBar;
  title: string | null;
  verdict: VerdictMark | null;
  time: number;
  now: number;
}) {
  const { bar, title, verdict, time, now } = p;
  const { locale, t } = useLocale();
  if (verdict) {
    return (
      <>
        <div className="flex items-center gap-2">
          <span className="size-2 shrink-0 rounded-full" style={{ background: verdictColor(verdict.verdict) }} />
          <span className="font-medium">
            {verdict.by === "reviewed" ? t("评审", "Review") : t("门禁", "Gate")} {verdictLabel(verdict.verdict, locale)}
          </span>
          <span className="text-white/50">
            {bar.label}
            {bar.attempts > 1 && t(` · 第 ${verdict.attempt} 次`, ` · try ${verdict.attempt}`)}
          </span>
        </div>
        <div className="tnum mt-0.5 text-white/60">
          {clockTime(verdict.at)}
          {verdict.sentBack && t(" · 退回重做", " · sent back")}
        </div>
        {verdict.reason && <div className="mt-0.5 line-clamp-3 text-white/80">{verdict.reason}</div>}
      </>
    );
  }
  const seg = phaseAt(bar, time, now);
  const grading = formatTaskGrading(bar.task);
  const outcomeWords: Record<TaskBar["outcome"], string> = {
    open: bar.stalled ? t("停滞", "stalled") : t("进行中", "in flight"),
    landed: t("已落地", "landed"),
    accepted: t("已通过", "accepted"),
    cancelled: t("已取消", "cancelled"),
    aborted: t("已中止", "aborted"),
  };
  return (
    <>
      <div className="flex items-center gap-2">
        <span className="font-medium">{bar.label}</span>
        {bar.task.objective !== null && (
          <span className="text-white/50">{t(`目标 #${bar.task.objective}`, `objective ${bar.task.objective}`)}</span>
        )}
        <span className="text-white/50">{outcomeWords[bar.outcome]}</span>
      </div>
      <div>{taskAgent(bar.task, locale)}</div>
      {seg?.phase === "working" && seg.end === null && bar.task.activity && (
        <div>{activityLine(bar.task.activity, now, locale).text}</div>
      )}
      {title && <div className="mt-0.5 line-clamp-2 text-white/85">{title}</div>}
      {grading && (
        <div className="mt-0.5 flex flex-wrap items-center gap-x-1.5 gap-y-0.5 text-white/80">
          {grading.difficultyBadge && <span className="font-medium">{grading.difficultyBadge}</span>}
          {grading.presetBadge && <span className="font-mono text-white/65">{grading.presetBadge}</span>}
          {grading.reworkBadge && <span className="text-white/75">{grading.reworkBadge}</span>}
        </div>
      )}
      {seg && (
        <div className="mt-0.5 flex items-center gap-1.5">
          <span className="h-1.5 w-2.5 rounded-full" style={{ background: PHASE_COLOR[seg.phase] }} />
          {PHASE_LABEL[seg.phase][locale]}
          {bar.attempts > 1 && <span className="text-white/50">{t(`第 ${seg.attempt} 次`, `try ${seg.attempt}`)}</span>}
          <span className="tnum text-white/60">{formatDuration((seg.end ?? now) - seg.start)}</span>
        </div>
      )}
      <div className="tnum mt-0.5 text-white/60">
        {clockTime(bar.start)} → {bar.end === null ? t("当前", "now") : clockTime(bar.end)} · {formatDuration((bar.end ?? now) - bar.start)}
      </div>
    </>
  );
}
