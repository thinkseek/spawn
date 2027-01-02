import {
  Activity,
  ChevronDown,
  Cpu,
  DoorOpen,
  Grid3X3,
  History,
  Layers,
  LayoutGrid,
  Loader2,
  MessageSquare,
  Rows3,
  Search,
  Server,
  Sparkles,
  SquareTerminal,
  Terminal,
} from "lucide-react";
import { useMemo, useState } from "react";
import { terminalMachine } from "../../terminalGeometry.ts";
import {
  compareTerminalListOrder,
  exited,
  type ReadState,
  type Roster,
  type RosterAgent,
} from "../../agentRoster.ts";
import type { AgentControlLease } from "../../agent-runtime/validators.ts";
import type { DiscoveredTerminal } from "../../agentRuntime.ts";
import { statusSince, statusWords } from "../../agentStatus.ts";
import type { FleetHealth } from "../../fleet.ts";
import { relativeTime } from "../../format.ts";
import { currentToolText, shortAgentId } from "../../home.ts";
import type { Locale } from "../../i18n.ts";
import type { Mission, Resident } from "../../missions.ts";
import type { NodeRow } from "../../nodes.ts";
import { ProjectResidentsBand, type LiveResidentSummary } from "./ProjectResidentsBand.tsx";
import {
  EmptyState,
  FOCUS_RING,
  FOCUS_RING_INSET,
  NoticeBanner,
  chip,
  cx,
  tr,
} from "../ui";
import { Badge, type BadgeTone } from "../ui/badge";
import {
  formatEngineLabel,
  isObserveOnlyTerminal,
  isT3CodeTerminal,
  matchesSearch,
  stripTerminalMachine,
  terminalSidebarRow,
} from "./agentConsoleHelpers";
import {
  deriveAgentPresence,
  type AgentPresence,
  type AgentPresenceKind,
} from "./agentPresence.ts";
import { AgentPresenceScene, PRESENCE_ACTIVE_KINDS } from "./AgentPresenceScene";
import { deriveSwarmLoadSummary, formatRssKib } from "./swarmLoad.ts";
import {
  CELL_TONE_CLASS,
  SWARM_COMPACT_ANIMATED_PULSE_CAP,
  SWARM_GUARDIAN_COMPACT_THRESHOLD,
  SWARM_MATRIX_THRESHOLD,
  SWARM_NODE_SELECT_THRESHOLD,
  adaptiveCellTier,
  bucketPulseTone,
  buildSwarmGroups,
  deriveDistributionSegments,
  effectiveSwarmGroupMode,
  type SwarmGroupMode,
  type SwarmRoleFilter,
} from "./swarmScale.ts";

export type SwarmStatusFilter = "all" | SwarmPulseBucket;
export type SwarmDensityMode = "auto" | "cards" | "compact" | "matrix";
export type SwarmRoleKind = "supervisor" | "guardian" | "resident" | "worker";
export type SwarmPulseBucket = "attention" | "working" | "queued" | "idle" | "unknown" | "error";
export type GuardianCardStatus = "running" | "idle" | "attention" | "recovering" | "offline";

export const SWARM_COMPACT_THRESHOLD = 12;

export function effectiveSwarmDensity(
  mode: SwarmDensityMode,
  activeCount: number,
): "cards" | "compact" | "matrix" {
  if (mode === "cards" || mode === "compact" || mode === "matrix") return mode;
  if (activeCount > SWARM_MATRIX_THRESHOLD) return "matrix";
  return activeCount > SWARM_COMPACT_THRESHOLD ? "compact" : "cards";
}

export interface NodeGuardianCardModel {
  nodeName: string;
  nodeOnline: boolean;
  status: GuardianCardStatus;
  statusLabel: string;
  liveAddress: string | null;
  agentId: string | null;
  sessionId: string | null;
  activity: string;
  screenPreview: readonly string[] | null;
  coresHint: string | null;
  engineHint: string | null;
  modelHint: string | null;
  primaryModel: string | null;
  fallback: boolean;
  fallbackReason: string | null;
  poolSize: number | null;
  healthyCandidates: number | null;
  restarts: number;
  lastError: string | null;
  updatedAtMs: number | null;
}

export interface SwarmAgentItem {
  key: string;
  name: string;
  fullId: string;
  role: SwarmRoleKind;
  roleLabel: string;
  bucket: SwarmPulseBucket;
  statusLabel: string;
  node: string;
  engineHint: string | null;
  activity: string;
  screenPreview: readonly string[] | null;
  sinceMs: number | null;
  terminalAddress: string | null;
  sessionId: string | null;
  interactive: boolean;
  isT3?: boolean;
  controlLease?: AgentControlLease | null;
  searchHaystack: string;
}

const BUCKET_RANK: Record<SwarmPulseBucket, number> = {
  attention: 0,
  working: 1,
  queued: 2,
  idle: 3,
  unknown: 4,
  error: 5,
};

const ROLE_ORDER: Record<SwarmRoleKind, number> = {
  supervisor: 0,
  guardian: 1,
  resident: 2,
  worker: 3,
};

const ROLE_BADGE_TONE: Record<SwarmRoleKind, BadgeTone> = {
  supervisor: "purple",
  guardian: "info",
  resident: "success",
  worker: "neutral",
};

function formatCoresLabel(coresHint: string | null, locale: Locale): string | null {
  if (!coresHint) return null;
  const match = /^(\d+)\s*C$/i.exec(coresHint.trim());
  if (!match) return coresHint;
  const count = Number.parseInt(match[1], 10);
  if (!Number.isFinite(count) || count <= 0) return coresHint;
  return tr(locale, `${count} 核`, count === 1 ? "1 core" : `${count} cores`);
}

function shortPresenceBadge(kind: AgentPresenceKind, verb: string, locale: Locale): string {
  switch (kind) {
    case "idle":
      return verb === tr(locale, "状态未知", "Unknown") ? verb : tr(locale, "待命", "Idle");
    case "reading":
      return tr(locale, "看文件", "Read");
    case "editing":
      return tr(locale, "写代码", "Edit");
    case "running":
      return tr(locale, "跑命令", "Run");
    case "searching":
      return tr(locale, "查资料", "Search");
    case "thinking":
      return tr(locale, "思考中", "Think");
    case "coordinating":
      return verb === tr(locale, "排队中", "Queued")
        ? tr(locale, "排队中", "Queued")
        : tr(locale, "推进中", "Active");
    case "attention":
      return verb === tr(locale, "恢复中", "Recovering")
        ? tr(locale, "恢复中", "Recover")
        : verb === tr(locale, "正在唤醒…", "Waking up…")
          ? tr(locale, "唤醒中", "Waking")
          : verb === tr(locale, "API 故障", "API Error")
            ? tr(locale, "API 故障", "API Error")
            : verb === tr(locale, "等待终端确认", "Terminal Prompt")
              ? tr(locale, "需关注", "Attention")
              : tr(locale, "待拍板", "Needs You");
    case "offline":
      return verb === tr(locale, "未上岗", "Standby")
        ? tr(locale, "未上岗", "Standby")
        : tr(locale, "离线", "Offline");
  }
}

export function formatSwarmLeaseBadge(
  lease: AgentControlLease | null | undefined,
  locale: Locale,
): { label: string; state: "held_self" | "held_other" | "watching"; title: string } | null {
  if (!lease) return null;
  const viewers = lease.viewers.length;
  if (!lease.holder && viewers <= 1) return null;
  if (lease.holder) {
    const holder = lease.holder.label;
    const label = viewers > 1
      ? tr(locale, `${holder} 控制 · ${viewers}人`, `${holder} · ${viewers}`)
      : tr(locale, `${holder} 控制`, `Held: ${holder}`);
    const reason = lease.holder.last_takeover_reason ? ` · ${lease.holder.last_takeover_reason}` : "";
    return {
      label,
      state: lease.you.is_holder ? "held_self" : "held_other",
      title: tr(locale, `由 ${holder} 控制中（${viewers} 人观看）${reason}`, `Controlled by ${holder} (${viewers} watching)${reason}`),
    };
  }
  return {
    label: tr(locale, `${viewers}人观看`, `${viewers} watching`),
    state: "watching",
    title: tr(locale, `${viewers} 名操作员正在查看`, `${viewers} operators watching`),
  };
}

function SwarmLeaseBadge({ lease, locale }: { lease: AgentControlLease | null | undefined; locale: Locale }) {
  const badge = formatSwarmLeaseBadge(lease, locale);
  if (!badge) return null;
  const tone =
    badge.state === "held_self"
      ? "bg-success/10 text-success ring-success/25"
      : badge.state === "held_other"
        ? "bg-wait-tint text-warning ring-warning/25"
        : "bg-inset text-muted-foreground ring-surface-border";
  return (
    <span data-swarm-lease={badge.state} title={badge.title} className={cx("shrink-0 rounded px-1.5 py-px text-[10px] font-medium ring-1 ring-inset", tone)}>
      {badge.label}
    </span>
  );
}

function PresenceStatusPill({ presence, locale }: { presence: AgentPresence; locale: Locale }) {
  const active = PRESENCE_ACTIVE_KINDS.has(presence.kind);
  return (
    <span
      className="presence-pill inline-flex shrink-0 items-center gap-1 rounded-full px-1.5 py-0.5 text-[10px] font-medium leading-none"
    >
      <span
        aria-hidden="true"
        className={cx(
          "size-1.5 shrink-0 rounded-full",
          active && "animate-pulse",
        )}
        style={{ background: "var(--presence-accent)" }}
      />
      <span>{shortPresenceBadge(presence.kind, presence.verb, locale)}</span>
    </span>
  );
}

function PresenceStage({ presence, locale }: { presence: AgentPresence; locale: Locale }) {
  const durationText = presence.durationHint
    ? presence.kind === "idle"
      ? tr(locale, `上轮 ${presence.durationHint}`, `last ${presence.durationHint}`)
      : presence.durationHint
    : null;
  return (
    <div className="presence-stage flex min-w-0 items-center gap-2 rounded-lg border px-2 py-2">
      <AgentPresenceScene kind={presence.kind} size="md" />
      <div className="flex min-w-0 flex-1 flex-col gap-0.5">
        <div className="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5">
          <span className="truncate text-caption font-semibold text-foreground leading-tight">
            {presence.verb}
          </span>
          {durationText && (
            <span className="tnum shrink-0 rounded bg-surface/80 px-1 py-px text-[10px] leading-tight text-muted-foreground ring-1 ring-inset ring-surface-border">
              {durationText}
            </span>
          )}
        </div>
        {presence.target && (
          <span
            data-presence-target=""
            title={presence.target}
            className="presence-target-chip inline-block max-w-full self-start truncate rounded border px-1.5 py-[1px] font-mono text-[10px] leading-snug"
          >
            {presence.target}
          </span>
        )}
        <p
          title={presence.detail}
          className="line-clamp-2 min-w-0 break-words text-[11px] leading-snug text-muted-foreground [text-wrap:pretty]"
        >
          {presence.detail}
        </p>
      </div>
    </div>
  );
}

function guardianMatchesStatusFilter(status: GuardianCardStatus, filter: SwarmStatusFilter): boolean {
  if (filter === "all") return true;
  if (filter === "working") return status === "running";
  if (filter === "attention") return status === "recovering" || status === "attention";
  if (filter === "idle") return status === "idle";
  return filter === "error" && status === "offline";
}

function pickPreviewLines(
  ...candidates: Array<readonly string[] | null | undefined>
): readonly string[] | null {
  for (const list of candidates) {
    if (list && list.some((line) => line.trim().length > 0)) return list;
  }
  return null;
}

function guardianStatusOf(
  nodeOnline: boolean,
  livePane: DiscoveredTerminal | null,
  rawState: string | null,
): GuardianCardStatus {
  const s = (rawState ?? "").toLowerCase();
  if (!nodeOnline && !livePane) return "offline";
  if (s === "degraded" || s === "restarting" || s === "starting" || s === "recovering") return "recovering";
  if (livePane?.agent_status === "working") return "running";
  if (livePane?.agent_status === "blocked" || s === "blocked") return "attention";
  if (livePane?.agent_status === "idle") return "idle";
  if (!nodeOnline) return "offline";
  if (s === "working" || s === "running") return "running";
  if (s === "error" || s === "offline") return "offline";
  return "idle";
}

function guardianStatusLabel(status: GuardianCardStatus, locale: Locale): string {
  switch (status) {
    case "running":
      return tr(locale, "运行中", "Running");
    case "idle":
      return tr(locale, "待命", "Standby");
    case "attention":
      return tr(locale, "需关注", "Attention");
    case "recovering":
      return tr(locale, "恢复中", "Recovering");
    case "offline":
      return tr(locale, "离线", "Offline");
  }
}

function guardianPaneNode(t: DiscoveredTerminal): string {
  return (
    t.machine?.trim() ||
    terminalMachine(t.address) ||
    t.labels?.["spawn_node"]?.trim() ||
    t.labels?.["spawn_agent_id"]?.replace(/^agent_guardian_/, "") ||
    "orb"
  );
}

function paneActivityText(t: DiscoveredTerminal | null): string | null {
  if (!t) return null;
  const raw =
    t.current_activity?.trim() ||
    t.telemetry?.active_command?.trim() ||
    t.title?.trim() ||
    null;
  return raw || null;
}

function resolveGuardianCardStatus(
  nodeOnline: boolean,
  pane: DiscoveredTerminal | null,
  rawState: string | null,
  liveAddress: string | null,
  activity: string | null,
  screenPreview: readonly string[] | null,
  locale: Locale,
): GuardianCardStatus {
  const baseStatus = guardianStatusOf(nodeOnline, pane, rawState);
  return baseStatus === "idle" &&
    deriveAgentPresence(
      {
        guardianStatus: baseStatus,
        nodeOnline,
        liveAddress,
        role: "guardian",
        activity,
        screenPreview,
      },
      locale,
    ).kind === "attention"
    ? "attention"
    : baseStatus;
}

export function deriveNodeGuardians(
  nodes: readonly NodeRow[] | null | undefined,
  rosterAgents: readonly RosterAgent[] | null,
  terminals: readonly DiscoveredTerminal[],
  locale: Locale,
): NodeGuardianCardModel[] {
  const liveGuardianPanes = new Map<string, DiscoveredTerminal>();
  for (const t of terminals) {
    if (t.state.state !== "live" || t.labels?.["spawn_role"] !== "node_guardian") continue;
    const node = guardianPaneNode(t);
    const prev = liveGuardianPanes.get(node);
    if (!prev || (isObserveOnlyTerminal(prev) && !isObserveOnlyTerminal(t))) {
      liveGuardianPanes.set(node, t);
    }
  }

  const cards = new Map<string, NodeGuardianCardModel>();
  for (const node of nodes ?? []) {
    const g = node.guardian;
    const pane =
      liveGuardianPanes.get(node.name) ??
      (g?.terminal
        ? terminals.find((t) => t.state.state === "live" && t.address === g.terminal) ?? null
        : null);
    if (node.state === "standby" && pane === null) continue;
    const nodeOnline = node.state !== "lost" || pane !== null;
    const baseStatus = guardianStatusOf(nodeOnline, pane, g?.state ?? null);
    const liveAddress = pane?.address ?? (g?.live && g.terminal ? g.terminal : null);
    const coresHint = node.cores !== null ? `${Math.round(node.cores)}C` : null;
    const engineHint = pane?.labels?.["spawn_engine"] ?? g?.engine ?? pane?.agent ?? null;
    const activity =
      paneActivityText(pane) ??
      g?.activity ??
      (baseStatus === "offline"
        ? g?.last_error ?? tr(locale, "节点离线，恢复后可唤醒", "Node offline")
        : liveAddress
          ? tr(locale, "守护服务在线，点击打开终端", "Guardian ready · click to open terminal")
          : tr(locale, "尚未上岗，点击一键唤醒", "Standby · click to wake up"));
    const screenPreview = pickPreviewLines(pane?.screen_preview, g?.screen_preview);
    const status = resolveGuardianCardStatus(
      nodeOnline,
      pane,
      g?.state ?? null,
      liveAddress,
      activity,
      screenPreview,
      locale,
    );
    const agentId = pane?.labels?.["spawn_agent_id"] ?? g?.agent_id ?? `agent_guardian_${node.name}`;
    const sessionId =
      pane?.labels?.["spawn_session_id"] ??
      (pane?.origin.kind === "spawn_managed" ? pane.origin.owner_session : null) ??
      g?.session_id ??
      `session_guardian_${node.name}`;
    cards.set(node.name, {
      nodeName: node.name,
      nodeOnline,
      status,
      statusLabel: guardianStatusLabel(status, locale),
      liveAddress,
      agentId,
      sessionId,
      activity,
      screenPreview,
      coresHint,
      engineHint,
      modelHint: pane?.labels?.["spawn_model"] ?? g?.model ?? null,
      primaryModel: g?.primary_model ?? null,
      fallback: pane?.labels?.["spawn_guardian_fallback"] === "true" || g?.fallback === true,
      fallbackReason: pane?.labels?.["spawn_guardian_reason"] ?? g?.fallback_reason ?? null,
      poolSize: g?.pool_size ?? null,
      healthyCandidates: g?.healthy_candidates ?? null,
      restarts: g?.restarts ?? 0,
      lastError: g?.last_error ?? null,
      updatedAtMs: g?.updated_at_ms ?? node.sampled_ms,
    });
  }

  // Include live guardian panes whose node wasn't yet in fleet.nodes.
  for (const [nodeName, pane] of liveGuardianPanes) {
    if (cards.has(nodeName)) continue;
    const activity = paneActivityText(pane) ?? tr(locale, "守护终端在线，点击直连", "Guardian live — click to attach");
    const screenPreview = pickPreviewLines(pane.screen_preview);
    const status = resolveGuardianCardStatus(
      true,
      pane,
      null,
      pane.address,
      activity,
      screenPreview,
      locale,
    );
    cards.set(nodeName, {
      nodeName,
      nodeOnline: true,
      status,
      statusLabel: guardianStatusLabel(status, locale),
      liveAddress: pane.address,
      agentId: pane.labels?.["spawn_agent_id"] ?? `agent_guardian_${nodeName}`,
      sessionId:
        pane.labels?.["spawn_session_id"] ??
        (pane.origin.kind === "spawn_managed" ? pane.origin.owner_session : null) ??
        `session_guardian_${nodeName}`,
      activity,
      screenPreview,
      coresHint: null,
      engineHint: pane.labels?.["spawn_engine"] ?? pane.agent ?? null,
      modelHint: pane.labels?.["spawn_model"] ?? null,
      primaryModel: null,
      fallback: pane.labels?.["spawn_guardian_fallback"] === "true",
      fallbackReason: pane.labels?.["spawn_guardian_reason"] ?? null,
      poolSize: null,
      healthyCandidates: null,
      restarts: 0,
      lastError: null,
      updatedAtMs: null,
    });
  }

  // Clean orb fallback from live agent_resident_ops if orb wasn't listed in fleet.nodes.
  if (!cards.has("orb")) {
    const ops = rosterAgents?.find(
      (r) =>
        r.agent.live &&
        (r.agent.agent_id === "agent_resident_ops" || r.agent.session_id === "session_resident_ops"),
    );
    if (ops) {
      const kind = ops.agent.status?.kind ?? null;
      const status: GuardianCardStatus =
        kind === "working" ? "running" : kind === "needs_owner" ? "attention" : "idle";
      const lastError =
        ops.agent.status?.kind === "needs_owner" && ops.agent.status.ask.what === "blocked"
          ? ops.agent.status.ask.reason
          : null;
      cards.set("orb", {
        nodeName: "orb",
        nodeOnline: true,
        status,
        statusLabel: guardianStatusLabel(status, locale),
        liveAddress: ops.terminal?.address ?? ops.agent.terminal ?? null,
        agentId: ops.agent.agent_id || "agent_resident_ops",
        sessionId: ops.agent.session_id || "session_resident_ops",
        activity:
          paneActivityText(ops.terminal) ??
          ops.agent.current_activity ??
          currentToolText(ops.agent.activity) ??
          tr(locale, "控制面常驻守护在线", "Control-plane ops guardian live"),
        screenPreview: pickPreviewLines(ops.terminal?.screen_preview, ops.agent.screen_preview),
        coresHint: null,
        engineHint: ops.terminal?.labels?.["spawn_engine"] ?? ops.agent.engine ?? ops.terminal?.agent ?? null,
        modelHint: ops.terminal?.labels?.["spawn_model"] ?? null,
        primaryModel: null,
        fallback: false,
        fallbackReason: null,
        poolSize: null,
        healthyCandidates: null,
        restarts: 0,
        lastError,
        updatedAtMs: ops.agent.activity.last_event_at_ms,
      });
    }
  }

  return Array.from(cards.values()).sort((a, b) => {
    if (a.nodeName === "orb") return -1;
    if (b.nodeName === "orb") return 1;
    return a.nodeName.localeCompare(b.nodeName);
  });
}

function swarmRoleOf(entry: RosterAgent): { kind: SwarmRoleKind; label: (locale: Locale) => string } {
  const { agent, terminal } = entry;
  if (agent.role === "supervisor" || agent.session_id === "session_supervisor") {
    return { kind: "supervisor", label: (l) => tr(l, "调度", "Lead") };
  }
  if (
    agent.role === "node_guardian" ||
    terminal?.labels?.["spawn_role"] === "node_guardian" ||
    agent.agent_id.startsWith("agent_guardian_")
  ) {
    return { kind: "guardian", label: (l) => tr(l, "守护", "Guardian") };
  }
  if (
    agent.remote?.resident_name ||
    agent.agent_id.startsWith("agent_resident_") ||
    agent.role === "rsi"
  ) {
    return { kind: "resident", label: (l) => tr(l, "常驻", "Resident") };
  }
  return { kind: "worker", label: (l) => tr(l, "代理", "Worker") };
}

function terminalBucket(t: DiscoveredTerminal): SwarmPulseBucket {
  return t.agent_status === "blocked" ? "attention" : t.agent_status;
}

function swarmBucketOfAgent({ agent, terminal }: RosterAgent): SwarmPulseBucket {
  const kind = agent.status?.kind;
  const live = terminal?.state.state === "live" ? terminalBucket(terminal) : null;
  if (kind === "needs_owner" || live === "attention") return "attention";
  if (live === "working" || kind === "working") return "working";
  if (kind === "queued") return "queued";
  if (live === "idle" || kind === "idle") return "idle";
  return live ?? "error";
}

// Plain external shells stay in Other Sessions. An identified host agent is
// part of the same roster, status counters and node filters as a managed one.
function otherShell(t: DiscoveredTerminal): boolean {
  return t.origin.kind === "external" && !t.agent?.trim() && !t.session && !isObserveOnlyTerminal(t);
}

function swarmBucketLabel(bucket: SwarmPulseBucket, locale: Locale): string {
  switch (bucket) {
    case "attention":
      return tr(locale, "需关注", "Attention");
    case "working":
      return tr(locale, "执行中", "Working");
    case "queued":
      return tr(locale, "排队中", "Queued");
    case "idle":
      return tr(locale, "待命", "Idle");
    case "unknown":
      return tr(locale, "状态未知", "Unknown");
    case "error":
      return tr(locale, "异常/离线", "Unreachable");
  }
}

const ROLE_PREFIX_ZH: Record<string, string> = {
  supervisor: "主控",
  worker: "代理",
  resident: "常驻",
};

function localizeAgentLabel(rawLabel: string, locale: Locale): string {
  const trimmed = rawLabel.trim();
  if (!trimmed || locale !== "zh") return trimmed;
  const match = /^(supervisor|worker|resident)\b(.*)$/i.exec(trimmed);
  if (!match) return trimmed;
  const rest = match[2];
  if (!rest.replace(/^[·•:：\-—/|\s]+/, "")) return "";
  return `${ROLE_PREFIX_ZH[match[1].toLowerCase()] ?? match[1]}${rest}`;
}

function localizeSwarmAgentName(rawId: string, role: SwarmRoleKind, locale: Locale): string {
  if (role === "supervisor" || /^(?:agent_|session_)?supervisor$/i.test(rawId)) {
    return tr(locale, "主控", "Supervisor");
  }
  const workerMatch = /^(?:agent_|session_)?worker[_-](.+)$/i.exec(rawId);
  if (workerMatch) {
    const tail = shortAgentId(workerMatch[1]);
    if (/^\d+$/.test(tail)) return tr(locale, `执行代理 #${tail}`, `Worker #${tail}`);
    if (tail) return tr(locale, `执行代理 · ${tail}`, `Worker · ${tail}`);
    return tr(locale, "执行代理", "Worker");
  }
  const residentMatch = /^(?:agent_|session_)?resident[_-](.+)$/i.exec(rawId);
  if (residentMatch) {
    const tail = shortAgentId(residentMatch[1]);
    return tail ? tr(locale, `常驻 · ${tail}`, `Resident · ${tail}`) : tr(locale, "常驻代理", "Resident");
  }
  const guardianMatch = /^(?:agent_|session_)?guardian[_-](.+)$/i.exec(rawId);
  if (guardianMatch) {
    const tail = shortAgentId(guardianMatch[1]);
    return tail ? tr(locale, `守护 · ${tail}`, `Guardian · ${tail}`) : tr(locale, "节点守护", "Guardian");
  }
  return shortAgentId(rawId);
}

export function deriveActiveSwarm(
  rosterAgents: readonly RosterAgent[] | null,
  unmatchedTerminals: readonly DiscoveredTerminal[],
  locale: Locale,
  guardians: readonly NodeGuardianCardModel[] = [],
): SwarmAgentItem[] {
  const items: SwarmAgentItem[] = [];
  const seenAddresses = new Set<string>();
  const guardianAddresses = new Set<string>();
  const guardianSessionIds = new Set<string>();
  const guardianAgentIds = new Set<string>();

  for (const g of guardians) {
    if (g.liveAddress) {
      guardianAddresses.add(g.liveAddress);
      const local = stripTerminalMachine(g.liveAddress, g.nodeName);
      if (local && local !== g.liveAddress) guardianAddresses.add(`${g.nodeName}/${local}`);
    }
    if (g.sessionId) guardianSessionIds.add(g.sessionId);
    if (g.agentId) guardianAgentIds.add(g.agentId);
  }

  for (const entry of rosterAgents ?? []) {
    if (exited(entry.agent)) continue;
    const { agent, terminal } = entry;
    const role = swarmRoleOf(entry);
    const node =
      agent.node?.trim() ||
      agent.remote?.node?.trim() ||
      terminal?.machine?.trim() ||
      (terminal ? terminalMachine(terminal.address) : null) ||
      (agent.terminal ? terminalMachine(agent.terminal) : null) ||
      "orb";
    const rawAddr =
      terminal?.address ??
      (agent.terminal
        ? agent.terminal.includes("/")
          ? agent.terminal
          : `${node}/${agent.terminal}`
        : null);
    const terminalAddress = terminal?.address ?? (agent.terminal?.includes("/") ? agent.terminal : null);
    // Deduplicate guardians already rendered in the top Node Guardians monitor wall.
    if (
      role.kind === "guardian" ||
      (rawAddr !== null && guardianAddresses.has(rawAddr)) ||
      (terminalAddress !== null && guardianAddresses.has(terminalAddress)) ||
      (agent.session_id && guardianSessionIds.has(agent.session_id)) ||
      (agent.agent_id && guardianAgentIds.has(agent.agent_id))
    ) {
      if (terminalAddress) seenAddresses.add(terminalAddress);
      if (rawAddr) seenAddresses.add(rawAddr);
      continue;
    }
    if (terminalAddress && seenAddresses.has(terminalAddress)) continue;
    const bucket = swarmBucketOfAgent(entry);
    const words = statusWords(agent.status, locale);
    if (terminalAddress) seenAddresses.add(terminalAddress);
    const interactive =
      terminal !== null && terminal.state.state === "live" && !isObserveOnlyTerminal(terminal);
    const rawLabel = agent.label?.trim() || "";
    const localizedLabel = localizeAgentLabel(rawLabel, locale);
    const activity =
      terminal?.current_activity?.trim() ||
      agent.current_activity?.trim() ||
      currentToolText(agent.activity) ||
      terminal?.telemetry?.active_command?.trim() ||
      agent.remote?.task_title?.trim() ||
      agent.task_title?.trim() ||
      localizedLabel ||
      words.reason;
    const screenPreview = pickPreviewLines(terminal?.screen_preview, agent.screen_preview);
    const engineHint = terminal?.agent ?? agent.engine ?? agent.remote?.engine ?? null;
    const displayName = localizeSwarmAgentName(agent.agent_id || agent.session_id, role.kind, locale);
    items.push({
      key: `agent:${agent.session_id}`,
      name: displayName,
      fullId: agent.agent_id || agent.session_id,
      role: role.kind,
      roleLabel: role.label(locale),
      bucket,
      statusLabel: swarmBucketLabel(bucket, locale),
      node,
      engineHint,
      activity,
      screenPreview,
      sinceMs: statusSince(agent.status) ?? agent.activity.last_event_at_ms,
      terminalAddress,
      sessionId: agent.session_id,
      interactive,
      isT3: isT3CodeTerminal(terminal),
      ...(terminal?.control_lease ? { controlLease: terminal.control_lease } : {}),
      searchHaystack: [
        displayName,
        agent.agent_id,
        agent.session_id,
        node,
        activity,
        rawLabel,
        ...(screenPreview ?? []),
        terminalAddress ?? "",
        engineHint ?? "",
      ]
        .join(" ")
        .toLowerCase(),
    });
  }

  for (const t of unmatchedTerminals) {
    if (t.state.state !== "live" || otherShell(t)) continue;
    if (seenAddresses.has(t.address)) continue;
    const isGuardian = t.labels?.["spawn_role"] === "node_guardian";
    const ownerSession = t.origin.kind === "spawn_managed" ? t.origin.owner_session : null;
    const labelAgentId = t.labels?.["spawn_agent_id"];
    if (
      isGuardian ||
      guardianAddresses.has(t.address) ||
      (ownerSession && guardianSessionIds.has(ownerSession)) ||
      (labelAgentId && guardianAgentIds.has(labelAgentId))
    ) {
      seenAddresses.add(t.address);
      continue;
    }
    seenAddresses.add(t.address);
    const node = t.machine?.trim() || terminalMachine(t.address) || "orb";
    const bucket = terminalBucket(t);
    const row = terminalSidebarRow(t, locale);
    const external = t.origin.kind === "external";
    const source = t.labels?.["spawn.source"];
    const engine = formatEngineLabel(t.agent) || tr(locale, "设备代理", "Host agent");
    const rawDisplayName = external
      ? t.title?.trim() || engine
      : labelAgentId ? localizeSwarmAgentName(labelAgentId, "worker", locale) : row.title;
    const displayName =
      source === "t3_code" ? rawDisplayName.replace(/^T3 Code\s*·\s*/i, "").trim() || rawDisplayName : rawDisplayName;
    const activity = t.current_activity?.trim() || t.telemetry?.active_command?.trim() ||
      (external ? "" : t.title?.trim()) || "";
    const screenPreview = pickPreviewLines(t.screen_preview);
    items.push({
      key: `term:${t.address}`,
      name: displayName,
      fullId: labelAgentId || t.address,
      role: "worker",
      roleLabel: source === "t3_code" ? "T3 Code" : source === "pa_wal" ? "PA" :
        external ? tr(locale, "设备", "Host") : tr(locale, "代理", "Worker"),
      bucket,
      statusLabel: swarmBucketLabel(bucket, locale),
      node,
      engineHint: t.agent ?? null,
      activity,
      screenPreview,
      sinceMs: null,
      terminalAddress: t.address,
      sessionId: ownerSession || null,
      interactive: !isObserveOnlyTerminal(t),
      isT3: isT3CodeTerminal(t),
      ...(t.control_lease ? { controlLease: t.control_lease } : {}),
      searchHaystack: [displayName, labelAgentId ?? "", row.title, t.address, node, activity, ...(screenPreview ?? []), t.agent, engine, t.cwd, source, source?.replaceAll("_", " "), t.session?.native_session_id]
        .join(" ")
        .toLowerCase(),
    });
  }

  return items.sort(
    (a, b) =>
      BUCKET_RANK[a.bucket] - BUCKET_RANK[b.bucket] ||
      ROLE_ORDER[a.role] - ROLE_ORDER[b.role] ||
      a.name.localeCompare(b.name),
  );
}

export function countSwarmBuckets(
  items: readonly SwarmAgentItem[],
  guardians: readonly NodeGuardianCardModel[] = [],
): Record<SwarmStatusFilter, number> {
  const counts: Record<SwarmStatusFilter, number> = {
    all: items.length + guardians.length,
    working: 0,
    queued: 0,
    unknown: 0,
    attention: 0,
    idle: 0,
    error: 0,
  };
  for (const g of guardians) {
    if (g.status === "running") counts.working += 1;
    else if (g.status === "recovering" || g.status === "attention") counts.attention += 1;
    else if (g.status === "idle") counts.idle += 1;
    else counts.error += 1;
  }
  for (const item of items) counts[item.bucket] += 1;
  return counts;
}

export function filterSwarmItems(
  items: readonly SwarmAgentItem[],
  statusFilter: SwarmStatusFilter,
  nodeFilter: string,
  query: string,
): SwarmAgentItem[] {
  const needle = query.trim().toLowerCase();
  return items.filter((item) => {
    if (statusFilter !== "all" && item.bucket !== statusFilter) return false;
    if (nodeFilter !== "all" && item.node !== nodeFilter) return false;
    if (needle && !item.searchHaystack.includes(needle)) return false;
    return true;
  });
}

function PulseDot(p: {
  tone: "green" | "amber" | "blue" | "slate" | "red";
  animated?: boolean;
  size?: "sm" | "md";
}) {
  const dim = p.size === "sm" ? "size-2" : "size-2.5";
  const color =
    p.tone === "green"
      ? "bg-success"
      : p.tone === "amber"
        ? "bg-warning"
        : p.tone === "blue"
          ? "bg-info"
          : p.tone === "red"
            ? "bg-destructive"
            : "bg-muted-foreground/50";
  return (
    <span className={cx("relative inline-flex shrink-0 items-center justify-center", dim)} aria-hidden="true">
      {p.animated && (
        <span className={cx("absolute inline-flex h-full w-full animate-ping rounded-full opacity-60", color)} />
      )}
      <span className={cx("relative inline-flex rounded-full", dim, color)} />
    </span>
  );
}

export interface SwarmOverviewProps {
  locale: Locale;
  isReadOnly: boolean;
  nodes: readonly NodeRow[] | null;
  roster: Roster;
  rawAgents: readonly DiscoveredTerminal[];
  terminalsRead: ReadState;
  statusFilter: SwarmStatusFilter;
  onStatusFilterChange: (next: SwarmStatusFilter) => void;
  nodeFilter: string;
  onNodeFilterChange: (next: string) => void;
  densityMode: SwarmDensityMode;
  onDensityModeChange: (next: SwarmDensityMode) => void;
  query: string;
  onQueryChange: (next: string) => void;
  showExternal: boolean;
  onShowExternalChange: (next: boolean) => void;
  recentSources?: React.ReactNode;
  showExited: boolean;
  onShowExitedChange: (next: boolean) => void;
  summoningNode: string | null;
  summonError: { node: string; message: string } | null;
  onDismissSummonError: () => void;
  onSummonGuardian: (nodeName: string) => void;
  onSelectTerminal: (address: string) => void;
  onOpenAgent: (sessionId: string) => void;
  residents?: readonly Resident[];
  missions?: readonly Mission[];
  liveResidents?: readonly LiveResidentSummary[];
  onOpenMission?: (missionId: number) => void;
  health?: FleetHealth | null;
}

export function SwarmOverview(p: SwarmOverviewProps) {
  const { locale, isReadOnly, roster, rawAgents } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const load = useMemo(() => deriveSwarmLoadSummary(p.health, rawAgents), [p.health, rawAgents]);

  const guardians = useMemo(
    () => deriveNodeGuardians(p.nodes, roster.agents, rawAgents, locale),
    [p.nodes, roster.agents, rawAgents, locale],
  );
  const activeSwarm = useMemo(
    () => deriveActiveSwarm(roster.agents, roster.terminals, locale, guardians),
    [roster.agents, roster.terminals, locale, guardians],
  );
  const bucketCounts = useMemo(
    () => countSwarmBuckets(activeSwarm, guardians),
    [activeSwarm, guardians],
  );

  const nodeOptions = useMemo(() => {
    const counts = new Map<string, number>();
    for (const g of guardians) counts.set(g.nodeName, (counts.get(g.nodeName) ?? 0) + 1);
    for (const item of activeSwarm) counts.set(item.node, (counts.get(item.node) ?? 0) + 1);
    return Array.from(counts.entries())
      .sort(([a], [b]) => (a === "orb" ? -1 : b === "orb" ? 1 : a.localeCompare(b)))
      .map(([name, count]) => ({ name, count }));
  }, [guardians, activeSwarm]);

  const activeNodeFilter =
    p.nodeFilter === "all" || nodeOptions.some((n) => n.name === p.nodeFilter)
      ? p.nodeFilter
      : "all";

  const filteredGuardians = useMemo(() => {
    const needle = p.query.trim().toLowerCase();
    return guardians.filter((g) => {
      if (!guardianMatchesStatusFilter(g.status, p.statusFilter)) return false;
      if (activeNodeFilter !== "all" && g.nodeName !== activeNodeFilter) return false;
      if (!needle) return true;
      return [
        g.nodeName,
        g.activity,
        ...(g.screenPreview ?? []),
        g.engineHint ?? "",
        g.liveAddress ?? "",
      ]
        .join(" ")
        .toLowerCase()
        .includes(needle);
    });
  }, [guardians, p.statusFilter, activeNodeFilter, p.query]);

  const [groupMode, setGroupMode] = useState<SwarmGroupMode>("auto");
  const [roleFilter, setRoleFilter] = useState<SwarmRoleFilter>("all");
  const [hoveredItem, setHoveredItem] = useState<SwarmAgentItem | null>(null);

  const roleOptions = useMemo(() => {
    const counts = new Map<SwarmRoleKind, number>();
    for (const it of activeSwarm) counts.set(it.role, (counts.get(it.role) ?? 0) + 1);
    return (["supervisor", "resident", "worker"] as const).filter((r) => (counts.get(r) ?? 0) > 0).map((r) => ({
      role: r, count: counts.get(r) ?? 0,
      label: r === "supervisor" ? t("调度", "Lead") : r === "resident" ? t("常驻", "Resident") : t("代理", "Worker"),
    }));
  }, [activeSwarm, locale]);
  const activeRoleFilter: SwarmRoleFilter = roleFilter === "all" || roleOptions.some((o) => o.role === roleFilter) ? roleFilter : "all";
  const filteredSwarm = useMemo(() => {
    const base = filterSwarmItems(activeSwarm, p.statusFilter, activeNodeFilter, p.query);
    return activeRoleFilter === "all" ? base : base.filter((it) => it.role === activeRoleFilter);
  }, [activeSwarm, p.statusFilter, activeNodeFilter, p.query, activeRoleFilter]);

  const displayGuardians = useMemo(() => {
    const rank = (card: NodeGuardianCardModel) =>
      card.status === "attention" || card.status === "recovering"
        ? 0
        : card.status === "running"
          ? 1
          : card.liveAddress
            ? 2
            : card.nodeOnline
              ? 3
              : 4;
    return [...filteredGuardians].sort((a, b) => rank(a) - rank(b));
  }, [filteredGuardians]);

  const promoteActiveAgents =
    filteredSwarm.some((item) => item.bucket === "attention") ||
    (filteredSwarm.some((item) => item.bucket === "working") &&
      !filteredGuardians.some(
        (g) => g.status === "attention" || g.status === "recovering" || g.status === "running",
      ));

  const guardianPresence = useMemo(
    () =>
      new Map(
        filteredGuardians.map((card) => [
          card.nodeName,
          deriveAgentPresence(
            {
              guardianStatus: card.status,
              summoning: p.summoningNode === card.nodeName,
              nodeOnline: card.nodeOnline,
              liveAddress: card.liveAddress,
              role: "guardian",
              activity: card.activity,
              screenPreview: card.screenPreview,
              sinceMs: card.updatedAtMs,
            },
            locale,
          ),
        ]),
      ),
    [filteredGuardians, p.summoningNode, locale],
  );
  const swarmPresence = useMemo(
    () =>
      new Map(
        filteredSwarm.map((item) => [
          item.key,
          deriveAgentPresence(
            {
              bucket: item.bucket,
              liveAddress: item.terminalAddress,
              role: item.role,
              activity: item.activity,
              screenPreview: item.screenPreview,
              sinceMs: item.sinceMs,
            },
            locale,
          ),
        ]),
      ),
    [filteredSwarm, locale],
  );

  const externalTerminals = useMemo(
    () =>
      roster.terminals
        .filter(
          (term) =>
            otherShell(term) &&
            term.state.state === "live" &&
            (activeNodeFilter === "all" ||
              (term.machine ?? terminalMachine(term.address) ?? "orb") === activeNodeFilter) &&
            matchesSearch(term, p.query),
        )
        .sort(compareTerminalListOrder),
    [roster.terminals, activeNodeFilter, p.query],
  );
  const totalExternalCount = useMemo(
    () => roster.terminals.filter((term) => otherShell(term) && term.state.state === "live").length,
    [roster.terminals],
  );

  const exitedAgents = useMemo(
    () => (roster.agents ?? []).filter((entry) => exited(entry.agent)),
    [roster.agents],
  );
  const exitedTerminals = useMemo(
    () => roster.terminals.filter((term) => term.state.state === "exited"),
    [roster.terminals],
  );
  const totalExitedCount = p.showExited
    ? exitedAgents.length + exitedTerminals.length
    : roster.exitedHidden + exitedTerminals.length;

  const density = effectiveSwarmDensity(p.densityMode, filteredSwarm.length);
  const effectiveGroup = effectiveSwarmGroupMode(groupMode, filteredSwarm.length, p.statusFilter, activeNodeFilter);
  const swarmGroups = useMemo(() => (effectiveGroup === "flat" ? [] : buildSwarmGroups(filteredSwarm, effectiveGroup, locale)), [filteredSwarm, effectiveGroup, locale]);
  const distSegments = useMemo(() => deriveDistributionSegments(bucketCounts), [bucketCounts]);
  const compactGuardians = displayGuardians.length > SWARM_GUARDIAN_COMPACT_THRESHOLD;
  const agentsFailure = roster.agentsRead.kind === "failed" ? roster.agentsRead : null;
  const [moreFiltersOpen, setMoreFiltersOpen] = useState(false);
  const hasSecondaryActive = activeNodeFilter !== "all" || activeRoleFilter !== "all" || groupMode !== "auto" || p.showExternal || p.showExited;

  const statusChips: Array<{
    id: SwarmStatusFilter;
    label: string;
    count: number;
    dot?: { tone: "green" | "amber" | "slate" | "red"; animated?: boolean };
  }> = [
    { id: "all", label: t("全部代理", "All agents"), count: bucketCounts.all },
    { id: "working", label: t("执行中", "Working"), count: bucketCounts.working, dot: { tone: "green", animated: bucketCounts.working > 0 } },
    { id: "queued", label: t("排队中", "Queued"), count: bucketCounts.queued },
    { id: "unknown", label: t("状态未知", "Unknown"), count: bucketCounts.unknown },
    { id: "attention", label: t("需关注", "Attention"), count: bucketCounts.attention, dot: { tone: "amber", animated: bucketCounts.attention > 0 } },
    { id: "idle", label: t("待命", "Standby"), count: bucketCounts.idle, dot: { tone: "slate" } },
    { id: "error", label: t("异常/离线", "Error"), count: bucketCounts.error, dot: { tone: "red" } },
  ];

  return (
    <div data-testid="swarm-overview" className="mx-auto flex w-full max-w-[1440px] flex-col gap-4 p-3 sm:p-4">
      {/* Top Compact Swarm Pulse Bar */}
      <section
        data-testid="swarm-pulse-bar"
        aria-label={t("蜂群态势与筛选", "Swarm pulse and filters")}
        className="flex min-w-0 flex-col gap-1.5 rounded-card border border-surface-border bg-surface/80 p-2 shadow-hairline sm:gap-2 sm:p-2.5"
      >
        <div className="flex min-w-0 flex-col gap-1.5 sm:flex-row sm:flex-wrap sm:items-center sm:justify-between sm:gap-2">
          <div
            data-allow-x-scroll=""
            className="flex w-full min-w-0 flex-nowrap items-center gap-1.5 overflow-x-auto pb-0.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden sm:w-auto sm:flex-wrap sm:overflow-visible sm:pb-0"
            role="group"
            aria-label={t("状态筛选", "Status filter")}
          >
            {statusChips.filter((c) => c.count > 0 || c.id === p.statusFilter || c.id === "all").map((item) => {
              const active = p.statusFilter === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  data-status-filter={item.id}
                  aria-pressed={active}
                  onClick={() => p.onStatusFilterChange(item.id)}
                  className={cx(
                    "sp-touch-hit inline-flex h-7 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-control border px-2.5 text-caption font-medium transition-colors pointer-coarse:h-8",
                    active
                      ? "border-foreground/25 bg-surface-selected text-foreground shadow-hairline"
                      : "border-surface-border bg-surface text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  {item.dot && <PulseDot tone={item.dot.tone} animated={item.dot.animated} size="sm" />}
                  <span>{item.label}</span>
                  <span className="tnum font-mono text-micro opacity-75">{item.count}</span>
                </button>
              );
            })}
          </div>

          <div className="flex w-full min-w-0 flex-nowrap items-center gap-1.5 sm:w-auto sm:gap-2">
            {/* Search */}
            <div className="relative min-w-0 flex-1 sm:w-52 sm:flex-none">
              <Search
                size={12}
                aria-hidden="true"
                className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint-foreground"
              />
              <input
                type="search"
                value={p.query}
                onChange={(e) => p.onQueryChange(e.target.value)}
                placeholder={t("搜索节点或代理…", "Filter nodes or agents…")}
                aria-label={t("搜索蜂群", "Filter swarm")}
                className={cx(
                  "h-7 w-full rounded-control border border-surface-border bg-page-canvas pr-2 pl-7 pointer-coarse:h-9",
                  "text-caption text-foreground placeholder:text-faint-foreground",
                  FOCUS_RING_INSET,
                )}
              />
            </div>

            <button
              type="button"
              aria-expanded={moreFiltersOpen || hasSecondaryActive}
              onClick={() => setMoreFiltersOpen((v) => !v)}
              className={cx(
                "sp-touch-hit inline-flex h-7 shrink-0 items-center gap-1 rounded-control border px-2.5 text-caption font-medium transition-colors pointer-coarse:h-8 md:hidden",
                moreFiltersOpen || hasSecondaryActive
                  ? "border-foreground/25 bg-surface-selected text-foreground"
                  : "border-surface-border bg-surface text-muted-foreground",
                FOCUS_RING,
              )}
            >
              <span>{t("更多筛选", "More filters")}</span>
              <ChevronDown size={12} aria-hidden="true" className={cx((moreFiltersOpen || hasSecondaryActive) && "rotate-180")} />
            </button>
          </div>
        </div>

        {/* Node Filter Chips + Density + Secondary Toggles (collapsed on mobile unless expanded/active) */}
        <div
          className={cx(
            "flex-wrap items-center justify-between gap-2 border-t border-surface-border/70 pt-2",
            moreFiltersOpen || hasSecondaryActive ? "flex" : "hidden md:flex",
          )}
        >
          <div className="flex flex-wrap items-center gap-1.5" role="group" aria-label={t("节点筛选", "Node filter")}>
            {nodeOptions.length > SWARM_NODE_SELECT_THRESHOLD ? (
              <select data-testid="swarm-node-select" aria-label={t("节点筛选", "Node filter")} value={activeNodeFilter} onChange={(e) => p.onNodeFilterChange(e.target.value)} className={cx("h-6 rounded-control border border-surface-border bg-page-canvas px-2 py-0 text-micro font-medium leading-none text-foreground pointer-coarse:h-8", FOCUS_RING_INSET)}>
                <option value="all">{t(`全部节点 (${nodeOptions.length})`, `All nodes (${nodeOptions.length})`)}</option>
                {nodeOptions.map((n) => <option key={n.name} value={n.name}>{n.name} ({n.count})</option>)}
              </select>
            ) : (
              <>
                <button type="button" data-node-filter="all" aria-pressed={activeNodeFilter === "all"} onClick={() => p.onNodeFilterChange("all")} className={cx(chip(activeNodeFilter === "all"), "h-6 px-2 text-micro pointer-coarse:h-7", FOCUS_RING)}>
                  {t("全部节点", "All nodes")} ({nodeOptions.length})
                </button>
                {nodeOptions.map((n) => (
                  <button key={n.name} type="button" data-node-filter={n.name} aria-pressed={activeNodeFilter === n.name} onClick={() => p.onNodeFilterChange(n.name)} className={cx(chip(activeNodeFilter === n.name), "h-6 px-2 text-micro pointer-coarse:h-7", FOCUS_RING)}>
                    {n.name}{n.count > 0 ? ` (${n.count})` : ""}
                  </button>
                ))}
              </>
            )}
            {roleOptions.length > 1 && (
              <select data-testid="swarm-role-select" aria-label={t("角色筛选", "Role filter")} value={activeRoleFilter} onChange={(e) => setRoleFilter(e.target.value as SwarmRoleFilter)} className={cx("h-6 rounded-control border border-surface-border bg-page-canvas px-2 py-0 text-micro font-medium leading-none text-foreground pointer-coarse:h-8", FOCUS_RING_INSET)}>
                <option value="all">{t("全部角色", "All roles")}</option>
                {roleOptions.map((r) => <option key={r.role} value={r.role}>{r.label} ({r.count})</option>)}
              </select>
            )}
          </div>

          <div className="flex flex-wrap items-center gap-1.5">
            <div data-testid="swarm-group-switch" data-effective-group={effectiveGroup} role="group" aria-label={t("分组视图", "Group by")} className="inline-flex min-h-6 items-center rounded-control border border-surface-border bg-page-canvas p-0.5 text-micro pointer-coarse:min-h-8">
              {([["auto", t("自动分组", "Auto")], ["status", t("按状态", "Status")], ["node", t("按节点", "Node")], ["flat", t("平铺", "Flat")]] as const).map(([mode, label]) => (
                <button key={mode} type="button" data-group-option={mode} aria-pressed={groupMode === mode} onClick={() => setGroupMode(mode)} className={cx("sp-touch-hit inline-flex h-full min-h-6 items-center gap-1 rounded-[5px] px-2 font-medium transition-colors pointer-coarse:min-h-7", groupMode === mode ? "bg-surface-selected text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground", FOCUS_RING_INSET)}>
                  {mode === "auto" && <Layers size={11} aria-hidden="true" />}<span>{label}</span>
                </button>
              ))}
            </div>
            {/* Adaptive Density Switch */}
            <div
              data-testid="swarm-density-switch"
              data-effective-density={density}
              role="group"
              aria-label={t("密度切换", "Density switch")}
              className="inline-flex min-h-6 items-center rounded-control border border-surface-border bg-page-canvas p-0.5 text-micro pointer-coarse:min-h-8"
            >
              {(
                [
                  ["auto", t("自动", "Auto"), Sparkles],
                  ["cards", t("卡片", "Cards"), LayoutGrid],
                  ["compact", t("紧凑", "Dense"), Rows3],
                  ["matrix", t("矩阵", "Matrix"), Grid3X3],
                ] as const
              ).map(([mode, label, Icon]) => {
                const active = p.densityMode === mode;
                return (
                  <button
                    key={mode}
                    type="button"
                    data-density-option={mode}
                    aria-pressed={active}
                    onClick={() => p.onDensityModeChange(mode)}
                    className={cx(
                      "sp-touch-hit inline-flex h-full min-h-6 items-center gap-1 rounded-[5px] px-2 font-medium transition-colors pointer-coarse:min-h-7",
                      active
                        ? "bg-surface-selected text-foreground shadow-hairline"
                        : "text-muted-foreground hover:text-foreground",
                      FOCUS_RING_INSET,
                    )}
                  >
                    <Icon size={11} aria-hidden="true" />
                    <span>{label}</span>
                  </button>
                );
              })}
            </div>
            {!isReadOnly && (
              <button
                type="button"
                data-toggle-external=""
                aria-pressed={p.showExternal}
                onClick={() => p.onShowExternalChange(!p.showExternal)}
                className={cx(chip(p.showExternal), "h-6 gap-1 px-2 text-micro pointer-coarse:h-7", FOCUS_RING)}
              >
                <Terminal size={11} aria-hidden="true" />
                <span>{t(`其他会话 (${totalExternalCount})`, `Other (${totalExternalCount})`)}</span>
              </button>
            )}
            <button type="button" data-toggle-exited="" aria-pressed={p.showExited} onClick={() => p.onShowExitedChange(!p.showExited)} className={cx(chip(p.showExited), "h-6 gap-1 px-2 text-micro pointer-coarse:h-7", FOCUS_RING)}>
              <History size={11} aria-hidden="true" />
              <span>{t(`历史记录 (${totalExitedCount})`, `History (${totalExitedCount})`)}</span>
            </button>
          </div>
        </div>
        {distSegments.length > 0 && (
          <div data-testid="swarm-distribution-bar" role="img" aria-label={t(`蜂群状态分布：共 ${bucketCounts.all} 个代理`, `Swarm distribution: ${bucketCounts.all} agents`)} className="flex h-1.5 w-full overflow-hidden rounded-full bg-muted/80">
            {distSegments.map((seg) => (
              <div key={seg.bucket} data-dist-bucket={seg.bucket} style={{ width: `${seg.pct}%` }} title={`${swarmBucketLabel(seg.bucket, locale)}: ${seg.count} (${Math.round(seg.pct)}%)`} className={cx("h-full transition-[width] duration-300", seg.bucket === "attention" ? "bg-warning" : seg.bucket === "working" ? "bg-success" : seg.bucket === "queued" ? "bg-info" : seg.bucket === "error" ? "bg-destructive" : "bg-muted-foreground/45")} />
            ))}
          </div>
        )}
      </section>

      {/* Compact Agent Utilization + Gate Queue + Node RSS Density bar (non-empty metrics only) */}
      {(() => {
        const effectiveLive = load.live_agents > 0 ? load.live_agents : activeSwarm.length;
        const effectiveWorking =
          load.live_agents > 0
            ? load.working_agents
            : activeSwarm.filter((it) => it.bucket === "working").length;
        const showUtil = load.agent_hours_24h !== null || effectiveLive > 0;
        const showGate =
          load.gate_rooms > 0 ||
          load.gate_active_tasks > 0 ||
          load.gate_waits > 0 ||
          load.gate_escalated > 0;
        const showRss = load.rss_nodes.length > 0;
        const visibleCount = Number(showUtil) + Number(showGate) + Number(showRss);
        if (visibleCount === 0) return null;
        const gridCols =
          visibleCount === 3 ? "sm:grid-cols-3" : visibleCount === 2 ? "sm:grid-cols-2" : "sm:grid-cols-1";
        return (
          <section
            data-testid="swarm-load-bar"
            aria-label={t("负载、门禁队列与节点内存概览", "Utilization, gate queue and node RSS")}
            className={cx(
              "grid min-w-0 grid-cols-1 gap-2.5 rounded-card border border-surface-border bg-surface/80 px-3 py-2 shadow-hairline sm:gap-4",
              gridCols,
            )}
          >
            {showUtil && (
              <div data-testid="swarm-load-util" className="flex min-w-0 flex-col gap-1">
                <div className="flex items-center justify-between gap-2 text-micro text-muted-foreground">
                  <span className="inline-flex items-center gap-1 font-medium text-foreground">
                    <Activity size={11} aria-hidden="true" className="text-faint-foreground" />
                    <span>{t("代理利用率", "Agent utilization")}</span>
                  </span>
                  <span
                    className="tnum font-mono text-caption font-semibold text-foreground"
                    title={t("近 24h 代理执行总时长（agent_hours_24h）", "Total agent execution hours in last 24h (agent_hours_24h)")}
                  >
                    {load.agent_hours_24h !== null
                      ? `${load.agent_hours_24h.toFixed(1)}h`
                      : `${effectiveWorking}/${effectiveLive}`}
                  </span>
                </div>
                <div className="flex items-center gap-2">
                  <div className="h-1.5 min-w-0 flex-1 overflow-hidden rounded-full bg-muted" aria-hidden="true">
                    <div
                      className="h-full bg-success"
                      style={{ width: `${effectiveLive > 0 ? Math.min(100, (effectiveWorking / effectiveLive) * 100) : 0}%` }}
                    />
                  </div>
                  <span className="tnum shrink-0 text-[10px] text-muted-foreground">
                    {load.avg_concurrency_24h !== null
                      ? t(
                          `均载 ${load.avg_concurrency_24h.toFixed(1)} · 执行 ${effectiveWorking}/${effectiveLive}`,
                          `avg ${load.avg_concurrency_24h.toFixed(1)} · working ${effectiveWorking}/${effectiveLive}`,
                        )
                      : t(`执行 ${effectiveWorking}/${effectiveLive}`, `working ${effectiveWorking}/${effectiveLive}`)}
                  </span>
                </div>
              </div>
            )}

            {showGate && (
              <div data-testid="swarm-load-gate" className="flex min-w-0 flex-col gap-1">
                <div className="flex items-center justify-between gap-2 text-micro text-muted-foreground">
                  <span className="inline-flex items-center gap-1 font-medium text-foreground">
                    <DoorOpen size={11} aria-hidden="true" className="text-faint-foreground" />
                    <span>{t("门禁队列", "Gate queue")}</span>
                  </span>
                  <span className="tnum font-mono text-caption font-semibold text-foreground" title={t("门禁占用任务数 / 开放门禁房间数", "Active gate-room tasks / open gate rooms")}>
                    {load.gate_active_tasks}/{load.gate_rooms}
                  </span>
                </div>
                <div className="flex min-w-0 items-center justify-between gap-2 text-[10px] text-muted-foreground">
                  <span className="tnum truncate">{t(`累计等待 ${load.gate_waits} 次`, `${load.gate_waits} waits`)}</span>
                  <span
                    className={cx(
                      "tnum shrink-0 rounded px-1 py-px font-medium",
                      load.gate_escalated > 0 ? "bg-wait-tint text-warning" : "text-faint-foreground",
                    )}
                  >
                    {t(`${load.gate_escalated} 升级`, `${load.gate_escalated} escalated`)}
                  </span>
                </div>
              </div>
            )}

            {showRss && (
              <div data-testid="swarm-load-rss" className="flex min-w-0 flex-col gap-1">
                <div className="flex items-center justify-between gap-2 text-micro text-muted-foreground">
                  <span className="inline-flex items-center gap-1 font-medium text-foreground">
                    <Cpu size={11} aria-hidden="true" className="text-faint-foreground" />
                    <span>{t("节点 RSS 密度", "Node RSS density")}</span>
                  </span>
                  <span className="tnum font-mono text-caption font-semibold text-foreground">
                    {formatRssKib(load.rss_total_kib)}
                  </span>
                </div>
                <div className="flex min-w-0 items-center gap-2">
                  <div className="flex h-1.5 min-w-0 flex-1 overflow-hidden rounded-full bg-muted" aria-hidden="true">
                    {load.rss_nodes.map((n, idx) => {
                      const tones = ["bg-info", "bg-success", "bg-warning", "bg-destructive/70", "bg-muted-foreground/60"] as const;
                      const pct = Math.round(n.share * 100);
                      return (
                        <div
                          key={n.node}
                          className={cx("h-full", tones[idx % tones.length])}
                          style={{ width: `${n.share * 100}%` }}
                          title={`${n.node}: ${formatRssKib(n.rss_kib)} (${pct}%)`}
                        />
                      );
                    })}
                  </div>
                  <span className="tnum shrink-0 truncate text-[10px] text-muted-foreground">
                    {t(
                      `${load.rss_nodes[0].node} ${Math.round(load.rss_nodes[0].share * 100)}% · ${load.rss_nodes.length} 节点`,
                      `${load.rss_nodes[0].node} ${Math.round(load.rss_nodes[0].share * 100)}% · ${load.rss_nodes.length} nodes`,
                    )}
                  </span>
                </div>
              </div>
            )}
          </section>
        );
      })()}

      {agentsFailure && (
        <NoticeBanner tone="fail" role="alert">
          {agentsFailure.why}
        </NoticeBanner>
      )}
      {p.terminalsRead.kind === "failed" && (
        <NoticeBanner tone="fail" role="alert">
          {p.terminalsRead.why}
        </NoticeBanner>
      )}
      {p.summonError && (
        <NoticeBanner tone="fail" role="alert" align="center" className="justify-between">
          <span>
            {t(
              `唤醒节点 ${p.summonError.node} 失败：${p.summonError.message}`,
              `Failed to wake ${p.summonError.node}: ${p.summonError.message}`,
            )}
          </span>
          <button
            type="button"
            onClick={p.onDismissSummonError}
            className="shrink-0 text-micro underline hover:no-underline"
          >
            {t("关闭", "Dismiss")}
          </button>
        </NoticeBanner>
      )}

      {(() => {
        const tiers = [
      /* Tier 1 — Node Guardians Semantic Presence Wall */
      <section key="guardians" data-testid="swarm-node-guardians" aria-label={t("节点守护", "Node Guardians")} className="space-y-2">
        <div className="flex flex-wrap items-center justify-between gap-2 px-0.5">
          <h2 className="flex items-center gap-1.5 text-label font-semibold text-foreground">
            <Server size={14} aria-hidden="true" className="text-muted-foreground" />
            <span>{t("节点守护", "Node Guardians")}</span>
            <span className="tnum font-normal text-faint-foreground">({displayGuardians.length})</span>
          </h2>
          <span className="hidden text-micro text-faint-foreground sm:inline">
            {t(
              "实时掌握各节点工作状态，需要排查时点击打开终端",
              "Live node status · click any card to open its terminal",
            )}
          </span>
        </div>

        {displayGuardians.length === 0 ? (
          <div className="rounded-card border border-dashed border-surface-border bg-surface/40 px-4 py-4 text-caption text-muted-foreground">
            {t("当前筛选下暂无匹配的节点守护", "No node guardians match this filter")}
          </div>
        ) : (
          <div data-guardian-density={compactGuardians ? "compact" : "cards"} className={compactGuardians ? "grid grid-cols-2 gap-1.5 sm:grid-cols-3 lg:grid-cols-4 xl:grid-cols-6" : "grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 2xl:grid-cols-5"}>
            {displayGuardians.map((card) => {
              const summoning = p.summoningNode === card.nodeName;
              const disabled = summoning || (!card.liveAddress && isReadOnly);
              const engineLabel = formatEngineLabel(card.engineHint);
              const coresLabel = formatCoresLabel(card.coresHint, locale);
              const presence = guardianPresence.get(card.nodeName)!;
              const quietNode = presence.kind === "idle" || presence.kind === "offline";
              const stateCue = card.liveAddress ? (card.status === "recovering" ? t("恢复中", "Recovering") : card.status === "attention" ? t("需关注", "Attention") : t("在线", "Online")) : card.nodeOnline ? t("按需", "On-demand") : t("离线", "Offline");
              const poolMeta = card.poolSize !== null && (card.poolSize > 1 || card.fallback || card.status === "recovering") ? `${card.healthyCandidates ?? 0}/${card.poolSize}` : null;
              const shortModel = card.modelHint ? card.modelHint.split("/").pop() ?? card.modelHint : null;
              const footerMeta = [coresLabel, stateCue, poolMeta].filter(Boolean).join(" · ");
              const cardTitle = [card.liveAddress ? `${card.nodeName} (${card.liveAddress})` : card.nodeName, card.modelHint ? (card.fallback && card.primaryModel ? `${card.primaryModel} → ${card.modelHint}` : card.modelHint) : null, card.fallbackReason, poolMeta ? t(`候选池 ${poolMeta}`, `pool ${poolMeta}`) : null].filter(Boolean).join(" · ");
              const onPick = () => (card.liveAddress ? p.onSelectTerminal(card.liveAddress) : p.onSummonGuardian(card.nodeName));
              if (compactGuardians) {
                const dotCls = card.status === "attention" || card.status === "recovering" ? "bg-wait-mark" : card.status === "running" ? "bg-ok-mark" : card.nodeOnline ? "bg-idle-mark/70" : "bg-fail-mark";
                return (
                  <button key={card.nodeName} type="button" data-guardian-card={card.nodeName} data-guardian-status={card.status} data-presence-kind={presence.kind} data-agent-row-address={card.liveAddress ?? undefined} title={cardTitle} disabled={disabled} onClick={onPick} className={cx("sp-press flex min-h-11 min-w-0 items-center gap-1.5 rounded-control border border-surface-border bg-surface px-2 py-1.5 text-left shadow-hairline hover:bg-surface-hover/40 disabled:opacity-65", FOCUS_RING)}>
                    <span className={cx("size-2 shrink-0 rounded-full", dotCls)} aria-hidden="true" />
                    <span className="min-w-0 flex-1 truncate font-mono text-caption font-semibold text-foreground">{card.nodeName}</span>
                    <span className="shrink-0 text-[10px] text-muted-foreground">{stateCue}</span>
                  </button>
                );
              }
              return (
                <button key={card.nodeName} type="button" data-guardian-card={card.nodeName} data-guardian-status={card.status} data-guardian-fallback={card.fallback ? "true" : undefined} data-presence-kind={presence.kind} data-presence-tone={presence.kind} data-agent-row-address={card.liveAddress ?? undefined} title={cardTitle} disabled={disabled} onClick={onPick} className={cx("cv-auto-card presence-card sp-press group flex h-full min-w-0 flex-col rounded-card border border-surface-border bg-surface p-2.5 text-left shadow-hairline hover:bg-surface-hover/35 disabled:cursor-not-allowed disabled:opacity-65", quietNode ? "gap-1.5" : "gap-2", FOCUS_RING)}>
                  <div className="flex min-w-0 items-center justify-between gap-1">
                    <div className="flex min-w-0 items-center gap-1.5">
                      <span className="shrink-0 text-caption font-semibold text-foreground">{card.nodeName}</span>
                      {engineLabel && <span className="min-w-0 truncate rounded bg-inset px-1.5 py-px text-[10px] font-medium text-muted-foreground ring-1 ring-inset ring-surface-border">{engineLabel}</span>}
                      {card.fallback && <span className="shrink-0 rounded bg-wait-tint px-1 py-px text-[10px] font-medium text-warning ring-1 ring-inset ring-warning/25">{t("兜底", "Fallback")}</span>}
                    </div>
                    <PresenceStatusPill presence={presence} locale={locale} />
                  </div>
                  {shortModel && <div className="truncate px-0.5 font-mono text-[10px] text-faint-foreground">{shortModel}</div>}
                  {presence.kind === "offline" ? (
                    <p title={presence.detail} className="line-clamp-1 break-words px-0.5 text-[11px] leading-snug text-muted-foreground">{presence.detail}</p>
                  ) : presence.kind === "idle" ? (
                    <div className="flex min-w-0 items-center gap-2 px-0.5 py-0.5">
                      <AgentPresenceScene kind={presence.kind} size="sm" />
                      <p title={presence.detail} className="line-clamp-2 min-w-0 flex-1 break-words text-[11px] leading-snug text-muted-foreground">{presence.detail}</p>
                    </div>
                  ) : <PresenceStage presence={presence} locale={locale} />}
                  <div className="mt-auto flex min-w-0 items-center justify-between gap-1.5 px-0.5 text-micro">
                    <span className="flex min-w-0 items-center gap-1 text-faint-foreground"><Cpu size={11} aria-hidden="true" className="shrink-0" /><span className="tnum truncate">{footerMeta}</span></span>
                    <span className={cx("inline-flex shrink-0 items-center gap-1 text-[11px] font-medium transition-colors", summoning ? "text-warning" : card.liveAddress ? "text-muted-foreground group-hover:text-foreground" : card.nodeOnline ? "text-info group-hover:text-foreground" : "text-faint-foreground")}>
                      {summoning && <Loader2 size={10} className="animate-spin" aria-hidden="true" />}
                      {summoning ? t("唤醒中", "Waking") : card.liveAddress ? t("打开终端 ↗", "Open Terminal ↗") : card.nodeOnline ? t("唤醒上岗 ↗", "Wake Up ↗") : null}
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        )}
      </section>,

      /* Tier 1.5 — Per-Mission Project Residents (Continuous Cross-Node Sessions) */
      <ProjectResidentsBand
        key="residents"
        locale={locale}
        residents={p.residents}
        missions={p.missions}
        liveResidents={p.liveResidents}
        nodes={p.nodes}
        query={p.query}
        onOpenAgent={p.onOpenAgent}
        onOpenMission={p.onOpenMission}
      />,

      /* Tier 2 — Active Agents (Deduplicated Task Workers, Residents & Supervisor) */
      <section key="active" data-testid="swarm-active-list" data-swarm-density={density} data-effective-group={effectiveGroup} aria-label={t("协作代理", "Active Agents")} className="space-y-2">
        <div className="flex flex-wrap items-center justify-between gap-2 px-0.5">
          <h2 className="flex items-center gap-1.5 text-label font-semibold text-foreground">
            <SquareTerminal size={14} aria-hidden="true" className="text-muted-foreground" />
            <span>{t("协作代理", "Active Agents")}</span>
            <span className="tnum font-normal text-faint-foreground">({filteredSwarm.length})</span>
          </h2>
          <span className="text-micro text-faint-foreground">
            {displayGuardians.length > 0
              ? t(`另含 ${displayGuardians.length} 节点守护 · `, `+${displayGuardians.length} node guardians · `)
              : null}
            {effectiveGroup === "status"
              ? t("按状态分层 · 需关注与执行中置顶", "Grouped by status · attention & working first")
              : effectiveGroup === "node"
                ? t("按节点聚合 · 热点节点优先", "Grouped by node · busiest nodes first")
                : density === "compact"
                  ? t("紧凑列表 · 需关注优先", "Compact view · attention first")
                  : t("按优先级排序 · 需关注优先", "Sorted by priority · attention first")}
          </span>
        </div>

        {filteredSwarm.length === 0 ? (
          <EmptyState
            icon={<SquareTerminal size={20} />}
            title={t("当前筛选下暂无协作代理", "No active agents match this filter")}
            hint={t(
              "节点守护状态已展示在上方；可切换筛选或点击任意卡片打开终端。",
              "Node guardians are shown above; adjust filters or click any card to open its terminal.",
            )}
            className="rounded-card border border-dashed border-surface-border bg-surface/40 py-10"
          />
        ) : (() => {
          const openItem = (it: SwarmAgentItem) => (it.terminalAddress ? p.onSelectTerminal(it.terminalAddress) : it.sessionId ? p.onOpenAgent(it.sessionId) : undefined);
          const cellTierRaw = adaptiveCellTier(filteredSwarm.length);
          const cellTier = cellTierRaw === "rich" ? "medium" : cellTierRaw;
          const renderMatrixGroup = (items: readonly SwarmAgentItem[], scopeLabel: string) => {
            const sqCls = cellTier === "micro" ? "size-4 rounded-[3px]" : "size-6 rounded-[4px]";
            const mobSqCls = cellTier === "micro" ? "size-2.5 rounded-[2px]" : "size-3.5 rounded-[3px]";
            const pickTarget = items.find((i) => i.bucket === "attention" || i.bucket === "error") ?? items[0];
            return (
              <>
                <div onMouseLeave={() => setHoveredItem(null)} className={cx("hidden sm:flex flex-wrap", cellTier === "medium" ? "gap-1.5" : "gap-1")}>
                  {items.map((item) => {
                    const presence = swarmPresence.get(item.key)!;
                    const title = `${item.name} · ${item.node} · ${item.statusLabel}${presence.detail ? ` — ${presence.detail}` : ""}`;
                    if (cellTier === "medium") {
                      return (
                        <button key={item.key} type="button" data-agent-status={item.bucket} data-swarm-tile="matrix" data-swarm-item={item.terminalAddress ?? item.sessionId ?? item.key} data-agent-row-address={item.terminalAddress ?? undefined} title={title} aria-label={title} onMouseEnter={() => setHoveredItem(item)} onFocus={() => setHoveredItem(item)} onBlur={() => setHoveredItem(null)} onClick={() => openItem(item)} className={cx("inline-flex h-7 max-w-48 items-center gap-1.5 rounded-control border border-surface-border bg-surface px-2 text-micro hover:bg-surface-hover", FOCUS_RING)}>
                          <span className={cx("size-2 shrink-0 rounded-[2px]", CELL_TONE_CLASS[item.bucket])} aria-hidden="true" />
                          <span className="truncate font-medium text-foreground">{item.name}</span>
                        </button>
                      );
                    }
                    return (
                      <button key={item.key} type="button" data-agent-status={item.bucket} data-swarm-tile="matrix" data-swarm-item={item.terminalAddress ?? item.sessionId ?? item.key} data-agent-row-address={item.terminalAddress ?? undefined} title={title} aria-label={title} onMouseEnter={() => setHoveredItem(item)} onFocus={() => setHoveredItem(item)} onBlur={() => setHoveredItem(null)} onClick={() => openItem(item)} className={cx(sqCls, CELL_TONE_CLASS[item.bucket], "shrink-0 transition-transform hover:z-10 hover:scale-125 focus-visible:z-10 focus-visible:scale-125", FOCUS_RING)} />
                    );
                  })}
                </div>
                <button type="button" onClick={() => pickTarget && openItem(pickTarget)} aria-label={t(`查看 ${scopeLabel} 的 ${items.length} 个代理`, `Inspect ${items.length} agents in ${scopeLabel}`)} className={cx("flex min-h-11 w-full flex-wrap items-center gap-1 rounded-control bg-inset/60 p-2 text-left sm:hidden", FOCUS_RING)}>
                  {items.map((item) => <span key={item.key} aria-hidden="true" className={cx(mobSqCls, CELL_TONE_CLASS[item.bucket], "shrink-0")} />)}
                </button>
              </>
            );
          };
          const renderTiles = (list: readonly SwarmAgentItem[], scopeKey: string) => {
            if (density === "matrix") return renderMatrixGroup(list, scopeKey);
            return density === "compact" ? (
          <div className="flex flex-col gap-1.5">
            {list.map((item, idx) => {
              const engineLabel = formatEngineLabel(item.engineHint);
              const presence = swarmPresence.get(item.key)!;
              const idSuffix = item.fullId && item.fullId !== item.name ? ` [${item.fullId}]` : "";
              const rowTitle = item.terminalAddress ? `${item.name}${idSuffix} · ${item.node} (${item.terminalAddress}) · ${presence.verb} — ${presence.detail}` : `${item.name}${idSuffix} · ${item.node} · ${presence.verb} — ${presence.detail}`;
              return (
                <button key={item.key} type="button" data-agent-status={item.bucket} data-swarm-item={item.terminalAddress ?? item.sessionId ?? item.key} data-agent-row-address={item.terminalAddress ?? undefined} data-swarm-tile="compact" data-presence-kind={presence.kind} data-presence-tone={presence.kind} onClick={() => openItem(item)} title={rowTitle} className={cx("sp-touch-hit cv-auto presence-card sp-press group flex min-w-0 flex-col gap-1 rounded-control border border-surface-border bg-surface px-2.5 py-2 text-left pointer-coarse:min-h-9 sm:flex-row sm:items-center sm:gap-2 hover:bg-surface-hover/40", FOCUS_RING)}>
                  <div className="flex w-full min-w-0 items-center gap-2 sm:contents">
                    <span className="inline-flex shrink-0 items-center sm:order-1"><PulseDot tone={bucketPulseTone(item.bucket)} animated={item.bucket === "attention" || (item.bucket === "working" && idx < SWARM_COMPACT_ANIMATED_PULSE_CAP)} size="sm" /></span>
                    <span className="min-w-0 flex-1 truncate text-caption font-semibold text-foreground sm:order-2 sm:max-w-[200px] sm:flex-none">{item.name}</span>
                    <span className="inline-flex shrink-0 items-center sm:order-5"><PresenceStatusPill presence={presence} locale={locale} /></span>
                    <span className="shrink-0 text-[11px] font-medium text-muted-foreground sm:hidden" aria-hidden="true">↗</span>
                  </div>
                  <div className="flex w-full min-w-0 items-center gap-1.5 pl-3.5 sm:contents">
                    <Badge tone={ROLE_BADGE_TONE[item.role]} size="sm" className="shrink-0 sm:order-3">{item.roleLabel}</Badge>
                    {engineLabel && <span className="hidden shrink-0 rounded bg-inset px-1.5 py-px text-[10px] font-medium text-muted-foreground ring-1 ring-inset ring-surface-border sm:order-4 sm:inline">{engineLabel}</span>}
                    <span className="max-w-24 shrink-0 truncate rounded bg-inset/70 px-1.5 py-px text-[10px] text-muted-foreground sm:order-4 sm:max-w-20">{item.node}</span>
                    {item.controlLease && <span className="inline-flex shrink-0 items-center sm:order-6"><SwarmLeaseBadge lease={item.controlLease} locale={locale} /></span>}
                    <span className="flex min-w-0 flex-1 items-center overflow-hidden sm:order-7 sm:hidden md:flex">
                      {presence.target ? <span data-presence-target="" className="presence-target-chip inline-block min-w-0 max-w-full truncate rounded border px-1.5 py-px font-mono text-[10px] md:max-w-[260px]">{presence.target}</span> : <span className="min-w-0 truncate text-micro text-muted-foreground">{presence.detail}</span>}
                    </span>
                    {item.sinceMs !== null && <span className="tnum shrink-0 text-[10px] text-faint-foreground sm:order-8 sm:hidden lg:inline">{relativeTime(item.sinceMs, locale)}</span>}
                    <span className="ml-auto hidden shrink-0 text-[11px] font-medium text-muted-foreground transition-colors group-hover:text-foreground sm:order-9 sm:inline">
                      {item.terminalAddress ? (!item.interactive || isReadOnly ? t("只读查看 ↗", "View only ↗") : item.isT3 ? <span className="inline-flex items-center gap-1"><MessageSquare size={11} aria-hidden="true" /><span>{t("打开对话 ↗", "Open Chat ↗")}</span></span> : t("打开终端 ↗", "Open Terminal ↗")) : t("查看 ↗", "Inspect ↗")}
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 2xl:grid-cols-3">
            {list.map((item) => {
              const engineLabel = formatEngineLabel(item.engineHint);
              const presence = swarmPresence.get(item.key)!;
              const idSuffix = item.fullId && item.fullId !== item.name ? ` [${item.fullId}]` : "";
              const cardTitle = item.terminalAddress ? `${item.name}${idSuffix} · ${item.node} (${item.terminalAddress})` : `${item.name}${idSuffix} · ${item.node}`;
              return (
                <button key={item.key} type="button" data-agent-status={item.bucket} data-swarm-item={item.terminalAddress ?? item.sessionId ?? item.key} data-agent-row-address={item.terminalAddress ?? undefined} data-swarm-tile="card" data-presence-kind={presence.kind} data-presence-tone={presence.kind} title={cardTitle} onClick={() => openItem(item)} className={cx("cv-auto-card presence-card sp-press group flex min-w-0 flex-col gap-2 rounded-card border border-surface-border bg-surface p-2.5 text-left shadow-hairline hover:bg-surface-hover/35", FOCUS_RING)}>
                  <div className="flex min-w-0 items-center justify-between gap-1.5">
                    <div className="flex min-w-0 items-center gap-1.5">
                      <Badge tone={ROLE_BADGE_TONE[item.role]} size="sm" className="shrink-0">{item.roleLabel}</Badge>
                      <span className="min-w-0 truncate text-caption font-semibold text-foreground">{item.name}</span>
                    </div>
                    <div className="flex shrink-0 items-center gap-1.5">
                      {item.sinceMs !== null && <span className="tnum shrink-0 text-micro text-faint-foreground">{relativeTime(item.sinceMs, locale)}</span>}
                      <PresenceStatusPill presence={presence} locale={locale} />
                    </div>
                  </div>
                  <PresenceStage presence={presence} locale={locale} />
                  <div className="flex min-w-0 items-center justify-between gap-2 px-0.5 text-micro">
                    <div className="flex min-w-0 items-center gap-1.5">
                      {engineLabel && <span className="shrink-0 rounded bg-inset px-1.5 py-px text-[10px] font-medium text-muted-foreground ring-1 ring-inset ring-surface-border">{engineLabel}</span>}
                      <span className="truncate rounded bg-inset/70 px-1.5 py-px text-[10px] text-faint-foreground">{item.node}</span>
                      <SwarmLeaseBadge lease={item.controlLease} locale={locale} />
                      {item.terminalAddress && (!item.interactive || isReadOnly) && <span className="shrink-0 rounded bg-inset px-1 py-px text-[10px] text-faint-foreground">{t("只读", "Read-only")}</span>}
                    </div>
                    <span className="shrink-0 text-[11px] font-medium text-muted-foreground transition-colors group-hover:text-foreground">
                      {item.terminalAddress ? (!item.interactive || isReadOnly ? t("只读查看 ↗", "View only ↗") : item.isT3 ? <span className="inline-flex items-center gap-1"><MessageSquare size={11} aria-hidden="true" /><span>{t("打开对话 ↗", "Open Chat ↗")}</span></span> : t("打开终端 ↗", "Open Terminal ↗")) : t("查看详情 ↗", "Inspect ↗")}
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        );
          };
          const pinned = density === "matrix" ? filteredSwarm.filter((it) => it.bucket === "attention" || it.bucket === "error") : [];
          const body = effectiveGroup === "flat" ? renderTiles(filteredSwarm, t("协作代理", "Active Agents")) : (
            <div className="space-y-2">
              {swarmGroups.map((g) => {
                const summary = effectiveGroup === "node"
                  ? [g.attentionCount > 0 ? t(`${g.attentionCount} 需关注`, `${g.attentionCount} attention`) : null, g.workingCount > 0 ? t(`${g.workingCount} 执行中`, `${g.workingCount} working`) : null, g.idleCount > 0 ? t(`${g.idleCount} 待命`, `${g.idleCount} standby`) : null].filter(Boolean).join(" · ")
                  : g.nodeCount > 1 ? t(`分布在 ${g.nodeCount} 个节点`, `across ${g.nodeCount} nodes`) : g.items[0]?.node ?? null;
                return (
                  <div key={g.id} data-swarm-group={g.id} data-swarm-group-collapsed="false" className="rounded-card border border-surface-border/85 bg-surface/55 p-2.5 shadow-hairline">
                    <div className="mb-2 flex w-full min-w-0 items-center gap-2 px-0.5">
                      <PulseDot tone={g.tone} animated={g.tone === "amber"} size="sm" />
                      <span className="truncate font-mono text-caption font-semibold text-foreground">{g.title}</span>
                      <span className="tnum shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro font-medium text-muted-foreground">{g.items.length}</span>
                      {summary && <span className="tnum ml-auto truncate text-micro text-faint-foreground">{summary}</span>}
                    </div>
                    {renderTiles(g.items, g.title)}
                  </div>
                );
              })}
            </div>
          );
          if (density !== "matrix") return body;
          const matrixCounts: Record<SwarmPulseBucket, number> = { attention: 0, error: 0, working: 0, queued: 0, idle: 0, unknown: 0 };
          for (const it of filteredSwarm) matrixCounts[it.bucket] += 1;
          const activeHoveredItem = hoveredItem ? filteredSwarm.find((it) => it.key === hoveredItem.key) ?? null : null;
          return (
            <div data-testid="swarm-cell-matrix" data-cell-tier={cellTier} className="space-y-2">
              {pinned.length > 0 && (
                <div data-testid="swarm-matrix-exceptions" className="flex flex-wrap gap-1.5 rounded-control border border-warning/30 bg-wait-tint/40 p-2">
                  {pinned.map((it) => (
                    <button key={`pin:${it.key}`} type="button" onClick={() => openItem(it)} className={cx("inline-flex min-h-11 items-center gap-1.5 rounded-control border border-surface-border bg-surface px-2.5 py-1 text-micro hover:bg-surface-hover sm:min-h-8", FOCUS_RING)}>
                      <span className={cx("size-2 shrink-0 rounded-full", CELL_TONE_CLASS[it.bucket])} aria-hidden="true" />
                      <span className="font-mono font-semibold text-foreground">{it.node}</span>
                      <span className="truncate text-muted-foreground">{it.name}</span>
                      <span className={cx("font-medium", it.bucket === "error" ? "text-destructive" : "text-warning")}>{it.statusLabel}</span>
                    </button>
                  ))}
                </div>
              )}
              <div data-testid="swarm-matrix-legend" className="flex min-h-7 flex-wrap items-center gap-x-3 gap-y-1 rounded-control bg-inset/70 px-2.5 py-1 text-micro text-muted-foreground">
                {activeHoveredItem ? (
                  <span className="flex min-w-0 items-center gap-1.5 truncate text-foreground">
                    <span className={cx("size-2 shrink-0 rounded-[2px]", CELL_TONE_CLASS[activeHoveredItem.bucket])} aria-hidden="true" />
                    <span className="font-mono font-semibold">{activeHoveredItem.node}</span>
                    <span>·</span><span className="truncate font-medium">{activeHoveredItem.name}</span>
                    <span>·</span><span>{activeHoveredItem.statusLabel}</span>
                    {activeHoveredItem.activity && <span className="hidden truncate text-muted-foreground sm:inline">· {activeHoveredItem.activity}</span>}
                  </span>
                ) : (
                  ([["attention", t("需关注", "Attention")], ["error", t("异常", "Error")], ["working", t("执行中", "Working")], ["queued", t("排队", "Queued")], ["idle", t("待命", "Standby")], ["unknown", t("未知", "Unknown")]] as const)
                    .filter(([k]) => matrixCounts[k] > 0)
                    .map(([k, lbl]) => (
                      <span key={k} className="tnum inline-flex items-center gap-1">
                        <span className={cx("size-2.5 shrink-0 rounded-[2px]", CELL_TONE_CLASS[k])} aria-hidden="true" />
                        <span>{lbl}</span>
                        <span className="font-mono text-foreground">{matrixCounts[k]}</span>
                      </span>
                    ))
                )}
              </div>
              {body}
            </div>
          );
        })()}
      </section>,
        ];
        return promoteActiveAgents ? [tiers[2], tiers[0], tiers[1]] : tiers;
      })()}

      {p.recentSources}

      {/* Optional Other Sessions Section (OFF by default) */}
      {!isReadOnly && p.showExternal && (
        <section data-testid="swarm-external-section" aria-label={t("其他会话", "Other Sessions")} className="space-y-2 border-t border-surface-border pt-3">
          <h2 className="flex items-center gap-1.5 text-caption font-semibold text-foreground">
            <Terminal size={13} aria-hidden="true" className="text-muted-foreground" />
            <span>{t("其他会话", "Other Sessions")}</span>
            <span className="tnum font-normal text-faint-foreground">({externalTerminals.length})</span>
          </h2>
          {externalTerminals.length === 0 ? (
            <p className="text-caption text-faint-foreground">{t("暂无其他会话", "No other sessions")}</p>
          ) : (
            <div className="grid grid-cols-1 gap-1.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
              {externalTerminals.map((term) => {
                const row = terminalSidebarRow(term, locale);
                return (
                  <button
                    key={term.address}
                    type="button"
                    data-agent-row-address={term.address}
                    title={term.address}
                    onClick={() => p.onSelectTerminal(term.address)}
                    className={cx(
                      "sp-touch-hit flex h-9 min-w-0 items-center gap-2 rounded-control border border-surface-border bg-surface/70 px-2.5 text-left transition-colors hover:bg-surface-hover",
                      FOCUS_RING,
                    )}
                  >
                    <SquareTerminal size={12} className="shrink-0 text-faint-foreground" aria-hidden="true" />
                    <span className="min-w-0 flex-1 truncate text-caption font-medium text-foreground">
                      {row.title}
                    </span>
                    <span className="shrink-0 text-micro text-faint-foreground">
                      {row.machine ?? "orb"}
                    </span>
                  </button>
                );
              })}
            </div>
          )}
        </section>
      )}

      {/* Optional History Section (OFF by default) */}
      {p.showExited && (
        <section data-testid="swarm-exited-section" aria-label={t("历史记录", "History")} className="space-y-2 border-t border-surface-border pt-3">
          <h2 className="flex items-center gap-1.5 text-caption font-semibold text-foreground">
            <History size={13} aria-hidden="true" className="text-muted-foreground" />
            <span>{t("历史记录", "History")}</span>
            <span className="tnum font-normal text-faint-foreground">({exitedAgents.length + exitedTerminals.length})</span>
          </h2>
          <div className="grid grid-cols-1 gap-1.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
            {exitedAgents.map((entry) => {
              const rawId = entry.agent.agent_id || entry.agent.session_id;
              return (
                <button
                  key={`exited-agent:${entry.agent.session_id}`}
                  type="button"
                  title={rawId}
                  onClick={() =>
                    entry.terminal
                      ? p.onSelectTerminal(entry.terminal.address)
                      : p.onOpenAgent(entry.agent.session_id)
                  }
                  className={cx(
                    "sp-touch-hit flex h-9 min-w-0 items-center gap-2 rounded-control border border-surface-border/70 bg-surface/50 px-2.5 text-left opacity-80 transition-colors hover:opacity-100 hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  <PulseDot tone="slate" size="sm" />
                  <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground">
                    {localizeSwarmAgentName(rawId, swarmRoleOf(entry).kind, locale)}
                  </span>
                  <span className="shrink-0 text-micro text-faint-foreground">{t("已退出", "Exited")}</span>
                </button>
              );
            })}
            {exitedTerminals.map((term) => {
              const row = terminalSidebarRow(term, locale);
              return (
                <button
                  key={`exited-term:${term.address}`}
                  type="button"
                  data-agent-row-address={term.address}
                  title={term.address}
                  onClick={() => p.onSelectTerminal(term.address)}
                  className={cx(
                    "sp-touch-hit flex h-9 min-w-0 items-center gap-2 rounded-control border border-surface-border/70 bg-surface/50 px-2.5 text-left opacity-80 transition-colors hover:opacity-100 hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  <PulseDot tone="slate" size="sm" />
                  <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground">
                    {row.title}
                  </span>
                  <span className="shrink-0 text-micro text-faint-foreground">{t("已退出", "Exited")}</span>
                </button>
              );
            })}
          </div>
        </section>
      )}
    </div>
  );
}
