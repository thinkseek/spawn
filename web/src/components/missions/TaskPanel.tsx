import { Check, CheckCircle2, Copy, Crosshair, FileText, GitBranch, Layers, RotateCcw, ShieldCheck, SquareTerminal, X } from "lucide-react";
import { motion } from "motion/react";
import { useEffect, useRef, useState, type ReactNode } from "react";

import { copyText } from "../../clipboard";
import { clockTime, formatDuration, relativeTime, stageDuration } from "../../format";
import { openMasterWithContext } from "../../masterContext";
import { PHASE_LABEL } from "../../missionTimeline";
import type { Lane, TaskBar } from "../../missionTimeline";
import {
  formatTaskGrading,
  isReviewable,
  stageStep,
  taskReviewCommands,
  type TaskReviewCommand,
} from "../../missions";
import { handleHashLinkClick, withRouteContext } from "../../navigation";
import { taskTitle } from "../../ordering";
import { VerdictBadge } from "../rsi/Phase";
import { FOCUS_RING, cx, tr, useLocale, type Locale } from "../ui";
import { taskLiveness } from "../../taskActivity";
import { taskRemoteLine } from "../../taskRemote";
import {
  attemptOutcomeLabel,
  handlerDisplay,
  recoveryToneClass,
  type TaskRecoveryView,
} from "../../taskRecovery";
import { TaskText, useTaskTexts } from "./TaskTexts";
import { AgentLink, Collapsible, TaskGradingDetails } from "./parts";
import { TaskActivityLine } from "./TaskActivity";
import { TaskCheckpoints } from "./TaskCheckpoints";
import { HaltGuardChips, TaskGateChecks, type HaltGuards } from "./TaskGate";
import { PHASE_COLOR, verdictColor } from "./timelineStyle";

const OUTCOME_LABEL: Record<TaskBar["outcome"], { zh: string; en: string; tone: string }> = {
  landed: { zh: "已合入", en: "landed", tone: "bg-ok-tint text-success ring-success/25" },
  accepted: { zh: "已接受", en: "accepted", tone: "bg-ok-tint text-success ring-success/25" },
  cancelled: { zh: "已取消", en: "cancelled", tone: "bg-muted text-muted-foreground ring-surface-border" },
  aborted: { zh: "已中止（超预算）", en: "aborted (over budget)", tone: "bg-fail-tint text-destructive ring-destructive/25" },
  open: { zh: "进行中", en: "in flight", tone: "bg-info-tint text-info ring-info/25" },
};

/** The selected task beside the timeline: what it came to, its stages and
 * verdicts, then its texts; the rest (gate logs, grading, candidate, review
 * commands) folds away until asked for. */
export function TaskPanel({
  bar,
  lane,
  now,
  guards,
  reduceMotion,
  readOnly = false,
  resolveTakeoverHash,
  onNavigateHash,
  onClose,
  onZoom,
}: {
  bar: TaskBar;
  lane: Lane;
  now: number;
  /** Its mission's halt guards, for an objective mission. */
  guards: HaltGuards | null;
  reduceMotion: boolean;
  readOnly?: boolean;
  resolveTakeoverHash?: (sessionId: string, missionId: number | null, taskId: number | null, from: string) => string;
  onNavigateHash?: (hash: string) => void;
  onClose: () => void;
  onZoom: () => void;
}) {
  const { locale } = useLocale();
  const reportRef = useRef<HTMLDivElement | null>(null);
  const task = bar.task;
  const grading = formatTaskGrading(task);
  const terminal = task.state === "landed" || task.state === "cancelled";
  const reviewCommands = isReviewable(task) ? taskReviewCommands(task.id, locale) : [];
  // Opened, the task's texts are read in full (the board sends their first
  // lines).
  const texts = useTaskTexts(task, true);
  const lastVerdict = [...bar.verdicts].reverse().find((verdict) => verdict.by === "gated") ?? null;
  const reason = lastVerdict?.reason ?? task.last_gate?.reason ?? null;
  const total = (bar.end ?? now) - bar.start;
  const outcome = OUTCOME_LABEL[bar.outcome];
  const title = task.label ?? taskTitle(task, { missionName: lane.name }) ?? tr(locale, "未命名任务", "Untitled task");
  const hasDetails = Boolean(task.candidate || task.metric || task.model === "cheap" || grading);
  const remoteLine = taskRemoteLine(task.remote, now, locale, task.raw_state ?? task.state);
  const hasReport = task.report !== null || (task.report_bytes ?? 0) > 0;
  const returnHash = withRouteContext("#/missions", {
    missionId: lane.mission.id,
    taskId: task.id,
  });
  const takeoverHash = task.session_id
    ? resolveTakeoverHash
      ? resolveTakeoverHash(task.session_id, lane.mission.id, task.id, returnHash)
      : withRouteContext(`#/fleet/${encodeURIComponent(task.session_id)}`, {
          missionId: lane.mission.id,
          taskId: task.id,
          from: returnHash,
        })
    : null;
  const traceHash = task.session_id
    ? withRouteContext(`#/sessions/${encodeURIComponent(task.session_id)}`, {
        missionId: lane.mission.id,
        taskId: task.id,
        from: returnHash,
      })
    : null;
  const gradingHash = withRouteContext("#/grading", {
    missionId: lane.mission.id,
    taskId: task.id,
    from: returnHash,
  });
  const evidenceHash = withRouteContext("#/features", {
    missionId: lane.mission.id,
    from: returnHash,
  });

  return (
    <motion.aside
      aria-label={tr(locale, `任务 ${task.id ?? ""}`, `Task ${task.id ?? ""}`)}
      initial={reduceMotion ? { opacity: 0 } : { opacity: 0, x: 16 }}
      animate={{ opacity: 1, x: 0 }}
      exit={reduceMotion ? { opacity: 0 } : { opacity: 0, x: 16 }}
      transition={{ duration: 0.16, ease: [0.2, 0.8, 0.2, 1] }}
      className="absolute inset-y-0 right-0 z-10 flex w-full max-w-[28rem] flex-col border-l border-surface-border bg-surface shadow-[var(--floating-shadow)] lg:static lg:shadow-none"
    >
      <header className="flex shrink-0 items-start gap-3 px-4 pt-3.5 pb-3">
        <div className="min-w-0 flex-1">
          <div className="truncate text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
            {lane.name}
          </div>
          {title && (
            <h3 className="mt-1 line-clamp-2 text-title-sm font-semibold text-foreground" title={title}>
              {title}
            </h3>
          )}
          <div className="mt-1 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-micro">
            {task.objective !== null && (
              <span className="text-faint-foreground">
                {tr(locale, `目标 ${task.objective}`, `Objective ${task.objective}`)}
              </span>
            )}
            <AgentLink sessionId={task.session_id} agentId={task.agent_id} />
          </div>
          {!terminal && (
            <div className="mt-1.5">
              <TaskActivityLine
                activity={task.activity}
                liveness={taskLiveness(task, Boolean(lane.mission.gate), now)}
                now={now}
              />
            </div>
          )}
          {!terminal && remoteLine && (
            <div
              className={cx(
                "mt-1 text-micro",
                remoteLine.tone === "warning"
                  ? "text-warning"
                  : remoteLine.tone === "success"
                    ? "text-success"
                    : "text-muted-foreground",
              )}
              data-remote-job-state={task.remote?.agent?.state ?? task.remote?.gate?.state ?? null}
            >
              {remoteLine.text}
            </div>
          )}
        </div>
        <button
          type="button"
          onClick={onZoom}
          title={tr(locale, "将时间轴缩放到此任务（Enter）", "Zoom the axis to this task (Enter)")}
          aria-label={tr(locale, "缩放到任务", "Zoom to task")}
          className={cx(
            "grid size-7 shrink-0 place-items-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING,
          )}
        >
          <Crosshair size={14} />
        </button>
        <button
          type="button"
          onClick={onClose}
          aria-label={tr(locale, "关闭详情", "Close detail")}
          title={tr(locale, "关闭（Esc）", "Close (Esc)")}
          className={cx(
            "grid size-7 shrink-0 place-items-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING,
          )}
        >
          <X size={15} />
        </button>
      </header>

      <div className="min-h-0 flex-1 space-y-4 overflow-y-auto px-4 pb-5">
        <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1.5 text-caption text-muted-foreground">
          <span
            className={cx(
              "inline-flex h-5 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
              outcome.tone,
            )}
          >
            {tr(locale, outcome.zh, outcome.en)}
            {bar.stalled && tr(locale, " · 任务已暂停", " · mission halted")}
          </span>
          <span className="tnum" title={tr(locale, "耗时", "Took")}>
            {formatDuration(total)}
          </span>
          <span className="tnum" title={tr(locale, "分配于", "Assigned at")}>
            {tr(locale, `分配于 ${clockTime(bar.start)}`, `assigned ${clockTime(bar.start)}`)}
          </span>
          {bar.attempts > 1 && (
            <span className="tnum">{tr(locale, `第 ${bar.attempts} 轮`, `round ${bar.attempts}`)}</span>
          )}
        </div>

        <section aria-label={tr(locale, "操作与交付物", "Actions and deliverables")} className="flex flex-wrap items-center gap-1.5">
          {!readOnly && takeoverHash && !terminal && (
            <a
              href={takeoverHash}
              data-testid="task-takeover"
              onClick={(event) => handleHashLinkClick(event, takeoverHash, onNavigateHash)}
              className={cx(
                "inline-flex h-8 items-center gap-1.5 rounded-control bg-primary px-3 text-caption font-semibold text-primary-foreground shadow-btn hover:opacity-90 pointer-coarse:h-10",
                FOCUS_RING,
              )}
            >
              <SquareTerminal size={13} aria-hidden="true" />
              {tr(locale, "接管对话", "Take over")}
            </a>
          )}
          {!readOnly && isReviewable(task) && lane.mission.id !== null && (
            <button
              type="button"
              data-testid="task-accept-master"
              onClick={() =>
                openMasterWithContext({
                  kind: "mission",
                  id: lane.mission.id!,
                  title: `${lane.name} · ${title}`,
                })
              }
              className={cx(
                "inline-flex h-8 items-center gap-1.5 rounded-control bg-ok-tint px-3 text-caption font-semibold text-success ring-1 ring-inset ring-success/25 hover:bg-surface-hover pointer-coarse:h-10",
                FOCUS_RING,
              )}
            >
              <CheckCircle2 size={13} aria-hidden="true" />
              {tr(locale, "确认验收", "Accept")}
            </button>
          )}
          {hasReport && (
            <button
              type="button"
              data-testid="task-open-deliverable"
              onClick={() => reportRef.current?.scrollIntoView({ behavior: "smooth", block: "start" })}
              className={cx(
                "inline-flex h-8 items-center gap-1.5 rounded-control bg-inset px-2.5 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover pointer-coarse:h-10",
                FOCUS_RING,
              )}
            >
              <FileText size={13} aria-hidden="true" />
              {tr(locale, "打开成果", "Deliverable")}
            </button>
          )}
          <a
            href={evidenceHash}
            data-testid="task-open-evidence"
            onClick={(event) => handleHashLinkClick(event, evidenceHash, onNavigateHash)}
            className={cx(
              "inline-flex h-8 items-center gap-1 rounded-control bg-inset px-2.5 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover pointer-coarse:h-10",
              FOCUS_RING,
            )}
          >
            <ShieldCheck size={13} aria-hidden="true" />
            {tr(locale, "验证证据", "Evidence")}
          </a>
          {traceHash && (
            <a
              href={traceHash}
              data-testid="task-open-trace"
              onClick={(event) => handleHashLinkClick(event, traceHash, onNavigateHash)}
              className={cx(
                "inline-flex h-8 items-center gap-1 rounded-control bg-inset px-2.5 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover pointer-coarse:h-10",
                FOCUS_RING,
              )}
            >
              <GitBranch size={13} aria-hidden="true" />
              {tr(locale, "调用链", "Call chain")}
            </a>
          )}
          <a
            href={gradingHash}
            data-testid="task-open-grading"
            onClick={(event) => handleHashLinkClick(event, gradingHash, onNavigateHash)}
            className={cx(
              "inline-flex h-8 items-center gap-1 rounded-control bg-inset px-2.5 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover pointer-coarse:h-10",
              FOCUS_RING,
            )}
          >
            <Layers size={13} aria-hidden="true" />
            {tr(locale, "评级", "Grading")}
          </a>
        </section>

        {!terminal && <HaltGuardChips guards={guards} />}

        {task.recovery && <TaskRecoverySection recovery={task.recovery} now={now} locale={locale} />}

        {lastVerdict && (
          <section>
            <Label>{tr(locale, "最近门禁结论", "Last verdict")}</Label>
            <div className="mt-1.5 flex items-center gap-2">
              <VerdictBadge verdict={lastVerdict.verdict} />
              <span className="tnum text-caption text-faint-foreground" title={clockTime(lastVerdict.at)}>
                {relativeTime(lastVerdict.at, locale)}
              </span>
            </div>
            {reason && <p className="mt-1.5 text-label text-foreground/85">{reason}</p>}
          </section>
        )}

        {task.review_note && (
          <section className="rounded-md bg-wait-tint px-3 py-2">
            <div className="flex items-center gap-1.5 text-caption font-medium text-warning">
              <RotateCcw size={12} />
              {tr(locale, "评审意见", "Review note")}
            </div>
            <TaskText
              what="note"
              excerpt={task.review_note}
              bytes={task.review_note_bytes}
              full={texts.texts?.review_note}
              read={texts}
              className="mt-1"
            />
          </section>
        )}

        <section>
          <Label>{tr(locale, "阶段", "Stages")}</Label>
          <ol className="mt-1.5 space-y-0.5">
            {bar.segments.map((segment, index) => (
              <li key={index} className="flex items-center gap-2 text-label">
                <span
                  aria-hidden="true"
                  className="h-2 w-3 shrink-0 rounded-full"
                  style={{ background: PHASE_COLOR[segment.phase] }}
                />
                <span className="text-foreground">{PHASE_LABEL[segment.phase][locale]}</span>
                {bar.attempts > 1 && (
                  <span className="text-caption text-faint-foreground">
                    {tr(locale, `第 ${segment.attempt} 轮`, `try ${segment.attempt}`)}
                  </span>
                )}
                <span className="tnum ml-auto text-caption text-muted-foreground">
                  {clockTime(segment.start)}
                </span>
                <span className="tnum w-16 text-right text-caption text-foreground/80">
                  {segment.end === null ? tr(locale, "至今", "now") : formatDuration(segment.end - segment.start)}
                </span>
              </li>
            ))}
          </ol>
          {bar.verdicts.length > 0 && (
            <ol className="mt-2.5 space-y-1">
              {bar.verdicts.map((verdict, index) => (
                <li key={index} className="flex min-w-0 items-start gap-2 text-label">
                  <span
                    aria-hidden="true"
                    className="mt-1.5 size-2 shrink-0 rounded-full"
                    style={{ background: verdictColor(verdict.verdict) }}
                  />
                  <span className="min-w-0 flex-1">
                    <span className="text-foreground">
                      {verdict.by === "reviewed" ? tr(locale, "评审", "review") : tr(locale, "门禁", "gate")}{" "}
                      {verdict.verdict}
                    </span>
                    {verdict.sentBack && <span className="text-warning">{tr(locale, " · 已退回", " · sent back")}</span>}
                    {verdict.verdict === "host_fault" && (
                      <span className="text-info">{tr(locale, " · 主机故障，非任务问题", " · the host's, not the work's")}</span>
                    )}
                    {verdict.reason && (
                      <span className="block truncate text-caption text-muted-foreground" title={verdict.reason}>
                        {verdict.reason}
                      </span>
                    )}
                  </span>
                  <span className="tnum shrink-0 text-caption text-muted-foreground">
                    {clockTime(verdict.at)}
                  </span>
                </li>
              ))}
            </ol>
          )}
        </section>

        {lane.mission.gate && task.id !== null && <TaskGateChecks task={task.id} settled={terminal} />}
        {task.id !== null && (
          <TaskCheckpoints taskId={task.id} settled={terminal} initialSync={task.sync} readOnly={readOnly} />
        )}

        {task.stages.length > 0 && (
          <Collapsible label={tr(locale, "原始记录", "Records")}>
            <ol className="space-y-0.5 font-mono text-micro">
              {task.stages.map((stage, index) => (
                <li key={index} className="flex gap-3">
                  <span className="text-foreground/85">{stageStep(stage).label}</span>
                  <span className="ml-auto text-faint-foreground">{clockTime(stage.at_ms)}</span>
                  <span className="w-14 text-right text-muted-foreground">
                    {stageDuration(stage.took_ms)}
                  </span>
                </li>
              ))}
            </ol>
          </Collapsible>
        )}

        {hasDetails && (
          <Collapsible label={tr(locale, "候选与评级", "Candidate & grading")}>
            <dl className="grid grid-cols-[6.5rem_minmax(0,1fr)] gap-x-3 gap-y-1.5 text-label">
              {task.candidate && (
                <Field label={tr(locale, "候选提交", "Candidate")}>
                  <span className="select-all font-mono text-caption" title={task.candidate}>
                    {task.candidate.slice(0, 10)}
                  </span>
                </Field>
              )}
              {task.metric && (
                <Field label={tr(locale, "指标", "Metric")}>
                  <span className="font-mono text-caption">{task.metric}</span>
                </Field>
              )}
              {task.model === "cheap" && <Field label={tr(locale, "模型", "Model")}>{tr(locale, "低成本模型", "Low-cost model")}</Field>}
              {grading && <TaskGradingDetails grading={grading} />}
            </dl>
          </Collapsible>
        )}

        <TaskReviewCliPanel commands={reviewCommands} locale={locale} />

        {task.brief && (
          <Collapsible label={tr(locale, "任务说明", "Brief")}>
            <TaskText
              what="brief"
              excerpt={task.brief}
              bytes={task.brief_bytes}
              full={texts.texts?.brief}
              read={texts}
            />
          </Collapsible>
        )}
        {hasReport && (
          <div ref={reportRef}>
            <Collapsible label={tr(locale, "交付报告", "Report")} defaultOpen>
              <TaskText
                what="report"
                excerpt={task.report}
                bytes={task.report_bytes}
                full={texts.texts?.report}
                read={texts}
              />
            </Collapsible>
          </div>
        )}
      </div>
    </motion.aside>
  );
}

/** The review and dry-run land commands of a task still waiting to land
 * ("Review & land CLI"); copied, never run by the page. */
function TaskReviewCliPanel({ commands, locale }: { commands: readonly TaskReviewCommand[]; locale: Locale }) {
  const [feedback, setFeedback] = useState<{ command: string; state: "copied" | "failed" } | null>(
    null,
  );
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    setFeedback(null);
    return () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    };
  }, [commands]);

  if (commands.length === 0) return null;

  const copyCommand = (command: string) => {
    const show = (state: "copied" | "failed") => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
      }
      setFeedback({ command, state });
      timerRef.current = window.setTimeout(() => {
        setFeedback(null);
        timerRef.current = null;
      }, 1_500);
    };
    void copyText(command).then((ok) => show(ok ? "copied" : "failed"));
  };

  return (
    <Collapsible label={tr(locale, "审阅与合入命令", "Review & land CLI")}>
      <ul className="space-y-1.5">
        {commands.map((item) => {
          const state = feedback?.command === item.command ? feedback.state : null;
          return (
            <li key={item.command} className="space-y-0.5">
              <div className="text-micro text-muted-foreground">{item.label}</div>
              <div className="flex min-w-0 items-center gap-1.5">
                <code className="min-w-0 flex-1 overflow-x-auto whitespace-nowrap rounded bg-muted/60 px-2 py-1 font-mono text-micro text-foreground select-all">
                  {item.command}
                </code>
                <button
                  type="button"
                  onClick={() => copyCommand(item.command)}
                  title={
                    state === "failed"
                      ? tr(locale, `复制失败，请手动选择：${item.command}`, `Could not copy; select command: ${item.command}`)
                      : tr(locale, `复制命令：${item.command}`, `Copy command: ${item.command}`)
                  }
                  aria-label={`Copy ${item.command}`}
                  className={cx(
                    "inline-flex h-6 shrink-0 items-center gap-1 rounded-chip px-1.5 text-micro text-faint-foreground hover:bg-surface-hover hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  {state === "copied" ? (
                    <Check size={11} aria-hidden="true" />
                  ) : (
                    <Copy size={11} aria-hidden="true" />
                  )}
                  {state === "copied" ? (
                    <span>{tr(locale, "已复制", "Copied")}</span>
                  ) : state === "failed" ? (
                    <span className="text-destructive">{tr(locale, "未复制", "Not copied")}</span>
                  ) : (
                    <span>{tr(locale, "复制", "Copy")}</span>
                  )}
                </button>
              </div>
            </li>
          );
        })}
      </ul>
    </Collapsible>
  );
}

function TaskRecoverySection({
  recovery,
  now,
  locale,
}: {
  recovery: TaskRecoveryView;
  now: number;
  locale: Locale;
}) {
  const disp = handlerDisplay(recovery.handler, locale, now);
  const badgeTone = recoveryToneClass(disp.tone);

  return (
    <section className="space-y-2 rounded-md border border-surface-border bg-inset/25 px-3 py-2.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <Label>{tr(locale, "续办与容错状态", "Recovery & Failover")}</Label>
        <span
          className={cx(
            "inline-flex h-5 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
            badgeTone,
          )}
        >
          {disp.label}
        </span>
      </div>

      {recovery.phase.kind === "needs_verification" && (
        <p className="rounded bg-fail-tint px-2 py-1.5 text-caption text-destructive">
          {tr(
            locale,
            `副作用状态不明（作业 ${recovery.phase.job_id}）：已停止自动重放，请先核对后再决定是否续办。`,
            `Unknown side-effect state (job ${recovery.phase.job_id}): blind replay stopped; verify before continuing.`,
          )}
        </p>
      )}

      {recovery.phase.kind === "reauth_required" && (
        <p className="rounded bg-fail-tint px-2 py-1.5 text-caption text-destructive">
          {tr(
            locale,
            `额度池 ${recovery.phase.pool_id} 需要重新认证：${recovery.phase.reason}`,
            `Quota pool ${recovery.phase.pool_id} requires re-authentication: ${recovery.phase.reason}`,
          )}
        </p>
      )}

      {recovery.phase.kind === "escalated" && (
        <p className="rounded bg-fail-tint px-2 py-1.5 text-caption text-destructive">
          {tr(
            locale,
            `自动重试已达上限 (${recovery.phase.attempts}/${recovery.phase.max_attempts})：${recovery.phase.reason}`,
            `Automatic retry cap reached (${recovery.phase.attempts}/${recovery.phase.max_attempts}): ${recovery.phase.reason}`,
          )}
        </p>
      )}

      {recovery.billing_reconciliation && (
        <div className="rounded border border-warning/30 bg-wait-tint px-2.5 py-2 text-caption">
          <div className="font-medium text-warning">
            {tr(
              locale,
              `待核对账单：保留 ${recovery.billing_reconciliation.bill_count} 笔上游扣费（合计 $${recovery.billing_reconciliation.total_usd}）`,
              `Reconciliation required: ${recovery.billing_reconciliation.bill_count} preserved upstream bills ($${recovery.billing_reconciliation.total_usd})`,
            )}
          </div>
          <ul className="mt-1 space-y-0.5 font-mono text-micro text-foreground/85">
            {recovery.billing_reconciliation.preserved_bills.map((bill) => (
              <li key={`${bill.execution_id}:${bill.message_id}`} className="flex justify-between gap-2">
                <span className="truncate">
                  {bill.execution_id} · {bill.message_id} ({bill.model})
                </span>
                <span className="tnum shrink-0">${bill.usd}</span>
              </li>
            ))}
          </ul>
        </div>
      )}

      {recovery.attempts.length > 0 && (
        <ol className="space-y-1">
          {recovery.attempts.map((attempt, idx) => (
            <li key={`${attempt.job_id}-${idx}`} className="flex items-start gap-2 text-caption">
              <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">
                #{attempt.attempt}
              </span>
              <span className="min-w-0 flex-1">
                <span className="font-medium text-foreground">
                  {attemptOutcomeLabel(attempt.outcome.kind, locale)}
                </span>
                {attempt.preset_id && (
                  <span className="ml-1.5 font-mono text-micro text-muted-foreground">
                    {attempt.preset_id}
                    {attempt.quota_pool ? ` (${attempt.quota_pool})` : ""}
                  </span>
                )}
                {attempt.fallback_to_preset && (
                  <span className="ml-1 font-mono text-micro text-info">
                    → {attempt.fallback_to_preset}
                    {attempt.fallback_to_pool ? ` (${attempt.fallback_to_pool})` : ""}
                  </span>
                )}
                {attempt.reason && (
                  <span className="block truncate text-micro text-muted-foreground" title={attempt.reason}>
                    {attempt.reason}
                  </span>
                )}
              </span>
              <span className="tnum shrink-0 text-micro text-faint-foreground">
                {clockTime(attempt.at_ms)}
              </span>
            </li>
          ))}
        </ol>
      )}
    </section>
  );
}

function Label({ children }: { children: ReactNode }) {
  return (
    <div className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
      {children}
    </div>
  );
}

function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt className="text-muted-foreground">{label}</dt>
      <dd className="tnum min-w-0 text-foreground">{children}</dd>
    </>
  );
}
