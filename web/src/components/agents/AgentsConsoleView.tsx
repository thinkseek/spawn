import {
  ArrowLeft,
  Lock,
  RefreshCw,
  ShieldAlert,
  SquareTerminal,
} from "lucide-react";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import {
  buildQueueDispatchRequest,
  buildQueueGuardFields,
  choiceClickChords,
  buildSendKeysAction,
  capabilitiesOfLatestSnapshot,
  computeReorderTargetBeforeId,
  createActionChain,
  DEFAULT_AGENT_EVENTS_LIMIT,
  DEFAULT_QUEUE_LIST_LIMIT,
  dispatchSerializedAction,
  evaluateActionCapabilities,
  eventsDataFromState,
  freshQueueKey,
  isStaleSnapshotFetch,
  parseStyledLine,
  pinnedGuardRefusal,
  queueAnswerTouchedTerminal,
  queueKeyLeaving,
  queueKeyServes,
  queueListFromState,
  reduceAction,
  reduceAgentEvents,
  reduceAgentQueue,
  reduceDiscovery,
  reduceQueueMutation,
  reduceSnapshot,
  snapshotFromState,
  snapshotPredatesAction,
  visibleAgentsForRole,
  withStaleGuard,
  type ActionSubmissionState,
  type ActionCapabilities,
  type AgentsListResponse,
  type BuildRefusal,
  type AgentDiscoveryState,
  type AgentEventsLoadState,
  type AgentHttpError,
  type AgentQueueDrainRequest,
  type AgentQueueItem,
  type AgentQueueLoadState,
  type AgentQueueMode,
  type AgentQueuePromoteRequest,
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
import {
  deleteGlobalAgentQueueItem,
  fetchGlobalAgentEvents,
  fetchGlobalAgentQueue,
  fetchGlobalAgentSnapshot,
  fetchGlobalAgents,
  patchGlobalAgentQueueItem,
  postGlobalAgentAction,
  postGlobalAgentQueueDispatch,
  postGlobalAgentQueueDrain,
  postGlobalAgentQueuePromote,
  postGlobalAgentQueueReorder,
  postGlobalAgentQueueRequeue,
} from "../../agentRuntimeApi";
import { terminalMachine } from "../../agentAttach.ts";
import { agentRoster, noTerminalPicked, terminalsReadState, type FleetRead } from "../../agentRoster.ts";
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
import {
  preferredDraftStorage,
  readStoredText,
  writeStoredText,
} from "../../browserStorage.ts";
import { Badge } from "../ui/badge";
import {
  agentOutboxStorageKey,
  checkAgentDeliveryTarget,
  classifyPendingAgentError,
  draftBlocks,
  draftIdentityScope,
  draftStorageKey,
  expectedPrincipalTag,
  latestRecallableQueueItem,
  parsePendingAgentEntries,
  parseScopedDraft,
  promptStashStorageKey,
  readPendingAgentEntries,
  readScopedDraft,
  routeQueueMode,
  scopeHash,
  serializeBlocks,
  splitBlocks,
  terminalProjectScope,
  writePendingAgentEntries,
  writeScopedDraft,
  type DraftScope,
  type FollowUpRoute,
  type FoldedPaste,
  type PendingAgentEntry,
} from "../../composerErgonomics.ts";
import { useStableCallback } from "../../hooks/useStableCallback";
import { AgentComposerPanel } from "./AgentComposerPanel";
import {
  DISCOVERY_POLL_MS,
  EVENTS_POLL_MS,
  QUEUE_POLL_MS,
  SNAPSHOT_POLL_MS,
  SNAPSHOT_POLL_LIVE_MS,
  isObserveOnlyTerminal,
  isSnapshotVisuallyBlank,
  matchesSearch,
  preferredDefaultTerminal,
  primaryAgentStatus,
  terminalCarrierLabel,
  type OriginFilter,
  type TerminalInputMode,
} from "./agentConsoleHelpers";
import { AgentDiscoverySidebar } from "./AgentDiscoverySidebar";
import {
  AgentObservabilityCard,
  type ObservabilityTab,
} from "./AgentObservabilityCard";
import { AgentQueueList } from "./AgentQueueList";
import { AgentScreenPanel } from "./AgentScreenPanel";
import { loadXterm } from "./xtermLoader";

/** What a composer action builder answers: the action, or why there is none. */
type BuiltAction = { ok: true; action: TuiAction } | BuildRefusal;

/** A text the operator types and an action then consumes: the composer's
 * text, its chords, the new text of a queue item. `version` counts every
 * change made to it. The answer of the action that consumed a draft empties
 * it only while it is the draft the action was started with (`release`). The
 * text cannot tell that: the same words typed again are a new draft. */
interface Draft {
  text: string;
  set(text: string): void;
  /** Names the draft as it is now, for `release`. */
  version(): number;
  /** Empty the draft if nothing has changed it since `version`; true if so. */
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

/**
 * R2 P1-8 / R3 P2-2: the responsive visibility gate for the observe layer.
 * The Agents console is a two-pane layout at Tailwind `md` (768px), and the
 * observe surface is safe to mount at that same breakpoint: 768–1023px
 * tablets attach Live with the detail pane side-by-side with the list.
 * Below 768px the console shows the list OR the detail pane, and the live
 * viewport mounts only while the mobile detail pane is open with a
 * selection. `matchMedia` is read lazily with a `true` default so the
 * MiniDom rendered harness (no matchMedia) and first paint on an unknown
 * environment keep the desktop behavior; the subscription keeps the gate
 * live across rotation/resize.
 */
const DESKTOP_VIEWPORT_QUERY = "(min-width: 768px)";

function useDesktopViewport(): boolean {
  const [isDesktopViewport, setIsDesktopViewport] = useState<boolean>(() => {
    try {
      if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
        return true;
      }
      return window.matchMedia(DESKTOP_VIEWPORT_QUERY).matches;
    } catch {
      return true;
    }
  });

  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
      return;
    }
    let mql: MediaQueryList;
    try {
      mql = window.matchMedia(DESKTOP_VIEWPORT_QUERY);
    } catch {
      return;
    }
    setIsDesktopViewport(mql.matches);
    const onChange = (event: MediaQueryListEvent) => setIsDesktopViewport(event.matches);
    if (typeof mql.addEventListener === "function") {
      mql.addEventListener("change", onChange);
      return () => mql.removeEventListener("change", onChange);
    }
    // Older Safari MediaQueryList only exposes addListener/removeListener.
    mql.addListener(onChange);
    return () => mql.removeListener(onChange);
  }, []);

  return isDesktopViewport;
}

interface AgentsConsoleViewProps {
  role: SessionRole;
  selectedAddress: string | null;
  onSelectAddress: (address: string | null) => void;
  /** The fleet poll (`/api/fleet`): every agent of the log, its error and
   * when it last answered. The list shows them whether or not this host has
   * terminals (agentRoster.ts). */
  fleet?: FleetRead;
  /** Open an agent that has no terminal on this host: its Fleet page. */
  onOpenAgent?: (sessionId: string) => void;
  /** Optional initial `/api/agents` snapshot hydrated from session/memory cache. */
  initialAgents?: AgentsListResponse | null;
  /** Verified auth session (separates cookie-bound accounts and pins X-Spawn-Expected-Principal). */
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
  const [mobileDetailOpen, setMobileDetailOpen] = useState(
    () => selectedAddress !== null,
  );
  const [serverReadOnlyRefused, setServerReadOnlyRefused] = useState(false);
  // R2 P1-8: desktop viewport always shows the split list+detail layout; on
  // narrow viewports the observe layer exists only while the mobile detail
  // pane is open for a selected terminal (bare #/agents list mounts no
  // viewport and opens no attach socket).
  const isDesktopViewport = useDesktopViewport();
  // R2 P1-3/P1-7: the panel reports the EFFECTIVE live gate (scope matches
  // and visible); it drives the 5s vs 2s snapshot poll.
  const [attachLive, setAttachLive] = useState(false);
  // Terminal first (as the Fleet drawer): the composer below the screen is
  // only the fallback for when there is no live interactive terminal.
  const [inputMode, setInputMode] = useState<TerminalInputMode>({ kind: "fallback" });
  const observeVisible =
    isDesktopViewport || (mobileDetailOpen && selectedAddress !== null);

  const isReadOnly = role.kind === "viewer" || serverReadOnlyRefused;
  const { locale } = useLocale();

  const [discovery, setDiscovery] = useState<AgentDiscoveryState>(() =>
    initialAgents
      ? {
          kind: "ready",
          includeAll,
          agents: visibleAgentsForRole(initialAgents.agents, role),
          refreshedAtMs: Date.now(),
        }
      : {
          kind: "loading",
          includeAll,
        },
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
      ? {
          kind: "loading",
          address: selectedAddress,
          includeClosed: false,
          previous: null,
        }
      : { kind: "idle" },
  );
  const [queueMutationState, setQueueMutationState] =
    useState<QueueMutationState>({ kind: "idle" });
  const [observabilityTab, setObservabilityTab] =
    useState<ObservabilityTab>("events");
  const [observabilityExpanded, setObservabilityExpanded] = useState<boolean | null>(null);
  const [actionState, setActionState] = useState<ActionSubmissionState>({
    kind: "idle",
  });

  // The terminal whose guard is on show as stale: an answered action moved
  // its screen and the snapshot held is from before it. Set when a reload
  // fails in that state, or when a guarded request is refused for it; cleared
  // by the first snapshot fetched after the action. While it is set the
  // rendered capabilities withhold the guard: choice clicks are disabled with
  // the reason, and one banner says how to recover. No reload that is merely
  // on its way sets it, so the controls do not flicker behind every action.
  const [staleGuardAddress, setStaleGuardAddress] = useState<string | null>(
    null,
  );

  // Scoped draft & pending outbox state (#739): isolated by identity × project × session.
  const [authVersion, setAuthVersion] = useState(0);
  useEffect(() => {
    const bump = () => setAuthVersion((n) => n + 1);
    const unsubEpoch = subscribeAuthEpoch(bump);
    const unsubSync = subscribeAuthSync(bump);
    return () => {
      unsubEpoch();
      unsubSync();
    };
  }, []);
  const [storageUnavailable, setStorageUnavailable] = useState(
    () => preferredDraftStorage() === null,
  );
  const [heldQueueKey, setHeldQueueKey] = useState<HeldQueueKey>(freshQueueKey);
  const heldQueueKeyRef = useRef(heldQueueKey);
  heldQueueKeyRef.current = heldQueueKey;
  // Every idempotency key this view has sent a queue dispatch with, and what
  // became of it. A ref, read when a dispatch leaves: the key it carries is
  // judged against what has been sent by then, not against a render.
  const queueKeyUsesRef = useRef(new Map<string, QueueKeyUse>());
  const textDraft = useDraft();
  const textDraftRef = useRef(textDraft.text);
  textDraftRef.current = textDraft.text;
  // Large pastes folded out of the composer text (#617); they leave with it.
  const [composerFolds, setComposerFolds] = useState<FoldedPaste[]>([]);
  const composerFoldsRef = useRef(composerFolds);
  composerFoldsRef.current = composerFolds;
  const [pendingSubmissions, setPendingSubmissions] = useState<PendingAgentEntry[]>([]);
  const pendingSubmissionsRef = useRef(pendingSubmissions);
  pendingSubmissionsRef.current = pendingSubmissions;
  const activeScopeRef = useRef<DraftScope | null>(null);
  const lastIdentityRef = useRef<string | null>(null);
  const memoryDraftsRef = useRef(new Map<string, ReturnType<typeof parseScopedDraft>>());
  const memoryPendingRef = useRef(new Map<string, PendingAgentEntry[]>());
  const lastLocalEditAtRef = useRef<number>(0);
  const flushingPendingRef = useRef(false);
  const flushPendingAgainRef = useRef(false);

  // Queue list interactive state. `queueOpen` is the operator's choice for
  // the selection on show; null follows the queue (open while items wait).
  const [queueOpen, setQueueOpen] = useState<boolean | null>(null);
  const [editingItemId, setEditingItemId] = useState<number | null>(null);
  const editDraft = useDraft();
  const setEditDraft = editDraft.set;
  const [requeueConfirmItemId, setRequeueConfirmItemId] = useState<
    number | null
  >(null);
  const [queueNowMs, setQueueNowMs] = useState(() => Date.now());

  const eventsCursorRef = useRef<{
    address: string | null;
    key: string | null;
  }>({
    address: selectedAddress,
    key: null,
  });
  const selectedRef = useRef<string | null>(selectedAddress);
  selectedRef.current = selectedAddress;
  // True while this view is committed. A layout effect, not a passive one: its
  // cleanup runs in the commit that removes the view, so no action that was
  // waiting on the chain can find the view "still mounted" in the gap before
  // the passive cleanups.
  const mountedRef = useRef(false);
  useLayoutEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  // The newest snapshot fetched for the selected terminal, written the moment
  // its answer lands (state only follows at the next render): the guard an
  // action sent right now is bound to.
  const latestSnapshotRef = useRef<LatestSnapshot | null>(null);
  const snapshotFetchSeqRef = useRef(0);
  // Per terminal: the number of the newest snapshot fetch that had started
  // when the newest action aimed at it got its answer. A held snapshot from
  // that fetch or an earlier one may show the screen from before the action,
  // so nothing guarded binds to it (`snapshotPredatesAction`). Nothing clears
  // an entry: only a fetch that started later, and landed, outdates it.
  const answeredSeqRef = useRef(new Map<string, number>());
  /** A request that can press keys on `address` got its answer. */
  const markAnswered = useCallback((address: string) => {
    answeredSeqRef.current.set(address, snapshotFetchSeqRef.current);
  }, []);
  /** True while the snapshot held for `address` is from before the newest
   * answered action aimed at it. */
  const guardIsStale = useCallback((address: string): boolean => {
    const held = latestSnapshotRef.current;
    return (
      held !== null &&
      held.address === address &&
      snapshotPredatesAction(held, answeredSeqRef.current.get(address) ?? 0)
    );
  }, []);
  /** Put the stale guard of `address` on show, if it still is stale. */
  const showStaleGuard = useCallback(
    (address: string) => {
      if (guardIsStale(address)) setStaleGuardAddress(address);
    },
    [guardIsStale],
  );
  // Counts the selections this view has committed. A layout cleanup, like
  // `mountedRef`: it runs in the commit that changes the selected terminal or
  // removes the view. A composer action that waited on the chain across such
  // a commit is void, also when the selection is back on its terminal by the
  // time its turn comes. The snapshot held goes with the selection it was
  // fetched in: a request sent after coming back to a terminal waits for that
  // terminal's screen, as the render does, and binds to nothing older.
  //
  // Every request for the selected terminal is made in one selection, and its
  // answer is shown in that selection only: each reads this counter when it
  // starts and drops its answer, taken or failed, if the counter has moved.
  // The address alone cannot tell: after t1 -> t2 -> t1 it is t1 again, and
  // an answer from the first t1 would land in a selection that never asked
  // for it.
  const selectionEpochRef = useRef(0);
  useLayoutEffect(
    () => () => {
      selectionEpochRef.current += 1;
      latestSnapshotRef.current = null;
    },
    [selectedAddress],
  );

  useEffect(() => {
    if (role.kind === "viewer") {
      setOriginFilter((curr) => (curr === "external" ? "all" : curr));
    } else {
      setServerReadOnlyRefused(false);
    }
  }, [role]);

  const queueIncludeClosedRef = useRef(queueIncludeClosed);
  queueIncludeClosedRef.current = queueIncludeClosed;

  useEffect(() => {
    setActionState((curr) =>
      curr.kind === "idle" ||
      ("address" in curr && curr.address === selectedAddress)
        ? curr
        : { kind: "idle" },
    );
    setQueueMutationState((curr) =>
      curr.kind === "idle" ||
      ("address" in curr && curr.address === selectedAddress)
        ? curr
        : { kind: "idle" },
    );
    setStaleGuardAddress((curr) => (curr === selectedAddress ? curr : null));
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
      if (eventsCursorRef.current.address !== selectedAddress) {
        eventsCursorRef.current = { address: selectedAddress, key: null };
      }
      setSnapshotState((curr) =>
        reduceSnapshot(curr, { type: "selected", address: selectedAddress }),
      );
      setEventsState((curr) =>
        reduceAgentEvents(curr, { type: "selected", address: selectedAddress }),
      );
      setQueueState((curr) =>
        reduceAgentQueue(curr, {
          type: "selected",
          address: selectedAddress,
          includeClosed: queueIncludeClosedRef.current,
        }),
      );
    }
  }, [selectedAddress, setEditDraft]);

  useEffect(() => {
    if (selectedAddress === null) return;
    setQueueState((curr) =>
      reduceAgentQueue(curr, {
        type: "selected",
        address: selectedAddress,
        includeClosed: queueIncludeClosed,
      }),
    );
  }, [selectedAddress, queueIncludeClosed]);

  useEffect(() => {
    if (requeueConfirmItemId === null) return;
    const timer = window.setTimeout(
      () => setRequeueConfirmItemId(null),
      6_000,
    );
    return () => window.clearTimeout(timer);
  }, [requeueConfirmItemId]);

  // Warm the xterm chunk while discovery runs so live attach starts without waiting on JS download.
  useEffect(() => {
    if (
      typeof window !== "undefined" &&
      typeof WebSocket !== "undefined" &&
      typeof ResizeObserver !== "undefined"
    ) {
      void loadXterm().catch(() => undefined);
    }
  }, []);

  // Discovery polling (`GET /api/agents[?all=true]`)
  useEffect(() => {
    let cancelled = false;
    let inFlight = false;
    let controller: AbortController | null = null;
    setDiscovery((curr) =>
      reduceDiscovery(curr, { type: "fetch_started", includeAll }),
    );

    const tick = async () => {
      if (pageHidden(document) || inFlight) return;
      inFlight = true;
      controller = new AbortController();
      try {
        const res = await fetchGlobalAgents(includeAll, controller.signal);
        if (cancelled) return;
        if (res.ok) {
          const visible = visibleAgentsForRole(res.data.agents, role);
          setDiscovery((curr) =>
            reduceDiscovery(curr, {
              type: "fetch_succeeded",
              includeAll,
              agents: visible,
              nowMs: Date.now(),
            }),
          );
        } else {
          setDiscovery((curr) =>
            reduceDiscovery(curr, {
              type: "fetch_failed",
              includeAll,
              error: res.error,
            }),
          );
        }
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") {
          return;
        }
      } finally {
        inFlight = false;
      }
    };

    const onVisibility = () => {
      if (!pageHidden(document)) void tick();
    };
    void tick();
    const timer = window.setInterval(() => void tick(), DISCOVERY_POLL_MS);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [includeAll, refreshSeq, role]);

  const rawAgents = useMemo<DiscoveredTerminal[]>(() => {
    if (discovery.kind === "ready") return discovery.agents;
    if (discovery.kind === "error" && discovery.previous) {
      return discovery.previous;
    }
    return [];
  }, [discovery]);

  // The log's agents first, each with this host's terminal of it; the list
  // of terminals below holds the rest of this host's terminals.
  const { agents: fleetAgents, error: fleetError, checkedAt: fleetCheckedAt } = fleet;
  const roster = useMemo(
    () =>
      agentRoster(
        { agents: fleetAgents, error: fleetError, checkedAt: fleetCheckedAt },
        visibleAgentsForRole(rawAgents, role),
        includeAll,
        locale,
        query,
      ),
    [fleetAgents, fleetError, fleetCheckedAt, rawAgents, role, includeAll, locale, query],
  );
  const terminalsRead = terminalsReadState(discovery, locale);
  // Only a discovery that answered may say this host has no terminals.
  const unpicked = noTerminalPicked(rawAgents.length > 0, locale);

  const availableMachines = useMemo(() => {
    const counts = new Map<string, number>();
    for (const agent of visibleAgentsForRole(rawAgents, role)) {
      const key = terminalMachine(agent.address) ?? "local";
      counts.set(key, (counts.get(key) ?? 0) + 1);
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

  const visibleAgents = useMemo(() => {
    return roster.terminals.filter((agent) => {
      if (
        originFilter === "spawn_managed" &&
        agent.origin.kind !== "spawn_managed"
      ) {
        return false;
      }
      if (originFilter === "external" && agent.origin.kind !== "external") {
        return false;
      }
      if (activeMachineFilter !== "all") {
        const host = terminalMachine(agent.address) ?? "local";
        if (host !== activeMachineFilter) return false;
      }
      return matchesSearch(agent, query);
    });
  }, [roster, originFilter, activeMachineFilter, query]);

  useEffect(() => {
    if (discovery.kind !== "ready") return;
    if (selectedAddress === null && discovery.agents.length > 0) {
      // No detail in the URL: open the first controllable LIVE terminal
      // (the spawn/herdr agent terminal the operator can type into), not the
      // first discovered row, which may be an observe-only `proc-*` host
      // process. Fall back through live observe-only / exited controllable.
      const preferred = preferredDefaultTerminal(discovery.agents) ?? discovery.agents[0];
      onSelectAddress(preferred.address);
    }
  }, [discovery, selectedAddress, onSelectAddress]);

  const refreshSnapshotOnce = useCallback(
    async (address: string, bypassEtag: boolean, signal: AbortSignal) => {
      const seq = ++snapshotFetchSeqRef.current;
      const epoch = selectionEpochRef.current;
      const res = await fetchGlobalAgentSnapshot(address, signal, bypassEtag);
      // Neither a screen nor a failure lands outside the selection that
      // fetched it, or behind a screen fetched later in that selection.
      if (
        signal.aborted ||
        selectionEpochRef.current !== epoch ||
        selectedRef.current !== address ||
        isStaleSnapshotFetch(latestSnapshotRef.current, address, seq)
      ) {
        return res;
      }
      if (res.ok) {
        latestSnapshotRef.current = { address, snapshot: res.data, seq };
        if (!guardIsStale(address)) {
          // Fetched after the newest answered action: the guard is current,
          // and what said it was not goes with it.
          setStaleGuardAddress((curr) => (curr === address ? null : curr));
        }
        setSnapshotState((curr) =>
          reduceSnapshot(curr, {
            type: "fetch_succeeded",
            address,
            snapshot: res.data,
            nowMs: Date.now(),
          }),
        );
        setActionState((curr) =>
          reduceAction(curr, {
            type: "conflict_snapshot_refreshed",
            address,
            freshGuard: res.data.guard,
          }),
        );
      } else {
        setSnapshotState((curr) =>
          reduceSnapshot(curr, {
            type: "fetch_failed",
            address,
            error: res.error,
          }),
        );
        setActionState((curr) =>
          reduceAction(curr, {
            type: "conflict_snapshot_refresh_failed",
            address,
          }),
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
      const res = await fetchGlobalAgentEvents(address, {
        limit: DEFAULT_AGENT_EVENTS_LIMIT,
        afterKey: requestedAfterKey,
        bypassEtag: forceFull,
        signal,
      });
      if (
        signal.aborted ||
        selectionEpochRef.current !== epoch ||
        selectedRef.current !== address
      ) {
        return res;
      }
      if (res.ok) {
        const nextCursorKey =
          res.data.latest_key !== null
            ? res.data.latest_key
            : res.data.cursor_reset || requestedAfterKey === null
              ? null
              : requestedAfterKey;
        eventsCursorRef.current = { address, key: nextCursorKey };
        setEventsState((curr) =>
          reduceAgentEvents(curr, {
            type: "fetch_succeeded",
            address,
            requestedAfterKey,
            report: res.data,
            nowMs: Date.now(),
          }),
        );
      } else {
        setEventsState((curr) =>
          reduceAgentEvents(curr, {
            type: "fetch_failed",
            address,
            error: res.error,
          }),
        );
      }
      return res;
    },
    [],
  );

  const refreshQueueOnce = useCallback(
    async (
      address: string,
      includeClosed: boolean,
      bypassEtag: boolean,
      signal: AbortSignal,
    ) => {
      const epoch = selectionEpochRef.current;
      const res = await fetchGlobalAgentQueue(address, {
        all: includeClosed,
        limit: DEFAULT_QUEUE_LIST_LIMIT,
        bypassEtag,
        signal,
      });
      if (
        signal.aborted ||
        selectionEpochRef.current !== epoch ||
        selectedRef.current !== address
      ) {
        return res;
      }
      if (res.ok) {
        setQueueNowMs(Date.now());
        setQueueState((curr) =>
          reduceAgentQueue(curr, {
            type: "fetch_succeeded",
            address,
            includeClosed,
            list: res.data,
            nowMs: Date.now(),
          }),
        );
      } else {
        setQueueState((curr) =>
          reduceAgentQueue(curr, {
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

  // Selected terminal snapshot polling
  useEffect(() => {
    if (!selectedAddress) return;
    let cancelled = false;
    let inFlight = false;
    let controller: AbortController | null = null;
    const tick = async () => {
      if (pageHidden(document) || inFlight) return;
      inFlight = true;
      controller = new AbortController();
      try {
        await refreshSnapshotOnce(selectedAddress, false, controller.signal);
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") {
          return;
        }
      } finally {
        if (!cancelled) inFlight = false;
      }
    };
    const onVisibility = () => {
      if (!pageHidden(document)) void tick();
    };
    void tick();
    // While the EFFECTIVE live xterm surface is on screen (scope matches the
    // selection and the responsive gate is open) the WS carries output, so
    // the snapshot underlay only needs the slow 5s backstop.
    // Connecting/fallback/mobile list keep the classic 2s cadence.
    const pollLive = attachLive && observeVisible;
    const pollMs = pollLive ? SNAPSHOT_POLL_LIVE_MS : SNAPSHOT_POLL_MS;
    const timer = window.setInterval(() => void tick(), pollMs);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [
    selectedAddress,
    refreshSeq,
    refreshSnapshotOnce,
    attachLive,
    observeVisible,
  ]);

  // Track 2B: the observe stream closed with 1000 because the PTY exited.
  // Force an immediate snapshot refresh so the fallback/underlay shows the
  // exited screen; the panel offers manual Retry for a fresh attach session.
  // Stable: the observe stream keeps it across reconnects and selections.
  const handleAttachTerminalExited = useStableCallback(() => {
    if (!selectedAddress) return;
    const ctrl = new AbortController();
    void refreshSnapshotOnce(selectedAddress, true, ctrl.signal).catch(() => undefined);
  });

  // Incremental observability events & process tree polling
  useEffect(() => {
    if (!selectedAddress) return;
    let cancelled = false;
    let inFlight = false;
    let firstPoll = true;
    let controller: AbortController | null = null;
    const tick = async () => {
      if (pageHidden(document) || inFlight) return;
      inFlight = true;
      controller = new AbortController();
      const forceFull = firstPoll;
      try {
        await refreshEventsOnce(selectedAddress, forceFull, controller.signal);
        if (!controller.signal.aborted) firstPoll = false;
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") {
          return;
        }
      } finally {
        if (!cancelled) inFlight = false;
      }
    };
    const onVisibility = () => {
      if (!pageHidden(document)) void tick();
    };
    void tick();
    const timer = window.setInterval(() => void tick(), EVENTS_POLL_MS);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [selectedAddress, refreshSeq, refreshEventsOnce]);

  const scopedSnapshotState: SnapshotLoadState = useMemo(() => {
    if (selectedAddress === null) return { kind: "idle" };
    if (
      snapshotState.kind !== "idle" &&
      snapshotState.address === selectedAddress
    ) {
      return snapshotState;
    }
    return { kind: "loading", address: selectedAddress, previous: null };
  }, [snapshotState, selectedAddress]);

  // R3 P2-1: AgentScreenPanel is only rendered for a selected address whose
  // snapshot is not a terminal gate (forbidden/unauthorized/not-found) — see
  // the render branch below. When that presence flips true -> false (panel
  // unmount, or an HTTP snapshot error removing the panel), force Observe
  // mode off so the snapshot poll effect cannot stay pinned at the 5000 ms
  // fallback cadence for a panel that no longer exists. The ref is seeded to
  // the initial value and the reset is transition-only: on first mount with a
  // bare list the panel is not yet rendered (selectedAddress === null), and
  // the J-UI-09d tap-to-Live flow relies on observeLive staying at its
  // default until the user picks an agent.
  const agentScreenPanelRendered =
    selectedAddress !== null &&
    scopedSnapshotState.kind !== "forbidden_external" &&
    scopedSnapshotState.kind !== "unauthorized" &&
    scopedSnapshotState.kind !== "not_found";
  const prevPanelRenderedRef = useRef(agentScreenPanelRendered);
  useEffect(() => {
    if (prevPanelRenderedRef.current && !agentScreenPanelRendered) {
      setAttachLive(false);
    }
    prevPanelRenderedRef.current = agentScreenPanelRendered;
  }, [agentScreenPanelRendered]);

  const scopedQueueState: AgentQueueLoadState = useMemo(() => {
    if (selectedAddress === null) return { kind: "idle" };
    if (queueState.kind !== "idle" && queueState.address === selectedAddress) {
      return queueState;
    }
    return {
      kind: "loading",
      address: selectedAddress,
      includeClosed: queueIncludeClosed,
      previous: null,
    };
  }, [queueState, selectedAddress, queueIncludeClosed]);

  const eventsData = useMemo(
    () => eventsDataFromState(eventsState, selectedAddress),
    [eventsState, selectedAddress],
  );
  const queueData = useMemo(
    () => queueListFromState(queueState, selectedAddress),
    [queueState, selectedAddress],
  );
  const hasActiveDelivering = Boolean(
    queueData?.items.some(
      (item) => item.status === "delivering" && item.claimed_at_ms !== null,
    ),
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

  const activeSnapshot: TuiSnapshot | null = snapshotFromState(
    snapshotState,
    selectedAddress,
  );
  const parsedStyledLines = useMemo(
    () =>
      activeSnapshot && activeSnapshot.fidelity.fidelity === "styled_vt"
        ? activeSnapshot.fidelity.styled_lines.map((rawLine) =>
            parseStyledLine(rawLine),
          )
        : null,
    [activeSnapshot],
  );
  const selectedSummary = useMemo(
    () => rawAgents.find((a) => a.address === selectedAddress) ?? null,
    [rawAgents, selectedAddress],
  );
  const selectedObserveOnly = isObserveOnlyTerminal(selectedSummary);
  const selectedCarrierLabel = terminalCarrierLabel(selectedSummary, locale);
  const composerReadOnly = isReadOnly || selectedObserveOnly;

  // Resolve identity × project × session draft scope (#739).
  const activeToken = getServeToken();
  const identityScope = useMemo(
    () => draftIdentityScope(activeToken, role.kind, authSession),
    [activeToken, role.kind, authSession, authVersion],
  );
  const expectedPrincipal = useMemo(
    () => expectedPrincipalTag(authSession),
    [authSession],
  );
  const pageOrigin =
    typeof window !== "undefined" && window.location?.origin
      ? window.location.origin
      : "local";
  const resolvedProject = useMemo(() => {
    if (!selectedAddress) return null;
    const direct = terminalProjectScope(selectedSummary, pageOrigin);
    if (direct !== null) return direct;
    if (discovery.kind === "loading") return null;
    const store = preferredDraftStorage();
    const remembered = readStoredText(
      store,
      `${LAST_PROJECT_PREFIX}${identityScope}:${scopeHash(selectedAddress)}`,
    );
    return remembered?.trim() || pageOrigin;
  }, [selectedAddress, selectedSummary, pageOrigin, discovery.kind, identityScope]);

  const draftScope: DraftScope | null = useMemo(
    () =>
      selectedAddress && resolvedProject
        ? { identity: identityScope, project: resolvedProject, session: selectedAddress }
        : null,
    [selectedAddress, resolvedProject, identityScope],
  );
  const draftScopeKey = draftScope ? draftStorageKey(draftScope) : null;
  const stashStorageKey = useMemo(
    () => promptStashStorageKey(identityScope, resolvedProject ?? pageOrigin),
    [identityScope, resolvedProject, pageOrigin],
  );
  const currentOwnerSession =
    selectedSummary?.origin.kind === "spawn_managed"
      ? selectedSummary.origin.owner_session
      : null;

  useEffect(() => {
    if (!selectedAddress || !selectedSummary || !resolvedProject || isReadOnly) return;
    const store = preferredDraftStorage();
    if (store) {
      writeStoredText(
        store,
        `${LAST_PROJECT_PREFIX}${identityScope}:${scopeHash(selectedAddress)}`,
        resolvedProject,
      );
    }
  }, [selectedAddress, selectedSummary, resolvedProject, identityScope, isReadOnly]);

  const persistScopedDraftNow = useCallback(
    (
      scope: DraftScope | null,
      text: string,
      folds: readonly FoldedPaste[],
      key: HeldQueueKey,
    ) => {
      if (!scope) return;
      const scopeKey = draftStorageKey(scope);
      const store = preferredDraftStorage();
      if (!text && folds.length === 0) {
        memoryDraftsRef.current.delete(scopeKey);
        if (!store) {
          setStorageUnavailable(true);
          return;
        }
        const ok = writeScopedDraft(store, scope, null);
        if (!ok) setStorageUnavailable(true);
        return;
      }
      const blocks = draftBlocks(text, folds);
      const use = queueKeyUsesRef.current.get(key.key);
      const sentMode =
        use?.kind === "sent" &&
        queueKeyServes(use, {
          address: scope.session,
          mode: use.request.mode,
          text: serializeBlocks(blocks),
        })
          ? use.request.mode
          : undefined;
      const persistedId = use && !sentMode ? freshQueueKey().key : key.key;
      const record = {
        version: 2 as const,
        id: persistedId,
        identity: scope.identity,
        project: scope.project,
        session: scope.session,
        ...(sentMode ? { sentMode } : {}),
        blocks,
        updatedAtMs: Date.now(),
      };
      memoryDraftsRef.current.set(scopeKey, record);
      if (!store) {
        setStorageUnavailable(true);
        return;
      }
      const ok = writeScopedDraft(store, scope, record);
      setStorageUnavailable(!ok);
    },
    [],
  );

  const readPendingForScope = useCallback((scope: DraftScope): PendingAgentEntry[] => {
    const store = preferredDraftStorage();
    const outboxKey = agentOutboxStorageKey(scope);
    if (!store) {
      return memoryPendingRef.current.get(outboxKey) ?? [];
    }
    const stored = readPendingAgentEntries(store, scope);
    if (stored.length > 0) return stored;
    // Only fall back to memory when storage failed to persist earlier.
    return readStoredText(store, outboxKey) === null
      ? (memoryPendingRef.current.get(outboxKey) ?? [])
      : [];
  }, []);

  const savePendingForScope = useCallback(
    (scope: DraftScope | null, next: PendingAgentEntry[]) => {
      if (!scope) {
        pendingSubmissionsRef.current = next;
        setPendingSubmissions(next);
        return;
      }
      const sameScope = next.filter(
        (e) =>
          e.identity === scope.identity &&
          e.project === scope.project &&
          e.session === scope.session,
      );
      const outboxKey = agentOutboxStorageKey(scope);
      if (sameScope.length === 0) {
        memoryPendingRef.current.delete(outboxKey);
      } else {
        memoryPendingRef.current.set(outboxKey, sameScope);
      }
      const store = preferredDraftStorage();
      if (!store) {
        if (sameScope.length > 0) setStorageUnavailable(true);
      } else {
        const ok = writePendingAgentEntries(store, scope, sameScope);
        if (!ok) setStorageUnavailable(true);
      }
      // Never clobber global UI state/ref when the user switched to another scope mid-flight.
      const active = activeScopeRef.current;
      if (active && draftStorageKey(active) === draftStorageKey(scope)) {
        pendingSubmissionsRef.current = sameScope;
        setPendingSubmissions(sameScope);
      }
    },
    [],
  );

  const updatePendingEntryInScope = useCallback(
    (
      scope: DraftScope,
      key: string,
      transform: (entry: PendingAgentEntry) => PendingAgentEntry | null,
    ) => {
      const latest = readPendingForScope(scope);
      const updated: PendingAgentEntry[] = [];
      for (const item of latest) {
        if (item.key !== key) {
          updated.push(item);
        } else {
          const next = transform(item);
          if (next) updated.push(next);
        }
      }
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
    (
      text: string,
      folds: FoldedPaste[],
      key: HeldQueueKey,
    ) => {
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
    (saved: ReturnType<typeof parseScopedDraft>, scope: DraftScope) => {
      if (!saved) {
        applyDraftState("", [], freshQueueKey());
        return;
      }
      const { text, folds } = splitBlocks(saved.blocks);
      const knownUse = queueKeyUsesRef.current.get(saved.id);
      if (knownUse?.kind === "taken") {
        applyDraftState(text, folds, freshQueueKey());
        return;
      }
      if (saved.sentMode && !knownUse) {
        queueKeyUsesRef.current.set(saved.id, {
          kind: "sent",
          request: {
            address: scope.session,
            mode: saved.sentMode,
            text: serializeBlocks(saved.blocks),
          },
        });
      }
      applyDraftState(text, folds, { origin: "auto", key: saved.id });
    },
    [applyDraftState],
  );

  // Hydrate composer draft & pending outbox whenever scope or read-only status changes.
  // Never auto-sends restored drafts; never leaks drafts across identity/project/session.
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
      applyDraftState("", [], freshQueueKey());
      // Same-tab read-only downgrade: block any held pending entries so user can copy text,
      // while cross-account switches drop foreign entries cleanly.
      const sameSessionDowngrade =
        prevScope !== null &&
        selectedAddress !== null &&
        prevScope.session === selectedAddress &&
        (serverReadOnlyRefused || role.kind === "viewer");
      const nextPending =
        sameSessionDowngrade && pendingSubmissionsRef.current.length > 0
          ? pendingSubmissionsRef.current.map((entry) =>
              entry.state.kind === "pending"
                ? {
                    ...entry,
                    state: {
                      kind: "blocked_auth" as const,
                      reason: tr(
                        locale,
                        "当前会话已切换为只读，已阻止自动发送；可复制原文。",
                        "Session switched to read-only — auto-send blocked; copy original text.",
                      ),
                    },
                  }
                : entry,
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
    const saved =
      readScopedDraft(store, draftScope) ??
      memoryDraftsRef.current.get(draftStorageKey(draftScope)) ??
      null;
    restoreRecordIntoComposer(saved, draftScope);
    const restoredPending = readPendingForScope(draftScope);
    pendingSubmissionsRef.current = restoredPending;
    setPendingSubmissions(restoredPending);
  }, [draftScopeKey, composerReadOnly]);

  // Cross-tab draft & outbox sync via `storage` event (never auto-sends).
  useEffect(() => {
    if (!draftScope || composerReadOnly || typeof window === "undefined") return;
    const dKey = draftStorageKey(draftScope);
    const oKey = agentOutboxStorageKey(draftScope);
    const onStorage = (event: StorageEvent) => {
      if (event.key === dKey) {
        const incoming = parseScopedDraft(event.newValue, draftScope);
        if (!incoming) {
          queueKeyUsesRef.current = new Map();
          applyDraftState("", [], freshQueueKey());
          return;
        }
        if (incoming.updatedAtMs <= lastLocalEditAtRef.current) return;
        restoreRecordIntoComposer(incoming, draftScope);
      } else if (event.key === oKey) {
        const incoming = parsePendingAgentEntries(event.newValue, draftScope);
        pendingSubmissionsRef.current = incoming;
        setPendingSubmissions(incoming);
      }
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [draftScope, composerReadOnly, applyDraftState, restoreRecordIntoComposer]);

  // Persistent queue polling (suppressed completely on observe-only carriers)
  useEffect(() => {
    if (!selectedAddress || selectedObserveOnly) {
      setQueueState({ kind: "idle" });
      return;
    }
    let cancelled = false;
    let inFlight = false;
    let controller: AbortController | null = null;
    const tick = async () => {
      if (pageHidden(document) || inFlight) return;
      inFlight = true;
      controller = new AbortController();
      try {
        await refreshQueueOnce(
          selectedAddress,
          queueIncludeClosed,
          false,
          controller.signal,
        );
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") {
          return;
        }
      } finally {
        if (!cancelled) inFlight = false;
      }
    };
    const onVisibility = () => {
      if (!pageHidden(document)) void tick();
    };
    void tick();
    const timer = window.setInterval(() => void tick(), QUEUE_POLL_MS);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [
    selectedAddress,
    selectedObserveOnly,
    queueIncludeClosed,
    refreshSeq,
    refreshQueueOnce,
  ]);
  const capabilities = useMemo(() => {
    const evaluated = evaluateActionCapabilities(
      role,
      serverReadOnlyRefused,
      snapshotState,
      selectedAddress,
    );
    return staleGuardAddress !== null && staleGuardAddress === selectedAddress
      ? withStaleGuard(evaluated)
      : evaluated;
  }, [
    role,
    serverReadOnlyRefused,
    snapshotState,
    selectedAddress,
    staleGuardAddress,
  ]);

  // A composer action that waits its turn on the chain behind an earlier
  // action's reload. Until that turn comes the composer takes no second one:
  // two clicks on Send never become two submissions of one draft.
  const [composerWaiting, setComposerWaiting] = useState(false);
  const actionSubmitting = actionState.kind === "submitting" || composerWaiting;

  // What the callbacks below read when they run, not when they were created.
  const liveContext = { role, serverReadOnlyRefused, locale };
  const liveContextRef = useRef(liveContext);
  liveContextRef.current = liveContext;

  // Every TuiAction of this view is one link of this chain: the request, then
  // the reload of the screen it was aimed at. A Direct Keyboard batch binds
  // its guard only when its turn comes, so it never overtakes a composer
  // action and always sees the screen that action left behind.
  const [serialized] = useState(createActionChain);

  /** Send one action; true when the terminal took it. Rejects when the request
   * got no answer, after leaving `submitting` so the composer stays usable. */
  const postAction = useCallback(
    async (targetAddress: string, action: TuiAction): Promise<boolean> => {
      const settleUnshown = (next: ActionSubmissionState) =>
        setActionState((curr) =>
          curr.kind === "submitting" && curr.address === targetAddress
            ? next
            : curr,
        );
      setActionState({ kind: "submitting", address: targetAddress, action });
      const epoch = selectionEpochRef.current;
      let res: Awaited<ReturnType<typeof postGlobalAgentAction>>;
      try {
        res = await postGlobalAgentAction(targetAddress, action);
      } catch (cause) {
        settleUnshown({
          kind: "failed",
          address: targetAddress,
          message: `${tr(
            liveContextRef.current.locale,
            "请求未完成",
            "The request did not complete",
          )}: ${cause instanceof Error && cause.message ? cause.message : String(cause)}`,
        });
        throw cause;
      }
      // Answered, taken or refused: the screen the held snapshot shows may be
      // gone. Its guard binds nothing until a fetch that starts from here on
      // lands, whether or not this action's own reload is the one.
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

      if (res.error.kind === "forbidden_readonly") {
        setServerReadOnlyRefused(true);
      }

      setActionState((curr) =>
        reduceAction(curr, {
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

  /** Reload the screen an answered action was aimed at; true when a snapshot
   * arrived. A refused action reloads too: a guard mismatch means the screen
   * moved, and the next action must bind to where it moved to. */
  const refreshAfterAction = useCallback(
    async (targetAddress: string): Promise<boolean> => {
      if (selectedRef.current !== targetAddress) return false;
      const epoch = selectionEpochRef.current;
      const refreshCtrl = new AbortController();
      void refreshEventsOnce(targetAddress, false, refreshCtrl.signal).catch(
        () => undefined,
      );
      try {
        const res = await refreshSnapshotOnce(
          targetAddress,
          true,
          refreshCtrl.signal,
        );
        return res.ok;
      } catch {
        if (selectionEpochRef.current !== epoch) return false;
        setActionState((curr) =>
          reduceAction(curr, {
            type: "conflict_snapshot_refresh_failed",
            address: targetAddress,
          }),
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

  /** What an action sent to `address` right now would be bound to: the newest
   * snapshot held for it, without its guard while the reload owed after an
   * answered action has not landed. */
  const capabilitiesNow = useCallback(
    (address: string): ActionCapabilities =>
      capabilitiesOfLatestSnapshot(
        liveContextRef.current.role,
        liveContextRef.current.serverReadOnlyRefused,
        latestSnapshotRef.current,
        address,
        answeredSeqRef.current.get(address) ?? 0,
      ),
    [],
  );

  /** Send a composer action for the terminal on show; true when the terminal
   * took it. `build` gets the capabilities of the newest snapshot when the
   * action's turn on the chain comes: a click made while an earlier action's
   * reload is still out is bound to the screen that reload brings. If that
   * reload failed, a guarded action is not sent at all: `build` is refused
   * the guard, and the stale guard goes on show. An action is void once the
   * selection it was clicked in has ended, even if its terminal is selected
   * again by the time its turn comes. `taken` runs once the terminal has
   * taken the action, before its reload, and only in the selection the action
   * was clicked in: like its result, what the action consumed is released
   * there or not at all. */
  const dispatchAction = useCallback(
    (
      targetAddress: string,
      build: (capabilities: ActionCapabilities) => BuiltAction,
      taken?: () => void,
    ): Promise<boolean> => {
      const clickedInEpoch = selectionEpochRef.current;
      setComposerWaiting(true);
      return dispatchSerializedAction(
        actionPorts,
        targetAddress,
        () => {
          // Its turn has come: from here `postAction` says what is in flight.
          setComposerWaiting(false);
          if (
            !mountedRef.current ||
            selectionEpochRef.current !== clickedInEpoch ||
            selectedRef.current !== targetAddress
          ) {
            return null;
          }
          const built = build(capabilitiesNow(targetAddress));
          if (built.ok) return built.action;
          if (built.staleGuard) {
            showStaleGuard(targetAddress);
          } else {
            setActionState({
              kind: "failed",
              address: targetAddress,
              message: built.message,
            });
          }
          return null;
        },
        taken &&
          (() => {
            if (mountedRef.current && selectionEpochRef.current === clickedInEpoch) {
              taken();
            }
          }),
      )
        // A request with no answer was already shown by `postAction`.
        .catch(() => false);
    },
    [actionPorts, capabilitiesNow, showStaleGuard],
  );

  /** One-click TUI choice from the screen panel. The chord sequence is
   * resolved by the pure helper against the exact snapshot the choice was
   * rendered from (footer digit+Enter or a contiguous-menu arrow walk); the
   * dispatch then pins that snapshot's guard inside the serialized chain, so
   * a reload/poll that moved the menu before the action's turn refuses with
   * no POST instead of answering the new screen with the old chords. */
  // Stable across the screen panel's frequent re-renders (every snapshot poll).
  const handleChoiceClick = useStableCallback((choice: TuiChoice) => {
    if (!selectedAddress || actionSubmitting || composerReadOnly) return;
    const targetAddress = selectedAddress;
    const clickedSnapshot =
      activeSnapshot !== null && activeSnapshot.address === targetAddress
        ? activeSnapshot
        : null;
    if (clickedSnapshot === null) return;
    const clickedGuard = clickedSnapshot.guard;
    const chords = choiceClickChords(clickedSnapshot, choice);
    if (chords === null) {
      setActionState({
        kind: "failed",
        address: targetAddress,
        message: tr(
          locale,
          "无法从当前选中项推算方向键序列，请直接在终端内操作。",
          "Cannot derive arrow chords from the current selection; interact directly in the terminal.",
        ),
      });
      return;
    }
    const screenChangedMessage = tr(
      locale,
      "点击时的选项画面已变化，该选择未发送；请按当前画面重新点击或直接在终端内操作。",
      "The choice screen at click time has changed; the choice was not sent. Click it again on the updated screen or interact directly in the terminal.",
    );
    void dispatchAction(targetAddress, (fresh) => {
      const pinRefusal = pinnedGuardRefusal(
        fresh,
        clickedGuard,
        screenChangedMessage,
      );
      if (pinRefusal !== null) return pinRefusal;
      return buildSendKeysAction({ keys: chords, useGuard: true, capabilities: fresh });
    });
  });

  const handleInterrupt = async () => {
    if (
      !selectedAddress ||
      actionSubmitting ||
      composerReadOnly ||
      capabilities.terminalExited
    ) {
      return;
    }
    await dispatchAction(selectedAddress, () => ({
      ok: true,
      action: { action: "interrupt", timeout_ms: 5_000 },
    }));
  };

  const refreshAfterQueueMutation = useCallback(
    (targetAddress: string, includeSnapshotAndEvents: boolean) => {
      const ctrl = new AbortController();
      void refreshQueueOnce(
        targetAddress,
        queueIncludeClosedRef.current,
        true,
        ctrl.signal,
      ).catch(() => undefined);
      if (includeSnapshotAndEvents) {
        void refreshSnapshotOnce(targetAddress, true, ctrl.signal).catch(
          () => undefined,
        );
        void refreshEventsOnce(targetAddress, false, ctrl.signal).catch(
          () => undefined,
        );
      }
    },
    [refreshQueueOnce, refreshSnapshotOnce, refreshEventsOnce],
  );

  const handleQueueMutationFailure = useCallback(
    (
      targetAddress: string,
      op:
        | "dispatch"
        | "edit"
        | "cancel"
        | "reorder"
        | "promote"
        | "requeue"
        | "drain",
      error: AgentHttpError,
    ) => {
      if (error.kind === "forbidden_readonly") {
        setServerReadOnlyRefused(true);
      }
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "failed",
          address: targetAddress,
          op,
          error,
        }),
      );
      // A refused delivery may still have reached the terminal (a guard
      // mismatch says its screen moved; a steer may have interrupted before
      // it failed): its answer marked the snapshot, and this is the reload.
      if (op === "dispatch" || op === "drain" || op === "promote") {
        const ctrl = new AbortController();
        void refreshSnapshotOnce(targetAddress, true, ctrl.signal).catch(
          () => undefined,
        );
      }
    },
    [refreshSnapshotOnce],
  );

  /** Fold one item the server returned into the list on show. */
  const upsertQueueItem = (address: string, item: AgentQueueItem) => {
    setQueueState((curr) =>
      reduceAgentQueue(curr, {
        type: "item_upserted",
        address,
        item,
        nowMs: Date.now(),
      }),
    );
  };

  /** Put a queue mutation on show as running; its answer replaces this. */
  const beginQueueMutation = (address: string, op: QueueMutationOp) => {
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, { type: "started", address, op }),
    );
  };

  /** Put a queue mutation on show as done with `message`. */
  const succeedQueueMutation = (
    address: string,
    op: QueueMutationOp,
    message: string,
  ) => {
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "succeeded",
        address,
        op,
        message,
        nowMs: Date.now(),
      }),
    );
  };

  /** A queue request that can deliver (a dispatch, a drain, a promote) got its
   * answer; true when the selection it was sent in, `epoch`, is still on show
   * and the answer is its to report.
   *
   * In any selection, an answer that may have reached the terminal leaves the
   * snapshot held from before it, exactly as after a TuiAction. A selection
   * that has ended reports nothing of the answer and so starts no reload; if
   * its terminal is on show again, the screen read there is reloaded here. */
  const deliveryAnswerIsShown = (
    targetAddress: string,
    epoch: number,
    res: Parameters<typeof queueAnswerTouchedTerminal>[0],
  ): boolean => {
    const touched = queueAnswerTouchedTerminal(res);
    if (touched) markAnswered(targetAddress);
    if (selectionEpochRef.current === epoch) return true;
    if (touched && selectedRef.current === targetAddress) {
      void refreshSnapshotOnce(
        targetAddress,
        true,
        new AbortController().signal,
      ).catch(() => undefined);
    }
    return false;
  };

  /** A queue request that was not sent. A stale guard goes on show as what it
   * is; any other refusal is the request's own failure. */
  const refuseQueueRequest = (
    targetAddress: string,
    op: "dispatch" | "drain" | "promote",
    refusal: BuildRefusal,
  ) => {
    if (refusal.staleGuard) {
      showStaleGuard(targetAddress);
      return;
    }
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "failed",
        address: targetAddress,
        op,
        error: { kind: "bad_request", message: refusal.message },
      }),
    );
  };

  /** The server took the dispatch that left with `sent`: its key is spent, in
   * whatever selection the answer lands, whoever put the key there. A composer
   * that still holds it gets a fresh key of the view's own, so no later click
   * carries the spent one by accident; a key put there since stays, and so
   * does the same key typed in again. */
  const retireQueueKey = (sent: HeldQueueKey) => {
    queueKeyUsesRef.current.set(sent.key, { kind: "taken" });
    const fresh = freshQueueKey();
    setHeldQueueKey((curr) => {
      if (curr === sent || (curr.origin === "auto" && curr.key === sent.key)) {
        heldQueueKeyRef.current = fresh;
        return fresh;
      }
      return curr;
    });
  };

  // Flush explicitly submitted pending agent messages on reconnect/retry,
  // checking target and authorization invariants before every send (#739).
  const flushPendingSubmissions = useStableCallback(async () => {
    if (composerReadOnly) return;
    if (flushingPendingRef.current) {
      flushPendingAgainRef.current = true;
      return;
    }
    const scope = activeScopeRef.current;
    if (!scope || discovery.kind !== "ready") return;
    const scopeKey = draftStorageKey(scope);
    const candidates = readPendingForScope(scope).filter((e) => e.state.kind === "pending");
    if (candidates.length === 0) return;
    flushingPendingRef.current = true;
    try {
      const terminalPresent = selectedSummary !== null && selectedSummary.address === scope.session;
      for (const entry of candidates) {
        const activeNow = activeScopeRef.current;
        if (!activeNow || draftStorageKey(activeNow) !== scopeKey) break;
        const targetCheck = checkAgentDeliveryTarget(
          entry,
          activeNow,
          currentOwnerSession,
          terminalPresent,
        );
        if (!targetCheck.ok) {
          updatePendingEntryInScope(scope, entry.key, (curr) => ({
            ...curr,
            state: { kind: targetCheck.kind, reason: targetCheck.reason },
          }));
          continue;
        }
        const epoch = selectionEpochRef.current;
        const res = await postGlobalAgentQueueDispatch(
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
          const classified = classifyPendingAgentError(res.error);
          if (classified === "retry") {
            updatePendingEntryInScope(scope, entry.key, (curr) => ({
              ...curr,
              attempts: curr.attempts + 1,
              lastError: res.error.message,
            }));
          } else {
            updatePendingEntryInScope(scope, entry.key, (curr) => ({
              ...curr,
              attempts: curr.attempts + 1,
              lastError: res.error.message,
              state: { kind: classified, reason: res.error.message },
            }));
          }
        }
        if (!mountedRef.current || !deliveryAnswerIsShown(entry.session, epoch, res)) return;
        const scopeAfter = activeScopeRef.current;
        if (!scopeAfter || draftStorageKey(scopeAfter) !== scopeKey) return;
        if (res.ok) {
          const { item, dispatched, replayed } = res.data;
          setQueueNowMs(Date.now());
          upsertQueueItem(entry.session, item);
          const replayNote = replayed
            ? tr(locale, " · 重复提交已合并", " · duplicate merged")
            : "";
          const summaryMsg = dispatched
            ? tr(locale, `#${item.id} 已送达${replayNote}`, `#${item.id} delivered${replayNote}`)
            : tr(locale, `#${item.id} 已加入队列${replayNote}`, `#${item.id} queued${replayNote}`);
          succeedQueueMutation(entry.session, "dispatch", summaryMsg);
          refreshAfterQueueMutation(entry.session, true);
        } else {
          const classified = classifyPendingAgentError(res.error);
          if (classified === "retry") break;
          if (res.error.kind === "forbidden_readonly") {
            setServerReadOnlyRefused(true);
          }
        }
      }
    } finally {
      flushingPendingRef.current = false;
      if (flushPendingAgainRef.current) {
        flushPendingAgainRef.current = false;
        if (mountedRef.current) {
          queueMicrotask(() => void flushPendingSubmissions());
        }
      }
    }
  });

  useEffect(() => {
    if (composerReadOnly || discovery.kind !== "ready") return;
    if (pendingSubmissionsRef.current.some((e) => e.state.kind === "pending")) {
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
    const unsubLive = live.subscribe((signal) => {
      if (signal.kind === "ready") retry();
    });
    return () => {
      window.removeEventListener("online", retry);
      document.removeEventListener("visibilitychange", onVisible);
      unsubLive();
    };
  }, [flushPendingSubmissions]);

  const handleRecoverPending = useCallback(
    (entry: PendingAgentEntry) => {
      const scope = activeScopeRef.current;
      const { text, folds } = splitBlocks(entry.blocks);
      const fresh = freshQueueKey();
      heldQueueKeyRef.current = fresh;
      setHeldQueueKey(fresh);
      lastLocalEditAtRef.current = Date.now();
      textDraft.set(text);
      textDraftRef.current = text;
      setComposerFolds(folds);
      composerFoldsRef.current = folds;
      persistScopedDraftNow(scope, text, folds, fresh);
      const entryScope: DraftScope = {
        identity: entry.identity,
        project: entry.project,
        session: entry.session,
      };
      updatePendingEntryInScope(entryScope, entry.key, () => null);
    },
    [textDraft.set, persistScopedDraftNow, updatePendingEntryInScope],
  );

  const handleDiscardPending = useCallback(
    (key: string) => {
      const target = pendingSubmissionsRef.current.find((e) => e.key === key);
      const remaining = pendingSubmissionsRef.current.filter((e) => e.key !== key);
      pendingSubmissionsRef.current = remaining;
      setPendingSubmissions(remaining);
      if (target) {
        const entryScope: DraftScope = {
          identity: target.identity,
          project: target.project,
          session: target.session,
        };
        updatePendingEntryInScope(entryScope, key, () => null);
      } else if (activeScopeRef.current) {
        updatePendingEntryInScope(activeScopeRef.current, key, () => null);
      }
    },
    [updatePendingEntryInScope],
  );

  const handleQueueDispatch = async (route: FollowUpRoute) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly) return;
    const targetAddress = selectedAddress;
    const scope = activeScopeRef.current;
    const targetOwnerSession = currentOwnerSession;
    const targetPrincipal = expectedPrincipal;
    const freshCaps = capabilitiesNow(targetAddress);
    // Auto-route by execution state: durable queue when exited, otherwise
    // auto, or steer when the operator asked for the opposite of waiting.
    const queueMode: AgentQueueMode = routeQueueMode(route, freshCaps.terminalExited);
    const sentText = textDraft.text;
    const sentFolds = composerFolds;
    const blocks = draftBlocks(sentText, sentFolds);
    const identity: QueueRequestIdentity = {
      address: targetAddress,
      mode: queueMode,
      text: serializeBlocks(blocks),
    };
    // A key the operator typed leaves as typed. A key of the view's own leaves
    // with this request only if it serves it: one sent as another request, or
    // one the server took, is replaced here, where the request leaves. One sent
    // as this very request stays: that is a retry, and the server replays it.
    const leaving = queueKeyLeaving(
      heldQueueKey,
      queueKeyUsesRef.current,
      identity,
    );
    if (leaving !== heldQueueKey) {
      heldQueueKeyRef.current = leaving;
      setHeldQueueKey(leaving);
    }
    const built = buildQueueDispatchRequest({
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
    queueKeyUsesRef.current.set(leaving.key, {
      kind: "sent",
      request: identity,
    });
    // Persist the in-flight key before dispatching so an unload before response
    // restores the exact retry key without auto-sending (#718).
    persistScopedDraftNow(scope, sentText, sentFolds, leaving);
    const draftVersion = textDraft.version();
    beginQueueMutation(targetAddress, "dispatch");
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueueDispatch(
      targetAddress,
      built.request,
      undefined,
      {
        expectedPrincipal: targetPrincipal,
        expectedTargetSession: targetOwnerSession,
      },
    );
    if (res.ok) retireQueueKey(leaving);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      const { item, dispatched, replayed } = res.data;
      setQueueNowMs(Date.now());
      upsertQueueItem(targetAddress, item);
      const replayNote = replayed
        ? tr(locale, " · 重复提交已合并", " · duplicate merged")
        : "";
      const summaryMsg = dispatched
        ? tr(locale, `#${item.id} 已送达${replayNote}`, `#${item.id} delivered${replayNote}`)
        : tr(locale, `#${item.id} 已加入队列${replayNote}`, `#${item.id} queued${replayNote}`);
      succeedQueueMutation(targetAddress, "dispatch", summaryMsg);
      // Only the draft that was dispatched: one typed since stays.
      if (textDraft.release(draftVersion) && composerFoldsRef.current === sentFolds) {
        textDraftRef.current = "";
        setComposerFolds([]);
        composerFoldsRef.current = [];
        persistScopedDraftNow(scope, "", [], heldQueueKeyRef.current);
      }
      refreshAfterQueueMutation(targetAddress, true);
    } else {
      const kind = classifyPendingAgentError(res.error);
      if (kind === "retry" && scope) {
        const nextEntry: PendingAgentEntry = {
          key: leaving.key,
          identity: scope.identity,
          project: scope.project,
          session: scope.session,
          ownerSession: targetOwnerSession,
          expectedPrincipal: targetPrincipal,
          mode: queueMode,
          blocks,
          text: identity.text,
          createdAtMs: Date.now(),
          attempts: 1,
          lastError: res.error.message,
          state: { kind: "pending" },
        };
        const nextList = [
          ...readPendingForScope(scope).filter((e) => e.key !== leaving.key),
          nextEntry,
        ];
        savePendingForScope(scope, nextList);
        const fresh = freshQueueKey();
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

  const handleQueueDrain = async () => {
    if (
      !selectedAddress ||
      queueSubmitting ||
      composerReadOnly ||
      capabilities.terminalExited
    ) {
      return;
    }
    const targetAddress = selectedAddress;
    const guard = buildQueueGuardFields("none", capabilitiesNow(targetAddress));
    if (!guard.ok) {
      refuseQueueRequest(targetAddress, "drain", guard);
      return;
    }
    const req: AgentQueueDrainRequest = guard.fields;
    beginQueueMutation(targetAddress, "drain");
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueueDrain(targetAddress, req);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      const { drained, reason, item } = res.data;
      setQueueNowMs(Date.now());
      if (item) {
        upsertQueueItem(targetAddress, item);
      }
      const msg = drained
        ? tr(
            locale,
            `已送出下一条${item ? ` #${item.id}` : ""}`,
            `Sent the next item${item ? ` #${item.id}` : ""}`,
          )
        : reason === "empty"
          ? tr(locale, "队列里没有等待的指令", "Nothing is waiting in the queue")
          : tr(
              locale,
              `暂未送出${item ? ` #${item.id}` : ""}${reason ? `（${reason}）` : ""}`,
              `Not sent yet${item ? ` #${item.id}` : ""}${reason ? ` (${reason})` : ""}`,
            );
      succeedQueueMutation(targetAddress, "drain", msg);
      refreshAfterQueueMutation(targetAddress, true);
    } else {
      handleQueueMutationFailure(targetAddress, "drain", res.error);
    }
  };

  const handleQueueEditSave = async (id: number) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly) return;
    const targetAddress = selectedAddress;
    const draftVersion = editDraft.version();
    beginQueueMutation(targetAddress, "edit");
    const epoch = selectionEpochRef.current;
    const res = await patchGlobalAgentQueueItem(
      targetAddress,
      id,
      editDraft.text,
    );
    if (selectionEpochRef.current !== epoch) return;
    if (res.ok) {
      // The editor closes on the text it saved; one typed since stays open.
      if (editDraft.release(draftVersion)) setEditingItemId(null);
      upsertQueueItem(targetAddress, res.data);
      succeedQueueMutation(targetAddress, "edit", tr(locale, `已保存队列项 #${id}`, `Updated queue item #${id}`));
      refreshAfterQueueMutation(targetAddress, false);
    } else {
      handleQueueMutationFailure(targetAddress, "edit", res.error);
    }
  };

  const handleQueueCancel = async (id: number) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly) return;
    const targetAddress = selectedAddress;
    beginQueueMutation(targetAddress, "cancel");
    const epoch = selectionEpochRef.current;
    const res = await deleteGlobalAgentQueueItem(targetAddress, id);
    if (selectionEpochRef.current !== epoch) return;
    if (res.ok) {
      if (editingItemId === id) {
        setEditingItemId(null);
        editDraft.set("");
      }
      if (requeueConfirmItemId === id) {
        setRequeueConfirmItemId(null);
      }
      upsertQueueItem(targetAddress, res.data);
      succeedQueueMutation(
        targetAddress,
        "cancel",
        tr(
        locale,
        `已取消队列项 #${id}`,
        `Cancelled queue item #${id}`,
        ),
      );
      refreshAfterQueueMutation(targetAddress, false);
    } else {
      handleQueueMutationFailure(targetAddress, "cancel", res.error);
    }
  };

  const handleQueueReorder = async (
    id: number,
    direction: ReorderDirection,
  ) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly || !queueData) return;
    const target = computeReorderTargetBeforeId(queueData.items, id, direction);
    if (!target.ok) return;
    const targetAddress = selectedAddress;
    beginQueueMutation(targetAddress, "reorder");
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueueReorder(
      targetAddress,
      id,
      target.beforeId,
    );
    if (selectionEpochRef.current !== epoch) return;
    if (res.ok) {
      setQueueState((curr) =>
        reduceAgentQueue(curr, {
          type: "items_replaced",
          address: targetAddress,
          items: res.data.items,
          nowMs: Date.now(),
        }),
      );
      succeedQueueMutation(
        targetAddress,
        "reorder",
        tr(
        locale,
        `已调整 #${res.data.item.id} 的顺序`,
        `Moved #${res.data.item.id}`,
        ),
      );
      refreshAfterQueueMutation(targetAddress, false);
    } else {
      handleQueueMutationFailure(targetAddress, "reorder", res.error);
    }
  };

  const handleQueuePromote = async (id: number) => {
    if (
      !selectedAddress ||
      queueSubmitting ||
      composerReadOnly ||
      capabilities.terminalExited
    ) {
      return;
    }
    const targetAddress = selectedAddress;
    const guard = buildQueueGuardFields("none", capabilitiesNow(targetAddress));
    if (!guard.ok) {
      refuseQueueRequest(targetAddress, "promote", guard);
      return;
    }
    const req: AgentQueuePromoteRequest = guard.fields;
    beginQueueMutation(targetAddress, "promote");
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueuePromote(targetAddress, id, req);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      setQueueNowMs(Date.now());
      upsertQueueItem(targetAddress, res.data.item);
      succeedQueueMutation(
        targetAddress,
        "promote",
        res.data.dispatched
        ? tr(
        locale,
        `#${id} 已插队并送达`,
        `#${id} moved up and delivered`,
        )
        : tr(locale, `#${id} 已插到最前`, `#${id} moved to the front`),
      );
      refreshAfterQueueMutation(targetAddress, true);
    } else {
      handleQueueMutationFailure(targetAddress, "promote", res.error);
    }
  };

  const handleQueueRequeue = async (id: number) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly) return;
    if (requeueConfirmItemId !== id) {
      setRequeueConfirmItemId(id);
      return;
    }
    setRequeueConfirmItemId(null);
    const targetAddress = selectedAddress;
    beginQueueMutation(targetAddress, "requeue");
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueueRequeue(targetAddress, id);
    if (selectionEpochRef.current !== epoch) return;
    if (res.ok) {
      upsertQueueItem(targetAddress, res.data);
      succeedQueueMutation(
        targetAddress,
        "requeue",
        tr(
        locale,
        `#${id} 已重新排队（可能重复送达）`,
        `#${id} requeued (may be delivered twice)`,
        ),
      );
      refreshAfterQueueMutation(targetAddress, false);
    } else {
      handleQueueMutationFailure(targetAddress, "requeue", res.error);
    }
  };

  const statusPill = useMemo(
    () =>
      activeSnapshot
        ? primaryAgentStatus({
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

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={
          <>
            <SquareTerminal
              size={16}
              className="shrink-0 text-muted-foreground"
            />
            <h1 className="truncate text-body font-semibold text-foreground">
              Agents
            </h1>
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
                    : tr(locale, "服务端拒绝了变更（只读会话）", "The server refused changes (read-only session)")
                }
              >
                {tr(locale, "只读", "Read-only")}
                {role.kind === "viewer"
                  ? ` · ${relativeTime(role.expiresAtMs, locale)}`
                  : ""}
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
                {tr(
                  locale,
                  `运行 ${roster.agents.filter((r) => r.agent.status?.kind === "working").length}`,
                  `Working ${roster.agents.filter((r) => r.agent.status?.kind === "working").length}`,
                )}
              </Badge>
              {roster.agents.some((r) => r.agent.status?.kind === "needs_owner") && (
                <Badge tone="warning">
                  {tr(
                    locale,
                    `等你处理 ${roster.agents.filter((r) => r.agent.status?.kind === "needs_owner").length}`,
                    `Need you ${roster.agents.filter((r) => r.agent.status?.kind === "needs_owner").length}`,
                  )}
                </Badge>
              )}
            </>
          )}
          <Badge tone="info">
            {tr(
              locale,
              `终端 ${visibleAgentsForRole(rawAgents, role).length}`,
              `Terminals ${visibleAgentsForRole(rawAgents, role).length}`,
            )}
          </Badge>
        </div>

        {availableMachines.length > 0 && (
          <div className="flex flex-wrap items-center gap-1">
            <button
              type="button"
              onClick={() => setMachineFilter("all")}
              className={cx(chip(activeMachineFilter === "all"), FOCUS_RING)}
            >
              {tr(locale, "全部主机", "All hosts")} ({visibleAgentsForRole(rawAgents, role).length})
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
              {/* Native button with the legacy ui.tsx Button's exact classes:
                  that primitive only forwards children/onClick/title/className
                  and would drop the data-mobile-back E2E hook (J-UI-09d). */}
              <button
                type="button"
                data-mobile-back=""
                onClick={() => setMobileDetailOpen(false)}
                className={cx(
                  "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control bg-surface px-2.5 text-caption font-medium text-muted-foreground shadow-hairline transition-[color,box-shadow,background-color] hover:bg-surface-hover hover:text-foreground hover:shadow-raised focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring",
                  "pointer-coarse:h-9",
                )}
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
                <ShieldAlert
                  size={18}
                  className="mt-0.5 shrink-0 text-destructive"
                />
                <div className="space-y-1">
                  <h2 className="text-body font-semibold text-foreground">
                    {tr(locale, "无权查看外部终端", "External terminals are not visible to you")}
                  </h2>
                  <p className="text-caption text-destructive">
                    {scopedSnapshotState.message}
                  </p>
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
              <p className="text-caption text-destructive">
                {scopedSnapshotState.message}
              </p>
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
            // Cards keep their height and the pane scrolls; only the screen
            // grows into spare room, never below its own minimum.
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
                onDismissQueueMutationState={() =>
                  setQueueMutationState({ kind: "idle" })
                }
                queueKey={heldQueueKey.key}
                onRegenerateQueueKey={() => {
                  const fresh = freshQueueKey();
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
                  const item = latestRecallableQueueItem(queueData?.items ?? [], editingItemId);
                  if (item === null) return;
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
                expanded={observabilityExpanded ?? isSnapshotVisuallyBlank(activeSnapshot)}
                onToggleExpanded={() =>
                  setObservabilityExpanded(!(observabilityExpanded ?? isSnapshotVisuallyBlank(activeSnapshot)))
                }
              />
            </div>
          )}
        </section>
      </div>
    </main>
  );
}
