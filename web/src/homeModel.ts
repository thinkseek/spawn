import type { AttentionBucket } from "./attentionTriage.ts";
import { tr, type Locale } from "./i18n.ts";
import { labelWords } from "./approvals.ts";
import type {
  HomeNodeBuild,
  HomeUpgrade,
  NodeRolloutStatus,
  UpgradeLifecycle,
} from "./versionSkew.ts";
import { ageText, alertTitle, escalationTitle, haltWords, oneLine, taskLabelText } from "./home.ts";
import { handlerDisplay, normalizeHandlerKind, type HandlerKind } from "./taskRecovery.ts";

export type {
  HomeNodeBuild,
  HomeUpgrade,
  NodeRolloutStatus,
  UpgradeLifecycle,
} from "./versionSkew.ts";

export type SystemHealthTone = "healthy" | "attention" | "degraded";
export type HomeSource = "nodes" | "attention" | "missions" | "alerts" | "approvals";
export type SupervisorDownCause = "unreachable" | "no_session" | "ended";
export interface AlertRef {
  key: string;
  kind: string;
  subject: string;
}

export type HealthReason =
  | { kind: "outage_alert"; alerts: AlertRef[] }
  | { kind: "node_offline"; nodes: string[] }
  | { kind: "mission_halted"; missions: Array<{ id: number; name: string }> }
  | { kind: "supervisor_down"; cause: SupervisorDownCause }
  | { kind: "disk_full"; label: string; free_bytes: number; floor_bytes: number }
  | { kind: "resident_missing"; residents: string[] }
  | { kind: "node_degraded"; nodes: string[] }
  | { kind: "agents_unreachable"; count: number }
  | { kind: "human_action_needed"; count: number }
  | { kind: "low_memory"; available_bytes: number; warn_bytes: number }
  | { kind: "low_disk"; label: string; free_bytes: number; warn_bytes: number }
  | { kind: "freshness_stale"; sources: HomeSource[] };

export interface Capacity {
  available_bytes: number;
  total_bytes: number;
  low: boolean;
}
export interface HomeSystemStatus {
  tone: SystemHealthTone;
  reasons: HealthReason[];
  host_resources: { memory: Capacity | null; disk: (Capacity & { label: string }) | null };
}

export type NodeKind = "control_plane" | "worker";
export type NodeState = "live" | "degraded" | "lost";
export type NodeAvailabilityClass =
  | { readonly kind: "always_on" }
  | { readonly kind: "intermittent" };
export interface HomeNodeSummary {
  name: string;
  kind: NodeKind;
  state: NodeState;
  last_seen_ms: number | null;
  always_on: boolean;
}
export const nodeAvailability = (
  node: Pick<HomeNodeSummary, "always_on">,
): NodeAvailabilityClass => (node.always_on ? { kind: "always_on" } : { kind: "intermittent" });

export type ClusterTopology =
  | { kind: "single_host" }
  | {
      kind: "cluster";
      control_plane_online: boolean;
      workers_online: number;
      workers_degraded: number;
      workers_offline: number;
      total_nodes: number;
    }
  | { kind: "unknown" };
export interface ClusterNodesSummary {
  topology: ClusterTopology;
  nodes: HomeNodeSummary[];
}

export type AskCode = "permission" | "question" | "end_stalled";
export type NotStartedReason =
  | { kind: "not_configured" }
  | { kind: "no_session" }
  | { kind: "ended"; how: string; at_ms: number | null };
interface SupervisorSeen {
  session_id: string;
  agent_id: string;
  host: string;
  last_seen_ms: number | null;
}

export type SupervisorState =
  | (SupervisorSeen & {
      kind: "active";
      since_ms: number | null;
      task_label: string | null;
      summary: string | null;
    })
  | (SupervisorSeen & { kind: "idle"; since_ms: number | null; summary: string | null })
  | (SupervisorSeen & {
      kind: "needs_human";
      since_ms: number | null;
      reason_code: AskCode;
      question: string | null;
      summary: string | null;
    })
  | (SupervisorSeen & { kind: "unreachable"; reason: "not_watched" })
  | { kind: "not_started"; reason: NotStartedReason };

export type NoteStanding = "current" | "earlier" | "settled";
export interface SupervisorNote {
  text: string;
  at_ms: number | null;
  standing: NoteStanding;
  tasks: Array<{ id: number; state: string }>;
}
export interface SupervisorSummary {
  state: SupervisorState;
  latest_notes: SupervisorNote[];
  all_notes: SupervisorNote[];
  all_notes_count: number;
}

export type AlwaysOnRole = "supervisor" | "resident";
export type MissingReason = "no_session" | "ended" | "unreachable";
export type ResidentState =
  | { kind: "idle" }
  | { kind: "working"; task: number }
  | { kind: "waiting"; children: number[] }
  | { kind: "down"; reason: MissingReason };
export interface AlwaysOnResident {
  name: string;
  remote: boolean;
  state: ResidentState;
}
export interface AlwaysOnSummary {
  running: number;
  expected: number;
  restarts_24h: number;
  missing: Array<{ id: string; role: AlwaysOnRole; name: string; reason: MissingReason }>;
  residents: AlwaysOnResident[];
}

export type AgentLiveBucket = "running" | "queued" | "waiting_human" | "idle" | "unreachable";
export type AgentRole =
  | { kind: "supervisor" }
  | { kind: "resident"; name: string }
  | { kind: "worker" };
export type Doing =
  | { kind: "tool"; tool: string; summary: string | null }
  | { kind: "job"; job_kind: string }
  | { kind: "task_step"; state_label: string }
  | { kind: "status" };
export interface HomeTaskRef {
  mission_id: number | null;
  mission_name: string;
  task_id: number | null;
  title: string | null;
  state_label: string;
}
export interface HomeRemote {
  job_id: string | null;
  state: string;
  node: string | null;
  engine: string | null;
  model: string | null;
  task_id: number | null;
  mission_id: number | null;
  resident_name: string | null;
  since_ms: number | null;
}
export interface HomeAgentSummary {
  session_id: string;
  agent_id: string;
  role: AgentRole;
  bucket: AgentLiveBucket;
  since_ms: number | null;
  task: HomeTaskRef | null;
  doing: Doing;
  label: string | null;
  remote: HomeRemote | null;
}
export interface AgentsSummary {
  running: number;
  queued: number;
  idle: number;
  waiting_human: number;
  unreachable: number;
  total: number;
  items: HomeAgentSummary[];
}

export type MissionStatus =
  | {
      kind: "halted";
      reason: string;
      at_ms: number | null;
      halt_event: number | null;
      gone: string[];
    }
  | { kind: "active" }
  | { kind: "paused"; reason: string | null }
  | { kind: "idle" };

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
export interface HomeMissionProgress {
  id: number | null;
  name: string;
  status: MissionStatus;
  total_tasks: number;
  completed_tasks: number;
  in_flight_tasks: number;
  blocked_tasks: number;
  completion_pct: number | null;
  landed_today: number;
  in_flight: InFlightTask[];
  last_rejection: {
    task_id: number | null;
    verdict: string;
    reason: string | null;
    at_ms: number;
  } | null;
}
export interface MissionsSummary {
  active: number;
  halted: number;
  paused: number;
  idle: number;
  completed: number;
  total: number;
  tasks: {
    total: number;
    completed: number;
    in_flight: number;
    blocked: number;
    landed_today: number;
    completion_pct: number | null;
  };
  items: HomeMissionProgress[];
}

export type ActionTone = "act" | "know";
export type ActionSubject =
  | { kind: "supervisor_question"; text: string | null }
  | { kind: "escalation"; why: string; line: string; label: string | null }
  | {
      kind: "mission_halted";
      mission_id: number;
      mission_name: string;
      reason: string;
      gone: string[];
    }
  | {
      kind: "source_held";
      source: string;
      waiting: number;
      reason: string | null;
      expires_ms: number | null;
    }
  | {
      kind: "alert";
      alert_key: string;
      alert_kind: string;
      subject: string;
      text: string;
      verdict?: string | null;
    }
  | {
      kind: "task_stall";
      task: number;
      task_state: string;
      job: string;
      job_state: string;
      reason: string;
      node: string | null;
    }
  | {
      kind: "prompt";
      approval_kind: string;
      label: string;
      summary: string | null;
      excerpt: string;
    }
  | { kind: "agent_waiting"; ask: string | null; text: string | null; label: string }
  | {
      kind: "task_recovery";
      task_id: number;
      mission_name: string;
      handler: HandlerKind;
      phase_kind: string;
      reason: string;
      next_retry_at_ms: number | null;
      bill_count: number | null;
      total_usd: string | null;
    };

export type ChoiceAction = "allow" | "allow_always" | "deny" | "keys";
export interface ChoiceOption {
  id: string;
  label: string;
  action: ChoiceAction;
  keys: string[];
  danger: boolean;
}
export type ActionCapability =
  | { kind: "choices"; approval_id: string; session_id: string; options: ChoiceOption[] }
  | { kind: "inline_text"; session_id: string; command: string | null }
  | { kind: "resume_mission"; mission: number; halt: number }
  | { kind: "read_only"; command: string }
  | { kind: "info_only" };

export interface HomeActionItem {
  key: string;
  tone: ActionTone;
  since_ms: number | null;
  session_id: string | null;
  agent_id: string | null;
  subject: ActionSubject;
  capability: ActionCapability;
  attention: AttentionBucket;
}
export interface ActionRequiredSummary {
  act_count: number;
  know_count: number;
  items: HomeActionItem[];
}
export interface HomeFreshness {
  generated_at_ms: number;
  stale_after_ms: number;
  frozen_after_ms: number;
  incomplete: Array<{ source: HomeSource; error: string }>;
}
export interface Home {
  generated_at_ms: number;
  freshness: HomeFreshness;
  system_status: HomeSystemStatus;
  cluster: ClusterNodesSummary;
  supervisor: SupervisorSummary;
  always_on: AlwaysOnSummary;
  agents: AgentsSummary;
  missions: MissionsSummary;
  action_required: ActionRequiredSummary;
  upgrade: HomeUpgrade | null;
}

export class HomeSchemaError extends Error {
  constructor(path: string, expected: string) {
    super(`/api/home: ${path} is not ${expected}`);
    this.name = "HomeSchemaError";
  }
}

type Raw = Record<string, unknown>;
const obj = (v: unknown, p: string): Raw => {
  if (typeof v !== "object" || v === null || Array.isArray(v))
    throw new HomeSchemaError(p, "an object");
  return v as Raw;
};
const arr = (v: unknown, p: string): unknown[] => {
  if (!Array.isArray(v)) throw new HomeSchemaError(p, "an array");
  return v;
};
const num = (v: unknown, p: string): number => {
  if (typeof v !== "number" || !Number.isFinite(v)) throw new HomeSchemaError(p, "a number");
  return v;
};
const optNum = (v: unknown, p: string): number | null => (v == null ? null : num(v, p));
const str = (v: unknown, p: string): string => {
  if (typeof v !== "string") throw new HomeSchemaError(p, "a string");
  return v;
};
const optStr = (v: unknown, p: string): string | null => (v == null ? null : str(v, p));
const bool = (v: unknown, p: string): boolean => {
  if (typeof v !== "boolean") throw new HomeSchemaError(p, "a boolean");
  return v;
};
const oneOf = <T extends string>(v: unknown, allowed: readonly T[], p: string): T => {
  if (typeof v !== "string" || !(allowed as readonly string[]).includes(v))
    throw new HomeSchemaError(p, `one of ${allowed.join(" | ")}`);
  return v as T;
};
const strings = (v: unknown, p: string): string[] => arr(v, p).map((x, i) => str(x, `${p}[${i}]`));
const unknownKind = (p: string, kind: never): never => {
  throw new HomeSchemaError(`${p}.kind`, `a known kind (got ${String(kind)})`);
};

const SOURCES = ["nodes", "attention", "missions", "alerts", "approvals"] as const;
const REASON_KINDS = [
  "outage_alert",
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

function readReason(v: unknown, p: string): HealthReason {
  const r = obj(v, p);
  const kind = oneOf(r.kind, REASON_KINDS, `${p}.kind`);
  switch (kind) {
    case "outage_alert":
      return {
        kind,
        alerts: arr(r.alerts, `${p}.alerts`).map((e, i) => {
          const a = obj(e, `${p}.alerts[${i}]`);
          return {
            key: str(a.key, `${p}.alerts[${i}].key`),
            kind: str(a.kind, `${p}.alerts[${i}].kind`),
            subject: str(a.subject, `${p}.alerts[${i}].subject`),
          };
        }),
      };
    case "node_offline":
    case "node_degraded":
      return { kind, nodes: strings(r.nodes, `${p}.nodes`) };
    case "mission_halted":
      return {
        kind,
        missions: arr(r.missions, `${p}.missions`).map((e, i) => {
          const m = obj(e, `${p}.missions[${i}]`);
          return {
            id: num(m.id, `${p}.missions[${i}].id`),
            name: str(m.name, `${p}.missions[${i}].name`),
          };
        }),
      };
    case "supervisor_down":
      return {
        kind,
        cause: oneOf(r.cause, ["unreachable", "no_session", "ended"] as const, `${p}.cause`),
      };
    case "disk_full":
      return {
        kind,
        label: str(r.label, `${p}.label`),
        free_bytes: num(r.free_bytes, `${p}.free_bytes`),
        floor_bytes: num(r.floor_bytes, `${p}.floor_bytes`),
      };
    case "resident_missing":
      return { kind, residents: strings(r.residents, `${p}.residents`) };
    case "agents_unreachable":
    case "human_action_needed":
      return { kind, count: num(r.count, `${p}.count`) };
    case "low_memory":
      return {
        kind,
        available_bytes: num(r.available_bytes, `${p}.available_bytes`),
        warn_bytes: num(r.warn_bytes, `${p}.warn_bytes`),
      };
    case "low_disk":
      return {
        kind,
        label: str(r.label, `${p}.label`),
        free_bytes: num(r.free_bytes, `${p}.free_bytes`),
        warn_bytes: num(r.warn_bytes, `${p}.warn_bytes`),
      };
    case "freshness_stale":
      return {
        kind,
        sources: arr(r.sources, `${p}.sources`).map((s, i) =>
          oneOf(s, SOURCES, `${p}.sources[${i}]`),
        ),
      };
    default:
      return unknownKind(p, kind);
  }
}

function readCapacity(v: unknown, p: string): Capacity | null {
  if (v === null) return null;
  const r = obj(v, p);
  return {
    available_bytes: num(r.available_bytes, `${p}.available_bytes`),
    total_bytes: num(r.total_bytes, `${p}.total_bytes`),
    low: bool(r.low, `${p}.low`),
  };
}

function readSystemStatus(v: unknown): HomeSystemStatus {
  const r = obj(v, "system_status");
  const h = obj(r.host_resources, "system_status.host_resources");
  const disk = readCapacity(h.disk, "system_status.host_resources.disk");
  return {
    tone: oneOf(r.tone, ["healthy", "attention", "degraded"] as const, "system_status.tone"),
    reasons: arr(r.reasons, "system_status.reasons").map((e, i) =>
      readReason(e, `system_status.reasons[${i}]`),
    ),
    host_resources: {
      memory: readCapacity(h.memory, "system_status.host_resources.memory"),
      disk: disk && {
        ...disk,
        label: str(obj(h.disk, "disk").label, "system_status.host_resources.disk.label"),
      },
    },
  };
}

function readCluster(v: unknown): ClusterNodesSummary {
  const r = obj(v, "cluster");
  const t = obj(r.topology, "cluster.topology");
  const kind = oneOf(
    t.kind,
    ["single_host", "cluster", "unknown"] as const,
    "cluster.topology.kind",
  );
  const topology: ClusterTopology =
    kind === "cluster"
      ? {
          kind,
          control_plane_online: bool(
            t.control_plane_online,
            "cluster.topology.control_plane_online",
          ),
          workers_online: num(t.workers_online, "cluster.topology.workers_online"),
          workers_degraded: num(t.workers_degraded, "cluster.topology.workers_degraded"),
          workers_offline: num(t.workers_offline, "cluster.topology.workers_offline"),
          total_nodes: num(t.total_nodes, "cluster.topology.total_nodes"),
        }
      : { kind };
  return {
    topology,
    nodes: arr(r.nodes, "cluster.nodes").map((e, i) => {
      const p = `cluster.nodes[${i}]`;
      const n = obj(e, p);
      return {
        name: str(n.name, `${p}.name`),
        kind: oneOf(n.kind, ["control_plane", "worker"] as const, `${p}.kind`),
        state: oneOf(n.state, ["live", "degraded", "lost"] as const, `${p}.state`),
        last_seen_ms: optNum(n.last_seen_ms, `${p}.last_seen_ms`),
        always_on: n.always_on === undefined ? true : bool(n.always_on, `${p}.always_on`),
      };
    }),
  };
}

const ASKS = ["permission", "question", "end_stalled"] as const;

function readSupervisorState(v: unknown): SupervisorState {
  const p = "supervisor.state";
  const r = obj(v, p);
  const kind = oneOf(
    r.kind,
    ["active", "idle", "needs_human", "unreachable", "not_started"] as const,
    `${p}.kind`,
  );
  if (kind === "not_started") {
    const whyObj = obj(r.reason, `${p}.reason`);
    const why = oneOf(
      whyObj.kind,
      ["not_configured", "no_session", "ended"] as const,
      `${p}.reason.kind`,
    );
    return {
      kind,
      reason:
        why === "ended"
          ? {
              kind: why,
              how: str(whyObj.how, `${p}.reason.how`),
              at_ms: optNum(whyObj.at_ms, `${p}.reason.at_ms`),
            }
          : { kind: why },
    };
  }
  const seen: SupervisorSeen = {
    session_id: str(r.session_id, `${p}.session_id`),
    agent_id: str(r.agent_id, `${p}.agent_id`),
    host: str(r.host, `${p}.host`),
    last_seen_ms: optNum(r.last_seen_ms, `${p}.last_seen_ms`),
  };
  switch (kind) {
    case "active":
      return {
        ...seen,
        kind,
        since_ms: optNum(r.since_ms, `${p}.since_ms`),
        task_label: optStr(r.task_label, `${p}.task_label`),
        summary: optStr(r.summary, `${p}.summary`),
      };
    case "idle":
      return {
        ...seen,
        kind,
        since_ms: optNum(r.since_ms, `${p}.since_ms`),
        summary: optStr(r.summary, `${p}.summary`),
      };
    case "needs_human":
      return {
        ...seen,
        kind,
        since_ms: optNum(r.since_ms, `${p}.since_ms`),
        reason_code: oneOf(r.reason_code, ASKS, `${p}.reason_code`),
        question: optStr(r.question, `${p}.question`),
        summary: optStr(r.summary, `${p}.summary`),
      };
    case "unreachable":
      return { ...seen, kind, reason: oneOf(r.reason, ["not_watched"] as const, `${p}.reason`) };
    default:
      return unknownKind(p, kind);
  }
}

function readNote(v: unknown, p: string): SupervisorNote {
  const r = obj(v, p);
  return {
    text: str(r.text, `${p}.text`),
    at_ms: optNum(r.at_ms, `${p}.at_ms`),
    standing: oneOf(r.standing, ["current", "earlier", "settled"] as const, `${p}.standing`),
    tasks: arr(r.tasks, `${p}.tasks`).map((e, i) => {
      const t = obj(e, `${p}.tasks[${i}]`);
      return {
        id: num(t.id, `${p}.tasks[${i}].id`),
        state: str(t.state, `${p}.tasks[${i}].state`),
      };
    }),
  };
}

function readResidentState(v: unknown, p: string): ResidentState {
  const r = obj(v, p);
  const kind = oneOf(r.kind, ["idle", "working", "waiting", "down"] as const, `${p}.kind`);
  switch (kind) {
    case "idle":
      return { kind };
    case "working":
      return { kind, task: num(r.task, `${p}.task`) };
    case "waiting":
      return {
        kind,
        children: arr(r.children, `${p}.children`).map((c, i) => num(c, `${p}.children[${i}]`)),
      };
    case "down":
      return {
        kind,
        reason: oneOf(r.reason, ["no_session", "ended", "unreachable"] as const, `${p}.reason`),
      };
    default:
      return unknownKind(p, kind);
  }
}

function readAlwaysOn(v: unknown): AlwaysOnSummary {
  const r = obj(v, "always_on");
  return {
    running: num(r.running, "always_on.running"),
    expected: num(r.expected, "always_on.expected"),
    restarts_24h: num(r.restarts_24h, "always_on.restarts_24h"),
    missing: arr(r.missing, "always_on.missing").map((e, i) => {
      const p = `always_on.missing[${i}]`;
      const m = obj(e, p);
      return {
        id: str(m.id, `${p}.id`),
        role: oneOf(m.role, ["supervisor", "resident"] as const, `${p}.role`),
        name: str(m.name, `${p}.name`),
        reason: oneOf(m.reason, ["no_session", "ended", "unreachable"] as const, `${p}.reason`),
      };
    }),
    residents: arr(r.residents, "always_on.residents").map((e, i) => {
      const p = `always_on.residents[${i}]`;
      const x = obj(e, p);
      return {
        name: str(x.name, `${p}.name`),
        remote: bool(x.remote, `${p}.remote`),
        state: readResidentState(x.state, `${p}.state`),
      };
    }),
  };
}

const BUCKETS = ["running", "queued", "waiting_human", "idle", "unreachable"] as const;

function readAgents(v: unknown): AgentsSummary {
  const r = obj(v, "agents");
  return {
    running: num(r.running, "agents.running"),
    queued: optNum(r.queued, "agents.queued") ?? 0,
    idle: num(r.idle, "agents.idle"),
    waiting_human: num(r.waiting_human, "agents.waiting_human"),
    unreachable: num(r.unreachable, "agents.unreachable"),
    total: num(r.total, "agents.total"),
    items: arr(r.items, "agents.items").map((e, i) => {
      const p = `agents.items[${i}]`;
      const a = obj(e, p);
      const roleRaw = obj(a.role, `${p}.role`);
      const roleKind = oneOf(
        roleRaw.kind,
        ["supervisor", "resident", "worker"] as const,
        `${p}.role.kind`,
      );
      const doingRaw = obj(a.doing, `${p}.doing`);
      const doingKind = oneOf(
        doingRaw.kind,
        ["tool", "job", "task_step", "status"] as const,
        `${p}.doing.kind`,
      );
      const doingVal: Doing =
        doingKind === "tool"
          ? {
              kind: "tool",
              tool: str(doingRaw.tool, `${p}.doing.tool`),
              summary: optStr(doingRaw.summary, `${p}.doing.summary`),
            }
          : doingKind === "job"
            ? { kind: "job", job_kind: str(doingRaw.job_kind, `${p}.doing.job_kind`) }
            : doingKind === "task_step"
              ? {
                  kind: "task_step",
                  state_label: str(doingRaw.state_label, `${p}.doing.state_label`),
                }
              : { kind: "status" };
      const tRaw = a.task === null ? null : obj(a.task, `${p}.task`);
      const remRaw = a.remote == null ? null : obj(a.remote, `${p}.remote`);
      return {
        session_id: str(a.session_id, `${p}.session_id`),
        agent_id: str(a.agent_id, `${p}.agent_id`),
        role:
          roleKind === "resident"
            ? { kind: roleKind, name: str(roleRaw.name, `${p}.role.name`) }
            : { kind: roleKind },
        bucket: oneOf(a.bucket, BUCKETS, `${p}.bucket`),
        since_ms: optNum(a.since_ms, `${p}.since_ms`),
        task: tRaw && {
          mission_id: optNum(tRaw.mission_id, `${p}.task.mission_id`),
          mission_name: str(tRaw.mission_name, `${p}.task.mission_name`),
          task_id: optNum(tRaw.task_id, `${p}.task.task_id`),
          title: optStr(tRaw.title, `${p}.task.title`),
          state_label: str(tRaw.state_label, `${p}.task.state_label`),
        },
        doing: doingVal,
        label: optStr(a.label, `${p}.label`),
        remote: remRaw && {
          job_id: optStr(remRaw.job_id, `${p}.remote.job_id`),
          state: optStr(remRaw.state, `${p}.remote.state`) ?? "leased",
          node: optStr(remRaw.node, `${p}.remote.node`),
          engine: optStr(remRaw.engine, `${p}.remote.engine`),
          model: optStr(remRaw.model, `${p}.remote.model`),
          task_id: optNum(remRaw.task_id, `${p}.remote.task_id`),
          mission_id: optNum(remRaw.mission_id, `${p}.remote.mission_id`),
          resident_name: optStr(remRaw.resident_name, `${p}.remote.resident_name`),
          since_ms: optNum(remRaw.since_ms, `${p}.remote.since_ms`),
        },
      };
    }),
  };
}

function readMissions(v: unknown): MissionsSummary {
  const r = obj(v, "missions");
  const t = obj(r.tasks, "missions.tasks");
  return {
    active: num(r.active, "missions.active"),
    halted: num(r.halted, "missions.halted"),
    paused: num(r.paused, "missions.paused"),
    idle: num(r.idle, "missions.idle"),
    completed: num(r.completed, "missions.completed"),
    total: num(r.total, "missions.total"),
    tasks: {
      total: num(t.total, "missions.tasks.total"),
      completed: num(t.completed, "missions.tasks.completed"),
      in_flight: num(t.in_flight, "missions.tasks.in_flight"),
      blocked: num(t.blocked, "missions.tasks.blocked"),
      landed_today: num(t.landed_today, "missions.tasks.landed_today"),
      completion_pct: optNum(t.completion_pct, "missions.tasks.completion_pct"),
    },
    items: arr(r.items, "missions.items").map((e, i) => {
      const p = `missions.items[${i}]`;
      const m = obj(e, p);
      const st = obj(m.status, `${p}.status`);
      const stKind = oneOf(
        st.kind,
        ["halted", "active", "paused", "idle"] as const,
        `${p}.status.kind`,
      );
      const status: MissionStatus =
        stKind === "halted"
          ? {
              kind: stKind,
              reason: str(st.reason, `${p}.status.reason`),
              at_ms: optNum(st.at_ms, `${p}.status.at_ms`),
              halt_event: optNum(st.halt_event, `${p}.status.halt_event`),
              gone: strings(st.gone, `${p}.status.gone`),
            }
          : stKind === "paused"
            ? { kind: stKind, reason: optStr(st.reason, `${p}.status.reason`) }
            : { kind: stKind };
      const rej = m.last_rejection === null ? null : obj(m.last_rejection, `${p}.last_rejection`);
      return {
        id: optNum(m.id, `${p}.id`),
        name: str(m.name, `${p}.name`),
        status,
        total_tasks: num(m.total_tasks, `${p}.total_tasks`),
        completed_tasks: num(m.completed_tasks, `${p}.completed_tasks`),
        in_flight_tasks: num(m.in_flight_tasks, `${p}.in_flight_tasks`),
        blocked_tasks: num(m.blocked_tasks, `${p}.blocked_tasks`),
        completion_pct: optNum(m.completion_pct, `${p}.completion_pct`),
        landed_today: num(m.landed_today, `${p}.landed_today`),
        in_flight: arr(m.in_flight, `${p}.in_flight`).map((it, at) => {
          const tp = `${p}.in_flight[${at}]`;
          const tk = obj(it, tp);
          const row: InFlightTask = {
            task_id: optNum(tk.task_id, `${tp}.task_id`),
            title: optStr(tk.title, `${tp}.title`),
            state_label: str(tk.state_label, `${tp}.state_label`),
            since_ms: optNum(tk.since_ms, `${tp}.since_ms`),
            conflicts: num(tk.conflicts, `${tp}.conflicts`),
            earlier_conflicts: num(tk.earlier_conflicts, `${tp}.earlier_conflicts`),
          };
          if (tk.handler !== undefined) row.handler = normalizeHandlerKind(tk.handler);
          if (tk.next_retry_at_ms !== undefined)
            row.next_retry_at_ms = optNum(tk.next_retry_at_ms, `${tp}.next_retry_at_ms`);
          return row;
        }),
        last_rejection: rej && {
          task_id: optNum(rej.task_id, `${p}.last_rejection.task_id`),
          verdict: str(rej.verdict, `${p}.last_rejection.verdict`),
          reason: optStr(rej.reason, `${p}.last_rejection.reason`),
          at_ms: num(rej.at_ms, `${p}.last_rejection.at_ms`),
        },
      };
    }),
  };
}

function readSubject(v: unknown, p: string): ActionSubject {
  const r = obj(v, p);
  const kind = oneOf(
    r.kind,
    [
      "supervisor_question",
      "escalation",
      "mission_halted",
      "source_held",
      "alert",
      "task_stall",
      "prompt",
      "agent_waiting",
      "task_recovery",
    ] as const,
    `${p}.kind`,
  );
  switch (kind) {
    case "supervisor_question":
      return { kind, text: optStr(r.text, `${p}.text`) };
    case "escalation":
      return {
        kind,
        why: str(r.why, `${p}.why`),
        line: str(r.line, `${p}.line`),
        label: optStr(r.label, `${p}.label`),
      };
    case "mission_halted":
      return {
        kind,
        mission_id: num(r.mission_id, `${p}.mission_id`),
        mission_name: str(r.mission_name, `${p}.mission_name`),
        reason: str(r.reason, `${p}.reason`),
        gone: strings(r.gone, `${p}.gone`),
      };
    case "source_held":
      return {
        kind,
        source: str(r.source, `${p}.source`),
        waiting: num(r.waiting, `${p}.waiting`),
        reason: optStr(r.reason, `${p}.reason`),
        expires_ms: optNum(r.expires_ms, `${p}.expires_ms`),
      };
    case "alert": {
      const a: Extract<ActionSubject, { kind: "alert" }> = {
        kind,
        alert_key: str(r.alert_key, `${p}.alert_key`),
        alert_kind: str(r.alert_kind, `${p}.alert_kind`),
        subject: str(r.subject, `${p}.subject`),
        text: str(r.text, `${p}.text`),
      };
      if (r.verdict !== undefined) a.verdict = optStr(r.verdict, `${p}.verdict`);
      return a;
    }
    case "task_stall":
      return {
        kind,
        task: num(r.task, `${p}.task`),
        task_state: str(r.task_state, `${p}.task_state`),
        job: str(r.job, `${p}.job`),
        job_state: str(r.job_state, `${p}.job_state`),
        reason: str(r.reason, `${p}.reason`),
        node: optStr(r.node, `${p}.node`),
      };
    case "prompt":
      return {
        kind,
        approval_kind: str(r.approval_kind, `${p}.approval_kind`),
        label: str(r.label, `${p}.label`),
        summary: optStr(r.summary, `${p}.summary`),
        excerpt: str(r.excerpt, `${p}.excerpt`),
      };
    case "agent_waiting":
      return {
        kind,
        ask: optStr(r.ask, `${p}.ask`),
        text: optStr(r.text, `${p}.text`),
        label: str(r.label, `${p}.label`),
      };
    case "task_recovery": {
      const handler = normalizeHandlerKind(r.handler);
      if (!handler) throw new HomeSchemaError(`${p}.handler`, "a HandlerKind");
      return {
        kind,
        task_id: num(r.task_id, `${p}.task_id`),
        mission_name: str(r.mission_name, `${p}.mission_name`),
        handler,
        phase_kind: str(r.phase_kind, `${p}.phase_kind`),
        reason: str(r.reason, `${p}.reason`),
        next_retry_at_ms: optNum(r.next_retry_at_ms, `${p}.next_retry_at_ms`),
        bill_count: optNum(r.bill_count, `${p}.bill_count`),
        total_usd: optStr(r.total_usd, `${p}.total_usd`),
      };
    }
    default:
      return unknownKind(p, kind);
  }
}

function readCapability(v: unknown, p: string): ActionCapability {
  const r = obj(v, p);
  const kind = oneOf(
    r.kind,
    ["choices", "inline_text", "resume_mission", "read_only", "info_only"] as const,
    `${p}.kind`,
  );
  switch (kind) {
    case "choices":
      return {
        kind,
        approval_id: str(r.approval_id, `${p}.approval_id`),
        session_id: str(r.session_id, `${p}.session_id`),
        options: arr(r.options, `${p}.options`).map((e, i) => {
          const op = `${p}.options[${i}]`;
          const o = obj(e, op);
          return {
            id: str(o.id, `${op}.id`),
            label: str(o.label, `${op}.label`),
            action: oneOf(
              o.action,
              ["allow", "allow_always", "deny", "keys"] as const,
              `${op}.action`,
            ),
            keys: strings(o.keys, `${op}.keys`),
            danger: bool(o.danger, `${op}.danger`),
          };
        }),
      };
    case "inline_text":
      return {
        kind,
        session_id: str(r.session_id, `${p}.session_id`),
        command: optStr(r.command, `${p}.command`),
      };
    case "resume_mission":
      return { kind, mission: num(r.mission, `${p}.mission`), halt: num(r.halt, `${p}.halt`) };
    case "read_only":
      return { kind, command: str(r.command, `${p}.command`) };
    case "info_only":
      return { kind };
    default:
      return unknownKind(p, kind);
  }
}

function readAttentionBucket(v: unknown, p: string): AttentionBucket {
  if (v === undefined) return { kind: "active" };
  const r = obj(v, p);
  const kind = oneOf(r.kind, ["active", "snoozed", "settled"] as const, `${p}.kind`);
  if (kind === "snoozed") return { kind, wake_at_ms: num(r.wake_at_ms, `${p}.wake_at_ms`) };
  if (kind === "settled")
    return { kind, settled_at_ms: num(r.settled_at_ms, `${p}.settled_at_ms`) };
  return { kind };
}

function readActionRequired(v: unknown): ActionRequiredSummary {
  const r = obj(v, "action_required");
  return {
    act_count: num(r.act_count, "action_required.act_count"),
    know_count: num(r.know_count, "action_required.know_count"),
    items: arr(r.items, "action_required.items").map((e, i) => {
      const p = `action_required.items[${i}]`;
      const it = obj(e, p);
      return {
        key: str(it.key, `${p}.key`),
        tone: oneOf(it.tone, ["act", "know"] as const, `${p}.tone`),
        since_ms: optNum(it.since_ms, `${p}.since_ms`),
        session_id: optStr(it.session_id, `${p}.session_id`),
        agent_id: optStr(it.agent_id, `${p}.agent_id`),
        subject: readSubject(it.subject, `${p}.subject`),
        capability: readCapability(it.capability, `${p}.capability`),
        attention: readAttentionBucket(it.attention, `${p}.attention`),
      };
    }),
  };
}

function readLifecycle(v: unknown, p: string): UpgradeLifecycle {
  const r = obj(v, p);
  const kind = oneOf(
    r.kind,
    ["pending", "trial_prepared", "committed", "rolled_back", "rollback_failed"] as const,
    `${p}.kind`,
  );
  const update_id = str(r.update_id, `${p}.update_id`);
  switch (kind) {
    case "pending":
    case "trial_prepared":
      return {
        kind,
        update_id,
        from_version: str(r.from_version, `${p}.from_version`),
        to_version: str(r.to_version, `${p}.to_version`),
      };
    case "committed":
      return {
        kind,
        update_id,
        version: str(r.version, `${p}.version`),
        at_ms: num(r.at_ms, `${p}.at_ms`),
      };
    case "rolled_back":
      return {
        kind,
        update_id,
        restored_version: str(r.restored_version, `${p}.restored_version`),
        failed_version: str(r.failed_version, `${p}.failed_version`),
        reason: str(r.reason, `${p}.reason`),
        at_ms: num(r.at_ms, `${p}.at_ms`),
      };
    case "rollback_failed":
      return {
        kind,
        update_id,
        failed_version: str(r.failed_version, `${p}.failed_version`),
        reason: str(r.reason, `${p}.reason`),
        at_ms: num(r.at_ms, `${p}.at_ms`),
      };
    default:
      return unknownKind(p, kind);
  }
}

function readUpgrade(v: unknown): HomeUpgrade {
  const r = obj(v, "upgrade");
  return {
    server_build_sha: optStr(r.server_build_sha, "upgrade.server_build_sha"),
    nodes: arr(r.nodes, "upgrade.nodes").map((e, i): HomeNodeBuild => {
      const p = `upgrade.nodes[${i}]`;
      const n = obj(e, p);
      let rollout: NodeRolloutStatus | null = null;
      if (n.rollout != null) {
        const ro = obj(n.rollout, `${p}.rollout`);
        const state = oneOf(
          ro.state,
          ["current", "upgrading", "rolled_back", "behind"] as const,
          `${p}.rollout.state`,
        );
        rollout =
          state === "upgrading"
            ? { state, tag: optStr(ro.tag, `${p}.rollout.tag`) }
            : { state, tag: str(ro.tag, `${p}.rollout.tag`) };
      }
      return {
        name: str(n.name, `${p}.name`),
        build_sha: str(n.build_sha, `${p}.build_sha`),
        node_version: optStr(n.node_version, `${p}.node_version`),
        rollout,
      };
    }),
    last: r.last == null ? null : readLifecycle(r.last, "upgrade.last"),
  };
}

export function normalizeHome(value: unknown): Home {
  const r = obj(value, "home");
  const f = obj(r.freshness, "freshness");
  const sup = obj(r.supervisor, "supervisor");
  return {
    generated_at_ms: num(r.generated_at_ms, "generated_at_ms"),
    freshness: {
      generated_at_ms: num(f.generated_at_ms, "freshness.generated_at_ms"),
      stale_after_ms: num(f.stale_after_ms, "freshness.stale_after_ms"),
      frozen_after_ms: num(f.frozen_after_ms, "freshness.frozen_after_ms"),
      incomplete: arr(f.incomplete, "freshness.incomplete").map((e, i) => {
        const d = obj(e, `freshness.incomplete[${i}]`);
        return {
          source: oneOf(d.source, SOURCES, `freshness.incomplete[${i}].source`),
          error: str(d.error, `freshness.incomplete[${i}].error`),
        };
      }),
    },
    system_status: readSystemStatus(r.system_status),
    cluster: readCluster(r.cluster),
    supervisor: {
      state: readSupervisorState(sup.state),
      latest_notes: arr(sup.latest_notes, "supervisor.latest_notes").map((e, i) =>
        readNote(e, `supervisor.latest_notes[${i}]`),
      ),
      all_notes: arr(sup.all_notes, "supervisor.all_notes").map((e, i) =>
        readNote(e, `supervisor.all_notes[${i}]`),
      ),
      all_notes_count: num(sup.all_notes_count, "supervisor.all_notes_count"),
    },
    always_on: readAlwaysOn(r.always_on),
    agents: readAgents(r.agents),
    missions: readMissions(r.missions),
    action_required: readActionRequired(r.action_required),
    upgrade: r.upgrade == null ? null : readUpgrade(r.upgrade),
  };
}

const GIB = 1024 ** 3;
export const gib = (bytes: number): string => {
  const v = bytes / GIB;
  return `${v.toFixed(v < 10 ? 1 : 0)} GiB`;
};

const SOURCE_WORDS: Record<HomeSource, { zh: string; en: string }> = {
  nodes: { zh: "节点", en: "nodes" },
  attention: { zh: "调度视图", en: "dispatcher view" },
  missions: { zh: "任务", en: "missions" },
  alerts: { zh: "告警", en: "alerts" },
  approvals: { zh: "待回答提示", en: "prompts" },
};

const DOWN_WORDS: Record<SupervisorDownCause, { zh: string; en: string }> = {
  unreachable: { zh: "主控失联", en: "Supervisor unreachable" },
  no_session: { zh: "主控未启动", en: "Supervisor not started" },
  ended: { zh: "主控已退出", en: "Supervisor ended" },
};

const names = (list: readonly string[], locale: Locale, shown = 3): string => {
  const head = list.slice(0, shown).join(locale === "zh" ? "、" : ", ");
  const rest = list.length - shown;
  return rest > 0 ? tr(locale, `${head} 等 ${list.length} 个`, `${head} +${rest}`) : head;
};

export function reasonWords(
  reason: HealthReason,
  locale: Locale,
): { text: string; href: string | null } {
  switch (reason.kind) {
    case "outage_alert":
      return {
        text: tr(
          locale,
          `基础设施告警：${names(
            reason.alerts.map((a) => alertTitle({ kind: a.kind, subject: a.subject }, null, "zh")),
            "zh",
            2,
          )}`,
          `Outage: ${names(
            reason.alerts.map((a) => alertTitle({ kind: a.kind, subject: a.subject })),
            "en",
            2,
          )}`,
        ),
        href: "#action-required",
      };
    case "node_offline":
      return {
        text: tr(
          locale,
          `节点离线：${names(reason.nodes, "zh")}`,
          `Node offline: ${names(reason.nodes, "en")}`,
        ),
        href: reason.nodes[0]
          ? `#/hardware?node=${encodeURIComponent(reason.nodes[0])}`
          : "#/hardware",
      };
    case "mission_halted":
      return {
        text: tr(
          locale,
          `任务阻断：${names(
            reason.missions.map((m) => `#${m.id} ${m.name}`),
            "zh",
            2,
          )}`,
          `Mission halted: ${names(
            reason.missions.map((m) => `#${m.id} ${m.name}`),
            "en",
            2,
          )}`,
        ),
        href: reason.missions[0] ? `#/missions?mission=${reason.missions[0].id}` : "#/missions",
      };
    case "supervisor_down":
      return {
        text: tr(locale, DOWN_WORDS[reason.cause].zh, DOWN_WORDS[reason.cause].en),
        href: "#/fleet/session_supervisor",
      };
    case "disk_full":
      return {
        text: tr(
          locale,
          `磁盘 ${reason.label} 将满 · 剩 ${gib(reason.free_bytes)}，已停止新执行`,
          `Disk ${reason.label} full · ${gib(reason.free_bytes)} free, no new executions`,
        ),
        href: "#/hardware",
      };
    case "resident_missing":
      return {
        text: tr(
          locale,
          `常驻未运行：${names(reason.residents, "zh")}`,
          `Not running: ${names(reason.residents, "en")}`,
        ),
        href: "#/agents",
      };
    case "node_degraded":
      return {
        text: tr(
          locale,
          `节点降级：${names(reason.nodes, "zh")}`,
          `Node degraded: ${names(reason.nodes, "en")}`,
        ),
        href: reason.nodes[0]
          ? `#/hardware?node=${encodeURIComponent(reason.nodes[0])}`
          : "#/hardware",
      };
    case "agents_unreachable":
      return {
        text: tr(
          locale,
          `${reason.count} 个执行者失联`,
          `${reason.count} worker${reason.count === 1 ? "" : "s"} unreachable`,
        ),
        href: "#/agents",
      };
    case "human_action_needed":
      return {
        text: tr(locale, `${reason.count} 项待你处理`, `${reason.count} to act on`),
        href: "#action-required",
      };
    case "low_memory":
      return {
        text: tr(
          locale,
          `内存不足 · 剩 ${gib(reason.available_bytes)}`,
          `Low memory · ${gib(reason.available_bytes)} free`,
        ),
        href: "#/hardware",
      };
    case "low_disk":
      return {
        text: tr(
          locale,
          `磁盘 ${reason.label} 不足 · 剩 ${gib(reason.free_bytes)}`,
          `Low disk ${reason.label} · ${gib(reason.free_bytes)} free`,
        ),
        href: "#/hardware",
      };
    case "freshness_stale":
      return {
        text: tr(
          locale,
          `部分数据未读到：${reason.sources.map((s) => SOURCE_WORDS[s].zh).join("、")}`,
          `Not read now: ${reason.sources.map((s) => SOURCE_WORDS[s].en).join(", ")}`,
        ),
        href: "#/hardware",
      };
    default:
      return unknownKind("reason", reason);
  }
}

export function reasonTone(reason: HealthReason): Exclude<SystemHealthTone, "healthy"> {
  switch (reason.kind) {
    case "outage_alert":
    case "node_offline":
    case "mission_halted":
    case "supervisor_down":
    case "disk_full":
      return "degraded";
    case "resident_missing":
    case "node_degraded":
    case "agents_unreachable":
    case "human_action_needed":
    case "low_memory":
    case "low_disk":
    case "freshness_stale":
      return "attention";
    default:
      return unknownKind("reason", reason);
  }
}

export function clusterWords(
  topology: ClusterTopology,
  locale: Locale,
): { figure: string; line: string; warn: boolean } {
  switch (topology.kind) {
    case "single_host":
      return { figure: "1", line: tr(locale, "单机控制面", "Single host"), warn: false };
    case "unknown":
      return { figure: "—", line: tr(locale, "节点列表未读到", "Node list not read"), warn: true };
    case "cluster": {
      const workers = topology.total_nodes - 1;
      const down = topology.workers_offline + topology.workers_degraded;
      return {
        figure: `${topology.workers_online}/${workers}`,
        line:
          down > 0
            ? tr(
                locale,
                `控制面 + ${topology.workers_online}/${workers} 工作节点在线${topology.workers_offline > 0 ? ` · ${topology.workers_offline} 离线` : ""}${topology.workers_degraded > 0 ? ` · ${topology.workers_degraded} 降级` : ""}`,
                `Control plane + ${topology.workers_online}/${workers} workers online${topology.workers_offline > 0 ? ` · ${topology.workers_offline} offline` : ""}${topology.workers_degraded > 0 ? ` · ${topology.workers_degraded} degraded` : ""}`,
              )
            : tr(
                locale,
                `控制面 + ${workers} 工作节点在线`,
                `Control plane + ${workers} workers online`,
              ),
        warn: down > 0 || !topology.control_plane_online,
      };
    }
    default:
      return unknownKind("cluster.topology", topology);
  }
}

export type BadgeTone = "success" | "info" | "warning" | "danger" | "neutral";

export function supervisorBadge(
  state: SupervisorState,
  locale: Locale,
): { label: string; tone: BadgeTone } {
  switch (state.kind) {
    case "active":
      return { label: tr(locale, "运行中", "Active"), tone: "success" };
    case "idle":
      return { label: tr(locale, "空闲", "Idle"), tone: "info" };
    case "needs_human":
      return { label: tr(locale, "等待人工", "Needs you"), tone: "warning" };
    case "unreachable":
      return { label: tr(locale, "失联", "Unreachable"), tone: "danger" };
    case "not_started":
      return {
        label: tr(locale, "未启动", "Not started"),
        tone: state.reason.kind === "not_configured" ? "neutral" : "danger",
      };
    default:
      return unknownKind("supervisor.state", state);
  }
}

export function supervisorLine(state: SupervisorState, locale: Locale, now: number): string {
  switch (state.kind) {
    case "active":
      return state.summary ?? state.task_label ?? tr(locale, "正在处理", "Working");
    case "idle":
      return (
        state.summary ??
        tr(locale, "本轮已结束，等待下一条输入", "Its turn ended; waiting for the next input")
      );
    case "needs_human": {
      if (state.reason_code === "permission")
        return tr(locale, "等你批准一个权限确认", "Waiting for you to approve a permission prompt");
      if (state.reason_code === "end_stalled")
        return tr(locale, "退出一直失败，需要你处理", "Its end keeps failing: settle it");
      return state.question === null
        ? tr(locale, "它向你提了一个问题", "It asked you a question")
        : tr(locale, `向你提问：${state.question}`, `Asks you: ${state.question}`);
    }
    case "unreachable":
      return tr(
        locale,
        "没有 Bridge 在看它：工厂循环停了，或主机断了",
        "No Bridge watches it: the factory loop is down or its host is cut off",
      );
    case "not_started":
      switch (state.reason.kind) {
        case "not_configured":
          return tr(
            locale,
            "本机未配置主控（SPAWN_SUPERVISOR）",
            "This host runs no supervisor (SPAWN_SUPERVISOR)",
          );
        case "no_session":
          return tr(
            locale,
            "主控应当运行，但从未启动过会话",
            "Expected to run, but it has never started a session",
          );
        case "ended":
          return tr(
            locale,
            `会话已结束（${state.reason.how}）${state.reason.at_ms !== null ? `，${ageText(now - state.reason.at_ms, "zh")}前` : ""}`,
            `Its session ended (${state.reason.how})${state.reason.at_ms !== null ? `, ${ageText(now - state.reason.at_ms)} ago` : ""}`,
          );
        default:
          return unknownKind("supervisor.state.reason", state.reason);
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
  switch (agent.role.kind) {
    case "supervisor":
      return tr(locale, "主控", "supervisor");
    case "resident":
      return tr(
        locale,
        `常驻 · ${task ?? agent.role.name}`,
        `resident · ${task ?? agent.role.name}`,
      );
    case "worker":
      return task
        ? tr(locale, `执行者 · ${task}`, `worker · ${task}`)
        : agent.agent_id || agent.session_id;
    default:
      return unknownKind("agent.role", agent.role);
  }
}

const BUCKET_WORDS: Record<AgentLiveBucket, { zh: string; en: string }> = {
  running: { zh: "运行中", en: "working" },
  queued: { zh: "排队中", en: "queued" },
  waiting_human: { zh: "等你处理", en: "waiting for you" },
  idle: { zh: "空闲", en: "idle" },
  unreachable: { zh: "失联", en: "unreachable" },
};
export const bucketWords = (b: AgentLiveBucket, locale: Locale): string =>
  tr(locale, BUCKET_WORDS[b].zh, BUCKET_WORDS[b].en);

export function doingText(
  agent: Pick<HomeAgentSummary, "doing" | "bucket">,
  locale: Locale,
): string {
  const d = agent.doing;
  switch (d.kind) {
    case "tool": {
      const tool = d.summary ? `${d.tool} · ${d.summary}` : d.tool;
      return tr(locale, `运行 ${tool}`, `running ${tool}`);
    }
    case "job":
      return tr(
        locale,
        `等待后台 ${d.job_kind} 任务`,
        `waiting on its background ${d.job_kind} job`,
      );
    case "task_step":
      return taskLabelText(d.state_label, locale);
    case "status":
      return bucketWords(agent.bucket, locale);
    default:
      return unknownKind("agent.doing", d);
  }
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

export function subjectWords(
  item: Pick<HomeActionItem, "subject" | "tone" | "agent_id" | "session_id">,
  locale: Locale,
  now: number,
): { title: string; detail: string | null; full: string | null } {
  const s = item.subject;
  switch (s.kind) {
    case "supervisor_question":
      return {
        title: tr(locale, "主控 Agent 向你提问", "The supervisor asks you"),
        detail: s.text,
        full: null,
      };
    case "escalation": {
      const short = oneLine(s.line, locale);
      const who = s.label || item.agent_id || "";
      const where =
        item.tone === "know"
          ? tr(locale, `${short} · 已通知主控`, `${short} · the supervisor was told`)
          : short;
      return {
        title: escalationTitle(s.why, locale),
        detail: who ? `${who} · ${where}` : where,
        full: s.line !== short ? s.line : null,
      };
    }
    case "mission_halted": {
      const w = haltWords(s.reason, s.gone, locale);
      return {
        title: tr(
          locale,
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
            ? tr(locale, "，已过期", ", expired")
            : tr(
                locale,
                `，${Math.ceil(left / 60_000)} 分钟后过期`,
                `, expires in ${Math.ceil(left / 60_000)} min`,
              );
      const waiting =
        s.waiting > 0
          ? tr(
              locale,
              ` · ${s.waiting} 个任务等待中`,
              ` · ${s.waiting} task${s.waiting === 1 ? "" : "s"} waiting`,
            )
          : "";
      return {
        title: tr(locale, `源码锁定${expiry}`, `Source held${expiry}`),
        detail: `${s.source}${waiting}${s.reason ? ` · ${s.reason}` : ""}`,
        full: null,
      };
    }
    case "alert":
      return {
        title: alertTitle({ kind: s.alert_kind, subject: s.subject }, null, locale),
        detail: s.text,
        full: null,
      };
    case "task_stall":
      return {
        title:
          s.job_state === "dead_letter"
            ? tr(
                locale,
                `任务 T${s.task} 的远端作业已死信，无人接手`,
                `T${s.task}'s remote job is dead-lettered; no one will pick it up`,
              )
            : tr(locale, `任务 T${s.task} 无人推进`, `T${s.task} is not moving`),
        detail: `${s.reason}${s.node ? tr(locale, ` · 最后在 ${s.node}`, ` · last on ${s.node}`) : ""}`,
        full: null,
      };
    case "prompt":
      return {
        title: item.agent_id ?? item.session_id ?? labelWords(s.label, locale),
        detail: s.summary ?? labelWords(s.label, locale),
        full: null,
      };
    case "agent_waiting": {
      const asked =
        s.ask === "permission"
          ? tr(locale, "等你批准一个权限确认", "Waiting for you to approve a permission prompt")
          : s.ask === "end_stalled"
            ? tr(locale, "退出一直失败，需要你处理", "Its end keeps failing: settle it")
            : (s.text ??
              (s.ask === null && s.label.trim()
                ? labelWords(s.label, locale)
                : tr(locale, "它在等你回复", "It waits for your reply")));
      return {
        title: item.agent_id ?? item.session_id ?? labelWords(s.label, locale),
        detail: asked,
        full: null,
      };
    }
    case "task_recovery": {
      const display = handlerDisplay(s.handler, locale, now);
      const bill =
        s.bill_count !== null && s.bill_count >= 2 && s.total_usd
          ? tr(
              locale,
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

const agentDest = (sessionId: string): ActionDestination => ({
  kind: "agent",
  sessionId,
  zh: "打开 Agent",
  en: "Open agent",
});
const taskDest = (id: number): ActionDestination => ({
  kind: "hash",
  href: `#/missions?task=${id}`,
  zh: `查看任务 T${id}`,
  en: `Open T${id}`,
});
const missionDest = (id: number): ActionDestination => ({
  kind: "hash",
  href: `#/missions?mission=${id}`,
  zh: `查看任务线 #${id}`,
  en: `Open mission #${id}`,
});

export function actionDestination(item: HomeActionItem): ActionDestination | null {
  const s = item.subject;
  switch (s.kind) {
    case "mission_halted":
      return {
        kind: "hash",
        href: `#/missions?mission=${s.mission_id}`,
        zh: "查看任务线",
        en: "Open mission",
      };
    case "source_held":
      return { kind: "hash", href: "#/missions", zh: "查看任务线", en: "Open missions" };
    case "task_stall":
      return taskDest(s.task);
    case "alert": {
      const hay = `${s.subject} ${s.alert_key}`;
      const tid = idAfterMarker(hay, "task #");
      if (tid !== null) return taskDest(tid);
      const mid = idAfterMarker(hay, "mission #");
      if (mid !== null) return missionDest(mid);
      if (s.subject.startsWith("session_")) return agentDest(s.subject);
      if (/^(node|disk|memory|load|tmpfs)_/.test(s.alert_kind))
        return { kind: "hash", href: "#/hardware", zh: "查看硬件", en: "Open hardware" };
      if (s.alert_kind === "drill_failed" || s.alert_kind.startsWith("backup_")) {
        return { kind: "hash", href: "#/scorecard", zh: "查看健康详情", en: "Open scorecard" };
      }
      return item.session_id ? agentDest(item.session_id) : null;
    }
    case "escalation": {
      const tid = idAfterMarker(s.line, "task #");
      if (tid !== null) return taskDest(tid);
      const mid = idAfterMarker(s.line, "mission #");
      if (mid !== null) return missionDest(mid);
      return item.session_id ? agentDest(item.session_id) : null;
    }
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
