import {
  Cpu,
  History,
  LayoutGrid,
  Loader2,
  Rows3,
  Search,
  Server,
  Sparkles,
  SquareTerminal,
  Terminal,
} from "lucide-react";
import { useMemo } from "react";
import { terminalMachine } from "../../agentAttach.ts";
import {
  compareTerminalListOrder,
  exited,
  type ReadState,
  type Roster,
  type RosterAgent,
} from "../../agentRoster.ts";
import type { DiscoveredTerminal } from "../../agentRuntime.ts";
import { statusSince, statusWords } from "../../agentStatus.ts";
import { relativeTime } from "../../format.ts";
import { currentToolText, shortAgentId } from "../../home.ts";
import type { Locale } from "../../i18n.ts";
import type { NodeRow } from "../../nodes.ts";
import {
  CAPS_LABEL,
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
  isObserveOnlyTerminal,
  matchesSearch,
  stripTerminalMachine,
  terminalSidebarRow,
} from "./agentConsoleHelpers";

export type SwarmStatusFilter = "all" | "working" | "attention" | "idle" | "error";
export type SwarmDensityMode = "auto" | "cards" | "compact";
export type SwarmRoleKind = "supervisor" | "guardian" | "resident" | "worker";
export type SwarmPulseBucket = "attention" | "working" | "queued" | "idle" | "error";
export type GuardianCardStatus = "running" | "idle" | "recovering" | "offline";

export const SWARM_COMPACT_THRESHOLD = 12;

export function effectiveSwarmDensity(
  mode: SwarmDensityMode,
  activeCount: number,
): "cards" | "compact" {
  if (mode === "cards" || mode === "compact") return mode;
  return activeCount > SWARM_COMPACT_THRESHOLD ? "compact" : "cards";
}

export interface NodeGuardianCardModel {
  nodeName: string;
  nodeOnline: boolean;
  status: GuardianCardStatus;
  statusLabel: string;
  liveAddress: string | null;
  activity: string;
  coresHint: string | null;
  engineHint: string | null;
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
  activity: string;
  sinceMs: number | null;
  terminalAddress: string | null;
  sessionId: string | null;
  interactive: boolean;
  searchHaystack: string;
}

const BUCKET_RANK: Record<SwarmPulseBucket, number> = {
  attention: 0,
  working: 1,
  queued: 2,
  idle: 3,
  error: 4,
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

const GUARDIAN_STATUS_TONE: Record<GuardianCardStatus, BadgeTone> = {
  running: "success",
  idle: "neutral",
  recovering: "warning",
  offline: "danger",
};

function guardianStatusOf(
  nodeOnline: boolean,
  livePane: DiscoveredTerminal | null,
  rawState: string | null,
): GuardianCardStatus {
  if (livePane) {
    if (livePane.agent_status === "working") return "running";
    if (livePane.agent_status === "blocked") return "recovering";
    if (livePane.agent_status === "idle") return "idle";
    return rawState === "idle" ? "idle" : "running";
  }
  if (!nodeOnline) return "offline";
  const s = (rawState ?? "").toLowerCase();
  if (s === "working" || s === "running") return "running";
  if (s === "starting" || s === "recovering" || s === "blocked") return "recovering";
  if (s === "error" || s === "offline") return "offline";
  return "idle";
}

function guardianStatusLabel(status: GuardianCardStatus, locale: Locale): string {
  switch (status) {
    case "running":
      return tr(locale, "运行中", "Running");
    case "idle":
      return tr(locale, "待命", "Standby");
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
    const nodeOnline = node.state !== "lost" || pane !== null;
    const status = guardianStatusOf(nodeOnline, pane, g?.state ?? null);
    const liveAddress = pane?.address ?? (g?.live && g.terminal ? g.terminal : null);
    const coresHint = node.cores !== null ? `${Math.round(node.cores)}C` : null;
    const engineHint = pane?.agent ?? g?.engine ?? null;
    const activity =
      paneActivityText(pane) ??
      g?.activity ??
      (status === "offline"
        ? g?.last_error ?? tr(locale, "节点未在线，恢复后可召唤", "Node offline")
        : liveAddress
          ? tr(locale, "守护终端已就绪，点击直连", "Guardian ready — click to attach")
          : tr(locale, "尚未启动守护终端，点击一键召唤", "Idle — click to summon guardian"));
    cards.set(node.name, {
      nodeName: node.name,
      nodeOnline,
      status,
      statusLabel: guardianStatusLabel(status, locale),
      liveAddress,
      activity,
      coresHint,
      engineHint,
      restarts: g?.restarts ?? 0,
      lastError: g?.last_error ?? null,
      updatedAtMs: g?.updated_at_ms ?? node.sampled_ms,
    });
  }

  // Include live guardian panes whose node wasn't yet in fleet.nodes.
  for (const [nodeName, pane] of liveGuardianPanes) {
    if (cards.has(nodeName)) continue;
    const status = guardianStatusOf(true, pane, null);
    cards.set(nodeName, {
      nodeName,
      nodeOnline: true,
      status,
      statusLabel: guardianStatusLabel(status, locale),
      liveAddress: pane.address,
      activity: paneActivityText(pane) ?? tr(locale, "守护终端在线，点击直连", "Guardian live — click to attach"),
      coresHint: null,
      engineHint: pane.agent ?? null,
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
        kind === "working" ? "running" : kind === "needs_owner" ? "recovering" : "idle";
      cards.set("orb", {
        nodeName: "orb",
        nodeOnline: true,
        status,
        statusLabel: guardianStatusLabel(status, locale),
        liveAddress: ops.terminal?.address ?? ops.agent.terminal ?? null,
        activity:
          paneActivityText(ops.terminal) ??
          ops.agent.current_activity ??
          currentToolText(ops.agent.activity) ??
          tr(locale, "控制面常驻守护在线", "Control-plane ops guardian live"),
        coresHint: null,
        engineHint: ops.terminal?.agent ?? ops.agent.engine ?? null,
        restarts: 0,
        lastError: null,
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
    return { kind: "supervisor", label: (l) => tr(l, "总管", "Supervisor") };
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
  return { kind: "worker", label: () => "Worker" };
}

function swarmBucketOfAgent(entry: RosterAgent): SwarmPulseBucket {
  const kind = entry.agent.status?.kind ?? null;
  if (kind === "needs_owner") return "attention";
  if (kind === "working") return "working";
  if (kind === "queued") return "queued";
  if (kind === "idle") return "idle";
  if (kind === "unreachable") return "error";
  if (entry.terminal?.state.state === "live") {
    if (entry.terminal.agent_status === "working") return "working";
    if (entry.terminal.agent_status === "blocked") return "attention";
    return "idle";
  }
  return "error";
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
    case "error":
      return tr(locale, "异常/离线", "Unreachable");
  }
}

export function deriveActiveSwarm(
  rosterAgents: readonly RosterAgent[] | null,
  unmatchedTerminals: readonly DiscoveredTerminal[],
  locale: Locale,
): SwarmAgentItem[] {
  const items: SwarmAgentItem[] = [];
  const seenAddresses = new Set<string>();

  for (const entry of rosterAgents ?? []) {
    if (exited(entry.agent)) continue;
    const { agent, terminal } = entry;
    const role = swarmRoleOf(entry);
    const bucket = swarmBucketOfAgent(entry);
    const words = statusWords(agent.status, locale);
    const node =
      agent.node?.trim() ||
      agent.remote?.node?.trim() ||
      terminal?.machine?.trim() ||
      (terminal ? terminalMachine(terminal.address) : null) ||
      (agent.terminal ? terminalMachine(agent.terminal) : null) ||
      "orb";
    const terminalAddress = terminal?.address ?? (agent.terminal?.includes("/") ? agent.terminal : null);
    if (terminalAddress) seenAddresses.add(terminalAddress);
    const interactive =
      terminal !== null && terminal.state.state === "live" && !isObserveOnlyTerminal(terminal);
    const activity =
      terminal?.current_activity?.trim() ||
      agent.current_activity?.trim() ||
      currentToolText(agent.activity) ||
      terminal?.telemetry?.active_command?.trim() ||
      agent.remote?.task_title?.trim() ||
      agent.task_title?.trim() ||
      agent.label?.trim() ||
      words.reason;
    const displayName =
      role.kind === "supervisor"
        ? tr(locale, "Supervisor 总管", "Supervisor")
        : role.kind === "guardian"
          ? `guardian-${node}`
          : shortAgentId(agent.agent_id || agent.session_id);
    items.push({
      key: `agent:${agent.session_id}`,
      name: displayName,
      fullId: agent.agent_id || agent.session_id,
      role: role.kind,
      roleLabel: role.label(locale),
      bucket,
      statusLabel: swarmBucketLabel(bucket, locale),
      node,
      activity,
      sinceMs: statusSince(agent.status) ?? agent.activity.last_event_at_ms,
      terminalAddress,
      sessionId: agent.session_id,
      interactive,
      searchHaystack: [
        displayName,
        agent.agent_id,
        agent.session_id,
        node,
        activity,
        terminalAddress ?? "",
        agent.engine ?? "",
      ]
        .join(" ")
        .toLowerCase(),
    });
  }

  for (const t of unmatchedTerminals) {
    if (t.state.state !== "live" || t.origin.kind !== "spawn_managed") continue;
    if (seenAddresses.has(t.address)) continue;
    seenAddresses.add(t.address);
    const isGuardian = t.labels?.["spawn_role"] === "node_guardian";
    const node = t.machine?.trim() || terminalMachine(t.address) || "orb";
    const bucket: SwarmPulseBucket =
      t.agent_status === "blocked"
        ? "attention"
        : t.agent_status === "working"
          ? "working"
          : "idle";
    const row = terminalSidebarRow(t, locale);
    const activity =
      paneActivityText(t) ??
      (bucket === "working"
        ? tr(locale, "终端执行中", "Running in terminal")
        : tr(locale, "实时终端待命", "Live terminal standby"));
    items.push({
      key: `term:${t.address}`,
      name: isGuardian ? `guardian-${node}` : row.title,
      fullId: t.address,
      role: isGuardian ? "guardian" : "worker",
      roleLabel: isGuardian ? tr(locale, "守护", "Guardian") : "Worker",
      bucket,
      statusLabel: swarmBucketLabel(bucket, locale),
      node,
      activity,
      sinceMs: null,
      terminalAddress: t.address,
      sessionId: t.origin.owner_session || null,
      interactive: !isObserveOnlyTerminal(t),
      searchHaystack: [row.title, t.address, node, activity, t.agent ?? ""].join(" ").toLowerCase(),
    });
  }

  return items.sort(
    (a, b) =>
      BUCKET_RANK[a.bucket] - BUCKET_RANK[b.bucket] ||
      ROLE_ORDER[a.role] - ROLE_ORDER[b.role] ||
      a.name.localeCompare(b.name),
  );
}

export function countSwarmBuckets(items: readonly SwarmAgentItem[]): Record<SwarmStatusFilter, number> {
  const counts: Record<SwarmStatusFilter, number> = {
    all: items.length,
    working: 0,
    attention: 0,
    idle: 0,
    error: 0,
  };
  for (const item of items) {
    if (item.bucket === "working" || item.bucket === "queued") counts.working += 1;
    else if (item.bucket === "attention") counts.attention += 1;
    else if (item.bucket === "idle") counts.idle += 1;
    else counts.error += 1;
  }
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
    if (statusFilter === "working" && item.bucket !== "working" && item.bucket !== "queued") return false;
    if (statusFilter === "attention" && item.bucket !== "attention") return false;
    if (statusFilter === "idle" && item.bucket !== "idle") return false;
    if (statusFilter === "error" && item.bucket !== "error") return false;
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

const bucketDotProps = (bucket: SwarmPulseBucket): { tone: "green" | "amber" | "blue" | "slate" | "red"; animated: boolean } =>
  bucket === "working"
    ? { tone: "green", animated: true }
    : bucket === "attention"
      ? { tone: "amber", animated: true }
      : bucket === "queued"
        ? { tone: "blue", animated: false }
        : bucket === "idle"
          ? { tone: "slate", animated: false }
          : { tone: "red", animated: false };

const guardianDotProps = (status: GuardianCardStatus): { tone: "green" | "amber" | "slate" | "red"; animated: boolean } =>
  status === "running"
    ? { tone: "green", animated: true }
    : status === "recovering"
      ? { tone: "amber", animated: true }
      : status === "idle"
        ? { tone: "slate", animated: false }
        : { tone: "red", animated: false };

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
  showExited: boolean;
  onShowExitedChange: (next: boolean) => void;
  summoningNode: string | null;
  summonError: { node: string; message: string } | null;
  onDismissSummonError: () => void;
  onSummonGuardian: (nodeName: string) => void;
  onSelectTerminal: (address: string) => void;
  onOpenAgent: (sessionId: string) => void;
}

export function SwarmOverview(p: SwarmOverviewProps) {
  const { locale, isReadOnly, roster, rawAgents } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);

  const guardians = useMemo(
    () => deriveNodeGuardians(p.nodes, roster.agents, rawAgents, locale),
    [p.nodes, roster.agents, rawAgents, locale],
  );
  const activeSwarm = useMemo(
    () => deriveActiveSwarm(roster.agents, roster.terminals, locale),
    [roster.agents, roster.terminals, locale],
  );
  const bucketCounts = useMemo(() => countSwarmBuckets(activeSwarm), [activeSwarm]);

  const nodeOptions = useMemo(() => {
    const counts = new Map<string, number>();
    for (const g of guardians) counts.set(g.nodeName, counts.get(g.nodeName) ?? 0);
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
      if (activeNodeFilter !== "all" && g.nodeName !== activeNodeFilter) return false;
      if (!needle) return true;
      return `${g.nodeName} ${g.activity} ${g.engineHint ?? ""} ${g.liveAddress ?? ""}`
        .toLowerCase()
        .includes(needle);
    });
  }, [guardians, activeNodeFilter, p.query]);

  const filteredSwarm = useMemo(
    () => filterSwarmItems(activeSwarm, p.statusFilter, activeNodeFilter, p.query),
    [activeSwarm, p.statusFilter, activeNodeFilter, p.query],
  );

  const externalTerminals = useMemo(
    () =>
      roster.terminals
        .filter(
          (term) =>
            term.origin.kind === "external" &&
            term.state.state === "live" &&
            (activeNodeFilter === "all" ||
              (term.machine ?? terminalMachine(term.address) ?? "orb") === activeNodeFilter) &&
            matchesSearch(term, p.query),
        )
        .sort(compareTerminalListOrder),
    [roster.terminals, activeNodeFilter, p.query],
  );
  const totalExternalCount = useMemo(
    () => roster.terminals.filter((term) => term.origin.kind === "external" && term.state.state === "live").length,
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
  const agentsFailure = roster.agentsRead.kind === "failed" ? roster.agentsRead : null;

  const statusChips: Array<{
    id: SwarmStatusFilter;
    label: string;
    count: number;
    dot?: { tone: "green" | "amber" | "slate" | "red"; animated?: boolean };
  }> = [
    { id: "all", label: t("全部活跃", "All active"), count: bucketCounts.all },
    { id: "working", label: t("执行中", "Working"), count: bucketCounts.working, dot: { tone: "green", animated: bucketCounts.working > 0 } },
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
        className="flex flex-col gap-2 rounded-card border border-surface-border bg-surface/80 p-2.5 shadow-hairline"
      >
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-1.5" role="group" aria-label={t("状态筛选", "Status filter")}>
            {statusChips.map((item) => {
              const active = p.statusFilter === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  data-status-filter={item.id}
                  aria-pressed={active}
                  onClick={() => p.onStatusFilterChange(item.id)}
                  className={cx(
                    "inline-flex h-7 items-center gap-1.5 rounded-control border px-2.5 text-caption font-medium transition-colors",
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

          <div className="flex flex-wrap items-center gap-2">
            {/* Search */}
            <div className="relative w-44 sm:w-52">
              <Search
                size={12}
                aria-hidden="true"
                className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint-foreground"
              />
              <input
                type="search"
                value={p.query}
                onChange={(e) => p.onQueryChange(e.target.value)}
                placeholder={t("搜索节点、代理或活动…", "Filter nodes, agents…")}
                aria-label={t("搜索蜂群", "Filter swarm")}
                className={cx(
                  "h-7 w-full rounded-control border border-surface-border bg-page-canvas pr-2 pl-7",
                  "text-caption text-foreground placeholder:text-faint-foreground",
                  FOCUS_RING_INSET,
                )}
              />
            </div>

            {/* Adaptive Density Switch */}
            <div
              data-testid="swarm-density-switch"
              data-effective-density={density}
              role="group"
              aria-label={t("密度切换", "Density switch")}
              className="inline-flex h-7 items-center rounded-control border border-surface-border bg-page-canvas p-0.5 text-micro"
            >
              {(
                [
                  ["auto", t("自动", "Auto"), Sparkles],
                  ["cards", t("卡片", "Cards"), LayoutGrid],
                  ["compact", t("紧凑", "Dense"), Rows3],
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
                      "inline-flex h-6 items-center gap-1 rounded-[5px] px-2 font-medium transition-colors",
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
          </div>
        </div>

        {/* Node Filter Chips + Secondary Toggles (OFF by default) */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-surface-border/70 pt-2">
          <div className="flex flex-wrap items-center gap-1" role="group" aria-label={t("节点筛选", "Node filter")}>
            <button
              type="button"
              data-node-filter="all"
              aria-pressed={activeNodeFilter === "all"}
              onClick={() => p.onNodeFilterChange("all")}
              className={cx(chip(activeNodeFilter === "all"), "h-6 px-2 text-micro", FOCUS_RING)}
            >
              {t("全部节点", "All nodes")} ({nodeOptions.length})
            </button>
            {nodeOptions.map((n) => (
              <button
                key={n.name}
                type="button"
                data-node-filter={n.name}
                aria-pressed={activeNodeFilter === n.name}
                onClick={() => p.onNodeFilterChange(n.name)}
                className={cx(chip(activeNodeFilter === n.name), "h-6 px-2 font-mono text-micro", FOCUS_RING)}
              >
                @{n.name}
                {n.count > 0 ? ` (${n.count})` : ""}
              </button>
            ))}
          </div>

          <div className="flex flex-wrap items-center gap-1.5">
            {!isReadOnly && (
              <button
                type="button"
                data-toggle-external=""
                aria-pressed={p.showExternal}
                onClick={() => p.onShowExternalChange(!p.showExternal)}
                className={cx(chip(p.showExternal), "h-6 gap-1 px-2 text-micro", FOCUS_RING)}
              >
                <Terminal size={11} aria-hidden="true" />
                <span>{t(`外部进程 (${totalExternalCount})`, `External (${totalExternalCount})`)}</span>
              </button>
            )}
            <button
              type="button"
              data-toggle-exited=""
              aria-pressed={p.showExited}
              onClick={() => p.onShowExitedChange(!p.showExited)}
              className={cx(chip(p.showExited), "h-6 gap-1 px-2 text-micro", FOCUS_RING)}
            >
              <History size={11} aria-hidden="true" />
              <span>{t(`历史已退出 (${totalExitedCount})`, `Exited (${totalExitedCount})`)}</span>
            </button>
          </div>
        </div>
      </section>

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
        <NoticeBanner tone="fail" role="alert" className="flex items-center justify-between gap-2">
          <span>
            {t(
              `召唤节点 ${p.summonError.node} 守护终端失败：${p.summonError.message}`,
              `Failed to summon guardian on ${p.summonError.node}: ${p.summonError.message}`,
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

      {/* Tier 1 — Node Guardians */}
      <section data-testid="swarm-node-guardians" aria-label={t("计算节点守护", "Node Guardians")} className="space-y-2">
        <div className="flex items-center justify-between gap-2 px-0.5">
          <h2 className={cx("flex items-center gap-1.5 font-semibold tracking-wide", CAPS_LABEL)}>
            <Server size={12} aria-hidden="true" />
            <span>{t("计算节点守护 · Node Guardians", "Node Guardians")}</span>
            <span className="tnum font-mono text-faint-foreground">({filteredGuardians.length})</span>
          </h2>
          <span className="text-micro text-faint-foreground">
            {t("单击直连或按需召唤交互终端", "Click to connect or summon interactive PTY")}
          </span>
        </div>

        {filteredGuardians.length === 0 ? (
          <div className="rounded-card border border-dashed border-surface-border bg-surface/40 px-4 py-4 text-caption text-muted-foreground">
            {t("暂无已注册的计算节点", "No compute nodes registered yet")}
          </div>
        ) : (
          <div className="grid grid-cols-2 gap-2.5 sm:grid-cols-3 lg:grid-cols-5">
            {filteredGuardians.map((card) => {
              const summoning = p.summoningNode === card.nodeName;
              const dot = summoning
                ? { tone: "amber" as const, animated: true }
                : guardianDotProps(card.status);
              const disabled = summoning || (!card.liveAddress && isReadOnly);
              return (
                <button
                  key={card.nodeName}
                  type="button"
                  data-guardian-card={card.nodeName}
                  data-guardian-status={card.status}
                  disabled={disabled}
                  onClick={() => {
                    if (card.liveAddress) p.onSelectTerminal(card.liveAddress);
                    else p.onSummonGuardian(card.nodeName);
                  }}
                  className={cx(
                    "group flex min-w-0 flex-col gap-1.5 rounded-card border border-surface-border bg-surface p-3 text-left shadow-hairline transition-all",
                    "hover:border-info/50 hover:bg-surface-hover/70 disabled:cursor-not-allowed disabled:opacity-65",
                    FOCUS_RING,
                  )}
                >
                  <div className="flex min-w-0 items-center justify-between gap-1.5">
                    <div className="flex min-w-0 items-center gap-1.5">
                      <PulseDot tone={dot.tone} animated={dot.animated} />
                      <span className="truncate font-mono text-label font-semibold text-foreground">
                        {card.nodeName}
                      </span>
                    </div>
                    <Badge
                      tone={summoning ? "warning" : GUARDIAN_STATUS_TONE[card.status]}
                      size="sm"
                      className="shrink-0"
                    >
                      {summoning ? t("召唤中", "Summoning") : card.statusLabel}
                    </Badge>
                  </div>

                  <div className="flex min-w-0 items-center gap-1.5 font-mono text-micro text-faint-foreground">
                    <Cpu size={11} aria-hidden="true" className="shrink-0" />
                    <span className="truncate">
                      {[card.coresHint, card.engineHint].filter(Boolean).join(" · ") || t("计算节点", "compute node")}
                    </span>
                  </div>

                  <p className="min-w-0 truncate text-caption text-muted-foreground" title={card.activity}>
                    {summoning ? (
                      <span className="inline-flex items-center gap-1 text-warning">
                        <Loader2 size={11} className="animate-spin" aria-hidden="true" />
                        {t("正在召唤节点终端…", "Summoning node terminal…")}
                      </span>
                    ) : (
                      card.activity
                    )}
                  </p>

                  <div className="mt-auto flex items-center justify-between gap-1.5 border-t border-surface-border/60 pt-1.5 font-mono text-micro">
                    <span className="truncate text-faint-foreground">
                      {card.liveAddress
                        ? stripTerminalMachine(card.liveAddress, card.nodeName)
                        : card.nodeOnline
                          ? t("按需召唤", "on-demand")
                          : t("离线", "offline")}
                    </span>
                    <span
                      className={cx(
                        "shrink-0 font-sans font-medium transition-colors",
                        card.liveAddress
                          ? "text-success group-hover:text-foreground"
                          : card.nodeOnline
                            ? "text-info group-hover:text-foreground"
                            : "text-faint-foreground",
                      )}
                    >
                      {card.liveAddress
                        ? t("直连 PTY →", "Attach →")
                        : card.nodeOnline
                          ? t("召唤终端 →", "Summon →")
                          : t("不可达", "Offline")}
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        )}
      </section>

      {/* Tier 2 — Active Swarm */}
      <section data-testid="swarm-active-list" data-swarm-density={density} aria-label={t("活跃蜂群", "Active Swarm")} className="space-y-2">
        <div className="flex items-center justify-between gap-2 px-0.5">
          <h2 className={cx("flex items-center gap-1.5 font-semibold tracking-wide", CAPS_LABEL)}>
            <SquareTerminal size={12} aria-hidden="true" />
            <span>{t("活跃蜂群 · Active Swarm", "Active Swarm")}</span>
            <span className="tnum font-mono text-faint-foreground">({filteredSwarm.length})</span>
          </h2>
          <span className="text-micro text-faint-foreground">
            {density === "compact"
              ? t("紧凑蜂群矩阵 · 按需关注优先排序", "Dense matrix · attention first")
              : t("实时卡片 · 需关注 > 执行中 > 排队 > 待命", "Live cards · attention > working > queued > standby")}
          </span>
        </div>

        {filteredSwarm.length === 0 ? (
          <EmptyState
            icon={<SquareTerminal size={20} />}
            title={t("当前筛选下没有活跃智能体", "No active agents match this filter")}
            hint={t(
              "可以切换顶部状态/节点筛选，或点击上方节点守护卡片一键召唤终端。",
              "Adjust the status/node filter above or click any Node Guardian card to summon a terminal.",
            )}
            className="rounded-card border border-dashed border-surface-border bg-surface/40 py-10"
          />
        ) : density === "compact" ? (
          <div className="grid grid-cols-1 gap-1.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
            {filteredSwarm.map((item) => {
              const dot = bucketDotProps(item.bucket);
              return (
                <button
                  key={item.key}
                  type="button"
                  data-swarm-item={item.terminalAddress ?? item.sessionId ?? item.key}
                  data-agent-row-address={item.terminalAddress ?? undefined}
                  data-swarm-tile="compact"
                  onClick={() => {
                    if (item.terminalAddress) p.onSelectTerminal(item.terminalAddress);
                    else if (item.sessionId) p.onOpenAgent(item.sessionId);
                  }}
                  title={`${item.name} · @${item.node} · ${item.activity}`}
                  className={cx(
                    "group flex h-9 min-w-0 items-center gap-2 rounded-control border border-surface-border bg-surface px-2.5 text-left transition-colors",
                    "hover:border-info/50 hover:bg-surface-hover/80",
                    FOCUS_RING,
                  )}
                >
                  <PulseDot tone={dot.tone} animated={dot.animated} size="sm" />
                  <span className="max-w-[116px] shrink-0 truncate font-mono text-caption font-semibold text-foreground">
                    {item.name}
                  </span>
                  <Badge tone={ROLE_BADGE_TONE[item.role]} size="sm" className="shrink-0">
                    {item.roleLabel}
                  </Badge>
                  <span className="shrink-0 font-mono text-micro text-faint-foreground">@{item.node}</span>
                  <span className="min-w-0 flex-1 truncate text-micro text-muted-foreground">
                    {item.activity}
                  </span>
                  <span
                    className={cx(
                      "shrink-0 rounded px-1 py-px font-mono text-[10px]",
                      item.interactive
                        ? "bg-ok-tint text-success"
                        : "bg-surface-hover text-faint-foreground",
                    )}
                  >
                    {item.interactive ? "PTY" : t("观测", "Obs")}
                  </span>
                </button>
              );
            })}
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
            {filteredSwarm.map((item) => {
              const dot = bucketDotProps(item.bucket);
              return (
                <button
                  key={item.key}
                  type="button"
                  data-swarm-item={item.terminalAddress ?? item.sessionId ?? item.key}
                  data-agent-row-address={item.terminalAddress ?? undefined}
                  data-swarm-tile="card"
                  onClick={() => {
                    if (item.terminalAddress) p.onSelectTerminal(item.terminalAddress);
                    else if (item.sessionId) p.onOpenAgent(item.sessionId);
                  }}
                  className={cx(
                    "group flex min-w-0 flex-col gap-2 rounded-card border border-surface-border bg-surface p-3 text-left shadow-hairline transition-all",
                    "hover:border-info/50 hover:bg-surface-hover/60",
                    FOCUS_RING,
                  )}
                >
                  <div className="flex min-w-0 items-center gap-1.5">
                    <PulseDot tone={dot.tone} animated={dot.animated} />
                    <span
                      className="min-w-0 flex-1 truncate font-mono text-label font-semibold text-foreground"
                      title={item.fullId}
                    >
                      {item.name}
                    </span>
                    <Badge tone={ROLE_BADGE_TONE[item.role]} size="sm" className="shrink-0">
                      {item.roleLabel}
                    </Badge>
                    <span className="shrink-0 rounded bg-page-canvas px-1.5 py-0.5 font-mono text-micro text-muted-foreground ring-1 ring-inset ring-surface-border">
                      @{item.node}
                    </span>
                  </div>

                  <p
                    className={cx(
                      "min-w-0 truncate text-caption",
                      item.bucket === "attention" ? "font-medium text-warning" : "text-muted-foreground",
                    )}
                    title={item.activity}
                  >
                    {item.activity}
                  </p>

                  <div className="mt-auto flex items-center justify-between gap-2 pt-1 text-micro">
                    <div className="flex min-w-0 items-center gap-1.5">
                      <Badge
                        tone={item.interactive ? "success" : "neutral"}
                        size="sm"
                        className="shrink-0"
                      >
                        {item.interactive ? t("交互终端", "Interactive PTY") : t("仅观测", "Observe only")}
                      </Badge>
                      {item.terminalAddress && (
                        <span className="truncate font-mono text-faint-foreground">
                          {item.terminalAddress}
                        </span>
                      )}
                    </div>
                    {item.sinceMs !== null && (
                      <span className="tnum shrink-0 font-mono text-faint-foreground">
                        {relativeTime(item.sinceMs, locale)}
                      </span>
                    )}
                  </div>
                </button>
              );
            })}
          </div>
        )}
      </section>

      {/* Optional External Processes Section (OFF by default) */}
      {!isReadOnly && p.showExternal && (
        <section data-testid="swarm-external-section" aria-label={t("外部进程", "External processes")} className="space-y-2 border-t border-surface-border pt-3">
          <h2 className={cx("flex items-center gap-1.5 font-semibold tracking-wide", CAPS_LABEL)}>
            <Terminal size={12} aria-hidden="true" />
            <span>{t("外部进程 · External", "External Processes")}</span>
            <span className="tnum font-mono text-faint-foreground">({externalTerminals.length})</span>
          </h2>
          {externalTerminals.length === 0 ? (
            <p className="text-caption text-faint-foreground">{t("暂无外部终端进程", "No external terminals")}</p>
          ) : (
            <div className="grid grid-cols-1 gap-1.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
              {externalTerminals.map((term) => {
                const row = terminalSidebarRow(term, locale);
                return (
                  <button
                    key={term.address}
                    type="button"
                    data-agent-row-address={term.address}
                    onClick={() => p.onSelectTerminal(term.address)}
                    className={cx(
                      "flex h-9 min-w-0 items-center gap-2 rounded-control border border-surface-border bg-surface/70 px-2.5 text-left transition-colors hover:bg-surface-hover",
                      FOCUS_RING,
                    )}
                  >
                    <SquareTerminal size={12} className="shrink-0 text-faint-foreground" aria-hidden="true" />
                    <span className="min-w-0 flex-1 truncate font-mono text-caption font-medium text-foreground">
                      {row.title}
                    </span>
                    <span className="shrink-0 font-mono text-micro text-faint-foreground">
                      @{row.machine ?? "orb"}
                    </span>
                  </button>
                );
              })}
            </div>
          )}
        </section>
      )}

      {/* Optional Exited History Section (OFF by default) */}
      {p.showExited && (
        <section data-testid="swarm-exited-section" aria-label={t("历史已退出", "Exited history")} className="space-y-2 border-t border-surface-border pt-3">
          <h2 className={cx("flex items-center gap-1.5 font-semibold tracking-wide", CAPS_LABEL)}>
            <History size={12} aria-hidden="true" />
            <span>{t("历史已退出 · Exited", "Exited History")}</span>
            <span className="tnum font-mono text-faint-foreground">({exitedAgents.length + exitedTerminals.length})</span>
          </h2>
          <div className="grid grid-cols-1 gap-1.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
            {exitedAgents.map((entry) => (
              <button
                key={`exited-agent:${entry.agent.session_id}`}
                type="button"
                onClick={() =>
                  entry.terminal
                    ? p.onSelectTerminal(entry.terminal.address)
                    : p.onOpenAgent(entry.agent.session_id)
                }
                className={cx(
                  "flex h-9 min-w-0 items-center gap-2 rounded-control border border-surface-border/70 bg-surface/50 px-2.5 text-left opacity-80 transition-colors hover:opacity-100 hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <PulseDot tone="slate" size="sm" />
                <span className="min-w-0 flex-1 truncate font-mono text-caption text-muted-foreground">
                  {shortAgentId(entry.agent.agent_id || entry.agent.session_id)}
                </span>
                <span className="shrink-0 text-micro text-faint-foreground">{t("已退出", "Exited")}</span>
              </button>
            ))}
            {exitedTerminals.map((term) => (
              <button
                key={`exited-term:${term.address}`}
                type="button"
                data-agent-row-address={term.address}
                onClick={() => p.onSelectTerminal(term.address)}
                className={cx(
                  "flex h-9 min-w-0 items-center gap-2 rounded-control border border-surface-border/70 bg-surface/50 px-2.5 text-left opacity-80 transition-colors hover:opacity-100 hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <PulseDot tone="slate" size="sm" />
                <span className="min-w-0 flex-1 truncate font-mono text-caption text-muted-foreground">
                  {term.address}
                </span>
                <span className="shrink-0 text-micro text-faint-foreground">{t("已退出", "Exited")}</span>
              </button>
            ))}
          </div>
        </section>
      )}
    </div>
  );
}
