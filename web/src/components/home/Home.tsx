import { memo, useEffect, useMemo, useState, type FormEvent, type ReactNode } from "react";
import {
  Activity,
  ArrowRight,
  Bot,
  CheckCircle2,
  ChevronDown,
  CircleAlert,
  Crown,
  HardDrive,
  MessageSquarePlus,
  MessageSquareText,
  SendHorizontal,
  Server,
  ShieldAlert,
  SlidersHorizontal,
  Target,
  Wrench,
} from "lucide-react";

import { fetchAlertHistory, postMaster, type Alert } from "../../api";
import { newKey, textProblem } from "../../input";
import { masterBody, masterVerdict } from "../../master";
import { formatPct, relativeTime } from "../../format";
import { formatMemBytes, type HardwareNode, type HardwareResponse } from "../../hardware";
import { storageBreakdown, type BackupsHealth, type StorageHealth } from "../../resources";
import { CRITIC_BRIEF_PATH, alertActionHint, alertTitle, conflictText, localizeHaltReason, taskLabelText } from "../../home";
import { handlerDisplay, recoveryToneClass, type HandlerKind } from "../../taskRecovery";
import {
  CELL_TONE_CLASS,
  MISSION_BADGE,
  adaptiveCellTier,
  bucketWords,
  buildSlotBlocks,
  clusterSlotTotals,
  clusterWords,
  diagnosticHref,
  doingText,
  formatNodeSlots,
  gib,
  groupOpsAlerts,
  homeAgentName,
  isOpsReason,
  nodeAvailability,
  opsHandlerLabel,
  opsPreviewText,
  reasonTone,
  reasonWords,
  slotSaturationTone,
  subjectWords,
  supervisorBadge,
  supervisorLine,
  type AgentsSummary,
  type AlwaysOnSummary,
  type AutoHandledAlert,
  type CellStatusTone,
  type ClusterNodesSummary,
  type HomeActionItem,
  type HomeFreshness,
  type HomeNodeSummary,
  type HomeSystemStatus,
  type MissionsSummary,
  type SupervisorSummary,
} from "../../homeModel";
import { deriveLinkTone, sanitizeLinkError, SLOW_RTT_MS } from "../../linkHealth";
import { tr } from "../../i18n";
import { HomeCard } from "../aui/HomeCard";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { PixelGridLoader, ToolChip } from "../BeautifulPrimitives";
import {
  BTN_INLINE,
  BTN_PRIMARY,
  BTN_SUBTLE,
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
  "sp-sheen group block rounded-control bg-inset/65 px-3 py-2 text-left hover:bg-surface-hover",
  FOCUS_RING_INSET,
);
const PILL = "inline-flex max-w-full items-center truncate rounded-chip px-2 py-0.5 text-micro font-medium";
const REVIEW_STATE_LABELS = new Set(["in review", "reported", "gating", "landing", "accepted"]);

function StatusTile(p: {
  href?: string;
  onClick?: () => void;
  testId?: string;
  icon: ReactNode;
  label: string;
  figure: ReactNode;
  figureTone?: string;
  sub: ReactNode;
  subTitle?: string;
}) {
  const inner = (
    <>
      <div className="flex items-center gap-1.5 text-micro text-faint-foreground">
        {p.icon}
        <span className="truncate">{p.label}</span>
        <ArrowRight
          size={11}
          className="ml-auto shrink-0 text-faint-foreground opacity-0 transition-opacity group-hover:opacity-100 group-focus-visible:opacity-100"
          aria-hidden="true"
        />
      </div>
      <div className={cx("tnum mt-1 truncate text-title-lg font-semibold leading-tight", p.figureTone ?? "text-foreground")}>
        {p.figure}
      </div>
      <p className="tnum mt-0.5 line-clamp-2 text-micro leading-snug text-muted-foreground" title={p.subTitle}>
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

const TASK_ROW_BTN = cx(
  "sp-touch-hit flex w-full min-w-0 items-center gap-2 rounded-control px-2 py-1.5 text-left text-caption transition-colors hover:bg-surface-hover pointer-coarse:min-h-9",
  FOCUS_RING_INSET,
);

function HeartbeatAge({ ms, locale }: { ms: number | null; locale: Locale }) {
  useNow(1_000);
  return ms === null || !Number.isFinite(ms) || ms <= 0 ? tr(locale, "未上报", "never") : relativeTime(ms, locale);
}

function SinceAge({ ms, locale }: { ms: number; locale: Locale }) {
  useNow(1_000);
  return sinceText(ms, locale);
}

const HandlerBadge = ({ disp }: { disp: { label: string; tone: "ok" | "info" | "wait" | "fail" } }) => (
  <span className={cx("inline-flex shrink-0 items-center rounded px-1.5 py-0.5 text-micro font-medium ring-1 ring-inset", recoveryToneClass(disp.tone))}>
    {disp.label}
  </span>
);

const AutoRetryHandlerBadge = ({ handler, locale }: { handler: Extract<HandlerKind, { kind: "auto_retry" }>; locale: Locale }) => (
  <HandlerBadge disp={handlerDisplay(handler, locale, useNow(1_000))} />
);

function nodeStateTone(node: HomeNodeSummary) {
  if (node.state === "lost" && nodeAvailability(node).kind === "intermittent") {
    return { dot: "bg-faint-foreground", zh: "离线/休眠", en: "Offline / asleep", text: "text-muted-foreground" };
  }
  if (node.state === "live") return { dot: TONE_DOT.ok, zh: "在线", en: "Live", text: "text-success" };
  if (node.state === "degraded") return { dot: TONE_DOT.warn, zh: "降级", en: "Degraded", text: "text-warning" };
  return { dot: TONE_DOT.fail, zh: "失联", en: "Lost", text: "text-destructive" };
}

export function AttentionEntryBanner(p: {
  items: readonly HomeActionItem[];
  actCount: number;
  supervisor: SupervisorSummary;
  onOpenInbox: (itemKey?: string | null) => void;
}) {
  const { items, actCount, supervisor, onOpenInbox } = p;
  const { locale, t } = useLocale();
  const now = useNow(60_000);
  const { activeCount, lead } = useMemo(() => {
    let activeCount = 0;
    let first: HomeActionItem | null = null;
    for (const i of items) {
      if (i.tone === "act" && i.attention.kind === "active") {
        activeCount += 1;
        if (!first) first = i;
      }
    }
    return { activeCount, lead: first };
  }, [items]);
  const count = Math.max(actCount, activeCount);
  if (count <= 0) return null;
  const words = lead ? subjectWords(lead, locale, now) : null;
  const supQuestion =
    lead &&
    supervisor.state.kind === "needs_human" &&
    lead.session_id === supervisor.state.session_id &&
    supervisor.state.question
      ? supervisor.state.question
      : null;
  const summary = supQuestion ?? (words ? [words.title, words.detail].filter(Boolean).join(" · ") : null);

  return (
    <section
      aria-label={t("待处理事项提醒", "Pending actions reminder")}
      data-testid="home-attention-banner"
      className="flex flex-col gap-2 rounded-card border border-warning/30 bg-wait-tint/70 px-3.5 py-2.5 shadow-card sm:flex-row sm:items-center sm:gap-x-2.5 sm:px-4"
    >
      <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1.5 sm:flex-nowrap">
        <span
          className={cx(
            "inline-flex h-6 shrink-0 items-center gap-1.5 rounded-chip px-2 text-caption font-semibold ring-1 ring-inset ring-warning/25",
            TONE_CHIP.warn,
          )}
        >
          <CircleAlert size={13} className="shrink-0" aria-hidden="true" />
          <span className="tnum">
            {t(`${count} 项待你处理`, `${count} item${count === 1 ? "" : "s"} waiting on you`)}
          </span>
        </span>
        {summary && (
          <span
            className="block w-full min-w-0 break-words text-body font-medium text-foreground sm:w-auto sm:flex-1 sm:truncate"
            title={summary}
          >
            {summary}
          </span>
        )}
      </div>
      <button
        type="button"
        data-testid="home-open-inbox"
        onClick={() => onOpenInbox(lead?.key ?? null)}
        className={cx(
          BTN_PRIMARY,
          "w-full shrink-0 sm:ml-auto sm:w-auto",
          FOCUS_RING,
        )}
      >
        <span>{supQuestion ? t("去回复", "Reply") : t("去待处理中心", "Open Inbox")}</span>
        <ArrowRight size={12} aria-hidden="true" />
      </button>
    </section>
  );
}

const SYSTEM_TONE_META = {
  degraded: { pill: TONE_CHIP.fail, icon: <ShieldAlert size={14} className="shrink-0 text-destructive" />, zh: "系统降级", en: "Degraded" },
  attention: { pill: TONE_CHIP.warn, icon: <CircleAlert size={14} className="shrink-0 text-warning" />, zh: "需要关注", en: "Attention" },
  recovering: { pill: TONE_CHIP.info, icon: <Wrench size={14} className="shrink-0 text-info" />, zh: "自动处置中", en: "Self-healing" },
  healthy: { pill: TONE_CHIP.ok, icon: <CheckCircle2 size={14} className="shrink-0 text-success" />, zh: "运行正常", en: "Healthy" },
} as const;

function OpsHandlingPanel({ items }: { items: readonly AutoHandledAlert[] }) {
  const { locale, t } = useLocale();
  const [historyOpen, setHistoryOpen] = useState(false);
  const [history, setHistory] = useState<Alert[] | null>(null);
  const [historyErr, setHistoryErr] = useState<string | null>(null);

  useEffect(() => {
    if (!historyOpen || history !== null) return;
    const ac = new AbortController();
    void fetchAlertHistory(ac.signal, "24h")
      .then((rows) => setHistory(rows))
      .catch((err) => {
        if (!ac.signal.aborted) setHistoryErr(err instanceof Error ? err.message : String(err));
      });
    return () => ac.abort();
  }, [historyOpen, history]);

  return (
    <div
      data-testid="ops-handling-panel"
      className="mt-2.5 w-full rounded-control border border-info/25 bg-inset/70 px-3 py-2.5 text-caption"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-micro font-medium text-muted-foreground">
          {t(
            "以下运维问题正由自动化链路分流、自愈并复验，仅需人工决策项会进入待处理中心。",
            "Automated ops handling is triaging, self-healing, and re-verifying these alerts; only owner decisions enter Inbox.",
          )}
        </span>
        <button
          type="button"
          onClick={() => setHistoryOpen((v) => !v)}
          className={cx("sp-touch-hit inline-flex h-6 items-center text-micro font-medium text-info hover:underline pointer-coarse:h-7", FOCUS_RING)}
        >
          {historyOpen ? t("收起近 24h 历史", "Hide 24h history") : t("查看近 24h 告警历史", "View 24h alert history")}
        </button>
      </div>
      <ul className="mt-2 divide-y divide-surface-border/70">
        {items.map((item) => {
          const hint = alertActionHint(item, locale);
          const detail = hint && !item.text.includes(CRITIC_BRIEF_PATH) ? (item.text ? `${item.text} · ${hint}` : hint) : item.text;
          return (
            <li key={item.key} className="flex flex-wrap items-baseline gap-2 py-1.5 first:pt-0 last:pb-0">
              <a href={diagnosticHref(item.kind)} className={cx("font-medium text-foreground hover:underline", FOCUS_RING)}>
                {alertTitle(item, null, locale)}
              </a>
              <span className={cx(PILL, TONE_CHIP.info)}>{opsHandlerLabel(item.handler, locale)}</span>
              {item.fired_at_ms !== null && <span className="tnum text-micro text-faint-foreground">{sinceText(item.fired_at_ms, locale)}</span>}
              {detail && <span className="min-w-0 flex-1 truncate text-micro text-muted-foreground" title={detail}>{detail}</span>}
            </li>
          );
        })}
      </ul>
      {historyOpen && (
        <div className="mt-2.5 border-t border-surface-border pt-2">
          {historyErr ? (
            <p className="text-micro text-destructive">{historyErr}</p>
          ) : history === null ? (
            <p className="text-micro text-faint-foreground">{t("正在读取近 24h 告警历史…", "Loading 24h alert history…")}</p>
          ) : history.length === 0 ? (
            <p className="text-micro text-faint-foreground">{t("近 24h 无告警记录。", "No alert records in the last 24h.")}</p>
          ) : (
            <ul className="max-h-44 space-y-1 overflow-y-auto text-micro">
              {history.slice(0, 20).map((row) => (
                <li key={`${row.key}:${row.fired_event_id}`} className="flex flex-wrap items-center gap-2">
                  <span className={cx(PILL, row.state === "cleared" ? TONE_CHIP.ok : TONE_CHIP.info)}>
                    {row.state === "cleared" ? t("已复验恢复", "Verified clear") : t("处置中", "Open")}
                  </span>
                  <span className="font-medium text-foreground">{alertTitle(row, null, locale)}</span>
                  <span className="tnum text-faint-foreground">{relativeTime(row.cleared_at_ms ?? row.fired_at_ms, locale)}</span>
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
    </div>
  );
}

export function SystemStatusHero(p: {
  compact?: boolean;
  bannerShown?: boolean;
  status: HomeSystemStatus;
  cluster: ClusterNodesSummary;
  alwaysOn: AlwaysOnSummary;
  agents: AgentsSummary;
  missions: MissionsSummary;
  freshness?: HomeFreshness | null;
  freshnessLabel?: string;
  error?: string | null;
  onShowMissions: () => void;
  onShowAgents: () => void;
}) {
  const { compact = false, bannerShown = false, status, cluster, alwaysOn, agents, missions, freshness = null, freshnessLabel = "", error = null, onShowMissions, onShowAgents } = p;
  const { locale, t } = useLocale();
  const [opsOpen, setOpsOpen] = useState(false);
  const linkHealth = useLinkHealth();
  const linkTone = deriveLinkTone(linkHealth);
  const opsHandling = status.ops_handling ?? [];
  const opsGroups = useMemo(() => groupOpsAlerts(status.reasons), [status.reasons]);
  const otherReasons = useMemo(
    () =>
      status.reasons.filter(
        (reason) => !isOpsReason(reason) && !(bannerShown && reason.kind === "human_action_needed"),
      ),
    [status.reasons, bannerShown],
  );
  const toneMeta = SYSTEM_TONE_META[status.tone] ?? SYSTEM_TONE_META.healthy;
  const nodes = clusterWords(cluster.topology, locale);
  const fleetSlots = useMemo(() => clusterSlotTotals(cluster.nodes), [cluster.nodes]);
  const { memory, disk } = status.host_resources;
  const alwaysOnDown = alwaysOn.missing.length > 0;
  const incomplete = freshness?.incomplete ?? [];
  const safeReadError = sanitizeLinkError(error) ?? (error ? t("同步失败", "sync error") : null);
  const safeSseError = sanitizeLinkError(linkHealth.sseError);
  const safeLastError = sanitizeLinkError(linkHealth.lastError);
  const isInitialConnecting =
    linkHealth.sseState === "connecting" &&
    linkHealth.lastFailureAt === null &&
    linkHealth.consecutiveFailures === 0;
  const hasTransportIssue = linkTone !== "live" && !isInitialConnecting;
  const hasDiagIssue = Boolean(safeReadError) || incomplete.length > 0 || hasTransportIssue;
  const hostSummary = [
    memory && t(`内存 ${gib(memory.available_bytes)}`, `Mem ${gib(memory.available_bytes)}`),
    disk && t(`磁盘 ${gib(disk.available_bytes)}`, `Disk ${gib(disk.available_bytes)}`),
  ]
    .filter(Boolean)
    .join(" · ");
  const diagLinkCls = cx(LINK_MUTED, "text-muted-foreground", FOCUS_RING);
  const waitPillCls = cx(PILL, TONE_CHIP.warn, "hover:underline", FOCUS_RING);
  const opsToggle = (label: string) => (
    <button
      type="button"
      data-testid="ops-handling-toggle"
      aria-expanded={opsOpen}
      onClick={() => setOpsOpen((v) => !v)}
      className={cx(
        "sp-press sp-touch-hit inline-flex h-7 shrink-0 cursor-pointer items-center gap-1 rounded-control border border-info/30 bg-info-tint/60 px-2.5 text-caption font-medium text-info transition-colors hover:bg-info-tint pointer-coarse:h-8",
        FOCUS_RING,
      )}
    >
      <span>{label}</span>
      <ChevronDown size={12} aria-hidden="true" className={cx("shrink-0 transition-transform", opsOpen && "rotate-180")} />
    </button>
  );

  if (compact && !hasDiagIssue && status.reasons.length === 0) {
    const statBtn = cx("sp-touch-hit tnum inline-flex h-6 items-center gap-1 rounded-control px-1.5 text-caption text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:h-7 pointer-coarse:px-2", FOCUS_RING);
    return (
      <section
        aria-label={t("系统状态总览", "System status overview")}
        data-testid="home-system-hero"
        className="rounded-card border border-surface-border bg-surface px-3 py-2 shadow-card sm:px-3.5"
      >
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1.5">
          <span
            data-testid="system-tone"
            className={cx("inline-flex shrink-0 items-center gap-1 rounded-chip px-2 py-0.5 text-caption font-semibold", toneMeta.pill)}
          >
            {toneMeta.icon}
            {t(toneMeta.zh, toneMeta.en)}
          </span>
          {opsHandling.length > 0 && opsToggle(t(`${opsHandling.length} 项运维自愈中`, `${opsHandling.length} auto-handling`))}
          <a href="#/hardware" data-testid="tile-nodes" title={nodes.line} className={statBtn}>
            <Server size={12} className="shrink-0 text-faint-foreground" aria-hidden="true" />
            <span className="font-semibold text-foreground">{nodes.figure}</span>
            <span>{t("节点", "nodes")}</span>
            <span className="sr-only">{nodes.line}</span>
          </a>
          <span className="text-surface-border" aria-hidden="true">·</span>
          <button type="button" onClick={onShowAgents} data-testid="tile-always-on" className={statBtn}>
            <span className="font-semibold text-success">{alwaysOn.running}/{alwaysOn.expected}</span>
            <span>{t("常驻", "always-on")}</span>
          </button>
          <span className="text-surface-border" aria-hidden="true">·</span>
          <button type="button" onClick={onShowAgents} data-testid="tile-agents" className={statBtn}>
            <span className="font-semibold text-foreground">
              {agents.running}
              {fleetSlots && fleetSlots.agent_total > 0 && <span className="font-normal text-faint-foreground">/{fleetSlots.agent_total}</span>}
            </span>
            <span>{t("运行中", "working")}</span>
          </button>
          {missions.tasks.landed_today > 0 && (
            <>
              <span className="text-surface-border" aria-hidden="true">·</span>
              <button type="button" onClick={onShowMissions} className={statBtn}>
                <span className="font-semibold text-success">
                  {t(`今日交付 ${missions.tasks.landed_today}`, `${missions.tasks.landed_today} landed`)}
                </span>
              </button>
            </>
          )}
          <div className="ml-auto flex flex-wrap items-center gap-2 text-micro text-faint-foreground">
            {hostSummary && (
              <a href="#/hardware" className={cx("tnum hidden rounded-chip bg-inset px-2 py-0.5 text-muted-foreground hover:text-foreground sm:inline-block", FOCUS_RING)}>
                {hostSummary}
              </a>
            )}
            {freshnessLabel && <span className="tnum hidden md:inline">{freshnessLabel}</span>}
            <a href="#/hardware" className={diagLinkCls}>{t("硬件", "Hardware")} →</a>
          </div>
        </div>
        {opsOpen && opsHandling.length > 0 && <OpsHandlingPanel items={opsHandling} />}
      </section>
    );
  }

  const showToneBadge = !(bannerShown && status.tone === "attention" && otherReasons.length === 0 && opsGroups.length === 0);

  return (
    <section
      aria-label={t("系统状态总览", "System status overview")}
      data-testid="home-system-hero"
      className="rounded-card border border-surface-border bg-surface p-3.5 shadow-card sm:p-4"
    >
      <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1.5">
        <div className="flex min-w-0 items-center gap-2">
          <Activity size={16} className="shrink-0 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-title font-semibold tracking-tight text-foreground">{t("系统状态", "System Status")}</h2>
          {showToneBadge && (
            <span
              data-testid="system-tone"
              className={cx("inline-flex h-6 items-center gap-1 rounded-chip px-2 text-caption font-semibold", toneMeta.pill)}
            >
              {toneMeta.icon}
              {t(toneMeta.zh, toneMeta.en)}
            </span>
          )}
        </div>
        {hostSummary && (
          <a
            href="#/hardware"
            title={t("查看硬件与资源", "Open Hardware")}
            className={cx(
              BTN_INLINE,
              "tnum max-w-full",
              showToneBadge ? "w-full justify-between sm:ml-auto sm:w-auto sm:justify-start" : "ml-auto",
              FOCUS_RING,
            )}
          >
            <span className="truncate">{hostSummary}</span>
            <ArrowRight size={11} className="shrink-0 opacity-65" aria-hidden="true" />
          </a>
        )}
      </div>

      {otherReasons.length > 0 && (
        <ul aria-label={t("原因", "Reasons")} data-testid="system-reasons" className="mt-2.5 flex flex-wrap gap-1.5">
          {otherReasons.map((reason, index) => {
            const words = reasonWords(reason, locale);
            const pill = cx(
              PILL,
              reason.kind === "human_action_needed"
                ? "border border-surface-border bg-inset text-muted-foreground"
                : reasonTone(reason) === "degraded"
                  ? TONE_CHIP.fail
                  : TONE_CHIP.warn,
              words.href && "sp-touch-hit h-6 pointer-coarse:h-7 pointer-coarse:px-2.5",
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

      {(opsGroups.length > 0 || opsHandling.length > 0) && (
        <div className="mt-2.5" data-testid="system-ops-alerts">
          <div
            className={cx(
              "flex flex-col gap-2 rounded-control border px-3 py-2 sm:flex-row sm:items-center sm:gap-3",
              opsGroups.length > 0 ? "border-warning/25 bg-wait-tint/40" : "border-surface-border bg-inset/50",
            )}
          >
            <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1 text-caption">
              {opsGroups.length > 0 && (
                <>
                  <span className={cx(PILL, TONE_CHIP.warn, "h-6 shrink-0")}>
                    {t(`${opsGroups.length} 类运维告警`, `${opsGroups.length} ops alert${opsGroups.length === 1 ? "" : "s"}`)}
                  </span>
                  <span className="min-w-0 break-words font-medium text-foreground line-clamp-2 sm:line-clamp-none sm:truncate" title={opsPreviewText(opsGroups, locale)}>
                    {opsPreviewText(opsGroups, locale)}
                  </span>
                </>
              )}
              {opsGroups.length === 0 && opsHandling.length > 0 &&
                opsToggle(t(`${opsHandling.length} 项运维自愈中`, `${opsHandling.length} auto-handling`))}
            </div>
            <div className="flex flex-wrap items-center gap-2 sm:shrink-0">
              {opsGroups.length > 0 && opsHandling.length > 0 &&
                opsToggle(t(`另有 ${opsHandling.length} 项运维自愈中`, `${opsHandling.length} more auto-handling`))}
              <a
                href="#/inbox"
                data-testid="home-ops-inbox-link"
                className={cx(bannerShown ? BTN_SUBTLE : BTN_PRIMARY, "ml-auto justify-center gap-1 sm:ml-0", FOCUS_RING)}
              >
                <span>{t("统一查看与处置", "View & handle in Inbox")}</span>
                <ArrowRight size={12} aria-hidden="true" />
              </a>
            </div>
          </div>
          {opsOpen && opsHandling.length > 0 && <OpsHandlingPanel items={opsHandling} />}
        </div>
      )}

      {hasDiagIssue && (
        <div
          data-testid="system-diagnostics"
          className={cx(
            "mt-2.5 flex flex-wrap items-center gap-1.5 rounded-control px-3 py-1.5 text-micro",
            safeReadError || linkTone === "offline"
              ? "border border-destructive/25 bg-fail-tint/60 text-destructive"
              : "border border-warning/25 bg-wait-tint/60 text-warning",
          )}
        >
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
        </div>
      )}

      <div className="mt-3 grid grid-cols-2 gap-2.5 lg:grid-cols-4">
        <StatusTile
          href="#/hardware"
          testId="tile-nodes"
          icon={<Server size={12} aria-hidden="true" />}
          label={cluster.topology.kind === "cluster" ? t("工作节点", "Workers") : t("节点", "Nodes")}
          figure={nodes.figure}
          figureTone={nodes.warn ? "text-warning" : "text-foreground"}
          sub={nodes.line}
          subTitle={nodes.line}
        />
        <StatusTile
          onClick={onShowAgents}
          testId="tile-always-on"
          icon={<CheckCircle2 size={12} aria-hidden="true" />}
          label={t("常驻进程", "Always-On")}
          figure={`${alwaysOn.running}/${alwaysOn.expected}`}
          figureTone={
            alwaysOn.expected === 0 ? "text-foreground" : alwaysOnDown ? "text-warning" : "text-success"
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
          figure={fleetSlots && fleetSlots.agent_total > 0 ? `${agents.running}/${fleetSlots.agent_total}` : agents.running}
          sub={
            <>
              {t(`运行中 · 共 ${agents.total}`, `working · ${agents.total} total`)}
              {agents.unreachable > 0 && (
                <span className="ml-1 font-medium text-warning">
                  · {t(`失联 ${agents.unreachable}`, `${agents.unreachable} unreachable`)}
                </span>
              )}
              {!bannerShown && agents.waiting_human > 0 && (
                <span className="ml-1 font-medium text-warning">
                  · {t(`等你处理 ${agents.waiting_human}`, `${agents.waiting_human} need you`)}
                </span>
              )}
              {agents.idle > 0 && (
                <span className="ml-1">· {t(`空闲 ${agents.idle}`, `${agents.idle} idle`)}</span>
              )}
              {fleetSlots && fleetSlots.gate_total > 0 && (
                <span className="ml-1 text-faint-foreground">· Gate {fleetSlots.gate_used}/{fleetSlots.gate_total}</span>
              )}
            </>
          }
          subTitle={[
            t(`运行中 · 共 ${agents.total}`, `working · ${agents.total} total`),
            agents.unreachable > 0 ? t(`失联 ${agents.unreachable}`, `${agents.unreachable} unreachable`) : null,
            !bannerShown && agents.waiting_human > 0 ? t(`等你处理 ${agents.waiting_human}`, `${agents.waiting_human} need you`) : null,
            agents.idle > 0 ? t(`空闲 ${agents.idle}`, `${agents.idle} idle`) : null,
            fleetSlots && fleetSlots.gate_total > 0 ? `Gate ${fleetSlots.gate_used}/${fleetSlots.gate_total}` : null,
          ].filter(Boolean).join(" · ")}
        />
        <StatusTile
          onClick={onShowMissions}
          icon={<Target size={12} aria-hidden="true" />}
          label={t("交付进展", "Delivery")}
          figure={missions.tasks.in_flight}
          sub={
            <>
              <span>{t("进行中", "in flight")}</span>
              {missions.tasks.landed_today > 0 && (
                <span className="text-success">
                  {" · "}
                  {t(`今日交付 ${missions.tasks.landed_today}`, `${missions.tasks.landed_today} landed today`)}
                </span>
              )}
              {missions.halted > 0 && (
                <span className="ml-1 font-medium text-destructive">
                  · {t(`${missions.halted} 个阻断`, `${missions.halted} halted`)}
                </span>
              )}
            </>
          }
          subTitle={
            missions.tasks.landed_today > 0
              ? t(`进行中 · 今日交付 ${missions.tasks.landed_today}`, `in flight · ${missions.tasks.landed_today} landed today`)
              : t("进行中", "in flight")
          }
        />
      </div>
    </section>
  );
}

export function QuickRequestBar(p: {
  missions: MissionsSummary["items"];
  onOpenDetailed?: (missionId: number | null) => void;
  onOpenMission?: (missionId: number) => void;
}) {
  const { missions, onOpenDetailed, onOpenMission } = p;
  const { t } = useLocale();
  const { selectable, byId, defaultId } = useMemo(() => {
    const list: Array<MissionsSummary["items"][number] & { id: number }> = [];
    const map = new Map<number, MissionsSummary["items"][number] & { id: number }>();
    let activeId: number | null = null;
    for (const m of missions) {
      if (m.id === null) continue;
      const item = m as MissionsSummary["items"][number] & { id: number };
      list.push(item);
      map.set(item.id, item);
      if (activeId === null && item.status.kind === "active") activeId = item.id;
    }
    return { selectable: list, byId: map, defaultId: activeId ?? list[0]?.id ?? null };
  }, [missions]);
  const [missionId, setMissionId] = useState<number | null>(defaultId);
  const [prompt, setPrompt] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [sent, setSent] = useState<{ missionId: number | null; woke: boolean } | null>(null);

  const effectiveId = missionId !== null && byId.has(missionId) ? missionId : defaultId;
  const chosen = effectiveId !== null ? (byId.get(effectiveId) ?? null) : null;

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    const problem = textProblem(prompt);
    if (problem) {
      setError(problem);
      return;
    }
    setBusy(true);
    setError(null);
    setSent(null);
    const context = chosen ? ({ kind: "mission", id: chosen.id, title: chosen.name } as const) : undefined;
    try {
      const reply = await postMaster(masterBody(prompt.trim(), "auto", newKey(), context));
      const verdict = masterVerdict(reply.status, reply.body);
      if (verdict.state === "sent") {
        setPrompt("");
        setSent({ missionId: chosen?.id ?? null, woke: verdict.woke });
      } else {
        setError(verdict.error);
      }
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : t("下发失败，请稍后重试。", "Dispatch failed; please retry."));
    } finally {
      setBusy(false);
    }
  };

  const multiline = prompt.includes("\n") || prompt.length > 72;

  return (
    <section
      aria-label={t("快速下需求", "Quick requirement dispatch")}
      data-testid="home-quick-request"
      className="rounded-card border border-surface-border bg-surface shadow-card transition-[border-color,box-shadow] focus-within:border-ring/60 focus-within:shadow-raised"
    >
      <form
        onSubmit={(e) => void submit(e)}
        className={cx(
          "flex gap-2 p-2.5 sm:px-3 sm:py-2",
          multiline ? "flex-col" : "flex-col md:flex-row md:items-center",
        )}
      >
        <div className="flex min-w-0 flex-1 items-center gap-2 px-1">
          <MessageSquarePlus size={14} className="shrink-0 text-accent-ink" aria-hidden="true" />
          <textarea
            rows={multiline ? 3 : 1}
            value={prompt}
            onChange={(e) => {
              setPrompt(e.target.value);
              if (error) setError(null);
              if (sent) setSent(null);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                e.preventDefault();
                if (prompt.trim() !== "") void submit(e);
              }
            }}
            placeholder={t(
              "给主控下需求：描述目标或验收条件…",
              "Dispatch a goal or acceptance criteria…",
            )}
            className="block min-h-7 w-full resize-none bg-transparent py-1 text-label leading-snug text-foreground placeholder:truncate placeholder:text-faint-foreground focus:outline-none"
          />
        </div>
        <div
          className={cx(
            "flex shrink-0 items-center gap-1.5",
            multiline
              ? "border-t border-surface-border/70 pt-2"
              : "border-t border-surface-border/60 pt-2 md:border-t-0 md:pt-0",
          )}
        >
          {selectable.length > 0 && (
            <select
              aria-label={t("所属项目", "Project")}
              value={effectiveId ?? ""}
              onChange={(e) => {
                setMissionId(e.target.value ? Number(e.target.value) : null);
                setSent(null);
              }}
              className={cx(
                "h-8 min-w-0 max-w-40 truncate rounded-control border border-surface-border bg-inset px-2 text-caption font-medium text-foreground transition-colors hover:border-border-strong pointer-coarse:h-9",
                FOCUS_RING,
              )}
            >
              {selectable.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.name}
                </option>
              ))}
              <option value="">{t("自动路由", "Auto route")}</option>
            </select>
          )}
          {onOpenDetailed && (
            <button
              type="button"
              onClick={() => onOpenDetailed(effectiveId)}
              title={t("打开完整需求表单与项目策略", "Open full request drawer & policy")}
              aria-label={t("策略与详单", "Options")}
              className={cx(
                BTN_SUBTLE,
                "h-8 px-2 pointer-coarse:h-9",
                FOCUS_RING,
              )}
            >
              <SlidersHorizontal size={13} aria-hidden="true" />
              <span className="hidden sm:inline">{t("详单", "Options")}</span>
            </button>
          )}
          <button
            type="submit"
            disabled={busy || prompt.trim() === ""}
            className={cx(BTN_PRIMARY, "ml-auto shrink-0 md:ml-0", FOCUS_RING)}
          >
            <SendHorizontal size={12} aria-hidden="true" />
            {busy ? t("派发中…", "Sending…") : t("派发", "Dispatch")}
          </button>
        </div>
      </form>
      {error && (
        <p role="alert" className="border-t border-surface-border px-3.5 py-2 text-caption text-destructive">
          {error}
        </p>
      )}
      {sent && (
        <p role="status" className="flex flex-wrap items-center gap-2 border-t border-surface-border px-3.5 py-2 text-caption text-success">
          <CheckCircle2 size={13} className="shrink-0" aria-hidden="true" />
          <span>
            {sent.woke
              ? t("已唤醒主控并下发需求。", "Woke Master and dispatched request.")
              : t("需求已下发给主控，可在项目中跟进进展与交付。", "Dispatched to Master; track progress and delivery in Projects.")}
          </span>
          {sent.missionId !== null && onOpenMission && (
            <button
              type="button"
              onClick={() => onOpenMission(sent.missionId!)}
              className={cx("ml-auto inline-flex items-center gap-1 rounded-chip font-medium text-accent-ink hover:underline", FOCUS_RING)}
            >
              {t("查看项目进展", "Open project")}
              <ArrowRight size={11} aria-hidden="true" />
            </button>
          )}
        </p>
      )}
    </section>
  );
}

export const StoragePulseStrip = memo(function StoragePulseStrip(p: { storage: StorageHealth | null | undefined; backups?: BackupsHealth | null }) {
  const { locale, t } = useLocale();
  const now = useNow(60_000);
  const items: Array<{ id: string; label: string; value: string; detail?: string; warn?: boolean }> = [];
  if (p.storage) {
    const s = storageBreakdown(p.storage, p.backups);
    if (s.daysLeft !== null || s.freeBytes !== null) {
      items.push({
        id: "runway",
        label: s.daysLeft !== null ? t("磁盘可用", "Disk runway") : t("磁盘剩余", "Disk free"),
        value: s.daysLeft !== null ? t(`约 ${Math.round(s.daysLeft)} 天`, `~${Math.round(s.daysLeft)}d`) : formatMemBytes(s.freeBytes),
        detail: s.daysLeft !== null && s.freeBytes !== null ? t(`剩余 ${formatMemBytes(s.freeBytes)}`, `${formatMemBytes(s.freeBytes)} free`) : undefined,
        warn: s.daysLeft !== null && s.daysLeft < 14,
      });
    }
    if (s.pgBytes !== null) {
      const topTable = s.topTables[0]?.name;
      items.push({
        id: "pg",
        label: "PostgreSQL",
        value: formatMemBytes(s.pgBytes),
        detail: topTable ? t(`最大表 ${topTable}`, `Top: ${topTable}`) : undefined,
      });
    }
    if (s.workspaces?.totalBytes != null) {
      items.push({
        id: "workspaces",
        label: t("工作区占用", "Workspaces"),
        value: formatMemBytes(s.workspaces.totalBytes),
        detail: s.workspaces.count != null ? t(`${s.workspaces.count} 个工作区`, `${s.workspaces.count} workspaces`) : undefined,
      });
    }
    if (s.lastBackupAtMs !== null) {
      const parts = [
        s.dumpAtMs !== null ? `Dump ${relativeTime(s.dumpAtMs, locale, now)}` : null,
        s.bundleAtMs !== null ? `Bundle ${relativeTime(s.bundleAtMs, locale, now)}` : null,
      ].filter(Boolean).join(" · ");
      items.push({
        id: "backups",
        label: t("最近备份", "Latest backup"),
        value: relativeTime(s.lastBackupAtMs, locale, now),
        detail: parts || undefined,
      });
    }
  }
  if (items.length === 0) return null;
  return (
    <section
      aria-label={t("存储与备份", "Storage & backups")}
      data-testid="home-storage-pulse"
      className="rounded-card border border-surface-border bg-surface px-3.5 py-2.5 shadow-card"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="flex items-center gap-1.5 text-caption font-semibold text-foreground">
          <HardDrive size={13} className="text-muted-foreground" aria-hidden="true" />
          {t("存储与备份", "Storage & backups")}
        </span>
        <a href="#/hardware" className={cx("inline-flex items-center gap-1 text-caption font-medium text-muted-foreground hover:text-foreground", FOCUS_RING)}>
          {t("硬件与存储", "Hardware & storage")}
          <ArrowRight size={12} aria-hidden="true" />
        </a>
      </div>
      <ul className="mt-2 grid grid-cols-2 gap-1.5 sm:flex sm:flex-wrap sm:items-center sm:gap-x-2.5 sm:gap-y-1.5">
        {items.map((item) => (
          <li key={item.id} data-testid={`pulse-storage-${item.id}`} className="min-w-0">
            <a
              href="#/hardware"
              title={item.detail ? `${item.label} · ${item.value} · ${item.detail}` : `${item.label} · ${item.value}`}
              className={cx("flex flex-wrap items-baseline gap-x-1.5 rounded-control bg-inset px-2.5 py-1.5 text-caption hover:bg-surface-hover sm:py-1", FOCUS_RING)}
            >
              <span className="text-muted-foreground">{item.label}</span>
              <span className={cx("tnum font-semibold", item.warn ? "text-warning" : "text-foreground")}>{item.value}</span>
              {item.detail && <span className="tnum hidden text-micro text-muted-foreground lg:inline">{item.detail}</span>}
            </a>
          </li>
        ))}
      </ul>
    </section>
  );
});

function SlotBlocksRow({ label, used, total, maxBlocks, baseFill }: { label: string; used: number; total: number; maxBlocks: number; baseFill: string }) {
  const { totalBlocks, filledBlocks } = buildSlotBlocks(used, total, maxBlocks);
  const sat = slotSaturationTone(used, total);
  const fill = sat === "bad" ? "bg-fail-mark" : sat === "warn" ? "bg-wait-mark" : baseFill;
  return (
    <div className="flex items-center gap-2 text-micro">
      <span className="w-10 shrink-0 text-faint-foreground">{label}</span>
      <div className="flex min-w-0 flex-1 items-center gap-0.5" aria-hidden="true">
        {Array.from({ length: totalBlocks }, (_, idx) => (
          <span key={idx} className={cx("h-2 flex-1 rounded-[2px]", idx < filledBlocks ? fill : "bg-muted/80")} />
        ))}
      </div>
      <span className="tnum w-11 shrink-0 text-right font-mono text-foreground">{used}/{total}</span>
    </div>
  );
}

const TASK_ATTENTION_LABELS = new Set(["stuck", "revise", "sent back"]);
const TASK_QUEUED_LABELS = new Set(["waiting for its worker", "gating", "landing"]);
const TASK_WORKING_LABELS = new Set(["in work", "in_progress", "delivered", "assigned", "in review", "reported", "accepted"]);

const agentCellTone = (b: AgentsSummary["items"][number]["bucket"]): CellStatusTone =>
  b === "waiting_human" ? "attention" : b === "unreachable" ? "error" : b === "running" ? "working" : b === "queued" ? "queued" : "idle";

export const taskCellTone = (tk: MissionsSummary["items"][number]["in_flight"][number]): CellStatusTone =>
  tk.state_label === "aborted at budget"
    ? "error"
    : tk.conflicts > 0 || tk.handler || TASK_ATTENTION_LABELS.has(tk.state_label)
      ? "attention"
      : TASK_QUEUED_LABELS.has(tk.state_label)
        ? "queued"
        : TASK_WORKING_LABELS.has(tk.state_label)
          ? "working"
          : "idle";

export const ClusterNodesStrip = memo(function ClusterNodesStrip(p: {
  cluster: ClusterNodesSummary;
  agents?: AgentsSummary;
  onShowHardware: (nodeName?: string) => void;
}) {
  const { cluster, agents, onShowHardware } = p;
  const { locale, t } = useLocale();
  const [cachedHardware, setCachedHardware] = useState<HardwareResponse | null>(null);
  useEffect(() => {
    if (cluster.nodes.length === 0) return;
    let active = true;
    void import("../../hardware").then(({ peekHardware }) => {
      if (active) setCachedHardware(peekHardware());
    }).catch(() => undefined);
    return () => {
      active = false;
    };
  }, [cluster.nodes.length]);
  const hwByName = useMemo(() => new Map<string, HardwareNode>((cachedHardware?.nodes ?? []).map((e) => [e.name, e])), [cachedHardware]);
  const agentsByNode = useMemo(() => {
    const map = new Map<string, { running: number; queued: number; attention: number; error: number }>();
    for (const a of agents?.items ?? []) {
      const nodeKey = a.remote?.node ?? (a.role.kind === "supervisor" ? "control" : "local");
      const entry = map.get(nodeKey) ?? { running: 0, queued: 0, attention: 0, error: 0 };
      if (a.bucket === "running") entry.running += 1;
      else if (a.bucket === "queued") entry.queued += 1;
      else if (a.bucket === "waiting_human") entry.attention += 1;
      else if (a.bucket === "unreachable") entry.error += 1;
      map.set(nodeKey, entry);
    }
    return map;
  }, [agents?.items]);
  const { liveCount, allWell, fleetSlots, fleetSlotsText, sortedNodes } = useMemo(() => {
    let live = 0;
    let well = true;
    for (const n of cluster.nodes) {
      if (n.state === "live") live += 1;
      else if (!(n.state === "lost" && nodeAvailability(n).kind === "intermittent")) well = false;
    }
    const totals = clusterSlotTotals(cluster.nodes);
    const rank = (n: HomeNodeSummary) => (n.state === "lost" ? 0 : n.state === "degraded" ? 1 : n.kind === "worker" ? 2 : 3);
    const cap = (n: HomeNodeSummary) => (n.slots ? n.slots.agent_total + n.slots.gate_total : 0);
    const sorted = [...cluster.nodes].sort((a, b) => rank(a) - rank(b) || cap(b) - cap(a) || a.name.localeCompare(b.name));
    return { liveCount: live, allWell: well, fleetSlots: totals, fleetSlotsText: formatNodeSlots(totals), sortedNodes: sorted };
  }, [cluster.nodes]);
  if (cluster.nodes.length === 0) return null;
  const fleetSat = fleetSlots ? slotSaturationTone(fleetSlots.agent_used + fleetSlots.gate_used, fleetSlots.agent_total + fleetSlots.gate_total) : "ok";
  const gridCls =
    sortedNodes.length === 1
      ? "grid-cols-1"
      : sortedNodes.length === 2
        ? "grid-cols-1 sm:grid-cols-2"
        : sortedNodes.length === 3
          ? "grid-cols-1 sm:grid-cols-2 lg:grid-cols-3"
          : sortedNodes.length <= 8
            ? "grid-cols-1 sm:grid-cols-2 lg:grid-cols-4"
            : "grid-cols-2 sm:grid-cols-3 lg:grid-cols-4 xl:grid-cols-6";

  return (
    <HomeCard
      icon={<Server size={14} />}
      title={t("节点实时矩阵", "Cluster Nodes")}
      meta={
        <div className="flex shrink-0 items-center gap-1.5 whitespace-nowrap">
          <Badge tone={allWell ? "success" : "warning"}>{t(`${liveCount}/${sortedNodes.length} 在线`, `${liveCount}/${sortedNodes.length} live`)}</Badge>
          <Button variant="ghost" size="sm" onClick={() => onShowHardware()} iconRight={<ArrowRight size={12} aria-hidden="true" />}>
            {t("硬件监控", "Hardware")}
          </Button>
        </div>
      }
    >
      {fleetSlotsText && (
        <div className="mb-2.5 flex flex-wrap items-center justify-between gap-2 text-micro">
          <span className="text-muted-foreground">{t("全网槽位", "Fleet slots")}</span>
          <Badge tone={fleetSat === "bad" ? "danger" : fleetSat === "warn" ? "warning" : "neutral"}>
            <span className="tnum font-mono" data-testid="cluster-slots-total">{fleetSlotsText}</span>
          </Badge>
        </div>
      )}
      <div className={cx("grid gap-2.5", gridCls)}>
        {sortedNodes.map((node) => {
          const tone = nodeStateTone(node);
          const hw = hwByName.get(node.name) ?? null;
          const slotLine = formatNodeSlots(node.slots);
          const dist = agentsByNode.get(node.name);
          const hwParts = hw ? [`CPU ${formatPct(hw.cpu_pct)}`, `${t("内存", "Mem")} ${formatPct(hw.mem_used_pct)}`, hw.cores !== null ? `${hw.cores}c` : null].filter(Boolean) : [];
          return (
            <button key={node.name} type="button" onClick={() => onShowHardware(node.name)} className={cx("cv-auto sp-sheen group flex min-h-11 min-w-0 flex-col gap-2 rounded-control bg-inset/70 px-3 py-2.5 text-left hover:bg-surface-hover", FOCUS_RING_INSET)}>
              <div className="flex min-w-0 items-center gap-1.5">
                <span className="relative flex size-2 shrink-0" aria-hidden="true">
                  {node.state === "live" && <span className="absolute inline-flex size-full animate-spawn-pulse rounded-full bg-ok-mark/50" />}
                  <span className={cx("relative inline-flex size-2 rounded-full", tone.dot)} />
                </span>
                <span className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground" title={node.name}>{node.name}</span>
                <span className="tnum shrink-0 text-micro text-faint-foreground"><HeartbeatAge ms={node.last_seen_ms} locale={locale} /></span>
              </div>
              {node.slots && slotLine && (
                <div data-testid="node-slots" className="space-y-1 border-t border-surface-border/60 pt-1.5" title={slotLine}>
                  <span className="sr-only">{slotLine}</span>
                  {node.slots.agent_total > 0 && <SlotBlocksRow label="Agent" used={node.slots.agent_used} total={node.slots.agent_total} maxBlocks={20} baseFill="bg-ok-mark" />}
                  {node.slots.gate_total > 0 && <SlotBlocksRow label="Gate" used={node.slots.gate_used} total={node.slots.gate_total} maxBlocks={12} baseFill="bg-info" />}
                </div>
              )}
              {dist && (dist.running + dist.queued + dist.attention + dist.error > 0) && (
                <div className="tnum flex flex-wrap items-center gap-x-2 gap-y-0.5 text-micro text-muted-foreground">
                  {dist.running > 0 && <span className="inline-flex items-center gap-1"><span className="size-1.5 rounded-full bg-ok-mark" aria-hidden="true" />{dist.running} {t("运行", "run")}</span>}
                  {dist.queued > 0 && <span className="inline-flex items-center gap-1"><span className="size-1.5 rounded-full bg-info" aria-hidden="true" />{dist.queued} {t("排队", "q")}</span>}
                  {dist.attention > 0 && <span className="inline-flex items-center gap-1 text-warning"><span className="size-1.5 rounded-full bg-wait-mark" aria-hidden="true" />{dist.attention} {t("关注", "attn")}</span>}
                  {dist.error > 0 && <span className="inline-flex items-center gap-1 text-destructive"><span className="size-1.5 rounded-full bg-fail-mark" aria-hidden="true" />{dist.error} {t("异常", "err")}</span>}
                </div>
              )}
              {(hwParts.length > 0 || !node.slots) && (
                <div className="tnum mt-auto flex items-center justify-between gap-2 border-t border-surface-border/60 pt-1 text-micro text-faint-foreground">
                  <span className={cx(!hwParts.length && tone.text)}>{hwParts.length ? hwParts.join(" · ") : t(tone.zh, tone.en)}</span>
                  <span className="shrink-0">{node.kind === "control_plane" ? t("控制面", "Control") : nodeAvailability(node).kind === "intermittent" ? t("间歇", "Interm.") : t("节点", "Worker")}</span>
                </div>
              )}
            </button>
          );
        })}
      </div>
    </HomeCard>
  );
});

export const SupervisorCard = memo(function SupervisorCard(p: {
  supervisor: SupervisorSummary;
  bannerShown?: boolean;
  onOpenAgent: (session: string) => void;
  onOpenMaster?: () => void;
}) {
  const { supervisor, bannerShown = false, onOpenAgent, onOpenMaster } = p;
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

  const lastSeen =
    state.kind !== "not_started" && state.last_seen_ms !== null ? sinceText(state.last_seen_ms, locale) : null;
  const stateAge = since !== null ? sinceText(since, locale) : null;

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
        <Badge tone={bannerShown && state.kind === "needs_human" ? "neutral" : badge.tone} live={state.kind === "active"}>{badge.label}</Badge>
        {state.kind !== "not_started" && (
          <span className="tnum min-w-0 truncate text-micro text-faint-foreground" title={state.session_id}>
            {state.host} · {state.session_id === "session_supervisor" ? t("主控会话", "Master session") : state.session_id}
            {lastSeen !== null && ` · ${t("最近活动", "seen")} ${lastSeen}`}
            {stateAge !== null && stateAge !== lastSeen && ` · ${stateAge}`}
          </span>
        )}
      </div>
      <p
        className={cx(
          "mt-2 break-words text-caption",
          state.kind === "unreachable" || (state.kind === "not_started" && state.reason.kind !== "not_configured")
            ? "text-destructive"
            : state.kind === "needs_human" && !bannerShown
              ? "text-warning"
              : state.kind === "needs_human"
                ? "text-muted-foreground"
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
              const states = n.tasks.map((tk) => `T${tk.id} ${taskLabelText(tk.state, locale)}`).join(", ");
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
});

type MissionTaskEntry =
  | { kind: "single"; task: MissionsSummary["items"][number]["in_flight"][number] }
  | { kind: "group"; title: string; tasks: MissionsSummary["items"][number]["in_flight"][number][] };

function agentTaskTitleMap(agents?: AgentsSummary): ReadonlyMap<number, string> {
  const map = new Map<number, string>();
  if (!agents) return map;
  for (const a of agents.items) {
    const id = a.task?.task_id;
    if (id === null || id === undefined || map.has(id)) continue;
    const explicit = a.task?.title?.trim();
    if (explicit) {
      map.set(id, explicit);
      continue;
    }
    const raw = (a.label ?? "").trim();
    if (!raw) continue;
    const match = /\btask\s+#\d+\s*[·:-]\s*(.+)$/i.exec(raw);
    map.set(id, (match?.[1] ?? raw).trim());
  }
  return map;
}

function resolveTaskTitle(
  tk: MissionsSummary["items"][number]["in_flight"][number],
  fallbackByTask: ReadonlyMap<number, string>,
): string | null {
  const explicit = tk.title?.trim();
  if (explicit) return explicit;
  return tk.task_id !== null ? (fallbackByTask.get(tk.task_id) ?? null) : null;
}

function groupInFlight(
  inFlight: MissionsSummary["items"][number]["in_flight"],
  fallbackByTask: ReadonlyMap<number, string>,
) {
  const grouped: MissionTaskEntry[] = [];
  const seenByTitle = new Map<string, number>();
  for (const tk of inFlight) {
    const isReady = REVIEW_STATE_LABELS.has(tk.state_label);
    const cleanTitle = (resolveTaskTitle(tk, fallbackByTask) ?? "").trim();
    const canGroup = !isReady && !tk.conflicts && !tk.handler && cleanTitle.length > 0;
    const key = canGroup ? `${tk.state_label}::${cleanTitle}` : null;
    const existingIdx = key !== null ? seenByTitle.get(key) : undefined;
    if (existingIdx !== undefined) {
      const prev = grouped[existingIdx];
      if (prev.kind === "single") grouped[existingIdx] = { kind: "group", title: cleanTitle, tasks: [prev.task, tk] };
      else prev.tasks.push(tk);
    } else {
      if (key !== null) seenByTitle.set(key, grouped.length);
      grouped.push({ kind: "single", task: tk });
    }
  }
  const shown = grouped.slice(0, 5);
  const overflowTasks: MissionsSummary["items"][number]["in_flight"][number][] = [];
  for (let i = 5; i < grouped.length; i += 1) {
    const e = grouped[i];
    if (e.kind === "single") overflowTasks.push(e.task);
    else overflowTasks.push(...e.tasks);
  }
  return { shown, overflowTasks };
}

export const MissionCompletionCard = memo(function MissionCompletionCard(p: {
  model: MissionsSummary;
  agents?: AgentsSummary;
  onShowMissions: () => void;
  onOpenMission?: (missionId: number) => void;
  onOpenTask?: (missionId: number, taskId: number) => void;
  onOpenNewTask?: (missionId: number | null) => void;
}) {
  const { model, agents, onShowMissions, onOpenMission, onOpenTask, onOpenNewTask } = p;
  const { locale, t } = useLocale();
  const fallbackByTask = useMemo(() => agentTaskTitleMap(agents), [agents]);
  const { visibleRows, quiet, readyTasks } = useMemo(() => {
    const vis: Array<{ row: MissionsSummary["items"][number]; shown: MissionTaskEntry[]; overflowTasks: MissionsSummary["items"][number]["in_flight"][number][] }> = [];
    const qt: MissionsSummary["items"][number][] = [];
    const ready: Array<{
      missionId: number | null;
      missionName: string;
      task: MissionsSummary["items"][number]["in_flight"][number];
    }> = [];
    for (const r of model.items) {
      if (r.status.kind === "active" || r.status.kind === "halted" || r.total_tasks > 0) {
        const { shown, overflowTasks } = groupInFlight(r.in_flight, fallbackByTask);
        vis.push({ row: r, shown, overflowTasks });
        for (const tk of r.in_flight) {
          if (REVIEW_STATE_LABELS.has(tk.state_label)) {
            ready.push({ missionId: r.id, missionName: r.name, task: tk });
          }
        }
      } else {
        qt.push(r);
      }
    }
    return { visibleRows: vis, quiet: qt, readyTasks: ready };
  }, [model.items, fallbackByTask]);

  const sep = locale === "zh" ? "、" : ", ";
  const pausedSuffix = t("（已暂停）", " (paused)");
  const quietNames = quiet.length > 0
    ? quiet.map((r) => `${r.id !== null ? `#${r.id} ` : ""}${r.name}${r.status.kind === "paused" ? pausedSuffix : ""}`).join(sep)
    : "";

  return (
    <HomeCard
      icon={<Target size={14} />}
      title={t("进展与交付", "Progress & Deliverables")}
      meta={
        <Button variant="ghost" size="sm" onClick={onShowMissions} iconRight={<ArrowRight size={12} aria-hidden="true" />}>
          {t("项目板", "Projects")}
        </Button>
      }
    >
      {readyTasks.length > 0 && (
        <div
          data-testid="home-ready-deliverables"
          className="mb-3 rounded-control border border-success/25 bg-ok-tint/60 px-3 py-2"
        >
          <div className="mb-1.5 flex items-center justify-between gap-2 text-micro font-semibold text-success">
            <span>{t(`${readyTasks.length} 项交付待验收`, `${readyTasks.length} ready to verify`)}</span>
          </div>
          <div className="flex flex-wrap gap-1.5">
            {readyTasks.slice(0, 6).map(({ missionId, missionName: mName, task }) => (
              <button
                key={`${missionId ?? "m"}-${task.task_id ?? task.title}`}
                type="button"
                onClick={() =>
                  missionId !== null && task.task_id !== null && onOpenTask
                    ? onOpenTask(missionId, task.task_id)
                    : missionId !== null && onOpenMission
                      ? onOpenMission(missionId)
                      : onShowMissions()
                }
                className={cx(
                  "sp-touch-hit inline-flex h-6 max-w-full items-center gap-1.5 rounded-control border border-success/25 bg-surface px-2 text-micro font-medium text-foreground transition-colors hover:bg-surface-hover pointer-coarse:h-7",
                  FOCUS_RING,
                )}
              >
                <span className="tnum shrink-0 font-mono text-faint-foreground">
                  {task.task_id !== null ? `T${task.task_id}` : "T?"}
                </span>
                <span className="min-w-0 truncate">{resolveTaskTitle(task, fallbackByTask) ?? mName}</span>
                <span className="shrink-0 font-semibold text-success">{t("验交付", "Verify")} →</span>
              </button>
            ))}
            {readyTasks.length > 6 && <span className="tnum inline-flex items-center rounded-chip bg-surface/80 px-2 py-1 text-micro font-medium text-muted-foreground">+{readyTasks.length - 6}</span>}
          </div>
        </div>
      )}
      {visibleRows.length === 0 ? (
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
          {visibleRows.map(({ row, shown, overflowTasks }) => {
            const pct = row.completion_pct ?? 0;
            const meta = MISSION_BADGE[row.status.kind];
            const openProject = () =>
              row.id !== null && onOpenMission ? onOpenMission(row.id) : onShowMissions();
            return (
              <li key={row.id ?? row.name} className="cv-auto py-3 first:pt-0 last:pb-0">
                <div className="flex min-w-0 flex-wrap items-center gap-2">
                  <button
                    type="button"
                    onClick={openProject}
                    title={t("在项目中查看", "Open in Projects")}
                    className={cx(
                      "sp-touch-hit inline-flex min-h-6 min-w-0 items-center truncate rounded-control text-left text-label font-semibold text-foreground hover:underline pointer-coarse:min-h-7",
                      FOCUS_RING,
                    )}
                  >
                    {row.name}
                  </button>
                  <Badge tone={meta.tone}>{t(meta.zh, meta.en)}</Badge>
                  <div className="ml-auto flex shrink-0 items-center gap-2">
                    {row.landed_today > 0 && (
                      <span className="tnum text-micro text-success">
                        {t(`今日 +${row.landed_today}`, `+${row.landed_today} today`)}
                      </span>
                    )}
                    {row.completed_tasks > 0 || row.completion_pct === null ? (
                      <span className="tnum text-caption font-semibold text-foreground">
                        {row.completion_pct !== null ? `${row.completion_pct}%` : "—"}
                        <span className="ml-1 font-normal text-muted-foreground">
                          ({row.completed_tasks}/{row.total_tasks})
                        </span>
                      </span>
                    ) : (
                      <span className="tnum text-caption text-muted-foreground">
                        {t(`${row.in_flight_tasks || row.total_tasks} 项进行中`, `${row.in_flight_tasks || row.total_tasks} active`)}
                      </span>
                    )}
                    {onOpenNewTask && row.id !== null && (
                      <button
                        type="button"
                        onClick={() => onOpenNewTask(row.id)}
                        className={cx(BTN_INLINE, FOCUS_RING)}
                      >
                        + {t("下需求", "Add")}
                      </button>
                    )}
                  </div>
                </div>
                {(pct > 0 || row.status.kind === "halted") && (
                  <ProgressBar
                    pct={pct}
                    trackClass="mt-2 h-1.5 bg-inset"
                    fillClass={row.status.kind === "halted" ? "bg-destructive" : pct === 100 ? "bg-success" : "bg-info"}
                  />
                )}
                {row.status.kind === "halted" && (
                  <p className="mt-1.5 truncate text-caption text-destructive">
                    {localizeHaltReason(row.status.reason, locale)}
                  </p>
                )}
                {shown.length > 0 && (
                  <ul className="mt-2 space-y-0.5">
                    {shown.map((entry) => {
                      if (entry.kind === "group") {
                        const first = entry.tasks[0];
                        const oldestMs = entry.tasks.reduce<number | null>(
                          (acc, tk) => (tk.since_ms !== null && (acc === null || tk.since_ms < acc) ? tk.since_ms : acc),
                          null,
                        );
                        const allIds = entry.tasks.map((tk) => (tk.task_id !== null ? `T${tk.task_id}` : "T?"));
                        const ids =
                          allIds.length > 4
                            ? `${allIds.slice(0, 4).join("·")} +${allIds.length - 4}`
                            : allIds.join("·");
                        return (
                          <li key={`grp:${entry.title}:${ids}`}>
                            <button type="button" onClick={openProject} className={TASK_ROW_BTN}>
                              <span className="tnum shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro font-semibold text-muted-foreground">
                                ×{entry.tasks.length}
                              </span>
                              <span className="min-w-0 flex-1 truncate text-foreground">
                                {entry.title}
                                <span className="ml-1.5 font-mono text-micro text-faint-foreground">{ids}</span>
                              </span>
                              <span className="tnum shrink-0 text-muted-foreground">
                                {taskLabelText(first.state_label, locale)}
                                {oldestMs !== null && <> <SinceAge ms={oldestMs} locale={locale} /></>}
                              </span>
                            </button>
                          </li>
                        );
                      }
                      const task = entry.task;
                      const conflict = conflictText(task.conflicts, task.earlier_conflicts, locale);
                      const readyToVerify = REVIEW_STATE_LABELS.has(task.state_label);
                      const openTask = () =>
                        row.id !== null && task.task_id !== null && onOpenTask
                          ? onOpenTask(row.id, task.task_id)
                          : openProject();
                      const displayTitle = resolveTaskTitle(task, fallbackByTask) ?? t("未命名任务", "untitled");
                      return (
                        <li key={task.task_id ?? task.title}>
                          <button type="button" onClick={openTask} className={TASK_ROW_BTN}>
                            <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">
                              {task.task_id !== null ? `T${task.task_id}` : "T?"}
                            </span>
                            <span className="min-w-0 flex-1 truncate text-foreground" title={displayTitle}>
                              {displayTitle}
                            </span>
                            {task.handler &&
                              (task.handler.kind === "auto_retry" ? (
                                <AutoRetryHandlerBadge handler={task.handler} locale={locale} />
                              ) : (
                                <HandlerBadge disp={handlerDisplay(task.handler, locale, 0)} />
                              ))}
                            {conflict && (
                              <span className="min-w-0 max-w-[35%] truncate font-medium text-warning" title={conflict}>
                                {conflict}
                              </span>
                            )}
                            {readyToVerify ? (
                              <span className="inline-flex shrink-0 items-center gap-0.5 rounded-chip bg-ok-tint px-1.5 py-0.5 text-micro font-semibold text-success">
                                {t("验交付", "Verify")}
                                <ArrowRight size={10} aria-hidden="true" />
                              </span>
                            ) : (
                              <span className="tnum shrink-0 text-muted-foreground">
                                {taskLabelText(task.state_label, locale)}
                                {task.since_ms !== null && <> <SinceAge ms={task.since_ms} locale={locale} /></>}
                              </span>
                            )}
                          </button>
                        </li>
                      );
                    })}
                    {overflowTasks.length > 0 && (
                      <li data-testid="mission-overflow-cells" className="pt-1">
                        <div className="hidden flex-wrap items-center gap-1 px-1 sm:flex">
                          {overflowTasks.map((tk, idx) => {
                            const tone = taskCellTone(tk);
                            const label = `${tk.task_id !== null ? `T${tk.task_id}` : "T?"} ${resolveTaskTitle(tk, fallbackByTask) ?? t("未命名任务", "untitled")} · ${taskLabelText(tk.state_label, locale)}`;
                            const openOverflow = () => (row.id !== null && tk.task_id !== null && onOpenTask ? onOpenTask(row.id, tk.task_id) : openProject());
                            return overflowTasks.length <= 16 ? (
                              <button key={`${tk.task_id ?? idx}`} type="button" onClick={openOverflow} title={label} aria-label={label} className={cx("inline-flex h-5 items-center gap-1 rounded-[4px] border border-surface-border bg-inset px-1.5 font-mono text-[10px] text-foreground hover:bg-surface-hover", FOCUS_RING)}>
                                <span className={cx("size-1.5 rounded-[2px]", CELL_TONE_CLASS[tone])} aria-hidden="true" />
                                {tk.task_id !== null ? `T${tk.task_id}` : "T?"}
                              </button>
                            ) : (
                              <button key={`${tk.task_id ?? idx}`} type="button" onClick={openOverflow} title={label} aria-label={label} className={cx("size-3.5 shrink-0 rounded-[3px] transition-transform hover:scale-125", CELL_TONE_CLASS[tone], FOCUS_RING)} />
                            );
                          })}
                        </div>
                        <button type="button" onClick={openProject} aria-label={t(`查看其余 ${overflowTasks.length} 项任务`, `Open ${overflowTasks.length} more tasks`)} className={cx("flex min-h-11 w-full flex-wrap items-center gap-1 rounded-control bg-inset/60 px-2 py-1.5 text-left sm:hidden", FOCUS_RING)}>
                          {overflowTasks.map((tk, idx) => (
                            <span key={`${tk.task_id ?? idx}`} aria-hidden="true" className={cx("size-3 shrink-0 rounded-[2px]", CELL_TONE_CLASS[taskCellTone(tk)])} />
                          ))}
                          <span className="tnum ml-1 font-mono text-micro text-muted-foreground">+{overflowTasks.length}</span>
                        </button>
                      </li>
                    )}
                  </ul>
                )}
              </li>
            );
          })}
        </ul>
      )}
      {(quiet.length > 0 || model.completed > 0) && visibleRows.length > 0 && (
        <p className="border-t border-surface-border pt-2 text-caption text-faint-foreground">
          {quietNames && t(`待命：${quietNames}`, `Idle: ${quietNames}`)}
          {quietNames && model.completed > 0 && " · "}
          {model.completed > 0 && t(`${model.completed} 个已结束`, `${model.completed} closed`)}
        </p>
      )}
    </HomeCard>
  );
});

const remoteNodeLine = (agent: AgentsSummary["items"][number]): string | null =>
  agent.remote
    ? [agent.remote.node, [agent.remote.engine, agent.remote.model].filter(Boolean).join("/")].filter(Boolean).join(" · ") || null
    : null;

export const AgentsNowCard = memo(function AgentsNowCard(p: {
  model: AgentsSummary;
  excludeSessionId?: string | null;
  onOpenAgent: (session: string) => void;
  onShowAgents?: () => void;
}) {
  const { model, excludeSessionId = null, onOpenAgent, onShowAgents } = p;
  const { locale, t } = useLocale();
  const [hovered, setHovered] = useState<AgentsSummary["items"][number] | null>(null);
  const { total, rows, idle, unreachable, counts, nodeGroups } = useMemo(() => {
    const active: AgentsSummary["items"][number][] = [], idleList: AgentsSummary["items"][number][] = [], unreach: AgentsSummary["items"][number][] = [];
    const cnt = { running: 0, queued: 0, attention: 0, error: 0, idle: 0 };
    const byNode = new Map<string, AgentsSummary["items"][number][]>();
    let count = 0;
    for (const a of model.items) {
      if (excludeSessionId && a.session_id === excludeSessionId) continue;
      count += 1;
      const nk = a.remote?.node ?? "control";
      (byNode.get(nk) ?? byNode.set(nk, []).get(nk)!).push(a);
      if (a.bucket === "idle") { idleList.push(a); cnt.idle += 1; }
      else if (a.bucket === "unreachable") { unreach.push(a); cnt.error += 1; }
      else { active.push(a); if (a.bucket === "waiting_human") cnt.attention += 1; else if (a.bucket === "running") cnt.running += 1; else cnt.queued += 1; }
    }
    const rank = (b: AgentsSummary["items"][number]["bucket"]) => (b === "waiting_human" ? 0 : b === "unreachable" ? 1 : b === "running" ? 2 : b === "queued" ? 3 : 4);
    active.sort((a, b) => rank(a.bucket) - rank(b.bucket));
    const groups = Array.from(byNode.entries()).map(([node, list]) => {
      list.sort((a, b) => rank(a.bucket) - rank(b.bucket));
      const exc = list.filter((a) => a.bucket === "waiting_human" || a.bucket === "unreachable").length;
      const run = list.filter((a) => a.bucket === "running" || a.bucket === "queued").length;
      return { node, list, exc, run };
    }).sort((a, b) => b.exc - a.exc || b.run - a.run || b.list.length - a.list.length || a.node.localeCompare(b.node));
    return { total: count, rows: active, idle: idleList, unreachable: unreach, counts: cnt, nodeGroups: groups };
  }, [model.items, excludeSessionId]);
  if (total === 0) return null;
  const tier = adaptiveCellTier(total);
  const activeHovered = hovered ? model.items.find((a) => a.session_id === hovered.session_id) ?? null : null;
  const exceptions = rows.filter((a) => a.bucket === "waiting_human").concat(unreachable);
  const inlineStrip = (agents: typeof idle, label: string, tone: string, title?: string) => agents.length === 0 ? null : (
    <p className={cx("flex flex-wrap items-center gap-x-1 text-caption", tone, "border-t border-surface-border pt-2")} title={title}>
      <span>{label}</span>
      {agents.map((a, i) => (
        <span key={a.session_id} className="inline-flex items-center">
          {i > 0 && t("、", ", ")}
          <button type="button" onClick={() => onOpenAgent(a.session_id)} className={cx("sp-touch-hit inline-flex h-6 items-center rounded-control hover:text-foreground hover:underline pointer-coarse:h-7 pointer-coarse:px-1", FOCUS_RING)}>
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
      meta={
        <div className="flex items-center gap-1.5">
          <Badge tone="neutral" count={counts.running} />
          {counts.attention > 0 && <Badge tone="warning" count={counts.attention} />}
          {counts.error > 0 && <Badge tone="danger" count={counts.error} />}
          {onShowAgents && (
            <Button variant="ghost" size="sm" onClick={onShowAgents} iconRight={<ArrowRight size={12} aria-hidden="true" />}>
              {t(`全部 ${total}`, `All ${total}`)}
            </Button>
          )}
        </div>
      }
    >
      {tier === "rich" ? (
        <>
          {rows.length > 0 && (
            <ul className="divide-y divide-surface-border">
              {rows.map((agent) => {
                const nodeLine = remoteNodeLine(agent);
                const name = homeAgentName(agent, locale);
                const title = agent.task?.title ?? agent.label ?? t("未绑定任务", "No task");
                const loaderTone = agent.bucket === "running" ? "success" : agent.bucket === "queued" ? "accent" : "warning";
                return (
                  <li key={agent.session_id} className="cv-auto">
                    <button type="button" onClick={() => onOpenAgent(agent.session_id)} className={cx("sp-press sp-touch-hit flex w-full flex-col gap-1.5 rounded-control px-2 py-2 text-left hover:bg-surface-hover pointer-coarse:min-h-9", FOCUS_RING_INSET)}>
                      <span className="flex min-w-0 items-center justify-between gap-2">
                        <span className="inline-flex min-w-0 items-center gap-2">
                          <PixelGridLoader tone={loaderTone} size="xs" />
                          <span className="truncate text-label font-medium text-foreground" title={name}>{name}</span>
                        </span>
                        {agent.since_ms !== null && <span className="tnum shrink-0 text-micro text-faint-foreground">{sinceText(agent.since_ms, locale)}</span>}
                      </span>
                      <span className="flex min-w-0 flex-col gap-1 pl-5">
                        <span className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
                          <ToolChip label={agent.bucket === "waiting_human" ? bucketWords(agent.bucket, locale) : doingText(agent, locale)} tone="active" />
                          {nodeLine && <span className="min-w-0 truncate font-mono text-micro text-faint-foreground" title={nodeLine}>{nodeLine}</span>}
                        </span>
                        <span className="line-clamp-2 min-w-0 break-words text-caption leading-snug text-muted-foreground [text-wrap:pretty]" title={title}>{title}</span>
                      </span>
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
          {inlineStrip(idle, t("空闲：", "Idle: "), "text-faint-foreground")}
          {inlineStrip(unreachable, t("失联：", "Unreachable: "), "text-warning", t("没有 Bridge 在看它们：工厂循环停了，或主机断了。它们的引擎是否还在运行无从得知。", "No Bridge watches them: the factory loop is down or their host is cut off. Nothing can tell whether their engines still run."))}
        </>
      ) : (
        <div data-testid="agents-cell-matrix" data-cell-tier={tier} className="space-y-2.5">
          {exceptions.length > 0 && (
            <div className="space-y-1 rounded-control border border-warning/30 bg-wait-tint/40 p-2">
              {exceptions.map((a) => (
                <button key={`exc:${a.session_id}`} type="button" onClick={() => onOpenAgent(a.session_id)} className={cx("sp-touch-hit flex min-h-8 w-full min-w-0 items-center gap-2 rounded-control bg-surface px-2 py-1 text-left text-micro hover:bg-surface-hover pointer-coarse:min-h-9", FOCUS_RING)}>
                  <span className={cx("size-2 shrink-0 rounded-full", CELL_TONE_CLASS[agentCellTone(a.bucket)])} aria-hidden="true" />
                  <span className="truncate font-medium text-foreground">{homeAgentName(a, locale)}</span>
                  <span className={cx("ml-auto shrink-0 font-medium", a.bucket === "unreachable" ? "text-destructive" : "text-warning")}>{bucketWords(a.bucket, locale)}</span>
                </button>
              ))}
            </div>
          )}
          <div className="space-y-2">
            {nodeGroups.map(({ node, list, run }) => {
              const sqCls = tier === "micro" ? "size-3.5 rounded-[3px]" : "size-5 rounded-[4px]";
              const mobSqCls = tier === "micro" ? "size-2.5 rounded-[2px]" : "size-3.5 rounded-[3px]";
              const pickTarget = list[0];
              return (
                <div key={node} className="space-y-1">
                  <div className="tnum flex items-center justify-between gap-2 text-micro">
                    <span className="font-mono font-semibold text-foreground">{node}</span>
                    <span className="text-faint-foreground">{t(`${run} 活跃 / ${list.length}`, `${run} active / ${list.length}`)}</span>
                  </div>
                  <div onMouseLeave={() => setHovered(null)} className={cx("hidden flex-wrap sm:flex", tier === "medium" ? "gap-1.5" : "gap-1")}>
                    {list.map((a) => {
                      const tone = agentCellTone(a.bucket);
                      const label = `${homeAgentName(a, locale)} · ${node} · ${a.bucket === "waiting_human" ? bucketWords(a.bucket, locale) : doingText(a, locale)}`;
                      return tier === "medium" ? (
                        <button key={a.session_id} type="button" onMouseEnter={() => setHovered(a)} onFocus={() => setHovered(a)} onBlur={() => setHovered(null)} onClick={() => onOpenAgent(a.session_id)} title={label} aria-label={label} className={cx("sp-touch-hit inline-flex h-7 max-w-44 items-center gap-1.5 rounded-control border border-surface-border bg-inset/70 px-2 text-micro hover:bg-surface-hover", FOCUS_RING)}>
                          <span className={cx("size-2 shrink-0 rounded-[2px]", CELL_TONE_CLASS[tone])} aria-hidden="true" />
                          <span className="truncate text-foreground">{homeAgentName(a, locale)}</span>
                        </button>
                      ) : (
                        <button key={a.session_id} type="button" onMouseEnter={() => setHovered(a)} onFocus={() => setHovered(a)} onBlur={() => setHovered(null)} onClick={() => onOpenAgent(a.session_id)} title={label} aria-label={label} className={cx(sqCls, CELL_TONE_CLASS[tone], "shrink-0 transition-transform hover:z-10 hover:scale-125 focus-visible:z-10 focus-visible:scale-125", FOCUS_RING)} />
                      );
                    })}
                  </div>
                  <button type="button" onClick={() => (onShowAgents ? onShowAgents() : pickTarget && onOpenAgent(pickTarget.session_id))} aria-label={t(`查看 ${node} 上 ${list.length} 个代理`, `Inspect ${list.length} agents on ${node}`)} className={cx("flex min-h-11 w-full flex-wrap items-center gap-1 rounded-control bg-inset/60 p-2 text-left sm:hidden", FOCUS_RING)}>
                    {list.map((a) => <span key={a.session_id} aria-hidden="true" className={cx(mobSqCls, CELL_TONE_CLASS[agentCellTone(a.bucket)], "shrink-0")} />)}
                  </button>
                </div>
              );
            })}
          </div>
          <div className="flex min-h-6 flex-wrap items-center gap-x-2.5 gap-y-1 border-t border-surface-border pt-2 text-micro text-muted-foreground">
            {activeHovered ? (
              <span className="flex min-w-0 items-center gap-1.5 truncate text-foreground">
                <span className={cx("size-2 shrink-0 rounded-[2px]", CELL_TONE_CLASS[agentCellTone(activeHovered.bucket)])} aria-hidden="true" />
                <span className="font-mono font-semibold">{activeHovered.remote?.node ?? "control"}</span>
                <span>·</span><span className="truncate font-medium">{homeAgentName(activeHovered, locale)}</span>
                <span>·</span><span className="truncate text-muted-foreground">{doingText(activeHovered, locale)}</span>
              </span>
            ) : (
              ([["working", t("运行", "Run"), counts.running], ["queued", t("排队", "Q"), counts.queued], ["attention", t("关注", "Attn"), counts.attention], ["error", t("异常", "Err"), counts.error], ["idle", t("空闲", "Idle"), counts.idle]] as const)
                .filter(([, , n]) => n > 0)
                .map(([tone, lbl, n]) => (
                  <span key={tone} className="tnum inline-flex items-center gap-1">
                    <span className={cx("size-2 shrink-0 rounded-[2px]", CELL_TONE_CLASS[tone])} aria-hidden="true" />
                    <span>{lbl}</span>
                    <span className="font-mono text-foreground">{n}</span>
                  </span>
                ))
            )}
          </div>
        </div>
      )}
    </HomeCard>
  );
});
