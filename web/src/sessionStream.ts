// Pure sequential Step-Stream derivation from `/api/sessions/<id>` timeline events.
import type { TimelineEvent } from "./api.ts";
import { commandSummary } from "./commands.ts";
import { deriveTrace, type KnownCommand, type KnownExecution, type Span } from "./trace.ts";

export type StreamStepKind =
  | "prompt"
  | "thinking"
  | "assistant"
  | "file_edit"
  | "file_read"
  | "shell"
  | "tool"
  | "checkpoint"
  | "job"
  | "error"
  | "system";
export type StreamFilter = "all" | "key" | "issues";
export type RepeatPattern = "consecutive" | "alternating";

export interface StreamStep {
  id: string;
  index: number;
  kind: StreamStepKind;
  title: string;
  summary: string | null;
  body: string | null;
  startMs: number;
  endMs: number | null;
  durationMs: number | null;
  status: "ok" | "running" | "failed";
  outcome: string | null;
  slow: boolean;
  repeatedCount: number;
  repeatPattern: RepeatPattern | null;
  events: TimelineEvent[];
}

export interface StreamTurn {
  id: string;
  turnNumber: number;
  executionId: string | null;
  startMs: number;
  endMs: number | null;
  durationMs: number | null;
  status: "ok" | "running" | "failed";
  prompt: string | null;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  steps: StreamStep[];
  coarseOnly: boolean;
}

export interface StreamSummary {
  totalTurns: number;
  totalSteps: number;
  fileEdits: number;
  fileReads: number;
  shellRuns: number;
  toolCalls: number;
  failedSteps: number;
  slowSteps: number;
  repeatedSteps: number;
  coarseTurns: number;
  totalDurationMs: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
}

export interface SessionStreamModel {
  turns: StreamTurn[];
  summary: StreamSummary;
}

export const SLOW_STEP_MS = 30_000;

const FILE_EDIT_TOOLS = new Set([
  "edit",
  "write",
  "multiedit",
  "notebookedit",
  "edit_file",
  "write_file",
  "replace_file_content",
  "multi_replace_file_content",
  "write_to_file",
  "apply_patch",
]);
const FILE_READ_TOOLS = new Set([
  "read",
  "glob",
  "grep",
  "ls",
  "read_file",
  "view_file",
  "view_file_outline",
  "view_code_item",
  "grep_search",
  "find_by_name",
  "list_dir",
]);
const SHELL_TOOLS = new Set([
  "bash",
  "run_command",
  "local_shell_call",
  "exec_command",
  "shell",
  "shell_command",
  "command_status",
]);
const FINE_STEP_KINDS = new Set<StreamStepKind>([
  "thinking",
  "assistant",
  "file_edit",
  "file_read",
  "shell",
  "tool",
  "checkpoint",
  "job",
]);
const KEY_STEP_KINDS = new Set<StreamStepKind>([
  "prompt",
  "thinking",
  "assistant",
  "file_edit",
  "shell",
  "checkpoint",
  "error",
]);

export function classifyToolCategory(
  toolName: string,
): "file_edit" | "file_read" | "shell" | "tool" {
  const key = toolName.trim().toLowerCase();
  if (FILE_EDIT_TOOLS.has(key)) return "file_edit";
  if (FILE_READ_TOOLS.has(key)) return "file_read";
  if (SHELL_TOOLS.has(key)) return "shell";
  return "tool";
}

const detailObj = (d: unknown): Record<string, unknown> | null =>
  d && typeof d === "object" && !Array.isArray(d) ? (d as Record<string, unknown>) : null;

function strField(detail: unknown, ...keys: string[]): string | null {
  const obj = detailObj(detail);
  if (!obj) return null;
  for (const k of keys) {
    const v = obj[k];
    if (typeof v === "string" && v.trim() !== "") return v.trim();
  }
  return null;
}

function numField(detail: unknown, key: string): number {
  const val = detailObj(detail)?.[key];
  return typeof val === "number" && Number.isFinite(val) ? val : 0;
}

function firstLine(text: string | null, maxLen = 140): string | null {
  const trimmed = text?.trim();
  if (!trimmed) return null;
  const line = trimmed.split(/\r?\n/, 1)[0] ?? trimmed;
  return line.length > maxLen ? `${line.slice(0, maxLen - 1)}…` : line;
}

const extractBody = (event: TimelineEvent | null): string | null =>
  event
    ? strField(
        event.detail,
        "output_preview",
        "thinking",
        "reasoning",
        "content",
        "text",
        "prompt",
        "message",
        "error",
        "reason",
      )
    : null;

interface RawStep {
  id: string;
  kind: StreamStepKind;
  title: string;
  summary: string | null;
  body: string | null;
  startMs: number;
  endMs: number | null;
  durationMs: number | null;
  status: "ok" | "running" | "failed";
  outcome: string | null;
  events: TimelineEvent[];
  seq: number;
}

const pointStep = (
  event: TimelineEvent,
  kind: StreamStepKind,
  title: string,
  summary: string | null,
  body: string | null,
  status: "ok" | "failed" = "ok",
  outcome: string | null = null,
  id = `ev:${event.event_id}`,
): RawStep => ({
  id,
  kind,
  title,
  summary,
  body,
  startMs: event.recorded_at_ms,
  endMs: event.recorded_at_ms,
  durationMs: null,
  status,
  outcome,
  events: [event],
  seq: event.session_seq,
});

function markerToStep(
  event: TimelineEvent,
  commands: ReadonlyMap<string, KnownCommand>,
): RawStep | null {
  switch (event.event_name) {
    case "model.usage":
    case "screen.observed":
    case "message.typed":
    case "message.taken":
      return null;
    case "agent.thinking":
    case "thinking":
    case "reasoning": {
      const body = extractBody(event);
      return pointStep(event, "thinking", "Thinking", firstLine(body), body);
    }
    case "agent.message":
    case "assistant.message": {
      const body = extractBody(event);
      return pointStep(event, "assistant", "Assistant", firstLine(body), body);
    }
    case "artifact.committed": {
      const reason = strField(event.detail, "reason");
      const branch = strField(event.detail, "branch");
      const commit = strField(event.detail, "commit");
      const summary =
        [branch, commit ? commit.slice(0, 7) : null, reason].filter(Boolean).join(" · ") || null;
      return pointStep(event, "checkpoint", "Checkpoint", summary, null, "ok", reason);
    }
    case "job.started":
    case "job.ended": {
      const jobKind = strField(event.detail, "kind") ?? "job";
      const jobId = strField(event.detail, "job_id") ?? "";
      const how = strField(event.detail, "how");
      const failed = how === "failed" || how === "killed";
      return pointStep(
        event,
        "job",
        event.event_name === "job.started" ? `Background ${jobKind}` : `Job ${how ?? "ended"}`,
        jobId || null,
        strField(event.detail, "summary", "error"),
        failed ? "failed" : "ok",
        how,
      );
    }
    case "command.accepted": {
      const id = strField(event.detail, "command_id");
      const known = id ? commands.get(id) : undefined;
      const body = known?.text ?? strField(event.detail, "text", "prompt");
      return pointStep(
        event,
        "prompt",
        known ? `${known.principal} · ${known.action}` : `Command ${id ?? ""}`.trim(),
        known ? commandSummary(known.action, known.text) : firstLine(body),
        body,
      );
    }
    default: {
      const failed =
        /fail|error|lost|crash|conflict/i.test(event.event_name) ||
        (event.event_name === "execution.ended" && strField(event.detail, "cause") === "lost");
      if (!failed) return null;
      const errBody = strField(event.detail, "error", "reason", "cause", "message");
      return pointStep(
        event,
        "error",
        event.event_name,
        firstLine(errBody),
        errBody,
        "failed",
        strField(event.detail, "cause", "error_kind") ?? "failed",
      );
    }
  }
}

function toolSpanToRawStep(span: Span, now: number): RawStep {
  const events = [
    ...(span.startEvent ? [span.startEvent] : []),
    ...span.markers.map((m) => m.event),
    ...(span.endEvent ? [span.endEvent] : []),
  ].sort((a, b) => a.session_seq - b.session_seq || a.event_id - b.event_id);
  const endMs = span.end;
  const computedDuration =
    numField(span.endEvent?.detail, "duration_ms") ||
    (endMs !== null ? Math.max(0, endMs - span.start) : Math.max(0, now - span.start));
  const body = extractBody(span.endEvent) ?? extractBody(span.startEvent) ?? (span.summary || null);
  return {
    id: span.id,
    kind: classifyToolCategory(span.label),
    title: span.label,
    summary: span.summary,
    body: body !== span.summary ? body : null,
    startMs: span.start,
    endMs,
    durationMs: span.state === "orphan" && endMs === span.start ? null : computedDuration,
    status: span.failed ? "failed" : span.state === "open" ? "running" : "ok",
    outcome: span.outcome,
    events,
    seq: (span.startEvent ?? span.endEvent)?.session_seq ?? 0,
  };
}

const compareBySeqThenTime = (
  a: { seq: number; startMs: number },
  b: { seq: number; startMs: number },
): number =>
  a.seq > 0 && b.seq > 0 && a.seq !== b.seq
    ? a.seq - b.seq
    : a.startMs - b.startMs || a.seq - b.seq;

function detectRepeats(steps: readonly RawStep[]): {
  counts: number[];
  patterns: Array<RepeatPattern | null>;
} {
  const sigKey = (s: RawStep) => (s.summary ? `${s.kind}\u0000${s.title}\u0000${s.summary}` : null);
  const counts = new Array<number>(steps.length).fill(1);
  const patterns = new Array<RepeatPattern | null>(steps.length).fill(null);

  for (let start = 0; start < steps.length; ) {
    const k = sigKey(steps[start]);
    let end = start + 1;
    if (k !== null) while (end < steps.length && sigKey(steps[end]) === k) end += 1;
    if (end - start > 1) {
      for (let i = start; i < end; i += 1) {
        counts[i] = end - start;
        patterns[i] = "consecutive";
      }
    }
    start = end;
  }

  for (let start = 0; start + 3 < steps.length; ) {
    const kA = sigKey(steps[start]);
    const kB = sigKey(steps[start + 1]);
    if (
      kA !== null &&
      kB !== null &&
      kA !== kB &&
      sigKey(steps[start + 2]) === kA &&
      sigKey(steps[start + 3]) === kB
    ) {
      let end = start + 4;
      while (end < steps.length && sigKey(steps[end]) === ((end - start) % 2 === 0 ? kA : kB))
        end += 1;
      const cycles = Math.floor((end - start) / 2);
      for (let i = start; i < end; i += 1) {
        if (cycles > counts[i]) {
          counts[i] = cycles;
          patterns[i] = "alternating";
        } else if (patterns[i] === null) patterns[i] = "alternating";
      }
      start = end;
      continue;
    }
    start += 1;
  }
  return { counts, patterns };
}

export function buildSessionStream(
  events: TimelineEvent[],
  now: number,
  executions: readonly KnownExecution[] = [],
  commands: ReadonlyMap<string, KnownCommand> = new Map(),
  to: string | null = null,
): SessionStreamModel {
  const trace = deriveTrace(events, now, executions, commands, to);
  const byId = trace.byId;
  const turnSpans = trace.spans.filter((s) => s.kind === "turn");
  const orphanTools = trace.spans.filter(
    (s) => s.kind === "tool" && (!s.parentId || byId.get(s.parentId)?.kind !== "turn"),
  );

  interface RawTurn {
    id: string;
    executionId: string | null;
    startMs: number;
    endMs: number | null;
    status: "ok" | "running" | "failed";
    prompt: string | null;
    inputTokens: number;
    outputTokens: number;
    cacheReadTokens: number;
    rawSteps: RawStep[];
    seq: number;
  }
  const rawTurns: RawTurn[] = [];
  const collectMarkers = (
    markers: readonly { event: TimelineEvent }[],
    steps: RawStep[],
    usage: { in: number; out: number; cache: number },
  ) => {
    for (const { event } of markers) {
      if (event.event_name === "model.usage") {
        usage.in += numField(event.detail, "input_tokens");
        usage.out += numField(event.detail, "output_tokens");
        usage.cache += numField(event.detail, "cache_read_tokens");
      } else {
        const step = markerToStep(event, commands);
        if (step) steps.push(step);
      }
    }
  };

  for (const turn of turnSpans) {
    const usage = {
      in: numField(turn.endEvent?.detail, "input_tokens"),
      out: numField(turn.endEvent?.detail, "output_tokens"),
      cache: numField(turn.endEvent?.detail, "cache_read_tokens"),
    };
    const rawSteps: RawStep[] = [];
    for (const childId of turn.childIds) {
      const child = byId.get(childId);
      if (child?.kind === "tool") rawSteps.push(toolSpanToRawStep(child, now));
    }
    collectMarkers(turn.markers, rawSteps, usage);
    if (turn.failed && turn.endEvent) {
      const errMsg = strField(turn.endEvent.detail, "error", "reason");
      rawSteps.push(
        pointStep(
          turn.endEvent,
          "error",
          turn.endEvent.event_name,
          firstLine(errMsg) ?? turn.outcome,
          errMsg,
          "failed",
          turn.outcome,
          `turn-err:${turn.endEvent.event_id}`,
        ),
      );
    }
    rawSteps.sort(compareBySeqThenTime);
    rawTurns.push({
      id: turn.id,
      executionId: turn.executionId,
      startMs: turn.start,
      endMs: turn.end,
      status: turn.failed ? "failed" : turn.state === "open" ? "running" : "ok",
      prompt: strField(turn.startEvent?.detail, "text", "prompt", "content"),
      inputTokens: usage.in,
      outputTokens: usage.out,
      cacheReadTokens: usage.cache,
      rawSteps,
      seq: (turn.startEvent ?? turn.endEvent)?.session_seq ?? 0,
    });
  }

  const outsideSteps: RawStep[] = orphanTools.map((tool) => toolSpanToRawStep(tool, now));
  const extra = { in: 0, out: 0, cache: 0 };
  for (const span of trace.spans) {
    if (span.kind !== "execution" && span.kind !== "command") continue;
    if (span.kind === "command") {
      const cmdStep: RawStep = {
        id: span.id,
        kind: "prompt",
        title: span.label,
        summary: span.summary,
        body: strField(span.startEvent?.detail, "text", "prompt") ?? span.summary,
        startMs: span.start,
        endMs: span.end,
        durationMs: span.end !== null ? Math.max(0, span.end - span.start) : null,
        status: span.failed ? "failed" : span.state === "open" ? "running" : "ok",
        outcome: span.outcome,
        events: [span.startEvent, span.endEvent].filter((e): e is TimelineEvent => e !== null),
        seq: (span.startEvent ?? span.endEvent)?.session_seq ?? 0,
      };
      const childTurn = rawTurns.find((t) => {
        const turnSpan = byId.get(t.id);
        return turnSpan?.parentId && byId.get(turnSpan.parentId)?.parentId === span.id;
      });
      if (childTurn && !childTurn.prompt && cmdStep.body) childTurn.prompt = cmdStep.body;
      else if (!childTurn && cmdStep.summary) outsideSteps.push(cmdStep);
    }
    collectMarkers(span.markers, outsideSteps, extra);
  }
  collectMarkers(trace.markers, outsideSteps, extra);

  if (outsideSteps.length > 0 && rawTurns.length === 0) {
    outsideSteps.sort(compareBySeqThenTime);
    const first = outsideSteps[0];
    const last = outsideSteps[outsideSteps.length - 1];
    const hasFailed = outsideSteps.some((s) => s.status === "failed");
    const hasRunning = outsideSteps.some((s) => s.status === "running");
    rawTurns.push({
      id: "turn:session",
      executionId: first.events[0]?.execution_id ?? null,
      startMs: first.startMs,
      endMs: hasRunning ? null : (last.endMs ?? last.startMs),
      status: hasFailed ? "failed" : hasRunning ? "running" : "ok",
      prompt: null,
      inputTokens: extra.in,
      outputTokens: extra.out,
      cacheReadTokens: extra.cache,
      rawSteps: outsideSteps,
      seq: first.seq,
    });
    extra.in = extra.out = extra.cache = 0;
  } else if (rawTurns.length > 0 && outsideSteps.length > 0) {
    rawTurns.sort(compareBySeqThenTime);
    for (const step of outsideSteps) {
      let target = rawTurns[0];
      for (const cand of rawTurns) {
        if (cand.seq > 0 && step.seq > 0 ? cand.seq <= step.seq : cand.startMs <= step.startMs)
          target = cand;
      }
      target.rawSteps.push(step);
      target.rawSteps.sort(compareBySeqThenTime);
    }
  }
  rawTurns.sort(compareBySeqThenTime);

  const summary: StreamSummary = {
    totalTurns: rawTurns.length,
    totalSteps: 0,
    fileEdits: 0,
    fileReads: 0,
    shellRuns: 0,
    toolCalls: 0,
    failedSteps: 0,
    slowSteps: 0,
    repeatedSteps: 0,
    coarseTurns: 0,
    totalDurationMs: 0,
    inputTokens: extra.in,
    outputTokens: extra.out,
    cacheReadTokens: extra.cache,
  };
  let stepIndex = 0;

  const turns: StreamTurn[] = rawTurns.map((raw, turnIdx) => {
    const { counts, patterns } = detectRepeats(raw.rawSteps);
    const steps: StreamStep[] = raw.rawSteps.map((step, i) => {
      stepIndex += 1;
      summary.totalSteps += 1;
      const slow = step.durationMs !== null && step.durationMs >= SLOW_STEP_MS;
      const repeatedCount = counts[i];
      if (step.kind === "file_edit") summary.fileEdits += 1;
      else if (step.kind === "file_read") summary.fileReads += 1;
      else if (step.kind === "shell") summary.shellRuns += 1;
      else if (step.kind === "tool") summary.toolCalls += 1;
      if (step.status === "failed") summary.failedSteps += 1;
      if (slow) summary.slowSteps += 1;
      if (repeatedCount >= 2) summary.repeatedSteps += 1;
      return {
        id: step.id,
        index: stepIndex,
        kind: step.kind,
        title: step.title,
        summary: step.summary,
        body: step.body,
        startMs: step.startMs,
        endMs: step.endMs,
        durationMs: step.durationMs,
        status: step.status,
        outcome: step.outcome,
        slow,
        repeatedCount,
        repeatPattern: patterns[i],
        events: step.events,
      };
    });
    const coarseOnly = !steps.some((s) => FINE_STEP_KINDS.has(s.kind));
    if (coarseOnly) summary.coarseTurns += 1;
    const durationMs =
      raw.endMs !== null ? Math.max(0, raw.endMs - raw.startMs) : Math.max(0, now - raw.startMs);
    summary.totalDurationMs += durationMs;
    summary.inputTokens += raw.inputTokens;
    summary.outputTokens += raw.outputTokens;
    summary.cacheReadTokens += raw.cacheReadTokens;
    return {
      id: raw.id,
      turnNumber: turnIdx + 1,
      executionId: raw.executionId,
      startMs: raw.startMs,
      endMs: raw.endMs,
      durationMs,
      status: raw.status,
      prompt: raw.prompt,
      inputTokens: raw.inputTokens,
      outputTokens: raw.outputTokens,
      cacheReadTokens: raw.cacheReadTokens,
      steps,
      coarseOnly,
    };
  });

  return { turns, summary };
}

export function filterStreamSteps(
  steps: readonly StreamStep[],
  filter: StreamFilter,
): StreamStep[] {
  if (filter === "all") return [...steps];
  if (filter === "key") return steps.filter((s) => KEY_STEP_KINDS.has(s.kind));
  return steps.filter((s) => s.status === "failed" || s.slow || s.repeatedCount >= 2);
}
