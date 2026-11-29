import { Activity, ChevronDown, Cpu, Wrench } from "lucide-react";

import {
  describeFusedEvent,
  formatRssKib,
  formatTokenCount,
  type AgentEventsLoadState,
  type AgentEventsViewData,
  type DiscoveredTerminal,
} from "../../agentRuntime.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, chip, cx, tr } from "../ui";
import { Badge } from "../ui/badge";

export type ObservabilityTab = "events" | "procs";

export interface AgentObservabilityCardProps {
  locale: Locale;
  eventsState: AgentEventsLoadState;
  eventsData: AgentEventsViewData | null;
  /** The discovery list's telemetry, for before the first events answer. */
  telemetry: DiscoveredTerminal["telemetry"] | null;
  tab: ObservabilityTab;
  onTabChange: (tab: ObservabilityTab) => void;
  expanded: boolean;
  onToggleExpanded: () => void;
}

/** The agent's activity and process tree: one summary line, details on demand. */
export function AgentObservabilityCard({
  locale,
  eventsState,
  eventsData,
  telemetry,
  tab,
  onTabChange,
  expanded,
  onToggleExpanded,
}: AgentObservabilityCardProps) {
  const tree = eventsData?.process_tree ?? null;
  const rssKib = tree?.total_rss_kib ?? telemetry?.total_rss_kib ?? null;
  const childCount = tree?.child_count ?? telemetry?.child_count ?? null;
  const leafCommand = tree?.active_leaf_command ?? telemetry?.active_command ?? null;
  const summary = eventsData?.summary ?? null;
  const inFlight = summary?.in_flight_tools ?? [];
  const usage = summary?.usage_totals ?? null;
  const lastEventMs =
    eventsData?.events.reduce<number | null>(
      (latest, ev) =>
        ev.timestamp_ms !== null && (latest === null || ev.timestamp_ms > latest)
          ? ev.timestamp_ms
          : latest,
      null,
    ) ?? null;

  return (
    <Card>
      <button
        type="button"
        onClick={onToggleExpanded}
        aria-expanded={expanded}
        className={cx(
          "flex w-full min-w-0 items-center gap-2 px-4 py-2.5 text-left text-caption hover:bg-surface-hover",
          FOCUS_RING,
        )}
      >
        <Activity size={14} className="shrink-0 text-muted-foreground" />
        <span className="shrink-0 font-semibold text-foreground">
          {tr(locale, "活动", "Activity")}
        </span>
        <span className="flex min-w-0 flex-1 items-center gap-2 overflow-hidden font-mono text-micro text-muted-foreground">
          {inFlight.length > 0 ? (
            <Badge tone="info" dot live icon={<Wrench size={10} />} className="min-w-0 shrink">
              <span className="truncate">
                {inFlight[0].tool_name}
                {inFlight.length > 1 ? ` +${inFlight.length - 1}` : ""}
              </span>
            </Badge>
          ) : leafCommand ? (
            <span className="min-w-0 truncate">{leafCommand}</span>
          ) : null}
          {rssKib !== null && (
            <span className="inline-flex shrink-0 items-center gap-1">
              <Cpu size={11} className="text-faint-foreground" />
              {formatRssKib(rssKib)}
              {childCount !== null && childCount > 0 ? ` · +${childCount}` : ""}
            </span>
          )}
          {summary && (
            <span className="tnum hidden shrink-0 sm:inline">
              T{summary.turn_count} · {tr(locale, "工具", "tools")} {summary.tool_call_count}
              {summary.tool_error_count > 0 && (
                <span className="text-destructive">
                  {" "}
                  ({summary.tool_error_count} {tr(locale, "错", "err")})
                </span>
              )}
            </span>
          )}
          {usage && (
            <span className="tnum hidden shrink-0 md:inline">
              {formatTokenCount(usage.input_tokens)}/{formatTokenCount(usage.output_tokens)} tok
            </span>
          )}
          {lastEventMs !== null && (
            <span className="hidden shrink-0 lg:inline">{relativeTime(lastEventMs, locale)}</span>
          )}
        </span>
        <ChevronDown
          size={14}
          aria-hidden="true"
          className={cx("shrink-0 text-muted-foreground transition-transform", expanded && "rotate-180")}
        />
      </button>

      {expanded && (
        <div className="space-y-2 border-t border-surface-border px-4 py-3 text-caption">
          <div className="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              onClick={() => onTabChange("events")}
              className={cx(chip(tab === "events"), FOCUS_RING)}
            >
              {tr(locale, "活动流", "Events")} ({eventsData?.events.length ?? 0})
            </button>
            <button
              type="button"
              onClick={() => onTabChange("procs")}
              className={cx(chip(tab === "procs"), FOCUS_RING)}
            >
              {tr(locale, "进程树", "Processes")} ({tree?.processes.length ?? 0})
            </button>
            {usage?.last_model && (
              <span className="ml-auto truncate font-mono text-micro text-faint-foreground">
                {usage.last_model}
                {usage.cache_read_tokens > 0
                  ? ` · ${formatTokenCount(usage.cache_read_tokens)} ${tr(locale, "缓存", "cached")}`
                  : ""}
              </span>
            )}
          </div>

          {summary?.last_error && (
            <div className="truncate rounded-control bg-fail-tint px-2.5 py-1.5 font-mono text-micro text-destructive">
              {tr(locale, "最近错误", "Last error")}: {summary.last_error}
            </div>
          )}
          {eventsState.kind === "error" && eventsData && (
            <div className="truncate font-mono text-micro text-warning">{eventsState.message}</div>
          )}

          {!eventsData ? (
            <div className="py-4 text-center text-faint-foreground">
              {eventsState.kind === "loading"
                ? tr(locale, "正在获取活动…", "Loading activity…")
                : eventsState.kind === "error"
                  ? eventsState.message
                  : tr(locale, "暂无活动数据", "No activity data")}
            </div>
          ) : tab === "events" ? (
            eventsData.events.length === 0 ? (
              <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
                {tr(locale, "暂无事件", "No events yet")}
              </div>
            ) : (
              <ul className="max-h-72 space-y-1.5 overflow-y-auto pr-1">
                {[...eventsData.events].reverse().map((ev) => {
                  const view = describeFusedEvent(ev, locale);
                  return (
                    <li
                      key={ev.canonical_key}
                      className="flex min-w-0 items-start gap-2 rounded-control bg-inset px-2.5 py-1.5"
                    >
                      <Badge tone={view.tone} className="shrink-0">
                        {view.badge}
                      </Badge>
                      <div className="min-w-0 flex-1 space-y-0.5">
                        <div className="break-words text-foreground">{view.text}</div>
                        {view.detail && (
                          <div className="truncate font-mono text-micro text-faint-foreground">
                            {view.detail}
                          </div>
                        )}
                      </div>
                      {ev.timestamp_ms !== null && (
                        <span className="shrink-0 font-mono text-micro text-faint-foreground">
                          {relativeTime(ev.timestamp_ms, locale)}
                        </span>
                      )}
                    </li>
                  );
                })}
              </ul>
            )
          ) : !tree ? (
            <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
              {tr(
                locale,
                "没有本机进程树（远端终端或进程已退出）。",
                "No local process tree (remote terminal, or the process exited).",
              )}
            </div>
          ) : (
            <div className="space-y-2">
              <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 font-mono text-micro text-muted-foreground">
                <span>PID {tree.leader_pid}</span>
                <span>
                  {tr(locale, "进程", "processes")} {tree.process_count} · {tr(locale, "子进程", "children")}{" "}
                  {tree.child_count}
                </span>
                <span>RSS {formatRssKib(tree.total_rss_kib)}</span>
              </div>
              <div className="max-h-72 overflow-auto rounded-control border border-surface-border">
                <table className="w-full border-collapse text-left font-mono text-micro">
                  <thead className="sticky top-0 bg-surface text-faint-foreground">
                    <tr className="border-b border-surface-border">
                      <th className="px-2.5 py-1.5 font-medium">PID</th>
                      <th className="px-2.5 py-1.5 font-medium">{tr(locale, "父", "Parent")}</th>
                      <th className="px-2.5 py-1.5 font-medium">{tr(locale, "状态", "State")}</th>
                      <th className="px-2.5 py-1.5 font-medium">RSS</th>
                      <th className="px-2.5 py-1.5 font-medium">{tr(locale, "命令（已脱敏）", "Command (redacted)")}</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-surface-border/60 bg-inset/40">
                    {tree.processes.map((proc) => (
                      <tr key={proc.pid}>
                        <td className="tnum px-2.5 py-1 text-foreground">{proc.pid}</td>
                        <td className="tnum px-2.5 py-1 text-muted-foreground">{proc.ppid}</td>
                        <td className="px-2.5 py-1 text-muted-foreground">{proc.state}</td>
                        <td className="tnum px-2.5 py-1 text-muted-foreground">{formatRssKib(proc.rss_kib)}</td>
                        <td className="max-w-sm truncate px-2.5 py-1 text-faint-foreground" title={proc.command}>
                          <span className="text-foreground">{proc.comm}</span> {proc.command}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          )}
        </div>
      )}
    </Card>
  );
}
