import {
  Activity,
  CheckCircle2,
  FileText,
  GitBranch,
  Layers,
  MessageSquareText,
  RotateCcw,
  ShieldCheck,
  SquareTerminal,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { postMaster } from "../../api";
import { clockTime, formatDuration, relativeTime, stageDuration } from "../../format";
import { newKey, textProblem } from "../../input";
import { masterBody, masterVerdict } from "../../master";
import { openMasterWithContext } from "../../masterContext";
import { PHASE_COLOR, PHASE_LABEL, verdictColor, type Lane, type TaskBar } from "../../missionTimeline";
import {
  formatTaskGrading,
  isReviewable,
  stageStep,
  taskReviewCommands,
} from "../../missions";
import { handleHashLinkClick, withRouteContext } from "../../navigation";
import { taskTitle } from "../../ordering";
import {
  activityLine,
  livenessLabel,
  taskLiveness,
  type TaskActivity,
  type TaskLivenessView,
} from "../../taskActivity";
import {
  attemptOutcomeLabel,
  handlerDisplay,
  recoveryToneClass,
  type TaskRecoveryView,
} from "../../taskRecovery";
import { taskRemoteLine } from "../../taskRemote";
import { VerdictBadge } from "../rsi/Phase";
import { DetailFact, SideDetailAside } from "../timeaxis/TimeAxis";
import { BTN_PRIMARY, BTN_SUBTLE, CAPS_LABEL, FOCUS_RING, FoldSection, cx, useLocale, verdictLabel } from "../ui";
import { CopyCommand } from "./MissionActions";
import { DeliverableShowcase, useDeliverableMedia } from "./DeliverableShowcase";
import { TaskCheckpoints } from "./TaskCheckpoints";
import { HaltGuardChips, TaskGateChecks, type HaltGuards } from "./TaskGate";
import { TaskText, useTaskTexts } from "./TaskTexts";
import { AgentLink, TaskGradingDetails } from "./parts";

const LIVENESS_TONE: Record<TaskLivenessView["tone"], [string, string]> = {
  success: ["bg-ok-tint text-success ring-success/25", "bg-success"],
  info: ["bg-info-tint text-info ring-info/25", "bg-info"],
  warning: ["bg-wait-tint text-warning ring-warning/25", "bg-warning"],
  muted: ["bg-muted text-muted-foreground ring-surface-border", "bg-muted-foreground"],
};

function TaskActivityLine(p: {
  activity: TaskActivity | null;
  liveness?: TaskLivenessView | null;
  now: number;
}) {
  const { locale } = useLocale();
  const liveness = p.liveness ?? null;
  if (!p.activity && !liveness) return null;
  const line = p.activity ? activityLine(p.activity, p.now, locale) : null;
  const textTone = line?.warning
    ? "text-warning"
    : liveness?.state === "briefed_quiet"
      ? "text-info"
      : "text-muted-foreground";
  const [badgeCls, dotCls] = liveness ? LIVENESS_TONE[liveness.tone] : ["", ""];
  return (
    <p className={cx("flex min-w-0 flex-wrap items-center gap-1.5 text-caption", textTone)} role="status">
      {liveness && (
        <span className={cx("inline-flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 text-micro font-medium ring-1 ring-inset", badgeCls)}>
          <span aria-hidden="true" className={cx("size-1.5 rounded-full", dotCls, liveness.tone === "success" && liveness.pulse && "animate-spawn-pulse")} />
          {livenessLabel(liveness, locale)}
        </span>
      )}
      {line && (
        <span className="flex min-w-0 items-center gap-1">
          <Activity size={11} aria-hidden="true" className="shrink-0" />
          <span className="tnum min-w-0 truncate">{line.text}</span>
        </span>
      )}
    </p>
  );
}

const OUTCOME_LABEL: Record<TaskBar["outcome"], { zh: string; en: string; tone: string }> = {
  landed: { zh: "已合入", en: "landed", tone: "bg-ok-tint text-success ring-success/25" },
  accepted: { zh: "已接受", en: "accepted", tone: "bg-ok-tint text-success ring-success/25" },
  cancelled: { zh: "已取消", en: "cancelled", tone: "bg-muted text-muted-foreground ring-surface-border" },
  aborted: {
    zh: "已中止（超预算）",
    en: "aborted (over budget)",
    tone: "bg-fail-tint text-destructive ring-destructive/25",
  },
  open: { zh: "进行中", en: "in flight", tone: "bg-info-tint text-info ring-info/25" },
};

const INSET_LINK = cx(BTN_SUBTLE, "h-8 bg-inset text-foreground pointer-coarse:h-10", FOCUS_RING);

export function TaskPanel(p: {
  bar: TaskBar;
  lane: Lane;
  now: number;
  guards: HaltGuards | null;
  reduceMotion: boolean;
  readOnly?: boolean;
  resolveTakeoverHash?: (sessionId: string, missionId: number | null, taskId: number | null, from: string) => string;
  onNavigateHash?: (hash: string) => void;
  onClose: () => void;
  onZoom: () => void;
}) {
  const { bar, lane, now, readOnly = false, onNavigateHash } = p;
  const { locale, t } = useLocale();
  const reportRef = useRef<HTMLDivElement | null>(null);
  const [reviseOpen, setReviseOpen] = useState(false);
  const [reviseReason, setReviseReason] = useState("");
  const [verifyState, setVerifyState] = useState<
    | { kind: "idle" }
    | { kind: "sending"; op: "accept" | "revise" }
    | { kind: "done"; message: string }
    | { kind: "error"; message: string }
  >({ kind: "idle" });
  const task = bar.task;
  const taskMedia = useDeliverableMedia(lane.mission.id, task.id);
  const grading = formatTaskGrading(task);
  const terminal = task.state === "landed" || task.state === "cancelled";
  const reviewable = isReviewable(task);
  const reviewCommands = reviewable ? taskReviewCommands(task.id, locale) : [];
  const texts = useTaskTexts(task, true);
  const lastVerdict = [...bar.verdicts].reverse().find((v) => v.by === "gated") ?? null;
  const reason = lastVerdict?.reason ?? task.last_gate?.reason ?? null;
  const total = (bar.end ?? now) - bar.start;
  const outcome = OUTCOME_LABEL[bar.outcome];
  const title = task.label ?? taskTitle(task, { missionName: lane.name }) ?? t("未命名任务", "Untitled task");
  const hasDetails = Boolean(task.candidate || task.metric || task.model === "cheap" || grading);
  const remoteLine = taskRemoteLine(task.remote, now, locale, task.raw_state ?? task.state);
  const hasReport = task.report !== null || (task.report_bytes ?? 0) > 0;
  const returnHash = withRouteContext("#/missions", { missionId: lane.mission.id, taskId: task.id });
  const ctx = { missionId: lane.mission.id, taskId: task.id, from: returnHash };
  const takeoverHash = task.session_id
    ? p.resolveTakeoverHash
      ? p.resolveTakeoverHash(task.session_id, lane.mission.id, task.id, returnHash)
      : withRouteContext(`#/fleet/${encodeURIComponent(task.session_id)}`, ctx)
    : null;
  const traceHash = task.session_id ? withRouteContext(`#/sessions/${encodeURIComponent(task.session_id)}`, ctx) : null;
  const gradingHash = withRouteContext("#/grading", ctx);
  const evidenceHash = withRouteContext("#/features", { missionId: lane.mission.id, from: returnHash });
  const taskIdentity = `${lane.mission.id ?? "m"}:${task.id ?? bar.key}`;
  const identityRef = useRef(taskIdentity);
  identityRef.current = taskIdentity;
  const verifyEpochRef = useRef(0);
  useEffect(() => () => { verifyEpochRef.current += 1; }, []);
  const verifyIdentityRef = useRef(taskIdentity);
  useEffect(() => {
    if (verifyIdentityRef.current === taskIdentity) return;
    verifyIdentityRef.current = taskIdentity;
    verifyEpochRef.current += 1;
    setVerifyState({ kind: "idle" });
    setReviseOpen(false);
    setReviseReason("");
  }, [taskIdentity]);

  const sendVerification = async (op: "accept" | "revise") => {
    if (readOnly || verifyState.kind === "sending") return;
    const epoch = ++verifyEpochRef.current;
    const current = () => identityRef.current === taskIdentity && verifyEpochRef.current === epoch;
    const taskTag = task.id !== null ? `T#${task.id}` : title;
    let bodyText: string;
    if (op === "accept") {
      bodyText = t(
        `验收通过 ${taskTag}（${title}）：交付成果已核验通过，请推进合入落地。`,
        `Accept ${taskTag} (${title}): deliverable verified, proceed to land.`,
      );
    } else {
      const problem = textProblem(reviseReason);
      if (problem) {
        setVerifyState({ kind: "error", message: problem });
        return;
      }
      bodyText = t(
        `退回修改 ${taskTag}（${title}）：${reviseReason.trim()}`,
        `Send back ${taskTag} (${title}) for revision: ${reviseReason.trim()}`,
      );
    }
    setVerifyState({ kind: "sending", op });
    const masterCtx =
      lane.mission.id !== null
        ? ({ kind: "mission", id: lane.mission.id, title: `${lane.name} · ${title}` } as const)
        : undefined;
    try {
      const reply = await postMaster(masterBody(bodyText, "auto", newKey(), masterCtx));
      if (!current()) return;
      const verdict = masterVerdict(reply.status, reply.body);
      if (verdict.state === "sent") {
        setReviseOpen(false);
        setReviseReason("");
        setVerifyState({
          kind: "done",
          message:
            op === "accept"
              ? t("已向主控发出「验收通过」指令。", "Sent acceptance decision to Master.")
              : t("已向主控发出「退回修改」意见。", "Sent revision request to Master."),
        });
      } else {
        setVerifyState({ kind: "error", message: verdict.error });
      }
    } catch (cause) {
      if (!current()) return;
      setVerifyState({
        kind: "error",
        message: cause instanceof Error ? cause.message : t("发送失败，请重试。", "Send failed; please retry."),
      });
    }
  };

  const navLinks = [
    { href: evidenceHash, testId: "task-open-evidence", icon: ShieldCheck, label: t("验证证据", "Evidence") },
    ...(traceHash
      ? [{ href: traceHash, testId: "task-open-trace", icon: GitBranch, label: t("调用链", "Call chain") }]
      : []),
    { href: gradingHash, testId: "task-open-grading", icon: Layers, label: t("评级", "Grading") },
  ];

  return (
    <SideDetailAside
      label={t(`任务 ${task.id ?? ""}`, `Task ${task.id ?? ""}`)}
      width="max-w-[28rem]"
      reduceMotion={p.reduceMotion}
      zoomTitle={t("将时间轴缩放到此任务（Enter）", "Zoom the axis to this task (Enter)")}
      zoomLabel={t("缩放到任务", "Zoom to task")}
      onZoom={p.onZoom}
      onClose={p.onClose}
      header={
        <>
          <div className={cx("truncate", CAPS_LABEL)}>{lane.name}</div>
          {title && (
            <h3 className="mt-1 line-clamp-2 text-title-sm font-semibold text-foreground" title={title}>
              {title}
            </h3>
          )}
          <div className="mt-1 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-micro">
            {task.objective !== null && (
              <span className="text-faint-foreground">
                {t(`目标 ${task.objective}`, `Objective ${task.objective}`)}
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
        </>
      }
    >
      <div className="min-h-0 flex-1 space-y-4 overflow-y-auto px-4 pb-5">
        <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1.5 text-caption text-muted-foreground">
          <span
            className={cx(
              "inline-flex h-5 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
              outcome.tone,
            )}
          >
            {t(outcome.zh, outcome.en)}
            {bar.stalled && t(" · 任务已暂停", " · mission halted")}
          </span>
          <span className="tnum" title={t("耗时", "Took")}>
            {formatDuration(total)}
          </span>
          <span className="tnum" title={t("分配于", "Assigned at")}>
            {t(`分配于 ${clockTime(bar.start)}`, `assigned ${clockTime(bar.start)}`)}
          </span>
          {bar.attempts > 1 && <span className="tnum">{t(`第 ${bar.attempts} 轮`, `round ${bar.attempts}`)}</span>}
        </div>

        <section
          aria-label={t("操作与交付物", "Actions and deliverables")}
          className="flex flex-wrap items-center gap-1.5"
        >
          {!readOnly && takeoverHash && !terminal && (
            <a
              href={takeoverHash}
              data-testid="task-takeover"
              onClick={(e) => handleHashLinkClick(e, takeoverHash, onNavigateHash)}
              className={cx(BTN_PRIMARY, "h-8 pointer-coarse:h-10", FOCUS_RING)}
            >
              <SquareTerminal size={13} aria-hidden="true" />
              {t("接管对话", "Take over")}
            </a>
          )}
          {!readOnly && reviewable && lane.mission.id !== null && (
            <>
              <button
                type="button"
                data-testid="task-accept-master"
                disabled={verifyState.kind === "sending"}
                onClick={() => void sendVerification("accept")}
                className={cx(
                  "inline-flex h-8 items-center gap-1.5 rounded-control bg-ok-tint px-3 text-caption",
                  "font-semibold text-success ring-1 ring-inset ring-success/25 hover:bg-surface-hover disabled:opacity-50 pointer-coarse:h-10",
                  FOCUS_RING,
                )}
              >
                <CheckCircle2 size={13} aria-hidden="true" />
                {verifyState.kind === "sending" && verifyState.op === "accept"
                  ? t("提交中…", "Sending…")
                  : t("确认验收", "Accept")}
              </button>
              <button
                type="button"
                disabled={verifyState.kind === "sending"}
                onClick={() => setReviseOpen((v) => !v)}
                className={cx(
                  "inline-flex h-8 items-center gap-1.5 rounded-control bg-wait-tint px-2.5 text-caption",
                  "font-medium text-warning ring-1 ring-inset ring-warning/25 hover:bg-surface-hover pointer-coarse:h-10",
                  FOCUS_RING,
                )}
              >
                <RotateCcw size={12} aria-hidden="true" />
                {t("退回修改", "Request changes")}
              </button>
              <button
                type="button"
                onClick={() =>
                  openMasterWithContext({
                    kind: "mission",
                    id: lane.mission.id!,
                    title: `${lane.name} · ${title}`,
                  })
                }
                className={INSET_LINK}
              >
                <MessageSquareText size={13} aria-hidden="true" />
                {t("问主控", "Ask Master")}
              </button>
            </>
          )}
          {hasReport && (
            <button
              type="button"
              data-testid="task-open-deliverable"
              onClick={() => reportRef.current?.scrollIntoView({ behavior: "smooth", block: "start" })}
              className={cx(INSET_LINK, "gap-1.5")}
            >
              <FileText size={13} aria-hidden="true" />
              {t("交付成果", "Deliverable")}
            </button>
          )}
          {navLinks.map(({ href, testId, icon: Icon, label }) => (
            <a
              key={testId}
              href={href}
              data-testid={testId}
              onClick={(e) => handleHashLinkClick(e, href, onNavigateHash)}
              className={INSET_LINK}
            >
              <Icon size={13} aria-hidden="true" />
              {label}
            </a>
          ))}
        </section>

        {!readOnly && reviseOpen && reviewable && (
          <form
            onSubmit={(e) => {
              e.preventDefault();
              void sendVerification("revise");
            }}
            className="flex flex-wrap items-center gap-2 rounded-control border border-warning/30 bg-wait-tint/40 p-2.5"
          >
            <input
              type="text"
              value={reviseReason}
              onChange={(e) => {
                setReviseReason(e.target.value);
                if (verifyState.kind === "error") setVerifyState({ kind: "idle" });
              }}
              placeholder={t("写明需要修改的具体问题…", "Describe what needs to be changed…")}
              className={cx(
                "h-8 min-w-[12rem] flex-1 rounded-control border border-surface-border bg-surface px-2.5 text-caption text-foreground placeholder:text-faint-foreground",
                FOCUS_RING,
              )}
            />
            <button
              type="submit"
              disabled={verifyState.kind === "sending" || reviseReason.trim() === ""}
              className={cx(BTN_PRIMARY, "h-8 px-3", FOCUS_RING)}
            >
              {t("发送退回意见", "Send back")}
            </button>
          </form>
        )}
        {verifyState.kind === "done" && (
          <p role="status" className="rounded-control bg-ok-tint px-3 py-2 text-caption text-success">
            {verifyState.message}
          </p>
        )}
        {verifyState.kind === "error" && (
          <p role="alert" className="rounded-control bg-fail-tint px-3 py-2 text-caption text-destructive">
            {verifyState.message}
          </p>
        )}

        {!terminal && <HaltGuardChips guards={p.guards} />}
        {task.recovery && <TaskRecoverySection recovery={task.recovery} now={now} />}

        {lastVerdict && (
          <section>
            <div className={CAPS_LABEL}>{t("最近门禁结论", "Last verdict")}</div>
            <div className="mt-1.5 flex items-center gap-2">
              <VerdictBadge verdict={lastVerdict.verdict} />
              <span className="tnum text-caption text-faint-foreground" title={clockTime(lastVerdict.at)}>
                {relativeTime(lastVerdict.at, locale)}
              </span>
            </div>
            {reason && <p className="mt-1.5 text-label text-foreground/85">{reason}</p>}
          </section>
        )}

        {taskMedia.length > 0 && (
          <div className="overflow-hidden rounded-card border border-surface-border bg-surface">
            <DeliverableShowcase mission={lane.mission} deliverables={[]} media={taskMedia} />
          </div>
        )}

        {hasReport && (
          <div ref={reportRef}>
            <FoldSection boxed title={t("交付报告", "Deliverable report")} defaultOpen>
              <TaskText
                what="report"
                excerpt={task.report}
                bytes={task.report_bytes}
                full={texts.texts?.report}
                read={texts}
              />
            </FoldSection>
          </div>
        )}

        {task.review_note && (
          <section className="rounded-md bg-wait-tint px-3 py-2">
            <div className="flex items-center gap-1.5 text-caption font-medium text-warning">
              <RotateCcw size={12} />
              {t("评审意见", "Review note")}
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
          <div className={CAPS_LABEL}>{t("阶段", "Stages")}</div>
          <ol className="mt-1.5 space-y-0.5">
            {bar.segments.map((seg, i) => (
              <li key={i} className="flex items-center gap-2 text-label">
                <span
                  aria-hidden="true"
                  className="h-2 w-3 shrink-0 rounded-full"
                  style={{ background: PHASE_COLOR[seg.phase] }}
                />
                <span className="text-foreground">{PHASE_LABEL[seg.phase][locale]}</span>
                {bar.attempts > 1 && (
                  <span className="text-caption text-faint-foreground">
                    {t(`第 ${seg.attempt} 轮`, `try ${seg.attempt}`)}
                  </span>
                )}
                <span className="tnum ml-auto text-caption text-muted-foreground">
                  {clockTime(seg.start)}
                </span>
                <span className="tnum w-16 text-right text-caption text-foreground/80">
                  {seg.end === null ? t("至今", "now") : formatDuration(seg.end - seg.start)}
                </span>
              </li>
            ))}
          </ol>
          {bar.verdicts.length > 0 && (
            <ol className="mt-2.5 space-y-1">
              {bar.verdicts.map((v, i) => (
                <li key={i} className="flex min-w-0 items-start gap-2 text-label">
                  <span
                    aria-hidden="true"
                    className="mt-1.5 size-2 shrink-0 rounded-full"
                    style={{ background: verdictColor(v.verdict) }}
                  />
                  <span className="min-w-0 flex-1">
                    <span className="text-foreground">
                      {v.by === "reviewed" ? t("评审", "review") : t("门禁", "gate")}{" "}
                      {verdictLabel(v.verdict, locale)}
                    </span>
                    {v.sentBack && <span className="text-warning">{t(" · 已退回", " · sent back")}</span>}
                    {v.verdict === "host_fault" && (
                      <span className="text-info">{t(" · 主机故障，非任务问题", " · the host's, not the work's")}</span>
                    )}
                    {v.reason && (
                      <span className="block truncate text-caption text-muted-foreground" title={v.reason}>
                        {v.reason}
                      </span>
                    )}
                  </span>
                  <span className="tnum shrink-0 text-caption text-muted-foreground">
                    {clockTime(v.at)}
                  </span>
                </li>
              ))}
            </ol>
          )}
        </section>

        {lane.mission.gate && task.id !== null && (
          <TaskGateChecks task={task.id} settled={terminal} />
        )}
        {task.id !== null && (
          <TaskCheckpoints
            key={task.id}
            taskId={task.id}
            settled={terminal}
            initialSync={task.sync}
            readOnly={readOnly}
          />
        )}

        {task.stages.length > 0 && (
          <FoldSection boxed title={t("原始记录", "Records")}>
            <ol className="space-y-0.5 font-mono text-micro">
              {task.stages.map((s, i) => (
                <li key={i} className="flex gap-3">
                  <span className="text-foreground/85">{stageStep(s).label}</span>
                  <span className="ml-auto text-faint-foreground">{clockTime(s.at_ms)}</span>
                  <span className="w-14 text-right text-muted-foreground">{stageDuration(s.took_ms)}</span>
                </li>
              ))}
            </ol>
          </FoldSection>
        )}

        {hasDetails && (
          <FoldSection boxed title={t("候选与评级", "Candidate & grading")}>
            <dl className="grid grid-cols-[6.5rem_minmax(0,1fr)] gap-x-3 gap-y-1.5 text-label">
              {task.candidate && (
                <DetailFact label={t("候选提交", "Candidate")}>
                  <span className="select-all font-mono text-caption" title={task.candidate}>
                    {task.candidate.slice(0, 10)}
                  </span>
                </DetailFact>
              )}
              {task.metric && (
                <DetailFact label={t("指标", "Metric")}>
                  <span className="font-mono text-caption">{task.metric}</span>
                </DetailFact>
              )}
              {task.model === "cheap" && (
                <DetailFact label={t("模型", "Model")}>{t("低成本模型", "Low-cost model")}</DetailFact>
              )}
              {grading && <TaskGradingDetails grading={grading} />}
            </dl>
          </FoldSection>
        )}

        {reviewCommands.length > 0 && (
          <FoldSection boxed title={t("审阅与合入命令", "Review & land CLI")}>
            <ul className="space-y-1.5">
              {reviewCommands.map((item) => (
                <li key={item.command} className="space-y-0.5">
                  <div className="text-micro text-muted-foreground">{item.label}</div>
                  <CopyCommand command={item.command} />
                </li>
              ))}
            </ul>
          </FoldSection>
        )}

        {task.brief && (
          <FoldSection boxed title={t("任务说明", "Brief")}>
            <TaskText what="brief" excerpt={task.brief} bytes={task.brief_bytes} full={texts.texts?.brief} read={texts} />
          </FoldSection>
        )}
      </div>
    </SideDetailAside>
  );
}

function TaskRecoverySection({ recovery, now }: { recovery: TaskRecoveryView; now: number }) {
  const { locale, t } = useLocale();
  const disp = handlerDisplay(recovery.handler, locale, now);
  const phaseMsg =
    recovery.phase.kind === "needs_verification"
      ? t(
          `副作用状态不明（作业 ${recovery.phase.job_id}）：已停止自动重放，请先核对后再决定是否续办。`,
          `Unknown side-effect state (job ${recovery.phase.job_id}): blind replay stopped; verify before continuing.`,
        )
      : recovery.phase.kind === "reauth_required"
        ? t(
            `额度池 ${recovery.phase.pool_id} 需要重新认证：${recovery.phase.reason}`,
            `Quota pool ${recovery.phase.pool_id} requires re-authentication: ${recovery.phase.reason}`,
          )
        : recovery.phase.kind === "escalated"
          ? t(
              `自动重试已达上限 (${recovery.phase.attempts}/${recovery.phase.max_attempts})：${recovery.phase.reason}`,
              `Automatic retry cap reached (${recovery.phase.attempts}/${recovery.phase.max_attempts}): ${recovery.phase.reason}`,
            )
          : null;

  return (
    <section className="space-y-2 rounded-md border border-surface-border bg-inset/25 px-3 py-2.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className={CAPS_LABEL}>{t("续办与容错状态", "Recovery & Failover")}</div>
        <span
          className={cx(
            "inline-flex h-5 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
            recoveryToneClass(disp.tone),
          )}
        >
          {disp.label}
        </span>
      </div>
      {phaseMsg && (
        <p className="rounded bg-fail-tint px-2 py-1.5 text-caption text-destructive">{phaseMsg}</p>
      )}
      {recovery.billing_reconciliation && (
        <div className="rounded border border-warning/30 bg-wait-tint px-2.5 py-2 text-caption">
          <div className="font-medium text-warning">
            {t(
              `待核对账单：保留 ${recovery.billing_reconciliation.bill_count} 笔上游扣费（合计 $${recovery.billing_reconciliation.total_usd}）`,
              `Reconciliation required: ${recovery.billing_reconciliation.bill_count} preserved upstream bills ($${recovery.billing_reconciliation.total_usd})`,
            )}
          </div>
          <ul className="mt-1 space-y-0.5 font-mono text-micro text-foreground/85">
            {recovery.billing_reconciliation.preserved_bills.map((b) => (
              <li key={`${b.execution_id}:${b.message_id}`} className="flex justify-between gap-2">
                <span className="truncate">
                  {b.execution_id} · {b.message_id} ({b.model})
                </span>
                <span className="tnum shrink-0">${b.usd}</span>
              </li>
            ))}
          </ul>
        </div>
      )}
      {recovery.attempts.length > 0 && (
        <ol className="space-y-1">
          {recovery.attempts.map((a, i) => (
            <li key={`${a.job_id}-${i}`} className="flex items-start gap-2 text-caption">
              <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">
                #{a.attempt}
              </span>
              <span className="min-w-0 flex-1">
                <span className="font-medium text-foreground">
                  {attemptOutcomeLabel(a.outcome.kind, locale)}
                </span>
                {a.preset_id && (
                  <span className="ml-1.5 font-mono text-micro text-muted-foreground">
                    {a.preset_id}
                    {a.quota_pool ? ` (${a.quota_pool})` : ""}
                  </span>
                )}
                {a.fallback_to_preset && (
                  <span className="ml-1 font-mono text-micro text-info">
                    → {a.fallback_to_preset}
                    {a.fallback_to_pool ? ` (${a.fallback_to_pool})` : ""}
                  </span>
                )}
                {a.reason && (
                  <span className="block truncate text-micro text-muted-foreground" title={a.reason}>
                    {a.reason}
                  </span>
                )}
              </span>
              <span className="tnum shrink-0 text-micro text-faint-foreground">
                {clockTime(a.at_ms)}
              </span>
            </li>
          ))}
        </ol>
      )}
    </section>
  );
}
