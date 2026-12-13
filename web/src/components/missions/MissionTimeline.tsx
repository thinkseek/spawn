import { Ban, CalendarClock, Check, ChevronRight, CircleHelp, FoldHorizontal, Lock, OctagonAlert, RotateCcw } from "lucide-react";
import { AnimatePresence, useReducedMotion } from "motion/react";
import { memo, useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent, MouseEvent, PointerEvent, ReactNode } from "react";

import { VirtualViewport } from "../../framework/VirtualViewport.tsx";
import { VirtualLayout, scrollTopForIndex } from "../../framework/virtualList.ts";
import type { VirtualRange } from "../../framework/virtualList.ts";
import { useKeyScrollAnchor } from "../../framework/useKeyScrollAnchor.ts";
import { retainTreeFocus } from "../../framework/treeFocus.ts";
import { activityLine } from "../../taskActivity";
import { clockTime, formatDuration } from "../../format";
import {
  PHASE_LABEL,
  taskAgent,
  STATE_FILTERS,
  deriveMissionTimeline,
  earlierLabel,
  filterLanes,
  hasBars,
  headerLane,
  holdText,
  holdTitle,
  isLive,
  laneLifetimeText,
  laneToday,
  laneTodayText,
  titleReason,
  phaseAt,
  splitEarlier,
} from "../../missionTimeline";
import type {
  Lane,
  Segment,
  StateFilter,
  TaskBar,
  VerdictMark,
} from "../../missionTimeline";
import type { SourceHold } from "../../attention";
import { formatTaskGrading, type Mission } from "../../missions";
import type { TaskSection } from "../../ordering";
import { SECTION_LABEL, groupTasks, missionClass, taskTitle } from "../../ordering";
import { TODAY_MS } from "../../home";
import { LINEAR, foldIdleSteady, sameFoldMap } from "../../timeFold";
import { fitDomain, todayWindow } from "../../timeWindow";
import { Overview } from "../timeaxis/Overview";
import type { OverviewLine } from "../timeaxis/Overview";
import {
  AxisRow,
  BreakBands,
  FloatingTip,
  IconButton,
  Gridlines,
  LiveTail,
  NowLine,
  TailGradient,
  ZoomControls,
  useBreaks,
  useTicks,
} from "../timeaxis/TimeAxis";
import type { BreakMark, Tick } from "../timeaxis/TimeAxis";
import {
  useDragPan,
  useNowEvery,
  useNowWhile,
  useTimeWindow,
  useWheelZoom,
  useWidth,
} from "../timeaxis/useTimeWindow";
import { EmptyState, FOCUS_RING, FOCUS_RING_INSET, chip, cx, tr, useLocale } from "../ui";
import { useStoredChoice } from "../ViewToggle";
import { TaskPanel } from "./TaskPanel";
import type { HaltGuards } from "./TaskGate";
import { PHASE_COLOR, PHASE_LEGEND, verdictColor } from "./timelineStyle";

const LANE_H = 40;
const SECTION_H = 24;
const ROW_H = 34;
const ATTEMPT_H = 28;
/** How long the window rests before the rows fold to its edge (P10): a pan
 * or a zoom in progress never moves rows under the pointer. */
const EDGE_SETTLE_MS = 150;
const BAR_H = 14;
const RADIUS = 4;
/** Gap between a bar's segments, in the surface colour. */
const GAP = 2;

type Row =
  | { kind: "lane"; key: string; lane: Lane; y: number; h: number; folded: boolean }
  | {
      kind: "section";
      key: string;
      lane: Lane;
      section: TaskSection;
      count: number;
      y: number;
      h: number;
      folded: boolean;
    }
  | {
      kind: "task";
      key: string;
      lane: Lane;
      bar: TaskBar;
      y: number;
      h: number;
      /** 0: a row of the list; 1: an earlier attempt nested under it. */
      depth: 0 | 1;
      title: string | null;
      /** How a nested attempt ended. */
      outcome: string | null;
      /** Attempts at the row's objective, this one included. */
      retries: number;
      /** It ended before the window (P10), shown on the reader's ask: dimmed. */
      dim: boolean;
    }
  | {
      /** The section's tasks that ended before the window, folded (P10). */
      kind: "earlier";
      key: string;
      lane: Lane;
      count: number;
      label: string;
      y: number;
      h: number;
      /** The reader opened it: the tasks follow, dimmed. */
      shown: boolean;
    };

interface Hover {
  key: string;
  verdict: VerdictMark | null;
  time: number;
  x: number;
  y: number;
}

/** Missions as lanes and their tasks as bars on one time axis: when each
 * task ran, how long every phase took, what the gate said and when work
 * was sent back. The mission filter is the page's (it also picks the
 * mission whose objectives and actions show above); a task's row opens its
 * panel beside the axis. */
export function MissionTimeline({
  missions,
  holds = [],
  missionFilter,
  onMissionFilter,
  guards,
  highlightTaskId = null,
  readOnly = false,
  resolveTakeoverHash,
  onNavigateHash,
}: {
  missions: readonly Mission[];
  /** The owner's holds on sources: a held one shows on its mission's row. */
  holds?: readonly SourceHold[];
  missionFilter: number | null;
  onMissionFilter: (mission: number | null) => void;
  /** Each objective mission's halt guards, by mission id. */
  guards: ReadonlyMap<number, HaltGuards>;
  /** Deep-linked task (`#/missions?task=<id>`): select its row, open its
   * panel, highlight it and scroll it into view once. */
  highlightTaskId?: number | null;
  readOnly?: boolean;
  resolveTakeoverHash?: (sessionId: string, missionId: number | null, taskId: number | null, from: string) => string;
  onNavigateHash?: (hash: string) => void;
}) {
  const { locale } = useLocale();
  const reduceMotion = useReducedMotion() ?? false;
  const ids = useId();
  // Seeded at the wall clock so a board with no bars at all (a mission
  // before its first task) has today's fallback extent, not epoch 0.
  const all = useMemo(() => deriveMissionTimeline(missions, Date.now()), [missions]);
  const live = isLive(all);
  const now = useNowWhile(live);
  // The headers' words ("in 24 h", "2 h ago", "expires in") age on a quiet
  // page too: their own clock ticks each minute whether or not a bar is open.
  const minute = useNowEvery(60_000);
  const clock = Math.max(now, minute);
  // Ordering and extent depend on now only through open bars.
  const timeline = useMemo(
    () => (all.openCount > 0 ? deriveMissionTimeline(missions, now) : all),
    [all, missions, now],
  );

  const [stateFilter, pickState] = useState<StateFilter>("all");
  // Folds the reader set, by lane or section key; the rest follow their
  // default (see `folded`).
  const [folds, setFolds] = useState<ReadonlyMap<string, boolean>>(() => new Map());
  const [moreMissions, setMoreMissions] = useState(false);
  // A new filter starts from its own defaults (nothing folded under one).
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
  // The window's left edge once it rests (real time), or null while the
  // window reaches back to the first task; and the folded rows the reader
  // opened, by section key (P10).
  const [edge, setEdge] = useState<number | null>(null);
  const [earlierShown, setEarlierShown] = useState<ReadonlySet<string>>(() => new Set());

  const lanes = useMemo(
    () => filterLanes(timeline.lanes, missionFilter, stateFilter),
    [timeline, missionFilter, stateFilter],
  );
  // A closed mission's lane and the cancelled section start folded, unless
  // a filter is on (it shows what it picked) or they hold the selected task
  // (its row and panel stay in view); a fold the reader set wins.
  const holdsSelection = useCallback(
    (bars: readonly TaskBar[]) => bars.some((bar) => bar.key === selectedKey),
    [selectedKey],
  );
  const folded = useCallback(
    (key: string, byDefault: boolean, bars: readonly TaskBar[]) =>
      folds.get(key) ??
      (byDefault && missionFilter === null && stateFilter === "all" && !holdsSelection(bars)),
    [folds, missionFilter, stateFilter, holdsSelection],
  );
  const rows = useMemo(() => {
    const list: Row[] = [];
    let y = 0;
    for (const lane of lanes) {
      const laneFolded = folded(lane.key, missionClass(lane.mission) === "closed", lane.bars);
      list.push({ kind: "lane", key: lane.key, lane, y, h: LANE_H, folded: laneFolded });
      y += LANE_H;
      if (laneFolded) continue;
      // The one task order (ordering.ts): in flight, landed or accepted,
      // sent back, cancelled; an objective's retries nest under its latest.
      for (const { section, groups } of groupTasks(lane.bars, (bar) => bar.task, lane.mission)) {
        const sectionKey = `${lane.key}:${section}`;
        const sectionBars = groups.flatMap((group) => [group.item, ...group.earlier.map((attempt) => attempt.item)]);
        const sectionFolded = folded(sectionKey, section === "cancelled", sectionBars);
        list.push({
          kind: "section",
          key: sectionKey,
          lane,
          section,
          count: groups.length,
          y,
          h: SECTION_H,
          folded: sectionFolded,
        });
        y += SECTION_H;
        if (sectionFolded) continue;
        // Tasks that ended before the window show no bar: they fold into
        // one row at the section's end (its oldest). Opened, they follow it,
        // dimmed. While it is closed, a group holding the selected task stays
        // out of it (its row and panel stay in view); once it is open, the
        // selection keeps its place among the dimmed rows, so a click never
        // moves a row and the arrows walk them all.
        const earlierKey = `${sectionKey}:earlier`;
        const opened = earlierShown.has(earlierKey);
        const split = splitEarlier(groups, edge, (group) =>
          !opened && holdsSelection([group.item, ...group.earlier.map((attempt) => attempt.item)]),
        );
        const pushGroups = (from: typeof groups, dim: boolean) => {
          for (const group of from) {
            list.push({
              kind: "task",
              key: group.item.key,
              lane,
              bar: group.item,
              y,
              h: ROW_H,
              depth: 0,
              title: taskTitle(group.task, { missionName: lane.name }),
              outcome: null,
              retries: group.earlier.length + 1,
              dim,
            });
            y += ROW_H;
            for (const attempt of group.earlier) {
              list.push({
                kind: "task",
                key: attempt.item.key,
                lane,
                bar: attempt.item,
                y,
                h: ATTEMPT_H,
                depth: 1,
                title: null,
                outcome: attempt.outcome,
                retries: 1,
                dim,
              });
              y += ATTEMPT_H;
            }
          }
        };
        pushGroups(split.current, false);
        if (split.earlier.length > 0 && edge !== null) {
          list.push({
            kind: "earlier",
            key: earlierKey,
            lane,
            count: split.earlier.length,
            label: earlierLabel(split.earlier.length, edge, Date.now(), locale),
            y,
            h: ATTEMPT_H,
            shown: opened,
          });
          y += ATTEMPT_H;
          if (opened) pushGroups(split.earlier, true);
        }
      }
    }
    return { list, height: y };
  }, [lanes, folded, edge, earlierShown, holdsSelection, locale]);

  // The axis spans what the filters show, so one mission fills the width.
  const shown = useMemo(() => {
    const bars = lanes.flatMap((lane) => lane.bars);
    if (bars.length === 0) return { bars, start: timeline.start, end: timeline.end };
    let start = Infinity;
    let end = -Infinity;
    for (const bar of bars) {
      start = Math.min(start, bar.start);
      end = Math.max(end, bar.end ?? now);
    }
    return { bars, start, end };
  }, [lanes, timeline, now]);

  // Idle days fold away, so bursts of work keep their width (see timeFold).
  const [folding, setFolding] = useStoredChoice("spawn.missions.fold", ["on", "off"] as const, "on");
  const fold = useMemo(() => {
    if (folding === "off") return LINEAR;
    return foldIdleSteady(shown.bars.map((bar) => [bar.start, bar.end ?? shown.end] as const));
  }, [folding, shown]);
  const extent = useMemo(
    () => fitDomain({ start: fold.fold(shown.start), end: fold.fold(shown.end) }),
    [fold, shown],
  );
  const rootRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const rowsRef = useRef<HTMLDivElement>(null);
  const width = useWidth(scrollRef);
  // Variable-height geometry: every row carries its own h (lane 40, section
  // 24, task 34, nested attempt / earlier 28), and the rows builder
  // accumulates y in that same order, so the prefix-sum offsets equal row.y.
  const layout = useMemo(
    () => VirtualLayout.fromHeights(rows.list.length, (index) => rows.list[index].h),
    [rows],
  );
  const rowIndexByKey = useMemo(
    () => new Map(rows.list.map((row, index) => [row.key, index])),
    [rows],
  );
  // Stable-key scroll preservation (#472): folding/expanding a lane or
  // section and live row updates change heights above the viewport; the
  // anchored row stays put across the commit.
  const keyAnchor = useKeyScrollAnchor<string>();
  const rowKeys = useMemo(() => rows.list.map((row) => row.key), [rows]);
  useLayoutEffect(() => {
    keyAnchor.restore(scrollRef.current, rowKeys, layout);
  }, [keyAnchor, rowKeys, layout]);
  const revealRow = useCallback(
    (row: Row) => {
      const element = scrollRef.current;
      if (!element) return;
      const index = rowIndexByKey.get(row.key);
      if (index === undefined) return;
      const target = scrollTopForIndex(layout, index, element.scrollTop, element.clientHeight);
      if (target !== null) element.scrollTop = target;
      // The programmatic reveal is itself the new anchor: the restore effect
      // after the selection commit must not pull the list back to the old
      // scroll position.
      keyAnchor.capture(element, rowKeys, layout);
    },
    [layout, rowIndexByKey, keyAnchor, rowKeys],
  );
  // Deep-link task highlight: one shot per task id. The row may not exist on
  // the first render (board still loading or a fold/layout commit pending),
  // so the effect retries as `rows` changes until the task row appears.
  const highlightHandledRef = useRef<number | null>(null);
  useEffect(() => {
    if (highlightTaskId === null || highlightHandledRef.current === highlightTaskId) return;
    const target = rows.list.find(
      (row): row is Extract<Row, { kind: "task" }> =>
        row.kind === "task" && row.bar.task.id === highlightTaskId,
    );
    if (!target) return;
    highlightHandledRef.current = highlightTaskId;
    setSelectedKey((current) => (current === target.key ? current : target.key));
    revealRow(target);
    // After the selection commit renders the row with its highlight, center
    // the actual DOM label (the virtual viewport only mounts visible rows).
    const timer = window.setTimeout(() => {
      scrollRef.current
        ?.querySelector<HTMLElement>(`[data-task-id="${highlightTaskId}"]`)
        ?.scrollIntoView({ block: "center", behavior: "smooth" });
    }, 150);
    return () => window.clearTimeout(timer);
  }, [highlightTaskId, rows, revealRow]);
  // Rows carry a title beside the id, so the label column grows on wide screens.
  const labelW = width < 640 ? 132 : width >= 1200 ? 330 : 236;
  const plotW = Math.max(0, width - labelW - 20);
  const view = useTimeWindow(extent, plotW, reduceMotion);
  const { domain } = view;
  const viewPx = view.px;
  const px = useCallback((time: number) => viewPx(fold.fold(time)), [viewPx, fold]);
  useWheelZoom(scrollRef, view, labelW);
  const pan = useDragPan(view);
  // The rows fold to the window's left edge once it rests (P10). A window
  // that reaches back to the first task folds nothing.
  const leftEdge = fold.unfold(domain.from);
  const edgeTarget = leftEdge > shown.start ? leftEdge : null;
  useEffect(() => {
    // `pan.dragging` reads a ref (no render marks a drag's end), so the
    // timer asks it when it fires, and waits again while a drag is held.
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
  // The window is kept on the folded axis; when the fold's map changes (the
  // Linear toggle, a filter, a new break or band width), move it to the
  // same real times on the new one, before the frame is drawn (as the
  // session trace does).
  const shownFold = useRef(fold);
  const { refold, since } = view;
  useLayoutEffect(() => {
    const old = shownFold.current;
    if (sameFoldMap(old, fold)) return;
    shownFold.current = fold;
    refold((time) => fold.fold(old.unfold(time)));
  }, [fold, refold]);
  // Today, the last 24 h (design §4.4): the first window, and the Today
  // button's (t). Fit (0) widens to every task.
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
    const bars = shown.bars;
    const count = Math.max(bars.length - 1, 1);
    return bars.flatMap((bar, index) =>
      bar.segments.map((segment, at) => ({
        id: `${bar.key}:${at}`,
        from: fold.fold(segment.start),
        to: fold.fold(segment.end ?? shown.end),
        y: bars.length === 1 ? 0.5 : index / count,
        color: PHASE_COLOR[segment.phase],
      })),
    );
  }, [shown, fold]);

  const selected = rows.list.find((row) => row.key === selectedKey) ?? null;
  const selectedRow = selected?.kind === "task" ? selected : null;

  const zoomToBar = (bar: TaskBar) =>
    view.zoomTo(fold.fold(bar.start), fold.fold(bar.end ?? now));
  const choose = (row: Row) => {
    if (row.kind === "earlier") {
      toggleEarlier(row.key);
      return;
    }
    if (row.kind !== "task") {
      toggleFold(row.key, row.folded);
      return;
    }
    setSelectedKey((current) => (current === row.key ? null : row.key));
  };
  const toggleFold = (key: string, wasFolded: boolean) =>
    setFolds((current) => new Map(current).set(key, !wasFolded));
  const toggleEarlier = (key: string) =>
    setEarlierShown((current) => {
      const next = new Set(current);
      if (!next.delete(key)) next.add(key);
      return next;
    });

  const locate = (event: PointerEvent | MouseEvent) => {
    const rect = rowsRef.current!.getBoundingClientRect();
    const y = event.clientY - rect.top;
    const x = event.clientX - rect.left - labelW;
    // The layout's prefix sums mirror the rows' accumulated y/h; guard the
    // exact half-open range so a pointer outside the stack yields no row.
    const row =
      y >= 0 && y < layout.totalHeight ? (rows.list[layout.indexAtY(y)] ?? null) : null;
    let verdict: VerdictMark | null = null;
    if (row?.kind === "task" && x >= 0) {
      let best = 7;
      for (const candidate of row.bar.verdicts) {
        const distance = Math.abs(px(candidate.at) - x);
        if (distance < best) {
          best = distance;
          verdict = candidate;
        }
      }
    }
    return { row, x, verdict, time: fold.unfold(domain.from + x * view.scale) };
  };

  const onPointerDown = (event: PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    const { x } = locate(event);
    if (x < 0) return;
    pan.begin(event.clientX);
    event.currentTarget.setPointerCapture(event.pointerId);
  };
  const onPointerMove = (event: PointerEvent<HTMLDivElement>) => {
    if (pan.move(event.clientX)) {
      setHover(null);
      return;
    }
    const { row, verdict, time, x } = locate(event);
    const rootRect = rootRef.current!.getBoundingClientRect();
    setHover(
      row && (row.kind === "task" || x < 0)
        ? {
            key: row.key,
            verdict,
            time,
            x: event.clientX - rootRect.left,
            y: event.clientY - rootRect.top,
          }
        : row
          ? { key: row.key, verdict: null, time, x: -1, y: -1 }
          : null,
    );
  };
  const onPointerUp = (event: PointerEvent<HTMLDivElement>) => {
    if (pan.end()) return;
    const { row, x } = locate(event);
    if (row && x >= 0) choose(row);
  };

  const taskRows = rows.list.filter((row): row is Extract<Row, { kind: "task" }> => row.kind === "task");
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const index = selected ? taskRows.findIndex((row) => row.key === selected.key) : -1;
    switch (event.key) {
      case "ArrowDown":
      case "ArrowUp": {
        // A clicked task row's button may hold focus; once the walk scrolls
        // that row out of the virtual window it unmounts and focus would
        // drop to <body>, killing further arrow navigation. Anchor focus on
        // the persistent tree container BEFORE selection/scroll changes.
        retainTreeFocus(event.currentTarget, document.activeElement);
        event.preventDefault();
        const step = event.key === "ArrowDown" ? 1 : -1;
        const next = taskRows[Math.min(taskRows.length - 1, Math.max(0, index + step))];
        if (next) {
          choose(next);
          revealRow(next);
        }
        break;
      }
      case "Enter":
        if (selectedRow) zoomToBar(selectedRow.bar);
        break;
      case "Escape":
        setSelectedKey(null);
        break;
      case "+":
      case "=":
        view.zoomBy(0.5);
        break;
      case "-":
        view.zoomBy(2);
        break;
      case "0":
        view.fit();
        break;
      case "t":
        today();
        break;
    }
  };

  const hoveredRow = hover ? rows.list.find((row) => row.key === hover.key) : undefined;
  // The marker follows the clock: it shows only while a task is live, never
  // frozen at page load for a halted mission's stalled task.
  const nowX = live ? px(now) : null;
  const totalTasks = timeline.lanes.reduce((sum, lane) => sum + lane.bars.length, 0);
  const empty = !hasBars(timeline);

  return (
    <div ref={rootRef} className="relative flex min-h-0 flex-1 flex-col">
      {empty ? (
        <EmptyState
          className="flex-1"
          title={tr(locale, "暂无任务", "No tasks yet")}
          hint={tr(locale, "分配任务后会出现在这里", "Tasks appear here once one is assigned")}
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
            <Chips
              label={tr(locale, "任务状态", "Task state")}
              value={stateFilter}
              onChange={setStateFilter}
              options={STATE_FILTERS.map((entry) => ({
                id: entry.id,
                label: locale === "zh" ? STATE_FILTER_ZH[entry.id] : entry.label,
              }))}
            />
            <div className="ml-auto flex items-center gap-1">
              {/* The phases' colours are read once: behind a "?" (design §2.3). */}
              <button
                type="button"
                aria-expanded={legendOpen}
                aria-label={tr(locale, "颜色含义", "What the colours mean")}
                title={tr(locale, "颜色含义", "What the colours mean")}
                onClick={() => setLegendOpen((open) => !open)}
                className={cx(
                  "inline-flex size-7 items-center justify-center rounded-md text-faint-foreground hover:bg-surface-hover hover:text-foreground",
                  legendOpen && "text-foreground",
                  FOCUS_RING,
                )}
              >
                <CircleHelp size={14} />
              </button>
              {fold !== LINEAR || folding === "off" ? (
                <button
                  type="button"
                  aria-pressed={folding === "on"}
                  onClick={() => setFolding(folding === "on" ? "off" : "on")}
                  title={
                    folding === "on"
                      ? tr(locale, "已折叠 ≥30 分钟的空闲时段；点击切换线性时间轴", "Idle stretches (≥30 min) folded; click for a linear axis")
                      : tr(locale, "线性时间轴；点击折叠空闲时段", "Linear axis; click to fold idle stretches")
                  }
                  className={cx(
                    "inline-flex h-7 items-center gap-1.5 rounded-md px-2 text-caption transition-colors hover:bg-surface-hover",
                    folding === "on" ? "text-foreground" : "text-muted-foreground",
                  )}
                >
                  <FoldHorizontal size={13} />
                  {folding === "on" ? tr(locale, "折叠空闲", "Idle folded") : tr(locale, "线性", "Linear")}
                </button>
              ) : null}
              <ZoomControls view={view} fitLabel={tr(locale, "适配全部任务", "Fit every task")}>
                <IconButton
                  label={tr(locale, "今天：最近 24 小时 (t)", "Today: the last 24 h (t)")}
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
              <Legend />
            </div>
          )}

          <div className="flex shrink-0 items-stretch px-4 sm:px-5">
            <div
              className="flex shrink-0 flex-col justify-center pr-3 text-caption"
              style={{ width: labelW - 16 }}
            >
              <span className="tnum text-muted-foreground">
                {formatDuration(timeline.end - timeline.start)}
              </span>
              <span className="tnum truncate text-faint-foreground">
                {tr(locale, `${totalTasks} 个任务`, `${totalTasks} task${totalTasks === 1 ? "" : "s"}`)}
                {timeline.openCount > 0 && tr(locale, ` · ${timeline.openCount} 在途`, ` · ${timeline.openCount} open`)}
              </span>
            </div>
            <Overview
              lines={overviewLines}
              extent={extent}
              domain={domain}
              width={plotW}
              onDomain={view.setDomain}
              onGlide={view.glideTo}
            />
          </div>

          <div className="relative flex min-h-0 flex-1">
            <div className="flex min-w-0 flex-1 flex-col">
              <AxisRow
                ticks={ticks}
                breaks={breaks}
                labelW={labelW}
                plotW={plotW}
                caption={tr(locale, "任务 · 子任务", "Mission · task")}
              />
              <VirtualViewport
                layout={layout}
                scrollRef={scrollRef}
                contentRef={rowsRef}
                scrollClassName="min-h-0 flex-1 overflow-x-hidden overflow-y-auto pb-6"
                onScroll={(event) => keyAnchor.handleScroll(event, rowKeys, layout)}
                emptyContent={
                  <p className="px-5 py-10 text-center text-caption text-faint-foreground">
                    {tr(locale, "没有符合筛选条件的任务", "No task matches these filters")}
                  </p>
                }
                contentClassName={cx(
                  "relative select-none",
                  FOCUS_RING_INSET,
                  pan.dragging ? "cursor-grabbing" : "cursor-default",
                )}
                contentProps={{
                  role: "tree",
                  "aria-label": tr(locale, "任务时间线", "Missions timeline"),
                  tabIndex: 0,
                  onKeyDown,
                  onPointerDown,
                  onPointerMove,
                  onPointerUp,
                  onPointerCancel: () => pan.cancel(),
                  onPointerLeave: () => setHover(null),
                  onDoubleClick: (event) => {
                    const { row, x } = locate(event);
                    if (row?.kind === "task" && x >= 0) zoomToBar(row.bar);
                  },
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
                        folded={row.folded}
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
                    ids={ids}
                    plotW={plotW}
                    height={rows.height}
                    labelW={labelW}
                    breaks={breaks}
                    ticks={ticks}
                    nowX={nowX}
                    px={px}
                    now={now}
                    hover={hover}
                  />
                )}
                renderTop={(range) =>
                  Array.from({ length: range.end - range.start }, (_, offset) => range.start + offset).map(
                    (index) => {
                      const row = rows.list[index];
                      if (!row || row.kind !== "lane") return null;
                      // Lane headers sit above the plot, on the canvas colour,
                      // so their text never runs over a gridline.
                      return (
                        <LaneLabel
                          key={row.key}
                          row={row}
                          whole={headerLane(timeline.lanes, row.lane)}
                          now={clock}
                          hold={holds.find((hold) => hold.hold === row.lane.mission.hold) ?? null}
                          collapsed={row.folded}
                          onToggle={() => toggleFold(row.key, row.folded)}
                        />
                      );
                    },
                  )
                }
              />
            </div>

            <AnimatePresence>
              {selectedRow && (
                <TaskPanel
                  key="task"
                  bar={selectedRow.bar}
                  lane={selectedRow.lane}
                  now={now}
                  guards={selectedRow.lane.mission.id !== null ? (guards.get(selectedRow.lane.mission.id) ?? null) : null}
                  reduceMotion={reduceMotion}
                  readOnly={readOnly}
                  resolveTakeoverHash={resolveTakeoverHash}
                  onNavigateHash={onNavigateHash}
                  onClose={() => setSelectedKey(null)}
                  onZoom={() => zoomToBar(selectedRow.bar)}
                />
              )}
            </AnimatePresence>
          </div>
        </>
      )}

      {hover && hover.x >= 0 && !pan.dragging && hoveredRow?.kind === "task" && (
        <FloatingTip
          x={hover.x}
          y={hover.y}
          flip={hover.x > (rootRef.current?.clientWidth ?? 0) - 320}
        >
          <TaskTip
            bar={hoveredRow.bar}
            title={hoveredRow.title ?? taskTitle(hoveredRow.bar.task, { missionName: hoveredRow.lane.name })}
            verdict={hover.verdict}
            time={hover.time}
            now={now}
          />
        </FloatingTip>
      )}
    </div>
  );
}

/**
 * The mission plot SVG keeps the full coordinate space (every row's y/h),
 * but lane bands and task bars mount only for the virtual window. The
 * band/grid/now layer is memoized so scroll frames do not rebuild it.
 */
function MissionPlot({
  range,
  rows,
  ids,
  plotW,
  height,
  labelW,
  breaks,
  ticks,
  nowX,
  px,
  now,
  hover,
}: {
  range: VirtualRange;
  rows: Row[];
  ids: string;
  plotW: number;
  height: number;
  labelW: number;
  breaks: BreakMark[];
  ticks: Tick[];
  nowX: number | null;
  px: (time: number) => number;
  now: number;
  hover: Hover | null;
}) {
  const indices: number[] = [];
  for (let index = range.start; index < range.end; index += 1) indices.push(index);
  return (
    <svg
      aria-hidden="true"
      width={plotW}
      height={height}
      className="pointer-events-none absolute top-0 overflow-hidden"
      style={{ left: labelW }}
    >
      <defs>
        {(Object.keys(PHASE_COLOR) as Array<keyof typeof PHASE_COLOR>).map((phase) => (
          <TailGradient key={phase} id={`${ids}-tail-${phase}`} color={PHASE_COLOR[phase]} />
        ))}
        <pattern
          id={`${ids}-hatch`}
          width={5}
          height={5}
          patternUnits="userSpaceOnUse"
          patternTransform="rotate(45)"
        >
          <rect width={5} height={5} fill="var(--warning)" opacity={0.14} />
          <line x1={0} y1={0} x2={0} y2={5} stroke="var(--warning)" strokeWidth={2} opacity={0.75} />
        </pattern>
        <clipPath id={`${ids}-plot`}>
          <rect x={0} y={0} width={plotW} height={height} />
        </clipPath>
      </defs>
      <g clipPath={`url(#${ids}-plot)`}>
        <MissionPlotStatic breaks={breaks} ticks={ticks} nowX={nowX} height={height} plotW={plotW} />
        {indices.map((index) => {
          const row = rows[index];
          if (!row) return null;
          if (row.kind === "lane") {
            return <LaneBand key={row.key} row={row} px={px} now={now} />;
          }
          if (row.kind === "section" || row.kind === "earlier") return null;
          return (
            <g key={row.key} opacity={row.dim ? 0.45 : undefined}>
              <Bar
                bar={row.bar}
                cy={row.y + row.h / 2 + (row.depth === 0 ? 3 : 1)}
                px={px}
                plotW={plotW}
                now={now}
                ids={ids}
                hovered={hover?.key === row.key ? hover.verdict : null}
              />
            </g>
          );
        })}
      </g>
    </svg>
  );
}

const MissionPlotStatic = memo(function MissionPlotStatic({
  breaks,
  ticks,
  nowX,
  height,
  plotW,
}: {
  breaks: BreakMark[];
  ticks: Tick[];
  nowX: number | null;
  height: number;
  plotW: number;
}) {
  return (
    <>
      <BreakBands breaks={breaks} height={height} />
      <Gridlines ticks={ticks} height={height} />
      <NowLine x={nowX} height={height} plotW={plotW} />
    </>
  );
});

function Legend() {
  const { locale } = useLocale();
  return (
    <ul className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1" aria-label={tr(locale, "阶段", "Phases")}>
      {PHASE_LEGEND.map((entry) => (
        <li key={entry.label} className="flex items-center gap-1.5 text-caption text-muted-foreground">
          <span
            aria-hidden="true"
            className="h-1.5 w-3 rounded-full"
            style={
              entry.hatch
                ? {
                    background: `repeating-linear-gradient(45deg, ${entry.color} 0 2px, transparent 2px 4px)`,
                  }
                : { background: entry.color }
            }
          />
          {locale === "zh" ? entry.zh : entry.label}
        </li>
      ))}
      <li className="flex items-center gap-1.5 text-caption text-muted-foreground">
        <span aria-hidden="true" className="size-2 rounded-full" style={{ background: "var(--success)" }} />
        {tr(locale, "通过", "accepted")}
      </li>
      <li className="flex items-center gap-1.5 text-caption text-muted-foreground">
        <span aria-hidden="true" className="size-2 rounded-full" style={{ background: "var(--destructive)" }} />
        {tr(locale, "拒绝", "rejected")}
      </li>
      <li className="flex items-center gap-1.5 text-caption text-muted-foreground">
        <span aria-hidden="true" className="size-2 rounded-full" style={{ background: "var(--warning)" }} />
        {tr(locale, "冲突 · 不兼容", "conflict · incompatible")}
      </li>
      <li className="flex items-center gap-1.5 text-caption text-muted-foreground">
        <span aria-hidden="true" className="size-2 rounded-full" style={{ background: "var(--info)" }} />
        {tr(locale, "主机故障", "host fault")}
      </li>
    </ul>
  );
}

function Chips<T extends string | number | null>({
  label,
  value,
  onChange,
  options,
}: {
  label: string;
  value: T;
  onChange: (next: T) => void;
  options: ReadonlyArray<{ id: T; label: string }>;
}) {
  return (
    <div role="radiogroup" aria-label={label} className="flex min-w-0 flex-wrap items-center gap-1.5">
      {options.map((option) => (
        <button
          key={String(option.id)}
          type="button"
          role="radio"
          aria-checked={value === option.id}
          onClick={() => onChange(option.id)}
          className={cx(chip(value === option.id), "max-w-56 truncate", FOCUS_RING)}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}

/** The mission filter, in the lanes' order. Closed missions sit behind a
 * "More" button, unless one of them is the one picked. */
function MissionChips({
  lanes,
  value,
  onChange,
  more,
  onMore,
}: {
  lanes: readonly Lane[];
  value: number | null;
  onChange: (next: number | null) => void;
  more: boolean;
  onMore: () => void;
}) {
  const { locale } = useLocale();
  const closed = lanes.filter((lane) => missionClass(lane.mission) === "closed");
  const shown = lanes.filter((lane) => missionClass(lane.mission) !== "closed");
  const picked = closed.find((lane) => lane.mission.id === value);
  const extra = more ? closed : picked ? [picked] : [];
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1">
      <Chips
        label={tr(locale, "任务", "Mission")}
        value={value}
        onChange={onChange}
        options={[
          { id: null, label: tr(locale, "全部任务", "All missions") },
          ...[...shown, ...extra].map((lane) => ({ id: lane.mission.id, label: lane.name })),
        ]}
      />
      {closed.length > 0 && (
        <button
          type="button"
          aria-expanded={more}
          onClick={onMore}
          title={more ? tr(locale, "隐藏已关闭任务", "Hide the closed missions") : tr(locale, "显示已关闭任务", "Show the closed missions")}
          className={cx(chip(false), FOCUS_RING)}
        >
          {more ? tr(locale, "收起", "Fewer") : tr(locale, `更多 · ${closed.length} 个已关闭`, `More · ${closed.length} closed`)}
          <ChevronRight
            size={12}
            aria-hidden="true"
            className={cx("transition-transform motion-reduce:transition-none", more && "rotate-180")}
          />
        </button>
      )}
    </div>
  );
}

/** A section's header inside a lane: its name and count; it folds. */
/** Section names for a narrow label column. */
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
  landed: "已合入",
  "sent-back": "已退回",
  cancelled: "已取消",
};

/** The folded row of a section's tasks that ended before the window (P10):
 * "25 tasks ended before Mon 18:00"; a click shows them, dimmed, below it,
 * and another folds them again. */
function EarlierRowLabel({
  row,
  labelW,
  short,
  onToggle,
}: {
  row: Extract<Row, { kind: "earlier" }>;
  labelW: number;
  /** A narrow label column (a phone): "28 earlier", the whole words in the
   * title and the accessible name. */
  short: boolean;
  onToggle: () => void;
}) {
  const { locale } = useLocale();
  return (
    <div
      role="treeitem"
      aria-level={3}
      aria-expanded={row.shown}
      className="pointer-events-none absolute inset-x-0 flex items-center pl-9"
      style={{ top: row.y, height: row.h }}
      onPointerDown={(event) => event.stopPropagation()}
    >
      <button
        type="button"
        onClick={onToggle}
        aria-label={row.label}
        title={`${row.label}: ${row.shown ? tr(locale, "再次折叠", "fold them again") : tr(locale, "展开显示（淡色）", "show them, dimmed")}`}
        className={cx(
          "pointer-events-auto inline-flex min-w-0 items-center gap-1.5 rounded bg-page-canvas px-1 text-micro text-faint-foreground hover:text-foreground",
          FOCUS_RING,
        )}
        style={{ maxWidth: Math.max(0, labelW - 44) }}
      >
        <ChevronRight
          size={11}
          aria-hidden="true"
          className={cx("shrink-0 transition-transform duration-150 motion-reduce:transition-none", row.shown && "rotate-90")}
        />
        <span className="tnum truncate">{short ? tr(locale, `${row.count} 个更早`, `${row.count} earlier`) : row.label}</span>
      </button>
    </div>
  );
}

function SectionRowLabel({
  row,
  short,
  folded,
  onToggle,
}: {
  row: Extract<Row, { kind: "section" }>;
  short: boolean;
  folded: boolean;
  onToggle: () => void;
}) {
  const { locale } = useLocale();
  return (
    <div
      role="treeitem"
      aria-level={2}
      className="pointer-events-none absolute inset-x-0 flex items-end pl-7"
      style={{ top: row.y, height: row.h }}
      onPointerDown={(event) => event.stopPropagation()}
    >
      <button
        type="button"
        aria-expanded={!folded}
        onClick={onToggle}
        className={cx(
          "pointer-events-auto mb-0.5 inline-flex items-center gap-1.5 rounded bg-page-canvas px-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground hover:text-foreground",
          FOCUS_RING,
        )}
      >
        <ChevronRight
          size={11}
          aria-hidden="true"
          className={cx("transition-transform duration-150 motion-reduce:transition-none", !folded && "rotate-90")}
        />
        {locale === "zh" ? SECTION_ZH[row.section] : (short ? SECTION_SHORT : SECTION_LABEL)[row.section]}
        <span className="tnum font-normal tracking-normal text-muted-foreground">{row.count}</span>
      </button>
    </div>
  );
}

const LANE_STATE: Record<Lane["state"], { label: string; zh: string; dot: string; text: string }> = {
  active: { label: "active", zh: "进行中", dot: "bg-success", text: "text-muted-foreground" },
  paused: { label: "paused", zh: "已暂停", dot: "bg-faint-foreground", text: "text-muted-foreground" },
  halted: { label: "halted", zh: "已中止", dot: "bg-warning", text: "text-warning" },
  done: { label: "done", zh: "已完成", dot: "bg-faint-foreground", text: "text-muted-foreground" },
  closed: { label: "closed", zh: "已关闭", dot: "bg-faint-foreground", text: "text-muted-foreground" },
};

function LaneLabel({
  row,
  whole,
  now,
  hold,
  collapsed,
  onToggle,
}: {
  row: Extract<Row, { kind: "lane" }>;
  /** The mission's whole lane: a state filter thins `row.lane`'s bars, and
   * the header tells the mission's day, not the filter's. */
  whole: Lane;
  now: number;
  /** Its source's hold, when the owner holds it. */
  hold: SourceHold | null;
  collapsed: boolean;
  onToggle: () => void;
}) {
  const { lane } = row;
  const state = LANE_STATE[lane.state];
  // Its day, not its lifetime (design §2.3); the totals are in the title.
  const { locale } = useLocale();
  const stateWord = locale === "zh" ? state.zh : state.label;
  const day = laneToday(whole, now);
  const today = laneTodayText(day, now, locale);
  const lifetime = laneLifetimeText(lane.counts);
  const resident = lane.mission.objectives?.resident?.trim();
  return (
    <div
      role="treeitem"
      aria-level={1}
      className="pointer-events-none absolute inset-x-0 flex items-end px-3 pb-1.5"
      style={{ top: row.y, height: row.h }}
      onPointerDown={(event) => event.stopPropagation()}
    >
      <button
        type="button"
        aria-expanded={!collapsed}
        onClick={onToggle}
        className={cx(
          "pointer-events-auto flex min-w-0 max-w-full items-center gap-2 overflow-hidden rounded-md bg-page-canvas py-0.5 pr-2 text-left",
          FOCUS_RING,
        )}
      >
        <ChevronRight
          size={13}
          className={cx(
            "shrink-0 text-faint-foreground transition-transform duration-150 motion-reduce:transition-none",
            !collapsed && "rotate-90",
          )}
        />
        <span className="tnum shrink-0 font-mono text-caption text-faint-foreground">
          #{lane.mission.id ?? "?"}
        </span>
        <span className="min-w-[4rem] max-w-[24rem] truncate text-label font-semibold text-foreground">
          {lane.name}
        </span>
        {resident ? (
          <span className="max-w-36 truncate text-caption text-muted-foreground" title={resident}>
            {tr(locale, "常驻", "Resident")} · {resident}
          </span>
        ) : lane.mission.objectives ? (
          <span className="truncate text-caption text-warning">{tr(locale, "未指定常驻", "No resident assigned")}</span>
        ) : null}
        {/* A running lane is its green dot alone: "进行中" is already the
            filter chip's and the group heading's word. */}
        {lane.state === "active" && !lane.halted ? (
          <span
            role="img"
            aria-label={stateWord}
            title={stateWord}
            className={cx("size-1.5 shrink-0 rounded-full", state.dot)}
          />
        ) : (
          <span className={cx("flex shrink-0 items-center gap-1.5 whitespace-nowrap text-caption", state.text)}>
            <span aria-hidden="true" className={cx("size-1.5 shrink-0 rounded-full", state.dot)} />
            {stateWord}
          </span>
        )}
        {lane.halted && (
          <span className="min-w-0 truncate text-caption text-warning/90" title={lane.halted}>
            · {lane.halted}
          </span>
        )}
        <span
          className="tnum hidden min-w-0 flex-1 truncate text-caption text-muted-foreground sm:inline"
          title={`${today}${day.lastBack?.reason ? `\n\n${titleReason(day.lastBack.reason)}\n` : ""}\n${lifetime}\naccepted by ${lane.mission.gate ? (lane.mission.accept === "gate" ? "the gate" : "review, then the gate") : "review"}`}
        >
          {today}
        </span>
        {hold && (
          <span className="flex shrink-0 items-center gap-1 text-caption text-warning" title={holdTitle(hold, now)}>
            <Lock size={11} aria-hidden="true" />
            {holdText(hold, now, locale)}
          </span>
        )}
      </button>
    </div>
  );
}

const OUTCOME_ICON: Record<TaskBar["outcome"], ReactNode> = {
  landed: <Check size={12} className="text-success" aria-label="landed" />,
  accepted: <Check size={12} className="text-success" aria-label="accepted" />,
  cancelled: <Ban size={11} className="text-faint-foreground" aria-label="cancelled" />,
  aborted: <OctagonAlert size={12} className="text-destructive" aria-label="aborted" />,
  open: null,
};

function TaskLabel({
  row,
  labelW,
  titled,
  hovered,
  selected,
  highlighted,
  onSelect,
}: {
  row: Extract<Row, { kind: "task" }>;
  labelW: number;
  /** Room for the title (and a nested attempt's outcome) beside the id. */
  titled: boolean;
  hovered: boolean;
  selected: boolean;
  /** Deep-linked task (`?task=<id>`): a persistent ring until another. */
  highlighted: boolean;
  onSelect: () => void;
}) {
  const { bar } = row;
  const { locale } = useLocale();
  const { task } = bar;
  const output = task.state === "delivered" ? task.activity?.at_ms : null;
  const agent = taskAgent(task, locale);
  const evidence = output == null ? "" : tr(locale, ` · 最近输出 ${clockTime(output)}`, ` · Last output ${clockTime(output)}`);
  const nested = row.depth === 1;
  const labelText = row.title
    ? `${bar.label} · ${row.title}`
    : row.outcome
      ? `${bar.label} · ${row.outcome}`
      : bar.label;
  // One marker for every redo: earlier attempts at the objective (nested
  // below) and rounds this task was sent back.
  const retried = nested ? 0 : row.retries - 1;
  const sentBack = bar.attempts - 1;
  const again = retried + sentBack;
  const againTitle = [
    retried > 0 ? `attempt ${row.retries} at objective ${bar.task.objective ?? "?"}` : null,
    sentBack > 0 ? `sent back ${sentBack} time${sentBack === 1 ? "" : "s"}` : null,
  ]
    .filter(Boolean)
    .join("; ");
  return (
    <div
      role="treeitem"
      aria-level={nested ? 4 : 3}
      aria-selected={selected}
      data-task-id={bar.task.id ?? undefined}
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
        // Ended before the window, shown on the reader's ask (P10).
        row.dim && "opacity-55",
      )}
      style={{ top: row.y, height: row.h }}
    >
      <button
        type="button"
        tabIndex={-1}
        onClick={onSelect}
        onPointerDown={(event) => event.stopPropagation()}
        title={`${labelText} · ${agent}${evidence}`}
        className={cx(
          "flex h-full shrink-0 items-center gap-2 pr-3 text-left outline-none",
          nested ? "pl-12" : "pl-9",
        )}
        style={{ width: labelW }}
      >
        <span className="flex min-w-0 flex-1 flex-col leading-none">
          <span className="flex min-w-0 items-center gap-1">
            {nested ? (
              <>
                <span aria-hidden="true" className="h-3 w-2 shrink-0 border-b border-l border-border-strong" />
                <span className="tnum shrink-0 font-mono text-micro text-muted-foreground">{bar.label}</span>
                {titled && (
                  <span
                    className={cx(
                      "min-w-0 truncate text-micro",
                      row.outcome?.startsWith("aborted") ? "text-destructive" : "text-muted-foreground",
                    )}
                  >
                    {row.outcome}
                  </span>
                )}
              </>
            ) : (
              <>
                <span
                  className={cx(
                    "tnum shrink-0 font-mono",
                    titled ? "text-micro text-faint-foreground" : "text-caption text-foreground/90",
                  )}
                >
                  {bar.label}
                </span>
                {titled && (
                  <span className="min-w-0 flex-1 truncate text-caption text-foreground">
                    {row.title ?? (bar.task.objective !== null ? `objective ${bar.task.objective}` : "")}
                  </span>
                )}
              </>
            )}
          </span>
          <span className="truncate text-micro leading-3 text-muted-foreground">{agent}{evidence}</span>
        </span>
        {again > 0 && (
          <span
            className="tnum flex shrink-0 items-center gap-0.5 text-micro text-warning"
            title={againTitle}
            aria-label={againTitle}
          >
            <RotateCcw size={10} aria-hidden="true" />
            {again}
          </span>
        )}
        <span className={cx("flex shrink-0 items-center", nested ? "" : "ml-auto")}>{OUTCOME_ICON[bar.outcome]}</span>
      </button>
    </div>
  );
}

/** A thin band under a lane's header: where its work sits in time, which
 * is all that shows of a collapsed lane. */
function LaneBand({
  row,
  px,
  now,
}: {
  row: Extract<Row, { kind: "lane" }>;
  px: (time: number) => number;
  now: number;
}) {
  if (row.lane.bars.length === 0) return null;
  const y = row.y + row.h - 4;
  return (
    <g opacity={0.5}>
      {row.lane.bars.map((bar) => (
        <line
          key={bar.key}
          x1={px(bar.start)}
          x2={Math.max(px(bar.end ?? now), px(bar.start) + 2)}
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

/** A path for one segment: square inner edges, rounded data-ends. */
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

function Bar({
  bar,
  cy,
  px,
  plotW,
  now,
  ids,
  hovered,
}: {
  bar: TaskBar;
  cy: number;
  px: (time: number) => number;
  plotW: number;
  now: number;
  ids: string;
  hovered: VerdictMark | null;
}) {
  const start = px(bar.start);
  const end = px(bar.end ?? Math.max(now, bar.start));
  if (end < -40 || start > plotW + 40) return null;
  const top = cy - BAR_H / 2;
  const faded = bar.outcome === "cancelled" || bar.outcome === "aborted";
  const last = bar.segments.length - 1;
  const total = (bar.end ?? now) - bar.start;
  const totalLabel = formatDuration(total);
  const totalW = totalLabel.length * 6.2;
  const capRoom = bar.outcome === "open" ? 0 : 12;

  return (
    <g opacity={faded ? 0.5 : 1}>
      {bar.segments.map((segment, index) => (
        <SegmentMark
          key={index}
          segment={segment}
          first={index === 0}
          last={index === last}
          top={top}
          px={px}
          plotW={plotW}
          now={now}
          ids={ids}
          stalled={bar.stalled}
        />
      ))}
      {bar.returns.map((back, index) => {
        const from = px(back.from);
        const to = px(back.to);
        const lift = top - 2;
        const peak = top - 10;
        return (
          <g key={index} fill="none" stroke="var(--warning)" strokeWidth={1.25} strokeLinecap="round">
            <path d={`M${from} ${lift}C${from} ${peak} ${to} ${peak} ${to} ${lift}`} opacity={0.85} />
            <path d={`M${to - 3} ${lift - 4}L${to} ${lift}L${to + 3.5} ${lift - 3}`} opacity={0.85} />
          </g>
        );
      })}
      {bar.verdicts.map((verdict, index) => {
        const x = px(verdict.at);
        if (x < -6 || x > plotW + 6) return null;
        return (
          <circle
            key={index}
            cx={x}
            cy={cy}
            r={hovered === verdict ? 5.5 : 4}
            fill={verdictColor(verdict.verdict)}
            stroke="var(--page-canvas)"
            strokeWidth={2}
          />
        );
      })}
      <EndCap bar={bar} x={end} cy={cy} />
      {end + capRoom + 6 + totalW <= plotW && (
        <text
          x={end + capRoom + 6}
          y={cy}
          dy="0.35em"
          fontSize={11}
          className="tnum"
          fill="var(--muted-foreground)"
        >
          {totalLabel}
        </text>
      )}
    </g>
  );
}

function SegmentMark({
  segment,
  first,
  last,
  top,
  px,
  plotW,
  now,
  ids,
  stalled,
}: {
  segment: Segment;
  first: boolean;
  last: boolean;
  top: number;
  px: (time: number) => number;
  plotW: number;
  now: number;
  ids: string;
  stalled: boolean;
}) {
  const { locale } = useLocale();
  const open = segment.end === null;
  const a = px(segment.start);
  const b = px(segment.end ?? Math.max(now, segment.start));
  if (b < -8 || a > plotW + 8) return null;
  // Clip far ends so huge zooms keep small numbers; leave a surface gap
  // before the next segment.
  const x0 = Math.max(a, -8);
  const x1 = Math.min(Math.max(b - (last ? 0 : GAP), a + 1), plotW + 8);
  const color = PHASE_COLOR[segment.phase];
  const revise = segment.phase === "revise";
  const fill = revise ? `url(#${ids}-hatch)` : color;
  const duration = (segment.end ?? now) - segment.start;
  const durationText = formatDuration(duration);
  const phase = PHASE_LABEL[segment.phase][locale];
  const width = x1 - x0;
  const phaseWidth = phase.length * (locale === "zh" ? 10 : 6);
  const label = width >= phaseWidth + durationText.length * 6 + 22
    ? `${phase} · ${durationText}`
    : width >= phaseWidth + 10 ? phase : durationText;
  const fits = !revise && width >= label.length * 5.8 + 10;
  const cy = top + BAR_H / 2;

  return (
    <g>
      {open ? (
        <>
          <path
            d={segmentPath(x0, Math.max(x1 - 28, x0 + 1), top, BAR_H, first, false)}
            fill={fill}
          />
          <LiveTail
            x0={x0}
            x1={x1}
            cy={cy}
            h={BAR_H}
            color={color}
            gradient={`${ids}-tail-${segment.phase}`}
            stalled={stalled}
          />
        </>
      ) : (
        <path d={segmentPath(x0, x1, top, BAR_H, first, last)} fill={fill} />
      )}
      {fits && (
        <text
          x={(x0 + x1) / 2}
          y={cy}
          dy="0.35em"
          textAnchor="middle"
          fontSize={10}
          fontWeight={500}
          className="tnum"
          fill="var(--bar-label)"
        >
          {label}
        </text>
      )}
    </g>
  );
}

/** How a bar ended: a check for landed, a cross for cancelled or aborted. */
function EndCap({ bar, x, cy }: { bar: TaskBar; x: number; cy: number }) {
  switch (bar.outcome) {
    case "landed":
    case "accepted":
      return (
        <g transform={`translate(${x + 6} ${cy})`}>
          <circle r={5} fill="var(--success)" stroke="var(--page-canvas)" strokeWidth={2} />
          <path d="M-2.2 0.1L-0.6 1.7L2.3 -1.6" fill="none" stroke="var(--page-canvas)" strokeWidth={1.5} strokeLinecap="round" strokeLinejoin="round" />
        </g>
      );
    case "cancelled":
    case "aborted": {
      const color = bar.outcome === "aborted" ? "var(--destructive)" : "var(--muted-foreground)";
      return (
        <path
          d={`M${x + 3} ${cy - 3.5}l7 7M${x + 10} ${cy - 3.5}l-7 7`}
          stroke={color}
          strokeWidth={1.75}
          strokeLinecap="round"
        />
      );
    }
    default:
      return null;
  }
}

function TaskTip({
  bar,
  title,
  verdict,
  time,
  now,
}: {
  bar: TaskBar;
  title: string | null;
  verdict: VerdictMark | null;
  time: number;
  now: number;
}) {
  const { locale } = useLocale();
  if (verdict) {
    return (
      <>
        <div className="flex items-center gap-2">
          <span className="size-2 shrink-0 rounded-full" style={{ background: verdictColor(verdict.verdict) }} />
          <span className="font-medium">
            {verdict.by === "reviewed" ? tr(locale, "评审", "Review") : tr(locale, "门禁", "Gate")} {verdict.verdict}
          </span>
          <span className="text-white/50">
            {bar.label}
            {bar.attempts > 1 && ` · try ${verdict.attempt}`}
          </span>
        </div>
        <div className="tnum mt-0.5 text-white/60">
          {clockTime(verdict.at)}
          {verdict.sentBack && " · sent back"}
        </div>
        {verdict.reason && <div className="mt-0.5 line-clamp-3 text-white/80">{verdict.reason}</div>}
      </>
    );
  }
  const segment = phaseAt(bar, time, now);
  const total = (bar.end ?? now) - bar.start;
  const grading = formatTaskGrading(bar.task);
  return (
    <>
      <div className="flex items-center gap-2">
        <span className="font-medium">{bar.label}</span>
        {bar.task.objective !== null && <span className="text-white/50">objective {bar.task.objective}</span>}
        <span className="text-white/50">
          {bar.outcome === "open"
            ? bar.stalled
              ? tr(locale, "停滞", "stalled")
              : tr(locale, "进行中", "in flight")
            : bar.outcome}
        </span>
      </div>
      <div>{taskAgent(bar.task, locale)}</div>
      {segment?.phase === "working" && segment.end === null && bar.task.activity && (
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
      {segment && (
        <div className="mt-0.5 flex items-center gap-1.5">
          <span className="h-1.5 w-2.5 rounded-full" style={{ background: PHASE_COLOR[segment.phase] }} />
          {PHASE_LABEL[segment.phase][locale]}
          {bar.attempts > 1 && <span className="text-white/50">try {segment.attempt}</span>}
          <span className="tnum text-white/60">
            {formatDuration((segment.end ?? now) - segment.start)}
          </span>
        </div>
      )}
      <div className="tnum mt-0.5 text-white/60">
        {clockTime(bar.start)} → {bar.end === null ? "now" : clockTime(bar.end)} · {formatDuration(total)}
      </div>
    </>
  );
}
