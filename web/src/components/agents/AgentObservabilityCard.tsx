import { Activity, ChevronDown, ChevronUp, Database } from "lucide-react";

import {
  describeFusedEvent,
  formatRssKib,
  type AgentEventsLoadState,
  type AgentEventsViewData,
  type EventsSyncState,
} from "../../agentRuntime.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, chip, cx, tr } from "../ui";
import { Badge } from "../ui/badge";

export interface AgentObservabilityCardProps {
  locale: Locale;
  isReadOnly: boolean;
  eventsState: AgentEventsLoadState;
  eventsData: AgentEventsViewData | null;
  visibleEventsSyncState: EventsSyncState;
  eventsSyncing: boolean;
  onSyncEventsLedger: () => void;
  onDismissEventsSyncState: () => void;
  observabilityTab: "events" | "procs";
  onObservabilityTabChange: (tab: "events" | "procs") => void;
  observabilityExpanded: boolean;
  onToggleObservabilityExpanded: () => void;
}

export function AgentObservabilityCard({
  locale,
  isReadOnly,
  eventsState,
  eventsData,
  visibleEventsSyncState,
  eventsSyncing,
  onSyncEventsLedger,
  onDismissEventsSyncState,
  observabilityTab,
  onObservabilityTabChange,
  observabilityExpanded,
  onToggleObservabilityExpanded,
}: AgentObservabilityCardProps) {
  return (
    <Card>
      <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5">
        <div className="flex flex-wrap items-center gap-2">
          <Activity size={14} className="text-muted-foreground" />
          <span className="text-caption font-semibold text-foreground">
            {tr(locale, "实时可观测流与进程树", "Live Observability & Process Tree")}
          </span>
          {eventsData && (
            <>
              <Badge
                tone={
                  eventsData.fidelity === "session_enriched"
                    ? "success"
                    : eventsData.fidelity === "control_only"
                      ? "info"
                      : "neutral"
                }
              >
                {eventsData.fidelity}
              </Badge>
              {eventsData.cursorResetCount > 0 && (
                <Badge
                  tone="warning"
                  title={
                    eventsData.lastCursorResetAtMs
                      ? `Last cursor_reset ${relativeTime(eventsData.lastCursorResetAtMs)}`
                      : undefined
                  }
                >
                  {tr(
                    locale,
                    `游标已重置 ×${eventsData.cursorResetCount}`,
                    `cursor_reset ×${eventsData.cursorResetCount}`,
                  )}
                </Badge>
              )}
            </>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          {!isReadOnly && (
            <button
              type="button"
              disabled={eventsSyncing}
              onClick={onSyncEventsLedger}
              title={tr(
                locale,
                "立即同步增量事件账本到 PostgreSQL（POST /events/sync）",
                "Sync incremental observability ledger to PostgreSQL (POST /events/sync)",
              )}
              className={cx(
                "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2 text-micro font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45",
                FOCUS_RING,
              )}
            >
              <Database size={12} />
              {eventsSyncing
                ? tr(locale, "同步中…", "Syncing…")
                : tr(locale, "同步账本", "Sync Ledger")}
            </button>
          )}
          <button
            type="button"
            onClick={() => onObservabilityTabChange("events")}
            className={cx(chip(observabilityTab === "events"), FOCUS_RING)}
          >
            {tr(locale, "活动流", "Events")} (
            {eventsData?.events.length ?? 0})
          </button>
          <button
            type="button"
            onClick={() => onObservabilityTabChange("procs")}
            className={cx(chip(observabilityTab === "procs"), FOCUS_RING)}
          >
            {tr(locale, "进程树", "Process Tree")} (
            {eventsData?.process_tree?.processes.length ?? 0})
          </button>
          <button
            type="button"
            onClick={onToggleObservabilityExpanded}
            aria-expanded={observabilityExpanded}
            className={cx(
              "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2 text-micro text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            {observabilityExpanded ? (
              <ChevronUp size={13} />
            ) : (
              <ChevronDown size={13} />
            )}
            {observabilityExpanded
              ? tr(locale, "收起", "Collapse")
              : tr(locale, "展开", "Expand")}
          </button>
        </div>
      </div>

      {visibleEventsSyncState.kind === "succeeded" && (
        <div
          role="status"
          className="flex flex-wrap items-center justify-between gap-2 border-t border-surface-border bg-ok-tint px-4 py-2 text-micro text-success"
        >
          <span>
            {tr(
              locale,
              `账本已同步 (${visibleEventsSyncState.summary.fidelity}): 接收 ${visibleEventsSyncState.summary.received} / 新增 ${visibleEventsSyncState.summary.inserted} / 去重 ${visibleEventsSyncState.summary.deduplicated} · latest_event_id=${visibleEventsSyncState.summary.latest_event_id ?? "—"}`,
              `Ledger synced (${visibleEventsSyncState.summary.fidelity}): received ${visibleEventsSyncState.summary.received} / inserted ${visibleEventsSyncState.summary.inserted} / deduped ${visibleEventsSyncState.summary.deduplicated} · latest_event_id=${visibleEventsSyncState.summary.latest_event_id ?? "—"}`,
            )}
          </span>
          <button
            type="button"
            onClick={onDismissEventsSyncState}
            className="underline hover:opacity-80"
          >
            {tr(locale, "关闭", "Dismiss")}
          </button>
        </div>
      )}

      {(visibleEventsSyncState.kind === "forbidden_readonly" ||
        visibleEventsSyncState.kind === "unauthorized" ||
        visibleEventsSyncState.kind === "failed") && (
        <div
          role="alert"
          className="flex items-center justify-between gap-2 border-t border-surface-border bg-fail-tint px-4 py-2 text-micro text-destructive"
        >
          <span className="break-words">{visibleEventsSyncState.message}</span>
          <button
            type="button"
            onClick={onDismissEventsSyncState}
            className="shrink-0 underline hover:opacity-80"
          >
            {tr(locale, "关闭", "Dismiss")}
          </button>
        </div>
      )}

      {observabilityExpanded && (
        <div className="border-t border-surface-border px-4 py-3 text-caption">
          {!eventsData ? (
            <div className="py-4 text-center text-faint-foreground">
              {eventsState.kind === "loading"
                ? tr(
                    locale,
                    "正在获取增量可观测事件流…",
                    "Loading incremental observability stream…",
                  )
                : eventsState.kind === "error"
                  ? eventsState.message
                  : tr(locale, "暂无可观测数据", "No observability data")}
            </div>
          ) : observabilityTab === "events" ? (
            <div className="space-y-2">
              <div className="flex flex-wrap items-center justify-between gap-2 font-mono text-micro text-faint-foreground">
                <div className="flex flex-wrap items-center gap-1.5">
                  <span>{tr(locale, "观测源", "Sources")}:</span>
                  {eventsData.summary.sources_observed.map((src) => (
                    <Badge key={src} tone="neutral">
                      {src}
                    </Badge>
                  ))}
                </div>
                <span>
                  latest_key:{" "}
                  {eventsData.latest_key ??
                    tr(locale, "无（仅屏幕）", "none (screen_only)")}
                  {eventsData.truncated ? " · truncated" : ""}
                </span>
              </div>

              {eventsData.events.length === 0 ? (
                <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
                  {tr(locale, "当前窗口暂无事件记录", "No events in current window")}
                </div>
              ) : (
                <ul className="max-h-72 space-y-1.5 overflow-y-auto pr-1">
                  {[...eventsData.events].reverse().map((ev) => {
                    const view = describeFusedEvent(ev, locale);
                    return (
                      <li
                        key={ev.canonical_key}
                        className="flex flex-wrap items-start gap-2 rounded-control bg-inset px-2.5 py-1.5"
                      >
                        <Badge tone={view.tone}>{view.badge}</Badge>
                        <div className="min-w-0 flex-1 space-y-0.5">
                          <div className="break-words text-foreground">
                            {view.text}
                          </div>
                          {view.detail && (
                            <div className="truncate font-mono text-micro text-faint-foreground">
                              {view.detail}
                            </div>
                          )}
                        </div>
                        <div className="flex shrink-0 items-center gap-1 font-mono text-micro text-faint-foreground">
                          {ev.origins.map((origin) => (
                            <span
                              key={origin}
                              className="rounded bg-surface px-1 py-px"
                            >
                              {origin === "native_session"
                                ? "session"
                                : origin === "herdr_pty"
                                  ? "pty"
                                  : "ctrl"}
                            </span>
                          ))}
                          {ev.timestamp_ms !== null && (
                            <span>{relativeTime(ev.timestamp_ms)}</span>
                          )}
                        </div>
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          ) : !eventsData.process_tree ? (
            <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
              {tr(
                locale,
                "暂无本地 /proc 进程树遥测（远端联邦终端或进程已退出）。",
                "No local /proc process tree available (remote federated terminal or exited process).",
              )}
            </div>
          ) : (
            <div className="space-y-2">
              <div className="flex flex-wrap items-center gap-3 font-mono text-micro text-muted-foreground">
                <span>leader PID {eventsData.process_tree.leader_pid}</span>
                <span>
                  {tr(locale, "进程数", "processes")}{" "}
                  {eventsData.process_tree.process_count} (
                  {tr(locale, "子进程", "children")}{" "}
                  {eventsData.process_tree.child_count})
                </span>
                <span>
                  VmRSS {formatRssKib(eventsData.process_tree.total_rss_kib)}
                </span>
                {eventsData.process_tree.active_leaf_command && (
                  <span className="truncate">
                    leaf: {eventsData.process_tree.active_leaf_command}
                  </span>
                )}
              </div>
              <div className="max-h-72 overflow-auto rounded-control border border-surface-border">
                <table className="w-full border-collapse text-left font-mono text-micro">
                  <thead className="sticky top-0 bg-surface text-faint-foreground">
                    <tr className="border-b border-surface-border">
                      <th className="px-2.5 py-1.5 font-medium">PID</th>
                      <th className="px-2.5 py-1.5 font-medium">PPID</th>
                      <th className="px-2.5 py-1.5 font-medium">State</th>
                      <th className="px-2.5 py-1.5 font-medium">VmRSS</th>
                      <th className="px-2.5 py-1.5 font-medium">comm</th>
                      <th className="px-2.5 py-1.5 font-medium">
                        {tr(locale, "命令行（已脱敏）", "Command (redacted)")}
                      </th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-surface-border/60 bg-inset/40">
                    {eventsData.process_tree.processes.map((proc) => (
                      <tr key={proc.pid}>
                        <td className="tnum px-2.5 py-1 text-foreground">
                          {proc.pid}
                        </td>
                        <td className="tnum px-2.5 py-1 text-muted-foreground">
                          {proc.ppid}
                        </td>
                        <td className="px-2.5 py-1 text-muted-foreground">
                          {proc.state}
                        </td>
                        <td className="tnum px-2.5 py-1 text-muted-foreground">
                          {formatRssKib(proc.rss_kib)}
                        </td>
                        <td className="px-2.5 py-1 text-foreground">
                          {proc.comm}
                        </td>
                        <td
                          className="max-w-sm truncate px-2.5 py-1 text-faint-foreground"
                          title={proc.command}
                        >
                          {proc.command}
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
