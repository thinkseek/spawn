import { ArrowRight, CircleDollarSign, Hourglass, Info, Lock, MessageSquarePlus, OctagonAlert, PauseCircle, RefreshCw, ShieldCheck, Target, Users } from "lucide-react";
import { Suspense, useEffect, useMemo, useState } from "react";
import type { ReactNode } from "react";

import { RouteErrorBoundary, retryableLazy } from "../RouteErrorBoundary";

import { useStorePoll, type PollResult } from "../../storePoll";
import type { SourceHold } from "../../attention";
import { absoluteTitle, formatDuration, relativeTime } from "../../format";
import type { Mission, Missions, Resident } from "../../missions";
import { approveCommand } from "../../missions";
import { handleHashLinkClick, missionTargetFromHash, withRouteContext, type MissionTarget } from "../../navigation";
import { effectiveSnapshotFreshness, missionClass, missionName } from "../../ordering";
import { fetchDashboard, peekDashboard } from "../../rsi";
import { freshAt } from "../../validated";
import { Ago, Drawer, EmptyState, FOCUS_RING, LiveStatus, PageHeader, cx, tr, useLocale, useNow } from "../ui";
import { Markdown } from "./Markdown";
import {
  CopyCommand,
  MissionAskMasterButton,
  PauseButton,
  ResumeButton,
  refreshMissions,
} from "./MissionActions";
import { ObjectivesPanel } from "./Objectives";
import type { HaltGuards } from "./TaskGate";
import { AgentLink } from "./parts";

// The timeline carries Motion and d3: loaded when first shown, so the first
// page stays light.
const MissionTimeline = retryableLazy(() =>
  import("./MissionTimeline").then((module) => ({ default: module.MissionTimeline })),
);

/**
 * Missions on one time axis, the residents that work them, and for the
 * mission in focus its objectives (`/api/objectives`) and the actions its
 * state asks for (resume a halt, release a held source). App polls
 * /api/missions and shares it with the rest of the page.
 */
export function MissionsView({
  missions,
  target: targetProp,
  readOnly = false,
  onSelectMission,
  onOpenNewTask,
  resolveTakeoverHash,
  onNavigateHash,
}: {
  missions: PollResult<Missions>;
  /** Deep-link target captured by App at boot/hashchange (survives the
   * canonicalizing replaceState and lazy chunk load). When omitted the
   * component reads the hash itself (standalone/test usage). */
  target?: MissionTarget;
  /** Read-only viewer session: hides mutating controls. */
  readOnly?: boolean;
  /** Notify App when the user selects/clears a project so URL & sibling tabs stay in sync. */
  onSelectMission?: (missionId: number | null) => void;
  /** Open project-anchored task/chat creation (operator only). */
  onOpenNewTask?: (missionId: number | null) => void;
  /** Resolve a task's takeover destination (live terminal when present, else agent drawer). */
  resolveTakeoverHash?: (sessionId: string, missionId: number | null, taskId: number | null, from: string) => string;
  /** Navigate to another internal `#/...` hash preserving history. */
  onNavigateHash?: (hash: string) => void;
}) {
  const { locale } = useLocale();
  const now = useNow(15_000);
  const [residentsOpen, setResidentsOpen] = useState(false);
  // Fallback hash read for standalone use; App passes the authoritative
  // target so a cold deep link is not lost to the route-sync replaceState.
  const [hashTarget, setHashTarget] = useState<MissionTarget>(() =>
    missionTargetFromHash(typeof window === "undefined" ? "" : window.location.hash),
  );
  useEffect(() => {
    const onHashChange = () => setHashTarget(missionTargetFromHash(window.location.hash));
    window.addEventListener("hashchange", onHashChange);
    return () => window.removeEventListener("hashchange", onHashChange);
  }, []);
  const target = targetProp ?? hashTarget;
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
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        repeatsNav
        title={
          <h1 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "项目", "Projects")}
          </h1>
        }
      >
        {residents.length > 0 && (
          <button
            type="button"
            onClick={() => setResidentsOpen(true)}
            className={cx(
              "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control px-2 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <Users size={13} aria-hidden="true" />
            {tr(locale, "常驻", "Residents")}
            <span className="tnum text-faint-foreground">{residents.length}</span>
          </button>
        )}
        <LiveStatus
          error={missions.error}
          freshness={freshness.level}
          label={
            data
              ? freshness.level === "fresh"
                ? tr(locale, `${data.missions.length} 个任务`, `${data.missions.length} mission${data.missions.length === 1 ? "" : "s"}`)
                : `${freshness.label} · ${data.missions.length}`
              : tr(locale, "连接中", "Connecting")
          }
        />
      </PageHeader>

      {!data ? (
        <div className="grid flex-1 place-items-center p-6">
          {missions.error ? (
            <div className="flex max-w-md flex-col items-center gap-3 text-center">
              <p className="text-caption text-destructive">
                {tr(locale, `无法获取项目与任务列表：${missions.error}`, `Could not reach the projects API: ${missions.error}`)}
              </p>
              <div className="flex flex-wrap justify-center gap-2">
                <button
                  type="button"
                  onClick={refreshMissions}
                  className={cx(
                    "inline-flex h-8 items-center gap-1.5 rounded-control bg-primary px-3 text-caption font-semibold text-primary-foreground shadow-btn hover:opacity-90",
                    FOCUS_RING,
                  )}
                >
                  <RefreshCw size={12} aria-hidden="true" />
                  {tr(locale, "重新加载", "Retry")}
                </button>
                <a
                  href="#/fleet"
                  onClick={(event) => handleHashLinkClick(event, "#/fleet", onNavigateHash)}
                  className={cx(
                    "inline-flex h-8 items-center rounded-control bg-inset px-3 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  {tr(locale, "前往首页检查连接", "Check Home")}
                </a>
              </div>
            </div>
          ) : (
            <p className="text-caption text-faint-foreground">
              {tr(locale, "正在加载项目与任务…", "Loading projects…")}
            </p>
          )}
        </div>
      ) : (
        <MissionsBody
          data={data}
          target={target}
          readOnly={readOnly}
          onSelectMission={onSelectMission}
          onOpenNewTask={onOpenNewTask}
          resolveTakeoverHash={resolveTakeoverHash}
          onNavigateHash={onNavigateHash}
        />
      )}
      {residentsOpen && <ResidentsDrawer residents={residents} onClose={() => setResidentsOpen(false)} />}
    </main>
  );
}

/** The page body for one snapshot of /api/missions. `target` is the
 * deep-link mission/task parsed by the outer MissionsView from the hash
 * (lifted there so a cold load whose missions poll resolves after the App
 * canonicalizes the hash still applies the target). */
function MissionsBody({
  data,
  target,
  readOnly,
  onSelectMission,
  onOpenNewTask,
  resolveTakeoverHash,
  onNavigateHash,
}: {
  data: Missions;
  target: { missionId: number | null; taskId: number | null };
  readOnly: boolean;
  onSelectMission?: (missionId: number | null) => void;
  onOpenNewTask?: (missionId: number | null) => void;
  resolveTakeoverHash?: (sessionId: string, missionId: number | null, taskId: number | null, from: string) => string;
  onNavigateHash?: (hash: string) => void;
}) {
  const { locale } = useLocale();
  const [picked, setPicked] = useState<number | null>(() => target.missionId);
  const selectMission = (next: number | null) => {
    setPicked(next);
    onSelectMission?.(next);
  };
  const objectives = useStorePoll("objectives", fetchDashboard, 15_000, {
    live: ["missions"],
    initial: peekDashboard,
  });
  // The mission in focus: the one picked, or the only one still open.
  const open = data.missions.filter((mission) => missionClass(mission) !== "closed");
  const taskOwnerMissionId = useMemo(() => {
    if (target.taskId === null) return null;
    return (
      data.missions.find((mission) => mission.tasks.some((task) => task.id === target.taskId))?.id ??
      null
    );
  }, [data.missions, target.taskId]);
  const deepMissionId = taskOwnerMissionId ?? target.missionId;
  useEffect(() => {
    if (deepMissionId !== null) setPicked(deepMissionId);
  }, [deepMissionId]);
  const focus =
    data.missions.find((mission) => mission.id !== null && mission.id === picked) ??
    (picked === null && open.length === 1 ? open[0] : null);
  const guards = useMemo(() => {
    const map = new Map<number, HaltGuards>();
    for (const mission of objectives.data?.missions ?? []) {
      map.set(mission.id, {
        rejections: mission.gate_rejections,
        aborts: mission.gate_aborts,
        limit: objectives.data?.halt_after ?? 3,
      });
    }
    return map;
  }, [objectives.data]);
  const focusObjectives = objectives.data?.missions.find((mission) => mission.id === focus?.id) ?? null;

  if (data.missions.length === 0) {
    return (
      <div className="grid flex-1 place-items-center p-6">
        <div className="flex max-w-md flex-col items-center gap-4 text-center">
          <EmptyState
            icon={<Target size={20} />}
            title={tr(locale, "暂无项目任务", "No project tasks yet")}
            hint={
              readOnly
                ? tr(locale, "当前为只读模式；有项目任务后会显示在这里。", "Read-only mode: project tasks appear here once started.")
                : tr(locale, "从这里发起你的首个任务，随后在同一项目跟进进度、交付物、费用和验证证据。", "Start your first task here, then track progress, deliverables, spend and verification evidence in one place.")
            }
          />
          <div className="flex flex-wrap justify-center gap-2">
            {!readOnly && onOpenNewTask && (
              <button
                type="button"
                data-testid="create-first-task"
                onClick={() => onOpenNewTask(null)}
                className={cx(
                  "inline-flex h-9 items-center gap-1.5 rounded-control bg-primary px-4 text-caption font-semibold text-primary-foreground shadow-btn hover:opacity-90 pointer-coarse:h-11",
                  FOCUS_RING,
                )}
              >
                <MessageSquarePlus size={14} aria-hidden="true" />
                {tr(locale, "创建首个任务", "Create first task")}
              </button>
            )}
            <a
              href="#/settings"
              onClick={(event) => handleHashLinkClick(event, "#/settings", onNavigateHash)}
              className={cx(
                "inline-flex h-9 items-center rounded-control bg-inset px-3.5 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover pointer-coarse:h-11",
                FOCUS_RING,
              )}
            >
              {tr(locale, "检查订阅与策略", "Check subscriptions & policies")}
            </a>
          </div>
        </div>
      </div>
    );
  }
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {/* What needs a hand and the mission in focus: never more than half
          the height, so the timeline keeps its room. */}
      <div className="flex max-h-[50%] shrink-0 flex-col gap-2 overflow-y-auto px-4 pt-3 empty:hidden sm:px-5">
        <ApprovalQueue residents={data.residents} />
        {focus && (
          <MissionBar
            mission={focus}
            holds={data.holds}
            readOnly={readOnly}
            onOpenNewTask={onOpenNewTask}
            onNavigateHash={onNavigateHash}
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
            resolveTakeoverHash={resolveTakeoverHash}
            onNavigateHash={onNavigateHash}
          />
        </Suspense>
      </RouteErrorBoundary>
    </div>
  );
}

// ---------------------------------------------------------------------------
// The mission in focus

type Panel = "info" | "hold";

const STATE_TONE: Record<string, { dot: string; zh: string; en: string }> = {
  active: { dot: "bg-success", zh: "运行中", en: "running" },
  halted: { dot: "bg-warning", zh: "已中止", en: "halted" },
  paused: { dot: "bg-faint-foreground", zh: "已暂停", en: "paused" },
};

/** One line for the mission in focus: its name and state, and only the
 * actions its state asks for. Its settings fold into Info. */
function MissionBar({
  mission,
  holds,
  readOnly,
  onOpenNewTask,
  onNavigateHash,
}: {
  mission: Mission;
  holds: readonly SourceHold[];
  readOnly: boolean;
  onOpenNewTask?: (missionId: number | null) => void;
  onNavigateHash?: (hash: string) => void;
}) {
  const { locale } = useLocale();
  const [panel, setPanel] = useState<Panel | null>(null);
  const hold = mission.hold !== null ? (holds.find((entry) => entry.hold === mission.hold) ?? null) : null;
  const state = mission.halted ? "halted" : mission.paused ? "paused" : (mission.state ?? "unknown");
  const tone = STATE_TONE[state];
  const toggle = (next: Panel) => setPanel((current) => (current === next ? null : next));
  const evidenceHash = withRouteContext("#/features", {
    missionId: mission.id,
    from: mission.id !== null ? `#/missions?mission=${mission.id}` : "#/missions",
  });
  const costHash = withRouteContext("#/cost", {
    missionId: mission.id,
    from: mission.id !== null ? `#/missions?mission=${mission.id}` : "#/missions",
  });
  return (
    <section
      aria-label={tr(locale, `项目 ${missionName(mission)}`, `Project ${missionName(mission)}`)}
      className="rounded-card bg-surface shadow-card"
    >
      <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2 px-3 py-2">
        <h2 className="flex min-w-0 flex-1 basis-56 items-center gap-2">
          <span className="min-w-0 truncate text-label font-semibold text-foreground" title={mission.text ?? undefined}>
            {missionName(mission)}
          </span>
          <span className="flex shrink-0 items-center gap-1.5 text-caption font-normal text-muted-foreground">
            <span aria-hidden="true" className={cx("size-1.5 rounded-full", tone?.dot ?? "bg-faint-foreground")} />
            {tone ? tr(locale, tone.zh, tone.en) : state}
          </span>
        </h2>
        <div className="flex flex-wrap items-center gap-1.5">
          {!readOnly && onOpenNewTask && (
            <button
              type="button"
              data-testid="project-new-task"
              onClick={() => onOpenNewTask(mission.id)}
              className={cx(
                "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control bg-primary px-2.5 text-caption font-semibold text-primary-foreground shadow-btn hover:opacity-90 pointer-coarse:h-9",
                FOCUS_RING,
              )}
            >
              <MessageSquarePlus size={12} aria-hidden="true" />
              {tr(locale, "发起任务", "New task")}
            </button>
          )}
          {!readOnly && mission.halt && mission.id !== null && (
            <ResumeButton key={`${mission.id}:${mission.halt.event}`} resume={{ mission: mission.id, halt: mission.halt.event }} />
          )}
          {!readOnly && mission.id !== null && (
            <MissionAskMasterButton mission={mission.id} title={missionName(mission)} />
          )}
          {!readOnly &&
            mission.id !== null &&
            !mission.halted &&
            !mission.paused &&
            missionClass(mission) !== "closed" && (
              <PauseButton mission={mission.id} onPaused={refreshMissions} />
            )}
          <a
            href={evidenceHash}
            onClick={(event) => handleHashLinkClick(event, evidenceHash, onNavigateHash)}
            className={cx(
              "inline-flex h-7 shrink-0 items-center gap-1 rounded-control px-2 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <ShieldCheck size={12} aria-hidden="true" />
            {tr(locale, "验证证据", "Evidence")}
          </a>
          <a
            href={costHash}
            onClick={(event) => handleHashLinkClick(event, costHash, onNavigateHash)}
            className={cx(
              "inline-flex h-7 shrink-0 items-center gap-1 rounded-control px-2 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <CircleDollarSign size={12} aria-hidden="true" />
            {tr(locale, "费用", "Spend")}
            <ArrowRight size={11} aria-hidden="true" />
          </a>
          {hold && (
            <BarButton active={panel === "hold"} onClick={() => toggle("hold")} icon={<Lock size={12} />}>
              {tr(locale, "源已锁定", "Source held")}
            </BarButton>
          )}
          <BarButton active={panel === "info"} onClick={() => toggle("info")} icon={<Info size={12} />}>
            {tr(locale, "信息", "Info")}
          </BarButton>
        </div>
      </div>
      {mission.halted && (
        <p className="flex items-start gap-2 border-t border-surface-border px-3 py-2 text-caption text-warning">
          <OctagonAlert size={13} className="mt-px shrink-0" aria-hidden="true" />
          <span className="min-w-0 break-words">{mission.halted}</span>
        </p>
      )}
      {mission.paused && !mission.halted && (
        <p className="flex items-start gap-2 border-t border-surface-border px-3 py-2 text-caption text-muted-foreground">
          <PauseCircle size={13} className="mt-px shrink-0" aria-hidden="true" />
          <span className="min-w-0 break-words">
            {mission.paused.reason ?? tr(locale, "所有者已暂停此任务", "Paused by the owner")}
          </span>
          {mission.id !== null && <CopyCommand command={`spawn mission resume --id ${mission.id}`} />}
        </p>
      )}
      {panel === "hold" && hold && <HoldPanel hold={hold} />}
      {panel === "info" && <InfoPanel mission={mission} />}
    </section>
  );
}

function BarButton({
  active,
  onClick,
  icon,
  children,
}: {
  active: boolean;
  onClick: () => void;
  icon: ReactNode;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      aria-expanded={active}
      className={cx(
        "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control px-2 text-caption font-medium transition-colors",
        active ? "bg-surface-selected text-foreground" : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
        FOCUS_RING,
      )}
    >
      {icon}
      {children}
    </button>
  );
}

/** The owner's hold on the mission's source, and the one command that ends
 * it (the page has no write for it). */
function HoldPanel({ hold }: { hold: SourceHold }) {
  const { locale } = useLocale();
  const left = hold.expires_ms === null ? null : hold.expires_ms - Date.now();
  return (
    <div className="space-y-2 border-t border-surface-border px-3 py-2.5 text-caption">
      <p className="text-muted-foreground">
        {tr(
          locale,
          "代码源已锁定：门禁照常运行，通过的任务等待合入。",
          "Source held: gates still run; accepted tasks wait to land.",
        )}
      </p>
      <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1">
        <Fact label={tr(locale, "代码源", "Source")}>
          <span className="break-all font-mono">{hold.source}</span>
        </Fact>
        {hold.reason && <Fact label={tr(locale, "原因", "Reason")}>{hold.reason}</Fact>}
        <Fact label={tr(locale, "锁定于", "Taken")}>
          <span title={absoluteTitle(hold.held_at_ms, locale)}>
            {relativeTime(hold.held_at_ms, locale)}
            {hold.by ? ` · ${hold.by}` : ""}
          </span>
        </Fact>
        {left !== null && (
          <Fact label={tr(locale, "到期", "Expires")}>
            <span className="tnum" title={absoluteTitle(hold.expires_ms, locale)}>
              {left > 0
                ? tr(locale, `${formatDuration(left)} 后`, `in ${formatDuration(left)}`)
                : tr(locale, "已过期，集成器下一轮解除", "past its bound: ends at the integrator's next pass")}
            </span>
          </Fact>
        )}
        {hold.waiting.length > 0 && (
          <Fact label={tr(locale, "等待合入", "Waiting")}>
            <span className="tnum font-mono">{hold.waiting.map((task) => `T${task}`).join(" ")}</span>
          </Fact>
        )}
      </dl>
      <CopyCommand command={`spawn mission release --source ${hold.source}`} />
    </div>
  );
}

/** The mission's settings and texts, on the reader's ask. */
function InfoPanel({ mission }: { mission: Mission }) {
  const { locale } = useLocale();
  const accept =
    mission.accept === "gate"
      ? tr(locale, "仅门禁", "gate alone")
      : mission.accept === "review"
        ? tr(locale, "评审后门禁", "review, then gate")
        : mission.accept;
  const budget = mission.budget
    ? [
        mission.budget.minutes !== null ? `${mission.budget.minutes} min` : null,
        mission.budget.tool_calls !== null ? `${mission.budget.tool_calls} tool calls` : null,
      ]
        .filter(Boolean)
        .join(" · ")
    : "";
  return (
    <div className="space-y-2.5 border-t border-surface-border px-3 py-2.5 text-caption">
      <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 sm:grid-cols-[auto_minmax(0,1fr)_auto_minmax(0,1fr)]">
        {mission.origin && <Fact label={tr(locale, "来源", "Origin")}>{mission.origin}</Fact>}
        <Fact label={tr(locale, "创建", "Created")}>
          <Ago ms={mission.created_at_ms} />
        </Fact>
        <Fact label={tr(locale, "更新", "Updated")}>
          <Ago ms={mission.updated_at_ms} />
        </Fact>
        {mission.gate && (
          <Fact label={tr(locale, "门禁", "Gate")}>
            <span className="break-all font-mono">{mission.gate}</span>
          </Fact>
        )}
        {accept && <Fact label={tr(locale, "接受方式", "Accept")}>{accept}</Fact>}
        {mission.baseline && (
          <Fact label={tr(locale, "基线", "Baseline")}>
            <span className="select-all font-mono" title={mission.baseline}>
              {mission.baseline.slice(0, 10)}
            </span>
          </Fact>
        )}
        {budget && <Fact label={tr(locale, "预算", "Budget")}>{budget}</Fact>}
        {mission.objectives?.backlog && (
          <Fact label={tr(locale, "待办", "Backlog")}>
            <span className="break-all font-mono">{mission.objectives.backlog}</span>
          </Fact>
        )}
        {mission.objectives?.resident && (
          <Fact label={tr(locale, "常驻", "Resident")}>{mission.objectives.resident}</Fact>
        )}
      </dl>
      {mission.sources.length > 0 && (
        <ul className="space-y-0.5">
          {mission.sources.map((source, index) => (
            <li key={`${source}-${index}`} className="break-all font-mono text-micro text-muted-foreground">
              {source}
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

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt className="text-faint-foreground">{label}</dt>
      <dd className="min-w-0 text-foreground">{children}</dd>
    </>
  );
}

// ---------------------------------------------------------------------------
// Residents

/** Proposed residents block on a human: they lead the page. */
function ApprovalQueue({ residents }: { residents: Resident[] }) {
  const { locale } = useLocale();
  const proposed = residents.filter((resident) => resident.state === "proposed");
  if (proposed.length === 0) return null;
  return (
    <section
      aria-label={tr(locale, "等待审批的常驻 Agent", "Residents waiting for approval")}
      className="shrink-0 rounded-card border border-warning/30 bg-wait-tint"
    >
      <header className="flex items-center gap-2 px-3 py-2">
        <Hourglass size={14} className="shrink-0 text-warning" aria-hidden="true" />
        <h2 className="text-label font-medium text-foreground">
          {tr(
            locale,
            `${proposed.length} 个常驻 Agent 等待审批`,
            `${proposed.length} resident${proposed.length === 1 ? "" : "s"} waiting for approval`,
          )}
        </h2>
      </header>
      <ul className="divide-y divide-warning/15 border-t border-warning/20">
        {proposed.map((resident, index) => (
          <li key={resident.name ?? `index-${index}`} className="space-y-1.5 px-3 py-2">
            <div className="flex flex-wrap items-center gap-2 text-caption">
              <span className="text-label font-semibold text-foreground">{resident.name ?? "—"}</span>
              {resident.proposed_by && (
                <span className="text-muted-foreground">
                  {tr(locale, `由 ${resident.proposed_by} 提议`, `proposed by ${resident.proposed_by}`)}
                </span>
              )}
              <Ago ms={resident.created_at_ms} className="tnum ml-auto text-micro text-faint-foreground" />
            </div>
            {resident.charter && <Markdown source={resident.charter} className="text-muted-foreground" />}
            <CopyCommand command={approveCommand(resident.name)} />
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

function ResidentsDrawer({ residents, onClose }: { residents: Resident[]; onClose: () => void }) {
  const { locale } = useLocale();
  return (
    <Drawer
      onClose={onClose}
      width="max-w-lg"
      header={
        <h2 className="flex items-center gap-2 text-body font-semibold text-foreground">
          <Users size={15} aria-hidden="true" />
          {tr(locale, "常驻 Agent", "Residents")}
          <span className="tnum text-caption font-normal text-faint-foreground">{residents.length}</span>
        </h2>
      }
    >
      <ul className="min-h-0 flex-1 divide-y divide-surface-border overflow-y-auto">
        {residents.map((resident, index) => (
          <li
            key={resident.name ?? `index-${index}`}
            className={cx("space-y-1.5 px-4 py-3", resident.state === "retired" && "opacity-60")}
          >
            <div className="flex min-w-0 items-center gap-2">
              <span className="min-w-0 truncate text-label font-medium text-foreground">{resident.name ?? "—"}</span>
              <span
                className={cx(
                  "ml-auto inline-flex h-5 shrink-0 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
                  RESIDENT_STYLE[resident.state],
                )}
              >
                {resident.state === "unknown" ? (resident.raw_state ?? "unknown") : resident.state}
              </span>
            </div>
            {resident.charter && <Markdown source={resident.charter} className="text-muted-foreground" />}
            <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-micro text-faint-foreground">
              {resident.approved_by && <span>{tr(locale, `审批：${resident.approved_by}`, `approved by ${resident.approved_by}`)}</span>}
              <AgentLink sessionId={resident.session_id} agentId={resident.agent_id} />
            </div>
            {resident.state === "proposed" && <CopyCommand command={approveCommand(resident.name)} />}
          </li>
        ))}
      </ul>
    </Drawer>
  );
}
