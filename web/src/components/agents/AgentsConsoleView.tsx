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
  type KeyboardEvent,
} from "react";

import {
  buildQueueDispatchRequest,
  buildQueueGuardFields,
  buildSendKeysAction,
  buildSendTextAction,
  capabilitiesOfLatestSnapshot,
  computeReorderTargetBeforeId,
  createActionChain,
  DEFAULT_AGENT_EVENTS_LIMIT,
  DEFAULT_QUEUE_LIST_LIMIT,
  defaultSendPolicyMode,
  describeAgentHealth,
  describeDirectKeyNotice,
  describeSessionDiscovery,
  directKeyboardSupport,
  directKeyFromEvent,
  directKeyToAction,
  dispatchSerializedAction,
  drainDirectKeyQueue,
  EMPTY_DIRECT_KEY_QUEUE,
  enqueueDirectKey,
  evaluateActionCapabilities,
  eventsDataFromState,
  freshQueueKey,
  isStaleSnapshotFetch,
  parseKeyChordList,
  parseStyledLine,
  queueAnswerTouchedTerminal,
  queueKeyLeaving,
  queueListFromState,
  reduceAction,
  reduceAgentEvents,
  reduceAgentQueue,
  reduceDiscovery,
  reduceEventsSync,
  reduceQueueMutation,
  reduceSnapshot,
  resetDirectKeyQueue,
  snapshotFromState,
  snapshotPredatesAction,
  visibleAgentsForRole,
  withStaleGuard,
  type ActionSubmissionState,
  type ActionCapabilities,
  type BuildRefusal,
  type AgentDiscoveryState,
  type AgentEventsLoadState,
  type AgentHttpError,
  type AgentQueueDrainRequest,
  type AgentQueueLoadState,
  type AgentQueueMode,
  type AgentQueuePromoteRequest,
  type DirectKeyNotice,
  type DiscoveredTerminal,
  type EventsSyncState,
  type HeldQueueKey,
  type LatestSnapshot,
  type QueueGuardOption,
  type QueueKeyUse,
  type QueueMutationState,
  type QueueRequestIdentity,
  type ReorderDirection,
  type SendPolicyMode,
  type SerializedActionPorts,
  type SnapshotLoadState,
  type TuiAction,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import {
  deleteGlobalAgentQueueItem,
  fetchGlobalAgentEvents,
  fetchGlobalAgentQueue,
  fetchGlobalAgentQueueItem,
  fetchGlobalAgentSnapshot,
  fetchGlobalAgents,
  patchGlobalAgentQueueItem,
  postGlobalAgentAction,
  postGlobalAgentEventsSync,
  postGlobalAgentQueueDispatch,
  postGlobalAgentQueueDrain,
  postGlobalAgentQueuePromote,
  postGlobalAgentQueueReorder,
  postGlobalAgentQueueRequeue,
} from "../../agentRuntimeApi";
import { relativeTime } from "../../format";
import type { SessionRole } from "../../token.ts";
import { pageHidden } from "../../validated";
import {
  Button,
  Card,
  EmptyState,
  FOCUS_RING,
  PageHeader,
  chip,
  cx,
  tr,
  useLocale,
} from "../ui";
import { Badge } from "../ui/badge";
import { AgentComposerPanel } from "./AgentComposerPanel";
import {
  DIRECT_KEY_NOTICE_MS,
  DISCOVERY_POLL_MS,
  EVENTS_POLL_MS,
  QUEUE_POLL_MS,
  SNAPSHOT_POLL_MS,
  matchesSearch,
  type ComposerTab,
  type OriginFilter,
} from "./agentConsoleHelpers";
import { AgentDiscoverySidebar } from "./AgentDiscoverySidebar";
import { AgentObservabilityCard } from "./AgentObservabilityCard";
import {
  AgentQueueInspectorCard,
  type InspectedQueueItemState,
} from "./AgentQueueInspectorCard";
import { AgentScreenPanel } from "./AgentScreenPanel";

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

function useDraft(): Draft {
  const [text, setText] = useState("");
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

interface AgentsConsoleViewProps {
  role: SessionRole;
  selectedAddress: string | null;
  onSelectAddress: (address: string | null) => void;
}

export function AgentsConsoleView({
  role,
  selectedAddress,
  onSelectAddress,
}: AgentsConsoleViewProps) {
  const [includeAll, setIncludeAll] = useState(false);
  const [originFilter, setOriginFilter] = useState<OriginFilter>("all");
  const [query, setQuery] = useState("");
  const [refreshSeq, setRefreshSeq] = useState(0);
  const [mobileDetailOpen, setMobileDetailOpen] = useState(
    () => selectedAddress !== null,
  );
  const [serverReadOnlyRefused, setServerReadOnlyRefused] = useState(false);

  const isReadOnly = role.kind === "viewer" || serverReadOnlyRefused;
  const { locale } = useLocale();

  const [discovery, setDiscovery] = useState<AgentDiscoveryState>(() => ({
    kind: "loading",
    includeAll,
  }));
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
  const [eventsSyncState, setEventsSyncState] = useState<EventsSyncState>({
    kind: "idle",
  });
  const [observabilityTab, setObservabilityTab] = useState<"events" | "procs">(
    "events",
  );
  const [observabilityExpanded, setObservabilityExpanded] = useState(true);
  const [actionState, setActionState] = useState<ActionSubmissionState>({
    kind: "idle",
  });

  // Opt-in: the viewport never takes keys until the operator turns this on.
  const [directKeyboard, setDirectKeyboard] = useState(false);
  const [viewportFocused, setViewportFocused] = useState(false);
  // What Direct Keyboard has to say (unsupported key, full queue, a key that
  // did not land). Its own state: `actionState` belongs to the action in
  // flight, whose result would otherwise overwrite the notice.
  const [directKeyNotice, setDirectKeyNotice] = useState<{
    address: string;
    notice: DirectKeyNotice;
  } | null>(null);
  // The terminal whose guard is on show as stale: an answered action moved
  // its screen and the snapshot held is from before it. Set when a reload
  // fails in that state, or when a guarded request is refused for it; cleared
  // by the first snapshot fetched after the action. While it is set the
  // rendered capabilities withhold the guard: every guarded control is
  // disabled with the reason, and one banner says how to recover. No reload
  // that is merely on its way sets it, so the controls do not flicker behind
  // every action.
  const [staleGuardAddress, setStaleGuardAddress] = useState<string | null>(
    null,
  );

  // Action & AR-4C queue composer inputs
  const [composerTab, setComposerTab] = useState<ComposerTab>("queue");
  const [queueMode, setQueueMode] = useState<AgentQueueMode>("auto");
  const [queueGuardOption, setQueueGuardOption] =
    useState<QueueGuardOption>("none");
  const [heldQueueKey, setHeldQueueKey] = useState<HeldQueueKey>(freshQueueKey);
  // Every idempotency key this view has sent a queue dispatch with, and what
  // became of it. A ref, read when a dispatch leaves: the key it carries is
  // judged against what has been sent by then, not against a render.
  const queueKeyUsesRef = useRef(new Map<string, QueueKeyUse>());
  const textDraft = useDraft();
  const [policyMode, setPolicyMode] =
    useState<SendPolicyMode>("only_if_guard");
  const [waitAfterSendMs, setWaitAfterSendMs] = useState<string>("");
  const chordDraft = useDraft();
  const [interruptConfirming, setInterruptConfirming] = useState(false);

  // Queue inspector interactive state
  const [drainConfirmForce, setDrainConfirmForce] = useState(false);
  const [editingItemId, setEditingItemId] = useState<number | null>(null);
  const editDraft = useDraft();
  const setEditDraft = editDraft.set;
  const [requeueConfirmItemId, setRequeueConfirmItemId] = useState<
    number | null
  >(null);
  const [queueNowMs, setQueueNowMs] = useState(() => Date.now());
  const [inspectedItem, setInspectedItem] =
    useState<InspectedQueueItemState | null>(null);

  const policyInitAddressRef = useRef<string | null>(null);
  const eventsCursorRef = useRef<{
    address: string | null;
    key: string | null;
  }>({
    address: selectedAddress,
    key: null,
  });
  const selectedRef = useRef<string | null>(selectedAddress);
  selectedRef.current = selectedAddress;
  const directKeyboardRef = useRef(directKeyboard);
  directKeyboardRef.current = directKeyboard;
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
    setEventsSyncState((curr) =>
      curr.kind === "idle" ||
      ("address" in curr && curr.address === selectedAddress)
        ? curr
        : { kind: "idle" },
    );
    setStaleGuardAddress((curr) => (curr === selectedAddress ? curr : null));
    setInterruptConfirming(false);
    setRequeueConfirmItemId(null);
    setEditingItemId(null);
    setEditDraft("");
    setDrainConfirmForce(false);
    setInspectedItem(null);
    if (selectedAddress === null) {
      setMobileDetailOpen(false);
      setSnapshotState({ kind: "idle" });
      setEventsState({ kind: "idle" });
      setQueueState({ kind: "idle" });
      eventsCursorRef.current = { address: null, key: null };
      policyInitAddressRef.current = null;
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
    if (!interruptConfirming) return;
    const timer = window.setTimeout(() => setInterruptConfirming(false), 4_000);
    return () => window.clearTimeout(timer);
  }, [interruptConfirming]);

  useEffect(() => {
    if (requeueConfirmItemId === null) return;
    const timer = window.setTimeout(
      () => setRequeueConfirmItemId(null),
      6_000,
    );
    return () => window.clearTimeout(timer);
  }, [requeueConfirmItemId]);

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

  const visibleAgents = useMemo(() => {
    const roleAgents = visibleAgentsForRole(rawAgents, role);
    return roleAgents.filter((agent) => {
      if (
        originFilter === "spawn_managed" &&
        agent.origin.kind !== "spawn_managed"
      ) {
        return false;
      }
      if (originFilter === "external" && agent.origin.kind !== "external") {
        return false;
      }
      return matchesSearch(agent, query);
    });
  }, [rawAgents, role, originFilter, query]);

  useEffect(() => {
    if (discovery.kind !== "ready") return;
    if (selectedAddress === null && discovery.agents.length > 0) {
      onSelectAddress(discovery.agents[0].address);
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
          setDirectKeyNotice((curr) =>
            curr !== null &&
            curr.address === address &&
            curr.notice.kind === "stopped" &&
            curr.notice.stop.kind === "stale_guard"
              ? null
              : curr,
          );
        }
        setSnapshotState((curr) =>
          reduceSnapshot(curr, {
            type: "fetch_succeeded",
            address,
            snapshot: res.data,
            nowMs: Date.now(),
          }),
        );
        if (policyInitAddressRef.current !== address) {
          policyInitAddressRef.current = address;
          setPolicyMode(defaultSendPolicyMode(res.data));
        }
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
    const timer = window.setInterval(() => void tick(), SNAPSHOT_POLL_MS);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [selectedAddress, refreshSeq, refreshSnapshotOnce]);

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

  // Persistent queue polling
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
  }, [selectedAddress, queueIncludeClosed, refreshSeq, refreshQueueOnce]);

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

  const healthMeta = useMemo(
    () =>
      eventsData
        ? describeAgentHealth(eventsData.summary.health, locale)
        : null,
    [eventsData, locale],
  );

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

  const visibleEventsSyncState: EventsSyncState =
    eventsSyncState.kind === "idle" ||
    (selectedAddress !== null && eventsSyncState.address === selectedAddress)
      ? eventsSyncState
      : { kind: "idle" };

  const queueSubmitting = queueMutationState.kind === "submitting";
  const eventsSyncing = eventsSyncState.kind === "syncing";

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

  // Direct Keyboard type-ahead. Keys pressed while a request is in flight wait
  // here instead of being dropped; one drain loop sends them oldest first.
  const directKeysRef = useRef(EMPTY_DIRECT_KEY_QUEUE);
  const directKeysDrainingRef = useRef(false);

  // The agent changed, Direct Keyboard went off, or the view is going away:
  // what was typed ahead is void in that very commit (a layout cleanup).
  useLayoutEffect(
    () => () => {
      directKeysRef.current = resetDirectKeyQueue(directKeysRef.current);
    },
    [selectedAddress, directKeyboard],
  );

  // The terminal screen Direct Keyboard captures in. React calls this with
  // null in the commit that takes the screen out of the document, whatever
  // the reason; the keys typed into it go with it, then and there.
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const attachViewport = useCallback((node: HTMLDivElement | null) => {
    viewportRef.current = node;
    if (node === null) {
      directKeysRef.current = resetDirectKeyQueue(directKeysRef.current);
    }
  }, []);

  /** Turn Direct Keyboard on or off. Off empties the queue here and now, not
   * only in the effect above, so a batch waiting its turn on the chain finds
   * nothing to send the moment the operator leaves. */
  const switchDirectKeyboard = (on: boolean) => {
    directKeyboardRef.current = on;
    if (!on) {
      directKeysRef.current = resetDirectKeyQueue(directKeysRef.current);
      setDirectKeyNotice(null);
    }
    setDirectKeyboard(on);
  };

  // A notice fades by itself; no action result ever clears or replaces it.
  useEffect(() => {
    if (!directKeyNotice) return;
    const timer = window.setTimeout(
      () =>
        setDirectKeyNotice((curr) => (curr === directKeyNotice ? null : curr)),
      DIRECT_KEY_NOTICE_MS,
    );
    return () => window.clearTimeout(timer);
  }, [directKeyNotice]);

  const visibleDirectKeyNotice =
    directKeyboard &&
    directKeyNotice !== null &&
    directKeyNotice.address === selectedAddress
      ? describeDirectKeyNotice(directKeyNotice.notice, locale)
      : null;

  const drainDirectKeys = useCallback(async () => {
    if (directKeysDrainingRef.current) return;
    directKeysDrainingRef.current = true;
    try {
      await drainDirectKeyQueue({
        ...actionPorts,
        queue: directKeysRef,
        captureTarget: () =>
          mountedRef.current &&
          directKeyboardRef.current &&
          viewportRef.current?.isConnected
            ? selectedRef.current
            : null,
        capabilities: capabilitiesNow,
        stopped: (address, stop, dropped) => {
          if (stop.kind === "stale_guard") {
            showStaleGuard(address);
            // A reload that failed behind the last key of a burst lost nothing.
            if (dropped === 0) return;
          }
          setDirectKeyNotice({
            address,
            notice: { kind: "stopped", stop, dropped },
          });
        },
      });
    } finally {
      directKeysDrainingRef.current = false;
    }
  }, [actionPorts, capabilitiesNow, showStaleGuard]);

  const handleViewportKeyDown = (ev: KeyboardEvent<HTMLDivElement>) => {
    if (!directKeyboard || !selectedAddress) return;
    const decision = directKeyFromEvent(
      {
        key: ev.key,
        ctrlKey: ev.ctrlKey,
        altKey: ev.altKey,
        metaKey: ev.metaKey,
        shiftKey: ev.shiftKey,
        isComposing: ev.nativeEvent.isComposing,
      },
      Boolean(window.getSelection()?.toString()),
    );
    if (!decision) return;
    ev.preventDefault();
    if (decision.kind === "exit") {
      switchDirectKeyboard(false);
      return;
    }
    if (decision.kind === "unsupported") {
      setDirectKeyNotice({
        address: selectedAddress,
        notice: { kind: "unsupported_key", key: decision.key },
      });
      return;
    }
    // Refused on the screen the operator is looking at: say so at once instead
    // of queueing the key behind whatever is in flight.
    const sendable = directKeyToAction(
      decision.kind === "interrupt"
        ? decision
        : { kind: "send_keys", keys: [decision.key] },
      capabilities,
    );
    if (!sendable.ok) {
      setDirectKeyNotice({
        address: selectedAddress,
        notice: sendable.staleGuard
          ? { kind: "stopped", stop: { kind: "stale_guard" }, dropped: 1 }
          : {
              kind: "stopped",
              stop: { kind: "refused", message: sendable.message },
              dropped: 0,
            },
      });
      return;
    }
    const queued = enqueueDirectKey(
      directKeysRef.current,
      selectedAddress,
      decision,
    );
    directKeysRef.current = queued.queue;
    if (!queued.accepted) {
      setDirectKeyNotice({
        address: selectedAddress,
        notice: { kind: "queue_full" },
      });
      return;
    }
    void drainDirectKeys();
  };

  const handleSendText = async () => {
    if (!selectedAddress || actionSubmitting) return;
    const waitMsRaw = waitAfterSendMs.trim();
    let waitTimeoutMs: number | undefined;
    if (waitMsRaw.length > 0) {
      const parsed = Number.parseInt(waitMsRaw, 10);
      if (!Number.isFinite(parsed) || parsed < 1 || parsed > 120_000) {
        setActionState({
          kind: "failed",
          address: selectedAddress,
          message: "发送后等待超时需为 1..=120000 的整数毫秒",
        });
        return;
      }
      waitTimeoutMs = parsed;
    }
    const text = textDraft.text;
    const draftVersion = textDraft.version();
    const mode = policyMode;
    await dispatchAction(
      selectedAddress,
      (fresh) =>
        buildSendTextAction({ text, mode, waitTimeoutMs, capabilities: fresh }),
      // Only the draft that was sent: one typed since stays, the same words
      // included.
      () => textDraft.release(draftVersion),
    );
  };

  const sendGuardedChords = (keys: string[], taken?: () => void) => {
    if (!selectedAddress || actionSubmitting) return;
    void dispatchAction(
      selectedAddress,
      (fresh) => buildSendKeysAction({ keys, useGuard: true, capabilities: fresh }),
      taken,
    );
  };

  const handleSendCustomChords = () => {
    if (!selectedAddress || actionSubmitting) return;
    const draftVersion = chordDraft.version();
    const parsed = parseKeyChordList(chordDraft.text);
    if (!parsed.ok) {
      setActionState({
        kind: "failed",
        address: selectedAddress,
        message: parsed.message,
      });
      return;
    }
    sendGuardedChords(parsed.keys, () => chordDraft.release(draftVersion));
  };

  const handleInterrupt = async () => {
    if (
      !selectedAddress ||
      actionSubmitting ||
      isReadOnly ||
      capabilities.terminalExited
    ) {
      return;
    }
    if (!interruptConfirming) {
      setInterruptConfirming(true);
      return;
    }
    setInterruptConfirming(false);
    await dispatchAction(selectedAddress, () => ({
      ok: true,
      action: { action: "interrupt", timeout_ms: 5_000 },
    }));
  };

  const handleWaitSettled = async () => {
    if (
      !selectedAddress ||
      actionSubmitting ||
      isReadOnly ||
      capabilities.terminalExited
    ) {
      return;
    }
    await dispatchAction(selectedAddress, () => ({
      ok: true,
      action: { action: "wait_settled", timeout_ms: 5_000 },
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
    setHeldQueueKey((curr) => (curr === sent ? fresh : curr));
  };

  const handleQueueDispatch = async () => {
    if (!selectedAddress || queueSubmitting || isReadOnly) return;
    const targetAddress = selectedAddress;
    const identity: QueueRequestIdentity = {
      address: targetAddress,
      mode: queueMode,
      text: textDraft.text,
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
    if (leaving !== heldQueueKey) setHeldQueueKey(leaving);
    const built = buildQueueDispatchRequest({
      mode: identity.mode,
      text: identity.text,
      key: leaving.key,
      guardOption: queueGuardOption,
      // Bound when the request leaves, like every guarded action: never the
      // guard a render from before an answered action still holds.
      capabilities: capabilitiesNow(targetAddress),
    });
    if (!built.ok) {
      refuseQueueRequest(targetAddress, "dispatch", built);
      return;
    }
    queueKeyUsesRef.current.set(leaving.key, {
      kind: "sent",
      request: identity,
    });
    const draftVersion = textDraft.version();
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "started",
        address: targetAddress,
        op: "dispatch",
      }),
    );
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueueDispatch(targetAddress, built.request);
    if (res.ok) retireQueueKey(leaving);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      const { item, dispatched, replayed } = res.data;
      setQueueNowMs(Date.now());
      setQueueState((curr) =>
        reduceAgentQueue(curr, {
          type: "item_upserted",
          address: targetAddress,
          item,
          nowMs: Date.now(),
        }),
      );
      const summaryMsg = dispatched
        ? tr(
            locale,
            `#${item.id} (${item.mode}) 已立即投递${replayed ? " · 幂等重放 (replayed)" : ""}`,
            `#${item.id} (${item.mode}) dispatched immediately${replayed ? " · idempotent replay" : ""}`,
          )
        : tr(
            locale,
            `#${item.id} (${item.mode}) 已持久化入队 · pos=${item.position}${replayed ? " · 幂等重放 (replayed)" : ""}`,
            `#${item.id} (${item.mode}) queued persistently · pos=${item.position}${replayed ? " · idempotent replay" : ""}`,
          );
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "succeeded",
          address: targetAddress,
          op: "dispatch",
          message: summaryMsg,
          nowMs: Date.now(),
        }),
      );
      // Only the draft that was dispatched: one typed since stays.
      textDraft.release(draftVersion);
      refreshAfterQueueMutation(targetAddress, true);
    } else {
      handleQueueMutationFailure(targetAddress, "dispatch", res.error);
    }
  };

  const handleQueueDrain = async () => {
    if (
      !selectedAddress ||
      queueSubmitting ||
      isReadOnly ||
      capabilities.terminalExited
    ) {
      return;
    }
    const targetAddress = selectedAddress;
    const guard = buildQueueGuardFields(
      drainConfirmForce
        ? "force"
        : queueGuardOption === "expected_guard"
          ? "expected_guard"
          : "none",
      capabilitiesNow(targetAddress),
    );
    if (!guard.ok) {
      refuseQueueRequest(targetAddress, "drain", guard);
      return;
    }
    const req: AgentQueueDrainRequest = guard.fields;
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "started",
        address: targetAddress,
        op: "drain",
      }),
    );
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueueDrain(targetAddress, req);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      const { drained, reason, item } = res.data;
      setQueueNowMs(Date.now());
      if (item) {
        setQueueState((curr) =>
          reduceAgentQueue(curr, {
            type: "item_upserted",
            address: targetAddress,
            item,
            nowMs: Date.now(),
          }),
        );
      }
      const msg = drained
        ? tr(
            locale,
            `已排空队头${item ? ` #${item.id}` : ""}`,
            `Drained queue head${item ? ` #${item.id}` : ""}`,
          )
        : tr(
            locale,
            `暂未排空（${reason ?? "no_change"}）${item ? ` · 队头 #${item.id}` : ""}`,
            `Not drained (${reason ?? "no_change"})${item ? ` · head #${item.id}` : ""}`,
          );
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "succeeded",
          address: targetAddress,
          op: "drain",
          message: msg,
          nowMs: Date.now(),
        }),
      );
      setDrainConfirmForce(false);
      refreshAfterQueueMutation(targetAddress, true);
    } else {
      handleQueueMutationFailure(targetAddress, "drain", res.error);
    }
  };

  const handleQueueEditSave = async (id: number) => {
    if (!selectedAddress || queueSubmitting || isReadOnly) return;
    const targetAddress = selectedAddress;
    const draftVersion = editDraft.version();
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "started",
        address: targetAddress,
        op: "edit",
      }),
    );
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
      setQueueState((curr) =>
        reduceAgentQueue(curr, {
          type: "item_upserted",
          address: targetAddress,
          item: res.data,
          nowMs: Date.now(),
        }),
      );
      setInspectedItem((curr) =>
        curr && curr.address === targetAddress && curr.item?.id === id
          ? { ...curr, item: res.data }
          : curr,
      );
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "succeeded",
          address: targetAddress,
          op: "edit",
          message: tr(locale, `已保存队列项 #${id}`, `Updated queue item #${id}`),
          nowMs: Date.now(),
        }),
      );
      refreshAfterQueueMutation(targetAddress, false);
    } else {
      handleQueueMutationFailure(targetAddress, "edit", res.error);
    }
  };

  const handleQueueCancel = async (id: number) => {
    if (!selectedAddress || queueSubmitting || isReadOnly) return;
    const targetAddress = selectedAddress;
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "started",
        address: targetAddress,
        op: "cancel",
      }),
    );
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
      setQueueState((curr) =>
        reduceAgentQueue(curr, {
          type: "item_upserted",
          address: targetAddress,
          item: res.data,
          nowMs: Date.now(),
        }),
      );
      setInspectedItem((curr) =>
        curr && curr.address === targetAddress && curr.item?.id === id
          ? { ...curr, item: res.data }
          : curr,
      );
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "succeeded",
          address: targetAddress,
          op: "cancel",
          message: tr(
            locale,
            `已取消队列项 #${id}`,
            `Cancelled queue item #${id}`,
          ),
          nowMs: Date.now(),
        }),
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
    if (!selectedAddress || queueSubmitting || isReadOnly || !queueData) return;
    const target = computeReorderTargetBeforeId(queueData.items, id, direction);
    if (!target.ok) return;
    const targetAddress = selectedAddress;
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "started",
        address: targetAddress,
        op: "reorder",
      }),
    );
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
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "succeeded",
          address: targetAddress,
          op: "reorder",
          message: tr(
            locale,
            `已调整 #${res.data.item.id} 顺序（pos=${res.data.item.position}）`,
            `Reordered #${res.data.item.id} (pos=${res.data.item.position})`,
          ),
          nowMs: Date.now(),
        }),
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
      isReadOnly ||
      capabilities.terminalExited
    ) {
      return;
    }
    const targetAddress = selectedAddress;
    const guard = buildQueueGuardFields(
      queueGuardOption,
      capabilitiesNow(targetAddress),
    );
    if (!guard.ok) {
      refuseQueueRequest(targetAddress, "promote", guard);
      return;
    }
    const req: AgentQueuePromoteRequest = guard.fields;
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "started",
        address: targetAddress,
        op: "promote",
      }),
    );
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueuePromote(targetAddress, id, req);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      setQueueNowMs(Date.now());
      setQueueState((curr) =>
        reduceAgentQueue(curr, {
          type: "item_upserted",
          address: targetAddress,
          item: res.data.item,
          nowMs: Date.now(),
        }),
      );
      setInspectedItem((curr) =>
        curr && curr.address === targetAddress && curr.item?.id === id
          ? { ...curr, item: res.data.item }
          : curr,
      );
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "succeeded",
          address: targetAddress,
          op: "promote",
          message: res.data.dispatched
            ? tr(
                locale,
                `已置顶并立即投递 #${id}`,
                `Promoted and dispatched #${id}`,
              )
            : tr(locale, `已置顶 #${id}`, `Promoted #${id}`),
          nowMs: Date.now(),
        }),
      );
      refreshAfterQueueMutation(targetAddress, true);
    } else {
      handleQueueMutationFailure(targetAddress, "promote", res.error);
    }
  };

  const handleQueueRequeue = async (id: number) => {
    if (!selectedAddress || queueSubmitting || isReadOnly) return;
    if (requeueConfirmItemId !== id) {
      setRequeueConfirmItemId(id);
      return;
    }
    setRequeueConfirmItemId(null);
    const targetAddress = selectedAddress;
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, {
        type: "started",
        address: targetAddress,
        op: "requeue",
      }),
    );
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentQueueRequeue(targetAddress, id);
    if (selectionEpochRef.current !== epoch) return;
    if (res.ok) {
      setQueueState((curr) =>
        reduceAgentQueue(curr, {
          type: "item_upserted",
          address: targetAddress,
          item: res.data,
          nowMs: Date.now(),
        }),
      );
      setInspectedItem((curr) =>
        curr && curr.address === targetAddress && curr.item?.id === id
          ? { ...curr, item: res.data }
          : curr,
      );
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "succeeded",
          address: targetAddress,
          op: "requeue",
          message: tr(
            locale,
            `已重新入队 #${id}（请注意至少一次投递可能重复）`,
            `Requeued #${id} (at-least-once delivery may duplicate)`,
          ),
          nowMs: Date.now(),
        }),
      );
      refreshAfterQueueMutation(targetAddress, false);
    } else {
      handleQueueMutationFailure(targetAddress, "requeue", res.error);
    }
  };

  const handleInspectQueueItem = async (id: number) => {
    if (!selectedAddress) return;
    if (
      inspectedItem &&
      inspectedItem.address === selectedAddress &&
      inspectedItem.item?.id === id &&
      !inspectedItem.loading
    ) {
      setInspectedItem(null);
      return;
    }
    const targetAddress = selectedAddress;
    setInspectedItem({
      address: targetAddress,
      loading: true,
      item: null,
      error: null,
    });
    const epoch = selectionEpochRef.current;
    const res = await fetchGlobalAgentQueueItem(targetAddress, id, {
      bypassEtag: true,
    });
    if (selectionEpochRef.current !== epoch) return;
    if (res.ok) {
      setInspectedItem({
        address: targetAddress,
        loading: false,
        item: res.data,
        error: null,
      });
    } else {
      setInspectedItem({
        address: targetAddress,
        loading: false,
        item: null,
        error: res.error.message,
      });
    }
  };

  const handleSyncEventsLedger = async () => {
    if (!selectedAddress || eventsSyncing || isReadOnly) return;
    const targetAddress = selectedAddress;
    setEventsSyncState((curr) =>
      reduceEventsSync(curr, { type: "started", address: targetAddress }),
    );
    const epoch = selectionEpochRef.current;
    const res = await postGlobalAgentEventsSync(targetAddress, {});
    if (selectionEpochRef.current !== epoch) return;
    if (res.ok) {
      setEventsSyncState((curr) =>
        reduceEventsSync(curr, {
          type: "succeeded",
          address: targetAddress,
          summary: res.data,
          nowMs: Date.now(),
        }),
      );
      const ctrl = new AbortController();
      void refreshEventsOnce(targetAddress, false, ctrl.signal).catch(
        () => undefined,
      );
    } else {
      if (res.error.kind === "forbidden_readonly") {
        setServerReadOnlyRefused(true);
      }
      setEventsSyncState((curr) =>
        reduceEventsSync(curr, {
          type: "failed",
          address: targetAddress,
          error: res.error,
        }),
      );
    }
  };

  const selectedDiscoveryStatus =
    eventsData?.summary.discovery_status ??
    selectedSummary?.telemetry?.discovery_status ??
    null;
  const discoveryStatusMeta = useMemo(
    () =>
      selectedDiscoveryStatus
        ? describeSessionDiscovery(selectedDiscoveryStatus, locale)
        : null,
    [selectedDiscoveryStatus, locale],
  );
  const selectedRssKib =
    eventsData?.process_tree?.total_rss_kib ??
    selectedSummary?.telemetry?.total_rss_kib ??
    null;
  const selectedChildCount =
    eventsData?.process_tree?.child_count ??
    selectedSummary?.telemetry?.child_count ??
    null;
  const selectedProcessCount =
    eventsData?.process_tree?.process_count ??
    selectedSummary?.telemetry?.process_count ??
    null;
  const selectedLeafCommand =
    eventsData?.process_tree?.active_leaf_command ??
    selectedSummary?.telemetry?.active_command ??
    null;
  const showListOnMobile = !mobileDetailOpen || selectedAddress === null;

  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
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
            <Badge tone="neutral" count={visibleAgents.length} />
            {isReadOnly ? (
              <Badge
                tone="info"
                size="md"
                icon={<Lock size={11} />}
                title={
                  role.kind === "viewer"
                    ? `ReadOnlyViewer token 过期时间：${new Date(role.expiresAtMs).toLocaleString()}`
                    : "服务端拒绝变更请求（只读会话）"
                }
              >
                {tr(locale, "只读观察", "Read-Only")} · ReadOnlyViewer
                {role.kind === "viewer"
                  ? ` (${relativeTime(role.expiresAtMs)})`
                  : ""}
              </Badge>
            ) : (
              <Badge tone="success" size="md">
                {tr(locale, "操作模式", "Interactive")}
              </Badge>
            )}
          </>
        }
      >
        <button
          type="button"
          onClick={() => setIncludeAll((v) => !v)}
          aria-pressed={includeAll}
          className={cx(chip(includeAll), "pointer-coarse:h-10", FOCUS_RING)}
          title={
            isReadOnly
              ? "切换 GET /api/agents?all=true（包含已退出的 Spawn 托管终端）"
              : "切换 GET /api/agents?all=true（包含已退出终端；外部终端可见性由角色权限控制）"
          }
        >
          {includeAll
            ? tr(locale, "包含已退出 (?all=true)", "Include exited (?all=true)")
            : tr(locale, "仅运行中", "Live only")}
        </button>
        <Button
          onClick={() => setRefreshSeq((s) => s + 1)}
          className="pointer-coarse:h-10"
          title={tr(
            locale,
            "立即刷新全局终端列表与当前屏幕快照",
            "Refresh agents list and terminal snapshot",
          )}
        >
          <RefreshCw size={13} />
          {tr(locale, "刷新", "Refresh")}
        </Button>
      </PageHeader>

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
          visibleAgents={visibleAgents}
          discovery={discovery}
          selectedAddress={selectedAddress}
          includeAll={includeAll}
          isReadOnly={isReadOnly}
          onSelectTerminal={(address) => {
            onSelectAddress(address);
            setMobileDetailOpen(true);
          }}
        />

        <section
          aria-label="Selected terminal console"
          className={cx(
            "min-h-0 min-w-0 flex-1 flex-col overflow-y-auto p-3 sm:p-4",
            !showListOnMobile ? "flex" : "hidden md:flex",
          )}
        >
          {selectedAddress !== null && (
            <div className="mb-2 flex items-center justify-between gap-2 md:hidden">
              <Button
                onClick={() => setMobileDetailOpen(false)}
                className="pointer-coarse:h-11"
              >
                <ArrowLeft size={14} />
                返回终端列表
              </Button>
              <span className="truncate font-mono text-caption text-muted-foreground">
                {selectedAddress}
              </span>
            </div>
          )}

          {selectedAddress === null ? (
            <div className="grid min-h-60 flex-1 place-items-center">
              <EmptyState
                icon={<SquareTerminal size={20} />}
                title="选择一个全局终端"
                hint="从左侧列表选择终端以查看实时屏幕保真度、ScreenGuard 摘要与可控操作。"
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
                    外部终端观察已拦截（HTTP 403）
                  </h2>
                  <p className="text-caption text-destructive">
                    {scopedSnapshotState.message}
                  </p>
                  <p className="text-caption text-muted-foreground">
                    `ReadOnlyViewer` 凭据仅允许列出和读取 Spawn 受管终端的屏幕快照；未触发任何外部读屏操作。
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
                title={`终端 ${scopedSnapshotState.address} 已不存在或已释放`}
                hint={
                  <div className="flex flex-col items-center gap-3">
                    <span>{scopedSnapshotState.message}</span>
                    <Button
                      onClick={() => {
                        onSelectAddress(null);
                        setRefreshSeq((s) => s + 1);
                      }}
                    >
                      清除选择并刷新列表
                    </Button>
                  </div>
                }
              />
            </Card>
          ) : (
            <div className="flex min-h-0 flex-1 flex-col gap-3">
              <AgentScreenPanel
                selectedAddress={selectedAddress}
                selectedSummary={selectedSummary}
                scopedSnapshotState={scopedSnapshotState}
                activeSnapshot={activeSnapshot}
                parsedStyledLines={parsedStyledLines}
                eventsState={eventsState}
                eventsData={eventsData}
                healthMeta={healthMeta}
                discoveryStatusMeta={discoveryStatusMeta}
                selectedRssKib={selectedRssKib}
                selectedChildCount={selectedChildCount}
                selectedProcessCount={selectedProcessCount}
                selectedLeafCommand={selectedLeafCommand}
                isReadOnly={isReadOnly}
                directKeyboard={directKeyboard}
                directKeyboardSupport={directKeyboardSupport(capabilities)}
                directKeyNotice={visibleDirectKeyNotice}
                viewportFocused={viewportFocused}
                onToggleDirectKeyboard={() =>
                  switchDirectKeyboard(!directKeyboard)
                }
                viewportRef={attachViewport}
                onViewportFocusChange={setViewportFocused}
                onViewportKeyDown={handleViewportKeyDown}
                locale={locale}
              />

              <AgentComposerPanel
                locale={locale}
                isReadOnly={isReadOnly}
                activeSnapshot={activeSnapshot}
                capabilities={capabilities}
                visibleActionState={visibleActionState}
                onDismissActionState={() => setActionState({ kind: "idle" })}
                visibleQueueMutationState={visibleQueueMutationState}
                onDismissQueueMutationState={() =>
                  setQueueMutationState({ kind: "idle" })
                }
                composerTab={composerTab}
                onComposerTabChange={setComposerTab}
                queueMode={queueMode}
                onQueueModeChange={(mode) => {
                  setQueueMode(mode);
                  if (mode === "queue") setQueueGuardOption("none");
                }}
                queueGuardOption={queueGuardOption}
                onQueueGuardOptionChange={setQueueGuardOption}
                idempotencyKey={heldQueueKey.key}
                onIdempotencyKeyChange={(key) =>
                  setHeldQueueKey({ origin: "manual", key })
                }
                onRegenerateIdempotencyKey={() =>
                  setHeldQueueKey(freshQueueKey())
                }
                textDraft={textDraft.text}
                onTextDraftChange={textDraft.set}
                policyMode={policyMode}
                onPolicyModeChange={setPolicyMode}
                waitAfterSendMs={waitAfterSendMs}
                onWaitAfterSendMsChange={setWaitAfterSendMs}
                chordInput={chordDraft.text}
                onChordInputChange={chordDraft.set}
                interruptConfirming={interruptConfirming}
                onCancelInterruptConfirm={() => setInterruptConfirming(false)}
                actionSubmitting={actionSubmitting}
                queueSubmitting={queueSubmitting}
                onQueueDispatch={() => void handleQueueDispatch()}
                onSendText={() => void handleSendText()}
                onSendQuickChords={(keys) => sendGuardedChords(keys)}
                onSendCustomChords={handleSendCustomChords}
                onWaitSettled={() => void handleWaitSettled()}
                onInterrupt={() => void handleInterrupt()}
              />

              <AgentQueueInspectorCard
                locale={locale}
                selectedAddress={selectedAddress}
                isReadOnly={isReadOnly}
                capabilities={capabilities}
                queueGuardOption={queueGuardOption}
                queueIncludeClosed={queueIncludeClosed}
                onQueueIncludeClosedChange={setQueueIncludeClosed}
                drainConfirmForce={drainConfirmForce}
                onDrainConfirmForceChange={setDrainConfirmForce}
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
                inspectedItem={inspectedItem}
                onInspect={(id) => void handleInspectQueueItem(id)}
                onCloseInspect={() => setInspectedItem(null)}
                onDrain={() => void handleQueueDrain()}
                onReorder={(id, dir) => void handleQueueReorder(id, dir)}
                onPromote={(id) => void handleQueuePromote(id)}
                onCancelItem={(id) => void handleQueueCancel(id)}
              />

              <AgentObservabilityCard
                locale={locale}
                isReadOnly={isReadOnly}
                eventsState={eventsState}
                eventsData={eventsData}
                visibleEventsSyncState={visibleEventsSyncState}
                eventsSyncing={eventsSyncing}
                onSyncEventsLedger={() => void handleSyncEventsLedger()}
                onDismissEventsSyncState={() =>
                  setEventsSyncState({ kind: "idle" })
                }
                observabilityTab={observabilityTab}
                onObservabilityTabChange={(tab) => {
                  setObservabilityTab(tab);
                  setObservabilityExpanded(true);
                }}
                observabilityExpanded={observabilityExpanded}
                onToggleObservabilityExpanded={() =>
                  setObservabilityExpanded((v) => !v)
                }
              />
            </div>
          )}
        </section>
      </div>
    </div>
  );
}
