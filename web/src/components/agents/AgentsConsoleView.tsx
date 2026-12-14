import { ArrowLeft, Lock, RefreshCw, ShieldAlert, SquareTerminal } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import * as RT from "../../agentRuntime.ts";
import {
  type ActionCapabilities,
  type ActionSubmissionState,
  type AgentDiscoveryState,
  type AgentEventsLoadState,
  type AgentHttpError,
  type AgentQueueItem,
  type AgentQueueLoadState,
  type AgentQueueMode,
  type AgentsListResponse,
  type BuildRefusal,
  type DiscoveredTerminal,
  type HeldQueueKey,
  type LatestSnapshot,
  type QueueKeyUse,
  type QueueMutationOp,
  type QueueMutationState,
  type QueueRequestIdentity,
  type ReorderDirection,
  type SerializedActionPorts,
  type SnapshotLoadState,
  type TuiAction,
  type TuiChoice,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import * as agentApi from "../../agentRuntimeApi";
import { terminalMachine } from "../../agentAttach.ts";
import {
  agentRoster,
  noTerminalPicked,
  terminalsReadState,
  type FleetRead,
} from "../../agentRoster.ts";
import { relativeTime } from "../../format";
import type { SessionRole } from "../../token.ts";
import { pageHidden } from "../../validated";
import {
  Button,
  Card,
  EmptyState,
  FOCUS_RING,
  LinkHealthBadge,
  PageHeader,
  chip,
  cx,
  tr,
  useLocale,
} from "../ui";
import {
  getServeToken,
  live,
  subscribeAuthEpoch,
  subscribeAuthSync,
  type AuthSessionInfo,
} from "../../api.ts";
import { preferredDraftStorage, readStoredText, writeStoredText } from "../../browserStorage.ts";
import { Badge } from "../ui/badge";
import * as composer from "../../composerErgonomics.ts";
import type {
  DraftScope,
  FollowUpRoute,
  FoldedPaste,
  PendingAgentEntry,
} from "../../composerErgonomics.ts";
import { useStableCallback } from "../../hooks/useStableCallback";
import { AgentComposerPanel } from "./AgentComposerPanel";
import * as consoleHelpers from "./agentConsoleHelpers";
import type { OriginFilter, TerminalInputMode } from "./agentConsoleHelpers";
import { AgentDiscoverySidebar } from "./AgentDiscoverySidebar";
import { AgentObservabilityCard, type ObservabilityTab } from "./AgentObservabilityCard";
import { AgentQueueList } from "./AgentQueueList";
import { AgentScreenPanel } from "./AgentScreenPanel";
import { loadXterm } from "./xtermLoader";

type BuiltAction = { ok: true; action: TuiAction } | BuildRefusal;

interface Draft {
  text: string;
  set(text: string): void;
  version(): number;
  release(version: number): boolean;
}

function useDraft(initial = ""): Draft {
  const [text, setText] = useState(initial);
  const versionRef = useRef(0);
  const set = useCallback((next: string) => {
    versionRef.current += 1;
    setText(next);
  }, []);
  const version = useCallback(() => versionRef.current, []);
  const release = useCallback(
    (submitted: number) => {
      if (versionRef.current !== submitted) return false;
      set("");
      return true;
    },
    [set],
  );
  return { text, set, version, release };
}

/** Shared visibility-aware polling loop with AbortController & single-flight guard. */
function useVisiblePoll(
  enabled: boolean,
  intervalMs: number,
  run: (signal: AbortSignal) => Promise<void>,
  deps: readonly unknown[],
): void {
  const runRef = useRef(run);
  runRef.current = run;
  useEffect(() => {
    if (!enabled) return;
    let cancelled = false,
      inFlight = false;
    let controller: AbortController | null = null;
    const tick = async () => {
      if (pageHidden(document) || inFlight) return;
      inFlight = true;
      controller = new AbortController();
      try {
        await runRef.current(controller.signal);
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") return;
      } finally {
        if (!cancelled) inFlight = false;
      }
    };
    const onVisibility = () => {
      if (!pageHidden(document)) void tick();
    };
    void tick();
    const timer = window.setInterval(() => void tick(), intervalMs);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [enabled, intervalMs, ...deps]);
}

const DESKTOP_VIEWPORT_QUERY = "(min-width: 768px)";

function useDesktopViewport(): boolean {
  const [isDesktop, setIsDesktop] = useState<boolean>(() =>
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia(DESKTOP_VIEWPORT_QUERY).matches
      : true,
  );
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const mql = window.matchMedia(DESKTOP_VIEWPORT_QUERY);
    setIsDesktop(mql.matches);
    const onChange = (e: MediaQueryListEvent) => setIsDesktop(e.matches);
    mql.addEventListener("change", onChange);
    return () => mql.removeEventListener("change", onChange);
  }, []);
  return isDesktop;
}

interface AgentsConsoleViewProps {
  role: SessionRole;
  selectedAddress: string | null;
  onSelectAddress: (address: string | null) => void;
  fleet?: FleetRead;
  onOpenAgent?: (sessionId: string) => void;
  initialAgents?: AgentsListResponse | null;
  authSession?: AuthSessionInfo | null;
}

const NO_AGENT_PAGE = () => undefined;
const NO_FLEET: FleetRead = { agents: null, error: null, checkedAt: null };
const LAST_PROJECT_PREFIX = "spawn.lastProject.v1:";

export function AgentsConsoleView({
  role,
  selectedAddress,
  onSelectAddress,
  fleet = NO_FLEET,
  onOpenAgent = NO_AGENT_PAGE,
  initialAgents = null,
  authSession = null,
}: AgentsConsoleViewProps) {
  const [includeAll, setIncludeAll] = useState(false);
  const [originFilter, setOriginFilter] = useState<OriginFilter>("all");
  const [machineFilter, setMachineFilter] = useState<string>("all");
  const [query, setQuery] = useState("");
  const [refreshSeq, setRefreshSeq] = useState(0);
  const [mobileDetailOpen, setMobileDetailOpen] = useState(() => selectedAddress !== null);
  const [serverReadOnlyRefused, setServerReadOnlyRefused] = useState(false);
  const isDesktopViewport = useDesktopViewport();
  const [attachLive, setAttachLive] = useState(false);
  const [inputMode, setInputMode] = useState<TerminalInputMode>({ kind: "fallback" });
  const observeVisible = isDesktopViewport || (mobileDetailOpen && selectedAddress !== null);

  const isReadOnly = role.kind === "viewer" || serverReadOnlyRefused;
  const { locale } = useLocale();

  const [discovery, setDiscovery] = useState<AgentDiscoveryState>(() =>
    initialAgents
      ? {
          kind: "ready",
          includeAll,
          agents: RT.visibleAgentsForRole(initialAgents.agents, role),
          refreshedAtMs: Date.now(),
        }
      : { kind: "loading", includeAll },
  );
  const [snapshotState, setSnapshotState] = useState<SnapshotLoadState>(() =>
    selectedAddress
      ? { kind: "loading", address: selectedAddress, previous: null }
      : { kind: "idle" },
  );
  const [eventsState, setEventsState] = useState<AgentEventsLoadState>(() =>
    selectedAddress
      ? { kind: "loading", address: selectedAddress, previous: null }
      : { kind: "idle" },
  );
  const [queueIncludeClosed, setQueueIncludeClosed] = useState(false);
  const [queueState, setQueueState] = useState<AgentQueueLoadState>(() =>
    selectedAddress
      ? { kind: "loading", address: selectedAddress, includeClosed: false, previous: null }
      : { kind: "idle" },
  );
  const [queueMutationState, setQueueMutationState] = useState<QueueMutationState>({
    kind: "idle",
  });
  const [observabilityTab, setObservabilityTab] = useState<ObservabilityTab>("events");
  const [observabilityExpanded, setObservabilityExpanded] = useState<boolean | null>(null);
  const [actionState, setActionState] = useState<ActionSubmissionState>({ kind: "idle" });
  const [staleGuardAddress, setStaleGuardAddress] = useState<string | null>(null);

  const [authVersion, setAuthVersion] = useState(0);
  useEffect(() => {
    const bump = () => setAuthVersion((n) => n + 1);
    const u1 = subscribeAuthEpoch(bump),
      u2 = subscribeAuthSync(bump);
    return () => {
      u1();
      u2();
    };
  }, []);
  const [storageUnavailable, setStorageUnavailable] = useState(
    () => preferredDraftStorage() === null,
  );
  const [heldQueueKey, setHeldQueueKey] = useState<HeldQueueKey>(RT.freshQueueKey);
  const heldQueueKeyRef = useRef(heldQueueKey);
  heldQueueKeyRef.current = heldQueueKey;
  const queueKeyUsesRef = useRef(new Map<string, QueueKeyUse>());
  const textDraft = useDraft();
  const textDraftRef = useRef(textDraft.text);
  textDraftRef.current = textDraft.text;
  const [composerFolds, setComposerFolds] = useState<FoldedPaste[]>([]);
  const composerFoldsRef = useRef(composerFolds);
  composerFoldsRef.current = composerFolds;
  const [pendingSubmissions, setPendingSubmissions] = useState<PendingAgentEntry[]>([]);
  const pendingSubmissionsRef = useRef(pendingSubmissions);
  pendingSubmissionsRef.current = pendingSubmissions;
  const activeScopeRef = useRef<DraftScope | null>(null);
  const lastIdentityRef = useRef<string | null>(null);
  const memoryDraftsRef = useRef(new Map<string, ReturnType<typeof composer.parseScopedDraft>>());
  const memoryPendingRef = useRef(new Map<string, PendingAgentEntry[]>());
  const lastLocalEditAtRef = useRef(0);
  const flushingPendingRef = useRef(false);
  const flushPendingAgainRef = useRef(false);

  const [queueOpen, setQueueOpen] = useState<boolean | null>(null);
  const [editingItemId, setEditingItemId] = useState<number | null>(null);
  const editDraft = useDraft();
  const setEditDraft = editDraft.set;
  const [requeueConfirmItemId, setRequeueConfirmItemId] = useState<number | null>(null);
  const [queueNowMs, setQueueNowMs] = useState(() => Date.now());

  const eventsCursorRef = useRef<{ address: string | null; key: string | null }>({
    address: selectedAddress,
    key: null,
  });
  const selectedRef = useRef<string | null>(selectedAddress);
  selectedRef.current = selectedAddress;
  const mountedRef = useRef(false);
  useLayoutEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const latestSnapshotRef = useRef<LatestSnapshot | null>(null);
  const snapshotFetchSeqRef = useRef(0);
  const answeredSeqRef = useRef(new Map<string, number>());
  const markAnswered = useCallback((address: string) => {
    answeredSeqRef.current.set(address, snapshotFetchSeqRef.current);
  }, []);
  const guardIsStale = useCallback((address: string): boolean => {
    const held = latestSnapshotRef.current;
    return (
      held !== null &&
      held.address === address &&
      RT.snapshotPredatesAction(held, answeredSeqRef.current.get(address) ?? 0)
    );
  }, []);
  const showStaleGuard = useCallback(
    (address: string) => {
      if (guardIsStale(address)) setStaleGuardAddress(address);
    },
    [guardIsStale],
  );

  const selectionEpochRef = useRef(0);
  useLayoutEffect(
    () => () => {
      selectionEpochRef.current += 1;
      latestSnapshotRef.current = null;
    },
    [selectedAddress],
  );

  useEffect(() => {
    if (role.kind === "viewer") setOriginFilter((c) => (c === "external" ? "all" : c));
    else setServerReadOnlyRefused(false);
  }, [role]);

  const queueIncludeClosedRef = useRef(queueIncludeClosed);
  queueIncludeClosedRef.current = queueIncludeClosed;

  useEffect(() => {
    setActionState((c) =>
      c.kind === "idle" || ("address" in c && c.address === selectedAddress) ? c : { kind: "idle" },
    );
    setQueueMutationState((c) =>
      c.kind === "idle" || ("address" in c && c.address === selectedAddress) ? c : { kind: "idle" },
    );
    setStaleGuardAddress((c) => (c === selectedAddress ? c : null));
    setRequeueConfirmItemId(null);
    setEditingItemId(null);
    setEditDraft("");
    setQueueOpen(null);
    setObservabilityExpanded(null);
    if (selectedAddress === null) {
      setMobileDetailOpen(false);
      setSnapshotState({ kind: "idle" });
      setEventsState({ kind: "idle" });
      setQueueState({ kind: "idle" });
      eventsCursorRef.current = { address: null, key: null };
    } else {
      if (eventsCursorRef.current.address !== selectedAddress)
        eventsCursorRef.current = { address: selectedAddress, key: null };
      setSnapshotState((c) => RT.reduceSnapshot(c, { type: "selected", address: selectedAddress }));
      setEventsState((c) =>
        RT.reduceAgentEvents(c, { type: "selected", address: selectedAddress }),
      );
      setQueueState((c) =>
        RT.reduceAgentQueue(c, {
          type: "selected",
          address: selectedAddress,
          includeClosed: queueIncludeClosedRef.current,
        }),
      );
    }
  }, [selectedAddress, setEditDraft]);

  useEffect(() => {
    if (selectedAddress !== null) {
      setQueueState((c) =>
        RT.reduceAgentQueue(c, {
          type: "selected",
          address: selectedAddress,
          includeClosed: queueIncludeClosed,
        }),
      );
    }
  }, [selectedAddress, queueIncludeClosed]);

  useEffect(() => {
    if (requeueConfirmItemId === null) return;
    const timer = window.setTimeout(() => setRequeueConfirmItemId(null), 6_000);
    return () => window.clearTimeout(timer);
  }, [requeueConfirmItemId]);

  useEffect(() => {
    if (
      typeof window !== "undefined" &&
      typeof WebSocket !== "undefined" &&
      typeof ResizeObserver !== "undefined"
    ) {
      void loadXterm().catch(() => undefined);
    }
  }, []);

  useEffect(() => {
    setDiscovery((c) => RT.reduceDiscovery(c, { type: "fetch_started", includeAll }));
  }, [includeAll, refreshSeq, role]);

  useVisiblePoll(
    true,
    consoleHelpers.DISCOVERY_POLL_MS,
    async (signal) => {
      const res = await agentApi.fetchGlobalAgents(includeAll, signal);
      if (signal.aborted) return;
      setDiscovery((c) =>
        res.ok
          ? RT.reduceDiscovery(c, {
              type: "fetch_succeeded",
              includeAll,
              agents: RT.visibleAgentsForRole(res.data.agents, role),
              nowMs: Date.now(),
            })
          : RT.reduceDiscovery(c, { type: "fetch_failed", includeAll, error: res.error }),
      );
    },
    [includeAll, refreshSeq, role],
  );

  const rawAgents = useMemo<DiscoveredTerminal[]>(
    () =>
      discovery.kind === "ready"
        ? discovery.agents
        : discovery.kind === "error" && discovery.previous
          ? discovery.previous
          : [],
    [discovery],
  );
  const { agents: fleetAgents, error: fleetError, checkedAt: fleetCheckedAt } = fleet;
  const roster = useMemo(
    () =>
      agentRoster(
        { agents: fleetAgents, error: fleetError, checkedAt: fleetCheckedAt },
        RT.visibleAgentsForRole(rawAgents, role),
        includeAll,
        locale,
        query,
      ),
    [fleetAgents, fleetError, fleetCheckedAt, rawAgents, role, includeAll, locale, query],
  );
  const terminalsRead = terminalsReadState(discovery, locale);
  const unpicked = noTerminalPicked(rawAgents.length > 0, locale);

  const availableMachines = useMemo(() => {
    const counts = new Map<string, number>();
    for (const a of RT.visibleAgentsForRole(rawAgents, role)) {
      const k = terminalMachine(a.address) ?? "local";
      counts.set(k, (counts.get(k) ?? 0) + 1);
    }
    return Array.from(counts.entries()).map(([key, count]) => ({
      key,
      label: key === "local" ? tr(locale, "本地", "Local") : key,
      count,
    }));
  }, [rawAgents, role, locale]);

  const activeMachineFilter =
    machineFilter === "all" || availableMachines.some((m) => m.key === machineFilter)
      ? machineFilter
      : "all";

  const visibleAgents = useMemo(
    () =>
      roster.terminals.filter((a) => {
        if (originFilter === "spawn_managed" && a.origin.kind !== "spawn_managed") return false;
        if (originFilter === "external" && a.origin.kind !== "external") return false;
        if (
          activeMachineFilter !== "all" &&
          (terminalMachine(a.address) ?? "local") !== activeMachineFilter
        )
          return false;
        return consoleHelpers.matchesSearch(a, query);
      }),
    [roster, originFilter, activeMachineFilter, query],
  );

  useEffect(() => {
    if (discovery.kind === "ready" && selectedAddress === null && discovery.agents.length > 0) {
      onSelectAddress(
        (consoleHelpers.preferredDefaultTerminal(discovery.agents) ?? discovery.agents[0]).address,
      );
    }
  }, [discovery, selectedAddress, onSelectAddress]);

  const refreshSnapshotOnce = useCallback(
    async (address: string, bypassEtag: boolean, signal: AbortSignal) => {
      const seq = ++snapshotFetchSeqRef.current,
        epoch = selectionEpochRef.current;
      const res = await agentApi.fetchGlobalAgentSnapshot(address, signal, bypassEtag);
      if (
        signal.aborted ||
        selectionEpochRef.current !== epoch ||
        selectedRef.current !== address ||
        RT.isStaleSnapshotFetch(latestSnapshotRef.current, address, seq)
      ) {
        return res;
      }
      if (res.ok) {
        latestSnapshotRef.current = { address, snapshot: res.data, seq };
        if (!guardIsStale(address)) setStaleGuardAddress((c) => (c === address ? null : c));
        setSnapshotState((c) =>
          RT.reduceSnapshot(c, {
            type: "fetch_succeeded",
            address,
            snapshot: res.data,
            nowMs: Date.now(),
          }),
        );
        setActionState((c) =>
          RT.reduceAction(c, {
            type: "conflict_snapshot_refreshed",
            address,
            freshGuard: res.data.guard,
          }),
        );
      } else {
        setSnapshotState((c) =>
          RT.reduceSnapshot(c, { type: "fetch_failed", address, error: res.error }),
        );
        setActionState((c) =>
          RT.reduceAction(c, { type: "conflict_snapshot_refresh_failed", address }),
        );
        showStaleGuard(address);
      }
      return res;
    },
    [guardIsStale, showStaleGuard],
  );

  const refreshEventsOnce = useCallback(
    async (address: string, forceFull: boolean, signal: AbortSignal) => {
      const requestedAfterKey =
        forceFull || eventsCursorRef.current.address !== address
          ? null
          : eventsCursorRef.current.key;
      const epoch = selectionEpochRef.current;
      const res = await agentApi.fetchGlobalAgentEvents(address, {
        limit: RT.DEFAULT_AGENT_EVENTS_LIMIT,
        afterKey: requestedAfterKey,
        bypassEtag: forceFull,
        signal,
      });
      if (signal.aborted || selectionEpochRef.current !== epoch || selectedRef.current !== address)
        return res;
      if (res.ok) {
        eventsCursorRef.current = {
          address,
          key:
            res.data.latest_key ??
            (res.data.cursor_reset || requestedAfterKey === null ? null : requestedAfterKey),
        };
        setEventsState((c) =>
          RT.reduceAgentEvents(c, {
            type: "fetch_succeeded",
            address,
            requestedAfterKey,
            report: res.data,
            nowMs: Date.now(),
          }),
        );
      } else {
        setEventsState((c) =>
          RT.reduceAgentEvents(c, { type: "fetch_failed", address, error: res.error }),
        );
      }
      return res;
    },
    [],
  );

  const refreshQueueOnce = useCallback(
    async (address: string, includeClosed: boolean, bypassEtag: boolean, signal: AbortSignal) => {
      const epoch = selectionEpochRef.current;
      const res = await agentApi.fetchGlobalAgentQueue(address, {
        all: includeClosed,
        limit: RT.DEFAULT_QUEUE_LIST_LIMIT,
        bypassEtag,
        signal,
      });
      if (signal.aborted || selectionEpochRef.current !== epoch || selectedRef.current !== address)
        return res;
      if (res.ok) {
        setQueueNowMs(Date.now());
        setQueueState((c) =>
          RT.reduceAgentQueue(c, {
            type: "fetch_succeeded",
            address,
            includeClosed,
            list: res.data,
            nowMs: Date.now(),
          }),
        );
      } else {
        setQueueState((c) =>
          RT.reduceAgentQueue(c, {
            type: "fetch_failed",
            address,
            includeClosed,
            error: res.error,
          }),
        );
      }
      return res;
    },
    [],
  );

  useVisiblePoll(
    Boolean(selectedAddress),
    attachLive && observeVisible
      ? consoleHelpers.SNAPSHOT_POLL_LIVE_MS
      : consoleHelpers.SNAPSHOT_POLL_MS,
    async (signal) => {
      if (selectedAddress) await refreshSnapshotOnce(selectedAddress, false, signal);
    },
    [selectedAddress, refreshSeq, refreshSnapshotOnce],
  );

  const handleAttachTerminalExited = useStableCallback(() => {
    if (selectedAddress)
      void refreshSnapshotOnce(selectedAddress, true, new AbortController().signal).catch(
        () => undefined,
      );
  });

  const eventsFirstPollRef = useRef(true);
  useEffect(() => {
    eventsFirstPollRef.current = true;
  }, [selectedAddress, refreshSeq]);
  useVisiblePoll(
    Boolean(selectedAddress),
    consoleHelpers.EVENTS_POLL_MS,
    async (signal) => {
      if (!selectedAddress) return;
      await refreshEventsOnce(selectedAddress, eventsFirstPollRef.current, signal);
      if (!signal.aborted) eventsFirstPollRef.current = false;
    },
    [selectedAddress, refreshSeq, refreshEventsOnce],
  );

  const scopedSnapshotState: SnapshotLoadState = useMemo(() => {
    if (selectedAddress === null) return { kind: "idle" };
    return snapshotState.kind !== "idle" && snapshotState.address === selectedAddress
      ? snapshotState
      : { kind: "loading", address: selectedAddress, previous: null };
  }, [snapshotState, selectedAddress]);

  const agentScreenPanelRendered =
    selectedAddress !== null &&
    scopedSnapshotState.kind !== "forbidden_external" &&
    scopedSnapshotState.kind !== "unauthorized" &&
    scopedSnapshotState.kind !== "not_found";
  const prevPanelRenderedRef = useRef(agentScreenPanelRendered);
  useEffect(() => {
    if (prevPanelRenderedRef.current && !agentScreenPanelRendered) setAttachLive(false);
    prevPanelRenderedRef.current = agentScreenPanelRendered;
  }, [agentScreenPanelRendered]);

  const scopedQueueState: AgentQueueLoadState = useMemo(() => {
    if (selectedAddress === null) return { kind: "idle" };
    return queueState.kind !== "idle" && queueState.address === selectedAddress
      ? queueState
      : {
          kind: "loading",
          address: selectedAddress,
          includeClosed: queueIncludeClosed,
          previous: null,
        };
  }, [queueState, selectedAddress, queueIncludeClosed]);

  const eventsData = useMemo(
    () => RT.eventsDataFromState(eventsState, selectedAddress),
    [eventsState, selectedAddress],
  );
  const queueData = useMemo(
    () => RT.queueListFromState(queueState, selectedAddress),
    [queueState, selectedAddress],
  );
  const hasActiveDelivering = Boolean(
    queueData?.items.some((i) => i.status === "delivering" && i.claimed_at_ms !== null),
  );
  useEffect(() => {
    if (!hasActiveDelivering) return;
    setQueueNowMs(Date.now());
    const timer = window.setInterval(() => setQueueNowMs(Date.now()), 1_000);
    return () => window.clearInterval(timer);
  }, [hasActiveDelivering]);

  const visibleActionState: ActionSubmissionState =
    actionState.kind === "idle" ||
    (selectedAddress !== null && actionState.address === selectedAddress)
      ? actionState
      : { kind: "idle" };
  const visibleQueueMutationState: QueueMutationState =
    queueMutationState.kind === "idle" ||
    (selectedAddress !== null && queueMutationState.address === selectedAddress)
      ? queueMutationState
      : { kind: "idle" };
  const queueSubmitting = queueMutationState.kind === "submitting";

  const activeSnapshot: TuiSnapshot | null = RT.snapshotFromState(snapshotState, selectedAddress);
  const parsedStyledLines = useMemo(
    () =>
      activeSnapshot?.fidelity.fidelity === "styled_vt"
        ? activeSnapshot.fidelity.styled_lines.map(RT.parseStyledLine)
        : null,
    [activeSnapshot],
  );
  const selectedSummary = useMemo(
    () => rawAgents.find((a) => a.address === selectedAddress) ?? null,
    [rawAgents, selectedAddress],
  );
  const selectedObserveOnly = consoleHelpers.isObserveOnlyTerminal(selectedSummary);
  const selectedCarrierLabel = consoleHelpers.terminalCarrierLabel(selectedSummary, locale);
  const composerReadOnly = isReadOnly || selectedObserveOnly;

  const activeToken = getServeToken();
  const identityScope = useMemo(
    () => composer.draftIdentityScope(activeToken, role.kind, authSession),
    [activeToken, role.kind, authSession, authVersion],
  );
  const expectedPrincipal = useMemo(
    () => composer.expectedPrincipalTag(authSession),
    [authSession],
  );
  const pageOrigin =
    typeof window !== "undefined" && window.location?.origin ? window.location.origin : "local";
  const resolvedProject = useMemo(() => {
    if (!selectedAddress) return null;
    const direct = composer.terminalProjectScope(selectedSummary, pageOrigin);
    if (direct !== null) return direct;
    if (discovery.kind === "loading") return null;
    return (
      readStoredText(
        preferredDraftStorage(),
        `${LAST_PROJECT_PREFIX}${identityScope}:${composer.scopeHash(selectedAddress)}`,
      )?.trim() || pageOrigin
    );
  }, [selectedAddress, selectedSummary, pageOrigin, discovery.kind, identityScope]);

  const draftScope: DraftScope | null = useMemo(
    () =>
      selectedAddress && resolvedProject
        ? { identity: identityScope, project: resolvedProject, session: selectedAddress }
        : null,
    [selectedAddress, resolvedProject, identityScope],
  );
  const draftScopeKey = draftScope ? composer.draftStorageKey(draftScope) : null;
  const stashStorageKey = useMemo(
    () => composer.promptStashStorageKey(identityScope, resolvedProject ?? pageOrigin),
    [identityScope, resolvedProject, pageOrigin],
  );
  const currentOwnerSession =
    selectedSummary?.origin.kind === "spawn_managed" ? selectedSummary.origin.owner_session : null;

  useEffect(() => {
    if (!selectedAddress || !selectedSummary || !resolvedProject || isReadOnly) return;
    const store = preferredDraftStorage();
    if (store)
      writeStoredText(
        store,
        `${LAST_PROJECT_PREFIX}${identityScope}:${composer.scopeHash(selectedAddress)}`,
        resolvedProject,
      );
  }, [selectedAddress, selectedSummary, resolvedProject, identityScope, isReadOnly]);

  const persistScopedDraftNow = useCallback(
    (scope: DraftScope | null, text: string, folds: readonly FoldedPaste[], key: HeldQueueKey) => {
      if (!scope) return;
      const scopeKey = composer.draftStorageKey(scope),
        store = preferredDraftStorage();
      if (!text && folds.length === 0) {
        memoryDraftsRef.current.delete(scopeKey);
        if (!store || !composer.writeScopedDraft(store, scope, null)) setStorageUnavailable(true);
        return;
      }
      const blocks = composer.draftBlocks(text, folds);
      const use = queueKeyUsesRef.current.get(key.key);
      const sentMode =
        use?.kind === "sent" &&
        RT.queueKeyServes(use, {
          address: scope.session,
          mode: use.request.mode,
          text: composer.serializeBlocks(blocks),
        })
          ? use.request.mode
          : undefined;
      const record = {
        version: 2 as const,
        id: use && !sentMode ? RT.freshQueueKey().key : key.key,
        identity: scope.identity,
        project: scope.project,
        session: scope.session,
        ...(sentMode ? { sentMode } : {}),
        blocks,
        updatedAtMs: Date.now(),
      };
      memoryDraftsRef.current.set(scopeKey, record);
      setStorageUnavailable(!store || !composer.writeScopedDraft(store, scope, record));
    },
    [],
  );

  const readPendingForScope = useCallback((scope: DraftScope): PendingAgentEntry[] => {
    const store = preferredDraftStorage(),
      outboxKey = composer.agentOutboxStorageKey(scope);
    if (!store) return memoryPendingRef.current.get(outboxKey) ?? [];
    const stored = composer.readPendingAgentEntries(store, scope);
    if (stored.length > 0) return stored;
    return readStoredText(store, outboxKey) === null
      ? (memoryPendingRef.current.get(outboxKey) ?? [])
      : [];
  }, []);

  const savePendingForScope = useCallback((scope: DraftScope | null, next: PendingAgentEntry[]) => {
    if (!scope) {
      pendingSubmissionsRef.current = next;
      setPendingSubmissions(next);
      return;
    }
    const sameScope = next.filter(
      (e) =>
        e.identity === scope.identity && e.project === scope.project && e.session === scope.session,
    );
    const outboxKey = composer.agentOutboxStorageKey(scope);
    if (sameScope.length === 0) memoryPendingRef.current.delete(outboxKey);
    else memoryPendingRef.current.set(outboxKey, sameScope);
    const store = preferredDraftStorage();
    if (!store) {
      if (sameScope.length > 0) setStorageUnavailable(true);
    } else if (!composer.writePendingAgentEntries(store, scope, sameScope))
      setStorageUnavailable(true);
    const active = activeScopeRef.current;
    if (active && composer.draftStorageKey(active) === composer.draftStorageKey(scope)) {
      pendingSubmissionsRef.current = sameScope;
      setPendingSubmissions(sameScope);
    }
  }, []);

  const updatePendingEntryInScope = useCallback(
    (
      scope: DraftScope,
      key: string,
      transform: (entry: PendingAgentEntry) => PendingAgentEntry | null,
    ) => {
      const updated = readPendingForScope(scope).flatMap((item) => {
        if (item.key !== key) return [item];
        const next = transform(item);
        return next ? [next] : [];
      });
      savePendingForScope(scope, updated);
    },
    [readPendingForScope, savePendingForScope],
  );

  const handleTextDraftChange = useCallback(
    (next: string) => {
      lastLocalEditAtRef.current = Date.now();
      textDraft.set(next);
      textDraftRef.current = next;
      persistScopedDraftNow(
        activeScopeRef.current,
        next,
        composerFoldsRef.current,
        heldQueueKeyRef.current,
      );
    },
    [textDraft.set, persistScopedDraftNow],
  );

  const handleFoldsChange = useCallback(
    (next: FoldedPaste[]) => {
      lastLocalEditAtRef.current = Date.now();
      setComposerFolds(next);
      composerFoldsRef.current = next;
      persistScopedDraftNow(
        activeScopeRef.current,
        textDraftRef.current,
        next,
        heldQueueKeyRef.current,
      );
    },
    [persistScopedDraftNow],
  );

  const applyDraftState = useCallback(
    (text: string, folds: FoldedPaste[], key: HeldQueueKey) => {
      heldQueueKeyRef.current = key;
      setHeldQueueKey(key);
      textDraft.set(text);
      textDraftRef.current = text;
      setComposerFolds(folds);
      composerFoldsRef.current = folds;
    },
    [textDraft.set],
  );

  const restoreRecordIntoComposer = useCallback(
    (saved: ReturnType<typeof composer.parseScopedDraft>, scope: DraftScope) => {
      if (!saved) {
        applyDraftState("", [], RT.freshQueueKey());
        return;
      }
      const { text, folds } = composer.splitBlocks(saved.blocks);
      const knownUse = queueKeyUsesRef.current.get(saved.id);
      if (knownUse?.kind === "taken") {
        applyDraftState(text, folds, RT.freshQueueKey());
        return;
      }
      if (saved.sentMode && !knownUse) {
        queueKeyUsesRef.current.set(saved.id, {
          kind: "sent",
          request: {
            address: scope.session,
            mode: saved.sentMode,
            text: composer.serializeBlocks(saved.blocks),
          },
        });
      }
      applyDraftState(text, folds, { origin: "auto", key: saved.id });
    },
    [applyDraftState],
  );

  useEffect(() => {
    const prevScope = activeScopeRef.current;
    const identityChanged =
      lastIdentityRef.current !== null && lastIdentityRef.current !== identityScope;
    lastIdentityRef.current = identityScope;
    if (identityChanged) {
      queueKeyUsesRef.current = new Map();
      memoryDraftsRef.current.clear();
      memoryPendingRef.current.clear();
    }
    if (composerReadOnly) {
      activeScopeRef.current = draftScope;
      applyDraftState("", [], RT.freshQueueKey());
      const sameDowngrade =
        prevScope !== null &&
        selectedAddress !== null &&
        prevScope.session === selectedAddress &&
        (serverReadOnlyRefused || role.kind === "viewer");
      const nextPending =
        sameDowngrade && pendingSubmissionsRef.current.length > 0
          ? pendingSubmissionsRef.current.map((e) =>
              e.state.kind === "pending"
                ? {
                    ...e,
                    state: {
                      kind: "blocked_auth" as const,
                      reason: tr(
                        locale,
                        "当前会话已切换为只读，已阻止自动发送；可复制原文。",
                        "Session switched to read-only — auto-send blocked; copy original text.",
                      ),
                    },
                  }
                : e,
            )
          : [];
      pendingSubmissionsRef.current = nextPending;
      setPendingSubmissions(nextPending);
      return;
    }
    if (!draftScope) return;
    if (
      prevScope === null &&
      lastLocalEditAtRef.current > 0 &&
      (textDraftRef.current.length > 0 || composerFoldsRef.current.length > 0)
    ) {
      activeScopeRef.current = draftScope;
      persistScopedDraftNow(
        draftScope,
        textDraftRef.current,
        composerFoldsRef.current,
        heldQueueKeyRef.current,
      );
      return;
    }
    activeScopeRef.current = draftScope;
    const store = preferredDraftStorage();
    setStorageUnavailable(store === null);
    restoreRecordIntoComposer(
      composer.readScopedDraft(store, draftScope) ??
        memoryDraftsRef.current.get(composer.draftStorageKey(draftScope)) ??
        null,
      draftScope,
    );
    const restoredPending = readPendingForScope(draftScope);
    pendingSubmissionsRef.current = restoredPending;
    setPendingSubmissions(restoredPending);
  }, [draftScopeKey, composerReadOnly]);

  useEffect(() => {
    if (!draftScope || composerReadOnly || typeof window === "undefined") return;
    const dKey = composer.draftStorageKey(draftScope),
      oKey = composer.agentOutboxStorageKey(draftScope);
    const onStorage = (event: StorageEvent) => {
      if (event.key === dKey) {
        const incoming = composer.parseScopedDraft(event.newValue, draftScope);
        if (!incoming) {
          queueKeyUsesRef.current = new Map();
          applyDraftState("", [], RT.freshQueueKey());
          return;
        }
        if (incoming.updatedAtMs > lastLocalEditAtRef.current)
          restoreRecordIntoComposer(incoming, draftScope);
      } else if (event.key === oKey) {
        const incoming = composer.parsePendingAgentEntries(event.newValue, draftScope);
        pendingSubmissionsRef.current = incoming;
        setPendingSubmissions(incoming);
      }
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [draftScope, composerReadOnly, applyDraftState, restoreRecordIntoComposer]);

  useEffect(() => {
    if (!selectedAddress || selectedObserveOnly) setQueueState({ kind: "idle" });
  }, [selectedAddress, selectedObserveOnly]);

  useVisiblePoll(
    Boolean(selectedAddress) && !selectedObserveOnly,
    consoleHelpers.QUEUE_POLL_MS,
    async (signal) => {
      if (selectedAddress)
        await refreshQueueOnce(selectedAddress, queueIncludeClosed, false, signal);
    },
    [selectedAddress, selectedObserveOnly, queueIncludeClosed, refreshSeq, refreshQueueOnce],
  );

  const capabilities = useMemo(() => {
    const evaluated = RT.evaluateActionCapabilities(
      role,
      serverReadOnlyRefused,
      snapshotState,
      selectedAddress,
    );
    return staleGuardAddress !== null && staleGuardAddress === selectedAddress
      ? RT.withStaleGuard(evaluated)
      : evaluated;
  }, [role, serverReadOnlyRefused, snapshotState, selectedAddress, staleGuardAddress]);

  const [composerWaiting, setComposerWaiting] = useState(false);
  const actionSubmitting = actionState.kind === "submitting" || composerWaiting;
  const liveContextRef = useRef({ role, serverReadOnlyRefused, locale });
  liveContextRef.current = { role, serverReadOnlyRefused, locale };
  const [serialized] = useState(RT.createActionChain);

  const postAction = useCallback(
    async (targetAddress: string, action: TuiAction): Promise<boolean> => {
      const settleUnshown = (next: ActionSubmissionState) =>
        setActionState((c) => (c.kind === "submitting" && c.address === targetAddress ? next : c));
      setActionState({ kind: "submitting", address: targetAddress, action });
      const epoch = selectionEpochRef.current;
      let res: Awaited<ReturnType<typeof agentApi.postGlobalAgentAction>>;
      try {
        res = await agentApi.postGlobalAgentAction(targetAddress, action);
      } catch (cause) {
        settleUnshown({
          kind: "failed",
          address: targetAddress,
          message: `${tr(liveContextRef.current.locale, "请求未完成", "The request did not complete")}: ${cause instanceof Error && cause.message ? cause.message : String(cause)}`,
        });
        throw cause;
      }
      markAnswered(targetAddress);
      if (selectionEpochRef.current !== epoch) {
        settleUnshown({ kind: "idle" });
        return res.ok;
      }
      if (res.ok) {
        setActionState({
          kind: "succeeded",
          address: targetAddress,
          action,
          outcome: res.data,
          completedAtMs: Date.now(),
        });
        return true;
      }
      if (res.error.kind === "forbidden_readonly") setServerReadOnlyRefused(true);
      setActionState((c) =>
        RT.reduceAction(c, {
          type: "submit_failed",
          address: targetAddress,
          action,
          error: res.error,
        }),
      );
      return false;
    },
    [markAnswered],
  );

  const refreshAfterAction = useCallback(
    async (targetAddress: string): Promise<boolean> => {
      if (selectedRef.current !== targetAddress) return false;
      const epoch = selectionEpochRef.current,
        ctrl = new AbortController();
      void refreshEventsOnce(targetAddress, false, ctrl.signal).catch(() => undefined);
      try {
        return (await refreshSnapshotOnce(targetAddress, true, ctrl.signal)).ok;
      } catch {
        if (selectionEpochRef.current !== epoch) return false;
        setActionState((c) =>
          RT.reduceAction(c, { type: "conflict_snapshot_refresh_failed", address: targetAddress }),
        );
        showStaleGuard(targetAddress);
        return false;
      }
    },
    [refreshSnapshotOnce, refreshEventsOnce, showStaleGuard],
  );

  const actionPorts: SerializedActionPorts = useMemo(
    () => ({ serialized, post: postAction, refresh: refreshAfterAction }),
    [serialized, postAction, refreshAfterAction],
  );

  const capabilitiesNow = useCallback(
    (address: string): ActionCapabilities =>
      RT.capabilitiesOfLatestSnapshot(
        liveContextRef.current.role,
        liveContextRef.current.serverReadOnlyRefused,
        latestSnapshotRef.current,
        address,
        answeredSeqRef.current.get(address) ?? 0,
      ),
    [],
  );

  const dispatchAction = useCallback(
    (
      targetAddress: string,
      build: (caps: ActionCapabilities) => BuiltAction,
      taken?: () => void,
    ): Promise<boolean> => {
      const clickedInEpoch = selectionEpochRef.current;
      setComposerWaiting(true);
      return RT.dispatchSerializedAction(
        actionPorts,
        targetAddress,
        () => {
          setComposerWaiting(false);
          if (
            !mountedRef.current ||
            selectionEpochRef.current !== clickedInEpoch ||
            selectedRef.current !== targetAddress
          )
            return null;
          const built = build(capabilitiesNow(targetAddress));
          if (built.ok) return built.action;
          if (built.staleGuard) showStaleGuard(targetAddress);
          else setActionState({ kind: "failed", address: targetAddress, message: built.message });
          return null;
        },
        taken &&
          (() => {
            if (mountedRef.current && selectionEpochRef.current === clickedInEpoch) taken();
          }),
      ).catch(() => false);
    },
    [actionPorts, capabilitiesNow, showStaleGuard],
  );

  const handleChoiceClick = useStableCallback((choice: TuiChoice) => {
    if (!selectedAddress || actionSubmitting || composerReadOnly) return;
    const clickedSnapshot = activeSnapshot?.address === selectedAddress ? activeSnapshot : null;
    if (!clickedSnapshot) return;
    const chords = RT.choiceClickChords(clickedSnapshot, choice);
    if (!chords) {
      setActionState({
        kind: "failed",
        address: selectedAddress,
        message: tr(
          locale,
          "无法从当前选中项推算方向键序列，请直接在终端内操作。",
          "Cannot derive arrow chords from the current selection; interact directly in the terminal.",
        ),
      });
      return;
    }
    const screenChangedMsg = tr(
      locale,
      "点击时的选项画面已变化，该选择未发送；请按当前画面重新点击或直接在终端内操作。",
      "The choice screen at click time has changed; the choice was not sent. Click it again on the updated screen or interact directly in the terminal.",
    );
    void dispatchAction(
      selectedAddress,
      (fresh) =>
        RT.pinnedGuardRefusal(fresh, clickedSnapshot.guard, screenChangedMsg) ??
        RT.buildSendKeysAction({ keys: chords, useGuard: true, capabilities: fresh }),
    );
  });

  const handleInterrupt = async () => {
    if (!selectedAddress || actionSubmitting || composerReadOnly || capabilities.terminalExited)
      return;
    await dispatchAction(selectedAddress, () => ({
      ok: true,
      action: { action: "interrupt", timeout_ms: 5_000 },
    }));
  };

  const refreshAfterQueueMutation = useCallback(
    (targetAddress: string, includeSnapshotAndEvents: boolean) => {
      const ctrl = new AbortController();
      void refreshQueueOnce(targetAddress, queueIncludeClosedRef.current, true, ctrl.signal).catch(
        () => undefined,
      );
      if (includeSnapshotAndEvents) {
        void refreshSnapshotOnce(targetAddress, true, ctrl.signal).catch(() => undefined);
        void refreshEventsOnce(targetAddress, false, ctrl.signal).catch(() => undefined);
      }
    },
    [refreshQueueOnce, refreshSnapshotOnce, refreshEventsOnce],
  );

  const handleQueueMutationFailure = useCallback(
    (targetAddress: string, op: QueueMutationOp, error: AgentHttpError) => {
      if (error.kind === "forbidden_readonly") setServerReadOnlyRefused(true);
      setQueueMutationState((c) =>
        RT.reduceQueueMutation(c, { type: "failed", address: targetAddress, op, error }),
      );
      if (op === "dispatch" || op === "drain" || op === "promote") {
        void refreshSnapshotOnce(targetAddress, true, new AbortController().signal).catch(
          () => undefined,
        );
      }
    },
    [refreshSnapshotOnce],
  );

  const upsertQueueItem = (address: string, item: AgentQueueItem) =>
    setQueueState((c) =>
      RT.reduceAgentQueue(c, { type: "item_upserted", address, item, nowMs: Date.now() }),
    );
  const beginQueueMutation = (address: string, op: QueueMutationOp) =>
    setQueueMutationState((c) => RT.reduceQueueMutation(c, { type: "started", address, op }));
  const succeedQueueMutation = (address: string, op: QueueMutationOp, message: string) =>
    setQueueMutationState((c) =>
      RT.reduceQueueMutation(c, { type: "succeeded", address, op, message, nowMs: Date.now() }),
    );

  const deliveryAnswerIsShown = (
    targetAddress: string,
    epoch: number,
    res: Parameters<typeof RT.queueAnswerTouchedTerminal>[0],
  ): boolean => {
    const touched = RT.queueAnswerTouchedTerminal(res);
    if (touched) markAnswered(targetAddress);
    if (selectionEpochRef.current === epoch) return true;
    if (touched && selectedRef.current === targetAddress) {
      void refreshSnapshotOnce(targetAddress, true, new AbortController().signal).catch(
        () => undefined,
      );
    }
    return false;
  };

  const refuseQueueRequest = (
    targetAddress: string,
    op: "dispatch" | "drain" | "promote",
    refusal: BuildRefusal,
  ) => {
    if (refusal.staleGuard) {
      showStaleGuard(targetAddress);
      return;
    }
    setQueueMutationState((c) =>
      RT.reduceQueueMutation(c, {
        type: "failed",
        address: targetAddress,
        op,
        error: { kind: "bad_request", message: refusal.message },
      }),
    );
  };

  const retireQueueKey = (sent: HeldQueueKey) => {
    queueKeyUsesRef.current.set(sent.key, { kind: "taken" });
    const fresh = RT.freshQueueKey();
    setHeldQueueKey((c) => {
      if (c === sent || (c.origin === "auto" && c.key === sent.key)) {
        heldQueueKeyRef.current = fresh;
        return fresh;
      }
      return c;
    });
  };

  const flushPendingSubmissions = useStableCallback(async () => {
    if (composerReadOnly) return;
    if (flushingPendingRef.current) {
      flushPendingAgainRef.current = true;
      return;
    }
    const scope = activeScopeRef.current;
    if (!scope || discovery.kind !== "ready") return;
    const scopeKey = composer.draftStorageKey(scope);
    const candidates = readPendingForScope(scope).filter((e) => e.state.kind === "pending");
    if (!candidates.length) return;
    flushingPendingRef.current = true;
    try {
      const terminalPresent = selectedSummary?.address === scope.session;
      for (const entry of candidates) {
        const activeNow = activeScopeRef.current;
        if (!activeNow || composer.draftStorageKey(activeNow) !== scopeKey) break;
        const targetCheck = composer.checkAgentDeliveryTarget(
          entry,
          activeNow,
          currentOwnerSession,
          terminalPresent,
        );
        if (!targetCheck.ok) {
          updatePendingEntryInScope(scope, entry.key, (c) => ({
            ...c,
            state: { kind: targetCheck.kind, reason: targetCheck.reason },
          }));
          continue;
        }
        const epoch = selectionEpochRef.current;
        const res = await agentApi.postGlobalAgentQueueDispatch(
          entry.session,
          { mode: entry.mode, text: entry.text, key: entry.key },
          undefined,
          {
            expectedPrincipal: entry.expectedPrincipal,
            expectedTargetSession: entry.ownerSession,
          },
        );
        if (res.ok) {
          queueKeyUsesRef.current.set(entry.key, { kind: "taken" });
          updatePendingEntryInScope(scope, entry.key, () => null);
        } else {
          const classified = composer.classifyPendingAgentError(res.error);
          updatePendingEntryInScope(scope, entry.key, (c) => ({
            ...c,
            attempts: c.attempts + 1,
            lastError: res.error.message,
            ...(classified === "retry"
              ? {}
              : { state: { kind: classified, reason: res.error.message } }),
          }));
        }
        if (!mountedRef.current || !deliveryAnswerIsShown(entry.session, epoch, res)) return;
        const scopeAfter = activeScopeRef.current;
        if (!scopeAfter || composer.draftStorageKey(scopeAfter) !== scopeKey) return;
        if (res.ok) {
          const { item, dispatched, replayed } = res.data;
          setQueueNowMs(Date.now());
          upsertQueueItem(entry.session, item);
          const replayNote = replayed ? tr(locale, " · 重复提交已合并", " · duplicate merged") : "";
          succeedQueueMutation(
            entry.session,
            "dispatch",
            dispatched
              ? tr(locale, `#${item.id} 已送达${replayNote}`, `#${item.id} delivered${replayNote}`)
              : tr(
                  locale,
                  `#${item.id} 已加入队列${replayNote}`,
                  `#${item.id} queued${replayNote}`,
                ),
          );
          refreshAfterQueueMutation(entry.session, true);
        } else {
          if (composer.classifyPendingAgentError(res.error) === "retry") break;
          if (res.error.kind === "forbidden_readonly") setServerReadOnlyRefused(true);
        }
      }
    } finally {
      flushingPendingRef.current = false;
      if (flushPendingAgainRef.current) {
        flushPendingAgainRef.current = false;
        if (mountedRef.current) queueMicrotask(() => void flushPendingSubmissions());
      }
    }
  });

  useEffect(() => {
    if (
      !composerReadOnly &&
      discovery.kind === "ready" &&
      pendingSubmissionsRef.current.some((e) => e.state.kind === "pending")
    ) {
      void flushPendingSubmissions();
    }
  }, [discovery.kind, selectedSummary, currentOwnerSession, composerReadOnly, draftScopeKey]);

  useEffect(() => {
    if (typeof window === "undefined") return;
    const retry = () => void flushPendingSubmissions();
    const onVisible = () => {
      if (!pageHidden(document)) retry();
    };
    window.addEventListener("online", retry);
    document.addEventListener("visibilitychange", onVisible);
    const unsubLive = live.subscribe((s) => {
      if (s.kind === "ready") retry();
    });
    return () => {
      window.removeEventListener("online", retry);
      document.removeEventListener("visibilitychange", onVisible);
      unsubLive();
    };
  }, [flushPendingSubmissions]);

  const handleRecoverPending = useCallback(
    (entry: PendingAgentEntry) => {
      const { text, folds } = composer.splitBlocks(entry.blocks),
        fresh = RT.freshQueueKey();
      lastLocalEditAtRef.current = Date.now();
      applyDraftState(text, folds, fresh);
      persistScopedDraftNow(activeScopeRef.current, text, folds, fresh);
      updatePendingEntryInScope(
        { identity: entry.identity, project: entry.project, session: entry.session },
        entry.key,
        () => null,
      );
    },
    [applyDraftState, persistScopedDraftNow, updatePendingEntryInScope],
  );

  const handleDiscardPending = useCallback(
    (key: string) => {
      const target = pendingSubmissionsRef.current.find((e) => e.key === key);
      const remaining = pendingSubmissionsRef.current.filter((e) => e.key !== key);
      pendingSubmissionsRef.current = remaining;
      setPendingSubmissions(remaining);
      const scope = target
        ? { identity: target.identity, project: target.project, session: target.session }
        : activeScopeRef.current;
      if (scope) updatePendingEntryInScope(scope, key, () => null);
    },
    [updatePendingEntryInScope],
  );

  const handleQueueDispatch = async (route: FollowUpRoute) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly) return;
    const targetAddress = selectedAddress,
      scope = activeScopeRef.current;
    const freshCaps = capabilitiesNow(targetAddress);
    const queueMode: AgentQueueMode = composer.routeQueueMode(route, freshCaps.terminalExited);
    const sentText = textDraft.text,
      sentFolds = composerFolds,
      blocks = composer.draftBlocks(sentText, sentFolds);
    const identity: QueueRequestIdentity = {
      address: targetAddress,
      mode: queueMode,
      text: composer.serializeBlocks(blocks),
    };
    const leaving = RT.queueKeyLeaving(heldQueueKey, queueKeyUsesRef.current, identity);
    if (leaving !== heldQueueKey) {
      heldQueueKeyRef.current = leaving;
      setHeldQueueKey(leaving);
    }
    const built = RT.buildQueueDispatchRequest({
      mode: identity.mode,
      text: identity.text,
      key: leaving.key,
      guardOption: "none",
      capabilities: freshCaps,
    });
    if (!built.ok) {
      refuseQueueRequest(targetAddress, "dispatch", built);
      return;
    }
    queueKeyUsesRef.current.set(leaving.key, { kind: "sent", request: identity });
    persistScopedDraftNow(scope, sentText, sentFolds, leaving);
    const draftVersion = textDraft.version(),
      epoch = selectionEpochRef.current;
    beginQueueMutation(targetAddress, "dispatch");
    const res = await agentApi.postGlobalAgentQueueDispatch(
      targetAddress,
      built.request,
      undefined,
      {
        expectedPrincipal,
        expectedTargetSession: currentOwnerSession,
      },
    );
    if (res.ok) retireQueueKey(leaving);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      const { item, dispatched, replayed } = res.data;
      setQueueNowMs(Date.now());
      upsertQueueItem(targetAddress, item);
      const replayNote = replayed ? tr(locale, " · 重复提交已合并", " · duplicate merged") : "";
      succeedQueueMutation(
        targetAddress,
        "dispatch",
        dispatched
          ? tr(locale, `#${item.id} 已送达${replayNote}`, `#${item.id} delivered${replayNote}`)
          : tr(locale, `#${item.id} 已加入队列${replayNote}`, `#${item.id} queued${replayNote}`),
      );
      if (textDraft.release(draftVersion) && composerFoldsRef.current === sentFolds) {
        textDraftRef.current = "";
        setComposerFolds([]);
        composerFoldsRef.current = [];
        persistScopedDraftNow(scope, "", [], heldQueueKeyRef.current);
      }
      refreshAfterQueueMutation(targetAddress, true);
    } else {
      if (composer.classifyPendingAgentError(res.error) === "retry" && scope) {
        const nextEntry: PendingAgentEntry = {
          key: leaving.key,
          identity: scope.identity,
          project: scope.project,
          session: scope.session,
          ownerSession: currentOwnerSession,
          expectedPrincipal,
          mode: queueMode,
          blocks,
          text: identity.text,
          createdAtMs: Date.now(),
          attempts: 1,
          lastError: res.error.message,
          state: { kind: "pending" },
        };
        savePendingForScope(scope, [
          ...readPendingForScope(scope).filter((e) => e.key !== leaving.key),
          nextEntry,
        ]);
        const fresh = RT.freshQueueKey();
        heldQueueKeyRef.current = fresh;
        setHeldQueueKey(fresh);
        if (textDraft.release(draftVersion) && composerFoldsRef.current === sentFolds) {
          textDraftRef.current = "";
          setComposerFolds([]);
          composerFoldsRef.current = [];
          persistScopedDraftNow(scope, "", [], fresh);
        }
      }
      handleQueueMutationFailure(targetAddress, "dispatch", res.error);
    }
  };

  const runGuardedQueueOp = async <T extends RT.AgentQueueDispatchOutcome | RT.AgentQueueDrainOutcome>(
    op: "drain" | "promote",
    call: (
      addr: string,
      fields: Extract<ReturnType<typeof RT.buildQueueGuardFields>, { ok: true }>["fields"],
    ) => Promise<{ ok: true; data: T } | { ok: false; error: AgentHttpError }>,
    onOk: (addr: string, data: T) => string,
  ) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly || capabilities.terminalExited)
      return;
    const targetAddress = selectedAddress;
    const guard = RT.buildQueueGuardFields("none", capabilitiesNow(targetAddress));
    if (!guard.ok) {
      refuseQueueRequest(targetAddress, op, guard);
      return;
    }
    beginQueueMutation(targetAddress, op);
    const epoch = selectionEpochRef.current;
    const res = await call(targetAddress, guard.fields);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      setQueueNowMs(Date.now());
      succeedQueueMutation(targetAddress, op, onOk(targetAddress, res.data));
      refreshAfterQueueMutation(targetAddress, true);
    } else handleQueueMutationFailure(targetAddress, op, res.error);
  };

  const handleQueueDrain = () =>
    runGuardedQueueOp(
      "drain",
      (addr, fields) => agentApi.postGlobalAgentQueueDrain(addr, fields),
      (addr, { drained, reason, item }) => {
        if (item) upsertQueueItem(addr, item);
        const idTag = item ? ` #${item.id}` : "";
        return drained
          ? tr(locale, `已送出下一条${idTag}`, `Sent the next item${idTag}`)
          : reason === "empty"
            ? tr(locale, "队列里没有等待的指令", "Nothing is waiting in the queue")
            : tr(
                locale,
                `暂未送出${idTag}${reason ? `（${reason}）` : ""}`,
                `Not sent yet${idTag}${reason ? ` (${reason})` : ""}`,
              );
      },
    );

  const runSimpleQueueOp = async <T,>(
    op: "edit" | "cancel" | "reorder" | "requeue",
    call: (addr: string) => Promise<{ ok: true; data: T } | { ok: false; error: AgentHttpError }>,
    onOk: (addr: string, data: T) => string,
  ) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly) return;
    const addr = selectedAddress,
      epoch = selectionEpochRef.current;
    beginQueueMutation(addr, op);
    const res = await call(addr);
    if (selectionEpochRef.current !== epoch) return;
    if (res.ok) {
      succeedQueueMutation(addr, op, onOk(addr, res.data));
      refreshAfterQueueMutation(addr, false);
    } else handleQueueMutationFailure(addr, op, res.error);
  };

  const handleQueueEditSave = (id: number) => {
    const draftVersion = editDraft.version();
    return runSimpleQueueOp(
      "edit",
      (a) => agentApi.patchGlobalAgentQueueItem(a, id, editDraft.text),
      (a, item) => {
        if (editDraft.release(draftVersion)) setEditingItemId(null);
        upsertQueueItem(a, item);
        return tr(locale, `已保存队列项 #${id}`, `Updated queue item #${id}`);
      },
    );
  };

  const handleQueueCancel = (id: number) =>
    runSimpleQueueOp(
      "cancel",
      (a) => agentApi.deleteGlobalAgentQueueItem(a, id),
      (a, item) => {
        if (editingItemId === id) {
          setEditingItemId(null);
          editDraft.set("");
        }
        if (requeueConfirmItemId === id) setRequeueConfirmItemId(null);
        upsertQueueItem(a, item);
        return tr(locale, `已取消队列项 #${id}`, `Cancelled queue item #${id}`);
      },
    );

  const handleQueueReorder = (id: number, direction: ReorderDirection) => {
    if (!queueData) return;
    const target = RT.computeReorderTargetBeforeId(queueData.items, id, direction);
    if (!target.ok) return;
    return runSimpleQueueOp(
      "reorder",
      (a) => agentApi.postGlobalAgentQueueReorder(a, id, target.beforeId),
      (a, data) => {
        setQueueState((c) =>
          RT.reduceAgentQueue(c, {
            type: "items_replaced",
            address: a,
            items: data.items,
            nowMs: Date.now(),
          }),
        );
        return tr(locale, `已调整 #${data.item.id} 的顺序`, `Moved #${data.item.id}`);
      },
    );
  };

  const handleQueuePromote = (id: number) =>
    runGuardedQueueOp(
      "promote",
      (addr, fields) => agentApi.postGlobalAgentQueuePromote(addr, id, fields),
      (addr, data) => {
        upsertQueueItem(addr, data.item);
        return data.dispatched
          ? tr(locale, `#${id} 已插队并送达`, `#${id} moved up and delivered`)
          : tr(locale, `#${id} 已插到最前`, `#${id} moved to the front`);
      },
    );

  const handleQueueRequeue = (id: number) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly) return;
    if (requeueConfirmItemId !== id) {
      setRequeueConfirmItemId(id);
      return;
    }
    setRequeueConfirmItemId(null);
    return runSimpleQueueOp(
      "requeue",
      (a) => agentApi.postGlobalAgentQueueRequeue(a, id),
      (a, item) => {
        upsertQueueItem(a, item);
        return tr(
          locale,
          `#${id} 已重新排队（可能重复送达）`,
          `#${id} requeued (may be delivered twice)`,
        );
      },
    );
  };

  const statusPill = useMemo(
    () =>
      activeSnapshot
        ? consoleHelpers.primaryAgentStatus({
            live: activeSnapshot.live_state,
            agentStatus: activeSnapshot.agent_status,
            health: eventsData?.summary.health ?? null,
            discovery:
              eventsData?.summary.discovery_status ??
              selectedSummary?.telemetry?.discovery_status ??
              null,
            locale,
          })
        : null,
    [activeSnapshot, eventsData, selectedSummary, locale],
  );
  const showListOnMobile = !mobileDetailOpen || selectedAddress === null;
  const totalTerminals = RT.visibleAgentsForRole(rawAgents, role).length;
  const workingCount = roster.agents?.filter((r) => r.agent.status?.kind === "working").length ?? 0;
  const needYouCount =
    roster.agents?.filter((r) => r.agent.status?.kind === "needs_owner").length ?? 0;

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={
          <>
            <SquareTerminal size={16} className="shrink-0 text-muted-foreground" />
            <h1 className="truncate text-body font-semibold text-foreground">Agents</h1>
            {isReadOnly && (
              <Badge
                tone="info"
                size="md"
                icon={<Lock size={11} />}
                title={
                  role.kind === "viewer"
                    ? tr(
                        locale,
                        `只读凭据到期：${new Date(role.expiresAtMs).toLocaleString()}`,
                        `Read-only token expires ${new Date(role.expiresAtMs).toLocaleString()}`,
                      )
                    : tr(
                        locale,
                        "服务端拒绝了变更（只读会话）",
                        "The server refused changes (read-only session)",
                      )
                }
              >
                {tr(locale, "只读", "Read-only")}
                {role.kind === "viewer" ? ` · ${relativeTime(role.expiresAtMs, locale)}` : ""}
              </Badge>
            )}
            {selectedObserveOnly && !isReadOnly && (
              <Badge
                tone="info"
                size="md"
                icon={<Lock size={11} />}
                title={tr(
                  locale,
                  "该后台进程无终端输入通道，仅支持查看",
                  "Background process has no terminal input channel; view-only",
                )}
              >
                {tr(locale, "无输入通道", "No input channel")}
                {selectedCarrierLabel ? ` · ${selectedCarrierLabel}` : ""}
              </Badge>
            )}
            {selectedCarrierLabel && !selectedObserveOnly && !isReadOnly && (
              <Badge tone="neutral" size="md">
                {selectedCarrierLabel}
              </Badge>
            )}
          </>
        }
      >
        <LinkHealthBadge compact />
        <button
          type="button"
          onClick={() => setIncludeAll((v) => !v)}
          aria-pressed={includeAll}
          className={cx(
            chip(includeAll),
            "pointer-coarse:h-10",
            !showListOnMobile && "max-md:hidden",
            FOCUS_RING,
          )}
          title={tr(
            locale,
            "列表中也显示已退出的智能体和终端",
            "Also list agents and terminals that have exited",
          )}
        >
          {tr(locale, "含已退出", "Include exited")}
        </button>
        <Button
          onClick={() => setRefreshSeq((s) => s + 1)}
          className="pointer-coarse:h-10"
          title={tr(
            locale,
            "立即刷新终端列表与当前屏幕",
            "Refresh the terminal list and the screen now",
          )}
        >
          <RefreshCw size={13} />
          {tr(locale, "刷新", "Refresh")}
        </Button>
      </PageHeader>

      <div
        data-testid="agents-summary-strip"
        className={cx(
          "shrink-0 flex-wrap items-center justify-between gap-2 border-b border-surface-border bg-surface/60 px-3 py-2 text-micro sm:px-4",
          showListOnMobile ? "flex" : "hidden md:flex",
        )}
      >
        <div className="tnum flex flex-wrap items-center gap-1.5">
          {roster.agents !== null && (
            <>
              <Badge tone="neutral">
                {tr(locale, `智能体 ${roster.agents.length}`, `Agents ${roster.agents.length}`)}
              </Badge>
              <Badge tone="success">
                {tr(locale, `运行 ${workingCount}`, `Working ${workingCount}`)}
              </Badge>
              {needYouCount > 0 && (
                <Badge tone="warning">
                  {tr(locale, `等你处理 ${needYouCount}`, `Need you ${needYouCount}`)}
                </Badge>
              )}
            </>
          )}
          <Badge tone="info">
            {tr(locale, `终端 ${totalTerminals}`, `Terminals ${totalTerminals}`)}
          </Badge>
        </div>
        {availableMachines.length > 0 && (
          <div className="flex flex-wrap items-center gap-1">
            <button
              type="button"
              onClick={() => setMachineFilter("all")}
              className={cx(chip(activeMachineFilter === "all"), FOCUS_RING)}
            >
              {tr(locale, "全部主机", "All hosts")} ({totalTerminals})
            </button>
            {availableMachines.map((m) => (
              <button
                key={m.key}
                type="button"
                onClick={() => setMachineFilter(m.key)}
                className={cx(chip(activeMachineFilter === m.key), FOCUS_RING)}
              >
                {m.label} ({m.count})
              </button>
            ))}
          </div>
        )}
      </div>

      <div className="flex min-h-0 min-w-0 flex-1 flex-col md:flex-row">
        <AgentDiscoverySidebar
          role={role}
          locale={locale}
          showListOnMobile={showListOnMobile}
          query={query}
          onQueryChange={setQuery}
          originFilter={originFilter}
          onOriginFilterChange={setOriginFilter}
          rawAgents={rawAgents}
          roster={roster}
          terminalsRead={terminalsRead}
          visibleAgents={visibleAgents}
          selectedAddress={selectedAddress}
          includeAll={includeAll}
          isReadOnly={isReadOnly}
          onSelectTerminal={(address) => {
            onSelectAddress(address);
            setMobileDetailOpen(true);
          }}
          onOpenAgent={onOpenAgent}
        />

        <section
          aria-label={tr(locale, "所选终端", "Selected terminal")}
          className={cx(
            "min-h-0 min-w-0 flex-1 flex-col overflow-y-auto p-3 sm:p-4",
            !showListOnMobile ? "flex" : "hidden md:flex",
          )}
        >
          {selectedAddress !== null && (
            <div className="mb-2 flex items-center gap-2 md:hidden">
              <button
                type="button"
                data-mobile-back=""
                onClick={() => setMobileDetailOpen(false)}
                className="inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control bg-surface px-2.5 text-caption font-medium text-muted-foreground shadow-hairline transition-[color,box-shadow,background-color] hover:bg-surface-hover hover:text-foreground hover:shadow-raised focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring pointer-coarse:h-9"
              >
                <ArrowLeft size={14} />
                {tr(locale, "终端列表", "Terminals")}
              </button>
            </div>
          )}

          {selectedAddress === null ? (
            <div className="grid min-h-60 flex-1 place-items-center">
              <EmptyState
                icon={<SquareTerminal size={20} />}
                title={unpicked.title}
                hint={unpicked.hint}
              />
            </div>
          ) : scopedSnapshotState.kind === "forbidden_external" ? (
            <Card className="p-5">
              <div className="flex items-start gap-3">
                <ShieldAlert size={18} className="mt-0.5 shrink-0 text-destructive" />
                <div className="space-y-1">
                  <h2 className="text-body font-semibold text-foreground">
                    {tr(locale, "无权查看外部终端", "External terminals are not visible to you")}
                  </h2>
                  <p className="text-caption text-destructive">{scopedSnapshotState.message}</p>
                  <p className="text-caption text-muted-foreground">
                    {tr(
                      locale,
                      "只读凭据只能查看 Spawn 受管终端；没有读取这个外部终端的屏幕。",
                      "Read-only credentials only see Spawn-managed terminals; this external screen was not read.",
                    )}
                  </p>
                </div>
              </div>
            </Card>
          ) : scopedSnapshotState.kind === "unauthorized" ? (
            <Card className="p-5">
              <p className="text-caption text-destructive">{scopedSnapshotState.message}</p>
            </Card>
          ) : scopedSnapshotState.kind === "not_found" ? (
            <Card className="p-5">
              <EmptyState
                title={tr(
                  locale,
                  `终端 ${scopedSnapshotState.address} 已不存在或已释放`,
                  `Terminal ${scopedSnapshotState.address} no longer exists`,
                )}
                hint={
                  <div className="flex flex-col items-center gap-3">
                    <span>{scopedSnapshotState.message}</span>
                    <Button
                      onClick={() => {
                        onSelectAddress(null);
                        setRefreshSeq((s) => s + 1);
                      }}
                    >
                      {tr(locale, "清除选择并刷新", "Clear and refresh")}
                    </Button>
                  </div>
                }
              />
            </Card>
          ) : (
            <div className="flex flex-1 flex-col gap-3 [&>*]:shrink-0">
              <AgentScreenPanel
                selectedAddress={selectedAddress}
                selectedSummary={selectedSummary}
                scopedSnapshotState={scopedSnapshotState}
                activeSnapshot={activeSnapshot}
                parsedStyledLines={parsedStyledLines}
                status={statusPill}
                isReadOnly={composerReadOnly}
                capabilities={capabilities}
                actionSubmitting={actionSubmitting}
                onChoiceClick={handleChoiceClick}
                observeVisible={observeVisible}
                onAttachLiveChange={setAttachLive}
                onAttachTerminalExited={handleAttachTerminalExited}
                onInputModeChange={setInputMode}
                eventsData={eventsData}
                locale={locale}
              />
              <AgentComposerPanel
                locale={locale}
                isReadOnly={composerReadOnly}
                selectedSummary={selectedSummary}
                activeSnapshot={activeSnapshot}
                capabilities={capabilities}
                visibleActionState={visibleActionState}
                onDismissActionState={() => setActionState({ kind: "idle" })}
                visibleQueueMutationState={visibleQueueMutationState}
                onDismissQueueMutationState={() => setQueueMutationState({ kind: "idle" })}
                queueKey={heldQueueKey.key}
                onRegenerateQueueKey={() => {
                  const fresh = RT.freshQueueKey();
                  heldQueueKeyRef.current = fresh;
                  setHeldQueueKey(fresh);
                }}
                textDraft={textDraft.text}
                onTextDraftChange={handleTextDraftChange}
                actionSubmitting={actionSubmitting}
                queueSubmitting={queueSubmitting}
                folds={composerFolds}
                onFoldsChange={handleFoldsChange}
                stashScope={selectedAddress}
                stashStorageKey={stashStorageKey}
                storageUnavailable={storageUnavailable}
                onStorageUnavailable={() => setStorageUnavailable(true)}
                pendingSubmissions={pendingSubmissions}
                onRetryPending={() => void flushPendingSubmissions()}
                onRecoverPending={handleRecoverPending}
                onDiscardPending={handleDiscardPending}
                onQueueDispatch={(route) => void handleQueueDispatch(route)}
                onRecallQueued={() => {
                  const item = composer.latestRecallableQueueItem(
                    queueData?.items ?? [],
                    editingItemId,
                  );
                  if (!item) return;
                  setQueueOpen(true);
                  setEditingItemId(item.id);
                  editDraft.set(item.text);
                }}
                onInterrupt={() => void handleInterrupt()}
                terminalFirst={inputMode.kind !== "fallback"}
                queue={
                  <AgentQueueList
                    locale={locale}
                    isReadOnly={composerReadOnly}
                    capabilities={capabilities}
                    open={queueOpen ?? (queueData?.items.length ?? 0) > 0}
                    onOpenChange={setQueueOpen}
                    includeClosed={queueIncludeClosed}
                    onIncludeClosedChange={setQueueIncludeClosed}
                    queueSubmitting={queueSubmitting}
                    scopedQueueState={scopedQueueState}
                    queueData={queueData}
                    queueNowMs={queueNowMs}
                    editingItemId={editingItemId}
                    editingDraftText={editDraft.text}
                    onStartEdit={(item) => {
                      setEditingItemId(item.id);
                      editDraft.set(item.text);
                    }}
                    onEditingDraftTextChange={editDraft.set}
                    onCancelEdit={() => {
                      setEditingItemId(null);
                      editDraft.set("");
                    }}
                    onSaveEdit={(id) => void handleQueueEditSave(id)}
                    requeueConfirmItemId={requeueConfirmItemId}
                    onCancelRequeueConfirm={() => setRequeueConfirmItemId(null)}
                    onRequeue={(id) => void handleQueueRequeue(id)}
                    onDrain={() => void handleQueueDrain()}
                    onReorder={(id, dir) => void handleQueueReorder(id, dir)}
                    onPromote={(id) => void handleQueuePromote(id)}
                    onCancelItem={(id) => void handleQueueCancel(id)}
                  />
                }
              />
              <AgentObservabilityCard
                locale={locale}
                eventsState={eventsState}
                eventsData={eventsData}
                telemetry={selectedSummary?.telemetry ?? null}
                tab={observabilityTab}
                onTabChange={setObservabilityTab}
                expanded={
                  observabilityExpanded ?? consoleHelpers.isSnapshotVisuallyBlank(activeSnapshot)
                }
                onToggleExpanded={() =>
                  setObservabilityExpanded(
                    !(
                      observabilityExpanded ??
                      consoleHelpers.isSnapshotVisuallyBlank(activeSnapshot)
                    ),
                  )
                }
              />
            </div>
          )}
        </section>
      </div>
    </main>
  );
}
