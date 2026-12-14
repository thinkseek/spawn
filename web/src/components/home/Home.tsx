import { useState, type MouseEvent, type ReactNode } from "react";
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

import { peekApi } from "../../api";
import { relativeTime } from "../../format";
import { formatPct, hardwareUrl, normalizeHardware, type HardwareNode } from "../../hardware";
import { conflictText, taskLabelText } from "../../home";
import { handlerDisplay, recoveryToneClass } from "../../taskRecovery";
import {
  MISSION_BADGE,
  bucketWords,
  clusterWords,
  doingText,
  gib,
  homeAgentName,
  nodeAvailability,
  reasonTone,
  reasonWords,
  supervisorBadge,
  supervisorLine,
  type AgentsSummary,
  type AlwaysOnSummary,
  type ClusterNodesSummary,
  type HomeFreshness,
  type HomeNodeSummary,
  type HomeSystemStatus,
  type MissionsSummary,
  type SupervisorNote,
  type SupervisorSummary,
} from "../../homeModel";
import { deriveLinkTone, sanitizeLinkError, SLOW_RTT_MS } from "../../linkHealth";
import { tr } from "../../i18n";
import { HomeCard } from "../aui/HomeCard";
import { Badge, Button } from "../aui/kit";
import { PixelGridLoader, ToolChip } from "../BeautifulPrimitives";
import {
  FOCUS_RING,
  FOCUS_RING_INSET,
  cx,
  sinceText,
  useLinkHealth,
  useLocale,
  useNow,
  type Locale,
} from "../ui";

const TILE =
  "block rounded-control border border-surface-border/70 bg-inset px-4 py-3 text-left transition-colors hover:bg-surface-hover";
const PILL =
  "inline-flex max-w-full items-center truncate rounded-chip px-2 py-0.5 text-micro font-medium";

const TileHead = ({ icon, label }: { icon: ReactNode; label: string }) => (
  <div className="flex items-center gap-1.5 text-micro text-faint-foreground">
    {icon}
    <span className="truncate">{label}</span>
    <ArrowRight size={11} className="ml-auto shrink-0 text-faint-foreground" aria-hidden="true" />
  </div>
);

function ReasonPill({ href, text, className }: { href: string; text: string; className: string }) {
  const onClick = (e: MouseEvent<HTMLAnchorElement>) => {
    if (href !== "#action-required") return;
    e.preventDefault();
    document
      .getElementById("action-required")
      ?.scrollIntoView({ behavior: "smooth", block: "start" });
  };
  return (
    <a
      href={href}
      title={text}
      onClick={onClick}
      className={cx(className, "hover:underline", FOCUS_RING)}
    >
      {text}
    </a>
  );
}

function compactHeartbeatAge(ms: number | null, now: number, locale: Locale): string {
  if (ms === null || !Number.isFinite(ms) || ms <= 0) return tr(locale, "未上报", "never");
  const s = Math.max(0, Math.floor((now - ms) / 1_000));
  if (s < 60) return tr(locale, `${s}秒前`, `${s}s ago`);
  if (s < 3_600) return tr(locale, `${Math.floor(s / 60)}分前`, `${Math.floor(s / 60)}m ago`);
  if (s < 86_400)
    return tr(locale, `${Math.floor(s / 3_600)}时前`, `${Math.floor(s / 3_600)}h ago`);
  return tr(locale, `${Math.floor(s / 86_400)}天前`, `${Math.floor(s / 86_400)}d ago`);
}

function nodeStateTone(node: HomeNodeSummary): {
  dot: string;
  labelZh: string;
  labelEn: string;
  text: string;
} {
  if (node.state === "lost" && nodeAvailability(node).kind === "intermittent") {
    return {
      dot: "bg-faint-foreground",
      labelZh: "离线/休眠",
      labelEn: "Offline / asleep",
      text: "text-muted-foreground",
    };
  }
  if (node.state === "live")
    return { dot: "bg-ok-mark", labelZh: "在线", labelEn: "Live", text: "text-success" };
  if (node.state === "degraded")
    return { dot: "bg-wait-mark", labelZh: "降级", labelEn: "Degraded", text: "text-warning" };
  return { dot: "bg-fail-mark", labelZh: "失联", labelEn: "Lost", text: "text-destructive" };
}

export function SystemStatusHero({
  status,
  cluster,
  alwaysOn,
  agents,
  missions,
  freshness = null,
  error = null,
  onShowMissions,
  onShowAgents,
}: {
  status: HomeSystemStatus;
  cluster: ClusterNodesSummary;
  alwaysOn: AlwaysOnSummary;
  agents: AgentsSummary;
  missions: MissionsSummary;
  freshness?: HomeFreshness | null;
  error?: string | null;
  onShowMissions: () => void;
  onShowAgents: () => void;
}) {
  const { locale } = useLocale();
  const linkHealth = useLinkHealth();
  const linkTone = deriveLinkTone(linkHealth);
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
  const { memory, disk } = status.host_resources;
  const alwaysOnDown = alwaysOn.missing.length > 0;
  const incomplete = freshness?.incomplete ?? [];
  const safeReadError =
    sanitizeLinkError(error) ?? (error ? tr(locale, "同步失败", "sync error") : null);
  const safeSseError = sanitizeLinkError(linkHealth.sseError);
  const safeLastError = sanitizeLinkError(linkHealth.lastError);
  const hasTransportIssue = linkTone !== "live";
  const hasDiagnosticsIssue = Boolean(safeReadError) || incomplete.length > 0 || hasTransportIssue;

  return (
    <section
      aria-label={tr(locale, "系统状态总览", "System status overview")}
      className="rounded-card border border-surface-border bg-surface p-4 shadow-card sm:p-5"
    >
      <div className="flex flex-wrap items-center gap-3 border-b border-surface-border pb-4">
        <div className="flex min-w-0 items-center gap-2">
          <Activity size={16} className="shrink-0 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-title-sm font-semibold text-foreground">
            {tr(locale, "系统状态", "System Status")}
          </h2>
          <span
            data-testid="system-tone"
            className={cx(
              "inline-flex items-center gap-1 rounded-chip px-2.5 py-0.5 text-caption font-semibold",
              toneMeta.pill,
            )}
          >
            {toneMeta.icon}
            {toneMeta.label}
          </span>
        </div>
        <div className="ml-auto flex flex-wrap items-center gap-2">
          {(memory || disk) && (
            <a
              href="#/hardware"
              title={tr(locale, "查看硬件与资源", "Open Hardware")}
              className={cx(
                "tnum rounded-chip bg-inset px-2 py-0.5 text-micro text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
            >
              {[
                memory
                  ? tr(
                      locale,
                      `内存 ${gib(memory.available_bytes)}`,
                      `Mem ${gib(memory.available_bytes)}`,
                    )
                  : null,
                disk
                  ? tr(
                      locale,
                      `磁盘 ${gib(disk.available_bytes)}`,
                      `Disk ${gib(disk.available_bytes)}`,
                    )
                  : null,
              ]
                .filter(Boolean)
                .join(" · ")}
            </a>
          )}
        </div>
      </div>

      {status.reasons.length > 0 && (
        <ul
          aria-label={tr(locale, "原因", "Reasons")}
          data-testid="system-reasons"
          className="mt-4 flex flex-wrap gap-1.5"
        >
          {status.reasons.map((reason, index) => {
            const words = reasonWords(reason, locale);
            const pill = cx(
              PILL,
              reasonTone(reason) === "degraded"
                ? "bg-fail-tint text-destructive"
                : "bg-wait-tint text-warning",
            );
            return (
              <li key={`${reason.kind}:${index}`} className="min-w-0 max-w-full">
                {words.href ? (
                  <ReasonPill href={words.href} text={words.text} className={pill} />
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

      <div
        data-testid="system-diagnostics"
        className={cx(
          "mt-4 flex flex-wrap items-center gap-1.5 rounded-control px-3 py-1.5 text-micro",
          safeReadError || linkTone === "offline"
            ? "border border-destructive/25 bg-fail-tint/60 text-destructive"
            : hasDiagnosticsIssue
              ? "border border-warning/25 bg-wait-tint/60 text-warning"
              : "bg-inset text-muted-foreground",
        )}
      >
        {!hasDiagnosticsIssue ? (
          <>
            <CheckCircle2 size={12} className="shrink-0 text-success" aria-hidden="true" />
            <span className="tnum">
              {tr(
                locale,
                `SSE 实时通道在线 · HTTP ${linkHealth.lastRttMs ?? "—"}ms · 全部数据源完整`,
                `SSE connected · HTTP ${linkHealth.lastRttMs ?? "—"}ms · All sources complete`,
              )}
            </span>
          </>
        ) : (
          <>
            {safeReadError && (
              <span className={cx(PILL, "bg-fail-tint text-destructive")} title={safeReadError}>
                {tr(
                  locale,
                  `控制面拉取异常（${safeReadError}）`,
                  `Control-plane read error (${safeReadError})`,
                )}
              </span>
            )}
            {incomplete.map((entry) => {
              const err = sanitizeLinkError(entry.error);
              const label = err
                ? tr(
                    locale,
                    `数据源 ${entry.source} 未完整（${err}）`,
                    `Source ${entry.source} incomplete (${err})`,
                  )
                : tr(
                    locale,
                    `数据源 ${entry.source} 暂未完整`,
                    `Source ${entry.source} incomplete`,
                  );
              return entry.source === "nodes" || entry.source === "alerts" ? (
                <a
                  key={entry.source}
                  href="#/hardware"
                  className={cx(PILL, "bg-wait-tint text-warning hover:underline", FOCUS_RING)}
                >
                  {label}
                </a>
              ) : (
                <button
                  key={entry.source}
                  type="button"
                  onClick={entry.source === "missions" ? onShowMissions : onShowAgents}
                  className={cx(PILL, "bg-wait-tint text-warning hover:underline", FOCUS_RING)}
                >
                  {label}
                </button>
              );
            })}
            {hasTransportIssue && (
              <span
                className={cx(
                  PILL,
                  linkTone === "offline"
                    ? "bg-fail-tint text-destructive"
                    : "bg-wait-tint text-warning",
                )}
                title={safeSseError ?? safeLastError ?? undefined}
              >
                {linkTone === "offline"
                  ? tr(
                      locale,
                      `链路离线（${safeSseError ?? safeLastError ?? "网络不可达"}）`,
                      `Link offline (${safeSseError ?? safeLastError ?? "unreachable"})`,
                    )
                  : linkTone === "slow"
                    ? tr(
                        locale,
                        `接口响应偏慢 ${linkHealth.lastRttMs ?? linkHealth.avgRttMs ?? SLOW_RTT_MS}ms`,
                        `Slow API ${linkHealth.lastRttMs ?? linkHealth.avgRttMs ?? SLOW_RTT_MS}ms`,
                      )
                    : tr(
                        locale,
                        `实时连接${linkHealth.sseState === "reconnecting" ? "重连中" : "建立中"}${safeSseError ? `（${safeSseError}）` : ""}`,
                        `SSE ${linkHealth.sseState}${safeSseError ? ` (${safeSseError})` : ""}`,
                      )}
              </span>
            )}
          </>
        )}
        <div className="ml-auto flex shrink-0 items-center gap-2 text-micro">
          <a
            href="#/hardware"
            className={cx(
              "rounded-chip text-muted-foreground hover:text-foreground hover:underline",
              FOCUS_RING,
            )}
          >
            {tr(locale, "节点硬件", "Hardware")}
          </a>
          <button
            type="button"
            onClick={onShowAgents}
            className={cx(
              "rounded-chip text-muted-foreground hover:text-foreground hover:underline",
              FOCUS_RING,
            )}
          >
            {tr(locale, "Agents 控制台", "Agents")}
          </button>
        </div>
      </div>

      <div className="mt-5 grid grid-cols-2 gap-3 lg:grid-cols-4">
        <a href="#/hardware" className={cx(TILE, FOCUS_RING_INSET)} data-testid="tile-nodes">
          <TileHead
            icon={<Server size={12} aria-hidden="true" />}
            label={tr(locale, "节点", "Nodes")}
          />
          <div
            className={cx(
              "tnum mt-1.5 text-display-sm font-semibold",
              nodes.warn ? "text-warning" : "text-foreground",
            )}
          >
            {nodes.figure}
          </div>
          <p className="mt-0.5 truncate text-micro text-muted-foreground" title={nodes.line}>
            {nodes.line}
          </p>
        </a>

        <button
          type="button"
          onClick={onShowAgents}
          className={cx(TILE, FOCUS_RING_INSET)}
          data-testid="tile-always-on"
        >
          <TileHead
            icon={<CheckCircle2 size={12} aria-hidden="true" />}
            label={tr(locale, "常驻进程", "Always-On")}
          />
          <div
            className={cx(
              "tnum mt-1.5 text-display-sm font-semibold",
              alwaysOn.expected === 0
                ? "text-foreground"
                : alwaysOnDown
                  ? "text-warning"
                  : "text-success",
            )}
          >
            {alwaysOn.running}/{alwaysOn.expected}
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            {alwaysOnDown
              ? tr(
                  locale,
                  `${alwaysOn.missing.length} 个未运行`,
                  `${alwaysOn.missing.length} not running`,
                )
              : alwaysOn.restarts_24h > 0
                ? tr(
                    locale,
                    `24h 自动重启 ${alwaysOn.restarts_24h} 次`,
                    `${alwaysOn.restarts_24h} restarts in 24h`,
                  )
                : tr(locale, "全部在线", "All up")}
          </p>
        </button>

        <button
          type="button"
          onClick={onShowAgents}
          className={cx(TILE, FOCUS_RING_INSET)}
          data-testid="tile-agents"
        >
          <TileHead
            icon={<Bot size={12} aria-hidden="true" />}
            label={tr(locale, "活跃 Agents", "Active Agents")}
          />
          <div className="tnum mt-1.5 flex items-baseline gap-1.5">
            <span className="text-display-sm font-semibold text-foreground">{agents.running}</span>
            <span className="text-caption text-muted-foreground">
              {tr(locale, "运行中", "working")}
            </span>
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            {tr(
              locale,
              `共 ${agents.total} · 空闲 ${agents.idle}`,
              `${agents.total} total · ${agents.idle} idle`,
            )}
            {agents.waiting_human > 0 && (
              <span className="ml-1 font-medium text-warning">
                ·{" "}
                {tr(locale, `等你处理 ${agents.waiting_human}`, `${agents.waiting_human} need you`)}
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
          <TileHead
            icon={<Target size={12} aria-hidden="true" />}
            label={tr(locale, "任务推进", "Tasks")}
          />
          <div className="tnum mt-1.5 flex items-baseline gap-1.5">
            <span className="text-display-sm font-semibold text-foreground">
              {missions.tasks.in_flight}
            </span>
            <span className="text-caption text-muted-foreground">
              {tr(locale, "进行中", "in flight")}
            </span>
          </div>
          <p className="tnum mt-0.5 truncate text-micro text-muted-foreground">
            <span className={missions.tasks.landed_today > 0 ? "text-success" : undefined}>
              {tr(
                locale,
                `今日落地 ${missions.tasks.landed_today}`,
                `${missions.tasks.landed_today} landed today`,
              )}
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

export function ClusterNodesStrip({
  cluster,
  onShowHardware,
}: {
  cluster: ClusterNodesSummary;
  onShowHardware: (nodeName?: string) => void;
}) {
  const { locale } = useLocale();
  const now = useNow(1_000);
  if (cluster.nodes.length === 0) return null;
  const cachedHardware = peekApi(hardwareUrl("24h", null), normalizeHardware);
  const hwByName = new Map<string, HardwareNode>(
    (cachedHardware?.nodes ?? []).map((e) => [e.name, e]),
  );
  const liveCount = cluster.nodes.filter((n) => n.state === "live").length;
  const allWell = cluster.nodes.every(
    (n) =>
      n.state === "live" || (n.state === "lost" && nodeAvailability(n).kind === "intermittent"),
  );

  return (
    <HomeCard
      icon={<Server size={14} />}
      title={tr(locale, "节点实时矩阵", "Cluster Nodes")}
      meta={
        <div className="flex items-center gap-2">
          <Badge tone={allWell ? "success" : "warning"}>
            {tr(
              locale,
              `${liveCount}/${cluster.nodes.length} 在线`,
              `${liveCount}/${cluster.nodes.length} live`,
            )}
          </Badge>
          <Button
            variant="ghost"
            size="sm"
            onClick={() => onShowHardware()}
            iconRight={<ArrowRight size={12} aria-hidden="true" />}
          >
            {tr(locale, "硬件监控", "Hardware")}
          </Button>
        </div>
      }
    >
      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
        {cluster.nodes.map((node) => {
          const tone = nodeStateTone(node);
          const hw = hwByName.get(node.name) ?? null;
          return (
            <button
              key={node.name}
              type="button"
              onClick={() => onShowHardware(node.name)}
              className={cx(
                "flex min-w-0 flex-col gap-2 rounded-control border border-surface-border/70 bg-inset px-3 py-2.5 text-left transition-colors hover:bg-surface-hover",
                FOCUS_RING_INSET,
              )}
            >
              <div className="flex min-w-0 items-center gap-2">
                <span className="relative flex size-2 shrink-0" aria-hidden="true">
                  {node.state === "live" && (
                    <span className="absolute inline-flex size-full animate-spawn-pulse rounded-full bg-ok-mark/50" />
                  )}
                  <span className={cx("relative inline-flex size-2 rounded-full", tone.dot)} />
                </span>
                <span className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground">
                  {node.name}
                </span>
                <span className="shrink-0 text-micro text-faint-foreground">
                  {node.kind === "control_plane"
                    ? tr(locale, "控制面", "Control")
                    : nodeAvailability(node).kind === "intermittent"
                      ? tr(locale, "间歇节点", "Intermittent")
                      : tr(locale, "节点", "Worker")}
                </span>
              </div>
              <div className="tnum flex items-center justify-between gap-2 text-micro">
                <span className={cx("font-medium", tone.text)}>
                  {tr(locale, tone.labelZh, tone.labelEn)}
                </span>
                <span className="text-faint-foreground">
                  {tr(locale, "心跳 ", "seen ")}
                  {compactHeartbeatAge(node.last_seen_ms, now, locale)}
                </span>
              </div>
              {hw ? (
                <div className="tnum space-y-1 border-t border-surface-border/60 pt-1.5 text-micro">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-faint-foreground">CPU</span>
                    <span className="text-foreground">
                      {formatPct(hw.cpu_pct)}
                      {hw.load1 !== null ? ` · load ${hw.load1.toFixed(2)}` : ""}
                    </span>
                  </div>
                  <div className="h-1 w-full overflow-hidden rounded-full bg-surface">
                    <div
                      className="h-full rounded-full bg-hw-cpu transition-[width] duration-300"
                      style={{ width: `${Math.max(0, Math.min(100, hw.cpu_pct ?? 0))}%` }}
                    />
                  </div>
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-faint-foreground">{tr(locale, "内存", "Mem")}</span>
                    <span className="text-foreground">
                      {formatPct(hw.mem_used_pct)}
                      {hw.cores !== null ? ` · ${hw.cores}c` : ""}
                    </span>
                  </div>
                  <div className="h-1 w-full overflow-hidden rounded-full bg-surface">
                    <div
                      className="h-full rounded-full bg-hw-mem transition-[width] duration-300"
                      style={{ width: `${Math.max(0, Math.min(100, hw.mem_used_pct ?? 0))}%` }}
                    />
                  </div>
                </div>
              ) : (
                <p className="border-t border-surface-border/60 pt-1.5 text-micro text-faint-foreground">
                  {tr(locale, "点击查看 CPU 与内存曲线 →", "Open hardware metrics →")}
                </p>
              )}
            </button>
          );
        })}
      </div>
    </HomeCard>
  );
}

function NoteLine({ note, full }: { note: SupervisorNote; full: boolean }) {
  const { locale } = useLocale();
  const states = note.tasks.map((t) => `T${t.id} ${t.state}`).join(", ");
  const old = note.standing !== "current";
  return (
    <li className="flex min-w-0 items-baseline gap-3 py-2 first:pt-0 last:pb-0">
      <div className="min-w-0 flex-1">
        <p
          className={cx(
            "text-caption",
            old ? "text-muted-foreground" : "text-foreground",
            !full && "truncate",
          )}
          title={note.text}
        >
          {note.text}
        </p>
        {(old || states) && (
          <p className="mt-0.5 text-micro text-faint-foreground">
            {note.standing === "settled"
              ? tr(locale, "已结束 · ", "Settled · ")
              : old
                ? tr(locale, "较早 · ", "Earlier · ")
                : ""}
            {states}
          </p>
        )}
      </div>
      {note.at_ms !== null && (
        <span className="tnum shrink-0 text-caption text-faint-foreground">
          {relativeTime(note.at_ms, locale)}
        </span>
      )}
    </li>
  );
}

export function SupervisorCard({
  supervisor,
  onOpenAgent,
  onOpenMaster,
}: {
  supervisor: SupervisorSummary;
  onOpenAgent: (session: string) => void;
  onOpenMaster?: () => void;
}) {
  const { locale } = useLocale();
  const now = useNow(60_000);
  const [all, setAll] = useState(false);
  const { state } = supervisor;
  const badge = supervisorBadge(state, locale);
  const session = state.kind === "not_started" ? null : state.session_id;
  const notes = all ? supervisor.all_notes : supervisor.latest_notes;
  const hidden = supervisor.all_notes_count - supervisor.latest_notes.length;
  const since =
    state.kind === "active" || state.kind === "idle" || state.kind === "needs_human"
      ? state.since_ms
      : null;

  return (
    <HomeCard
      icon={<Crown size={14} />}
      title={tr(locale, "主控状态", "Supervisor")}
      meta={
        <div className="flex items-center gap-1.5">
          {session && (
            <Button
              variant="ghost"
              size="sm"
              onClick={() => onOpenAgent(session)}
              iconRight={<ArrowRight size={12} aria-hidden="true" />}
            >
              {tr(locale, "详情", "Open")}
            </Button>
          )}
          {onOpenMaster && (
            <Button
              variant="secondary"
              size="sm"
              onClick={onOpenMaster}
              icon={<MessageSquareText size={12} aria-hidden="true" />}
            >
              {tr(locale, "发消息", "Message")}
            </Button>
          )}
        </div>
      }
    >
      <div
        data-testid="supervisor-card"
        data-state={state.kind}
        className="flex min-w-0 flex-wrap items-center gap-2"
      >
        <Badge tone={badge.tone} live={state.kind === "active"}>
          {badge.label}
        </Badge>
        {state.kind !== "not_started" && (
          <span
            className="tnum min-w-0 truncate text-micro text-faint-foreground"
            title={state.session_id}
          >
            {state.host} · {state.session_id}
            {state.last_seen_ms !== null &&
              ` · ${tr(locale, "最近活动", "seen")} ${sinceText(state.last_seen_ms, locale)}`}
          </span>
        )}
        {since !== null && (
          <span className="tnum text-micro text-faint-foreground">{sinceText(since, locale)}</span>
        )}
      </div>
      <p
        className={cx(
          "mt-2 break-words text-caption",
          state.kind === "unreachable" ||
            (state.kind === "not_started" && state.reason.kind !== "not_configured")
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
            {notes.map((n, i) => (
              <NoteLine key={`${n.at_ms}-${i}`} note={n} full={all} />
            ))}
          </ul>
        </div>
      )}
      {hidden > 0 && (
        <button
          type="button"
          onClick={() => setAll((v) => !v)}
          aria-expanded={all}
          className={cx(
            "mt-2 rounded-chip text-micro text-faint-foreground hover:text-foreground hover:underline",
            FOCUS_RING,
          )}
        >
          {all
            ? tr(locale, "仅看最新", "Latest only")
            : tr(
                locale,
                `全部 ${supervisor.all_notes_count} 条留言`,
                `All ${supervisor.all_notes_count} notes`,
              )}
        </button>
      )}
    </HomeCard>
  );
}

export function MissionCompletionCard({
  model,
  onShowMissions,
  onOpenMission,
}: {
  model: MissionsSummary;
  onShowMissions: () => void;
  onOpenMission?: (missionId: number) => void;
}) {
  const { locale } = useLocale();
  const now = useNow();
  const visible = model.items.filter(
    (r) => r.status.kind === "active" || r.status.kind === "halted" || r.total_tasks > 0,
  );
  const quiet = model.items.filter((r) => !visible.includes(r));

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
      {visible.length === 0 ? (
        <div className="space-y-1">
          <p className="text-caption text-muted-foreground">
            {tr(locale, "当前没有进行中的任务。", "No active missions with tasks right now.")}
          </p>
          {model.completed > 0 && (
            <p className="text-micro text-faint-foreground">
              {tr(
                locale,
                `另有 ${model.completed} 个已关闭任务。`,
                `${model.completed} closed missions.`,
              )}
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
                  onClick={() =>
                    row.id !== null && onOpenMission ? onOpenMission(row.id) : onShowMissions()
                  }
                  title={tr(locale, "在项目中查看", "Open in Projects")}
                  className={cx(
                    "-mx-2 block w-[calc(100%+1rem)] rounded-control px-2 py-1.5 text-left hover:bg-surface-hover",
                    FOCUS_RING_INSET,
                  )}
                >
                  <div className="flex min-w-0 flex-wrap items-center gap-2">
                    <span className="min-w-0 truncate text-label font-semibold text-foreground">
                      {row.name}
                    </span>
                    <Badge tone={meta.tone}>{tr(locale, meta.zh, meta.en)}</Badge>
                    <div className="ml-auto flex shrink-0 items-baseline gap-2.5">
                      {row.landed_today > 0 && (
                        <span className="tnum text-micro text-success">
                          {tr(locale, `今日 +${row.landed_today}`, `+${row.landed_today} today`)}
                        </span>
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
                        row.status.kind === "halted"
                          ? "bg-destructive"
                          : pct === 100
                            ? "bg-success"
                            : "bg-info",
                      )}
                      style={{ width: `${pct}%` }}
                    />
                  </div>
                  {row.status.kind === "halted" && (
                    <p className="mt-1.5 truncate text-caption text-destructive">
                      {row.status.reason}
                    </p>
                  )}
                  {shown.length > 0 && (
                    <ul className="mt-2 space-y-1">
                      {shown.map((task) => {
                        const conflict = conflictText(
                          task.conflicts,
                          task.earlier_conflicts,
                          locale,
                        );
                        const disp = task.handler
                          ? handlerDisplay(task.handler, locale, now)
                          : null;
                        return (
                          <li
                            key={task.task_id ?? task.title}
                            className="flex min-w-0 items-baseline gap-2 text-caption"
                          >
                            <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">
                              {task.task_id !== null ? `T${task.task_id}` : "T?"}
                            </span>
                            <span className="min-w-0 flex-1 truncate text-foreground">
                              {task.title ?? tr(locale, "未命名任务", "untitled")}
                            </span>
                            {disp && (
                              <span
                                className={cx(
                                  "inline-flex shrink-0 items-center rounded px-1.5 py-0.5 text-micro font-medium ring-1 ring-inset",
                                  recoveryToneClass(disp.tone),
                                )}
                              >
                                {disp.label}
                              </span>
                            )}
                            {conflict && (
                              <span
                                className="min-w-0 max-w-[45%] truncate font-medium text-warning"
                                title={conflict}
                              >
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
                          {tr(
                            locale,
                            `还有 ${hiddenCount} 项进行中任务…`,
                            `+${hiddenCount} more in flight…`,
                          )}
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
              `待命：${quiet.map((r) => `${r.id !== null ? `#${r.id} ` : ""}${r.name}${r.status.kind === "paused" ? "（已暂停）" : ""}`).join("、")}`,
              `Idle: ${quiet.map((r) => `${r.id !== null ? `#${r.id} ` : ""}${r.name}${r.status.kind === "paused" ? " (paused)" : ""}`).join(", ")}`,
            )}
          {quiet.length > 0 && model.completed > 0 && " · "}
          {model.completed > 0 &&
            tr(locale, `${model.completed} 个已结束`, `${model.completed} closed`)}
        </p>
      )}
    </HomeCard>
  );
}

function remoteNodeLine(agent: AgentsSummary["items"][number]): string | null {
  const r = agent.remote;
  if (!r) return null;
  return (
    [r.node, [r.engine, r.model].filter(Boolean).join("/")].filter(Boolean).join(" · ") || null
  );
}

export function AgentsNowCard({
  model,
  onOpenAgent,
}: {
  model: AgentsSummary;
  onOpenAgent: (session: string) => void;
}) {
  const { locale } = useLocale();
  if (model.total === 0) return null;
  const rows = model.items.filter(
    (a) => a.bucket === "running" || a.bucket === "queued" || a.bucket === "waiting_human",
  );
  const idle = model.items.filter((a) => a.bucket === "idle");
  const unreachable = model.items.filter((a) => a.bucket === "unreachable");
  const foldedLine = (agents: typeof idle, label: string, tone: string, title?: string) =>
    agents.length > 0 && (
      <p
        className={cx(
          "text-caption",
          tone,
          (rows.length > 0 || tone === "text-warning") && "border-t border-surface-border pt-2",
        )}
        title={title}
      >
        {label}
        {agents.map((a, i) => (
          <span key={a.session_id}>
            {i > 0 && tr(locale, "、", ", ")}
            <button
              type="button"
              onClick={() => onOpenAgent(a.session_id)}
              className={cx("rounded-chip hover:text-foreground hover:underline", FOCUS_RING)}
            >
              {homeAgentName(a, locale)}
            </button>
            {a.since_ms !== null && ` ${sinceText(a.since_ms, locale)}`}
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
          {rows.map((agent) => {
            const nodeLine = remoteNodeLine(agent);
            const title = agent.task?.title ?? agent.label ?? tr(locale, "未绑定任务", "No task");
            return (
              <li key={agent.session_id}>
                <button
                  type="button"
                  onClick={() => onOpenAgent(agent.session_id)}
                  className={cx(
                    "-mx-2 grid w-[calc(100%+1rem)] grid-cols-1 items-baseline gap-x-3 rounded-control " +
                      "px-2 py-2 text-left hover:bg-surface-hover " +
                      "sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)_minmax(0,16rem)]",
                    FOCUS_RING_INSET,
                  )}
                >
                  <span className="inline-flex min-w-0 items-center gap-2">
                    <PixelGridLoader
                      tone={
                        agent.bucket === "running"
                          ? "success"
                          : agent.bucket === "queued"
                            ? "accent"
                            : "warning"
                      }
                      size="xs"
                    />
                    <span className="truncate text-label font-medium text-foreground">
                      {homeAgentName(agent, locale)}
                    </span>
                  </span>
                  <span className="flex min-w-0 flex-col gap-0.5">
                    <span className="truncate text-caption text-muted-foreground" title={title}>
                      {title}
                    </span>
                    {nodeLine && (
                      <span
                        className="truncate font-mono text-micro text-faint-foreground"
                        title={nodeLine}
                      >
                        {nodeLine}
                      </span>
                    )}
                  </span>
                  <span className="tnum flex min-w-0 items-center gap-1.5 text-caption text-foreground sm:justify-end">
                    <ToolChip
                      label={
                        agent.bucket === "waiting_human"
                          ? bucketWords(agent.bucket, locale)
                          : doingText(agent, locale)
                      }
                      tone="active"
                    />
                    {agent.since_ms !== null && (
                      <span className="shrink-0 text-faint-foreground">
                        {sinceText(agent.since_ms, locale)}
                      </span>
                    )}
                  </span>
                </button>
              </li>
            );
          })}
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
