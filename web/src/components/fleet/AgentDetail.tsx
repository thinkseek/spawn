import {
  AlertTriangle,
  ArrowRight,
  ChevronRight,
  CircleAlert,
  ExternalLink,
  History,
  MessageSquare,
  RefreshCw,
  Send,
  Sparkles,
  SquareTerminal,
} from "lucide-react";
import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";

import { postKey, postTaskMove, type SessionDetail } from "../../api";
import { useSessionContextPoll } from "../../sessionContext";
import { useStorePoll } from "../../storePoll";
import { IDLE_ATTACH_STATE, type AttachConnectionState } from "../../agentAttach";
import type { TerminalInputWriter } from "../../terminalInput";
import { matchAgentTerminal } from "../../agentRoster";
import {
  parseT3Projection,
  supportsMultiSelectAnswers,
  type T3RespondAnswerValue,
} from "../../agent-runtime/validators.ts";
import { peekGlobalAgents, postAgentRespondRequest } from "../../globalAgents";
import { useToggleSet } from "../../hooks/useCommon";
import { hashFor } from "../../navigation";
import { resolveSessionRole, type SessionRole } from "../../token";
import * as consoleHelpers from "../agents/agentConsoleHelpers";
import type { TerminalInputMode } from "../agents/agentConsoleHelpers";
import { QuickKeyBar } from "../agents/QuickKeyBar";
import { T3PendingRequestsBar, T3TimelineView } from "../agents/T3ThreadPanel";
import {
  AgentObserveViewportLayer,
  useGlobalAgentsPoll,
  useTerminalSnapshot,
} from "../agents/terminalPrimitives";
import { keepsKey, moveAnswer, newKey, sendAnswer } from "../../input";
import * as fleet from "../../fleet";
import type { CommandRecord, DeliveredTask, FleetAgent, Judgement, JudgementRecord } from "../../fleet";
import { clockTime, formatDuration, relativeTime } from "../../format";
import { commandSummary, foldCommands, inputAt, inputLeads, principalWords } from "../../commands";
import { messageLine } from "../../messages.ts";
import { doingWords, takeReplyFocus } from "../../home";
import * as agentStatus from "../../agentStatus";
import type { AgentStatus } from "../../agentStatus";
import * as agentPage from "../../agentPage";
import type { HeldTask, JudgementRun } from "../../agentPage";
import { recentToolRows, rowText, runEnd } from "../../trace";
import { freshAt } from "../../validated";
import { LiveBadge, TerminalPanel } from "../Terminal";
import {
  Ago, BTN_PRIMARY, BTN_SUBTLE, Button, Card, CardHeader, DRAWER_ROW, Drawer, EmptyState,
  FOCUS_RING, ProgressBar, cx, useLocale, type Locale,
} from "../ui";
import {
  CopyIds, DoingIcon, Fact, FleetStateBadge, FleetStateDot, JudgeBadge, Meter, PrincipalBadge,
  RoleBadge, SectionLabel, StatusPill, doingNow,
} from "./bits";
import { InputBox, busyAgentHint, useWritable } from "./InputBox";
import { keyLabel, type KeyName } from "../../keys";

interface AgentDetailProps {
  agent: FleetAgent;
  name?: string | null;
  held?: HeldTask | null;
  readOnly?: boolean;
  role?: SessionRole;
  onClose: () => void;
  onOpenTimeline: (sessionId: string) => void;
}

const TOOL_ROWS = 8;
type ScreenView = "live" | "judged";

export function AgentDetail(p: AgentDetailProps) {
  const { agent, name = null, held = null, readOnly, role, onClose, onOpenTimeline } = p;
  const tokenRole = resolveSessionRole(role, readOnly);
  const operatorCanMutate = tokenRole.kind === "operator";
  const sessionId = agent.session_id;
  const shownName = name ?? (agent.agent_id || sessionId);
  const { judgements, commands, tail } = useSessionContextPoll(sessionId);
  const [pinnedSeq, setPinnedSeq] = useState<number | null>(null);
  const [screenView, setScreenView] = useState<ScreenView>("live");
  const backToLatest = () => {
    setPinnedSeq(null);
    setScreenView("live");
  };
  const pinned =
    pinnedSeq == null ? null : (judgements.data?.find((e) => e.session_seq === pinnedSeq) ?? null);
  const shown = pinned
    ? { judgement: pinned.observation, at: pinned.recorded_at_ms, seq: pinned.session_seq }
    : { judgement: agent.judgement, at: agent.judged_at_ms, seq: agent.judgement?.based_on_seq ?? null };

  const { locale, t } = useLocale();
  const words = agentStatus.statusWords(agent.status, locale);
  const statusTitle = `${t("模型判断", "Model judgement")}: ${fleet.stateLabelUpper(agent.state, locale)}`;
  const closed = agentStatus.closedReason(agent.watched, agent.status, locale);
  const waiting = agent.status?.kind === "needs_owner";
  const [inputMode, setInputMode] = useState<TerminalInputMode>({ kind: "fallback" });
  const [focusReply, setFocusReply] = useState(false);
  const replyRef = useRef<HTMLElement | null>(null);
  useEffect(() => {
    if (!takeReplyFocus(sessionId)) return;
    setFocusReply(true);
    replyRef.current?.scrollIntoView({ block: "nearest" });
  }, [sessionId]);

  const cachedAgents = peekGlobalAgents()?.agents ?? null;
  const cachedMatched = cachedAgents ? matchAgentTerminal(cachedAgents, agent) : null;
  const cachedLiveAddress = cachedMatched?.state.state === "live" ? cachedMatched.address : null;
  const cachedIsT3 = consoleHelpers.isT3CodeTerminal(cachedMatched);

  const waitingLine = (cls?: string) => (
    <div className={cx("flex min-w-0 items-start gap-2", cls)}>
      <span className="mt-1.5 inline-block size-1.5 shrink-0 rounded-full bg-warning" aria-hidden="true" />
      <p className="min-w-0 break-words text-label text-foreground">
        <span className="font-semibold">{t("需要你处理：", "Needs you: ")}</span>
        {words.reason}
        <span className="text-muted-foreground"> · {words.action}</span>
      </p>
    </div>
  );

  return (
    <Drawer
      width="max-w-6xl"
      onClose={onClose}
      actions={
        <div className="flex items-center gap-1.5">
          {cachedLiveAddress && (
            <a
              href={hashFor({ view: "terminal", detail: cachedLiveAddress })}
              title={cachedIsT3 ? t("独立全屏打开对话", "Open standalone chat") : t("独立全屏打开终端", "Open standalone terminal")}
              className={cx(BTN_SUBTLE, FOCUS_RING)}
            >
              {cachedIsT3 ? <MessageSquare size={12} /> : <ExternalLink size={12} />}
              <span className="hidden sm:inline">{cachedIsT3 ? t("打开对话 ↗", "Open Chat ↗") : t("独立终端", "Terminal")}</span>
            </a>
          )}
          <Button
            onClick={() => onOpenTimeline(sessionId)}
            title={t("打开事件时间线", "Open the event timeline")}
            className="shrink-0"
          >
            <span className="hidden sm:inline">{t("会话时间线", "Session timeline")}</span>
            <span className="sm:hidden">{t("时间线", "Timeline")}</span>
            <ArrowRight size={12} />
          </Button>
        </div>
      }
      header={
        <div className="flex min-w-0 flex-1 flex-col gap-1.5">
          <div className={cx(DRAWER_ROW, "min-w-0 gap-2")}>
            <h2
              className="min-w-0 flex-1 truncate text-title-sm font-semibold text-foreground"
              title={[shownName, agent.label].filter(Boolean).join("\n")}
            >
              {name ?? agent.label ?? (agent.agent_id || sessionId)}
            </h2>
          </div>
          <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
            {name && agent.label && (
              <span className="min-w-0 max-w-full truncate text-caption text-muted-foreground" title={agent.label}>
                {agent.label}
              </span>
            )}
            <StatusPill words={words} pulse={agent.status?.kind === "working"} title={statusTitle} />
            <RoleBadge role={agent.role} />
            <CopyIds agentId={agent.agent_id} sessionId={sessionId} />
            {agent.attention && (
              <span
                className="text-caption font-medium text-warning"
                title={t("已列入总览的待处理事项", "Listed under Action required on Overview")}
              >
                {t("需要关注", "Needs attention")}
              </span>
            )}
          </div>
        </div>
      }
    >
      <div className="min-h-0 flex-1 overflow-y-auto bg-app-shell">
        <AgentSummary agent={agent} held={held} commands={commands.data} />
        {agent.role === "worker" && operatorCanMutate && (
          <WorkerMoves
            sessionId={sessionId}
            to={shownName}
            status={agent.status}
            deliveredTask={agent.delivered_task}
            onOpenTimeline={onOpenTimeline}
          />
        )}
        <div className="grid grid-cols-1 gap-3 p-3 sm:p-4 xl:grid-cols-[minmax(0,1.2fr)_minmax(0,1fr)]">
          <div className="flex min-w-0 flex-col gap-3">
            {inputMode.kind === "fallback" ? (
              <section
                ref={replyRef}
                data-agent-reply="true"
                aria-label={t("回复 / 给 Agent 发指令", "Reply / message the agent")}
                className={cx("rounded-card bg-surface px-3 py-2.5 shadow-card", waiting && "ring-2 ring-warning/40")}
              >
                {waiting ? (
                  waitingLine("mb-2")
                ) : (
                  <h3 className="mb-1.5 text-caption font-medium text-muted-foreground">
                    {t("回复 / 给 Agent 发指令", "Reply / message the agent")}
                  </h3>
                )}
                <InputBox
                  sessionId={sessionId}
                  to={shownName}
                  closed={closed}
                  commands={commands.data}
                  autoFocus={focusReply}
                />
              </section>
            ) : (
              waiting && (
                <section
                  ref={replyRef}
                  role="status"
                  className="rounded-card bg-surface px-3 py-2.5 shadow-card ring-2 ring-warning/40"
                >
                  {waitingLine()}
                  <p className="mt-1 pl-3.5 text-caption text-muted-foreground">
                    {t("请直接在下方实时终端输入回复", "Type your reply in the live terminal below")}
                  </p>
                </section>
              )
            )}
            <AgentScreen
              sessionId={sessionId}
              agent={agent}
              role={tokenRole}
              keysTo={closed === null ? shownName : null}
              view={screenView}
              onView={setScreenView}
              judged={{
                text: shown.judgement?.evidence?.screen_tail ?? null,
                judged: shown.judgement !== null,
                seq: shown.seq,
                at: shown.at,
              }}
              focusTerminal={focusReply}
              onInputMode={setInputMode}
            />
            <RecentTools session={tail.data} error={tail.error} />
          </div>
          <div className="flex min-w-0 flex-col gap-3">
            <JevPanel
              judgement={shown.judgement}
              at={shown.at}
              seq={shown.seq}
              pinned={pinned !== null}
              onBackToLatest={backToLatest}
            />
            <JudgementHistory
              records={judgements.data}
              error={judgements.error}
              selectedSeq={pinned ? pinnedSeq : null}
              onSelect={(seq) => {
                const next = pinnedSeq === seq ? null : seq;
                setPinnedSeq(next);
                setScreenView(next === null ? "live" : "judged");
              }}
            />
            <CommandList records={commands.data} error={commands.error} />
          </div>
        </div>
      </div>
    </Drawer>
  );
}

type Move = "restart" | "reassign";
const MOVE_WORDS: Record<Move, Record<Locale, { button: string; hint: string; done: string }>> = {
  restart: {
    zh: { button: "重启", hint: "停止当前执行（保留已完成的工作），在同一工作区继续同一会话。", done: "已重启" },
    en: { button: "Restart", hint: "Stop its running execution (its work is kept) and resume the same session on the same workspace.", done: "Restarted" },
  },
  reassign: {
    zh: { button: "改派", hint: "取消它的任务，交给一个从它的工作继续的新 Worker。", done: "已改派为" },
    en: { button: "Reassign", hint: "Cancel its task and give it to a fresh worker that starts from this worker's work.", done: "Reassigned as" },
  },
};

function WorkerMoves(p: {
  sessionId: string;
  to: string;
  status: AgentStatus | null;
  deliveredTask: DeliveredTask | null;
  onOpenTimeline: (s: string) => void;
}) {
  const { locale, t } = useLocale();
  const words = (m: Move) => MOVE_WORDS[m][locale];
  const moves = agentStatus.cardMoves(p.status, p.deliveredTask, locale);
  const reasonId = useId();
  const [chosen, setAsking] = useState<Move | null>(null);
  const asking = chosen !== null && (moves.offered as readonly Move[]).includes(chosen) ? chosen : null;
  const [reason, setReason] = useState("");
  const [sending, setSending] = useState(false);
  const keyRef = useRef<string | null>(null);
  const [last, setLast] = useState<
    { ok: true; move: Move; task: number; session_id: string } | { ok: false; text: string } | null
  >(null);

  const send = (move: Move) => {
    if (sending) return;
    const key = (keyRef.current ??= newKey());
    setSending(true);
    void postTaskMove(p.sessionId, move, { reason: reason.trim(), key }).then((reply) => {
      const answer = moveAnswer(reply.status, reply.body);
      setSending(false);
      if (answer.ok) {
        keyRef.current = null;
        setLast({ ok: true, move, task: answer.task, session_id: answer.session_id });
        setAsking(null);
        setReason("");
      } else {
        if (!keepsKey(reply.status)) keyRef.current = null;
        setLast({ ok: false, text: agentStatus.moveRefusalWords(reply.status, reply.body, locale) });
      }
    });
  };

  if (moves.offered.length === 0 && last === null) return null;
  return (
    <div className="flex flex-col gap-2 border-b border-surface-border bg-page-canvas px-4 py-2 sm:px-5">
      <div className="flex flex-wrap items-center gap-2 text-caption">
        {moves.why !== null && <span className="text-faint-foreground">{moves.why}</span>}
        {moves.offered.length > 0 && <span className="text-faint-foreground">{t("人工接管", "Intervention")}</span>}
        {moves.offered.map((move) => (
          <Button
            key={move}
            onClick={() => {
              keyRef.current = null;
              setAsking(asking === move ? null : move);
              setLast(null);
            }}
            title={words(move).hint}
            className={asking === move ? "text-foreground" : undefined}
          >
            {words(move).button}
          </Button>
        ))}
        {last?.ok === true && (
          <span className="text-muted-foreground">
            {words(last.move).done} {t("任务", "task")} #{last.task}
            {last.session_id !== p.sessionId && (
              <>
                {" · "}
                <button
                  type="button"
                  className="underline decoration-dotted hover:text-foreground"
                  onClick={() => p.onOpenTimeline(last.session_id)}
                >
                  {last.session_id}
                </button>
              </>
            )}
          </span>
        )}
        {last?.ok === false && <span className="text-destructive">{last.text}</span>}
      </div>
      {asking && (
        <form
          className="flex flex-wrap items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            send(asking);
          }}
        >
          <label htmlFor={reasonId} className="text-caption text-muted-foreground">
            {t(`为什么要${words(asking).button} ${p.to}？`, `Why ${asking} ${p.to}?`)}
          </label>
          <input
            id={reasonId}
            value={reason}
            maxLength={2000}
            autoFocus
            onChange={(e) => {
              keyRef.current = null;
              setReason(e.target.value);
            }}
            placeholder={t("原因（会一并记录）", "The reason, recorded with it")}
            className={cx("h-7 min-w-0 flex-1 rounded-control bg-surface px-2 text-caption text-foreground shadow-hairline", FOCUS_RING)}
          />
          <button
            type="submit"
            disabled={sending || !reason.trim()}
            className={cx(BTN_SUBTLE, "text-foreground disabled:opacity-60")}
          >
            {sending ? t("发送中…", "Sending…") : words(asking).button}
          </button>
          <Button
            onClick={() => {
              keyRef.current = null;
              setAsking(null);
            }}
          >
            {t("取消", "Cancel")}
          </Button>
        </form>
      )}
    </div>
  );
}

function RecentTools({ session, error }: { session: SessionDetail | null; error: string | null }) {
  const { locale, t } = useLocale();
  const now = Date.now();
  const rows = session ? recentToolRows(session.timeline, now, TOOL_ROWS) : [];
  return (
    <Card>
      <CardHeader title={t("最近工具调用", "Latest tool calls")} />
      {rows.length === 0 ? (
        <p className="px-4 py-3 text-caption text-faint-foreground">
          {error
            ? t("这次没能读到它的会话，稍后重试", "Its session could not be read this time; retrying shortly")
            : session
              ? t("最近没有工具调用", "No recent tool calls")
              : t("加载中…", "Loading…")}
        </p>
      ) : (
        <ol className="px-2 pb-2">
          {rows.map(({ span, run }) => (
            <li
              key={span.id}
              className="flex items-center gap-2 rounded-md px-2 py-1 text-caption"
              title={span.summary ? `${span.label} · ${span.summary}` : span.label}
            >
              <span className="tnum w-16 shrink-0 text-faint-foreground">{clockTime(span.start)}</span>
              <span className="min-w-0 truncate font-mono text-foreground/85">{rowText(span, undefined, locale)}</span>
              {run.length > 1 && <span className="tnum shrink-0 font-medium text-muted-foreground">×{run.length}</span>}
              {span.failed && (
                <span className="flex min-w-0 shrink items-center gap-1 text-muted-foreground">
                  <AlertTriangle size={11} className="shrink-0 text-destructive" aria-label={t("失败", "Failed")} />
                  <span className="truncate">{span.outcome}</span>
                </span>
              )}
              <span className="tnum ml-auto shrink-0 pl-2 text-faint-foreground">
                {span.state === "open"
                  ? `${t("运行中", "running")} · ${formatDuration(now - span.start)}`
                  : span.state === "orphan"
                    ? t("无开始", "no start")
                    : formatDuration(runEnd(run, now) - span.start)}
              </span>
            </li>
          ))}
        </ol>
      )}
    </Card>
  );
}

function AgentSummary(p: {
  agent: FleetAgent;
  held: HeldTask | null;
  commands: CommandRecord[] | null;
}) {
  const { agent, held, commands } = p;
  const { locale, t } = useLocale();
  const shown = agentPage.summaryTask(agent, held);
  const line = shown && "task" in shown ? shown.task : null;
  const now = doingNow(agent, locale);
  const statusAt = agentStatus.statusSince(agent.status);
  const since = agentPage.forHowLong(statusAt, Date.now(), locale);
  const words = agentStatus.statusWords(agent.status, locale);
  const activity = agent.activity;
  const at = agent.task && commands ? inputAt(agent.task, commands) : null;
  const leads = !agent.task || !commands || inputLeads(agent.role, at, Date.now());
  const remote = agent.remote;
  const engineModel = remote ? [remote.engine, remote.model].filter(Boolean).join("/") : "";
  const taskRef =
    remote && remote.task_id !== null
      ? `${remote.mission_id !== null ? `M${remote.mission_id} · ` : ""}T${remote.task_id}`
      : null;

  const facts: [string, ReactNode, boolean?][] = [
    [t("最近事件", "Last event"), <Ago ms={activity.last_event_at_ms} />],
    [t("进入当前状态", "In state since"), <Ago ms={statusAt} />],
    [t("引擎 · 执行", "Engine · execution"), [agent.engine, agent.execution_id].filter(Boolean).join(" · ") || "—", true],
    [t("开始", "Started"), clockTime(agent.started_at_ms)],
    [t("结束", "Ended"), agent.ended_at_ms ? clockTime(agent.ended_at_ms) : agent.live ? t("运行中", "running") : "—"],
    [
      t("事件 · 工具 · 执行", "Events · tools · execs"),
      <span className="tnum">
        {activity.event_count ?? "—"} · {activity.tool_calls ?? "—"} · {activity.executions ?? "—"}
      </span>,
    ],
    [t("会话", "Session"), agent.session_id, true],
  ];

  return (
    <div className="border-b border-surface-border bg-page-canvas px-4 py-3 sm:px-5">
      {agent.task && !leads ? (
        <details className="group">
          <summary className="cursor-pointer list-none text-caption text-muted-foreground">
            <span className="font-medium">{t("较早的输入", "Older input")}</span>
            {" · "}
            {at !== null ? relativeTime(at, locale) : t("早于最近的指令", "before the latest commands")}
            <span className="mt-0.5 line-clamp-1 text-faint-foreground group-open:hidden">
              {agent.task.split("\n")[0]}
            </span>
          </summary>
          <p className="mt-1 whitespace-pre-wrap text-caption text-foreground">{agent.task}</p>
        </details>
      ) : agent.task ? (
        <details className="group">
          <summary className="cursor-pointer list-none text-label text-foreground">
            <span className="line-clamp-2 whitespace-pre-wrap group-open:line-clamp-none">{agent.task}</span>
          </summary>
        </details>
      ) : line ? (
        <p className="line-clamp-2 text-label text-foreground">{line}</p>
      ) : (
        <p className="text-label text-faint-foreground">{t("暂无任务记录", "No task recorded")}</p>
      )}
      <p className="mt-3 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-label">
        <span className="inline-flex min-w-0 items-center gap-1.5 text-foreground" title={now.label}>
          <DoingIcon now={now} size={12} />
          <span className="truncate">{doingWords(agent, null, locale)}</span>
        </span>
        {since && (
          <span className="tnum text-muted-foreground" title={statusAt ? new Date(statusAt).toLocaleString() : undefined}>
            {since}
          </span>
        )}
      </p>
      <p className="mt-1 line-clamp-3 text-caption text-muted-foreground">
        {words.label} · {words.reason} · <span className="font-medium text-foreground">{words.action}</span>
      </p>
      {remote && (
        <div className="mt-2 rounded-control border border-surface-border bg-surface px-3 py-2">
          <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-caption">
            <span className="font-medium text-foreground">
              {remote.state === "queued"
                ? t("排队中 · 等待节点分配", "Queued · waiting for a node")
                : t("远端运行中", "Running on a node")}
            </span>
            {remote.node && <span className="truncate font-mono text-muted-foreground">{remote.node}</span>}
            {engineModel && <span className="truncate font-mono text-faint-foreground">{engineModel}</span>}
            {remote.since_ms !== null && <Ago ms={remote.since_ms} />}
          </div>
          {(remote.task_title || taskRef) && (
            <p className="mt-0.5 line-clamp-2 text-caption text-muted-foreground" title={remote.task_title ?? undefined}>
              {taskRef && <span className="mr-1.5 font-mono text-faint-foreground">{taskRef}</span>}
              {remote.task_title}
            </p>
          )}
          {remote.job_id && (
            <p className="mt-0.5 truncate font-mono text-micro text-faint-foreground" title={remote.job_id}>
              {t("远端作业", "remote job")} {remote.job_id}
            </p>
          )}
        </div>
      )}
      <details className="group/facts mt-1.5">
        <summary className="w-fit cursor-pointer list-none text-caption text-faint-foreground hover:text-muted-foreground">
          <span className="group-open/facts:hidden">{t("详情", "Details")}</span>
          <span className="hidden group-open/facts:inline">{t("收起详情", "Hide details")}</span>
        </summary>
        <div className="mt-2 grid grid-cols-2 gap-x-4 gap-y-2 sm:grid-cols-4 lg:grid-cols-8">
          {facts.map(([label, value, mono]) => (
            <Fact key={label} label={label} mono={mono}>
              {value}
            </Fact>
          ))}
        </div>
      </details>
    </div>
  );
}

const formatFactMs = (v: string) => {
  const n = Number(v);
  return Number.isFinite(n) ? formatDuration(n) : v;
};

function JevPanel(p: {
  judgement: Judgement | null;
  at: number | null;
  seq: number | null;
  pinned: boolean;
  onBackToLatest: () => void;
}) {
  const { judgement, at, seq, pinned, onBackToLatest } = p;
  const { locale, t } = useLocale();
  const [opened, setOpened] = useState(false);
  if (!judgement) {
    return (
      <Card>
        <div className="flex items-center gap-2 px-4 py-2.5 text-caption text-faint-foreground">
          <Sparkles size={14} className="shrink-0" />
          {t("尚无判断", "Not judged yet")}
        </div>
      </Card>
    );
  }
  const kind = fleet.judgeKind(judgement.judge);
  const allowed = fleet.allowedStates(judgement.ambiguity);
  const ambiguity = fleet.ambiguityText(judgement.ambiguity);
  const question = fleet.ambiguityQuestion(judgement.ambiguity);
  const reason = fleet.reasonText(judgement.reason);
  const unavailable = judgement.reason === "JUDGE_UNAVAILABLE";
  const evidence = judgement.evidence;
  const speaks = agentPage.judgementSpeaks(judgement);

  if (!pinned && !opened) {
    return (
      <Card>
        <button
          type="button"
          aria-expanded={false}
          onClick={() => setOpened(true)}
          title={t("展开完整判断", "Open the full judgement")}
          className={cx("flex w-full items-center gap-2 px-4 py-2.5 text-left text-caption hover:bg-surface-hover", FOCUS_RING)}
        >
          <ChevronRight size={13} className="shrink-0 text-faint-foreground" />
          <Sparkles size={14} className={cx("shrink-0", kind === "jev" ? "text-jev" : "text-muted-foreground")} />
          <span className="shrink-0 font-medium text-foreground">{t("最新判断", "Latest judgement")}</span>
          <span className={cx("min-w-0 flex-1 truncate", speaks ? "text-warning" : "text-muted-foreground")}>
            {agentPage.judgementLine(judgement, fleet.reasonText, locale)}
          </span>
          <Ago ms={at} className="text-faint-foreground" />
        </button>
      </Card>
    );
  }

  return (
    <Card className={cx(pinned && "ring-1 ring-jev/40")}>
      <CardHeader
        icon={<Sparkles size={14} className={kind === "jev" ? "text-jev" : undefined} />}
        title={pinned ? t(`判断 · seq ${seq ?? "—"}`, `Judgement at seq ${seq ?? "—"}`) : t("最新判断", "Latest judgement")}
        meta={
          <>
            {!pinned ? (
              <button
                type="button"
                aria-expanded={true}
                onClick={() => setOpened(false)}
                className="rounded px-1.5 py-0.5 text-caption font-medium text-muted-foreground hover:bg-surface-hover"
              >
                {t("收起", "Fold")}
              </button>
            ) : (
              <button
                type="button"
                onClick={onBackToLatest}
                className="rounded px-1.5 py-0.5 text-caption font-medium text-jev hover:bg-judge-tint"
              >
                {t("回到最新", "Back to latest")}
              </button>
            )}
            <Ago ms={at} />
          </>
        }
      />
      <div className="space-y-4 p-4">
        <div className="flex flex-wrap items-center gap-2">
          <JudgeBadge judge={judgement.judge} />
          <FleetStateBadge state={judgement.state} />
          <span className="tnum text-caption text-muted-foreground">
            {t(`置信度 ${fleet.percent(judgement.confidence)}`, `${fleet.percent(judgement.confidence)} confidence`)}
          </span>
          {judgement.based_on_seq != null && (
            <span className="tnum ml-auto font-mono text-micro text-faint-foreground">seq {judgement.based_on_seq}</span>
          )}
        </div>
        {judgement.attention && (
          <p className="text-caption text-muted-foreground">
            <span className="font-medium text-foreground">{t("判断建议关注", "The judge asks for attention")}</span>
            {judgement.attention_reason && <> · {fleet.reasonText(judgement.attention_reason)}</>}
          </p>
        )}
        {reason && (
          <div
            className={cx(
              "flex items-start gap-2 rounded-md px-3 py-2 text-caption",
              unavailable ? "bg-warning/10 text-warning ring-1 ring-warning/25 ring-inset" : "bg-muted text-foreground",
            )}
          >
            {unavailable && <CircleAlert size={13} className="mt-px shrink-0" />}
            <span title={judgement.reason ?? undefined}>
              <span className="text-muted-foreground">{t("原因 · ", "Reason · ")}</span>
              {reason}
            </span>
          </div>
        )}
        {judgement.ambiguity && (
          <div>
            <SectionLabel>{t("为何交由模型判断", "Why the model judge was asked")}</SectionLabel>
            <p className="mt-1.5 text-label text-foreground">
              {ambiguity}
              {question && <span className="text-muted-foreground"> — {question}</span>}
            </p>
            {allowed && (
              <div className="mt-2 flex flex-wrap items-center gap-1.5 text-caption">
                <span className="text-muted-foreground">{t("事实允许", "Facts allow")}</span>
                {fleet.FLEET_STATES.map((st) => (
                  <span
                    key={st}
                    className={cx(
                      "inline-flex h-5 items-center gap-1 rounded px-1.5 ring-1 ring-inset",
                      allowed.includes(st)
                        ? "bg-surface-raised text-foreground ring-border-strong"
                        : "text-faint-foreground line-through ring-surface-border",
                    )}
                  >
                    {fleet.stateLabelUpper(st, locale)}
                  </span>
                ))}
              </div>
            )}
          </div>
        )}
        {judgement.probabilities && (
          <div>
            <SectionLabel
              trailing={
                judgement.latency_ms != null && (
                  <span className="tnum text-micro text-faint-foreground">{formatDuration(judgement.latency_ms)}</span>
                )
              }
            >
              {t("判断置信度分布", "Confidence distribution")}
            </SectionLabel>
            <ul className="mt-2 space-y-1.5">
              {fleet.FLEET_STATES.map((st) => {
                const p = judgement.probabilities?.[st] ?? 0;
                const ruledOut = allowed != null && !allowed.includes(st);
                const isFinal = st === judgement.state;
                const isRules = st === judgement.rules_state;
                return (
                  <li
                    key={st}
                    className={cx(
                      "grid grid-cols-[6.5rem_minmax(0,1fr)_2.75rem_6rem] items-center gap-2 text-caption",
                      ruledOut && "opacity-55",
                    )}
                  >
                    <span className="flex items-center gap-1.5">
                      <FleetStateDot state={st} size="sm" />
                      <span className={isFinal ? "font-medium text-foreground" : "text-muted-foreground"}>
                        {fleet.stateLabelUpper(st, locale)}
                      </span>
                    </span>
                    <ProgressBar
                      pct={p * 100}
                      trackClass={cx("h-2 rounded-sm", ruledOut ? "bg-hatch" : "bg-muted")}
                      fillClass={cx(
                        "rounded-sm",
                        isFinal ? (kind === "jev" ? "bg-jev" : "bg-foreground/70") : "bg-muted-foreground/45",
                      )}
                    />
                    <span className={cx("tnum text-right", isFinal ? "text-foreground" : "text-muted-foreground")}>
                      {fleet.percent(p)}
                    </span>
                    <span className="flex gap-1 text-micro">
                      {isFinal && <span className="rounded bg-judge-tint px-1 text-jev">{t("最终", "final")}</span>}
                      {isRules && <span className="rounded bg-muted px-1 text-muted-foreground">{t("规则", "rules")}</span>}
                      {ruledOut && <span className="text-faint-foreground">{t("已排除", "ruled out")}</span>}
                    </span>
                  </li>
                );
              })}
            </ul>
          </div>
        )}
        {(judgement.rules_state || judgement.needs_human != null) && (
          <div className="grid grid-cols-2 gap-x-4 gap-y-3 sm:grid-cols-[minmax(0,1.3fr)_minmax(0,1fr)_minmax(0,1fr)]">
            <div className="col-span-2 min-w-0 sm:col-span-1">
              <div className="text-caption text-muted-foreground">{t("规则 → 最终", "Rules → final")}</div>
              <div className="mt-1 flex flex-wrap items-center gap-1.5">
                {judgement.rules_state ? (
                  <>
                    <FleetStateBadge state={judgement.rules_state} />
                    <ArrowRight size={12} className="text-faint-foreground" />
                    <FleetStateBadge state={judgement.state} />
                    <span
                      className={cx(
                        "text-caption",
                        judgement.rules_state === judgement.state ? "text-muted-foreground" : "font-medium text-warning",
                      )}
                    >
                      {judgement.rules_state === judgement.state
                        ? t("一致", "agree")
                        : unavailable
                          ? t("沿用规则", "rules stood")
                          : t("模型改判", "Model overrode")}
                    </span>
                  </>
                ) : (
                  <span className="text-caption text-faint-foreground">—</span>
                )}
              </div>
            </div>
            <Meter label={t("需要人工", "Needs human")} value={judgement.needs_human} />
          </div>
        )}
        {evidence && (evidence.facts.length > 0 || evidence.task) && (
          <div className="space-y-2">
            <SectionLabel
              trailing={
                judgement.fingerprint && (
                  <span className="font-mono text-micro text-faint-foreground">{judgement.fingerprint}</span>
                )
              }
            >
              {t("判断依据", "Judge evidence")}
            </SectionLabel>
            {evidence.facts.length > 0 && (
              <div className="grid grid-cols-2 gap-x-4 gap-y-1.5 rounded-md bg-surface-raised/60 px-3 py-2 sm:grid-cols-3">
                {evidence.facts.map(([k, v]) => (
                  <Fact key={k} label={k} mono>
                    <span title={v}>{k.endsWith("_ms") ? formatFactMs(v) : v}</span>
                  </Fact>
                ))}
              </div>
            )}
            {evidence.task && (
              <div className="rounded-md border border-surface-border px-3 py-2">
                <div className="text-micro text-faint-foreground">{t("任务", "task")}</div>
                <p className="mt-0.5 line-clamp-4 whitespace-pre-wrap text-caption text-foreground">{evidence.task}</p>
              </div>
            )}
          </div>
        )}
      </div>
    </Card>
  );
}

export interface StreamScopeState {
  scopeKey: string;
  attach: AttachConnectionState;
  attachmentId: number;
}
export const makeInitialStreamScope = (scopeKey: string, attachmentId = 1): StreamScopeState => ({
  scopeKey,
  attach: IDLE_ATTACH_STATE,
  attachmentId,
});
export const syncStreamScope = (curr: StreamScopeState, scopeKey: string): StreamScopeState =>
  curr.scopeKey === scopeKey ? curr : makeInitialStreamScope(scopeKey, curr.attachmentId + 1);
export function retryStreamScope(curr: StreamScopeState, scopeKey: string): StreamScopeState {
  const base = syncStreamScope(curr, scopeKey);
  return {
    scopeKey,
    attach: { kind: "connecting", reason: "connecting", canRetry: false, attempt: 1, maxAttempts: base.attach.maxAttempts },
    attachmentId: base.attachmentId + 1,
  };
}
export function applyScopedAttachUpdate(
  curr: StreamScopeState,
  callbackAttachmentId: number,
  callbackScope: string,
  next: AttachConnectionState | ((prev: AttachConnectionState) => AttachConnectionState),
): StreamScopeState {
  if (curr.attachmentId !== callbackAttachmentId || curr.scopeKey !== callbackScope) return curr;
  return { ...curr, attach: typeof next === "function" ? next(curr.attach) : next };
}

function AgentScreen(p: {
  sessionId: string;
  agent: FleetAgent;
  role: SessionRole;
  keysTo: string | null;
  view: ScreenView;
  onView: (v: ScreenView) => void;
  judged: { text: string | null; judged: boolean; seq: number | null; at: number | null };
  focusTerminal: boolean;
  onInputMode: (mode: TerminalInputMode) => void;
}) {
  const { sessionId, agent, role, keysTo, view, onView, judged, focusTerminal, onInputMode } = p;
  const { locale, t } = useLocale();
  const terminalControllerRef = useRef<TerminalInputWriter | null>(null);
  const [intervalMs, setIntervalMs] = useState(3_000);
  const pane = useStorePoll(`session:pane:${sessionId}`, (s) => fleet.fetchAgentPane(sessionId, s), intervalMs, {
    checked: true,
    live: ["fleet", "overview"],
  });
  const terminals = useGlobalAgentsPoll(`agent-terminals:${sessionId}`);
  const matchedTerminal = terminals.data
    ? matchAgentTerminal(terminals.data, {
        sessionId,
        agentId: agent.agent_id ?? null,
        executionId: agent.execution_id ?? null,
        remote: agent.remote ?? null,
      })
    : null;
  const liveAddress = matchedTerminal?.state.state === "live" ? matchedTerminal.address : null;
  const isT3Terminal = consoleHelpers.isT3CodeTerminal(matchedTerminal);
  const operatorCanMutate = role.kind === "operator";
  const interactiveAttach =
    liveAddress !== null &&
    matchedTerminal !== null &&
    !isT3Terminal &&
    consoleHelpers.shouldUseInteractiveAttach(
      operatorCanMutate,
      consoleHelpers.isObserveOnlyTerminal(matchedTerminal),
    );

  const t3SelectionEpochRef = useRef(0);
  const [t3RefreshSeq, setT3RefreshSeq] = useState(0);
  const t3Snap = useTerminalSnapshot({
    address: view === "live" && isT3Terminal ? liveAddress : null,
    role,
    serverReadOnlyRefused: false,
    pollMs: consoleHelpers.SNAPSHOT_POLL_MS,
    refreshSeq: t3RefreshSeq,
    selectionEpochRef: t3SelectionEpochRef,
  });
  const t3Projection = useMemo(
    () => (isT3Terminal ? parseT3Projection(t3Snap.activeSnapshot?.t3_json) : null),
    [isT3Terminal, t3Snap.activeSnapshot?.t3_json],
  );
  const handleT3Respond = useCallback(
    async (payload: {
      request_id: string;
      decision?: string;
      feedback?: string;
      answers?: Record<string, T3RespondAnswerValue>;
    }): Promise<string | null> => {
      if (!liveAddress) return t("无效终端地址", "Invalid terminal address");
      const res = await postAgentRespondRequest(liveAddress, payload).catch((err) => ({
        ok: false as const,
        error: { kind: "network" as const, message: err instanceof Error ? err.message : String(err) },
      }));
      if (!res.ok) return res.error.message;
      setT3RefreshSeq((s) => s + 1);
      return null;
    },
    [liveAddress, t],
  );

  const scopeKey = `${sessionId}\0${liveAddress ?? ""}`;
  const [streamView, setStreamView] = useState<StreamScopeState>(() => makeInitialStreamScope(scopeKey));
  const [preferRawPty, setPreferRawPty] = useState(false);
  useEffect(() => {
    setStreamView((current) => syncStreamScope(current, scopeKey));
    setPreferRawPty(false);
  }, [scopeKey]);
  const effectiveStreamView = syncStreamScope(streamView, scopeKey);
  const rawPtyPreferred = streamView.scopeKey === scopeKey && preferRawPty;
  const attachState = effectiveStreamView.attach;
  const activeAttachmentId = effectiveStreamView.attachmentId;
  const updateStreamAttachFor = (
    attId: number,
    sc: string,
    next: AttachConnectionState | ((c: AttachConnectionState) => AttachConnectionState),
  ) => setStreamView((c) => applyScopedAttachUpdate(c, attId, sc, next));

  const data = pane.data;
  const live = view === "live";
  const observedAvailable = live && data?.source === "observed" && data.text.trim().length > 0;
  const showingObserved = observedAvailable && !rawPtyPreferred;
  const mountObserveLayer =
    live && liveAddress !== null && attachState.kind !== "fallback" && !showingObserved && !isT3Terminal;
  const streamLive = mountObserveLayer && attachState.kind === "live";

  const inputMode = consoleHelpers.terminalInputMode({
    closed: keysTo === null,
    liveAddress: showingObserved ? null : liveAddress,
    interactiveAttach,
    attachState: attachState.kind,
  });
  useLayoutEffect(() => onInputMode(inputMode), [inputMode.kind, onInputMode]);
  const layerRef = useRef<HTMLDivElement | null>(null);
  const focusedRef = useRef(false);
  useEffect(() => {
    if (!focusTerminal || focusedRef.current || inputMode.kind !== "interactive") return;
    focusedRef.current = true;
    layerRef.current?.querySelector<HTMLElement>("textarea")?.focus();
  }, [focusTerminal, inputMode.kind]);

  const nextInterval = showingObserved
    ? 3_000
    : streamLive
      ? 30_000
      : agentStatus.paneIntervalMs(data, keysTo !== null);
  useEffect(() => setIntervalMs(nextInterval), [nextInterval]);

  const screen = agentStatus.liveScreen(data, judged);
  const keys = useAgentKeys(sessionId, live && !mountObserveLayer && screen.kind === "live" ? keysTo : null);
  const ids = useId();
  const tabId = (v: ScreenView) => `${ids}-tab-${v}`;
  const panelId = `${ids}-panel`;
  const onTabKey = (e: KeyboardEvent<HTMLDivElement>) => {
    const next: ScreenView | null =
      e.key === "ArrowRight" || e.key === "ArrowLeft"
        ? view === "live"
          ? "judged"
          : "live"
        : e.key === "Home"
          ? "live"
          : e.key === "End"
            ? "judged"
            : null;
    if (!next) return;
    e.preventDefault();
    onView(next);
    document.getElementById(tabId(next))?.focus();
  };
  const tab = (target: ScreenView, label: ReactNode, title?: string) => (
    <button
      type="button"
      role="tab"
      id={tabId(target)}
      aria-selected={view === target}
      aria-controls={panelId}
      tabIndex={view === target ? 0 : -1}
      title={title}
      onClick={() => onView(target)}
      className={cx(
        consoleHelpers.DARK_SEGMENTED_ITEM,
        "shrink-0 font-sans",
        view === target ? consoleHelpers.DARK_SEGMENTED_ACTIVE : consoleHelpers.DARK_SEGMENTED_INACTIVE,
        FOCUS_RING,
      )}
    >
      {label}
    </button>
  );
  const compact = !mountObserveLayer && live && screen.kind === "elsewhere";
  const remoteNode = agent.remote?.node ?? null;
  const toolSuffix = agent.activity.current_tool_summary ? ` (${agent.activity.current_tool_summary})` : "";
  const fallbackActivity = agent.activity.current_tool
    ? t(
        `远端算力节点运行中 · ${agent.activity.current_tool}${toolSuffix}`,
        `Remote compute node active · ${agent.activity.current_tool}${toolSuffix}`,
      )
    : remoteNode
      ? t(
          `远端算力节点 ${remoteNode} 已连通，等待新输出`,
          `Remote compute node ${remoteNode} connected; waiting for output`,
        )
      : t("远端算力节点已连通，等待新输出", "Remote compute node connected; waiting for output");
  const liveTagLabel = (base: string, host?: string | null) =>
    host ? (
      <>
        {base}
        <span className="hidden sm:inline"> · {host}</span>
      </>
    ) : (
      base
    );

  if (live && isT3Terminal && liveAddress !== null && t3Projection !== null) {
    return (
      <Card className="flex h-[30rem] flex-col overflow-hidden">
        <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-3 py-2">
          <div
            role="tablist"
            aria-label={t("屏幕", "Screen")}
            onKeyDown={onTabKey}
            className="inline-flex h-7 items-center rounded-md border border-surface-border bg-inset p-0.5 text-caption"
          >
            <button
              type="button"
              role="tab"
              id={tabId("live")}
              aria-selected={true}
              aria-controls={panelId}
              tabIndex={0}
              onClick={() => onView("live")}
              className={cx("inline-flex h-full items-center rounded-[5px] bg-surface px-2 font-medium text-foreground shadow-hairline", FOCUS_RING)}
            >
              {t("当前对话", "Conversation")}
            </button>
            <button
              type="button"
              role="tab"
              id={tabId("judged")}
              aria-selected={false}
              aria-controls={panelId}
              tabIndex={-1}
              onClick={() => onView("judged")}
              className={cx("inline-flex h-full items-center rounded-[5px] px-2 text-muted-foreground hover:text-foreground", FOCUS_RING)}
            >
              {t("判断时", "As judged")}
            </button>
          </div>
          <a
            href={hashFor({ view: "terminal", detail: liveAddress })}
            title={t("在独立全屏对话中打开", "Open full-screen chat")}
            className={cx(
              BTN_PRIMARY,
              "ml-auto inline-flex h-7 items-center gap-1 rounded-md px-2 text-caption whitespace-nowrap pointer-coarse:min-h-8",
              FOCUS_RING,
            )}
          >
            <MessageSquare size={12} aria-hidden="true" />
            <span>{t("打开对话 ↗", "Open Chat ↗")}</span>
          </a>
        </div>
        <div id={panelId} role="tabpanel" aria-labelledby={tabId("live")} className="relative min-h-0 flex-1 overflow-hidden bg-background">
          <T3TimelineView projection={t3Projection} locale={locale} />
        </div>
        {operatorCanMutate && t3Projection.pending_requests.length > 0 && (
          <T3PendingRequestsBar
            requests={t3Projection.pending_requests}
            locale={locale}
            onRespond={handleT3Respond}
            supportsMultiSelectAnswers={supportsMultiSelectAnswers(t3Projection, matchedTerminal)}
          />
        )}
      </Card>
    );
  }

  return (
    <TerminalPanel
      className={compact ? "h-32" : "h-[30rem]"}
      title={<span className="sr-only">{t("屏幕", "Screen")}</span>}
      tag={liveAddress ?? data?.terminal ?? null}
      colsHint={live ? (matchedTerminal?.cols ?? null) : null}
      tabs={
        <div
          role="tablist"
          aria-label={t("屏幕", "Screen")}
          onKeyDown={onTabKey}
          className={cx(consoleHelpers.DARK_SEGMENTED_SHELL, "shrink-0 font-sans")}
        >
          {tab(
            "live",
            t("当前屏幕", "Current screen"),
            liveAddress ? `herdr ${liveAddress}` : data?.terminal ? `herdr ${data.terminal}` : undefined,
          )}
          {tab(
            "judged",
            <span className="tnum whitespace-nowrap">
              {t("判断时", "As judged")}
              {judged.at ? <span className="hidden sm:inline"> · {relativeTime(judged.at, locale)}</span> : null}
            </span>,
            judged.seq !== null ? `seq ${judged.seq}` : undefined,
          )}
        </div>
      }
      controls={
        live && liveAddress !== null ? (
          <>
            {observedAvailable && (
              <button
                type="button"
                data-toggle-raw-pty=""
                onClick={() => setPreferRawPty((v) => !v)}
                className={consoleHelpers.DARK_BTN}
              >
                {rawPtyPreferred ? t("实时活动", "Live activity") : t("原始 PTY", "Raw PTY")}
              </button>
            )}
            <a
              href={hashFor({ view: "terminal", detail: liveAddress })}
              data-interactive-fullscreen=""
              title={t("在独立全屏终端中打开并直接交互", "Open the full-screen terminal and type directly")}
              className={cx(
                BTN_PRIMARY,
                "rounded-md px-2 font-mono text-[11px] leading-none whitespace-nowrap pointer-coarse:min-h-8",
                consoleHelpers.DARK_TOOLBAR_HEIGHT,
                FOCUS_RING,
              )}
            >
              <SquareTerminal size={12} aria-hidden="true" />
              {t("交互全屏", "Interactive Terminal")}
            </a>
            {attachState.kind === "fallback" && attachState.canRetry && (
              <button
                type="button"
                data-detail-attach-retry=""
                onClick={() => setStreamView((c) => retryStreamScope(c, scopeKey))}
                className={consoleHelpers.DARK_BTN}
              >
                <RefreshCw size={11} aria-hidden="true" />
                {t("重连", "Retry")}
              </button>
            )}
          </>
        ) : live && screen.kind === "elsewhere" ? (
          <>
            <a
              href={remoteNode ? `#/hardware?node=${encodeURIComponent(remoteNode)}` : "#/hardware"}
              className={consoleHelpers.DARK_BTN}
            >
              <ExternalLink size={11} aria-hidden="true" />
              {remoteNode ? t(`${remoteNode} 终端`, `${remoteNode} node`) : t("算力节点", "Compute nodes")}
            </a>
            <a href="#/agents" className={consoleHelpers.DARK_BTN}>
              <SquareTerminal size={11} aria-hidden="true" />
              {t("全部终端", "All terminals")}
            </a>
          </>
        ) : null
      }
      liveLayer={
        mountObserveLayer && liveAddress !== null ? (
          <AgentObserveViewportLayer
            layerRef={layerRef}
            allowIdle
            dataInteractive={interactiveAttach}
            attachKey={`${liveAddress}:${activeAttachmentId}`}
            address={liveAddress}
            attachState={attachState}
            interactive={interactiveAttach}
            readOnly={!operatorCanMutate}
            controllerRef={terminalControllerRef}
            onStateChange={(next) => updateStreamAttachFor(activeAttachmentId, scopeKey, next)}
            onTerminalExited={() =>
              updateStreamAttachFor(activeAttachmentId, scopeKey, (c) =>
                c.kind === "fallback"
                  ? c
                  : { kind: "fallback", reason: "terminal_exited", canRetry: false, attempt: 0, maxAttempts: c.maxAttempts },
              )
            }
          />
        ) : undefined
      }
      footer={
        streamLive && interactiveAttach && operatorCanMutate ? (
          <QuickKeyBar locale={locale} live={streamLive} controllerRef={terminalControllerRef} />
        ) : undefined
      }
      panel={{ id: panelId, labelledBy: tabId(view) }}
      keys={keys ?? undefined}
      text={live ? (screen.kind === "live" || screen.kind === "snapshot" ? screen.text : "") : (judged.text ?? "")}
      placeholder={
        live
          ? mountObserveLayer
            ? t("正在连接实时终端…", "Connecting to live terminal…")
            : pane.error && screen.kind !== "elsewhere"
              ? t("这次没能读到它的屏幕，稍后重试", "Its screen could not be read this time; retrying soon")
              : screen.kind === "live"
                ? t("屏幕为空", "The screen is empty")
                : screen.kind === "elsewhere"
                  ? fallbackActivity
                  : t("连接中…", "Connecting…")
          : judged.judged
            ? t("这次判断没有保存屏幕", "No screen was kept with this judgement")
            : t("尚无判断", "Not judged yet")
      }
      status={
        !live ? null : streamLive ? (
          <LiveBadge live label={liveTagLabel(t("屏幕实时", "Screen live"), matchedTerminal?.machine)} />
        ) : mountObserveLayer ? (
          <LiveBadge
            live={false}
            known={false}
            label={attachState.kind === "reconnecting" ? t("重连中…", "Reconnecting…") : t("连接实时屏…", "Connecting live…")}
          />
        ) : showingObserved ? (
          <LiveBadge live label={liveTagLabel(t("实时活动", "Live activity"), matchedTerminal?.machine ?? remoteNode)} />
        ) : screen.kind === "snapshot" ? (
          <span
            className={cx(
              "inline-flex items-center gap-1.5 rounded-md bg-white/[0.04] px-2 font-mono text-[11px]",
              "leading-none text-muted-foreground ring-1 ring-inset ring-white/[0.12]",
              consoleHelpers.DARK_TOOLBAR_HEIGHT,
            )}
            title={t(
              "这台主机读不到它的实时屏幕；这是最近一次判断保存的屏幕",
              "This host cannot read its live screen; this is the screen the latest judgement kept",
            )}
          >
            <span aria-hidden="true" className="inline-block size-1.5 rounded-full bg-info" />
            <span className="tnum whitespace-nowrap">
              {t("判断时截取", "Kept when judged")}
              {screen.at ? <span className="hidden sm:inline"> · {relativeTime(screen.at, locale)}</span> : null}
            </span>
          </span>
        ) : (
          <>
            {screen.kind === "live" && data?.captured_at_ms ? (
              <span
                className={cx(
                  "tnum inline-flex items-center font-mono text-[11px] leading-none text-faint-foreground",
                  consoleHelpers.DARK_TOOLBAR_HEIGHT,
                )}
              >
                {relativeTime(freshAt(data.captured_at_ms, pane.checkedAt), locale)}
              </span>
            ) : null}
            <LiveBadge
              live={screen.kind === "live"}
              known={screen.kind !== "connecting"}
              label={
                screen.kind === "connecting"
                  ? undefined
                  : screen.kind === "live"
                    ? t("屏幕实时", "Screen live")
                    : t("等待输出", "Waiting for output")
              }
            />
          </>
        )
      }
    />
  );
}

function FoldListCard(p: {
  icon: ReactNode;
  title: string;
  count: number | null;
  summary: ReactNode;
  error: string | null;
  errorText: string;
  emptyTitle: string;
  open: boolean;
  onToggle: () => void;
  listClassName: string;
  children: ReactNode;
}) {
  const { t } = useLocale();
  return (
    <Card className="flex flex-col overflow-hidden">
      <button
        type="button"
        aria-expanded={p.open}
        onClick={p.onToggle}
        className={cx(
          "flex min-h-10 w-full items-center gap-2 px-4 py-2.5 text-left text-caption hover:bg-surface-hover",
          p.open && "border-b border-surface-border",
          FOCUS_RING,
        )}
      >
        <ChevronRight
          size={13}
          className={cx(
            "shrink-0 text-faint-foreground transition-transform motion-reduce:transition-none",
            p.open && "rotate-90",
          )}
        />
        <span className="flex shrink-0 text-faint-foreground">{p.icon}</span>
        <span className="shrink-0 text-label font-medium text-foreground">{p.title}</span>
        {p.count !== null && <span className="tnum shrink-0 text-faint-foreground">{p.count}</span>}
        <span className="min-w-0 flex-1 truncate text-right text-muted-foreground">
          {p.count === null ? (p.error ? t("加载失败", "Could not load") : t("加载中…", "Loading…")) : p.summary}
        </span>
      </button>
      {p.open &&
        (p.count === null ? (
          <p className="px-4 py-3 text-caption text-faint-foreground">
            {p.error ? p.errorText : t("加载中…", "Loading…")}
          </p>
        ) : p.count === 0 ? (
          <EmptyState title={p.emptyTitle} />
        ) : (
          <ul className={cx("divide-y divide-surface-border overflow-y-auto", p.listClassName)}>{p.children}</ul>
        ))}
    </Card>
  );
}

function JudgementHistory(p: {
  records: JudgementRecord[] | null;
  error: string | null;
  selectedSeq: number | null;
  onSelect: (seq: number) => void;
}) {
  const { records, error, selectedSeq, onSelect } = p;
  const { locale, t } = useLocale();
  const [open, setOpen] = useState(false);
  const runs = records ? agentPage.judgementRuns(records) : [];
  const clock = (ms: number | null) => agentPage.historyClock(ms, Date.now(), clockTime);
  const renderRow = (record: JudgementRecord, key: string) => {
    const o = record.observation;
    const seq = record.session_seq;
    return (
      <li key={key}>
        <button
          type="button"
          disabled={seq == null}
          onClick={() => seq != null && onSelect(seq)}
          className={cx(
            "grid w-full grid-cols-1 items-center gap-x-2 gap-y-1 px-4 py-2 text-left text-caption transition-colors sm:grid-cols-[5.75rem_4.75rem_6.5rem_2.75rem_minmax(0,1fr)] sm:py-1.5",
            seq != null && seq === selectedSeq ? "bg-judge-tint" : "hover:bg-surface-hover",
          )}
        >
          <span
            className="tnum text-muted-foreground"
            title={record.recorded_at_ms ? new Date(record.recorded_at_ms).toLocaleString() : undefined}
          >
            {clock(record.recorded_at_ms)}
          </span>
          <span><JudgeBadge judge={o.judge} /></span>
          <span className="flex items-center gap-1.5">
            <FleetStateDot state={o.state} size="sm" />
            <span className="text-foreground">{fleet.stateLabelUpper(o.state, locale)}</span>
          </span>
          <span className="tnum text-right text-muted-foreground">{fleet.percent(o.confidence)}</span>
          <span className="min-w-0 truncate text-faint-foreground">
            {[
              o.rules_state != null && o.rules_state !== o.state
                ? `${t("规则", "rules")}: ${fleet.stateLabelUpper(o.rules_state, locale).toLowerCase()}`
                : null,
              fleet.ambiguityText(o.ambiguity),
              fleet.reasonText(o.reason),
            ]
              .filter(Boolean)
              .join(" · ")}
          </span>
        </button>
      </li>
    );
  };

  return (
    <FoldListCard
      icon={<History size={14} />}
      title={t("判断历史", "Judgement history")}
      count={records ? records.length : null}
      summary={runs[0] ? agentPage.runLabel(runs[0], clock, locale) : t("暂无", "None yet")}
      error={error}
      errorText={t("这次没能读到判断记录，稍后重试", "Its judgements could not be read this time; retrying shortly")}
      emptyTitle={t("暂无判断", "No judgements yet")}
      open={open || selectedSeq !== null}
      onToggle={() => setOpen(!(open || selectedSeq !== null))}
      listClassName="max-h-[20rem]"
    >
      {runs.map((run, i) =>
        run.records.length === 1 ? (
          renderRow(run.records[0], `${run.records[0].session_seq ?? "x"}-${i}`)
        ) : (
          <HistoryRun
            key={`${run.records[0].session_seq ?? "x"}-${i}`}
            run={run}
            selectedSeq={selectedSeq}
            clock={clock}
            renderRow={renderRow}
          />
        ),
      )}
    </FoldListCard>
  );
}

function HistoryRun(p: {
  run: JudgementRun<JudgementRecord>;
  selectedSeq: number | null;
  clock: (ms: number | null) => string;
  renderRow: (record: JudgementRecord, key: string) => ReactNode;
}) {
  const { locale, t } = useLocale();
  const holds = p.run.records.some((r) => r.session_seq != null && r.session_seq === p.selectedSeq);
  const [open, setOpen] = useState(false);
  const shown = open || holds;
  return (
    <li>
      <button
        type="button"
        aria-expanded={shown}
        onClick={() => setOpen(!shown)}
        className={cx("flex w-full items-center gap-2 px-4 py-1.5 text-left text-caption hover:bg-surface-hover", FOCUS_RING)}
      >
        <FleetStateDot state={p.run.records[0].observation.state} size="sm" />
        <span className="tnum min-w-0 flex-1 truncate text-foreground">
          {agentPage.runLabel(p.run, p.clock, locale)}
        </span>
        <span className="shrink-0 text-faint-foreground">{shown ? t("收起", "fold") : t("展开", "open")}</span>
      </button>
      {shown && (
        <ul className="divide-y divide-surface-border bg-surface-raised/40">
          {p.run.records.map((r, i) => p.renderRow(r, `${r.session_seq ?? "x"}-${i}`))}
        </ul>
      )}
    </li>
  );
}

function CommandList({ records, error }: { records: CommandRecord[] | null; error: string | null }) {
  const { locale, t } = useLocale();
  const [shown, setShown] = useState(false);
  const [open, toggleOpen] = useToggleSet();
  const runs = records ? foldCommands(records) : [];
  const keyOf = (r: CommandRecord, i: number) => String(r.command_id ?? `i${i}`);
  const newest = records?.[0] ?? null;

  const renderItem = (record: CommandRecord, key: string) => {
    const gist = commandSummary(record.action, record.text);
    const line = messageLine(record);
    return (
      <li key={key} className="px-4 py-2">
        <div className="flex flex-wrap items-center gap-2 text-caption">
          <span
            className="tnum text-muted-foreground"
            title={record.created_at_ms ? new Date(record.created_at_ms).toLocaleString() : undefined}
          >
            {clockTime(record.created_at_ms)}
          </span>
          <PrincipalBadge principal={record.principal} />
          <span className="font-mono text-foreground">{record.action}</span>
          {record.succeeded === true ? (
            <span className="text-success">{t("成功", "ok")}</span>
          ) : record.succeeded === false ? (
            <span className="text-destructive">{t("失败", "failed")}</span>
          ) : record.waiting ? (
            <span className="text-warning" title={busyAgentHint(locale)}>{t("排队中", "queued")}</span>
          ) : (
            <span className="text-muted-foreground">{record.state ?? t("待处理", "pending")}</span>
          )}
          {line && (
            <span
              className={record.message?.not_taken ? "text-warning" : "text-faint-foreground"}
              title={t(
                "这条消息的去向：已输入、已接收、已回复，或 Agent 的确认/拒绝",
                "Where its message went: typed, taken, answered, or the agent's own done/declined",
              )}
            >
              {line}
            </span>
          )}
          {record.created_at_ms != null && record.finished_at_ms != null && (
            <span className="tnum text-faint-foreground">
              {formatDuration(record.finished_at_ms - record.created_at_ms)}
            </span>
          )}
          {record.command_id != null && (
            <span className="tnum ml-auto font-mono text-micro text-faint-foreground">#{record.command_id}</span>
          )}
        </div>
        {record.error && <p className="mt-1 text-caption text-destructive">{record.error}</p>}
        {record.text && (
          <details className="group mt-1">
            <summary className="cursor-pointer list-none text-caption text-muted-foreground">
              <span className="line-clamp-1 group-open:hidden">{gist}</span>
            </summary>
            <p className="whitespace-pre-wrap text-caption text-foreground">{record.text}</p>
          </details>
        )}
      </li>
    );
  };

  return (
    <FoldListCard
      icon={<Send size={14} />}
      title={t("发给它的指令", "Commands sent to it")}
      count={records ? records.length : null}
      summary={
        newest
          ? `${principalWords(newest.principal, locale)} · ${newest.action} · ${clockTime(newest.created_at_ms)}`
          : t("暂无", "None yet")
      }
      error={error}
      errorText={t("这次没能读到指令记录，稍后重试", "Its commands could not be read this time; retrying shortly")}
      emptyTitle={t("暂无指令", "No commands yet")}
      open={shown}
      onToggle={() => setShown(!shown)}
      listClassName="max-h-[22rem]"
    >
      {runs.map((run, index) => {
        const key = keyOf(run.first, index);
        if (run.items.length === 1) return renderItem(run.first, key);
        const opened = open.has(key);
        return (
          <li key={key}>
            <button
              type="button"
              aria-expanded={opened}
              onClick={() => toggleOpen(key)}
              className="flex w-full flex-wrap items-center gap-2 px-4 py-2 text-left text-caption hover:bg-surface-hover"
            >
              <span className="tnum text-muted-foreground">
                {clockTime(run.items.at(-1)?.created_at_ms ?? null)}–{clockTime(run.first.created_at_ms)}
              </span>
              <PrincipalBadge principal={run.first.principal} />
              <span className="font-mono text-foreground">{run.first.action}</span>
              <span className="tnum font-medium text-muted-foreground">×{run.items.length}</span>
              <span className="ml-auto text-faint-foreground">{opened ? t("收起", "fold") : t("展开", "list them")}</span>
            </button>
            {opened && (
              <ul className="divide-y divide-surface-border border-t border-surface-border bg-surface-hover/40">
                {run.items.map((r, at) => renderItem(r, keyOf(r, at)))}
              </ul>
            )}
          </li>
        );
      })}
    </FoldListCard>
  );
}

function useAgentKeys(
  sessionId: string,
  to: string | null,
): { to: string; onKey: (name: KeyName) => void; feedback?: ReactNode } | null {
  const { t } = useLocale();
  const writable = useWritable(sessionId);
  const [last, setLast] = useState<{ ok: boolean; text: string } | null>(null);
  if (!to || writable.state !== "yes") return null;
  const onKey = (name: KeyName) => {
    const label = keyLabel(name);
    setLast({ ok: true, text: `${label}\u2026` });
    void postKey(sessionId, { name, key: newKey() }).then((reply) => {
      const answer = sendAnswer(reply.status, reply.body);
      setLast(
        answer.ok
          ? { ok: true, text: t(`已发送 ${label}`, `${label} sent`) }
          : { ok: false, text: answer.error },
      );
    });
  };
  return {
    to,
    onKey,
    feedback: last ? <span className={last.ok ? "text-muted-foreground" : "text-destructive"}>{last.text}</span> : undefined,
  };
}
