import {
  ArrowRight,
  CheckCircle2,
  Clock,
  Layers,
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
import { localizeHaltReason, missionClass, missionName, taskTitle } from "../../ordering";
import type { PollResult } from "../../storePoll";
import { AutomationsView, warmAutomations } from "../automations/AutomationsView";
import { MissionQuickActions, MissionRetryButtons } from "../missions/MissionActions";
import {
  BTN_PRIMARY,
  BTN_SUBTLE,
  Card,
  CardHeader,
  EmptyState,
  FOCUS_RING,
  LINK_MUTED,
  LiveStatus,
  PageShell,
  ShowMoreButton,
  ToneChip,
  type Tone,
  cx,
  tr,
  useLocale,
  verdictLabel,
  type Locale,
} from "../ui";

export { warmAutomations };
const RUNS_PREVIEW = 12;

const TASK_STATE_META: Record<string, { zh: string; en: string; tone: Tone }> = {
  landed: { zh: "已合入", en: "Landed", tone: "ok" },
  accepted: { zh: "已验收", en: "Accepted", tone: "ok" },
  delivered: { zh: "待验收", en: "Ready to verify", tone: "info" },
  reported: { zh: "待验收", en: "Ready to verify", tone: "info" },
  landing: { zh: "待验收", en: "Ready to verify", tone: "info" },
  revise: { zh: "返工中", en: "Revising", tone: "warn" },
  in_progress: { zh: "执行中", en: "In progress", tone: "info" },
  assigned: { zh: "已分配", en: "Assigned", tone: "info" },
  cancelled: { zh: "已取消", en: "Cancelled", tone: "idle" },
  unknown: { zh: "未知", en: "Unknown", tone: "idle" },
};

function taskStateMeta(state: MissionTask["state"], locale: Locale): { label: string; tone: Tone } {
  const m = TASK_STATE_META[state];
  return m ? { label: tr(locale, m.zh, m.en), tone: m.tone } : { label: state, tone: "idle" };
}

function missionStateBadge(mission: Mission, locale: Locale): { label: string; tone: Tone } {
  if (mission.halted) return { label: tr(locale, "已阻断", "Halted"), tone: "fail" };
  if (mission.paused) return { label: tr(locale, "已暂停", "Paused"), tone: "warn" };
  if (missionClass(mission) === "closed") return { label: tr(locale, "已结束", "Closed"), tone: "idle" };
  return { label: tr(locale, "运行中", "Running"), tone: "ok" };
}

export function AutomationView(p: {
  missions: PollResult<Missions>;
  home: PollResult<Home>;
  readOnly: boolean;
  onNavigateHash: (hash: string) => void;
  onOpenNewTask?: () => void;
}) {
  const { missions, home, readOnly, onNavigateHash, onOpenNewTask } = p;
  const { locale, t } = useLocale();
  const [showAllRuns, setShowAllRuns] = useState(false);

  const data = missions.data;
  const missionList = data?.missions ?? [];
  const residents = data?.residents ?? [];
  const liveResidents = home.data?.always_on.residents ?? [];

  const runs = useMemo(
    () =>
      missionList
        .flatMap((m) => {
          const mLabel = missionName(m);
          return m.tasks.map((task) => ({
            missionId: m.id,
            missionLabel: mLabel,
            task,
            title:
              task.label ?? taskTitle(task, { missionName: mLabel }) ?? t("未命名任务", "Untitled task"),
            updatedAt: task.updated_at_ms ?? task.created_at_ms ?? 0,
          }));
        })
        .sort((a, b) => b.updatedAt - a.updatedAt),
    [missionList, t],
  );

  const visibleRuns = showAllRuns ? runs : runs.slice(0, RUNS_PREVIEW);
  const activeLines = missionList.filter((e) => missionClass(e) !== "closed").length;

  return (
    <PageShell
      repeatsNav
      title={<h1 className="line-clamp-1 break-words text-title font-semibold tracking-tight text-foreground">{t("自动化", "Automation")}</h1>}
      bodyClassName="p-4 sm:p-5"
      actions={
        <>
          <a
            href="#/scorecard"
            onClick={(e) => handleHashLinkClick(e, "#/scorecard", onNavigateHash)}
            className={cx(
              "sp-touch-hit inline-flex h-7 items-center justify-center gap-1 rounded-control px-2 text-caption font-medium pointer-coarse:h-8",
              "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            {t("自治评分卡", "Scorecard")}
            <ArrowRight size={12} aria-hidden="true" />
          </a>
          <LiveStatus
            error={missions.error}
            label={
              data
                ? t(
                    `${activeLines} 条运行任务线 · ${runs.length} 条运行记录`,
                    `${activeLines} active line${activeLines === 1 ? "" : "s"} · ${runs.length} runs`,
                  )
                : t("连接中", "Connecting")
            }
          />
        </>
      }
    >
      <div className="mx-auto flex max-w-[1440px] flex-col gap-5">
        <div>
          <AutomationsView canMutate={!readOnly} />
        </div>

        {!data && missions.error ? (
          <Card className="p-5">
            <div className="flex flex-col items-start gap-3">
              <p className="flex items-center gap-2 text-body font-medium text-destructive">
                <ShieldAlert size={16} aria-hidden="true" />
                {t(`无法读取任务线与运行记录：${missions.error}`, `Could not load task lines and runs: ${missions.error}`)}
              </p>
              <MissionRetryButtons
                onNavigateHash={onNavigateHash}
                homeLabel={t("前往首页检查连接", "Check connection on Home")}
              />
            </div>
          </Card>
        ) : !data ? (
          <div className="py-12 text-center text-caption text-faint-foreground">
            {t("正在加载任务线与运行记录…", "Loading task lines and run records…")}
          </div>
        ) : missionList.length === 0 ? (
          <Card className="p-6">
            <EmptyState
              icon={<Workflow size={20} />}
              title={t("暂无运行中的任务线", "No task lines yet")}
              hint={
                readOnly
                  ? t(
                      "当前为只读模式；有运行中的项目任务线后会显示在这里。",
                      "Read-only mode: active project task lines appear here once created.",
                    )
                  : t(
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
                  className={cx(BTN_PRIMARY, "px-4", FOCUS_RING)}
                >
                  {t("创建首个任务", "Create first task")}
                </button>
              )}
              <a
                href="#/missions"
                onClick={(e) => handleHashLinkClick(e, "#/missions", onNavigateHash)}
                className={cx(BTN_SUBTLE, "bg-inset px-3.5 text-foreground", FOCUS_RING)}
              >
                {t("打开项目", "Open Projects")}
              </a>
            </div>
          </Card>
        ) : (
          <>
            <Card>
              <CardHeader
                icon={<Repeat size={14} />}
                title={t("任务线", "Task lines")}
                meta={
                  <span className="tnum text-caption text-faint-foreground">
                    {t(`共 ${missionList.length} 条`, `${missionList.length} total`)}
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
                  const activeTasks = m.tasks.filter((tk) => tk.state !== "cancelled");
                  const done = activeTasks.filter(
                    (tk) => tk.state === "landed" || tk.state === "accepted",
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
                            title={label}
                            className={cx(
                              "sp-touch-hit inline-flex min-h-6 min-w-0 items-center truncate rounded-control text-label font-semibold text-foreground hover:underline pointer-coarse:min-h-7",
                              FOCUS_RING,
                            )}
                          >
                            {label}
                          </a>
                          <ToneChip tone={badge.tone} className="h-5 px-2">
                            {badge.label}
                          </ToneChip>
                          <span className="tnum text-micro text-faint-foreground">
                            {done > 0
                              ? t(`${done}/${activeTasks.length} 项已完成`, `${done}/${activeTasks.length} settled`)
                              : t(`${activeTasks.length} 项进行中`, `${activeTasks.length} active`)}
                          </span>
                        </div>
                        {m.halted && (
                          <p
                            className="mt-1 truncate text-caption text-destructive"
                            title={localizeHaltReason(m.halted, locale)}
                          >
                            {localizeHaltReason(m.halted, locale)}
                          </p>
                        )}
                        {!m.halted && m.objectives?.resident && (
                          <p className="mt-0.5 text-micro text-muted-foreground">
                            {t(`常驻负责人：${m.objectives.resident}`, `Resident: ${m.objectives.resident}`)}
                          </p>
                        )}
                      </div>
                      <div className="flex flex-wrap items-center gap-1">
                        <MissionQuickActions mission={m} readOnly={readOnly} />
                        <a
                          href={projectHash}
                          onClick={(e) => handleHashLinkClick(e, projectHash, onNavigateHash)}
                          className={cx(
                            "sp-touch-hit inline-flex h-7 items-center gap-1 rounded-control px-2 text-caption font-medium text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:h-8",
                            FOCUS_RING,
                          )}
                        >
                          {t("查看项目", "Open project")}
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
                  title={t("常驻运行循环", "Resident loops")}
                  meta={
                    <span className="tnum text-caption text-faint-foreground">
                      {residents.length > 0 ? residents.length : liveResidents.length}
                    </span>
                  }
                />
                <ul className="divide-y divide-surface-border">
                  {residents.length > 0
                    ? residents.map((r, idx) => {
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
                              {r.name ?? t("未命名常驻", "Unnamed resident")}
                            </span>
                            <span className="rounded-chip bg-inset px-2 py-0.5 text-micro text-muted-foreground">
                              {r.state === "proposed"
                                ? t("待审批", "proposed")
                                : r.state === "approved"
                                  ? t("已启用", "approved")
                                  : r.state === "retired"
                                    ? t("已停用", "retired")
                                    : r.state}
                            </span>
                            {sessionHash && (
                              <a
                                href={sessionHash}
                                onClick={(e) => handleHashLinkClick(e, sessionHash, onNavigateHash)}
                                className={cx(
                                  "sp-touch-hit ml-auto inline-flex h-6 items-center gap-1 rounded-control text-info hover:underline pointer-coarse:h-7",
                                  FOCUS_RING,
                                )}
                              >
                                {t("调用链", "Call chain")}
                                <ArrowRight size={11} aria-hidden="true" />
                              </a>
                            )}
                          </li>
                        );
                      })
                    : liveResidents.map((r, idx) => {
                        const kind = r.state.kind;
                        const tone: Tone =
                          kind === "working"
                            ? "ok"
                            : kind === "waiting"
                              ? "info"
                              : kind === "idle"
                                ? "idle"
                                : "warn";
                        const stateLabel =
                          kind === "working"
                            ? t(`执行中 #${r.state.task}`, `Working #${r.state.task}`)
                            : kind === "waiting"
                              ? t(`等待子任务 (${r.state.children.length})`, `Waiting (${r.state.children.length})`)
                              : kind === "idle"
                                ? t("待命", "Idle")
                                : t("离线", "Down");
                        return (
                          <li
                            key={r.name ?? `live-res-${idx}`}
                            className="flex flex-wrap items-center gap-2 px-4 py-2.5 text-caption"
                          >
                            <span className="font-medium text-foreground">{r.name}</span>
                            <ToneChip tone={tone} className="h-5 px-2">
                              {stateLabel}
                            </ToneChip>
                            {r.remote && (
                              <span className="rounded-chip bg-inset px-2 py-0.5 text-micro text-faint-foreground">
                                {t("远端节点", "Remote")}
                              </span>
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
                title={t("最近运行记录", "Recent run records")}
                meta={
                  <span className="tnum text-caption text-faint-foreground">
                    {t(`${runs.length} 条记录`, `${runs.length} run${runs.length === 1 ? "" : "s"}`)}
                  </span>
                }
              />
              {runs.length === 0 ? (
                <p className="px-4 py-4 text-caption text-muted-foreground">
                  {t("尚无任务执行记录。", "No task executions recorded yet.")}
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
                      const runMeta = [
                        row.missionLabel,
                        row.updatedAt > 0 ? relativeTime(row.updatedAt, locale) : null,
                        row.task.last_gate?.verdict
                          ? `${t("门禁", "Gate")}: ${verdictLabel(row.task.last_gate.verdict, locale)}`
                          : null,
                      ]
                        .filter(Boolean)
                        .join(" · ");
                      return (
                        <li
                          key={`${row.missionId ?? "m"}:${row.task.id ?? row.title}:${row.updatedAt}`}
                          className="flex flex-wrap items-center gap-x-3 gap-y-1.5 px-4 py-2.5 text-caption"
                        >
                          <div className="min-w-0 flex-1 basis-52">
                            <div className="flex min-w-0 items-center gap-2">
                              <ToneChip tone={meta.tone} className="h-5">
                                {meta.label}
                              </ToneChip>
                              <a
                                href={taskHash}
                                onClick={(e) => handleHashLinkClick(e, taskHash, onNavigateHash)}
                                title={row.title}
                                className={cx(
                                  "sp-touch-hit inline-flex min-h-6 min-w-0 items-center truncate rounded-control text-label font-medium text-foreground hover:underline pointer-coarse:min-h-7",
                                  FOCUS_RING,
                                )}
                              >
                                {row.title}
                              </a>
                            </div>
                            <p className="mt-0.5 truncate text-micro text-faint-foreground" title={runMeta}>
                              {runMeta}
                            </p>
                          </div>
                          <div className="flex flex-wrap items-center gap-2 text-micro">
                            {sessionHash && (
                              <a
                                href={sessionHash}
                                onClick={(e) => handleHashLinkClick(e, sessionHash, onNavigateHash)}
                                className={cx("sp-touch-hit inline-flex h-6 items-center pointer-coarse:h-7", LINK_MUTED, "text-muted-foreground", FOCUS_RING)}
                              >
                                {t("调用链", "Call chain")}
                              </a>
                            )}
                            <a
                              href={gradingHash}
                              onClick={(e) => handleHashLinkClick(e, gradingHash, onNavigateHash)}
                              className={cx(
                                "sp-touch-hit inline-flex h-6 items-center gap-0.5 text-muted-foreground pointer-coarse:h-7",
                                LINK_MUTED,
                                FOCUS_RING,
                              )}
                            >
                              <Layers size={11} aria-hidden="true" />
                              {t("评级", "Grading")}
                            </a>
                          </div>
                        </li>
                      );
                    })}
                  </ul>
                  {runs.length > RUNS_PREVIEW && (
                    <div className="border-t border-surface-border px-4 py-2">
                      <ShowMoreButton
                        locale={locale}
                        expanded={showAllRuns}
                        total={runs.length}
                        hidden={runs.length - RUNS_PREVIEW}
                        onToggle={() => setShowAllRuns((v) => !v)}
                      />
                    </div>
                  )}
                </>
              )}
            </Card>
          </>
        )}
        <p
          role="note"
          data-testid="automation-runtime-scope"
          className="flex items-center gap-1.5 px-1 text-micro text-faint-foreground"
        >
          <Clock size={12} className="shrink-0 text-info" aria-hidden="true" />
          <span>
            {t(
              "实时接入任务线、常驻循环、已授权定时/事件触发器、长期目标与执行时间线；付费与外发授权保持分离。",
              "Live task lines, resident loops, authorized schedules/triggers, goals, and timelines; paid and outbound authorizations stay separate.",
            )}
          </span>
        </p>
      </div>
    </PageShell>
  );
}
