import { useCallback, useMemo, useRef, useState } from "react";
import {
  agentRoster,
  terminalsReadState,
  type FleetRead,
} from "../../agentRoster.ts";
import {
  reduceDiscovery,
  visibleAgentsForRole,
  type AgentDiscoveryState,
  type AgentsListResponse,
  type DiscoveredTerminal,
} from "../../agentRuntime.ts";
import {
  fetchGlobalAgents,
  postNodeGuardianEnsure,
} from "../../globalAgents";
import { getAuthEpoch } from "../../api";
import {
  useAuthReset,
  useMountedRef,
  useVisiblePoll,
} from "../../hooks/useCommon";
import type { Mission, Resident } from "../../missions.ts";
import type { SessionRole } from "../../token.ts";
import { useLocale } from "../ui";
import { DISCOVERY_POLL_MS, classifyAgentErrorText } from "./agentConsoleHelpers";
import type { LiveResidentSummary } from "./ProjectResidentsBand";
import {
  SwarmOverview,
  type SwarmDensityMode,
  type SwarmStatusFilter,
} from "./SwarmOverview";

interface AgentsConsoleViewProps {
  role: SessionRole;
  onSelectAddress: (address: string | null) => void;
  fleet: FleetRead;
  onOpenAgent: (sessionId: string) => void;
  initialAgents?: AgentsListResponse | null;
  residents?: readonly Resident[];
  missions?: readonly Mission[];
  liveResidents?: readonly LiveResidentSummary[];
  onOpenMission?: (missionId: number) => void;
}

export function AgentsConsoleView(p: AgentsConsoleViewProps) {
  const { role, onSelectAddress, fleet, onOpenAgent, initialAgents } = p;
  const { locale, t } = useLocale();
  const isReadOnly = role.kind === "viewer";
  const mountedRef = useMountedRef();

  const [discovery, setDiscovery] = useState<AgentDiscoveryState>(() =>
    initialAgents
      ? { kind: "ready", includeAll: false, agents: initialAgents.agents, refreshedAtMs: Date.now() }
      : { kind: "loading", includeAll: false },
  );
  const [refreshSeq, setRefreshSeq] = useState(0);
  const [statusFilter, setStatusFilter] = useState<SwarmStatusFilter>("all");
  const [nodeFilter, setNodeFilter] = useState<string>("all");
  const [densityMode, setDensityMode] = useState<SwarmDensityMode>("auto");
  const [query, setQuery] = useState("");
  const [showExternal, setShowExternal] = useState(false);
  const [showExited, setShowExited] = useState(false);
  const [summoningNode, setSummoningNode] = useState<string | null>(null);
  const [summonError, setSummonError] = useState<{ node: string; message: string } | null>(null);
  const summonInFlightRef = useRef<string | null>(null);

  useAuthReset(() => {
    setDiscovery({ kind: "loading", includeAll: false });
    setSummoningNode(null);
    setSummonError(null);
    summonInFlightRef.current = null;
  });

  useVisiblePoll(
    true,
    DISCOVERY_POLL_MS,
    async (signal) => {
      const res = await fetchGlobalAgents(showExited, signal);
      if (signal.aborted) return;
      if (res.ok) {
        setDiscovery((c) =>
          reduceDiscovery(c, {
            type: "fetch_succeeded",
            includeAll: showExited,
            agents: res.data.agents,
            nowMs: Date.now(),
          }),
        );
      } else {
        setDiscovery((c) =>
          reduceDiscovery(c, { type: "fetch_failed", includeAll: showExited, error: res.error }),
        );
      }
    },
    [showExited, refreshSeq],
  );

  const rawAgents = useMemo<readonly DiscoveredTerminal[]>(
    () =>
      discovery.kind === "ready"
        ? discovery.agents
        : discovery.kind === "error"
          ? (discovery.previous ?? [])
          : [],
    [discovery],
  );
  const visibleAgents = useMemo(
    () => visibleAgentsForRole(rawAgents, role),
    [rawAgents, role],
  );
  const roster = useMemo(
    () => agentRoster(fleet, visibleAgents, showExited, locale),
    [fleet, visibleAgents, showExited, locale],
  );
  const terminalsRead = useMemo(
    () => terminalsReadState(discovery, locale),
    [discovery, locale],
  );

  const handleSummonGuardian = useCallback(
    async (nodeName: string) => {
      if (isReadOnly || summonInFlightRef.current !== null) return;
      const reqAuthEpoch = getAuthEpoch();
      summonInFlightRef.current = nodeName;
      setSummoningNode(nodeName);
      setSummonError(null);
      try {
        const res = await postNodeGuardianEnsure(nodeName);
        if (!mountedRef.current || getAuthEpoch() !== reqAuthEpoch) return;
        if (!res.ok) {
          setSummonError({
            node: nodeName,
            message: res.error.message || classifyAgentErrorText(res.error, locale),
          });
          return;
        }
        const refreshCtrl = new AbortController();
        const refreshed = await fetchGlobalAgents(showExited, refreshCtrl.signal).catch(() => null);
        if (mountedRef.current && getAuthEpoch() === reqAuthEpoch && refreshed?.ok) {
          setDiscovery((c) =>
            reduceDiscovery(c, {
              type: "fetch_succeeded",
              includeAll: showExited,
              agents: refreshed.data.agents,
              nowMs: Date.now(),
            }),
          );
        }
        setRefreshSeq((s) => s + 1);
        onSelectAddress(res.data.address);
      } catch (err) {
        if (!mountedRef.current || getAuthEpoch() !== reqAuthEpoch) return;
        setSummonError({
          node: nodeName,
          message: err instanceof Error ? err.message : t("召唤请求未完成", "Summon request failed"),
        });
      } finally {
        if (summonInFlightRef.current === nodeName) summonInFlightRef.current = null;
        if (mountedRef.current) setSummoningNode((cur) => (cur === nodeName ? null : cur));
      }
    },
    [isReadOnly, locale, mountedRef, onSelectAddress, showExited, t],
  );

  return (
    <main className="min-h-0 flex-1 overflow-y-auto bg-page-canvas">
      <SwarmOverview
        locale={locale}
        isReadOnly={isReadOnly}
        nodes={fleet.nodes ?? null}
        roster={roster}
        rawAgents={visibleAgents}
        terminalsRead={terminalsRead}
        statusFilter={statusFilter}
        onStatusFilterChange={setStatusFilter}
        nodeFilter={nodeFilter}
        onNodeFilterChange={setNodeFilter}
        densityMode={densityMode}
        onDensityModeChange={setDensityMode}
        query={query}
        onQueryChange={setQuery}
        showExternal={showExternal}
        onShowExternalChange={setShowExternal}
        showExited={showExited}
        onShowExitedChange={setShowExited}
        summoningNode={summoningNode}
        summonError={summonError}
        onDismissSummonError={() => setSummonError(null)}
        onSummonGuardian={(nodeName) => void handleSummonGuardian(nodeName)}
        onSelectTerminal={(address) => onSelectAddress(address)}
        onOpenAgent={onOpenAgent}
        residents={p.residents}
        missions={p.missions}
        liveResidents={p.liveResidents}
        onOpenMission={p.onOpenMission}
      />
    </main>
  );
}
