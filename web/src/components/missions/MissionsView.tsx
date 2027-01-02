import {
  FlaskConical,
  Hourglass,
  Info,
  Lock,
  MessageSquarePlus,
  OctagonAlert,
  PauseCircle,
  ShieldCheck,
  Target,
  Users,
} from "lucide-react";
import { Suspense, useEffect, useMemo, useState, type ReactNode } from "react";

import type { SourceHold } from "../../attention";
import { absoluteTitle, formatDuration, relativeTime } from "../../format";
import { approveCommand, isReviewable, type Mission, type Missions, type Resident } from "../../missions";
import {
  handleHashLinkClick,
  missionTargetFromHash,
  withRouteContext,
  type MissionTarget,
} from "../../navigation";
import { effectiveSnapshotFreshness, focusedMission, localizeHaltReason, missionName, missionOwnerOfTask } from "../../ordering";
import { fetchDashboard, peekDashboard } from "../../rsi";
import { useStorePoll, type PollResult } from "../../storePoll";
import { freshAt } from "../../validated";
import { RouteErrorBoundary, retryableLazy } from "../RouteErrorBoundary";
import { DetailFact } from "../timeaxis/TimeAxis";
import {
  Ago,
  BTN_PRIMARY,
  BTN_SUBTLE,
  Drawer,
  EmptyState,
  FOCUS_RING,
  LiveStatus,
  PageShell,
  cx,
  useLocale,
  useNow,
} from "../ui";
import { DeliverableShowcase, useDeliverableMedia } from "./DeliverableShowcase";
import { Markdown } from "./Markdown";
import { CopyCommand, MissionQuickActions, MissionRetryButtons } from "./MissionActions";
import { ObjectivesPanel } from "./Objectives";
import type { HaltGuards } from "./TaskGate";
import { AgentLink } from "./parts";

const MissionTimeline = retryableLazy(() =>
  import("./MissionTimeline").then((m) => ({ default: m.MissionTimeline })),
);

interface MissionsViewProps {
  missions: PollResult<Missions>;
  target?: MissionTarget;
  readOnly?: boolean;
  onSelectMission?: (missionId: number | null) => void;
  onOpenNewTask?: (missionId: number | null) => void;
  resolveTakeoverHash?: (
    sessionId: string,
    missionId: number | null,
    taskId: number | null,
    from: string,
  ) => string;
  onNavigateHash?: (hash: string) => void;
}

const GHOST_BAR_BTN = cx(
  "sp-touch-hit inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control px-2 text-caption font-medium pointer-coarse:h-8",
  "text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground",
  FOCUS_RING,
);

export function MissionsView(p: MissionsViewProps) {
  const { missions, readOnly = false } = p;
  const { locale, t } = useLocale();
  const now = useNow(15_000);
  const [residentsOpen, setResidentsOpen] = useState(false);
  const [hashTarget, setHashTarget] = useState<MissionTarget>(() =>
    missionTargetFromHash(typeof window === "undefined" ? "" : window.location.hash),
  );
  useEffect(() => {
    const onHashChange = () => setHashTarget(missionTargetFromHash(window.location.hash));
    window.addEventListener("hashchange", onHashChange);
    return () => window.removeEventListener("hashchange", onHashChange);
  }, []);
  const target = p.target ?? hashTarget;
  const data = missions.data;
  const generatedAt = data?.generated_at_ms ?? null;
  const freshnessAt = generatedAt !== null ? freshAt(generatedAt, missions.checkedAt) : null;
  const freshness = effectiveSnapshotFreshness(
    generatedAt,
    freshnessAt,
    now,
    missions.checkedAt,
    missions.error,
    null,
    locale,
  );
  const residents = data?.residents ?? [];

  return (
    <PageShell
      title={<h1 className="line-clamp-1 break-words text-title font-semibold tracking-tight text-foreground">{t("项目", "Projects")}</h1>}
      actions={
        <>
          {residents.length > 0 && (
            <button type="button" onClick={() => setResidentsOpen(true)} className={GHOST_BAR_BTN}>
              <Users size={13} aria-hidden="true" />
              {t("常驻", "Residents")}
              <span className="tnum text-faint-foreground">{residents.length}</span>
            </button>
          )}
          <LiveStatus
            error={missions.error}
            freshness={freshness.level}
            label={
              data
                ? freshness.level === "fresh"
                  ? t(
                      `${data.missions.length} 个任务`,
                      `${data.missions.length} mission${data.missions.length === 1 ? "" : "s"}`,
                    )
                  : `${freshness.label} · ${data.missions.length}`
                : t("连接中", "Connecting")
            }
          />
        </>
      }
      bodyClassName="flex flex-col overflow-hidden"
    >
      {!data ? (
        <div className="grid flex-1 place-items-center p-6">
          {missions.error ? (
            <div className="flex max-w-md flex-col items-center gap-3 text-center">
              <p className="text-caption text-destructive">
                {t(`无法获取项目与任务列表：${missions.error}`, `Could not reach the projects API: ${missions.error}`)}
              </p>
              <MissionRetryButtons
                onNavigateHash={p.onNavigateHash}
                homeLabel={t("前往首页检查连接", "Check Home")}
              />
            </div>
          ) : (
            <p className="text-caption text-faint-foreground">{t("正在加载项目与任务…", "Loading projects…")}</p>
          )}
        </div>
      ) : (
        <MissionsBody
          data={data}
          target={target}
          readOnly={readOnly}
          onSelectMission={p.onSelectMission}
          onOpenNewTask={p.onOpenNewTask}
          resolveTakeoverHash={p.resolveTakeoverHash}
          onNavigateHash={p.onNavigateHash}
        />
      )}
      {residentsOpen && <ResidentsDrawer residents={residents} onClose={() => setResidentsOpen(false)} />}
    </PageShell>
  );
}

function MissionsBody(
  p: Omit<MissionsViewProps, "missions" | "target"> & {
    data: Missions;
    target: MissionTarget;
    readOnly: boolean;
  },
) {
  const { data, target, readOnly } = p;
  const { t } = useLocale();
  const [picked, setPicked] = useState<number | null>(
    () => missionOwnerOfTask(data.missions, target.taskId) ?? target.missionId,
  );
  const selectMission = (next: number | null) => {
    setPicked(next);
    p.onSelectMission?.(next);
  };
  const objectives = useStorePoll("objectives", fetchDashboard, 15_000, {
    live: ["missions"],
    initial: peekDashboard,
  });
  const taskOwnerMissionId = useMemo(
    () => missionOwnerOfTask(data.missions, target.taskId),
    [data.missions, target.taskId],
  );
  const deepMissionId = taskOwnerMissionId ?? target.missionId;
  useEffect(() => {
    setPicked(deepMissionId);
  }, [deepMissionId]);
  const focus = focusedMission(data.missions, picked);
  const guards = useMemo(() => {
    const map = new Map<number, HaltGuards>();
    for (const m of objectives.data?.missions ?? []) {
      map.set(m.id, {
        rejections: m.gate_rejections,
        aborts: m.gate_aborts,
        limit: objectives.data?.halt_after ?? 3,
      });
    }
    return map;
  }, [objectives.data]);
  const focusObjectives = objectives.data?.missions.find((m) => m.id === focus?.id) ?? null;

  if (data.missions.length === 0) {
    return (
      <div className="grid flex-1 place-items-center p-6">
        <div className="flex max-w-md flex-col items-center gap-4 text-center">
          <EmptyState
            icon={<Target size={20} />}
            title={t("暂无项目任务", "No project tasks yet")}
            hint={
              readOnly
                ? t("当前为只读模式；有项目任务后会显示在这里。", "Read-only mode: project tasks appear here once started.")
                : t(
                    "从这里发起你的首个任务，随后在同一项目跟进进度、交付物、费用和验证证据。",
                    "Start your first task here, then track progress, deliverables, spend and verification evidence in one place.",
                  )
            }
          />
          <div className="flex flex-wrap justify-center gap-2">
            {!readOnly && p.onOpenNewTask && (
              <button
                type="button"
                data-testid="create-first-task"
                onClick={() => p.onOpenNewTask?.(null)}
                className={cx(BTN_PRIMARY, "px-4", FOCUS_RING)}
              >
                <MessageSquarePlus size={14} aria-hidden="true" />
                {t("创建首个任务", "Create first task")}
              </button>
            )}
            <a
              href="#/settings"
              onClick={(e) => handleHashLinkClick(e, "#/settings", p.onNavigateHash)}
              className={cx(BTN_SUBTLE, "bg-inset px-3.5 text-foreground", FOCUS_RING)}
            >
              {t("检查订阅与策略", "Check subscriptions & policies")}
            </a>
          </div>
        </div>
      </div>
    );
  }
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex max-h-[42%] shrink-0 flex-col gap-2 overflow-y-auto px-4 pt-3 empty:hidden sm:px-5">
        <ApprovalQueue residents={data.residents} />
        {focus && (
          <MissionBar
            mission={focus}
            holds={data.holds}
            readOnly={readOnly}
            onNavigateHash={p.onNavigateHash}
          />
        )}
        {focus && focusObjectives && <ObjectivesPanel mission={focusObjectives} />}
      </div>
      <RouteErrorBoundary resetKey="missions-timeline" compact>
        <Suspense fallback={<div className="min-h-0 flex-1" />}>
          <MissionTimeline
            missions={data.missions}
            holds={data.holds}
            missionFilter={picked}
            onMissionFilter={selectMission}
            guards={guards}
            highlightTaskId={target.taskId}
            readOnly={readOnly}
            resolveTakeoverHash={p.resolveTakeoverHash}
            onNavigateHash={p.onNavigateHash}
          />
        </Suspense>
      </RouteErrorBoundary>
    </div>
  );
}

type Panel = "info" | "hold";
const STATE_TONE: Record<string, { dot: string; zh: string; en: string }> = {
  open: { dot: "bg-success", zh: "进行中", en: "open" },
  active: { dot: "bg-success", zh: "运行中", en: "running" },
  halted: { dot: "bg-warning", zh: "已中止", en: "halted" },
  paused: { dot: "bg-faint-foreground", zh: "已暂停", en: "paused" },
  done: { dot: "bg-info", zh: "已完成", en: "done" },
  completed: { dot: "bg-info", zh: "已完成", en: "completed" },
  closed: { dot: "bg-faint-foreground", zh: "已关闭", en: "closed" },
  dropped: { dot: "bg-faint-foreground", zh: "已取消", en: "dropped" },
  cancelled: { dot: "bg-faint-foreground", zh: "已取消", en: "cancelled" },
  aborted: { dot: "bg-destructive", zh: "已中止", en: "aborted" },
  unknown: { dot: "bg-faint-foreground", zh: "未知", en: "unknown" },
};
const ORIGIN_ZH: Record<string, string> = {
  owner: "所有者",
  resident: "常驻",
  supervisor: "主控",
  system: "系统",
};
function displayMissionName(mission: Mission, locale: "zh" | "en"): string {
  const name = missionName(mission);
  if (locale !== "zh") return name;
  const fallback = /^Mission(?:\s+#?(\d+))?$/i.exec(name.trim());
  return fallback ? (fallback[1] ? `项目 #${fallback[1]}` : "项目") : name;
}

function MissionBar(p: {
  mission: Mission;
  holds: readonly SourceHold[];
  readOnly: boolean;
  onNavigateHash?: (hash: string) => void;
}) {
  const { mission, holds, readOnly } = p;
  const { locale, t } = useLocale();
  const [panel, setPanel] = useState<Panel | null>(null);
  const hold = mission.hold !== null ? (holds.find((e) => e.hold === mission.hold) ?? null) : null;
  const state = mission.halted ? "halted" : mission.paused ? "paused" : (mission.state ?? "unknown");
  const tone = STATE_TONE[state];
  const toggle = (next: Panel) => setPanel((cur) => (cur === next ? null : next));
  const evidenceHash = withRouteContext("#/features", {
    missionId: mission.id,
    from: mission.id !== null ? `#/missions?mission=${mission.id}` : "#/missions",
  });
  const abHash = withRouteContext("#/scorecard", {
    missionId: mission.id,
    from: mission.id !== null ? `#/missions?mission=${mission.id}` : "#/missions",
  });
  const reviewableTasks = mission.tasks.filter((tk) => isReviewable(tk));
  const landedTasks = mission.tasks.filter((tk) => tk.state === "landed" || tk.state === "accepted");
  const inFlightCount = mission.tasks.filter(
    (tk) => tk.state !== "landed" && tk.state !== "accepted" && tk.state !== "cancelled",
  ).length;
  const deliverables = [
    ...reviewableTasks.map((tk) => ({ task: tk, verify: true })),
    ...landedTasks
      .filter((tk) => tk.report !== null || (tk.report_bytes ?? 0) > 0 || tk.candidate !== null)
      .slice(-3)
      .reverse()
      .map((tk) => ({ task: tk, verify: false })),
  ].slice(0, 4);
  const media = useDeliverableMedia(mission.id, null);
  const toggleBtn = (key: Panel, icon: ReactNode, label: string) => (
    <button
      type="button"
      onClick={() => toggle(key)}
      aria-expanded={panel === key}
      className={cx(GHOST_BAR_BTN, panel === key && "bg-surface-selected text-foreground")}
    >
      {icon}
      {label}
    </button>
  );

  const titleText = displayMissionName(mission, locale);
  const summaryCounts = [
    inFlightCount > 0 ? { key: "active", text: t(`${inFlightCount} 在途`, `${inFlightCount} active`), accent: false } : null,
    reviewableTasks.length > 0 ? { key: "verify", text: t(`${reviewableTasks.length} 待验收`, `${reviewableTasks.length} to verify`), accent: true } : null,
    landedTasks.length > 0 ? { key: "delivered", text: t(`${landedTasks.length} 已交付`, `${landedTasks.length} delivered`), accent: false } : null,
  ].filter((item): item is { key: string; text: string; accent: boolean } => item !== null);
  return (
    <section
      aria-label={t(`项目 ${titleText}`, `Project ${titleText}`)}
      className="rounded-card bg-surface shadow-card"
    >
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1.5 px-3 py-2 sm:gap-x-3 sm:gap-y-2">
        <h2 className="order-1 flex min-w-0 flex-1 flex-wrap items-center gap-x-2 gap-y-0.5 sm:basis-56">
          <span
            className="min-w-0 truncate text-label font-semibold text-foreground"
            title={mission.text ?? undefined}
          >
            {titleText}
          </span>
          <span className="flex shrink-0 items-center gap-1.5 text-caption font-normal text-muted-foreground">
            <span aria-hidden="true" className={cx("size-1.5 rounded-full", tone?.dot ?? "bg-faint-foreground")} />
            {tone ? t(tone.zh, tone.en) : t("未知", state)}
          </span>
          {summaryCounts.length > 0 && (
            <span className="tnum flex shrink-0 items-center gap-1.5 text-micro font-normal text-faint-foreground">
              {summaryCounts.map((item, idx) => (
                <span key={item.key} className="inline-flex items-center gap-1.5">
                  {idx > 0 && <span aria-hidden="true">·</span>}
                  <span className={item.accent ? "font-semibold text-success" : undefined}>{item.text}</span>
                </span>
              ))}
            </span>
          )}
        </h2>
        <div
          className="order-3 flex w-full min-w-0 flex-wrap items-center gap-1.5 max-sm:gap-1 max-sm:[&_a]:px-1.5 max-sm:[&_button]:px-1.5 [&>*]:shrink-0 [&_a]:shrink-0 [&_a]:whitespace-nowrap [&_button]:shrink-0 [&_button]:whitespace-nowrap sm:order-2 sm:w-auto"
        >
          <MissionQuickActions mission={mission} readOnly={readOnly} />
          <a
            href={evidenceHash}
            onClick={(e) => handleHashLinkClick(e, evidenceHash, p.onNavigateHash)}
            className={cx(GHOST_BAR_BTN, "gap-1")}
          >
            <ShieldCheck size={12} aria-hidden="true" />
            {t("验证证据", "Evidence")}
          </a>
          <a
            href={abHash}
            onClick={(e) => handleHashLinkClick(e, abHash, p.onNavigateHash)}
            className={cx(GHOST_BAR_BTN, "gap-1")}
          >
            <FlaskConical size={12} aria-hidden="true" />
            {t("A/B 实验", "A/B Trials")}
          </a>
        </div>
        <div className="order-2 flex shrink-0 items-center gap-1 max-sm:[&_button]:px-1.5 [&_button]:shrink-0 [&_button]:whitespace-nowrap sm:order-3">
          {hold && toggleBtn("hold", <Lock size={12} />, t("源已锁定", "Source held"))}
          {toggleBtn("info", <Info size={12} />, t("信息", "Info"))}
        </div>
      </div>
      <DeliverableShowcase
        mission={mission}
        deliverables={deliverables}
        media={media}
        onNavigateHash={p.onNavigateHash}
      />
      {mission.halted && (
        <div className="flex items-start gap-2 border-t border-surface-border px-3 py-2 text-caption text-warning">
          <OctagonAlert size={13} className="mt-px shrink-0" aria-hidden="true" />
          <span className="min-w-0 max-w-[68ch] break-words">{localizeHaltReason(mission.halted, locale)}</span>
        </div>
      )}
      {mission.paused && !mission.halted && (
        <div className="flex items-start gap-2 border-t border-surface-border px-3 py-2 text-caption text-muted-foreground">
          <PauseCircle size={13} className="mt-px shrink-0" aria-hidden="true" />
          <span className="min-w-0 max-w-[68ch] break-words">
            {mission.paused.reason ?? t("所有者已暂停此任务", "Paused by the owner")}
          </span>
          {mission.id !== null && <CopyCommand command={`spawn mission resume --id ${mission.id}`} />}
        </div>
      )}
      {panel === "hold" && hold && <HoldPanel hold={hold} />}
      {panel === "info" && <InfoPanel mission={mission} />}
    </section>
  );
}

function HoldPanel({ hold }: { hold: SourceHold }) {
  const { locale, t } = useLocale();
  const left = hold.expires_ms === null ? null : hold.expires_ms - Date.now();
  return (
    <div className="space-y-2 border-t border-surface-border px-3 py-2.5 text-caption">
      <p className="text-muted-foreground">
        {t(
          "代码源已锁定：门禁照常运行，通过的任务等待合入。",
          "Source held: gates still run; accepted tasks wait to land.",
        )}
      </p>
      <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1">
        <DetailFact label={t("代码源", "Source")}>
          <span className="break-all font-mono">{hold.source}</span>
        </DetailFact>
        {hold.reason && <DetailFact label={t("原因", "Reason")}>{hold.reason}</DetailFact>}
        <DetailFact label={t("锁定于", "Taken")}>
          <span title={absoluteTitle(hold.held_at_ms, locale)}>
            {relativeTime(hold.held_at_ms, locale)}
            {hold.by ? ` · ${hold.by}` : ""}
          </span>
        </DetailFact>
        {left !== null && (
          <DetailFact label={t("到期", "Expires")}>
            <span className="tnum" title={absoluteTitle(hold.expires_ms, locale)}>
              {left > 0
                ? t(`${formatDuration(left)} 后`, `in ${formatDuration(left)}`)
                : t("已过期，集成器下一轮解除", "past its bound: ends at the integrator's next pass")}
            </span>
          </DetailFact>
        )}
        {hold.waiting.length > 0 && (
          <DetailFact label={t("等待合入", "Waiting")}>
            <span className="tnum font-mono">{hold.waiting.map((tk) => `T${tk}`).join(" ")}</span>
          </DetailFact>
        )}
      </dl>
      <CopyCommand command={`spawn mission release --source ${hold.source}`} />
    </div>
  );
}

function InfoPanel({ mission }: { mission: Mission }) {
  const { locale, t } = useLocale();
  const originLabel = mission.origin
    ? locale === "zh"
      ? (ORIGIN_ZH[mission.origin.toLowerCase()] ?? mission.origin)
      : mission.origin
    : null;
  const accept =
    mission.accept === "gate"
      ? t("仅门禁", "gate alone")
      : mission.accept === "review"
        ? t("评审后门禁", "review, then gate")
        : mission.accept;
  const budget = mission.budget
    ? [
        mission.budget.minutes !== null && t(`${mission.budget.minutes} 分钟`, `${mission.budget.minutes} min`),
        mission.budget.tool_calls !== null &&
          t(`${mission.budget.tool_calls} 次工具调用`, `${mission.budget.tool_calls} tool calls`),
      ]
        .filter(Boolean)
        .join(" · ")
    : "";
  return (
    <div className="space-y-2.5 border-t border-surface-border px-3 py-2.5 text-caption">
      <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 sm:grid-cols-[auto_minmax(0,1fr)_auto_minmax(0,1fr)]">
        {originLabel && <DetailFact label={t("来源", "Origin")}>{originLabel}</DetailFact>}
        <DetailFact label={t("创建", "Created")}>
          <Ago ms={mission.created_at_ms} />
        </DetailFact>
        <DetailFact label={t("更新", "Updated")}>
          <Ago ms={mission.updated_at_ms} />
        </DetailFact>
        {mission.gate && (
          <DetailFact label={t("门禁", "Gate")}>
            <span className="break-all font-mono">{mission.gate}</span>
          </DetailFact>
        )}
        {accept && <DetailFact label={t("接受方式", "Accept")}>{accept}</DetailFact>}
        {mission.baseline && (
          <DetailFact label={t("基线", "Baseline")}>
            <span className="select-all font-mono" title={mission.baseline}>
              {mission.baseline.slice(0, 10)}
            </span>
          </DetailFact>
        )}
        {budget && <DetailFact label={t("预算", "Budget")}>{budget}</DetailFact>}
        {mission.objectives?.backlog && (
          <DetailFact label={t("待办", "Backlog")}>
            <span className="break-all font-mono">{mission.objectives.backlog}</span>
          </DetailFact>
        )}
        {mission.objectives?.resident && (
          <DetailFact label={t("常驻", "Resident")}>{mission.objectives.resident}</DetailFact>
        )}
      </dl>
      {mission.sources.length > 0 && (
        <ul className="space-y-0.5">
          {mission.sources.map((s, i) => (
            <li key={`${s}-${i}`} className="break-all font-mono text-micro text-muted-foreground">
              {s}
            </li>
          ))}
        </ul>
      )}
      {mission.summary && (
        <div className="rounded-md bg-ok-tint px-3 py-2">
          <Markdown source={mission.summary} />
        </div>
      )}
      {mission.text && (
        <div className="max-h-56 overflow-y-auto rounded-md bg-page-canvas px-3 py-2">
          <Markdown source={mission.text} />
        </div>
      )}
    </div>
  );
}

function ApprovalQueue({ residents }: { residents: Resident[] }) {
  const { t } = useLocale();
  const proposed = residents.filter((r) => r.state === "proposed");
  if (proposed.length === 0) return null;
  return (
    <section
      aria-label={t("等待审批的常驻 Agent", "Residents waiting for approval")}
      className="shrink-0 rounded-card border border-warning/30 bg-wait-tint"
    >
      <header className="flex items-center gap-2 px-3 py-2">
        <Hourglass size={14} className="shrink-0 text-warning" aria-hidden="true" />
        <h2 className="text-label font-medium text-foreground">
          {t(
            `${proposed.length} 个常驻 Agent 等待审批`,
            `${proposed.length} resident${proposed.length === 1 ? "" : "s"} waiting for approval`,
          )}
        </h2>
      </header>
      <ul className="divide-y divide-warning/15 border-t border-warning/20">
        {proposed.map((r, i) => (
          <li key={r.name ?? `index-${i}`} className="space-y-1.5 px-3 py-2">
            <div className="flex flex-wrap items-center gap-2 text-caption">
              <span className="text-label font-semibold text-foreground">{r.name ?? "—"}</span>
              {r.proposed_by && (
                <span className="text-muted-foreground">
                  {t(`由 ${r.proposed_by} 提议`, `proposed by ${r.proposed_by}`)}
                </span>
              )}
              <Ago ms={r.created_at_ms} className="tnum ml-auto text-micro text-faint-foreground" />
            </div>
            {r.charter && <Markdown source={r.charter} className="text-muted-foreground" />}
            <CopyCommand command={approveCommand(r.name)} />
          </li>
        ))}
      </ul>
    </section>
  );
}

const RESIDENT_STYLE: Record<Resident["state"], string> = {
  proposed: "bg-wait-tint text-warning ring-warning/30",
  approved: "bg-ok-tint text-success ring-success/25",
  retired: "bg-muted text-faint-foreground ring-surface-border",
  unknown: "bg-transparent text-faint-foreground ring-surface-border",
};

const RESIDENT_LABEL: Record<Resident["state"], [string, string]> = {
  proposed: ["待审批", "proposed"],
  approved: ["已启用", "approved"],
  retired: ["已停用", "retired"],
  unknown: ["未知", "unknown"],
};

function ResidentsDrawer({ residents, onClose }: { residents: Resident[]; onClose: () => void }) {
  const { t } = useLocale();
  return (
    <Drawer
      onClose={onClose}
      width="max-w-lg"
      header={
        <h2 className="flex items-center gap-2 text-body font-semibold text-foreground">
          <Users size={15} aria-hidden="true" />
          {t("常驻 Agent", "Residents")}
          <span className="tnum text-caption font-normal text-faint-foreground">
            {residents.length}
          </span>
        </h2>
      }
    >
      <ul className="min-h-0 flex-1 divide-y divide-surface-border overflow-y-auto">
        {residents.map((r, i) => (
          <li
            key={r.name ?? `index-${i}`}
            className={cx("space-y-1.5 px-4 py-3", r.state === "retired" && "opacity-60")}
          >
            <div className="flex min-w-0 items-center gap-2">
              <span className="min-w-0 truncate text-label font-medium text-foreground">
                {r.name ?? "—"}
              </span>
              <span
                className={cx(
                  "ml-auto inline-flex h-5 shrink-0 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
                  RESIDENT_STYLE[r.state],
                )}
              >
                {r.state === "unknown"
                  ? (r.raw_state ?? t("未知", "unknown"))
                  : t(...RESIDENT_LABEL[r.state])}
              </span>
            </div>
            {r.charter && <Markdown source={r.charter} className="text-muted-foreground" />}
            <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-micro text-faint-foreground">
              {r.approved_by && <span>{t(`审批：${r.approved_by}`, `approved by ${r.approved_by}`)}</span>}
              <AgentLink sessionId={r.session_id} agentId={r.agent_id} />
            </div>
            {r.state === "proposed" && <CopyCommand command={approveCommand(r.name)} />}
          </li>
        ))}
      </ul>
    </Drawer>
  );
}
