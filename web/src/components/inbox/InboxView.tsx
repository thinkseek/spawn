import {
  AlertTriangle,
  ArrowLeft,
  ArrowRight,
  Check,
  CheckCircle2,
  CircleAlert,
  CircleCheck,
  Clock,
  ExternalLink,
  Flag,
  History,
  Inbox,
  Info,
  MessageSquareText,
  SendHorizontal,
  ShieldQuestion,
  Sparkles,
  SquareTerminal,
  Target,
  Wrench,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import {
  fetchSessionTail,
  postApprovalAct,
  postResume,
  type SessionDetail,
} from "../../api";
import { actVerdict, kindText, probeWritable, textActBody, type ApprovalKind } from "../../approvals";
import { matchAgentTerminal } from "../../agentRoster";
import { peekGlobalAgents } from "../../agentRuntimeApi";
import * as agentStatus from "../../agentStatus";
import { chainFromAlertAction } from "../../causalTrace";
import { commandSummary } from "../../commands";
import * as fleetApi from "../../fleet";
import type { CommandRecord, Fleet, FleetAgent, JudgementRecord } from "../../fleet";
import { relativeTime } from "../../format";
import { localizeHaltReason, requestReplyFocus, taskLabelText } from "../../home";
import {
  actionDestination,
  homeAgentName,
  subjectWords,
  type ChoiceOption,
  type Home,
  type HomeActionItem,
  type HomeAgentSummary,
} from "../../homeModel";
import { useDelayedStatus, useLatestRef } from "../../hooks/useCommon";
import { newKey } from "../../input";
import { messageLine } from "../../messages";
import type { Mission, Missions, MissionTask } from "../../missions";
import { hashFor } from "../../navigation";
import { useShiftGuard } from "../../shiftGuard";
import { useStorePoll, type PollResult } from "../../storePoll";
import { recentToolRows, rowText } from "../../trace";
import { PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { Badge } from "../aui/kit";
import { CausalChain, CausalStatusBadge } from "../causal/CausalChain";
import { CopyCommand, ResumeButton } from "../missions/MissionActions";
import { useTaskTexts } from "../missions/TaskTexts";
import { TriageFolds, TriageRowActions, UndoToast, useAttentionTriage } from "../home/AttentionTriage";
import { TriageArmBar, TriageKeyHint, TriagePreview, isAlertJudgeable, useTriage } from "../home/TriagePanel";
import {
  BTN_PRIMARY,
  BTN_SUBTLE,
  FOCUS_RING,
  FOCUS_RING_INSET,
  PageShell,
  TONE_CHIP,
  cx,
  sinceText,
  useLocale,
  useNow,
  type Locale,
} from "../ui";

type Probe = { state: "checking" } | { state: "yes" } | { state: "no"; reason: string };
type Outcome = { state: "sending" } | { state: "done"; text: string } | { state: "failed"; error: string };
type QueueTab = "act" | "know";

const HIDE_MS = 12_000;
const APPROVAL_KINDS = new Set<string>([
  "choice",
  "permission",
  "yes_no",
  "confirm",
  "attention",
  "mission_halted",
]);

const targetOf = (item: HomeActionItem): string | null =>
  item.capability.kind === "choices" || item.capability.kind === "inline_text"
    ? item.capability.session_id
    : item.capability.kind === "resume_mission"
      ? `mission:${item.capability.mission}`
      : null;

function useProbes(targets: readonly string[]): Map<string, Probe> {
  const [probes, setProbes] = useState<Map<string, Probe>>(() => new Map());
  const probesRef = useLatestRef(probes);
  const targetKey = useMemo(() => [...new Set(targets)].sort().join("\n"), [targets]);
  const asked = useRef(new Set<string>());
  const answered = useRef(new Set<string>());
  useEffect(() => {
    const list = targetKey === "" ? [] : targetKey.split("\n");
    const controller = new AbortController();
    const timers: number[] = [];
    const ask = async (tgt: string) => {
      setProbes((m) => new Map(m).set(tgt, { state: "checking" }));
      try {
        const mission = /^mission:(\d+)$/.exec(tgt);
        const ans = mission
          ? await postResume(Number(mission[1]), { probe: true }, controller.signal)
          : await postApprovalAct(tgt, { probe: true }, controller.signal);
        const verdict = probeWritable(ans.status, ans.body);
        answered.current.add(tgt);
        setProbes((m) =>
          new Map(m).set(tgt, verdict.writable ? { state: "yes" } : { state: "no", reason: verdict.reason ?? "" }),
        );
        if (!verdict.writable) timers.push(window.setTimeout(() => void ask(tgt), 30_000));
      } catch {
        // aborted
      }
    };
    for (const tgt of list) {
      if (asked.current.has(tgt)) continue;
      asked.current.add(tgt);
      void ask(tgt);
    }
    return () => {
      controller.abort();
      for (const id of timers) window.clearTimeout(id);
      for (const tgt of list) {
        if (!answered.current.has(tgt) || probesRef.current.get(tgt)?.state !== "yes") {
          asked.current.delete(tgt);
          answered.current.delete(tgt);
        }
      }
    };
  }, [targetKey, probesRef]);
  return probes;
}

function categoryMeta(item: HomeActionItem, locale: Locale): { label: string; tone: keyof typeof TONE_CHIP } {
  const zh = locale === "zh";
  switch (item.subject.kind) {
    case "prompt":
      return {
        label: APPROVAL_KINDS.has(item.subject.approval_kind)
          ? kindText(item.subject.approval_kind as ApprovalKind, locale)
          : zh ? "权限确认" : "Approval",
        tone: "warn",
      };
    case "supervisor_question":
      return { label: zh ? "主控提问" : "Supervisor", tone: "warn" };
    case "agent_waiting":
      return { label: zh ? "Agent 等待" : "Agent waiting", tone: "warn" };
    case "mission_halted":
      return { label: zh ? "项目阻断" : "Mission halted", tone: "fail" };
    case "task_stall":
      return { label: zh ? "任务停滞" : "Task stalled", tone: "fail" };
    case "task_recovery":
      return { label: zh ? "恢复核对" : "Recovery", tone: "warn" };
    case "source_held":
      return { label: zh ? "源码锁定" : "Source held", tone: "info" };
    case "escalation":
      return item.tone === "know"
        ? { label: zh ? "系统通知" : "Notice", tone: "info" }
        : { label: zh ? "升级事项" : "Escalation", tone: "warn" };
    case "alert":
      return { label: zh ? "系统告警" : "Alert", tone: "fail" };
  }
}

function capabilityBadge(item: HomeActionItem, locale: Locale): string {
  const zh = locale === "zh";
  if (item.subject.kind === "alert" && isAlertJudgeable(item)) return zh ? "待判定" : "Judge";
  switch (item.capability.kind) {
    case "choices":
      return zh ? "待审批" : "Approve";
    case "inline_text":
      return zh ? "可回复" : "Reply";
    case "resume_mission":
      return zh ? "可恢复" : "Resume";
    case "read_only":
      return zh ? "需终端" : "CLI";
    case "info_only":
      return zh ? "知悉" : "Info";
  }
}

function extractSessionId(item: HomeActionItem): string | null {
  if (item.session_id) return item.session_id;
  if (item.capability.kind === "choices" || item.capability.kind === "inline_text") {
    return item.capability.session_id;
  }
  if (item.subject.kind === "alert" && item.subject.subject.startsWith("session_")) {
    return item.subject.subject;
  }
  return null;
}

function extractMissionAndTask(
  item: HomeActionItem,
  fleetAgent: FleetAgent | null,
  missions: readonly Mission[],
): { mission: Mission | null; task: MissionTask | null; missionId: number | null; taskId: number | null } {
  let missionId: number | null = null;
  let taskId: number | null = null;
  const s = item.subject;
  if (s.kind === "mission_halted") missionId = s.mission_id;
  else if (s.kind === "task_stall") taskId = s.task;
  else if (s.kind === "task_recovery") taskId = s.task_id;
  else {
    const hay =
      s.kind === "alert" ? `${s.subject} ${s.alert_key} ${s.text}` : s.kind === "escalation" ? s.line : "";
    const tMatch = /\btask\s*#(\d+)/i.exec(hay);
    const mMatch = /\bmission\s*#(\d+)/i.exec(hay);
    if (tMatch) taskId = Number(tMatch[1]);
    if (mMatch) missionId = Number(mMatch[1]);
  }
  if (taskId === null && fleetAgent?.delivered_task?.id != null) {
    taskId = fleetAgent.delivered_task.id;
  }
  let mission: Mission | null = missionId !== null ? (missions.find((m) => m.id === missionId) ?? null) : null;
  let task: MissionTask | null = null;
  if (taskId !== null) {
    for (const m of missions) {
      const hit = m.tasks.find((tk) => tk.id === taskId);
      if (hit) {
        task = hit;
        mission = mission ?? m;
        missionId = missionId ?? m.id;
        break;
      }
    }
  }
  if (!mission && fleetAgent?.mission_name) {
    mission = missions.find((m) => m.mission_name === fleetAgent.mission_name) ?? null;
    missionId = mission?.id ?? missionId;
  }
  return { mission, task, missionId, taskId };
}

function enrichPreview(
  item: HomeActionItem,
  fleetAgent: FleetAgent | null,
  home: Home | null,
  locale: Locale,
  now: number,
): { title: string; subtitle: string; full: string | null } {
  const words = subjectWords(item, locale, now);
  const homeAgent = item.session_id
    ? (home?.agents.items.find((a) => a.session_id === item.session_id) ?? null)
    : null;
  const friendlyTitle =
    homeAgent && (item.subject.kind === "agent_waiting" || item.subject.kind === "prompt")
      ? homeAgentName(homeAgent, locale)
      : words.title;

  const supState = home?.supervisor.state;
  const isSupervisor =
    supState && supState.kind !== "not_started" && supState.session_id === extractSessionId(item);
  const supQuestion = isSupervisor && supState.kind === "needs_human" ? supState.question : null;
  const jevReason = fleetAgent?.judgement?.attention_reason?.trim() || null;
  const promptSummary = item.subject.kind === "prompt" ? item.subject.summary?.trim() || null : null;
  const subtitle =
    promptSummary ??
    supQuestion ??
    jevReason ??
    words.detail ??
    (locale === "zh" ? "需要你查看上下文并决定下一步" : "Review context and decide next step");

  return { title: friendlyTitle, subtitle, full: words.full };
}

function OutcomeLine({ outcome }: { outcome: Outcome | undefined }) {
  const { t } = useLocale();
  if (!outcome) return null;
  return (
    <p
      role="status"
      className={cx(
        "mt-2 flex items-center gap-1.5 text-caption",
        outcome.state === "failed" ? "text-destructive" : "text-muted-foreground",
      )}
    >
      {outcome.state === "sending" ? (
        <>
          <PixelGridLoader tone="accent" size="xs" />
          <ShimmerLabel>{t("发送中…", "Sending…")}</ShimmerLabel>
        </>
      ) : outcome.state === "done" ? (
        <>
          <CircleCheck size={13} className="shrink-0 text-success" aria-hidden="true" />
          <span>{outcome.text}</span>
        </>
      ) : (
        <>
          <CircleAlert size={13} className="shrink-0" aria-hidden="true" />
          <span>{outcome.error}</span>
        </>
      )}
    </p>
  );
}

function ReplyComposer(p: {
  to: string;
  probe: Probe;
  busy: boolean;
  onSend: (text: string) => Promise<boolean>;
}) {
  const { t } = useLocale();
  const [text, setText] = useState("");
  const checking = useDelayedStatus("probe", p.probe.state === "checking" ? p.probe : null);
  if (p.probe.state === "checking" && checking === null) return null;
  if (checking !== null) {
    return (
      <p className="text-caption text-faint-foreground">
        {t("正在确认这里能否回复它…", "Checking whether it can be answered from here…")}
      </p>
    );
  }
  if (p.probe.state === "no") {
    return (
      <p className="text-caption text-muted-foreground">
        {p.probe.reason
          ? t(`这里不能回复它：${p.probe.reason}`, `It cannot be answered from here: ${p.probe.reason}`)
          : t("这里不能回复它", "It cannot be answered from here")}
      </p>
    );
  }
  const send = async () => {
    if (text.trim() === "" || p.busy) return;
    if (await p.onSend(text)) setText("");
  };
  return (
    <form
      data-quick-reply="true"
      className="flex w-full min-w-0 flex-col gap-2 sm:flex-row sm:items-end"
      onSubmit={(e) => {
        e.preventDefault();
        void send();
      }}
    >
      <textarea
        rows={2}
        value={text}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
            e.preventDefault();
            void send();
          }
        }}
        disabled={p.busy}
        aria-label={t(`回复 ${p.to}`, `Reply to ${p.to}`)}
        placeholder={t(
          "结合上方现场上下文，直接输入你的决定或指令…（Enter 发送，Shift+Enter 换行）",
          "Type your decision or reply using the context above… (Enter to send, Shift+Enter for newline)",
        )}
        className={cx(
          "min-h-[3.25rem] min-w-0 flex-1 resize-y rounded-control border border-surface-border bg-page-canvas px-3 py-2 text-label text-foreground",
          "placeholder:text-faint-foreground disabled:opacity-60",
          FOCUS_RING,
        )}
      />
      <button
        type="submit"
        disabled={p.busy || text.trim() === ""}
        className={cx(BTN_PRIMARY, "h-9 shrink-0 gap-1.5 px-4 pointer-coarse:h-11", FOCUS_RING)}
      >
        <SendHorizontal size={13} aria-hidden="true" />
        {t("发送回复", "Send reply")}
      </button>
    </form>
  );
}

function TaskTextSnippet({ task }: { task: MissionTask }) {
  const { t } = useLocale();
  const read = useTaskTexts(task, true);
  const report = read.texts?.report ?? task.report ?? null;
  const brief = read.texts?.brief ?? task.brief ?? null;
  if (report) {
    return (
      <div className="mt-2 rounded-control border border-surface-border bg-inset/60 p-2.5">
        <div className="mb-1 text-micro font-medium text-faint-foreground">
          {t("交付摘要", "Deliverable summary")}
        </div>
        <p className="line-clamp-5 whitespace-pre-wrap break-words text-caption text-foreground">
          {report}
        </p>
      </div>
    );
  }
  if (brief) {
    return (
      <div className="mt-2 rounded-control border border-surface-border bg-inset/60 p-2.5">
        <div className="mb-1 text-micro font-medium text-faint-foreground">
          {t("任务要求", "Task brief")}
        </div>
        <p className="line-clamp-4 whitespace-pre-wrap break-words text-caption text-muted-foreground">
          {brief}
        </p>
      </div>
    );
  }
  return null;
}

function LinkedTaskContext(p: {
  mission: Mission | null;
  task: MissionTask | null;
  missionId: number | null;
  taskId: number | null;
  onOpenMission?: (missionId: number) => void;
  onOpenTask?: (missionId: number, taskId: number) => void;
}) {
  const { mission, task, missionId, taskId, onOpenMission, onOpenTask } = p;
  const { locale, t } = useLocale();
  if (!mission && !task && missionId === null && taskId === null) return null;

  const gateReason = task?.last_gate?.reason ?? null;
  const gateVerdict = task?.last_gate?.verdict ?? null;

  return (
    <section className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
      <div className="flex flex-wrap items-center gap-2">
        <Target size={14} className="shrink-0 text-accent-ink" aria-hidden="true" />
        <h3 className="text-caption font-semibold text-foreground">
          {t("关联项目与任务", "Linked project & task")}
        </h3>
        {mission && (
          <span className="truncate text-caption text-muted-foreground">
            #{mission.id} {mission.mission_name ?? t("未命名项目", "Untitled")}
          </span>
        )}
        {taskId !== null && (
          <span className="tnum rounded-chip bg-inset px-2 py-0.5 font-mono text-micro font-medium text-foreground">
            T{taskId}
          </span>
        )}
        {task?.state && (
          <Badge tone={task.state === "landed" || task.state === "accepted" ? "success" : task.state === "revise" ? "warning" : "info"}>
            {taskLabelText(task.state, locale)}
          </Badge>
        )}
        <div className="ml-auto flex items-center gap-1.5">
          {missionId !== null && taskId !== null && onOpenTask ? (
            <button
              type="button"
              onClick={() => onOpenTask(missionId, taskId)}
              className={cx(BTN_SUBTLE, "h-7 bg-inset text-foreground", FOCUS_RING)}
            >
              {t(`查看任务 T${taskId}`, `Open T${taskId}`)}
              <ArrowRight size={11} aria-hidden="true" />
            </button>
          ) : missionId !== null && onOpenMission ? (
            <button
              type="button"
              onClick={() => onOpenMission(missionId)}
              className={cx(BTN_SUBTLE, "h-7 bg-inset text-foreground", FOCUS_RING)}
            >
              {t("打开项目", "Open project")}
              <ArrowRight size={11} aria-hidden="true" />
            </button>
          ) : null}
        </div>
      </div>
      {task?.label && (
        <p className="mt-2 text-label font-medium text-foreground">{task.label}</p>
      )}
      {mission?.summary && (
        <p className="mt-1 text-caption text-muted-foreground">{mission.summary}</p>
      )}
      {gateVerdict && (
        <p className="mt-2 rounded-control bg-inset px-2.5 py-1.5 text-caption text-muted-foreground">
          <span className="font-medium text-foreground">
            {t("最近门禁：", "Latest gate: ")}
          </span>
          {gateVerdict}
          {gateReason ? ` · ${gateReason}` : ""}
        </p>
      )}
      {task && <TaskTextSnippet task={task} />}
      {mission?.halted && (
        <p className="mt-2 rounded-control bg-fail-tint/60 px-2.5 py-1.5 text-caption text-destructive">
          {t("项目阻断原因：", "Mission halt: ")}
          {localizeHaltReason(mission.halted, locale)}
        </p>
      )}
    </section>
  );
}

function SessionLiveContext(p: {
  sessionId: string;
  fleetAgent: FleetAgent | null;
  home: Home | null;
  promptExcerpt: string | null;
}) {
  const { sessionId, fleetAgent, home, promptExcerpt } = p;
  const { locale, t } = useLocale();
  const [screenMode, setScreenMode] = useState<"live" | "judged">("live");

  const pane = useStorePoll(
    `inbox:pane:${sessionId}`,
    (s) => fleetApi.fetchAgentPane(sessionId, s),
    5_000,
    { checked: true },
  );
  const judgements = useStorePoll<JudgementRecord[]>(
    `inbox:judgements:${sessionId}`,
    (s) => fleetApi.fetchJudgements(sessionId, s),
    8_000,
  );
  const tail = useStorePoll<SessionDetail>(
    `inbox:tail:${sessionId}`,
    (s) => fetchSessionTail(sessionId, 80, s),
    8_000,
  );
  const commands = useStorePoll<CommandRecord[]>(
    `inbox:commands:${sessionId}`,
    (s) => fleetApi.fetchCommands(sessionId, s),
    8_000,
  );

  const latestJudgement = fleetAgent?.judgement ?? judgements.data?.[0]?.observation ?? null;
  const liveText = pane.data?.live && pane.data.text.trim().length > 0 ? pane.data.text.trimEnd() : null;
  const judgedText = latestJudgement?.evidence?.screen_tail?.trimEnd() || null;
  const effectiveMode =
    screenMode === "live" && liveText ? "live" : judgedText ? "judged" : liveText ? "live" : null;
  const shownScreen = effectiveMode === "live" ? liveText : effectiveMode === "judged" ? judgedText : null;
  const now = useNow(30_000);
  const statusWords = fleetAgent?.status ? agentStatus.statusWords(fleetAgent.status, locale) : null;
  const toolRows = useMemo(
    () => (tail.data ? recentToolRows(tail.data.timeline, now, 5).reverse() : []),
    [tail.data, now],
  );
  const recentCommands = useMemo(() => (commands.data ?? []).slice(0, 4), [commands.data]);
  const isSupervisor =
    home?.supervisor.state.kind !== "not_started" &&
    home?.supervisor.state.session_id === sessionId;
  const supNotes = isSupervisor ? (home?.supervisor.latest_notes ?? []) : [];

  return (
    <div className="space-y-4">
      {(latestJudgement || statusWords) && (
        <section
          data-testid="inbox-jev-context"
          className="rounded-card border border-surface-border bg-surface p-4 shadow-card"
        >
          <div className="flex flex-wrap items-center gap-2">
            <Sparkles size={14} className="shrink-0 text-jev" aria-hidden="true" />
            <h3 className="text-caption font-semibold text-foreground">
              {t("为什么需要你处理", "Why this needs you")}
            </h3>
            {latestJudgement?.confidence != null && (
              <span className="tnum rounded-chip bg-judge-tint px-2 py-0.5 text-micro font-medium text-jev">
                {t(`Jev 置信度 ${Math.round(latestJudgement.confidence * 100)}%`, `Jev ${Math.round(latestJudgement.confidence * 100)}%`)}
              </span>
            )}
            {latestJudgement?.needs_human != null && (
              <span className="tnum rounded-chip bg-wait-tint px-2 py-0.5 text-micro font-medium text-warning">
                {t(`人工需求 ${Math.round(latestJudgement.needs_human * 100)}%`, `Needs human ${Math.round(latestJudgement.needs_human * 100)}%`)}
              </span>
            )}
            {fleetAgent?.engine && (
              <span className="ml-auto rounded-chip bg-inset px-2 py-0.5 font-mono text-micro text-muted-foreground">
                {fleetAgent.engine}
                {fleetAgent.remote?.node ? ` · ${fleetAgent.remote.node}` : ""}
              </span>
            )}
          </div>
          {latestJudgement?.attention_reason && (
            <p className="mt-2 text-body font-medium text-foreground">
              {latestJudgement.attention_reason}
            </p>
          )}
          {statusWords && (
            <p className="mt-1 text-caption text-muted-foreground">
              <span className="font-medium text-foreground">{statusWords.reason}</span>
              {statusWords.action ? ` · ${statusWords.action}` : ""}
            </p>
          )}
          {latestJudgement?.evidence?.task && (
            <p className="mt-2 rounded-control bg-inset px-2.5 py-1.5 text-caption text-muted-foreground">
              <span className="font-medium text-foreground">{t("当前聚焦任务：", "Active task: ")}</span>
              {latestJudgement.evidence.task}
            </p>
          )}
        </section>
      )}

      {(promptExcerpt || shownScreen) && (
        <section
          data-testid="inbox-screen-context"
          className="overflow-hidden rounded-card border border-surface-border bg-surface shadow-card"
        >
          <div className="flex flex-wrap items-center gap-2 border-b border-surface-border px-4 py-2.5">
            <SquareTerminal size={14} className="shrink-0 text-muted-foreground" aria-hidden="true" />
            <h3 className="text-caption font-semibold text-foreground">
              {promptExcerpt
                ? t("等待确认的终端提示", "Terminal prompt awaiting confirmation")
                : t("Agent 现场屏幕上下文", "Agent screen context")}
            </h3>
            {liveText && judgedText && !promptExcerpt && (
              <div className="ml-auto flex items-center gap-1 rounded-control bg-inset p-0.5 text-micro">
                <button
                  type="button"
                  onClick={() => setScreenMode("live")}
                  className={cx(
                    "rounded-chip px-2 py-0.5 font-medium transition-colors",
                    effectiveMode === "live" ? "bg-surface text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  {t("当前屏幕", "Live screen")}
                </button>
                <button
                  type="button"
                  onClick={() => setScreenMode("judged")}
                  className={cx(
                    "rounded-chip px-2 py-0.5 font-medium transition-colors",
                    effectiveMode === "judged" ? "bg-surface text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  {t("判断时截屏", "As judged")}
                </button>
              </div>
            )}
            {!promptExcerpt && (!liveText || !judgedText) && (
              <span className="ml-auto text-micro text-faint-foreground">
                {effectiveMode === "live" ? t("实时截屏", "Live capture") : t("判断时截取", "Captured at judgement")}
              </span>
            )}
          </div>
          <pre
            data-theme="dark"
            className="max-h-80 overflow-auto whitespace-pre-wrap break-words bg-terminal px-4 py-3 font-mono text-caption leading-relaxed text-terminal-foreground"
          >
            {promptExcerpt ?? shownScreen}
          </pre>
        </section>
      )}

      {supNotes.length > 0 && (
        <section className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
          <div className="mb-2 flex items-center gap-2 text-caption font-semibold text-foreground">
            <MessageSquareText size={14} className="shrink-0 text-muted-foreground" aria-hidden="true" />
            <span>{t("主控最近留言", "Supervisor notes")}</span>
          </div>
          <ul className="divide-y divide-surface-border">
            {supNotes.map((n, idx) => (
              <li key={`${n.at_ms}-${idx}`} className="flex items-baseline gap-3 py-2 first:pt-0 last:pb-0">
                <p className="min-w-0 flex-1 whitespace-pre-wrap break-words text-caption text-foreground">
                  {n.text}
                </p>
                {n.at_ms !== null && (
                  <span className="tnum shrink-0 text-micro text-faint-foreground">
                    {relativeTime(n.at_ms, locale)}
                  </span>
                )}
              </li>
            ))}
          </ul>
        </section>
      )}

      {(toolRows.length > 0 || recentCommands.length > 0) && (
        <div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
          {toolRows.length > 0 && (
            <section className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
              <div className="mb-2 flex items-center gap-2 text-caption font-semibold text-foreground">
                <Wrench size={13} className="shrink-0 text-muted-foreground" aria-hidden="true" />
                <span>{t("暂停前最近执行的工具", "Recent tool calls before pause")}</span>
              </div>
              <ul className="divide-y divide-surface-border">
                {toolRows.map((row) => (
                  <li key={row.span.id} className="flex items-start gap-2 py-2 first:pt-0 last:pb-0 text-caption">
                    <span
                      className={cx(
                        "mt-1.5 size-1.5 shrink-0 rounded-full",
                        row.span.failed ? "bg-fail-mark" : row.span.state === "open" ? "bg-info" : "bg-ok-mark",
                      )}
                      aria-hidden="true"
                    />
                    <div className="min-w-0 flex-1">
                      <span className="font-mono font-medium text-foreground">{row.span.label}</span>
                      {rowText(row.span) && (
                        <p className="mt-0.5 truncate font-mono text-micro text-muted-foreground" title={rowText(row.span) ?? undefined}>
                          {rowText(row.span)}
                        </p>
                      )}
                    </div>
                    <span className="tnum shrink-0 text-micro text-faint-foreground">
                      {relativeTime(row.span.start, locale)}
                    </span>
                  </li>
                ))}
              </ul>
            </section>
          )}

          {recentCommands.length > 0 && (
            <section className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
              <div className="mb-2 flex items-center gap-2 text-caption font-semibold text-foreground">
                <History size={13} className="shrink-0 text-muted-foreground" aria-hidden="true" />
                <span>{t("最近下发给它的指令", "Recent instructions sent")}</span>
              </div>
              <ul className="divide-y divide-surface-border">
                {recentCommands.map((cmd) => {
                  const summary = commandSummary(cmd.action, cmd.text);
                  const life = messageLine(cmd);
                  return (
                    <li key={cmd.command_id} className="py-2 first:pt-0 last:pb-0 text-caption">
                      <div className="flex items-baseline gap-2">
                        <span className="shrink-0 rounded bg-inset px-1.5 py-0.5 text-micro font-medium text-muted-foreground">
                          {cmd.principal}
                        </span>
                        <p className="min-w-0 flex-1 break-words text-foreground">
                          {cmd.text ?? summary}
                        </p>
                        {cmd.created_at_ms !== null && (
                          <span className="tnum shrink-0 text-micro text-faint-foreground">
                            {relativeTime(cmd.created_at_ms, locale)}
                          </span>
                        )}
                      </div>
                      {life && (
                        <p className="mt-0.5 text-micro text-faint-foreground">{life}</p>
                      )}
                    </li>
                  );
                })}
              </ul>
            </section>
          )}
        </div>
      )}
    </div>
  );
}

export interface InboxViewProps {
  items: readonly HomeActionItem[];
  agents?: readonly HomeAgentSummary[];
  actCount: number;
  error: string | null;
  home?: Home | null;
  fleet?: PollResult<Fleet> | null;
  missions?: PollResult<Missions> | null;
  readOnly?: boolean;
  selectedKey?: string | null;
  onSelectKey?: (key: string | null) => void;
  onOpenAgent: (session: string) => void;
  onOpenTimeline?: (session: string) => void;
  onOpenMission?: (missionId: number) => void;
  onOpenTask?: (missionId: number, taskId: number) => void;
  onBackToHome?: () => void;
}

export function InboxView(p: InboxViewProps) {
  const {
    items,
    agents = [],
    actCount,
    error,
    home = null,
    fleet = null,
    missions = null,
    readOnly = false,
    selectedKey = null,
    onSelectKey,
    onOpenAgent,
    onOpenTimeline,
    onOpenMission,
    onOpenTask,
    onBackToHome,
  } = p;
  const { locale, t } = useLocale();
  const now = useNow(60_000);
  const [tab, setTab] = useState<QueueTab>(() => {
    const activeItems = items.filter((i) => i.attention.kind === "active");
    if (selectedKey && activeItems.some((i) => i.key === selectedKey && i.tone === "know")) return "know";
    if (!activeItems.some((i) => i.tone === "act") && activeItems.some((i) => i.tone === "know")) return "know";
    return "act";
  });
  const [localSelectedKey, setLocalSelectedKey] = useState<string | null>(selectedKey);
  const [mobileDetailOpen, setMobileDetailOpen] = useState(selectedKey !== null);
  const [answered, setAnswered] = useState<Map<string, number>>(() => new Map());
  const [clock, setClock] = useState(() => Date.now());
  const [outcomes, setOutcomes] = useState<Map<string, Outcome>>(() => new Map());
  const keys = useRef(new Map<string, string>());

  const attention = useAttentionTriage(items, agents);
  const queue = attention.sections.active;
  const [shown, sent] = useMemo(() => {
    const visible: HomeActionItem[] = [];
    const recent: HomeActionItem[] = [];
    for (const i of queue) {
      const at = answered.get(i.key);
      (at !== undefined && clock - at < HIDE_MS ? recent : visible).push(i);
    }
    return [visible, recent] as const;
  }, [queue, answered, clock]);

  useEffect(() => {
    if (answered.size === 0) return;
    const next = Math.min(...[...answered.values()].map((at) => at + HIDE_MS));
    if (next <= clock) return;
    const timer = window.setTimeout(() => setClock(Date.now()), next - Date.now() + 50);
    return () => window.clearTimeout(timer);
  }, [answered, clock]);

  useEffect(() => {
    const listed = new Set(items.map((i) => i.key));
    setAnswered((m) => new Map([...m].filter(([k]) => listed.has(k))));
  }, [items]);

  useEffect(() => {
    if (selectedKey !== null) {
      setLocalSelectedKey(selectedKey);
      setMobileDetailOpen(true);
    }
  }, [selectedKey]);

  const acts = useMemo(() => shown.filter((i) => i.tone === "act"), [shown]);
  const knows = useMemo(() => shown.filter((i) => i.tone === "know"), [shown]);
  const visibleList = tab === "act" ? acts : knows;

  const triage = useTriage(acts);
  useShiftGuard(triage.listRef, [...acts, ...sent].map((i) => i.key).join("\n"));
  const dragOrder = visibleList.map((i) => i.key);
  attention.setDragKeys(dragOrder);

  const activeKey = selectedKey ?? localSelectedKey;
  const selectedItem = useMemo(() => {
    const fromAll = activeKey ? shown.find((i) => i.key === activeKey) ?? null : null;
    if (fromAll) return fromAll;
    return visibleList[0] ?? acts[0] ?? knows[0] ?? null;
  }, [activeKey, shown, visibleList, acts, knows]);

  const pickItem = (item: HomeActionItem, index?: number) => {
    setLocalSelectedKey(item.key);
    setMobileDetailOpen(true);
    if (index !== undefined && item.tone === "act") triage.setActive(index);
    onSelectKey?.(item.key);
  };

  const targets = useMemo(() => {
    const list: string[] = [];
    for (const i of shown) {
      if (i.tone !== "act") continue;
      const tgt = targetOf(i);
      if (tgt) list.push(tgt);
    }
    return list;
  }, [shown]);
  const probes = useProbes(targets);

  const fleetAgentsBySession = useMemo(() => {
    const map = new Map<string, FleetAgent>();
    for (const a of fleet?.data?.agents ?? []) map.set(a.session_id, a);
    return map;
  }, [fleet?.data?.agents]);

  const setOutcome = (key: string, outcome: Outcome) => setOutcomes((m) => new Map(m).set(key, outcome));
  const keyFor = (slot: string) => {
    const existing = keys.current.get(slot);
    if (existing) return existing;
    const fresh = newKey();
    keys.current.set(slot, fresh);
    return fresh;
  };

  const sendAct = async (
    itemKey: string,
    session: string,
    slot: string,
    body: Record<string, unknown>,
    okText: string,
    staleMsg?: string,
  ) => {
    setOutcome(itemKey, { state: "sending" });
    let res = await postApprovalAct(session, body);
    if (res.status === null) {
      await new Promise((r) => window.setTimeout(r, 1_000));
      res = await postApprovalAct(session, body);
    }
    const verdict = actVerdict(res.status, res.body);
    if (verdict.ok) {
      keys.current.delete(slot);
      setOutcome(itemKey, { state: "done", text: okText });
      const at = Date.now();
      setAnswered((m) => new Map(m).set(itemKey, at));
      setClock(at);
      return true;
    }
    if (!verdict.retry) keys.current.delete(slot);
    setOutcome(itemKey, { state: "failed", error: verdict.stale && staleMsg ? staleMsg : verdict.error });
    return false;
  };

  const answer = async (item: HomeActionItem, sessionId: string, approvalId: string, choice: ChoiceOption) => {
    const words = subjectWords(item, locale, now);
    if (choice.danger && !window.confirm(`${choice.label}?\n\n${words.detail ?? words.title}`)) return;
    if (choice.action === "keys" && choice.keys.length === 0) return;
    const slot = `${item.key}\n${choice.id}`;
    await sendAct(
      item.key,
      sessionId,
      slot,
      {
        action: choice.action,
        approval_id: approvalId,
        choice_id: choice.id,
        key: keyFor(slot),
        ...(choice.action === "keys" ? { keys: choice.keys } : {}),
      },
      t(`已发送：${choice.label}`, `Sent: ${choice.label}`),
      t("提示已变化，列表会自动刷新", "The prompt changed; the list will refresh"),
    );
  };

  const reply = async (itemKey: string, session: string, text: string): Promise<boolean> => {
    const slot = `${itemKey}\ntext\n${text}`;
    const body = textActBody(session, text, keyFor(slot));
    return body
      ? sendAct(itemKey, session, slot, body, t("已发送，等待 Agent 读到", "Sent; waiting for the agent to read it"))
      : false;
  };

  const selectedSessionId = selectedItem ? extractSessionId(selectedItem) : null;
  const selectedFleetAgent = selectedSessionId ? (fleetAgentsBySession.get(selectedSessionId) ?? null) : null;
  const selectedPreview = selectedItem
    ? enrichPreview(selectedItem, selectedFleetAgent, home, locale, now)
    : null;
  const selectedLinked = selectedItem
    ? extractMissionAndTask(selectedItem, selectedFleetAgent, missions?.data?.missions ?? [])
    : null;
  const selectedTarget = selectedItem ? targetOf(selectedItem) : null;
  const selectedProbe: Probe = selectedTarget
    ? (probes.get(selectedTarget) ?? { state: "checking" })
    : { state: "no", reason: "" };
  const selectedAnsweredAt = selectedItem ? answered.get(selectedItem.key) : undefined;
  const selectedOutcome: Outcome | undefined =
    selectedItem && selectedAnsweredAt !== undefined && clock - selectedAnsweredAt >= HIDE_MS
      ? { state: "done", text: t("已发送，等待 Agent 响应", "Sent, waiting for the agent") }
      : selectedItem
        ? outcomes.get(selectedItem.key)
        : undefined;
  const selectedBusy = selectedOutcome?.state === "sending";
  const selectedAlertChain =
    selectedItem?.subject.kind === "alert" ? chainFromAlertAction(selectedItem) : null;
  const selectedArmedVerdict =
    selectedItem && triage.state.armed?.itemKey === selectedItem.key ? triage.state.armed.verdict : null;
  const selectedDestination = selectedItem ? actionDestination(selectedItem) : null;
  const cachedGlobalAgents = peekGlobalAgents()?.agents ?? null;
  const selectedTerminalAddr =
    selectedFleetAgent && cachedGlobalAgents
      ? (matchAgentTerminal(cachedGlobalAgents, selectedFleetAgent)?.address ?? null)
      : null;

  const { working, snoozed, settled } = attention.sections;
  const nothingOpen = acts.length === 0 && knows.length === 0 && sent.length === 0;

  return (
    <PageShell
      title={
        <div className="flex min-w-0 items-center gap-2">
          <h1 className="truncate text-body font-semibold text-foreground">
            {t("待处理中心", "Action Inbox")}
          </h1>
          {actCount > 0 && (
            <span className="tnum inline-flex items-center rounded-chip bg-wait-tint px-2 py-0.5 text-micro font-semibold text-warning">
              {t(`${actCount} 项待处理`, `${actCount} to act on`)}
            </span>
          )}
        </div>
      }
      scroll="none"
      bodyClassName="flex flex-col"
    >
      <div
        data-testid="inbox-workspace"
        className="flex min-h-0 flex-1 flex-col overflow-hidden bg-page-canvas lg:flex-row"
      >
        {/* Left Queue Pane */}
        <aside
          aria-label={t("待处理队列", "Action queue")}
          className={cx(
            "flex min-h-0 shrink-0 flex-col border-b border-surface-border bg-surface lg:w-[360px] lg:border-r lg:border-b-0 xl:w-[390px]",
            mobileDetailOpen && selectedItem ? "hidden lg:flex" : "flex flex-1 lg:flex-none",
          )}
        >
          <div className="flex shrink-0 items-center gap-1 border-b border-surface-border px-3 py-2">
            {(
              [
                ["act", t("待处理", "To act on"), acts.length],
                ["know", t("仅知悉", "To know"), knows.length],
              ] as const
            ).map(([id, label, count]) => (
              <button
                key={id}
                type="button"
                aria-pressed={tab === id}
                onClick={() => setTab(id)}
                className={cx(
                  "inline-flex h-7 items-center gap-1.5 rounded-control px-2.5 text-caption font-medium transition-colors pointer-coarse:h-9",
                  tab === id
                    ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                    : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                <span>{label}</span>
                {count > 0 && (
                  <span
                    className={cx(
                      "tnum rounded-chip px-1.5 py-px text-micro",
                      id === "act" ? "bg-wait-tint text-warning" : "bg-inset text-muted-foreground",
                    )}
                  >
                    {count}
                  </span>
                )}
              </button>
            ))}
          </div>

          <div className="min-h-0 flex-1 overflow-y-auto p-3">
            {error && (
              <p role="status" className="mb-3 rounded-control bg-fail-tint/60 px-3 py-2 text-caption text-destructive">
                {t(`待处理列表未更新：${error}`, `Not updated: ${error}`)}
              </p>
            )}

            {sent.length > 0 && (
              <ul className="mb-3 space-y-1.5">
                {sent.map((item) => (
                  <li
                    key={`sent:${item.key}`}
                    data-action-sent="true"
                    className="rounded-control border border-success/25 bg-ok-tint/50 px-3 py-2"
                  >
                    <div className="flex items-center gap-2 text-caption font-medium text-foreground">
                      <CircleCheck size={13} className="shrink-0 text-success" aria-hidden="true" />
                      <span className="min-w-0 truncate">{subjectWords(item, locale, now).title}</span>
                    </div>
                    <OutcomeLine outcome={outcomes.get(item.key)} />
                  </li>
                ))}
              </ul>
            )}

            {visibleList.length > 0 ? (
              <ul ref={triage.listRef} data-triage-list="acts" className="space-y-1.5">
                {visibleList.map((item, idx) => {
                  const sid = extractSessionId(item);
                  const fa = sid ? (fleetAgentsBySession.get(sid) ?? null) : null;
                  const preview = enrichPreview(item, fa, home, locale, now);
                  const cat = categoryMeta(item, locale);
                  const selected = selectedItem?.key === item.key;
                  const alertChain = item.subject.kind === "alert" ? chainFromAlertAction(item) : null;
                  const icon =
                    item.capability.kind === "choices" ? (
                      <ShieldQuestion size={14} className="mt-0.5 shrink-0 text-warning" aria-hidden="true" />
                    ) : item.tone === "act" ? (
                      <Flag size={14} className="mt-0.5 shrink-0 text-destructive" aria-hidden="true" />
                    ) : (
                      <Info size={14} className="mt-0.5 shrink-0 text-faint-foreground" aria-hidden="true" />
                    );
                  return (
                    <li
                      key={item.key}
                      data-action-key={item.key}
                      data-drag-selected={attention.range.has(item.key) ? "true" : undefined}
                      data-triage-active={item.tone === "act" ? (selected ? "true" : "false") : undefined}
                      onPointerEnter={() => attention.enter(dragOrder.indexOf(item.key))}
                      className={cx(
                        "rounded-control border transition-colors",
                        selected
                          ? "border-accent/40 bg-surface-selected shadow-hairline"
                          : "border-surface-border/70 bg-page-canvas/50 hover:bg-surface-hover",
                        attention.range.has(item.key) && "bg-info-tint",
                        attention.dragging && "select-none",
                      )}
                    >
                      <button
                        type="button"
                        onClick={() => pickItem(item, idx)}
                        className={cx("flex w-full min-w-0 items-start gap-2.5 p-3 pb-2 text-left", FOCUS_RING_INSET)}
                      >
                        {icon}
                        <div className="min-w-0 flex-1">
                          <div className="flex min-w-0 items-center gap-1.5">
                            <span className={cx("shrink-0 rounded-chip px-1.5 py-px text-micro font-medium", TONE_CHIP[cat.tone])}>
                              {cat.label}
                            </span>
                            {alertChain && <CausalStatusBadge status={alertChain.status} />}
                            {item.since_ms !== null && (
                              <span className="tnum ml-auto shrink-0 text-micro text-faint-foreground">
                                {sinceText(item.since_ms, locale)}
                              </span>
                            )}
                          </div>
                          <div className="mt-1 truncate text-label font-semibold text-foreground">
                            {preview.title}
                          </div>
                          <p className="mt-0.5 line-clamp-2 break-words text-caption text-muted-foreground">
                            {preview.subtitle}
                          </p>
                        </div>
                      </button>
                      <div className="flex items-center justify-between gap-2 border-t border-surface-border/50 px-3 py-1.5 text-micro text-faint-foreground">
                        <span>{capabilityBadge(item, locale)}</span>
                        <div className="flex items-center gap-2">
                          {!readOnly && (
                            <button
                              type="button"
                              data-card-settle={item.key}
                              disabled={attention.busy}
                              onClick={() => void attention.apply("settle", [item.key])}
                              className={cx(
                                "inline-flex h-6 items-center gap-1 rounded-chip border border-surface-border bg-surface px-2 text-micro font-medium text-foreground transition-colors hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-50 pointer-coarse:h-8",
                                FOCUS_RING,
                              )}
                            >
                              <Check size={11} aria-hidden="true" />
                              {t("结案", "Settle")}
                            </button>
                          )}
                          <button
                            type="button"
                            onClick={() => pickItem(item, idx)}
                            className={cx("inline-flex items-center gap-0.5 text-accent-ink hover:underline", FOCUS_RING)}
                          >
                            {t("查看上下文", "Inspect")}
                            <ArrowRight size={10} aria-hidden="true" />
                          </button>
                        </div>
                      </div>
                    </li>
                  );
                })}
              </ul>
            ) : (
              <div className="rounded-control border border-dashed border-surface-border bg-inset/40 px-4 py-6 text-center">
                <CheckCircle2 size={20} className="mx-auto text-success" aria-hidden="true" />
                <p className="mt-2 text-label font-medium text-foreground">
                  {tab === "act"
                    ? t("当前没有待你处理的事项", "Nothing waiting on you")
                    : t("当前没有仅知悉事项", "No to-know items")}
                </p>
                <p className="mt-1 text-caption text-muted-foreground">
                  {t("系统正在自主推进，需要拍板时会自动出现在这里。", "Agents are running autonomously; items needing your call appear here.")}
                </p>
              </div>
            )}

            <div className="mt-3">
              <TriageFolds triage={attention} title={(item) => subjectWords(item, locale, now).title} />
            </div>
          </div>

          {acts.length > 0 && (
            <div className="hidden shrink-0 border-t border-surface-border px-3 py-2 md:flex pointer-coarse:hidden">
              <TriageKeyHint />
            </div>
          )}
        </aside>

        {/* Right Focused Decision Canvas */}
        <section
          aria-label={t("当前事项详情与处理区", "Focused item context and actions")}
          className={cx(
            "min-h-0 min-w-0 flex-1 flex-col overflow-hidden",
            mobileDetailOpen && selectedItem ? "flex" : "hidden lg:flex",
          )}
        >
          {selectedItem && selectedPreview ? (
            <>
              {/* Mobile back strip */}
              <div className="flex shrink-0 items-center gap-2 border-b border-surface-border bg-surface px-4 py-2 lg:hidden">
                <button
                  type="button"
                  onClick={() => setMobileDetailOpen(false)}
                  className={cx(BTN_SUBTLE, "h-8 bg-inset text-foreground", FOCUS_RING)}
                >
                  <ArrowLeft size={12} aria-hidden="true" />
                  {t(`返回队列 (${acts.length})`, `Back to queue (${acts.length})`)}
                </button>
              </div>

              {/* Scrollable Rich Context */}
              <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-6">
                <div className="mx-auto flex max-w-4xl flex-col gap-4">
                  {sent.length > 0 && (
                    <div
                      data-action-sent="true"
                      role="status"
                      className="flex flex-wrap items-center gap-2 rounded-control border border-success/25 bg-ok-tint/60 px-3 py-2 text-caption text-foreground"
                    >
                      <CircleCheck size={14} className="shrink-0 text-success" aria-hidden="true" />
                      <span className="font-medium">
                        {subjectWords(sent[sent.length - 1]!, locale, now).title}
                      </span>
                      {(() => {
                        const out = outcomes.get(sent[sent.length - 1]!.key);
                        return out?.state === "done" ? (
                          <span className="text-muted-foreground">· {out.text}</span>
                        ) : null;
                      })()}
                    </div>
                  )}
                  {/* Focused Item Header Card */}
                  <header className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
                    <div className="flex flex-wrap items-center gap-2">
                      {(() => {
                        const cat = categoryMeta(selectedItem, locale);
                        return (
                          <span className={cx("inline-flex items-center rounded-chip px-2 py-0.5 text-micro font-semibold", TONE_CHIP[cat.tone])}>
                            {cat.label}
                          </span>
                        );
                      })()}
                      {selectedAlertChain && <CausalStatusBadge status={selectedAlertChain.status} />}
                      {selectedItem.since_ms !== null && (
                        <span className="tnum inline-flex items-center gap-1 text-caption text-faint-foreground">
                          <Clock size={12} aria-hidden="true" />
                          {t(`已等待 ${sinceText(selectedItem.since_ms, locale)}`, `Waiting ${sinceText(selectedItem.since_ms, locale)}`)}
                        </span>
                      )}
                      <div className="ml-auto flex flex-wrap items-center gap-1.5">
                        {!readOnly && (
                          <TriageRowActions
                            triage={attention}
                            index={dragOrder.indexOf(selectedItem.key)}
                            itemKey={selectedItem.key}
                          />
                        )}
                        {selectedSessionId && (
                          <button
                            type="button"
                            onClick={() => {
                              if (selectedItem.capability.kind === "inline_text") {
                                requestReplyFocus(selectedSessionId);
                              }
                              onOpenAgent(selectedSessionId);
                            }}
                            className={cx(BTN_SUBTLE, "h-7 bg-inset text-foreground", FOCUS_RING)}
                          >
                            {t("打开 Agent", "Open agent")}
                            <ArrowRight size={11} aria-hidden="true" />
                          </button>
                        )}
                        {selectedTerminalAddr && (
                          <a
                            href={hashFor({ view: "terminal", detail: selectedTerminalAddr })}
                            className={cx(BTN_SUBTLE, "h-7 bg-inset text-foreground", FOCUS_RING)}
                          >
                            <ExternalLink size={11} aria-hidden="true" />
                            {t("独立终端", "Terminal")}
                          </a>
                        )}
                        {selectedSessionId && onOpenTimeline && (
                          <button
                            type="button"
                            onClick={() => onOpenTimeline(selectedSessionId)}
                            className={cx(BTN_SUBTLE, "h-7 bg-inset text-muted-foreground", FOCUS_RING)}
                          >
                            {t("时间线", "Timeline")}
                          </button>
                        )}
                        {selectedDestination?.kind === "hash" && (
                          <a
                            href={selectedDestination.href}
                            data-action-destination={selectedItem.key}
                            className={cx(BTN_SUBTLE, "h-7 bg-inset text-foreground", FOCUS_RING)}
                          >
                            {t(selectedDestination.zh, selectedDestination.en)}
                            <ArrowRight size={11} aria-hidden="true" />
                          </a>
                        )}
                      </div>
                    </div>

                    <h2 className="mt-2.5 text-title-sm font-semibold text-foreground">
                      {selectedPreview.title}
                    </h2>
                    {(!selectedSessionId ||
                      !selectedFleetAgent?.judgement?.attention_reason ||
                      selectedPreview.full !== null ||
                      selectedPreview.subtitle !== selectedFleetAgent.judgement.attention_reason.trim()) && (
                      <p className="mt-1 whitespace-pre-wrap break-words text-body text-muted-foreground">
                        {selectedPreview.full ?? selectedPreview.subtitle}
                      </p>
                    )}
                  </header>

                  {/* Alert Causal Chain & Evidence (Expanded by default!) */}
                  {selectedAlertChain && (
                    <section className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
                      <div className="mb-2 flex items-center gap-2 text-caption font-semibold text-foreground">
                        <AlertTriangle size={14} className="shrink-0 text-warning" aria-hidden="true" />
                        <span>{t("因果链与判定证据", "Causal chain & evidence")}</span>
                      </div>
                      <CausalChain chain={selectedAlertChain} />
                      {selectedArmedVerdict && (
                        <TriageArmBar
                          item={selectedItem}
                          verdict={selectedArmedVerdict}
                          onCancel={triage.disarm}
                        />
                      )}
                    </section>
                  )}

                  {/* Linked Mission / Task Context */}
                  {selectedLinked && (
                    <LinkedTaskContext
                      mission={selectedLinked.mission}
                      task={selectedLinked.task}
                      missionId={selectedLinked.missionId}
                      taskId={selectedLinked.taskId}
                      onOpenMission={onOpenMission}
                      onOpenTask={onOpenTask}
                    />
                  )}

                  {/* Session Live Screen + Jev Reasoning + Tools + Commands */}
                  {selectedSessionId && (
                    <SessionLiveContext
                      key={selectedSessionId}
                      sessionId={selectedSessionId}
                      fleetAgent={selectedFleetAgent}
                      home={home}
                      promptExcerpt={selectedItem.subject.kind === "prompt" ? selectedItem.subject.excerpt : null}
                    />
                  )}

                  {/* Non-session structured details fallback (source_held, task_stall, task_recovery, mission_halted) */}
                  {!selectedSessionId && !selectedAlertChain && (
                    <section className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
                      <h3 className="text-caption font-semibold text-foreground">
                        {t("现场详情", "Context details")}
                      </h3>
                      <TriagePreview item={selectedItem} />
                    </section>
                  )}
                </div>
              </div>

              {/* Sticky Bottom Decision Dock */}
              <div
                data-testid="inbox-action-dock"
                className="shrink-0 border-t border-surface-border bg-surface px-4 py-3 sm:px-6"
              >
                <div className="mx-auto max-w-4xl">
                  <div className="flex flex-wrap items-center gap-2">
                    {!readOnly &&
                      selectedItem.capability.kind === "choices" &&
                      selectedItem.capability.options.map((choice) => (
                        <button
                          key={choice.id}
                          type="button"
                          disabled={selectedProbe.state !== "yes" || selectedBusy}
                          onClick={() =>
                            void answer(
                              selectedItem,
                              selectedItem.capability.kind === "choices" ? selectedItem.capability.session_id : "",
                              selectedItem.capability.kind === "choices" ? selectedItem.capability.approval_id : "",
                              choice,
                            )
                          }
                          className={cx(
                            "inline-flex h-9 items-center rounded-control px-3.5 text-label font-medium",
                            "transition-[color,background-color,box-shadow] disabled:cursor-not-allowed disabled:opacity-50 pointer-coarse:h-11",
                            FOCUS_RING,
                            choice.danger || choice.action === "deny"
                              ? "bg-fail-tint text-destructive shadow-hairline ring-1 ring-destructive/30 ring-inset hover:bg-surface-hover"
                              : "bg-primary text-primary-foreground shadow-btn hover:opacity-95",
                          )}
                        >
                          {choice.label}
                        </button>
                      ))}

                    {selectedItem.capability.kind === "inline_text" && selectedItem.tone === "act" && (
                      <ReplyComposer
                        key={selectedItem.key}
                        to={selectedPreview.title}
                        probe={
                          readOnly && selectedProbe.state === "yes"
                            ? { state: "no", reason: t("只读访问无法提交回复", "read-only access cannot send replies") }
                            : selectedProbe
                        }
                        busy={selectedBusy}
                        onSend={(text) =>
                          reply(
                            selectedItem.key,
                            selectedItem.capability.kind === "inline_text" ? selectedItem.capability.session_id : "",
                            text,
                          )
                        }
                      />
                    )}

                    {!readOnly && selectedItem.capability.kind === "resume_mission" && (
                      <ResumeButton
                        key={`${selectedItem.capability.mission}:${selectedItem.capability.halt}`}
                        resume={{
                          mission: selectedItem.capability.mission,
                          halt: selectedItem.capability.halt,
                        }}
                      />
                    )}

                    {(selectedItem.capability.kind === "read_only" ||
                      (selectedItem.capability.kind === "inline_text" && selectedItem.capability.command)) && (
                      <CopyCommand command={selectedItem.capability.command!} />
                    )}

                    {selectedItem.subject.kind === "alert" && isAlertJudgeable(selectedItem) && (
                      <div className="flex flex-wrap items-center gap-2">
                        <button
                          type="button"
                          onClick={() => triage.arm(selectedItem.key, "right")}
                          className={cx(BTN_SUBTLE, "h-8 bg-inset text-foreground", FOCUS_RING)}
                        >
                          {t("判定：属实 (r)", "Judge: right (r)")}
                        </button>
                        <button
                          type="button"
                          onClick={() => triage.arm(selectedItem.key, "wrong")}
                          className={cx(BTN_SUBTLE, "h-8 bg-inset text-foreground", FOCUS_RING)}
                        >
                          {t("判定：误报 (w)", "Judge: wrong (w)")}
                        </button>
                      </div>
                    )}

                    {!readOnly && (
                      <button
                        type="button"
                        data-dock-settle={selectedItem.key}
                        disabled={attention.busy}
                        onClick={() => void attention.apply("settle", [selectedItem.key])}
                        className={cx(
                          BTN_SUBTLE,
                          "ml-auto h-9 border border-surface-border bg-inset px-3.5 text-foreground pointer-coarse:h-11",
                          FOCUS_RING,
                        )}
                      >
                        <Check size={13} aria-hidden="true" />
                        {t("结案（忽略/已处理）", "Settle (dismiss / handled)")}
                      </button>
                    )}
                  </div>

                  {selectedItem.capability.kind === "choices" &&
                    selectedProbe.state === "no" &&
                    selectedProbe.reason && (
                      <p className="mt-2 text-caption text-muted-foreground">
                        {t(`此处只读：${selectedProbe.reason}`, `Read-only here: ${selectedProbe.reason}`)}
                      </p>
                    )}

                  <OutcomeLine outcome={selectedOutcome} />
                </div>
              </div>
            </>
          ) : (
            <div className="flex flex-1 flex-col items-center justify-center p-8 text-center">
              <div className="flex size-12 items-center justify-center rounded-card border border-surface-border bg-surface text-success shadow-card">
                {nothingOpen ? <CheckCircle2 size={22} /> : <Inbox size={22} />}
              </div>
              <h2 className="mt-4 text-title-sm font-semibold text-foreground">
                {nothingOpen
                  ? t("所有待处理事项已清空", "Inbox zero — nothing waiting on you")
                  : t("从左侧选择一项查看完整上下文", "Select an item on the left to inspect full context")}
              </h2>
              <p className="mt-1.5 max-w-md text-caption text-muted-foreground">
                {working.length > 0
                  ? t(
                      `当前有 ${working.length} 个 Agent 正在自主执行中，无需你介入。`,
                      `${working.length} agent${working.length === 1 ? "" : "s"} currently working autonomously.`,
                    )
                  : snoozed.length + settled.length > 0
                    ? t(
                        `已延后 ${snoozed.length} 项 · 已结案 ${settled.length} 项，可在左侧随时唤醒。`,
                        `${snoozed.length} snoozed · ${settled.length} settled — wake anytime from the left.`,
                      )
                    : t("有需要你决策、审批或回复的事项时，会带着完整上下文出现在这里。", "Decisions, approvals, and agent questions will appear here with full context.")}
              </p>
              {onBackToHome && (
                <button
                  type="button"
                  onClick={onBackToHome}
                  className={cx(BTN_SUBTLE, "mt-4 h-8 bg-surface text-foreground shadow-card", FOCUS_RING)}
                >
                  <ArrowLeft size={12} aria-hidden="true" />
                  {t("回到首页总览", "Back to Overview")}
                </button>
              )}
            </div>
          )}
        </section>
      </div>
      <UndoToast triage={attention} />
    </PageShell>
  );
}
