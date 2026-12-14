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
  LINK_MUTED,
  ProgressBar,
  TONE_CHIP,
  TONE_DOT,
  cx,
  sinceText,
  useLinkHealth,
  useLocale,
  useNow,
  type Locale,
} from "../ui";

const TILE = cx(
  "block rounded-control border border-surface-border/70 bg-inset px-4 py-3 text-left transition-colors hover:bg-surface-hover",
  FOCUS_RING_INSET,
);
const PILL = "inline-flex max-w-full items-center truncate rounded-chip px-2 py-0.5 text-micro font-medium";

function StatusTile(p: {
  href?: string;
  onClick?: () => void;
  testId?: string;
  icon: ReactNode;
  label: string;
  figure: ReactNode;
  sub: ReactNode;
  subTitle?: string;
}) {
  const inner = (
    <>
      <div className="flex items-center gap-1.5 text-micro text-faint-foreground">
        {p.icon}
        <span className="truncate">{p.label}</span>
        <ArrowRight size={11} className="ml-auto shrink-0 text-faint-foreground" aria-hidden="true" />
      </div>
      {p.figure}
      <p className="tnum mt-0.5 truncate text-micro text-muted-foreground" title={p.subTitle}>
        {p.sub}
      </p>
    </>
  );
  return p.href ? (
    <a href={p.href} className={TILE} data-testid={p.testId}>
      {inner}
    </a>
  ) : (
    <button type="button" onClick={p.onClick} className={TILE} data-testid={p.testId}>
      {inner}
    </button>
  );
}

const MetricBar = (p: { label: string; value: string; pct: number | null; fill: string }) => (
  <>
    <div className="flex items-center justify-between gap-2">
      <span className="text-faint-foreground">{p.label}</span>
      <span className="text-foreground">{p.value}</span>
    </div>
    <ProgressBar pct={p.pct} fillClass={p.fill} />
  </>
);

const compactHeartbeatAge = (ms: number | null, locale: Locale): string =>
  ms === null || !Number.isFinite(ms) || ms <= 0 ? tr(locale, "未上报", "never") : relativeTime(ms, locale);

function nodeStateTone(node: HomeNodeSummary) {
  if (node.state === "lost" && nodeAvailability(node).kind === "intermittent") {
    return { dot: "bg-faint-foreground", zh: "离线/休眠", en: "Offline / asleep", text: "text-muted-foreground" };
  }
  if (node.state === "live") return { dot: TONE_DOT.ok, zh: "在线", en: "Live", text: "text-success" };
  if (node.state === "degraded") return { dot: TONE_DOT.warn, zh: "降级", en: "Degraded", text: "text-warning" };
  return { dot: TONE_DOT.fail, zh: "失联", en: "Lost", text: "text-destructive" };
}

function scrollActionRequired(e: MouseEvent<HTMLAnchorElement>, href: string) {
  if (href !== "#action-required") return;
  e.preventDefault();
  document.getElementById("action-required")?.scrollIntoView({ behavior: "smooth", block: "start" });
}

const SYSTEM_TONE_META = {
  degraded: { pill: TONE_CHIP.fail, icon: <ShieldAlert size={14} className="shrink-0 text-destructive" />, zh: "系统降级", en: "Degraded" },
  attention: { pill: TONE_CHIP.warn, icon: <CircleAlert size={14} className="shrink-0 text-warning" />, zh: "需要关注", en: "Attention" },
  healthy: { pill: TONE_CHIP.ok, icon: <CheckCircle2 size={14} className="shrink-0 text-success" />, zh: "运行正常", en: "Healthy" },
} as const;

export function SystemStatusHero(p: {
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
  const { status, cluster, alwaysOn, agents, missions, freshness = null, error = null, onShowMissions, onShowAgents } = p;
  const { locale, t } = useLocale();
  const linkHealth = useLinkHealth();
  const linkTone = deriveLinkTone(linkHealth);
  const toneMeta = SYSTEM_TONE_META[status.tone === "degraded" ? "degraded" : status.tone === "attention" ? "attention" : "healthy"];
  const nodes = clusterWords(cluster.topology, locale);
  const { memory, disk } = status.host_resources;
  const alwaysOnDown = alwaysOn.missing.length > 0;
  const incomplete = freshness?.incomplete ?? [];
  const safeReadError = sanitizeLinkError(error) ?? (error ? t("同步失败", "sync error") : null);
  const safeSseError = sanitizeLinkError(linkHealth.sseError);
  const safeLastError = sanitizeLinkError(linkHealth.lastError);
  const hasTransportIssue = linkTone !== "live";
  const hasDiagIssue = Boolean(safeReadError) || incomplete.length > 0 || hasTransportIssue;
  const hostSummary = [
    memory && t(`内存 ${gib(memory.available_bytes)}`, `Mem ${gib(memory.available_bytes)}`),
    disk && t(`磁盘 ${gib(disk.available_bytes)}`, `Disk ${gib(disk.available_bytes)}`),
  ]
    .filter(Boolean)
    .join(" · ");
  const diagLinkCls = cx(LINK_MUTED, "text-muted-foreground", FOCUS_RING);
  const waitPillCls = cx(PILL, TONE_CHIP.warn, "hover:underline", FOCUS_RING);

  return (
    <section
      aria-label={t("系统状态总览", "System status overview")}
      className="rounded-card border border-surface-border bg-surface p-4 shadow-card sm:p-5"
    >
      <div className="flex flex-wrap items-center gap-3 border-b border-surface-border pb-4">
        <div className="flex min-w-0 items-center gap-2">
          <Activity size={16} className="shrink-0 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-title-sm font-semibold text-foreground">{t("系统状态", "System Status")}</h2>
          <span
            data-testid="system-tone"
            className={cx("inline-flex items-center gap-1 rounded-chip px-2.5 py-0.5 text-caption font-semibold", toneMeta.pill)}
          >
            {toneMeta.icon}
            {t(toneMeta.zh, toneMeta.en)}
          </span>
        </div>
        {hostSummary && (
          <div className="ml-auto flex flex-wrap items-center gap-2">
            <a
              href="#/hardware"
              title={t("查看硬件与资源", "Open Hardware")}
              className={cx("tnum rounded-chip bg-inset px-2 py-0.5 text-micro text-muted-foreground hover:text-foreground", FOCUS_RING)}
            >
              {hostSummary}
            </a>
          </div>
        )}
      </div>

      {status.reasons.length > 0 && (
        <ul aria-label={t("原因", "Reasons")} data-testid="system-reasons" className="mt-4 flex flex-wrap gap-1.5">
          {status.reasons.map((reason, index) => {
            const words = reasonWords(reason, locale);
            const pill = cx(PILL, reasonTone(reason) === "degraded" ? TONE_CHIP.fail : TONE_CHIP.warn);
            return (
              <li key={`${reason.kind}:${index}`} className="min-w-0 max-w-full">
                {words.href ? (
                  <a
                    href={words.href}
                    title={words.text}
                    onClick={(e) => scrollActionRequired(e, words.href!)}
                    className={cx(pill, "hover:underline", FOCUS_RING)}
                  >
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

      <div
        data-testid="system-diagnostics"
        className={cx(
          "mt-4 flex flex-wrap items-center gap-1.5 rounded-control px-3 py-1.5 text-micro",
          safeReadError || linkTone === "offline"
            ? "border border-destructive/25 bg-fail-tint/60 text-destructive"
            : hasDiagIssue
              ? "border border-warning/25 bg-wait-tint/60 text-warning"
              : "bg-inset text-muted-foreground",
        )}
      >
        {!hasDiagIssue ? (
          <>
            <CheckCircle2 size={12} className="shrink-0 text-success" aria-hidden="true" />
            <span className="tnum">
              {t(
                `SSE 实时通道在线 · HTTP ${linkHealth.lastRttMs ?? "—"}ms · 全部数据源完整`,
                `SSE connected · HTTP ${linkHealth.lastRttMs ?? "—"}ms · All sources complete`,
              )}
            </span>
          </>
        ) : (
          <>
            {safeReadError && (
              <span className={cx(PILL, TONE_CHIP.fail)} title={safeReadError}>
                {t(`控制面拉取异常（${safeReadError}）`, `Control-plane read error (${safeReadError})`)}
              </span>
            )}
            {incomplete.map((entry) => {
              const err = sanitizeLinkError(entry.error);
              const label = err
                ? t(`数据源 ${entry.source} 未完整（${err}）`, `Source ${entry.source} incomplete (${err})`)
                : t(`数据源 ${entry.source} 暂未完整`, `Source ${entry.source} incomplete`);
              return entry.source === "nodes" || entry.source === "alerts" ? (
                <a key={entry.source} href="#/hardware" className={waitPillCls}>
                  {label}
                </a>
              ) : (
                <button
                  key={entry.source}
                  type="button"
                  onClick={entry.source === "missions" ? onShowMissions : onShowAgents}
                  className={waitPillCls}
                >
                  {label}
                </button>
              );
            })}
            {hasTransportIssue && (
              <span
                className={cx(PILL, linkTone === "offline" ? TONE_CHIP.fail : TONE_CHIP.warn)}
                title={safeSseError ?? safeLastError ?? undefined}
              >
                {linkTone === "offline"
                  ? t(
                      `链路离线（${safeSseError ?? safeLastError ?? "网络不可达"}）`,
                      `Link offline (${safeSseError ?? safeLastError ?? "unreachable"})`,
                    )
                  : linkTone === "slow"
                    ? t(
                        `接口响应偏慢 ${linkHealth.lastRttMs ?? linkHealth.avgRttMs ?? SLOW_RTT_MS}ms`,
                        `Slow API ${linkHealth.lastRttMs ?? linkHealth.avgRttMs ?? SLOW_RTT_MS}ms`,
                      )
                    : t(
                        `实时连接${linkHealth.sseState === "reconnecting" ? "重连中" : "建立中"}${safeSseError ? `（${safeSseError}）` : ""}`,
                        `SSE ${linkHealth.sseState}${safeSseError ? ` (${safeSseError})` : ""}`,
                      )}
              </span>
            )}
          </>
        )}
        <div className="ml-auto flex shrink-0 items-center gap-2 text-micro">
          <a href="#/hardware" className={diagLinkCls}>{t("节点硬件", "Hardware")}</a>
          <button type="button" onClick={onShowAgents} className={diagLinkCls}>{t("Agents 控制台", "Agents")}</button>
        </div>
      </div>

      <div className="mt-5 grid grid-cols-2 gap-3 lg:grid-cols-4">
        <StatusTile
          href="#/hardware"
          testId="tile-nodes"
          icon={<Server size={12} aria-hidden="true" />}
          label={t("节点", "Nodes")}
          figure={
            <div className={cx("tnum mt-1.5 text-display-sm font-semibold", nodes.warn ? "text-warning" : "text-foreground")}>
              {nodes.figure}
            </div>
          }
          sub={nodes.line}
          subTitle={nodes.line}
        />
        <StatusTile
          onClick={onShowAgents}
          testId="tile-always-on"
          icon={<CheckCircle2 size={12} aria-hidden="true" />}
          label={t("常驻进程", "Always-On")}
          figure={
            <div
              className={cx(
                "tnum mt-1.5 text-display-sm font-semibold",
                alwaysOn.expected === 0 ? "text-foreground" : alwaysOnDown ? "text-warning" : "text-success",
              )}
            >
              {alwaysOn.running}/{alwaysOn.expected}
            </div>
          }
          sub={
            alwaysOnDown
              ? t(`${alwaysOn.missing.length} 个未运行`, `${alwaysOn.missing.length} not running`)
              : alwaysOn.restarts_24h > 0
                ? t(`24h 自动重启 ${alwaysOn.restarts_24h} 次`, `${alwaysOn.restarts_24h} restarts in 24h`)
                : t("全部在线", "All up")
          }
        />
        <StatusTile
          onClick={onShowAgents}
          testId="tile-agents"
          icon={<Bot size={12} aria-hidden="true" />}
          label={t("活跃 Agents", "Active Agents")}
          figure={
            <div className="tnum mt-1.5 flex items-baseline gap-1.5">
              <span className="text-display-sm font-semibold text-foreground">{agents.running}</span>
              <span className="text-caption text-muted-foreground">{t("运行中", "working")}</span>
            </div>
          }
          sub={
            <>
              {t(`共 ${agents.total} · 空闲 ${agents.idle}`, `${agents.total} total · ${agents.idle} idle`)}
              {agents.waiting_human > 0 && (
                <span className="ml-1 font-medium text-warning">
                  · {t(`等你处理 ${agents.waiting_human}`, `${agents.waiting_human} need you`)}
                </span>
              )}
              {agents.unreachable > 0 && (
                <span className="ml-1 font-medium text-warning">
                  · {t(`失联 ${agents.unreachable}`, `${agents.unreachable} unreachable`)}
                </span>
              )}
            </>
          }
        />
        <StatusTile
          onClick={onShowMissions}
          icon={<Target size={12} aria-hidden="true" />}
          label={t("任务推进", "Tasks")}
          figure={
            <div className="tnum mt-1.5 flex items-baseline gap-1.5">
              <span className="text-display-sm font-semibold text-foreground">{missions.tasks.in_flight}</span>
              <span className="text-caption text-muted-foreground">{t("进行中", "in flight")}</span>
            </div>
          }
          sub={
            <>
              <span className={missions.tasks.landed_today > 0 ? "text-success" : undefined}>
                {t(`今日落地 ${missions.tasks.landed_today}`, `${missions.tasks.landed_today} landed today`)}
              </span>
              {missions.halted > 0 && (
                <span className="ml-1 font-medium text-destructive">
                  · {t(`${missions.halted} 个任务阻断`, `${missions.halted} halted`)}
                </span>
              )}
            </>
          }
        />
      </div>
    </section>
  );
}

export function ClusterNodesStrip(p: {
  cluster: ClusterNodesSummary;
  onShowHardware: (nodeName?: string) => void;
}) {
  const { cluster, onShowHardware } = p;
  const { locale, t } = useLocale();
  useNow(1_000);
  if (cluster.nodes.length === 0) return null;
  const cachedHardware = peekApi(hardwareUrl("24h", null), normalizeHardware);
  const hwByName = new Map<string, HardwareNode>((cachedHardware?.nodes ?? []).map((e) => [e.name, e]));
  const liveCount = cluster.nodes.filter((n) => n.state === "live").length;
  const allWell = cluster.nodes.every(
    (n) => n.state === "live" || (n.state === "lost" && nodeAvailability(n).kind === "intermittent"),
  );

  return (
    <HomeCard
      icon={<Server size={14} />}
      title={t("节点实时矩阵", "Cluster Nodes")}
      meta={
        <div className="flex items-center gap-2">
          <Badge tone={allWell ? "success" : "warning"}>
            {t(`${liveCount}/${cluster.nodes.length} 在线`, `${liveCount}/${cluster.nodes.length} live`)}
          </Badge>
          <Button
            variant="ghost"
            size="sm"
            onClick={() => onShowHardware()}
            iconRight={<ArrowRight size={12} aria-hidden="true" />}
          >
            {t("硬件监控", "Hardware")}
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
                "flex min-w-0 flex-col gap-2 rounded-control border border-surface-border/70",
                "bg-inset px-3 py-2.5 text-left transition-colors hover:bg-surface-hover",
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
                    ? t("控制面", "Control")
                    : nodeAvailability(node).kind === "intermittent"
                      ? t("间歇节点", "Intermittent")
                      : t("节点", "Worker")}
                </span>
              </div>
              <div className="tnum flex items-center justify-between gap-2 text-micro">
                <span className={cx("font-medium", tone.text)}>{t(tone.zh, tone.en)}</span>
                <span className="text-faint-foreground">
                  {t("心跳 ", "seen ")}
                  {compactHeartbeatAge(node.last_seen_ms, locale)}
                </span>
              </div>
              {hw ? (
                <div className="tnum space-y-1 border-t border-surface-border/60 pt-1.5 text-micro">
                  <MetricBar
                    label="CPU"
                    value={`${formatPct(hw.cpu_pct)}${hw.load1 !== null ? ` · load ${hw.load1.toFixed(2)}` : ""}`}
                    pct={hw.cpu_pct}
                    fill="bg-hw-cpu"
                  />
                  <MetricBar
                    label={t("内存", "Mem")}
                    value={`${formatPct(hw.mem_used_pct)}${hw.cores !== null ? ` · ${hw.cores}c` : ""}`}
                    pct={hw.mem_used_pct}
                    fill="bg-hw-mem"
                  />
                </div>
              ) : (
                <p className="border-t border-surface-border/60 pt-1.5 text-micro text-faint-foreground">
                  {t("点击查看 CPU 与内存曲线 →", "Open hardware metrics →")}
                </p>
              )}
            </button>
          );
        })}
      </div>
    </HomeCard>
  );
}

export function SupervisorCard(p: {
  supervisor: SupervisorSummary;
  onOpenAgent: (session: string) => void;
  onOpenMaster?: () => void;
}) {
  const { supervisor, onOpenAgent, onOpenMaster } = p;
  const { locale, t } = useLocale();
  const now = useNow(60_000);
  const [all, setAll] = useState(false);
  const { state } = supervisor;
  const badge = supervisorBadge(state, locale);
  const session = state.kind === "not_started" ? null : state.session_id;
  const notes = all ? supervisor.all_notes : supervisor.latest_notes;
  const hidden = supervisor.all_notes_count - supervisor.latest_notes.length;
  const since =
    state.kind === "active" || state.kind === "idle" || state.kind === "needs_human" ? state.since_ms : null;

  return (
    <HomeCard
      icon={<Crown size={14} />}
      title={t("主控状态", "Supervisor")}
      meta={
        <div className="flex items-center gap-1.5">
          {session && (
            <Button variant="ghost" size="sm" onClick={() => onOpenAgent(session)} iconRight={<ArrowRight size={12} aria-hidden="true" />}>
              {t("详情", "Open")}
            </Button>
          )}
          {onOpenMaster && (
            <Button variant="secondary" size="sm" onClick={onOpenMaster} icon={<MessageSquareText size={12} aria-hidden="true" />}>
              {t("发消息", "Message")}
            </Button>
          )}
        </div>
      }
    >
      <div data-testid="supervisor-card" data-state={state.kind} className="flex min-w-0 flex-wrap items-center gap-2">
        <Badge tone={badge.tone} live={state.kind === "active"}>{badge.label}</Badge>
        {state.kind !== "not_started" && (
          <span className="tnum min-w-0 truncate text-micro text-faint-foreground" title={state.session_id}>
            {state.host} · {state.session_id}
            {state.last_seen_ms !== null && ` · ${t("最近活动", "seen")} ${sinceText(state.last_seen_ms, locale)}`}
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
            <span>{t("主控留言", "From the supervisor")}</span>
          </div>
          <ul className="divide-y divide-surface-border">
            {notes.map((n, i) => {
              const states = n.tasks.map((tk) => `T${tk.id} ${tk.state}`).join(", ");
              const old = n.standing !== "current";
              return (
                <li key={`${n.at_ms}-${i}`} className="flex min-w-0 items-baseline gap-3 py-2 first:pt-0 last:pb-0">
                  <div className="min-w-0 flex-1">
                    <p className={cx("text-caption", old ? "text-muted-foreground" : "text-foreground", !all && "truncate")} title={n.text}>
                      {n.text}
                    </p>
                    {(old || states) && (
                      <p className="mt-0.5 text-micro text-faint-foreground">
                        {n.standing === "settled" ? t("已结束 · ", "Settled · ") : old ? t("较早 · ", "Earlier · ") : ""}
                        {states}
                      </p>
                    )}
                  </div>
                  {n.at_ms !== null && (
                    <span className="tnum shrink-0 text-caption text-faint-foreground">{relativeTime(n.at_ms, locale)}</span>
                  )}
                </li>
              );
            })}
          </ul>
        </div>
      )}
      {hidden > 0 && (
        <button
          type="button"
          onClick={() => setAll((v) => !v)}
          aria-expanded={all}
          className={cx("mt-2 text-micro", LINK_MUTED, FOCUS_RING)}
        >
          {all ? t("仅看最新", "Latest only") : t(`全部 ${supervisor.all_notes_count} 条留言`, `All ${supervisor.all_notes_count} notes`)}
        </button>
      )}
    </HomeCard>
  );
}

export function MissionCompletionCard(p: {
  model: MissionsSummary;
  onShowMissions: () => void;
  onOpenMission?: (missionId: number) => void;
}) {
  const { model, onShowMissions, onOpenMission } = p;
  const { locale, t } = useLocale();
  const now = useNow();
  const visible = model.items.filter(
    (r) => r.status.kind === "active" || r.status.kind === "halted" || r.total_tasks > 0,
  );
  const quiet = model.items.filter((r) => !visible.includes(r));

  return (
    <HomeCard
      icon={<Target size={14} />}
      title={t("任务完成度", "Mission Completion")}
      meta={
        <Button variant="ghost" size="sm" onClick={onShowMissions} iconRight={<ArrowRight size={12} aria-hidden="true" />}>
          {t("查看全部", "All")}
        </Button>
      }
    >
      {visible.length === 0 ? (
        <div className="space-y-1">
          <p className="text-caption text-muted-foreground">{t("当前没有进行中的任务。", "No active missions with tasks right now.")}</p>
          {model.completed > 0 && (
            <p className="text-micro text-faint-foreground">
              {t(`另有 ${model.completed} 个已关闭任务。`, `${model.completed} closed missions.`)}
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
                  onClick={() => (row.id !== null && onOpenMission ? onOpenMission(row.id) : onShowMissions())}
                  title={t("在项目中查看", "Open in Projects")}
                  className={cx(
                    "-mx-2 block w-[calc(100%+1rem)] rounded-control px-2 py-1.5 text-left hover:bg-surface-hover",
                    FOCUS_RING_INSET,
                  )}
                >
                  <div className="flex min-w-0 flex-wrap items-center gap-2">
                    <span className="min-w-0 truncate text-label font-semibold text-foreground">{row.name}</span>
                    <Badge tone={meta.tone}>{t(meta.zh, meta.en)}</Badge>
                    <div className="ml-auto flex shrink-0 items-baseline gap-2.5">
                      {row.landed_today > 0 && (
                        <span className="tnum text-micro text-success">
                          {t(`今日 +${row.landed_today}`, `+${row.landed_today} today`)}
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
                  <ProgressBar
                    pct={pct}
                    trackClass="mt-2 h-2 bg-inset"
                    fillClass={row.status.kind === "halted" ? "bg-destructive" : pct === 100 ? "bg-success" : "bg-info"}
                  />
                  {row.status.kind === "halted" && (
                    <p className="mt-1.5 truncate text-caption text-destructive">{row.status.reason}</p>
                  )}
                  {shown.length > 0 && (
                    <ul className="mt-2 space-y-1">
                      {shown.map((task) => {
                        const conflict = conflictText(task.conflicts, task.earlier_conflicts, locale);
                        const disp = task.handler ? handlerDisplay(task.handler, locale, now) : null;
                        return (
                          <li key={task.task_id ?? task.title} className="flex min-w-0 items-baseline gap-2 text-caption">
                            <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">
                              {task.task_id !== null ? `T${task.task_id}` : "T?"}
                            </span>
                            <span className="min-w-0 flex-1 truncate text-foreground">
                              {task.title ?? t("未命名任务", "untitled")}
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
                          {t(`还有 ${hiddenCount} 项进行中任务…`, `+${hiddenCount} more in flight…`)}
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
            t(
              `待命：${quiet.map((r) => `${r.id !== null ? `#${r.id} ` : ""}${r.name}${r.status.kind === "paused" ? "（已暂停）" : ""}`).join("、")}`,
              `Idle: ${quiet.map((r) => `${r.id !== null ? `#${r.id} ` : ""}${r.name}${r.status.kind === "paused" ? " (paused)" : ""}`).join(", ")}`,
            )}
          {quiet.length > 0 && model.completed > 0 && " · "}
          {model.completed > 0 && t(`${model.completed} 个已结束`, `${model.completed} closed`)}
        </p>
      )}
    </HomeCard>
  );
}

const remoteNodeLine = (agent: AgentsSummary["items"][number]): string | null =>
  agent.remote
    ? [agent.remote.node, [agent.remote.engine, agent.remote.model].filter(Boolean).join("/")].filter(Boolean).join(" · ") || null
    : null;

export function AgentsNowCard(p: { model: AgentsSummary; onOpenAgent: (session: string) => void }) {
  const { model, onOpenAgent } = p;
  const { locale, t } = useLocale();
  if (model.total === 0) return null;
  const rows = model.items.filter(
    (a) => a.bucket === "running" || a.bucket === "queued" || a.bucket === "waiting_human",
  );
  const idle = model.items.filter((a) => a.bucket === "idle");
  const unreachable = model.items.filter((a) => a.bucket === "unreachable");
  const foldedLine = (agents: typeof idle, label: string, tone: string, title?: string) =>
    agents.length > 0 && (
      <p
        className={cx("text-caption", tone, (rows.length > 0 || tone === "text-warning") && "border-t border-surface-border pt-2")}
        title={title}
      >
        {label}
        {agents.map((a, i) => (
          <span key={a.session_id}>
            {i > 0 && t("、", ", ")}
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
      title={t("运行中的 Agents", "Working now")}
      meta={<Badge tone="neutral" count={model.running} />}
    >
      {rows.length > 0 && (
        <ul className="divide-y divide-surface-border">
          {rows.map((agent) => {
            const nodeLine = remoteNodeLine(agent);
            const title = agent.task?.title ?? agent.label ?? t("未绑定任务", "No task");
            const loaderTone = agent.bucket === "running" ? "success" : agent.bucket === "queued" ? "accent" : "warning";
            return (
              <li key={agent.session_id}>
                <button
                  type="button"
                  onClick={() => onOpenAgent(agent.session_id)}
                  className={cx(
                    "-mx-2 grid w-[calc(100%+1rem)] grid-cols-1 items-baseline gap-x-3 rounded-control",
                    "px-2 py-2 text-left hover:bg-surface-hover",
                    "sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)_minmax(0,16rem)]",
                    FOCUS_RING_INSET,
                  )}
                >
                  <span className="inline-flex min-w-0 items-center gap-2">
                    <PixelGridLoader tone={loaderTone} size="xs" />
                    <span className="truncate text-label font-medium text-foreground">{homeAgentName(agent, locale)}</span>
                  </span>
                  <span className="flex min-w-0 flex-col gap-0.5">
                    <span className="truncate text-caption text-muted-foreground" title={title}>{title}</span>
                    {nodeLine && (
                      <span className="truncate font-mono text-micro text-faint-foreground" title={nodeLine}>
                        {nodeLine}
                      </span>
                    )}
                  </span>
                  <span className="tnum flex min-w-0 items-center gap-1.5 text-caption text-foreground sm:justify-end">
                    <ToolChip
                      label={agent.bucket === "waiting_human" ? bucketWords(agent.bucket, locale) : doingText(agent, locale)}
                      tone="active"
                    />
                    {agent.since_ms !== null && (
                      <span className="shrink-0 text-faint-foreground">{sinceText(agent.since_ms, locale)}</span>
                    )}
                  </span>
                </button>
              </li>
            );
          })}
        </ul>
      )}
      {foldedLine(idle, t("空闲：", "Idle: "), "text-faint-foreground")}
      {foldedLine(
        unreachable,
        t("失联：", "Unreachable: "),
        "text-warning",
        t(
          "没有 Bridge 在看它们：工厂循环停了，或主机断了。它们的引擎是否还在运行无从得知。",
          "No Bridge watches them: the factory loop is down or their host is cut off. Nothing can tell whether their engines still run.",
        ),
      )}
    </HomeCard>
  );
}
