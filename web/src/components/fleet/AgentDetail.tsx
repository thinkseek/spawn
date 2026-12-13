import {
  AlertTriangle,
  ArrowRight,
  Check,
  ChevronRight,
  CircleAlert,
  Copy,
  ExternalLink,
  History,
  RefreshCw,
  Send,
  Sparkles,
  SquareTerminal,
} from "lucide-react";
import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import type { KeyboardEvent, ReactNode } from "react";

import { fetchSessionTail, getServeToken, postKey, postTaskMove } from "../../api";
import { copyText } from "../../clipboard";
import { useStorePoll } from "../../storePoll";
import type { SessionDetail } from "../../api";
import { IDLE_ATTACH_STATE, type AttachConnectionState } from "../../agentAttach";
import type { TerminalInputWriter } from "../../terminalInput";
import { matchAgentTerminal } from "../../agentRoster";
import type { DiscoveredTerminal } from "../../agentRuntime";
import { fetchGlobalAgents, peekGlobalAgents } from "../../agentRuntimeApi";
import { hashFor } from "../../navigation";
import { classifyTokenRole } from "../../token";
import {
  DARK_SEGMENTED_ACTIVE,
  DARK_SEGMENTED_INACTIVE,
  DARK_SEGMENTED_ITEM,
  DARK_SEGMENTED_SHELL,
  DARK_TOOLBAR_BUTTON,
  DARK_TOOLBAR_HEIGHT,
  isObserveOnlyTerminal,
  shouldUseInteractiveAttach,
  terminalInputMode,
  type TerminalInputMode,
} from "../agents/agentConsoleHelpers";
import { AgentObserveViewport } from "../agents/AgentObserveViewport";
import { QuickKeyBar } from "../agents/QuickKeyBar";
import { keepsKey, newKey } from "../../input";
import type {
  CommandRecord,
  DeliveredTask,
  FleetAgent,
  Judgement,
  JudgementRecord,
} from "../../fleet";
import {
  FLEET_STATES,
  allowedStates,
  ambiguityQuestion,
  ambiguityText,
  fetchAgentPane,
  fetchCommands,
  fetchJudgements,
  judgeKind,
  percent,
  reasonText,
  stateLabelUpper,
} from "../../fleet";
import { clockTime, formatDuration, relativeTime } from "../../format";
import { commandSummary, foldCommands, inputAt, inputLeads, principalWords } from "../../commands";
import { messageLine } from "../../messages.ts";
import { doingWords } from "../../home";
import { cardMoves, closedReason, liveScreen, moveRefusalWords, paneIntervalMs, statusSince, statusWords, type AgentStatus } from "../../agentStatus";
import { forHowLong, historyClock, judgementLine, judgementRuns, judgementSpeaks, runLabel, summaryTask } from "../../agentPage";
import type { HeldTask, JudgementRun } from "../../agentPage";
import { recentToolRows, rowText, runEnd } from "../../trace";
import { takeReplyFocus } from "../../replyFocus";
import { freshAt } from "../../validated";
import { LiveBadge, TerminalPanel } from "../Terminal";
import { Ago, Button, Card, CardHeader, DRAWER_ROW, Drawer, EmptyState, FOCUS_RING, cx, tr, useLocale, type Locale } from "../ui";
import {
  StatusPill,
  DoingIcon,
  Fact,
  FleetStateBadge,
  FleetStateDot,
  JudgeBadge,
  Meter,
  RoleBadge,
  SectionLabel,
  doingNow,
} from "./bits";
import { InputBox, busyAgentHint, useWritable } from "./InputBox";
import { moveAnswer, sendAnswer } from "../../input";
import { keyLabel } from "../../keys";
import type { KeyName } from "../../keys";

interface AgentDetailProps {
  agent: FleetAgent;
  /** Its one name (design §4.5, home.ts agentNames); the ids stay beside
   * it to copy. */
  name?: string | null;
  /** The task its name goes by (home.ts `nameTask`): the summary's line
   * when no person's input leads. */
  held?: HeldTask | null;
  onClose: () => void;
  onOpenTimeline: (sessionId: string) => void;
}

/** Slide-over with everything about one agent; its polls stop on close. */
export function AgentDetail({ agent, name = null, held = null, onClose, onOpenTimeline }: AgentDetailProps) {
  const sessionId = agent.session_id;
  // Who the page names, in the header, the keys line and the input box.
  const shownName = name ?? (agent.agent_id || sessionId);
  const judgements = useStorePoll<JudgementRecord[]>(
    `judgements:${sessionId}`,
    (signal) => fetchJudgements(sessionId, signal),
    4_000,
  );
  const commands = useStorePoll<CommandRecord[]>(
    `commands:${sessionId}`,
    (signal) => fetchCommands(sessionId, signal),
    5_000,
  );
  const tail = useStorePoll<SessionDetail>(
    `tail:${sessionId}`,
    (signal) => fetchSessionTail(sessionId, TAIL_EVENTS, signal),
    5_000,
  );
  // A judgement picked from the history; null follows the latest.
  const [pinnedSeq, setPinnedSeq] = useState<number | null>(null);
  // The one screen card's view: the pane now, or the screen a judgement saw.
  const [screenView, setScreenView] = useState<ScreenView>("live");
  const backToLatest = () => {
    setPinnedSeq(null);
    setScreenView("live");
  };
  const pinned =
    pinnedSeq == null
      ? null
      : (judgements.data?.find((entry) => entry.session_seq === pinnedSeq) ??
        null);

  const shown: { judgement: Judgement | null; at: number | null; seq: number | null } =
    pinned
      ? {
          judgement: pinned.observation,
          at: pinned.recorded_at_ms,
          seq: pinned.session_seq,
        }
      : {
          judgement: agent.judgement,
          at: agent.judged_at_ms,
          seq: agent.judgement?.based_on_seq ?? null,
        };

  const { locale } = useLocale();
  // One status pill (agentStatus.ts), its reason and next action in the
  // summary below; the judge's opinion, as the judge's, on its tooltip.
  const words = statusWords(agent.status, locale);
  const statusTitle = `${tr(locale, "Jev 判断", "Jev's judgement")}: ${stateLabelUpper(agent.state, locale)}`;
  const closed = closedReason(agent.watched, agent.status, locale);
  // It waits on its owner (a fact of its records): the reply bar says why.
  const waiting = agent.status?.kind === "needs_owner";
  // Terminal first: with a live interactive terminal the operator types in
  // it; the reply box is the fallback when there is none to type in.
  const [inputMode, setInputMode] = useState<TerminalInputMode>({ kind: "fallback" });
  // Opened to reply ("Open agent" on a Home item asking for one): consume the
  // one-shot focus request on commit (not in a render-phase initializer that
  // React Suspense can discard and retry), then scroll to and focus the box.
  const [focusReply, setFocusReply] = useState(false);
  const replyRef = useRef<HTMLElement | null>(null);
  useEffect(() => {
    if (!takeReplyFocus(sessionId)) return;
    setFocusReply(true);
    replyRef.current?.scrollIntoView({ block: "nearest" });
  }, [sessionId]);

  const cachedAgents = peekGlobalAgents()?.agents ?? null;
  // Match with the full agent (session + agent + execution ids): the live
  // spawn-loop terminal's owner_session is the loop label "spawn", so the
  // execution name / workspace tiers are what connect agent_supervisor to
  // its `spawn-exec_*` herdr terminal.
  const cachedMatched = cachedAgents ? matchAgentTerminal(cachedAgents, agent) : null;
  const cachedLiveAddress =
    cachedMatched && cachedMatched.state.state === "live"
      ? cachedMatched.address
      : null;

  return (
    <Drawer
      width="max-w-6xl"
      onClose={onClose}
      actions={
        <div className="flex items-center gap-1.5">
          {cachedLiveAddress && (
            <a
              href={hashFor({ view: "terminal", detail: cachedLiveAddress })}
              title={tr(locale, "独立全屏打开终端", "Open standalone terminal")}
              className={cx(
                "inline-flex h-7 shrink-0 items-center gap-1 rounded-control bg-surface px-2.5 text-caption font-medium text-muted-foreground shadow-hairline transition-colors hover:bg-surface-hover hover:text-foreground",
                FOCUS_RING,
              )}
            >
              <ExternalLink size={12} />
              <span className="hidden sm:inline">{tr(locale, "独立终端", "Terminal")}</span>
            </a>
          )}
          <Button
            onClick={() => onOpenTimeline(sessionId)}
            title={tr(locale, "打开事件时间线", "Open the event timeline")}
            className="shrink-0"
          >
            <span className="hidden sm:inline">{tr(locale, "会话时间线", "Session timeline")}</span>
            <span className="sm:hidden">{tr(locale, "时间线", "Timeline")}</span>
            <ArrowRight size={12} />
          </Button>
        </div>
      }
      header={
        <div className="flex min-w-0 flex-1 flex-col gap-1.5">
          {/* The title row is the control row's height, so the title, the
              timeline button, esc and Close share one line. */}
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
                title={tr(locale, "已列入总览的待处理事项", "Listed under Action required on Overview")}
              >
                {tr(locale, "需要关注", "Needs attention")}
              </span>
            )}
          </div>
        </div>
      }
    >
      <div className="min-h-0 flex-1 overflow-y-auto bg-app-shell">
        <AgentSummary agent={agent} held={held} commands={commands.data} />
        {agent.role === "worker" && (
          <WorkerMoves
            sessionId={sessionId}
            to={shownName}
            status={agent.status}
            deliveredTask={agent.delivered_task}
            onOpenTimeline={onOpenTimeline}
          />
        )}
        <div className="grid gap-3 p-3 sm:p-4 xl:grid-cols-[minmax(0,1.2fr)_minmax(0,1fr)]">
          <div className="flex min-w-0 flex-col gap-3">
            {/* Reply first, above the fold: the box when there is no live
                terminal to type in; else what it waits on, if it waits. */}
            {inputMode.kind === "fallback" ? (
              <section
                ref={replyRef}
                data-agent-reply="true"
                aria-label={tr(locale, "回复 / 给 Agent 发指令", "Reply / message the agent")}
                className={cx("rounded-card bg-surface px-3 py-2.5 shadow-card", waiting && "ring-2 ring-warning/40")}
              >
                {waiting ? (
                  <WaitingLine words={words} className="mb-2" />
                ) : (
                  <h3 className="mb-1.5 text-caption font-medium text-muted-foreground">
                    {tr(locale, "回复 / 给 Agent 发指令", "Reply / message the agent")}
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
                <section ref={replyRef} role="status" className="rounded-card bg-surface px-3 py-2.5 shadow-card ring-2 ring-warning/40">
                  <WaitingLine words={words} />
                  <p className="mt-1 pl-3.5 text-caption text-muted-foreground">
                    {tr(locale, "请直接在下方实时终端输入回复", "Type your reply in the live terminal below")}
                  </p>
                </section>
              )
            )}
            <AgentScreen
              sessionId={sessionId}
              agent={agent}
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
          {/* The record, folded: one line each until opened. */}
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

/** What a waiting agent waits on, and the next move, in one line. */
function WaitingLine({ words, className }: { words: { reason: string; action: string }; className?: string }) {
  const { locale } = useLocale();
  return (
    <div className={cx("flex min-w-0 items-start gap-2", className)}>
      <span className="mt-1.5 inline-block size-1.5 shrink-0 rounded-full bg-warning" aria-hidden="true" />
      <p className="min-w-0 break-words text-label text-foreground">
        <span className="font-semibold">{tr(locale, "需要你处理：", "Needs you: ")}</span>
        {words.reason}
        <span className="text-muted-foreground"> · {words.action}</span>
      </p>
    </div>
  );
}

type Move = "restart" | "reassign";

const MOVE_WORDS: Record<Move, Record<Locale, { button: string; hint: string; done: string }>> = {
  restart: {
    zh: { button: "重启", hint: "停止当前执行（保留已完成的工作），在同一工作区继续同一会话。", done: "已重启" },
    en: {
      button: "Restart",
      hint: "Stop its running execution (its work is kept) and resume the same session on the same workspace.",
      done: "Restarted",
    },
  },
  reassign: {
    zh: { button: "改派", hint: "取消它的任务，交给一个从它的工作继续的新 Worker。", done: "已改派为" },
    en: {
      button: "Reassign",
      hint: "Cancel its task and give it to a fresh worker that starts from this worker's work.",
      done: "Reassigned as",
    },
  },
};

/** A stalled worker's two ways back, each asking for a reason: Restart (a
 * fresh execution of its own session, its work kept) and Reassign (its task
 * to a fresh worker on its branch), offered by its status and its task
 * (agentStatus.ts `cardMoves`): with no task in progress, or no Bridge to
 * carry them out, the card says why in plain words instead. Either answers
 * with the task and the worker that now carry the work, or why not, in
 * plain words (`moveRefusalWords`), never the server's raw text. */
function WorkerMoves({
  sessionId,
  to,
  status,
  deliveredTask,
  onOpenTimeline,
}: {
  sessionId: string;
  to: string;
  status: AgentStatus | null;
  deliveredTask: DeliveredTask | null;
  onOpenTimeline: (sessionId: string) => void;
}) {
  const { locale } = useLocale();
  const words = (move: Move) => MOVE_WORDS[move][locale];
  const moves = cardMoves(status, deliveredTask, locale);
  const reasonId = useId();
  const [chosen, setAsking] = useState<Move | null>(null);
  // A form open for a move the card no longer offers (its task moved, its
  // mission closed, its Bridge went away) closes: nothing is sent for it.
  const asking = chosen !== null && (moves.offered as readonly Move[]).includes(chosen) ? chosen : null;
  const [reason, setReason] = useState("");
  const [sending, setSending] = useState(false);
  const keyRef = useRef<string | null>(null);
  const [last, setLast] = useState<
    { ok: true; move: Move; task: number; session_id: string } | { ok: false; text: string } | null
  >(null);
  const send = (move: Move) => {
    if (sending) return;
    const key = keyRef.current ?? newKey();
    keyRef.current = key;
    setSending(true);
    void postTaskMove(sessionId, move, { reason: reason.trim(), key }).then((reply) => {
      const answer = moveAnswer(reply.status, reply.body);
      setSending(false);
      if (answer.ok) {
        keyRef.current = null;
        setLast({ ok: true, move, task: answer.task, session_id: answer.session_id });
        setAsking(null);
        setReason("");
      } else {
        if (!keepsKey(reply.status)) {
          keyRef.current = null;
        }
        setLast({ ok: false, text: moveRefusalWords(reply.status, reply.body, locale) });
      }
    });
  };
  // Nothing to offer and nothing to report: no strip (the status pill
  // already says it is idle or working).
  if (moves.offered.length === 0 && last === null) return null;
  return (
    <div className="flex flex-col gap-2 border-b border-surface-border bg-page-canvas px-4 py-2 sm:px-5">
      <div className="flex flex-wrap items-center gap-2 text-caption">
        {moves.why !== null && <span className="text-faint-foreground">{moves.why}</span>}
        {moves.offered.length > 0 && (
          <span className="text-faint-foreground">{tr(locale, "卡住了？", "Stalled?")}</span>
        )}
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
            {words(last.move).done} {tr(locale, "任务", "task")} #{last.task}
            {last.session_id !== sessionId && (
              <>
                {" · "}
                <button
                  type="button"
                  className="underline decoration-dotted hover:text-foreground"
                  onClick={() => onOpenTimeline(last.session_id)}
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
          onSubmit={(event) => {
            event.preventDefault();
            send(asking);
          }}
        >
          <label htmlFor={reasonId} className="text-caption text-muted-foreground">
            {tr(locale, `为什么要${words(asking).button} ${to}？`, `Why ${asking} ${to}?`)}
          </label>
          <input
            id={reasonId}
            value={reason}
            maxLength={2000}
            autoFocus
            onChange={(event) => {
              keyRef.current = null;
              setReason(event.target.value);
            }}
            placeholder={tr(locale, "原因（会一并记录）", "The reason, recorded with it")}
            className={cx(
              "h-7 min-w-0 flex-1 rounded-control bg-surface px-2 text-caption text-foreground shadow-hairline",
              FOCUS_RING,
            )}
          />
          <button
            type="submit"
            disabled={sending || reason.trim() === ""}
            className="inline-flex h-7 shrink-0 items-center rounded-control bg-surface px-2.5 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:opacity-60"
          >
            {sending ? tr(locale, "发送中…", "Sending…") : words(asking).button}
          </button>
          <Button
            onClick={() => {
              keyRef.current = null;
              setAsking(null);
            }}
          >
            {tr(locale, "取消", "Cancel")}
          </Button>
        </form>
      )}
    </div>
  );
}

/** How many of the session's newest events the tool rows are read from. */
const TAIL_EVENTS = 200;
const TOOL_ROWS = 8;

/** The agent's latest tool calls in words (`Bash · cargo test ×3`), newest
 * last, each with its duration and, when it failed, its outcome. */
function RecentTools({ session, error }: { session: SessionDetail | null; error: string | null }) {
  const { locale } = useLocale();
  const now = Date.now();
  const rows = session ? recentToolRows(session.timeline, now, TOOL_ROWS) : [];
  return (
    <Card>
      <CardHeader title={tr(locale, "最近工具调用", "Latest tool calls")} />
      {rows.length === 0 ? (
        <p className="px-4 py-3 text-caption text-faint-foreground">
          {error
            ? tr(locale, "这次没能读到它的会话，稍后重试", "Its session could not be read this time; retrying shortly")
            : session
              ? tr(locale, "最近没有工具调用", "No recent tool calls")
              : tr(locale, "加载中…", "Loading…")}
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
                  <AlertTriangle size={11} className="shrink-0 text-destructive" aria-label={tr(locale, "失败", "Failed")} />
                  <span className="truncate">{span.outcome}</span>
                </span>
              )}
              <span className="tnum ml-auto shrink-0 pl-2 text-faint-foreground">
                {span.state === "open"
                  ? `${tr(locale, "运行中", "running")} · ${formatDuration(now - span.start)}`
                  : span.state === "orphan"
                    ? tr(locale, "无开始", "no start")
                    : formatDuration(runEnd(run, now) - span.start)}
              </span>
            </li>
          ))}
        </ol>
      )}
    </Card>
  );
}

/** The active remote job behind a merged fleet row (#748): phase, node,
 * engine/model, task and job id with its elapsed time. */
function RemoteJobPanel({ remote, locale }: { remote: NonNullable<FleetAgent["remote"]>; locale: "zh" | "en" }) {
  const phase = remote.state === "queued"
    ? tr(locale, "排队中 · 等待节点分配", "Queued · waiting for a node")
    : tr(locale, "远端运行中", "Running on a node");
  const engineModel = [remote.engine, remote.model].filter(Boolean).join("/");
  const taskRef = remote.task_id !== null
    ? `${remote.mission_id !== null ? `M${remote.mission_id} · ` : ""}T${remote.task_id}`
    : null;
  return (
    <div className="mt-2 rounded-control border border-surface-border bg-surface px-3 py-2">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-caption">
        <span className="font-medium text-foreground">{phase}</span>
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
          {tr(locale, "远端作业", "remote job")} {remote.job_id}
        </p>
      )}
    </div>
  );
}

function AgentSummary({
  agent,
  held,
  commands,
}: {
  agent: FleetAgent;
  held: HeldTask | null;
  commands: CommandRecord[] | null;
}) {
  const { locale } = useLocale();
  // A worker's task when it holds no person's input: "T247 · Cost you can see".
  const shown = summaryTask(agent, held);
  const line = shown && "task" in shown ? shown.task : null;
  const now = doingNow(agent);
  // How long in its status, why, and what the owner may do (agentStatus.ts).
  const statusAt = statusSince(agent.status);
  const since = forHowLong(statusAt, Date.now(), locale);
  const words = statusWords(agent.status, locale);
  const activity = agent.activity;
  // A standing agent's input leads while fresh (UI note §4.6); an older
  // one folds under its age, so a two-day-old note is not its headline.
  const at = agent.task && commands ? inputAt(agent.task, commands) : null;
  const leads = !agent.task || !commands || inputLeads(agent.role, at, Date.now());
  return (
    <div className="border-b border-surface-border bg-page-canvas px-4 py-3 sm:px-5">
      {agent.task && !leads ? (
        <details className="group">
          <summary className="cursor-pointer list-none text-caption text-muted-foreground">
            <span className="font-medium">{tr(locale, "较早的输入", "Older input")}</span>
            {" · "}
            {at !== null ? relativeTime(at, locale) : tr(locale, "早于最近的指令", "before the latest commands")}
            <span className="mt-0.5 line-clamp-1 text-faint-foreground group-open:hidden">
              {agent.task.split("\n")[0]}
            </span>
          </summary>
          <p className="mt-1 whitespace-pre-wrap text-caption text-foreground">{agent.task}</p>
        </details>
      ) : agent.task ? (
        <details className="group">
          <summary className="cursor-pointer list-none text-label text-foreground">
            <span className="line-clamp-2 whitespace-pre-wrap group-open:line-clamp-none">
              {agent.task}
            </span>
          </summary>
        </details>
      ) : line ? (
        <p className="line-clamp-2 text-label text-foreground">{line}</p>
      ) : (
        <p className="text-label text-faint-foreground">{tr(locale, "暂无任务记录", "No task recorded")}</p>
      )}
      {/* What it does and for how long (design §2.5); the rest on demand. */}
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
      {agent.remote && <RemoteJobPanel remote={agent.remote} locale={locale} />}
      <details className="group/facts mt-1.5">
        <summary className="w-fit cursor-pointer list-none text-caption text-faint-foreground hover:text-muted-foreground">
          <span className="group-open/facts:hidden">{tr(locale, "详情", "Details")}</span>
          <span className="hidden group-open/facts:inline">{tr(locale, "收起详情", "Hide details")}</span>
        </summary>
        <div className="mt-2 grid grid-cols-2 gap-x-4 gap-y-2 sm:grid-cols-4 lg:grid-cols-8">
          <Fact label={tr(locale, "最近事件", "Last event")}><Ago ms={activity.last_event_at_ms} /></Fact>
          <Fact label={tr(locale, "进入当前状态", "In state since")}><Ago ms={statusAt} /></Fact>
          <Fact label={tr(locale, "引擎 · 执行", "Engine · execution")} mono>
            {[agent.engine, agent.execution_id].filter(Boolean).join(" · ") || "—"}
          </Fact>
          <Fact label={tr(locale, "开始", "Started")}>{clockTime(agent.started_at_ms)}</Fact>
          <Fact label={tr(locale, "结束", "Ended")}>
            {agent.ended_at_ms ? clockTime(agent.ended_at_ms) : agent.live ? tr(locale, "运行中", "running") : "—"}
          </Fact>
          <Fact label={tr(locale, "事件 · 工具 · 执行", "Events · tools · execs")}>
            <span className="tnum">
              {activity.event_count ?? "—"} · {activity.tool_calls ?? "—"} ·{" "}
              {activity.executions ?? "—"}
            </span>
          </Fact>
          <Fact label={tr(locale, "会话", "Session")} mono>
            {agent.session_id}
          </Fact>
        </div>
      </details>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Jev panel

function JevPanel({
  judgement,
  at,
  seq,
  pinned,
  onBackToLatest,
}: {
  judgement: Judgement | null;
  at: number | null;
  seq: number | null;
  pinned: boolean;
  onBackToLatest: () => void;
}) {
  const { locale } = useLocale();
  const [opened, setOpened] = useState(false);
  if (!judgement) {
    return (
      <Card>
        <div className="flex items-center gap-2 px-4 py-2.5 text-caption text-faint-foreground">
          <Sparkles size={14} className="shrink-0" />
          {tr(locale, "尚无判断", "Not judged yet")}
        </div>
      </Card>
    );
  }

  const kind = judgeKind(judgement.judge);
  const allowed = allowedStates(judgement.ambiguity);
  const ambiguity = ambiguityText(judgement.ambiguity);
  const question = ambiguityQuestion(judgement.ambiguity);
  const reason = reasonText(judgement.reason);
  const unavailable = judgement.reason === "JUDGE_UNAVAILABLE";
  const evidence = judgement.evidence;
  // One line by default (design §2.5); amber when it says what the rules
  // did not, so news still shows folded. A pinned one opens.
  const speaks = judgementSpeaks(judgement);

  if (!pinned && !opened) {
    return (
      <Card>
        <button
          type="button"
          aria-expanded={false}
          onClick={() => setOpened(true)}
          title={tr(locale, "展开完整判断", "Open the full judgement")}
          className={cx("flex w-full items-center gap-2 px-4 py-2.5 text-left text-caption hover:bg-surface-hover", FOCUS_RING)}
        >
          <ChevronRight size={13} className="shrink-0 text-faint-foreground" />
          <Sparkles size={14} className={cx("shrink-0", kind === "jev" ? "text-jev" : "text-muted-foreground")} />
          <span className="shrink-0 font-medium text-foreground">{tr(locale, "最新判断", "Latest judgement")}</span>
          <span className={cx("min-w-0 flex-1 truncate", speaks ? "text-warning" : "text-muted-foreground")}>
            {judgementLine(judgement, reasonText, locale)}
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
        title={
          pinned
            ? tr(locale, `判断 · seq ${seq ?? "—"}`, `Judgement at seq ${seq ?? "—"}`)
            : tr(locale, "最新判断", "Latest judgement")
        }
        meta={
          <>
            {!pinned && (
              <button
                type="button"
                aria-expanded={true}
                onClick={() => setOpened(false)}
                className="rounded px-1.5 py-0.5 text-caption font-medium text-muted-foreground hover:bg-surface-hover"
              >
                {tr(locale, "收起", "Fold")}
              </button>
            )}
            {pinned && (
              <button
                type="button"
                onClick={onBackToLatest}
                className="rounded px-1.5 py-0.5 text-caption font-medium text-jev hover:bg-judge-tint"
              >
                {tr(locale, "回到最新", "Back to latest")}
              </button>
            )}
            <Ago ms={at} />
          </>
        }
      />
      <div className="space-y-4 p-4">
        {/* Verdict line */}
        <div className="flex flex-wrap items-center gap-2">
          <JudgeBadge judge={judgement.judge} />
          <FleetStateBadge state={judgement.state} />
          <span className="tnum text-caption text-muted-foreground">
            {tr(locale, `置信度 ${percent(judgement.confidence)}`, `${percent(judgement.confidence)} confidence`)}
          </span>
          {judgement.based_on_seq != null && (
            <span className="tnum ml-auto font-mono text-micro text-faint-foreground">
              seq {judgement.based_on_seq}
            </span>
          )}
        </div>

        {judgement.attention && (
          <p className="text-caption text-muted-foreground">
            <span className="font-medium text-foreground">{tr(locale, "判断建议关注", "The judge asks for attention")}</span>
            {judgement.attention_reason && <> · {reasonText(judgement.attention_reason)}</>}
          </p>
        )}

        {reason && (
          <div
            className={cx(
              "flex items-start gap-2 rounded-md px-3 py-2 text-caption",
              unavailable
                ? "bg-warning/10 text-warning ring-1 ring-warning/25 ring-inset"
                : "bg-muted text-foreground",
            )}
          >
            {unavailable && <CircleAlert size={13} className="mt-px shrink-0" />}
            <span title={judgement.reason ?? undefined}>
              <span className="text-muted-foreground">{tr(locale, "原因 · ", "Reason · ")}</span>
              {reason}
            </span>
          </div>
        )}

        {/* Why the rules handed it over */}
        {judgement.ambiguity && (
          <div>
            <SectionLabel>{tr(locale, "为何交给 Jev", "Why Jev was asked")}</SectionLabel>
            <p className="mt-1.5 text-label text-foreground">
              {ambiguity}
              {question && (
                <span className="text-muted-foreground"> — {question}</span>
              )}
            </p>
            {allowed && (
              <div className="mt-2 flex flex-wrap items-center gap-1.5 text-caption">
                <span className="text-muted-foreground">{tr(locale, "事实允许", "Facts allow")}</span>
                {FLEET_STATES.map((state) => {
                  const ok = allowed.includes(state);
                  return (
                    <span
                      key={state}
                      className={cx(
                        "inline-flex h-5 items-center gap-1 rounded px-1.5 ring-1 ring-inset",
                        ok
                          ? "bg-surface-raised text-foreground ring-border-strong"
                          : "text-faint-foreground line-through ring-surface-border",
                      )}
                    >
                      {stateLabelUpper(state, locale)}
                    </span>
                  );
                })}
              </div>
            )}
          </div>
        )}

        {/* Distribution */}
        {judgement.probabilities && (
          <div>
            <SectionLabel trailing={judgement.latency_ms != null && (
              <span className="tnum text-micro text-faint-foreground">
                {formatDuration(judgement.latency_ms)}
              </span>
            )}>
              {tr(locale, "Jev 概率分布", "Jev's distribution")}
            </SectionLabel>
            <ul className="mt-2 space-y-1.5">
              {FLEET_STATES.map((state) => {
                const p = judgement.probabilities?.[state] ?? 0;
                const ruledOut = allowed != null && !allowed.includes(state);
                const isFinal = state === judgement.state;
                const isRules = state === judgement.rules_state;
                return (
                  <li
                    key={state}
                    className={cx(
                      "grid grid-cols-[6.5rem_minmax(0,1fr)_2.75rem_6rem] items-center gap-2 text-caption",
                      ruledOut && "opacity-55",
                    )}
                  >
                    <span className="flex items-center gap-1.5">
                      <FleetStateDot state={state} size="sm" />
                      <span className={isFinal ? "font-medium text-foreground" : "text-muted-foreground"}>
                        {stateLabelUpper(state, locale)}
                      </span>
                    </span>
                    <span
                      className={cx(
                        "relative h-2 overflow-hidden rounded-sm",
                        ruledOut ? "bg-hatch" : "bg-muted",
                      )}
                    >
                      <span
                        className={cx(
                          "absolute inset-y-0 left-0 rounded-sm",
                          isFinal
                            ? kind === "jev"
                              ? "bg-jev"
                              : "bg-foreground/70"
                            : "bg-muted-foreground/45",
                        )}
                        style={{ width: `${Math.max(0, Math.min(1, p)) * 100}%` }}
                      />
                    </span>
                    <span className={cx("tnum text-right", isFinal ? "text-foreground" : "text-muted-foreground")}>
                      {percent(p)}
                    </span>
                    <span className="flex gap-1 text-micro">
                      {isFinal && (
                        <span className="rounded bg-judge-tint px-1 text-jev">{tr(locale, "最终", "final")}</span>
                      )}
                      {isRules && (
                        <span className="rounded bg-muted px-1 text-muted-foreground">{tr(locale, "规则", "rules")}</span>
                      )}
                      {ruledOut && (
                        <span className="text-faint-foreground">{tr(locale, "已排除", "ruled out")}</span>
                      )}
                    </span>
                  </li>
                );
              })}
            </ul>
          </div>
        )}

        {/* Rules vs final, risk scores */}
        {(judgement.rules_state ||
          judgement.needs_human != null ||
          judgement.stuck != null) && (
          <div className="grid grid-cols-2 gap-x-4 gap-y-3 sm:grid-cols-[minmax(0,1.3fr)_minmax(0,1fr)_minmax(0,1fr)]">
            <div className="col-span-2 min-w-0 sm:col-span-1">
              <div className="text-caption text-muted-foreground">{tr(locale, "规则 → 最终", "Rules → final")}</div>
              <div className="mt-1 flex flex-wrap items-center gap-1.5">
                {judgement.rules_state ? (
                  <>
                    <FleetStateBadge state={judgement.rules_state} />
                    <ArrowRight size={12} className="text-faint-foreground" />
                    <FleetStateBadge state={judgement.state} />
                    <span
                      className={cx(
                        "text-caption",
                        judgement.rules_state === judgement.state
                          ? "text-muted-foreground"
                          : "font-medium text-warning",
                      )}
                    >
                      {judgement.rules_state === judgement.state
                        ? tr(locale, "一致", "agree")
                        : unavailable
                          ? tr(locale, "沿用规则", "rules stood")
                          : tr(locale, "Jev 改判", "Jev overrode")}
                    </span>
                  </>
                ) : (
                  <span className="text-caption text-faint-foreground">—</span>
                )}
              </div>
            </div>
            <Meter label={tr(locale, "需要人工", "Needs human")} value={judgement.needs_human} />
            <Meter label={tr(locale, "卡住", "Stuck")} value={judgement.stuck} />
          </div>
        )}

        {/* Evidence */}
        {evidence && (evidence.facts.length > 0 || evidence.task) && (
          <div className="space-y-2">
            <SectionLabel
              trailing={
                judgement.fingerprint && (
                  <span className="font-mono text-micro text-faint-foreground">{judgement.fingerprint}</span>
                )
              }
            >
              {tr(locale, "判断依据", "What Jev saw")}
            </SectionLabel>
            {evidence.facts.length > 0 && (
              <div className="grid grid-cols-2 gap-x-4 gap-y-1.5 rounded-md bg-surface-raised/60 px-3 py-2 sm:grid-cols-3">
                {evidence.facts.map(([key, value]) => (
                  <Fact key={key} label={key} mono>
                    <span title={value}>{key.endsWith("_ms") ? formatFactMs(value) : value}</span>
                  </Fact>
                ))}
              </div>
            )}
            {evidence.task && (
              <div className="rounded-md border border-surface-border px-3 py-2">
                <div className="text-micro text-faint-foreground">{tr(locale, "任务", "task")}</div>
                <p className="mt-0.5 line-clamp-4 whitespace-pre-wrap text-caption text-foreground">
                  {evidence.task}
                </p>
              </div>
            )}
          </div>
        )}
      </div>
    </Card>
  );
}

function formatFactMs(value: string): string {
  const n = Number(value);
  return Number.isFinite(n) ? formatDuration(n) : value;
}

// ---------------------------------------------------------------------------
// Live pane

type ScreenView = "live" | "judged";

export interface StreamScopeState {
  scopeKey: string;
  attach: AttachConnectionState;
  attachmentId: number;
}

export function makeInitialStreamScope(scopeKey: string, attachmentId = 1): StreamScopeState {
  return {
    scopeKey,
    attach: IDLE_ATTACH_STATE,
    attachmentId,
  };
}

export function syncStreamScope(curr: StreamScopeState, scopeKey: string): StreamScopeState {
  return curr.scopeKey === scopeKey
    ? curr
    : makeInitialStreamScope(scopeKey, curr.attachmentId + 1);
}

export function retryStreamScope(curr: StreamScopeState, scopeKey: string): StreamScopeState {
  const base = syncStreamScope(curr, scopeKey);
  return {
    scopeKey,
    attach: {
      kind: "connecting",
      reason: "connecting",
      canRetry: false,
      attempt: 1,
      maxAttempts: base.attach.maxAttempts,
    },
    attachmentId: base.attachmentId + 1,
  };
}

export function applyScopedAttachUpdate(
  curr: StreamScopeState,
  callbackAttachmentId: number,
  callbackScope: string,
  next: AttachConnectionState | ((prev: AttachConnectionState) => AttachConnectionState),
): StreamScopeState {
  if (curr.attachmentId !== callbackAttachmentId || curr.scopeKey !== callbackScope) {
    return curr;
  }
  const attach = typeof next === "function" ? next(curr.attach) : next;
  return { ...curr, attach };
}

/**
 * The agent's terminal pane, once: "Current screen" is its screen now (read
 * every 3 s from Herdr, the `herdr ${terminal}` tooltip names it) or, when
 * this host cannot read the pane, the screen the latest judgement kept,
 * marked as such (`liveScreen`); "As judged" is the screen kept with the
 * judgement shown beside it (the latest, or the one pinned from the history).
 */
function AgentScreen({
  sessionId,
  agent,
  keysTo,
  view,
  onView,
  judged,
  focusTerminal,
  onInputMode,
}: {
  sessionId: string;
  /** The full fleet row, used for the session/execution/workspace terminal
   * match (the spawn-loop terminal is not owned by the ledger session id). */
  agent: FleetAgent;
  /** Who named keys go to, while the agent runs; null: no keys. */
  keysTo: string | null;
  view: ScreenView;
  onView: (view: ScreenView) => void;
  judged: { text: string | null; judged: boolean; seq: number | null; at: number | null };
  /** Opened to reply: focus the terminal once it takes keystrokes. */
  focusTerminal: boolean;
  onInputMode: (mode: TerminalInputMode) => void;
}) {
  const { locale } = useLocale();
  // The embedded viewport registers its live attach controller on this ref;
  // the mobile quick-key bar in the panel footer sends its chords through the
  // same controller/WS `input` frame as physical xterm keystrokes.
  const terminalControllerRef = useRef<TerminalInputWriter | null>(null);
  // A pane this host answered it cannot read (the agent runs on another
  // host), or a stopped agent's, is read every 30 s, not every 3 s.
  const [intervalMs, setIntervalMs] = useState(3_000);
  const pane = useStorePoll(
    `pane:${sessionId}`,
    (signal) => fetchAgentPane(sessionId, signal),
    intervalMs,
    { checked: true },
  );
  const terminals = useStorePoll<DiscoveredTerminal[]>(
    `agent-terminals:${sessionId}`,
    async (signal) => {
      const res = await fetchGlobalAgents(false, signal);
      if (res.ok) return res.data.agents;
      if (
        res.error.kind === "unauthorized" ||
        res.error.kind === "forbidden_readonly" ||
        res.error.kind === "forbidden_external" ||
        res.error.kind === "forbidden_origin"
      ) {
        return [];
      }
      throw new Error(res.error.message);
    },
    10_000,
    {
      initial: () => peekGlobalAgents()?.agents ?? null,
    },
  );
  // Pass the explicit camelCase target the terminal matcher documents: the
  // loop-owned terminal matches on owner session ("spawn"), then the
  // `spawn-<execution_id>` name, then the `<agent_id>:…` workspace label.
  const matchedTerminal = terminals.data
    ? matchAgentTerminal(terminals.data, {
        sessionId: sessionId,
        agentId: agent.agent_id ?? null,
        executionId: agent.execution_id ?? null,
        remote: agent.remote ?? null,
      })
    : null;
  const liveAddress =
    matchedTerminal && matchedTerminal.state.state === "live"
      ? matchedTerminal.address
      : null;
  // Controllability for the embedded live view: an operator credential and a
  // carrier that is not explicitly observe-only. The viewport would
  // auto-resolve the same from its cache; passing it explicitly from the
  // matched terminal keeps the drawer correct even before the global
  // `/api/agents` cache is warm. The server repeats both checks at ticket
  // mint and WS open.
  const operatorCanMutate = classifyTokenRole(getServeToken()).kind !== "viewer";
  const observeOnlyTerminal = matchedTerminal
    ? isObserveOnlyTerminal(matchedTerminal)
    : true;
  // The same shared predicate the standalone terminal route uses: operator
  // role AND a carrier that is not explicitly observe-only.
  const interactiveAttach =
    liveAddress !== null &&
    matchedTerminal !== null &&
    shouldUseInteractiveAttach(operatorCanMutate, observeOnlyTerminal);

  const scopeKey = `${sessionId}\0${liveAddress ?? ""}`;
  const [streamView, setStreamView] = useState<StreamScopeState>(() =>
    makeInitialStreamScope(scopeKey),
  );
  const [preferRawPty, setPreferRawPty] = useState(false);

  // Reset stored attach state with a fresh monotonic attachmentId whenever
  // scopeKey changes (including when a live terminal disappears and returns
  // on the same address).
  if (streamView.scopeKey !== scopeKey) {
    setStreamView((curr) => syncStreamScope(curr, scopeKey));
    if (preferRawPty) setPreferRawPty(false);
  }
  const effectiveStreamView = syncStreamScope(streamView, scopeKey);
  const rawPtyPreferred = streamView.scopeKey === scopeKey && preferRawPty;
  const attachState = effectiveStreamView.attach;
  const activeAttachmentId = effectiveStreamView.attachmentId;

  const updateStreamAttachFor = (
    forAttachmentId: number,
    forScope: string,
    next:
      | AttachConnectionState
      | ((curr: AttachConnectionState) => AttachConnectionState),
  ) => {
    setStreamView((curr) =>
      applyScopedAttachUpdate(curr, forAttachmentId, forScope, next),
    );
  };

  const data = pane.data;
  const live = view === "live";
  const observedAvailable = live && data?.source === "observed" && data.text.trim().length > 0;
  const showingObserved = observedAvailable && !rawPtyPreferred;
  const streamRequested = live && liveAddress !== null;
  const streamMountPhase =
    attachState.kind === "idle" ||
    attachState.kind === "connecting" ||
    attachState.kind === "live" ||
    attachState.kind === "reconnecting";
  const mountObserveLayer = streamRequested && streamMountPhase && !showingObserved;
  const streamLive = mountObserveLayer && attachState.kind === "live";

  // keysTo is null once the agent is closed.
  const inputMode = terminalInputMode({ closed: keysTo === null, liveAddress: showingObserved ? null : liveAddress, interactiveAttach, attachState: attachState.kind });
  useLayoutEffect(() => onInputMode(inputMode), [inputMode.kind, onInputMode]);
  // The attach controller carries bytes, not focus: focus xterm's input, once.
  const layerRef = useRef<HTMLDivElement | null>(null);
  const focusedRef = useRef(false);
  useEffect(() => {
    if (!focusTerminal || focusedRef.current || inputMode.kind !== "interactive") return;
    focusedRef.current = true;
    layerRef.current?.querySelector<HTMLElement>("textarea")?.focus();
  }, [focusTerminal, inputMode.kind]);

  const nextInterval = showingObserved ? 3_000 : streamLive ? 30_000 : paneIntervalMs(data, keysTo !== null);
  if (nextInterval !== intervalMs) setIntervalMs(nextInterval);

  const screen = liveScreen(data, judged);
  const keys = useAgentKeys(
    sessionId,
    live && !mountObserveLayer && screen.kind === "live" ? keysTo : null,
  );
  const ids = useId();
  const tabId = (target: ScreenView) => `${ids}-tab-${target}`;
  const panelId = `${ids}-panel`;
  const order: ScreenView[] = ["live", "judged"];
  // Tabs: arrow keys, Home and End move between them and select (the
  // selected tab is the one in the page's tab order).
  const onTabKey = (event: KeyboardEvent<HTMLDivElement>) => {
    const at = order.indexOf(view);
    const next =
      event.key === "ArrowRight"
        ? order[(at + 1) % order.length]
        : event.key === "ArrowLeft"
          ? order[(at + order.length - 1) % order.length]
          : event.key === "Home"
            ? order[0]
            : event.key === "End"
              ? order[order.length - 1]
              : null;
    if (!next) return;
    event.preventDefault();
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
        DARK_SEGMENTED_ITEM,
        "shrink-0 font-sans",
        view === target ? DARK_SEGMENTED_ACTIVE : DARK_SEGMENTED_INACTIVE,
        FOCUS_RING,
      )}
    >
      {label}
    </button>
  );
  // The screen is on another host and no live WS or kept snapshot covers it:
  // a short note, not a tall empty terminal.
  const compact = !mountObserveLayer && live && screen.kind === "elsewhere";
  const handleRetryStream = () => {
    setStreamView((curr) => retryStreamScope(curr, scopeKey));
  };
  const remoteNode = agent.remote?.node ?? null;
  const fallbackActivity = agent.activity.current_tool
    ? tr(
        locale,
        `远端算力节点运行中 · ${agent.activity.current_tool}${agent.activity.current_tool_summary ? ` (${agent.activity.current_tool_summary})` : ""}`,
        `Remote compute node active · ${agent.activity.current_tool}${agent.activity.current_tool_summary ? ` (${agent.activity.current_tool_summary})` : ""}`,
      )
    : remoteNode
      ? tr(
          locale,
          `远端算力节点 ${remoteNode} 已连通，等待新输出`,
          `Remote compute node ${remoteNode} connected; waiting for output`,
        )
      : tr(locale, "远端算力节点已连通，等待新输出", "Remote compute node connected; waiting for output");
  const hardwareHref = remoteNode
    ? `#/hardware?node=${encodeURIComponent(remoteNode)}`
    : "#/hardware";
  return (
    <TerminalPanel
      className={compact ? "h-32" : "h-[30rem]"}
      title={<span className="sr-only">{tr(locale, "屏幕", "Screen")}</span>}
      tag={liveAddress ?? data?.terminal ?? null}
      colsHint={live ? (matchedTerminal?.cols ?? null) : null}
      tabs={
        <div
          role="tablist"
          aria-label={tr(locale, "屏幕", "Screen")}
          onKeyDown={onTabKey}
          className={cx(DARK_SEGMENTED_SHELL, "shrink-0 font-sans")}
        >
          {tab(
            "live",
            tr(locale, "当前屏幕", "Current screen"),
            liveAddress
              ? `herdr ${liveAddress}`
              : data?.terminal
                ? `herdr ${data.terminal}`
                : undefined,
          )}
          {tab(
            "judged",
            <span className="tnum whitespace-nowrap">
              {tr(locale, "判断时", "As judged")}
              {judged.at ? (
                <span className="hidden sm:inline"> · {relativeTime(judged.at, locale)}</span>
              ) : null}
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
                className={cx(DARK_TOOLBAR_BUTTON, "border-white/[0.14] bg-white/[0.05] text-foreground hover:bg-white/[0.1]", FOCUS_RING)}
              >
                {rawPtyPreferred ? tr(locale, "实时活动", "Live activity") : tr(locale, "原始 PTY", "Raw PTY")}
              </button>
            )}
            <a
              href={hashFor({ view: "terminal", detail: liveAddress })}
              data-interactive-fullscreen=""
              title={tr(locale, "在独立全屏终端中打开并直接交互", "Open the full-screen terminal and type directly")}
              className={cx(
                "inline-flex items-center gap-1.5 rounded-md bg-primary px-2 font-mono text-[11px] leading-none font-semibold whitespace-nowrap text-primary-foreground shadow-btn transition-opacity hover:opacity-90 pointer-coarse:min-h-8",
                DARK_TOOLBAR_HEIGHT,
                FOCUS_RING,
              )}
            >
              <SquareTerminal size={12} aria-hidden="true" />
              {tr(locale, "交互全屏", "Interactive Terminal")}
            </a>
            {attachState.kind === "fallback" && attachState.canRetry && (
              <button
                type="button"
                data-detail-attach-retry=""
                onClick={handleRetryStream}
                className={cx(
                  DARK_TOOLBAR_BUTTON,
                  "border-white/[0.14] bg-white/[0.05] text-foreground hover:bg-white/[0.1]",
                  FOCUS_RING,
                )}
              >
                <RefreshCw size={11} aria-hidden="true" />
                {tr(locale, "重连", "Retry")}
              </button>
            )}
          </>
        ) : live && screen.kind === "elsewhere" ? (
          <>
            <a
              href={hardwareHref}
              className={cx(
                DARK_TOOLBAR_BUTTON,
                "border-white/[0.14] bg-white/[0.05] text-foreground hover:bg-white/[0.1]",
                FOCUS_RING,
              )}
            >
              <ExternalLink size={11} aria-hidden="true" />
              {remoteNode
                ? tr(locale, `${remoteNode} 终端`, `${remoteNode} node`)
                : tr(locale, "算力节点", "Compute nodes")}
            </a>
            <a
              href="#/agents"
              className={cx(
                DARK_TOOLBAR_BUTTON,
                "border-white/[0.14] bg-white/[0.05] text-foreground hover:bg-white/[0.1]",
                FOCUS_RING,
              )}
            >
              <SquareTerminal size={11} aria-hidden="true" />
              {tr(locale, "全部终端", "All terminals")}
            </a>
          </>
        ) : null
      }
      liveLayer={
        mountObserveLayer && liveAddress !== null ? (
          <div
            ref={layerRef}
            className="agent-observe-layer"
            data-observe-layer={attachState.kind}
            data-attach-state={attachState.kind}
            data-attach-reason={attachState.reason}
            data-interactive={interactiveAttach ? "true" : "false"}
          >
            <AgentObserveViewport
              key={`${liveAddress}:${activeAttachmentId}`}
              address={liveAddress}
              interactive={interactiveAttach}
              controllerRef={terminalControllerRef}
              onStateChange={(next) =>
                updateStreamAttachFor(activeAttachmentId, scopeKey, next)
              }
              onTerminalExited={() => {
                updateStreamAttachFor(activeAttachmentId, scopeKey, (curr) =>
                  curr.kind === "fallback"
                    ? curr
                    : {
                        kind: "fallback",
                        reason: "terminal_exited",
                        canRetry: false,
                        attempt: 0,
                        maxAttempts: curr.maxAttempts,
                      },
                );
              }}
            />
          </div>
        ) : undefined
      }
      footer={
        streamLive && interactiveAttach ? (
          <QuickKeyBar
            locale={locale}
            live={streamLive}
            controllerRef={terminalControllerRef}
          />
        ) : undefined
      }
      panel={{ id: panelId, labelledBy: tabId(view) }}
      keys={keys ?? undefined}
      text={
        live
          ? screen.kind === "live" || screen.kind === "snapshot"
            ? screen.text
            : ""
          : (judged.text ?? "")
      }
      placeholder={
        live
          ? mountObserveLayer
            ? tr(locale, "正在连接实时终端…", "Connecting to live terminal…")
            : pane.error && screen.kind !== "elsewhere"
              ? tr(locale, "这次没能读到它的屏幕，稍后重试", "Its screen could not be read this time; retrying soon")
              : screen.kind === "live"
                ? tr(locale, "屏幕为空", "The screen is empty")
                : screen.kind === "elsewhere"
                  ? fallbackActivity
                  : tr(locale, "连接中…", "Connecting…")
          : judged.judged
            ? tr(locale, "这次判断没有保存屏幕", "No screen was kept with this judgement")
            : tr(locale, "尚无判断", "Not judged yet")
      }
      status={
        live ? (
          streamLive ? (
            <LiveBadge
              live
              label={
                matchedTerminal?.machine ? (
                  <>
                    {tr(locale, "屏幕实时", "Screen live")}
                    <span className="hidden sm:inline"> · {matchedTerminal.machine}</span>
                  </>
                ) : (
                  tr(locale, "屏幕实时", "Screen live")
                )
              }
            />
          ) : mountObserveLayer ? (
            <LiveBadge
              live={false}
              known={false}
              label={
                attachState.kind === "reconnecting"
                  ? tr(locale, "重连中…", "Reconnecting…")
                  : tr(locale, "连接实时屏…", "Connecting live…")
              }
            />
          ) : showingObserved ? (
            <LiveBadge
              live
              label={
                matchedTerminal?.machine || remoteNode ? (
                  <>{tr(locale, "实时活动", "Live activity")}<span className="hidden sm:inline"> · {matchedTerminal?.machine ?? remoteNode}</span></>
                ) : tr(locale, "实时活动", "Live activity")
              }
            />
          ) : screen.kind === "snapshot" ? (
            // Not an error: this host cannot read the pane, so the card
            // shows the screen the latest judgement kept, and says so.
            <span
              className={cx(
                "inline-flex items-center gap-1.5 rounded-md bg-white/[0.04] px-2 font-mono text-[11px] leading-none text-muted-foreground ring-1 ring-inset ring-white/[0.12]",
                DARK_TOOLBAR_HEIGHT,
              )}
              title={tr(
                locale,
                "这台主机读不到它的实时屏幕；这是最近一次判断保存的屏幕",
                "This host cannot read its live screen; this is the screen the latest judgement kept",
              )}
            >
              <span aria-hidden="true" className="inline-block size-1.5 rounded-full bg-info" />
              <span className="tnum whitespace-nowrap">
                {tr(locale, "判断时截取", "Kept when judged")}
                {screen.at ? <span className="hidden sm:inline"> · {relativeTime(screen.at, locale)}</span> : null}
              </span>
            </span>
          ) : (
            <>
              {screen.kind === "live" && data?.captured_at_ms ? (
                <span
                  className={cx(
                    "tnum inline-flex items-center font-mono text-[11px] leading-none text-faint-foreground",
                    DARK_TOOLBAR_HEIGHT,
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
                      ? tr(locale, "屏幕实时", "Screen live")
                      : tr(locale, "等待输出", "Waiting for output")
                }
              />
            </>
          )
        ) : null
      }
    />
  );
}

// ---------------------------------------------------------------------------
// History and commands

/** A card folded to one line: its title, a count and what is newest; open,
 * its whole record. */
function FoldCard({
  icon,
  title,
  count,
  summary,
  open,
  onToggle,
  children,
}: {
  icon: ReactNode;
  title: string;
  count: number | null;
  summary: ReactNode;
  open: boolean;
  onToggle: () => void;
  children: ReactNode;
}) {
  return (
    <Card className="flex flex-col overflow-hidden">
      <button
        type="button"
        aria-expanded={open}
        onClick={onToggle}
        className={cx(
          "flex min-h-10 w-full items-center gap-2 px-4 py-2.5 text-left text-caption hover:bg-surface-hover",
          open && "border-b border-surface-border",
          FOCUS_RING,
        )}
      >
        <ChevronRight
          size={13}
          className={cx("shrink-0 text-faint-foreground transition-transform motion-reduce:transition-none", open && "rotate-90")}
        />
        <span className="flex shrink-0 text-faint-foreground">{icon}</span>
        <span className="shrink-0 text-label font-medium text-foreground">{title}</span>
        {count !== null && <span className="tnum shrink-0 text-faint-foreground">{count}</span>}
        <span className="min-w-0 flex-1 truncate text-right text-muted-foreground">{summary}</span>
      </button>
      {open && children}
    </Card>
  );
}

function JudgementHistory({
  records,
  error,
  selectedSeq,
  onSelect,
}: {
  records: JudgementRecord[] | null;
  error: string | null;
  selectedSeq: number | null;
  onSelect: (seq: number) => void;
}) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  const runs = records ? judgementRuns(records) : [];
  const clock = (ms: number | null) => historyClock(ms, Date.now(), clockTime);
  return (
    <FoldCard
      icon={<History size={14} />}
      title={tr(locale, "判断历史", "Judgement history")}
      count={records ? records.length : null}
      summary={
        !records
          ? error
            ? tr(locale, "加载失败", "Could not load")
            : tr(locale, "加载中…", "Loading…")
          : runs[0]
            ? runLabel(runs[0], clock, locale)
            : tr(locale, "暂无", "None yet")
      }
      open={open || selectedSeq !== null}
      onToggle={() => setOpen(!(open || selectedSeq !== null))}
    >
      {!records ? (
        <p className="px-4 py-3 text-caption text-faint-foreground">
          {error ? tr(locale, "这次没能读到判断记录，稍后重试", "Its judgements could not be read this time; retrying shortly") : tr(locale, "加载中…", "Loading…")}
        </p>
      ) : records.length === 0 ? (
        <EmptyState title={tr(locale, "暂无判断", "No judgements yet")} />
      ) : (
        <ul className="max-h-[20rem] divide-y divide-surface-border overflow-y-auto">
          {runs.map((run, index) =>
            run.records.length === 1 ? (
              <HistoryRow key={`${run.records[0].session_seq ?? "x"}-${index}`} record={run.records[0]} selectedSeq={selectedSeq} onSelect={onSelect} />
            ) : (
              <HistoryRun key={`${run.records[0].session_seq ?? "x"}-${index}`} run={run} selectedSeq={selectedSeq} onSelect={onSelect} />
            ),
          )}
        </ul>
      )}
    </FoldCard>
  );
}

/** One judgement of the history: its time, judge, state, confidence and
 * what it rests on; click to pin it. */
function HistoryRow({
  record,
  selectedSeq,
  onSelect,
}: {
  record: JudgementRecord;
  selectedSeq: number | null;
  onSelect: (seq: number) => void;
}) {
  const { locale } = useLocale();
  const o = record.observation;
  const seq = record.session_seq;
  const disagree = o.rules_state != null && o.rules_state !== o.state;
  return (
    <li>
      <button
        type="button"
        disabled={seq == null}
        onClick={() => seq != null && onSelect(seq)}
        className={cx(
          "grid w-full grid-cols-[5.75rem_4.75rem_6.5rem_2.75rem_minmax(0,1fr)] items-center gap-2 px-4 py-1.5 text-left text-caption transition-colors",
          seq != null && seq === selectedSeq
            ? "bg-judge-tint"
            : "hover:bg-surface-hover",
        )}
      >
        <span
          className="tnum text-muted-foreground"
          title={record.recorded_at_ms ? new Date(record.recorded_at_ms).toLocaleString() : undefined}
        >
          {historyClock(record.recorded_at_ms, Date.now(), clockTime)}
        </span>
        <span>
          <JudgeBadge judge={o.judge} />
        </span>
        <span className="flex items-center gap-1.5">
          <FleetStateDot state={o.state} size="sm" />
          <span className="text-foreground">{stateLabelUpper(o.state, locale)}</span>
        </span>
        <span className="tnum text-right text-muted-foreground">
          {percent(o.confidence)}
        </span>
        <span className="min-w-0 truncate text-faint-foreground">
          {[
            disagree && o.rules_state
              ? `${tr(locale, "规则", "rules")}: ${stateLabelUpper(o.rules_state, locale).toLowerCase()}`
              : null,
            ambiguityText(o.ambiguity),
            reasonText(o.reason),
          ]
            .filter(Boolean)
            .join(" · ")}
        </span>
      </button>
    </li>
  );
}

/** Consecutive judgements that say the same thing, as one line
 * ("Rules · Working ×9, 16:37–16:45", design §2.5); open, its records. */
function HistoryRun({
  run,
  selectedSeq,
  onSelect,
}: {
  run: JudgementRun<JudgementRecord>;
  selectedSeq: number | null;
  onSelect: (seq: number) => void;
}) {
  const { locale } = useLocale();
  const holds = run.records.some((record) => record.session_seq != null && record.session_seq === selectedSeq);
  const [open, setOpen] = useState(false);
  const shown = open || holds;
  const first = run.records[0].observation;
  return (
    <li>
      <button
        type="button"
        aria-expanded={shown}
        onClick={() => setOpen(!shown)}
        className={cx("flex w-full items-center gap-2 px-4 py-1.5 text-left text-caption hover:bg-surface-hover", FOCUS_RING)}
      >
        <FleetStateDot state={first.state} size="sm" />
        <span className="tnum min-w-0 flex-1 truncate text-foreground">{runLabel(run, (ms) => historyClock(ms, Date.now(), clockTime), locale)}</span>
        <span className="shrink-0 text-faint-foreground">{shown ? tr(locale, "收起", "fold") : tr(locale, "展开", "open")}</span>
      </button>
      {shown && (
        <ul className="divide-y divide-surface-border bg-surface-raised/40">
          {run.records.map((record, index) => (
            <HistoryRow key={`${record.session_seq ?? "x"}-${index}`} record={record} selectedSeq={selectedSeq} onSelect={onSelect} />
          ))}
        </ul>
      )}
    </li>
  );
}

function PrincipalBadge({ principal }: { principal: string }) {
  const { locale } = useLocale();
  const human = principal === "human";
  return (
    <span
      title={principal}
      className={cx(
        "inline-flex h-5 shrink-0 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
        human
          ? "bg-wait-tint text-warning ring-warning/30"
          : principal === "spawn_supervisor"
            ? "bg-foreground/[0.07] text-foreground ring-border-strong"
            : "bg-muted text-muted-foreground ring-surface-border",
      )}
    >
      {principalWords(principal, locale)}
    </span>
  );
}

function CommandOutcome({ record }: { record: CommandRecord }) {
  const { locale } = useLocale();
  if (record.succeeded === true) {
    return <span className="text-success">{tr(locale, "成功", "ok")}</span>;
  }
  if (record.succeeded === false) {
    return <span className="text-destructive">{tr(locale, "失败", "failed")}</span>;
  }
  if (record.waiting) {
    return (
      <span className="text-warning" title={busyAgentHint(locale)}>
        {tr(locale, "排队中", "queued")}
      </span>
    );
  }
  return <span className="text-muted-foreground">{record.state ?? tr(locale, "待处理", "pending")}</span>;
}

function CommandList({
  records,
  error,
}: {
  records: CommandRecord[] | null;
  error: string | null;
}) {
  const { locale } = useLocale();
  const [shown, setShown] = useState(false);
  // Runs of one sender's one action fold (`Dispatcher → input ×6`); their
  // texts differ, and the run opens to list each (UI note §4.3).
  const [open, setOpen] = useState<Set<string>>(() => new Set());
  const runs = records ? foldCommands(records) : [];
  const keyOf = (record: CommandRecord, index: number) => String(record.command_id ?? `i${index}`);
  const newest = records?.[0] ?? null;
  return (
    <FoldCard
      icon={<Send size={14} />}
      title={tr(locale, "发给它的指令", "Commands sent to it")}
      count={records ? records.length : null}
      summary={
        !records
          ? error
            ? tr(locale, "加载失败", "Could not load")
            : tr(locale, "加载中…", "Loading…")
          : newest
            ? `${principalWords(newest.principal, locale)} · ${newest.action} · ${clockTime(newest.created_at_ms)}`
            : tr(locale, "暂无", "None yet")
      }
      open={shown}
      onToggle={() => setShown(!shown)}
    >
      {!records ? (
        <p className="px-4 py-3 text-caption text-faint-foreground">
          {error ? tr(locale, "这次没能读到指令记录，稍后重试", "Its commands could not be read this time; retrying shortly") : tr(locale, "加载中…", "Loading…")}
        </p>
      ) : records.length === 0 ? (
        <EmptyState title={tr(locale, "暂无指令", "No commands yet")} />
      ) : (
        <ul className="max-h-[22rem] divide-y divide-surface-border overflow-y-auto">
          {runs.map((run, index) => {
            const key = keyOf(run.first, index);
            if (run.items.length === 1) return <CommandItem key={key} record={run.first} />;
            const opened = open.has(key);
            // Newest first: the run spans its last item's time to its first's.
            const from = run.items.at(-1)?.created_at_ms ?? null;
            const to = run.first.created_at_ms;
            return (
              <li key={key}>
                <button
                  type="button"
                  aria-expanded={opened}
                  onClick={() =>
                    setOpen((current) => {
                      const next = new Set(current);
                      if (next.has(key)) next.delete(key);
                      else next.add(key);
                      return next;
                    })
                  }
                  className="flex w-full flex-wrap items-center gap-2 px-4 py-2 text-left text-caption hover:bg-surface-hover"
                >
                  <span className="tnum text-muted-foreground">
                    {clockTime(from)}–{clockTime(to)}
                  </span>
                  <PrincipalBadge principal={run.first.principal} />
                  <span className="font-mono text-foreground">{run.first.action}</span>
                  <span className="tnum font-medium text-muted-foreground">×{run.items.length}</span>
                  <span className="ml-auto text-faint-foreground">{opened ? tr(locale, "收起", "fold") : tr(locale, "展开", "list them")}</span>
                </button>
                {opened && (
                  <ul className="divide-y divide-surface-border border-t border-surface-border bg-surface-hover/40">
                    {run.items.map((record, at) => (
                      <CommandItem key={keyOf(record, at)} record={record} />
                    ))}
                  </ul>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </FoldCard>
  );
}

/** One command: when, who, what, how it ended, and what its text says
 * (a digest's items, not its header); the whole text opens below. */
function CommandItem({ record }: { record: CommandRecord }) {
  const { locale } = useLocale();
  const gist = commandSummary(record.action, record.text);
  const line = messageLine(record);
  return (
    <li className="px-4 py-2">
      <div className="flex flex-wrap items-center gap-2 text-caption">
        <span
          className="tnum text-muted-foreground"
          title={record.created_at_ms ? new Date(record.created_at_ms).toLocaleString() : undefined}
        >
          {clockTime(record.created_at_ms)}
        </span>
        <PrincipalBadge principal={record.principal} />
        <span className="font-mono text-foreground">{record.action}</span>
        <CommandOutcome record={record} />
        {line && (
          <span
            className={record.message?.not_taken ? "text-warning" : "text-faint-foreground"}
            title={tr(locale, "这条消息的去向：已输入、已接收、已回复，或 Agent 的确认/拒绝", "Where its message went: typed, taken, answered, or the agent's own done/declined")}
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
}


/** Named keys for the agent on screen (backlog P1), when `to` names it
 * (it runs, and the live view shows) and this page may write: each key a
 * command of its own, `POST /api/sessions/<id>/key`, with a fresh
 * idempotency key; the last one's fate shows under the panel ("Esc sent",
 * or the server's refusal, e.g. a session that stopped meanwhile). */
function useAgentKeys(
  sessionId: string,
  to: string | null,
): { to: string; onKey: (name: KeyName) => void; feedback?: ReactNode } | null {
  const { locale } = useLocale();
  const writable = useWritable(sessionId);
  const [last, setLast] = useState<{ ok: boolean; text: string } | null>(null);
  if (!to || writable.state !== "yes") return null;
  const onKey = (name: KeyName) => {
    const label = keyLabel(name);
    setLast({ ok: true, text: `${label}\u2026` });
    void postKey(sessionId, { name, key: newKey() }).then((reply) => {
      const answer = sendAnswer(reply.status, reply.body);
      setLast(answer.ok ? { ok: true, text: tr(locale, `已发送 ${label}`, `${label} sent`) } : { ok: false, text: answer.error });
    });
  };
  return {
    to,
    onKey,
    feedback: last ? (
      <span className={last.ok ? "text-muted-foreground" : "text-destructive"}>{last.text}</span>
    ) : undefined,
  };
}

/** The agent's ids, beside its name: a button that copies both (agent id,
 * then session id), which its title shows. The summary below shows the
 * session id in full. */
function CopyIds({ agentId, sessionId }: { agentId: string; sessionId: string }) {
  const { locale } = useLocale();
  const [copied, setCopied] = useState<"copied" | "failed" | null>(null);
  const ids = [agentId, sessionId].filter(Boolean).join(" ");
  return (
    <span className="inline-flex shrink-0 items-center">
      <button
        type="button"
        onClick={() => {
          const show = (state: "copied" | "failed") => {
            setCopied(state);
            window.setTimeout(() => setCopied(null), 1_500);
          };
          // Over plain http copyText falls back to the copy command; a
          // failure says so.
          void copyText(ids).then((ok) => show(ok ? "copied" : "failed"));
        }}
        title={copied === "failed" ? tr(locale, `复制失败，请手动选择：${ids}`, `Could not copy; select them: ${ids}`) : tr(locale, `复制 ID：${ids}`, `Copy the ids: ${ids}`)}
        aria-label={tr(locale, "复制 Agent 与会话 ID", "Copy the agent and session ids")}
        className={cx(
          "inline-flex h-6 shrink-0 items-center gap-1 rounded-chip px-1 text-micro text-faint-foreground hover:bg-surface-hover hover:text-foreground",
          FOCUS_RING,
        )}
      >
        {copied === "copied" ? <Check size={11} aria-hidden="true" /> : <Copy size={11} aria-hidden="true" />}
        {copied === "copied" ? <span>{tr(locale, "已复制", "Copied")}</span> : copied === "failed" ? <span className="text-destructive">{tr(locale, "未复制", "Not copied")}</span> : null}
      </button>
    </span>
  );
}
