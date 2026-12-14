import { ArrowLeft, Lock, RefreshCw, ShieldAlert, SquareTerminal } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import * as RT from "../../agentRuntime.ts";
import * as agentApi from "../../agentRuntimeApi";
import { terminalMachine } from "../../agentAttach.ts";
import { agentRoster, noTerminalPicked, terminalsReadState, type FleetRead } from "../../agentRoster.ts";
import type { AuthSessionInfo } from "../../api.ts";
import { preferredDraftStorage, readStoredText, writeStoredText } from "../../browserStorage.ts";
import * as composer from "../../composerErgonomics.ts";
import type { DraftScope, FollowUpRoute, FoldedPaste, PendingAgentEntry } from "../../composerErgonomics.ts";
import { relativeTime } from "../../format";
import {
  useLatestRef, useMediaQuery, useMountedRef, useRefState, useVersionedDraft, useVisiblePoll,
} from "../../hooks/useCommon";
import { useStableCallback } from "../../hooks/useStableCallback";
import type { SessionRole } from "../../token.ts";
import {
  Button, Card, EmptyState, FOCUS_RING, FilterChips, LinkHealthBadge, NoticeBanner, PageHeader,
  chip, cx, tr, useLocale, type Locale,
} from "../ui";
import { Badge } from "../ui/badge";
import { AgentComposerPanel } from "./AgentComposerPanel";
import * as consoleHelpers from "./agentConsoleHelpers";
import type { OriginFilter, TerminalInputMode } from "./agentConsoleHelpers";
import { AgentDiscoverySidebar } from "./AgentDiscoverySidebar";
import { AgentObservabilityCard } from "./AgentObservabilityCard";
import { AgentQueueList } from "./AgentQueueList";
import { AgentScreenPanel } from "./AgentScreenPanel";
import {
  useAuthIdentityScope,
  useLiveReconnect,
  useScopedDraftStorage,
  useTerminalSnapshot,
  useXtermPreload,
} from "./terminalPrimitives";

type BuiltAction = { ok: true; action: RT.TuiAction } | RT.BuildRefusal;
type GuardFields = Extract<ReturnType<typeof RT.buildQueueGuardFields>, { ok: true }>["fields"];

interface AgentsConsoleViewProps {
  role: SessionRole;
  selectedAddress: string | null;
  onSelectAddress: (address: string | null) => void;
  fleet?: FleetRead;
  onOpenAgent?: (sessionId: string) => void;
  initialAgents?: RT.AgentsListResponse | null;
  authSession?: AuthSessionInfo | null;
}

const NO_AGENT_PAGE = () => undefined;
const NO_FLEET: FleetRead = { agents: null, error: null, checkedAt: null };
const LAST_PROJECT_PREFIX = "spawn.lastProject.v1:";

const keepForAddress = <T extends { kind: string }>(state: T, addr: string | null): T =>
  state.kind === "idle" || (addr !== null && "address" in state && state.address === addr)
    ? state
    : ({ kind: "idle" } as T);

function deliverySummary(locale: Locale, id: number, dispatched: boolean, replayed: boolean): string {
  const replay = replayed ? tr(locale, " · 重复提交已合并", " · duplicate merged") : "";
  return dispatched
    ? tr(locale, `#${id} 已送达${replay}`, `#${id} delivered${replay}`)
    : tr(locale, `#${id} 已加入队列${replay}`, `#${id} queued${replay}`);
}

export function AgentsConsoleView(p: AgentsConsoleViewProps) {
  const {
    role, selectedAddress, onSelectAddress, fleet = NO_FLEET,
    onOpenAgent = NO_AGENT_PAGE, initialAgents = null, authSession = null,
  } = p;
  const { locale, t } = useLocale();
  const [includeAll, setIncludeAll] = useState(false);
  const [originFilter, setOriginFilter] = useState<OriginFilter>("all");
  const [machineFilter, setMachineFilter] = useState("all");
  const [query, setQuery] = useState("");
  const [refreshSeq, setRefreshSeq] = useState(0);
  const [mobileDetailOpen, setMobileDetailOpen] = useState(() => selectedAddress !== null);
  const [serverReadOnlyRefused, setServerReadOnlyRefused] = useState(false);
  const isDesktopViewport = useMediaQuery();
  const [attachLive, setAttachLive] = useState(false);
  const [inputMode, setInputMode] = useState<TerminalInputMode>({ kind: "fallback" });
  const observeVisible = isDesktopViewport || (mobileDetailOpen && selectedAddress !== null);
  const isReadOnly = role.kind === "viewer" || serverReadOnlyRefused;

  const [discovery, setDiscovery] = useState<RT.AgentDiscoveryState>(() =>
    initialAgents
      ? {
          kind: "ready",
          includeAll,
          agents: RT.visibleAgentsForRole(initialAgents.agents, role),
          refreshedAtMs: Date.now(),
        }
      : { kind: "loading", includeAll },
  );
  const [eventsState, setEventsState] = useState<RT.AgentEventsLoadState>(() =>
    selectedAddress ? { kind: "loading", address: selectedAddress, previous: null } : { kind: "idle" },
  );
  const [queueIncludeClosed, setQueueIncludeClosed] = useState(false);
  const [queueState, setQueueState] = useState<RT.AgentQueueLoadState>(() =>
    selectedAddress
      ? { kind: "loading", address: selectedAddress, includeClosed: false, previous: null }
      : { kind: "idle" },
  );
  const [queueMutationState, setQueueMutationState] = useState<RT.QueueMutationState>({ kind: "idle" });
  const [actionState, setActionState] = useState<RT.ActionSubmissionState>({ kind: "idle" });
  const [storageUnavailable, setStorageUnavailable] = useState(() => preferredDraftStorage() === null);
  const [heldQueueKey, heldQueueKeyRef, setHeldKey] = useRefState<RT.HeldQueueKey>(RT.freshQueueKey);
  const queueKeyUsesRef = useRef(new Map<string, RT.QueueKeyUse>());
  const textDraft = useVersionedDraft();
  const textDraftRef = useLatestRef(textDraft.text);
  const [composerFolds, composerFoldsRef, setComposerFolds] = useRefState<FoldedPaste[]>([]);
  const [pendingSubmissions, pendingSubmissionsRef, setPending] = useRefState<PendingAgentEntry[]>([]);

  const activeScopeRef = useRef<DraftScope | null>(null);
  const lastIdentityRef = useRef<string | null>(null);
  const memoryDraftsRef = useRef(new Map<string, ReturnType<typeof composer.parseScopedDraft>>());
  const memoryPendingRef = useRef(new Map<string, PendingAgentEntry[]>());
  const lastLocalEditAtRef = useRef(0);
  const flushingPendingRef = useRef(false);
  const flushPendingAgainRef = useRef(false);

  const [queueOpen, setQueueOpen] = useState<boolean | null>(null);
  const [editingItemId, setEditingItemId] = useState<number | null>(null);
  const editDraft = useVersionedDraft();
  const [queueNowMs, setQueueNowMs] = useState(() => Date.now());
  const eventsCursorRef = useRef<{ address: string | null; key: string | null }>({
    address: selectedAddress,
    key: null,
  });
  const selectedRef = useLatestRef(selectedAddress);
  const mountedRef = useMountedRef();
  const selectionEpochRef = useRef(0);
  const queueIncludeClosedRef = useLatestRef(queueIncludeClosed);
  const localeRef = useLatestRef(locale);

  const snap = useTerminalSnapshot({
    address: selectedAddress,
    role,
    serverReadOnlyRefused,
    pollMs:
      attachLive && observeVisible
        ? consoleHelpers.SNAPSHOT_POLL_LIVE_MS
        : consoleHelpers.SNAPSHOT_POLL_MS,
    refreshSeq,
    selectionEpochRef,
    onRefreshed: (address, freshGuard) =>
      setActionState((c) => RT.reduceAction(c, { type: "conflict_snapshot_refreshed", address, freshGuard })),
    onRefreshFailed: (address) =>
      setActionState((c) => RT.reduceAction(c, { type: "conflict_snapshot_refresh_failed", address })),
  });

  useLayoutEffect(
    () => () => {
      selectionEpochRef.current += 1;
    },
    [selectedAddress],
  );

  useEffect(() => {
    if (role.kind === "viewer") setOriginFilter((c) => (c === "external" ? "all" : c));
    else setServerReadOnlyRefused(false);
  }, [role]);

  useEffect(() => {
    setActionState((c) => keepForAddress(c, selectedAddress));
    setQueueMutationState((c) => keepForAddress(c, selectedAddress));
    setEditingItemId(null);
    editDraft.set("");
    setQueueOpen(null);
    snap.selectAddress(selectedAddress);
    if (selectedAddress === null) {
      setMobileDetailOpen(false);
      setEventsState({ kind: "idle" });
      setQueueState({ kind: "idle" });
      eventsCursorRef.current = { address: null, key: null };
    } else {
      if (eventsCursorRef.current.address !== selectedAddress) {
        eventsCursorRef.current = { address: selectedAddress, key: null };
      }
      setEventsState((c) => RT.reduceAgentEvents(c, { type: "selected", address: selectedAddress }));
    }
  }, [selectedAddress, editDraft.set, snap.selectAddress]);

  useEffect(() => {
    if (selectedAddress !== null) {
      setQueueState((c) =>
        RT.reduceAgentQueue(c, { type: "selected", address: selectedAddress, includeClosed: queueIncludeClosed }),
      );
    }
  }, [selectedAddress, queueIncludeClosed]);

  useXtermPreload();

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

  const rawAgents = useMemo<RT.DiscoveredTerminal[]>(
    () =>
      discovery.kind === "ready"
        ? discovery.agents
        : discovery.kind === "error" && discovery.previous
          ? discovery.previous
          : [],
    [discovery],
  );
  const { agents: fleetAgents, error: fleetError, checkedAt: fleetCheckedAt } = fleet;
  const roleAgents = useMemo(() => RT.visibleAgentsForRole(rawAgents, role), [rawAgents, role]);
  const roster = useMemo(
    () =>
      agentRoster(
        { agents: fleetAgents, error: fleetError, checkedAt: fleetCheckedAt },
        roleAgents,
        includeAll,
        locale,
        query,
      ),
    [fleetAgents, fleetError, fleetCheckedAt, roleAgents, includeAll, locale, query],
  );
  const terminalsRead = terminalsReadState(discovery, locale);
  const unpicked = noTerminalPicked(rawAgents.length > 0, locale);

  const availableMachines = useMemo(() => {
    const counts = new Map<string, number>();
    for (const a of roleAgents) {
      const k = terminalMachine(a.address) ?? "local";
      counts.set(k, (counts.get(k) ?? 0) + 1);
    }
    return Array.from(counts.entries()).map(([key, count]) => ({
      key,
      label: `${key === "local" ? t("本地", "Local") : key} (${count})`,
    }));
  }, [roleAgents, t]);

  const activeMachineFilter =
    machineFilter === "all" || availableMachines.some((m) => m.key === machineFilter)
      ? machineFilter
      : "all";

  const visibleAgents = useMemo(
    () =>
      roster.terminals.filter(
        (a) =>
          (originFilter === "all" || a.origin.kind === originFilter) &&
          (activeMachineFilter === "all" ||
            (terminalMachine(a.address) ?? "local") === activeMachineFilter) &&
          consoleHelpers.matchesSearch(a, query),
      ),
    [roster, originFilter, activeMachineFilter, query],
  );

  useEffect(() => {
    if (discovery.kind === "ready" && selectedAddress === null && discovery.agents.length > 0) {
      onSelectAddress(
        (consoleHelpers.preferredDefaultTerminal(discovery.agents) ?? discovery.agents[0]).address,
      );
    }
  }, [discovery, selectedAddress, onSelectAddress]);

  const staleFetch = useCallback(
    (epoch: number, address: string, signal: AbortSignal) =>
      signal.aborted || selectionEpochRef.current !== epoch || selectedRef.current !== address,
    [selectedRef],
  );

  const refreshEventsOnce = useCallback(
    async (address: string, forceFull: boolean, signal: AbortSignal) => {
      const requestedAfterKey =
        forceFull || eventsCursorRef.current.address !== address ? null : eventsCursorRef.current.key;
      const epoch = selectionEpochRef.current;
      const res = await agentApi.fetchGlobalAgentEvents(address, {
        limit: RT.DEFAULT_AGENT_EVENTS_LIMIT,
        afterKey: requestedAfterKey,
        bypassEtag: forceFull,
        signal,
      });
      if (staleFetch(epoch, address, signal)) return res;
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
        setEventsState((c) => RT.reduceAgentEvents(c, { type: "fetch_failed", address, error: res.error }));
      }
      return res;
    },
    [staleFetch],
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
      if (staleFetch(epoch, address, signal)) return res;
      if (res.ok) {
        setQueueNowMs(Date.now());
        setQueueState((c) =>
          RT.reduceAgentQueue(c, { type: "fetch_succeeded", address, includeClosed, list: res.data, nowMs: Date.now() }),
        );
      } else {
        setQueueState((c) =>
          RT.reduceAgentQueue(c, { type: "fetch_failed", address, includeClosed, error: res.error }),
        );
      }
      return res;
    },
    [staleFetch],
  );

  const triggerSnapshotRefresh = useCallback(
    (address: string) => void snap.refreshSnapshotOnce(address, true, new AbortController().signal).catch(() => undefined),
    [snap.refreshSnapshotOnce],
  );
  const handleAttachTerminalExited = useStableCallback(() => {
    if (selectedAddress) triggerSnapshotRefresh(selectedAddress);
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

  const { scopedSnapshotState, activeSnapshot, parsedStyledLines, capabilities } = snap;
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

  const scopedQueueState: RT.AgentQueueLoadState = useMemo(
    () =>
      selectedAddress === null
        ? { kind: "idle" }
        : queueState.kind !== "idle" && queueState.address === selectedAddress
          ? queueState
          : { kind: "loading", address: selectedAddress, includeClosed: queueIncludeClosed, previous: null },
    [queueState, selectedAddress, queueIncludeClosed],
  );
  const eventsData = useMemo(() => RT.eventsDataFromState(eventsState, selectedAddress), [eventsState, selectedAddress]);
  const queueData = useMemo(() => RT.queueListFromState(queueState, selectedAddress), [queueState, selectedAddress]);
  const hasActiveDelivering = Boolean(
    queueData?.items.some((i) => i.status === "delivering" && i.claimed_at_ms !== null),
  );
  useEffect(() => {
    if (!hasActiveDelivering) return;
    setQueueNowMs(Date.now());
    const timer = window.setInterval(() => setQueueNowMs(Date.now()), 1_000);
    return () => window.clearInterval(timer);
  }, [hasActiveDelivering]);

  const visibleActionState = keepForAddress(actionState, selectedAddress);
  const visibleQueueMutationState = keepForAddress(queueMutationState, selectedAddress);
  const queueSubmitting = queueMutationState.kind === "submitting";
  const selectedSummary = useMemo(
    () => rawAgents.find((a) => a.address === selectedAddress) ?? null,
    [rawAgents, selectedAddress],
  );
  const selectedObserveOnly = consoleHelpers.isObserveOnlyTerminal(selectedSummary);
  const selectedCarrierLabel = consoleHelpers.terminalCarrierLabel(selectedSummary, locale);
  const composerReadOnly = isReadOnly || selectedObserveOnly;

  const { identityScope, expectedPrincipal, pageOrigin } = useAuthIdentityScope(role.kind, authSession);
  const lastProjectKey = (addr: string) => `${LAST_PROJECT_PREFIX}${identityScope}:${composer.scopeHash(addr)}`;
  const resolvedProject = useMemo(() => {
    if (!selectedAddress) return null;
    const direct = composer.terminalProjectScope(selectedSummary, pageOrigin);
    if (direct !== null) return direct;
    if (discovery.kind === "loading") return null;
    return readStoredText(preferredDraftStorage(), lastProjectKey(selectedAddress))?.trim() || pageOrigin;
  }, [selectedAddress, selectedSummary, pageOrigin, discovery.kind, identityScope]);

  const draftScope: DraftScope | null = useMemo(
    () => (selectedAddress && resolvedProject ? { identity: identityScope, project: resolvedProject, session: selectedAddress } : null),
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
    if (store) writeStoredText(store, lastProjectKey(selectedAddress), resolvedProject);
  }, [selectedAddress, selectedSummary, resolvedProject, identityScope, isReadOnly]);

  const persistScopedDraftNow = useCallback(
    (scope: DraftScope | null, text: string, folds: readonly FoldedPaste[], key: RT.HeldQueueKey) => {
      if (!scope) return;
      const scopeKey = composer.draftStorageKey(scope);
      const store = preferredDraftStorage();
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
        ...scope,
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
    const store = preferredDraftStorage();
    const outboxKey = composer.agentOutboxStorageKey(scope);
    if (!store) return memoryPendingRef.current.get(outboxKey) ?? [];
    const stored = composer.readPendingAgentEntries(store, scope);
    if (stored.length > 0) return stored;
    return readStoredText(store, outboxKey) === null ? (memoryPendingRef.current.get(outboxKey) ?? []) : [];
  }, []);

  const savePendingForScope = useCallback(
    (scope: DraftScope | null, next: PendingAgentEntry[]) => {
      if (!scope) return setPending(next);
      const sameScope = next.filter(
        (e) => e.identity === scope.identity && e.project === scope.project && e.session === scope.session,
      );
      const outboxKey = composer.agentOutboxStorageKey(scope);
      if (sameScope.length === 0) memoryPendingRef.current.delete(outboxKey);
      else memoryPendingRef.current.set(outboxKey, sameScope);
      const store = preferredDraftStorage();
      if (!store ? sameScope.length > 0 : !composer.writePendingAgentEntries(store, scope, sameScope)) {
        setStorageUnavailable(true);
      }
      const active = activeScopeRef.current;
      if (active && composer.draftStorageKey(active) === composer.draftStorageKey(scope)) {
        setPending(sameScope);
      }
    },
    [setPending],
  );

  const updatePendingEntryInScope = useCallback(
    (scope: DraftScope, key: string, transform: (entry: PendingAgentEntry) => PendingAgentEntry | null) => {
      savePendingForScope(
        scope,
        readPendingForScope(scope).flatMap((item) => {
          if (item.key !== key) return [item];
          const next = transform(item);
          return next ? [next] : [];
        }),
      );
    },
    [readPendingForScope, savePendingForScope],
  );

  const setDraftFields = useCallback(
    (text: string, folds: FoldedPaste[], key?: RT.HeldQueueKey) => {
      if (key) setHeldKey(key);
      textDraft.set(text);
      textDraftRef.current = text;
      setComposerFolds(folds);
    },
    [setHeldKey, textDraft.set, textDraftRef, setComposerFolds],
  );

  const editComposerDraft = useCallback(
    (text: string, folds: FoldedPaste[]) => {
      lastLocalEditAtRef.current = Date.now();
      setDraftFields(text, folds);
      persistScopedDraftNow(activeScopeRef.current, text, folds, heldQueueKeyRef.current);
    },
    [setDraftFields, persistScopedDraftNow, heldQueueKeyRef],
  );

  const restoreRecordIntoComposer = useCallback(
    (saved: ReturnType<typeof composer.parseScopedDraft>, scope: DraftScope) => {
      if (!saved) return setDraftFields("", [], RT.freshQueueKey());
      const { text, folds } = composer.splitBlocks(saved.blocks);
      const knownUse = queueKeyUsesRef.current.get(saved.id);
      if (knownUse?.kind === "taken") return setDraftFields(text, folds, RT.freshQueueKey());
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
      setDraftFields(text, folds, { origin: "auto", key: saved.id });
    },
    [setDraftFields],
  );

  useEffect(() => {
    const prevScope = activeScopeRef.current;
    const identityChanged = lastIdentityRef.current !== null && lastIdentityRef.current !== identityScope;
    lastIdentityRef.current = identityScope;
    if (identityChanged) {
      queueKeyUsesRef.current = new Map();
      memoryDraftsRef.current.clear();
      memoryPendingRef.current.clear();
    }
    if (composerReadOnly) {
      activeScopeRef.current = draftScope;
      setDraftFields("", [], RT.freshQueueKey());
      const sameDowngrade =
        prevScope !== null &&
        selectedAddress !== null &&
        prevScope.session === selectedAddress &&
        (serverReadOnlyRefused || role.kind === "viewer");
      setPending(
        sameDowngrade && pendingSubmissionsRef.current.length > 0
          ? pendingSubmissionsRef.current.map((e) =>
              e.state.kind === "pending"
                ? {
                    ...e,
                    state: {
                      kind: "blocked_auth" as const,
                      reason: t(
                        "当前会话已切换为只读，已阻止自动发送；可复制原文。",
                        "Session switched to read-only — auto-send blocked; copy original text.",
                      ),
                    },
                  }
                : e,
            )
          : [],
      );
      return;
    }
    if (!draftScope) return;
    if (
      prevScope === null &&
      lastLocalEditAtRef.current > 0 &&
      (textDraftRef.current.length > 0 || composerFoldsRef.current.length > 0)
    ) {
      activeScopeRef.current = draftScope;
      persistScopedDraftNow(draftScope, textDraftRef.current, composerFoldsRef.current, heldQueueKeyRef.current);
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
    setPending(readPendingForScope(draftScope));
  }, [draftScopeKey, composerReadOnly]);

  useScopedDraftStorage(
    draftScope,
    !composerReadOnly,
    lastLocalEditAtRef,
    (incoming) => {
      if (!incoming) {
        queueKeyUsesRef.current = new Map();
        setDraftFields("", [], RT.freshQueueKey());
      } else if (draftScope) {
        restoreRecordIntoComposer(incoming, draftScope);
      }
    },
    draftScope
      ? {
          key: composer.agentOutboxStorageKey(draftScope),
          onChange: (raw) => setPending(composer.parsePendingAgentEntries(raw, draftScope)),
        }
      : undefined,
  );

  useEffect(() => {
    if (!selectedAddress || selectedObserveOnly) setQueueState({ kind: "idle" });
  }, [selectedAddress, selectedObserveOnly]);

  useVisiblePoll(
    Boolean(selectedAddress) && !selectedObserveOnly,
    consoleHelpers.QUEUE_POLL_MS,
    async (signal) => {
      if (selectedAddress) await refreshQueueOnce(selectedAddress, queueIncludeClosed, false, signal);
    },
    [selectedAddress, selectedObserveOnly, queueIncludeClosed, refreshSeq, refreshQueueOnce],
  );

  const [composerWaiting, setComposerWaiting] = useState(false);
  const actionSubmitting = actionState.kind === "submitting" || composerWaiting;
  const [serialized] = useState(RT.createActionChain);

  const postAction = useCallback(
    async (targetAddress: string, action: RT.TuiAction): Promise<boolean> => {
      const settleUnshown = (next: RT.ActionSubmissionState) =>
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
          message: `${tr(localeRef.current, "请求未完成", "The request did not complete")}: ${cause instanceof Error && cause.message ? cause.message : String(cause)}`,
        });
        throw cause;
      }
      snap.markAnswered(targetAddress);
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
        RT.reduceAction(c, { type: "submit_failed", address: targetAddress, action, error: res.error }),
      );
      return false;
    },
    [snap.markAnswered, localeRef],
  );

  const refreshAfterAction = useCallback(
    async (targetAddress: string): Promise<boolean> => {
      if (selectedRef.current !== targetAddress) return false;
      const epoch = selectionEpochRef.current;
      const ctrl = new AbortController();
      void refreshEventsOnce(targetAddress, false, ctrl.signal).catch(() => undefined);
      try {
        return (await snap.refreshSnapshotOnce(targetAddress, true, ctrl.signal)).ok;
      } catch {
        if (selectionEpochRef.current !== epoch) return false;
        setActionState((c) =>
          RT.reduceAction(c, { type: "conflict_snapshot_refresh_failed", address: targetAddress }),
        );
        snap.showStaleGuard(targetAddress);
        return false;
      }
    },
    [snap.refreshSnapshotOnce, snap.showStaleGuard, refreshEventsOnce, selectedRef],
  );

  const dispatchAction = useCallback(
    (targetAddress: string, build: (caps: RT.ActionCapabilities) => BuiltAction): Promise<boolean> => {
      const clickedInEpoch = selectionEpochRef.current;
      setComposerWaiting(true);
      return RT.dispatchSerializedAction(
        { serialized, post: postAction, refresh: refreshAfterAction },
        targetAddress,
        () => {
          setComposerWaiting(false);
          if (
            !mountedRef.current ||
            selectionEpochRef.current !== clickedInEpoch ||
            selectedRef.current !== targetAddress
          ) {
            return null;
          }
          const built = build(snap.capabilitiesNow(targetAddress));
          if (built.ok) return built.action;
          if (built.staleGuard) snap.showStaleGuard(targetAddress);
          else setActionState({ kind: "failed", address: targetAddress, message: built.message });
          return null;
        },
      ).catch(() => false);
    },
    [serialized, postAction, refreshAfterAction, mountedRef, selectedRef, snap.capabilitiesNow, snap.showStaleGuard],
  );

  const handleChoiceClick = useStableCallback((choice: RT.TuiChoice) => {
    if (!selectedAddress || actionSubmitting || composerReadOnly) return;
    const clickedSnapshot = activeSnapshot?.address === selectedAddress ? activeSnapshot : null;
    if (!clickedSnapshot) return;
    const chords = RT.choiceClickChords(clickedSnapshot, choice);
    if (!chords) {
      setActionState({
        kind: "failed",
        address: selectedAddress,
        message: t(
          "无法从当前选中项推算方向键序列，请直接在终端内操作。",
          "Cannot derive arrow chords from the current selection; interact directly in the terminal.",
        ),
      });
      return;
    }
    const screenChangedMsg = t(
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
    if (!selectedAddress || actionSubmitting || composerReadOnly || capabilities.terminalExited) return;
    await dispatchAction(selectedAddress, () => ({
      ok: true,
      action: { action: "interrupt", timeout_ms: 5_000 },
    }));
  };

  const refreshAfterQueueMutation = useCallback(
    (targetAddress: string, withScreen: boolean) => {
      const ctrl = new AbortController();
      void refreshQueueOnce(targetAddress, queueIncludeClosedRef.current, true, ctrl.signal).catch(() => undefined);
      if (withScreen) {
        void snap.refreshSnapshotOnce(targetAddress, true, ctrl.signal).catch(() => undefined);
        void refreshEventsOnce(targetAddress, false, ctrl.signal).catch(() => undefined);
      }
    },
    [refreshQueueOnce, snap.refreshSnapshotOnce, refreshEventsOnce, queueIncludeClosedRef],
  );

  const handleQueueMutationFailure = useCallback(
    (targetAddress: string, op: RT.QueueMutationOp, error: RT.AgentHttpError) => {
      if (error.kind === "forbidden_readonly") setServerReadOnlyRefused(true);
      setQueueMutationState((c) =>
        RT.reduceQueueMutation(c, { type: "failed", address: targetAddress, op, error }),
      );
      if (op === "dispatch" || op === "drain" || op === "promote") triggerSnapshotRefresh(targetAddress);
    },
    [triggerSnapshotRefresh],
  );

  const upsertQueueItem = (address: string, item: RT.AgentQueueItem) =>
    setQueueState((c) => RT.reduceAgentQueue(c, { type: "item_upserted", address, item, nowMs: Date.now() }));
  const beginQueueMutation = (address: string, op: RT.QueueMutationOp) =>
    setQueueMutationState((c) => RT.reduceQueueMutation(c, { type: "started", address, op }));
  const succeedQueueMutation = (address: string, op: RT.QueueMutationOp, message: string) =>
    setQueueMutationState((c) =>
      RT.reduceQueueMutation(c, { type: "succeeded", address, op, message, nowMs: Date.now() }),
    );
  const recordDispatched = (
    address: string,
    data: { item: RT.AgentQueueItem; dispatched: boolean; replayed: boolean },
  ) => {
    setQueueNowMs(Date.now());
    upsertQueueItem(address, data.item);
    succeedQueueMutation(address, "dispatch", deliverySummary(locale, data.item.id, data.dispatched, data.replayed));
    refreshAfterQueueMutation(address, true);
  };

  const deliveryAnswerIsShown = (
    targetAddress: string,
    epoch: number,
    res: Parameters<typeof RT.queueAnswerTouchedTerminal>[0],
  ): boolean => {
    const touched = RT.queueAnswerTouchedTerminal(res);
    if (touched) snap.markAnswered(targetAddress);
    if (selectionEpochRef.current === epoch) return true;
    if (touched && selectedRef.current === targetAddress) triggerSnapshotRefresh(targetAddress);
    return false;
  };

  const refuseQueueRequest = (
    targetAddress: string,
    op: "dispatch" | "drain" | "promote",
    refusal: RT.BuildRefusal,
  ) => {
    if (refusal.staleGuard) return snap.showStaleGuard(targetAddress);
    setQueueMutationState((c) =>
      RT.reduceQueueMutation(c, {
        type: "failed",
        address: targetAddress,
        op,
        error: { kind: "bad_request", message: refusal.message },
      }),
    );
  };

  const retireQueueKey = (sent: RT.HeldQueueKey) => {
    queueKeyUsesRef.current.set(sent.key, { kind: "taken" });
    setHeldKey((c) => (c === sent || (c.origin === "auto" && c.key === sent.key) ? RT.freshQueueKey() : c));
  };

  const clearDraftIfUnedited = (
    scope: DraftScope | null,
    draftVersion: number,
    sentFolds: readonly FoldedPaste[],
    key: RT.HeldQueueKey,
  ) => {
    if (textDraft.release(draftVersion) && composerFoldsRef.current === sentFolds) {
      setDraftFields("", []);
      persistScopedDraftNow(scope, "", [], key);
    }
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
        const targetCheck = composer.checkAgentDeliveryTarget(entry, activeNow, currentOwnerSession, terminalPresent);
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
          { expectedPrincipal: entry.expectedPrincipal, expectedTargetSession: entry.ownerSession },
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
            ...(classified === "retry" ? {} : { state: { kind: classified, reason: res.error.message } }),
          }));
        }
        if (!mountedRef.current || !deliveryAnswerIsShown(entry.session, epoch, res)) return;
        const scopeAfter = activeScopeRef.current;
        if (!scopeAfter || composer.draftStorageKey(scopeAfter) !== scopeKey) return;
        if (res.ok) recordDispatched(entry.session, res.data);
        else {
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

  useLiveReconnect(() => void flushPendingSubmissions());

  const handleRecoverPending = useCallback(
    (entry: PendingAgentEntry) => {
      const { text, folds } = composer.splitBlocks(entry.blocks);
      const fresh = RT.freshQueueKey();
      lastLocalEditAtRef.current = Date.now();
      setDraftFields(text, folds, fresh);
      persistScopedDraftNow(activeScopeRef.current, text, folds, fresh);
      updatePendingEntryInScope(
        { identity: entry.identity, project: entry.project, session: entry.session },
        entry.key,
        () => null,
      );
    },
    [setDraftFields, persistScopedDraftNow, updatePendingEntryInScope],
  );

  const handleDiscardPending = useCallback(
    (key: string) => {
      const target = pendingSubmissionsRef.current.find((e) => e.key === key);
      setPending(pendingSubmissionsRef.current.filter((e) => e.key !== key));
      const scope = target
        ? { identity: target.identity, project: target.project, session: target.session }
        : activeScopeRef.current;
      if (scope) updatePendingEntryInScope(scope, key, () => null);
    },
    [setPending, updatePendingEntryInScope, pendingSubmissionsRef],
  );

  const handleQueueDispatch = async (route: FollowUpRoute) => {
    if (!selectedAddress || queueSubmitting || composerReadOnly) return;
    const targetAddress = selectedAddress;
    const scope = activeScopeRef.current;
    const freshCaps = snap.capabilitiesNow(targetAddress);
    const queueMode: RT.AgentQueueMode = composer.routeQueueMode(route, freshCaps.terminalExited);
    const sentText = textDraft.text;
    const sentFolds = composerFolds;
    const blocks = composer.draftBlocks(sentText, sentFolds);
    const identity: RT.QueueRequestIdentity = {
      address: targetAddress,
      mode: queueMode,
      text: composer.serializeBlocks(blocks),
    };
    const leaving = RT.queueKeyLeaving(heldQueueKey, queueKeyUsesRef.current, identity);
    if (leaving !== heldQueueKey) setHeldKey(leaving);
    const built = RT.buildQueueDispatchRequest({
      mode: identity.mode,
      text: identity.text,
      key: leaving.key,
      guardOption: "none",
      capabilities: freshCaps,
    });
    if (!built.ok) return refuseQueueRequest(targetAddress, "dispatch", built);
    queueKeyUsesRef.current.set(leaving.key, { kind: "sent", request: identity });
    persistScopedDraftNow(scope, sentText, sentFolds, leaving);
    const draftVersion = textDraft.version();
    const epoch = selectionEpochRef.current;
    beginQueueMutation(targetAddress, "dispatch");
    const res = await agentApi.postGlobalAgentQueueDispatch(
      targetAddress,
      built.request,
      undefined,
      { expectedPrincipal, expectedTargetSession: currentOwnerSession },
    );
    if (res.ok) retireQueueKey(leaving);
    if (!deliveryAnswerIsShown(targetAddress, epoch, res)) return;
    if (res.ok) {
      clearDraftIfUnedited(scope, draftVersion, sentFolds, heldQueueKeyRef.current);
      recordDispatched(targetAddress, res.data);
    } else {
      if (composer.classifyPendingAgentError(res.error) === "retry" && scope) {
        savePendingForScope(scope, [
          ...readPendingForScope(scope).filter((e) => e.key !== leaving.key),
          {
            key: leaving.key,
            ...scope,
            ownerSession: currentOwnerSession,
            expectedPrincipal,
            mode: queueMode,
            blocks,
            text: identity.text,
            createdAtMs: Date.now(),
            attempts: 1,
            lastError: res.error.message,
            state: { kind: "pending" },
          },
        ]);
        const fresh = RT.freshQueueKey();
        setHeldKey(fresh);
        clearDraftIfUnedited(scope, draftVersion, sentFolds, fresh);
      }
      handleQueueMutationFailure(targetAddress, "dispatch", res.error);
    }
  };

  const runQueueOp = async <T,>(
    op: Exclude<RT.QueueMutationOp, "dispatch">,
    call: (addr: string, fields?: GuardFields) => Promise<{ ok: true; data: T } | { ok: false; error: RT.AgentHttpError }>,
    onOk: (addr: string, data: T) => string,
  ) => {
    const guarded = op === "drain" || op === "promote";
    if (!selectedAddress || queueSubmitting || composerReadOnly || (guarded && capabilities.terminalExited)) return;
    const addr = selectedAddress;
    let fields: GuardFields | undefined;
    if (guarded) {
      const guard = RT.buildQueueGuardFields("none", snap.capabilitiesNow(addr));
      if (!guard.ok) return refuseQueueRequest(addr, op, guard);
      fields = guard.fields;
    }
    const epoch = selectionEpochRef.current;
    beginQueueMutation(addr, op);
    const res = await call(addr, fields);
    if (guarded) {
      if (!deliveryAnswerIsShown(addr, epoch, res as Parameters<typeof RT.queueAnswerTouchedTerminal>[0])) return;
    } else if (selectionEpochRef.current !== epoch) {
      return;
    }
    if (res.ok) {
      if (guarded) setQueueNowMs(Date.now());
      succeedQueueMutation(addr, op, onOk(addr, res.data));
      refreshAfterQueueMutation(addr, guarded);
    } else {
      handleQueueMutationFailure(addr, op, res.error);
    }
  };

  const handleQueueDrain = () =>
    runQueueOp(
      "drain",
      (addr, fields) => agentApi.postGlobalAgentQueueDrain(addr, fields!),
      (addr, { drained, reason, item }) => {
        if (item) upsertQueueItem(addr, item);
        const idTag = item ? ` #${item.id}` : "";
        return drained
          ? t(`已送出下一条${idTag}`, `Sent the next item${idTag}`)
          : reason === "empty"
            ? t("队列里没有等待的指令", "Nothing is waiting in the queue")
            : t(`暂未送出${idTag}${reason ? `（${reason}）` : ""}`, `Not sent yet${idTag}${reason ? ` (${reason})` : ""}`);
      },
    );

  const handleQueueEditSave = (id: number) => {
    const draftVersion = editDraft.version();
    return runQueueOp(
      "edit",
      (a) => agentApi.patchGlobalAgentQueueItem(a, id, editDraft.text),
      (a, item) => {
        if (editDraft.release(draftVersion)) setEditingItemId(null);
        upsertQueueItem(a, item);
        return t(`已保存队列项 #${id}`, `Updated queue item #${id}`);
      },
    );
  };

  const handleQueueCancel = (id: number) =>
    runQueueOp(
      "cancel",
      (a) => agentApi.deleteGlobalAgentQueueItem(a, id),
      (a, item) => {
        if (editingItemId === id) {
          setEditingItemId(null);
          editDraft.set("");
        }
        upsertQueueItem(a, item);
        return t(`已取消队列项 #${id}`, `Cancelled queue item #${id}`);
      },
    );

  const handleQueueReorder = (id: number, direction: RT.ReorderDirection) => {
    const target = queueData ? RT.computeReorderTargetBeforeId(queueData.items, id, direction) : null;
    if (!target?.ok) return;
    return runQueueOp(
      "reorder",
      (a) => agentApi.postGlobalAgentQueueReorder(a, id, target.beforeId),
      (a, data) => {
        setQueueState((c) =>
          RT.reduceAgentQueue(c, { type: "items_replaced", address: a, items: data.items, nowMs: Date.now() }),
        );
        return t(`已调整 #${data.item.id} 的顺序`, `Moved #${data.item.id}`);
      },
    );
  };

  const handleQueuePromote = (id: number) =>
    runQueueOp(
      "promote",
      (addr, fields) => agentApi.postGlobalAgentQueuePromote(addr, id, fields!),
      (addr, data) => {
        upsertQueueItem(addr, data.item);
        return data.dispatched
          ? t(`#${id} 已插队并送达`, `#${id} moved up and delivered`)
          : t(`#${id} 已插到最前`, `#${id} moved to the front`);
      },
    );

  const handleQueueRequeue = (id: number) =>
    runQueueOp(
      "requeue",
      (a) => agentApi.postGlobalAgentQueueRequeue(a, id),
      (a, item) => {
        upsertQueueItem(a, item);
        return t(`#${id} 已重新排队（可能重复送达）`, `#${id} requeued (may be delivered twice)`);
      },
    );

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
  const totalTerminals = roleAgents.length;
  const workingCount = roster.agents?.filter((r) => r.agent.status?.kind === "working").length ?? 0;
  const needYouCount = roster.agents?.filter((r) => r.agent.status?.kind === "needs_owner").length ?? 0;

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
                    ? t(
                        `只读凭据到期：${new Date(role.expiresAtMs).toLocaleString()}`,
                        `Read-only token expires ${new Date(role.expiresAtMs).toLocaleString()}`,
                      )
                    : t("服务端拒绝了变更（只读会话）", "The server refused changes (read-only session)")
                }
              >
                {t("只读", "Read-only")}
                {role.kind === "viewer" ? ` · ${relativeTime(role.expiresAtMs, locale)}` : ""}
              </Badge>
            )}
            {selectedObserveOnly && !isReadOnly && (
              <Badge
                tone="info"
                size="md"
                icon={<Lock size={11} />}
                title={t(
                  "该后台进程无终端输入通道，仅支持查看",
                  "Background process has no terminal input channel; view-only",
                )}
              >
                {t("无输入通道", "No input channel")}
                {selectedCarrierLabel ? ` · ${selectedCarrierLabel}` : ""}
              </Badge>
            )}
            {selectedCarrierLabel && !selectedObserveOnly && !isReadOnly && (
              <Badge tone="neutral" size="md">{selectedCarrierLabel}</Badge>
            )}
          </>
        }
      >
        <LinkHealthBadge compact />
        <button
          type="button"
          onClick={() => setIncludeAll((v) => !v)}
          aria-pressed={includeAll}
          className={cx(chip(includeAll), "pointer-coarse:h-10", !showListOnMobile && "max-md:hidden", FOCUS_RING)}
          title={t("列表中也显示已退出的智能体和终端", "Also list agents and terminals that have exited")}
        >
          {t("含已退出", "Include exited")}
        </button>
        <Button
          onClick={() => setRefreshSeq((s) => s + 1)}
          className="pointer-coarse:h-10"
          title={t("立即刷新终端列表与当前屏幕", "Refresh the terminal list and the screen now")}
        >
          <RefreshCw size={13} />
          {t("刷新", "Refresh")}
        </Button>
      </PageHeader>

      <div
        data-testid="agents-summary-strip"
        className={cx(
          "shrink-0 flex-wrap items-center justify-between gap-2 border-b border-surface-border",
          "bg-surface/60 px-3 py-2 text-micro sm:px-4",
          showListOnMobile ? "flex" : "hidden md:flex",
        )}
      >
        <div className="tnum flex flex-wrap items-center gap-1.5">
          {roster.agents !== null && (
            <>
              <Badge tone="neutral">{t(`智能体 ${roster.agents.length}`, `Agents ${roster.agents.length}`)}</Badge>
              <Badge tone="success">{t(`运行 ${workingCount}`, `Working ${workingCount}`)}</Badge>
              {needYouCount > 0 && (
                <Badge tone="warning">{t(`等你处理 ${needYouCount}`, `Need you ${needYouCount}`)}</Badge>
              )}
            </>
          )}
          <Badge tone="info">{t(`终端 ${totalTerminals}`, `Terminals ${totalTerminals}`)}</Badge>
        </div>
        {availableMachines.length > 0 && (
          <FilterChips
            label={t("按主机筛选", "Filter by host")}
            options={[
              { id: "all", label: `${t("全部主机", "All hosts")} (${totalTerminals})` },
              ...availableMachines.map((m) => ({ id: m.key, label: m.label })),
            ]}
            value={activeMachineFilter}
            onChange={setMachineFilter}
          />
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
          aria-label={t("所选终端", "Selected terminal")}
          className={cx(
            "min-h-0 min-w-0 flex-1 flex-col overflow-y-auto p-3 sm:p-4",
            !showListOnMobile ? "flex" : "hidden md:flex",
          )}
        >
          {selectedAddress !== null && (
            <div className="mb-2 flex items-center gap-2 md:hidden">
              <Button data-mobile-back="" onClick={() => setMobileDetailOpen(false)} className="pointer-coarse:h-9">
                <ArrowLeft size={14} />
                {t("终端列表", "Terminals")}
              </Button>
            </div>
          )}

          {selectedAddress === null ? (
            <div className="grid min-h-60 flex-1 place-items-center">
              <EmptyState icon={<SquareTerminal size={20} />} title={unpicked.title} hint={unpicked.hint} />
            </div>
          ) : scopedSnapshotState.kind === "forbidden_external" ? (
            <Card className="p-5">
              <div className="flex items-start gap-3">
                <ShieldAlert size={18} className="mt-0.5 shrink-0 text-destructive" />
                <div className="space-y-1">
                  <h2 className="text-body font-semibold text-foreground">
                    {t("无权查看外部终端", "External terminals are not visible to you")}
                  </h2>
                  <p className="text-caption text-destructive">{scopedSnapshotState.message}</p>
                  <p className="text-caption text-muted-foreground">
                    {t(
                      "只读凭据只能查看 Spawn 受管终端；没有读取这个外部终端的屏幕。",
                      "Read-only credentials only see Spawn-managed terminals; this external screen was not read.",
                    )}
                  </p>
                </div>
              </div>
            </Card>
          ) : scopedSnapshotState.kind === "unauthorized" ? (
            <NoticeBanner tone="fail" className="p-5">
              {scopedSnapshotState.message}
            </NoticeBanner>
          ) : scopedSnapshotState.kind === "not_found" ? (
            <Card className="p-5">
              <EmptyState
                title={t(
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
                      {t("清除选择并刷新", "Clear and refresh")}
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
                onRegenerateQueueKey={() => setHeldKey(RT.freshQueueKey())}
                textDraft={textDraft.text}
                onTextDraftChange={(next) => editComposerDraft(next, composerFoldsRef.current)}
                actionSubmitting={actionSubmitting}
                queueSubmitting={queueSubmitting}
                folds={composerFolds}
                onFoldsChange={(next) => editComposerDraft(textDraftRef.current, next)}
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
                  const item = composer.latestRecallableQueueItem(queueData?.items ?? [], editingItemId);
                  if (!item) return;
                  setQueueOpen(true);
                  setEditingItemId(item.id);
                  editDraft.set(item.text);
                }}
                onInterrupt={() => void handleInterrupt()}
                terminalFirst={inputMode.kind !== "fallback"}
                queue={
                  <AgentQueueList
                    key={selectedAddress}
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
                    onRequeue={(id) => void handleQueueRequeue(id)}
                    onDrain={() => void handleQueueDrain()}
                    onReorder={(id, dir) => void handleQueueReorder(id, dir)}
                    onPromote={(id) => void handleQueuePromote(id)}
                    onCancelItem={(id) => void handleQueueCancel(id)}
                  />
                }
              />
              <AgentObservabilityCard
                key={selectedAddress}
                locale={locale}
                eventsState={eventsState}
                eventsData={eventsData}
                telemetry={selectedSummary?.telemetry ?? null}
                defaultExpanded={consoleHelpers.isSnapshotVisuallyBlank(activeSnapshot)}
              />
            </div>
          )}
        </section>
      </div>
    </main>
  );
}
