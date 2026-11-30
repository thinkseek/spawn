import { useState } from "react";
import type { ReactNode } from "react";
import {
  Activity,
  ArrowRight,
  Bot,
  CheckCircle2,
  CircleAlert,
  MessageSquareText,
  Server,
  ShieldAlert,
  Target,
} from "lucide-react";

import { relativeTime } from "../../format";
import type {
  AgentsNow,
  MissionProgressRow,
  MissionProgressSummary,
  NoteRow,
  NotesShown,
  SystemStatusModel,
} from "../../home";
import { conflictText, taskLabelText } from "../../home";
import { tr } from "../../i18n";
import { HomeCard } from "../aui/HomeCard";
import { Badge, Button } from "../aui/kit";
import { PixelGridLoader, ToolChip } from "../BeautifulPrimitives";
import { FOCUS_RING, FOCUS_RING_INSET, cx, sinceText, useLocale } from "../ui";

const GIB = 1024 ** 3;

function formatGiB(bytes: number): string {
  const gib = bytes / GIB;
  return `${gib.toFixed(gib < 10 ? 1 : 0)} GiB`;
}

const TILE =
  "block rounded-control border border-surface-border/70 bg-inset px-3 py-2.5 text-left transition-colors hover:bg-surface-hover";

function TileHead({ icon, label }: { icon: ReactNode; label: string }) {
  return (
    <div className="flex items-center gap-1.5 text-micro text-faint-foreground">
      {icon}
      <span className="truncate">{label}</span>
      <ArrowRight size={11} className="ml-auto shrink-0 text-faint-foreground" aria-hidden="true" />
    </div>
  );
}

/**
 * The top of Home: overall health, then four tiles that each open the page
 * that answers them (nodes and resources: Hardware; always-on and agents:
 * Agents; tasks: Missions). Resources stay one quiet chip while healthy and
 * turn into a warning when memory or a disk runs low.
 */
export function SystemStatusHero({
  status,
  missionProgress,
  onShowMissions,
  onShowAgents,
}: {
  status: SystemStatusModel;
  missionProgress: MissionProgressSummary;
  onShowMissions: () => void;
  onShowAgents: () => void;
}) {
  const { locale } = useLocale();
  const toneMeta =
    status.tone === "degraded"
      ? {
          pill: "bg-fail-tint text-destructive",
          icon: <ShieldAlert size={14} className="shrink-0 text-destructive" />,
          label: tr(locale, "运行受阻", "Degraded"),
        }
      : status.tone === "attention"
        ? {
            pill: "bg-wait-tint text-warning",
            icon: <CircleAlert size={14} className="shrink-0 text-warning" />,
            label: tr(locale, "需要关注", "Attention"),
          }
        : {
            pill: "bg-ok-tint text-success",
            icon: <CheckCircle2 size={14} className="shrink-0 text-success" />,
            label: tr(locale, "运行正常", "Healthy"),
          };

  const diskLow = status.diskLowCount > 0;
  const resourcesLow = status.memoryLow || diskLow;
  const hasResources = status.memoryAvailBytes !== null || status.tightestDiskFreeBytes !== null;
  const alwaysOnDown = status.alwaysOnTotal > 0 && status.alwaysOnUp < status.alwaysOnTotal;
  const nodesDown = status.nodesTotal > 0 && status.nodesOnline < status.nodesTotal;

  return (
    <section
      aria-label={tr(locale, "系统状态总览", "System status overview")}
      className="rounded-card border border-surface-border bg-surface p-4 shadow-card sm:p-5"
    >
      <div className="flex flex-wrap items-center gap-2.5 border-b border-surface-border pb-3">
        <div className="flex min-w-0 items-center gap-2">
          <Activity size={15} className="shrink-0 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-body font-semibold text-foreground">{tr(locale, "系统状态", "System Status")}</h2>
          <span
            className={cx("inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro font-semibold", toneMeta.pill)}
          >
            {toneMeta.icon}
            {toneMeta.label}
          </span>
        </div>

        {hasResources && (
          <div className="ml-auto flex min-w-0 flex-wrap items-center gap-1.5 text-micro">
            {resourcesLow ? (
              <>
                {status.memoryLow && status.memoryAvailBytes !== null && (
                  <a href="#/hardware" className={cx("tnum rounded-chip bg-wait-tint px-2 py-0.5 font-medium text-warning hover:underline", FOCUS_RING)}>
                    {tr(locale, `内存不足 · 剩 ${formatGiB(status.memoryAvailBytes)}`, `Low memory · ${formatGiB(status.memoryAvailBytes)} free`)}
                  </a>
                )}
                {diskLow && status.tightestDiskFreeBytes !== null && (
                  <a href="#/hardware" className={cx("tnum rounded-chip bg-wait-tint px-2 py-0.5 font-medium text-warning hover:underline", FOCUS_RING)}>
                    {tr(locale, `磁盘不足 · 剩 ${formatGiB(status.tightestDiskFreeBytes)}`, `Low disk · ${formatGiB(status.tightestDiskFreeBytes)} free`)}
                  </a>
                )}
              </>
            ) : (
              <a
                href="#/hardware"
                title={tr(locale, "查看硬件与资源", "Open Hardware")}
                className={cx("tnum rounded-chip bg-inset px-2 py-0.5 text-muted-foreground hover:text-foreground", FOCUS_RING)}
              >
                {[
                  status.memoryAvailBytes !== null
                    ? tr(locale, `内存 ${formatGiB(status.memoryAvailBytes)}`, `Mem ${formatGiB(status.memoryAvailBytes)}`)
                    : null,
                  status.tightestDiskFreeBytes !== null
                    ? tr(locale, `磁盘 ${formatGiB(status.tightestDiskFreeBytes)}`, `Disk ${formatGiB(status.tightestDiskFreeBytes)}`)
                    : null,
                ]
                  .filter(Boolean)
                  .join(" · ")}
              </a>
            )}
          </div>
        )}
      </div>

      <div className="mt-3.5 grid grid-cols-2 gap-2.5 lg:grid-cols-4">
        <a href="#/hardware" className={cx(TILE, FOCUS_RING_INSET)}>
          <TileHead icon={<Server size={12} aria-hidden="true" />} label={tr(locale, "节点", "Nodes")} />
          <div className={cx("tnum mt-1 text-title-sm font-semibold", nodesDown ? "text-warning" : "text-foreground")}>
            {status.nodesTotal > 0 ? `${status.nodesOnline}/${status.nodesTotal}` : "1"}
          </div>
          <p className="mt-0.5 truncate text-micro text-muted-foreground">
            {status.nodesTotal === 0
              ? tr(locale, "单机控制面", "Single host")
              : nodesDown
                ? tr(locale, `${status.nodesTotal - status.nodesOnline} 台离线`, `${status.nodesTotal - status.nodesOnline} offline`)
                : tr(locale, "全部在线", "All online")}
          </p>
        </a>

        <button type="button" onClick={onShowAgents} className={cx(TILE, FOCUS_RING_INSET)}>
          <TileHead icon={<CheckCircle2 size={12} aria-hidden="true" />} label={tr(locale, "常驻进程", "Always-On")} />
          <div
            className={cx(
              "tnum mt-1 text-title-sm font-semibold",
              status.alwaysOnTotal === 0 ? "text-foreground" : alwaysOnDown ? "text-warning" : "text-success",
            )}
          >
            {status.alwaysOnUp}/{status.alwaysOnTotal}
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            {alwaysOnDown
              ? tr(
                  locale,
                  `${status.alwaysOnTotal - status.alwaysOnUp} 个未运行`,
                  `${status.alwaysOnTotal - status.alwaysOnUp} not running`,
                )
              : status.restarts24h > 0
                ? tr(locale, `24h 自动重启 ${status.restarts24h} 次`, `${status.restarts24h} restarts in 24h`)
                : tr(locale, "全部在线", "All up")}
          </p>
        </button>

        <button type="button" onClick={onShowAgents} className={cx(TILE, FOCUS_RING_INSET)}>
          <TileHead icon={<Bot size={12} aria-hidden="true" />} label={tr(locale, "活跃 Agents", "Active Agents")} />
          <div className="tnum mt-1 flex items-baseline gap-1.5">
            <span className="text-title-sm font-semibold text-foreground">{status.workingCount}</span>
            <span className="text-caption text-muted-foreground">{tr(locale, "运行中", "working")}</span>
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            {tr(
              locale,
              `在线 ${status.agentsLive} · 空闲 ${status.idleCount}`,
              `${status.agentsLive} live · ${status.idleCount} idle`,
            )}
            {status.needsOwnerCount > 0 && (
              <span className="ml-1 font-medium text-warning">
                · {tr(locale, `等你处理 ${status.needsOwnerCount}`, `${status.needsOwnerCount} need you`)}
              </span>
            )}
            {status.unreachableCount > 0 && (
              <span className="ml-1 font-medium text-warning">
                · {tr(locale, `失联 ${status.unreachableCount}`, `${status.unreachableCount} unreachable`)}
              </span>
            )}
          </p>
        </button>

        <button type="button" onClick={onShowMissions} className={cx(TILE, FOCUS_RING_INSET)}>
          <TileHead icon={<Target size={12} aria-hidden="true" />} label={tr(locale, "任务推进", "Tasks")} />
          <div className="tnum mt-1 flex items-baseline gap-1.5">
            <span className="text-title-sm font-semibold text-foreground">{missionProgress.inFlightTasks}</span>
            <span className="text-caption text-muted-foreground">{tr(locale, "进行中", "in flight")}</span>
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            <span className={missionProgress.landedToday > 0 ? "text-success" : undefined}>
              {tr(locale, `今日落地 ${missionProgress.landedToday}`, `${missionProgress.landedToday} landed today`)}
            </span>
            {status.haltedMissions > 0 && (
              <span className="ml-1 font-medium text-destructive">
                · {tr(locale, `${status.haltedMissions} 个任务阻断`, `${status.haltedMissions} halted`)}
              </span>
            )}
          </p>
        </button>
      </div>
    </section>
  );
}

const PROGRESS_BADGE: Record<
  MissionProgressRow["status"],
  { tone: "info" | "danger" | "neutral"; zh: string; en: string }
> = {
  active: { tone: "info", zh: "进行中", en: "Active" },
  halted: { tone: "danger", zh: "已阻断", en: "Halted" },
  paused: { tone: "neutral", zh: "已暂停", en: "Paused" },
  idle: { tone: "neutral", zh: "待命", en: "Idle" },
};

/**
 * Main centerpiece card on Home: shows every active/open mission with
 * completion bar, completed/total ratio, landed today, and active tasks.
 * Missions have no page of their own yet, so a row opens the Missions list.
 */
export function MissionCompletionCard({
  model,
  onShowMissions,
}: {
  model: MissionProgressSummary;
  onShowMissions: () => void;
}) {
  const { locale } = useLocale();
  const visibleRows = model.rows.filter(
    (row) => row.status === "active" || row.status === "halted" || row.totalTasks > 0,
  );
  const quietIdle = model.rows.filter(
    (row) => row.status !== "active" && row.status !== "halted" && row.totalTasks === 0,
  );

  return (
    <HomeCard
      icon={<Target size={14} />}
      title={tr(locale, "任务完成度", "Mission Completion")}
      meta={
        <Button
          variant="ghost"
          size="sm"
          onClick={onShowMissions}
          iconRight={<ArrowRight size={12} aria-hidden="true" />}
        >
          {tr(locale, "查看全部", "All")}
        </Button>
      }
    >
      {visibleRows.length === 0 ? (
        <div className="space-y-1">
          <p className="text-caption text-muted-foreground">
            {tr(locale, "当前没有进行中的任务。", "No active missions with tasks right now.")}
          </p>
          {model.closedMissions > 0 && (
            <p className="text-micro text-faint-foreground">
              {tr(locale, `另有 ${model.closedMissions} 个已关闭任务。`, `${model.closedMissions} closed missions.`)}
            </p>
          )}
        </div>
      ) : (
        <ul className="divide-y divide-surface-border">
          {visibleRows.map((row) => {
            const pct = row.completionPct ?? 0;
            const meta = PROGRESS_BADGE[row.status];
            const shownTasks = row.inFlight.slice(0, 4);
            const hiddenCount = Math.max(0, row.inFlight.length - shownTasks.length);
            return (
              <li key={row.id ?? row.name} className="py-3 first:pt-0 last:pb-0">
                <button
                  type="button"
                  onClick={onShowMissions}
                  title={tr(locale, "在任务页查看", "Open in Missions")}
                  className={cx(
                    "-mx-2 block w-[calc(100%+1rem)] rounded-control px-2 py-1.5 text-left hover:bg-surface-hover",
                    FOCUS_RING_INSET,
                  )}
                >
                  <div className="flex min-w-0 flex-wrap items-center gap-2">
                    {row.id !== null && (
                      <span className="tnum shrink-0 text-caption text-faint-foreground">#{row.id}</span>
                    )}
                    <span className="min-w-0 truncate text-label font-semibold text-foreground">
                      {row.name}
                    </span>
                    <Badge tone={meta.tone}>{tr(locale, meta.zh, meta.en)}</Badge>
                    <div className="ml-auto flex shrink-0 items-baseline gap-2.5">
                      {row.landedToday > 0 && (
                        <span className="tnum text-micro text-success">
                          {tr(locale, `今日 +${row.landedToday}`, `+${row.landedToday} today`)}
                        </span>
                      )}
                      <span className="tnum text-caption font-semibold text-foreground">
                        {row.completionPct !== null ? `${row.completionPct}%` : "—"}
                        <span className="ml-1 font-normal text-muted-foreground">
                          ({row.completedTasks}/{row.totalTasks})
                        </span>
                      </span>
                    </div>
                  </div>

                  <div className="mt-2 h-2 w-full overflow-hidden rounded-full bg-inset">
                    <div
                      className={cx(
                        "h-full rounded-full transition-[width] duration-300",
                        row.status === "halted"
                          ? "bg-destructive"
                          : pct === 100
                            ? "bg-success"
                            : "bg-info",
                      )}
                      style={{ width: `${pct}%` }}
                    />
                  </div>

                  {row.haltedReason && (
                    <p className="mt-1.5 truncate text-caption text-destructive">
                      {row.haltedReason}
                    </p>
                  )}

                  {shownTasks.length > 0 && (
                    <ul className="mt-2 space-y-1">
                      {shownTasks.map((task) => {
                        const conflict = conflictText(task.conflicts, task.earlierConflicts, locale);
                        return (
                        <li key={task.task_id ?? task.title} className="flex min-w-0 items-baseline gap-2 text-caption">
                          <span className="tnum shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline">
                            {task.task_id !== null ? `T${task.task_id}` : "T?"}
                          </span>
                          <span className="min-w-0 flex-1 truncate text-foreground">
                            {task.title ?? tr(locale, "未命名任务", "untitled")}
                          </span>
                          {conflict && (
                            <span className="min-w-0 max-w-[45%] truncate font-medium text-warning" title={conflict}>{conflict}</span>
                          )}
                          <span className="tnum shrink-0 text-muted-foreground">
                            {taskLabelText(task.state, locale)}
                            {task.since_ms !== null && ` ${sinceText(task.since_ms, locale)}`}
                          </span>
                        </li>
                        );
                      })}
                      {hiddenCount > 0 && (
                        <li className="tnum text-micro text-faint-foreground">
                          {tr(locale, `还有 ${hiddenCount} 项进行中任务…`, `+${hiddenCount} more in flight…`)}
                        </li>
                      )}
                    </ul>
                  )}
                </button>
              </li>
            );
          })}
        </ul>
      )}
      {(quietIdle.length > 0 || model.closedMissions > 0) && visibleRows.length > 0 && (
        <p className="border-t border-surface-border pt-2 text-caption text-faint-foreground">
          {quietIdle.length > 0 &&
            tr(
              locale,
              `待命：${quietIdle.map((r) => (r.id !== null ? `#${r.id} ${r.name}` : r.name)).join("、")}`,
              `Idle: ${quietIdle.map((r) => (r.id !== null ? `#${r.id} ${r.name}` : r.name)).join(", ")}`,
            )}
          {quietIdle.length > 0 && model.closedMissions > 0 && " · "}
          {model.closedMissions > 0 &&
            tr(locale, `${model.closedMissions} 个已结束`, `${model.closedMissions} closed`)}
        </p>
      )}
    </HomeCard>
  );
}

/** Who works now and on what; idle agents fold into one line. With no live
 * agent at all the hero's 0 says it, so the card is not drawn. */
export function AgentsNowCard({ model, onOpenAgent }: { model: AgentsNow; onOpenAgent: (session: string) => void }) {
  const { locale } = useLocale();
  if (model.working.length === 0 && model.idle.length === 0 && model.unreachable.length === 0) return null;
  return (
    <HomeCard
      icon={<Bot size={14} />}
      title={tr(locale, "运行中的 Agents", "Working now")}
      meta={<Badge tone="neutral" count={model.working.length} />}
    >
      {model.working.length > 0 && (
        <ul className="divide-y divide-surface-border">
          {model.working.map((agent) => (
            <li key={agent.session_id}>
              <button
                type="button"
                onClick={() => onOpenAgent(agent.session_id)}
                className={cx(
                  "-mx-2 grid w-[calc(100%+1rem)] grid-cols-1 items-baseline gap-x-3 rounded-control px-2 py-2 text-left hover:bg-surface-hover sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)_minmax(0,16rem)]",
                  FOCUS_RING_INSET,
                )}
              >
                <span className="inline-flex min-w-0 items-center gap-2">
                  <PixelGridLoader tone="success" size="xs" />
                  <span className="truncate text-label font-medium text-foreground">{agent.name}</span>
                </span>
                <span className="truncate text-caption text-muted-foreground" title={agent.task ?? undefined}>
                  {agent.task ?? tr(locale, "未绑定任务", "No task")}
                </span>
                <span className="tnum flex min-w-0 items-center gap-1.5 text-caption text-foreground sm:justify-end">
                  <ToolChip label={agent.doing} tone="active" />
                  {agent.since_ms !== null && (
                    <span className="shrink-0 text-faint-foreground">{sinceText(agent.since_ms, locale)}</span>
                  )}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {model.idle.length > 0 && (
        <p
          className={cx(
            "text-caption text-faint-foreground",
            model.working.length > 0 && "border-t border-surface-border pt-2",
          )}
        >
          {tr(locale, "空闲：", "Idle: ")}
          {model.idle.map((agent, index) => (
            <span key={agent.session_id}>
              {index > 0 && tr(locale, "、", ", ")}
              <button
                type="button"
                onClick={() => onOpenAgent(agent.session_id)}
                className={cx("rounded-chip text-muted-foreground hover:text-foreground hover:underline", FOCUS_RING)}
              >
                {agent.name}
              </button>
              {agent.since_ms !== null && ` ${sinceText(agent.since_ms, locale)}`}
            </span>
          ))}
        </p>
      )}
      {model.unreachable.length > 0 && (
        <p
          className={cx(
            "text-caption text-warning",
            (model.working.length > 0 || model.idle.length > 0) && "border-t border-surface-border pt-2",
          )}
          title={tr(
            locale,
            "没有 Bridge 在看它们：工厂循环停了，或主机断了。它们的引擎是否还在运行无从得知。",
            "No Bridge watches them: the factory loop is down or their host is cut off. Nothing can tell whether their engines still run.",
          )}
        >
          {tr(locale, "失联：", "Unreachable: ")}
          {model.unreachable.map((agent, index) => (
            <span key={agent.session_id}>
              {index > 0 && tr(locale, "、", ", ")}
              <button
                type="button"
                onClick={() => onOpenAgent(agent.session_id)}
                className={cx("rounded-chip hover:underline", FOCUS_RING)}
              >
                {agent.name}
              </button>
              {agent.since_ms !== null && ` ${sinceText(agent.since_ms, locale)}`}
            </span>
          ))}
        </p>
      )}
    </HomeCard>
  );
}

/** The supervisor's newest lines for the owner, shown only while there are
 * fresh ones (last 6 h, not settled); the full list on demand. */
export function SupervisorNotes({ model, all }: { model: NotesShown; all: NoteRow[] }) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  if (model.shown.length === 0) return null;
  const shown = open ? all : model.shown;
  const others = model.more + model.earlier + model.settled;
  return (
    <HomeCard
      icon={<MessageSquareText size={14} />}
      title={tr(locale, "主控留言", "From Master")}
      meta={
        others > 0 && (
          <Button variant="ghost" size="sm" onClick={() => setOpen((value) => !value)} aria-expanded={open}>
            {open ? tr(locale, "仅看最新", "Latest only") : tr(locale, `全部 ${all.length} 条`, `All ${all.length}`)}
          </Button>
        )
      }
    >
      <ul className="divide-y divide-surface-border">
        {shown.map((note, index) => {
          const row = open ? (note as NoteRow) : null;
          const states = row ? row.tasks : (note as NotesShown["shown"][number]).taskStates;
          const old = row !== null && (row.settled || !row.current);
          return (
            <li key={`${note.at_ms}-${index}`} className="flex min-w-0 items-baseline gap-3 py-2 first:pt-0 last:pb-0">
              <div className="min-w-0 flex-1">
                <p
                  className={cx("text-caption", old ? "text-muted-foreground" : "text-foreground", !open && "truncate")}
                  title={note.text}
                >
                  {note.text}
                </p>
                {(old || states) && (
                  <p className="mt-0.5 text-micro text-faint-foreground">
                    {row?.settled
                      ? tr(locale, "已结束 · ", "Settled · ")
                      : old
                        ? tr(locale, "较早 · ", "Earlier · ")
                        : ""}
                    {states}
                  </p>
                )}
              </div>
              {note.at_ms !== null && (
                <span className="tnum shrink-0 text-caption text-faint-foreground">{relativeTime(note.at_ms, locale)}</span>
              )}
            </li>
          );
        })}
      </ul>
    </HomeCard>
  );
}
