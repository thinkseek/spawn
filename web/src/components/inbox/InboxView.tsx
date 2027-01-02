import {
  ArrowLeft,
  ArrowRight,
  CheckCircle2,
  CircleAlert,
  CircleCheck,
  Clock,
  ExternalLink,
  History,
  Inbox,
  MessageSquareText,
  SendHorizontal,
  Sparkles,
  SquareTerminal,
  Target,
  Wrench,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { postAlertsResolve, postApprovalAct, postMaster, postTaskMove } from "../../api";
import { masterBody, masterVerdict } from "../../master";
import { useSessionContextPoll } from "../../sessionContext";
import { actVerdict, kindText, probeWritable, textActBody, type ApprovalKind } from "../../approvals";
import { matchAgentTerminal } from "../../agentRoster";
import { useGlobalAgentsPoll } from "../agents/terminalPrimitives";
import * as agentStatus from "../../agentStatus";
import { appStore } from "../../appStore";
import { HOME_URL } from "../../homeApi";
import { commandSummary } from "../../commands";
import * as fleetApi from "../../fleet";
import type { Fleet, FleetAgent } from "../../fleet";
import { relativeTime } from "../../format";
import { alertActionHint, alertTitle, requestReplyFocus, taskLabelText } from "../../home";
import {
  actionDestination,
  groupOpsAlerts,
  groupOpsHandling,
  homeAgentName,
  opsHandlerLabel,
  subjectWords,
  type ChoiceOption,
  type Home,
  type HomeActionItem,
  type HomeAgentSummary,
} from "../../homeModel";
import { useDelayedStatus } from "../../hooks/useCommon";
import { moveAnswer, newKey } from "../../input";
import { messageLine } from "../../messages";
import type { Mission, Missions, MissionTask } from "../../missions";
import { hashFor } from "../../navigation";
import { useShiftGuard } from "../../shiftGuard";
import { useStorePoll, type PollResult } from "../../storePoll";
import { recentToolRows, shortSummary } from "../../trace";
import { PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { Badge } from "../aui/kit";
import { CopyCommand, MissionDecisions } from "../missions/MissionActions";
import { PrincipalBadge } from "../fleet/bits";
import { useTaskTexts } from "../missions/TaskTexts";
import { TriageFolds, TriageChip, UndoToast, useAttentionTriage } from "../home/AttentionTriage";
import { ContextDetails, InboxKeyHint, useInboxNav } from "../home/TriagePanel";
import {
  BTN_INLINE,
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
  verdictLabel,
  type Locale,
} from "../ui";

type Probe = { state: "checking" } | { state: "yes" } | { state: "no"; reason: string };
type Outcome = { state: "sending" } | { state: "done"; text: string } | { state: "failed"; error: string };
type QueueTab = "act" | "know";

const HIDE_MS = 12_000;
const NO_AGENTS: readonly HomeAgentSummary[] = [];
const refreshHome = () => void appStore.refresh(HOME_URL, { fresh: true }).catch(() => undefined);

function useProbe(session: string | null): Probe {
  const [result, setResult] = useState<{ session: string; probe: Probe } | null>(null);
  useEffect(() => {
    if (!session) return;
    const controller = new AbortController();
    let timer: number | undefined;
    const check = async () => {
      const res = await postApprovalAct(session, { probe: true }, controller.signal)
        .catch(() => ({ status: null, body: null }));
      if (controller.signal.aborted) return;
      const verdict = probeWritable(res.status, res.body);
      const probe: Probe = verdict.writable ? { state: "yes" } : { state: "no", reason: verdict.reason ?? "" };
      setResult({ session, probe });
      if (!verdict.writable) timer = window.setTimeout(check, 30_000);
    };
    void check();
    return () => {
      controller.abort();
      window.clearTimeout(timer);
    };
  }, [session]);
  return result?.session === session ? result.probe : { state: "checking" };
}

function Category({ item }: { item: HomeActionItem }) {
  const { t, locale } = useLocale();
  const s = item.subject;
  const label = s.kind === "mission_halted" ? t("项目阻断", "Mission halted")
    : s.kind === "supervisor_question" ? t("主控提问", "Supervisor question")
    : s.kind === "prompt" && s.approval_kind === "permission" ? t("权限审批", "Permission")
    : s.kind === "prompt" && ["choice", "yes_no", "confirm"].includes(s.approval_kind)
      ? kindText(s.approval_kind as ApprovalKind, locale)
    : item.tone === "act" ? t("Agent 等待", "Agent waiting") : t("系统动态", "System update");
  const tone = s.kind === "mission_halted" ? "fail" : item.tone === "know" ? "info" : "warn";
  return <span className={cx("rounded-chip px-2 py-0.5 text-micro font-medium", TONE_CHIP[tone])}>{label}</span>;
}

function capabilityBadge(item: HomeActionItem, locale: Locale): string {
  const zh = locale === "zh";
  const cap = item.capability;
  switch (cap.kind) {
    case "choices": return zh ? `${cap.options.length} 个选项` : `${cap.options.length} options`;
    case "inline_text": return zh ? "直接回复" : "Reply";
    case "resume_mission": return zh ? "3 项决策" : "3 decisions";
    default: return zh ? "仅知悉" : "For information";
  }
}

function extractSessionId(item: HomeActionItem): string | null {
  if (item.session_id) return item.session_id;
  if (item.capability.kind === "choices" || item.capability.kind === "inline_text") {
    return item.capability.session_id;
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
  else if (s.kind === "escalation") {
    const hay = s.line;
    const tMatch = /\btask\s*#(\d+)/i.exec(hay);
    const mMatch = /\bmission\s*#(\d+)/i.exec(hay);
    if (tMatch) taskId = Number(tMatch[1]);
    if (mMatch) missionId = Number(mMatch[1]);
  }
  taskId = fleetAgent?.delivered_task?.id ?? taskId;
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
    words.detail ??
    jevReason ??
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
  const disabled = p.busy || p.probe.state !== "yes";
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
    if (text.trim() === "" || disabled) return;
    if (await p.onSend(text)) setText("");
  };
  return (
    <form
      data-quick-reply="true"
      className="flex w-full min-w-0 flex-wrap items-end gap-2"
      onSubmit={(e) => {
        e.preventDefault();
        void send();
      }}
    >
      <div className="flex w-full flex-wrap gap-2">
        {[t("继续推进", "Continue"), t("先汇报当前进展", "Report progress first")].map((message) => (
          <button key={message} type="button" disabled={disabled}
            className={cx(BTN_SUBTLE, "rounded-chip border border-surface-border", FOCUS_RING)}
            onClick={() => void p.onSend(message)}>{message}</button>
        ))}
      </div>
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
        disabled={disabled}
        aria-label={t(`回复 ${p.to}`, `Reply to ${p.to}`)}
        placeholder={t(
          "结合上方现场上下文，直接输入你的决定或指令…（Enter 发送，Shift+Enter 换行）",
          "Type your decision or reply using the context above… (Enter to send, Shift+Enter for newline)",
        )}
        className={cx(
          "min-h-[3.25rem] min-w-0 flex-1 resize-none rounded-control border border-surface-border bg-page-canvas px-3 py-2 text-label text-foreground",
          "placeholder:text-faint-foreground disabled:opacity-60",
          FOCUS_RING,
        )}
      />
      <button
        type="submit"
        disabled={disabled || text.trim() === ""}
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

function TerminalLink({ agent }: { agent: FleetAgent }) {
  const { t } = useLocale();
  const terminals = useGlobalAgentsPoll("inbox-terminals");
  const terminal = terminals.data && matchAgentTerminal(terminals.data, agent);
  if (terminal?.state.state !== "live") return null;
  return (
    <a href={hashFor({ view: "terminal", detail: terminal.address })}
      className={cx(BTN_SUBTLE, "h-7 bg-inset text-foreground", FOCUS_RING)}>
      <ExternalLink size={11} aria-hidden="true" />
      {t("独立终端", "Terminal")}
    </a>
  );
}

function LinkedTaskContext(p: {
  mission: Mission | null;
  task: MissionTask | null;
  missionId: number | null;
  taskId: number | null;
  onOpenTask?: (missionId: number, taskId: number) => void;
}) {
  const { mission, task, missionId, taskId, onOpenTask } = p;
  const { locale, t } = useLocale();
  if (!mission && taskId === null) return null;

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
          <span
            className="truncate text-caption text-muted-foreground"
            title={`#${mission.id} ${mission.mission_name ?? t("未命名项目", "Untitled")}`}
          >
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
          {verdictLabel(gateVerdict, locale)}
          {gateReason ? ` · ${gateReason}` : ""}
        </p>
      )}
      {task && <TaskTextSnippet task={task} />}
    </section>
  );
}

export interface CollapsedToolRow {
  key: string;
  label: string;
  detail: string | null;
  failed: boolean;
  state: string;
  start: number;
  count: number;
}

export function collapseRecentToolRows(
  rows: ReadonlyArray<{ span: { id: string; kind: string; label: string; summary?: string | null; failed: boolean; state: string; start: number } }>,
): CollapsedToolRow[] {
  const out: CollapsedToolRow[] = [];
  for (const { span } of rows) {
    const rawDetail = span.summary
      ? (span.kind === "tool" ? shortSummary(span.label, span.summary) : span.summary)
      : null;
    const detail = rawDetail && rawDetail !== span.label ? rawDetail : null;
    const prev = out[out.length - 1];
    if (prev && prev.label === span.label && prev.detail === detail && prev.failed === span.failed && prev.state === span.state) {
      prev.count += 1;
    } else {
      out.push({ key: span.id, label: span.label, detail, failed: span.failed, state: span.state, start: span.start, count: 1 });
    }
  }
  return out;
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
    `session:pane:${sessionId}`,
    (s) => fleetApi.fetchAgentPane(sessionId, s),
    5_000,
    { checked: true, live: ["fleet", "overview"] },
  );
  const { judgements, tail, commands } = useSessionContextPoll(sessionId);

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
                {t(`模型判断置信度 ${Math.round(latestJudgement.confidence * 100)}%`, `Model judge ${Math.round(latestJudgement.confidence * 100)}%`)}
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
                    "rounded-chip px-2 py-0.5 font-medium transition-colors pointer-coarse:min-h-11 pointer-coarse:px-2.5",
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
                    "rounded-chip px-2 py-0.5 font-medium transition-colors pointer-coarse:min-h-11 pointer-coarse:px-2.5",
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
            className="max-h-64 overflow-auto whitespace-pre-wrap break-words bg-terminal px-4 py-3 font-mono text-caption leading-relaxed text-terminal-foreground"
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
                {collapseRecentToolRows(toolRows).map((row) => (
                  <li key={row.key} className="flex items-start gap-2 py-2 first:pt-0 last:pb-0 text-caption">
                    <span
                      className={cx(
                        "mt-1.5 size-1.5 shrink-0 rounded-full",
                        row.failed ? "bg-fail-mark" : row.state === "open" ? "bg-info" : "bg-ok-mark",
                      )}
                      aria-hidden="true"
                    />
                    <div className="min-w-0 flex-1">
                      <span className="inline-flex items-center gap-1.5 font-mono font-medium text-foreground">
                        {row.label}
                        {row.count > 1 && (
                          <span className="tnum rounded-chip bg-inset px-1.5 py-px text-micro font-normal text-muted-foreground">
                            ×{row.count}
                          </span>
                        )}
                      </span>
                      {row.detail && (
                        <p className="mt-0.5 truncate font-mono text-micro text-muted-foreground" title={row.detail}>
                          {row.detail}
                        </p>
                      )}
                    </div>
                    <span className="tnum shrink-0 text-micro text-faint-foreground">
                      {relativeTime(row.start, locale)}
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
                  const life = messageLine(cmd, locale);
                  return (
                    <li key={cmd.command_id} className="py-2 first:pt-0 last:pb-0 text-caption">
                      <div className="flex items-baseline gap-2">
                        <PrincipalBadge principal={cmd.principal} />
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

function OpsAlertCenter({ home, readOnly }: { home: Home | null; readOnly: boolean }) {
  const { locale, t } = useLocale();
  const reasons = home?.system_status.reasons;
  const handling = home?.system_status.ops_handling;
  const alerts = useMemo(() => groupOpsAlerts(reasons ?? []), [reasons]);
  const healing = useMemo(() => groupOpsHandling(handling ?? []), [handling]);
  const [dispatch, setDispatch] = useState<Map<string, Outcome>>(() => new Map());
  if (alerts.length === 0 && healing.length === 0) return null;

  const askSupervisor = async (key: string, keys: readonly string[], label: string, count: number, href: string) => {
    if (readOnly || dispatch.get(key)?.state === "sending") return;
    setDispatch((m) => new Map(m).set(key, { state: "sending" }));
    const keyList = keys.join(" ");
    const text = t(
      `请排查并处置运维告警「${label}」（共 ${count} 条，key: ${keyList}，诊断入口 ${href}）：核实影响面与根因并修复；确认修复后请执行 \`spawn alert resolve ${keyList} --note "<核验结果>"\` 闭环消警，如需人类拍板请在主控会话中给出明确选项。`,
      `Please investigate and resolve ops alert "${label}" (${count} occurrence(s), keys: ${keyList}, diagnostics: ${href}): verify impact and fix the root cause; once verified fixed, run \`spawn alert resolve ${keyList} --note "<evidence>"\` to clear it, or escalate with clear options only if human judgment is needed.`,
    );
    try {
      const res = await postMaster(masterBody(text, "auto", newKey()));
      const verdict = masterVerdict(res.status, res.body);
      setDispatch((m) =>
        new Map(m).set(
          key,
          verdict.state === "sent" ? { state: "done", text: t("已交主控排查", "Handed to supervisor") } : { state: "failed", error: verdict.error },
        ),
      );
      if (verdict.state === "sent") refreshHome();
    } catch (cause) {
      setDispatch((m) => new Map(m).set(key, { state: "failed", error: cause instanceof Error ? cause.message : String(cause) }));
    }
  };

  const resolveGroup = async (groupId: string, keys: readonly string[]) => {
    if (readOnly || keys.length === 0 || dispatch.get(groupId)?.state === "sending") return;
    setDispatch((m) => new Map(m).set(groupId, { state: "sending" }));
    try {
      const res = await postAlertsResolve(keys, "Resolved via Inbox");
      if (res.status === 200) {
        setDispatch((m) => new Map(m).set(groupId, { state: "done", text: t("已标记处理并消警", "Marked resolved") }));
        refreshHome();
      } else {
        const msg =
          typeof (res.body as { error?: unknown } | null)?.error === "string"
            ? (res.body as { error: string }).error
            : t(`消警失败（HTTP ${res.status ?? "网络错误"}）`, `Resolve failed (HTTP ${res.status ?? "network"})`);
        setDispatch((m) => new Map(m).set(groupId, { state: "failed", error: msg }));
      }
    } catch (cause) {
      setDispatch((m) => new Map(m).set(groupId, { state: "failed", error: cause instanceof Error ? cause.message : String(cause) }));
    }
  };

  return (
    <section
      aria-label={t("运维告警与自愈（统一处置）", "Ops alerts & self-healing (unified handling)")}
      data-testid="inbox-ops-section"
      className="mb-3 rounded-card border border-surface-border bg-inset/40 p-3"
    >
      <div className="flex flex-wrap items-center justify-between gap-1.5">
        <h2 className="flex items-center gap-1.5 text-caption font-semibold text-foreground">
          <Wrench size={13} className="text-warning" aria-hidden="true" />
          {t("运维告警与自愈（统一处置）", "Ops alerts & self-healing")}
        </h2>
        <a href="#/fleet/session_supervisor" className={cx("sp-touch-hit inline-flex h-6 items-center rounded-control text-micro font-medium text-info hover:underline pointer-coarse:h-7 pointer-coarse:px-1.5", FOCUS_RING)}>
          {t("主控会话 →", "Supervisor session →")}
        </a>
      </div>
      <p className="mt-1 text-micro leading-relaxed text-muted-foreground">
        {t(
          "这些属于后台运维异常，无需逐个手修，可一键交主控排查或按分类直达诊断。",
          "Background ops exceptions — no manual fixing one by one. Hand to the supervisor in one click or jump to diagnostics.",
        )}
      </p>
      {alerts.length > 0 && (
        <ul data-testid="inbox-ops-alerts" className="mt-2 space-y-1.5">
          {alerts.map((g) => {
            const label = alertTitle(g, null, locale);
            const hint = alertActionHint(g, locale);
            const out = dispatch.get(g.id);
            return (
              <li key={g.id} data-ops-key={g.id} className="rounded-control border border-surface-border/70 bg-surface px-2.5 py-2">
                <div className="flex items-center gap-2">
                  <span className="min-w-0 flex-1 truncate text-caption font-medium text-foreground" title={label}>{label}</span>
                  {g.count > 1 && (
                    <span className="tnum shrink-0 rounded-chip bg-wait-tint px-1.5 py-px text-micro font-semibold text-warning">×{g.count}</span>
                  )}
                </div>
                {hint && <p className="mt-1 text-micro text-muted-foreground">{hint}</p>}
                <div className="mt-1.5 flex flex-wrap items-center gap-1.5">
                  <a href={g.href} className={cx(BTN_SUBTLE, "bg-inset text-foreground", FOCUS_RING)}>
                    {t("查看详情", "Details")} →
                  </a>
                  {!readOnly && (
                    <>
                      <button
                        type="button"
                        disabled={out?.state === "sending"}
                        onClick={() => void askSupervisor(g.id, g.keys, label, g.count, g.href)}
                        className={cx(BTN_SUBTLE, "bg-inset text-foreground disabled:opacity-50", FOCUS_RING)}
                      >
                        {t("交主控排查", "Hand to supervisor")}
                      </button>
                      <button
                        type="button"
                        data-ops-resolve={g.id}
                        disabled={out?.state === "sending"}
                        onClick={() => void resolveGroup(g.id, g.keys)}
                        className={cx(BTN_SUBTLE, "border border-success/35 bg-ok-tint/50 text-success hover:bg-ok-tint disabled:opacity-50", FOCUS_RING)}
                      >
                        {t("标记已处理", "Mark resolved")}
                      </button>
                    </>
                  )}
                </div>
                <OutcomeLine outcome={out} />
              </li>
            );
          })}
        </ul>
      )}
      {healing.length > 0 && (
        <div className="mt-2.5 border-t border-surface-border/70 pt-2">
          <p className="text-micro font-medium text-muted-foreground">{t(`运维自愈中（${healing.length} 类）`, `Self-healing (${healing.length})`)}</p>
          <ul data-testid="inbox-ops-healing" className="mt-1.5 space-y-1.5">
            {healing.map((g) => {
              const out = dispatch.get(`heal:${g.id}`);
              return (
                <li key={g.id} className="rounded-control bg-surface px-2.5 py-1.5 text-caption">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <a href={g.href} className={cx("sp-touch-hit inline-flex min-h-6 min-w-0 flex-1 items-center truncate font-medium text-foreground hover:underline pointer-coarse:min-h-7", FOCUS_RING)} title={alertTitle(g, null, locale)}>
                      {alertTitle(g, null, locale)}
                    </a>
                    {g.count > 1 && <span className="tnum text-micro text-muted-foreground">×{g.count}</span>}
                    <span className={cx("rounded-chip px-1.5 py-px text-micro", TONE_CHIP.info)}>{opsHandlerLabel(g.handler, locale)}</span>
                    {!readOnly && (
                      <button
                        type="button"
                        data-ops-resolve={`heal:${g.id}`}
                        disabled={out?.state === "sending"}
                        onClick={() => void resolveGroup(`heal:${g.id}`, g.keys)}
                        className={cx(BTN_INLINE, "border border-surface-border bg-inset disabled:opacity-50", FOCUS_RING)}
                      >
                        {t("已处理", "Resolve")}
                      </button>
                    )}
                  </div>
                  <OutcomeLine outcome={out} />
                </li>
              );
            })}
          </ul>
        </div>
      )}
    </section>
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
    agents = NO_AGENTS,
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
  const [preferredTab, setTab] = useState<QueueTab | null>(null);
  const [localSelectedKey, setLocalSelectedKey] = useState<string | null>(null);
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
    const next = Math.min(...[...answered.values()].map((at) => at + HIDE_MS).filter((at) => at > clock));
    if (!Number.isFinite(next)) return;
    const timer = window.setTimeout(() => setClock(Date.now()), next - Date.now() + 50);
    return () => window.clearTimeout(timer);
  }, [answered, clock]);

  useEffect(() => {
    const listed = new Set(items.map((i) => i.key));
    setAnswered((current) => {
      if (current.size === 0) return current;
      const next = new Map([...current].filter(([key]) => listed.has(key)));
      return next.size === current.size ? current : next;
    });
  }, [items]);

  const acts = shown.filter((i) => i.tone === "act");
  const knows = shown.filter((i) => i.tone === "know");
  const activeKey = onSelectKey ? selectedKey : localSelectedKey ?? selectedKey;
  const mobileDetailOpen = activeKey !== null;
  const focused = shown.find((i) => i.key === activeKey);
  const tab = focused?.tone ?? preferredTab ?? (acts.length || !knows.length ? "act" : "know");
  const visibleList = tab === "act" ? acts : knows;
  const selectedItem = focused ?? visibleList[0] ?? null;
  const pickItem = (item: HomeActionItem) => {
    setLocalSelectedKey(item.key);
    onSelectKey?.(item.key);
  };
  const snooze = () => {
    if (!readOnly && selectedItem && !attention.busy) void attention.apply("snooze", [selectedItem.key]);
  };
  const { listRef, dockRef } = useInboxNav(visibleList, selectedItem, pickItem, snooze);
  useShiftGuard(listRef, visibleList.map((i) => i.key).join("\n"));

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

  const restart = async (itemKey: string, session: string) => {
    if (!window.confirm(t("确认重启当前任务？", "Restart the current task?"))) return;
    const slot = `${itemKey}\nrestart`;
    setOutcome(itemKey, { state: "sending" });
    const res = await postTaskMove(session, "restart", { key: keyFor(slot), reason: "Restarted from Inbox" });
    const result = moveAnswer(res.status, res.body);
    if (result.ok || res.status === 409) keys.current.delete(slot);
    setOutcome(itemKey, result.ok
      ? { state: "done", text: t("任务已重启", "Task restarted") }
      : { state: "failed", error: result.error });
    if (result.ok) refreshHome();
  };

  const selectedSessionId = selectedItem ? extractSessionId(selectedItem) : null;
  const selectedFleetAgent = selectedSessionId ? (fleetAgentsBySession.get(selectedSessionId) ?? null) : null;
  const selectedPreview = selectedItem
    ? enrichPreview(selectedItem, selectedFleetAgent, home, locale, now)
    : null;
  const selectedLinked = selectedItem
    ? extractMissionAndTask(selectedItem, selectedFleetAgent, missions?.data?.missions ?? [])
    : null;
  const cap = selectedItem?.capability;
  const selectedProbe = useProbe(
    !readOnly && (cap?.kind === "inline_text" || cap?.kind === "choices") ? cap.session_id : null,
  );
  const selectedOutcome = selectedItem ? outcomes.get(selectedItem.key) : undefined;
  const selectedBusy = selectedOutcome?.state === "sending";
  const selectedMissionId = selectedLinked?.missionId;
  const selectedDestination = selectedItem ? actionDestination(selectedItem) : null;
  const { working, snoozed, settled } = attention.sections;
  const opsAlertCount = useMemo(() => groupOpsAlerts(home?.system_status.reasons ?? []).length, [home?.system_status.reasons]);
  const opsHealingCount = useMemo(() => groupOpsHandling(home?.system_status.ops_handling ?? []).length, [home?.system_status.ops_handling]);
  const hasOpsActivity = opsAlertCount > 0 || opsHealingCount > 0;
  const nothingOpen = acts.length === 0 && knows.length === 0 && sent.length === 0;

  return (
    <PageShell
      hideHeader
      title={
        <div className="flex min-w-0 items-center gap-2">
          <h1 className="line-clamp-1 break-words text-title font-semibold tracking-tight text-foreground">
            {t("待处理中心", "Action Inbox")}
          </h1>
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
                onClick={() => {
                  setTab(id);
                  setLocalSelectedKey(null);
                  onSelectKey?.(null);
                }}
                className={cx(
                  "sp-touch-hit inline-flex h-7 items-center gap-1.5 rounded-control px-2.5 text-caption font-medium transition-colors pointer-coarse:h-8",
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

            <OpsAlertCenter home={home} readOnly={readOnly} />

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
                      <span className="min-w-0 truncate" title={subjectWords(item, locale, now).title}>
                        {subjectWords(item, locale, now).title}
                      </span>
                    </div>
                    <OutcomeLine outcome={outcomes.get(item.key)} />
                  </li>
                ))}
              </ul>
            )}

            {visibleList.length > 0 ? (
              <ul ref={listRef} data-triage-list={tab} className="space-y-2">
                {visibleList.map((item) => {
                  const sid = extractSessionId(item);
                  const preview = enrichPreview(item, sid ? fleetAgentsBySession.get(sid) ?? null : null, home, locale, now);
                  const selected = selectedItem?.key === item.key;
                  return (
                    <li key={item.key} data-action-key={item.key}>
                      <button type="button" aria-current={selected} onClick={() => pickItem(item)}
                        className={cx("block w-full rounded-card border p-3 text-left transition-colors", FOCUS_RING_INSET,
                          selected ? "border-accent/50 bg-surface-selected shadow-hairline" : "border-surface-border/70 hover:bg-surface-hover")}>
                        <span className="flex items-center justify-between gap-2">
                          <Category item={item} />
                          {item.since_ms !== null && <span className="tnum text-micro text-faint-foreground">{sinceText(item.since_ms, locale)}</span>}
                        </span>
                        <span className="mt-2 block truncate text-label font-semibold" title={preview.title}>{preview.title}</span>
                        <span className="mt-1 line-clamp-2 break-words text-caption text-muted-foreground">{preview.subtitle}</span>
                        <span className="mt-2 inline-flex rounded-chip bg-inset px-2 py-0.5 text-micro font-medium text-muted-foreground">
                          {capabilityBadge(item, locale)}
                        </span>
                      </button>
                    </li>
                  );
                })}
              </ul>
            ) : tab === "act" && hasOpsActivity ? (
              <p className="rounded-control border border-dashed border-surface-border bg-inset/40 px-3 py-2.5 text-caption text-muted-foreground">
                {t(
                  "暂无需要人工拍板的对话事项，可在上方一键交主控排查运维告警。",
                  "No human approvals waiting — handle open ops alerts above or hand them to the supervisor.",
                )}
              </p>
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

            <div className="mt-3 pointer-coarse:[&_[data-triage-fold]>button]:min-h-9">
              <TriageFolds readOnly={readOnly} triage={attention} title={(item) => subjectWords(item, locale, now).title} />
            </div>
          </div>

          {visibleList.length > 0 && (
            <div className="hidden shrink-0 border-t border-surface-border px-3 py-2 md:flex pointer-coarse:hidden">
              <InboxKeyHint />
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
                  onClick={() => { setLocalSelectedKey(null); onSelectKey?.(null); }}
                  className={cx(BTN_SUBTLE, "bg-inset text-foreground", FOCUS_RING)}
                >
                  <ArrowLeft size={12} aria-hidden="true" />
                  {t(`返回队列 (${visibleList.length})`, `Back to queue (${visibleList.length})`)}
                </button>
              </div>

              {/* Scrollable Rich Context */}
              <div key={selectedItem.key} className="isolate min-h-0 flex-1 overflow-y-auto overscroll-contain p-4 pb-8 sm:p-5 sm:pb-10">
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
                      <Category item={selectedItem} />
                      {selectedItem.since_ms !== null && (
                        <span className="tnum inline-flex items-center gap-1 text-caption text-faint-foreground">
                          <Clock size={12} aria-hidden="true" />
                          {t(`已等待 ${sinceText(selectedItem.since_ms, locale)}`, `Waiting ${sinceText(selectedItem.since_ms, locale)}`)}
                        </span>
                      )}
                      <div className="ml-auto flex flex-wrap items-center gap-1.5">
                        {!readOnly && (
                          <TriageChip triage={attention} kind="snooze" itemKey={selectedItem.key} onClick={snooze} />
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
                        {selectedFleetAgent && <TerminalLink agent={selectedFleetAgent} />}
                        {selectedSessionId && onOpenTimeline && (
                          <button
                            type="button"
                            onClick={() => onOpenTimeline(selectedSessionId)}
                            className={cx(BTN_SUBTLE, "h-7 bg-inset text-muted-foreground", FOCUS_RING)}
                          >
                            {t("时间线", "Timeline")}
                          </button>
                        )}
                        {selectedMissionId != null && onOpenMission ? (
                          <button type="button" className={cx(BTN_SUBTLE, "h-7 bg-inset", FOCUS_RING)}
                            onClick={() => onOpenMission(selectedMissionId)}>
                            {t("打开项目", "Open project")}
                          </button>
                        ) : selectedDestination?.kind === "hash" && (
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
                    <ContextDetails item={selectedItem} text={selectedPreview.full ?? selectedPreview.subtitle} />
                  </header>

                  {/* Linked Mission / Task Context */}
                  {selectedLinked && (
                    <LinkedTaskContext
                      mission={selectedLinked.mission}
                      task={selectedLinked.task}
                      missionId={selectedLinked.missionId}
                      taskId={selectedLinked.taskId}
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

                </div>
              </div>

              {/* Sticky Bottom Decision Dock */}
              <div ref={dockRef} data-testid="inbox-action-dock"
                className="relative z-10 max-h-[45%] shrink-0 overflow-auto border-t border-surface-border bg-surface px-4 py-3 shadow-[0_-8px_20px_-8px_rgba(0,0,0,0.14)] sm:px-6">
                <div className="mx-auto max-w-4xl">
                  <div className="flex flex-wrap items-center gap-2">
                    {selectedItem.tone === "know" ? (
                      <>
                        {cap?.kind === "read_only" && <CopyCommand command={cap.command} />}
                        {!readOnly && <TriageChip triage={attention} kind="settle" itemKey={selectedItem.key}
                          onClick={() => void attention.apply("settle", [selectedItem.key])} />}
                      </>
                    ) : readOnly ? (
                      <span className="text-caption text-muted-foreground">{t("只读访问", "Read-only access")}</span>
                    ) : cap?.kind === "choices" && cap.options.length >= 2 ? (
                      <>
                        {cap.options.map((choice, index) => (
                          <button key={choice.id} type="button" data-choice-index={index}
                            aria-keyshortcuts={index < 9 ? String(index + 1) : undefined}
                            disabled={selectedProbe.state !== "yes" || selectedBusy}
                            onClick={() => void answer(selectedItem, cap.session_id, cap.approval_id, choice)}
                            className={cx("sp-touch-hit inline-flex min-h-9 items-center gap-2 rounded-control px-3 text-label font-medium disabled:opacity-50", FOCUS_RING,
                              choice.danger || choice.action === "deny" ? "bg-fail-tint text-destructive" : "bg-primary text-primary-foreground hover:opacity-90")}>
                            <kbd className="rounded border border-current/30 px-1.5 text-micro">{index + 1}</kbd>
                            {choice.label}
                          </button>
                        ))}
                        {selectedProbe.state === "no" && <p role="status" className="text-caption text-muted-foreground">{selectedProbe.reason}</p>}
                      </>
                    ) : cap?.kind === "inline_text" ? (
                      <>
                        <ReplyComposer key={selectedItem.key} to={selectedPreview.title} probe={selectedProbe}
                          busy={selectedBusy} onSend={(text) => reply(selectedItem.key, cap.session_id, text)} />
                        {selectedLinked?.task?.state === "delivered" && selectedSessionId && (
                          <button type="button" disabled={selectedBusy} className={cx(BTN_SUBTLE, FOCUS_RING)}
                            onClick={() => void restart(selectedItem.key, selectedSessionId)}>
                            {t("重启任务", "Restart task")}
                          </button>
                        )}
                      </>
                    ) : cap?.kind === "resume_mission" && (
                      <MissionDecisions key={`${cap.mission}:${cap.halt}`} resume={cap} refresh={refreshHome} />
                    )}
                  </div>
                  <OutcomeLine outcome={selectedOutcome} />
                </div>
              </div>
            </>
          ) : (
            <div className="flex flex-1 flex-col items-center justify-center p-8 text-center">
              <div
                className={cx(
                  "flex size-12 items-center justify-center rounded-card border border-surface-border bg-surface shadow-card",
                  nothingOpen && opsAlertCount > 0 ? "text-warning" : "text-success",
                )}
              >
                {nothingOpen && opsAlertCount > 0 ? <Wrench size={22} /> : nothingOpen ? <CheckCircle2 size={22} /> : <Inbox size={22} />}
              </div>
              <h2 className="mt-4 text-title-sm font-semibold text-foreground">
                {nothingOpen && opsAlertCount > 0
                  ? t(`暂无人工拍板事项 · ${opsAlertCount} 类运维告警待处置`, `No human approvals · ${opsAlertCount} ops alert group${opsAlertCount === 1 ? "" : "s"} open`)
                  : nothingOpen && opsHealingCount > 0
                    ? t(`暂无人工拍板事项 · ${opsHealingCount} 类运维自愈中`, `No human approvals · ${opsHealingCount} ops item${opsHealingCount === 1 ? "" : "s"} self-healing`)
                    : nothingOpen
                      ? t("所有待处理事项已清空", "Inbox zero — nothing waiting on you")
                      : t("从左侧选择一项查看完整上下文", "Select an item on the left to inspect full context")}
              </h2>
              <p className="mt-1.5 max-w-md text-caption text-muted-foreground">
                {nothingOpen && opsAlertCount > 0
                  ? t(
                      "左侧已按告警类型去重聚合，可直接点击「交主控排查」发起自动排查与自愈，或按分类直达硬件与存储诊断。",
                      "Ops alerts are deduplicated on the left — click Hand to supervisor to drive automated remediation, or open diagnostics directly.",
                    )
                  : working.length > 0
                    ? t(
                        `当前有 ${working.length} 个 Agent 正在自主执行中，无需你介入。`,
                        `${working.length} agent${working.length === 1 ? "" : "s"} currently working autonomously.`,
                      )
                    : snoozed.length + settled.length > 0
                      ? t(
                          `已延后 ${snoozed.length} 项 · 已知悉 ${settled.length} 项，可在左侧随时唤醒。`,
                          `${snoozed.length} snoozed · ${settled.length} acknowledged — wake anytime from the left.`,
                        )
                      : t("有需要你决策、审批或回复的事项时，会带着完整上下文出现在这里。", "Decisions, approvals, and agent questions will appear here with full context.")}
              </p>
              {onBackToHome && (
                <button
                  type="button"
                  onClick={onBackToHome}
                  className={cx(BTN_SUBTLE, "mt-4 bg-surface text-foreground shadow-card", FOCUS_RING)}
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
