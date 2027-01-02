import type { AttentionBucket } from "./attentionTriage.ts";
import { tr, type Locale } from "./i18n.ts";
import { labelWords } from "./approvals.ts";
import type {
  HomeNodeBuild,
  HomeUpgrade,
  NodeRolloutStatus,
  UpgradeLifecycle,
} from "./versionSkew.ts";
import {
  CRITIC_BRIEF_PATH,
  ageText,
  alertActionHint,
  alertTitle,
  escalationTitle,
  haltWords,
  humanizeEscalationLine,
  isCriticNeededAlert,
  localizeEscalationLabel,
  oneLine,
  taskLabelText,
} from "./home.ts";
import { handlerDisplay, normalizeHandlerKind, type HandlerKind } from "./taskRecovery.ts";
import { strictSchema } from "./wire.ts";

export type {
  HomeNodeBuild,
  HomeUpgrade,
  NodeRolloutStatus,
  UpgradeLifecycle,
} from "./versionSkew.ts";

export class HomeSchemaError extends Error {
  constructor(path: string, expected: string) {
    super(`/api/home: ${path} is not ${expected}`);
    this.name = "HomeSchemaError";
  }
}

const schemaFail = (path: string, expected: string) => new HomeSchemaError(path, expected);
const S = strictSchema(schemaFail);
const R = S.reader;
const unknownKind = (p: string, kind: never): never => {
  throw new HomeSchemaError(`${p}.kind`, `a known kind (got ${String(kind)})`);
};

const TONES = ["healthy", "recovering", "attention", "degraded"] as const;
const OPS_HANDLERS = ["supervisor", "ops_resident"] as const;
const SOURCES = ["nodes", "attention", "missions", "alerts", "approvals"] as const;
const DOWN_CAUSES = ["unreachable", "no_session", "ended"] as const;
const NODE_KINDS = ["control_plane", "worker"] as const;
const NODE_STATES = ["live", "degraded", "lost"] as const;
const MISSING_REASONS = ["no_session", "ended", "unreachable"] as const;
const ASKS = ["permission", "question", "end_stalled", "blocked"] as const;
const NOTE_STANDINGS = ["current", "earlier", "settled"] as const;
const ALWAYS_ON_ROLES = ["supervisor", "resident"] as const;
const BUCKETS = ["running", "queued", "waiting_human", "idle", "unreachable"] as const;
const ACTION_TONES = ["act", "know"] as const;
const CHOICE_ACTIONS = ["allow", "allow_always", "deny", "keys"] as const;
const TOPOLOGY_KINDS = ["single_host", "cluster", "unknown"] as const;
const NOT_STARTED_KINDS = ["not_configured", "no_session", "ended"] as const;
const SUP_STATE_KINDS = ["active", "idle", "needs_human", "unreachable", "not_started"] as const;
const UNREACHABLE_REASONS = ["not_watched"] as const;
const RESIDENT_KINDS = ["idle", "working", "waiting", "down"] as const;
const ROLE_KINDS = ["supervisor", "resident", "worker"] as const;
const DOING_KINDS = ["tool", "job", "task_step", "status"] as const;
const MISSION_STATUS_KINDS = ["halted", "active", "paused", "idle"] as const;
const CAPABILITY_KINDS = ["choices", "inline_text", "resume_mission", "read_only", "info_only"] as const;
const ATTENTION_KINDS = ["active", "snoozed", "settled"] as const;
const LIFECYCLE_KINDS = ["pending", "trial_prepared", "committed", "rolled_back", "rollback_failed"] as const;
const ROLLOUT_STATES = ["current", "upgrading", "rolled_back", "behind"] as const;

export type SystemHealthTone = (typeof TONES)[number];
export type OpsHandler = (typeof OPS_HANDLERS)[number];
export type HomeSource = (typeof SOURCES)[number];
export type SupervisorDownCause = (typeof DOWN_CAUSES)[number];
export type AgentLiveBucket = (typeof BUCKETS)[number];
export type NodeAvailabilityClass =
  | { readonly kind: "always_on" }
  | { readonly kind: "intermittent" };
export type BadgeTone = "success" | "info" | "warning" | "danger" | "neutral";

const readSource = S.oneOf(SOURCES);
const readAsk = S.oneOf(ASKS);
const readAlertRef = S.obj({ key: "s", kind: "s", subject: "s" });
const readMissionRef = S.obj({ id: "n", name: "s" });
const readAutoHandledAlert = S.obj({
  key: "s",
  kind: "s",
  subject: "s",
  text: "s",
  handler: S.oneOf(OPS_HANDLERS),
  fired_at_ms: "n?",
});
const readCapacity = S.obj({ available_bytes: "n", total_bytes: "n", low: "b" });
const readDisk = S.obj({ available_bytes: "n", total_bytes: "n", low: "b", label: "s" });
const readHostResources = S.obj({
  memory: S.nullable(readCapacity),
  disk: S.nullable(readDisk),
});

const REASON_KINDS = [
  "outage_alert",
  "ops_alert",
  "node_offline",
  "mission_halted",
  "supervisor_down",
  "disk_full",
  "resident_missing",
  "node_degraded",
  "agents_unreachable",
  "human_action_needed",
  "low_memory",
  "low_disk",
  "freshness_stale",
] as const;

function readReason(v: unknown, p: string) {
  const r = R(v, p);
  const kind = r.oneOf("kind", REASON_KINDS);
  switch (kind) {
    case "ops_alert":
    case "outage_alert":
      return { kind, alerts: r.arr("alerts", readAlertRef) };
    case "node_offline":
    case "node_degraded":
      return { kind, nodes: r.strs("nodes") };
    case "mission_halted":
      return { kind, missions: r.arr("missions", readMissionRef) };
    case "supervisor_down":
      return { kind, cause: r.oneOf("cause", DOWN_CAUSES) };
    case "disk_full":
      return { kind, ...r.fields({ label: "s", free_bytes: "n", floor_bytes: "n" }) };
    case "resident_missing":
      return { kind, residents: r.strs("residents") };
    case "agents_unreachable":
    case "human_action_needed":
      return { kind, count: r.num("count") };
    case "low_memory":
      return { kind, ...r.fields({ available_bytes: "n", warn_bytes: "n" }) };
    case "low_disk":
      return { kind, ...r.fields({ label: "s", free_bytes: "n", warn_bytes: "n" }) };
    case "freshness_stale":
      return { kind, sources: r.arr("sources", readSource) };
    default:
      return unknownKind(p, kind);
  }
}

const readSystemStatus = (v: unknown, p: string) => {
  const s = R(v, p);
  return {
    tone: s.oneOf("tone", TONES),
    reasons: s.arr("reasons", readReason),
    ops_handling: s.o.ops_handling === undefined ? [] : s.arr("ops_handling", readAutoHandledAlert),
    host_resources: readHostResources(s.o.host_resources, `${p}.host_resources`),
  };
};

const readTopology = (v: unknown, p: string) => {
  const t = R(v, p);
  const kind = t.oneOf("kind", TOPOLOGY_KINDS);
  if (kind === "single_host") return { kind };
  if (kind === "unknown") return { kind };
  return {
    kind,
    ...t.fields({
      control_plane_online: "b",
      workers_online: "n",
      workers_degraded: "n",
      workers_offline: "n",
      total_nodes: "n",
    }),
  };
};

const readNodeKind = S.oneOf(NODE_KINDS);
const readNodeState = S.oneOf(NODE_STATES);
const readNodeSlots = S.obj({ agent_used: "n", agent_total: "n", gate_used: "n", gate_total: "n" });
export type NodeSlotUsage = ReturnType<typeof readNodeSlots>;

const readHomeNode = (v: unknown, p: string) => {
  const n = R(v, p);
  const slots = n.opt("slots", readNodeSlots) ?? undefined;
  return {
    ...n.fields({ name: "s", kind: readNodeKind, state: readNodeState, last_seen_ms: "n?" }),
    always_on: n.o.always_on === undefined ? true : n.bool("always_on"),
    slots,
  };
};

const readCluster = S.obj({ topology: readTopology, nodes: S.arr(readHomeNode) });

const readNotStartedReason = (v: unknown, p: string) => {
  const r = R(v, p);
  const kind = r.oneOf("kind", NOT_STARTED_KINDS);
  if (kind === "not_configured") return { kind };
  if (kind === "no_session") return { kind };
  return { kind, ...r.fields({ how: "s", at_ms: "n?" }) };
};

function readSupervisorState(v: unknown, p: string) {
  const r = R(v, p);
  const kind = r.oneOf("kind", SUP_STATE_KINDS);
  if (kind === "not_started") return { kind, reason: readNotStartedReason(r.o.reason, `${p}.reason`) };
  const seen = r.fields({ session_id: "s", agent_id: "s", host: "s", last_seen_ms: "n?" });
  switch (kind) {
    case "active":
      return { ...seen, kind, ...r.fields({ since_ms: "n?", task_label: "s?", summary: "s?" }) };
    case "idle":
      return { ...seen, kind, ...r.fields({ since_ms: "n?", summary: "s?" }) };
    case "needs_human":
      return {
        ...seen,
        kind,
        ...r.fields({ since_ms: "n?", question: "s?", summary: "s?", reason_code: readAsk }),
      };
    case "unreachable":
      return { ...seen, kind, reason: r.oneOf("reason", UNREACHABLE_REASONS) };
    default:
      return unknownKind(p, kind);
  }
}

const readNote = S.obj({
  text: "s",
  at_ms: "n?",
  standing: S.oneOf(NOTE_STANDINGS),
  tasks: S.arr(S.obj({ id: "n", state: "s" })),
});

const readSupervisor = S.obj({
  state: readSupervisorState,
  latest_notes: S.arr(readNote),
  all_notes: S.arr(readNote),
  all_notes_count: "n",
});

function readResidentState(v: unknown, p: string) {
  const r = R(v, p);
  const kind = r.oneOf("kind", RESIDENT_KINDS);
  if (kind === "idle") return { kind };
  if (kind === "working") return { kind, task: r.num("task") };
  if (kind === "waiting") return { kind, children: r.nums("children") };
  return { kind, reason: r.oneOf("reason", MISSING_REASONS) };
}

const readAlwaysOnResident = S.obj({ name: "s", remote: "b", state: readResidentState });

const readAlwaysOn = S.obj({
  running: "n",
  expected: "n",
  restarts_24h: "n",
  missing: S.arr(
    S.obj({
      id: "s",
      name: "s",
      role: S.oneOf(ALWAYS_ON_ROLES),
      reason: S.oneOf(MISSING_REASONS),
    }),
  ),
  residents: S.arr(readAlwaysOnResident),
});

const readAgentRole = (v: unknown, p: string) => {
  const r = R(v, p);
  const kind = r.oneOf("kind", ROLE_KINDS);
  if (kind === "supervisor") return { kind };
  if (kind === "worker") return { kind };
  return { kind, name: r.str("name") };
};

const readDoing = (v: unknown, p: string) => {
  const r = R(v, p);
  const kind = r.oneOf("kind", DOING_KINDS);
  if (kind === "tool") return { kind, ...r.fields({ tool: "s", summary: "s?" }) };
  if (kind === "job") return { kind, job_kind: r.str("job_kind") };
  if (kind === "task_step") return { kind, state_label: r.str("state_label") };
  return { kind };
};

const readTaskRef = S.obj({
  mission_id: "n?",
  mission_name: "s",
  task_id: "n?",
  title: "s?",
  state_label: "s",
});

const readRemote = (v: unknown, p: string) => {
  const r = R(v, p);
  return {
    ...r.fields({
      job_id: "s?",
      node: "s?",
      engine: "s?",
      model: "s?",
      task_id: "n?",
      mission_id: "n?",
      resident_name: "s?",
      since_ms: "n?",
    }),
    state: r.optStr("state") ?? "leased",
  };
};

const readHomeAgent = S.obj({
  session_id: "s",
  agent_id: "s",
  role: readAgentRole,
  bucket: S.oneOf(BUCKETS),
  since_ms: "n?",
  task: S.nullable(readTaskRef),
  doing: readDoing,
  label: "s?",
  remote: S.opt(readRemote),
});
const readHomeAgents = S.arr(readHomeAgent);

const readAgents = (v: unknown, p: string) => {
  const r = R(v, p);
  return {
    ...r.fields({
      running: "n",
      idle: "n",
      waiting_human: "n",
      unreachable: "n",
      total: "n",
      items: readHomeAgents,
    }),
    queued: r.optNum("queued") ?? 0,
  };
};

const readMissionStatus = (v: unknown, p: string) => {
  const r = R(v, p);
  const kind = r.oneOf("kind", MISSION_STATUS_KINDS);
  if (kind === "halted")
    return { kind, ...r.fields({ reason: "s", at_ms: "n?", halt_event: "n?", gone: "s[]" }) };
  if (kind === "paused") return { kind, reason: r.optStr("reason") };
  if (kind === "active") return { kind };
  return { kind };
};

export interface InFlightTask {
  task_id: number | null;
  title: string | null;
  state_label: string;
  since_ms: number | null;
  conflicts: number;
  earlier_conflicts: number;
  handler?: HandlerKind | null;
  next_retry_at_ms?: number | null;
}

const readInFlight = (v: unknown, p: string): InFlightTask => {
  const tk = R(v, p);
  const row: InFlightTask = tk.fields({
    task_id: "n?",
    title: "s?",
    state_label: "s",
    since_ms: "n?",
    conflicts: "n",
    earlier_conflicts: "n",
  });
  if (tk.o.handler !== undefined) row.handler = normalizeHandlerKind(tk.o.handler);
  if (tk.o.next_retry_at_ms !== undefined) row.next_retry_at_ms = tk.optNum("next_retry_at_ms");
  return row;
};

const readMissionProgress = S.obj({
  id: "n?",
  name: "s",
  status: readMissionStatus,
  total_tasks: "n",
  completed_tasks: "n",
  in_flight_tasks: "n",
  blocked_tasks: "n",
  completion_pct: "n?",
  landed_today: "n",
  in_flight: S.arr(readInFlight),
  last_rejection: S.nullable(S.obj({ task_id: "n?", verdict: "s", reason: "s?", at_ms: "n" })),
});

const readMissions = S.obj({
  active: "n",
  halted: "n",
  paused: "n",
  idle: "n",
  completed: "n",
  total: "n",
  tasks: S.obj({
    total: "n",
    completed: "n",
    in_flight: "n",
    blocked: "n",
    landed_today: "n",
    completion_pct: "n?",
  }),
  items: S.arr(readMissionProgress),
});

const SUBJECT_KINDS = [
  "supervisor_question",
  "escalation",
  "mission_halted",
  "source_held",
  "alert",
  "task_stall",
  "prompt",
  "agent_waiting",
  "task_recovery",
] as const;

function readSubject(v: unknown, p: string) {
  const r = R(v, p);
  const kind = r.oneOf("kind", SUBJECT_KINDS);
  switch (kind) {
    case "supervisor_question":
      return { kind, text: r.optStr("text") };
    case "escalation":
      return { kind, ...r.fields({ why: "s", line: "s", label: "s?" }) };
    case "mission_halted":
      return { kind, ...r.fields({ mission_id: "n", mission_name: "s", reason: "s", gone: "s[]" }) };
    case "source_held":
      return { kind, ...r.fields({ source: "s", waiting: "n", reason: "s?", expires_ms: "n?" }) };
    case "alert": {
      const a: {
        kind: "alert";
        alert_key: string;
        alert_kind: string;
        subject: string;
        text: string;
        verdict?: string | null;
      } = { kind, ...r.fields({ alert_key: "s", alert_kind: "s", subject: "s", text: "s" }) };
      if (r.o.verdict !== undefined) a.verdict = r.optStr("verdict");
      return a;
    }
    case "task_stall":
      return {
        kind,
        ...r.fields({
          task: "n",
          task_state: "s",
          job: "s",
          job_state: "s",
          reason: "s",
          node: "s?",
        }),
      };
    case "prompt":
      return { kind, ...r.fields({ approval_kind: "s", label: "s", summary: "s?", excerpt: "s" }) };
    case "agent_waiting":
      return { kind, ...r.fields({ ask: "s?", text: "s?", label: "s" }) };
    case "task_recovery": {
      const handler = normalizeHandlerKind(r.o.handler);
      if (!handler) throw new HomeSchemaError(`${p}.handler`, "a HandlerKind");
      return {
        kind,
        handler,
        ...r.fields({
          task_id: "n",
          mission_name: "s",
          phase_kind: "s",
          reason: "s",
          next_retry_at_ms: "n?",
          bill_count: "n?",
          total_usd: "s?",
        }),
      };
    }
    default:
      return unknownKind(p, kind);
  }
}

const readChoiceOption = S.obj({
  id: "s",
  label: "s",
  keys: "s[]",
  danger: "b",
  action: S.oneOf(CHOICE_ACTIONS),
});
const readChoiceOptions = S.arr(readChoiceOption);

function readCapability(v: unknown, p: string) {
  const r = R(v, p);
  const kind = r.oneOf("kind", CAPABILITY_KINDS);
  switch (kind) {
    case "choices":
      return { kind, ...r.fields({ approval_id: "s", session_id: "s", options: readChoiceOptions }) };
    case "inline_text":
      return { kind, ...r.fields({ session_id: "s", command: "s?" }) };
    case "resume_mission":
      return { kind, ...r.fields({ mission: "n", halt: "n" }) };
    case "read_only":
      return { kind, command: r.str("command") };
    case "info_only":
      return { kind };
    default:
      return unknownKind(p, kind);
  }
}

function readAttentionBucket(v: unknown, p: string): AttentionBucket {
  if (v === undefined) return { kind: "active" };
  const r = R(v, p);
  const kind = r.oneOf("kind", ATTENTION_KINDS);
  if (kind === "snoozed") return { kind, wake_at_ms: r.num("wake_at_ms") };
  if (kind === "settled") return { kind, settled_at_ms: r.num("settled_at_ms") };
  return { kind };
}

const readActionItem = S.obj({
  key: "s",
  tone: S.oneOf(ACTION_TONES),
  since_ms: "n?",
  session_id: "s?",
  agent_id: "s?",
  subject: readSubject,
  capability: readCapability,
  attention: readAttentionBucket,
});

const readActionRequired = S.obj({
  act_count: "n",
  know_count: "n",
  items: S.arr(readActionItem),
});

function readLifecycle(v: unknown, p: string): UpgradeLifecycle {
  const r = R(v, p);
  const kind = r.oneOf("kind", LIFECYCLE_KINDS);
  const update_id = r.str("update_id");
  switch (kind) {
    case "pending":
    case "trial_prepared":
      return { kind, update_id, ...r.fields({ from_version: "s", to_version: "s" }) };
    case "committed":
      return { kind, update_id, ...r.fields({ version: "s", at_ms: "n" }) };
    case "rolled_back":
      return {
        kind,
        update_id,
        ...r.fields({ restored_version: "s", failed_version: "s", reason: "s", at_ms: "n" }),
      };
    case "rollback_failed":
      return { kind, update_id, ...r.fields({ failed_version: "s", reason: "s", at_ms: "n" }) };
    default:
      return unknownKind(p, kind);
  }
}

const readRollout = (v: unknown, p: string): NodeRolloutStatus => {
  const ro = R(v, p);
  const state = ro.oneOf("state", ROLLOUT_STATES);
  return state === "upgrading"
    ? { state, tag: ro.optStr("tag") }
    : { state, tag: ro.str("tag") };
};

const readUpgradeNode = S.obj({
  name: "s",
  build_sha: "s",
  node_version: "s?",
  rollout: S.opt(readRollout),
}) as (v: unknown, p: string) => HomeNodeBuild;

const readUpgrade = S.obj({
  server_build_sha: "s?",
  nodes: S.arr(readUpgradeNode),
  last: S.opt(readLifecycle),
}) as (v: unknown, p: string) => HomeUpgrade;

const readFreshness = S.obj({
  generated_at_ms: "n",
  stale_after_ms: "n",
  frozen_after_ms: "n",
  incomplete: S.arr(S.obj({ source: S.oneOf(SOURCES), error: "s" })),
});

const readHome = S.obj({
  generated_at_ms: "n",
  freshness: readFreshness,
  system_status: readSystemStatus,
  cluster: readCluster,
  supervisor: readSupervisor,
  always_on: readAlwaysOn,
  agents: readAgents,
  missions: readMissions,
  action_required: readActionRequired,
  upgrade: S.opt(readUpgrade),
});

export type HealthReason = ReturnType<typeof readReason>;
export type AutoHandledAlert = ReturnType<typeof readAutoHandledAlert>;
export type HomeSystemStatus = ReturnType<typeof readSystemStatus>;
export type HomeNodeSummary = ReturnType<typeof readHomeNode>;
export type ClusterTopology = ReturnType<typeof readTopology>;
export type ClusterNodesSummary = ReturnType<typeof readCluster>;
export type SupervisorState = ReturnType<typeof readSupervisorState>;
export type SupervisorSummary = ReturnType<typeof readSupervisor>;
export type AlwaysOnSummary = ReturnType<typeof readAlwaysOn>;
export type HomeAgentSummary = ReturnType<typeof readHomeAgent>;
export type AgentsSummary = ReturnType<typeof readAgents>;
export type MissionStatus = ReturnType<typeof readMissionStatus>;
export type MissionsSummary = ReturnType<typeof readMissions>;
export type ChoiceOption = ReturnType<typeof readChoiceOption>;
export type HomeActionItem = ReturnType<typeof readActionItem>;
export type HomeFreshness = ReturnType<typeof readFreshness>;
export type Home = ReturnType<typeof readHome>;

export const nodeAvailability = (
  node: Pick<HomeNodeSummary, "always_on">,
): NodeAvailabilityClass => (node.always_on ? { kind: "always_on" } : { kind: "intermittent" });

export function formatNodeSlots(slots: NodeSlotUsage | null | undefined): string | null {
  if (!slots) return null;
  const parts = [
    slots.agent_total > 0 ? `Agent ${slots.agent_used}/${slots.agent_total}` : null,
    slots.gate_total > 0 ? `Gate ${slots.gate_used}/${slots.gate_total}` : null,
  ].filter(Boolean);
  return parts.length > 0 ? parts.join(" · ") : null;
}

export function clusterSlotTotals(nodes: readonly Pick<HomeNodeSummary, "state" | "slots">[]): NodeSlotUsage | null {
  let agent_used = 0, agent_total = 0, gate_used = 0, gate_total = 0;
  for (const n of nodes) {
    if (n.state === "lost" || !n.slots) continue;
    agent_used += n.slots.agent_used; agent_total += n.slots.agent_total;
    gate_used += n.slots.gate_used; gate_total += n.slots.gate_total;
  }
  return agent_total > 0 || gate_total > 0 ? { agent_used, agent_total, gate_used, gate_total } : null;
}

export type AdaptiveCellTier = "rich" | "medium" | "small" | "micro";
export type CellStatusTone = "attention" | "error" | "working" | "queued" | "idle" | "unknown";

export function adaptiveCellTier(count: number): AdaptiveCellTier {
  if (count <= 8) return "rich";
  if (count <= 24) return "medium";
  if (count <= 64) return "small";
  return "micro";
}

export const CELL_TONE_CLASS: Record<CellStatusTone, string> = {
  attention: "bg-wait-mark ring-1 ring-warning/60",
  error: "bg-fail-mark ring-1 ring-destructive/60",
  working: "bg-ok-mark",
  queued: "bg-info",
  idle: "bg-idle-mark/55 ring-1 ring-inset ring-surface-border",
  unknown: "bg-surface-border/90 ring-1 ring-inset ring-faint-foreground/45",
};

export function slotSaturationTone(used: number, total: number): "ok" | "warn" | "bad" {
  if (total <= 0) return "ok";
  const ratio = used / total;
  if (ratio >= 0.95) return "bad";
  if (ratio >= 0.8) return "warn";
  return "ok";
}

export function buildSlotBlocks(used: number, total: number, maxBlocks = 20): { totalBlocks: number; filledBlocks: number } {
  if (total <= 0) return { totalBlocks: 0, filledBlocks: 0 };
  const totalBlocks = Math.min(total, maxBlocks);
  const filledBlocks = used <= 0 ? 0 : Math.min(totalBlocks, Math.max(1, Math.round((used / total) * totalBlocks)));
  return { totalBlocks, filledBlocks };
}

export function summarizeActiveAgents(agents: readonly Pick<HomeAgentSummary, "remote">[]) {
  const byNode = new Map<string, number>(), byEngine = new Map<string, number>();
  for (const a of agents) {
    const node = a.remote?.node?.trim(), engine = a.remote?.engine?.trim();
    if (node) byNode.set(node, (byNode.get(node) ?? 0) + 1);
    if (engine) byEngine.set(engine, (byEngine.get(engine) ?? 0) + 1);
  }
  const sort = (m: Map<string, number>) =>
    [...m.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([label, count]) => ({ label, count }));
  return { nodes: sort(byNode), engines: sort(byEngine) };
}

export const normalizeHome = (value: unknown): Home => readHome(value, "home");

const GIB = 1024 ** 3;
export const gib = (bytes: number): string => {
  const v = bytes / GIB;
  return `${v.toFixed(v < 10 ? 1 : 0)} GiB`;
};

const SOURCE_WORDS: Record<HomeSource, [string, string]> = {
  nodes: ["节点", "nodes"],
  attention: ["调度视图", "dispatcher view"],
  missions: ["任务", "missions"],
  alerts: ["告警", "alerts"],
  approvals: ["待回答提示", "prompts"],
};

const DOWN_WORDS: Record<SupervisorDownCause, [string, string]> = {
  unreachable: ["主控失联", "Supervisor unreachable"],
  no_session: ["主控未启动", "Supervisor not started"],
  ended: ["主控已退出", "Supervisor ended"],
};

const names = (list: readonly string[], locale: Locale, shown = 3): string => {
  const head = list.slice(0, shown).join(locale === "zh" ? "、" : ", ");
  const rest = list.length - shown;
  return rest > 0 ? tr(locale, `${head} 等 ${list.length} 个`, `${head} +${rest}`) : head;
};

const nodeHref = (nodes: readonly string[]) =>
  nodes[0] ? `#/hardware?node=${encodeURIComponent(nodes[0])}` : "#/hardware";

const DIAGNOSTIC_ROUTES: Record<string, string> = {};
for (const [href, kinds] of [
  ["#/settings/subscriptions", "credential_health model_auth"],
  ["#/cost", "cost_budget"],
  ["#/features", "unverified_landings"],
  ["#/missions", "source_main_red validator_defect feature_map_sync_stuck frontier_planner_stuck"],
  ["#/graft", "graft_watchdog_stale graft_host_alert"],
  [
    "#/hardware",
    "disk_low memory_low tmpfs_high load_high node_lost archive_failed backup_stale backup_budget drill_failed graft_unhealthy database_size gate_degradation gate_toolchain_unhealthy",
  ],
] as const) {
  for (const k of kinds.split(" ")) DIAGNOSTIC_ROUTES[k] = href;
}

export const diagnosticHref = (kind: string): string =>
  Object.hasOwn(DIAGNOSTIC_ROUTES, kind) ? DIAGNOSTIC_ROUTES[kind] : "#/fleet";

interface OpsAlertGroup {
  id: string;
  key: string;
  keys: string[];
  kind: string;
  subject: string;
  count: number;
  href: string;
}

interface OpsHandlingGroup {
  id: string;
  key: string;
  keys: string[];
  kind: string;
  subject: string;
  count: number;
  handler: OpsHandler;
  href: string;
}

export const isOpsReason = (
  reason: HealthReason,
): reason is Extract<HealthReason, { kind: "ops_alert" | "outage_alert" }> =>
  reason.kind === "ops_alert" || reason.kind === "outage_alert";

const opsAlertGroupId = (a: { key: string; kind: string; subject: string }) =>
  `${a.kind}${isCriticNeededAlert(a) ? ":critic_needed" : ""}\n${a.subject}`;

export function groupOpsAlerts(reasons: readonly HealthReason[]): OpsAlertGroup[] {
  const byId = new Map<string, OpsAlertGroup>();
  for (const reason of reasons) {
    if (!isOpsReason(reason)) continue;
    for (const a of reason.alerts) {
      const id = opsAlertGroupId(a);
      const prev = byId.get(id);
      if (prev) {
        prev.count += 1;
        if (!prev.keys.includes(a.key)) prev.keys.push(a.key);
      } else {
        byId.set(id, { id, key: a.key, keys: [a.key], kind: a.kind, subject: a.subject, count: 1, href: diagnosticHref(a.kind) });
      }
    }
  }
  return [...byId.values()];
}

export function groupOpsHandling(items: readonly AutoHandledAlert[]): OpsHandlingGroup[] {
  const byId = new Map<string, OpsHandlingGroup>();
  for (const item of items) {
    const id = opsAlertGroupId(item);
    const prev = byId.get(id);
    if (prev) {
      prev.count += 1;
      if (!prev.keys.includes(item.key)) prev.keys.push(item.key);
    } else {
      byId.set(id, { id, key: item.key, keys: [item.key], kind: item.kind, subject: item.subject, count: 1, handler: item.handler, href: diagnosticHref(item.kind) });
    }
  }
  return [...byId.values()];
}

export function opsPreviewText(groups: readonly OpsAlertGroup[], locale: Locale): string {
  const names = groups.slice(0, 2).map((g) => alertTitle(g, null, locale));
  const head = names.join(locale === "zh" ? "、" : ", ");
  return groups.length > 2 ? tr(locale, `${head} 等 ${groups.length} 类`, `${head} +${groups.length - 2} more`) : head;
}

export function opsHandlerLabel(handler: OpsHandler, locale: Locale): string {
  return handler === "ops_resident"
    ? tr(locale, "运维常驻自愈", "Ops resident")
    : tr(locale, "主控自愈", "Supervisor");
}

export function reasonWords(
  reason: HealthReason,
  locale: Locale,
): { text: string; href: string | null } {
  const t = (zh: string, en: string) => tr(locale, zh, en);
  switch (reason.kind) {
    case "ops_alert":
    case "outage_alert": {
      const title = reason.kind === "outage_alert" ? t("基础设施告警", "Outage") : t("运维告警", "Operations");
      const list = reason.alerts.map((a) => alertTitle(a, null, locale));
      return { text: `${title} · ${names(list, locale, 2)}`, href: diagnosticHref(reason.alerts[0]?.kind ?? "") };
    }
    case "node_offline": {
      const list = names(reason.nodes, locale);
      return { text: t(`节点离线：${list}`, `Node offline: ${list}`), href: nodeHref(reason.nodes) };
    }
    case "mission_halted": {
      const list = names(reason.missions.map((m) => `#${m.id} ${m.name}`), locale, 2);
      return {
        text: t(`任务阻断：${list}`, `Mission halted: ${list}`),
        href: reason.missions[0] ? `#/missions?mission=${reason.missions[0].id}` : "#/missions",
      };
    }
    case "supervisor_down":
      return { text: t(...DOWN_WORDS[reason.cause]), href: "#/fleet/session_supervisor" };
    case "disk_full": {
      const free = gib(reason.free_bytes);
      return {
        text: t(`磁盘 ${reason.label} 将满 · 剩 ${free}，已停止新执行`, `Disk ${reason.label} full · ${free} free, no new executions`),
        href: "#/hardware",
      };
    }
    case "resident_missing": {
      const list = names(reason.residents, locale);
      return { text: t(`常驻未运行：${list}`, `Not running: ${list}`), href: "#/agents" };
    }
    case "node_degraded": {
      const list = names(reason.nodes, locale);
      return { text: t(`节点降级：${list}`, `Node degraded: ${list}`), href: nodeHref(reason.nodes) };
    }
    case "agents_unreachable":
      return {
        text: t(`${reason.count} 个执行者失联`, `${reason.count} worker${reason.count === 1 ? "" : "s"} unreachable`),
        href: "#/agents",
      };
    case "human_action_needed":
      return { text: t(`${reason.count} 项待你处理`, `${reason.count} to act on`), href: "#/inbox" };
    case "low_memory": {
      const free = gib(reason.available_bytes);
      return { text: t(`内存不足 · 剩 ${free}`, `Low memory · ${free} free`), href: "#/hardware" };
    }
    case "low_disk": {
      const free = gib(reason.free_bytes);
      return { text: t(`磁盘 ${reason.label} 不足 · 剩 ${free}`, `Low disk ${reason.label} · ${free} free`), href: "#/hardware" };
    }
    case "freshness_stale": {
      const idx = locale === "zh" ? 0 : 1;
      const list = reason.sources.map((s) => SOURCE_WORDS[s][idx]).join(locale === "zh" ? "、" : ", ");
      return { text: t(`部分数据未读到：${list}`, `Not read now: ${list}`), href: "#/hardware" };
    }
    default:
      return unknownKind("reason", reason);
  }
}

const DEGRADED_REASONS = new Set<HealthReason["kind"]>([
  "outage_alert",
  "node_offline",
  "mission_halted",
  "supervisor_down",
  "disk_full",
]);

export const reasonTone = (
  reason: HealthReason,
): Exclude<SystemHealthTone, "healthy" | "recovering"> =>
  DEGRADED_REASONS.has(reason.kind) ? "degraded" : "attention";

export function clusterWords(
  topology: ClusterTopology,
  locale: Locale,
): { figure: string; line: string; warn: boolean } {
  const t = (zh: string, en: string) => tr(locale, zh, en);
  if (topology.kind === "single_host")
    return { figure: "1", line: t("单机控制面", "Single host"), warn: false };
  if (topology.kind === "unknown")
    return { figure: "—", line: t("节点列表未读到", "Node list not read"), warn: true };
  const workers = topology.total_nodes - 1;
  const down = topology.workers_offline + topology.workers_degraded;
  const suffix = [
    topology.workers_offline > 0
      ? t(` · ${topology.workers_offline} 离线`, ` · ${topology.workers_offline} offline`)
      : "",
    topology.workers_degraded > 0
      ? t(` · ${topology.workers_degraded} 降级`, ` · ${topology.workers_degraded} degraded`)
      : "",
  ].join("");
  return {
    figure: `${topology.workers_online}/${workers}`,
    line:
      down > 0
        ? t(
            `控制面 + ${topology.workers_online}/${workers} 工作节点在线${suffix}`,
            `Control plane + ${topology.workers_online}/${workers} workers online${suffix}`,
          )
        : t(`控制面 + ${workers} 工作节点在线`, `Control plane + ${workers} workers online`),
    warn: down > 0 || !topology.control_plane_online,
  };
}

const SUP_BADGE: Record<Exclude<SupervisorState["kind"], "not_started">, [BadgeTone, string, string]> = {
  active: ["success", "运行中", "Active"],
  idle: ["info", "空闲", "Idle"],
  needs_human: ["warning", "等待人工", "Needs you"],
  unreachable: ["danger", "失联", "Unreachable"],
};

export function supervisorBadge(
  state: SupervisorState,
  locale: Locale,
): { label: string; tone: BadgeTone } {
  if (state.kind === "not_started") {
    return {
      label: tr(locale, "未启动", "Not started"),
      tone: state.reason.kind === "not_configured" ? "neutral" : "danger",
    };
  }
  const [tone, zh, en] = SUP_BADGE[state.kind];
  return { label: tr(locale, zh, en), tone };
}

const ASK_WORDS: Record<Exclude<(typeof ASKS)[number], "question">, [string, string]> = {
  permission: ["等你批准一个权限确认", "Waiting for you to approve a permission prompt"],
  end_stalled: ["退出一直失败，需要你处理", "Its end keeps failing: settle it"],
  blocked: ["遇到接口故障或交互确认，已暂停等待处理", "Blocked on an API error or interactive prompt"],
};

export function supervisorLine(state: SupervisorState, locale: Locale, now: number): string {
  const t = (zh: string, en: string) => tr(locale, zh, en);
  switch (state.kind) {
    case "active":
      return state.summary ?? state.task_label ?? t("正在处理", "Working");
    case "idle":
      return state.summary ?? t("本轮已结束，等待下一条输入", "Its turn ended; waiting for the next input");
    case "needs_human":
      if (state.reason_code === "permission" || state.reason_code === "end_stalled")
        return t(...ASK_WORDS[state.reason_code]);
      if (state.reason_code === "blocked")
        return state.question ?? t(...ASK_WORDS.blocked);
      return state.question === null
        ? t("它向你提了一个问题", "It asked you a question")
        : t(`向你提问：${state.question}`, `Asks you: ${state.question}`);
    case "unreachable":
      return t(
        "没有 Bridge 在看它：工厂循环停了，或主机断了",
        "No Bridge watches it: the factory loop is down or its host is cut off",
      );
    case "not_started": {
      if (state.reason.kind === "not_configured")
        return t("本机未配置主控（SPAWN_SUPERVISOR）", "This host runs no supervisor (SPAWN_SUPERVISOR)");
      if (state.reason.kind === "no_session")
        return t("主控应当运行，但从未启动过会话", "Expected to run, but it has never started a session");
      const age = state.reason.at_ms !== null ? ageText(now - state.reason.at_ms, locale) : null;
      return t(
        `会话已结束（${state.reason.how}）${age ? `，${age}前` : ""}`,
        `Its session ended (${state.reason.how})${age ? `, ${age} ago` : ""}`,
      );
    }
    default:
      return unknownKind("supervisor.state", state);
  }
}

export function homeAgentName(
  agent: Pick<HomeAgentSummary, "role" | "task" | "agent_id" | "session_id">,
  locale: Locale,
): string {
  const task = agent.task
    ? `${agent.task.mission_name}${agent.task.task_id !== null ? ` T${agent.task.task_id}` : ""}`
    : null;
  if (agent.role.kind === "supervisor") return tr(locale, "主控", "supervisor");
  if (agent.role.kind === "resident")
    return tr(locale, `常驻 · ${task ?? agent.role.name}`, `resident · ${task ?? agent.role.name}`);
  return task ? tr(locale, `执行者 · ${task}`, `worker · ${task}`) : agent.agent_id || agent.session_id;
}

const BUCKET_WORDS: Record<AgentLiveBucket, [string, string]> = {
  running: ["运行中", "working"],
  queued: ["排队中", "queued"],
  waiting_human: ["等你处理", "waiting for you"],
  idle: ["空闲", "idle"],
  unreachable: ["失联", "unreachable"],
};
export const bucketWords = (b: AgentLiveBucket, locale: Locale): string =>
  tr(locale, ...BUCKET_WORDS[b]);

export function doingText(
  agent: Pick<HomeAgentSummary, "doing" | "bucket">,
  locale: Locale,
): string {
  const d = agent.doing;
  if (d.kind === "tool") {
    const tool = d.summary ? `${d.tool} · ${d.summary}` : d.tool;
    return tr(locale, `运行 ${tool}`, `running ${tool}`);
  }
  if (d.kind === "job")
    return tr(locale, `等待后台 ${d.job_kind} 任务`, `waiting on its background ${d.job_kind} job`);
  return d.kind === "task_step" ? taskLabelText(d.state_label, locale) : bucketWords(agent.bucket, locale);
}

export const MISSION_BADGE: Record<
  MissionStatus["kind"],
  { tone: BadgeTone; zh: string; en: string }
> = {
  active: { tone: "info", zh: "进行中", en: "Active" },
  halted: { tone: "danger", zh: "已阻断", en: "Halted" },
  paused: { tone: "neutral", zh: "已暂停", en: "Paused" },
  idle: { tone: "neutral", zh: "待命", en: "Idle" },
};

function humanizeAgentLabel(id: string | null | undefined, locale: Locale): string | null {
  if (!id) return null;
  return id === "agent_supervisor" ? tr(locale, "主控", "Master") : id;
}

export function subjectWords(
  item: Pick<HomeActionItem, "subject" | "tone" | "agent_id" | "session_id">,
  locale: Locale,
  now: number,
): { title: string; detail: string | null; full: string | null } {
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const s = item.subject;
  switch (s.kind) {
    case "supervisor_question":
      return { title: t("主控 Agent 向你提问", "The supervisor asks you"), detail: s.text, full: null };
    case "escalation": {
      const readable = humanizeEscalationLine(s.line, locale);
      const short = oneLine(readable, locale);
      const who = localizeEscalationLabel(s.label || item.agent_id || "", locale);
      const where =
        item.tone === "know" ? t(`${short} · 已通知主控`, `${short} · the supervisor was told`) : short;
      return {
        title: escalationTitle(s.why, locale),
        detail: who ? `${who} · ${where}` : where,
        full: readable !== short ? readable : null,
      };
    }
    case "mission_halted": {
      const w = haltWords(s.reason, s.gone, locale);
      return {
        title: t(
          `任务 #${s.mission_id} ${s.mission_name} 已阻断`,
          `Mission #${s.mission_id} ${s.mission_name} is halted`,
        ),
        detail: w.detail,
        full: w.full,
      };
    }
    case "source_held": {
      const left = s.expires_ms === null ? null : s.expires_ms - now;
      const expiry =
        left === null
          ? ""
          : left <= 0
            ? t("，已过期", ", expired")
            : t(`，${Math.ceil(left / 60_000)} 分钟后过期`, `, expires in ${Math.ceil(left / 60_000)} min`);
      const waiting =
        s.waiting > 0
          ? t(` · ${s.waiting} 个任务等待中`, ` · ${s.waiting} task${s.waiting === 1 ? "" : "s"} waiting`)
          : "";
      return {
        title: t(`源码锁定${expiry}`, `Source held${expiry}`),
        detail: `${s.source}${waiting}${s.reason ? ` · ${s.reason}` : ""}`,
        full: null,
      };
    }
    case "alert": {
      const ref = { key: s.alert_key, kind: s.alert_kind, subject: s.subject };
      const hint = alertActionHint(ref, locale);
      const detail = hint && !s.text.includes(CRITIC_BRIEF_PATH) ? (s.text ? `${s.text} · ${hint}` : hint) : s.text;
      return { title: alertTitle(ref, null, locale), detail, full: null };
    }
    case "task_stall":
      return {
        title:
          s.job_state === "dead_letter"
            ? t(
                `任务 T${s.task} 的远端作业已死信，无人接手`,
                `T${s.task}'s remote job is dead-lettered; no one will pick it up`,
              )
            : t(`任务 T${s.task} 无人推进`, `T${s.task} is not moving`),
        detail: `${s.reason}${s.node ? t(` · 最后在 ${s.node}`, ` · last on ${s.node}`) : ""}`,
        full: null,
      };
    case "prompt":
      return {
        title: humanizeAgentLabel(item.agent_id ?? item.session_id, locale) ?? labelWords(s.label, locale),
        detail: s.summary ?? labelWords(s.label, locale),
        full: null,
      };
    case "agent_waiting": {
      const asked =
        s.ask === "permission" || s.ask === "end_stalled"
          ? t(...ASK_WORDS[s.ask])
          : s.ask === "blocked"
            ? (s.text ?? t(...ASK_WORDS.blocked))
            : (s.text ??
              (s.ask === null && s.label.trim()
                ? labelWords(s.label, locale)
                : t("它在等你回复", "It waits for your reply")));
      return {
        title: humanizeAgentLabel(item.agent_id ?? item.session_id, locale) ?? labelWords(s.label, locale),
        detail: asked,
        full: null,
      };
    }
    case "task_recovery": {
      const display = handlerDisplay(s.handler, locale, now);
      const bill =
        s.bill_count !== null && s.bill_count >= 2 && s.total_usd
          ? t(
              ` · 保留 ${s.bill_count} 笔账单（合计 $${s.total_usd}）待核对`,
              ` · ${s.bill_count} preserved bills ($${s.total_usd}) to reconcile`,
            )
          : "";
      return {
        title: `T${s.task_id} ${s.mission_name} · ${display.label}`,
        detail: `${s.reason}${bill}`,
        full: null,
      };
    }
    default:
      return unknownKind("action.subject", s);
  }
}

export type ActionDestination =
  | { kind: "hash"; href: string; zh: string; en: string }
  | { kind: "agent"; sessionId: string; zh: string; en: string };

const idAfterMarker = (text: string, marker: string): number | null => {
  const at = text.indexOf(marker);
  if (at < 0) return null;
  const digits = /^\d+/.exec(text.slice(at + marker.length))?.[0];
  return digits ? Number(digits) : null;
};

const hashDest = (href: string, zh: string, en: string): ActionDestination => ({
  kind: "hash",
  href,
  zh,
  en,
});
const agentDest = (sessionId: string): ActionDestination => ({
  kind: "agent",
  sessionId,
  zh: "打开 Agent",
  en: "Open agent",
});
const taskDest = (id: number) => hashDest(`#/missions?task=${id}`, `查看任务 T${id}`, `Open T${id}`);
const missionDest = (id: number) =>
  hashDest(`#/missions?mission=${id}`, `查看任务线 #${id}`, `Open mission #${id}`);

function taskOrMissionDest(text: string): ActionDestination | null {
  const tid = idAfterMarker(text, "task #");
  if (tid !== null) return taskDest(tid);
  const mid = idAfterMarker(text, "mission #");
  return mid !== null ? missionDest(mid) : null;
}

export function actionDestination(item: HomeActionItem): ActionDestination | null {
  const s = item.subject;
  switch (s.kind) {
    case "mission_halted":
      return hashDest(`#/missions?mission=${s.mission_id}`, "查看任务线", "Open mission");
    case "source_held":
      return hashDest("#/missions", "查看任务线", "Open missions");
    case "task_stall":
      return taskDest(s.task);
    case "alert":
      return item.session_id ? agentDest(item.session_id) : null;
    case "escalation":
      return taskOrMissionDest(s.line) ?? (item.session_id ? agentDest(item.session_id) : null);
    case "task_recovery":
      return taskDest(s.task_id);
    case "supervisor_question":
    case "prompt":
    case "agent_waiting":
      return item.session_id ? agentDest(item.session_id) : null;
    default:
      return unknownKind("action.destination", s);
  }
}

export function copyFreshness(
  freshness: Pick<HomeFreshness, "generated_at_ms" | "stale_after_ms" | "frozen_after_ms">,
  checkedAt: number | null,
  now: number,
): { level: "fresh" | "aging" | "frozen"; ageMs: number } {
  const ageMs = Math.max(0, now - (checkedAt ?? freshness.generated_at_ms));
  if (ageMs >= freshness.frozen_after_ms) return { level: "frozen", ageMs };
  if (ageMs >= freshness.stale_after_ms) return { level: "aging", ageMs };
  return { level: "fresh", ageMs };
}
