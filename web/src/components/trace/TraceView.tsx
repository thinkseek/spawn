import { AlertTriangle, ChevronRight, Crosshair, FoldHorizontal } from "lucide-react";
import { AnimatePresence, useReducedMotion } from "motion/react";
import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type MouseEvent,
  type PointerEvent,
  type ReactNode,
} from "react";

import { VirtualViewport } from "../../framework/VirtualViewport.tsx";
import { VirtualLayout, scrollTopForIndex, type VirtualRange } from "../../framework/virtualList.ts";
import { retainTreeFocus } from "../../framework/treeFocus.ts";
import { useKeyScrollAnchor } from "../../framework/useKeyScrollAnchor.ts";
import type { TimelineEvent } from "../../api";
import { pairs } from "../../eventFormat";
import { clockTime, formatDuration } from "../../format";
import { LINEAR } from "../../timeFold";
import { fitDomain } from "../../timeWindow";
import {
  KIND_COLOR,
  KIND_LABEL,
  KIND_ORDER,
  chainOf,
  deriveTrace,
  foldRuns,
  markerColor,
  rowText,
  runEnd,
  spanEnd,
  visibleSpans,
  type KnownCommand,
  type KnownExecution,
  type Span,
  type SpanKind,
  type Trace,
  type TraceMarker,
} from "../../trace";
import { fitExecution, runWindow, spanCounts, traceFold } from "../../traceWindow";
import { useStoredChoice } from "../ViewToggle";
import type { OverviewLine } from "../timeaxis/Overview";
import {
  AxisRow,
  FloatingTip,
  IconButton,
  LIVE_TAIL_PX,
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
import { JumpToLatestButton, cx, useLocale } from "../ui";
import { SpanDetail } from "./SpanDetail";

const ROW_H = 28;
const BAR_H: Record<SpanKind, number> = { command: 12, execution: 12, turn: 10, tool: 10 };
const INDENT_PX = 14;
const BOTTOM_SLACK_PX = 56;

interface Row {
  key: string;
  span: Span | null;
  run: Span[];
  unfolded: boolean;
  markers: TraceMarker[];
}
interface Hover {
  rowKey: string;
  marker: TraceMarker | null;
  x: number;
  y: number;
}
interface PlotCtx {
  px: (time: number) => number;
  plotW: number;
  now: number;
  gradientId: string;
  chain: Set<string> | null;
}

export function TraceView(p: {
  events: TimelineEvent[];
  executions: readonly KnownExecution[];
  commands: ReadonlyMap<string, KnownCommand>;
  to?: string | null;
  header: ReactNode;
  sidePanelOpen?: boolean;
  onSpanOpen?: () => void;
}) {
  const { events, executions, commands, to = null, header, sidePanelOpen = false, onSpanOpen } = p;
  const { locale, t } = useLocale();
  const reduceMotion = useReducedMotion() ?? false;
  const gradientId = useId();
  const trace = useMemo(
    () => deriveTrace(events, 0, executions, commands, to),
    [events, executions, commands, to],
  );
  const now = useNowWhile(trace.openCount > 0);
  const traceEnd = trace.openCount > 0 ? Math.max(trace.end, now) : trace.end;

  const rootRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const rowsRef = useRef<HTMLDivElement>(null);
  const width = useWidth(scrollRef);
  const labelW = width < 640 ? 150 : 264;
  const plotW = Math.max(0, width - labelW - 20);

  const [folding, setFolding] = useStoredChoice("spawn.trace.fold", ["on", "off"] as const, "on");
  const fold = useMemo(
    () => (folding === "off" ? LINEAR : traceFold(trace, traceEnd, { plotW })),
    [folding, trace, traceEnd, plotW],
  );
  const extent = useMemo(
    () => fitDomain({ start: fold.fold(trace.start), end: fold.fold(traceEnd) }),
    [fold, trace.start, traceEnd],
  );

  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set());
  const [unfoldedRuns, setUnfoldedRuns] = useState<Set<string>>(() => new Set());
  const [selected, setSelected] = useState<string | null>(null);
  const [selectedEvent, setSelectedEvent] = useState<number | null>(null);
  const [hover, setHover] = useState<Hover | null>(null);

  useEffect(() => {
    if (sidePanelOpen) setSelected(null);
  }, [sidePanelOpen]);
  useEffect(() => {
    if (selected !== null) onSpanOpen?.();
  }, [selected, onSpanOpen]);

  const rows = useMemo<Row[]>(() => {
    const list: Row[] =
      trace.markers.length > 0
        ? [{ key: "session", span: null, run: [], unfolded: false, markers: trace.markers }]
        : [];
    for (const { span, run, unfolded } of foldRuns(visibleSpans(trace, collapsed), unfoldedRuns)) {
      list.push({
        key: span.id,
        span,
        run,
        unfolded,
        markers: unfolded || run.length === 1 ? span.markers : run.flatMap((c) => c.markers),
      });
    }
    return list;
  }, [trace, collapsed, unfoldedRuns]);
  const rowIndex = useMemo(() => new Map(rows.map((r, i) => [r.key, i])), [rows]);
  const layout = useMemo(() => VirtualLayout.fixed(rows.length, ROW_H), [rows.length]);
  const keyAnchor = useKeyScrollAnchor<string>();
  const rowKeys = useMemo(() => rows.map((r) => r.key), [rows]);

  const revealRow = useCallback(
    (index: number) => {
      const el = scrollRef.current;
      if (!el) return;
      keyAnchor.capture(el, rowKeys, layout);
      const target = scrollTopForIndex(layout, index, el.scrollTop, el.clientHeight);
      if (target !== null) el.scrollTop = target;
    },
    [layout, keyAnchor, rowKeys],
  );

  const { view, px, pan } = useTimelineAxis(extent, fold, scrollRef, labelW, plotW, reduceMotion);
  const { domain } = view;
  const zoomToSpan = useCallback(
    (span: Span) => view.zoomTo(fold.fold(span.start), fold.fold(spanEnd(span, traceEnd))),
    [view, fold, traceEnd],
  );

  const fitRun = useCallback(
    (key: string | null) => {
      const run = fitExecution(trace, key);
      if (!run) {
        view.fit();
        return;
      }
      const target = runWindow(run, fold, traceEnd);
      if (target.mode === "since") view.since(target.from);
      else if (target.mode === "fixed") view.glideTo(target.domain);
    },
    [trace, fold, traceEnd, view],
  );

  const fitted = useRef(false);
  useEffect(() => {
    if (fitted.current || plotW <= 0 || !fitExecution(trace)) return;
    fitted.current = true;
    fitRun(null);
  }, [trace, plotW, fitRun]);

  const stickToBottom = useRef(true);
  const [following, setFollowing] = useState(true);
  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    if (stickToBottom.current) {
      keyAnchor.clear();
      el.scrollTop = el.scrollHeight;
      return;
    }
    keyAnchor.restore(el, rowKeys, layout);
  }, [rows.length, keyAnchor, rowKeys, layout]);

  const locate = (e: PointerEvent | MouseEvent) => {
    const rect = rowsRef.current!.getBoundingClientRect();
    const row = rows[Math.floor((e.clientY - rect.top) / ROW_H)] ?? null;
    const x = e.clientX - rect.left - labelW;
    return { row, x, marker: row && x >= 0 ? nearestPoint(row.markers, x, px) : null };
  };

  const pointerHandlers = useAxisPointer({
    pan,
    rootRef,
    locate,
    onHover: (loc, x, y) => setHover(loc?.row ? { rowKey: loc.row.key, marker: loc.marker, x, y } : null),
    onClick: ({ row, marker }) => {
      if (!row) return;
      setSelected(row.key);
      setSelectedEvent(marker?.event.event_id ?? null);
    },
    onDoubleClick: ({ row, x }) => {
      if (row?.span && x >= 0) zoomToSpan(row.span);
    },
  });

  const select = (key: string | null) => {
    setSelected(key);
    setSelectedEvent(null);
  };
  const toggle = (id: string) => setCollapsed((c) => toggleSet(c, id));
  const toggleRun = (id: string) => setUnfoldedRuns((c) => toggleSet(c, id));

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (handleAxisZoomKey(e.key, view)) return;
    const index = selected ? (rowIndex.get(selected) ?? -1) : -1;
    const row = index >= 0 ? rows[index] : null;
    const span = row?.span ?? null;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      retainTreeFocus(e.currentTarget, document.activeElement);
      e.preventDefault();
      const next =
        rows[Math.min(rows.length - 1, Math.max(0, index + (e.key === "ArrowDown" ? 1 : -1)))];
      if (next) {
        select(next.key);
        revealRow(rowIndex.get(next.key) ?? 0);
      }
    } else if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      if (span && span.childIds.length > 0) {
        e.preventDefault();
        if (collapsed.has(span.id) === (e.key === "ArrowRight")) toggle(span.id);
      } else if (span && row && row.run.length > 1) {
        e.preventDefault();
        if (row.unfolded === (e.key === "ArrowLeft")) toggleRun(span.id);
      }
    } else if (e.key === "Enter" && span) zoomToSpan(span);
    else if (e.key === "Escape") select(null);
    else if (e.key === "e") fitRun(selected);
  };

  const focusKey = hover?.rowKey ?? selected;
  const chain = useMemo(
    () =>
      focusKey && focusKey !== "session" && trace.byId.has(focusKey)
        ? chainOf(trace, focusKey)
        : null,
    [trace, focusKey],
  );
  const ticks = useTicks(domain, plotW, fold);
  const breaks = useBreaks(domain, plotW, fold);
  const overviewLines = useMemo<OverviewLine[]>(() => {
    const count = Math.max(trace.spans.length - 1, 1);
    return trace.spans.map((s, i) => ({
      id: s.id,
      from: fold.fold(s.start),
      to: fold.fold(spanEnd(s, traceEnd)),
      y: trace.spans.length === 1 ? 0.5 : i / count,
      color: s.failed && s.kind === "tool" ? "var(--destructive)" : KIND_COLOR[s.kind],
    }));
  }, [trace, traceEnd, fold]);

  const selectedRow = selected ? rows[rowIndex.get(selected) ?? -1] : undefined;
  const plotCtx: PlotCtx = { px, plotW, now, gradientId, chain };

  return (
    <div ref={rootRef} className="relative flex min-h-0 flex-1 flex-col">
      <div className="flex min-h-11 shrink-0 flex-wrap items-center gap-x-3 gap-y-1 px-4 py-1 sm:px-5">
        {header}
        <ul className="hidden items-center gap-3 2xl:flex" aria-label={t("Span 类型", "Span kinds")}>
          {KIND_ORDER.map((kind) => (
            <li
              key={kind}
              className="flex items-center gap-1.5 whitespace-nowrap text-caption text-muted-foreground"
            >
              <span
                aria-hidden="true"
                className="h-1.5 w-3 rounded-full"
                style={{ background: KIND_COLOR[kind] }}
              />
              {KIND_LABEL[kind][locale]}
            </li>
          ))}
          <li className="flex items-center gap-1.5 text-caption text-muted-foreground">
            <AlertTriangle size={11} className="text-destructive" aria-hidden="true" />
            {t("失败", "Failed")}
          </li>
        </ul>
        <div className="ml-auto flex shrink-0 items-center gap-1">
          {(fold !== LINEAR || folding === "off") && (
            <IconButton
              label={
                folding === "on"
                  ? t(
                      "已折叠空闲时段（≥10 分钟）；点击切换线性时间轴",
                      "Idle stretches (≥10 min) folded; click for a linear axis",
                    )
                  : t("线性时间轴；点击折叠空闲时段", "Linear axis; click to fold idle stretches")
              }
              active={folding === "on"}
              pressed={folding === "on"}
              onClick={() => setFolding(folding === "on" ? "off" : "on")}
            >
              <FoldHorizontal size={13} />
            </IconButton>
          )}
          {fitExecution(trace) && (
            <IconButton
              label={
                selected
                  ? t("适配所选 Span 的执行 (e)", "Fit the selected span's execution (e)")
                  : t("适配当前执行 (e)", "Fit the current execution (e)")
              }
              onClick={() => fitRun(selected)}
            >
              <Crosshair size={13} />
            </IconButton>
          )}
          <ZoomControls view={view} fitLabel={t("适配整个会话", "Fit the whole session")} />
        </div>
      </div>

      <OverviewStrip
        labelW={labelW}
        plotW={plotW}
        duration={formatDuration(traceEnd - trace.start)}
        subtitle={spanCounts(trace, locale)}
        lines={overviewLines}
        extent={extent}
        domain={domain}
        view={view}
      />

      <div className="relative flex min-h-0 flex-1">
        <div className="flex min-w-0 flex-1 flex-col">
          <AxisRow
            ticks={ticks}
            breaks={breaks}
            labelW={labelW}
            plotW={plotW}
            caption={t("跨度", "Span")}
          />
          <VirtualViewport
            layout={layout}
            scrollRef={scrollRef}
            contentRef={rowsRef}
            scrollClassName="min-h-0 flex-1 overflow-y-auto overflow-x-hidden pb-6"
            contentClassName={cx(
              "relative select-none outline-none",
              pan.dragging ? "cursor-grabbing" : "cursor-default",
            )}
            onScroll={(e) => {
              const el = scrollRef.current;
              if (!el) return;
              const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < BOTTOM_SLACK_PX;
              stickToBottom.current = atBottom;
              if (atBottom) keyAnchor.clear();
              else keyAnchor.handleScroll(e, rowKeys, layout);
              if (atBottom !== following) setFollowing(atBottom);
            }}
            contentProps={{
              role: "tree",
              "aria-label": t("会话 Trace", "Session trace"),
              tabIndex: 0,
              onKeyDown,
              ...pointerHandlers,
            }}
            renderRow={(index) => {
              const row = rows[index];
              return row ? (
                <RowLabel
                  key={row.key}
                  row={row}
                  trace={trace}
                  top={index * ROW_H}
                  labelW={labelW}
                  hovered={hover?.rowKey === row.key}
                  selected={selected === row.key}
                  dimmed={chain !== null && !(row.span && chain.has(row.span.id))}
                  collapsed={row.span ? collapsed.has(row.span.id) : false}
                  onToggle={toggle}
                  onToggleRun={toggleRun}
                  onSelect={select}
                />
              ) : null;
            }}
            renderOverlay={(range) => (
              <TracePlot
                range={range}
                rows={rows}
                rowIndex={rowIndex}
                trace={trace}
                height={rows.length * ROW_H}
                labelW={labelW}
                breaks={breaks}
                ticks={ticks}
                nowX={trace.openCount > 0 ? px(now) : null}
                hover={hover}
                ctx={plotCtx}
              />
            )}
          />
        </div>

        <AnimatePresence>
          {selectedRow && (
            <SpanDetail
              key="detail"
              row={selectedRow}
              trace={trace}
              now={now}
              selectedEvent={selectedEvent}
              reduceMotion={reduceMotion}
              onClose={() => select(null)}
              onSelect={(id) => {
                select(id);
                const idx = rowIndex.get(id);
                if (idx !== undefined) revealRow(idx);
              }}
              onZoom={zoomToSpan}
            />
          )}
        </AnimatePresence>
      </div>

      {hover && !pan.dragging && (
        <Tooltip
          hover={hover}
          row={rows[rowIndex.get(hover.rowKey) ?? -1]}
          trace={trace}
          now={now}
          flip={hover.x > (rootRef.current?.clientWidth ?? 0) - 340}
        />
      )}

      {!following && (
        <JumpToLatestButton
          label={t("跳到最新", "Jump to latest")}
          onClick={() => {
            const el = scrollRef.current;
            if (!el) return;
            stickToBottom.current = true;
            keyAnchor.clear();
            setFollowing(true);
            el.scrollTo({ top: el.scrollHeight, behavior: reduceMotion ? "auto" : "smooth" });
          }}
        />
      )}
    </div>
  );
}

function TracePlot(p: {
  range: VirtualRange;
  rows: Row[];
  rowIndex: Map<string, number>;
  trace: Trace;
  height: number;
  labelW: number;
  breaks: BreakMark[];
  ticks: Tick[];
  nowX: number | null;
  hover: Hover | null;
  ctx: PlotCtx;
}) {
  const indices = rangeIndices(p.range);
  const { plotW, px, gradientId, chain } = p.ctx;
  return (
    <PlotSvg
      clipId={`${gradientId}-plot`}
      plotW={plotW}
      height={p.height}
      labelW={p.labelW}
      breaks={p.breaks}
      ticks={p.ticks}
      nowX={p.nowX}
      defs={KIND_ORDER.map((k) => (
        <TailGradient key={k} id={`${gradientId}-${k}`} color={KIND_COLOR[k]} />
      ))}
    >
      <Connectors rows={p.rows} rowIndex={p.rowIndex} trace={p.trace} ctx={p.ctx} />
      {indices.flatMap((index) => {
        const row = p.rows[index];
        if (!row) return [];
        return (row.unfolded ? row.run.slice(0, 1) : row.run).map((span) => (
          <SpanBar
            key={span.id}
            span={span}
            labelled={row.unfolded || row.run.length === 1}
            cy={index * ROW_H + ROW_H / 2}
            dimmed={chain !== null && !chain.has(row.key)}
            ctx={p.ctx}
          />
        ));
      })}
      {indices.map((index) => {
        const row = p.rows[index];
        if (!row || row.markers.length === 0) return null;
        return (
          <g
            key={row.key}
            style={{
              opacity: chain !== null && !(row.span && chain.has(row.span.id)) ? 0.3 : 1,
              transition: "opacity 150ms ease",
            }}
          >
            <MarkerDots
              items={row.markers}
              cy={index * ROW_H + ROW_H / 2}
              plotW={plotW}
              px={px}
              keyOf={(m) => m.event.event_id}
              atOf={(m) => m.at}
              colorOf={markerColor}
              hovered={p.hover?.rowKey === row.key ? p.hover.marker : null}
            />
          </g>
        );
      })}
    </PlotSvg>
  );
}

function RowLabel(p: {
  row: Row;
  trace: Trace;
  top: number;
  labelW: number;
  hovered: boolean;
  selected: boolean;
  dimmed: boolean;
  collapsed: boolean;
  onToggle: (id: string) => void;
  onToggleRun: (id: string) => void;
  onSelect: (key: string) => void;
}) {
  const { row, trace } = p;
  const { locale, t } = useLocale();
  const span = row.span;
  const depth = span?.depth ?? 0;
  const isRun = row.run.length > 1;
  const hasChildren = (span?.childIds.length ?? 0) > 0 || isRun;
  const shut = isRun ? !row.unfolded : p.collapsed;
  const commandRun = isRun && !row.unfolded && span?.kind === "command";
  const text = span
    ? commandRun
      ? span.label
      : rowText(span, trace, locale)
    : t("会话", "Session");
  const last = row.run.at(-1);

  return (
    <div
      role="treeitem"
      aria-level={depth + 1}
      aria-selected={p.selected}
      aria-expanded={hasChildren ? !shut : undefined}
      className={cx(
        "absolute inset-x-0 flex items-center transition-colors duration-150 motion-reduce:transition-none",
        p.selected ? "bg-surface-selected" : p.hovered ? "bg-surface-hover" : "",
      )}
      style={{ top: p.top, height: ROW_H }}
    >
      <div
        className={cx(
          "flex h-full shrink-0 items-center gap-1.5 pr-3 transition-opacity duration-150 motion-reduce:transition-none",
          p.dimmed && "opacity-50",
        )}
        style={{ width: p.labelW, paddingLeft: 12 + depth * INDENT_PX }}
        onPointerDown={(e) => e.stopPropagation()}
      >
        {hasChildren ? (
          <button
            type="button"
            tabIndex={-1}
            aria-label={
              isRun
                ? shut
                  ? t(`展开 ${row.run.length} 次调用`, `List the ${row.run.length} calls`)
                  : t("折叠调用", "Fold the calls")
                : shut
                  ? t("展开", "Expand")
                  : t("折叠", "Collapse")
            }
            onClick={() => span && (isRun ? p.onToggleRun(span.id) : p.onToggle(span.id))}
            className="grid size-4 shrink-0 place-items-center rounded text-faint-foreground hover:text-foreground"
          >
            <ChevronRight
              size={12}
              className={cx(
                "transition-transform duration-150 motion-reduce:transition-none",
                !shut && "rotate-90",
              )}
            />
          </button>
        ) : (
          <span className="size-4 shrink-0" />
        )}
        <button
          type="button"
          tabIndex={-1}
          onClick={() => p.onSelect(row.key)}
          title={span?.summary ? `${span.label} · ${span.summary}` : undefined}
          className="flex min-w-0 flex-1 items-center gap-2 text-left"
        >
          <span
            aria-hidden="true"
            className={cx("size-2 shrink-0 rounded-full", !span && "bg-faint-foreground")}
            style={span ? { background: KIND_COLOR[span.kind] } : undefined}
          />
          <span
            className={cx(
              "min-w-0 max-w-full truncate",
              span?.kind !== "tool" && "shrink-0",
              span && span.kind !== "tool"
                ? "text-label text-foreground"
                : "font-mono text-caption text-foreground/85",
            )}
          >
            {text}
          </span>
          {isRun && (
            <span className="tnum shrink-0 text-caption font-medium text-muted-foreground">
              ×{row.run.length}
            </span>
          )}
          {commandRun && span && last && (
            <span className="tnum shrink-0 text-caption text-faint-foreground">
              {clockTime(span.start)}–{clockTime(last.start)}
            </span>
          )}
          {span?.failed && (
            <span
              className={cx(
                "flex min-w-0 items-center gap-1 text-caption text-muted-foreground",
                span.kind === "tool" ? "max-w-[45%] shrink-0" : "flex-1",
              )}
            >
              <AlertTriangle
                size={11}
                className="shrink-0 text-destructive"
                aria-label={t("失败", "Failed")}
              />
              <span className="truncate">{span.outcome}</span>
            </span>
          )}
          {span && !span.failed && span.kind === "execution" && span.outcome && (
            <span className="shrink-0 text-caption text-faint-foreground">{span.outcome}</span>
          )}
          {span?.state === "orphan" && (
            <span className="shrink-0 text-caption text-faint-foreground">
              {t("无开始", "no start")}
            </span>
          )}
          {span?.state === "open" && span.kind !== "tool" && (
            <span className="sr-only">{t("运行中", "running")}</span>
          )}
        </button>
      </div>
    </div>
  );
}

function Connectors(p: { rows: Row[]; rowIndex: Map<string, number>; trace: Trace; ctx: PlotCtx }) {
  const { px, plotW, now, chain } = p.ctx;
  const quiet: string[] = [];
  const lit: Array<{ d: string; color: string }> = [];
  p.rows.forEach((row, index) => {
    const span = row.span;
    if (!span?.parentId) return;
    const parentIndex = p.rowIndex.get(span.parentId);
    const parent = p.trace.byId.get(span.parentId);
    if (parentIndex === undefined || !parent) return;
    const parentBottom = parentIndex * ROW_H + ROW_H / 2 + BAR_H[parent.kind] / 2;
    const childMid = index * ROW_H + ROW_H / 2;
    const childTop = childMid - BAR_H[span.kind] / 2;
    const xs = px(span.start);
    const xe = px(spanEnd(span, now));
    const r = 3;
    let d = "";
    if (xs >= -r && xs <= plotW)
      d += `M${xs - r} ${parentBottom}V${childMid - r}Q${xs - r} ${childMid} ${xs} ${childMid}`;
    if (span.end !== null && xe - xs > 2 * r + 2 && xe >= 0 && xe <= plotW + r)
      d += `M${xe} ${childTop}V${parentBottom}`;
    if (!d) return;
    if (chain?.has(span.id) && chain.has(parent.id)) lit.push({ d, color: KIND_COLOR[span.kind] });
    else quiet.push(d);
  });
  return (
    <g fill="none" strokeLinecap="round">
      <path
        d={quiet.join("")}
        stroke="var(--faint-foreground)"
        strokeWidth={1}
        opacity={chain ? 0.18 : 0.38}
      />
      {lit.map((c, i) => (
        <path key={i} d={c.d} stroke={c.color} strokeWidth={1} opacity={0.75} />
      ))}
    </g>
  );
}

function SpanBar(p: { span: Span; cy: number; dimmed: boolean; labelled?: boolean; ctx: PlotCtx }) {
  const { span, cy, dimmed, labelled = true } = p;
  const { px, plotW, now, gradientId } = p.ctx;
  const color = span.failed && span.kind === "tool" ? "var(--destructive)" : KIND_COLOR[span.kind];
  const h = BAR_H[span.kind];
  const start = px(span.start);
  const end = px(spanEnd(span, now));
  if (end < -8 || start > plotW + 8) return null;
  const style = { opacity: dimmed ? 0.28 : 1, transition: "opacity 150ms ease" };

  if (span.state === "orphan") {
    const s = 5;
    return (
      <path
        d={`M${start} ${cy - s}L${start + s} ${cy}L${start} ${cy + s}L${start - s} ${cy}Z`}
        fill="var(--page-canvas)"
        stroke={color}
        strokeWidth={1.5}
        style={style}
      />
    );
  }

  const x0 = Math.max(start, -8);
  const x1 = Math.min(Math.max(end, start + 2), plotW + 8);
  const w = Math.max(x1 - x0, 2);
  const r = Math.min(4, w / 2, h / 2);
  const label = formatDuration(spanEnd(span, now) - span.start);
  const labelW = label.length * 6.2;
  let labelX: number | null = null;
  let anchor: "start" | "end" = "start";
  if (labelled) {
    if (x1 + 6 + labelW <= plotW) labelX = x1 + 6;
    else if (x0 - 6 - labelW >= 0) {
      labelX = x0 - 6;
      anchor = "end";
    }
  }

  return (
    <g style={style}>
      {span.state === "open" ? (
        <>
          <rect
            x={x0}
            y={cy - h / 2}
            width={Math.max(w - LIVE_TAIL_PX, 0) + r}
            height={h}
            rx={r}
            fill={color}
          />
          <LiveTail
            x0={x0}
            x1={x1}
            cy={cy}
            h={h}
            color={color}
            gradient={`${gradientId}-${span.kind}`}
          />
        </>
      ) : (
        <rect x={x0} y={cy - h / 2} width={w} height={h} rx={r} fill={color} />
      )}
      {span.failed && span.kind !== "tool" && span.state !== "open" && end <= plotW + 8 && (
        <path
          d={`M${x1 - Math.min(w, 7)} ${cy - h / 2}H${x1 - r}Q${x1} ${cy - h / 2} ${x1} ${cy - h / 2 + r}V${cy + h / 2 - r}Q${x1} ${cy + h / 2} ${x1 - r} ${cy + h / 2}H${x1 - Math.min(w, 7)}Z`}
          fill="var(--destructive)"
        />
      )}
      {labelX !== null && (
        <text
          x={labelX}
          y={cy}
          dy="0.35em"
          textAnchor={anchor}
          className="tnum"
          fontSize={11}
          fill="var(--muted-foreground)"
        >
          {label}
        </text>
      )}
    </g>
  );
}

function Tooltip(p: { hover: Hover; row: Row | undefined; trace: Trace; now: number; flip: boolean }) {
  const { hover, row, trace, now, flip } = p;
  const { locale, t } = useLocale();
  if (!row) return null;
  let body: ReactNode;
  if (hover.marker) {
    const ev = hover.marker.event;
    body = (
      <>
        <div className="flex items-center gap-2">
          <span
            className="size-2 shrink-0 rounded-full"
            style={{ background: markerColor(hover.marker) }}
          />
          <span className="font-medium">{ev.event_name}</span>
        </div>
        <div className="tnum mt-0.5 text-white/60">
          {clockTime(ev.recorded_at_ms)} · {ev.source}
        </div>
        {pairs(ev.detail)
          .slice(0, 4)
          .map(([k, v], i) => (
            <div key={i} className="mt-0.5 max-w-72 truncate font-mono text-micro text-white/75">
              {k && <span className="text-white/45">{k}=</span>}
              {v}
            </div>
          ))}
      </>
    );
  } else if (row.span) {
    const span = row.span;
    const folded = row.run.length > 1 && !row.unfolded;
    const end = folded ? runEnd(row.run, now) : spanEnd(span, now);
    body = (
      <>
        <div className="flex items-center gap-2">
          <span
            className="size-2 shrink-0 rounded-full"
            style={{ background: KIND_COLOR[span.kind] }}
          />
          <span className="max-w-72 truncate font-medium">
            {folded && span.kind === "command" ? span.label : rowText(span, trace, locale)}
          </span>
          <span className="shrink-0 text-white/50">
            {folded
              ? t(`×${row.run.length} 次调用`, `×${row.run.length} calls`)
              : KIND_LABEL[span.kind][locale].toLowerCase()}
          </span>
        </div>
        <div className="tnum mt-0.5 text-white/60">
          {clockTime(span.start)}
          {span.state !== "orphan" && (
            <>
              {" "}
              → {span.end === null ? t("运行中", "running") : clockTime(end)} ·{" "}
              {formatDuration(end - span.start)}
            </>
          )}
        </div>
        {span.failed && (
          <div className="mt-0.5 flex items-center gap-1 text-white/80">
            <AlertTriangle size={11} className="text-destructive" />
            {span.outcome}
          </div>
        )}
        {span.state === "orphan" && (
          <div className="mt-0.5 text-white/60">
            {t("在此结束；开始时间不在日志中。", "Ended here; its start is not in the log.")}
          </div>
        )}
      </>
    );
  } else {
    body = <div>{t(`${row.markers.length} 条会话事件`, `${row.markers.length} session events`)}</div>;
  }
  return (
    <FloatingTip x={hover.x} y={hover.y} flip={flip}>
      {body}
    </FloatingTip>
  );
}
