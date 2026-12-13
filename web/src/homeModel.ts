// Home's read model as the server computes it (`GET /api/home`,
// crates/spawn-cli/src/serve/home.rs, docs/api.md "Home"): the typed ADT,
// its strict reader, and the words each closed state is said in. Nothing
// here counts, joins or decides: every figure is the server's; the page
// only says it.
//
// Pure (no DOM, no fetch): `node --test` loads it as it is
// (web/test/homeModel.test.ts). The read itself is homeApi.ts.

import type { AttentionBucket } from "./attentionTriage.ts";
import type { Locale } from "./i18n.ts";
import { tr } from "./i18n.ts";
import { labelWords } from "./approvals.ts";
import type { HomeNodeBuild, HomeUpgrade, NodeRolloutStatus, UpgradeLifecycle } from "./versionSkew.ts";
import { ageText, alertTitle, escalationTitle, haltWords, oneLine, taskLabelText } from "./home.ts";
import { handlerDisplay, normalizeHandlerKind, type HandlerKind } from "./taskRecovery.ts";

// ---------------------------------------------------------------------------
// The ADT

export type { HomeNodeBuild, HomeUpgrade, NodeRolloutStatus, UpgradeLifecycle } from "./versionSkew.ts";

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

/** Whether a node's loss is an outage (issue #622): a server is always on;
 * a machine that sleeps (a laptop, a workstation) is intermittent, and its
 * loss leaves the cluster healthy while an always-on worker is live. */
export type NodeAvailabilityClass = { readonly kind: "always_on" } | { readonly kind: "intermittent" };

export interface HomeNodeSummary {
  name: string;
  kind: NodeKind;
  state: NodeState;
  last_seen_ms: number | null;
  /** As the server says it; read it as [`nodeAvailability`]. An answer from
   * before the class has none, and every node in it was always on. */
  always_on: boolean;
}

/** A node's availability class, from the server's `always_on`. */
export function nodeAvailability(node: Pick<HomeNodeSummary, "always_on">): NodeAvailabilityClass {
  return node.always_on ? { kind: "always_on" } : { kind: "intermittent" };
}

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
  | (SupervisorSeen & { kind: "active"; since_ms: number | null; task_label: string | null; summary: string | null })
  | (SupervisorSeen & { kind: "idle"; since_ms: number | null; summary: string | null })
  | (SupervisorSeen & {
      kind: "needs_human";
      since_ms: number | null;
      reason_code: AskCode;
      /** Its question in its own words, when kept; null otherwise. */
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

/** What a resident is doing (serve/home/fleet.rs `ResidentState`). */
export type ResidentState =
  | { kind: "idle" }
  | { kind: "working"; task: number }
  | { kind: "waiting"; children: number[] }
  | { kind: "down"; reason: MissingReason };

/** One expected resident: where it runs (`remote`: placed on nodes, no
 * terminal on the control plane) and what it is doing. */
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
export type AgentRole = { kind: "supervisor" } | { kind: "resident"; name: string } | { kind: "worker" };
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

/** The active remote job backing a Home agent (#748). */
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
  | { kind: "halted"; reason: string; at_ms: number | null; halt_event: number | null; gone: string[] }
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
  last_rejection: { task_id: number | null; verdict: string; reason: string | null; at_ms: number } | null;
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
  | { kind: "mission_halted"; mission_id: number; mission_name: string; reason: string; gone: string[] }
  | { kind: "source_held"; source: string; waiting: number; reason: string | null; expires_ms: number | null }
  | { kind: "alert"; alert_key: string; alert_kind: string; subject: string; text: string; verdict?: string | null }
  /** A task whose remote job stopped moving it (dead letter with no
   * successor, expired lease or missed retry deadline), read from the ledger
   * (#729) rather than from an alert. */
  | {
      kind: "task_stall";
      task: number;
      task_state: string;
      job: string;
      job_state: string;
      reason: string;
      node: string | null;
    }
  | { kind: "prompt"; approval_kind: string; label: string; summary: string | null; excerpt: string }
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
  /** Its bucket by the owner's triage (#620), the server's verdict. */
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
  /** Null from a server older than #623. */
  upgrade: HomeUpgrade | null;
}

// ---------------------------------------------------------------------------
// The strict reader: a field of the wrong type, or a tag outside its closed
// set, is the server's and the page's disagreement, said at once.

export class HomeSchemaError extends Error {
  constructor(path: string, expected: string) {
    super(`/api/home: ${path} is not ${expected}`);
    this.name = "HomeSchemaError";
  }
}

type Raw = Record<string, unknown>;

function obj(value: unknown, path: string): Raw {
  if (typeof value !== "object" || value === null || Array.isArray(value)) throw new HomeSchemaError(path, "an object");
  return value as Raw;
}

function arr(value: unknown, path: string): unknown[] {
  if (!Array.isArray(value)) throw new HomeSchemaError(path, "an array");
  return value;
}

function num(value: unknown, path: string): number {
  if (typeof value !== "number" || !Number.isFinite(value)) throw new HomeSchemaError(path, "a number");
  return value;
}

function optNum(value: unknown, path: string): number | null {
  return value === null || value === undefined ? null : num(value, path);
}

function str(value: unknown, path: string): string {
  if (typeof value !== "string") throw new HomeSchemaError(path, "a string");
  return value;
}

function optStr(value: unknown, path: string): string | null {
  return value === null || value === undefined ? null : str(value, path);
}

function bool(value: unknown, path: string): boolean {
  if (typeof value !== "boolean") throw new HomeSchemaError(path, "a boolean");
  return value;
}

function oneOf<T extends string>(value: unknown, allowed: readonly T[], path: string): T {
  if (typeof value !== "string" || !(allowed as readonly string[]).includes(value)) {
    throw new HomeSchemaError(path, `one of ${allowed.join(" | ")}`);
  }
  return value as T;
}

function strings(value: unknown, path: string): string[] {
  return arr(value, path).map((item, index) => str(item, `${path}[${index}]`));
}

/** A `kind` tag the page does not know: the exhaustive switches end here. */
function unknownKind(path: string, kind: never): never {
  throw new HomeSchemaError(`${path}.kind`, `a known kind (got ${String(kind)})`);
}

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

function reason(value: unknown, path: string): HealthReason {
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, REASON_KINDS, `${path}.kind`);
  switch (kind) {
    case "outage_alert":
      return {
        kind,
        alerts: arr(raw.alerts, `${path}.alerts`).map((entry, index) => {
          const alert = obj(entry, `${path}.alerts[${index}]`);
          return {
            key: str(alert.key, `${path}.alerts[${index}].key`),
            kind: str(alert.kind, `${path}.alerts[${index}].kind`),
            subject: str(alert.subject, `${path}.alerts[${index}].subject`),
          };
        }),
      };
    case "node_offline":
    case "node_degraded":
      return { kind, nodes: strings(raw.nodes, `${path}.nodes`) };
    case "mission_halted":
      return {
        kind,
        missions: arr(raw.missions, `${path}.missions`).map((entry, index) => {
          const mission = obj(entry, `${path}.missions[${index}]`);
          return { id: num(mission.id, `${path}.missions[${index}].id`), name: str(mission.name, `${path}.missions[${index}].name`) };
        }),
      };
    case "supervisor_down":
      return { kind, cause: oneOf(raw.cause, ["unreachable", "no_session", "ended"] as const, `${path}.cause`) };
    case "disk_full":
      return {
        kind,
        label: str(raw.label, `${path}.label`),
        free_bytes: num(raw.free_bytes, `${path}.free_bytes`),
        floor_bytes: num(raw.floor_bytes, `${path}.floor_bytes`),
      };
    case "resident_missing":
      return { kind, residents: strings(raw.residents, `${path}.residents`) };
    case "agents_unreachable":
    case "human_action_needed":
      return { kind, count: num(raw.count, `${path}.count`) };
    case "low_memory":
      return {
        kind,
        available_bytes: num(raw.available_bytes, `${path}.available_bytes`),
        warn_bytes: num(raw.warn_bytes, `${path}.warn_bytes`),
      };
    case "low_disk":
      return {
        kind,
        label: str(raw.label, `${path}.label`),
        free_bytes: num(raw.free_bytes, `${path}.free_bytes`),
        warn_bytes: num(raw.warn_bytes, `${path}.warn_bytes`),
      };
    case "freshness_stale":
      return { kind, sources: arr(raw.sources, `${path}.sources`).map((source, index) => oneOf(source, SOURCES, `${path}.sources[${index}]`)) };
    default:
      return unknownKind(path, kind);
  }
}

function capacity(value: unknown, path: string): Capacity | null {
  if (value === null) return null;
  const raw = obj(value, path);
  return {
    available_bytes: num(raw.available_bytes, `${path}.available_bytes`),
    total_bytes: num(raw.total_bytes, `${path}.total_bytes`),
    low: bool(raw.low, `${path}.low`),
  };
}

function systemStatus(value: unknown): HomeSystemStatus {
  const raw = obj(value, "system_status");
  const host = obj(raw.host_resources, "system_status.host_resources");
  const disk = capacity(host.disk, "system_status.host_resources.disk");
  return {
    tone: oneOf(raw.tone, ["healthy", "attention", "degraded"] as const, "system_status.tone"),
    reasons: arr(raw.reasons, "system_status.reasons").map((entry, index) => reason(entry, `system_status.reasons[${index}]`)),
    host_resources: {
      memory: capacity(host.memory, "system_status.host_resources.memory"),
      disk: disk && { ...disk, label: str(obj(host.disk, "disk").label, "system_status.host_resources.disk.label") },
    },
  };
}

function cluster(value: unknown): ClusterNodesSummary {
  const raw = obj(value, "cluster");
  const topo = obj(raw.topology, "cluster.topology");
  const kind = oneOf(topo.kind, ["single_host", "cluster", "unknown"] as const, "cluster.topology.kind");
  let topology: ClusterTopology;
  switch (kind) {
    case "single_host":
    case "unknown":
      topology = { kind };
      break;
    case "cluster":
      topology = {
        kind,
        control_plane_online: bool(topo.control_plane_online, "cluster.topology.control_plane_online"),
        workers_online: num(topo.workers_online, "cluster.topology.workers_online"),
        workers_degraded: num(topo.workers_degraded, "cluster.topology.workers_degraded"),
        workers_offline: num(topo.workers_offline, "cluster.topology.workers_offline"),
        total_nodes: num(topo.total_nodes, "cluster.topology.total_nodes"),
      };
      break;
    default:
      return unknownKind("cluster.topology", kind);
  }
  return {
    topology,
    nodes: arr(raw.nodes, "cluster.nodes").map((entry, index) => {
      const path = `cluster.nodes[${index}]`;
      const node = obj(entry, path);
      return {
        name: str(node.name, `${path}.name`),
        kind: oneOf(node.kind, ["control_plane", "worker"] as const, `${path}.kind`),
        state: oneOf(node.state, ["live", "degraded", "lost"] as const, `${path}.state`),
        last_seen_ms: optNum(node.last_seen_ms, `${path}.last_seen_ms`),
        always_on: node.always_on === undefined ? true : bool(node.always_on, `${path}.always_on`),
      };
    }),
  };
}

const ASKS = ["permission", "question", "end_stalled"] as const;

function supervisorState(value: unknown): SupervisorState {
  const path = "supervisor.state";
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, ["active", "idle", "needs_human", "unreachable", "not_started"] as const, `${path}.kind`);
  if (kind === "not_started") {
    const reason = obj(raw.reason, `${path}.reason`);
    const why = oneOf(reason.kind, ["not_configured", "no_session", "ended"] as const, `${path}.reason.kind`);
    return {
      kind,
      reason:
        why === "ended"
          ? { kind: why, how: str(reason.how, `${path}.reason.how`), at_ms: optNum(reason.at_ms, `${path}.reason.at_ms`) }
          : { kind: why },
    };
  }
  const seen: SupervisorSeen = {
    session_id: str(raw.session_id, `${path}.session_id`),
    agent_id: str(raw.agent_id, `${path}.agent_id`),
    host: str(raw.host, `${path}.host`),
    last_seen_ms: optNum(raw.last_seen_ms, `${path}.last_seen_ms`),
  };
  switch (kind) {
    case "active":
      return {
        ...seen,
        kind,
        since_ms: optNum(raw.since_ms, `${path}.since_ms`),
        task_label: optStr(raw.task_label, `${path}.task_label`),
        summary: optStr(raw.summary, `${path}.summary`),
      };
    case "idle":
      return { ...seen, kind, since_ms: optNum(raw.since_ms, `${path}.since_ms`), summary: optStr(raw.summary, `${path}.summary`) };
    case "needs_human":
      return {
        ...seen,
        kind,
        since_ms: optNum(raw.since_ms, `${path}.since_ms`),
        reason_code: oneOf(raw.reason_code, ASKS, `${path}.reason_code`),
        question: optStr(raw.question, `${path}.question`),
        summary: optStr(raw.summary, `${path}.summary`),
      };
    case "unreachable":
      return { ...seen, kind, reason: oneOf(raw.reason, ["not_watched"] as const, `${path}.reason`) };
    default:
      return unknownKind(path, kind);
  }
}

function note(value: unknown, path: string): SupervisorNote {
  const raw = obj(value, path);
  return {
    text: str(raw.text, `${path}.text`),
    at_ms: optNum(raw.at_ms, `${path}.at_ms`),
    standing: oneOf(raw.standing, ["current", "earlier", "settled"] as const, `${path}.standing`),
    tasks: arr(raw.tasks, `${path}.tasks`).map((entry, index) => {
      const task = obj(entry, `${path}.tasks[${index}]`);
      return { id: num(task.id, `${path}.tasks[${index}].id`), state: str(task.state, `${path}.tasks[${index}].state`) };
    }),
  };
}

function supervisor(value: unknown): SupervisorSummary {
  const raw = obj(value, "supervisor");
  return {
    state: supervisorState(raw.state),
    latest_notes: arr(raw.latest_notes, "supervisor.latest_notes").map((entry, index) => note(entry, `supervisor.latest_notes[${index}]`)),
    all_notes: arr(raw.all_notes, "supervisor.all_notes").map((entry, index) => note(entry, `supervisor.all_notes[${index}]`)),
    all_notes_count: num(raw.all_notes_count, "supervisor.all_notes_count"),
  };
}

function alwaysOn(value: unknown): AlwaysOnSummary {
  const raw = obj(value, "always_on");
  return {
    running: num(raw.running, "always_on.running"),
    expected: num(raw.expected, "always_on.expected"),
    restarts_24h: num(raw.restarts_24h, "always_on.restarts_24h"),
    missing: arr(raw.missing, "always_on.missing").map((entry, index) => {
      const path = `always_on.missing[${index}]`;
      const missing = obj(entry, path);
      return {
        id: str(missing.id, `${path}.id`),
        role: oneOf(missing.role, ["supervisor", "resident"] as const, `${path}.role`),
        name: str(missing.name, `${path}.name`),
        reason: oneOf(missing.reason, ["no_session", "ended", "unreachable"] as const, `${path}.reason`),
      };
    }),
    residents: arr(raw.residents, "always_on.residents").map((entry, index) => {
      const path = `always_on.residents[${index}]`;
      const resident = obj(entry, path);
      return {
        name: str(resident.name, `${path}.name`),
        remote: bool(resident.remote, `${path}.remote`),
        state: residentState(resident.state, `${path}.state`),
      };
    }),
  };
}

function residentState(value: unknown, path: string): ResidentState {
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, ["idle", "working", "waiting", "down"] as const, `${path}.kind`);
  switch (kind) {
    case "idle":
      return { kind };
    case "working":
      return { kind, task: num(raw.task, `${path}.task`) };
    case "waiting":
      return {
        kind,
        children: arr(raw.children, `${path}.children`).map((child, index) => num(child, `${path}.children[${index}]`)),
      };
    case "down":
      return { kind, reason: oneOf(raw.reason, ["no_session", "ended", "unreachable"] as const, `${path}.reason`) };
    default:
      return unknownKind(path, kind);
  }
}

function taskRef(value: unknown, path: string): HomeTaskRef | null {
  if (value === null) return null;
  const raw = obj(value, path);
  return {
    mission_id: optNum(raw.mission_id, `${path}.mission_id`),
    mission_name: str(raw.mission_name, `${path}.mission_name`),
    task_id: optNum(raw.task_id, `${path}.task_id`),
    title: optStr(raw.title, `${path}.title`),
    state_label: str(raw.state_label, `${path}.state_label`),
  };
}

function role(value: unknown, path: string): AgentRole {
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, ["supervisor", "resident", "worker"] as const, `${path}.kind`);
  return kind === "resident" ? { kind, name: str(raw.name, `${path}.name`) } : { kind };
}

function doing(value: unknown, path: string): Doing {
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, ["tool", "job", "task_step", "status"] as const, `${path}.kind`);
  switch (kind) {
    case "tool":
      return { kind, tool: str(raw.tool, `${path}.tool`), summary: optStr(raw.summary, `${path}.summary`) };
    case "job":
      return { kind, job_kind: str(raw.job_kind, `${path}.job_kind`) };
    case "task_step":
      return { kind, state_label: str(raw.state_label, `${path}.state_label`) };
    case "status":
      return { kind };
    default:
      return unknownKind(path, kind);
  }
}

const BUCKETS = ["running", "queued", "waiting_human", "idle", "unreachable"] as const;

function agents(value: unknown): AgentsSummary {
  const raw = obj(value, "agents");
  return {
    running: num(raw.running, "agents.running"),
    queued: optNum(raw.queued, "agents.queued") ?? 0,
    idle: num(raw.idle, "agents.idle"),
    waiting_human: num(raw.waiting_human, "agents.waiting_human"),
    unreachable: num(raw.unreachable, "agents.unreachable"),
    total: num(raw.total, "agents.total"),
    items: arr(raw.items, "agents.items").map((entry, index) => {
      const path = `agents.items[${index}]`;
      const agent = obj(entry, path);
      return {
        session_id: str(agent.session_id, `${path}.session_id`),
        agent_id: str(agent.agent_id, `${path}.agent_id`),
        role: role(agent.role, `${path}.role`),
        bucket: oneOf(agent.bucket, BUCKETS, `${path}.bucket`),
        since_ms: optNum(agent.since_ms, `${path}.since_ms`),
        task: taskRef(agent.task, `${path}.task`),
        doing: doing(agent.doing, `${path}.doing`),
        label: optStr(agent.label, `${path}.label`),
        remote: homeRemote(agent.remote, `${path}.remote`),
      };
    }),
  };
}

function homeRemote(value: unknown, path: string): HomeRemote | null {
  if (value === null || value === undefined) return null;
  const raw = obj(value, path);
  return {
    job_id: optStr(raw.job_id, `${path}.job_id`),
    state: optStr(raw.state, `${path}.state`) ?? "leased",
    node: optStr(raw.node, `${path}.node`),
    engine: optStr(raw.engine, `${path}.engine`),
    model: optStr(raw.model, `${path}.model`),
    task_id: optNum(raw.task_id, `${path}.task_id`),
    mission_id: optNum(raw.mission_id, `${path}.mission_id`),
    resident_name: optStr(raw.resident_name, `${path}.resident_name`),
    since_ms: optNum(raw.since_ms, `${path}.since_ms`),
  };
}

function missionStatus(value: unknown, path: string): MissionStatus {
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, ["halted", "active", "paused", "idle"] as const, `${path}.kind`);
  switch (kind) {
    case "halted":
      return {
        kind,
        reason: str(raw.reason, `${path}.reason`),
        at_ms: optNum(raw.at_ms, `${path}.at_ms`),
        halt_event: optNum(raw.halt_event, `${path}.halt_event`),
        gone: strings(raw.gone, `${path}.gone`),
      };
    case "paused":
      return { kind, reason: optStr(raw.reason, `${path}.reason`) };
    case "active":
    case "idle":
      return { kind };
    default:
      return unknownKind(path, kind);
  }
}

function missions(value: unknown): MissionsSummary {
  const raw = obj(value, "missions");
  const tasks = obj(raw.tasks, "missions.tasks");
  return {
    active: num(raw.active, "missions.active"),
    halted: num(raw.halted, "missions.halted"),
    paused: num(raw.paused, "missions.paused"),
    idle: num(raw.idle, "missions.idle"),
    completed: num(raw.completed, "missions.completed"),
    total: num(raw.total, "missions.total"),
    tasks: {
      total: num(tasks.total, "missions.tasks.total"),
      completed: num(tasks.completed, "missions.tasks.completed"),
      in_flight: num(tasks.in_flight, "missions.tasks.in_flight"),
      blocked: num(tasks.blocked, "missions.tasks.blocked"),
      landed_today: num(tasks.landed_today, "missions.tasks.landed_today"),
      completion_pct: optNum(tasks.completion_pct, "missions.tasks.completion_pct"),
    },
    items: arr(raw.items, "missions.items").map((entry, index) => {
      const path = `missions.items[${index}]`;
      const mission = obj(entry, path);
      const rejection = mission.last_rejection === null ? null : obj(mission.last_rejection, `${path}.last_rejection`);
      return {
        id: optNum(mission.id, `${path}.id`),
        name: str(mission.name, `${path}.name`),
        status: missionStatus(mission.status, `${path}.status`),
        total_tasks: num(mission.total_tasks, `${path}.total_tasks`),
        completed_tasks: num(mission.completed_tasks, `${path}.completed_tasks`),
        in_flight_tasks: num(mission.in_flight_tasks, `${path}.in_flight_tasks`),
        blocked_tasks: num(mission.blocked_tasks, `${path}.blocked_tasks`),
        completion_pct: optNum(mission.completion_pct, `${path}.completion_pct`),
        landed_today: num(mission.landed_today, `${path}.landed_today`),
        in_flight: arr(mission.in_flight, `${path}.in_flight`).map((item, at) => {
          const taskPath = `${path}.in_flight[${at}]`;
          const task = obj(item, taskPath);
          const row: InFlightTask = {
            task_id: optNum(task.task_id, `${taskPath}.task_id`),
            title: optStr(task.title, `${taskPath}.title`),
            state_label: str(task.state_label, `${taskPath}.state_label`),
            since_ms: optNum(task.since_ms, `${taskPath}.since_ms`),
            conflicts: num(task.conflicts, `${taskPath}.conflicts`),
            earlier_conflicts: num(task.earlier_conflicts, `${taskPath}.earlier_conflicts`),
          };
          if (task.handler !== undefined) {
            row.handler = normalizeHandlerKind(task.handler);
          }
          if (task.next_retry_at_ms !== undefined) {
            row.next_retry_at_ms = optNum(task.next_retry_at_ms, `${taskPath}.next_retry_at_ms`);
          }
          return row;
        }),
        last_rejection: rejection && {
          task_id: optNum(rejection.task_id, `${path}.last_rejection.task_id`),
          verdict: str(rejection.verdict, `${path}.last_rejection.verdict`),
          reason: optStr(rejection.reason, `${path}.last_rejection.reason`),
          at_ms: num(rejection.at_ms, `${path}.last_rejection.at_ms`),
        },
      };
    }),
  };
}

function subject(value: unknown, path: string): ActionSubject {
  const raw = obj(value, path);
  const kind = oneOf(
    raw.kind,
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
    `${path}.kind`,
  );
  switch (kind) {
    case "supervisor_question":
      return { kind, text: optStr(raw.text, `${path}.text`) };
    case "escalation":
      return { kind, why: str(raw.why, `${path}.why`), line: str(raw.line, `${path}.line`), label: optStr(raw.label, `${path}.label`) };
    case "mission_halted":
      return {
        kind,
        mission_id: num(raw.mission_id, `${path}.mission_id`),
        mission_name: str(raw.mission_name, `${path}.mission_name`),
        reason: str(raw.reason, `${path}.reason`),
        gone: strings(raw.gone, `${path}.gone`),
      };
    case "source_held":
      return {
        kind,
        source: str(raw.source, `${path}.source`),
        waiting: num(raw.waiting, `${path}.waiting`),
        reason: optStr(raw.reason, `${path}.reason`),
        expires_ms: optNum(raw.expires_ms, `${path}.expires_ms`),
      };
    case "alert": {
      const alertSubject: Extract<ActionSubject, { kind: "alert" }> = {
        kind,
        alert_key: str(raw.alert_key, `${path}.alert_key`),
        alert_kind: str(raw.alert_kind, `${path}.alert_kind`),
        subject: str(raw.subject, `${path}.subject`),
        text: str(raw.text, `${path}.text`),
      };
      // R2 P1-5: the Rust answer skips `verdict` entirely when the alert is
      // unjudged (`skip_serializing_if`), so attach the normalized field
      // only when the key is present. An absent verdict stays `undefined`
      // (judgeable); an explicit null/blank normalizes to `null`. Keeping
      // the key absent preserves the deep-equal round trip against
      // web/test/fixtures/home-answer.json.
      if (raw.verdict !== undefined) {
        alertSubject.verdict = optStr(raw.verdict, `${path}.verdict`);
      }
      return alertSubject;
    }
    case "task_stall":
      return {
        kind,
        task: num(raw.task, `${path}.task`),
        task_state: str(raw.task_state, `${path}.task_state`),
        job: str(raw.job, `${path}.job`),
        job_state: str(raw.job_state, `${path}.job_state`),
        reason: str(raw.reason, `${path}.reason`),
        node: optStr(raw.node, `${path}.node`),
      };
    case "prompt":
      return {
        kind,
        approval_kind: str(raw.approval_kind, `${path}.approval_kind`),
        label: str(raw.label, `${path}.label`),
        summary: optStr(raw.summary, `${path}.summary`),
        excerpt: str(raw.excerpt, `${path}.excerpt`),
      };
    case "agent_waiting":
      return { kind, ask: optStr(raw.ask, `${path}.ask`), text: optStr(raw.text, `${path}.text`), label: str(raw.label, `${path}.label`) };
    case "task_recovery": {
      const handler = normalizeHandlerKind(raw.handler);
      if (!handler) throw new HomeSchemaError(`${path}.handler`, "a HandlerKind");
      return {
        kind,
        task_id: num(raw.task_id, `${path}.task_id`),
        mission_name: str(raw.mission_name, `${path}.mission_name`),
        handler,
        phase_kind: str(raw.phase_kind, `${path}.phase_kind`),
        reason: str(raw.reason, `${path}.reason`),
        next_retry_at_ms: optNum(raw.next_retry_at_ms, `${path}.next_retry_at_ms`),
        bill_count: optNum(raw.bill_count, `${path}.bill_count`),
        total_usd: optStr(raw.total_usd, `${path}.total_usd`),
      };
    }
    default:
      return unknownKind(path, kind);
  }
}

function capability(value: unknown, path: string): ActionCapability {
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, ["choices", "inline_text", "resume_mission", "read_only", "info_only"] as const, `${path}.kind`);
  switch (kind) {
    case "choices":
      return {
        kind,
        approval_id: str(raw.approval_id, `${path}.approval_id`),
        session_id: str(raw.session_id, `${path}.session_id`),
        options: arr(raw.options, `${path}.options`).map((entry, index) => {
          const optionPath = `${path}.options[${index}]`;
          const option = obj(entry, optionPath);
          return {
            id: str(option.id, `${optionPath}.id`),
            label: str(option.label, `${optionPath}.label`),
            action: oneOf(option.action, ["allow", "allow_always", "deny", "keys"] as const, `${optionPath}.action`),
            keys: strings(option.keys, `${optionPath}.keys`),
            danger: bool(option.danger, `${optionPath}.danger`),
          };
        }),
      };
    case "inline_text":
      return { kind, session_id: str(raw.session_id, `${path}.session_id`), command: optStr(raw.command, `${path}.command`) };
    case "resume_mission":
      return { kind, mission: num(raw.mission, `${path}.mission`), halt: num(raw.halt, `${path}.halt`) };
    case "read_only":
      return { kind, command: str(raw.command, `${path}.command`) };
    case "info_only":
      return { kind };
    default:
      return unknownKind(path, kind);
  }
}

/** An item's triage bucket; a server older than #620 sends none: active. */
function attentionBucket(value: unknown, path: string): AttentionBucket {
  if (value === undefined) return { kind: "active" };
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, ["active", "snoozed", "settled"] as const, `${path}.kind`);
  switch (kind) {
    case "active":
      return { kind };
    case "snoozed":
      return { kind, wake_at_ms: num(raw.wake_at_ms, `${path}.wake_at_ms`) };
    case "settled":
      return { kind, settled_at_ms: num(raw.settled_at_ms, `${path}.settled_at_ms`) };
    default:
      return unknownKind(path, kind);
  }
}

function actionRequired(value: unknown): ActionRequiredSummary {
  const raw = obj(value, "action_required");
  return {
    act_count: num(raw.act_count, "action_required.act_count"),
    know_count: num(raw.know_count, "action_required.know_count"),
    items: arr(raw.items, "action_required.items").map((entry, index) => {
      const path = `action_required.items[${index}]`;
      const item = obj(entry, path);
      return {
        key: str(item.key, `${path}.key`),
        tone: oneOf(item.tone, ["act", "know"] as const, `${path}.tone`),
        since_ms: optNum(item.since_ms, `${path}.since_ms`),
        session_id: optStr(item.session_id, `${path}.session_id`),
        agent_id: optStr(item.agent_id, `${path}.agent_id`),
        subject: subject(item.subject, `${path}.subject`),
        capability: capability(item.capability, `${path}.capability`),
        attention: attentionBucket(item.attention, `${path}.attention`),
      };
    }),
  };
}

/** `GET /api/home`'s answer, read strictly: throws a HomeSchemaError on any
 * field the server did not send as its ADT says. */
export function normalizeHome(value: unknown): Home {
  const raw = obj(value, "home");
  const fresh = obj(raw.freshness, "freshness");
  return {
    generated_at_ms: num(raw.generated_at_ms, "generated_at_ms"),
    freshness: {
      generated_at_ms: num(fresh.generated_at_ms, "freshness.generated_at_ms"),
      stale_after_ms: num(fresh.stale_after_ms, "freshness.stale_after_ms"),
      frozen_after_ms: num(fresh.frozen_after_ms, "freshness.frozen_after_ms"),
      incomplete: arr(fresh.incomplete, "freshness.incomplete").map((entry, index) => {
        const failed = obj(entry, `freshness.incomplete[${index}]`);
        return {
          source: oneOf(failed.source, SOURCES, `freshness.incomplete[${index}].source`),
          error: str(failed.error, `freshness.incomplete[${index}].error`),
        };
      }),
    },
    system_status: systemStatus(raw.system_status),
    cluster: cluster(raw.cluster),
    supervisor: supervisor(raw.supervisor),
    always_on: alwaysOn(raw.always_on),
    agents: agents(raw.agents),
    missions: missions(raw.missions),
    action_required: actionRequired(raw.action_required),
    upgrade: raw.upgrade === undefined || raw.upgrade === null ? null : upgrade(raw.upgrade),
  };
}

const LIFECYCLE_KINDS = ["pending", "trial_prepared", "committed", "rolled_back", "rollback_failed"] as const;

function lifecycle(value: unknown, path: string): UpgradeLifecycle {
  const raw = obj(value, path);
  const kind = oneOf(raw.kind, LIFECYCLE_KINDS, `${path}.kind`);
  const update_id = str(raw.update_id, `${path}.update_id`);
  switch (kind) {
    case "pending":
    case "trial_prepared":
      return {
        kind,
        update_id,
        from_version: str(raw.from_version, `${path}.from_version`),
        to_version: str(raw.to_version, `${path}.to_version`),
      };
    case "committed":
      return { kind, update_id, version: str(raw.version, `${path}.version`), at_ms: num(raw.at_ms, `${path}.at_ms`) };
    case "rolled_back":
      return {
        kind,
        update_id,
        restored_version: str(raw.restored_version, `${path}.restored_version`),
        failed_version: str(raw.failed_version, `${path}.failed_version`),
        reason: str(raw.reason, `${path}.reason`),
        at_ms: num(raw.at_ms, `${path}.at_ms`),
      };
    case "rollback_failed":
      return {
        kind,
        update_id,
        failed_version: str(raw.failed_version, `${path}.failed_version`),
        reason: str(raw.reason, `${path}.reason`),
        at_ms: num(raw.at_ms, `${path}.at_ms`),
      };
    default:
      return unknownKind(path, kind);
  }
}

const NODE_ROLLOUT_STATES = ["current", "upgrading", "rolled_back", "behind"] as const;

function nodeRollout(value: unknown, path: string): NodeRolloutStatus | null {
  if (value === null || value === undefined) return null;
  const raw = obj(value, path);
  const state = oneOf(raw.state, NODE_ROLLOUT_STATES, `${path}.state`);
  switch (state) {
    case "current":
    case "rolled_back":
    case "behind":
      return { state, tag: str(raw.tag, `${path}.tag`) };
    case "upgrading":
      return { state, tag: optStr(raw.tag, `${path}.tag`) };
    default:
      return unknownKind(path, state);
  }
}

function upgrade(value: unknown): HomeUpgrade {
  const raw = obj(value, "upgrade");
  return {
    server_build_sha: optStr(raw.server_build_sha, "upgrade.server_build_sha"),
    nodes: arr(raw.nodes, "upgrade.nodes").map((entry, index): HomeNodeBuild => {
      const path = `upgrade.nodes[${index}]`;
      const node = obj(entry, path);
      return {
        name: str(node.name, `${path}.name`),
        build_sha: str(node.build_sha, `${path}.build_sha`),
        node_version: optStr(node.node_version, `${path}.node_version`),
        rollout: nodeRollout(node.rollout, `${path}.rollout`),
      };
    }),
    last: raw.last === null || raw.last === undefined ? null : lifecycle(raw.last, "upgrade.last"),
  };
}

// ---------------------------------------------------------------------------
// Words: each closed state in the page's locale (presentation only)

const GIB = 1024 ** 3;

export function gib(bytes: number): string {
  const value = bytes / GIB;
  return `${value.toFixed(value < 10 ? 1 : 0)} GiB`;
}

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

function names(list: readonly string[], locale: Locale, shown = 3): string {
  const head = list.slice(0, shown).join(locale === "zh" ? "、" : ", ");
  const rest = list.length - shown;
  return rest > 0 ? tr(locale, `${head} 等 ${list.length} 个`, `${head} +${rest}`) : head;
}

/** One reason in a pill's words, and the page that answers it. Every pill
 * carries a real destination: `#action-required` scrolls to the Action
 * Required card on this same Overview (the hero handles that hash with a
 * smooth scroll instead of routing), the rest are deep links. */
export function reasonWords(reason: HealthReason, locale: Locale): { text: string; href: string | null } {
  switch (reason.kind) {
    case "outage_alert":
      return {
        text: tr(
          locale,
          `基础设施告警：${names(reason.alerts.map((alert) => alertTitle({ kind: alert.kind, subject: alert.subject }, null, "zh")), "zh", 2)}`,
          `Outage: ${names(reason.alerts.map((alert) => alertTitle({ kind: alert.kind, subject: alert.subject })), "en", 2)}`,
        ),
        href: "#action-required",
      };
    case "node_offline":
      return {
        text: tr(locale, `节点离线：${names(reason.nodes, "zh")}`, `Node offline: ${names(reason.nodes, "en")}`),
        href: reason.nodes[0] ? `#/hardware?node=${encodeURIComponent(reason.nodes[0])}` : "#/hardware",
      };
    case "mission_halted":
      return {
        text: tr(
          locale,
          `任务阻断：${names(reason.missions.map((m) => `#${m.id} ${m.name}`), "zh", 2)}`,
          `Mission halted: ${names(reason.missions.map((m) => `#${m.id} ${m.name}`), "en", 2)}`,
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
        text: tr(locale, `磁盘 ${reason.label} 将满 · 剩 ${gib(reason.free_bytes)}，已停止新执行`, `Disk ${reason.label} full · ${gib(reason.free_bytes)} free, no new executions`),
        href: "#/hardware",
      };
    case "resident_missing":
      return { text: tr(locale, `常驻未运行：${names(reason.residents, "zh")}`, `Not running: ${names(reason.residents, "en")}`), href: "#/agents" };
    case "node_degraded":
      return {
        text: tr(locale, `节点降级：${names(reason.nodes, "zh")}`, `Node degraded: ${names(reason.nodes, "en")}`),
        href: reason.nodes[0] ? `#/hardware?node=${encodeURIComponent(reason.nodes[0])}` : "#/hardware",
      };
    case "agents_unreachable":
      return { text: tr(locale, `${reason.count} 个执行者失联`, `${reason.count} worker${reason.count === 1 ? "" : "s"} unreachable`), href: "#/agents" };
    case "human_action_needed":
      return { text: tr(locale, `${reason.count} 项待你处理`, `${reason.count} to act on`), href: "#action-required" };
    case "low_memory":
      return { text: tr(locale, `内存不足 · 剩 ${gib(reason.available_bytes)}`, `Low memory · ${gib(reason.available_bytes)} free`), href: "#/hardware" };
    case "low_disk":
      return { text: tr(locale, `磁盘 ${reason.label} 不足 · 剩 ${gib(reason.free_bytes)}`, `Low disk ${reason.label} · ${gib(reason.free_bytes)} free`), href: "#/hardware" };
    case "freshness_stale":
      return {
        text: tr(
          locale,
          `部分数据未读到：${reason.sources.map((source) => SOURCE_WORDS[source].zh).join("、")}`,
          `Not read now: ${reason.sources.map((source) => SOURCE_WORDS[source].en).join(", ")}`,
        ),
        href: "#/hardware",
      };
    default:
      return unknownKind("reason", reason);
  }
}

/** Which tone a reason has on its own: the server's rule, said for the
 * pill's colour (the status's own tone is the server's `tone`). */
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

/** The Nodes tile: its figure and its line. */
export function clusterWords(topology: ClusterTopology, locale: Locale): { figure: string; line: string; warn: boolean } {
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
            : tr(locale, `控制面 + ${workers} 工作节点在线`, `Control plane + ${workers} workers online`),
        warn: down > 0 || !topology.control_plane_online,
      };
    }
    default:
      return unknownKind("cluster.topology", topology);
  }
}

export type BadgeTone = "success" | "info" | "warning" | "danger" | "neutral";

/** The supervisor's state badge. */
export function supervisorBadge(state: SupervisorState, locale: Locale): { label: string; tone: BadgeTone } {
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
      return { label: tr(locale, "未启动", "Not started"), tone: state.reason.kind === "not_configured" ? "neutral" : "danger" };
    default:
      return unknownKind("supervisor.state", state);
  }
}

/** The supervisor's line under its badge: what it does, what it waits on,
 * or why it does not run. */
export function supervisorLine(state: SupervisorState, locale: Locale, now: number): string {
  switch (state.kind) {
    case "active":
      return state.summary ?? state.task_label ?? tr(locale, "正在处理", "Working");
    case "idle":
      return state.summary ?? tr(locale, "本轮已结束，等待下一条输入", "Its turn ended; waiting for the next input");
    case "needs_human": {
      const why: Record<AskCode, { zh: string; en: string }> = {
        permission: { zh: "等你批准一个权限确认", en: "Waiting for you to approve a permission prompt" },
        question:
          state.question === null
            ? { zh: "它向你提了一个问题", en: "It asked you a question" }
            : { zh: `向你提问：${state.question}`, en: `Asks you: ${state.question}` },
        end_stalled: { zh: "退出一直失败，需要你处理", en: "Its end keeps failing: settle it" },
      };
      return tr(locale, why[state.reason_code].zh, why[state.reason_code].en);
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
          return tr(locale, "本机未配置主控（SPAWN_SUPERVISOR）", "This host runs no supervisor (SPAWN_SUPERVISOR)");
        case "no_session":
          return tr(locale, "主控应当运行，但从未启动过会话", "Expected to run, but it has never started a session");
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

/** An agent's one name on Home: its role and what it works for. */
export function homeAgentName(agent: Pick<HomeAgentSummary, "role" | "task" | "agent_id" | "session_id">, locale: Locale): string {
  const task = agent.task ? `${agent.task.mission_name}${agent.task.task_id !== null ? ` T${agent.task.task_id}` : ""}` : null;
  switch (agent.role.kind) {
    case "supervisor":
      return tr(locale, "主控", "supervisor");
    case "resident":
      return tr(locale, `常驻 · ${task ?? agent.role.name}`, `resident · ${task ?? agent.role.name}`);
    case "worker":
      return task ? tr(locale, `执行者 · ${task}`, `worker · ${task}`) : agent.agent_id || agent.session_id;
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

export function bucketWords(bucket: AgentLiveBucket, locale: Locale): string {
  return tr(locale, BUCKET_WORDS[bucket].zh, BUCKET_WORDS[bucket].en);
}

/** What an agent is doing, in words. */
export function doingText(agent: Pick<HomeAgentSummary, "doing" | "bucket">, locale: Locale): string {
  const doing = agent.doing;
  switch (doing.kind) {
    case "tool": {
      const tool = doing.summary ? `${doing.tool} · ${doing.summary}` : doing.tool;
      return tr(locale, `运行 ${tool}`, `running ${tool}`);
    }
    case "job":
      return tr(locale, `等待后台 ${doing.job_kind} 任务`, `waiting on its background ${doing.job_kind} job`);
    case "task_step":
      return taskLabelText(doing.state_label, locale);
    case "status":
      return bucketWords(agent.bucket, locale);
    default:
      return unknownKind("agent.doing", doing);
  }
}

export const MISSION_BADGE: Record<MissionStatus["kind"], { tone: BadgeTone; zh: string; en: string }> = {
  active: { tone: "info", zh: "进行中", en: "Active" },
  halted: { tone: "danger", zh: "已阻断", en: "Halted" },
  paused: { tone: "neutral", zh: "已暂停", en: "Paused" },
  idle: { tone: "neutral", zh: "待命", en: "Idle" },
};

/** An action item's title, detail and (when the detail shortens it) the
 * whole text. */
export function subjectWords(
  item: Pick<HomeActionItem, "subject" | "tone" | "agent_id" | "session_id">,
  locale: Locale,
  now: number,
): { title: string; detail: string | null; full: string | null } {
  const subject = item.subject;
  switch (subject.kind) {
    case "supervisor_question":
      return { title: tr(locale, "主控 Agent 向你提问", "The supervisor asks you"), detail: subject.text, full: null };
    case "escalation": {
      const short = oneLine(subject.line, locale);
      const told = item.tone === "know";
      // One line: who is stuck, where, and that it was already told when it was.
      // `label` is the server's name for the agent; the raw id only when it has none.
      const who = subject.label || item.agent_id || "";
      const where = told ? tr(locale, `${short} · 已通知主控`, `${short} · the supervisor was told`) : short;
      const detail = who !== "" ? `${who} · ${where}` : where;
      return { title: escalationTitle(subject.why, locale), detail, full: subject.line !== short ? subject.line : null };
    }
    case "mission_halted": {
      const words = haltWords(subject.reason, subject.gone, locale);
      return {
        title: tr(locale, `任务 #${subject.mission_id} ${subject.mission_name} 已阻断`, `Mission #${subject.mission_id} ${subject.mission_name} is halted`),
        detail: words.detail,
        full: words.full,
      };
    }
    case "source_held": {
      const left = subject.expires_ms === null ? null : subject.expires_ms - now;
      const expiry =
        left === null
          ? ""
          : left <= 0
            ? tr(locale, "，已过期", ", expired")
            : tr(locale, `，${Math.ceil(left / 60_000)} 分钟后过期`, `, expires in ${Math.ceil(left / 60_000)} min`);
      const waiting =
        subject.waiting > 0
          ? tr(locale, ` · ${subject.waiting} 个任务等待中`, ` · ${subject.waiting} task${subject.waiting === 1 ? "" : "s"} waiting`)
          : "";
      return {
        title: tr(locale, `源码锁定${expiry}`, `Source held${expiry}`),
        detail: `${subject.source}${waiting}${subject.reason ? ` · ${subject.reason}` : ""}`,
        full: null,
      };
    }
    case "alert":
      return {
        title: alertTitle({ kind: subject.alert_kind, subject: subject.subject }, null, locale),
        detail: subject.text,
        full: null,
      };
    case "task_stall": {
      const dead = subject.job_state === "dead_letter";
      const title = dead
        ? tr(locale, `任务 T${subject.task} 的远端作业已死信，无人接手`, `T${subject.task}'s remote job is dead-lettered; no one will pick it up`)
        : tr(locale, `任务 T${subject.task} 无人推进`, `T${subject.task} is not moving`);
      const owner = subject.node
        ? tr(locale, ` · 最后在 ${subject.node}`, ` · last on ${subject.node}`)
        : "";
      return { title, detail: `${subject.reason}${owner}`, full: null };
    }
    case "prompt":
      return {
        title: item.agent_id ?? item.session_id ?? labelWords(subject.label, locale),
        detail: subject.summary ?? labelWords(subject.label, locale),
        full: null,
      };
    case "agent_waiting": {
      const asked = subject.ask === "permission"
        ? tr(locale, "等你批准一个权限确认", "Waiting for you to approve a permission prompt")
        : subject.ask === "end_stalled"
          ? tr(locale, "退出一直失败，需要你处理", "Its end keeps failing: settle it")
          : (subject.text ??
            (subject.ask === null && subject.label.trim() !== ""
              ? labelWords(subject.label, locale)
              : tr(locale, "它在等你回复", "It waits for your reply")));
      return { title: item.agent_id ?? item.session_id ?? labelWords(subject.label, locale), detail: asked, full: null };
    }
    case "task_recovery": {
      const display = handlerDisplay(subject.handler, locale, now);
      const billingNote =
        subject.bill_count !== null && subject.bill_count >= 2 && subject.total_usd
          ? tr(
              locale,
              ` · 保留 ${subject.bill_count} 笔账单（合计 $${subject.total_usd}）待核对`,
              ` · ${subject.bill_count} preserved bills ($${subject.total_usd}) to reconcile`,
            )
          : "";
      return {
        title: tr(
          locale,
          `T${subject.task_id} ${subject.mission_name} · ${display.label}`,
          `T${subject.task_id} ${subject.mission_name} · ${display.label}`,
        ),
        detail: `${subject.reason}${billingNote}`,
        full: null,
      };
    }
    default:
      return unknownKind("action.subject", subject);
  }
}

/** Where an Action Required row's deep link goes: a hash route (mission,
 * task, hardware, scorecard) or an agent drawer/session. Pure and
 * unit-tested (web/test/homeModel.test.ts); the row renders the hash
 * destination as a link and already renders OpenAgent for `agent`
 * destinations whenever `item.session_id` is set. */
export type ActionDestination =
  | { kind: "hash"; href: string; zh: string; en: string }
  | { kind: "agent"; sessionId: string; zh: string; en: string };

/** Leading integer after a `marker` (e.g. `"task #"`), or null. */
function idAfterMarker(text: string, marker: string): number | null {
  const at = text.indexOf(marker);
  if (at < 0) return null;
  const digits = /^\d+/.exec(text.slice(at + marker.length))?.[0];
  return digits ? Number(digits) : null;
}

const AGENT_DEST_ZH = "打开 Agent";
const AGENT_DEST_EN = "Open agent";

/** The one deep destination an action item answers with. Every alert and
 * escalation names its target (task/mission/session/hardware/scorecard);
 * rows without a parseable target fall back to their session. */
export function actionDestination(item: HomeActionItem): ActionDestination | null {
  const subject = item.subject;
  switch (subject.kind) {
    case "mission_halted":
      return {
        kind: "hash",
        href: `#/missions?mission=${subject.mission_id}`,
        zh: "查看任务线",
        en: "Open mission",
      };
    case "source_held":
      return { kind: "hash", href: "#/missions", zh: "查看任务线", en: "Open missions" };
    case "task_stall":
      return {
        kind: "hash",
        href: `#/missions?task=${subject.task}`,
        zh: `查看任务 T${subject.task}`,
        en: `Open T${subject.task}`,
      };
    case "alert": {
      const haystack = `${subject.subject} ${subject.alert_key}`;
      const taskId = idAfterMarker(haystack, "task #");
      if (taskId !== null) {
        return {
          kind: "hash",
          href: `#/missions?task=${taskId}`,
          zh: `查看任务 T${taskId}`,
          en: `Open T${taskId}`,
        };
      }
      const missionId = idAfterMarker(haystack, "mission #");
      if (missionId !== null) {
        return {
          kind: "hash",
          href: `#/missions?mission=${missionId}`,
          zh: `查看任务线 #${missionId}`,
          en: `Open mission #${missionId}`,
        };
      }
      // An agent_stuck-style alert names the session itself as its subject.
      if (subject.subject.startsWith("session_")) {
        return { kind: "agent", sessionId: subject.subject, zh: AGENT_DEST_ZH, en: AGENT_DEST_EN };
      }
      const kind = subject.alert_kind;
      if (
        kind.startsWith("node_") ||
        kind.startsWith("disk_") ||
        kind.startsWith("memory_") ||
        kind.startsWith("load_") ||
        kind.startsWith("tmpfs_")
      ) {
        return { kind: "hash", href: "#/hardware", zh: "查看硬件", en: "Open hardware" };
      }
      if (kind === "drill_failed" || kind.startsWith("backup_")) {
        return { kind: "hash", href: "#/scorecard", zh: "查看健康详情", en: "Open scorecard" };
      }
      if (item.session_id) {
        return { kind: "agent", sessionId: item.session_id, zh: AGENT_DEST_ZH, en: AGENT_DEST_EN };
      }
      return null;
    }
    case "escalation": {
      const taskId = idAfterMarker(subject.line, "task #");
      if (taskId !== null) {
        return {
          kind: "hash",
          href: `#/missions?task=${taskId}`,
          zh: `查看任务 T${taskId}`,
          en: `Open T${taskId}`,
        };
      }
      const missionId = idAfterMarker(subject.line, "mission #");
      if (missionId !== null) {
        return {
          kind: "hash",
          href: `#/missions?mission=${missionId}`,
          zh: `查看任务线 #${missionId}`,
          en: `Open mission #${missionId}`,
        };
      }
      if (item.session_id) {
        return { kind: "agent", sessionId: item.session_id, zh: AGENT_DEST_ZH, en: AGENT_DEST_EN };
      }
      return null;
    }
    case "task_recovery":
      return {
        kind: "hash",
        href: `#/missions?task=${subject.task_id}`,
        zh: `查看任务 T${subject.task_id}`,
        en: `Open T${subject.task_id}`,
      };
    case "supervisor_question":
    case "prompt":
    case "agent_waiting":
      return item.session_id
        ? { kind: "agent", sessionId: item.session_id, zh: AGENT_DEST_ZH, en: AGENT_DEST_EN }
        : null;
    default:
      return unknownKind("action.destination", subject);
  }
}

/** How fresh this page's copy is, by the server's own thresholds: the copy's
 * age is the time since it was last read (`checkedAt`), or since it was
 * worked out while none has been read yet. */
export function copyFreshness(
  freshness: Pick<HomeFreshness, "generated_at_ms" | "stale_after_ms" | "frozen_after_ms">,
  checkedAt: number | null,
  now: number,
): { level: "fresh" | "aging" | "frozen"; ageMs: number } {
  const since = checkedAt ?? freshness.generated_at_ms;
  const ageMs = Math.max(0, now - since);
  if (ageMs >= freshness.frozen_after_ms) return { level: "frozen", ageMs };
  if (ageMs >= freshness.stale_after_ms) return { level: "aging", ageMs };
  return { level: "fresh", ageMs };
}
