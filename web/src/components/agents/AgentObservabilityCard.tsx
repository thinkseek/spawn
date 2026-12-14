import { Activity, ChevronDown, Cpu, Wrench } from "lucide-react";
import { useState } from "react";
import {
  formatRssKib,
  formatTokenCount,
  type AgentEventsLoadState,
  type AgentEventsViewData,
  type DiscoveredTerminal,
} from "../../agentRuntime.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, FilterChips, NoticeBanner, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import { FusedEventsList } from "./terminalPrimitives";

export interface AgentObservabilityCardProps {
  locale: Locale;
  eventsState: AgentEventsLoadState;
  eventsData: AgentEventsViewData | null;
  telemetry: DiscoveredTerminal["telemetry"] | null;
  defaultExpanded: boolean;
}

export function AgentObservabilityCard(p: AgentObservabilityCardProps) {
  const { locale, eventsState, eventsData, telemetry, defaultExpanded } = p;
  const [tab, setTab] = useState<"events" | "procs">("events");
  const [expandedOverride, setExpandedOverride] = useState<boolean | null>(null);
  const expanded = expandedOverride ?? defaultExpanded;
  const t = (zh: string, en: string) => tr(locale, zh, en);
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
        onClick={() => setExpandedOverride(!expanded)}
        aria-expanded={expanded}
        className={cx(
          "flex w-full min-w-0 items-center gap-2 px-4 py-2.5 text-left text-caption hover:bg-surface-hover",
          FOCUS_RING,
        )}
      >
        <Activity size={14} className="shrink-0 text-muted-foreground" />
        <span className="shrink-0 font-semibold text-foreground">{t("活动", "Activity")}</span>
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
              T{summary.turn_count} · {t("工具", "tools")} {summary.tool_call_count}
              {summary.tool_error_count > 0 && (
                <span className="text-destructive">
                  {" "}
                  ({summary.tool_error_count} {t("错", "err")})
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
          className={cx(
            "shrink-0 text-muted-foreground transition-transform",
            expanded && "rotate-180",
          )}
        />
      </button>

      {expanded && (
        <div className="space-y-2 border-t border-surface-border px-4 py-3 text-caption">
          <div className="flex flex-wrap items-center gap-1.5">
            <FilterChips
              label={t("活动视图", "Activity view")}
              value={tab}
              onChange={setTab}
              options={[
                { id: "events", label: `${t("活动流", "Events")} (${eventsData?.events.length ?? 0})` },
                { id: "procs", label: `${t("进程树", "Processes")} (${tree?.processes.length ?? 0})` },
              ]}
            />
            {usage?.last_model && (
              <span className="ml-auto truncate font-mono text-micro text-faint-foreground">
                {usage.last_model}
                {usage.cache_read_tokens > 0
                  ? ` · ${formatTokenCount(usage.cache_read_tokens)} ${t("缓存", "cached")}`
                  : ""}
              </span>
            )}
          </div>

          {summary?.last_error && (
            <NoticeBanner tone="fail" className="border-0 py-1.5 font-mono text-micro">
              <span className="block truncate">
                {t("最近错误", "Last error")}: {summary.last_error}
              </span>
            </NoticeBanner>
          )}
          {eventsState.kind === "error" && eventsData && (
            <div className="truncate font-mono text-micro text-warning">{eventsState.message}</div>
          )}

          {!eventsData ? (
            <div className="py-4 text-center text-faint-foreground">
              {eventsState.kind === "loading"
                ? t("正在获取活动…", "Loading activity…")
                : eventsState.kind === "error"
                  ? eventsState.message
                  : t("暂无活动数据", "No activity data")}
            </div>
          ) : tab === "events" ? (
            eventsData.events.length === 0 ? (
              <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
                {t("暂无事件", "No events yet")}
              </div>
            ) : (
              <FusedEventsList
                events={eventsData.events}
                locale={locale}
                className="max-h-72 overflow-y-auto pr-1"
              />
            )
          ) : !tree ? (
            <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
              {t(
                "没有本机进程树（远端终端或进程已退出）。",
                "No local process tree (remote terminal, or the process exited).",
              )}
            </div>
          ) : (
            <div className="space-y-2">
              <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 font-mono text-micro text-muted-foreground">
                <span>PID {tree.leader_pid}</span>
                <span>
                  {t("进程", "processes")} {tree.process_count} · {t("子进程", "children")}{" "}
                  {tree.child_count}
                </span>
                <span>RSS {formatRssKib(tree.total_rss_kib)}</span>
              </div>
              <div className="max-h-72 overflow-auto rounded-control border border-surface-border">
                <table className="w-full border-collapse text-left font-mono text-micro">
                  <thead className="sticky top-0 bg-surface text-faint-foreground">
                    <tr className="border-b border-surface-border">
                      {[
                        "PID",
                        t("父", "Parent"),
                        t("状态", "State"),
                        "RSS",
                        t("命令（已脱敏）", "Command (redacted)"),
                      ].map((h) => (
                        <th key={h} className="px-2.5 py-1.5 font-medium">
                          {h}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-surface-border/60 bg-inset/40">
                    {tree.processes.map((proc) => (
                      <tr key={proc.pid}>
                        <td className="tnum px-2.5 py-1 text-foreground">{proc.pid}</td>
                        <td className="tnum px-2.5 py-1 text-muted-foreground">{proc.ppid}</td>
                        <td className="px-2.5 py-1 text-muted-foreground">{proc.state}</td>
                        <td className="tnum px-2.5 py-1 text-muted-foreground">
                          {formatRssKib(proc.rss_kib)}
                        </td>
                        <td
                          className="max-w-sm truncate px-2.5 py-1 text-faint-foreground"
                          title={proc.command}
                        >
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
