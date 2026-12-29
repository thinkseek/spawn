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
export const AGENT_PHASES = [
  "working",
  "waiting_input",
  "waiting_approval",
  "rate_limited",
  "idle",
  "error",
  "unknown",
] as const;
export type AgentPhase = (typeof AGENT_PHASES)[number];
export type T3RespondAnswerValue = string | string[];
const AGENT_PHASE_SET = new Set<string>(AGENT_PHASES);
const parseOptAgentPhase = (v: unknown, label: string): AgentPhase | undefined => {
  if (v == null) return undefined;
  if (typeof v === "string" && AGENT_PHASE_SET.has(v)) return v as AgentPhase;
  throw new Error(`invalid ${label}: ${String(v)}`);
};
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

export type AgentLeaseEventKind = "acquired" | "taken_over" | "released" | "expired";
export interface AgentLeaseEvent {
  kind: AgentLeaseEventKind;
  actor_id: string;
  label: string;
  previous_actor_id?: string;
  previous_label?: string;
  reason?: string;
  ts_ms: number;
}

export interface AgentControlLease {
  holder: { actor_id: string; label: string; acquired_at_ms: number; expires_at_ms: number; last_takeover_reason?: string } | null;
  viewers: Array<{ actor_id: string; label: string; role: "operator" | "viewer"; last_seen_ms: number }>;
  you: { actor_id: string; label: string; role: "operator" | "viewer"; can_control: boolean; is_holder: boolean };
  recent_events?: readonly AgentLeaseEvent[];
}

const LEASE_EVENT_KINDS = new Set<AgentLeaseEventKind>(["acquired", "taken_over", "released", "expired"]);
const MAX_LEASE_EVENTS = 12;

export function parseControlLease(v: unknown): AgentControlLease | undefined {
  if (!isRecord(v) || !isRecord(v.you)) return undefined;
  const y = v.you;
  if (typeof y.actor_id !== "string" || typeof y.label !== "string" || typeof y.can_control !== "boolean" || typeof y.is_holder !== "boolean") return undefined;
  const role = (r: unknown): "operator" | "viewer" => (r === "operator" ? "operator" : "viewer");
  const num = (n: unknown): number => (typeof n === "number" && Number.isFinite(n) ? n : 0);
  const optStr = (s: unknown): string | undefined => (typeof s === "string" && s ? s : undefined);
  const h = isRecord(v.holder) && typeof v.holder.actor_id === "string" && typeof v.holder.label === "string"
    ? { actor_id: v.holder.actor_id, label: v.holder.label, acquired_at_ms: num(v.holder.acquired_at_ms), expires_at_ms: num(v.holder.expires_at_ms), ...(optStr(v.holder.last_takeover_reason) ? { last_takeover_reason: v.holder.last_takeover_reason as string } : {}) }
    : null;
  const viewers = Array.isArray(v.viewers) ? v.viewers.flatMap((x) => (isRecord(x) && typeof x.actor_id === "string" && typeof x.label === "string" ? [{ actor_id: x.actor_id, label: x.label, role: role(x.role), last_seen_ms: num(x.last_seen_ms) }] : [])) : [];
  const recent_events = Array.isArray(v.recent_events)
    ? v.recent_events.flatMap((x): AgentLeaseEvent[] => {
        if (!isRecord(x) || typeof x.kind !== "string" || !LEASE_EVENT_KINDS.has(x.kind as AgentLeaseEventKind) || typeof x.actor_id !== "string" || typeof x.label !== "string") return [];
        const prevId = optStr(x.previous_actor_id), prevLabel = optStr(x.previous_label), reason = optStr(x.reason);
        return [{ kind: x.kind as AgentLeaseEventKind, actor_id: x.actor_id, label: x.label, ...(prevId ? { previous_actor_id: prevId } : {}), ...(prevLabel ? { previous_label: prevLabel } : {}), ...(reason ? { reason } : {}), ts_ms: num(x.ts_ms) }];
      }).slice(0, MAX_LEASE_EVENTS)
    : [];
  return {
    holder: h,
    viewers,
    you: { actor_id: y.actor_id, label: y.label, role: role(y.role), can_control: y.can_control, is_holder: y.is_holder },
    ...(recent_events.length > 0 ? { recent_events } : {}),
  };
}

type DiscoveredTerminalParsed = ReturnType<typeof parseTerminalBase> & {
  agent_phase?: AgentPhase | null;
  current_activity?: string | null;
  screen_preview?: string[] | null;
  session?: ReturnType<typeof parseSessionAttachment> | null;
  telemetry?: ReturnType<typeof parseTelemetrySummary> | null;
  control_lease?: AgentControlLease;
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
  const agentPhase = parseOptAgentPhase(r.o.agent_phase, `${label}.agent_phase`);
  const currentActivity = r.optStr("current_activity");
  const screenPreview = parseOptScreenPreview(r.o.screen_preview, `${label}.screen_preview`);
  const session = r.opt("session", parseSessionAttachment);
  const telemetry = r.opt("telemetry", parseTelemetrySummary);
  const controlLease = parseControlLease(r.o.control_lease);
  return {
    ...parseTerminalBase(v, label),
    ...(agentPhase ? { agent_phase: agentPhase } : {}),
    ...(currentActivity ? { current_activity: currentActivity } : {}),
    ...(screenPreview ? { screen_preview: screenPreview } : {}),
    ...(session ? { session } : {}),
    ...(telemetry ? { telemetry } : {}),
    ...(controlLease ? { control_lease: controlLease } : {}),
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
  agent_phase: S.opt(S.oneOf(AGENT_PHASES)),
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
export type T3MessageKind = "notification" | "delegated_completion" | "scheduled" | "system_trigger";
export interface T3ProjectionMessage {
  id?: string; run_id?: string; role: "user" | "assistant" | "system";
  kind?: T3MessageKind; title?: string; text: string;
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
  schema_version?: number; title?: string; status?: string; agent_phase?: AgentPhase;
  capabilities?: string[];
  active_run_id?: string;
  running_subagent_count?: number; pending_background_tasks?: number;
  model?: string; error?: string;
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

const T3_MESSAGE_KINDS = new Set<T3MessageKind>(["notification", "delegated_completion", "scheduled", "system_trigger"]);
const parseT3MessageKind = (v: unknown): T3MessageKind | undefined =>
  typeof v === "string" && T3_MESSAGE_KINDS.has(v as T3MessageKind) ? (v as T3MessageKind) : undefined;
const parseT3Capabilities = (raw: unknown): string[] | undefined => {
  if (Array.isArray(raw)) {
    const xs = raw.filter((x): x is string => typeof x === "string" && x.trim().length > 0).map((x) => x.trim());
    return xs.length > 0 ? xs : undefined;
  }
  if (isRecord(raw)) {
    const xs = Object.entries(raw).filter(([, v]) => v === true).map(([k]) => k.trim()).filter(Boolean);
    return xs.length > 0 ? xs : undefined;
  }
  return undefined;
};

export function supportsMultiSelectAnswers(
  projection?: Pick<T3ThreadProjection, "capabilities"> | null,
  terminal?: { labels?: Record<string, string> } | null,
): boolean {
  if (projection?.capabilities?.includes("multi_select_answers")) return true;
  const labels = terminal?.labels;
  if (!labels) return false;
  if (labels["spawn.capability.multi_select_answers"] === "true" || labels["spawn.capability.multi_select_answers"] === "1") {
    return true;
  }
  const caps = labels["spawn.capabilities"];
  return typeof caps === "string" && caps.split(",").map((c) => c.trim()).includes("multi_select_answers");
}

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
    const kind = parseT3MessageKind(m.kind);
    return {
      id: s(m.id), run_id: s(m.run_id), role: m.role === "user" || m.role === "system" ? m.role : "assistant",
      ...(kind ? { kind } : {}), ...(s(m.title) ? { title: s(m.title) } : {}),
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

  const agent_phase =
    typeof p.agent_phase === "string" && AGENT_PHASE_SET.has(p.agent_phase)
      ? (p.agent_phase as AgentPhase)
      : undefined;
  const capabilities = parseT3Capabilities(p.capabilities);

  return {
    schema_version: n(p.schema_version), title: s(p.title), status: s(p.status),
    ...(agent_phase ? { agent_phase } : {}),
    ...(capabilities ? { capabilities } : {}),
    active_run_id: s(p.active_run_id),
    running_subagent_count: n(p.running_subagent_count),
    pending_background_tasks: n(p.pending_background_tasks),
    model: s(p.model), error: s(p.error),
    branch: s(p.branch), worktree_path: s(p.worktree_path), runtime_mode: s(p.runtime_mode), interaction_mode: s(p.interaction_mode),
    live_activity: s(p.live_activity), active_run_started_at: s(p.active_run_started_at), omitted_messages: n(p.omitted_messages),
    messages, pending_requests, ...(work_items ? { work_items } : {}), ...(plans ? { plans } : {}), ...(turn_diffs ? { turn_diffs } : {}),
  };
}

const ACTIVE_T3_STATUSES = new Set(["preparing", "queued", "starting", "running", "working", "in_progress"]);
const parseT3Ms = (iso?: string): number | null => { const ms = iso ? Date.parse(iso) : NaN; return Number.isFinite(ms) ? ms : null; };
const t3RunOrd = (runId?: string): number | null => {
  const i = runId ? runId.lastIndexOf(":ordinal:") : -1;
  const n = i >= 0 ? Number.parseInt(runId!.slice(i + 9), 10) : NaN;
  return Number.isFinite(n) ? n : null;
};
const pushMap = <T>(m: Map<string, T[]>, k: string, v: T) => { const l = m.get(k); if (l) l.push(v); else m.set(k, [v]); };
const isWorkActive = (w: T3WorkItem) => w.status === "running" || w.status === "in_progress";

export interface T3StatusState {
  kind: "working" | "waiting_input" | "failed" | "idle";
  activeRun: boolean; subagents: number; backgroundTasks: number;
}

export function deriveT3StatusState(
  projection: T3ThreadProjection | null | undefined,
  summaryStatus?: string | null,
  snapshotStatus?: string | null,
): T3StatusState {
  const subagents = Math.max(0, projection?.running_subagent_count ?? 0);
  const backgroundTasks = Math.max(0, projection?.pending_background_tasks ?? 0);
  const raw = (projection?.status || snapshotStatus || summaryStatus || "").toLowerCase().trim();
  const activeRun = Boolean(projection?.active_run_id) || Boolean(projection?.messages.some((m) => m.streaming)) ||
    Boolean(projection?.work_items?.some(isWorkActive)) || ACTIVE_T3_STATUSES.has(raw);
  if (projection?.pending_requests.length || raw === "blocked" || (raw === "waiting" && (summaryStatus === "blocked" || snapshotStatus === "blocked"))) {
    return { kind: "waiting_input", activeRun, subagents, backgroundTasks };
  }
  if (activeRun || subagents > 0 || backgroundTasks > 0 || raw === "waiting") return { kind: "working", activeRun, subagents, backgroundTasks };
  return { kind: raw === "failed" ? "failed" : "idle", activeRun: false, subagents, backgroundTasks };
}

export type T3TimelineEntry =
  | { kind: "message"; key: string; message: T3ProjectionMessage }
  | { kind: "work_group"; key: string; runId?: string; items: T3WorkItem[]; active: boolean }
  | { kind: "plan"; key: string; plan: T3Plan }
  | { kind: "turn_diff"; key: string; diff: T3TurnDiff };

function t3WorkItemMatchesSysId(id: string | undefined, sysIds: Set<string>): boolean {
  if (!id) return false;
  if (sysIds.has(id)) return true;
  if (!id.startsWith("turn-item:message:")) return false;
  const rem = id.slice("turn-item:message:".length);
  if (sysIds.has(rem)) return true;
  try {
    return sysIds.has(decodeURIComponent(rem));
  } catch {
    return false;
  }
}

export function buildT3TimelineEntries(projection: T3ThreadProjection, isWorking = false): T3TimelineEntry[] {
  const msgs = projection.messages
    .map((m, i) => ({ m, i, ms: parseT3Ms(m.created_at), ord: t3RunOrd(m.run_id) }))
    .sort((a, b) => (a.ms !== null && b.ms !== null && a.ms !== b.ms) ? a.ms - b.ms
      : (a.ord !== null && b.ord !== null && a.ord !== b.ord) ? a.ord - b.ord
        : (a.ms !== null && b.ms !== null && a.m.role !== b.m.role)
          ? (a.m.role === "user" ? 0 : a.m.role === "system" ? 1 : 2) - (b.m.role === "user" ? 0 : b.m.role === "system" ? 1 : 2)
          : a.i - b.i)
    .map((x) => x.m);
  const sysIds = new Set(msgs.filter((m) => m.id && m.role === "system").map((m) => m.id!));
  const workByRun = new Map<string, T3WorkItem[]>(), plansByRun = new Map<string, T3Plan[]>();
  const diffByRun = new Map((projection.turn_diffs ?? []).map((d) => [d.run_id, d]));
  for (const w of projection.work_items ?? []) if (!(w.type === "notification" && t3WorkItemMatchesSysId(w.id, sysIds))) pushMap(workByRun, w.run_id ?? "__unscoped__", w);
  for (const list of workByRun.values()) list.sort((a, b) => {
    const am = parseT3Ms(a.started_at ?? a.completed_at), bm = parseT3Ms(b.started_at ?? b.completed_at);
    return am !== null && bm !== null && am !== bm ? am - bm : 0;
  });
  for (const pl of projection.plans ?? []) pushMap(plansByRun, pl.run_id ?? "__unscoped__", pl);
  const firstIdx = new Map<string, number>(), lastIdx = new Map<string, number>(), cursor = new Map<string, number>();
  msgs.forEach((m, i) => { if (m.role === "assistant" && m.run_id) { if (!firstIdx.has(m.run_id)) firstIdx.set(m.run_id, i); lastIdx.set(m.run_id, i); } });
  const latestRun = projection.active_run_id ?? [...msgs].reverse().find((m) => m.run_id)?.run_id;
  const entries: T3TimelineEntry[] = [];
  msgs.forEach((m, i) => {
    const key = m.id ? `msg-${m.id}` : `msg-${m.role}-${i}`;
    if (m.role !== "assistant" || !m.run_id) { entries.push({ kind: "message", key, message: m }); return; }
    const rid = m.run_id, isFirst = firstIdx.get(rid) === i, isLast = lastIdx.get(rid) === i, msgMs = parseT3Ms(m.created_at ?? m.updated_at);
    const cur = cursor.get(rid) ?? 0, before: T3WorkItem[] = [], after: T3WorkItem[] = [];
    let next = cur;
    for (const item of (workByRun.get(rid) ?? []).slice(cur)) {
      const im = parseT3Ms(item.started_at ?? item.completed_at);
      const isAfter = isLast && ((msgMs !== null && im !== null && im > msgMs) || (!m.streaming && isWorkActive(item)));
      const isBefore = isLast ? !isAfter : (msgMs !== null && im !== null ? im <= msgMs : isFirst);
      if (isBefore) { before.push(item); next += 1; }
      else if (isLast) { after.push(item); next += 1; }
      else break;
    }
    cursor.set(rid, next);
    if (before.length) entries.push({ kind: "work_group", key: `work-${rid}-pre-${i}`, runId: rid, items: before, active: Boolean((m.streaming && !after.length) || before.some(isWorkActive)) });
    entries.push({ kind: "message", key, message: m });
    if (after.length) entries.push({ kind: "work_group", key: `work-${rid}-post-${i}`, runId: rid, items: after, active: Boolean(after.some(isWorkActive) || (isWorking && rid === latestRun)) });
    if (isLast) {
      workByRun.delete(rid);
      for (const plan of plansByRun.get(rid) ?? []) entries.push({ kind: "plan", key: `plan-${plan.id}`, plan });
      plansByRun.delete(rid);
      const diff = diffByRun.get(rid);
      if (diff) { entries.push({ kind: "turn_diff", key: `diff-${diff.run_id}`, diff }); diffByRun.delete(rid); }
    }
  });
  for (const [rid, items] of workByRun) if (items.length) entries.push({ kind: "work_group", key: `tail-work-${rid}`, runId: rid === "__unscoped__" ? undefined : rid, items, active: Boolean(items.some(isWorkActive) || (isWorking && (rid === latestRun || rid === "__unscoped__"))) });
  for (const plans of plansByRun.values()) for (const plan of plans) entries.push({ kind: "plan", key: `tail-plan-${plan.id}`, plan });
  for (const diff of diffByRun.values()) entries.push({ kind: "turn_diff", key: `tail-diff-${diff.run_id}`, diff });
  return entries;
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
