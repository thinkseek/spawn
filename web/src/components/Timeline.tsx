import { ArrowDown, ChevronsUp, GanttChart, List, ListOrdered } from "lucide-react";
import {
  Fragment,
  Suspense,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";

import { sessionReader, type Execution, type TaskLink, type TimelineEvent } from "../api";
import { eventTone, fullText, pairs } from "../eventFormat";
import { fetchCommands, type CommandRecord } from "../fleet";
import { clockTime } from "../format";
import { hasEarlier, joinTail, mergeEvents, readBack, type EventWindow } from "../sessionWindow";
import { useStorePoll } from "../storePoll";
import type { KnownCommand } from "../trace";
import { RouteErrorBoundary, retryableLazy } from "./RouteErrorBoundary";
import { ViewToggle, useStoredChoice, type ViewOption } from "./ViewToggle";
import { SessionStreamView } from "./trace/SessionStreamView";
import { EmptyState, cx, tr, useLocale } from "./ui";

const TraceView = retryableLazy(() =>
  import("./trace/TraceView").then((m) => ({ default: m.TraceView })),
);

type Mode = "stream" | "trace" | "list";
const MODES = ["stream", "trace", "list"] as const;
const BOTTOM_SLACK_PX = 56;
const COMMANDS_READ = 300;
const COLUMNS = "md:grid-cols-[3rem_4.5rem_4.5rem_minmax(9rem,13rem)_minmax(0,1fr)]";

export function Timeline({
  sessionId,
  tail,
  executions,
  to = null,
  reassignedTo = null,
  reassignedFrom = null,
  onOpenSession,
  sidePanelOpen = false,
  onSpanOpen,
}: {
  sessionId: string;
  tail: EventWindow;
  executions: Execution[];
  to?: string | null;
  reassignedTo?: TaskLink | null;
  reassignedFrom?: TaskLink | null;
  onOpenSession?: (sessionId: string) => void;
  sidePanelOpen?: boolean;
  onSpanOpen?: () => void;
}) {
  const { locale } = useLocale();
  const [mode, choose] = useStoredChoice<Mode>("spawn.timeline.mode", MODES, "stream");
  const modeOptions: ReadonlyArray<ViewOption<Mode>> = [
    { id: "stream", label: tr(locale, "流式步骤", "Stream"), icon: <ListOrdered size={13} /> },
    { id: "trace", label: tr(locale, "时间线", "Trace"), icon: <GanttChart size={13} /> },
    { id: "list", label: tr(locale, "原始事件", "List"), icon: <List size={13} /> },
  ];
  const [held, setHeld] = useState<EventWindow>(tail);
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState<string | null>(null);
  useEffect(() => setHeld((cur) => joinTail(cur, tail)), [tail]);
  const events = held.events;
  const earlier = hasEarlier(held);

  const commandPoll = useStorePoll<CommandRecord[]>(
    `trace-commands:${sessionId}`,
    (s) => fetchCommands(sessionId, s, COMMANDS_READ),
    15_000,
  );
  const commands = useMemo(() => {
    const byId = new Map<string, KnownCommand>();
    for (const r of commandPoll.data ?? [])
      if (r.command_id !== null) byId.set(String(r.command_id), r);
    return byId;
  }, [commandPoll.data]);

  const aborts = useRef<AbortController | null>(null);
  useEffect(() => () => aborts.current?.abort(), []);
  const loadEarlier = () => {
    if (!earlier || loading) return;
    const controller = new AbortController();
    aborts.current = controller;
    setLoading(true);
    setFailed(null);
    const from = held;
    readBack(from, sessionReader(sessionId, controller.signal))
      .then((older) =>
        setHeld((cur) =>
          cur.after === from.after
            ? { ...older, through: cur.through, events: mergeEvents(older.events, cur.events) }
            : cur,
        ),
      )
      .catch((err: unknown) => {
        if (!controller.signal.aborted) setFailed(err instanceof Error ? err.message : String(err));
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false);
      });
  };

  if (events.length === 0) {
    return (
      <div className="grid min-h-0 flex-1 place-items-center">
        <div className="flex flex-col items-center gap-3">
          <EmptyState
            title={
              earlier
                ? tr(
                    locale,
                    `从 #${held.after + 1} 起暂无可见事件`,
                    `No events from #${held.after + 1}`,
                  )
                : tr(locale, "该会话暂无事件", "No events in this session")
            }
            hint={
              earlier
                ? tr(locale, "最近一段没有可显示的事件", "Nothing to show in the latest stretch")
                : tr(locale, "Agent 有动作后会实时出现", "Events appear as the agent works")
            }
          />
          {earlier && (
            <button
              type="button"
              onClick={loadEarlier}
              disabled={loading}
              title={failed ?? undefined}
              className="inline-flex h-7 items-center gap-1.5 rounded-md px-2 text-caption text-muted-foreground hover:bg-surface-hover hover:text-foreground disabled:opacity-60"
            >
              <ChevronsUp size={13} />
              {loading
                ? tr(locale, "加载中…", "Loading…")
                : failed
                  ? tr(locale, "重试加载更早", "Retry earlier")
                  : tr(locale, "更早事件", "Earlier")}
            </button>
          )}
        </div>
      </div>
    );
  }

  const first = held.after + 1;
  const reassignLinks = [
    reassignedTo
      ? {
          link: reassignedTo,
          words: tr(
            locale,
            `已改派至任务 #${reassignedTo.task}`,
            `Reassigned to task #${reassignedTo.task}`,
          ),
        }
      : null,
    reassignedFrom
      ? {
          link: reassignedFrom,
          words: tr(
            locale,
            `接手任务 #${reassignedFrom.task}`,
            `Took over task #${reassignedFrom.task}`,
          ),
        }
      : null,
  ].filter((e): e is { link: TaskLink; words: string } => e !== null);

  const toggle = (
    <>
      <ViewToggle
        label={tr(locale, "会话视图", "Timeline view")}
        options={modeOptions}
        value={mode}
        onChange={choose}
      />
      {reassignLinks.map(({ link, words }) => (
        <button
          key={words}
          type="button"
          disabled={!onOpenSession}
          onClick={() => onOpenSession?.(link.session_id)}
          title={tr(locale, `打开 ${link.session_id}`, `Open ${link.session_id}`)}
          className="inline-flex h-7 shrink-0 items-center gap-1.5 rounded-md px-2 text-caption text-muted-foreground hover:bg-surface-hover hover:text-foreground disabled:opacity-60"
        >
          {words} · {link.session_id}
        </button>
      ))}
      {earlier && (
        <button
          type="button"
          onClick={loadEarlier}
          disabled={loading}
          title={
            failed ??
            tr(
              locale,
              `当前从 #${first} 开始；点击加载更早事件`,
              `Events from #${first}; load the ones before them`,
            )
          }
          className="inline-flex h-7 shrink-0 items-center gap-1.5 rounded-md px-2 text-caption text-muted-foreground hover:bg-surface-hover hover:text-foreground disabled:opacity-60"
        >
          <ChevronsUp size={13} />
          {loading
            ? tr(locale, "加载中…", "Loading…")
            : failed
              ? tr(locale, "重试更早", "Retry earlier")
              : tr(locale, `更早 · #${first} 之前`, `Earlier · from #${first}`)}
        </button>
      )}
    </>
  );

  return mode === "stream" ? (
    <SessionStreamView
      sessionId={sessionId}
      events={events}
      executions={executions}
      commands={commands}
      to={to}
      header={toggle}
    />
  ) : mode === "trace" ? (
    <RouteErrorBoundary resetKey={`trace:${sessionId}`} compact>
      <Suspense fallback={<div className="min-h-0 flex-1" />}>
        <TraceView
          events={events}
          executions={executions}
          commands={commands}
          to={to}
          header={toggle}
          sidePanelOpen={sidePanelOpen}
          onSpanOpen={onSpanOpen}
        />
      </Suspense>
    </RouteErrorBoundary>
  ) : (
    <EventList events={events} header={toggle} />
  );
}

function EventList({ events, header }: { events: TimelineEvent[]; header: ReactNode }) {
  const { locale } = useLocale();
  const scrollRef = useRef<HTMLDivElement>(null);
  const stickToBottom = useRef(true);
  const [following, setFollowing] = useState(true);
  const lastEventId = events.at(-1)?.event_id ?? null;

  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (el && stickToBottom.current) el.scrollTop = el.scrollHeight;
  }, [lastEventId, events.length]);

  return (
    <div className="relative flex min-h-0 flex-1 flex-col">
      <div className="flex min-h-11 shrink-0 flex-wrap items-center gap-2 px-4 py-1 sm:px-5">
        {header}
      </div>
      <div
        ref={scrollRef}
        onScroll={() => {
          const el = scrollRef.current;
          if (!el) return;
          const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < BOTTOM_SLACK_PX;
          stickToBottom.current = atBottom;
          if (atBottom !== following) setFollowing(atBottom);
        }}
        className="min-h-0 flex-1 overflow-y-auto"
      >
        <div
          className={cx(
            "sticky top-0 z-[1] hidden h-8 items-center gap-3 border-b border-surface-border " +
              "bg-page-canvas/95 px-4 text-micro font-medium uppercase tracking-[0.08em] " +
              "text-faint-foreground backdrop-blur md:grid sm:px-5",
            COLUMNS,
          )}
        >
          <span className="text-right">{tr(locale, "序号", "Seq")}</span>
          <span>{tr(locale, "时间", "Time")}</span>
          <span>{tr(locale, "来源", "Source")}</span>
          <span>{tr(locale, "事件", "Event")}</span>
          <span>{tr(locale, "详情", "Detail")}</span>
        </div>
        <ol className="pb-2">
          {events.map((event, index) => {
            const prev = events[index - 1];
            const newExec =
              event.execution_id !== null && event.execution_id !== (prev?.execution_id ?? null);
            const detail = pairs(event.detail);
            return (
              <Fragment key={event.event_id}>
                {newExec && (
                  <li
                    aria-hidden="true"
                    className="flex items-center gap-3 px-4 pt-4 pb-1.5 sm:px-5"
                  >
                    <span className="rounded bg-muted px-1.5 py-px font-mono text-micro text-muted-foreground">
                      {event.execution_id}
                    </span>
                    <span className="h-px flex-1 bg-surface-border" />
                  </li>
                )}
                <li
                  className={cx(
                    "grid grid-cols-[auto_minmax(0,1fr)] items-baseline gap-x-3 gap-y-0.5 border-b " +
                      "border-surface-border/60 px-4 py-2 transition-colors hover:bg-surface-hover sm:px-5 " +
                      "md:min-h-9 md:items-center md:py-1.5",
                    COLUMNS,
                  )}
                >
                  <span className="tnum hidden text-right font-mono text-micro text-faint-foreground md:block">
                    {event.session_seq}
                  </span>
                  <span className="tnum font-mono text-micro text-muted-foreground">
                    {clockTime(event.recorded_at_ms)}
                  </span>
                  <span className="hidden md:block">
                    <span className="rounded bg-muted px-1.5 py-px font-mono text-micro text-muted-foreground">
                      {event.source}
                    </span>
                  </span>
                  <span className="flex min-w-0 items-center gap-2">
                    <span
                      aria-hidden="true"
                      className={cx("size-1.5 shrink-0 rounded-full", eventTone(event.event_name))}
                    />
                    <span className="truncate text-label text-foreground" title={event.event_name}>
                      {event.event_name}
                    </span>
                    <span className="font-mono text-micro text-faint-foreground md:hidden">
                      {event.source}
                    </span>
                  </span>
                  <span
                    className="col-span-2 min-w-0 truncate font-mono text-micro md:col-span-1"
                    title={fullText(event.detail)}
                  >
                    {detail.length === 0 ? (
                      <span className="text-faint-foreground">—</span>
                    ) : (
                      detail.map(([k, v], at) => (
                        <span key={`${k}-${at}`} className="mr-3">
                          {k && <span className="text-faint-foreground">{k}=</span>}
                          <span className="text-foreground/75">{v}</span>
                        </span>
                      ))
                    )}
                  </span>
                </li>
              </Fragment>
            );
          })}
        </ol>
      </div>

      {!following && (
        <button
          type="button"
          onClick={() => {
            const el = scrollRef.current;
            if (!el) return;
            stickToBottom.current = true;
            setFollowing(true);
            el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
          }}
          className={[
            "absolute bottom-4 left-1/2 inline-flex h-7 -translate-x-1/2 items-center gap-1.5",
            "rounded-md border border-border-strong bg-surface-raised px-2.5 text-caption",
            "font-medium text-foreground shadow-[var(--floating-shadow)] hover:bg-surface-selected",
          ].join(" ")}
        >
          <ArrowDown size={12} />
          {tr(locale, "跳到最新", "Jump to latest")}
        </button>
      )}
    </div>
  );
}
