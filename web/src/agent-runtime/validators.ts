// Fail-closed validators and strict schema parsers for Agent Runtime payloads.
import { isRecord, strictSchema, type JsonObject } from "../wire.ts";
import {
  ASCII_CONTROL_OR_SPACE_RE,
  MAX_TERMINAL_ADDRESS_BYTES,
  SCREEN_GUARD_RE,
  TERMINAL_ADDRESS_FORBIDDEN_RE,
  UTF8_ENCODER,
} from "./constants.ts";

export function validateTerminalAddress(raw: string): boolean {
  if (
    !raw ||
    UTF8_ENCODER.encode(raw).length > MAX_TERMINAL_ADDRESS_BYTES ||
    raw.startsWith("/") ||
    raw.endsWith("/") ||
    raw.includes("//") ||
    ASCII_CONTROL_OR_SPACE_RE.test(raw) ||
    TERMINAL_ADDRESS_FORBIDDEN_RE.test(raw)
  )
    return false;
  const segs = raw.split("/");
  return segs.length <= 2 && segs.every((s) => s.length > 0 && s !== "." && s !== "..");
}

const isValidScreenGuard = (raw: string): boolean => SCREEN_GUARD_RE.test(raw);

export type JsonObj = JsonObject;

const S = strictSchema();
const R = S.reader;
const sAddr = (v: unknown, p: string): string => {
  if (typeof v !== "string" || !validateTerminalAddress(v))
    throw new Error(`invalid ${p}: ${String(v)}`);
  return v;
};
const sGuard = (v: unknown, p: string): string => {
  if (typeof v !== "string" || !isValidScreenGuard(v))
    throw new Error(`invalid ${p}: ${String(v)}`);
  return v;
};
const AGENT_STATUSES = ["idle", "working", "blocked", "unknown"] as const;
const FILE_FORMATS = [
  "claude_jsonl",
  "codex_rollout_jsonl",
  "agy_full_jsonl",
  "opencode_jsonl",
  "generic_jsonl",
] as const;
const DISCOVERY_METHODS = ["process_open_fd", "process_env_and_cwd", "driver_hint"] as const;
const DISCOVERY_CONFIDENCES = ["exact_fd", "matched_metadata", "heuristic_recent"] as const;

const parseTerminalOrigin = (v: unknown, label: string) => {
  const r = R(v, label);
  const kind = r.oneOf("kind", ["external", "spawn_managed"] as const);
  if (kind === "external") return { kind };
  return { kind, ...r.fields({ owner_session: "s", terminal_name: "s", workspace: "s?" }) };
};

export const parseExitCause = (v: unknown, label: string) => {
  const r = R(v, label);
  const kind = r.oneOf("kind", ["code", "signal", "lost"] as const);
  if (kind === "code") return { kind, code: r.num("code") };
  if (kind === "signal") return { kind, signal: r.num("signal") };
  return { kind, reason: r.optStr("reason") };
};

export const parseLiveState = (v: unknown, label: string) => {
  const r = R(v, label);
  const state = r.oneOf("state", ["live", "exited"] as const);
  if (state === "live") return { state, pid: r.optNum("pid") };
  return { state, cause: parseExitCause(r.o.cause, `${label}.cause`) };
};

function parseLabels(v: unknown, label: string): Record<string, string> {
  if (!isRecord(v)) throw new Error(`expected object for ${label}`);
  const out: Record<string, string> = {};
  for (const [k, val] of Object.entries(v)) {
    if (typeof val !== "string") throw new Error(`expected string label at ${label}.${k}`);
    out[k] = val;
  }
  return out;
}

const parseSessionAttachment = S.obj({
  path: "s",
  format: S.oneOf(FILE_FORMATS),
  method: S.oneOf(DISCOVERY_METHODS),
  confidence: S.oneOf(DISCOVERY_CONFIDENCES),
  native_session_id: "s?",
  cwd: "s?",
});

export const parseDiscoveryStatus = (v: unknown, label: string) => {
  const r = R(v, label);
  const status = r.oneOf("status", [
    "attached",
    "no_live_pid",
    "remote_terminal_unscanned",
    "no_matching_session_file",
    "read_failed",
  ] as const);
  if (status === "attached") {
    return {
      status,
      method: r.oneOf("method", DISCOVERY_METHODS),
      confidence: r.oneOf("confidence", DISCOVERY_CONFIDENCES),
    };
  }
  if (status === "no_live_pid") return { status };
  if (status === "remote_terminal_unscanned") return { status };
  if (status === "no_matching_session_file") return { status, scanned_roots: r.num("scanned_roots") };
  return { status, reason: r.str("reason") };
};

export const parseTelemetrySummary = S.obj({
  process_count: "n",
  child_count: "n",
  total_rss_kib: "n",
  active_command: "s?",
  discovery_status: parseDiscoveryStatus,
  session_bytes: "n?",
  session_mtime_ms: "n?",
});

const parseTerminalBase = S.obj({
  address: sAddr,
  machine: "s?",
  name: "s?",
  origin: parseTerminalOrigin,
  state: parseLiveState,
  cwd: "s",
  title: "s",
  argv: "s[]",
  labels: parseLabels,
  cols: "n",
  rows: "n",
  agent: "s?",
  agent_status: S.oneOf(AGENT_STATUSES),
  turn: "n",
  keep: "b",
});

type DiscoveredTerminalParsed = ReturnType<typeof parseTerminalBase> & {
  current_activity?: string | null;
  screen_preview?: string[] | null;
  session?: ReturnType<typeof parseSessionAttachment> | null;
  telemetry?: ReturnType<typeof parseTelemetrySummary> | null;
};

function parseOptScreenPreview(v: unknown, label: string): string[] | null {
  if (v == null) return null;
  if (!Array.isArray(v)) throw new Error(`expected an array at ${label}`);
  const out: string[] = [];
  for (let i = 0; i < v.length; i += 1) {
    if (typeof v[i] !== "string") throw new Error(`expected a string at ${label}[${i}]`);
    out.push(v[i]);
  }
  return out.length > 0 ? out : null;
}

export function parseDiscoveredTerminal(v: unknown, label: string): DiscoveredTerminalParsed {
  const r = R(v, label);
  const currentActivity = r.optStr("current_activity");
  const screenPreview = parseOptScreenPreview(r.o.screen_preview, `${label}.screen_preview`);
  const session = r.opt("session", parseSessionAttachment);
  const telemetry = r.opt("telemetry", parseTelemetrySummary);
  return {
    ...parseTerminalBase(v, label),
    ...(currentActivity ? { current_activity: currentActivity } : {}),
    ...(screenPreview ? { screen_preview: screenPreview } : {}),
    ...(session ? { session } : {}),
    ...(telemetry ? { telemetry } : {}),
  };
}

const parseAgentsList = S.obj({ agents: S.arr(parseDiscoveredTerminal), count: "n" });
export const parseAgentsListResponse = (raw: unknown) => parseAgentsList(raw, "AgentsListResponse");

export const parseReadMode = (v: unknown, label: string) => {
  const r = R(v, label);
  const mode = r.oneOf("mode", ["screen", "history", "stitched", "other"] as const);
  if (mode === "screen") return { mode };
  if (mode === "history") return { mode };
  if (mode === "stitched") return { mode };
  return { mode, detail: r.str("detail") };
};

const parseCursorPos = S.obj({ row: "n", col: "n" });

export const parseSnapshotFidelity = (v: unknown, label: string) => {
  const r = R(v, label);
  const fidelity = r.oneOf("fidelity", ["styled_vt", "plain_text_only"] as const);
  if (fidelity === "styled_vt") {
    return {
      fidelity,
      ...r.fields({ cursor: S.opt(parseCursorPos), alt_screen: "b", styled_lines: "s[]" }),
    };
  }
  return {
    fidelity,
    ...r.fields({ read_mode: parseReadMode, complete: "b", why: "s?" }),
  };
};

const parseTuiChoice = S.obj({ index: "n?", label: "s", selected: "b", line_index: "n" });
const parseSnapshotSchema = S.obj({
  address: sAddr,
  cols: "n",
  rows: "n",
  live_state: parseLiveState,
  title: "s?",
  fidelity: parseSnapshotFidelity,
  plain_lines: "s[]",
  agent: "s?",
  agent_status: S.oneOf(AGENT_STATUSES),
  rule: "s?",
  blocker_visible: "b",
  choices: S.arr(parseTuiChoice),
  t3_json: "s?",
  guard: sGuard,
});
export const parseTuiSnapshot = (raw: unknown) => parseSnapshotSchema(raw, "TuiSnapshot");

export interface T3ApprovalOption { decision: string; label: string; warning?: string }
interface T3UserInputOption { label: string; description?: string; value?: string }
export interface T3UserInputQuestion {
  id: string; header?: string; question: string; options: T3UserInputOption[];
  multi_select?: boolean; allow_custom_answer?: boolean;
}
export interface T3PendingRequest {
  id: string; kind: string; prompt?: string; reason?: string;
  options: T3ApprovalOption[]; questions: T3UserInputQuestion[];
}
interface T3Attachment { name: string; kind?: string; mime_type?: string }
export interface T3ProjectionMessage {
  id?: string; run_id?: string; role: "user" | "assistant" | "system"; text: string;
  streaming?: boolean; created_at?: string; updated_at?: string; attachments?: T3Attachment[];
}
export interface T3WorkItem {
  id: string; run_id?: string; type: string; status?: string; title?: string;
  tool_name?: string; command?: string; file_path?: string;
  additions?: number; deletions?: number; exit_code?: number; detail?: string;
  started_at?: string; completed_at?: string;
}
interface T3PlanStep { id?: string; text: string; status: string }
export interface T3Plan {
  id: string; run_id?: string; kind: "proposed_plan" | "todo_list";
  status?: string; title?: string; markdown?: string; steps?: T3PlanStep[];
}
interface T3TurnDiffFile { path: string; additions?: number; deletions?: number }
export interface T3TurnDiff {
  run_id: string; files_count: number; additions: number; deletions: number;
  files?: T3TurnDiffFile[];
}
export interface T3ThreadProjection {
  schema_version?: number;
  title?: string; status?: string; model?: string; error?: string;
  branch?: string; worktree_path?: string; runtime_mode?: string; interaction_mode?: string;
  live_activity?: string; active_run_started_at?: string; omitted_messages?: number;
  messages: T3ProjectionMessage[]; pending_requests: T3PendingRequest[];
  work_items?: T3WorkItem[]; plans?: T3Plan[]; turn_diffs?: T3TurnDiff[];
}

const optNonEmpty = (v: unknown): string | undefined => (typeof v === "string" && v ? v : undefined);
const optNum = (v: unknown): number | undefined =>
  typeof v === "number" && Number.isFinite(v) ? v : undefined;

function parseT3Attachments(raw: unknown): T3Attachment[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const list = raw
    .filter((a): a is JsonObj => isRecord(a) && typeof a.name === "string" && a.name.length > 0)
    .map((a) => ({
      name: String(a.name),
      kind: optNonEmpty(a.kind),
      mime_type: optNonEmpty(a.mime_type),
    }));
  return list.length > 0 ? list : undefined;
}

function parseT3WorkItems(raw: unknown): T3WorkItem[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const items: T3WorkItem[] = raw
    .filter(
      (w): w is JsonObj =>
        isRecord(w) &&
        typeof w.id === "string" &&
        w.id.length > 0 &&
        typeof w.type === "string" &&
        w.type.length > 0,
    )
    .map((w) => ({
      id: String(w.id),
      run_id: optNonEmpty(w.run_id),
      type: String(w.type),
      status: optNonEmpty(w.status),
      title: optNonEmpty(w.title),
      tool_name: optNonEmpty(w.tool_name),
      command: optNonEmpty(w.command),
      file_path: optNonEmpty(w.file_path),
      additions: optNum(w.additions),
      deletions: optNum(w.deletions),
      exit_code: optNum(w.exit_code),
      detail: optNonEmpty(w.detail),
      started_at: optNonEmpty(w.started_at),
      completed_at: optNonEmpty(w.completed_at),
    }));
  return items.length > 0 ? items : undefined;
}

function parseT3Plans(raw: unknown): T3Plan[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const plans: T3Plan[] = raw
    .filter(
      (pl): pl is JsonObj =>
        isRecord(pl) &&
        typeof pl.id === "string" &&
        pl.id.length > 0 &&
        (pl.kind === "proposed_plan" || pl.kind === "todo_list"),
    )
    .map((pl) => {
      const steps: T3PlanStep[] | undefined = Array.isArray(pl.steps)
        ? pl.steps
            .filter((s): s is JsonObj => isRecord(s) && typeof s.text === "string" && s.text.length > 0)
            .map((s) => ({
              id: optNonEmpty(s.id),
              text: String(s.text),
              status: optNonEmpty(s.status) ?? "pending",
            }))
        : undefined;
      return {
        id: String(pl.id),
        run_id: optNonEmpty(pl.run_id),
        kind: pl.kind as "proposed_plan" | "todo_list",
        status: optNonEmpty(pl.status),
        title: optNonEmpty(pl.title),
        markdown: optNonEmpty(pl.markdown),
        steps: steps && steps.length > 0 ? steps : undefined,
      };
    });
  return plans.length > 0 ? plans : undefined;
}

function parseT3TurnDiffs(raw: unknown): T3TurnDiff[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const diffs: T3TurnDiff[] = raw
    .filter((d): d is JsonObj => isRecord(d) && typeof d.run_id === "string" && d.run_id.length > 0)
    .map((d) => {
      const files: T3TurnDiffFile[] | undefined = Array.isArray(d.files)
        ? d.files
            .filter((f): f is JsonObj => isRecord(f) && typeof f.path === "string" && f.path.length > 0)
            .map((f) => ({
              path: String(f.path),
              additions: optNum(f.additions),
              deletions: optNum(f.deletions),
            }))
        : undefined;
      return {
        run_id: String(d.run_id),
        files_count: optNum(d.files_count) ?? files?.length ?? 0,
        additions: optNum(d.additions) ?? 0,
        deletions: optNum(d.deletions) ?? 0,
        files: files && files.length > 0 ? files : undefined,
      };
    });
  return diffs.length > 0 ? diffs : undefined;
}

export function parseT3Projection(raw: string | null | undefined): T3ThreadProjection | null {
  if (!raw) return null;
  let p: unknown;
  try { p = JSON.parse(raw); } catch { return null; }
  if (!isRecord(p)) return null;
  const messages: T3ProjectionMessage[] = [];
  for (const m of Array.isArray(p.messages) ? p.messages : []) {
    if (!isRecord(m)) continue;
    const text = typeof m.text === "string" ? m.text : "";
    const attachments = parseT3Attachments(m.attachments);
    if (text.trim().length === 0 && !attachments) continue;
    messages.push({
      id: optNonEmpty(m.id),
      run_id: optNonEmpty(m.run_id),
      role: m.role === "user" || m.role === "system" ? m.role : "assistant",
      text,
      streaming: m.streaming === true || undefined,
      created_at: optNonEmpty(m.created_at),
      updated_at: optNonEmpty(m.updated_at),
      ...(attachments ? { attachments } : {}),
    });
  }
  const pending_requests: T3PendingRequest[] = (Array.isArray(p.pending_requests) ? p.pending_requests : [])
    .filter((r): r is JsonObj => isRecord(r) && typeof r.id === "string" && r.id.length > 0)
    .map((r) => ({
      id: String(r.id),
      kind: optNonEmpty(r.kind) ?? "permission",
      prompt: optNonEmpty(r.prompt),
      reason: optNonEmpty(r.reason),
      options: (Array.isArray(r.options) ? r.options : [])
        .filter((o): o is JsonObj => isRecord(o) && typeof o.decision === "string" && o.decision.length > 0)
        .map((o) => ({ decision: String(o.decision), label: optNonEmpty(o.label) ?? String(o.decision), warning: optNonEmpty(o.warning) })),
      questions: (Array.isArray(r.questions) ? r.questions : [])
        .filter((q): q is JsonObj => isRecord(q) && typeof q.id === "string" && q.id.length > 0 && typeof q.question === "string")
        .map((q) => ({
          id: String(q.id), header: optNonEmpty(q.header), question: String(q.question),
          multi_select: q.multi_select === true || undefined,
          allow_custom_answer: q.allow_custom_answer === true || undefined,
          options: (Array.isArray(q.options) ? q.options : [])
            .filter((o): o is JsonObj => isRecord(o) && typeof o.label === "string" && o.label.length > 0)
            .map((o) => ({ label: String(o.label), description: optNonEmpty(o.description), value: optNonEmpty(o.value) })),
        })),
    }));
  const work_items = parseT3WorkItems(p.work_items);
  const plans = parseT3Plans(p.plans);
  const turn_diffs = parseT3TurnDiffs(p.turn_diffs);
  return {
    schema_version: optNum(p.schema_version),
    title: optNonEmpty(p.title),
    status: optNonEmpty(p.status),
    model: optNonEmpty(p.model),
    error: optNonEmpty(p.error),
    branch: optNonEmpty(p.branch),
    worktree_path: optNonEmpty(p.worktree_path),
    runtime_mode: optNonEmpty(p.runtime_mode),
    interaction_mode: optNonEmpty(p.interaction_mode),
    live_activity: optNonEmpty(p.live_activity),
    active_run_started_at: optNonEmpty(p.active_run_started_at),
    omitted_messages: optNum(p.omitted_messages),
    messages,
    pending_requests,
    ...(work_items ? { work_items } : {}),
    ...(plans ? { plans } : {}),
    ...(turn_diffs ? { turn_diffs } : {}),
  };
}

export const parseInterruptOutcome = (v: unknown, label: string) => {
  const r = R(v, label);
  const outcome = r.oneOf("outcome", ["stopped", "exited", "still_working", "unreported", "other"] as const);
  if (outcome === "stopped") return { outcome };
  if (outcome === "exited") return { outcome };
  if (outcome === "still_working") return { outcome };
  if (outcome === "unreported") return { outcome };
  return { outcome, raw: r.str("raw") };
};

export const parseWaitReason = (v: unknown, label: string) => {
  const r = R(v, label);
  const kind = r.oneOf("kind", [
    "status",
    "output",
    "timeout",
    "not_started",
    "children",
    "exit",
    "message",
    "other",
  ] as const);
  if (kind === "status") return { kind };
  if (kind === "output") return { kind };
  if (kind === "timeout") return { kind };
  if (kind === "not_started") return { kind };
  if (kind === "children") return { kind };
  if (kind === "exit") return { kind, cause: parseExitCause(r.o.cause, `${label}.cause`) };
  if (kind === "message") return { kind, from: r.optStr("from") };
  return { kind, ...r.fields({ raw: "s", ended: "b" }) };
};

export function parseTuiActionOutcome(raw: unknown) {
  const r = R(raw, "TuiActionOutcome");
  const kind = r.oneOf("outcome_kind", ["text_sent", "keys_sent", "interrupted", "waited", "request_responded"] as const);
  if (kind === "text_sent")
    return { outcome_kind: kind, ...r.fields({ status: "s?", turn: "n", started: "b?" }) };
  if (kind === "keys_sent")
    return { outcome_kind: kind, ...r.fields({ status: "s?", turn: "n" }) };
  if (kind === "request_responded")
    return { outcome_kind: kind, ...r.fields({ request_id: "s", outcome: "s" }) };
  if (kind === "interrupted") {
    return {
      outcome_kind: kind,
      outcome: parseInterruptOutcome(r.o.outcome, "TuiActionOutcome.outcome"),
      key_sent: r.optStr("key_sent"),
    };
  }
  return {
    outcome_kind: kind,
    ...r.fields({ terminal: "s", status: "s?", turn: "n" }),
    reason: parseWaitReason(r.o.reason, "TuiActionOutcome.reason"),
  };
}
