import { AlertTriangle } from "lucide-react";
import { useEffect, useRef } from "react";

import type { TimelineEvent } from "../../api";
import { eventTone, fullText, pairs } from "../../eventFormat";
import { clockTime, formatDuration } from "../../format";
import {
  KIND_COLOR,
  KIND_LABEL,
  rowText,
  runEnd,
  spanEnd,
  spanEvents,
  type Span,
  type Trace,
  type TraceMarker,
} from "../../trace";
import { DetailFact, SideDetailAside } from "../timeaxis/TimeAxis";
import { CAPS_LABEL, cx, useLocale } from "../ui";

export function SpanDetail(p: {
  row: { key: string; span: Span | null; run: Span[]; unfolded: boolean; markers: TraceMarker[] };
  trace: Trace;
  now: number;
  selectedEvent: number | null;
  reduceMotion: boolean;
  onClose: () => void;
  onSelect: (id: string) => void;
  onZoom: (span: Span) => void;
}) {
  const { row, trace, now, selectedEvent, reduceMotion, onClose, onSelect, onZoom } = p;
  const { locale, t } = useLocale();
  const span = row.span;
  const run = row.run.length > 1 && !row.unfolded ? row.run : null;
  const events: TimelineEvent[] = run
    ? run.flatMap(spanEvents)
    : span
      ? spanEvents(span)
      : row.markers.map((m) => m.event);

  const listRef = useRef<HTMLOListElement>(null);
  useEffect(() => {
    if (selectedEvent === null) return;
    listRef.current
      ?.querySelector(`[data-event="${selectedEvent}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [selectedEvent, row.key]);

  const ancestors: Span[] = [];
  for (let id = span?.parentId; id; id = trace.byId.get(id)?.parentId) {
    const parent = trace.byId.get(id);
    if (parent) ancestors.unshift(parent);
  }

  return (
    <SideDetailAside
      label={t("Span 详情", "Span detail")}
      width="max-w-[24rem]"
      reduceMotion={reduceMotion}
      zoomTitle={t("缩放到此 Span (Enter)", "Zoom to this span (Enter)")}
      zoomLabel={t("缩放到此 Span", "Zoom to span")}
      onZoom={span ? () => onZoom(span) : undefined}
      onClose={onClose}
      header={
        <>
          <div className={cx("flex items-center gap-1.5", CAPS_LABEL)}>
            {span && (
              <span
                aria-hidden="true"
                className="size-2 rounded-full"
                style={{ background: KIND_COLOR[span.kind] }}
              />
            )}
            {span ? KIND_LABEL[span.kind][locale] : t("会话", "Session")}
          </div>
          <h3 className="mt-1 truncate text-title-sm font-semibold text-foreground">
            {span
              ? run && span.kind === "command"
                ? span.label
                : rowText(span, trace, locale)
              : t("会话事件", "Session events")}
            {run && <span className="tnum font-normal text-muted-foreground"> ×{run.length}</span>}
          </h3>
          {ancestors.length > 0 && (
            <nav
              aria-label={t("上级", "Parents")}
              className="mt-1 flex flex-wrap items-center gap-x-1 text-caption text-muted-foreground"
            >
              {ancestors.map((parent, i) => (
                <span key={parent.id} className="flex items-center gap-1">
                  {i > 0 && <span className="text-faint-foreground">›</span>}
                  <button
                    type="button"
                    onClick={() => onSelect(parent.id)}
                    className="rounded hover:text-foreground hover:underline"
                  >
                    {parent.label}
                  </button>
                </span>
              ))}
            </nav>
          )}
        </>
      }
    >
      {span && (
        <dl className="grid shrink-0 grid-cols-[5rem_minmax(0,1fr)] gap-x-3 gap-y-1.5 px-4 pb-4 text-label">
          <DetailFact label={t("开始", "Started")}>
            {span.state === "orphan" ? (
              <span className="text-faint-foreground">{t("不在日志中", "not in the log")}</span>
            ) : (
              clockTime(span.start)
            )}
          </DetailFact>
          <DetailFact label={t("结束", "Ended")}>
            {span.end === null ? (
              <span className="inline-flex items-center gap-1.5 text-foreground">
                <span className="size-1.5 animate-spawn-pulse rounded-full bg-success" />
                {t("运行中", "running")}
              </span>
            ) : (
              clockTime(run ? runEnd(run, now) : span.end)
            )}
          </DetailFact>
          {span.state !== "orphan" && (
            <DetailFact label={t("耗时", "Duration")}>
              {formatDuration((run ? runEnd(run, now) : spanEnd(span, now)) - span.start)}
            </DetailFact>
          )}
          {span.summary && (
            <DetailFact label={t("输入", "Input")}>
              <span className="font-mono text-caption break-all select-text">{span.summary}</span>
            </DetailFact>
          )}
          {run && (
            <DetailFact label={t("调用", "Calls")}>
              <ol className="tnum space-y-0.5">
                {run.map((call) => (
                  <li key={call.id} className="text-caption">
                    {clockTime(call.start)}
                    <span className="text-muted-foreground">
                      {" · "}
                      {call.state === "orphan"
                        ? t("无开始", "no start")
                        : formatDuration(spanEnd(call, now) - call.start)}
                    </span>
                    {call.kind === "command" && call.summary && (
                      <span className="block break-words text-foreground">{call.summary}</span>
                    )}
                  </li>
                ))}
              </ol>
            </DetailFact>
          )}
          {span.outcome && (
            <DetailFact label={span.failed ? t("失败", "Failed") : t("结果", "Outcome")}>
              <span className="inline-flex min-w-0 items-start gap-1.5">
                {span.failed && (
                  <AlertTriangle size={13} className="mt-0.5 shrink-0 text-destructive" />
                )}
                <span className="break-words">{span.outcome}</span>
              </span>
            </DetailFact>
          )}
          {span.executionId && (
            <DetailFact label={t("执行", "Execution")}>
              <span className="font-mono text-caption">{span.executionId}</span>
            </DetailFact>
          )}
          {span.childIds.length > 0 && (
            <DetailFact label={t("子项", "Children")}>{span.childIds.length}</DetailFact>
          )}
        </dl>
      )}

      <div className={cx("flex shrink-0 items-center gap-2 border-t border-surface-border px-4 pt-3 pb-1.5", CAPS_LABEL)}>
        {t("事件", "Events")}
        <span className="tnum font-normal normal-case tracking-normal">{events.length}</span>
      </div>
      <ol ref={listRef} className="min-h-0 flex-1 overflow-y-auto px-2 pb-4">
        {events.map((event) => {
          const fields = pairs(event.detail);
          return (
            <li
              key={event.event_id}
              data-event={event.event_id}
              className={cx("rounded-md px-2 py-2", event.event_id === selectedEvent && "bg-surface-selected")}
            >
              <div className="flex items-center gap-2">
                <span
                  aria-hidden="true"
                  className={cx("size-1.5 shrink-0 rounded-full", eventTone(event.event_name))}
                />
                <span className="min-w-0 flex-1 truncate text-label text-foreground">
                  {event.event_name}
                </span>
                <span className="rounded bg-muted px-1.5 py-px font-mono text-micro text-muted-foreground">
                  {event.source}
                </span>
              </div>
              <div className="tnum mt-0.5 pl-3.5 font-mono text-micro text-faint-foreground">
                #{event.session_seq} · {clockTime(event.recorded_at_ms)}
              </div>
              {fields.length > 0 && (
                <div
                  className="mt-1 pl-3.5 font-mono text-micro leading-relaxed break-all select-text"
                  title={fullText(event.detail)}
                >
                  {fields.map(([k, v], i) => (
                    <div key={`${k}-${i}`}>
                      {k && <span className="text-faint-foreground">{k}=</span>}
                      <span className="text-foreground/80">{v}</span>
                    </div>
                  ))}
                </div>
              )}
            </li>
          );
        })}
      </ol>
    </SideDetailAside>
  );
}
