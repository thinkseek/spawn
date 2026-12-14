import {
  ArrowRight,
  CheckCircle2,
  Clock,
  Layers,
  RefreshCw,
  Repeat,
  ShieldAlert,
  Users,
  Workflow,
} from "lucide-react";
import { useMemo, useState } from "react";

import { relativeTime } from "../../format";
import type { Home } from "../../homeModel";
import type { Mission, MissionTask, Missions } from "../../missions";
import { handleHashLinkClick, withRouteContext } from "../../navigation";
import { missionClass, missionName, taskTitle } from "../../ordering";
import type { PollResult } from "../../storePoll";
import { AutomationsView, warmAutomations } from "../automations/AutomationsView";
import {
  MissionAskMasterButton,
  PauseButton,
  ResumeButton,
  refreshMissions,
} from "../missions/MissionActions";
import {
  Card,
  CardHeader,
  EmptyState,
  FOCUS_RING,
  LiveStatus,
  PageHeader,
  cx,
  tr,
  useLocale,
  type Locale,
} from "../ui";

export { warmAutomations };
const RUNS_PREVIEW = 12;

function taskStateMeta(
  state: MissionTask["state"],
  locale: Locale,
): { label: string; cls: string } {
  switch (state) {
    case "landed":
      return { label: tr(locale, "已合入", "Landed"), cls: "bg-ok-tint text-success" };
    case "accepted":
      return { label: tr(locale, "已验收", "Accepted"), cls: "bg-ok-tint text-success" };
    case "delivered":
    case "reported":
    case "landing":
      return { label: tr(locale, "待验收", "Ready to verify"), cls: "bg-info-tint text-info" };
    case "revise":
      return { label: tr(locale, "返工中", "Revising"), cls: "bg-wait-tint text-warning" };
    case "assigned":
      return { label: tr(locale, "执行中", "In flight"), cls: "bg-info-tint text-info" };
    case "cancelled":
      return { label: tr(locale, "已取消", "Cancelled"), cls: "bg-muted text-muted-foreground" };
    default:
      return { label: state, cls: "bg-muted text-muted-foreground" };
  }
}

function missionStateBadge(mission: Mission, locale: Locale): { label: string; cls: string } {
  if (mission.halted)
    return { label: tr(locale, "已阻断", "Halted"), cls: "bg-fail-tint text-destructive" };
  if (mission.paused)
    return { label: tr(locale, "已暂停", "Paused"), cls: "bg-wait-tint text-warning" };
  if (missionClass(mission) === "closed")
    return { label: tr(locale, "已结束", "Closed"), cls: "bg-muted text-muted-foreground" };
  return { label: tr(locale, "运行中", "Running"), cls: "bg-ok-tint text-success" };
}

export function AutomationView({
  missions,
  home,
  readOnly,
  onNavigateHash,
  onOpenNewTask,
}: {
  missions: PollResult<Missions>;
  home: PollResult<Home>;
  readOnly: boolean;
  onNavigateHash: (hash: string) => void;
  onOpenNewTask?: () => void;
}) {
  const { locale } = useLocale();
  const [showAllRuns, setShowAllRuns] = useState(false);

  const data = missions.data;
  const missionList = data?.missions ?? [];
  const residents = data?.residents ?? [];
  const liveResidents = home.data?.always_on.residents ?? [];

  const runs = useMemo(() => {
    const list = missionList.flatMap((m) => {
      const mLabel = missionName(m);
      return m.tasks.map((task) => ({
        missionId: m.id,
        missionLabel: mLabel,
        task,
        title:
          task.label ??
          taskTitle(task, { missionName: mLabel }) ??
          tr(locale, "未命名任务", "Untitled task"),
        updatedAt: task.updated_at_ms ?? task.created_at_ms ?? 0,
      }));
    });
    return list.sort((a, b) => b.updatedAt - a.updatedAt);
  }, [missionList, locale]);

  const visibleRuns = showAllRuns ? runs : runs.slice(0, RUNS_PREVIEW);
  const activeLines = missionList.filter((e) => missionClass(e) !== "closed").length;

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        repeatsNav
        title={
          <h1 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "自动化", "Automation")}
          </h1>
        }
      >
        <a
          href="#/scorecard"
          onClick={(e) => handleHashLinkClick(e, "#/scorecard", onNavigateHash)}
          className={cx(
            "inline-flex h-7 items-center gap-1 rounded-control px-2 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING,
          )}
        >
          {tr(locale, "自治评分卡", "Scorecard")}
          <ArrowRight size={12} aria-hidden="true" />
        </a>
        <LiveStatus
          error={missions.error}
          label={
            data
              ? tr(
                  locale,
                  `${activeLines} 条运行任务线 · ${runs.length} 条运行记录`,
                  `${activeLines} active line${activeLines === 1 ? "" : "s"} · ${runs.length} runs`,
                )
              : tr(locale, "连接中", "Connecting")
          }
        />
      </PageHeader>

      <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-6">
        <div className="mx-auto flex max-w-[1280px] flex-col gap-5">
          <div
            role="note"
            data-testid="automation-runtime-scope"
            className="flex flex-wrap items-center gap-2 rounded-card border border-surface-border bg-inset px-3.5 py-2.5 text-caption text-muted-foreground"
          >
            <Clock size={14} className="shrink-0 text-info" aria-hidden="true" />
            <span className="min-w-0 flex-1">
              {tr(
                locale,
                "当前接入真实任务线、常驻循环、已授权定时/事件触发器、长期目标与执行时间线；付费与外发授权保持严格分离。",
                "Connected to live task lines, resident loops, authorized schedules/event triggers, long-running goals, and execution timelines with separate paid and outbound authorizations.",
              )}
            </span>
          </div>

          <AutomationsView canMutate={!readOnly} />

          {!data && missions.error ? (
            <Card className="p-5">
              <div className="flex flex-col items-start gap-3">
                <p className="flex items-center gap-2 text-body font-medium text-destructive">
                  <ShieldAlert size={16} aria-hidden="true" />
                  {tr(
                    locale,
                    `无法读取任务线与运行记录：${missions.error}`,
                    `Could not load task lines and runs: ${missions.error}`,
                  )}
                </p>
                <div className="flex flex-wrap gap-2">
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
                    onClick={(e) => handleHashLinkClick(e, "#/fleet", onNavigateHash)}
                    className={cx(
                      "inline-flex h-8 items-center rounded-control bg-inset px-3 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover",
                      FOCUS_RING,
                    )}
                  >
                    {tr(locale, "前往首页检查连接", "Check connection on Home")}
                  </a>
                </div>
              </div>
            </Card>
          ) : !data ? (
            <div className="py-12 text-center text-caption text-faint-foreground">
              {tr(locale, "正在加载任务线与运行记录…", "Loading task lines and run records…")}
            </div>
          ) : missionList.length === 0 ? (
            <Card className="p-6">
              <EmptyState
                icon={<Workflow size={20} />}
                title={tr(locale, "暂无运行中的任务线", "No task lines yet")}
                hint={
                  readOnly
                    ? tr(
                        locale,
                        "当前为只读模式；有运行中的项目任务线后会显示在这里。",
                        "Read-only mode: active project task lines appear here once created.",
                      )
                    : tr(
                        locale,
                        "从项目发出首个任务后，任务线与每次执行记录会汇总到这里。",
                        "Issue a first task from Projects; task lines and every execution record appear here.",
                      )
                }
              />
              <div className="mt-4 flex flex-wrap justify-center gap-2">
                {!readOnly && onOpenNewTask && (
                  <button
                    type="button"
                    onClick={onOpenNewTask}
                    className={cx(
                      "inline-flex h-9 items-center gap-1.5 rounded-control bg-primary px-4 text-caption font-semibold text-primary-foreground shadow-btn hover:opacity-90 pointer-coarse:h-11",
                      FOCUS_RING,
                    )}
                  >
                    {tr(locale, "创建首个任务", "Create first task")}
                  </button>
                )}
                <a
                  href="#/missions"
                  onClick={(e) => handleHashLinkClick(e, "#/missions", onNavigateHash)}
                  className={cx(
                    "inline-flex h-9 items-center rounded-control bg-inset px-3.5 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover pointer-coarse:h-11",
                    FOCUS_RING,
                  )}
                >
                  {tr(locale, "打开项目", "Open Projects")}
                </a>
              </div>
            </Card>
          ) : (
            <>
              <Card>
                <CardHeader
                  icon={<Repeat size={14} />}
                  title={tr(locale, "任务线", "Task lines")}
                  meta={
                    <span className="tnum text-caption text-faint-foreground">
                      {tr(locale, `共 ${missionList.length} 条`, `${missionList.length} total`)}
                    </span>
                  }
                />
                <ul className="divide-y divide-surface-border">
                  {missionList.map((m) => {
                    const badge = missionStateBadge(m, locale);
                    const label = missionName(m);
                    const projectHash =
                      m.id !== null
                        ? withRouteContext("#/missions", { missionId: m.id, from: "#/automation" })
                        : "#/missions";
                    const done = m.tasks.filter(
                      (t) => t.state === "landed" || t.state === "accepted",
                    ).length;
                    return (
                      <li
                        key={m.id ?? label}
                        className="flex flex-wrap items-center gap-x-3 gap-y-2 px-4 py-3"
                      >
                        <div className="min-w-0 flex-1 basis-56">
                          <div className="flex min-w-0 flex-wrap items-center gap-2">
                            <a
                              href={projectHash}
                              onClick={(e) => handleHashLinkClick(e, projectHash, onNavigateHash)}
                              className={cx(
                                "min-w-0 truncate rounded-chip text-label font-semibold text-foreground hover:underline",
                                FOCUS_RING,
                              )}
                            >
                              {label}
                            </a>
                            <span
                              className={cx(
                                "inline-flex h-5 shrink-0 items-center rounded-chip px-2 text-micro font-medium",
                                badge.cls,
                              )}
                            >
                              {badge.label}
                            </span>
                            <span className="tnum text-micro text-faint-foreground">
                              {tr(
                                locale,
                                `${done}/${m.tasks.length} 项已完成`,
                                `${done}/${m.tasks.length} settled`,
                              )}
                            </span>
                          </div>
                          {m.halted && (
                            <p className="mt-1 truncate text-caption text-destructive">
                              {m.halted}
                            </p>
                          )}
                          {!m.halted && m.objectives?.resident && (
                            <p className="mt-0.5 text-micro text-muted-foreground">
                              {tr(
                                locale,
                                `常驻负责人：${m.objectives.resident}`,
                                `Resident: ${m.objectives.resident}`,
                              )}
                            </p>
                          )}
                        </div>
                        <div className="flex flex-wrap items-center gap-1.5">
                          {!readOnly && m.halt && m.id !== null && (
                            <ResumeButton
                              key={`${m.id}:${m.halt.event}`}
                              resume={{ mission: m.id, halt: m.halt.event }}
                            />
                          )}
                          {!readOnly &&
                            m.id !== null &&
                            !m.halted &&
                            !m.paused &&
                            missionClass(m) !== "closed" && (
                              <PauseButton mission={m.id} onPaused={refreshMissions} />
                            )}
                          {!readOnly && m.id !== null && (
                            <MissionAskMasterButton mission={m.id} title={label} />
                          )}
                          <a
                            href={projectHash}
                            onClick={(e) => handleHashLinkClick(e, projectHash, onNavigateHash)}
                            className={cx(
                              "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2.5 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover",
                              FOCUS_RING,
                            )}
                          >
                            {tr(locale, "查看项目", "Open project")}
                            <ArrowRight size={12} aria-hidden="true" />
                          </a>
                        </div>
                      </li>
                    );
                  })}
                </ul>
              </Card>

              {(residents.length > 0 || liveResidents.length > 0) && (
                <Card>
                  <CardHeader
                    icon={<Users size={14} />}
                    title={tr(locale, "常驻运行循环", "Resident loops")}
                    meta={
                      <span className="tnum text-caption text-faint-foreground">
                        {residents.length || liveResidents.length}
                      </span>
                    }
                  />
                  <ul className="divide-y divide-surface-border">
                    {residents.map((r, idx) => {
                      const sessionHash = r.session_id
                        ? withRouteContext(`#/sessions/${encodeURIComponent(r.session_id)}`, {
                            from: "#/automation",
                          })
                        : null;
                      return (
                        <li
                          key={r.name ?? `res-${idx}`}
                          className="flex flex-wrap items-center gap-2 px-4 py-2.5 text-caption"
                        >
                          <span className="font-medium text-foreground">
                            {r.name ?? tr(locale, "未命名常驻", "Unnamed resident")}
                          </span>
                          <span className="rounded-chip bg-inset px-2 py-0.5 text-micro text-muted-foreground">
                            {r.state}
                          </span>
                          {sessionHash && (
                            <a
                              href={sessionHash}
                              onClick={(e) => handleHashLinkClick(e, sessionHash, onNavigateHash)}
                              className={cx(
                                "ml-auto inline-flex items-center gap-1 rounded-chip text-info hover:underline",
                                FOCUS_RING,
                              )}
                            >
                              {tr(locale, "调用链", "Call chain")}
                              <ArrowRight size={11} aria-hidden="true" />
                            </a>
                          )}
                        </li>
                      );
                    })}
                  </ul>
                </Card>
              )}

              <Card>
                <CardHeader
                  icon={<CheckCircle2 size={14} />}
                  title={tr(locale, "最近运行记录", "Recent run records")}
                  meta={
                    <span className="tnum text-caption text-faint-foreground">
                      {tr(
                        locale,
                        `${runs.length} 条记录`,
                        `${runs.length} run${runs.length === 1 ? "" : "s"}`,
                      )}
                    </span>
                  }
                />
                {runs.length === 0 ? (
                  <p className="px-4 py-4 text-caption text-muted-foreground">
                    {tr(locale, "尚无任务执行记录。", "No task executions recorded yet.")}
                  </p>
                ) : (
                  <>
                    <ul className="divide-y divide-surface-border">
                      {visibleRuns.map((row) => {
                        const meta = taskStateMeta(row.task.state, locale);
                        const ctx = {
                          missionId: row.missionId,
                          taskId: row.task.id,
                          from: "#/automation",
                        };
                        const taskHash = withRouteContext("#/missions", ctx);
                        const sessionHash = row.task.session_id
                          ? withRouteContext(
                              `#/sessions/${encodeURIComponent(row.task.session_id)}`,
                              ctx,
                            )
                          : null;
                        const gradingHash = withRouteContext("#/grading", ctx);
                        return (
                          <li
                            key={`${row.missionId ?? "m"}:${row.task.id ?? row.title}:${row.updatedAt}`}
                            className="flex flex-wrap items-center gap-x-3 gap-y-1.5 px-4 py-2.5 text-caption"
                          >
                            <div className="min-w-0 flex-1 basis-52">
                              <div className="flex min-w-0 items-center gap-2">
                                <span
                                  className={cx(
                                    "inline-flex h-5 shrink-0 items-center rounded-chip px-1.5 text-micro font-medium",
                                    meta.cls,
                                  )}
                                >
                                  {meta.label}
                                </span>
                                <a
                                  href={taskHash}
                                  onClick={(e) => handleHashLinkClick(e, taskHash, onNavigateHash)}
                                  className={cx(
                                    "min-w-0 truncate rounded-chip text-label font-medium text-foreground hover:underline",
                                    FOCUS_RING,
                                  )}
                                >
                                  {row.title}
                                </a>
                              </div>
                              <p className="mt-0.5 truncate text-micro text-faint-foreground">
                                {row.missionLabel}
                                {row.updatedAt > 0 && ` · ${relativeTime(row.updatedAt, locale)}`}
                                {row.task.last_gate?.verdict &&
                                  ` · ${tr(locale, "门禁", "Gate")}: ${row.task.last_gate.verdict}`}
                              </p>
                            </div>
                            <div className="flex flex-wrap items-center gap-2 text-micro">
                              {sessionHash && (
                                <a
                                  href={sessionHash}
                                  onClick={(e) =>
                                    handleHashLinkClick(e, sessionHash, onNavigateHash)
                                  }
                                  className={cx(
                                    "rounded-chip text-muted-foreground hover:text-foreground hover:underline",
                                    FOCUS_RING,
                                  )}
                                >
                                  {tr(locale, "调用链", "Call chain")}
                                </a>
                              )}
                              <a
                                href={gradingHash}
                                onClick={(e) => handleHashLinkClick(e, gradingHash, onNavigateHash)}
                                className={cx(
                                  "inline-flex items-center gap-0.5 rounded-chip text-muted-foreground hover:text-foreground hover:underline",
                                  FOCUS_RING,
                                )}
                              >
                                <Layers size={11} aria-hidden="true" />
                                {tr(locale, "评级", "Grading")}
                              </a>
                            </div>
                          </li>
                        );
                      })}
                    </ul>
                    {runs.length > RUNS_PREVIEW && (
                      <div className="border-t border-surface-border px-4 py-2">
                        <button
                          type="button"
                          onClick={() => setShowAllRuns((v) => !v)}
                          className={cx(
                            "rounded-chip text-caption font-medium text-muted-foreground hover:text-foreground hover:underline",
                            FOCUS_RING,
                          )}
                        >
                          {showAllRuns
                            ? tr(locale, "收起较早记录", "Show fewer")
                            : tr(
                                locale,
                                `查看全部 ${runs.length} 条记录`,
                                `Show all ${runs.length} runs`,
                              )}
                        </button>
                      </div>
                    )}
                  </>
                )}
              </Card>
            </>
          )}
        </div>
      </div>
    </main>
  );
}
