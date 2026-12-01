import { useState } from "react";
import type { ReactNode } from "react";
import {
  Activity,
  ArrowRight,
  Bot,
  CheckCircle2,
  CircleAlert,
  Crown,
  MessageSquareText,
  Server,
  ShieldAlert,
  Target,
} from "lucide-react";

import { relativeTime } from "../../format";
import { conflictText, taskLabelText } from "../../home";
import type {
  AgentsSummary,
  AlwaysOnSummary,
  ClusterNodesSummary,
  HomeSystemStatus,
  MissionsSummary,
  SupervisorNote,
  SupervisorSummary,
} from "../../homeModel";
import {
  MISSION_BADGE,
  bucketWords,
  clusterWords,
  doingText,
  gib,
  homeAgentName,
  reasonTone,
  reasonWords,
  supervisorBadge,
  supervisorLine,
} from "../../homeModel";
import { tr } from "../../i18n";
import { HomeCard } from "../aui/HomeCard";
import { Badge, Button } from "../aui/kit";
import { PixelGridLoader, ToolChip } from "../BeautifulPrimitives";
import { FOCUS_RING, FOCUS_RING_INSET, cx, sinceText, useLocale, useNow } from "../ui";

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

const PILL = "inline-flex max-w-full items-center truncate rounded-chip px-2 py-0.5 text-micro font-medium";

/**
 * The top of Home: the server's overall tone with every reason behind it
 * beside it (never "Attention" without saying why), then four tiles that
 * each open the page that answers them. Every figure is `GET /api/home`'s.
 */
export function SystemStatusHero({
  status,
  cluster,
  alwaysOn,
  agents,
  missions,
  onShowMissions,
  onShowAgents,
}: {
  status: HomeSystemStatus;
  cluster: ClusterNodesSummary;
  alwaysOn: AlwaysOnSummary;
  agents: AgentsSummary;
  missions: MissionsSummary;
  onShowMissions: () => void;
  onShowAgents: () => void;
}) {
  const { locale } = useLocale();
  const toneMeta =
    status.tone === "degraded"
      ? {
          pill: "bg-fail-tint text-destructive",
          icon: <ShieldAlert size={14} className="shrink-0 text-destructive" />,
          label: tr(locale, "系统降级", "Degraded"),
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
  const nodes = clusterWords(cluster.topology, locale);
  const memory = status.host_resources.memory;
  const disk = status.host_resources.disk;
  const alwaysOnDown = alwaysOn.missing.length > 0;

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
            data-testid="system-tone"
            className={cx("inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro font-semibold", toneMeta.pill)}
          >
            {toneMeta.icon}
            {toneMeta.label}
          </span>
        </div>
        {(memory || disk) && (
          <a
            href="#/hardware"
            title={tr(locale, "查看硬件与资源", "Open Hardware")}
            className={cx("tnum ml-auto rounded-chip bg-inset px-2 py-0.5 text-micro text-muted-foreground hover:text-foreground", FOCUS_RING)}
          >
            {[
              memory ? tr(locale, `内存 ${gib(memory.available_bytes)}`, `Mem ${gib(memory.available_bytes)}`) : null,
              disk ? tr(locale, `磁盘 ${gib(disk.available_bytes)}`, `Disk ${gib(disk.available_bytes)}`) : null,
            ]
              .filter(Boolean)
              .join(" · ")}
          </a>
        )}
      </div>

      {status.reasons.length > 0 && (
        <ul aria-label={tr(locale, "原因", "Reasons")} data-testid="system-reasons" className="mt-3 flex flex-wrap gap-1.5">
          {status.reasons.map((reason, index) => {
            const words = reasonWords(reason, locale);
            const pill = cx(
              PILL,
              reasonTone(reason) === "degraded" ? "bg-fail-tint text-destructive" : "bg-wait-tint text-warning",
            );
            return (
              <li key={`${reason.kind}:${index}`} className="min-w-0 max-w-full">
                {words.href ? (
                  <a href={words.href} title={words.text} className={cx(pill, "hover:underline", FOCUS_RING)}>
                    {words.text}
                  </a>
                ) : (
                  <span title={words.text} className={pill}>
                    {words.text}
                  </span>
                )}
              </li>
            );
          })}
        </ul>
      )}

      <div className="mt-3.5 grid grid-cols-2 gap-2.5 lg:grid-cols-4">
        <a href="#/hardware" className={cx(TILE, FOCUS_RING_INSET)} data-testid="tile-nodes">
          <TileHead icon={<Server size={12} aria-hidden="true" />} label={tr(locale, "节点", "Nodes")} />
          <div className={cx("tnum mt-1 text-title-sm font-semibold", nodes.warn ? "text-warning" : "text-foreground")}>
            {nodes.figure}
          </div>
          <p className="mt-0.5 truncate text-micro text-muted-foreground" title={nodes.line}>
            {nodes.line}
          </p>
        </a>

        <button type="button" onClick={onShowAgents} className={cx(TILE, FOCUS_RING_INSET)} data-testid="tile-always-on">
          <TileHead icon={<CheckCircle2 size={12} aria-hidden="true" />} label={tr(locale, "常驻进程", "Always-On")} />
          <div
            className={cx(
              "tnum mt-1 text-title-sm font-semibold",
              alwaysOn.expected === 0 ? "text-foreground" : alwaysOnDown ? "text-warning" : "text-success",
            )}
          >
            {alwaysOn.running}/{alwaysOn.expected}
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            {alwaysOnDown
              ? tr(locale, `${alwaysOn.missing.length} 个未运行`, `${alwaysOn.missing.length} not running`)
              : alwaysOn.restarts_24h > 0
                ? tr(locale, `24h 自动重启 ${alwaysOn.restarts_24h} 次`, `${alwaysOn.restarts_24h} restarts in 24h`)
                : tr(locale, "全部在线", "All up")}
          </p>
        </button>

        <button type="button" onClick={onShowAgents} className={cx(TILE, FOCUS_RING_INSET)} data-testid="tile-agents">
          <TileHead icon={<Bot size={12} aria-hidden="true" />} label={tr(locale, "活跃 Agents", "Active Agents")} />
          <div className="tnum mt-1 flex items-baseline gap-1.5">
            <span className="text-title-sm font-semibold text-foreground">{agents.running}</span>
            <span className="text-caption text-muted-foreground">{tr(locale, "运行中", "working")}</span>
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            {tr(locale, `共 ${agents.total} · 空闲 ${agents.idle}`, `${agents.total} total · ${agents.idle} idle`)}
            {agents.waiting_human > 0 && (
              <span className="ml-1 font-medium text-warning">
                · {tr(locale, `等你处理 ${agents.waiting_human}`, `${agents.waiting_human} need you`)}
              </span>
            )}
            {agents.unreachable > 0 && (
              <span className="ml-1 font-medium text-warning">
                · {tr(locale, `失联 ${agents.unreachable}`, `${agents.unreachable} unreachable`)}
              </span>
            )}
          </p>
        </button>

        <button type="button" onClick={onShowMissions} className={cx(TILE, FOCUS_RING_INSET)}>
          <TileHead icon={<Target size={12} aria-hidden="true" />} label={tr(locale, "任务推进", "Tasks")} />
          <div className="tnum mt-1 flex items-baseline gap-1.5">
            <span className="text-title-sm font-semibold text-foreground">{missions.tasks.in_flight}</span>
            <span className="text-caption text-muted-foreground">{tr(locale, "进行中", "in flight")}</span>
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            <span className={missions.tasks.landed_today > 0 ? "text-success" : undefined}>
              {tr(locale, `今日落地 ${missions.tasks.landed_today}`, `${missions.tasks.landed_today} landed today`)}
            </span>
            {missions.halted > 0 && (
              <span className="ml-1 font-medium text-destructive">
                · {tr(locale, `${missions.halted} 个任务阻断`, `${missions.halted} halted`)}
              </span>
            )}
          </p>
        </button>
      </div>
    </section>
  );
}

function NoteLine({ note, full }: { note: SupervisorNote; full: boolean }) {
  const { locale } = useLocale();
  const states = note.tasks.map((task) => `T${task.id} ${task.state}`).join(", ");
  const old = note.standing !== "current";
  return (
    <li className="flex min-w-0 items-baseline gap-3 py-2 first:pt-0 last:pb-0">
      <div className="min-w-0 flex-1">
        <p className={cx("text-caption", old ? "text-muted-foreground" : "text-foreground", !full && "truncate")} title={note.text}>
          {note.text}
        </p>
        {(old || states) && (
          <p className="mt-0.5 text-micro text-faint-foreground">
            {note.standing === "settled" ? tr(locale, "已结束 · ", "Settled · ") : old ? tr(locale, "较早 · ", "Earlier · ") : ""}
            {states}
          </p>
        )}
      </div>
      {note.at_ms !== null && (
        <span className="tnum shrink-0 text-caption text-faint-foreground">{relativeTime(note.at_ms, locale)}</span>
      )}
    </li>
  );
}

/**
 * The supervisor, always on Home: its one state (active, idle, waiting for
 * you, unreachable, not started), where it runs, what it does or why it
 * does not, a way to its page and to message it, and its newest notes.
 */
export function SupervisorCard({
  supervisor,
  onOpenAgent,
  onOpenMaster,
}: {
  supervisor: SupervisorSummary;
  onOpenAgent: (session: string) => void;
  onOpenMaster: () => void;
}) {
  const { locale } = useLocale();
  const now = useNow(60_000);
  const [all, setAll] = useState(false);
  const state = supervisor.state;
  const badge = supervisorBadge(state, locale);
  const session = state.kind === "not_started" ? null : state.session_id;
  const notes = all ? supervisor.all_notes : supervisor.latest_notes;
  const hidden = supervisor.all_notes_count - supervisor.latest_notes.length;
  const since = state.kind === "active" || state.kind === "idle" || state.kind === "needs_human" ? state.since_ms : null;

  return (
    <HomeCard
      icon={<Crown size={14} />}
      title={tr(locale, "主控状态", "Supervisor")}
      meta={
        <div className="flex items-center gap-1.5">
          {session && (
            <Button variant="ghost" size="sm" onClick={() => onOpenAgent(session)} iconRight={<ArrowRight size={12} aria-hidden="true" />}>
              {tr(locale, "详情", "Open")}
            </Button>
          )}
          <Button variant="secondary" size="sm" onClick={onOpenMaster} icon={<MessageSquareText size={12} aria-hidden="true" />}>
            {tr(locale, "发消息", "Message")}
          </Button>
        </div>
      }
    >
      <div data-testid="supervisor-card" data-state={state.kind} className="flex min-w-0 flex-wrap items-center gap-2">
        <Badge tone={badge.tone} live={state.kind === "active"}>
          {badge.label}
        </Badge>
        {state.kind !== "not_started" && (
          <span className="tnum min-w-0 truncate text-micro text-faint-foreground" title={state.session_id}>
            {state.host} · {state.session_id}
            {state.last_seen_ms !== null && ` · ${tr(locale, "最近活动", "seen")} ${sinceText(state.last_seen_ms, locale)}`}
          </span>
        )}
        {since !== null && <span className="tnum text-micro text-faint-foreground">{sinceText(since, locale)}</span>}
      </div>
      <p
        className={cx(
          "mt-2 break-words text-caption",
          state.kind === "unreachable" || (state.kind === "not_started" && state.reason.kind !== "not_configured")
            ? "text-destructive"
            : state.kind === "needs_human"
              ? "text-warning"
              : "text-foreground",
        )}
      >
        {supervisorLine(state, locale, now)}
      </p>
      {state.kind === "active" && state.task_label && state.summary && (
        <p className="mt-0.5 truncate text-micro text-muted-foreground" title={state.task_label}>
          {state.task_label}
        </p>
      )}
      {notes.length > 0 && (
        <div className="mt-3 border-t border-surface-border pt-2.5">
          <div className="mb-1.5 flex items-center gap-2 text-micro text-faint-foreground">
            <MessageSquareText size={12} aria-hidden="true" />
            <span>{tr(locale, "主控留言", "From the supervisor")}</span>
          </div>
          <ul className="divide-y divide-surface-border">
            {notes.map((note, index) => (
              <NoteLine key={`${note.at_ms}-${index}`} note={note} full={all} />
            ))}
          </ul>
        </div>
      )}
      {hidden > 0 && (
        <button
          type="button"
          onClick={() => setAll((value) => !value)}
          aria-expanded={all}
          className={cx("mt-2 rounded-chip text-micro text-faint-foreground hover:text-foreground hover:underline", FOCUS_RING)}
        >
          {all
            ? tr(locale, "仅看最新", "Latest only")
            : tr(locale, `全部 ${supervisor.all_notes_count} 条留言`, `All ${supervisor.all_notes_count} notes`)}
        </button>
      )}
    </HomeCard>
  );
}

/**
 * Every open mission with its completion bar, completed/total, landed
 * today and tasks in flight; missions with no task fold into one line.
 * Missions have no page of their own yet, so a row opens the Missions list.
 */
export function MissionCompletionCard({ model, onShowMissions }: { model: MissionsSummary; onShowMissions: () => void }) {
  const { locale } = useLocale();
  const visible = model.items.filter((row) => row.status.kind === "active" || row.status.kind === "halted" || row.total_tasks > 0);
  const quiet = model.items.filter((row) => !visible.includes(row));

  return (
    <HomeCard
      icon={<Target size={14} />}
      title={tr(locale, "任务完成度", "Mission Completion")}
      meta={
        <Button variant="ghost" size="sm" onClick={onShowMissions} iconRight={<ArrowRight size={12} aria-hidden="true" />}>
          {tr(locale, "查看全部", "All")}
        </Button>
      }
    >
      {visible.length === 0 ? (
        <div className="space-y-1">
          <p className="text-caption text-muted-foreground">
            {tr(locale, "当前没有进行中的任务。", "No active missions with tasks right now.")}
          </p>
          {model.completed > 0 && (
            <p className="text-micro text-faint-foreground">
              {tr(locale, `另有 ${model.completed} 个已关闭任务。`, `${model.completed} closed missions.`)}
            </p>
          )}
        </div>
      ) : (
        <ul className="divide-y divide-surface-border">
          {visible.map((row) => {
            const pct = row.completion_pct ?? 0;
            const meta = MISSION_BADGE[row.status.kind];
            const shown = row.in_flight.slice(0, 4);
            const hiddenCount = row.in_flight.length - shown.length;
            return (
              <li key={row.id ?? row.name} className="py-3 first:pt-0 last:pb-0">
                <button
                  type="button"
                  onClick={onShowMissions}
                  title={tr(locale, "在任务页查看", "Open in Missions")}
                  className={cx("-mx-2 block w-[calc(100%+1rem)] rounded-control px-2 py-1.5 text-left hover:bg-surface-hover", FOCUS_RING_INSET)}
                >
                  <div className="flex min-w-0 flex-wrap items-center gap-2">
                    {row.id !== null && <span className="tnum shrink-0 text-caption text-faint-foreground">#{row.id}</span>}
                    <span className="min-w-0 truncate text-label font-semibold text-foreground">{row.name}</span>
                    <Badge tone={meta.tone}>{tr(locale, meta.zh, meta.en)}</Badge>
                    <div className="ml-auto flex shrink-0 items-baseline gap-2.5">
                      {row.landed_today > 0 && (
                        <span className="tnum text-micro text-success">{tr(locale, `今日 +${row.landed_today}`, `+${row.landed_today} today`)}</span>
                      )}
                      <span className="tnum text-caption font-semibold text-foreground">
                        {row.completion_pct !== null ? `${row.completion_pct}%` : "—"}
                        <span className="ml-1 font-normal text-muted-foreground">
                          ({row.completed_tasks}/{row.total_tasks})
                        </span>
                      </span>
                    </div>
                  </div>
                  <div className="mt-2 h-2 w-full overflow-hidden rounded-full bg-inset">
                    <div
                      className={cx(
                        "h-full rounded-full transition-[width] duration-300",
                        row.status.kind === "halted" ? "bg-destructive" : pct === 100 ? "bg-success" : "bg-info",
                      )}
                      style={{ width: `${pct}%` }}
                    />
                  </div>
                  {row.status.kind === "halted" && (
                    <p className="mt-1.5 truncate text-caption text-destructive">{row.status.reason}</p>
                  )}
                  {shown.length > 0 && (
                    <ul className="mt-2 space-y-1">
                      {shown.map((task) => {
                        const conflict = conflictText(task.conflicts, task.earlier_conflicts, locale);
                        return (
                          <li key={task.task_id ?? task.title} className="flex min-w-0 items-baseline gap-2 text-caption">
                            <span className="tnum shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline">
                              {task.task_id !== null ? `T${task.task_id}` : "T?"}
                            </span>
                            <span className="min-w-0 flex-1 truncate text-foreground">{task.title ?? tr(locale, "未命名任务", "untitled")}</span>
                            {conflict && (
                              <span className="min-w-0 max-w-[45%] truncate font-medium text-warning" title={conflict}>
                                {conflict}
                              </span>
                            )}
                            <span className="tnum shrink-0 text-muted-foreground">
                              {taskLabelText(task.state_label, locale)}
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
      {(quiet.length > 0 || model.completed > 0) && visible.length > 0 && (
        <p className="border-t border-surface-border pt-2 text-caption text-faint-foreground">
          {quiet.length > 0 &&
            tr(
              locale,
              `待命：${quiet.map((row) => `${row.id !== null ? `#${row.id} ` : ""}${row.name}${row.status.kind === "paused" ? "（已暂停）" : ""}`).join("、")}`,
              `Idle: ${quiet.map((row) => `${row.id !== null ? `#${row.id} ` : ""}${row.name}${row.status.kind === "paused" ? " (paused)" : ""}`).join(", ")}`,
            )}
          {quiet.length > 0 && model.completed > 0 && " · "}
          {model.completed > 0 && tr(locale, `${model.completed} 个已结束`, `${model.completed} closed`)}
        </p>
      )}
    </HomeCard>
  );
}

/** Who works now and on what, by the server's buckets: running and
 * waiting rows, then idle and unreachable folded into a line each. */
export function AgentsNowCard({ model, onOpenAgent }: { model: AgentsSummary; onOpenAgent: (session: string) => void }) {
  const { locale } = useLocale();
  if (model.total === 0) return null;
  const rows = model.items.filter((agent) => agent.bucket === "running" || agent.bucket === "waiting_human");
  const folded = (bucket: "idle" | "unreachable") => model.items.filter((agent) => agent.bucket === bucket);
  const idle = folded("idle");
  const unreachable = folded("unreachable");
  const foldedLine = (agents: typeof idle, label: string, tone: string, title?: string) =>
    agents.length > 0 && (
      <p className={cx("text-caption", tone, (rows.length > 0 || tone === "text-warning") && "border-t border-surface-border pt-2")} title={title}>
        {label}
        {agents.map((agent, index) => (
          <span key={agent.session_id}>
            {index > 0 && tr(locale, "、", ", ")}
            <button
              type="button"
              onClick={() => onOpenAgent(agent.session_id)}
              className={cx("rounded-chip hover:text-foreground hover:underline", FOCUS_RING)}
            >
              {homeAgentName(agent, locale)}
            </button>
            {agent.since_ms !== null && ` ${sinceText(agent.since_ms, locale)}`}
          </span>
        ))}
      </p>
    );
  return (
    <HomeCard
      icon={<Bot size={14} />}
      title={tr(locale, "运行中的 Agents", "Working now")}
      meta={<Badge tone="neutral" count={model.running} />}
    >
      {rows.length > 0 && (
        <ul className="divide-y divide-surface-border">
          {rows.map((agent) => (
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
                  <PixelGridLoader tone={agent.bucket === "running" ? "success" : "warning"} size="xs" />
                  <span className="truncate text-label font-medium text-foreground">{homeAgentName(agent, locale)}</span>
                </span>
                <span className="truncate text-caption text-muted-foreground" title={agent.task?.title ?? agent.label ?? undefined}>
                  {agent.task?.title ?? agent.label ?? tr(locale, "未绑定任务", "No task")}
                </span>
                <span className="tnum flex min-w-0 items-center gap-1.5 text-caption text-foreground sm:justify-end">
                  <ToolChip label={agent.bucket === "waiting_human" ? bucketWords(agent.bucket, locale) : doingText(agent, locale)} tone="active" />
                  {agent.since_ms !== null && <span className="shrink-0 text-faint-foreground">{sinceText(agent.since_ms, locale)}</span>}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {foldedLine(idle, tr(locale, "空闲：", "Idle: "), "text-faint-foreground")}
      {foldedLine(
        unreachable,
        tr(locale, "失联：", "Unreachable: "),
        "text-warning",
        tr(
          locale,
          "没有 Bridge 在看它们：工厂循环停了，或主机断了。它们的引擎是否还在运行无从得知。",
          "No Bridge watches them: the factory loop is down or their host is cut off. Nothing can tell whether their engines still run.",
        ),
      )}
    </HomeCard>
  );
}
