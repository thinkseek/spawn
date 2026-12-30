import { useState, type ReactNode } from "react";
import {
  Activity,
  ArrowRight,
  Bot,
  ChevronRight,
  CircleAlert,
  CircleCheck,
  Copy,
  Flag,
  Hand,
  History,
  Info,
  MessageSquareText,
  Play,
  Target,
} from "lucide-react";

import type { CoreFigure, CoreLinesAnswer, CoreMark } from "../../coreLines.ts";
import { coreLinesView, unitWords } from "../../coreLines.ts";
import { relativeTime, sinceText } from "../../format";
import type { AgentsNow, Digest, MissionsToday, NeedItem, NoteRow, NotesShown } from "../../home";
import { needsSummary } from "../../home";
import type { FigureState } from "../../interventions.ts";
import { HomeCard, LoadingLines } from "../aui/HomeCard";
import { Badge, Button, Card, KpiChart } from "../aui/kit";

/**
 * What Home shows (objective 120), each made by Spawn's pure modules
 * (home.ts, interventions.ts, coreLines.ts) from what FleetView and App
 * poll. HomeView renders from these alone.
 */
export interface HomeData {
  /** The time the models were made for (ms). */
  now: number;
  needs: NeedItem[];
  missions: MissionsToday;
  agents: AgentsNow;
  notes: NotesShown;
  allNotes: NoteRow[];
  digest: Digest;
  /** When the reader came back, or null. */
  back: number | null;
  /** figureState of /api/interventions for 24h and 7d. */
  interventions: { day: FigureState; week: FigureState };
  /** /api/core-lines: both null while the first read is out. */
  coreLines: { answer: CoreLinesAnswer | null; error: string | null };
  /** The box that types to the supervisor. */
  talk: ReactNode;
  onOpenAgent: (session: string) => void;
  onShowMissions: () => void;
}

/** A halted mission's Resume: sends the halt the item shows. */
function ResumeButton({ resume }: { resume: { mission: number; halt: number } }) {
  const [resumed, setResumed] = useState(false);
  return (
    <Button
      variant="secondary"
      size="sm"
      onClick={() => setResumed(true)}
      disabled={resumed}
      title={`Resume mission #${resume.mission} from this halt`}
      icon={<Play size={12} aria-hidden="true" />}
    >
      {resumed ? "Resumed" : "Resume"}
    </Button>
  );
}

/** A command to copy. */
function CopyCommand({ command }: { command: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <span className="inline-flex min-w-0 items-center gap-1.5">
      <code className="min-w-0 truncate rounded-chip bg-inset px-1.5 py-0.5 font-mono text-micro text-foreground select-all">
        {command}
      </code>
      <Button
        variant="ghost"
        size="sm"
        onClick={() => {
          void navigator.clipboard?.writeText(command).then(
            () => {
              setCopied(true);
              window.setTimeout(() => setCopied(false), 1_500);
            },
            () => setCopied(false),
          );
        }}
        title="Copy the command"
        icon={<Copy size={11} aria-hidden="true" />}
      >
        {copied ? "Copied" : "Copy"}
      </Button>
    </span>
  );
}

function NeedDetail({ item }: { item: NeedItem }) {
  const [open, setOpen] = useState(false);
  if (!item.detail) return null;
  return (
    <p className="mt-0.5 flex min-w-0 items-baseline text-caption text-muted-foreground">
      <span className="min-w-0 truncate">{open && item.full ? item.full : item.detail}</span>
      {item.full && (
        <button
          type="button"
          onClick={() => setOpen((value) => !value)}
          aria-expanded={open}
          className="ml-1.5 shrink-0 rounded-chip text-faint-foreground hover:text-foreground hover:underline"
        >
          {open ? "less" : "more"}
        </button>
      )}
    </p>
  );
}

function NeedsYou({ items, onOpenAgent }: { items: NeedItem[]; onOpenAgent: (session: string) => void }) {
  const act = items.filter((item) => item.tone === "act").length;
  if (items.length === 0) {
    return (
      <Card as="section">
        <div className="flex items-center gap-2 py-1">
          <CircleCheck size={16} className="shrink-0 text-success" aria-hidden="true" />
          <p className="text-caption text-muted-foreground">Nothing needs you.</p>
        </div>
      </Card>
    );
  }
  return (
    <HomeCard
      icon={<CircleAlert size={14} className={act ? "text-destructive" : undefined} />}
      title="Needs you"
      meta={<span className="tnum text-caption text-muted-foreground">{needsSummary(items)}</span>}
    >
      <ul className="divide-y divide-surface-border">
        {items.map((item) => (
          <li
            key={item.key}
            className="flex min-w-0 flex-wrap items-start gap-x-3 gap-y-2 py-2.5 first:pt-0 last:pb-0"
          >
            {item.tone === "act" ? (
              <Flag size={13} className="mt-0.5 shrink-0 text-destructive" aria-label="to act on" />
            ) : (
              <Info size={13} className="mt-0.5 shrink-0 text-faint-foreground" aria-label="to know" />
            )}
            <div className="min-w-0 flex-1">
              <div className="flex min-w-0 items-baseline gap-2">
                <span className="min-w-0 truncate text-label font-medium text-foreground">{item.title}</span>
                {item.since_ms !== null && (
                  <span className="tnum shrink-0 text-caption text-faint-foreground">
                    {sinceText(item.since_ms)}
                  </span>
                )}
              </div>
              <NeedDetail item={item} />
              {item.judge && (
                <p className="mt-0.5 min-w-0 truncate text-caption text-faint-foreground">
                  Should not have been raised?{" "}
                  <code className="rounded-chip bg-inset px-1 font-mono text-micro text-muted-foreground select-all">
                    {item.judge}
                  </code>
                </p>
              )}
            </div>
            <div className="flex min-w-0 max-w-full shrink-0 flex-wrap items-center gap-2 self-center">
              {item.command && <CopyCommand command={item.command} />}
              {item.resume && (
                <ResumeButton key={`${item.resume.mission}:${item.resume.halt}`} resume={item.resume} />
              )}
              {item.session && (
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => onOpenAgent(item.session ?? "")}
                  iconRight={<ArrowRight size={12} aria-hidden="true" />}
                >
                  Open
                </Button>
              )}
            </div>
          </li>
        ))}
      </ul>
    </HomeCard>
  );
}

function MissionsTodayCard({ model, onOpen }: { model: MissionsToday; onOpen: () => void }) {
  const quietNames = model.quiet
    .map((row) => `${row.id !== null ? `#${row.id} ` : ""}${row.name}${row.paused ? " (paused)" : ""}`)
    .join(", ");
  return (
    <HomeCard
      icon={<Target size={14} />}
      title="Missions"
      meta={<span className="text-caption text-muted-foreground">today</span>}
    >
      {model.rows.length === 0 ? (
        <p className="text-caption text-muted-foreground">No active missions with tasks right now.</p>
      ) : (
        <ul className="divide-y divide-surface-border">
          {model.rows.map((row) => (
            <li key={row.id ?? row.name}>
              <button
                type="button"
                onClick={onOpen}
                className="-mx-2 block w-[calc(100%+1rem)] rounded-control px-2 py-2.5 text-left hover:bg-surface-hover"
              >
                <div className="flex min-w-0 items-baseline gap-2">
                  <span className="tnum shrink-0 text-caption text-faint-foreground">#{row.id}</span>
                  <span className="shrink-0 text-label font-semibold text-foreground">{row.name}</span>
                  {row.paused && <Badge tone="neutral">paused</Badge>}
                  {row.halted && <Badge tone="danger">halted</Badge>}
                  <span className="tnum ml-auto shrink-0 text-caption text-muted-foreground">
                    {row.landedToday} landed today
                  </span>
                </div>
                <ul className="mt-1 space-y-0.5">
                  {row.inFlight.map((task) => (
                    <li
                      key={task.task_id ?? task.title}
                      className="flex min-w-0 items-baseline gap-2 text-caption"
                    >
                      <span className="tnum w-10 shrink-0 font-mono text-micro text-faint-foreground">
                        T{task.task_id}
                      </span>
                      <span className="min-w-0 flex-1 truncate text-foreground">
                        {task.title ?? "untitled"}
                      </span>
                      {task.conflictText && (
                        <span className="shrink-0 font-medium text-warning">{task.conflictText}</span>
                      )}
                      <span className="tnum shrink-0 text-muted-foreground">
                        {task.state}
                        {task.since_ms !== null && ` ${sinceText(task.since_ms)}`}
                      </span>
                    </li>
                  ))}
                </ul>
                {row.lastRejection && (
                  <p className="mt-1 truncate text-caption text-muted-foreground">
                    last sent back: T{row.lastRejection.task_id} {row.lastRejection.verdict}{" "}
                    {relativeTime(row.lastRejection.at_ms)}
                    {row.lastRejection.reason && <> · {row.lastRejection.reason}</>}
                  </p>
                )}
              </button>
            </li>
          ))}
        </ul>
      )}
      {(model.quiet.length > 0 || model.closed > 0) && (
        <p className="border-t border-surface-border pt-2 text-caption text-faint-foreground">
          {quietNames && `Idle: ${quietNames}`}
          {quietNames && model.closed > 0 && " · "}
          {model.closed > 0 && `${model.closed} closed`}
        </p>
      )}
    </HomeCard>
  );
}

function AgentsNowCard({ model, onOpenAgent }: { model: AgentsNow; onOpenAgent: (session: string) => void }) {
  return (
    <HomeCard
      icon={<Bot size={14} />}
      title="Working now"
      meta={<Badge tone="neutral" count={model.working.length} />}
    >
      {model.working.length === 0 ? (
        <p className="text-caption text-muted-foreground">No agent is working.</p>
      ) : (
        <ul className="divide-y divide-surface-border">
          {model.working.map((agent) => (
            <li key={agent.session_id}>
              <button
                type="button"
                onClick={() => onOpenAgent(agent.session_id)}
                className="-mx-2 grid w-[calc(100%+1rem)] grid-cols-1 items-baseline gap-x-3 rounded-control px-2 py-2 text-left hover:bg-surface-hover sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)_minmax(0,16rem)]"
              >
                <span className="truncate text-label font-medium text-foreground">{agent.name}</span>
                <span className="truncate text-caption text-muted-foreground" title={agent.task ?? undefined}>
                  {agent.task ?? "no task"}
                </span>
                <span className="tnum truncate text-caption text-foreground sm:text-right">
                  {agent.doing}
                  {agent.since_ms !== null && (
                    <span className="text-faint-foreground"> · {sinceText(agent.since_ms)}</span>
                  )}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {model.idle.length > 0 && (
        <p className="border-t border-surface-border pt-2 text-caption text-faint-foreground">
          Idle:{" "}
          {model.idle.map((agent, index) => (
            <span key={agent.session_id}>
              {index > 0 && ", "}
              <button
                type="button"
                onClick={() => onOpenAgent(agent.session_id)}
                className="rounded-chip text-muted-foreground hover:text-foreground hover:underline"
              >
                {agent.name}
              </button>
              {agent.since_ms !== null && ` ${sinceText(agent.since_ms)}`}
            </span>
          ))}
        </p>
      )}
    </HomeCard>
  );
}

function SupervisorNotes({ model, all, talk }: { model: NotesShown; all: NoteRow[]; talk: ReactNode }) {
  const [open, setOpen] = useState(false);
  const shown: Array<NotesShown["shown"][number] | NoteRow> = open ? all : model.shown;
  const counts = [
    model.more > 0 ? `${model.more} more` : null,
    model.earlier > 0 ? `${model.earlier} earlier` : null,
  ].filter((part): part is string => part !== null);
  return (
    <HomeCard
      icon={<MessageSquareText size={14} />}
      title="From the supervisor"
      meta={
        (counts.length > 0 || model.settled > 0) && (
          <Button variant="ghost" size="sm" onClick={() => setOpen((value) => !value)} aria-expanded={open}>
            {open
              ? "Show the latest"
              : counts.length > 0
                ? counts.join(" · ")
                : `${model.settled} settled`}
          </Button>
        )
      }
    >
      {shown.length === 0 ? (
        <p className="text-caption text-muted-foreground">Nothing new in the last 6 hours.</p>
      ) : (
        <ul className="divide-y divide-surface-border">
          {shown.map((note, index) => {
            const row = "tasks" in note ? note : null;
            const states = "tasks" in note ? note.tasks : note.taskStates;
            const earlier = row !== null && !row.current;
            return (
              <li key={`${note.at_ms}-${index}`} className="flex min-w-0 items-baseline gap-3 py-2 first:pt-0">
                <div className="min-w-0 flex-1">
                  <p
                    className={`text-caption ${row?.settled || earlier ? "text-muted-foreground" : "text-foreground"} ${!open ? "truncate" : ""}`}
                    title={note.text}
                  >
                    {note.text}
                  </p>
                  {(row?.settled || earlier || states) && (
                    <p className="mt-0.5 text-micro text-faint-foreground">
                      {earlier && (
                        <Badge tone="neutral" className="mr-1.5">
                          earlier
                        </Badge>
                      )}
                      {row?.settled && (
                        <Badge tone="neutral" className="mr-1.5">
                          settled
                        </Badge>
                      )}
                      {states}
                    </p>
                  )}
                </div>
                <span className="tnum shrink-0 text-caption text-faint-foreground">
                  {relativeTime(note.at_ms)}
                </span>
              </li>
            );
          })}
        </ul>
      )}
      <div className="border-t border-surface-border pt-3">{talk}</div>
    </HomeCard>
  );
}

const DIGEST_TONE: Record<string, string> = {
  landed: "text-success",
  "sent back": "text-warning",
  stopped: "text-muted-foreground",
  moved: "text-muted-foreground",
  mission: "text-info",
  alert: "text-destructive",
};

function awaySpan(ms: number): string {
  const hours = Math.round(ms / 3_600_000);
  if (hours < 48) return `${hours} h`;
  const days = Math.floor(hours / 24);
  const rest = hours % 24;
  return rest ? `${days} d ${rest} h` : `${days} d`;
}

function DigestCard({ digest, back }: { digest: Digest; back: number | null }) {
  const [open, setOpen] = useState(false);
  const title = digest.away
    ? `Since you were away · ${awaySpan((back ?? Date.now()) - digest.since_ms)}`
    : "Today";
  return (
    <Card as="section">
      <button
        type="button"
        onClick={() => setOpen((value) => !value)}
        aria-expanded={open}
        className="-m-2 flex min-h-10 w-[calc(100%+1rem)] items-center gap-2 rounded-control px-2 text-left hover:bg-surface-hover"
      >
        <History size={14} className="shrink-0 text-faint-foreground" aria-hidden="true" />
        <span className="shrink-0 text-label font-medium text-foreground">{title}</span>
        <span className="tnum min-w-0 truncate text-caption text-muted-foreground">
          {digest.landed} landed · {digest.sentBack} sent back · {digest.alerts} alert
          {digest.alerts === 1 ? "" : "s"}
        </span>
        <span className="ml-auto shrink-0 text-caption text-muted-foreground">{open ? "Hide" : "Show"}</span>
      </button>
      {open &&
        (digest.bands.length === 0 ? (
          <p className="border-t border-surface-border pt-3 text-caption text-faint-foreground">
            Nothing happened in this window.
          </p>
        ) : (
          <div className="-mx-4 -mb-4 max-h-96 overflow-y-auto border-t border-surface-border pb-2">
            {digest.bands.map((band) => (
              <section key={band.label} aria-label={band.label}>
                <h3 className="sticky top-0 bg-surface px-4 pt-2.5 pb-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
                  {band.label}
                  <span className="tnum ml-1.5 font-normal tracking-normal">{band.entries.length}</span>
                </h3>
                <ul className="divide-y divide-surface-border">
                  {band.entries.map((entry, index) => (
                    <li
                      key={`${entry.at_ms}-${index}`}
                      className="flex min-w-0 items-baseline gap-3 px-4 py-1.5 text-caption"
                    >
                      <span className="tnum w-16 shrink-0 whitespace-nowrap text-faint-foreground">
                        {new Date(entry.at_ms).toLocaleTimeString([], {
                          hour: "2-digit",
                          minute: "2-digit",
                        })}
                      </span>
                      <span className={`w-16 shrink-0 font-medium ${DIGEST_TONE[entry.kind] ?? ""}`}>
                        {entry.kind}
                      </span>
                      <span className="min-w-0 flex-1 truncate text-foreground" title={entry.text}>
                        {entry.text}
                      </span>
                    </li>
                  ))}
                </ul>
              </section>
            ))}
          </div>
        ))}
    </Card>
  );
}

const HINT =
  "Human interventions per agent-hour: each time a person stepped in (a command, a pause, a resume, a task they assigned, a cancel and reassign), divided by the hours agents ran. A command refused and sent again is one intervention; its retries are not counted. Lower is better.";

const OUTCOME_TONE: Record<string, string> = {
  taken: "text-success",
  failed: "text-warning",
  pending: "text-muted-foreground",
};

function Figure({ label, state }: { label: string; state: FigureState }) {
  const [open, setOpen] = useState(false);
  if (state.kind !== "view") {
    return (
      <div className="min-w-0">
        <div className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
          {label}
        </div>
        {state.kind === "failed" ? (
          <p className="mt-1 break-words text-caption text-warning" role="status">
            Could not read the interventions: {state.reason}
          </p>
        ) : (
          <div className="mt-1">
            <LoadingLines label={`Loading ${label.toLowerCase()}`} lines={2} />
          </div>
        )}
      </div>
    );
  }
  const { view, stale } = state;
  return (
    <div className="min-w-0">
      <div className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
        {label}
      </div>
      <div className="mt-1 flex flex-wrap items-baseline gap-x-2 gap-y-0.5" tabIndex={0} title={HINT}>
        <span className="tnum text-display-sm leading-none font-semibold tracking-tight text-foreground">
          {view.figure}
        </span>
        <span className="text-caption text-muted-foreground">per agent-hour</span>
      </div>
      <div className="mt-1 text-caption text-muted-foreground">
        <span className="tnum">{view.count}</span>
        {view.retries && <span className="tnum text-faint-foreground"> · {view.retries}</span>}
      </div>
      {stale && (
        <p className="mt-1 break-words text-caption text-warning" role="status">
          The last read failed: {stale}
        </p>
      )}
      {view.rows.length > 0 && (
        <button
          type="button"
          onClick={() => setOpen((value) => !value)}
          aria-expanded={open}
          className="mt-1.5 flex items-center gap-1 rounded-control px-1 py-0.5 text-caption text-muted-foreground hover:bg-surface-hover hover:text-foreground"
        >
          <ChevronRight
            size={12}
            aria-hidden="true"
            className={`transition-transform motion-reduce:transition-none ${open ? "rotate-90" : ""}`}
          />
          Which interventions
        </button>
      )}
      {open && (
        <ul className="mt-1 space-y-0.5">
          {view.rows.map((row, index) => (
            <li
              key={`${row.kind}:${row.commands}:${index}`}
              className="flex min-w-0 items-baseline gap-2 text-caption"
            >
              <span className="shrink-0 font-mono text-faint-foreground">{row.kind}</span>
              {row.who && (
                <span
                  className="max-w-[12rem] shrink-0 truncate font-mono text-muted-foreground"
                  title={row.who}
                >
                  {row.who}
                </span>
              )}
              <span className="min-w-0 truncate text-foreground" title={row.line}>
                {row.line}
              </span>
              {row.commands && (
                <span className="tnum shrink-0 text-faint-foreground" title="The commands of this intervention">
                  {row.commands}
                </span>
              )}
              {row.outcome && (
                <span className={`ml-auto shrink-0 ${OUTCOME_TONE[row.outcome] ?? "text-muted-foreground"}`}>
                  {row.outcome}
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function InterventionsCard({ day, week }: { day: FigureState; week: FigureState }) {
  const states = { "24h": day, "7d": week } as const;
  const windows = [
    { id: "24h", label: "Last 24 h" },
    { id: "7d", label: "Last 7 days" },
  ] as const;
  return (
    <HomeCard icon={<Hand size={14} />} title="Human interventions">
      <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
        {windows.map((window) => (
          <Figure key={window.id} label={window.label} state={states[window.id]} />
        ))}
      </div>
    </HomeCard>
  );
}

const TONE: Record<CoreMark["tone"], string> = {
  plain: "text-foreground",
  warning: "text-warning",
  muted: "text-faint-foreground",
};

/** A core line's north star on the kit's KPI chart (objective 120). */
function NorthStarChart({ mark, figure }: { mark: CoreMark; figure: CoreFigure | undefined }) {
  const trend = figure?.trend ?? [];
  const unit = figure?.unit ?? "count";
  return (
    <KpiChart
      title={mark.name}
      value={mark.value}
      labels={trend.map((point) => point.day.slice(5))}
      tooltipLabels={trend.map((point) => point.day)}
      series={[
        {
          label: mark.name,
          color: "var(--aui-primary)",
          values: trend.map((point) => point.value),
        },
      ]}
      format={(value) => unitWords(unit, value)}
      footer={mark.range}
      emptyText="no trend yet: fewer than two days sampled"
    />
  );
}

function Guardrail({ mark }: { mark: CoreMark }) {
  return (
    <li
      className={`min-w-0 rounded-md border px-2 py-1 ${
        mark.tone === "warning" ? "border-warning/40 bg-wait-tint" : "border-surface-border"
      }`}
      title={`${mark.name}: ${mark.value} (${mark.range})`}
    >
      <div className="truncate text-micro text-muted-foreground">{mark.name}</div>
      <div className={`tnum truncate text-caption font-medium ${TONE[mark.tone]}`}>{mark.value}</div>
      <div className="truncate text-micro text-faint-foreground">{mark.range}</div>
    </li>
  );
}

function CoreLinesCard({
  answer,
  error,
  now,
}: {
  answer: CoreLinesAnswer | null;
  error: string | null;
  now: number;
}) {
  const view = answer ? coreLinesView(answer, now) : null;
  return (
    <HomeCard icon={<Activity size={14} />} title="Core lines">
      {!view ? (
        error ? (
          <p className="text-caption text-faint-foreground" role="status">
            Could not read the core lines: {error}
          </p>
        ) : (
          <LoadingLines label="Loading the core lines" />
        )
      ) : (
        <>
          {view.notice && (
            <p className="break-words text-caption text-warning" role="status">
              {view.notice}
            </p>
          )}
          {view.pending.length > 0 && (
            <div className="space-y-0.5 text-caption text-faint-foreground">
              {view.pending.map((line) => (
                <p key={line} className="break-words">
                  {line}
                </p>
              ))}
            </div>
          )}
          <ul className="divide-y divide-surface-border">
            {view.rows.map((row, index) => {
              const line = answer?.lines?.[index];
              return (
                <li
                  key={row.line}
                  className={`min-w-0 py-3 first:pt-0 last:pb-0 ${
                    row.north_star.tone === "warning" ? "border-l-2 border-l-warning pl-3" : ""
                  }`}
                >
                  <div className="mb-2 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
                    {row.line}
                  </div>
                  <div className="grid min-w-0 grid-cols-1 gap-3 lg:grid-cols-[minmax(0,460px)_minmax(0,1fr)]">
                    <NorthStarChart mark={row.north_star} figure={line?.north_star} />
                    {row.guardrails.length > 0 && (
                      <ul className="grid grid-cols-1 gap-1.5 sm:grid-cols-2">
                        {row.guardrails.map((mark) => (
                          <Guardrail key={mark.name} mark={mark} />
                        ))}
                      </ul>
                    )}
                  </div>
                </li>
              );
            })}
          </ul>
          {view.drills.length > 0 && (
            <ul className="mt-2 space-y-0.5 border-t border-surface-border pt-2" aria-label="Restore drills">
              {view.drills.map((drill, at) => (
                <li
                  key={`${at}:${drill.name}`}
                  className="flex min-w-0 items-baseline gap-2 text-caption"
                  title={drill.detail !== "" ? drill.detail : undefined}
                >
                  <span className="min-w-0 truncate text-muted-foreground">{drill.name}</span>
                  <span className={`tnum ml-auto shrink-0 ${TONE[drill.tone]}`}>{drill.text}</span>
                </li>
              ))}
            </ul>
          )}
        </>
      )}
    </HomeCard>
  );
}

/**
 * Home's blocks, in the order the owner asks (design-ui-information.md §3,
 * layout A), on affectUI's components: from its props only, with no fetch,
 * no poll and no effect needed for its first paint, so it renders on a
 * server as in the browser.
 */
export function HomeView(props: HomeData) {
  return (
    <div className="flex flex-col gap-4">
      <NeedsYou items={props.needs} onOpenAgent={props.onOpenAgent} />
      <MissionsTodayCard model={props.missions} onOpen={props.onShowMissions} />
      <AgentsNowCard model={props.agents} onOpenAgent={props.onOpenAgent} />
      <SupervisorNotes model={props.notes} all={props.allNotes} talk={props.talk} />
      <DigestCard digest={props.digest} back={props.back} />
      <InterventionsCard day={props.interventions.day} week={props.interventions.week} />
      <CoreLinesCard answer={props.coreLines.answer} error={props.coreLines.error} now={props.now} />
    </div>
  );
}
