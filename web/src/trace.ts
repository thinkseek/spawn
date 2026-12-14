// Pure span derivation for the trace view: pairs session_seq-ordered start/end events
// into nested spans (command → execution → turn → tool) and attaches point markers.
import type { TimelineEvent } from "./api";
import { commandHead, commandSummary } from "./commands.ts";

export type SpanKind = "command" | "execution" | "turn" | "tool";
export type SpanState = "closed" | "open" | "orphan";

export interface TraceMarker {
  at: number;
  event: TimelineEvent;
  failed: boolean;
}

export interface Span {
  id: string;
  kind: SpanKind;
  label: string;
  start: number;
  end: number | null;
  state: SpanState;
  failed: boolean;
  outcome: string | null;
  summary: string | null;
  summaryWhole: boolean;
  parentId: string | null;
  depth: number;
  childIds: string[];
  executionId: string | null;
  startEvent: TimelineEvent | null;
  endEvent: TimelineEvent | null;
  markers: TraceMarker[];
}

export interface Trace {
  spans: Span[];
  byId: Map<string, Span>;
  markers: TraceMarker[];
  start: number;
  end: number;
  openCount: number;
}

export interface KnownExecution {
  execution_id: string;
  engine: string | null;
  started_at_ms: number;
  ended_at_ms: number | null;
  cause: string | null;
  restart_of?: string | null;
}

export interface RestartLink {
  of: string | null;
  by: string | null;
}
export interface KnownCommand {
  principal: string;
  action: string;
  text: string | null;
}
export interface SpanRow {
  span: Span;
  run: Span[];
  unfolded: boolean;
}

const FAILURE = /fail|error|lost|crash|conflict/i;

const field = (detail: unknown, key: string): unknown =>
  detail && typeof detail === "object" && !Array.isArray(detail)
    ? (detail as Record<string, unknown>)[key]
    : undefined;

function text(detail: unknown, key: string): string | null {
  const value = field(detail, key);
  if (typeof value === "string" && value !== "") return value;
  return typeof value === "number" && Number.isFinite(value) ? String(value) : null;
}

export const isFailureEvent = (event: TimelineEvent): boolean =>
  FAILURE.test(event.event_name) ||
  (event.event_name === "execution.ended" && text(event.detail, "cause") === "lost");

const compareEvents = (a: TimelineEvent, b: TimelineEvent): number =>
  a.session_seq - b.session_seq || a.event_id - b.event_id;

class Pending<T> {
  private queues = new Map<string, T[]>();
  push(key: string, value: T) {
    const q = this.queues.get(key);
    if (q) q.push(value);
    else this.queues.set(key, [value]);
  }
  shift(key: string): T | undefined {
    const q = this.queues.get(key);
    const v = q?.shift();
    if (q && q.length === 0) this.queues.delete(key);
    return v;
  }
  drain(match: (value: T) => boolean): T[] {
    const out: T[] = [];
    for (const [key, q] of this.queues) {
      const keep = q.filter((v) => !match(v));
      out.push(...q.filter(match));
      if (keep.length === 0) this.queues.delete(key);
      else this.queues.set(key, keep);
    }
    return out;
  }
  values(): T[] {
    return [...this.queues.values()].flat();
  }
}

export function restartLinks(executions: readonly KnownExecution[]): Map<string, RestartLink> {
  const links = new Map<string, RestartLink>();
  const at = (id: string) => {
    let link = links.get(id);
    if (!link) {
      link = { of: null, by: null };
      links.set(id, link);
    }
    return link;
  };
  for (const ex of executions) {
    if (!ex.restart_of) continue;
    at(ex.execution_id).of = ex.restart_of;
    at(ex.restart_of).by = ex.execution_id;
  }
  return links;
}

const shortExecution = (id: string): string => (id.length > 12 ? `…${id.slice(-8)}` : id);

export function restartWords(link: RestartLink | undefined): string | null {
  if (!link) return null;
  const words = [
    link.of ? `restart of ${shortExecution(link.of)}` : null,
    link.by ? `restarted as ${shortExecution(link.by)}` : null,
  ].filter((w): w is string => w !== null);
  return words.length > 0 ? words.join(" · ") : null;
}

const makeSpan = (
  id: string,
  kind: SpanKind,
  label: string,
  start: number,
  parentId: string | null,
  executionId: string | null,
  startEvent: TimelineEvent | null,
): Span => ({
  id,
  kind,
  label,
  start,
  end: null,
  state: "open",
  failed: false,
  outcome: null,
  summary: null,
  summaryWhole: false,
  parentId,
  depth: 0,
  childIds: [],
  executionId,
  startEvent,
  endEvent: null,
  markers: [],
});

export function deriveTrace(
  input: TimelineEvent[],
  now: number,
  executions: readonly KnownExecution[] = [],
  commands: ReadonlyMap<string, KnownCommand> = new Map(),
  to: string | null = null,
): Trace {
  const events = [...input].sort(compareEvents);
  const spans: Span[] = [];
  const byId = new Map<string, Span>();
  const sessionMarkers: TraceMarker[] = [];

  const register = (span: Span) => {
    spans.push(span);
    byId.set(span.id, span);
    return span;
  };
  const open = (
    kind: SpanKind,
    label: string,
    event: TimelineEvent,
    parentId: string | null,
  ): Span =>
    register(
      makeSpan(
        `${kind}:${event.event_id}`,
        kind,
        label,
        event.recorded_at_ms,
        parentId,
        event.execution_id,
        event,
      ),
    );
  const close = (span: Span, event: TimelineEvent) => {
    span.end = Math.max(span.start, event.recorded_at_ms);
    span.endEvent = event;
    span.state = "closed";
    applyEnd(span, event);
  };
  const orphan = (
    kind: SpanKind,
    label: string,
    event: TimelineEvent,
    parentId: string | null,
  ): Span => {
    const span = open(kind, label, event, parentId);
    span.startEvent = null;
    span.end = span.start;
    span.endEvent = event;
    span.state = "orphan";
    applyEnd(span, event);
    return span;
  };

  const executionSpan = new Map<string, Span>();
  const turnCount = new Map<string, number>();
  const openTurns = new Map<string, Span[]>();
  const execKey = (e: TimelineEvent) => e.execution_id ?? "";
  const commandSpan = new Map<string, Span>();
  const pendingTools = new Pending<Span>();
  const earlyToolEnds = new Pending<TimelineEvent>();
  const pendingCommands = new Pending<Span>();
  const pendingIds = new Map<Span, string>();
  const earlyCommandEnds = new Pending<TimelineEvent>();
  const earlyExecutionEnds = new Map<string, TimelineEvent>();
  const currentTurn = (key: string) => openTurns.get(key)?.at(-1) ?? null;

  const seeded = new Map<string, KnownExecution>();
  const started = new Set(
    events.filter((e) => e.event_name === "execution.started").map((e) => e.execution_id),
  );
  const inWindow = new Set(events.map((e) => e.execution_id));
  for (const ex of executions) {
    const id = ex.execution_id;
    if (started.has(id) || !inWindow.has(id)) continue;
    const span = register(
      makeSpan(
        `execution:${id}`,
        "execution",
        ex.engine ? `execution · ${ex.engine}` : "execution",
        ex.started_at_ms,
        null,
        id,
        null,
      ),
    );
    executionSpan.set(id, span);
    seeded.set(id, ex);
  }

  const innermost = (e: TimelineEvent): Span | null => {
    const turn = currentTurn(execKey(e));
    if (turn) return turn;
    if (e.execution_id) {
      const ex = executionSpan.get(e.execution_id);
      if (ex) return ex;
    }
    const cid = text(e.detail, "command_id");
    return cid ? (commandSpan.get(cid) ?? null) : null;
  };
  const mark = (e: TimelineEvent, on: Span | null) => {
    const m: TraceMarker = { at: e.recorded_at_ms, event: e, failed: isFailureEvent(e) };
    if (on) on.markers.push(m);
    else sessionMarkers.push(m);
  };
  const executionParent = (e: TimelineEvent) => {
    const cid = text(e.detail, "command_id");
    return (cid && commandSpan.get(cid)?.id) || null;
  };
  const turnParent = (e: TimelineEvent) =>
    (e.execution_id && executionSpan.get(e.execution_id)?.id) || null;
  const toolParent = (e: TimelineEvent) => currentTurn(execKey(e))?.id ?? turnParent(e);

  for (const event of events) {
    const key = execKey(event);
    switch (event.event_name) {
      case "command.accepted": {
        const id = text(event.detail, "command_id");
        if (!id) break;
        const known = commands.get(id);
        const span = open(
          "command",
          known ? commandHead(known.principal, known.action, to) : `command ${id}`,
          event,
          null,
        );
        if (known) span.summary = commandSummary(known.action, known.text);
        if (known?.action === "key") {
          const ahead = pendingCommands
            .values()
            .filter((p) => commands.get(pendingIds.get(p) ?? "")?.action === "input").length;
          if (ahead > 0)
            span.summary = `${span.summary ?? "key"} · ahead of ${ahead} waiting input${ahead === 1 ? "" : "s"}`;
        }
        commandSpan.set(id, span);
        pendingIds.set(span, id);
        const early = earlyCommandEnds.shift(id);
        if (early) close(span, early);
        else pendingCommands.push(id, span);
        continue;
      }
      case "command.finished": {
        const id = text(event.detail, "command_id");
        if (!id) break;
        const span = pendingCommands.shift(id);
        if (span) close(span, event);
        else earlyCommandEnds.push(id, event);
        continue;
      }
      case "execution.started": {
        if (!event.execution_id) break;
        const engine = text(event.detail, "engine");
        const span = open(
          "execution",
          engine ? `execution · ${engine}` : "execution",
          event,
          executionParent(event),
        );
        executionSpan.set(event.execution_id, span);
        const early = earlyExecutionEnds.get(event.execution_id);
        if (early) {
          earlyExecutionEnds.delete(event.execution_id);
          close(span, early);
        }
        continue;
      }
      case "execution.ended": {
        if (event.source !== "bridge" || !event.execution_id) break;
        const span = executionSpan.get(event.execution_id);
        if (span && span.state === "open") {
          close(span, event);
          const unfinished = (s: Span) => {
            s.end = Math.max(s.start, event.recorded_at_ms);
            s.state = "closed";
            s.outcome = "unfinished";
          };
          for (const turn of openTurns.get(key) ?? []) unfinished(turn);
          openTurns.delete(key);
          for (const tool of pendingTools.drain((p) => p.executionId === event.execution_id))
            unfinished(tool);
        } else if (!span) earlyExecutionEnds.set(event.execution_id, event);
        else mark(event, span);
        continue;
      }
      case "message.received": {
        const index = (turnCount.get(key) ?? 0) + 1;
        turnCount.set(key, index);
        const span = open(
          "turn",
          seeded.has(key) ? "turn" : `turn ${index}`,
          event,
          turnParent(event),
        );
        const turns = openTurns.get(key);
        if (turns) turns.push(span);
        else openTurns.set(key, [span]);
        continue;
      }
      case "turn.stopped":
      case "turn.failed": {
        const turns = openTurns.get(key);
        const span = turns?.pop();
        if (turns && turns.length === 0) openTurns.delete(key);
        if (span) close(span, event);
        else orphan("turn", "turn", event, turnParent(event));
        continue;
      }
      case "tool.started": {
        const id = text(event.detail, "tool_use_id");
        const span = open(
          "tool",
          text(event.detail, "tool_name") ?? "tool",
          event,
          toolParent(event),
        );
        span.summary = text(event.detail, "summary");
        span.summaryWhole = span.summary !== null && field(event.detail, "summary_whole") === true;
        if (!id) continue;
        const early = earlyToolEnds.shift(id);
        if (early) close(span, early);
        else pendingTools.push(id, span);
        continue;
      }
      case "tool.completed":
      case "tool.failed": {
        const id = text(event.detail, "tool_use_id");
        if (!id) break;
        const span = pendingTools.shift(id);
        if (span) close(span, event);
        else earlyToolEnds.push(id, event);
        continue;
      }
    }
    mark(event, innermost(event));
  }

  for (const [id, ex] of seeded) {
    const span = executionSpan.get(id);
    if (span && span.state === "open" && ex.ended_at_ms !== null) {
      span.end = Math.max(span.start, ex.ended_at_ms);
      span.state = "closed";
      span.outcome = ex.cause;
      span.failed = ex.cause === "lost";
    }
  }
  for (const e of earlyToolEnds.values()) orphan("tool", "tool", e, toolParentAt(e, spans));
  for (const e of earlyCommandEnds.values())
    orphan("command", `command ${text(e.detail, "command_id") ?? "?"}`, e, null);
  for (const e of earlyExecutionEnds.values()) orphan("execution", "execution", e, null);

  const restarts = restartLinks(executions);
  for (const span of spans) {
    if (span.kind !== "execution" || !span.executionId) continue;
    const words = restartWords(restarts.get(span.executionId));
    if (words) span.label = `${span.label} · ${words}`;
  }

  const roots: Span[] = [];
  for (const span of spans) {
    const parent = span.parentId ? byId.get(span.parentId) : undefined;
    if (parent) parent.childIds.push(span.id);
    else {
      span.parentId = null;
      roots.push(span);
    }
  }
  const byStart = (a: Span, b: Span) => a.start - b.start || logOrder(a) - logOrder(b);
  const ordered: Span[] = [];
  const visit = (span: Span, depth: number) => {
    span.depth = depth;
    ordered.push(span);
    const children = span.childIds.map((id) => byId.get(id)!).sort(byStart);
    span.childIds = children.map((c) => c.id);
    for (const c of children) visit(c, depth + 1);
  };
  for (const root of roots.sort(byStart)) visit(root, 0);

  let start = Infinity;
  let end = -Infinity;
  for (const e of events) {
    start = Math.min(start, e.recorded_at_ms);
    end = Math.max(end, e.recorded_at_ms);
  }
  const openCount = ordered.filter((s) => s.state === "open").length;
  if (openCount > 0) end = Math.max(end, now);
  if (!Number.isFinite(start)) {
    start = now;
    end = now;
  }
  return { spans: ordered, byId, markers: sessionMarkers, start, end, openCount };
}

const logOrder = (span: Span): number => (span.startEvent ?? span.endEvent)?.session_seq ?? 0;

function toolParentAt(event: TimelineEvent, spans: Span[]): string | null {
  let best: Span | null = null;
  for (const s of spans) {
    if (s.executionId !== event.execution_id || (s.kind !== "turn" && s.kind !== "execution"))
      continue;
    if (s.start > event.recorded_at_ms || (s.end !== null && s.end < event.recorded_at_ms))
      continue;
    if (!best || (best.kind === "execution" && s.kind === "turn")) best = s;
  }
  return best?.id ?? null;
}

function applyEnd(span: Span, event: TimelineEvent) {
  switch (event.event_name) {
    case "tool.failed":
      span.failed = true;
      span.outcome = toolOutcome(text(event.detail, "error"));
      break;
    case "turn.failed":
      span.failed = true;
      span.outcome = text(event.detail, "error") ?? "failed";
      break;
    case "execution.ended": {
      const cause = text(event.detail, "cause");
      span.outcome = cause;
      span.failed = cause === "lost";
      break;
    }
    case "command.finished":
      if (field(event.detail, "succeeded") === false) {
        span.failed = true;
        span.outcome = text(event.detail, "error") ?? "failed";
      }
      break;
  }
}

export const spanEnd = (span: Span, now: number): number => span.end ?? Math.max(span.start, now);

export function chainOf(trace: Trace, id: string): Set<string> {
  const chain = new Set<string>();
  let cursor = trace.byId.get(id);
  while (cursor) {
    chain.add(cursor.id);
    cursor = cursor.parentId ? trace.byId.get(cursor.parentId) : undefined;
  }
  const stack = [id];
  while (stack.length > 0) {
    const span = trace.byId.get(stack.pop()!);
    if (!span) continue;
    chain.add(span.id);
    stack.push(...span.childIds);
  }
  return chain;
}

export function spanEvents(span: Span): TimelineEvent[] {
  const events = span.markers.map((m) => m.event);
  if (span.startEvent) events.push(span.startEvent);
  if (span.endEvent) events.push(span.endEvent);
  return events.sort(compareEvents);
}

export function visibleSpans(trace: Trace, collapsed: Set<string>): Span[] {
  const out: Span[] = [];
  let hiddenBelow: number | null = null;
  for (const span of trace.spans) {
    if (hiddenBelow !== null && span.depth > hiddenBelow) continue;
    hiddenBelow = null;
    out.push(span);
    if (collapsed.has(span.id) && span.childIds.length > 0) hiddenBelow = span.depth;
  }
  return out;
}

export function toolOutcome(error: string | null): string {
  const first = error
    ?.split("\n")
    .map((l) => l.trim())
    .find((l) => l !== "");
  if (!first) return "failed";
  const exit = /^(?:Error:\s*)?Exit code (\d+)\b/i.exec(first);
  return exit ? `exit ${exit[1]}` : first;
}

const BASH_CHARS = 80;
const PATH_TOOLS = new Set(["Edit", "MultiEdit", "Write", "Read", "NotebookEdit"]);

export function shortPath(path: string): string {
  const named = path.split("/").filter((p) => p !== "");
  if (named.length <= 3) return path;
  return `${path.startsWith("/") ? `/${named[0]}` : named[0]}/…/${named[named.length - 1]}`;
}

export function shortSummary(tool: string, summary: string): string {
  if (PATH_TOOLS.has(tool)) return shortPath(summary);
  if (tool !== "Bash") return summary;
  const cmd = commandProper(summary);
  return cmd.length > BASH_CHARS ? `${cmd.slice(0, BASH_CHARS - 1)}…` : cmd;
}

const LEADING_CD = /^cd\s+(?:"[^"]*"|'[^']*'|\S+)\s*(?:&&|;)\s*/;
const NAME = /^[A-Za-z_][A-Za-z0-9_]*=/;

function valueLength(value: string): number {
  if (value.startsWith("$(")) {
    let depth = 0;
    for (let i = 0; i < value.length; i += 1) {
      if (value[i] === "(") depth += 1;
      else if (value[i] === ")" && (depth -= 1) === 0) return i + 1;
    }
    return value.length;
  }
  const quote = value[0];
  if (quote === '"' || quote === "'") {
    const close = value.indexOf(quote, 1);
    return close < 0 ? value.length : close + 1;
  }
  return /^[^\s;&|]*/.exec(value)?.[0].length ?? 0;
}

export function commandProper(summary: string): string {
  let rest = summary;
  const programs = new Map<string, string>();
  for (;;) {
    const cd = LEADING_CD.exec(rest);
    if (cd) {
      rest = rest.slice(cd[0].length);
      continue;
    }
    const name = NAME.exec(rest);
    if (!name) break;
    const value = rest.slice(name[0].length);
    const len = valueLength(value);
    const after = value.slice(len);
    const sep = /^\s*(?:&&|;)\s*|^\s+/.exec(after);
    if (!sep || after.slice(sep[0].length) === "") break;
    const word = value.slice(0, len).replace(/^["']|["']$/g, "");
    if (/^[^\s$`]*\/[^\s$`/]+$/.test(word))
      programs.set(name[0].slice(0, -1), word.slice(word.lastIndexOf("/") + 1));
    rest = after.slice(sep[0].length);
  }
  if (rest === "") return summary;
  return rest.replace(
    /\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?/g,
    (whole, v: string) => programs.get(v) ?? whole,
  );
}

export function rowText(span: Span, trace?: Trace, locale: "zh" | "en" = "en"): string {
  const zh = locale === "zh";
  switch (span.kind) {
    case "tool":
      return span.summary
        ? `${span.label} · ${shortSummary(span.label, span.summary)}`
        : span.label;
    case "command":
      return span.summary ? `${span.label} · ${span.summary}` : span.label;
    case "turn": {
      const turn = /^turn(?: (\d+))?$/.exec(span.label);
      const label = zh && turn ? (turn[1] ? `第 ${turn[1]} 轮` : "轮次") : span.label;
      if (!trace) return label;
      const tools = span.childIds.filter((id) => trace.byId.get(id)?.kind === "tool").length;
      return tools === 0
        ? label
        : zh
          ? `${label} · ${tools} 个工具`
          : `${label} · ${tools} tool${tools === 1 ? "" : "s"}`;
    }
    case "execution": {
      const label = zh ? span.label.replace(/^execution\b/, "执行") : span.label;
      return span.state === "open" ? `${label} · ${zh ? "运行中" : "running"}` : label;
    }
  }
}

const sameSender = (a: Span, b: Span): boolean =>
  a.kind === "command" &&
  b.kind === "command" &&
  a.label === b.label &&
  !a.label.startsWith("command ") &&
  a.childIds.length === 0 &&
  b.childIds.length === 0 &&
  a.state === "closed" &&
  b.state === "closed" &&
  a.failed === b.failed;

const sameCall = (a: Span, b: Span): boolean =>
  a.kind === "command" || b.kind === "command"
    ? sameSender(a, b)
    : a.kind === "tool" &&
      b.kind === "tool" &&
      a.parentId === b.parentId &&
      a.label === b.label &&
      a.summaryWhole &&
      b.summaryWhole &&
      a.summary === b.summary &&
      a.failed === b.failed &&
      a.outcome === b.outcome &&
      a.state !== "open" &&
      b.state !== "open";

export function foldRuns(spans: Span[], unfolded: Set<string>): SpanRow[] {
  const rows: SpanRow[] = [];
  for (let i = 0; i < spans.length; ) {
    const span = spans[i];
    let next = i + 1;
    while (next < spans.length && sameCall(span, spans[next])) next += 1;
    const run = spans.slice(i, next);
    const open = run.length > 1 && unfolded.has(span.id);
    rows.push({ span, run, unfolded: open });
    if (open)
      for (const call of run.slice(1)) rows.push({ span: call, run: [call], unfolded: false });
    i = next;
  }
  return rows;
}

export const runEnd = (run: Span[], now: number): number =>
  Math.max(...run.map((s) => spanEnd(s, now)));

export function recentToolRows(events: TimelineEvent[], now: number, count = 8): SpanRow[] {
  const tools = deriveTrace(events, now)
    .spans.filter((s) => s.kind === "tool")
    .sort((a, b) => a.start - b.start || logOrder(a) - logOrder(b));
  return foldRuns(tools, new Set()).slice(-count);
}
