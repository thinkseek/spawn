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
  id: string; run_id?: string; type: string; status?: string; title?: string; tool_name?: string;
  command?: string; file_path?: string; additions?: number; deletions?: number; exit_code?: number;
  detail?: string; started_at?: string; completed_at?: string;
}
interface T3PlanStep { id?: string; text: string; status: string }
export interface T3Plan {
  id: string; run_id?: string; kind: "proposed_plan" | "todo_list";
  status?: string; title?: string; markdown?: string; steps?: T3PlanStep[];
}
interface T3TurnDiffFile { path: string; additions?: number; deletions?: number }
export interface T3TurnDiff { run_id: string; files_count: number; additions: number; deletions: number; files?: T3TurnDiffFile[] }
export interface T3ThreadProjection {
  schema_version?: number; title?: string; status?: string; model?: string; error?: string;
  branch?: string; worktree_path?: string; runtime_mode?: string; interaction_mode?: string;
  live_activity?: string; active_run_started_at?: string; omitted_messages?: number;
  messages: T3ProjectionMessage[]; pending_requests: T3PendingRequest[];
  work_items?: T3WorkItem[]; plans?: T3Plan[]; turn_diffs?: T3TurnDiff[];
}

const optNonEmpty = (v: unknown): string | undefined => (typeof v === "string" && v ? v : undefined);
const optNum = (v: unknown): number | undefined => (typeof v === "number" && Number.isFinite(v) ? v : undefined);
const mapRecs = <T>(raw: unknown, fn: (o: JsonObj) => T | null): T[] =>
  Array.isArray(raw) ? raw.flatMap((x) => { const v = isRecord(x) ? fn(x) : null; return v !== null ? [v] : []; }) : [];
const optList = <T>(xs: T[]): T[] | undefined => (xs.length > 0 ? xs : undefined);

export function parseT3Projection(raw: string | null | undefined): T3ThreadProjection | null {
  if (!raw) return null;
  let p: unknown;
  try { p = JSON.parse(raw); } catch { return null; }
  if (!isRecord(p)) return null;
  const s = optNonEmpty;
  const n = optNum;

  const messages = mapRecs<T3ProjectionMessage>(p.messages, (m) => {
    const text = typeof m.text === "string" ? m.text : "";
    const attachments = optList(mapRecs<T3Attachment>(m.attachments, (a) =>
      s(a.name) ? { name: String(a.name), kind: s(a.kind), mime_type: s(a.mime_type) } : null));
    if (!text.trim() && !attachments) return null;
    return {
      id: s(m.id), run_id: s(m.run_id), role: m.role === "user" || m.role === "system" ? m.role : "assistant",
      text, streaming: m.streaming === true || undefined, created_at: s(m.created_at), updated_at: s(m.updated_at),
      ...(attachments ? { attachments } : {}),
    };
  });

  const pending_requests = mapRecs<T3PendingRequest>(p.pending_requests, (r) => {
    const id = s(r.id);
    if (!id) return null;
    return {
      id, kind: s(r.kind) ?? "permission", prompt: s(r.prompt), reason: s(r.reason),
      options: mapRecs<T3ApprovalOption>(r.options, (o) => {
        const d = s(o.decision);
        return d ? { decision: d, label: s(o.label) ?? d, warning: s(o.warning) } : null;
      }),
      questions: mapRecs<T3UserInputQuestion>(r.questions, (q) => {
        const qid = s(q.id);
        return qid && typeof q.question === "string" ? {
          id: qid, header: s(q.header), question: q.question,
          multi_select: q.multi_select === true || undefined, allow_custom_answer: q.allow_custom_answer === true || undefined,
          options: mapRecs<T3UserInputOption>(q.options, (o) =>
            s(o.label) ? { label: String(o.label), description: s(o.description), value: s(o.value) } : null),
        } : null;
      }),
    };
  });

  const work_items = optList(mapRecs<T3WorkItem>(p.work_items, (w) => {
    const id = s(w.id), type = s(w.type);
    return id && type ? {
      id, run_id: s(w.run_id), type, status: s(w.status), title: s(w.title), tool_name: s(w.tool_name),
      command: s(w.command), file_path: s(w.file_path), additions: n(w.additions), deletions: n(w.deletions),
      exit_code: n(w.exit_code), detail: s(w.detail), started_at: s(w.started_at), completed_at: s(w.completed_at),
    } : null;
  }));

  const plans = optList(mapRecs<T3Plan>(p.plans, (pl) => {
    const id = s(pl.id);
    if (!id || (pl.kind !== "proposed_plan" && pl.kind !== "todo_list")) return null;
    const steps = optList(mapRecs<T3PlanStep>(pl.steps, (st) =>
      s(st.text) ? { id: s(st.id), text: String(st.text), status: s(st.status) ?? "pending" } : null));
    return { id, run_id: s(pl.run_id), kind: pl.kind, status: s(pl.status), title: s(pl.title), markdown: s(pl.markdown), steps };
  }));

  const turn_diffs = optList(mapRecs<T3TurnDiff>(p.turn_diffs, (d) => {
    const run_id = s(d.run_id);
    if (!run_id) return null;
    const files = optList(mapRecs<T3TurnDiffFile>(d.files, (f) =>
      s(f.path) ? { path: String(f.path), additions: n(f.additions), deletions: n(f.deletions) } : null));
    return { run_id, files_count: n(d.files_count) ?? files?.length ?? 0, additions: n(d.additions) ?? 0, deletions: n(d.deletions) ?? 0, files };
  }));

  return {
    schema_version: n(p.schema_version), title: s(p.title), status: s(p.status), model: s(p.model), error: s(p.error),
    branch: s(p.branch), worktree_path: s(p.worktree_path), runtime_mode: s(p.runtime_mode), interaction_mode: s(p.interaction_mode),
    live_activity: s(p.live_activity), active_run_started_at: s(p.active_run_started_at), omitted_messages: n(p.omitted_messages),
    messages, pending_requests, ...(work_items ? { work_items } : {}), ...(plans ? { plans } : {}), ...(turn_diffs ? { turn_diffs } : {}),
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
